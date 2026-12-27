//! Pure server-rendered public invoice pages and online payment notification
//! emails (issue #78).
//!
//! No I/O, no clock, no database. Every interpolated field is HTML-escaped via
//! [`mail::escape_html`], all monetary values come from integer [`Cents`]
//! formatted via [`mail::format_money`] (never floats), and both `/view` and
//! `/pay` share one unified page layout instead of duplicating inline HTML.

use chrono::{DateTime, NaiveDate, Utc};

use crate::Cents;
use crate::invoice::{InvoiceStatus, Quantity};
use crate::mail::{self, EmailKind, escape_html, format_books_from, format_money, sanitize_header_display_name};
use crate::payment::PaymentMethod;

/// Display mode for the single unified public invoice page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicInvoiceMode {
    /// `/public/invoices/:token/view`: shows invoice details, PDF link, and a
    /// link to `/public/pay/:token` when online payments are available and a
    /// balance remains.
    View,
    /// `/public/pay/:token`: shows the invoice details with an interactive
    /// "Pay Now" button posting to `/public/pay/:token/checkout` when online
    /// payments are available (or an "Already Paid" page when balance <= 0).
    Pay,
}

/// One line item displayed on the public invoice page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicInvoiceLine {
    pub description: String,
    pub quantity: Quantity,
    pub unit_price_cents: Cents,
    pub amount_cents: Cents,
}

/// Complete data needed to render the public invoice page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicInvoicePageInput<'a> {
    pub company_name: &'a str,
    pub invoice_number: &'a str,
    pub status: InvoiceStatus,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub currency: &'a str,
    pub contact_name: &'a str,
    pub subtotal_cents: Cents,
    pub discount_cents: Cents,
    pub tax_cents: Cents,
    pub tax_rate_label: Option<&'a str>,
    pub total_cents: Cents,
    pub amount_paid_cents: Cents,
    pub balance_due_cents: Cents,
    pub notes: Option<&'a str>,
    pub lines: &'a [PublicInvoiceLine],
    pub online_payments_available: bool,
    pub pay_url: &'a str,
    pub checkout_url: &'a str,
    pub pdf_url: &'a str,
}

fn page_shell(title: &str, body_html: &str) -> String {
    let esc_title = escape_html(title);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <meta name="color-scheme" content="dark">
  <meta name="robots" content="noindex, nofollow">
  <meta name="referrer" content="no-referrer">
  <title>{esc_title}</title>
  <style>
    :root {{ color-scheme: dark; }}
    body {{ margin: 0; padding: 0; background-color: #111111; -webkit-text-size-adjust: 100%; }}
    .outer {{ width: 100%; background-color: #111111; padding: 40px 0; min-height: 100vh; box-sizing: border-box; }}
    .container {{ max-width: 560px; margin: 0 auto; padding: 0 20px; }}
    .terminal {{ background-color: #0a0a0a; border: 1px solid #282828; border-radius: 8px; overflow: hidden; }}
    .terminal-titlebar {{ background-color: #161616; border-bottom: 1px solid #282828; padding: 10px 16px; display: flex; align-items: center; gap: 8px; }}
    .terminal-dot {{ width: 10px; height: 10px; border-radius: 50%; display: inline-block; }}
    .dot-red {{ background-color: #ff5f57; }}
    .dot-yellow {{ background-color: #febc2e; }}
    .dot-green {{ background-color: #28c840; }}
    .terminal-title {{ font-family: 'SF Mono', Menlo, Monaco, 'Courier New', monospace; font-size: 12px; color: #666666; margin-left: 8px; }}
    .terminal-body {{ padding: 24px; }}
    .mono {{ font-family: 'SF Mono', Menlo, Monaco, 'Courier New', monospace; }}
    .text {{ color: #cccccc; font-size: 14px; line-height: 1.7; }}
    .text-muted {{ color: #888888; font-size: 13px; line-height: 1.6; }}
    .text-bright {{ color: #e5e5e5; }}
    .text-green {{ color: #28c840; }}
    .text-yellow {{ color: #febc2e; }}
    h1 {{ font-family: 'SF Mono', Menlo, Monaco, 'Courier New', monospace; font-size: 16px; font-weight: 600; color: #e5e5e5; margin: 0 0 20px 0; }}
    a {{ color: #5ac8fa; text-decoration: none; }}
    .btn {{ display: inline-block; padding: 10px 24px; background-color: #e5e5e5; color: #0a0a0a !important; text-decoration: none !important; border-radius: 4px; font-family: 'SF Mono', Menlo, Monaco, 'Courier New', monospace; font-size: 13px; font-weight: 600; cursor: pointer; border: none; }}
    .btn-pay {{ background-color: #22c55e; color: #ffffff !important; padding: 12px 32px; font-size: 14px; }}
    .btn:disabled {{ opacity: 0.5; cursor: not-allowed; }}
    .divider {{ border: none; border-top: 1px solid #282828; margin: 20px 0; }}
    .code-block {{ background-color: #161616; border: 1px solid #282828; border-radius: 4px; padding: 12px 16px; margin: 16px 0; }}
    .footer {{ max-width: 560px; margin: 0 auto; padding: 24px 20px 0; }}
    .footer p {{ font-family: 'SF Mono', Menlo, Monaco, 'Courier New', monospace; font-size: 12px; color: #555555; margin: 0; line-height: 1.6; }}
    .footer a {{ color: #666666; }}
  </style>
</head>
<body>
  <div class="outer">
    <div class="container">
      <div class="terminal">
        <div class="terminal-titlebar">
          <span class="terminal-dot dot-red"></span>
          <span class="terminal-dot dot-yellow"></span>
          <span class="terminal-dot dot-green"></span>
          <span class="terminal-title">visibooks</span>
        </div>
        <div class="terminal-body">
          {body_html}
        </div>
      </div>
      <div class="footer">
        <p>VisiBooks &mdash; Modern accounting for serious operators.</p>
      </div>
    </div>
  </div>
</body>
</html>"#
    )
}

fn display_status(status: InvoiceStatus, balance_due_cents: Cents) -> &'static str {
    match status {
        InvoiceStatus::Void => "Void",
        InvoiceStatus::Draft => "Draft",
        InvoiceStatus::Posted if balance_due_cents <= Cents::ZERO => "Paid",
        InvoiceStatus::Posted => "Posted",
    }
}

/// Renders the single unified public invoice HTML page for both `/view` and
/// `/pay` routes. In `Pay` mode with `balance_due_cents <= 0`, renders the
/// "Already Paid" view inside the same shell.
pub fn render_public_invoice_page(input: &PublicInvoicePageInput<'_>, mode: PublicInvoiceMode) -> String {
    if mode == PublicInvoiceMode::Pay && input.balance_due_cents <= Cents::ZERO {
        return render_already_paid_page(input.company_name, input.invoice_number, input.pdf_url);
    }

    let company = escape_html(input.company_name.trim());
    let contact = escape_html(input.contact_name.trim());
    let number = escape_html(input.invoice_number.trim());
    let status_label = display_status(input.status, input.balance_due_cents);
    let issue_date = input.issue_date.format("%B %d, %Y").to_string();
    let due_date = input.due_date.format("%B %d, %Y").to_string();
    let esc_pdf_url = escape_html(input.pdf_url);

    let mut line_rows = String::new();
    for (i, line) in input.lines.iter().enumerate() {
        let desc = escape_html(line.description.trim());
        let qty = escape_html(&line.quantity.to_string());
        let unit = escape_html(&format_money(line.unit_price_cents, input.currency));
        let amount = escape_html(&format_money(line.amount_cents, input.currency));
        line_rows.push_str(&format!(
            r#"<tr>
  <td class="mono text-muted" style="padding: 4px; border-bottom: 1px solid #222;">{}</td>
  <td class="mono text-bright" style="padding: 4px; border-bottom: 1px solid #222;">{desc}</td>
  <td class="mono text-bright" style="padding: 4px; text-align: right; border-bottom: 1px solid #222;">{qty}</td>
  <td class="mono text-bright" style="padding: 4px; text-align: right; border-bottom: 1px solid #222;">{unit}</td>
  <td class="mono text-bright" style="padding: 4px; text-align: right; border-bottom: 1px solid #222;">{amount}</td>
</tr>"#,
            i + 1
        ));
    }

    let subtotal = escape_html(&format_money(input.subtotal_cents, input.currency));
    let discount_row = if input.discount_cents.is_positive() {
        let disc = escape_html(&format_money(Cents(-input.discount_cents.0), input.currency));
        format!(
            r#"<tr>
  <td colspan="4" class="mono text-muted" style="padding: 4px; text-align: right;">Discount</td>
  <td class="mono text-bright" style="padding: 4px; text-align: right;">{disc}</td>
</tr>"#
        )
    } else {
        String::new()
    };

    let tax_label = match input.tax_rate_label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(lbl) => format!("Tax ({})", escape_html(lbl)),
        None => "Tax".to_owned(),
    };
    let tax_row = if !input.tax_cents.is_zero() {
        let tax = escape_html(&format_money(input.tax_cents, input.currency));
        format!(
            r#"<tr>
  <td colspan="4" class="mono text-muted" style="padding: 4px; text-align: right;">{tax_label}</td>
  <td class="mono text-bright" style="padding: 4px; text-align: right;">{tax}</td>
</tr>"#
        )
    } else {
        String::new()
    };

    let total = escape_html(&format_money(input.total_cents, input.currency));
    let paid_and_balance_rows = if input.amount_paid_cents.is_positive() {
        let paid = escape_html(&format_money(input.amount_paid_cents, input.currency));
        let bal = escape_html(&format_money(input.balance_due_cents, input.currency));
        format!(
            r#"<tr>
  <td colspan="4" class="mono text-muted" style="padding: 4px; text-align: right;">Amount Paid</td>
  <td class="mono text-bright" style="padding: 4px; text-align: right;">{paid}</td>
</tr>
<tr>
  <td colspan="4" class="mono text-bright" style="padding: 4px; text-align: right; font-weight: bold;">Balance Due</td>
  <td class="mono text-yellow" style="padding: 4px; text-align: right; font-weight: bold;">{bal}</td>
</tr>"#
        )
    } else {
        String::new()
    };

    let notes_html = match input.notes.map(str::trim).filter(|s| !s.is_empty()) {
        Some(notes) => format!(
            r#"<p class="text-muted" style="margin-top: 12px; font-style: italic;">{}</p>"#,
            escape_html(notes)
        ),
        None => String::new(),
    };

    let has_balance = input.balance_due_cents.is_positive();
    let balance_str = escape_html(&format_money(input.balance_due_cents, input.currency));

    let pay_section = match mode {
        PublicInvoiceMode::View => {
            if input.online_payments_available && has_balance {
                let esc_pay_url = escape_html(input.pay_url);
                format!(
                    r#"<p style="text-align: center; margin-bottom: 12px;">
  <a href="{esc_pay_url}" class="btn btn-pay">Pay Now</a>
</p>"#
                )
            } else {
                String::new()
            }
        }
        PublicInvoiceMode::Pay => {
            if input.online_payments_available && has_balance {
                let checkout_url_json = serde_json::to_string(input.checkout_url).unwrap_or_else(|_| "\"\"".to_owned());
                // Escape `</` inside inline `<script>` so nothing can close the script tag.
                let safe_checkout_js = checkout_url_json.replace("</", "<\\/");
                format!(
                    r#"<div style="text-align: center; margin-bottom: 16px;">
  <p class="text" style="margin-bottom: 16px;">
    Amount due: <strong class="text-green" style="font-size: 18px;">{balance_str}</strong>
  </p>
  <button id="pay-btn" type="button" class="btn btn-pay" onclick="startCheckout()">Pay Now</button>
  <p id="pay-status" class="text-muted" style="font-size: 11px; margin-top: 8px; display: none;"></p>
</div>
<script>
  async function startCheckout() {{
    var btn = document.getElementById('pay-btn');
    var status = document.getElementById('pay-status');
    btn.disabled = true;
    btn.textContent = 'Redirecting to Stripe...';
    status.style.display = 'block';
    status.textContent = 'Creating secure checkout session...';
    try {{
      var res = await fetch({safe_checkout_js}, {{ method: 'POST', headers: {{ 'Content-Type': 'application/json' }} }});
      var data = await res.json();
      if (data.checkout_url) {{
        window.location.href = data.checkout_url;
      }} else {{
        status.textContent = data.error || 'Something went wrong. Please try again.';
        btn.disabled = false;
        btn.textContent = 'Pay Now';
      }}
    }} catch (e) {{
      status.textContent = 'Network error. Please try again.';
      btn.disabled = false;
      btn.textContent = 'Pay Now';
    }}
  }}
</script>"#
                )
            } else {
                format!(
                    r#"<p class="text-muted" style="text-align: center; margin-bottom: 12px;">
  Online payments are not enabled for this invoice. Please contact <strong class="text-bright">{company}</strong> for payment instructions.
</p>"#
                )
            }
        }
    };

    let body = format!(
        r#"<h1>Invoice {number}</h1>
<p class="text">From <strong class="text-bright">{company}</strong> to <strong class="text-bright">{contact}</strong></p>

<div class="code-block">
  <table cellpadding="0" cellspacing="0" style="width: 100%;">
    <tr><td class="mono text-muted" style="padding: 4px 0;">Invoice</td><td class="mono text-bright" style="padding: 4px 0; text-align: right;">{number}</td></tr>
    <tr><td class="mono text-muted" style="padding: 4px 0;">Status</td><td class="mono text-bright" style="padding: 4px 0; text-align: right;">{status_label}</td></tr>
    <tr><td class="mono text-muted" style="padding: 4px 0;">Issue Date</td><td class="mono text-bright" style="padding: 4px 0; text-align: right;">{issue_date}</td></tr>
    <tr><td class="mono text-muted" style="padding: 4px 0;">Due Date</td><td class="mono text-bright" style="padding: 4px 0; text-align: right;">{due_date}</td></tr>
  </table>
</div>

<table cellpadding="0" cellspacing="0" style="width: 100%; margin-top: 16px; border-collapse: collapse;">
  <thead>
    <tr>
      <th class="mono text-muted" style="padding: 6px 4px; text-align: left; border-bottom: 1px solid #333; font-weight: normal; font-size: 11px;">#</th>
      <th class="mono text-muted" style="padding: 6px 4px; text-align: left; border-bottom: 1px solid #333; font-weight: normal; font-size: 11px;">Description</th>
      <th class="mono text-muted" style="padding: 6px 4px; text-align: right; border-bottom: 1px solid #333; font-weight: normal; font-size: 11px;">Qty</th>
      <th class="mono text-muted" style="padding: 6px 4px; text-align: right; border-bottom: 1px solid #333; font-weight: normal; font-size: 11px;">Unit Price</th>
      <th class="mono text-muted" style="padding: 6px 4px; text-align: right; border-bottom: 1px solid #333; font-weight: normal; font-size: 11px;">Amount</th>
    </tr>
  </thead>
  <tbody>{line_rows}</tbody>
  <tfoot>
    <tr>
      <td colspan="4" class="mono text-muted" style="padding: 4px; text-align: right;">Subtotal</td>
      <td class="mono text-bright" style="padding: 4px; text-align: right;">{subtotal}</td>
    </tr>
    {discount_row}{tax_row}
    <tr>
      <td colspan="4" class="mono text-bright" style="padding: 6px 4px; text-align: right; border-top: 1px solid #333; font-weight: bold;">Total</td>
      <td class="mono text-green" style="padding: 6px 4px; text-align: right; border-top: 1px solid #333; font-weight: bold;">{total}</td>
    </tr>
    {paid_and_balance_rows}
  </tfoot>
</table>

{notes_html}
<hr class="divider">
{pay_section}
<p style="text-align: center;"><a href="{esc_pdf_url}" class="btn">Download PDF</a></p>
<p class="text-muted" style="font-size: 11px; margin-top: 16px; text-align: center;">Sent via VisiBooks on behalf of {company}.</p>"#
    );

    let title = match mode {
        PublicInvoiceMode::View => format!(
            "Invoice {} — {}",
            input.invoice_number.trim(),
            input.company_name.trim()
        ),
        PublicInvoiceMode::Pay => format!("Pay Invoice {} — VisiBooks", input.invoice_number.trim()),
    };
    page_shell(&title, &body)
}

/// Renders the "Already Paid" HTML page for `/public/pay/:token` when the
/// invoice balance is zero.
pub fn render_already_paid_page(company_name: &str, invoice_number: &str, pdf_url: &str) -> String {
    let company = escape_html(company_name.trim());
    let number = escape_html(invoice_number.trim());
    let esc_pdf = escape_html(pdf_url);
    let body = format!(
        r#"<h1>Already Paid</h1>
<p class="text">Invoice <strong class="text-bright">{number}</strong> from <strong class="text-bright">{company}</strong> has already been paid in full. Thank you!</p>
<hr class="divider">
<p style="text-align: center;"><a href="{esc_pdf}" class="btn">Download PDF</a></p>"#
    );
    page_shell("Already Paid — VisiBooks", &body)
}

/// Renders the 410 Gone HTML page for a voided invoice.
pub fn render_voided_page() -> String {
    let body = r#"<h1>Invoice Voided</h1>
<p class="text">This invoice has been voided and is no longer payable.</p>"#;
    page_shell("Invoice Voided — VisiBooks", body)
}

/// Renders the thank-you HTML page for `/public/pay/:token/success` (works
/// whether the invoice balance is already zero or still updating asynchronously).
pub fn render_success_page(company_name: &str, invoice_number: &str, view_url: &str, pdf_url: &str) -> String {
    let company = escape_html(company_name.trim());
    let number = escape_html(invoice_number.trim());
    let esc_view = escape_html(view_url);
    let esc_pdf = escape_html(pdf_url);
    let body = format!(
        r#"<h1 style="color: #28c840;">Payment Received</h1>
<p class="text">
  Thank you for your payment to <strong class="text-bright">{company}</strong>
  for invoice <strong class="text-bright">{number}</strong>.
</p>
<p class="text-muted" style="margin-top: 12px;">
  You will receive a confirmation email shortly.
</p>
<hr class="divider">
<p style="text-align: center;">
  <a href="{esc_view}" class="btn" style="margin-right: 8px;">View Invoice</a>
  <a href="{esc_pdf}" class="btn">Download PDF</a>
</p>"#
    );
    page_shell("Payment Received — VisiBooks", &body)
}

/// Renders the confirmation HTML page for
/// `GET /public/invoices/{id}/pause_reminders?t=<signed>`.
///
/// Deliberately does NOT claim that anyone was notified (unlike legacy Rails):
/// it only states that reminders for the invoice have been paused.
pub fn render_reminders_paused_page(invoice_number: &str) -> String {
    let number = escape_html(invoice_number.trim());
    let body = format!(
        r#"<h1>Reminders Paused</h1>
<p class="text">Reminders for invoice <strong class="text-bright">{number}</strong> have been paused.</p>
<p class="text-muted" style="margin-top: 12px;">You will no longer receive automated payment reminders for this invoice.</p>"#
    );
    page_shell("Reminders Paused — VisiBooks", &body)
}

/// Confirmation page for `GET /public/invoices/{id}/pause_reminders?t=...`.
///
/// Opening the link never pauses anything: mail security scanners (for example
/// Outlook Safe Links) open every link in a message. Only the form's POST to
/// `action` pauses reminders.
pub fn render_pause_reminders_confirm_page(invoice_number: &str, action: &str) -> String {
    let number = escape_html(invoice_number.trim());
    let action = escape_html(action);
    let body = format!(
        r#"<h1>Pause Reminders?</h1>
<p class="text">Stop automated payment reminders for invoice <strong class="text-bright">{number}</strong>?</p>
<form method="post" action="{action}" style="margin-top: 16px;">
<button type="submit">Pause reminders</button>
</form>
<p class="text-muted" style="margin-top: 12px;">Reminders keep coming until you press the button.</p>"#
    );
    page_shell("Pause Reminders — VisiBooks", &body)
}

// ── Online payment notification emails ────────────────────────────────────────

/// Rendered payment email ready to dispatch via `Mailer` and record in
/// `email_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPaymentEmail {
    pub kind: EmailKind,
    pub from: String,
    pub to: Vec<String>,
    pub subject: String,
    pub text_body: String,
    pub html_body: String,
}

fn method_label(method: PaymentMethod) -> &'static str {
    match method {
        PaymentMethod::Cash => "Cash",
        PaymentMethod::Check => "Check",
        PaymentMethod::Ach => "ACH Bank Transfer",
        PaymentMethod::Wire => "Wire Transfer",
        PaymentMethod::Card => "Card",
        PaymentMethod::Other => "Other",
    }
}

/// One applied invoice entry included on a payment receipt email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptAppliedInvoice<'a> {
    pub invoice_number: &'a str,
    pub amount_cents: Cents,
}

/// Input for rendering the customer `payment_received` receipt email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentReceivedEmailInput<'a> {
    pub company_name: &'a str,
    pub from_email: &'a str,
    pub contact_name: &'a str,
    pub amount_cents: Cents,
    pub unapplied_cents: Cents,
    pub currency: &'a str,
    pub received_at: DateTime<Utc>,
    pub method: PaymentMethod,
    pub payment_reference: Option<&'a str>,
    pub applied_invoices: &'a [ReceiptAppliedInvoice<'a>],
}

pub fn build_payment_received_email(
    input: &PaymentReceivedEmailInput<'_>,
    recipients: Vec<String>,
) -> RenderedPaymentEmail {
    let company = input.company_name.trim();
    let contact = input.contact_name.trim();
    let amount = format_money(input.amount_cents, input.currency);
    let date = input.received_at.format("%B %d, %Y").to_string();
    let method = method_label(input.method);

    let from = format_books_from(company, input.from_email);
    let subject = format!("Payment receipt from {}", sanitize_header_display_name(company));

    let mut text = format!(
        "Payment Received\n\nHi {contact},\n\nThis confirms your payment to {company}.\n\n  Amount:    {amount}\n  Date:      {date}\n  Method:    {method}\n"
    );
    if let Some(reference) = input.payment_reference.map(str::trim).filter(|s| !s.is_empty()) {
        text.push_str(&format!("  Reference: {reference}\n"));
    }
    if !input.applied_invoices.is_empty() {
        text.push_str("\nApplied to invoices:\n");
        for app in input.applied_invoices {
            let applied = format_money(app.amount_cents, input.currency);
            text.push_str(&format!("  {} — {applied}\n", app.invoice_number.trim()));
        }
    }
    if input.unapplied_cents.is_positive() {
        let excess = format_money(input.unapplied_cents, input.currency);
        text.push_str(&format!("\nUnapplied credit on account: {excess}\n"));
    }
    text.push_str(&format!("\n--\nSent via VisiBooks on behalf of {company}.\n"));

    let esc_company = escape_html(company);
    let esc_contact = escape_html(contact);
    let esc_amount = escape_html(&amount);
    let ref_html = match input.payment_reference.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => format!("<br>Reference: {}", escape_html(r)),
        None => String::new(),
    };
    let applied_html = if input.applied_invoices.is_empty() {
        String::new()
    } else {
        let items: String = input
            .applied_invoices
            .iter()
            .map(|a| {
                format!(
                    "<li>{} &mdash; {}</li>",
                    escape_html(a.invoice_number.trim()),
                    escape_html(&format_money(a.amount_cents, input.currency))
                )
            })
            .collect();
        format!("<p>Applied to invoices:</p><ul>{items}</ul>")
    };
    let unapplied_html = if input.unapplied_cents.is_positive() {
        format!(
            "<p>Unapplied credit on account: <strong>{}</strong></p>",
            escape_html(&format_money(input.unapplied_cents, input.currency))
        )
    } else {
        String::new()
    };

    let html_body = format!(
        "<h1>Payment Received</h1>\
         <p>Hi {esc_contact}, this confirms your payment to <strong>{esc_company}</strong>.</p>\
         <p>Amount: {esc_amount}<br>Date: {date}<br>Method: {method}{ref_html}</p>\
         {applied_html}{unapplied_html}\
         <p>Sent via VisiBooks on behalf of {esc_company}.</p>"
    );

    RenderedPaymentEmail {
        kind: EmailKind::PaymentReceipt,
        from,
        to: recipients,
        subject,
        text_body: text,
        html_body,
    }
}

/// Input for customer `payment_initiated` (pending ACH) and `payment_failed`
/// emails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentStatusEmailInput<'a> {
    pub company_name: &'a str,
    pub from_email: &'a str,
    pub contact_name: &'a str,
    pub invoice_number: &'a str,
    pub amount_cents: Cents,
    pub currency: &'a str,
}

pub fn build_payment_initiated_email(
    input: &PaymentStatusEmailInput<'_>,
    recipients: Vec<String>,
) -> RenderedPaymentEmail {
    let company = input.company_name.trim();
    let contact = input.contact_name.trim();
    let number = input.invoice_number.trim();
    let amount = format_money(input.amount_cents, input.currency);

    let from = format_books_from(company, input.from_email);
    let subject = format!("Payment initiated for Invoice {}", sanitize_header_display_name(number));

    let text_body = format!(
        "Payment Initiated\n\nHi {contact},\n\nYour ACH payment to {company} has been initiated and is being processed.\n\n  Amount:  {amount}\n  Invoice: {number}\n  Method:  ACH Bank Transfer\n  Status:  Processing\n\nACH payments typically take 3-5 business days to settle. You will receive a confirmation once the payment has been processed.\n\n--\nSent via VisiBooks on behalf of {company}.\n"
    );

    let esc_company = escape_html(company);
    let esc_contact = escape_html(contact);
    let esc_number = escape_html(number);
    let esc_amount = escape_html(&amount);
    let html_body = format!(
        "<h1>Payment Initiated</h1>\
         <p>Hi {esc_contact}, your ACH payment to <strong>{esc_company}</strong> has been initiated and is being processed.</p>\
         <p>Amount: {esc_amount}<br>Invoice: {esc_number}<br>Method: ACH Bank Transfer<br>Status: Processing</p>\
         <p>ACH payments typically take 3-5 business days to settle. You will receive a confirmation once the payment has been processed.</p>\
         <p>Sent via VisiBooks on behalf of {esc_company}.</p>"
    );

    RenderedPaymentEmail {
        kind: EmailKind::PaymentInitiated,
        from,
        to: recipients,
        subject,
        text_body,
        html_body,
    }
}

pub fn build_payment_failed_email(
    input: &PaymentStatusEmailInput<'_>,
    recipients: Vec<String>,
) -> RenderedPaymentEmail {
    let company = input.company_name.trim();
    let contact = input.contact_name.trim();
    let number = input.invoice_number.trim();
    let amount = format_money(input.amount_cents, input.currency);

    let from = format_books_from(company, input.from_email);
    let subject = format!("Payment failed for Invoice {}", sanitize_header_display_name(number));

    let text_body = format!(
        "Payment Failed\n\nHi {contact},\n\nUnfortunately your payment to {company} could not be processed.\n\n  Amount:  {amount}\n  Invoice: {number}\n  Status:  Failed\n\nPlease contact {company} to arrange an alternative payment method.\n\n--\nSent via VisiBooks on behalf of {company}.\n"
    );

    let esc_company = escape_html(company);
    let esc_contact = escape_html(contact);
    let esc_number = escape_html(number);
    let esc_amount = escape_html(&amount);
    let html_body = format!(
        "<h1>Payment Failed</h1>\
         <p>Hi {esc_contact}, unfortunately your payment to <strong>{esc_company}</strong> could not be processed.</p>\
         <p>Amount: {esc_amount}<br>Invoice: {esc_number}<br>Status: Failed</p>\
         <p>Please contact {esc_company} to arrange an alternative payment method.</p>\
         <p>Sent via VisiBooks on behalf of {esc_company}.</p>"
    );

    RenderedPaymentEmail {
        kind: EmailKind::PaymentFailed,
        from,
        to: recipients,
        subject,
        text_body,
        html_body,
    }
}

/// Lifecycle status notified to company owners/admins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerPaymentNoticeStatus {
    Initiated,
    Received,
    Failed,
}

impl OwnerPaymentNoticeStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            OwnerPaymentNoticeStatus::Initiated => "initiated",
            OwnerPaymentNoticeStatus::Received => "received",
            OwnerPaymentNoticeStatus::Failed => "failed",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            OwnerPaymentNoticeStatus::Initiated => "Initiated",
            OwnerPaymentNoticeStatus::Received => "Received",
            OwnerPaymentNoticeStatus::Failed => "Failed",
        }
    }
}

/// Input for rendering the owner/admin payment notification email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerPaymentNotificationInput<'a> {
    pub from_email: &'a str,
    pub invoice_number: &'a str,
    pub contact_name: &'a str,
    pub amount_cents: Cents,
    pub overpayment_cents: Cents,
    pub currency: &'a str,
    pub method: PaymentMethod,
    pub status: OwnerPaymentNoticeStatus,
}

pub fn build_owner_payment_notification_email(
    input: &OwnerPaymentNotificationInput<'_>,
    recipients: Vec<String>,
) -> RenderedPaymentEmail {
    let number = input.invoice_number.trim();
    let contact = input.contact_name.trim();
    let amount = format_money(input.amount_cents, input.currency);
    let method = method_label(input.method);
    let from = mail::format_books_from("", input.from_email);

    let safe_number = sanitize_header_display_name(number);
    let lead = match input.status {
        OwnerPaymentNoticeStatus::Initiated => format!("An ACH payment has been initiated for Invoice {number}."),
        OwnerPaymentNoticeStatus::Received => {
            format!("A payment has been received and applied to Invoice {number}.")
        }
        OwnerPaymentNoticeStatus::Failed => format!("A payment has failed for Invoice {number}."),
    };
    let subject_tpl = match input.status {
        OwnerPaymentNoticeStatus::Initiated => "Payment initiated: Invoice {{ invoice_number }} — {{ amount }}",
        OwnerPaymentNoticeStatus::Received => "Payment received: Invoice {{ invoice_number }} — {{ amount }}",
        OwnerPaymentNoticeStatus::Failed => "Payment failed: Invoice {{ invoice_number }} — {{ amount }}",
    };

    let mut text_vals = std::collections::HashMap::new();
    text_vals.insert("status_title", input.status.title().to_owned());
    text_vals.insert("lead", lead.clone());
    text_vals.insert("amount", amount.clone());
    text_vals.insert("invoice_number", number.to_owned());
    text_vals.insert("safe_invoice_number", safe_number);
    text_vals.insert("contact_name", contact.to_owned());
    text_vals.insert("method", method.to_owned());

    let mut subject_vals = std::collections::HashMap::new();
    subject_vals.insert("invoice_number", text_vals["safe_invoice_number"].clone());
    subject_vals.insert("amount", amount.clone());
    let subject = mail::render_merge_template(subject_tpl, &subject_vals);

    let mut text_body = mail::render_merge_template(
        "Payment {{ status_title }}\n\n{{ lead }}\n\n  Amount:   {{ amount }}\n  Invoice:  {{ invoice_number }}\n  Customer: {{ contact_name }}\n  Method:   {{ method }}\n  Status:   {{ status_title }}\n",
        &text_vals,
    );
    if input.overpayment_cents.is_positive() {
        let mut over_vals = std::collections::HashMap::new();
        over_vals.insert("excess", format_money(input.overpayment_cents, input.currency));
        text_body.push_str(&mail::render_merge_template(
            "\nNote: Overpayment of {{ excess }} recorded as unapplied credit.\n",
            &over_vals,
        ));
    }
    text_body.push_str("\n--\nVisiBooks payment notification.\n");

    let overpayment_html = if input.overpayment_cents.is_positive() {
        let mut over_vals = std::collections::HashMap::new();
        over_vals.insert(
            "excess",
            escape_html(&format_money(input.overpayment_cents, input.currency)),
        );
        mail::render_merge_template(
            "<p><strong>Note:</strong> Overpayment of {{ excess }} recorded as unapplied credit.</p>",
            &over_vals,
        )
    } else {
        String::new()
    };

    let mut html_vals = std::collections::HashMap::new();
    html_vals.insert("status_title", escape_html(input.status.title()));
    html_vals.insert("lead", escape_html(&lead));
    html_vals.insert("amount", escape_html(&amount));
    html_vals.insert("invoice_number", escape_html(number));
    html_vals.insert("contact_name", escape_html(contact));
    html_vals.insert("method", escape_html(method));
    html_vals.insert("overpayment_html", overpayment_html);

    let html_body = mail::render_merge_template(
        "<h1>Payment {{ status_title }}</h1>\
         <p>{{ lead }}</p>\
         <p>Amount: {{ amount }}<br>Invoice: {{ invoice_number }}<br>Customer: {{ contact_name }}<br>Method: {{ method }}<br>Status: {{ status_title }}</p>\
         {{ overpayment_html }}\
         <p>VisiBooks payment notification.</p>",
        &html_vals,
    );

    RenderedPaymentEmail {
        kind: EmailKind::OwnerPaymentNotification,
        from,
        to: recipients,
        subject,
        text_body,
        html_body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sample_lines() -> Vec<PublicInvoiceLine> {
        vec![PublicInvoiceLine {
            description: "Quarterly bookkeeping <script>alert(1)</script>".into(),
            quantity: "2".parse().unwrap(),
            unit_price_cents: Cents(50_000),
            amount_cents: Cents(100_000),
        }]
    }

    fn sample_input<'a>(lines: &'a [PublicInvoiceLine]) -> PublicInvoicePageInput<'a> {
        PublicInvoicePageInput {
            company_name: "Northwind & <Co>",
            invoice_number: "INV-00042",
            status: InvoiceStatus::Posted,
            issue_date: NaiveDate::from_ymd_opt(2026, 7, 1).unwrap(),
            due_date: NaiveDate::from_ymd_opt(2026, 7, 31).unwrap(),
            currency: "USD",
            contact_name: "Harbor <Builders>",
            subtotal_cents: Cents(100_000),
            discount_cents: Cents(5_000),
            tax_cents: Cents(8_431),
            tax_rate_label: Some("8.875%"),
            total_cents: Cents(103_431),
            amount_paid_cents: Cents(20_000),
            balance_due_cents: Cents(83_431),
            notes: Some("Pay via <img src=x onerror=alert(1)>"),
            lines,
            online_payments_available: true,
            pay_url: "/public/pay/tok_test_1",
            checkout_url: "/public/pay/tok_test_1/checkout",
            pdf_url: "/public/invoices/tok_test_1/pdf",
        }
    }

    #[test]
    fn public_invoice_view_escapes_all_fields_and_includes_links_and_noindex() {
        let lines = sample_lines();
        let input = sample_input(&lines);
        let html = render_public_invoice_page(&input, PublicInvoiceMode::View);

        assert!(html.contains(r#"<meta name="robots" content="noindex, nofollow">"#));
        assert!(html.contains(r#"<meta name="referrer" content="no-referrer">"#));
        assert!(html.contains("Northwind &amp; &lt;Co&gt;"));
        assert!(html.contains("Harbor &lt;Builders&gt;"));
        assert!(html.contains("Quarterly bookkeeping &lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("Pay via &lt;img src=x onerror=alert(1)&gt;"));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(!html.contains("<img src=x"));
        assert!(html.contains("$1,000.00"));
        assert!(html.contains("-$50.00"));
        assert!(html.contains("Tax (8.875%)"));
        assert!(html.contains("$84.31"));
        assert!(html.contains("$1,034.31"));
        assert!(html.contains("$200.00"));
        assert!(html.contains("$834.31"));
        assert!(html.contains(r#"href="/public/pay/tok_test_1""#));
        assert!(html.contains(r#"href="/public/invoices/tok_test_1/pdf""#));
    }

    #[test]
    fn public_pay_page_handles_enabled_disabled_and_already_paid() {
        let lines = sample_lines();
        let mut input = sample_input(&lines);

        let pay_html = render_public_invoice_page(&input, PublicInvoiceMode::Pay);
        assert!(pay_html.contains("Pay Now"));
        assert!(pay_html.contains("/public/pay/tok_test_1/checkout"));
        assert!(pay_html.contains("$834.31"));

        input.online_payments_available = false;
        let disabled_html = render_public_invoice_page(&input, PublicInvoiceMode::Pay);
        assert!(!disabled_html.contains("startCheckout()"));
        assert!(disabled_html.contains("Online payments are not enabled"));

        input.online_payments_available = true;
        input.balance_due_cents = Cents::ZERO;
        let paid_html = render_public_invoice_page(&input, PublicInvoiceMode::Pay);
        assert!(paid_html.contains("Already Paid"));
        assert!(paid_html.contains("paid in full"));
    }

    #[test]
    fn payment_emails_render_cleanly_without_floats_and_escape_html() {
        let now = Utc.with_ymd_and_hms(2026, 7, 7, 15, 0, 0).unwrap();
        let receipt = build_payment_received_email(
            &PaymentReceivedEmailInput {
                company_name: "Northwind <LLC>",
                from_email: "hello@visibooks.app",
                contact_name: "Harbor & Co",
                amount_cents: Cents(100_000),
                unapplied_cents: Cents(25_000),
                currency: "USD",
                received_at: now,
                method: PaymentMethod::Card,
                payment_reference: Some("Stripe pi_test_1"),
                applied_invoices: &[ReceiptAppliedInvoice {
                    invoice_number: "INV-00010",
                    amount_cents: Cents(75_000),
                }],
            },
            vec!["billing@harbor.test".into()],
        );
        assert_eq!(receipt.kind, EmailKind::PaymentReceipt);
        assert_eq!(receipt.subject, "Payment receipt from Northwind LLC");
        assert!(receipt.text_body.contains("$1,000.00"));
        assert!(receipt.text_body.contains("$750.00"));
        assert!(receipt.text_body.contains("Unapplied credit on account: $250.00"));
        assert!(receipt.html_body.contains("Northwind &lt;LLC&gt;"));

        let init = build_payment_initiated_email(
            &PaymentStatusEmailInput {
                company_name: "Northwind LLC",
                from_email: "hello@visibooks.app",
                contact_name: "Harbor Co",
                invoice_number: "INV-00010",
                amount_cents: Cents(320_000),
                currency: "USD",
            },
            vec!["billing@harbor.test".into()],
        );
        assert_eq!(init.kind, EmailKind::PaymentInitiated);
        assert_eq!(init.subject, "Payment initiated for Invoice INV-00010");
        assert!(init.text_body.contains("$3,200.00"));

        let failed = build_payment_failed_email(
            &PaymentStatusEmailInput {
                company_name: "Northwind LLC",
                from_email: "hello@visibooks.app",
                contact_name: "Harbor Co",
                invoice_number: "INV-00010",
                amount_cents: Cents(320_000),
                currency: "USD",
            },
            vec!["billing@harbor.test".into()],
        );
        assert_eq!(failed.kind, EmailKind::PaymentFailed);
        assert_eq!(failed.subject, "Payment failed for Invoice INV-00010");

        let owner_notice = build_owner_payment_notification_email(
            &OwnerPaymentNotificationInput {
                from_email: "hello@visibooks.app",
                invoice_number: "INV-00010",
                contact_name: "Harbor Co",
                amount_cents: Cents(320_000),
                overpayment_cents: Cents::ZERO,
                currency: "USD",
                method: PaymentMethod::Ach,
                status: OwnerPaymentNoticeStatus::Failed,
            },
            vec!["owner@northwind.test".into()],
        );
        assert_eq!(owner_notice.kind, EmailKind::OwnerPaymentNotification);
        assert_eq!(owner_notice.subject, "Payment failed: Invoice INV-00010 — $3,200.00");
    }
}
