//! Feed health rules: balance drift, balance check availability, disconnected
//! or stalled connections, feed cadence, pre-ledger pending rows, provider
//! status/amount disagreements, provider acknowledgements, and stale-feed
//! detection with cross-feed waiting hints.
//!
//! Pure domain rules: no I/O, no clock, and no database.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::AccountSubType;
use crate::bank_transaction::TransactionStatus;
use crate::connection::{ConnectionStatus, Provider};
use crate::invariants::{
    AccountBalanceSnapshot, CHECK_FEEDS_ARE_CURRENT, CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS, CHECK_PENDING_ROWS_CAN_POST,
    CHECK_PROVIDER_AGREES_WITH_THE_ROW, CheckFailure, CheckOutcome, Severity,
};

/// Canonical invariant check names added by issue #46.
pub const CHECK_BANK_BALANCE_DRIFT: &str = "bank_balance_drift";
pub const CHECK_BALANCE_CHECK_UNAVAILABLE: &str = "balance_check_unavailable";
pub const CHECK_DISCONNECTED_FEED: &str = "disconnected_feed";

/// Maximum absolute balance drift (inclusive) tolerated before flagging (1 cent).
pub const BALANCE_DRIFT_TOLERANCE_CENTS: i64 = 1;

/// Maximum age in days of a stored feed balance to be eligible for drift checks.
pub const BALANCE_STALE_AFTER_DAYS: i64 = 3;

/// Provider `balance_error` sentinel indicating the connection lacks balances permission.
pub const BALANCES_PERMISSION_MISSING: &str = "balances_permission_missing";

/// Days without a sync before a non-disabled, non-error connection is flagged stalled.
pub const FEED_STALLED_AFTER_DAYS: i64 = 5;

/// Cadence calculation constants for `feeds_are_current`.
pub const CADENCE_MAX_DATES: usize = 40;
pub const CADENCE_MIN_DATES: usize = 5;
pub const CADENCE_GAP_MULTIPLIER: i64 = 4;
pub const CADENCE_MIN_THRESHOLD_DAYS: i64 = 10;

/// Stale-feed thresholds (`feed_account.stale`).
pub const STALE_FEED_AFTER_DAYS: i64 = 21;
pub const STALE_COMPANY_ACTIVE_WITHIN_DAYS: i64 = 7;

/// Provider acknowledgement note constraints and batch cap.
pub const MIN_ACKNOWLEDGE_NOTE_CHARS: usize = 5;
pub const MAX_ACKNOWLEDGE_NOTE_CHARS: usize = 1_000;
pub const MAX_ACKNOWLEDGE_BATCH: usize = 200;

/// Maximum number of example rows attached to a `provider_agrees_with_the_row` failure.
pub const MAX_PROVIDER_DISAGREEMENT_ROWS: usize = 25;

/// Generic banking words excluded from stale-feed cross-feed keyword matching.
pub const STALE_GENERIC_WORDS: &[&str] = &[
    "checking", "savings", "card", "credit", "account", "business", "bank", "online", "joint", "total", "the", "and",
];

// ── Guidance strings (aligned with Rails Reports::Exceptions::GUIDANCE) ──────

pub const WHY_BANK_BALANCE_DRIFT: &str = "The ledger plus everything still in the inbox doesn't equal what the bank reports, so money moved without a book entry and without a feed row to categorize — a payment nobody recorded, or a transaction the feed never delivered.";
pub const NEXT_STEP_BANK_BALANCE_DRIFT: &str =
    "Compare the account against the bank for the period since it last agreed, and post whatever is missing.";

pub const WHY_BALANCE_CHECK_UNAVAILABLE: &str = "This connection was authorised for transactions only, so the provider never reports a balance and the ledger can't be checked against it. That check is the only thing that catches a provider quietly dropping a transaction — a feed can go on looking healthy while it delivers eight rows out of nine.";
pub const NEXT_STEP_BALANCE_CHECK_UNAVAILABLE: &str = "Reconnect the account and grant the balances permission when the provider asks. Nothing else changes: the same account, history and categorizations are kept.";

pub const WHY_DISCONNECTED_FEED: &str = "The provider has deactivated this connection or stopped delivering. Transactions are no longer arriving, so the ledger will drift further from the bank every day it stays broken.";
pub const NEXT_STEP_DISCONNECTED_FEED: &str = "Reconnect the account from Integrations. Transactions missed while it was down will need to be imported or entered by hand.";

pub const WHY_STALE_FEED: &str = "This feed stopped bringing in transactions while other feeds on the company stayed active. Unmatched transfers or payments referencing it on other feeds may be waiting on missing rows.";
pub const NEXT_STEP_STALE_FEED: &str =
    "Upload a fresh statement or reconnect the feed so missing rows arrive before categorizing related transfers.";

// ── Formatting helpers ────────────────────────────────────────────────────────

/// Formats a signed cent amount with an explicit `+` or `-` prefix, e.g.
/// `Cents(500)` -> `"+$5.00"`, `Cents(-125)` -> `"-$1.25"`.
pub fn format_signed_dollars(cents: Cents) -> String {
    let sign = if cents.is_negative() { "-" } else { "+" };
    let abs = cents.0.unsigned_abs();
    format!("{sign}${}.{:02}", abs / 100, abs % 100)
}

/// Human-readable provider label matching Rails' `provider.humanize` style.
pub fn provider_display_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Csv => "Csv",
        Provider::StripeFc => "Stripe",
        Provider::Mercury => "Mercury",
        Provider::Ramp => "Ramp",
        Provider::StripeBalance => "Stripe balance",
    }
}

// ── Provider verdict parsing & acknowledgements ──────────────────────────────

/// What the upstream provider currently says about an imported transaction row,
/// extracted verbatim from `imported_transactions.raw_payload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderVerdict {
    pub status: String,
    pub amount_cents: Option<Cents>,
}

/// Parses a provider `amount` field from JSON: accepts an integer JSON number
/// or a string matching `^-?[0-9]+$`. Refuses floats and non-numeric strings.
pub fn parse_provider_amount_cents(value: Option<&Value>) -> Option<Cents> {
    match value? {
        Value::Number(n) => n.as_i64().map(Cents),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let bytes = trimmed.as_bytes();
            let digits = if bytes[0] == b'-' { &bytes[1..] } else { bytes };
            if digits.is_empty() || !digits.iter().all(|b| b.is_ascii_digit()) {
                return None;
            }
            trimmed.parse::<i64>().ok().map(Cents)
        }
        _ => None,
    }
}

/// Extracts the provider's reported status and optional integer cent amount
/// from `raw_payload`. Returns `None` when `raw_payload` has no non-blank
/// `"status"` string.
pub fn extract_provider_verdict(raw_payload: &Value) -> Option<ProviderVerdict> {
    let obj = raw_payload.as_object()?;
    let status = obj.get("status")?.as_str()?.trim();
    if status.is_empty() {
        return None;
    }
    let amount_cents = parse_provider_amount_cents(obj.get("amount"));
    Some(ProviderVerdict {
        status: status.to_owned(),
        amount_cents,
    })
}

/// Returns true iff `latest_ack` answers the exact `(status, amount_cents)` in
/// `verdict`. If the provider later changes either status or amount, the old
/// acknowledgement no longer silences the row.
pub fn is_verdict_acknowledged(verdict: &ProviderVerdict, latest_ack: Option<(&str, Option<Cents>)>) -> bool {
    latest_ack
        .is_some_and(|(ack_status, ack_amount)| ack_status == verdict.status && ack_amount == verdict.amount_cents)
}

/// Legacy Rails acknowledgement embedded inside `raw_payload["visibooks"]`,
/// extracted during Rails import so imported books keep their sign-offs in the
/// dedicated `provider_acknowledgements` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyRailsAck {
    pub provider_status: String,
    pub provider_amount_cents: Option<Cents>,
    pub note: String,
    pub acknowledged_at: Option<DateTime<Utc>>,
    pub acknowledged_by_rails_user_id: Option<i64>,
}

/// Extracts a legacy Rails `raw_payload["visibooks"]` acknowledgement if one
/// is present with a non-blank `acknowledged_status`.
pub fn extract_legacy_rails_ack(raw_payload: &Value) -> Option<LegacyRailsAck> {
    let vb = raw_payload.as_object()?.get("visibooks")?.as_object()?;
    let status = vb.get("acknowledged_status")?.as_str()?.trim();
    if status.is_empty() {
        return None;
    }
    let amount_cents = parse_provider_amount_cents(vb.get("acknowledged_amount_minor"));
    let raw_note = vb.get("note").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let note = if raw_note.chars().count() >= MIN_ACKNOWLEDGE_NOTE_CHARS {
        raw_note.chars().take(MAX_ACKNOWLEDGE_NOTE_CHARS).collect()
    } else if raw_note.is_empty() {
        "Imported Rails acknowledgement".to_owned()
    } else {
        format!("Imported: {raw_note}")
    };
    let acknowledged_at = vb
        .get("acknowledged_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    let acknowledged_by_rails_user_id = vb.get("acknowledged_by").and_then(|v| match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    });

    Some(LegacyRailsAck {
        provider_status: status.to_owned(),
        provider_amount_cents: amount_cents,
        note,
        acknowledged_at,
        acknowledged_by_rails_user_id,
    })
}

/// Validation errors for `bank_transaction.acknowledge_provider`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AcknowledgeError {
    #[error("say what was checked — a statement date, a receipt (at least 5 characters)")]
    NoteRequired,
    #[error("acknowledgement note exceeds maximum length of {MAX_ACKNOWLEDGE_NOTE_CHARS} characters")]
    NoteTooLong,
    #[error("the provider has not reported this row as void or changed")]
    NothingToAcknowledge,
}

impl AcknowledgeError {
    pub const fn code(&self) -> &'static str {
        match self {
            AcknowledgeError::NoteRequired => "note_required",
            AcknowledgeError::NoteTooLong => "note_too_long",
            AcknowledgeError::NothingToAcknowledge => "nothing_to_acknowledge",
        }
    }
}

/// Validates and trims an acknowledgement note (must be 5..=1000 characters).
pub fn validate_acknowledge_note(raw: &str) -> Result<String, AcknowledgeError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len < MIN_ACKNOWLEDGE_NOTE_CHARS {
        return Err(AcknowledgeError::NoteRequired);
    }
    if len > MAX_ACKNOWLEDGE_NOTE_CHARS {
        return Err(AcknowledgeError::NoteTooLong);
    }
    Ok(trimmed.to_owned())
}

/// Appends `"Confirmed: <note>"` to a transaction's existing memo using `" · "`
/// separator (matching Rails `AcknowledgeProviderStatus`).
pub fn append_confirmed_memo(existing_memo: Option<&str>, note: &str) -> String {
    let suffix = format!("Confirmed: {note}");
    match existing_memo.map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing) => format!("{existing} · {suffix}"),
        None => suffix,
    }
}

// ── 1. bank_balance_drift ────────────────────────────────────────────────────

/// Input describing one mapped feed account that has a stored provider balance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceDriftFeedInput {
    pub feed_account_id: Uuid,
    pub feed_name: String,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub provider_balance: Cents,
    pub balance_as_of: DateTime<Utc>,
    /// Net posted+reversed GL balance (`debit - credit`) on `account_id`.
    pub book_balance: Cents,
    /// Sum of `amount_cents` for `status = 'pending'` rows on `feed_account_id`.
    pub pending_sum: Cents,
}

/// One feed whose stored provider balance disagrees with `book + pending` by
/// more than 1 cent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceDriftItem {
    pub feed_account_id: Uuid,
    pub name: String,
    pub account_id: Uuid,
    pub account: String,
    pub provider_balance_cents: Cents,
    pub book_balance_cents: Cents,
    pub pending_cents: Cents,
    pub drift_cents: Cents,
    pub drift_abs_cents: Cents,
    pub balance_as_of: DateTime<Utc>,
    pub title: String,
}

/// Evaluates `bank_balance_drift` across mapped feeds with stored balances.
///
/// Only feeds with `balance_as_of >= now - 3 days` are checked.
/// `drift = provider_balance - (book_balance + pending_sum)`; reported when
/// `|drift| > 1` cent.
pub fn evaluate_bank_balance_drift(feeds: &[BalanceDriftFeedInput], now: DateTime<Utc>) -> Vec<BalanceDriftItem> {
    let cutoff = now - Duration::days(BALANCE_STALE_AFTER_DAYS);
    let mut items: Vec<BalanceDriftItem> = feeds
        .iter()
        .filter(|f| f.balance_as_of >= cutoff)
        .filter_map(|f| {
            let expected = f.book_balance + f.pending_sum;
            let drift = f.provider_balance - expected;
            if drift.0.abs() <= BALANCE_DRIFT_TOLERANCE_CENTS {
                return None;
            }
            let display_name = if f.feed_name.trim().is_empty() {
                f.account_name.clone()
            } else {
                f.feed_name.clone()
            };
            let title = format!(
                "{display_name} is off {} against the bank",
                format_signed_dollars(drift)
            );
            Some(BalanceDriftItem {
                feed_account_id: f.feed_account_id,
                name: display_name,
                account_id: f.account_id,
                account: format!("{} {}", f.account_number, f.account_name),
                provider_balance_cents: f.provider_balance,
                book_balance_cents: f.book_balance,
                pending_cents: f.pending_sum,
                drift_cents: drift,
                drift_abs_cents: drift.abs(),
                balance_as_of: f.balance_as_of,
                title,
            })
        })
        .collect();

    items.sort_by(|a, b| {
        b.drift_abs_cents
            .cmp(&a.drift_abs_cents)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.feed_account_id.cmp(&b.feed_account_id))
    });
    items
}

/// Invariant check `bank_balance_drift` (`Severity::Warning`).
pub fn check_bank_balance_drift(feeds: &[BalanceDriftFeedInput], now: DateTime<Utc>) -> CheckOutcome {
    let items = evaluate_bank_balance_drift(feeds, now);
    if items.is_empty() {
        return CheckOutcome::Passed;
    }

    let summary = if items.len() == 1 {
        items[0].title.clone()
    } else {
        format!("{} feed(s) are off against the bank balance", items.len())
    };
    let evidence_feeds: Vec<Value> = items
        .iter()
        .map(|i| {
            json!({
                "feed_account_id": i.feed_account_id,
                "name": i.name,
                "account_id": i.account_id,
                "account": i.account,
                "provider_balance_minor": i.provider_balance_cents,
                "book_balance_minor": i.book_balance_cents,
                "pending_minor": i.pending_cents,
                "drift_minor": i.drift_cents,
                "amount_minor": i.drift_abs_cents,
                "balance_as_of": i.balance_as_of,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_BANK_BALANCE_DRIFT.to_owned(),
        severity: Severity::Warning,
        summary,
        evidence: json!({ "feeds": evidence_feeds }),
        fix_hint: NEXT_STEP_BANK_BALANCE_DRIFT.to_owned(),
    })
}

// ── 2. balance_check_unavailable ─────────────────────────────────────────────

/// Input describing a feed account for `balance_check_unavailable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceCheckUnavailableInput {
    pub feed_account_id: Uuid,
    pub feed_name: String,
    pub account_id: Option<Uuid>,
    pub account_number: Option<String>,
    pub account_name: Option<String>,
    pub balance_error: Option<String>,
}

/// One mapped feed whose provider lacks the balances permission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BalanceCheckUnavailableItem {
    pub feed_account_id: Uuid,
    pub name: String,
    pub account_id: Uuid,
    pub account: String,
    pub balance_error: String,
    pub title: String,
}

/// Evaluates `balance_check_unavailable`: mapped feeds whose `balance_error` is
/// `"balances_permission_missing"`. Unmapped feeds are ignored.
pub fn evaluate_balance_check_unavailable(feeds: &[BalanceCheckUnavailableInput]) -> Vec<BalanceCheckUnavailableItem> {
    let mut items: Vec<BalanceCheckUnavailableItem> = feeds
        .iter()
        .filter_map(|f| {
            let account_id = f.account_id?;
            let account_name = f.account_name.as_deref()?;
            let err = f.balance_error.as_deref()?;
            if err != BALANCES_PERMISSION_MISSING {
                return None;
            }
            let display_name = if f.feed_name.trim().is_empty() {
                account_name.to_owned()
            } else {
                f.feed_name.clone()
            };
            let account_label = match f.account_number.as_deref() {
                Some(num) if !num.is_empty() => format!("{num} {account_name}"),
                _ => account_name.to_owned(),
            };
            let title = format!("{display_name} can't be checked against the bank balance");
            Some(BalanceCheckUnavailableItem {
                feed_account_id: f.feed_account_id,
                name: display_name,
                account_id,
                account: account_label,
                balance_error: err.to_owned(),
                title,
            })
        })
        .collect();

    items.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.feed_account_id.cmp(&b.feed_account_id))
    });
    items
}

/// Invariant check `balance_check_unavailable` (`Severity::Warning`).
pub fn check_balance_check_unavailable(feeds: &[BalanceCheckUnavailableInput]) -> CheckOutcome {
    let items = evaluate_balance_check_unavailable(feeds);
    if items.is_empty() {
        return CheckOutcome::Passed;
    }

    let summary = if items.len() == 1 {
        items[0].title.clone()
    } else {
        format!("{} feed(s) can't be checked against the bank balance", items.len())
    };
    let evidence_feeds: Vec<Value> = items
        .iter()
        .map(|i| {
            json!({
                "feed_account_id": i.feed_account_id,
                "name": i.name,
                "account_id": i.account_id,
                "account": i.account,
                "balance_error": i.balance_error,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_BALANCE_CHECK_UNAVAILABLE.to_owned(),
        severity: Severity::Warning,
        summary,
        evidence: json!({ "feeds": evidence_feeds }),
        fix_hint: NEXT_STEP_BALANCE_CHECK_UNAVAILABLE.to_owned(),
    })
}

// ── 3. disconnected_feed ─────────────────────────────────────────────────────

/// Input describing one connection for `disconnected_feed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionHealthInput {
    pub connection_id: Uuid,
    pub name: String,
    pub provider: Provider,
    pub status: ConnectionStatus,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

/// One broken (`error`) or stalled (`last_synced_at < now - 5 days`) connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisconnectedFeedItem {
    pub connection_id: Uuid,
    pub name: String,
    pub provider: Provider,
    pub status: ConnectionStatus,
    pub severity: Severity,
    pub broken: bool,
    pub stalled: bool,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub age_days: Option<i64>,
    pub title: String,
}

/// Evaluates `disconnected_feed` across a company's connections.
///
/// Disabled connections are excluded. A connection in `error` state is critical;
/// an active/pending_data connection whose `last_synced_at < now - 5 days` is a
/// warning.
pub fn evaluate_disconnected_feeds(
    connections: &[ConnectionHealthInput],
    now: DateTime<Utc>,
) -> Vec<DisconnectedFeedItem> {
    let today = now.date_naive();
    let stalled_cutoff = now - Duration::days(FEED_STALLED_AFTER_DAYS);

    let mut items: Vec<DisconnectedFeedItem> = connections
        .iter()
        .filter(|c| c.status != ConnectionStatus::Disabled)
        .filter_map(|c| {
            let broken = c.status == ConnectionStatus::Error;
            let stalled = !broken && c.last_synced_at.is_some_and(|t| t < stalled_cutoff);
            if !broken && !stalled {
                return None;
            }

            let age_days = c.last_synced_at.map(|t| (today - t.date_naive()).num_days());
            let provider_label = provider_display_name(c.provider);
            let title = if broken {
                format!("{provider_label} connection needs reconnecting")
            } else {
                let days = age_days.unwrap_or(FEED_STALLED_AFTER_DAYS);
                format!("{provider_label} feed hasn't synced in {days} days")
            };

            Some(DisconnectedFeedItem {
                connection_id: c.connection_id,
                name: c.name.clone(),
                provider: c.provider,
                status: c.status,
                severity: if broken { Severity::Critical } else { Severity::Warning },
                broken,
                stalled,
                last_synced_at: c.last_synced_at,
                last_error: c.last_error.clone(),
                age_days,
                title,
            })
        })
        .collect();

    items.sort_by(|a, b| {
        let sev_ord = |s: Severity| match s {
            Severity::Critical => 0u8,
            Severity::Warning => 1u8,
        };
        sev_ord(a.severity)
            .cmp(&sev_ord(b.severity))
            .then_with(|| b.age_days.unwrap_or(0).cmp(&a.age_days.unwrap_or(0)))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.connection_id.cmp(&b.connection_id))
    });
    items
}

/// Invariant check `disconnected_feed`: `Critical` for connections in `error`,
/// `Warning` for non-error connections not synced in 5+ days.
pub fn check_disconnected_feed(connections: &[ConnectionHealthInput], now: DateTime<Utc>) -> CheckOutcome {
    let items = evaluate_disconnected_feeds(connections, now);
    if items.is_empty() {
        return CheckOutcome::Passed;
    }

    let broken: Vec<&DisconnectedFeedItem> = items.iter().filter(|i| i.broken).collect();
    let stalled: Vec<&DisconnectedFeedItem> = items.iter().filter(|i| i.stalled).collect();

    let to_evidence = |group: &[&DisconnectedFeedItem]| -> Value {
        let rows: Vec<Value> = group
            .iter()
            .map(|i| {
                json!({
                    "connection_id": i.connection_id,
                    "name": i.name,
                    "provider": i.provider,
                    "status": i.status,
                    "last_synced_at": i.last_synced_at,
                    "last_error": i.last_error,
                    "age_days": i.age_days,
                    "title": i.title,
                })
            })
            .collect();
        json!({ "connections": rows })
    };

    let mut failures = Vec::new();
    if !broken.is_empty() {
        let summary = if broken.len() == 1 {
            broken[0].title.clone()
        } else {
            format!("{} feed connection(s) in error state need reconnecting", broken.len())
        };
        failures.push(CheckFailure {
            check: CHECK_DISCONNECTED_FEED.to_owned(),
            severity: Severity::Critical,
            summary,
            evidence: to_evidence(&broken),
            fix_hint: NEXT_STEP_DISCONNECTED_FEED.to_owned(),
        });
    }
    if !stalled.is_empty() {
        let summary = if stalled.len() == 1 {
            stalled[0].title.clone()
        } else {
            format!(
                "{} feed connection(s) haven't synced in {FEED_STALLED_AFTER_DAYS}+ days",
                stalled.len()
            )
        };
        failures.push(CheckFailure {
            check: CHECK_DISCONNECTED_FEED.to_owned(),
            severity: Severity::Warning,
            summary,
            evidence: to_evidence(&stalled),
            fix_hint: NEXT_STEP_DISCONNECTED_FEED.to_owned(),
        });
    }

    CheckOutcome::from_failures(failures)
}

// ── 4. funded_accounts_have_feeds ────────────────────────────────────────────

/// Invariant check `funded_accounts_have_feeds` (`Severity::Warning`):
/// bank/cash/credit_card accounts with a non-zero posted balance and no feed
/// mapped to them.
pub fn check_funded_accounts_have_feeds(
    accounts: &[AccountBalanceSnapshot],
    fed_account_ids: &HashSet<Uuid>,
) -> CheckOutcome {
    let mut missing: Vec<(&AccountBalanceSnapshot, Cents)> = accounts
        .iter()
        .filter(|a| {
            matches!(
                a.sub_type,
                Some(AccountSubType::Bank | AccountSubType::Cash | AccountSubType::CreditCard)
            )
        })
        .filter(|a| !fed_account_ids.contains(&a.totals.account_id))
        .filter_map(|a| {
            let bal = a.totals.net_debit();
            (!bal.is_zero()).then_some((a, bal))
        })
        .collect();

    if missing.is_empty() {
        return CheckOutcome::Passed;
    }

    missing.sort_by(|(a, _), (b, _)| (a.number.as_str(), a.name.as_str()).cmp(&(b.number.as_str(), b.name.as_str())));

    let evidence_accounts: Vec<Value> = missing
        .iter()
        .map(|(a, bal)| {
            json!({
                "account_id": a.totals.account_id,
                "account": format!("{} {}", a.number, a.name),
                "sub_type": a.sub_type.map(AccountSubType::as_str),
                "balance_minor": bal,
            })
        })
        .collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_FUNDED_ACCOUNTS_HAVE_FEEDS.to_owned(),
        severity: Severity::Warning,
        summary: format!(
            "{} funded account(s) carry a balance with no feed attached",
            missing.len()
        ),
        evidence: json!({ "accounts": evidence_accounts }),
        fix_hint: "Spend on these never reaches the ledger. Attach a feed or import a statement.".to_owned(),
    })
}

// ── 5. feeds_are_current ─────────────────────────────────────────────────────

/// Input describing one feed's distinct posting dates for cadence evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedCadenceInput {
    pub feed_account_id: Uuid,
    pub name: String,
    pub distinct_dates_desc: Vec<NaiveDate>,
}

/// Invariant check `feeds_are_current` (`Severity::Warning`):
/// per feed, from up to the 40 most recent distinct posting dates (needs >= 5),
/// typical gap = median non-zero gap (`gaps_sorted[len / 2]`); flagged when
/// `(today - last_row_on) > max(4 * typical, 10)`.
pub fn check_feeds_are_current(feeds: &[FeedCadenceInput], today: NaiveDate) -> CheckOutcome {
    let mut quiet_feeds: Vec<(i64, String, Uuid, Value)> = Vec::new();

    for feed in feeds {
        // Deduplicate and sort descending defensively, then take at most 40 dates.
        let mut dates = feed.distinct_dates_desc.clone();
        dates.sort_unstable_by(|a, b| b.cmp(a));
        dates.dedup();
        dates.truncate(CADENCE_MAX_DATES);

        if dates.len() < CADENCE_MIN_DATES {
            continue;
        }

        let mut gaps: Vec<i64> = dates
            .windows(2)
            .map(|w| (w[0] - w[1]).num_days())
            .filter(|&g| g > 0)
            .collect();
        if gaps.is_empty() {
            continue;
        }
        gaps.sort_unstable();
        let typical = gaps[gaps.len() / 2];
        let last_row_on = dates[0];
        let quiet = (today - last_row_on).num_days();
        let threshold = (typical.saturating_mul(CADENCE_GAP_MULTIPLIER)).max(CADENCE_MIN_THRESHOLD_DAYS);
        if quiet <= threshold {
            continue;
        }

        quiet_feeds.push((
            quiet,
            feed.name.clone(),
            feed.feed_account_id,
            json!({
                "feed_account_id": feed.feed_account_id,
                "name": feed.name,
                "last_row_on": last_row_on,
                "days_quiet": quiet,
                "typical_gap_days": typical,
                "threshold_days": threshold,
            }),
        ));
    }

    if quiet_feeds.is_empty() {
        return CheckOutcome::Passed;
    }

    quiet_feeds.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    let evidence_feeds: Vec<Value> = quiet_feeds.into_iter().map(|(_, _, _, v)| v).collect();

    CheckOutcome::failed(CheckFailure {
        check: CHECK_FEEDS_ARE_CURRENT.to_owned(),
        severity: Severity::Warning,
        summary: format!(
            "{} feed(s) have gone quiet relative to their own cadence",
            evidence_feeds.len()
        ),
        evidence: json!({ "feeds": evidence_feeds }),
        fix_hint: "A feed that stops does not error. Check the connection, or whether the upstream \
                   workflow that produces these rows moved somewhere else."
            .to_owned(),
    })
}

// ── 6. pending_rows_can_post ─────────────────────────────────────────────────

/// Input describing one pending imported transaction for `pending_rows_can_post`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreLedgerPendingRow {
    pub feed_account_id: Uuid,
    pub posted_on: NaiveDate,
}

/// Invariant check `pending_rows_can_post` (`Severity::Warning`):
/// pending rows dated strictly before `ledger_start_date` can never post.
pub fn check_pending_rows_can_post(
    ledger_start_date: Option<NaiveDate>,
    pending_rows: &[PreLedgerPendingRow],
) -> CheckOutcome {
    let Some(start) = ledger_start_date else {
        return CheckOutcome::Passed;
    };

    let mut count: usize = 0;
    let mut earliest: Option<NaiveDate> = None;
    let mut latest: Option<NaiveDate> = None;
    let mut by_feed: BTreeMap<Uuid, usize> = BTreeMap::new();

    for row in pending_rows {
        if row.posted_on < start {
            count += 1;
            earliest = Some(match earliest {
                Some(e) => e.min(row.posted_on),
                None => row.posted_on,
            });
            latest = Some(match latest {
                Some(l) => l.max(row.posted_on),
                None => row.posted_on,
            });
            *by_feed.entry(row.feed_account_id).or_insert(0) += 1;
        }
    }

    if count == 0 {
        return CheckOutcome::Passed;
    }

    CheckOutcome::failed(CheckFailure {
        check: CHECK_PENDING_ROWS_CAN_POST.to_owned(),
        severity: Severity::Warning,
        summary: format!("{count} pending row(s) predate the ledger and can never post"),
        evidence: json!({
            "count": count,
            "ledger_start_date": start,
            "earliest": earliest,
            "latest": latest,
            "by_feed": by_feed,
        }),
        fix_hint: "Sweep them with ignore_pre_ledger (dry run first).".to_owned(),
    })
}

// ── 7. provider_agrees_with_the_row ──────────────────────────────────────────

/// Input describing one imported transaction and its latest acknowledgement
/// (if any) for `provider_agrees_with_the_row`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAgreementRow {
    pub id: Uuid,
    pub feed_account_id: Uuid,
    pub posted_on: NaiveDate,
    pub description: Option<String>,
    pub amount_cents: Cents,
    pub status: TransactionStatus,
    pub raw_payload: Value,
    pub latest_ack_status: Option<String>,
    pub latest_ack_amount_cents: Option<Cents>,
}

/// Invariant check `provider_agrees_with_the_row`:
/// non-pending, non-ignored rows whose provider payload now says `void`
/// (`Severity::Critical`) or `posted` at a different amount (`Severity::Warning`),
/// excluding rows whose latest acknowledgement answers that exact status and
/// amount.
pub fn check_provider_agrees_with_the_row(rows: &[ProviderAgreementRow]) -> CheckOutcome {
    let mut voided: Vec<&ProviderAgreementRow> = Vec::new();
    let mut drifted: Vec<(&ProviderAgreementRow, Cents)> = Vec::new();

    for row in rows {
        if matches!(row.status, TransactionStatus::Pending | TransactionStatus::Ignored) {
            continue;
        }
        let Some(verdict) = extract_provider_verdict(&row.raw_payload) else {
            continue;
        };
        let latest_ack = row
            .latest_ack_status
            .as_deref()
            .map(|s| (s, row.latest_ack_amount_cents));
        if is_verdict_acknowledged(&verdict, latest_ack) {
            continue;
        }

        match verdict.status.as_str() {
            "void" => voided.push(row),
            "posted" => {
                if let Some(provider_amount) = verdict.amount_cents
                    && provider_amount != row.amount_cents
                {
                    drifted.push((row, provider_amount));
                }
            }
            _ => {}
        }
    }

    voided.sort_by(|a, b| b.posted_on.cmp(&a.posted_on).then_with(|| a.id.cmp(&b.id)));
    drifted.sort_by(|(a, _), (b, _)| b.posted_on.cmp(&a.posted_on).then_with(|| a.id.cmp(&b.id)));

    let mut failures = Vec::new();
    if !voided.is_empty() {
        let sample: Vec<Value> = voided
            .iter()
            .take(MAX_PROVIDER_DISAGREEMENT_ROWS)
            .map(|t| {
                json!({
                    "id": t.id,
                    "feed_account_id": t.feed_account_id,
                    "posted_on": t.posted_on,
                    "description": t.description,
                    "amount_minor": t.amount_cents,
                    "row_status": t.status,
                })
            })
            .collect();
        failures.push(CheckFailure {
            check: CHECK_PROVIDER_AGREES_WITH_THE_ROW.to_owned(),
            severity: Severity::Critical,
            summary: format!(
                "{} posted row(s) are authorization holds the bank later voided",
                voided.len()
            ),
            evidence: json!({ "rows": sample }),
            fix_hint: "Check the statement. If the charge is there, the provider reissued it under a new id: \
                       acknowledge_transactions with the statement date clears it. If it is not, reverse or \
                       unresolve the posting, then ignore the row."
                .to_owned(),
        });
    }

    if !drifted.is_empty() {
        let sample: Vec<Value> = drifted
            .iter()
            .take(MAX_PROVIDER_DISAGREEMENT_ROWS)
            .map(|(t, provider_amount)| {
                json!({
                    "id": t.id,
                    "feed_account_id": t.feed_account_id,
                    "posted_on": t.posted_on,
                    "description": t.description,
                    "amount_minor": t.amount_cents,
                    "row_status": t.status,
                    "provider_amount_minor": provider_amount,
                })
            })
            .collect();
        failures.push(CheckFailure {
            check: CHECK_PROVIDER_AGREES_WITH_THE_ROW.to_owned(),
            severity: Severity::Warning,
            summary: format!(
                "{} posted row(s) settled at a different amount than what was booked",
                drifted.len()
            ),
            evidence: json!({ "rows": sample }),
            fix_hint: "The hold was booked; the charge settled for something else. Adjust the entry to the \
                       settled amount, or acknowledge_transactions if the difference has been accounted for elsewhere."
                .to_owned(),
        });
    }

    CheckOutcome::from_failures(failures)
}

// ── 8. Stale feeds (feed_account.stale) ──────────────────────────────────────

/// Input describing one mapped feed account for stale-feed detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleFeedCandidate {
    pub feed_account_id: Uuid,
    pub connection_id: Uuid,
    pub account_id: Uuid,
    pub account_name: String,
    pub feed_name: String,
    pub account_active: bool,
    pub connection_status: ConnectionStatus,
}

/// Minimal pending transaction input for cross-feed waiting-row hint matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRowHintInput {
    pub id: Uuid,
    pub feed_account_id: Uuid,
    pub description: Option<String>,
}

/// One stale feed returned by `feed_account.stale` and `report.feed_health`.
///
/// Per issue #46 ("Don't carry over"), `waiting_ids` is advisory only and never
/// places a hard hold on categorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleFeedItem {
    pub feed_account_id: Uuid,
    pub connection_id: Uuid,
    pub account_id: Uuid,
    /// Mapped GL account name (matches Rails `StaleFeeds::Feed#name`).
    pub name: String,
    pub feed_name: String,
    pub last_on: NaiveDate,
    pub days_stale: i64,
    pub connection_broken: bool,
    pub keywords: Vec<String>,
    pub waiting_ids: Vec<Uuid>,
    pub waiting_count: usize,
    pub waiting_is_suggestion: bool,
}

/// Output of stale-feed evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleFeedsReport {
    pub as_of: NaiveDate,
    pub company_active: bool,
    pub stale_feeds: Vec<StaleFeedItem>,
}

/// Extracts unique lowercase alphabetic words of length >= 4 from `names`,
/// excluding [`STALE_GENERIC_WORDS`], sorted deterministically.
///
/// Example: `"Fastpay"` -> `["fastpay"]`; `"Northstar Platinum Card"` -> `["northstar", "platinum"]`.
pub fn extract_significant_keywords(names: &[&str]) -> Vec<String> {
    let mut words: BTreeSet<String> = BTreeSet::new();
    for raw in names {
        let lower = raw.to_ascii_lowercase();
        let mut current = String::new();
        for ch in lower.chars() {
            if ch.is_ascii_lowercase() {
                current.push(ch);
            } else {
                if current.len() >= 4 && !STALE_GENERIC_WORDS.contains(&current.as_str()) {
                    words.insert(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
            }
        }
        if current.len() >= 4 && !STALE_GENERIC_WORDS.contains(&current.as_str()) {
            words.insert(current);
        }
    }
    words.into_iter().collect()
}

/// Case-insensitive whole-word match (`\b<keyword>\b`) for an ASCII lowercase
/// alphabetic keyword against a transaction description.
pub fn description_matches_keyword(description: &str, keyword: &str) -> bool {
    if keyword.is_empty() {
        return false;
    }
    description
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|token| token.eq_ignore_ascii_case(keyword))
}

/// Evaluates stale feeds (`feed_account.stale`):
/// - Only runs when the company had at least one feed row in the last 7 days
///   (`last_posted_on >= today - 7 days`).
/// - Flags mapped, active-account feeds whose `last_posted_on < today - 21 days`.
/// - Annotates each stale feed with advisory `waiting_ids` from other feeds'
///   pending unlinked rows whose description matches any significant word.
pub fn evaluate_stale_feeds(
    candidates: &[StaleFeedCandidate],
    last_by_feed: &HashMap<Uuid, NaiveDate>,
    pending_rows: &[PendingRowHintInput],
    today: NaiveDate,
) -> StaleFeedsReport {
    let active_cutoff = today - Duration::days(STALE_COMPANY_ACTIVE_WITHIN_DAYS);
    let company_active = last_by_feed.values().any(|&d| d >= active_cutoff);
    if !company_active {
        return StaleFeedsReport {
            as_of: today,
            company_active: false,
            stale_feeds: Vec::new(),
        };
    }

    let stale_cutoff = today - Duration::days(STALE_FEED_AFTER_DAYS);
    let mut stale_feeds: Vec<StaleFeedItem> = candidates
        .iter()
        .filter(|c| c.account_active)
        .filter_map(|c| {
            let &last_on = last_by_feed.get(&c.feed_account_id)?;
            if last_on >= stale_cutoff {
                return None;
            }
            let keywords = extract_significant_keywords(&[&c.account_name, &c.feed_name]);
            let mut waiting_ids: Vec<Uuid> = pending_rows
                .iter()
                .filter(|r| r.feed_account_id != c.feed_account_id)
                .filter(|r| {
                    r.description
                        .as_deref()
                        .is_some_and(|desc| keywords.iter().any(|kw| description_matches_keyword(desc, kw)))
                })
                .map(|r| r.id)
                .collect();
            waiting_ids.sort();
            waiting_ids.dedup();
            let waiting_count = waiting_ids.len();

            Some(StaleFeedItem {
                feed_account_id: c.feed_account_id,
                connection_id: c.connection_id,
                account_id: c.account_id,
                name: c.account_name.clone(),
                feed_name: c.feed_name.clone(),
                last_on,
                days_stale: (today - last_on).num_days(),
                connection_broken: matches!(
                    c.connection_status,
                    ConnectionStatus::Error | ConnectionStatus::Disabled
                ),
                keywords,
                waiting_ids,
                waiting_count,
                waiting_is_suggestion: true,
            })
        })
        .collect();

    stale_feeds.sort_by(|a, b| {
        b.days_stale
            .cmp(&a.days_stale)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.feed_account_id.cmp(&b.feed_account_id))
    });

    StaleFeedsReport {
        as_of: today,
        company_active: true,
        stale_feeds,
    }
}

// ── 9. Unified FeedHealthReport (report.feed_health, consumable by #108) ─────

/// Severity level for `report.feed_health` items (matches future #108 exceptions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedHealthSeverity {
    Critical,
    Warning,
    Info,
}

impl FeedHealthSeverity {
    const fn sort_rank(self) -> u8 {
        match self {
            FeedHealthSeverity::Critical => 0,
            FeedHealthSeverity::Warning => 1,
            FeedHealthSeverity::Info => 2,
        }
    }
}

impl From<Severity> for FeedHealthSeverity {
    fn from(s: Severity) -> Self {
        match s {
            Severity::Critical => FeedHealthSeverity::Critical,
            Severity::Warning => FeedHealthSeverity::Warning,
        }
    }
}

/// One normalized item in `report.feed_health`, shaped for direct consumption
/// by the exceptions queue (#108).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedHealthItem {
    pub category: String,
    pub severity: FeedHealthSeverity,
    pub title: String,
    pub amount_minor: Option<Cents>,
    pub age_days: Option<i64>,
    pub count: Option<usize>,
    pub resource_type: String,
    pub resource_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<Uuid>,
    pub why: String,
    pub next_step: String,
    pub details: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedHealthSummary {
    pub critical_count: usize,
    pub warning_count: usize,
    pub info_count: usize,
    pub total_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedHealthMeta {
    pub generated_at: DateTime<Utc>,
    pub schema_version: u32,
}

/// Complete output of `report.feed_health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedHealthReport {
    pub items: Vec<FeedHealthItem>,
    pub balance_drift: Vec<BalanceDriftItem>,
    pub balance_check_unavailable: Vec<BalanceCheckUnavailableItem>,
    pub disconnected_feeds: Vec<DisconnectedFeedItem>,
    pub stale_feeds: Vec<StaleFeedItem>,
    pub summary: FeedHealthSummary,
    pub meta: FeedHealthMeta,
}

/// Assembles `FeedHealthReport` from the evaluated feed-health sub-results.
pub fn build_feed_health_report(
    balance_drift: Vec<BalanceDriftItem>,
    balance_check_unavailable: Vec<BalanceCheckUnavailableItem>,
    disconnected_feeds: Vec<DisconnectedFeedItem>,
    stale_feeds: Vec<StaleFeedItem>,
    now: DateTime<Utc>,
) -> FeedHealthReport {
    let mut items = Vec::with_capacity(
        balance_drift.len() + balance_check_unavailable.len() + disconnected_feeds.len() + stale_feeds.len(),
    );

    for d in &balance_drift {
        items.push(FeedHealthItem {
            category: CHECK_BANK_BALANCE_DRIFT.to_owned(),
            severity: FeedHealthSeverity::Warning,
            title: d.title.clone(),
            amount_minor: Some(d.drift_abs_cents),
            age_days: None,
            count: None,
            resource_type: "feed_account".to_owned(),
            resource_id: d.feed_account_id,
            account_id: Some(d.account_id),
            why: WHY_BANK_BALANCE_DRIFT.to_owned(),
            next_step: NEXT_STEP_BANK_BALANCE_DRIFT.to_owned(),
            details: json!({
                "feed_account_id": d.feed_account_id,
                "account": d.account,
                "provider_balance_cents": d.provider_balance_cents,
                "book_balance_cents": d.book_balance_cents,
                "pending_cents": d.pending_cents,
                "drift_cents": d.drift_cents,
                "balance_as_of": d.balance_as_of,
            }),
        });
    }

    for u in &balance_check_unavailable {
        items.push(FeedHealthItem {
            category: CHECK_BALANCE_CHECK_UNAVAILABLE.to_owned(),
            severity: FeedHealthSeverity::Warning,
            title: u.title.clone(),
            amount_minor: None,
            age_days: None,
            count: None,
            resource_type: "feed_account".to_owned(),
            resource_id: u.feed_account_id,
            account_id: Some(u.account_id),
            why: WHY_BALANCE_CHECK_UNAVAILABLE.to_owned(),
            next_step: NEXT_STEP_BALANCE_CHECK_UNAVAILABLE.to_owned(),
            details: json!({
                "feed_account_id": u.feed_account_id,
                "account": u.account,
                "balance_error": u.balance_error,
            }),
        });
    }

    for c in &disconnected_feeds {
        items.push(FeedHealthItem {
            category: CHECK_DISCONNECTED_FEED.to_owned(),
            severity: FeedHealthSeverity::from(c.severity),
            title: c.title.clone(),
            amount_minor: None,
            age_days: c.age_days,
            count: None,
            resource_type: "connection".to_owned(),
            resource_id: c.connection_id,
            account_id: None,
            why: WHY_DISCONNECTED_FEED.to_owned(),
            next_step: NEXT_STEP_DISCONNECTED_FEED.to_owned(),
            details: json!({
                "connection_id": c.connection_id,
                "name": c.name,
                "provider": c.provider,
                "status": c.status,
                "broken": c.broken,
                "stalled": c.stalled,
                "last_synced_at": c.last_synced_at,
                "last_error": c.last_error,
            }),
        });
    }

    for s in &stale_feeds {
        items.push(FeedHealthItem {
            category: "stale_feed".to_owned(),
            severity: FeedHealthSeverity::Warning,
            title: format!("{} hasn't received transactions since {}", s.name, s.last_on),
            amount_minor: None,
            age_days: Some(s.days_stale),
            count: (s.waiting_count > 0).then_some(s.waiting_count),
            resource_type: "feed_account".to_owned(),
            resource_id: s.feed_account_id,
            account_id: Some(s.account_id),
            why: WHY_STALE_FEED.to_owned(),
            next_step: NEXT_STEP_STALE_FEED.to_owned(),
            details: json!({
                "feed_account_id": s.feed_account_id,
                "connection_id": s.connection_id,
                "name": s.name,
                "feed_name": s.feed_name,
                "last_on": s.last_on,
                "connection_broken": s.connection_broken,
                "keywords": s.keywords,
                "waiting_ids": s.waiting_ids,
                "waiting_count": s.waiting_count,
                "waiting_is_suggestion": s.waiting_is_suggestion,
            }),
        });
    }

    items.sort_by(|a, b| {
        a.severity
            .sort_rank()
            .cmp(&b.severity.sort_rank())
            .then_with(|| b.age_days.unwrap_or(0).cmp(&a.age_days.unwrap_or(0)))
            .then_with(|| a.category.cmp(&b.category))
            .then_with(|| a.resource_id.cmp(&b.resource_id))
    });

    let critical_count = items
        .iter()
        .filter(|i| i.severity == FeedHealthSeverity::Critical)
        .count();
    let warning_count = items
        .iter()
        .filter(|i| i.severity == FeedHealthSeverity::Warning)
        .count();
    let info_count = items.iter().filter(|i| i.severity == FeedHealthSeverity::Info).count();
    let total_count = items.len();

    FeedHealthReport {
        items,
        balance_drift,
        balance_check_unavailable,
        disconnected_feeds,
        stale_feeds,
        summary: FeedHealthSummary {
            critical_count,
            warning_count,
            info_count,
            total_count,
        },
        meta: FeedHealthMeta {
            generated_at: now,
            schema_version: 1,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::AccountTotals;
    use chrono::TimeZone;
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn ts(y: i32, m: u32, day: u32, h: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, day, h, 0, 0).unwrap()
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn balance_drift_respects_3_day_freshness_and_1_cent_tolerance() {
        let now = ts(2026, 4, 10, 12);
        let feeds = vec![
            // Within 1 cent -> ignored
            BalanceDriftFeedInput {
                feed_account_id: id(1),
                feed_name: "Tied".into(),
                account_id: id(11),
                account_number: "1010".into(),
                account_name: "Checking".into(),
                provider_balance: Cents(100_001),
                balance_as_of: now - Duration::hours(2),
                book_balance: Cents(105_000),
                pending_sum: Cents(-5_000),
            },
            // Stale (> 3 days old) -> ignored even with big drift
            BalanceDriftFeedInput {
                feed_account_id: id(2),
                feed_name: "Stale Balance".into(),
                account_id: id(12),
                account_number: "1020".into(),
                account_name: "Old Bank".into(),
                provider_balance: Cents(500_000),
                balance_as_of: now - Duration::days(3) - Duration::seconds(1),
                book_balance: Cents(0),
                pending_sum: Cents(0),
            },
            // Real drift of +$25.00
            BalanceDriftFeedInput {
                feed_account_id: id(3),
                feed_name: "Operating".into(),
                account_id: id(13),
                account_number: "1030".into(),
                account_name: "Operating Checking".into(),
                provider_balance: Cents(125_000),
                balance_as_of: now - Duration::days(3), // exact 3-day boundary included
                book_balance: Cents(90_000),
                pending_sum: Cents(10_000),
            },
        ];

        let items = evaluate_bank_balance_drift(&feeds, now);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].feed_account_id, id(3));
        assert_eq!(items[0].drift_cents, Cents(25_000));
        assert_eq!(items[0].drift_abs_cents, Cents(25_000));
        assert_eq!(items[0].title, "Operating is off +$250.00 against the bank");

        let CheckOutcome::Failed(failures) = check_bank_balance_drift(&feeds, now) else {
            panic!("expected drift warning");
        };
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].check, CHECK_BANK_BALANCE_DRIFT);
        assert_eq!(failures[0].severity, Severity::Warning);
    }

    #[test]
    fn balance_check_unavailable_flags_only_mapped_feeds_missing_permission() {
        let feeds = vec![
            BalanceCheckUnavailableInput {
                feed_account_id: id(1),
                feed_name: "Harbor Checking".into(),
                account_id: Some(id(10)),
                account_number: Some("1010".into()),
                account_name: Some("Harbor Checking".into()),
                balance_error: Some(BALANCES_PERMISSION_MISSING.into()),
            },
            // Unmapped -> ignored
            BalanceCheckUnavailableInput {
                feed_account_id: id(2),
                feed_name: "Unmapped".into(),
                account_id: None,
                account_number: None,
                account_name: None,
                balance_error: Some(BALANCES_PERMISSION_MISSING.into()),
            },
            // Different error / no error -> ignored
            BalanceCheckUnavailableInput {
                feed_account_id: id(3),
                feed_name: "Healthy".into(),
                account_id: Some(id(11)),
                account_number: Some("1020".into()),
                account_name: Some("Healthy".into()),
                balance_error: None,
            },
        ];

        let items = evaluate_balance_check_unavailable(&feeds);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].feed_account_id, id(1));
        assert!(items[0].title.contains("can't be checked against the bank balance"));

        let CheckOutcome::Failed(failures) = check_balance_check_unavailable(&feeds) else {
            panic!("expected failure");
        };
        assert_eq!(failures[0].severity, Severity::Warning);
        assert!(failures[0].fix_hint.contains("grant the balances permission"));
    }

    #[test]
    fn disconnected_feed_separates_error_critical_from_stalled_warning_and_ignores_disabled() {
        let now = ts(2026, 4, 20, 12);
        let conns = vec![
            ConnectionHealthInput {
                connection_id: id(1),
                name: "Stripe".into(),
                provider: Provider::StripeFc,
                status: ConnectionStatus::Error,
                last_synced_at: Some(now - Duration::days(10)),
                last_error: Some("token expired".into()),
            },
            ConnectionHealthInput {
                connection_id: id(2),
                name: "Mercury".into(),
                provider: Provider::Mercury,
                status: ConnectionStatus::Active,
                last_synced_at: Some(now - Duration::days(6)),
                last_error: None,
            },
            ConnectionHealthInput {
                connection_id: id(3),
                name: "Recent".into(),
                provider: Provider::Ramp,
                status: ConnectionStatus::Active,
                last_synced_at: Some(now - Duration::days(4)),
                last_error: None,
            },
            ConnectionHealthInput {
                connection_id: id(4),
                name: "Disabled".into(),
                provider: Provider::Mercury,
                status: ConnectionStatus::Disabled,
                last_synced_at: Some(now - Duration::days(30)),
                last_error: None,
            },
            ConnectionHealthInput {
                connection_id: id(5),
                name: "CSV".into(),
                provider: Provider::Csv,
                status: ConnectionStatus::Active,
                last_synced_at: None,
                last_error: None,
            },
        ];

        let CheckOutcome::Failed(failures) = check_disconnected_feed(&conns, now) else {
            panic!("expected disconnected failures");
        };
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].severity, Severity::Critical);
        assert!(failures[0].summary.contains("Stripe connection needs reconnecting"));
        assert_eq!(failures[1].severity, Severity::Warning);
        assert!(failures[1].summary.contains("Mercury feed hasn't synced in 6 days"));
    }

    #[test]
    fn feeds_are_current_uses_median_gap_rule() {
        let today = d(2026, 4, 20);
        // Daily feed silent for 21 days -> typical=1, threshold=10, quiet=21 -> flagged.
        let daily: Vec<NaiveDate> = (0..20).map(|i| today - Duration::days(21 + i)).collect();
        // Monthly feed, last row 35 days ago -> typical=30, threshold=120, quiet=35 -> ok.
        let monthly: Vec<NaiveDate> = (0..6).map(|i| today - Duration::days(35 + i * 30)).collect();
        // Too few rows (2) -> ignored.
        let tiny = vec![today - Duration::days(400), today - Duration::days(401)];

        let CheckOutcome::Failed(failures) = check_feeds_are_current(
            &[
                FeedCadenceInput {
                    feed_account_id: id(1),
                    name: "Daily".into(),
                    distinct_dates_desc: daily,
                },
                FeedCadenceInput {
                    feed_account_id: id(2),
                    name: "Monthly".into(),
                    distinct_dates_desc: monthly,
                },
                FeedCadenceInput {
                    feed_account_id: id(3),
                    name: "Tiny".into(),
                    distinct_dates_desc: tiny,
                },
            ],
            today,
        ) else {
            panic!("expected daily feed to be flagged");
        };
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].severity, Severity::Warning);
        let flagged = failures[0].evidence["feeds"].as_array().unwrap();
        assert_eq!(flagged.len(), 1);
        assert_eq!(flagged[0]["feed_account_id"], json!(id(1)));
        assert_eq!(flagged[0]["typical_gap_days"], 1);
        assert_eq!(flagged[0]["threshold_days"], 10);
        assert_eq!(flagged[0]["days_quiet"], 21);
    }

    #[test]
    fn provider_agrees_distinguishes_void_critical_drifted_warning_and_exact_ack() {
        let rows = vec![
            // Voided unacknowledged -> critical
            ProviderAgreementRow {
                id: id(1),
                feed_account_id: id(10),
                posted_on: d(2026, 3, 10),
                description: Some("ACME SUPPLY CO".into()),
                amount_cents: Cents(-15_000),
                status: TransactionStatus::Categorized,
                raw_payload: json!({ "status": "void", "amount": -15_000 }),
                latest_ack_status: None,
                latest_ack_amount_cents: None,
            },
            // Drifted unacknowledged -> warning
            ProviderAgreementRow {
                id: id(2),
                feed_account_id: id(10),
                posted_on: d(2026, 3, 11),
                description: Some("NORTHSTAR HOTEL".into()),
                amount_cents: Cents(-12_500),
                status: TransactionStatus::Categorized,
                raw_payload: json!({ "status": "posted", "amount": -12_100 }),
                latest_ack_status: None,
                latest_ack_amount_cents: None,
            },
            // Voided but acknowledged for exact verdict -> silenced
            ProviderAgreementRow {
                id: id(3),
                feed_account_id: id(10),
                posted_on: d(2026, 3, 12),
                description: Some("ACKED".into()),
                amount_cents: Cents(-5_000),
                status: TransactionStatus::Categorized,
                raw_payload: json!({ "status": "void", "amount": -5_000 }),
                latest_ack_status: Some("void".into()),
                latest_ack_amount_cents: Some(Cents(-5_000)),
            },
            // Pending / ignored / matching -> ignored
            ProviderAgreementRow {
                id: id(4),
                feed_account_id: id(10),
                posted_on: d(2026, 3, 12),
                description: None,
                amount_cents: Cents(-100),
                status: TransactionStatus::Pending,
                raw_payload: json!({ "status": "void", "amount": -100 }),
                latest_ack_status: None,
                latest_ack_amount_cents: None,
            },
            ProviderAgreementRow {
                id: id(5),
                feed_account_id: id(10),
                posted_on: d(2026, 3, 12),
                description: None,
                amount_cents: Cents(-200),
                status: TransactionStatus::Ignored,
                raw_payload: json!({ "status": "void", "amount": -200 }),
                latest_ack_status: None,
                latest_ack_amount_cents: None,
            },
            ProviderAgreementRow {
                id: id(6),
                feed_account_id: id(10),
                posted_on: d(2026, 3, 12),
                description: None,
                amount_cents: Cents(-300),
                status: TransactionStatus::Matched,
                raw_payload: json!({ "status": "posted", "amount": -300 }),
                latest_ack_status: None,
                latest_ack_amount_cents: None,
            },
        ];

        let CheckOutcome::Failed(failures) = check_provider_agrees_with_the_row(&rows) else {
            panic!("expected void + drifted failures");
        };
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].severity, Severity::Critical);
        assert_eq!(failures[0].evidence["rows"][0]["id"], json!(id(1)));
        assert_eq!(failures[1].severity, Severity::Warning);
        assert_eq!(failures[1].evidence["rows"][0]["id"], json!(id(2)));
        assert_eq!(failures[1].evidence["rows"][0]["provider_amount_minor"], -12_100);
    }

    #[test]
    fn stale_feeds_matches_significant_keywords_and_respects_company_activity_gate() {
        let today = d(2026, 10, 20);
        let harbor_id = id(1);
        let fastpay_id = id(2);
        let candidates = vec![
            StaleFeedCandidate {
                feed_account_id: harbor_id,
                connection_id: id(10),
                account_id: id(20),
                account_name: "Harbor Checking".into(),
                feed_name: "Harbor Checking".into(),
                account_active: true,
                connection_status: ConnectionStatus::Active,
            },
            StaleFeedCandidate {
                feed_account_id: fastpay_id,
                connection_id: id(11),
                account_id: id(21),
                account_name: "Fastpay".into(),
                feed_name: "Fastpay".into(),
                account_active: true,
                connection_status: ConnectionStatus::Active,
            },
        ];
        let last_by_feed = HashMap::from([
            (harbor_id, today - Duration::days(1)),
            (fastpay_id, today - Duration::days(45)),
        ]);
        let pending = vec![
            PendingRowHintInput {
                id: id(101),
                feed_account_id: harbor_id,
                description: Some("FASTPAY  |  CASHOUT".into()),
            },
            PendingRowHintInput {
                id: id(102),
                feed_account_id: harbor_id,
                description: Some("NORTHSTAR CREDIT CRD | EPAY".into()),
            },
        ];

        let active = evaluate_stale_feeds(&candidates, &last_by_feed, &pending, today);
        assert!(active.company_active);
        assert_eq!(active.stale_feeds.len(), 1);
        assert_eq!(active.stale_feeds[0].name, "Fastpay");
        assert_eq!(active.stale_feeds[0].last_on, today - Duration::days(45));
        assert_eq!(active.stale_feeds[0].waiting_ids, vec![id(101)]);
        assert!(active.stale_feeds[0].waiting_is_suggestion);

        // When company itself is quiet (60 days later), report nothing.
        let quiet = evaluate_stale_feeds(&candidates, &last_by_feed, &pending, today + Duration::days(60));
        assert!(!quiet.company_active);
        assert!(quiet.stale_feeds.is_empty());

        // Keyword extraction removes generic words and <4 char words.
        assert_eq!(
            extract_significant_keywords(&["Apex Platinum Card", "Business Checking 1234"]),
            vec!["apex".to_owned(), "platinum".to_owned()]
        );
    }

    #[test]
    fn funded_accounts_have_feeds_flags_unfed_funded_cash_bank_card_only() {
        let accts = vec![
            AccountBalanceSnapshot {
                number: "1010".into(),
                name: "Checking".into(),
                sub_type: Some(AccountSubType::Bank),
                active: true,
                totals: AccountTotals {
                    account_id: id(1),
                    debit: Cents(0),
                    credit: Cents(2_500),
                },
            },
            AccountBalanceSnapshot {
                number: "1020".into(),
                name: "Fed Checking".into(),
                sub_type: Some(AccountSubType::Bank),
                active: true,
                totals: AccountTotals {
                    account_id: id(2),
                    debit: Cents(5_000),
                    credit: Cents(0),
                },
            },
            AccountBalanceSnapshot {
                number: "5000".into(),
                name: "COGS".into(),
                sub_type: Some(AccountSubType::Cogs),
                active: true,
                totals: AccountTotals {
                    account_id: id(3),
                    debit: Cents(2_500),
                    credit: Cents(0),
                },
            },
        ];
        let fed = HashSet::from([id(2)]);
        let CheckOutcome::Failed(failures) = check_funded_accounts_have_feeds(&accts, &fed) else {
            panic!("expected warning");
        };
        assert_eq!(failures[0].severity, Severity::Warning);
        assert_eq!(failures[0].evidence["accounts"][0]["account"], "1010 Checking");
        assert_eq!(failures[0].evidence["accounts"][0]["balance_minor"], -2_500);
    }

    proptest! {
        #[test]
        fn drift_within_one_cent_never_flags_and_beyond_always_flags(
            book in -10_000_000i64..10_000_000,
            pending in -1_000_000i64..1_000_000,
            drift in -500_000i64..500_000,
        ) {
            let now = ts(2026, 4, 10, 12);
            let provider_balance = Cents(book + pending + drift);
            let input = BalanceDriftFeedInput {
                feed_account_id: id(1),
                feed_name: "Checking".into(),
                account_id: id(2),
                account_number: "1010".into(),
                account_name: "Checking".into(),
                provider_balance,
                balance_as_of: now - Duration::hours(1),
                book_balance: Cents(book),
                pending_sum: Cents(pending),
            };
            let items = evaluate_bank_balance_drift(&[input], now);
            if drift.abs() <= 1 {
                prop_assert!(items.is_empty());
            } else {
                prop_assert_eq!(items.len(), 1);
                prop_assert_eq!(items[0].drift_cents, Cents(drift));
                prop_assert_eq!(items[0].drift_abs_cents, Cents(drift.abs()));
            }
        }

        #[test]
        fn acknowledge_note_validation_enforces_5_to_1000_char_bounds(s in "\\PC{0,30}") {
            let len = s.trim().chars().count();
            let res = validate_acknowledge_note(&s);
            if len < 5 {
                prop_assert_eq!(res, Err(AcknowledgeError::NoteRequired));
            } else {
                prop_assert!(res.is_ok());
            }
        }
    }
}
