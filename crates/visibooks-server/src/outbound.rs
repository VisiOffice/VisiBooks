//! Outbound network switch (`VISIBOOKS_OUTBOUND=off|on`), background worker
//! spawn plan, and structured logging format configuration (issue #6).
//!
//! When `VISIBOOKS_OUTBOUND=off` (the default in deploy configuration), the
//! server guarantees that no outbound delivery client is constructed or called:
//! - Email (`Mailer`) uses [`DisabledMailer`] (never constructs `SesMailer`).
//! - Mobile push (`ExpoPush`) uses [`DisabledExpoPush`].
//! - Outbound webhooks (`WebhookHttpClient`) use [`DisabledWebhookHttpClient`].
//! - Stripe (`StripePayouts` / `StripeConnect`) use unconfigured stubs.
//! - AWS SES SNS cert/subscription fetches (`SnsHttpClient`) use
//!   [`DisabledSnsHttpClient`].
//! - Cloud receipt OCR (`Ocr`) uses [`UnconfiguredOcr`].
//! - Outbound-delivering background workers (`OutboxRetryWorker`,
//!   `PushOutboxWorker`, `StatementScheduleWorker`, `ReminderWorker`,
//!   `WebhookWorker`, `WeeklyHealthDigestWorker`, `DailyDigestWorker`) do not
//!   spawn so queued items are not burned through or marked failed while
//!   outbound is switched off.
//!
//! Health (`/health`), sign-in, local storage, local receipt PDF text
//! extraction, daily health snapshots, billing-plan ledger posting, and all
//! ledger/API commands keep working normally.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use clap::ValueEnum;

use crate::AppState;
use crate::expo_push::DisabledExpoPush;
use crate::mailer::{DisabledMailer, MailConfig};
use crate::receipt_extractor::UnconfiguredOcr;
use crate::ses_webhook::DisabledSnsHttpClient;
use crate::stripe_connect::UnconfiguredStripeConnect;
use crate::stripe_payouts::UnconfiguredStripePayouts;
use crate::webhook_client::DisabledWebhookHttpClient;

/// Master switch controlling outbound network delivery (`VISIBOOKS_OUTBOUND`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum OutboundMode {
    /// Disable all outbound delivery (email, push, webhooks, Stripe, SNS cert
    /// fetches, cloud OCR) and do not spawn outbound-delivering workers.
    Off,
    /// Allow configured outbound transports and workers to run normally.
    #[default]
    On,
}

impl OutboundMode {
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::On)
    }

    pub fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
        }
    }
}

impl fmt::Display for OutboundMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OutboundMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "on" => Ok(Self::On),
            other => Err(format!(
                "invalid VISIBOOKS_OUTBOUND value {other:?}; expected 'off' or 'on'"
            )),
        }
    }
}

/// Output format for server logs written to stdout (`VISIBOOKS_LOG_FORMAT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum LogFormat {
    /// Human-readable text logs (default for local development).
    #[default]
    #[value(alias = "pretty")]
    Text,
    /// Structured JSON logs to stdout (default in container / Kamal deploys).
    Json,
}

impl LogFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}

impl fmt::Display for LogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LogFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "text" | "pretty" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => Err(format!(
                "invalid VISIBOOKS_LOG_FORMAT value {other:?}; expected 'text' or 'json'"
            )),
        }
    }
}

/// Which background workers the server spawns at startup for a given
/// [`OutboundMode`] and hosted-organisations configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerSpawnPlan {
    // Outbound-delivering workers: skipped when `VISIBOOKS_OUTBOUND=off`.
    pub email_outbox_retry: bool,
    pub push_outbox: bool,
    pub statement_schedule: bool,
    pub invoice_reminders: bool,
    pub webhook_delivery: bool,
    pub weekly_health_digest: bool,
    pub daily_digest: bool,
    // Local-only workers: run regardless of `VISIBOOKS_OUTBOUND`.
    pub billing_plans: bool,
    pub health_snapshots: bool,
    pub receipt_extraction: bool,
    // Hosted suite membership sync: runs when suite organisations is configured.
    pub membership_reconciler: bool,
}

impl WorkerSpawnPlan {
    pub fn for_mode(outbound: OutboundMode, has_organisations: bool) -> Self {
        let send = outbound.is_enabled();
        Self {
            email_outbox_retry: send,
            push_outbox: send,
            statement_schedule: send,
            invoice_reminders: send,
            webhook_delivery: send,
            weekly_health_digest: send,
            daily_digest: send,
            billing_plans: true,
            health_snapshots: true,
            receipt_extraction: true,
            membership_reconciler: has_organisations,
        }
    }

    /// Names of workers intentionally skipped because `VISIBOOKS_OUTBOUND=off`.
    pub fn skipped_outbound_workers(&self) -> Vec<&'static str> {
        let mut skipped = Vec::new();
        if !self.email_outbox_retry {
            skipped.push("outbox_retry");
        }
        if !self.push_outbox {
            skipped.push("push_outbox");
        }
        if !self.statement_schedule {
            skipped.push("statement_schedule");
        }
        if !self.invoice_reminders {
            skipped.push("invoice_reminders");
        }
        if !self.webhook_delivery {
            skipped.push("webhook_delivery");
        }
        if !self.weekly_health_digest {
            skipped.push("weekly_health_digest");
        }
        if !self.daily_digest {
            skipped.push("daily_digest");
        }
        skipped
    }
}

/// Replaces every outbound transport on `state` with its non-network disabled
/// or unconfigured implementation.
pub fn apply_outbound_off(state: &mut AppState, mail_config: MailConfig) {
    state.mailer = Arc::new(DisabledMailer::new(mail_config));
    state.expo_push = Arc::new(DisabledExpoPush);
    state.webhook_http = Arc::new(DisabledWebhookHttpClient);
    state.stripe_payouts = Arc::new(UnconfiguredStripePayouts);
    state.stripe_connect = Arc::new(UnconfiguredStripeConnect);
    state.ses_webhook.sns_client = Arc::new(DisabledSnsHttpClient);
    state.receipt_ocr = Arc::new(UnconfiguredOcr);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_mode_parses_off_and_on_case_insensitively() {
        assert_eq!("off".parse::<OutboundMode>().unwrap(), OutboundMode::Off);
        assert_eq!("OFF".parse::<OutboundMode>().unwrap(), OutboundMode::Off);
        assert_eq!("on".parse::<OutboundMode>().unwrap(), OutboundMode::On);
        assert_eq!("On".parse::<OutboundMode>().unwrap(), OutboundMode::On);
        assert!("maybe".parse::<OutboundMode>().is_err());
    }

    #[test]
    fn log_format_parses_text_pretty_and_json() {
        assert_eq!("text".parse::<LogFormat>().unwrap(), LogFormat::Text);
        assert_eq!("pretty".parse::<LogFormat>().unwrap(), LogFormat::Text);
        assert_eq!("json".parse::<LogFormat>().unwrap(), LogFormat::Json);
        assert_eq!("JSON".parse::<LogFormat>().unwrap(), LogFormat::Json);
        assert!("xml".parse::<LogFormat>().is_err());
    }

    #[test]
    fn worker_plan_skips_outbound_workers_when_off_and_keeps_local_workers() {
        let off = WorkerSpawnPlan::for_mode(OutboundMode::Off, false);
        assert!(!off.email_outbox_retry);
        assert!(!off.push_outbox);
        assert!(!off.statement_schedule);
        assert!(!off.invoice_reminders);
        assert!(!off.webhook_delivery);
        assert!(!off.weekly_health_digest);
        assert!(!off.daily_digest);
        assert!(off.billing_plans);
        assert!(off.health_snapshots);
        assert!(off.receipt_extraction);
        assert!(!off.membership_reconciler);
        assert_eq!(
            off.skipped_outbound_workers(),
            vec![
                "outbox_retry",
                "push_outbox",
                "statement_schedule",
                "invoice_reminders",
                "webhook_delivery",
                "weekly_health_digest",
                "daily_digest",
            ]
        );

        let on = WorkerSpawnPlan::for_mode(OutboundMode::On, true);
        assert!(on.email_outbox_retry);
        assert!(on.push_outbox);
        assert!(on.statement_schedule);
        assert!(on.invoice_reminders);
        assert!(on.webhook_delivery);
        assert!(on.weekly_health_digest);
        assert!(on.daily_digest);
        assert!(on.billing_plans);
        assert!(on.health_snapshots);
        assert!(on.receipt_extraction);
        assert!(on.membership_reconciler);
        assert!(on.skipped_outbound_workers().is_empty());
    }
}
