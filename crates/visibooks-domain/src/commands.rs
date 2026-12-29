//! The command registry. Every action in VisiBooks is one of these commands;
//! the web app, REST API and MCP server are all callers of it. Nothing is
//! UI-only, and nothing writes around it.
//!
//! Each feature area keeps its own list in `commands/<area>.rs` and adds one
//! line to [`AREAS`]. Command names are `<area>.<verb>`, e.g. `period.close`.

use crate::permissions::Permission;
use serde::Serialize;

mod access;
mod account;
pub mod agent;
mod agent_run;
mod agent_session;
mod attachment;
mod automation;
mod balance_check;
mod bank_transaction;
mod bill;
mod billing_plan;
mod books_api;
mod business_context;
mod chart;
mod clearing;
mod company;
mod connection;
mod contact;
mod contact_statement;
mod credit_note;
mod csv_import;
mod debit_note;
mod digest;
mod digest_reply;
mod document;
mod escrow_change;
mod exception_dismissal;
mod existing_entry_match;
mod feed_csv_upload;
mod feed_overlap;
mod fixed_asset;
mod health_snapshot;
mod idempotency;
mod inbox;
mod inbox_token;
mod insurance_policy;
mod inventory_item;
mod invoice;
mod invoice_payment_match;
mod journal;
mod ledger;
mod ledger_export;
mod loan;
mod merchant_mapping;
mod notification_delivery;
mod notification_preference;
mod opening_balance;
mod payment;
mod payvy;
mod period;
mod proposal;
mod push_token;
mod receipt;
mod reconciliation;
mod recurring;
mod reminder;
mod reminder_policy;
mod report;
mod rule;
mod scheduled_invoice;
mod search;
mod segment;
mod sender_forwarder;
mod service;
mod settings;
mod setup;
mod statement_schedule;
mod stripe_connect;
mod tax_document;
mod tax_rate;
mod transfer;
mod vendor;
mod vendor_credit;
mod vendor_payment;
mod webhook_delivery;
mod webhook_endpoint;

/// How much ceremony a command needs before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskTier {
    /// Runs freely and changes nothing.
    Read,
    /// Runs and is logged.
    Routine,
    /// Irreversible or high-stakes: `preview` returns the exact effect and a
    /// single-use token bound to the input; `commit` must quote that token.
    Confirmed,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct CommandSpec {
    pub name: &'static str,
    pub summary: &'static str,
    pub tier: RiskTier,
    /// Only a person may run it: agents prepare, people sign off.
    pub person_only: bool,
    pub permission: Permission,
    /// JSON Schema for the input, served as-is to MCP clients.
    pub input_schema: &'static str,
}

impl CommandSpec {
    /// Whether this command only reads state (never mutates the ledger or emits events).
    pub const fn is_read(&self) -> bool {
        matches!(self.tier, RiskTier::Read)
    }

    /// Whether this command mutates state.
    pub const fn is_write(&self) -> bool {
        !self.is_read()
    }

    /// Whether this command stays available when a company is in read-only mode
    /// (e.g. entitlement unavailable past `stale_ok`): every read command
    /// (including reports and downloads) plus ledger export commands, so people
    /// can always read and export their books.
    pub fn allowed_in_read_only(&self) -> bool {
        self.is_read() || self.name.starts_with("ledger_export.")
    }
}

/// Every area's commands. Add one line per area, keeping the list sorted (one
/// line each, so parallel branches merge without conflicts).
#[rustfmt::skip]
pub const AREAS: &[&[CommandSpec]] = &[
    access::COMMANDS,
    account::COMMANDS,
    agent::COMMANDS,
    agent_run::COMMANDS,
    agent_session::COMMANDS,
    attachment::COMMANDS,
    automation::COMMANDS,
    balance_check::COMMANDS,
    bank_transaction::COMMANDS,
    bill::COMMANDS,
    billing_plan::COMMANDS,
    books_api::COMMANDS,
    business_context::COMMANDS,
    chart::COMMANDS,
    clearing::COMMANDS,
    company::COMMANDS,
    connection::COMMANDS,
    contact::COMMANDS,
    contact_statement::COMMANDS,
    credit_note::COMMANDS,
    csv_import::COMMANDS,
    debit_note::COMMANDS,
    digest::COMMANDS,
    digest_reply::COMMANDS,
    document::COMMANDS,
    escrow_change::COMMANDS,
    exception_dismissal::COMMANDS,
    existing_entry_match::COMMANDS,
    feed_csv_upload::COMMANDS,
    feed_overlap::COMMANDS,
    fixed_asset::COMMANDS,
    health_snapshot::COMMANDS,
    idempotency::COMMANDS,
    inbox::COMMANDS,
    inbox_token::COMMANDS,
    insurance_policy::COMMANDS,
    inventory_item::COMMANDS,
    invoice::COMMANDS,
    invoice_payment_match::COMMANDS,
    journal::COMMANDS,
    ledger::COMMANDS,
    ledger_export::COMMANDS,
    loan::COMMANDS,
    merchant_mapping::COMMANDS,
    notification_delivery::COMMANDS,
    notification_preference::COMMANDS,
    opening_balance::COMMANDS,
    payment::COMMANDS,
    payvy::COMMANDS,
    period::COMMANDS,
    proposal::COMMANDS,
    push_token::COMMANDS,
    receipt::COMMANDS,
    reconciliation::COMMANDS,
    recurring::COMMANDS,
    reminder::COMMANDS,
    reminder_policy::COMMANDS,
    report::COMMANDS,
    rule::COMMANDS,
    scheduled_invoice::COMMANDS,
    search::COMMANDS,
    segment::COMMANDS,
    sender_forwarder::COMMANDS,
    service::COMMANDS,
    settings::COMMANDS,
    setup::COMMANDS,
    statement_schedule::COMMANDS,
    stripe_connect::COMMANDS,
    tax_document::COMMANDS,
    tax_rate::COMMANDS,
    transfer::COMMANDS,
    vendor::COMMANDS,
    vendor_credit::COMMANDS,
    vendor_payment::COMMANDS,
    webhook_delivery::COMMANDS,
    webhook_endpoint::COMMANDS,
];

pub fn all() -> impl Iterator<Item = &'static CommandSpec> {
    AREAS.iter().flat_map(|a| a.iter())
}

pub fn find(name: &str) -> Option<&'static CommandSpec> {
    all().find(|c| c.name == name)
}

/// A schema for commands that take no input.
pub const NO_INPUT: &str = r#"{"type":"object","additionalProperties":false,"properties":{}}"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn names_are_unique_and_well_formed() {
        let mut seen = HashSet::new();
        for c in all() {
            assert!(seen.insert(c.name), "duplicate command {}", c.name);
            let (area, verb) = c
                .name
                .split_once('.')
                .unwrap_or_else(|| panic!("{} is not area.verb", c.name));
            assert!(!area.is_empty() && !verb.is_empty(), "{}", c.name);
            assert!(
                area.starts_with(|ch: char| ch.is_ascii_lowercase())
                    && verb.starts_with(|ch: char| ch.is_ascii_lowercase())
                    && c.name
                        .chars()
                        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.'),
                "{} must be lowercase snake_case",
                c.name
            );
        }
    }

    #[test]
    fn schemas_are_json_objects() {
        for c in all() {
            let v: serde_json::Value =
                serde_json::from_str(c.input_schema).unwrap_or_else(|e| panic!("{}: bad schema: {e}", c.name));
            assert_eq!(v["type"], "object", "{}", c.name);
        }
    }

    #[test]
    fn reads_are_never_confirmed_or_person_only() {
        for c in all().filter(|c| c.tier == RiskTier::Read) {
            assert!(!c.person_only, "{}", c.name);
        }
    }

    #[test]
    fn read_only_classification_allows_reads_reports_and_ledger_export_only() {
        for c in all() {
            assert_eq!(c.is_read(), !c.is_write(), "{}", c.name);
            if c.is_read() {
                assert!(c.allowed_in_read_only(), "read {} must work in read-only mode", c.name);
            } else if c.name.starts_with("ledger_export.") {
                assert!(
                    c.allowed_in_read_only(),
                    "ledger export {} must work in read-only mode",
                    c.name
                );
            } else {
                assert!(
                    !c.allowed_in_read_only(),
                    "write {} must be refused in read-only mode",
                    c.name
                );
            }
        }
        assert!(find("report.trial_balance").unwrap().allowed_in_read_only());
        assert!(find("ledger_export.create").unwrap().allowed_in_read_only());
        assert!(find("ledger_export.list").unwrap().allowed_in_read_only());
        assert!(!find("account.create").unwrap().allowed_in_read_only());
        assert!(!find("journal.post").unwrap().allowed_in_read_only());
    }
}
