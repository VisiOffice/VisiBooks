//! Pure deterministic inbox document classifier (`deterministic_v2`, #102).
//!
//! Decides whether an inbound document is a `bill`, a `receipt`, or `unknown`
//! from its envelope metadata (filename, subject, sender, body text, content
//! type) and first-page text.
//!
//! Unlike the legacy Rails implementation — where bill keywords matched as
//! substrings ("due" inside "overdue"/"residue", "invoice" inside "invoices")
//! while receipt keywords matched as whole words — BOTH bill and receipt
//! envelope keywords match as whole words here. The `inv` abbreviation rule
//! (`/\binv(?=[_\-\s#]|\d|$)/i`) is preserved.
//!
//! No I/O, no clock, no database.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Stable classifier method identifier.
pub const CLASSIFIER_METHOD: &str = "deterministic_v2";

/// Classification outcome for an inbound document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentType {
    Bill,
    Receipt,
    Unknown,
}

impl DocumentType {
    pub fn as_str(self) -> &'static str {
        match self {
            DocumentType::Bill => "bill",
            DocumentType::Receipt => "receipt",
            DocumentType::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bill" => Some(DocumentType::Bill),
            "receipt" => Some(DocumentType::Receipt),
            "unknown" => Some(DocumentType::Unknown),
            _ => None,
        }
    }
}

impl fmt::Display for DocumentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Inputs to [`classify`].
#[derive(Debug, Clone, Default)]
pub struct ClassifyInput<'a> {
    pub filename: &'a str,
    pub content_type: &'a str,
    pub subject: Option<&'a str>,
    pub sender: Option<&'a str>,
    pub body_text: Option<&'a str>,
    pub first_page_text: Option<&'a str>,
}

/// Deterministic classification output with scores and ordered unique signals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClassificationResult {
    pub document_type: DocumentType,
    pub bill_score: u32,
    pub receipt_score: u32,
    pub signals: Vec<String>,
    pub method: &'static str,
}

const BILL_KEYWORDS: &[&str] = &[
    "invoice",
    "statement",
    "bill",
    "remittance",
    "payable",
    "due",
    "net 15",
    "net 30",
];

const RECEIPT_KEYWORDS: &[&str] = &[
    "receipt",
    "order confirmation",
    "order",
    "proof of purchase",
    "thank you",
    "card ending",
    "visa",
    "mastercard",
    "amex",
    "payment confirmation",
];

/// Classifies an inbound document using `deterministic_v2`.
pub fn classify(input: &ClassifyInput<'_>) -> ClassificationResult {
    let mut parts: Vec<&str> = Vec::with_capacity(4);
    if !input.filename.is_empty() {
        parts.push(input.filename);
    }
    if let Some(s) = input.subject.filter(|s| !s.is_empty()) {
        parts.push(s);
    }
    if let Some(s) = input.sender.filter(|s| !s.is_empty()) {
        parts.push(s);
    }
    if let Some(s) = input.body_text.filter(|s| !s.is_empty()) {
        parts.push(s);
    }
    let envelope_text = parts.join(" ").to_lowercase();
    let preview_text = input.first_page_text.unwrap_or("").to_lowercase();

    let mut bill_score: u32 = 0;
    let mut receipt_score: u32 = 0;
    let mut signals: Vec<String> = Vec::new();

    // Content type: strip optional `; ...` parameters and compare lowercase.
    let media_type = input
        .content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media_type.starts_with("image/") {
        receipt_score += 2;
        push_unique(&mut signals, "image_upload");
    } else if media_type == "application/pdf" {
        bill_score += 1;
        push_unique(&mut signals, "pdf_attachment");
    }

    // Envelope bill keywords (whole words).
    for &keyword in BILL_KEYWORDS {
        if contains_whole_word(&envelope_text, keyword) {
            bill_score += 2;
            push_unique(&mut signals, format!("keyword:{keyword}"));
        }
    }

    // Envelope bill abbreviation pattern: /\binv(?=[_\-\s#]|\d|$)/i
    if matches_invoice_abbrev(&envelope_text) {
        bill_score += 2;
        push_unique(&mut signals, "pattern:invoice_abbrev");
    }

    // Envelope receipt keywords (whole words).
    for &keyword in RECEIPT_KEYWORDS {
        if contains_whole_word(&envelope_text, keyword) {
            receipt_score += 2;
            push_unique(&mut signals, format!("keyword:{keyword}"));
        }
    }

    // First-page content bill patterns (+3 each).
    if contains_whole_word(&preview_text, "invoice") {
        bill_score += 3;
        push_unique(&mut signals, "content:invoice_label");
    }
    if matches_invoice_number(&preview_text) {
        bill_score += 3;
        push_unique(&mut signals, "content:invoice_number");
    }
    if matches_word_pair(&preview_text, "bill", "to") {
        bill_score += 3;
        push_unique(&mut signals, "content:bill_to");
    }
    if matches_word_pair(&preview_text, "amount", "due")
        || matches_word_pair(&preview_text, "total", "due")
        || matches_word_pair(&preview_text, "balance", "due")
    {
        bill_score += 3;
        push_unique(&mut signals, "content:amount_due");
    }
    if matches_word_pair(&preview_text, "due", "date") {
        bill_score += 3;
        push_unique(&mut signals, "content:due_date");
    }
    if contains_whole_word(&preview_text, "terms") {
        bill_score += 3;
        push_unique(&mut signals, "content:terms");
    }
    if matches_net_terms(&preview_text) {
        bill_score += 3;
        push_unique(&mut signals, "content:net_terms");
    }

    // First-page content receipt patterns (+3 each).
    if contains_whole_word(&preview_text, "receipt") {
        receipt_score += 3;
        push_unique(&mut signals, "content:receipt_label");
    }
    if matches_word_pair(&preview_text, "payment", "confirmation") {
        receipt_score += 3;
        push_unique(&mut signals, "content:payment_confirmation");
    }
    if matches_word_pair(&preview_text, "thank", "you") {
        receipt_score += 3;
        push_unique(&mut signals, "content:thank_you");
    }
    if matches_word_pair(&preview_text, "card", "ending") || matches_ending_four_digits(&preview_text) {
        receipt_score += 3;
        push_unique(&mut signals, "content:card_last4");
    }

    let document_type = if receipt_score >= bill_score + 2 {
        DocumentType::Receipt
    } else if bill_score >= receipt_score + 2 {
        DocumentType::Bill
    } else {
        DocumentType::Unknown
    };

    ClassificationResult {
        document_type,
        bill_score,
        receipt_score,
        signals,
        method: CLASSIFIER_METHOD,
    }
}

fn push_unique(signals: &mut Vec<String>, signal: impl Into<String>) {
    let s = signal.into();
    if !signals.contains(&s) {
        signals.push(s);
    }
}

/// Regex `\w` semantics: alphanumeric or underscore.
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn prev_is_word(haystack: &str, start: usize) -> bool {
    haystack[..start].chars().next_back().is_some_and(is_word_char)
}

fn next_is_word(haystack: &str, end: usize) -> bool {
    haystack[end..].chars().next().is_some_and(is_word_char)
}

/// Whole-word match equivalent to `/\b<needle>\b/` on pre-lowercased text.
fn contains_whole_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        if !prev_is_word(haystack, start) && !next_is_word(haystack, end) {
            return true;
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

/// Equivalent to `/\binv(?=[_\-\s#]|\d|$)/i` on pre-lowercased text.
fn matches_invoice_abbrev(haystack: &str) -> bool {
    let needle = "inv";
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        if !prev_is_word(haystack, start) {
            let next = haystack[end..].chars().next();
            let follower_ok = match next {
                None => true,
                Some(ch) => matches!(ch, '_' | '-' | '#' | '0'..='9') || ch.is_whitespace(),
            };
            if follower_ok {
                return true;
            }
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

/// Matches `\b<first>\s+<second>\b` on pre-lowercased text.
fn matches_word_pair(haystack: &str, first: &str, second: &str) -> bool {
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(first) {
        let start = offset + rel;
        let after_first = start + first.len();
        if !prev_is_word(haystack, start) {
            let rest = &haystack[after_first..];
            let ws_len: usize = rest.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
            if ws_len > 0 {
                let second_start = after_first + ws_len;
                if haystack[second_start..].starts_with(second) {
                    let second_end = second_start + second.len();
                    if !next_is_word(haystack, second_end) {
                        return true;
                    }
                }
            }
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

/// Matches `/\binvoice\s*(?:#|no\.?|number)\b/i` on pre-lowercased text.
fn matches_invoice_number(haystack: &str) -> bool {
    let needle = "invoice";
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let after_word = start + needle.len();
        if !prev_is_word(haystack, start) {
            let rest = &haystack[after_word..];
            let ws_len: usize = rest.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
            let tail_start = after_word + ws_len;
            let tail = &haystack[tail_start..];
            if tail.starts_with('#') {
                return true;
            }
            if tail.starts_with("number") && !next_is_word(haystack, tail_start + "number".len()) {
                return true;
            }
            if tail.starts_with("no") && !next_is_word(haystack, tail_start + "no".len()) {
                return true;
            }
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

/// Matches `/\bnet\s+\d+\b/i` on pre-lowercased text.
fn matches_net_terms(haystack: &str) -> bool {
    let needle = "net";
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let after_word = start + needle.len();
        if !prev_is_word(haystack, start) {
            let rest = &haystack[after_word..];
            let ws_len: usize = rest.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
            if ws_len > 0 {
                let digits_start = after_word + ws_len;
                let digits_len: usize = haystack[digits_start..].bytes().take_while(u8::is_ascii_digit).count();
                if digits_len > 0 && !next_is_word(haystack, digits_start + digits_len) {
                    return true;
                }
            }
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

/// Matches `/\bending\s+\d{4}\b/i` on pre-lowercased text.
fn matches_ending_four_digits(haystack: &str) -> bool {
    let needle = "ending";
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let after_word = start + needle.len();
        if !prev_is_word(haystack, start) {
            let rest = &haystack[after_word..];
            let ws_len: usize = rest.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
            if ws_len > 0 {
                let digits_start = after_word + ws_len;
                let digits_len: usize = haystack[digits_start..].bytes().take_while(u8::is_ascii_digit).count();
                if digits_len == 4 && !next_is_word(haystack, digits_start + 4) {
                    return true;
                }
            }
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Case {
        name: &'static str,
        input: ClassifyInput<'static>,
        expected_type: DocumentType,
        expected_bill_score: u32,
        expected_receipt_score: u32,
        must_include: &'static [&'static str],
        must_exclude: &'static [&'static str],
    }

    #[test]
    fn classify_table_driven_including_rails_specs_and_misrouted_receipt() {
        let cases = [
            // Port of Rails spec: forwarder's orders@ address must not tip PDF invoice to receipt.
            Case {
                name: "rails_spec_forwarder_orders_address_not_receipt",
                input: ClassifyInput {
                    filename: "104200-101.pdf",
                    content_type: "application/pdf",
                    subject: Some("Fwd: Northwind invoice"),
                    sender: Some("Orders <orders@northwind.example>"),
                    body_text: None,
                    first_page_text: None,
                },
                expected_type: DocumentType::Bill,
                expected_bill_score: 3, // pdf_attachment (1) + keyword:invoice (2)
                expected_receipt_score: 0,
                must_include: &["pdf_attachment", "keyword:invoice"],
                must_exclude: &["keyword:order"],
            },
            // Port of Rails spec: standalone "order" still counts as receipt word.
            Case {
                name: "rails_spec_standalone_order_counts_as_receipt",
                input: ClassifyInput {
                    filename: "confirmation.png",
                    content_type: "image/png",
                    subject: Some("Your order has shipped"),
                    sender: None,
                    body_text: None,
                    first_page_text: None,
                },
                expected_type: DocumentType::Receipt,
                expected_bill_score: 0,
                expected_receipt_score: 4, // image_upload (2) + keyword:order (2)
                must_include: &["image_upload", "keyword:order"],
                must_exclude: &["pdf_attachment"],
            },
            // Required misrouted-receipt fixture: card receipt emailed from mailbox
            // whose name contains "invoices", with "Thank you" and "card ending 1234"
            // on the first page -> must classify as receipt (and "invoices" must NOT
            // trigger whole-word keyword:invoice).
            Case {
                name: "misrouted_receipt_from_invoices_mailbox",
                input: ClassifyInput {
                    filename: "document.pdf",
                    content_type: "application/pdf",
                    subject: Some("Forwarded document"),
                    sender: Some("Invoices Desk <invoices@northwind.example>"),
                    body_text: Some("Please record this purchase."),
                    first_page_text: Some("Thank you for your purchase!\nPaid with card ending 1234\nTotal $48.20"),
                },
                expected_type: DocumentType::Receipt,
                expected_bill_score: 1, // pdf_attachment only; "invoices" is not whole-word "invoice"
                expected_receipt_score: 6, // content:thank_you (3) + content:card_last4 (3)
                must_include: &["pdf_attachment", "content:thank_you", "content:card_last4"],
                must_exclude: &["keyword:invoice", "pattern:invoice_abbrev"],
            },
            // Don't carry over: bill keywords are whole-word so "overdue" / "residue" /
            // "billing" / "invoices" do not falsely match "due" / "bill" / "invoice".
            Case {
                name: "bill_keywords_match_whole_words_only",
                input: ClassifyInput {
                    filename: "residue-check.pdf",
                    content_type: "application/pdf",
                    subject: Some("Overdue account follow-up"),
                    sender: Some("Billing <billing@northwind.example>"),
                    body_text: Some("See attached statements and invoices."),
                    first_page_text: None,
                },
                expected_type: DocumentType::Unknown,
                expected_bill_score: 1, // pdf_attachment only (1 < 0 + 2 -> unknown)
                expected_receipt_score: 0,
                must_include: &["pdf_attachment"],
                must_exclude: &["keyword:due", "keyword:bill", "keyword:invoice", "keyword:statement"],
            },
            // inv abbreviation pattern preserved: INV-1042, inv_88, inv#5, inv2026, standalone inv.
            Case {
                name: "inv_abbreviation_pattern_matches_filename",
                input: ClassifyInput {
                    filename: "INV-1042.pdf",
                    content_type: "application/pdf",
                    subject: None,
                    sender: None,
                    body_text: None,
                    first_page_text: None,
                },
                expected_type: DocumentType::Bill,
                expected_bill_score: 3, // pdf_attachment (1) + pattern:invoice_abbrev (2)
                expected_receipt_score: 0,
                must_include: &["pdf_attachment", "pattern:invoice_abbrev"],
                must_exclude: &["keyword:invoice"],
            },
            Case {
                name: "inv_abbreviation_does_not_match_inventory",
                input: ClassifyInput {
                    filename: "inventory-list.pdf",
                    content_type: "application/pdf",
                    subject: Some("Warehouse inventory"),
                    sender: None,
                    body_text: None,
                    first_page_text: None,
                },
                expected_type: DocumentType::Unknown,
                expected_bill_score: 1,
                expected_receipt_score: 0,
                must_include: &["pdf_attachment"],
                must_exclude: &["pattern:invoice_abbrev"],
            },
            // Full bill content signals (+3 each).
            Case {
                name: "rich_bill_first_page_signals",
                input: ClassifyInput {
                    filename: "scan.pdf",
                    content_type: "application/pdf",
                    subject: Some("Remittance payable net 30"),
                    sender: Some("ap@metro-dumpster.example"),
                    body_text: Some("Amount due soon"),
                    first_page_text: Some(
                        "INVOICE\nInvoice No. 8842\nBill To: Northwind LLC\nBalance Due: $420.00\nDue Date: 2026-05-01\nTerms: Net 45",
                    ),
                },
                expected_type: DocumentType::Bill,
                expected_bill_score: 1 + (4 * 2) + (7 * 3), // pdf + remittance/payable/due/net 30 + all 7 content patterns = 30
                expected_receipt_score: 0,
                must_include: &[
                    "pdf_attachment",
                    "keyword:remittance",
                    "keyword:payable",
                    "keyword:due",
                    "keyword:net 30",
                    "content:invoice_label",
                    "content:invoice_number",
                    "content:bill_to",
                    "content:amount_due",
                    "content:due_date",
                    "content:terms",
                    "content:net_terms",
                ],
                must_exclude: &["content:receipt_label"],
            },
            // Full receipt content + envelope signals.
            Case {
                name: "rich_receipt_envelope_and_first_page_signals",
                input: ClassifyInput {
                    filename: "photo.jpg",
                    content_type: "image/jpeg",
                    subject: Some("Order confirmation - proof of purchase"),
                    sender: Some("store@hardware.example"),
                    body_text: Some("Thank you! Charged to Visa card ending 4242. Payment confirmation attached."),
                    first_page_text: Some("RECEIPT\nPayment confirmation\nThank you\nVisa ending 4242"),
                },
                expected_type: DocumentType::Receipt,
                expected_bill_score: 0,
                // image_upload (2) + order confirmation/order/proof of purchase/thank you/card ending/visa/payment confirmation (7*2=14)
                // + all 4 content receipt patterns (4*3=12) = 28
                expected_receipt_score: 2 + 14 + 12,
                must_include: &[
                    "image_upload",
                    "keyword:order confirmation",
                    "keyword:order",
                    "keyword:proof of purchase",
                    "keyword:thank you",
                    "keyword:card ending",
                    "keyword:visa",
                    "keyword:payment confirmation",
                    "content:receipt_label",
                    "content:payment_confirmation",
                    "content:thank_you",
                    "content:card_last4",
                ],
                must_exclude: &["pdf_attachment"],
            },
            // Margin threshold: diff < 2 is unknown (bill=3, receipt=2 -> diff=1 -> unknown).
            Case {
                name: "close_scores_within_one_point_are_unknown",
                input: ClassifyInput {
                    filename: "doc.pdf",
                    content_type: "application/pdf",
                    subject: Some("Invoice and receipt"),
                    sender: None,
                    body_text: None,
                    first_page_text: None,
                },
                expected_type: DocumentType::Unknown,
                expected_bill_score: 3,    // pdf_attachment (1) + keyword:invoice (2)
                expected_receipt_score: 2, // keyword:receipt (2)
                must_include: &["pdf_attachment", "keyword:invoice", "keyword:receipt"],
                must_exclude: &[],
            },
            // Exact threshold: receipt = bill + 2 -> receipt.
            Case {
                name: "exact_two_point_margin_for_receipt",
                input: ClassifyInput {
                    filename: "scan.jpg",
                    content_type: "image/jpeg",
                    subject: None,
                    sender: None,
                    body_text: None,
                    first_page_text: None,
                },
                expected_type: DocumentType::Receipt,
                expected_bill_score: 0,
                expected_receipt_score: 2,
                must_include: &["image_upload"],
                must_exclude: &[],
            },
            // Empty input -> unknown with zero scores.
            Case {
                name: "empty_input_is_unknown",
                input: ClassifyInput::default(),
                expected_type: DocumentType::Unknown,
                expected_bill_score: 0,
                expected_receipt_score: 0,
                must_include: &[],
                must_exclude: &["pdf_attachment", "image_upload"],
            },
        ];

        for c in &cases {
            let res = classify(&c.input);
            assert_eq!(res.method, "deterministic_v2", "case {}", c.name);
            assert_eq!(res.document_type, c.expected_type, "case {} got {:?}", c.name, res);
            assert_eq!(res.bill_score, c.expected_bill_score, "case {} got {:?}", c.name, res);
            assert_eq!(
                res.receipt_score, c.expected_receipt_score,
                "case {} got {:?}",
                c.name, res
            );
            for sig in c.must_include {
                assert!(
                    res.signals.iter().any(|s| s == sig),
                    "case {}: expected signal {sig:?} in {:?}",
                    c.name,
                    res.signals
                );
            }
            for sig in c.must_exclude {
                assert!(
                    !res.signals.iter().any(|s| s == sig),
                    "case {}: did not expect signal {sig:?} in {:?}",
                    c.name,
                    res.signals
                );
            }
        }
    }

    #[test]
    fn inv_abbreviation_edge_cases() {
        for matched in ["inv-1.pdf", "inv_99.pdf", "inv #42", "inv#42", "inv2026.pdf", "inv"] {
            assert!(matches_invoice_abbrev(matched), "expected match for {matched:?}");
        }
        for rejected in ["invoice", "invoices", "inventory", "myinv-1", "conv-1"] {
            assert!(
                !matches_invoice_abbrev(rejected),
                "did not expect match for {rejected:?}"
            );
        }
    }

    #[test]
    fn content_pattern_edge_cases() {
        assert!(matches_invoice_number("invoice #12345"));
        assert!(matches_invoice_number("invoice#12345"));
        assert!(matches_invoice_number("invoice no. 12345"));
        assert!(matches_invoice_number("invoice no 12345"));
        assert!(matches_invoice_number("invoice number: 12345"));
        assert!(!matches_invoice_number("invoice notes"));
        assert!(!matches_invoice_number("invoice numbers"));

        assert!(matches_net_terms("net 30"));
        assert!(matches_net_terms("net\t15"));
        assert!(!matches_net_terms("net 30days"));
        assert!(!matches_net_terms("planet 30"));

        assert!(matches_ending_four_digits("ending 1234"));
        assert!(!matches_ending_four_digits("ending 12345"));
        assert!(!matches_ending_four_digits("ending 123"));
        assert!(!matches_ending_four_digits("pending 1234"));
    }
}
