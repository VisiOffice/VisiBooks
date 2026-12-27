//! Pure sender-address normalization and vendor sender resolution (#101).
//!
//! Identifies a vendor from an inbound email's envelope `From` address, which
//! stays constant even when the vendor invoices under another trade name.
//!
//! No I/O, no clock, no database.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::vendor_resolver::VendorCandidate;

/// Maximum length of a normalized email address (RFC 5321).
pub const MAX_SENDER_ADDRESS_CHARS: usize = 254;

/// Maximum length of an optional note on a forwarder entry.
pub const MAX_FORWARDER_NOTE_CHARS: usize = 500;

/// How a forwarder address was recorded for a company.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForwarderSource {
    /// Added explicitly by a company admin.
    Manual,
    /// Automatically marked because the address was learned for two or more
    /// distinct vendors.
    AutoMultiVendor,
}

impl ForwarderSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ForwarderSource::Manual => "manual",
            ForwarderSource::AutoMultiVendor => "auto_multi_vendor",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "manual" => Some(ForwarderSource::Manual),
            "auto_multi_vendor" => Some(ForwarderSource::AutoMultiVendor),
            _ => None,
        }
    }
}

impl fmt::Display for ForwarderSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of resolving an envelope sender address against one company's
/// vendor contacts, learned sender addresses, and forwarder list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderResolution {
    /// Matched exactly one active (non-archived) `vendor` or `both` contact.
    Resolved(Uuid),
    /// Matched two or more active `vendor`/`both` contacts (shared mailbox);
    /// resolves to nothing.
    Shared,
    /// Listed in the company's forwarder table (manual or auto-marked from
    /// multi-vendor learning); never resolves.
    Forwarder,
    /// Blank/invalid address or matched no active `vendor`/`both` contact.
    Unknown,
}

impl SenderResolution {
    pub fn outcome_str(self) -> &'static str {
        match self {
            SenderResolution::Resolved(_) => "resolved",
            SenderResolution::Shared => "shared",
            SenderResolution::Forwarder => "forwarder",
            SenderResolution::Unknown => "unknown",
        }
    }

    pub fn contact_id(self) -> Option<Uuid> {
        match self {
            SenderResolution::Resolved(id) => Some(id),
            SenderResolution::Shared | SenderResolution::Forwarder | SenderResolution::Unknown => None,
        }
    }
}

/// Normalizes an email `From` header or bare email address to a lowercased
/// `local@domain` address.
///
/// Mirrors Rails `Books::SenderContactResolver.normalize`:
/// 1. Parses the value as an RFC 5322 mail address list (handling display
///    names, quoted commas, escaped quotes, comments, groups, and angle
///    brackets) and takes the first valid address, lower-cased.
/// 2. If structured parsing fails or yields no valid address, falls back to a
///    regex-equivalent scan for `/([A-Z0-9._%+\-]+@[A-Z0-9.\-]+\.[A-Z]{2,})/i`
///    and lower-cases the match.
///
/// Returns `None` when blank or when no valid email address with a real domain
/// TLD (>= 2 ASCII letters) is present.
pub fn normalize_sender_address(raw: &str) -> Option<String> {
    if raw.chars().all(char::is_whitespace) {
        return None;
    }

    if let Some(addr) = parse_first_address_from_list(raw) {
        return Some(addr);
    }

    extract_first_email(raw)
}

/// Parses `raw` as an RFC 5322 address list and returns the first valid
/// lowercased `addr-spec`, or `None` if structured parsing fails.
fn parse_first_address_from_list(raw: &str) -> Option<String> {
    let items = split_address_list(raw)?;
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Handle group syntax `Group Name: addr1, addr2;` by unwrapping the
        // member list after an unquoted colon.
        if let Some(group_members) = unwrap_group_members(trimmed) {
            if let Some(addr) = parse_first_address_from_list(group_members) {
                return Some(addr);
            }
            continue;
        }
        if let Some(addr) = parse_single_mailbox(trimmed) {
            return Some(addr);
        }
    }
    None
}

/// Splits an RFC 5322 address list on top-level commas, respecting double-quoted
/// strings (`"..."`), parenthesized comments (`(...)`), and angle brackets
/// (`<...>`). Returns `None` on unbalanced quotes, comments, or brackets so the
/// caller falls back to regex extraction.
fn split_address_list(raw: &str) -> Option<Vec<&str>> {
    let bytes = raw.as_bytes();
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_quotes = false;
    let mut comment_depth = 0usize;
    let mut in_angles = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'\\' {
                i += 2;
                if i > bytes.len() {
                    return None;
                }
                continue;
            }
            if b == b'"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }

        if comment_depth > 0 {
            if b == b'\\' {
                i += 2;
                if i > bytes.len() {
                    return None;
                }
                continue;
            }
            if b == b'(' {
                comment_depth += 1;
            } else if b == b')' {
                comment_depth -= 1;
            }
            i += 1;
            continue;
        }

        match b {
            b'"' => in_quotes = true,
            b'(' => comment_depth += 1,
            b')' => return None,
            b'<' if !in_angles => in_angles = true,
            b'<' => return None,
            b'>' if in_angles => in_angles = false,
            b'>' => return None,
            b',' if !in_angles => {
                items.push(&raw[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }

    if in_quotes || comment_depth > 0 || in_angles {
        return None;
    }

    items.push(&raw[start..]);
    Some(items)
}

/// If `item` is an RFC 5322 group (`Display Name: members;`), returns the
/// slice between `:` and the optional trailing `;`.
fn unwrap_group_members(item: &str) -> Option<&str> {
    let bytes = item.as_bytes();
    let mut i = 0usize;
    let mut in_quotes = false;
    let mut comment_depth = 0usize;
    let mut in_angles = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }
        if comment_depth > 0 {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'(' {
                comment_depth += 1;
            } else if b == b')' {
                comment_depth -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_quotes = true,
            b'(' => comment_depth += 1,
            b'<' => in_angles = true,
            b'>' => in_angles = false,
            b':' if !in_angles => {
                let after = item[i + 1..].trim();
                let members = after.strip_suffix(';').unwrap_or(after);
                return Some(members);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parses one mailbox entry: either `display-name <addr-spec>` or a bare
/// `addr-spec` (optionally with RFC 5322 comments).
fn parse_single_mailbox(item: &str) -> Option<String> {
    let bytes = item.as_bytes();
    let mut i = 0usize;
    let mut in_quotes = false;
    let mut comment_depth = 0usize;
    let mut angle_range: Option<(usize, usize)> = None;
    let mut open_pos: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_quotes = false;
            }
            i += 1;
            continue;
        }
        if comment_depth > 0 {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'(' {
                comment_depth += 1;
            } else if b == b')' {
                comment_depth -= 1;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_quotes = true,
            b'(' => comment_depth += 1,
            b'<' => {
                if angle_range.is_some() || open_pos.is_some() {
                    return None;
                }
                open_pos = Some(i);
            }
            b'>' => {
                let start = open_pos.take()?;
                angle_range = Some((start + 1, i));
            }
            _ => {}
        }
        i += 1;
    }

    if let Some((start, end)) = angle_range {
        let mut inside = item[start..end].trim();
        // Strip legacy RFC 5322 obs-route prefix (`@host1,@host2:local@domain`).
        if inside.starts_with('@')
            && let Some((_, tail)) = inside.rsplit_once(':')
        {
            inside = tail.trim();
        }
        return validate_addr_spec(inside);
    }

    // Bare addr-spec (strip RFC 5322 comments outside quotes).
    let stripped = strip_comments(item);
    validate_addr_spec(stripped.trim())
}

fn strip_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut in_quotes = false;
    let mut comment_depth = 0usize;

    while let Some(ch) = chars.next() {
        if in_quotes {
            out.push(ch);
            if ch == '\\' {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        if comment_depth > 0 {
            if ch == '\\' {
                let _ = chars.next();
            } else if ch == '(' {
                comment_depth += 1;
            } else if ch == ')' {
                comment_depth -= 1;
            }
            continue;
        }
        match ch {
            '"' => {
                in_quotes = true;
                out.push(ch);
            }
            '(' => {
                comment_depth += 1;
                out.push(' ');
            }
            _ => out.push(ch),
        }
    }
    out
}

fn is_local_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_domain_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

/// Validates a complete `local@domain` string and returns it lowercased.
fn validate_addr_spec(candidate: &str) -> Option<String> {
    if candidate.is_empty() || candidate.len() > MAX_SENDER_ADDRESS_CHARS {
        return None;
    }
    let (local, domain) = candidate.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return None;
    }
    if !local.bytes().all(is_local_char) || !domain.bytes().all(is_domain_char) {
        return None;
    }
    if !is_valid_domain(domain) {
        return None;
    }
    Some(candidate.to_ascii_lowercase())
}

fn is_valid_domain(domain: &str) -> bool {
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return false;
    }
    let Some((domain_body, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    !domain_body.is_empty() && tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Regex-equivalent fallback matching `/([A-Z0-9._%+\-]+@[A-Z0-9.\-]+\.[A-Z]{2,})/i`
/// and lowercasing the first valid match.
fn extract_first_email(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let mut left = i;
            while left > 0 && is_local_char(bytes[left - 1]) {
                left -= 1;
            }
            let mut right = i + 1;
            while right < bytes.len() && is_domain_char(bytes[right]) {
                right += 1;
            }
            // Strip trailing dots (e.g. sentence punctuation after an email).
            while right > i + 1 && bytes[right - 1] == b'.' {
                right -= 1;
            }
            let candidate = &s[left..right];
            if let Some(valid) = validate_addr_spec(candidate) {
                return Some(valid);
            }
        }
        i += 1;
    }
    None
}

/// Pure sender resolution against in-memory vendor candidates and forwarder
/// addresses, mirroring the store-backed `sender_resolution::resolve`.
///
/// Rules:
/// - Invalid/blank `from_header` -> [`SenderResolution::Unknown`]
/// - Address present in `forwarder_addresses` -> [`SenderResolution::Forwarder`]
/// - Matches active (`!archived`) `vendor`/`both` contacts via `email` or
///   learned `sender_addresses`:
///   - 0 matches -> [`SenderResolution::Unknown`]
///   - 1 match -> [`SenderResolution::Resolved`]
///   - 2+ matches -> [`SenderResolution::Shared`]
pub fn resolve_from_candidates(
    from_header: &str,
    candidates: &[VendorCandidate],
    forwarder_addresses: &[String],
) -> SenderResolution {
    let Some(addr) = normalize_sender_address(from_header) else {
        return SenderResolution::Unknown;
    };

    let is_forwarder = forwarder_addresses
        .iter()
        .any(|f| normalize_sender_address(f).as_deref() == Some(addr.as_str()));
    if is_forwarder {
        return SenderResolution::Forwarder;
    }

    let mut matched_id: Option<Uuid> = None;
    for c in candidates {
        if !c.contact_type.is_vendor() || c.archived {
            continue;
        }
        let matches_email = c.email.as_deref().and_then(normalize_sender_address).as_deref() == Some(addr.as_str());
        let matches_learned = c
            .sender_addresses
            .iter()
            .any(|s| normalize_sender_address(s).as_deref() == Some(addr.as_str()));
        if matches_email || matches_learned {
            match matched_id {
                None => matched_id = Some(c.id),
                Some(prev) if prev == c.id => {}
                Some(_) => return SenderResolution::Shared,
            }
        }
    }

    match matched_id {
        Some(id) => SenderResolution::Resolved(id),
        None => SenderResolution::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contact::ContactType;
    use proptest::prelude::*;

    #[test]
    fn normalize_sender_address_table_driven() {
        let cases: &[(&str, Option<&str>)] = &[
            // Bare addresses & casing
            ("orders@northwind.example", Some("orders@northwind.example")),
            ("  Billing@Northwind.EXAMPLE  ", Some("billing@northwind.example")),
            (
                "ap+invoices@sub.northwind-hauling.example",
                Some("ap+invoices@sub.northwind-hauling.example"),
            ),
            // Display names + angle brackets
            (
                "Sam Rivera <Billing@RiverfrontBins.Example>",
                Some("billing@riverfrontbins.example"),
            ),
            ("<BILLING@NORTHWIND.EXAMPLE>", Some("billing@northwind.example")),
            // Quoted commas & escaped quotes in display name
            (
                "\"Doe, Jane\" <Jane.Doe@Northwind.Example>",
                Some("jane.doe@northwind.example"),
            ),
            (
                "\"O\\\"Neill, Pat\" <Pat@Northwind.Example>",
                Some("pat@northwind.example"),
            ),
            // Quoted angle brackets in display name must not trick the parser
            (
                "\"Fake <spoof@wrong.example>\" <real@northwind.example>",
                Some("real@northwind.example"),
            ),
            // Address list: takes the FIRST address (bare or bracketed)
            (
                "first@alpha.example, Second <second@beta.example>",
                Some("first@alpha.example"),
            ),
            (
                "\"Alpha, Inc.\" <ap@alpha.example>, \"Beta\" <ap@beta.example>",
                Some("ap@alpha.example"),
            ),
            // RFC 5322 comments and group syntax
            (
                "billing@northwind.example (Accounts Receivable)",
                Some("billing@northwind.example"),
            ),
            ("(Billing Dept) ap@northwind.example", Some("ap@northwind.example")),
            (
                "Payables: ap@northwind.example, backup@northwind.example;",
                Some("ap@northwind.example"),
            ),
            // Legacy obs-route inside angle brackets
            (
                "<@relay.example:billing@northwind.example>",
                Some("billing@northwind.example"),
            ),
            // Malformed headers fall back to regex extraction
            (
                "\"Unclosed quote <billing@northwind.example>",
                Some("billing@northwind.example"),
            ),
            ("Unclosed bracket <ap@northwind.example", Some("ap@northwind.example")),
            ("Forwarded by ap@northwind.example.", Some("ap@northwind.example")),
            (
                "not an address, Valid <valid@northwind.example>",
                Some("valid@northwind.example"),
            ),
            // Empty, whitespace, garbage, invalid domains
            ("", None),
            ("   \t\n  ", None),
            ("not an address", None),
            ("<>", None),
            ("user@localhost", None),
            ("user@domain.x", None),
            ("user@bad..example", None),
            ("@northwind.example", None),
        ];

        for &(input, expected) in cases {
            assert_eq!(
                normalize_sender_address(input).as_deref(),
                expected,
                "normalize_sender_address({input:?})"
            );
        }
    }

    fn vendor(n: u128, name: &str, email: Option<&str>, learned: &[&str], archived: bool) -> VendorCandidate {
        VendorCandidate {
            id: Uuid::from_u128(n),
            name: name.to_owned(),
            contact_type: ContactType::Vendor,
            email: email.map(str::to_owned),
            sender_addresses: learned.iter().map(|s| (*s).to_owned()).collect(),
            archived,
        }
    }

    #[test]
    fn resolve_from_candidates_distinguishes_resolved_shared_forwarder_and_unknown() {
        let mut customer = vendor(99, "Cedar Retail", Some("cust@cedar.example"), &[], false);
        customer.contact_type = ContactType::Customer;

        let mut dual = vendor(50, "Dual Partner", Some("dual@partner.example"), &[], false);
        dual.contact_type = ContactType::Both;

        let candidates = vec![
            vendor(
                1,
                "Riverfront Bins",
                Some("orders@company.example"),
                &["billing@riverfrontbins.example"],
                false,
            ),
            vendor(2, "Metro Dumpster", Some("shared@company.example"), &[], false),
            vendor(3, "Harbor Hauling", Some("shared@company.example"), &[], false),
            vendor(
                4,
                "Archived Vendor",
                Some("old@archived.example"),
                &["learned@archived.example"],
                true,
            ),
            customer,
            dual,
        ];
        let forwarders = vec![
            "forwarder@company.example".to_owned(),
            "billing@riverfrontbins.example".to_owned(),
        ];

        assert_eq!(
            resolve_from_candidates("orders@company.example", &candidates, &[]),
            SenderResolution::Resolved(Uuid::from_u128(1))
        );
        assert_eq!(
            resolve_from_candidates("Sam Rivera <Billing@RiverfrontBins.Example>", &candidates, &[]),
            SenderResolution::Resolved(Uuid::from_u128(1))
        );
        assert_eq!(
            resolve_from_candidates("dual@partner.example", &candidates, &[]),
            SenderResolution::Resolved(Uuid::from_u128(50))
        );
        assert_eq!(
            resolve_from_candidates("shared@company.example", &candidates, &[]),
            SenderResolution::Shared
        );
        assert_eq!(
            resolve_from_candidates("billing@riverfrontbins.example", &candidates, &forwarders),
            SenderResolution::Forwarder
        );
        assert_eq!(
            resolve_from_candidates("forwarder@company.example", &candidates, &forwarders),
            SenderResolution::Forwarder
        );
        assert_eq!(
            resolve_from_candidates("cust@cedar.example", &candidates, &[]),
            SenderResolution::Unknown
        );
        assert_eq!(
            resolve_from_candidates("old@archived.example", &candidates, &[]),
            SenderResolution::Unknown
        );
        assert_eq!(
            resolve_from_candidates("learned@archived.example", &candidates, &[]),
            SenderResolution::Unknown
        );
        assert_eq!(
            resolve_from_candidates("nobody@unknown.example", &candidates, &[]),
            SenderResolution::Unknown
        );
        assert_eq!(
            resolve_from_candidates("not an email", &candidates, &[]),
            SenderResolution::Unknown
        );
    }

    proptest! {
        #[test]
        fn normalize_sender_address_handles_quoted_commas_and_is_idempotent(
            last in "[A-Za-z]{1,8}",
            first in "[A-Za-z]{1,8}",
            local in "[A-Za-z0-9._+-]{1,12}",
            host in "[A-Za-z0-9]{1,10}",
            tld in "[A-Za-z]{2,5}",
        ) {
            let header = format!("\"{last}, {first}\" <{local}@{host}.{tld}>");
            let normalized = normalize_sender_address(&header);
            let expected = format!("{local}@{host}.{tld}").to_ascii_lowercase();
            prop_assert_eq!(normalized.as_deref(), Some(expected.as_str()));
            if let Some(n) = normalized {
                let renormalized = normalize_sender_address(&n);
                prop_assert_eq!(renormalized.as_deref(), Some(n.as_str()));
            }
        }
    }
}
