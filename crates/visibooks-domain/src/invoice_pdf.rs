//! Pure-Rust customer invoice PDF generator built on `pdf-writer`
//! (`MIT OR Apache-2.0`, AGPL-3.0-only compatible, zero system binaries or
//! headless browsers).
//!
//! Renders US Letter (612 x 792 pt) invoices with:
//! - Company header and `INVOICE` badge
//! - Info block (Invoice #, Issue Date, Due Date, Status)
//! - Bill To (contact name, billing address, email)
//! - Line items table (#, Description, Qty, Unit Price, Amount) with word wrap
//!   and multi-page pagination
//! - Every component of the total (Subtotal, Discount when > 0, Tax with rate
//!   label when > 0, Total, Paid, Balance Due) so numbers always add up on paper
//! - Payment due callout for open posted invoices
//! - Notes section and footer
//!
//! No I/O, no clock, no database. All money formatting uses exact integer
//! arithmetic (`visibooks_domain::mail::format_money`); floats are only used
//! for PDF page geometry coordinates.

use chrono::NaiveDate;
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};
use serde_json::Value;

use crate::Cents;
use crate::invoice::{InvoiceStatus, Quantity};
use crate::mail::format_money;

// US Letter geometry in PDF points (72 pt = 1 inch).
const PAGE_WIDTH: f32 = 612.0;
const PAGE_HEIGHT: f32 = 792.0;
const MARGIN: f32 = 50.0;
const CONTENT_WIDTH: f32 = PAGE_WIDTH - 2.0 * MARGIN; // 512.0 pt
const FOOTER_Y: f32 = 28.0;
const MIN_CONTENT_Y: f32 = 60.0;

const FONT_REGULAR: Name<'static> = Name(b"F1");
const FONT_BOLD: Name<'static> = Name(b"F2");

// Column layout for line items table (sums to CONTENT_WIDTH = 512.0 pt).
const COL_NUM_X: f32 = MARGIN;
const COL_NUM_W: f32 = 28.0;
const COL_DESC_X: f32 = COL_NUM_X + COL_NUM_W + 6.0;
const COL_DESC_W: f32 = 250.0;
const COL_QTY_RIGHT: f32 = COL_DESC_X + COL_DESC_W + 52.0;
const COL_PRICE_RIGHT: f32 = COL_QTY_RIGHT + 88.0;
const COL_AMOUNT_RIGHT: f32 = PAGE_WIDTH - MARGIN;

/// One line item rendered on an invoice PDF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoicePdfLine {
    pub description: String,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
}

/// Complete pure input for rendering a customer invoice PDF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoicePdfInput<'a> {
    pub company_name: &'a str,
    pub invoice_number: Option<&'a str>,
    pub status: InvoiceStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub contact_name: &'a str,
    pub contact_email: Option<&'a str>,
    pub billing_address: &'a Value,
    pub subtotal_cents: Cents,
    pub discount_cents: Cents,
    pub tax_cents: Cents,
    pub tax_rate_label: Option<&'a str>,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub lines: &'a [InvoicePdfLine],
}

/// Formats a contact's JSON `billing_address` object into clean display lines.
///
/// Recognizes standard address keys (`street1`/`line1`/`street`/`address1`,
/// `street2`/`line2`/`address2`, `city`, `state`/`province`/`region`,
/// `postal_code`/`zip`/`postalCode`, `country`, plus `formatted`/`address`),
/// omitting blank values.
pub fn format_billing_address(billing_address: &Value) -> Vec<String> {
    let Some(map) = billing_address.as_object() else {
        return match billing_address.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
            None => Vec::new(),
        };
    };

    let get_first = |keys: &[&str]| -> Option<String> {
        for key in keys {
            if let Some(val) = map.get(*key).and_then(Value::as_str) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
        None
    };

    let mut lines = Vec::new();
    if let Some(s1) = get_first(&["street1", "line1", "street", "address1"]) {
        lines.push(s1);
    }
    if let Some(s2) = get_first(&["street2", "line2", "address2"]) {
        lines.push(s2);
    }

    let city = get_first(&["city"]);
    let state = get_first(&["state", "province", "region"]);
    let postal = get_first(&["postal_code", "zip", "postalCode"]);

    let mut city_line = String::new();
    match (city, state) {
        (Some(c), Some(s)) => {
            city_line.push_str(&c);
            city_line.push_str(", ");
            city_line.push_str(&s);
        }
        (Some(c), None) => city_line.push_str(&c),
        (None, Some(s)) => city_line.push_str(&s),
        (None, None) => {}
    }
    if let Some(p) = postal {
        if !city_line.is_empty() {
            city_line.push(' ');
        }
        city_line.push_str(&p);
    }
    if !city_line.is_empty() {
        lines.push(city_line);
    }

    if let Some(country) = get_first(&["country"]) {
        lines.push(country);
    }

    // Fallback for freeform single-key address objects (e.g. `{"formatted": "..."}`).
    if lines.is_empty()
        && let Some(formatted) = get_first(&["formatted", "address"])
    {
        for l in formatted.lines().map(str::trim).filter(|l| !l.is_empty()) {
            lines.push(l.to_owned());
        }
    }

    lines
}

/// Encodes UTF-8 text into WinAnsiEncoding (Windows-1252) bytes for PDF Type 1
/// standard Helvetica fonts, mapping common typographic characters cleanly.
fn encode_win_ansi(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\u{0020}'..='\u{007E}' => out.push(ch as u8),
            '\u{00A0}'..='\u{00FF}' => out.push(ch as u8),
            '\u{20AC}' => out.push(0x80), // €
            '\u{2018}' => out.push(0x91), // ‘
            '\u{2019}' => out.push(0x92), // ’
            '\u{201C}' => out.push(0x93), // “
            '\u{201D}' => out.push(0x94), // ”
            '\u{2022}' => out.push(0x95), // •
            '\u{2013}' => out.push(0x96), // –
            '\u{2014}' => out.push(0x97), // —
            '\u{2122}' => out.push(0x99), // ™
            '\u{2212}' => out.push(b'-'), // −
            '\t' => out.push(b' '),
            '\r' | '\n' => {}
            _ => out.push(b'?'),
        }
    }
    out
}

/// Approximate Helvetica glyph width in 1/1000 em units (standard AFM widths
/// for common ASCII glyphs, fallback 556) for accurate right-alignment and
/// word wrapping.
fn char_width_em(b: u8, bold: bool) -> f32 {
    let base: f32 = match b {
        b' ' => 278.0,
        b'!' | b'i' | b'l' | b'|' | b'.' | b',' | b':' | b';' | b'\'' => 278.0,
        b'I' | b'j' | b'f' | b't' | b'r' | b'(' | b')' | b'[' | b']' | b'/' | b'-' => 333.0,
        b'"' => 355.0,
        b's' | b'c' | b'v' | b'x' | b'z' | b'k' => 500.0,
        b'0'..=b'9' | b'$' | b'a' | b'b' | b'd' | b'e' | b'g' | b'h' | b'n' | b'o' | b'p' | b'q' | b'u' | b'y' => 556.0,
        b'J' | b'L' | b'F' | b'T' | b'Z' | b'#' | b'+' | b'=' => 584.0,
        b'A' | b'B' | b'E' | b'K' | b'P' | b'S' | b'V' | b'X' | b'Y' | b'&' => 667.0,
        b'C' | b'D' | b'H' | b'N' | b'R' | b'U' => 722.0,
        b'G' | b'O' | b'Q' => 778.0,
        b'M' | b'm' => 833.0,
        b'W' | b'%' => 944.0,
        b'w' => 722.0,
        b'@' => 1015.0,
        0xB7 => 278.0, // ·
        _ => 556.0,
    };
    if bold { base * 1.05 } else { base }
}

fn measure_text_pt(text: &str, font_size: f32, bold: bool) -> f32 {
    let bytes = encode_win_ansi(text);
    let em_sum: f32 = bytes.into_iter().map(|b| char_width_em(b, bold)).sum();
    (em_sum / 1000.0) * font_size
}

/// Word-wraps text into lines that fit within `max_width_pt`, preserving
/// explicit newlines and splitting overlong tokens cleanly.
fn wrap_text(text: &str, font_size: f32, bold: bool, max_width_pt: f32) -> Vec<String> {
    let mut result = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            result.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in trimmed.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_owned()
            } else {
                format!("{current} {word}")
            };
            if measure_text_pt(&candidate, font_size, bold) <= max_width_pt {
                current = candidate;
            } else if !current.is_empty() {
                result.push(current);
                // If single word exceeds max width, chunk it by characters.
                if measure_text_pt(word, font_size, bold) > max_width_pt {
                    let mut chunk = String::new();
                    for ch in word.chars() {
                        let next = format!("{chunk}{ch}");
                        if !chunk.is_empty() && measure_text_pt(&next, font_size, bold) > max_width_pt {
                            result.push(chunk);
                            chunk = ch.to_string();
                        } else {
                            chunk = next;
                        }
                    }
                    current = chunk;
                } else {
                    current = word.to_owned();
                }
            } else {
                let mut chunk = String::new();
                for ch in word.chars() {
                    let next = format!("{chunk}{ch}");
                    if !chunk.is_empty() && measure_text_pt(&next, font_size, bold) > max_width_pt {
                        result.push(chunk);
                        chunk = ch.to_string();
                    } else {
                        chunk = next;
                    }
                }
                current = chunk;
            }
        }
        if !current.is_empty() {
            result.push(current);
        }
    }
    if result.is_empty() {
        result.push(String::new());
    }
    result
}

struct PageBuilder {
    pages: Vec<Content>,
    y: f32,
}

impl PageBuilder {
    fn new() -> Self {
        Self {
            pages: vec![Content::new()],
            y: PAGE_HEIGHT - MARGIN,
        }
    }

    fn current(&mut self) -> &mut Content {
        self.pages.last_mut().expect("at least one page")
    }

    fn new_page(&mut self) {
        self.pages.push(Content::new());
        self.y = PAGE_HEIGHT - MARGIN;
    }

    fn ensure_space(&mut self, needed_pt: f32) -> bool {
        if self.y - needed_pt < MIN_CONTENT_Y {
            self.new_page();
            true
        } else {
            false
        }
    }

    fn draw_text(&mut self, x: f32, y: f32, text: &str, size: f32, bold: bool, gray: f32) {
        let encoded = encode_win_ansi(text);
        let font = if bold { FONT_BOLD } else { FONT_REGULAR };
        let c = self.current();
        c.save_state();
        c.set_fill_gray(gray);
        c.begin_text();
        c.set_font(font, size);
        c.next_line(x, y);
        c.show(Str(&encoded));
        c.end_text();
        c.restore_state();
    }

    fn draw_text_right(&mut self, right_x: f32, y: f32, text: &str, size: f32, bold: bool, gray: f32) {
        let width = measure_text_pt(text, size, bold);
        let x = (right_x - width).max(MARGIN);
        self.draw_text(x, y, text, size, bold, gray);
    }

    fn draw_text_centered(&mut self, center_x: f32, y: f32, text: &str, size: f32, bold: bool, gray: f32) {
        let width = measure_text_pt(text, size, bold);
        let x = (center_x - width / 2.0).max(MARGIN);
        self.draw_text(x, y, text, size, bold, gray);
    }

    fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, gray: f32) {
        let c = self.current();
        c.save_state();
        c.set_fill_gray(gray);
        c.rect(x, y, w, h);
        c.fill_nonzero();
        c.restore_state();
    }

    fn stroke_hline(&mut self, x1: f32, x2: f32, y: f32, width: f32, gray: f32) {
        let c = self.current();
        c.save_state();
        c.set_stroke_gray(gray);
        c.set_line_width(width);
        c.move_to(x1, y);
        c.line_to(x2, y);
        c.stroke();
        c.restore_state();
    }

    fn draw_table_header(&mut self) {
        let header_h = 20.0;
        self.fill_rect(MARGIN, self.y - header_h + 4.0, CONTENT_WIDTH, header_h, 0.94);
        let text_y = self.y - 10.0;
        self.draw_text(COL_NUM_X + 6.0, text_y, "#", 8.5, true, 0.15);
        self.draw_text(COL_DESC_X, text_y, "Description", 8.5, true, 0.15);
        self.draw_text_right(COL_QTY_RIGHT, text_y, "Qty", 8.5, true, 0.15);
        self.draw_text_right(COL_PRICE_RIGHT, text_y, "Unit Price", 8.5, true, 0.15);
        self.draw_text_right(COL_AMOUNT_RIGHT - 4.0, text_y, "Amount", 8.5, true, 0.15);
        self.stroke_hline(MARGIN, PAGE_WIDTH - MARGIN, self.y - header_h + 4.0, 0.75, 0.80);
        self.y -= header_h + 2.0;
    }

    fn finish_pdf(mut self) -> Vec<u8> {
        let total_pages = self.pages.len();
        for (idx, content) in self.pages.iter_mut().enumerate() {
            let footer_text = if total_pages > 1 {
                format!(
                    "Generated by VisiBooks \u{00B7} visibooks.app \u{00B7} Page {} of {}",
                    idx + 1,
                    total_pages
                )
            } else {
                "Generated by VisiBooks \u{00B7} visibooks.app".to_owned()
            };
            let encoded = encode_win_ansi(&footer_text);
            let width = measure_text_pt(&footer_text, 7.5, false);
            let x = ((PAGE_WIDTH - width) / 2.0).max(MARGIN);
            content.save_state();
            content.set_fill_gray(0.55);
            content.begin_text();
            content.set_font(FONT_REGULAR, 7.5);
            content.next_line(x, FOOTER_Y);
            content.show(Str(&encoded));
            content.end_text();
            content.restore_state();
        }

        let mut pdf = Pdf::new();
        let catalog_id = Ref::new(1);
        let page_tree_id = Ref::new(2);
        let font_regular_id = Ref::new(3);
        let font_bold_id = Ref::new(4);

        let mut page_ids = Vec::with_capacity(self.pages.len());
        let mut next_id = 5;
        let mut content_ids = Vec::with_capacity(self.pages.len());
        for _ in 0..self.pages.len() {
            page_ids.push(Ref::new(next_id));
            next_id += 1;
            content_ids.push(Ref::new(next_id));
            next_id += 1;
        }

        pdf.catalog(catalog_id).pages(page_tree_id);
        pdf.pages(page_tree_id)
            .kids(page_ids.iter().copied())
            .count(page_ids.len() as i32);

        pdf.type1_font(font_regular_id)
            .base_font(Name(b"Helvetica"))
            .encoding_predefined(Name(b"WinAnsiEncoding"));
        pdf.type1_font(font_bold_id)
            .base_font(Name(b"Helvetica-Bold"))
            .encoding_predefined(Name(b"WinAnsiEncoding"));

        for ((page_id, content_id), content) in page_ids.into_iter().zip(content_ids).zip(self.pages) {
            let mut page = pdf.page(page_id);
            page.media_box(Rect::new(0.0, 0.0, PAGE_WIDTH, PAGE_HEIGHT));
            page.parent(page_tree_id);
            page.contents(content_id);
            let mut resources = page.resources();
            let mut fonts = resources.fonts();
            fonts.pair(FONT_REGULAR, font_regular_id);
            fonts.pair(FONT_BOLD, font_bold_id);
            fonts.finish();
            resources.finish();
            page.finish();

            pdf.stream(content_id, &content.finish());
        }

        pdf.finish()
    }
}

fn capitalize_status(status: InvoiceStatus) -> &'static str {
    match status {
        InvoiceStatus::Draft => "Draft",
        InvoiceStatus::Posted => "Posted",
        InvoiceStatus::Void => "Void",
    }
}

/// Renders a customer invoice into a valid PDF 1.7 byte buffer.
pub fn render_invoice_pdf(input: &InvoicePdfInput<'_>) -> Vec<u8> {
    let mut doc = PageBuilder::new();

    // 1. Header: Company Name + INVOICE label.
    let company = input.company_name.trim();
    let company_display = if company.is_empty() { "VisiBooks" } else { company };
    doc.draw_text(MARGIN, doc.y - 16.0, company_display, 20.0, true, 0.05);
    doc.y -= 24.0;
    doc.draw_text(MARGIN, doc.y - 8.0, "INVOICE", 10.0, true, 0.42);
    doc.y -= 24.0;

    // 2. Info block: Invoice #, Issue Date, Due Date, Status.
    let invoice_num_display = input
        .invoice_number
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Draft");
    let issue_str = input.issue_date.format("%B %d, %Y").to_string();
    let due_str = input.due_date.format("%B %d, %Y").to_string();
    let status_str = capitalize_status(input.status);

    let info_rows = [
        ("Invoice #", invoice_num_display),
        ("Issue Date", issue_str.as_str()),
        ("Due Date", due_str.as_str()),
        ("Status", status_str),
    ];
    for (label, value) in info_rows {
        doc.draw_text(MARGIN, doc.y - 9.0, label, 9.0, true, 0.25);
        doc.draw_text(MARGIN + 84.0, doc.y - 9.0, value, 9.0, false, 0.10);
        doc.y -= 14.0;
    }
    doc.y -= 12.0;

    // 3. Bill To: Contact Name, Billing Address, Email.
    doc.draw_text(MARGIN, doc.y - 9.0, "Bill To", 9.0, true, 0.42);
    doc.y -= 14.0;

    let contact_name = input.contact_name.trim();
    if !contact_name.is_empty() {
        doc.draw_text(MARGIN, doc.y - 10.0, contact_name, 10.0, true, 0.08);
        doc.y -= 14.0;
    }

    for addr_line in format_billing_address(input.billing_address) {
        for wrapped in wrap_text(&addr_line, 9.0, false, CONTENT_WIDTH * 0.6) {
            doc.draw_text(MARGIN, doc.y - 9.0, &wrapped, 9.0, false, 0.25);
            doc.y -= 12.5;
        }
    }

    if let Some(email) = input.contact_email.map(str::trim).filter(|s| !s.is_empty()) {
        doc.draw_text(MARGIN, doc.y - 9.0, email, 9.0, false, 0.30);
        doc.y -= 13.0;
    }
    doc.y -= 14.0;

    // 4. Line Items Table.
    doc.ensure_space(44.0);
    doc.draw_table_header();

    let row_line_h = 12.5;
    for (idx, line) in input.lines.iter().enumerate() {
        let wrapped_desc = wrap_text(line.description.trim(), 9.0, false, COL_DESC_W);
        let row_h = (wrapped_desc.len() as f32) * row_line_h + 8.0;
        if doc.ensure_space(row_h) {
            doc.draw_table_header();
        }
        let first_baseline = doc.y - 10.5;
        let row_num = (idx + 1).to_string();
        let qty_str = line.quantity.to_string();
        let unit_price_str = format_money(line.unit_price_cents, input.currency);
        let amount_str = format_money(line.amount_cents, input.currency);

        doc.draw_text_centered(COL_NUM_X + COL_NUM_W / 2.0, first_baseline, &row_num, 9.0, false, 0.20);
        for (i, dl) in wrapped_desc.iter().enumerate() {
            doc.draw_text(
                COL_DESC_X,
                first_baseline - (i as f32) * row_line_h,
                dl,
                9.0,
                false,
                0.10,
            );
        }
        doc.draw_text_right(COL_QTY_RIGHT, first_baseline, &qty_str, 9.0, false, 0.15);
        doc.draw_text_right(COL_PRICE_RIGHT, first_baseline, &unit_price_str, 9.0, false, 0.15);
        doc.draw_text_right(COL_AMOUNT_RIGHT - 4.0, first_baseline, &amount_str, 9.0, false, 0.10);

        doc.y -= row_h;
        doc.stroke_hline(MARGIN, PAGE_WIDTH - MARGIN, doc.y + 2.0, 0.5, 0.87);
    }

    doc.y -= 10.0;

    // 5. Totals block: Subtotal, Discount, Tax (with rate label), Total, Paid, Balance Due.
    let mut total_rows: Vec<(String, String, bool, f32)> = Vec::new();
    total_rows.push((
        "Subtotal".to_owned(),
        format_money(input.subtotal_cents, input.currency),
        false,
        9.0,
    ));
    if input.discount_cents.is_positive() {
        total_rows.push((
            "Discount".to_owned(),
            format_money(Cents(-input.discount_cents.0), input.currency),
            false,
            9.0,
        ));
    }
    if !input.tax_cents.is_zero() {
        let tax_label = match input.tax_rate_label.map(str::trim).filter(|s| !s.is_empty()) {
            Some(label) => format!("Tax ({label})"),
            None => "Tax".to_owned(),
        };
        total_rows.push((tax_label, format_money(input.tax_cents, input.currency), false, 9.0));
    }
    total_rows.push((
        "Total".to_owned(),
        format_money(input.total_cents, input.currency),
        true,
        11.0,
    ));

    let paid_rows = [
        ("Paid", format_money(input.amount_paid_cents, input.currency), false),
        (
            "Balance Due",
            format_money(input.balance_due_cents, input.currency),
            true,
        ),
    ];

    let totals_height = (total_rows.len() as f32) * 16.0 + (paid_rows.len() as f32) * 16.0 + 18.0;
    doc.ensure_space(totals_height);

    let label_right_x = COL_AMOUNT_RIGHT - 100.0;
    let value_right_x = COL_AMOUNT_RIGHT - 4.0;

    for (label, value, bold, size) in total_rows {
        let baseline = doc.y - size - 1.0;
        doc.draw_text_right(label_right_x, baseline, &label, size, bold, 0.15);
        doc.draw_text_right(value_right_x, baseline, &value, size, bold, 0.05);
        doc.y -= if bold { 18.0 } else { 15.0 };
    }

    doc.stroke_hline(label_right_x - 80.0, PAGE_WIDTH - MARGIN, doc.y + 3.0, 0.5, 0.80);
    doc.y -= 4.0;

    for (label, value, bold) in paid_rows {
        let baseline = doc.y - 10.0;
        doc.draw_text_right(label_right_x, baseline, label, 9.5, bold, 0.15);
        doc.draw_text_right(value_right_x, baseline, &value, 9.5, bold, 0.05);
        doc.y -= 15.0;
    }

    doc.y -= 14.0;

    // 6. Payment due callout for open posted invoices.
    if input.status == InvoiceStatus::Posted && input.balance_due_cents.is_positive() {
        doc.ensure_space(24.0);
        let callout = format!("Payment due by {due_str}");
        doc.draw_text(MARGIN, doc.y - 10.0, &callout, 10.0, true, 0.10);
        doc.y -= 22.0;
    }

    // 7. Notes section.
    if let Some(notes) = input.notes.map(str::trim).filter(|s| !s.is_empty()) {
        doc.ensure_space(32.0);
        doc.draw_text(MARGIN, doc.y - 9.0, "Notes", 9.0, true, 0.42);
        doc.y -= 14.0;
        for note_line in wrap_text(notes, 9.0, false, CONTENT_WIDTH) {
            doc.ensure_space(14.0);
            if !note_line.is_empty() {
                doc.draw_text(MARGIN, doc.y - 9.0, &note_line, 9.0, false, 0.25);
            }
            doc.y -= 13.0;
        }
    }

    doc.finish_pdf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn extract_pdf_text(bytes: &[u8]) -> String {
        assert!(bytes.starts_with(b"%PDF-"), "expected valid PDF header");
        let doc = lopdf::Document::load_mem(bytes).expect("PDF must parse cleanly with lopdf");
        let page_numbers: Vec<u32> = doc.get_pages().keys().copied().collect();
        assert!(!page_numbers.is_empty(), "PDF must have at least one page");
        doc.extract_text(&page_numbers)
            .expect("lopdf should extract text from generated PDF")
    }

    #[test]
    fn renders_all_total_components_billing_address_lines_and_notes() {
        let addr = json!({
            "street1": "450 Market Street",
            "street2": "Suite 1200",
            "city": "San Francisco",
            "state": "CA",
            "postal_code": "94105",
            "country": "USA"
        });
        let lines = vec![
            InvoicePdfLine {
                description: "Advisory Services".into(),
                quantity: "2.5".parse().unwrap(),
                unit_price_cents: Cents(20_000),
                amount_cents: Cents(50_000),
            },
            InvoicePdfLine {
                description: "Quarterly Audit Package".into(),
                quantity: "1".parse().unwrap(),
                unit_price_cents: Cents(10_000),
                amount_cents: Cents(10_000),
            },
        ];
        // Subtotal = 600.00, Discount = 50.00, Tax (8.875%) = 53.25 -> Total = 603.25
        // Paid = 200.00 -> Balance Due = 403.25
        let pdf = render_invoice_pdf(&InvoicePdfInput {
            company_name: "Northwind Ledger Co",
            invoice_number: Some("INV-00042"),
            status: InvoiceStatus::Posted,
            issue_date: NaiveDate::from_ymd_opt(2026, 2, 1).unwrap(),
            due_date: NaiveDate::from_ymd_opt(2026, 3, 3).unwrap(),
            currency: "USD",
            contact_name: "Harbor Freight Works",
            contact_email: Some("ap@harbor.example.test"),
            billing_address: &addr,
            subtotal_cents: Cents(60_000),
            discount_cents: Cents(5_000),
            tax_cents: Cents(5_325),
            tax_rate_label: Some("8.875%"),
            total_cents: Cents(60_325),
            amount_paid_cents: Cents(20_000),
            balance_due_cents: Cents(40_325),
            notes: Some("Please remit via ACH within 30 days."),
            lines: &lines,
        });

        let text = extract_pdf_text(&pdf);

        // Header & info block.
        assert!(text.contains("Northwind Ledger Co"), "{text}");
        assert!(text.contains("INVOICE"), "{text}");
        assert!(text.contains("INV-00042"), "{text}");
        assert!(text.contains("February 01, 2026"), "{text}");
        assert!(text.contains("March 03, 2026"), "{text}");
        assert!(text.contains("Posted"), "{text}");

        // Bill To with billing address (Don't carry over fix!).
        assert!(text.contains("Bill To"), "{text}");
        assert!(text.contains("Harbor Freight Works"), "{text}");
        assert!(text.contains("450 Market Street"), "{text}");
        assert!(text.contains("Suite 1200"), "{text}");
        assert!(text.contains("San Francisco, CA 94105"), "{text}");
        assert!(text.contains("USA"), "{text}");
        assert!(text.contains("ap@harbor.example.test"), "{text}");

        // Line items.
        assert!(text.contains("Advisory Services"), "{text}");
        assert!(text.contains("2.5"), "{text}");
        assert!(text.contains("$200.00"), "{text}");
        assert!(text.contains("$500.00"), "{text}");
        assert!(text.contains("Quarterly Audit Package"), "{text}");
        assert!(text.contains("$100.00"), "{text}");

        // Every component of the total (Subtotal, Discount, Tax with rate label, Total, Paid, Balance Due).
        assert!(text.contains("Subtotal"), "{text}");
        assert!(text.contains("$600.00"), "{text}");
        assert!(text.contains("Discount"), "{text}");
        assert!(text.contains("-$50.00"), "{text}");
        assert!(text.contains("Tax (8.875%)"), "{text}");
        assert!(text.contains("$53.25"), "{text}");
        assert!(text.contains("Total"), "{text}");
        assert!(text.contains("$603.25"), "{text}");
        assert!(text.contains("Paid"), "{text}");
        assert!(text.contains("$200.00"), "{text}");
        assert!(text.contains("Balance Due"), "{text}");
        assert!(text.contains("$403.25"), "{text}");

        // Due date callout, notes, and footer.
        assert!(text.contains("Payment due by March 03, 2026"), "{text}");
        assert!(text.contains("Notes"), "{text}");
        assert!(text.contains("Please remit via ACH within 30 days."), "{text}");
        assert!(text.contains("Generated by VisiBooks"), "{text}");
    }

    #[test]
    fn renders_draft_and_multipage_invoices_cleanly() {
        let addr = json!({});
        let mut lines = Vec::new();
        for i in 1..=45 {
            lines.push(InvoicePdfLine {
                description: format!("Line item #{i}: extended consulting deliverable with wrap"),
                quantity: Quantity::ONE,
                unit_price_cents: Cents(1_000),
                amount_cents: Cents(1_000),
            });
        }
        let pdf = render_invoice_pdf(&InvoicePdfInput {
            company_name: "MultiPage Corp",
            invoice_number: None,
            status: InvoiceStatus::Draft,
            issue_date: NaiveDate::from_ymd_opt(2026, 4, 1).unwrap(),
            due_date: NaiveDate::from_ymd_opt(2026, 5, 1).unwrap(),
            currency: "USD",
            contact_name: "Big Client",
            contact_email: None,
            billing_address: &addr,
            subtotal_cents: Cents(45_000),
            discount_cents: Cents::ZERO,
            tax_cents: Cents::ZERO,
            tax_rate_label: None,
            total_cents: Cents(45_000),
            amount_paid_cents: Cents::ZERO,
            balance_due_cents: Cents(45_000),
            notes: None,
            lines: &lines,
        });

        let doc = lopdf::Document::load_mem(&pdf).expect("valid multipage PDF");
        let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
        assert!(pages.len() >= 2, "45 lines should span multiple pages");
        let text = doc.extract_text(&pages).unwrap();
        assert!(text.contains("Line item #1:"), "{text}");
        assert!(text.contains("Line item #45:"), "{text}");
        assert!(text.contains("$450.00"), "{text}");
        assert!(text.contains("Page 1 of"), "{text}");
        // Draft does not render "Payment due by ...".
        assert!(!text.contains("Payment due by"), "{text}");
    }

    #[test]
    fn billing_address_formatter_handles_common_key_aliases() {
        assert_eq!(
            format_billing_address(&json!({
                "line1": "10 Oak Ave",
                "city": "Austin",
                "province": "TX",
                "zip": "78701"
            })),
            vec!["10 Oak Ave", "Austin, TX 78701"]
        );
        assert_eq!(format_billing_address(&json!({})), Vec::<String>::new());
        assert_eq!(
            format_billing_address(&json!({"formatted": "Line A\nLine B"})),
            vec!["Line A", "Line B"]
        );
    }
}
