//! Pure notification preferences catalogue, Expo push token validation,
//! notification email templates (`{{ name }}` syntax via
//! [`crate::mail::render_merge_template`]), and mobile push message builders.
//!
//! No I/O, no clock, no database.
//!
//! SEAM(#126): `NotificationType::WeeklyHealth` and `DigestFrequency` are stored
//! and exposed here so weekly/daily digest jobs (#126) can read them through the
//! single `notifications::recipients` resolver without schema changes.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::mail::{
    EmailKind, escape_html, format_books_from, format_money, render_merge_template, sanitize_header_display_name,
};
use crate::permissions::Permission;

/// Default lookback window (in days) for `notification_delivery.list`
/// (matches Rails `NotificationDelivery.recent(days = 30)`).
pub const DEFAULT_DELIVERY_LOOKBACK_DAYS: i64 = 30;
pub const MAX_DELIVERY_LOOKBACK_DAYS: i64 = 365;
pub const DEFAULT_DELIVERY_LIST_LIMIT: i64 = 100;
pub const MAX_DELIVERY_LIST_LIMIT: i64 = 500;

pub const MAX_EXPO_TOKEN_CHARS: usize = 255;
pub const MAX_DEVICE_NAME_CHARS: usize = 120;
pub const DEFAULT_MAX_PUSH_ATTEMPTS: i32 = 5;

/// Delivery channel for a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationChannel {
    Email,
    Push,
}

impl NotificationChannel {
    pub const ALL: &'static [Self] = &[Self::Email, Self::Push];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Push => "push",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "email" => Self::Email,
            "push" => Self::Push,
            _ => return None,
        })
    }
}

impl fmt::Display for NotificationChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NotificationChannel {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "notification_channel",
            value: s.to_owned(),
        })
    }
}

/// Fixed catalogue of notification types in VisiBooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationType {
    ReconInvalidated,
    PeriodClosed,
    PeriodReopened,
    /// Stored and honored by preferences; sending lands in #126 (`SEAM(#126)`).
    WeeklyHealth,
    PaymentInitiated,
    PaymentFailed,
    InvoicePaid,
    InvoiceOverdue,
}

impl NotificationType {
    pub const ALL: &'static [Self] = &[
        Self::ReconInvalidated,
        Self::PeriodClosed,
        Self::PeriodReopened,
        Self::WeeklyHealth,
        Self::PaymentInitiated,
        Self::PaymentFailed,
        Self::InvoicePaid,
        Self::InvoiceOverdue,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReconInvalidated => "recon_invalidated",
            Self::PeriodClosed => "period_closed",
            Self::PeriodReopened => "period_reopened",
            Self::WeeklyHealth => "weekly_health",
            Self::PaymentInitiated => "payment_initiated",
            Self::PaymentFailed => "payment_failed",
            Self::InvoicePaid => "invoice_paid",
            Self::InvoiceOverdue => "invoice_overdue",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "recon_invalidated" => Self::ReconInvalidated,
            "period_closed" => Self::PeriodClosed,
            "period_reopened" => Self::PeriodReopened,
            "weekly_health" => Self::WeeklyHealth,
            "payment_initiated" => Self::PaymentInitiated,
            "payment_failed" => Self::PaymentFailed,
            "invoice_paid" => Self::InvoicePaid,
            "invoice_overdue" => Self::InvoiceOverdue,
            _ => return None,
        })
    }

    /// Channel supported by this notification type in the fixed catalogue.
    pub const fn supported_channel(self) -> NotificationChannel {
        match self {
            Self::ReconInvalidated
            | Self::PeriodClosed
            | Self::PeriodReopened
            | Self::WeeklyHealth
            | Self::PaymentInitiated
            | Self::PaymentFailed => NotificationChannel::Email,
            Self::InvoicePaid | Self::InvoiceOverdue => NotificationChannel::Push,
        }
    }

    /// Whether `(self, channel)` is a supported pair in the fixed catalogue.
    pub const fn supports_channel(self, channel: NotificationChannel) -> bool {
        matches!(
            (self, channel),
            (
                Self::ReconInvalidated
                    | Self::PeriodClosed
                    | Self::PeriodReopened
                    | Self::WeeklyHealth
                    | Self::PaymentInitiated
                    | Self::PaymentFailed,
                NotificationChannel::Email,
            ) | (Self::InvoicePaid | Self::InvoiceOverdue, NotificationChannel::Push)
        )
    }

    /// Default enabled state matching the Rails defaults:
    /// - `recon_invalidated` (email): on
    /// - `period_closed` (email): off
    /// - `period_reopened` (email): on
    /// - `weekly_health` (email): on
    /// - `payment_initiated` (email): on
    /// - `payment_failed` (email): on
    /// - `invoice_paid` (push): on
    /// - `invoice_overdue` (push): on
    pub const fn default_enabled(self, channel: NotificationChannel) -> Option<bool> {
        if !self.supports_channel(channel) {
            return None;
        }
        Some(match self {
            Self::PeriodClosed => false,
            Self::ReconInvalidated
            | Self::PeriodReopened
            | Self::WeeklyHealth
            | Self::PaymentInitiated
            | Self::PaymentFailed
            | Self::InvoicePaid
            | Self::InvoiceOverdue => true,
        })
    }

    /// Permission a company member must hold to receive this notification type.
    ///
    /// - Admin events, payment owner notices, and health digests: `Admin` (owners and admins)
    /// - Mobile invoice push alerts: `Control` (accountant, admin, owner — not viewer)
    pub const fn required_permission(self) -> Permission {
        match self {
            Self::ReconInvalidated
            | Self::PeriodClosed
            | Self::PeriodReopened
            | Self::WeeklyHealth
            | Self::PaymentInitiated
            | Self::PaymentFailed => Permission::Admin,
            Self::InvoicePaid | Self::InvoiceOverdue => Permission::Control,
        }
    }
}

impl fmt::Display for NotificationType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NotificationType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "notification_type",
            value: s.to_owned(),
        })
    }
}

/// Static catalogue entry for one `(notification_type, channel)` preference pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct NotificationCatalogueEntry {
    pub notification_type: NotificationType,
    pub channel: NotificationChannel,
    pub default_enabled: bool,
    pub required_permission: Permission,
}

/// Fixed catalogue of every valid `(notification_type, channel)` pair in
/// deterministic order.
pub const CATALOGUE: &[NotificationCatalogueEntry] = &[
    NotificationCatalogueEntry {
        notification_type: NotificationType::ReconInvalidated,
        channel: NotificationChannel::Email,
        default_enabled: true,
        required_permission: Permission::Admin,
    },
    NotificationCatalogueEntry {
        notification_type: NotificationType::PeriodClosed,
        channel: NotificationChannel::Email,
        default_enabled: false,
        required_permission: Permission::Admin,
    },
    NotificationCatalogueEntry {
        notification_type: NotificationType::PeriodReopened,
        channel: NotificationChannel::Email,
        default_enabled: true,
        required_permission: Permission::Admin,
    },
    NotificationCatalogueEntry {
        notification_type: NotificationType::WeeklyHealth,
        channel: NotificationChannel::Email,
        default_enabled: true,
        required_permission: Permission::Admin,
    },
    NotificationCatalogueEntry {
        notification_type: NotificationType::PaymentInitiated,
        channel: NotificationChannel::Email,
        default_enabled: true,
        required_permission: Permission::Admin,
    },
    NotificationCatalogueEntry {
        notification_type: NotificationType::PaymentFailed,
        channel: NotificationChannel::Email,
        default_enabled: true,
        required_permission: Permission::Admin,
    },
    NotificationCatalogueEntry {
        notification_type: NotificationType::InvoicePaid,
        channel: NotificationChannel::Push,
        default_enabled: true,
        required_permission: Permission::Control,
    },
    NotificationCatalogueEntry {
        notification_type: NotificationType::InvoiceOverdue,
        channel: NotificationChannel::Push,
        default_enabled: true,
        required_permission: Permission::Control,
    },
];

/// Digest email frequency stored on notification settings (used by #126, `SEAM(#126)`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestFrequency {
    #[default]
    Off,
    Daily,
    Weekly,
}

impl DigestFrequency {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "off" => Self::Off,
            "daily" => Self::Daily,
            "weekly" => Self::Weekly,
            _ => return None,
        })
    }
}

impl fmt::Display for DigestFrequency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DigestFrequency {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "digest_frequency",
            value: s.to_owned(),
        })
    }
}

/// Outcome logged in `notification_deliveries` for one recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationDeliveryOutcome {
    Sent,
    Skipped,
    Failed,
}

impl NotificationDeliveryOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "sent" => Self::Sent,
            "skipped" => Self::Skipped,
            "failed" => Self::Failed,
            _ => return None,
        })
    }
}

impl fmt::Display for NotificationDeliveryOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NotificationDeliveryOutcome {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "notification_delivery_outcome",
            value: s.to_owned(),
        })
    }
}

/// Device platform for a registered mobile push token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushPlatform {
    Ios,
    Android,
    Web,
}

impl PushPlatform {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Android => "android",
            Self::Web => "web",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "ios" => Self::Ios,
            "android" => Self::Android,
            "web" => Self::Web,
            _ => return None,
        })
    }
}

impl fmt::Display for PushPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle state of one queued row in `push_outbox`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushOutboxStatus {
    Pending,
    Sending,
    Sent,
    Failed,
}

impl PushOutboxStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Self::Pending,
            "sending" => Self::Sending,
            "sent" => Self::Sent,
            "failed" => Self::Failed,
            _ => return None,
        })
    }
}

impl fmt::Display for PushOutboxStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validation errors for Expo push tokens and device names.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PushTokenError {
    #[error("push token must not be empty")]
    Empty,
    #[error("push token exceeds maximum length of {MAX_EXPO_TOKEN_CHARS} characters")]
    TooLong,
    #[error("push token must be a valid Expo push token (ExponentPushToken[...] or ExpoPushToken[...])")]
    InvalidFormat,
    #[error("device_name must be at most {MAX_DEVICE_NAME_CHARS} characters")]
    DeviceNameTooLong,
}

/// Validates and trims an Expo push token.
///
/// Accepts `ExponentPushToken[<payload>]` and `ExpoPushToken[<payload>]`, where
/// `<payload>` is non-empty and consists solely of safe token characters
/// (`A-Za-z0-9-_.:+/=`). Rejects whitespace, control characters, empty payloads,
/// nested brackets, and oversized tokens.
pub fn validate_expo_push_token(raw: &str) -> Result<String, PushTokenError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PushTokenError::Empty);
    }
    if trimmed.chars().count() > MAX_EXPO_TOKEN_CHARS {
        return Err(PushTokenError::TooLong);
    }
    let rest = trimmed
        .strip_prefix("ExponentPushToken[")
        .or_else(|| trimmed.strip_prefix("ExpoPushToken["))
        .ok_or(PushTokenError::InvalidFormat)?;
    let inner = rest.strip_suffix(']').ok_or(PushTokenError::InvalidFormat)?;
    if inner.is_empty() {
        return Err(PushTokenError::InvalidFormat);
    }
    let valid_inner = inner
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'+' | b'/' | b'='));
    if !valid_inner {
        return Err(PushTokenError::InvalidFormat);
    }
    Ok(trimmed.to_owned())
}

/// Normalizes an optional `device_name` (trims whitespace; blanks become `None`).
pub fn normalize_device_name(raw: Option<&str>) -> Result<Option<String>, PushTokenError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_DEVICE_NAME_CHARS {
        return Err(PushTokenError::DeviceNameTooLong);
    }
    if trimmed.chars().any(char::is_control) {
        return Err(PushTokenError::InvalidFormat);
    }
    Ok(Some(trimmed.to_owned()))
}

// ── Notification email templates (`{{ name }}` syntax) ───────────────────────

/// Rendered notification email ready to enqueue into `email_outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedNotificationEmail {
    pub kind: EmailKind,
    pub from: String,
    pub to: Vec<String>,
    pub subject: String,
    pub text_body: String,
    pub html_body: String,
}

const PERIOD_CLOSED_SUBJECT_TEMPLATE: &str = "Period closed: {{ period_name }}";
const PERIOD_CLOSED_TEXT_TEMPLATE: &str = "\
Period Closed

Hi {{ recipient_name }},

The accounting period \"{{ period_name }}\" has been closed.

  Period:    {{ period_name }}
  Dates:     {{ start_date }} — {{ end_date }}
  Closed by: {{ actor_name }}

No new entries can be posted to this period unless it is reopened.

View in VisiBooks: {{ books_url }}
";
const PERIOD_CLOSED_HTML_TEMPLATE: &str = "\
<h1>Period Closed</h1>\
<p>Hi {{ recipient_name }},</p>\
<p>The accounting period &ldquo;{{ period_name }}&rdquo; has been closed.</p>\
<p>Period: {{ period_name }}<br>Dates: {{ start_date }} &mdash; {{ end_date }}<br>Closed by: {{ actor_name }}</p>\
<p>No new entries can be posted to this period unless it is reopened.</p>\
<p><a href=\"{{ books_url }}\">View in VisiBooks</a></p>";

const PERIOD_REOPENED_SUBJECT_TEMPLATE: &str = "Period reopened: {{ period_name }}";
const PERIOD_REOPENED_TEXT_TEMPLATE: &str = "\
Period Reopened

Hi {{ recipient_name }},

The accounting period \"{{ period_name }}\" has been reopened.

  Period:      {{ period_name }}
  Dates:       {{ start_date }} — {{ end_date }}
  Reopened by: {{ actor_name }}

All completed reconciliations for this period have been invalidated and will need to be re-completed.

View in VisiBooks: {{ books_url }}
";
const PERIOD_REOPENED_HTML_TEMPLATE: &str = "\
<h1>Period Reopened</h1>\
<p>Hi {{ recipient_name }},</p>\
<p>The accounting period &ldquo;{{ period_name }}&rdquo; has been reopened.</p>\
<p>Period: {{ period_name }}<br>Dates: {{ start_date }} &mdash; {{ end_date }}<br>Reopened by: {{ actor_name }}</p>\
<p>All completed reconciliations for this period have been invalidated and will need to be re-completed.</p>\
<p><a href=\"{{ books_url }}\">View in VisiBooks</a></p>";

const RECON_INVALIDATED_SUBJECT_TEMPLATE: &str = "Reconciliation invalidated: {{ account_name }}";
const RECON_INVALIDATED_TEXT_TEMPLATE: &str = "\
Reconciliation Invalidated

Hi {{ recipient_name }},

A completed reconciliation for \"{{ account_name }}\" has become stale and was marked as invalidated.

  Account: {{ account_name }}
  Period:  {{ period_name }}
  Reason:  {{ stale_reason }}

This reconciliation will need to be re-completed before the period can be closed.

Review in VisiBooks: {{ books_url }}
";
const RECON_INVALIDATED_HTML_TEMPLATE: &str = "\
<h1>Reconciliation Invalidated</h1>\
<p>Hi {{ recipient_name }},</p>\
<p>A completed reconciliation for &ldquo;{{ account_name }}&rdquo; has become stale and was marked as invalidated.</p>\
<p>Account: {{ account_name }}<br>Period: {{ period_name }}<br>Reason: {{ stale_reason }}</p>\
<p>This reconciliation will need to be re-completed before the period can be closed.</p>\
<p><a href=\"{{ books_url }}\">Review in VisiBooks</a></p>";

/// Input for rendering a `period_closed` or `period_reopened` notification email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeriodNotificationEmailInput<'a> {
    pub from_email: &'a str,
    pub app_origin: &'a str,
    pub recipient_email: &'a str,
    pub recipient_name: &'a str,
    pub period_name: &'a str,
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub actor_name: &'a str,
}

fn recipient_greeting(name: &str, email: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        email.trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn build_period_email(
    input: &PeriodNotificationEmailInput<'_>,
    kind: EmailKind,
    subject_tpl: &str,
    text_tpl: &str,
    html_tpl: &str,
) -> RenderedNotificationEmail {
    let books_url = format!("{}/periods", input.app_origin.trim_end_matches('/'));
    let greeting = recipient_greeting(input.recipient_name, input.recipient_email);
    let actor = if input.actor_name.trim().is_empty() {
        "System".to_owned()
    } else {
        input.actor_name.trim().to_owned()
    };

    let mut text_vals = HashMap::new();
    text_vals.insert("recipient_name", greeting.clone());
    text_vals.insert("period_name", input.period_name.trim().to_owned());
    text_vals.insert("start_date", input.start_date.to_string());
    text_vals.insert("end_date", input.end_date.to_string());
    text_vals.insert("actor_name", actor.clone());
    text_vals.insert("books_url", books_url.clone());

    let mut html_vals = HashMap::new();
    html_vals.insert("recipient_name", escape_html(&greeting));
    html_vals.insert("period_name", escape_html(input.period_name.trim()));
    html_vals.insert("start_date", escape_html(&input.start_date.to_string()));
    html_vals.insert("end_date", escape_html(&input.end_date.to_string()));
    html_vals.insert("actor_name", escape_html(&actor));
    html_vals.insert("books_url", escape_html(&books_url));

    let subject = sanitize_header_display_name(&render_merge_template(subject_tpl, &text_vals));
    let text_body = render_merge_template(text_tpl, &text_vals);
    let html_body = render_merge_template(html_tpl, &html_vals);

    RenderedNotificationEmail {
        kind,
        from: format_books_from("", input.from_email),
        to: vec![input.recipient_email.trim().to_owned()],
        subject,
        text_body,
        html_body,
    }
}

/// Renders the `period_closed` notification email using `{{ name }}` templates.
pub fn build_period_closed_email(input: &PeriodNotificationEmailInput<'_>) -> RenderedNotificationEmail {
    build_period_email(
        input,
        EmailKind::PeriodClosed,
        PERIOD_CLOSED_SUBJECT_TEMPLATE,
        PERIOD_CLOSED_TEXT_TEMPLATE,
        PERIOD_CLOSED_HTML_TEMPLATE,
    )
}

/// Renders the `period_reopened` notification email using `{{ name }}` templates.
pub fn build_period_reopened_email(input: &PeriodNotificationEmailInput<'_>) -> RenderedNotificationEmail {
    build_period_email(
        input,
        EmailKind::PeriodReopened,
        PERIOD_REOPENED_SUBJECT_TEMPLATE,
        PERIOD_REOPENED_TEXT_TEMPLATE,
        PERIOD_REOPENED_HTML_TEMPLATE,
    )
}

/// Input for rendering a `recon_invalidated` notification email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconInvalidatedEmailInput<'a> {
    pub from_email: &'a str,
    pub app_origin: &'a str,
    pub recipient_email: &'a str,
    pub recipient_name: &'a str,
    pub account_name: &'a str,
    pub period_name: &'a str,
    pub stale_reason: &'a str,
}

/// Humanizes a snake_case reconciliation stale reason (matching Rails `.humanize`).
pub fn humanize_stale_reason(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return "Reconciliation invalidated".to_owned();
    }
    let spaced = trimmed.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// Renders the `recon_invalidated` notification email using `{{ name }}` templates.
pub fn build_reconciliation_invalidated_email(input: &ReconInvalidatedEmailInput<'_>) -> RenderedNotificationEmail {
    let books_url = format!("{}/reconciliation", input.app_origin.trim_end_matches('/'));
    let greeting = recipient_greeting(input.recipient_name, input.recipient_email);
    let reason = humanize_stale_reason(input.stale_reason);

    let mut text_vals = HashMap::new();
    text_vals.insert("recipient_name", greeting.clone());
    text_vals.insert("account_name", input.account_name.trim().to_owned());
    text_vals.insert("period_name", input.period_name.trim().to_owned());
    text_vals.insert("stale_reason", reason.clone());
    text_vals.insert("books_url", books_url.clone());

    let mut html_vals = HashMap::new();
    html_vals.insert("recipient_name", escape_html(&greeting));
    html_vals.insert("account_name", escape_html(input.account_name.trim()));
    html_vals.insert("period_name", escape_html(input.period_name.trim()));
    html_vals.insert("stale_reason", escape_html(&reason));
    html_vals.insert("books_url", escape_html(&books_url));

    let subject = sanitize_header_display_name(&render_merge_template(RECON_INVALIDATED_SUBJECT_TEMPLATE, &text_vals));
    let text_body = render_merge_template(RECON_INVALIDATED_TEXT_TEMPLATE, &text_vals);
    let html_body = render_merge_template(RECON_INVALIDATED_HTML_TEMPLATE, &html_vals);

    RenderedNotificationEmail {
        kind: EmailKind::ReconciliationInvalidated,
        from: format_books_from("", input.from_email),
        to: vec![input.recipient_email.trim().to_owned()],
        subject,
        text_body,
        html_body,
    }
}

// ── Mobile push message building & Expo ticket inspection ────────────────────

/// One Expo Push API message payload (serialized directly to Expo `/push/send`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpoPushMessage {
    pub to: String,
    pub title: String,
    pub body: String,
    pub sound: String,
    #[serde(rename = "channelId")]
    pub channel_id: String,
    pub data: Value,
}

/// Content of a push notification before per-device token expansion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushNotificationContent {
    pub notification_type: NotificationType,
    pub title: String,
    pub body: String,
    pub data: Value,
    pub metadata: Value,
}

impl PushNotificationContent {
    /// Expands this notification into one [`ExpoPushMessage`] per device token.
    pub fn into_expo_messages(&self, tokens: &[String]) -> Vec<ExpoPushMessage> {
        tokens
            .iter()
            .map(|token| ExpoPushMessage {
                to: token.clone(),
                title: self.title.clone(),
                body: self.body.clone(),
                sound: "default".to_owned(),
                channel_id: "payments".to_owned(),
                data: self.data.clone(),
            })
            .collect()
    }
}

/// Builds the `invoice_paid` push notification:
/// - title: `"Invoice paid"`
/// - body: `"<amount> paid by <customer>."`
/// - data: `{ "path": "/invoices/<id>", "invoice_id": "<id>", "notification_type": "invoice_paid" }`
pub fn build_invoice_paid_push(
    invoice_id: Uuid,
    contact_name: Option<&str>,
    amount_cents: Cents,
    currency: &str,
) -> PushNotificationContent {
    let customer = contact_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Customer");
    let formatted = format_money(amount_cents, currency);
    let data = json!({
        "path": format!("/invoices/{invoice_id}"),
        "invoice_id": invoice_id,
        "notification_type": NotificationType::InvoicePaid.as_str(),
    });
    let metadata = json!({
        "invoice_id": invoice_id,
        "notification_type": NotificationType::InvoicePaid.as_str(),
    });
    PushNotificationContent {
        notification_type: NotificationType::InvoicePaid,
        title: "Invoice paid".to_owned(),
        body: format!("{formatted} paid by {customer}."),
        data,
        metadata,
    }
}

/// Builds the `invoice_overdue` push notification:
/// - title: `"Invoice overdue"`
/// - body: `"<customer> is overdue for <amount>."`
/// - data: `{ "path": "/invoices/<id>", "invoice_id": "<id>", "notification_type": "invoice_overdue" }`
pub fn build_invoice_overdue_push(
    invoice_id: Uuid,
    contact_name: Option<&str>,
    amount_cents: Cents,
    currency: &str,
    severity: Option<&str>,
) -> PushNotificationContent {
    let customer = contact_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Customer");
    let formatted = format_money(amount_cents, currency);
    let data = json!({
        "path": format!("/invoices/{invoice_id}"),
        "invoice_id": invoice_id,
        "notification_type": NotificationType::InvoiceOverdue.as_str(),
    });
    let mut metadata = json!({
        "invoice_id": invoice_id,
        "notification_type": NotificationType::InvoiceOverdue.as_str(),
    });
    if let Some(sev) = severity.map(str::trim).filter(|s| !s.is_empty()) {
        metadata["severity"] = json!(sev);
    }
    PushNotificationContent {
        notification_type: NotificationType::InvoiceOverdue,
        title: "Invoice overdue".to_owned(),
        body: format!("{customer} is overdue for {formatted}."),
        data,
        metadata,
    }
}

/// One Expo Push API ticket returned in `data[]` for a sent message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpoPushTicket {
    pub status: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub details: Option<ExpoPushTicketDetails>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpoPushTicketDetails {
    #[serde(default)]
    pub error: Option<String>,
}

/// One failed token extracted from an Expo Push API response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTokenFailure {
    pub token: String,
    pub error: String,
}

/// Pairs `tokens` with positional `tickets` returned by Expo and returns all
/// failed deliveries. Any missing ticket defaults to `"unknown_error"`.
pub fn extract_push_failures(tokens: &[String], tickets: &[ExpoPushTicket]) -> Vec<PushTokenFailure> {
    let mut failures = Vec::new();
    for (idx, token) in tokens.iter().enumerate() {
        let ticket = tickets.get(idx);
        if ticket.is_some_and(|t| t.status == "ok") {
            continue;
        }
        let error = ticket
            .and_then(|t| {
                t.details
                    .as_ref()
                    .and_then(|d| d.error.as_deref())
                    .or(t.message.as_deref())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown_error")
            .to_owned();
        failures.push(PushTokenFailure {
            token: token.clone(),
            error,
        });
    }
    failures
}

/// Returns every token Expo reported as `DeviceNotRegistered` so callers can
/// clear those stale tokens from `device_push_tokens`.
pub fn unregistered_tokens(failures: &[PushTokenFailure]) -> Vec<String> {
    let mut out = Vec::new();
    for f in failures {
        if f.error == "DeviceNotRegistered" && !out.contains(&f.token) {
            out.push(f.token.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn catalogue_defaults_match_rails_spec() {
        assert_eq!(CATALOGUE.len(), NotificationType::ALL.len());
        assert_eq!(
            NotificationType::ReconInvalidated.default_enabled(NotificationChannel::Email),
            Some(true)
        );
        assert_eq!(
            NotificationType::PeriodClosed.default_enabled(NotificationChannel::Email),
            Some(false)
        );
        assert_eq!(
            NotificationType::PeriodReopened.default_enabled(NotificationChannel::Email),
            Some(true)
        );
        assert_eq!(
            NotificationType::WeeklyHealth.default_enabled(NotificationChannel::Email),
            Some(true)
        );
        assert_eq!(
            NotificationType::PaymentInitiated.default_enabled(NotificationChannel::Email),
            Some(true)
        );
        assert_eq!(
            NotificationType::PaymentFailed.default_enabled(NotificationChannel::Email),
            Some(true)
        );
        assert_eq!(
            NotificationType::InvoicePaid.default_enabled(NotificationChannel::Push),
            Some(true)
        );
        assert_eq!(
            NotificationType::InvoiceOverdue.default_enabled(NotificationChannel::Push),
            Some(true)
        );

        // Unsupported channel pairs return None.
        assert_eq!(
            NotificationType::PeriodClosed.default_enabled(NotificationChannel::Push),
            None
        );
        assert_eq!(
            NotificationType::InvoicePaid.default_enabled(NotificationChannel::Email),
            None
        );
        assert_eq!(
            NotificationType::InvoiceOverdue.default_enabled(NotificationChannel::Email),
            None
        );

        // Permissions match Rails: Admin for email notices, Control for mobile invoice push.
        assert_eq!(
            NotificationType::ReconInvalidated.required_permission(),
            Permission::Admin
        );
        assert_eq!(NotificationType::PeriodClosed.required_permission(), Permission::Admin);
        assert_eq!(
            NotificationType::PeriodReopened.required_permission(),
            Permission::Admin
        );
        assert_eq!(NotificationType::WeeklyHealth.required_permission(), Permission::Admin);
        assert_eq!(
            NotificationType::PaymentInitiated.required_permission(),
            Permission::Admin
        );
        assert_eq!(NotificationType::PaymentFailed.required_permission(), Permission::Admin);
        assert_eq!(NotificationType::InvoicePaid.required_permission(), Permission::Control);
        assert_eq!(
            NotificationType::InvoiceOverdue.required_permission(),
            Permission::Control
        );
    }

    #[test]
    fn expo_push_token_validation_accepts_valid_and_rejects_invalid() {
        assert_eq!(
            validate_expo_push_token("ExponentPushToken[abc123_XYZ-9]").unwrap(),
            "ExponentPushToken[abc123_XYZ-9]"
        );
        assert_eq!(
            validate_expo_push_token("  ExpoPushToken[tok.42:part+a/b=]  ").unwrap(),
            "ExpoPushToken[tok.42:part+a/b=]"
        );

        assert_eq!(validate_expo_push_token(""), Err(PushTokenError::Empty));
        assert_eq!(validate_expo_push_token("   "), Err(PushTokenError::Empty));
        assert_eq!(
            validate_expo_push_token("ExponentPushToken[]"),
            Err(PushTokenError::InvalidFormat)
        );
        assert_eq!(
            validate_expo_push_token("ExpoPushToken[bad space]"),
            Err(PushTokenError::InvalidFormat)
        );
        assert_eq!(
            validate_expo_push_token("fcm-raw-token-123"),
            Err(PushTokenError::InvalidFormat)
        );
        assert_eq!(
            validate_expo_push_token("ExponentPushToken[abc]extra"),
            Err(PushTokenError::InvalidFormat)
        );
        let too_long = format!("ExponentPushToken[{}]", "a".repeat(250));
        assert_eq!(validate_expo_push_token(&too_long), Err(PushTokenError::TooLong));
    }

    #[test]
    fn email_templates_render_with_merge_tokens_and_escape_html() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        let closed = build_period_closed_email(&PeriodNotificationEmailInput {
            from_email: "hello@visibooks.app",
            app_origin: "https://app.example.test/",
            recipient_email: "owner@northwind.test",
            recipient_name: "Casey <Owner>",
            period_name: "Jan 2026 & Q1",
            start_date: start,
            end_date: end,
            actor_name: "Morgan <Admin>",
        });
        assert_eq!(closed.kind, EmailKind::PeriodClosed);
        assert_eq!(closed.subject, "Period closed: Jan 2026 & Q1");
        assert!(closed.text_body.contains("Hi Casey <Owner>,"));
        assert!(closed.text_body.contains("2026-01-01 — 2026-01-31"));
        assert!(closed.text_body.contains("https://app.example.test/periods"));
        assert!(!closed.text_body.contains("{{"));
        assert!(closed.html_body.contains("Casey &lt;Owner&gt;"));
        assert!(closed.html_body.contains("Jan 2026 &amp; Q1"));
        assert!(!closed.html_body.contains("{{"));

        let reopened = build_period_reopened_email(&PeriodNotificationEmailInput {
            from_email: "hello@visibooks.app",
            app_origin: "https://app.example.test",
            recipient_email: "owner@northwind.test",
            recipient_name: "",
            period_name: "Jan 2026",
            start_date: start,
            end_date: end,
            actor_name: "owner@northwind.test",
        });
        assert_eq!(reopened.kind, EmailKind::PeriodReopened);
        assert_eq!(reopened.subject, "Period reopened: Jan 2026");
        assert!(reopened.text_body.contains("Hi owner@northwind.test,"));
        assert!(!reopened.text_body.contains("{{"));

        let recon = build_reconciliation_invalidated_email(&ReconInvalidatedEmailInput {
            from_email: "hello@visibooks.app",
            app_origin: "https://app.example.test",
            recipient_email: "owner@northwind.test",
            recipient_name: "Casey",
            account_name: "Operating Checking",
            period_name: "Jan 2026",
            stale_reason: "entry_reversed",
        });
        assert_eq!(recon.kind, EmailKind::ReconciliationInvalidated);
        assert_eq!(recon.subject, "Reconciliation invalidated: Operating Checking");
        assert!(recon.text_body.contains("Reason:  Entry reversed"));
        assert!(recon.text_body.contains("https://app.example.test/reconciliation"));
        assert!(!recon.text_body.contains("{{"));
    }

    #[test]
    fn mobile_push_builders_match_rails_copy_and_paths() {
        let inv_id = Uuid::parse_str("01950000-0000-7000-8000-000000000042").unwrap();
        let paid = build_invoice_paid_push(inv_id, Some("Northwind Builders"), Cents(125_000), "USD");
        assert_eq!(paid.title, "Invoice paid");
        assert_eq!(paid.body, "$1,250.00 paid by Northwind Builders.");
        assert_eq!(paid.data["path"], format!("/invoices/{inv_id}"));
        assert_eq!(paid.data["invoice_id"], inv_id.to_string());
        assert_eq!(paid.data["notification_type"], "invoice_paid");

        let msgs = paid.into_expo_messages(&["ExponentPushToken[tok1]".into()]);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].to, "ExponentPushToken[tok1]");
        assert_eq!(msgs[0].sound, "default");
        assert_eq!(msgs[0].channel_id, "payments");

        let overdue = build_invoice_overdue_push(inv_id, None, Cents(90_000), "EUR", Some("urgent"));
        assert_eq!(overdue.title, "Invoice overdue");
        assert_eq!(overdue.body, "Customer is overdue for EUR 900.00.");
        assert_eq!(overdue.data["path"], format!("/invoices/{inv_id}"));
        assert_eq!(overdue.metadata["severity"], "urgent");
    }

    #[test]
    fn extract_push_failures_identifies_unregistered_tokens() {
        let tokens = vec![
            "ExponentPushToken[good1]".to_owned(),
            "ExponentPushToken[stale1]".to_owned(),
            "ExponentPushToken[err1]".to_owned(),
        ];
        let tickets = vec![
            ExpoPushTicket {
                status: "ok".into(),
                id: Some("r1".into()),
                message: None,
                details: None,
            },
            ExpoPushTicket {
                status: "error".into(),
                id: None,
                message: Some("not registered".into()),
                details: Some(ExpoPushTicketDetails {
                    error: Some("DeviceNotRegistered".into()),
                }),
            },
            ExpoPushTicket {
                status: "error".into(),
                id: None,
                message: Some("MessageTooBig".into()),
                details: None,
            },
        ];
        let failures = extract_push_failures(&tokens, &tickets);
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].token, "ExponentPushToken[stale1]");
        assert_eq!(failures[0].error, "DeviceNotRegistered");
        assert_eq!(failures[1].token, "ExponentPushToken[err1]");
        assert_eq!(failures[1].error, "MessageTooBig");
        assert_eq!(unregistered_tokens(&failures), vec!["ExponentPushToken[stale1]"]);
    }

    proptest! {
        #[test]
        fn valid_expo_tokens_always_round_trip(
            prefix in prop_oneof![Just("ExponentPushToken"), Just("ExpoPushToken")],
            payload in "[A-Za-z0-9_.:+/=-]{1,64}",
        ) {
            let raw = format!("{prefix}[{payload}]");
            let parsed = validate_expo_push_token(&raw).unwrap();
            prop_assert_eq!(parsed, raw);
        }

        #[test]
        fn invoice_paid_push_never_panics_and_carries_invoice_path(
            cents in -10_000_000_000i64..10_000_000_000i64,
            currency in prop_oneof![Just("USD"), Just("EUR"), Just("GBP"), Just("CAD")],
        ) {
            let id = Uuid::now_v7();
            let push = build_invoice_paid_push(id, Some("Test Customer"), Cents(cents), currency);
            let expected_path = format!("/invoices/{id}");
            prop_assert_eq!(push.title, "Invoice paid");
            prop_assert_eq!(push.data["path"].as_str(), Some(expected_path.as_str()));
            prop_assert!(push.body.ends_with(" paid by Test Customer."));
        }
    }
}
