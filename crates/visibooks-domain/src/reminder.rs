//! Pure invoice reminder policy, scheduling, suppression, and email rendering
//! rules (issue #79).
//!
//! No I/O, no clock, no database. Uses the single `{{ variable }}` template
//! engine ([`crate::mail::render_merge_template`]) shared with statements,
//! renders both `subject_template` and `body_template`, derives the email
//! heading from actual timing relative to `due_date` (except `final_notice`),
//! and formats all monetary values from integer [`Cents`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::{Duration, NaiveDate};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::invoice::InvoiceStatus;
use crate::mail::{
    HEADER_INVOICE_ID, HEADER_SES_CONFIGURATION_SET, InvoiceEmailConfig, escape_html, format_books_from, format_money,
    invoice_pdf_filename, render_merge_template, sanitize_header_display_name,
};

pub const MAX_POLICY_NAME_CHARS: usize = 200;
pub const MAX_SUBJECT_TEMPLATE_CHARS: usize = 500;
pub const MAX_BODY_TEMPLATE_CHARS: usize = 10_000;
pub const MIN_OFFSET_DAYS: i32 = -3_650;
pub const MAX_OFFSET_DAYS: i32 = 3_650;
pub const MAX_STEPS_PER_POLICY: usize = 50;

/// Validity window for signed public pause-reminder links (90 days).
pub const PAUSE_REMINDERS_TTL_DAYS: i64 = 90;

/// Severity level of a reminder policy step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderSeverity {
    #[default]
    Friendly,
    Firm,
    Urgent,
    FinalNotice,
}

impl ReminderSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReminderSeverity::Friendly => "friendly",
            ReminderSeverity::Firm => "firm",
            ReminderSeverity::Urgent => "urgent",
            ReminderSeverity::FinalNotice => "final_notice",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "friendly" => ReminderSeverity::Friendly,
            "firm" => ReminderSeverity::Firm,
            "urgent" => ReminderSeverity::Urgent,
            "final_notice" => ReminderSeverity::FinalNotice,
            _ => return None,
        })
    }

    /// Maps Rails `Books::ReminderStep.severities` integer enum values:
    /// `{ friendly: 0, firm: 1, urgent: 2, final_notice: 3 }`.
    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        Some(match v {
            0 => ReminderSeverity::Friendly,
            1 => ReminderSeverity::Firm,
            2 => ReminderSeverity::Urgent,
            3 => ReminderSeverity::FinalNotice,
            _ => return None,
        })
    }

    /// Whether the email includes the "If you've already sent payment, please
    /// disregard this reminder." notice (`friendly` and `firm` only).
    pub const fn show_disregard_if_paid(self) -> bool {
        matches!(self, ReminderSeverity::Friendly | ReminderSeverity::Firm)
    }
}

impl fmt::Display for ReminderSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReminderSeverity {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "reminder_severity",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle status of an `invoice_reminders` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderStatus {
    #[default]
    Pending,
    Sent,
    Skipped,
    Suppressed,
}

impl ReminderStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            ReminderStatus::Pending => "pending",
            ReminderStatus::Sent => "sent",
            ReminderStatus::Skipped => "skipped",
            ReminderStatus::Suppressed => "suppressed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => ReminderStatus::Pending,
            "sent" => ReminderStatus::Sent,
            "skipped" => ReminderStatus::Skipped,
            "suppressed" => ReminderStatus::Suppressed,
            _ => return None,
        })
    }

    /// Maps Rails `Books::InvoiceReminder.statuses` integer enum values:
    /// `{ pending: 0, sent: 1, skipped: 2, suppressed: 3 }`.
    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        Some(match v {
            0 => ReminderStatus::Pending,
            1 => ReminderStatus::Sent,
            2 => ReminderStatus::Skipped,
            3 => ReminderStatus::Suppressed,
            _ => return None,
        })
    }

    pub const fn is_pending(self) -> bool {
        matches!(self, ReminderStatus::Pending)
    }
}

impl fmt::Display for ReminderStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReminderStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "reminder_status",
            value: s.to_owned(),
        })
    }
}

/// Validation errors for reminder policies and steps.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReminderValidationError {
    #[error("name is required")]
    EmptyName,
    #[error("name must be at most {MAX_POLICY_NAME_CHARS} characters")]
    NameTooLong,
    #[error("too many reminder steps (maximum {MAX_STEPS_PER_POLICY})")]
    TooManySteps,
    #[error("step position must be >= 0")]
    NegativePosition,
    #[error("duplicate step position {0} within policy")]
    DuplicatePosition(i32),
    #[error("offset_days must be between {MIN_OFFSET_DAYS} and {MAX_OFFSET_DAYS}")]
    OffsetOutOfRange,
    #[error("subject_template is required")]
    EmptySubjectTemplate,
    #[error("subject_template must be at most {MAX_SUBJECT_TEMPLATE_CHARS} characters")]
    SubjectTemplateTooLong,
    #[error("body_template must be at most {MAX_BODY_TEMPLATE_CHARS} characters")]
    BodyTemplateTooLong,
}

pub fn normalize_policy_name(raw: &str) -> Result<String, ReminderValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ReminderValidationError::EmptyName);
    }
    if trimmed.chars().count() > MAX_POLICY_NAME_CHARS {
        return Err(ReminderValidationError::NameTooLong);
    }
    Ok(trimmed.to_owned())
}

pub fn validate_step_position(position: i32) -> Result<i32, ReminderValidationError> {
    if position < 0 {
        return Err(ReminderValidationError::NegativePosition);
    }
    Ok(position)
}

pub fn validate_offset_days(offset_days: i32) -> Result<i32, ReminderValidationError> {
    if !(MIN_OFFSET_DAYS..=MAX_OFFSET_DAYS).contains(&offset_days) {
        return Err(ReminderValidationError::OffsetOutOfRange);
    }
    Ok(offset_days)
}

pub fn normalize_subject_template(raw: &str) -> Result<String, ReminderValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ReminderValidationError::EmptySubjectTemplate);
    }
    if trimmed.chars().count() > MAX_SUBJECT_TEMPLATE_CHARS {
        return Err(ReminderValidationError::SubjectTemplateTooLong);
    }
    Ok(trimmed.to_owned())
}

pub fn normalize_body_template(raw: Option<&str>) -> Result<Option<String>, ReminderValidationError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_BODY_TEMPLATE_CHARS {
        return Err(ReminderValidationError::BodyTemplateTooLong);
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn validate_unique_step_positions(positions: &[i32]) -> Result<(), ReminderValidationError> {
    if positions.len() > MAX_STEPS_PER_POLICY {
        return Err(ReminderValidationError::TooManySteps);
    }
    let mut seen = HashSet::with_capacity(positions.len());
    for &pos in positions {
        validate_step_position(pos)?;
        if !seen.insert(pos) {
            return Err(ReminderValidationError::DuplicatePosition(pos));
        }
    }
    Ok(())
}

/// Computes the scheduled date for a reminder step relative to `due_date`.
/// Negative `offset_days` schedules before the due date; positive schedules
/// after.
pub fn scheduled_date_for(due_date: NaiveDate, offset_days: i32) -> NaiveDate {
    due_date + Duration::days(i64::from(offset_days))
}

/// Evaluates whether a pending due reminder should be suppressed based on the
/// current invoice state, returning the stable suppression reason code.
pub fn suppression_reason(
    status: InvoiceStatus,
    balance_due_cents: Cents,
    reminders_paused: bool,
) -> Option<&'static str> {
    if status == InvoiceStatus::Void {
        return Some("voided");
    }
    if status != InvoiceStatus::Posted {
        return Some("not_posted");
    }
    if balance_due_cents <= Cents::ZERO {
        return Some("paid_in_full");
    }
    if reminders_paused {
        return Some("manually_paused");
    }
    None
}

/// Actual timing classification of a reminder relative to the invoice's due
/// date on `as_of`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderTiming {
    BeforeDue,
    DueToday,
    Overdue,
    FinalNotice,
}

/// Derives the reminder timing from the actual date relationship (`due_date`
/// vs `as_of`), reserving `FinalNotice` for steps with severity `final_notice`.
///
/// Unlike legacy Rails (where `firm` always produced "Invoice Due Today" even
/// when sent overdue or before due), heading and default copy always agree
/// with the real due date.
pub fn reminder_timing(severity: ReminderSeverity, due_date: NaiveDate, as_of: NaiveDate) -> ReminderTiming {
    if severity == ReminderSeverity::FinalNotice {
        return ReminderTiming::FinalNotice;
    }
    let days_until = (due_date - as_of).num_days();
    if days_until > 0 {
        ReminderTiming::BeforeDue
    } else if days_until == 0 {
        ReminderTiming::DueToday
    } else {
        ReminderTiming::Overdue
    }
}

/// Human-readable email heading derived from actual timing (and `final_notice`
/// severity).
pub fn reminder_heading(severity: ReminderSeverity, due_date: NaiveDate, as_of: NaiveDate) -> &'static str {
    match reminder_timing(severity, due_date, as_of) {
        ReminderTiming::BeforeDue => "Upcoming Invoice Reminder",
        ReminderTiming::DueToday => "Invoice Due Today",
        ReminderTiming::Overdue => "Overdue Notice",
        ReminderTiming::FinalNotice => "Final Notice",
    }
}

/// Builds the merge-variable dictionary for reminder subject & body templates
/// using the single `{{ name }}` template syntax shared with statements.
pub fn reminder_merge_values(
    invoice_number: &str,
    contact_name: &str,
    due_date: NaiveDate,
    balance_due_cents: Cents,
    currency: &str,
    owner_name: &str,
    as_of: NaiveDate,
) -> HashMap<&'static str, String> {
    let days_until = (due_date - as_of).num_days();
    let mut vals = HashMap::with_capacity(7);
    vals.insert("invoice_number", invoice_number.trim().to_owned());
    vals.insert("contact_name", contact_name.trim().to_owned());
    vals.insert("due_date", due_date.format("%B %d, %Y").to_string());
    vals.insert("balance_due", format_money(balance_due_cents, currency));
    vals.insert("days_until_due", days_until.max(0).to_string());
    vals.insert("days_overdue", (-days_until).max(0).to_string());
    vals.insert("owner_name", owner_name.trim().to_owned());
    vals
}

/// Input data required to render an `invoice_reminder` email (pure, no I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceReminderEmailInput<'a> {
    pub company_name: &'a str,
    pub invoice_id: Uuid,
    pub invoice_number: &'a str,
    pub contact_name: &'a str,
    pub due_date: NaiveDate,
    pub as_of: NaiveDate,
    pub currency: &'a str,
    pub balance_due_cents: Cents,
    pub amount_paid_cents: Cents,
    pub payment_token: Option<&'a str>,
    pub pause_url: &'a str,
    pub severity: ReminderSeverity,
    pub subject_template: &'a str,
    pub body_template: Option<&'a str>,
}

/// Rendered invoice reminder email ready for `email_outbox` / `Mailer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedInvoiceReminderEmail {
    pub from: String,
    pub to: Vec<String>,
    pub subject: String,
    pub heading: &'static str,
    pub rendered_body: String,
    pub text_body: String,
    pub html_body: String,
    pub headers: BTreeMap<String, String>,
    pub invoice_url: String,
    pub pay_url: Option<String>,
    pub pause_url: String,
    pub attachment_filename: String,
    pub show_disregard: bool,
}

fn default_lead_text(timing: ReminderTiming, company: &str) -> String {
    match timing {
        ReminderTiming::BeforeDue => {
            format!("This is a friendly reminder that the following invoice from {company} is coming due soon.")
        }
        ReminderTiming::DueToday => {
            format!("The following invoice from {company} is due today.")
        }
        ReminderTiming::Overdue => {
            format!(
                "The following invoice from {company} is past due. Please arrange payment at your earliest convenience."
            )
        }
        ReminderTiming::FinalNotice => {
            format!(
                "This is a final notice regarding the following overdue invoice from {company}. Please arrange payment immediately."
            )
        }
    }
}

/// Renders an invoice reminder email (subject and body via
/// [`render_merge_template`], heading from actual timing, "disregard if paid"
/// line for `friendly` and `firm`, public view/pay links, signed 90-day pause
/// link, SES tracking headers, and PDF attachment filename).
pub fn build_invoice_reminder_email(
    input: &InvoiceReminderEmailInput<'_>,
    cfg: &InvoiceEmailConfig<'_>,
    recipients: Vec<String>,
) -> RenderedInvoiceReminderEmail {
    let company = input.company_name.trim();
    let contact = input.contact_name.trim();
    let number = input.invoice_number.trim();
    let due_date_str = input.due_date.format("%B %d, %Y").to_string();
    let balance_str = format_money(input.balance_due_cents, input.currency);
    let paid_str = format_money(input.amount_paid_cents, input.currency);

    let timing = reminder_timing(input.severity, input.due_date, input.as_of);
    let heading = reminder_heading(input.severity, input.due_date, input.as_of);
    let show_disregard = input.severity.show_disregard_if_paid();

    let merge_values = reminder_merge_values(
        number,
        contact,
        input.due_date,
        input.balance_due_cents,
        input.currency,
        company,
        input.as_of,
    );

    let subject = sanitize_header_display_name(&render_merge_template(input.subject_template, &merge_values));

    let custom_body = input
        .body_template
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|tpl| render_merge_template(tpl, &merge_values));
    let rendered_body = custom_body
        .clone()
        .unwrap_or_else(|| default_lead_text(timing, company));

    let public_origin = cfg.public_origin.trim().trim_end_matches('/');
    let app_origin = cfg.app_origin.trim().trim_end_matches('/');
    let (invoice_url, pay_url) = match input.payment_token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(token) => (
            format!("{public_origin}/public/invoices/{token}/view"),
            Some(format!("{public_origin}/public/pay/{token}")),
        ),
        None => (format!("{app_origin}/invoices/{}", input.invoice_id), None),
    };

    let from = format_books_from(company, cfg.from_email);

    let mut headers = BTreeMap::new();
    headers.insert(HEADER_INVOICE_ID.to_owned(), input.invoice_id.to_string());
    if let Some(cfg_set) = cfg.ses_configuration_set.map(str::trim).filter(|s| !s.is_empty()) {
        headers.insert(HEADER_SES_CONFIGURATION_SET.to_owned(), cfg_set.to_owned());
    }

    // ── Plain-text body ───────────────────────────────────────────────────────
    let mut text = String::new();
    text.push_str(&format!("{heading}\n\n"));
    if custom_body.is_some() {
        text.push_str(&rendered_body);
        text.push_str("\n\n");
    } else {
        text.push_str(&format!("Hi {contact},\n\n"));
        text.push_str(&rendered_body);
        text.push_str("\n\n");
    }
    text.push_str(&format!("  Invoice:     {number}\n"));
    text.push_str(&format!("  Due Date:    {due_date_str}\n"));
    text.push_str(&format!("  Balance Due: {balance_str}\n"));
    if input.amount_paid_cents.is_positive() {
        text.push_str(&format!("  Amount Paid: {paid_str}\n"));
    }
    text.push('\n');
    if let Some(ref pay) = pay_url {
        text.push_str(&format!("Pay Now: {pay}\n"));
    }
    text.push_str(&format!("View Invoice: {invoice_url}\n"));
    if show_disregard {
        text.push_str("\nIf you've already sent payment, please disregard this reminder.\n");
    }
    text.push_str(&format!("\nStop reminders for this invoice: {}\n\n", input.pause_url));
    text.push_str(&format!("--\nSent via VisiBooks on behalf of {company}.\n"));

    // ── HTML body ─────────────────────────────────────────────────────────────
    let esc_heading = escape_html(heading);
    let esc_company = escape_html(company);
    let esc_contact = escape_html(contact);
    let esc_number = escape_html(number);
    let esc_due = escape_html(&due_date_str);
    let esc_balance = escape_html(&balance_str);
    let esc_invoice_url = escape_html(&invoice_url);
    let esc_pause_url = escape_html(input.pause_url);

    let lead_html = if let Some(ref body_str) = custom_body {
        let escaped_lines = escape_html(body_str).replace('\n', "<br>");
        format!("<p>{escaped_lines}</p>")
    } else {
        format!("<p>Hi {esc_contact},</p><p>{}</p>", escape_html(&rendered_body))
    };

    let paid_row_html = if input.amount_paid_cents.is_positive() {
        format!(
            "<tr><td>Amount Paid</td><td style=\"text-align:right;\">{}</td></tr>",
            escape_html(&paid_str)
        )
    } else {
        String::new()
    };

    let pay_html = match pay_url {
        Some(ref url) => format!("<p><a href=\"{}\">Pay Now</a></p>", escape_html(url)),
        None => String::new(),
    };

    let disregard_html = if show_disregard {
        "<p>If you&#39;ve already sent payment, please disregard this reminder.</p>"
    } else {
        ""
    };

    let html_body = format!(
        "<h1>{esc_heading}</h1>\
         {lead_html}\
         <table>\
         <tr><td>Invoice</td><td style=\"text-align:right;\">{esc_number}</td></tr>\
         <tr><td>Due Date</td><td style=\"text-align:right;\">{esc_due}</td></tr>\
         <tr><td>Balance Due</td><td style=\"text-align:right;\">{esc_balance}</td></tr>\
         {paid_row_html}\
         </table>\
         {pay_html}\
         <p><a href=\"{esc_invoice_url}\">View Invoice</a></p>\
         {disregard_html}\
         <p><a href=\"{esc_pause_url}\">Stop reminders for this invoice</a></p>\
         <p>Sent via VisiBooks on behalf of {esc_company}.</p>"
    );

    RenderedInvoiceReminderEmail {
        from,
        to: recipients,
        subject,
        heading,
        rendered_body,
        text_body: text,
        html_body,
        headers,
        invoice_url,
        pay_url,
        pause_url: input.pause_url.to_owned(),
        attachment_filename: invoice_pdf_filename(input.invoice_id, Some(number)),
        show_disregard,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn severity_and_status_round_trip_and_rails_enum() {
        for (idx, sev) in [
            ReminderSeverity::Friendly,
            ReminderSeverity::Firm,
            ReminderSeverity::Urgent,
            ReminderSeverity::FinalNotice,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(ReminderSeverity::from_rails_enum(idx as i32), Some(sev));
            assert_eq!(ReminderSeverity::parse(sev.as_str()), Some(sev));
            assert_eq!(sev.to_string().parse::<ReminderSeverity>().unwrap(), sev);
        }
        assert_eq!(ReminderSeverity::from_rails_enum(99), None);

        for (idx, status) in [
            ReminderStatus::Pending,
            ReminderStatus::Sent,
            ReminderStatus::Skipped,
            ReminderStatus::Suppressed,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(ReminderStatus::from_rails_enum(idx as i32), Some(status));
            assert_eq!(ReminderStatus::parse(status.as_str()), Some(status));
            assert_eq!(status.to_string().parse::<ReminderStatus>().unwrap(), status);
        }
        assert_eq!(ReminderStatus::from_rails_enum(-1), None);
    }

    #[test]
    fn suppression_reason_precedence() {
        assert_eq!(
            suppression_reason(InvoiceStatus::Void, Cents(10_000), false),
            Some("voided")
        );
        assert_eq!(
            suppression_reason(InvoiceStatus::Draft, Cents(10_000), false),
            Some("not_posted")
        );
        assert_eq!(
            suppression_reason(InvoiceStatus::Posted, Cents::ZERO, false),
            Some("paid_in_full")
        );
        assert_eq!(
            suppression_reason(InvoiceStatus::Posted, Cents(-100), false),
            Some("paid_in_full")
        );
        assert_eq!(
            suppression_reason(InvoiceStatus::Posted, Cents(10_000), true),
            Some("manually_paused")
        );
        assert_eq!(suppression_reason(InvoiceStatus::Posted, Cents(10_000), false), None);
    }

    #[test]
    fn heading_uses_actual_timing_and_final_notice() {
        let due = d(2026, 6, 15);
        // Even with Firm severity, before due says Upcoming, overdue says Overdue!
        assert_eq!(
            reminder_heading(ReminderSeverity::Firm, due, d(2026, 6, 12)),
            "Upcoming Invoice Reminder"
        );
        assert_eq!(
            reminder_heading(ReminderSeverity::Firm, due, d(2026, 6, 15)),
            "Invoice Due Today"
        );
        assert_eq!(
            reminder_heading(ReminderSeverity::Firm, due, d(2026, 6, 20)),
            "Overdue Notice"
        );
        assert_eq!(
            reminder_heading(ReminderSeverity::Friendly, due, d(2026, 6, 20)),
            "Overdue Notice"
        );
        // FinalNotice always says Final Notice.
        assert_eq!(
            reminder_heading(ReminderSeverity::FinalNotice, due, d(2026, 6, 12)),
            "Final Notice"
        );
        assert_eq!(
            reminder_heading(ReminderSeverity::FinalNotice, due, d(2026, 6, 29)),
            "Final Notice"
        );
    }

    #[test]
    fn email_renders_both_subject_and_body_templates_with_unified_syntax() {
        let inv_id = Uuid::from_u128(42);
        let cfg = InvoiceEmailConfig {
            from_email: "hello@visibooks.app",
            public_origin: "https://books.example.test",
            app_origin: "https://app.example.test",
            ses_configuration_set: Some("visibooks-invoice-tracking"),
        };
        let rendered = build_invoice_reminder_email(
            &InvoiceReminderEmailInput {
                company_name: "Northwind LLC",
                invoice_id: inv_id,
                invoice_number: "INV-00017",
                contact_name: "Harbor <Builders>",
                due_date: d(2026, 6, 15),
                as_of: d(2026, 6, 20),
                currency: "USD",
                balance_due_cents: Cents(125_050),
                amount_paid_cents: Cents(25_000),
                payment_token: Some("tok_abc"),
                pause_url: "https://books.example.test/public/invoices/42/pause_reminders?t=signed",
                severity: ReminderSeverity::Firm,
                subject_template: "Reminder {{ invoice_number }} ({{days_overdue}}d overdue) for {{contact_name}}",
                body_template: Some(
                    "Hi {{ contact_name }},\nInvoice {{invoice_number}} from {{ owner_name }} due {{ due_date }} has balance {{ balance_due }} ({{ days_until_due }}d until due, {{ days_overdue }}d overdue). {{ unknown_var }}",
                ),
            },
            &cfg,
            vec!["billing@harbor.test".into()],
        );

        assert_eq!(rendered.heading, "Overdue Notice");
        assert_eq!(rendered.subject, "Reminder INV-00017 (5d overdue) for Harbor Builders");
        assert!(rendered.rendered_body.contains("Hi Harbor <Builders>,"));
        assert!(rendered.rendered_body.contains("Invoice INV-00017 from Northwind LLC"));
        assert!(rendered.rendered_body.contains("due June 15, 2026"));
        assert!(rendered.rendered_body.contains("balance $1,250.50"));
        assert!(rendered.rendered_body.contains("0d until due, 5d overdue"));
        assert!(rendered.rendered_body.contains("{{ unknown_var }}"));
        assert!(rendered.show_disregard);
        assert!(rendered.text_body.contains("please disregard this reminder"));
        assert!(
            rendered
                .text_body
                .contains("https://books.example.test/public/pay/tok_abc")
        );
        assert!(
            rendered
                .text_body
                .contains("https://books.example.test/public/invoices/tok_abc/view")
        );
        assert!(
            rendered
                .text_body
                .contains("https://books.example.test/public/invoices/42/pause_reminders?t=signed")
        );
        assert!(rendered.html_body.contains("Harbor &lt;Builders&gt;"));
        assert!(!rendered.html_body.contains("Harbor <Builders>"));
        assert_eq!(rendered.attachment_filename, "INV-00017.pdf");
        assert_eq!(
            rendered.headers.get(HEADER_INVOICE_ID).map(String::as_str),
            Some(inv_id.to_string().as_str())
        );
        assert_eq!(
            rendered.headers.get(HEADER_SES_CONFIGURATION_SET).map(String::as_str),
            Some("visibooks-invoice-tracking")
        );
    }

    #[test]
    fn disregard_line_only_shown_for_friendly_and_firm() {
        let cfg = InvoiceEmailConfig {
            from_email: "hello@visibooks.app",
            public_origin: "https://books.example.test",
            app_origin: "https://app.example.test",
            ses_configuration_set: None,
        };
        for (sev, expect) in [
            (ReminderSeverity::Friendly, true),
            (ReminderSeverity::Firm, true),
            (ReminderSeverity::Urgent, false),
            (ReminderSeverity::FinalNotice, false),
        ] {
            let rendered = build_invoice_reminder_email(
                &InvoiceReminderEmailInput {
                    company_name: "Northwind LLC",
                    invoice_id: Uuid::from_u128(1),
                    invoice_number: "INV-00001",
                    contact_name: "Cedar Supply",
                    due_date: d(2026, 6, 15),
                    as_of: d(2026, 6, 15),
                    currency: "USD",
                    balance_due_cents: Cents(10_000),
                    amount_paid_cents: Cents::ZERO,
                    payment_token: None,
                    pause_url: "https://books.example.test/pause?t=x",
                    severity: sev,
                    subject_template: "Invoice {{ invoice_number }}",
                    body_template: None,
                },
                &cfg,
                vec!["ap@cedar.test".into()],
            );
            assert_eq!(rendered.show_disregard, expect);
            assert_eq!(rendered.text_body.contains("please disregard"), expect);
            assert_eq!(rendered.html_body.contains("please disregard"), expect);
        }
    }

    proptest! {
        #[test]
        fn scheduled_date_offset_round_trips(
            days_since_epoch in 10_000i32..30_000i32,
            offset in MIN_OFFSET_DAYS..=MAX_OFFSET_DAYS,
        ) {
            let due = NaiveDate::from_num_days_from_ce_opt(719_163 + days_since_epoch).unwrap();
            let sched = scheduled_date_for(due, offset);
            prop_assert_eq!((sched - due).num_days(), i64::from(offset));
        }

        #[test]
        fn merge_days_until_and_days_overdue_are_mutually_exclusive(
            days_delta in -1000i64..=1000i64,
        ) {
            let as_of = d(2026, 6, 15);
            let due = as_of + Duration::days(days_delta);
            let vals = reminder_merge_values("INV-1", "Test", due, Cents(100), "USD", "Co", as_of);
            let until: i64 = vals["days_until_due"].parse().unwrap();
            let overdue: i64 = vals["days_overdue"].parse().unwrap();
            prop_assert!(until >= 0 && overdue >= 0);
            prop_assert!(until == 0 || overdue == 0);
            prop_assert_eq!(until - overdue, days_delta);
        }
    }
}
