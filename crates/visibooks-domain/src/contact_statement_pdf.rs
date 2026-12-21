//! Pure-Rust contact statement PDF generator built on `pdf-writer`
//! (`MIT OR Apache-2.0`, zero system binaries or headless browsers).
//!
//! Renders US Letter (612 x 792 pt) statements matching `ContactStatementPdf`:
//! - Company header and `STATEMENT OF ACCOUNT` subtitle
//! - Contact summary block (Contact, Period, Currency, Email, Balance Due)
//! - Accounts Receivable section (and Accounts Payable section ONLY when
//!   present on the statement via explicit `include_ap`)
//! - Aging summary (as of `to`) with buckets, counts, gross open items,
//!   unapplied payments/credits, and net balance due
//! - Open items table (as of `to`)
//! - Period activity table (Opening Balance, in-range lines with running
//!   balance, Closing Balance) with multi-page pagination and footer
//!
//! No I/O, no clock, no database. All money formatting uses exact integer
//! arithmetic (`visibooks_domain::mail::format_money`); floats are only used
//! for PDF page geometry coordinates.

use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};

use crate::Cents;
use crate::ar_aging::AgingBucket;
use crate::contact_statement::{ContactStatement, StatementAging, StatementLineEffect, StatementSection};
use crate::mail::format_money;

const PAGE_WIDTH: f32 = 612.0;
const PAGE_HEIGHT: f32 = 792.0;
const MARGIN: f32 = 50.0;
const CONTENT_WIDTH: f32 = PAGE_WIDTH - 2.0 * MARGIN; // 512.0 pt
const FOOTER_Y: f32 = 28.0;
const MIN_CONTENT_Y: f32 = 60.0;

const FONT_REGULAR: Name<'static> = Name(b"F1");
const FONT_BOLD: Name<'static> = Name(b"F2");

fn encode_win_ansi(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\u{0020}'..='\u{007E}' => out.push(ch as u8),
            '\u{00A0}'..='\u{00FF}' => out.push(ch as u8),
            '\u{20AC}' => out.push(0x80),
            '\u{2018}' => out.push(0x91),
            '\u{2019}' => out.push(0x92),
            '\u{201C}' => out.push(0x93),
            '\u{201D}' => out.push(0x94),
            '\u{2022}' => out.push(0x95),
            '\u{2013}' => out.push(0x96),
            '\u{2014}' => out.push(0x97),
            '\u{2122}' => out.push(0x99),
            '\u{2212}' => out.push(b'-'),
            '\t' => out.push(b' '),
            '\r' | '\n' => {}
            _ => out.push(b'?'),
        }
    }
    out
}

fn char_width_em(b: u8, bold: bool) -> f32 {
    let base: f32 = match b {
        b' ' | b'!' | b'i' | b'l' | b'|' | b'.' | b',' | b':' | b';' | b'\'' | 0xB7 => 278.0,
        b'I' | b'j' | b'f' | b't' | b'r' | b'(' | b')' | b'[' | b']' | b'/' | b'-' => 333.0,
        b'"' => 355.0,
        b's' | b'c' | b'v' | b'x' | b'z' | b'k' => 500.0,
        b'0'..=b'9' | b'$' | b'a' | b'b' | b'd' | b'e' | b'g' | b'h' | b'n' | b'o' | b'p' | b'q' | b'u' | b'y' => 556.0,
        b'J' | b'L' | b'F' | b'T' | b'Z' | b'#' | b'+' | b'=' => 584.0,
        b'A' | b'B' | b'E' | b'K' | b'P' | b'S' | b'V' | b'X' | b'Y' | b'&' => 667.0,
        b'C' | b'D' | b'H' | b'N' | b'R' | b'U' | b'w' => 722.0,
        b'G' | b'O' | b'Q' => 778.0,
        b'M' | b'm' => 833.0,
        b'W' | b'%' => 944.0,
        b'@' => 1015.0,
        _ => 556.0,
    };
    if bold { base * 1.05 } else { base }
}

fn measure_text_pt(text: &str, font_size: f32, bold: bool) -> f32 {
    let bytes = encode_win_ansi(text);
    let em_sum: f32 = bytes.into_iter().map(|b| char_width_em(b, bold)).sum();
    (em_sum / 1000.0) * font_size
}

fn truncate_to_width(text: &str, font_size: f32, bold: bool, max_width_pt: f32) -> String {
    if measure_text_pt(text, font_size, bold) <= max_width_pt {
        return text.to_owned();
    }
    let ellipsis = "...";
    let ellipsis_w = measure_text_pt(ellipsis, font_size, bold);
    let mut out = String::new();
    for ch in text.chars() {
        let mut candidate = out.clone();
        candidate.push(ch);
        if measure_text_pt(&candidate, font_size, bold) + ellipsis_w > max_width_pt {
            break;
        }
        out = candidate;
    }
    out.push_str(ellipsis);
    out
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
        let mut content_ids = Vec::with_capacity(self.pages.len());
        let mut next_id = 5;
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

fn humanize_bucket(bucket: AgingBucket) -> &'static str {
    match bucket {
        AgingBucket::Current => "Current",
        AgingBucket::Days1To30 => "1-30",
        AgingBucket::Days31To60 => "31-60",
        AgingBucket::Days61To90 => "61-90",
        AgingBucket::Days91Plus => "91+",
    }
}

fn draw_aging_summary(doc: &mut PageBuilder, aging: &StatementAging, currency: &str) {
    doc.ensure_space(130.0);

    let heading = format!("Aging Summary (as of {})", aging.as_of);
    doc.draw_text(MARGIN, doc.y - 9.0, &heading, 9.0, true, 0.40);
    doc.y -= 15.0;

    let table_w = 290.0;
    let col_count_right = MARGIN + 170.0;
    let col_amt_right = MARGIN + table_w - 6.0;

    let hdr_h = 18.0;
    doc.fill_rect(MARGIN, doc.y - hdr_h + 3.0, table_w, hdr_h, 0.94);
    let ty = doc.y - 10.0;
    doc.draw_text(MARGIN + 6.0, ty, "Bucket", 8.0, true, 0.15);
    doc.draw_text_right(col_count_right, ty, "Open Items", 8.0, true, 0.15);
    doc.draw_text_right(col_amt_right, ty, "Amount", 8.0, true, 0.15);
    doc.stroke_hline(MARGIN, MARGIN + table_w, doc.y - hdr_h + 3.0, 0.6, 0.80);
    doc.y -= hdr_h + 1.0;

    let rows = [
        ("Current", aging.bucket_counts.current, aging.buckets.current),
        ("1-30", aging.bucket_counts.days_1_30, aging.buckets.days_1_30),
        ("31-60", aging.bucket_counts.days_31_60, aging.buckets.days_31_60),
        ("61-90", aging.bucket_counts.days_61_90, aging.buckets.days_61_90),
        ("91+", aging.bucket_counts.days_91_plus, aging.buckets.days_91_plus),
    ];

    for (label, count, amount) in rows {
        let row_h = 16.0;
        let baseline = doc.y - 10.0;
        doc.draw_text(MARGIN + 6.0, baseline, label, 8.5, false, 0.10);
        doc.draw_text_right(col_count_right, baseline, &count.to_string(), 8.5, false, 0.15);
        doc.draw_text_right(
            col_amt_right,
            baseline,
            &format_money(amount, currency),
            8.5,
            false,
            0.10,
        );
        doc.y -= row_h;
        doc.stroke_hline(MARGIN, MARGIN + table_w, doc.y + 3.0, 0.4, 0.88);
    }

    doc.y -= 6.0;
    let summary_line = format!(
        "Net balance due: {}  |  Gross open items: {}  |  Unapplied payments: {}  |  Unapplied credits: {}",
        format_money(aging.net_balance_cents, currency),
        format_money(aging.gross_balance_due_cents, currency),
        format_money(aging.unapplied_payments_cents, currency),
        format_money(aging.unapplied_credit_notes_cents, currency),
    );
    doc.draw_text(MARGIN, doc.y - 8.0, &summary_line, 8.0, false, 0.35);
    doc.y -= 18.0;
}

fn draw_open_items_header(doc: &mut PageBuilder) {
    let hdr_h = 18.0;
    doc.fill_rect(MARGIN, doc.y - hdr_h + 3.0, CONTENT_WIDTH, hdr_h, 0.94);
    let ty = doc.y - 10.0;
    doc.draw_text(MARGIN + 6.0, ty, "Reference", 8.0, true, 0.15);
    doc.draw_text(MARGIN + 130.0, ty, "Issue Date", 8.0, true, 0.15);
    doc.draw_text(MARGIN + 215.0, ty, "Due Date", 8.0, true, 0.15);
    doc.draw_text(MARGIN + 300.0, ty, "Bucket", 8.0, true, 0.15);
    doc.draw_text_right(MARGIN + 405.0, ty, "Days", 8.0, true, 0.15);
    doc.draw_text_right(PAGE_WIDTH - MARGIN - 4.0, ty, "Open Balance", 8.0, true, 0.15);
    doc.stroke_hline(MARGIN, PAGE_WIDTH - MARGIN, doc.y - hdr_h + 3.0, 0.6, 0.80);
    doc.y -= hdr_h + 1.0;
}

fn draw_open_items_table(doc: &mut PageBuilder, aging: &StatementAging, currency: &str, label: &str) {
    if aging.items.is_empty() {
        return;
    }

    doc.ensure_space(48.0);
    let heading = format!("{label} (as of {})", aging.as_of);
    doc.draw_text(MARGIN, doc.y - 9.0, &heading, 9.0, true, 0.40);
    doc.y -= 15.0;

    draw_open_items_header(doc);

    for item in &aging.items {
        let row_h = 16.0;
        if doc.ensure_space(row_h) {
            draw_open_items_header(doc);
        }
        let baseline = doc.y - 10.0;
        let num = item.number.as_deref().unwrap_or("");
        let num_fit = truncate_to_width(num, 8.5, false, 118.0);
        doc.draw_text(MARGIN + 6.0, baseline, &num_fit, 8.5, false, 0.10);
        doc.draw_text(MARGIN + 130.0, baseline, &item.issue_date.to_string(), 8.5, false, 0.15);
        doc.draw_text(MARGIN + 215.0, baseline, &item.due_date.to_string(), 8.5, false, 0.15);
        doc.draw_text(MARGIN + 300.0, baseline, humanize_bucket(item.bucket), 8.5, false, 0.15);
        doc.draw_text_right(
            MARGIN + 405.0,
            baseline,
            &item.days_past_due.to_string(),
            8.5,
            false,
            0.15,
        );
        doc.draw_text_right(
            PAGE_WIDTH - MARGIN - 4.0,
            baseline,
            &format_money(item.balance_due_cents, currency),
            8.5,
            false,
            0.10,
        );
        doc.y -= row_h;
        doc.stroke_hline(MARGIN, PAGE_WIDTH - MARGIN, doc.y + 3.0, 0.4, 0.88);
    }

    doc.y -= 12.0;
}

fn draw_activity_header(doc: &mut PageBuilder) {
    let hdr_h = 18.0;
    doc.fill_rect(MARGIN, doc.y - hdr_h + 3.0, CONTENT_WIDTH, hdr_h, 0.94);
    let ty = doc.y - 10.0;
    doc.draw_text(MARGIN + 6.0, ty, "Date", 8.0, true, 0.15);
    doc.draw_text(MARGIN + 76.0, ty, "Type", 8.0, true, 0.15);
    doc.draw_text(MARGIN + 184.0, ty, "Reference", 8.0, true, 0.15);
    doc.draw_text_right(MARGIN + 414.0, ty, "Amount", 8.0, true, 0.15);
    doc.draw_text_right(PAGE_WIDTH - MARGIN - 4.0, ty, "Balance", 8.0, true, 0.15);
    doc.stroke_hline(MARGIN, PAGE_WIDTH - MARGIN, doc.y - hdr_h + 3.0, 0.6, 0.80);
    doc.y -= hdr_h + 1.0;
}

fn draw_activity_table(doc: &mut PageBuilder, section: &StatementSection, currency: &str) {
    doc.ensure_space(64.0);
    doc.draw_text(MARGIN, doc.y - 9.0, "Period Activity", 9.0, true, 0.40);
    doc.y -= 15.0;

    draw_activity_header(doc);

    // Opening Balance row
    let row_h = 17.0;
    doc.fill_rect(MARGIN, doc.y - row_h + 3.0, CONTENT_WIDTH, row_h, 0.97);
    let baseline = doc.y - 10.5;
    doc.draw_text(MARGIN + 184.0, baseline, "Opening Balance", 8.5, true, 0.10);
    doc.draw_text_right(
        PAGE_WIDTH - MARGIN - 4.0,
        baseline,
        &format_money(section.opening_balance_cents, currency),
        8.5,
        true,
        0.05,
    );
    doc.y -= row_h;
    doc.stroke_hline(MARGIN, PAGE_WIDTH - MARGIN, doc.y + 3.0, 0.4, 0.85);

    // Activity lines
    for line in &section.lines {
        if doc.ensure_space(row_h) {
            draw_activity_header(doc);
        }
        let baseline = doc.y - 10.5;
        let type_label = truncate_to_width(line.line_type.display_label(), 8.5, false, 102.0);
        let ref_text = if !line.description.trim().is_empty() {
            line.description.as_str()
        } else {
            line.number.as_deref().unwrap_or("")
        };
        let ref_fit = truncate_to_width(ref_text, 8.5, false, 140.0);
        let amount_str = match line.effect {
            StatementLineEffect::Increase => format_money(line.amount_cents, currency),
            StatementLineEffect::Decrease => format!("({})", format_money(line.amount_cents, currency)),
        };

        doc.draw_text(MARGIN + 6.0, baseline, &line.date.to_string(), 8.5, false, 0.15);
        doc.draw_text(MARGIN + 76.0, baseline, &type_label, 8.5, false, 0.15);
        doc.draw_text(MARGIN + 184.0, baseline, &ref_fit, 8.5, false, 0.10);
        doc.draw_text_right(MARGIN + 414.0, baseline, &amount_str, 8.5, false, 0.10);
        doc.draw_text_right(
            PAGE_WIDTH - MARGIN - 4.0,
            baseline,
            &format_money(line.running_balance_cents, currency),
            8.5,
            false,
            0.10,
        );
        doc.y -= row_h;
        doc.stroke_hline(MARGIN, PAGE_WIDTH - MARGIN, doc.y + 3.0, 0.4, 0.88);
    }

    // Closing Balance row
    if doc.ensure_space(row_h) {
        draw_activity_header(doc);
    }
    doc.fill_rect(MARGIN, doc.y - row_h + 3.0, CONTENT_WIDTH, row_h, 0.97);
    let baseline = doc.y - 10.5;
    doc.draw_text(MARGIN + 184.0, baseline, "Closing Balance", 8.5, true, 0.10);
    doc.draw_text_right(
        PAGE_WIDTH - MARGIN - 4.0,
        baseline,
        &format_money(section.closing_balance_cents, currency),
        8.5,
        true,
        0.05,
    );
    doc.y -= row_h + 14.0;
}

fn draw_section(
    doc: &mut PageBuilder,
    title: &str,
    open_items_label: &str,
    section: &StatementSection,
    currency: &str,
) {
    doc.ensure_space(50.0);
    doc.draw_text(MARGIN, doc.y - 12.0, title, 12.0, true, 0.05);
    doc.y -= 22.0;

    draw_aging_summary(doc, &section.aging, currency);
    draw_open_items_table(doc, &section.aging, currency, open_items_label);
    draw_activity_table(doc, section, currency);
}

/// Renders a [`ContactStatement`] into a valid PDF 1.7 byte buffer.
pub fn render_contact_statement_pdf(statement: &ContactStatement, company_name: &str) -> Vec<u8> {
    let mut doc = PageBuilder::new();
    let start_y = doc.y;

    // 1. Header: left (Company + STATEMENT OF ACCOUNT), right (Contact, Period, Currency, Email, Balance Due).
    let company = company_name.trim();
    let company_display = if company.is_empty() { "VisiBooks" } else { company };
    doc.draw_text(MARGIN, start_y - 16.0, company_display, 20.0, true, 0.05);
    doc.draw_text(MARGIN, start_y - 34.0, "STATEMENT OF ACCOUNT", 10.0, true, 0.42);

    let meta_label_x = MARGIN + 275.0;
    let meta_val_right = PAGE_WIDTH - MARGIN;
    let period_str = format!("{} to {}", statement.from, statement.to);
    let balance_str = format_money(statement.balance_due_cents, &statement.currency);

    let mut meta_rows: Vec<(&str, String)> = vec![
        ("Contact", statement.contact.name.clone()),
        ("Period", period_str),
        ("Currency", statement.currency.clone()),
        ("Balance Due", balance_str),
    ];
    if let Some(email) = statement
        .contact
        .email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        meta_rows.push(("Email", email.to_owned()));
    }

    let mut meta_y = start_y - 10.0;
    for (label, value) in &meta_rows {
        let is_balance = *label == "Balance Due";
        doc.draw_text(meta_label_x, meta_y, label, 9.0, true, 0.25);
        let fit = truncate_to_width(value, 9.0, is_balance, meta_val_right - (meta_label_x + 68.0));
        doc.draw_text_right(meta_val_right, meta_y, &fit, 9.0, is_balance, 0.08);
        meta_y -= 13.5;
    }

    doc.y = meta_y.min(start_y - 52.0) - 12.0;
    doc.stroke_hline(MARGIN, PAGE_WIDTH - MARGIN, doc.y + 4.0, 0.75, 0.82);
    doc.y -= 12.0;

    // 2. AR section.
    if let Some(ar) = &statement.ar {
        draw_section(
            &mut doc,
            "Accounts Receivable",
            "Open Invoices",
            ar,
            &statement.currency,
        );
    }

    // 3. AP section (only when explicitly requested via `include_ap`).
    if let Some(ap) = &statement.ap {
        draw_section(&mut doc, "Accounts Payable", "Open Bills", ap, &statement.currency);
    }

    // If neither section exists (e.g. vendor with include_ap = false), show zero balance summary.
    if statement.ar.is_none() && statement.ap.is_none() {
        doc.draw_text(
            MARGIN,
            doc.y - 10.0,
            &format!(
                "No statement activity for this contact ({} to {}). Balance Due: {}",
                statement.from,
                statement.to,
                format_money(Cents::ZERO, &statement.currency)
            ),
            9.5,
            false,
            0.30,
        );
    }

    doc.finish_pdf()
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use uuid::Uuid;

    use super::*;
    use crate::ar_aging::{ArAgingInvoice, ArAgingPayment, ArAgingPaymentApplication};
    use crate::contact::ContactType;
    use crate::contact_statement::{ContactStatementInput, StatementContact, compute_contact_statement};
    use crate::invoice::InvoiceStatus;
    use crate::payment::{ApplicationStatus, PaymentStatus};

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn renders_statement_pdf_with_aging_open_items_and_activity() {
        let cid = Uuid::from_u128(1);
        let inv_id = Uuid::from_u128(10);
        let pmt_id = Uuid::from_u128(20);
        let invoices = vec![ArAgingInvoice {
            id: inv_id,
            contact_id: cid,
            contact_name: "Rose Day LA".into(),
            invoice_number: Some("INV-00042".into()),
            status: InvoiceStatus::Posted,
            issue_date: d(2026, 2, 1),
            due_date: d(2026, 2, 15),
            currency: "USD".into(),
            total_cents: Cents(100_000),
            journal_entry_id: None,
        }];
        let payments = vec![ArAgingPayment {
            id: pmt_id,
            contact_id: cid,
            contact_name: "Rose Day LA".into(),
            currency: "USD".into(),
            received_on: d(2026, 2, 20),
            amount_cents: Cents(40_000),
            status: PaymentStatus::Confirmed,
            payment_reference: Some("ACH-77".into()),
            journal_entry_id: None,
        }];
        let apps = vec![ArAgingPaymentApplication {
            id: Uuid::from_u128(30),
            payment_id: pmt_id,
            invoice_id: inv_id,
            amount_cents: Cents(30_000),
            applied_on: d(2026, 2, 20),
            status: ApplicationStatus::Active,
        }];

        let stmt = compute_contact_statement(&ContactStatementInput {
            contact: StatementContact {
                id: cid,
                name: "Rose Day LA".into(),
                email: Some("ap@roseday.test".into()),
                contact_type: ContactType::Customer,
            },
            from: Some(d(2026, 2, 1)),
            to: d(2026, 2, 28),
            currency: "USD",
            include_ap: false,
            invoices: &invoices,
            payment_applications: &apps,
            payments: &payments,
            credit_notes: &[],
            credit_note_applications: &[],
            bills: &[],
            vendor_payments: &[],
            bill_applications: &[],
            debit_notes: &[],
            debit_note_applications: &[],
        })
        .unwrap();

        let bytes = render_contact_statement_pdf(&stmt, "Northwind LLC");
        assert!(bytes.starts_with(b"%PDF-"));
        let doc = lopdf::Document::load_mem(&bytes).expect("valid PDF");
        let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
        let text = doc.extract_text(&pages).expect("extract text");

        assert!(text.contains("Northwind LLC"), "{text}");
        assert!(text.contains("STATEMENT OF ACCOUNT"), "{text}");
        assert!(text.contains("Rose Day LA"), "{text}");
        assert!(text.contains("ap@roseday.test"), "{text}");
        assert!(text.contains("Accounts Receivable"), "{text}");
        assert!(!text.contains("Accounts Payable"), "{text}");
        assert!(text.contains("Aging Summary (as of 2026-02-28)"), "{text}");
        assert!(text.contains("Open Invoices (as of 2026-02-28)"), "{text}");
        assert!(text.contains("INV-00042"), "{text}");
        assert!(text.contains("Opening Balance"), "{text}");
        assert!(text.contains("Closing Balance"), "{text}");
        assert!(text.contains("$600.00"), "{text}");
        assert!(text.contains("Unapplied Payment"), "{text}");
        assert!(text.contains("Generated by VisiBooks"), "{text}");
    }
}
