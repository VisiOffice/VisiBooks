//! Agent runs: pure domain types, event-to-change summarization, revert
//! planning, and blocker deduplication.
//!
//! No I/O, no clock, no database.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::Cents;

/// Default number of runs returned by `agent_run.list`.
pub const DEFAULT_LIST_LIMIT: i64 = 30;

/// Maximum number of runs returned by `agent_run.list`.
pub const MAX_LIST_LIMIT: i64 = 200;

/// Kind of recorded run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    AgentSession,
    AgentImplicit,
    System,
    Revert,
}

impl RunKind {
    pub const ALL: &[Self] = &[Self::AgentSession, Self::AgentImplicit, Self::System, Self::Revert];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentSession => "agent_session",
            Self::AgentImplicit => "agent_implicit",
            Self::System => "system",
            Self::Revert => "revert",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "agent_session" => Self::AgentSession,
            "agent_implicit" => Self::AgentImplicit,
            "system" => Self::System,
            "revert" => Self::Revert,
            _ => return None,
        })
    }
}

impl fmt::Display for RunKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RunKind {
    type Err = AgentRunError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| AgentRunError::InvalidKind { value: s.to_owned() })
    }
}

/// Lifecycle status of a run with respect to revert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Active,
    Reverted,
}

impl RunStatus {
    pub const ALL: &[Self] = &[Self::Active, Self::Reverted];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Reverted => "reverted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "active" => Self::Active,
            "reverted" => Self::Reverted,
            _ => return None,
        })
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RunStatus {
    type Err = AgentRunError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| AgentRunError::InvalidStatus { value: s.to_owned() })
    }
}

/// Where a journal entry in a run originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEntryOrigin {
    Journal,
    Categorization,
    Transfer,
    Reversal,
}

/// Kind of bank-transaction link recorded in a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunLinkKind {
    Categorization,
    Transfer,
    ExistingEntryMatch,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentRunError {
    #[error("kind '{value}' is not supported; allowed: agent_session, agent_implicit, system, revert")]
    InvalidKind { value: String },
    #[error("status '{value}' is not supported; allowed: active, reverted")]
    InvalidStatus { value: String },
    #[error("limit must be >= 1 (got {value})")]
    InvalidLimit { value: i64 },
}

impl AgentRunError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidKind { .. } => "invalid_kind",
            Self::InvalidStatus { .. } => "invalid_status",
            Self::InvalidLimit { .. } => "invalid_limit",
        }
    }
}

pub fn parse_kind_filter(raw: Option<&str>) -> Result<Option<RunKind>, AgentRunError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(v) => RunKind::parse(v)
            .map(Some)
            .ok_or_else(|| AgentRunError::InvalidKind { value: v.to_owned() }),
    }
}

pub fn parse_status_filter(raw: Option<&str>) -> Result<Option<RunStatus>, AgentRunError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(v) => RunStatus::parse(v)
            .map(Some)
            .ok_or_else(|| AgentRunError::InvalidStatus { value: v.to_owned() }),
    }
}

pub fn resolve_list_limit(limit: Option<i64>) -> Result<i64, AgentRunError> {
    match limit {
        None => Ok(DEFAULT_LIST_LIMIT),
        Some(n) if n < 1 => Err(AgentRunError::InvalidLimit { value: n }),
        Some(n) => Ok(n.min(MAX_LIST_LIMIT)),
    }
}

/// Minimal event slice projected from `events` for pure domain summarization
/// and revert planning.
#[derive(Debug, Clone)]
pub struct RunEventInput {
    pub id: i64,
    pub kind: String,
    pub entity_id: Option<Uuid>,
    pub payload: Value,
}

/// Per-run counts of changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RunCounts {
    pub events: usize,
    pub mutation_decisions: usize,
    pub entries_created: usize,
    pub entries_posted: usize,
    pub entries_reversed: usize,
    pub categorizations: usize,
    pub transfer_matches: usize,
    pub transfer_suggestions: usize,
    pub existing_entry_matches: usize,
    pub links: usize,
    pub unlinks: usize,
}

/// Per-run monetary totals (all exact integer cents, never floats).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RunTotals {
    pub posted_debits_cents: Cents,
    pub posted_credits_cents: Cents,
    pub categorizations_cents: Cents,
    pub transfer_matches_cents: Cents,
    pub existing_entry_matches_cents: Cents,
}

/// Aggregated company-wide counts and totals across a list of runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CompanyRunTotals {
    pub runs_count: usize,
    pub events: usize,
    pub mutation_decisions: usize,
    pub entries_created: usize,
    pub entries_posted: usize,
    pub entries_reversed: usize,
    pub categorizations: usize,
    pub transfer_matches: usize,
    pub transfer_suggestions: usize,
    pub existing_entry_matches: usize,
    pub links: usize,
    pub unlinks: usize,
    pub posted_debits_cents: Cents,
    pub posted_credits_cents: Cents,
    pub categorizations_cents: Cents,
    pub transfer_matches_cents: Cents,
    pub existing_entry_matches_cents: Cents,
}

pub fn aggregate_company_totals(runs: &[(&RunCounts, &RunTotals)]) -> CompanyRunTotals {
    let mut out = CompanyRunTotals {
        runs_count: runs.len(),
        ..Default::default()
    };
    for (c, t) in runs {
        out.events += c.events;
        out.mutation_decisions += c.mutation_decisions;
        out.entries_created += c.entries_created;
        out.entries_posted += c.entries_posted;
        out.entries_reversed += c.entries_reversed;
        out.categorizations += c.categorizations;
        out.transfer_matches += c.transfer_matches;
        out.transfer_suggestions += c.transfer_suggestions;
        out.existing_entry_matches += c.existing_entry_matches;
        out.links += c.links;
        out.unlinks += c.unlinks;
        out.posted_debits_cents += t.posted_debits_cents;
        out.posted_credits_cents += t.posted_credits_cents;
        out.categorizations_cents += t.categorizations_cents;
        out.transfer_matches_cents += t.transfer_matches_cents;
        out.existing_entry_matches_cents += t.existing_entry_matches_cents;
    }
    out
}

/// One journal entry created, posted, or reversed during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunEntryRecord {
    pub journal_entry_id: Uuid,
    pub period_id: Option<Uuid>,
    pub entry_date: Option<NaiveDate>,
    pub memo: Option<String>,
    pub total_debits_cents: Cents,
    pub total_credits_cents: Cents,
    pub created_in_run: bool,
    pub posted_in_run: bool,
    pub reversed_in_run: bool,
    pub reversal_of_id: Option<Uuid>,
    pub origin: RunEntryOrigin,
}

/// One bank transaction categorized during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunCategorizationRecord {
    pub bank_transaction_id: Uuid,
    pub feed_account_id: Option<Uuid>,
    pub journal_entry_id: Uuid,
    pub posting_id: Option<Uuid>,
    pub posted_on: Option<NaiveDate>,
    pub amount_cents: Cents,
    pub mode: Option<String>,
    pub contact_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_version: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
    pub event_id: i64,
}

/// One transfer match suggested, created, or confirmed during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunTransferMatchRecord {
    pub match_id: Uuid,
    pub left_transaction_id: Uuid,
    pub right_transaction_id: Uuid,
    pub journal_entry_id: Option<Uuid>,
    pub amount_cents: Cents,
    pub confirmed_in_run: bool,
    pub unlinked_in_run: bool,
    pub event_id: i64,
}

/// One bank-transaction-to-journal-entry link created during a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunLinkRecord {
    pub bank_transaction_id: Uuid,
    pub journal_entry_id: Uuid,
    pub posting_id: Option<Uuid>,
    pub amount_cents: Cents,
    pub posted_on: Option<NaiveDate>,
    pub kind: RunLinkKind,
    pub match_id: Option<Uuid>,
    pub event_id: i64,
}

/// Full structured summary of what a run changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RunChangesSummary {
    pub counts: RunCounts,
    pub totals: RunTotals,
    pub entries: Vec<RunEntryRecord>,
    pub categorizations: Vec<RunCategorizationRecord>,
    pub transfer_matches: Vec<RunTransferMatchRecord>,
    pub links: Vec<RunLinkRecord>,
}

/// One categorization item in a [`RevertPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevertCategorizationItem {
    pub bank_transaction_id: Uuid,
    pub journal_entry_id: Uuid,
    pub posting_id: Option<Uuid>,
    pub amount_cents: Cents,
    pub event_id: i64,
}

/// One existing-entry bank match item in a [`RevertPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevertBankMatchItem {
    pub bank_transaction_id: Uuid,
    pub journal_entry_id: Uuid,
    pub posting_id: Option<Uuid>,
    pub amount_cents: Cents,
    pub event_id: i64,
}

/// One confirmed transfer match item in a [`RevertPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevertTransferItem {
    pub match_id: Uuid,
    pub left_transaction_id: Uuid,
    pub right_transaction_id: Uuid,
    pub journal_entry_id: Uuid,
    pub amount_cents: Cents,
    pub event_id: i64,
}

/// One standalone posted journal entry item in a [`RevertPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevertEntryItem {
    pub journal_entry_id: Uuid,
    pub total_debits_cents: Cents,
    pub total_credits_cents: Cents,
    pub event_id: i64,
}

/// Deduplicated, execution-ordered plan of everything a run posted that must
/// be reversed or unlinked by `agent_run.revert`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevertPlan {
    pub existing_entry_matches: Vec<RevertBankMatchItem>,
    pub categorizations: Vec<RevertCategorizationItem>,
    pub transfer_matches: Vec<RevertTransferItem>,
    pub standalone_entries: Vec<RevertEntryItem>,
    pub draft_entry_ids: Vec<Uuid>,
    pub all_touched_entry_ids: Vec<Uuid>,
    pub all_touched_bank_txn_ids: Vec<Uuid>,
    pub all_touched_match_ids: Vec<Uuid>,
    pub max_event_id: Option<i64>,
    /// Changes recorded in the run that revert does NOT undo (invoices, bills,
    /// payments, rules, contacts, proposals, ...). Never silently dropped: the
    /// preview and the commit both list them so the person sees what stays.
    pub not_reverted: Vec<NotRevertedEvent>,
}

/// One event in a run that `agent_run.revert` leaves in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotRevertedEvent {
    pub event_id: i64,
    pub kind: String,
    pub entity_id: Option<Uuid>,
}

/// Event kinds that change nothing a revert would need to undo.
fn is_non_mutating_run_event(kind: &str) -> bool {
    kind.starts_with("agent_session.") || kind.starts_with("agent_run.")
}

impl RevertPlan {
    /// True when the run has no posted entries, categorizations, transfer
    /// matches, or bank links to revert.
    pub fn is_empty(&self) -> bool {
        self.existing_entry_matches.is_empty()
            && self.categorizations.is_empty()
            && self.transfer_matches.is_empty()
            && self.standalone_entries.is_empty()
    }
}

/// One concrete reason `agent_run.revert` refused to revert a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevertBlocker {
    pub code: &'static str,
    pub entity_type: &'static str,
    pub entity_id: Uuid,
    pub detail: String,
}

/// Deduplicates blockers while preserving first-seen order.
pub fn dedupe_blockers(blockers: Vec<RevertBlocker>) -> Vec<RevertBlocker> {
    let mut seen: HashSet<(&'static str, &'static str, Uuid)> = HashSet::with_capacity(blockers.len());
    let mut out = Vec::with_capacity(blockers.len());
    for b in blockers {
        if seen.insert((b.code, b.entity_type, b.entity_id)) {
            out.push(b);
        }
    }
    out
}

/// Whether an event recorded after a run represents a mutation to a journal
/// entry touched by the run.
pub fn is_post_run_entry_mutation_event(kind: &str) -> bool {
    matches!(
        kind,
        "journal.updated"
            | "journal.contact_updated"
            | "journal.posted"
            | "journal.reversed"
            | "journal.deleted"
            | "journal.adjustment_created"
            | "line_segment.batch_assigned"
    )
}

/// Whether an event recorded after a run represents a mutation to a bank
/// transaction touched by the run.
pub fn is_post_run_bank_txn_mutation_event(kind: &str) -> bool {
    matches!(
        kind,
        "bank_transaction.updated"
            | "bank_transaction.unlinked"
            | "bank_transaction.categorized"
            | "bank_transaction.matched"
            | "bank_transaction.ignored"
            | "bank_transaction.restored"
            | "bank_transaction.inverted"
            | "bank_transaction.deleted"
    )
}

/// Whether an event recorded after a run represents a mutation to a transfer
/// match touched by the run.
pub fn is_post_run_transfer_mutation_event(kind: &str) -> bool {
    matches!(kind, "transfer.unlinked" | "transfer.rejected" | "transfer.confirmed")
}

fn payload_uuid(payload: &Value, key: &str) -> Option<Uuid> {
    payload.get(key).and_then(Value::as_str).and_then(|s| s.parse().ok())
}

fn payload_cents(payload: &Value, key: &str) -> Option<Cents> {
    payload.get(key).and_then(Value::as_i64).map(Cents)
}

fn payload_date(payload: &Value, key: &str) -> Option<NaiveDate> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
}

fn payload_str(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Projects a run's chronological events (`ORDER BY id ASC`) into both a
/// human/API-facing [`RunChangesSummary`] and a deduplicated [`RevertPlan`].
pub fn analyze_run_events(
    events: &[RunEventInput],
    mutation_decisions_count: usize,
) -> (RunChangesSummary, RevertPlan) {
    // Ordered maps preserve chronological creation order deterministically.
    let mut entry_order: Vec<Uuid> = Vec::new();
    let mut entries_by_id: HashMap<Uuid, RunEntryRecord> = HashMap::new();
    let mut entry_posted_event_id: HashMap<Uuid, i64> = HashMap::new();
    let mut reversed_originals_in_run: HashSet<Uuid> = HashSet::new();

    let mut categorizations: Vec<RunCategorizationRecord> = Vec::new();
    let mut existing_matches: Vec<RevertBankMatchItem> = Vec::new();
    let mut unlinked_bank_txns_in_run: HashMap<Uuid, i64> = HashMap::new();

    let mut transfer_order: Vec<Uuid> = Vec::new();
    let mut transfers_by_id: HashMap<Uuid, RunTransferMatchRecord> = HashMap::new();

    let mut links: Vec<RunLinkRecord> = Vec::new();
    let mut unlinks_count: usize = 0;
    let mut max_event_id: Option<i64> = None;
    let mut not_reverted: Vec<NotRevertedEvent> = Vec::new();

    fn ensure_entry<'a>(
        order: &mut Vec<Uuid>,
        map: &'a mut HashMap<Uuid, RunEntryRecord>,
        id: Uuid,
    ) -> &'a mut RunEntryRecord {
        map.entry(id).or_insert_with(|| {
            order.push(id);
            RunEntryRecord {
                journal_entry_id: id,
                period_id: None,
                entry_date: None,
                memo: None,
                total_debits_cents: Cents::ZERO,
                total_credits_cents: Cents::ZERO,
                created_in_run: false,
                posted_in_run: false,
                reversed_in_run: false,
                reversal_of_id: None,
                origin: RunEntryOrigin::Journal,
            }
        })
    }

    for ev in events {
        max_event_id = Some(max_event_id.map_or(ev.id, |m| m.max(ev.id)));
        match ev.kind.as_str() {
            "journal.created" | "journal.duplicated" | "journal.adjustment_created" => {
                if let Some(je_id) = payload_uuid(&ev.payload, "journal_entry_id").or(ev.entity_id) {
                    let rec = ensure_entry(&mut entry_order, &mut entries_by_id, je_id);
                    rec.created_in_run = true;
                    rec.period_id = rec.period_id.or_else(|| payload_uuid(&ev.payload, "period_id"));
                    rec.entry_date = rec.entry_date.or_else(|| payload_date(&ev.payload, "entry_date"));
                    rec.memo = rec.memo.take().or_else(|| payload_str(&ev.payload, "memo"));
                    if let Some(d) = payload_cents(&ev.payload, "total_debits") {
                        rec.total_debits_cents = d;
                    }
                    if let Some(c) = payload_cents(&ev.payload, "total_credits") {
                        rec.total_credits_cents = c;
                    }
                }
            }
            "journal.posted" => {
                if let Some(je_id) = payload_uuid(&ev.payload, "journal_entry_id").or(ev.entity_id) {
                    let rec = ensure_entry(&mut entry_order, &mut entries_by_id, je_id);
                    rec.posted_in_run = true;
                    // Automated/subledger postings (recurring, loan, fixed_asset, etc.)
                    // create and post the journal entry in one step without emitting a
                    // separate `journal.created` event.
                    let source = payload_str(&ev.payload, "source");
                    if source.as_deref().is_some_and(|s| s != "manual")
                        || ev.payload.get("scheduled_entry_id").is_some()
                    {
                        rec.created_in_run = true;
                    }
                    rec.period_id = payload_uuid(&ev.payload, "period_id").or(rec.period_id);
                    rec.entry_date = payload_date(&ev.payload, "entry_date").or(rec.entry_date);
                    rec.memo = payload_str(&ev.payload, "memo").or(rec.memo.take());
                    if let Some(d) = payload_cents(&ev.payload, "total_debits") {
                        rec.total_debits_cents = d;
                    }
                    if let Some(c) = payload_cents(&ev.payload, "total_credits") {
                        rec.total_credits_cents = c;
                    }
                    entry_posted_event_id.insert(je_id, ev.id);
                }
            }
            "journal.reversed" => {
                let orig_id = payload_uuid(&ev.payload, "journal_entry_id").or(ev.entity_id);
                if let Some(orig) = orig_id {
                    reversed_originals_in_run.insert(orig);
                    if let Some(rec) = entries_by_id.get_mut(&orig) {
                        rec.reversed_in_run = true;
                    }
                }
                if let Some(rev_id) = payload_uuid(&ev.payload, "reversal_id") {
                    let rec = ensure_entry(&mut entry_order, &mut entries_by_id, rev_id);
                    rec.created_in_run = true;
                    rec.posted_in_run = true;
                    rec.reversal_of_id = orig_id;
                    rec.origin = RunEntryOrigin::Reversal;
                    rec.period_id = payload_uuid(&ev.payload, "period_id").or(rec.period_id);
                    rec.entry_date = payload_date(&ev.payload, "entry_date").or(rec.entry_date);
                    rec.memo = payload_str(&ev.payload, "memo").or(rec.memo.take());
                }
            }
            "bank_transaction.categorized" => {
                if let (Some(txn_id), Some(je_id)) = (
                    payload_uuid(&ev.payload, "bank_transaction_id").or(ev.entity_id),
                    payload_uuid(&ev.payload, "journal_entry_id"),
                ) {
                    let amount = payload_cents(&ev.payload, "amount_cents").unwrap_or(Cents::ZERO);
                    let posted_on = payload_date(&ev.payload, "posted_on");
                    let posting_id = payload_uuid(&ev.payload, "posting_id");
                    if let Some(rec) = entries_by_id.get_mut(&je_id) {
                        rec.origin = RunEntryOrigin::Categorization;
                    }
                    let rule_id = payload_uuid(&ev.payload, "rule_id");
                    let rule_name = payload_str(&ev.payload, "rule_name");
                    let rule_version = ev
                        .payload
                        .get("rule_version")
                        .and_then(Value::as_i64)
                        .and_then(|v| i32::try_from(v).ok());
                    let attribution = payload_str(&ev.payload, "attribution")
                        .or_else(|| payload_str(&ev.payload, "summary"))
                        .or_else(|| {
                            rule_name
                                .as_deref()
                                .zip(rule_version)
                                .map(|(n, v)| crate::rule::format_rule_categorization_attribution(n, v))
                        });
                    categorizations.push(RunCategorizationRecord {
                        bank_transaction_id: txn_id,
                        feed_account_id: payload_uuid(&ev.payload, "feed_account_id"),
                        journal_entry_id: je_id,
                        posting_id,
                        posted_on,
                        amount_cents: amount,
                        mode: payload_str(&ev.payload, "mode"),
                        contact_id: payload_uuid(&ev.payload, "contact_id"),
                        rule_id,
                        rule_name,
                        rule_version,
                        attribution,
                        event_id: ev.id,
                    });
                    links.push(RunLinkRecord {
                        bank_transaction_id: txn_id,
                        journal_entry_id: je_id,
                        posting_id,
                        amount_cents: amount,
                        posted_on,
                        kind: RunLinkKind::Categorization,
                        match_id: None,
                        event_id: ev.id,
                    });
                }
            }
            "bank_transaction.matched" => {
                if let (Some(txn_id), Some(je_id)) = (
                    payload_uuid(&ev.payload, "bank_transaction_id").or(ev.entity_id),
                    payload_uuid(&ev.payload, "journal_entry_id"),
                ) {
                    let amount = payload_cents(&ev.payload, "amount_cents").unwrap_or(Cents::ZERO);
                    let posted_on = payload_date(&ev.payload, "posted_on");
                    let posting_id = payload_uuid(&ev.payload, "posting_id");
                    existing_matches.push(RevertBankMatchItem {
                        bank_transaction_id: txn_id,
                        journal_entry_id: je_id,
                        posting_id,
                        amount_cents: amount,
                        event_id: ev.id,
                    });
                    links.push(RunLinkRecord {
                        bank_transaction_id: txn_id,
                        journal_entry_id: je_id,
                        posting_id,
                        amount_cents: amount,
                        posted_on,
                        kind: RunLinkKind::ExistingEntryMatch,
                        match_id: None,
                        event_id: ev.id,
                    });
                }
            }
            "bank_transaction.unlinked" => {
                unlinks_count += 1;
                if let Some(txn_id) = payload_uuid(&ev.payload, "bank_transaction_id").or(ev.entity_id) {
                    unlinked_bank_txns_in_run.insert(txn_id, ev.id);
                }
            }
            "transfer.suggested" | "transfer.created" => {
                if let (Some(match_id), Some(left_id), Some(right_id)) = (
                    payload_uuid(&ev.payload, "match_id").or(ev.entity_id),
                    payload_uuid(&ev.payload, "left_transaction_id"),
                    payload_uuid(&ev.payload, "right_transaction_id"),
                ) {
                    let amount = payload_cents(&ev.payload, "amount_cents").unwrap_or(Cents::ZERO);
                    transfers_by_id.entry(match_id).or_insert_with(|| {
                        transfer_order.push(match_id);
                        RunTransferMatchRecord {
                            match_id,
                            left_transaction_id: left_id,
                            right_transaction_id: right_id,
                            journal_entry_id: None,
                            amount_cents: amount,
                            confirmed_in_run: false,
                            unlinked_in_run: false,
                            event_id: ev.id,
                        }
                    });
                }
            }
            "transfer.confirmed" => {
                if let (Some(match_id), Some(left_id), Some(right_id), Some(je_id)) = (
                    payload_uuid(&ev.payload, "match_id").or(ev.entity_id),
                    payload_uuid(&ev.payload, "left_transaction_id"),
                    payload_uuid(&ev.payload, "right_transaction_id"),
                    payload_uuid(&ev.payload, "journal_entry_id"),
                ) {
                    let amount = payload_cents(&ev.payload, "amount_cents").unwrap_or(Cents::ZERO);
                    let entry_date = payload_date(&ev.payload, "entry_date");
                    let left_posting_id = payload_uuid(&ev.payload, "left_posting_id");
                    let right_posting_id = payload_uuid(&ev.payload, "right_posting_id");

                    if let Some(rec) = entries_by_id.get_mut(&je_id) {
                        rec.origin = RunEntryOrigin::Transfer;
                    }

                    if !transfers_by_id.contains_key(&match_id) {
                        transfer_order.push(match_id);
                    }
                    transfers_by_id.insert(
                        match_id,
                        RunTransferMatchRecord {
                            match_id,
                            left_transaction_id: left_id,
                            right_transaction_id: right_id,
                            journal_entry_id: Some(je_id),
                            amount_cents: amount,
                            confirmed_in_run: true,
                            unlinked_in_run: false,
                            event_id: ev.id,
                        },
                    );
                    links.push(RunLinkRecord {
                        bank_transaction_id: left_id,
                        journal_entry_id: je_id,
                        posting_id: left_posting_id,
                        amount_cents: amount,
                        posted_on: entry_date,
                        kind: RunLinkKind::Transfer,
                        match_id: Some(match_id),
                        event_id: ev.id,
                    });
                    links.push(RunLinkRecord {
                        bank_transaction_id: right_id,
                        journal_entry_id: je_id,
                        posting_id: right_posting_id,
                        amount_cents: amount,
                        posted_on: entry_date,
                        kind: RunLinkKind::Transfer,
                        match_id: Some(match_id),
                        event_id: ev.id,
                    });
                }
            }
            "transfer.unlinked" => {
                unlinks_count += 1;
                if let Some(match_id) = payload_uuid(&ev.payload, "match_id").or(ev.entity_id)
                    && let Some(rec) = transfers_by_id.get_mut(&match_id)
                {
                    rec.unlinked_in_run = true;
                }
            }
            other => {
                if !is_non_mutating_run_event(other) {
                    not_reverted.push(NotRevertedEvent {
                        event_id: ev.id,
                        kind: other.to_owned(),
                        entity_id: ev.entity_id,
                    });
                }
            }
        }
    }

    let entries: Vec<RunEntryRecord> = entry_order
        .iter()
        .filter_map(|id| entries_by_id.get(id).cloned())
        .collect();
    let transfer_matches: Vec<RunTransferMatchRecord> = transfer_order
        .iter()
        .filter_map(|id| transfers_by_id.get(id).cloned())
        .collect();

    // Compute counts and totals.
    let mut totals = RunTotals::default();
    let mut entries_created = 0usize;
    let mut entries_posted = 0usize;
    for e in &entries {
        if e.created_in_run {
            entries_created += 1;
        }
        if e.posted_in_run {
            entries_posted += 1;
            totals.posted_debits_cents += e.total_debits_cents;
            totals.posted_credits_cents += e.total_credits_cents;
        }
    }
    for c in &categorizations {
        totals.categorizations_cents += Cents(c.amount_cents.0.saturating_abs());
    }
    let mut transfer_matches_confirmed = 0usize;
    let mut transfer_suggestions = 0usize;
    for tm in &transfer_matches {
        if tm.confirmed_in_run {
            transfer_matches_confirmed += 1;
            totals.transfer_matches_cents += Cents(tm.amount_cents.0.saturating_abs());
        } else {
            transfer_suggestions += 1;
        }
    }
    for m in &existing_matches {
        totals.existing_entry_matches_cents += Cents(m.amount_cents.0.saturating_abs());
    }

    let counts = RunCounts {
        events: events.len(),
        mutation_decisions: mutation_decisions_count,
        entries_created,
        entries_posted,
        entries_reversed: reversed_originals_in_run.len(),
        categorizations: categorizations.len(),
        transfer_matches: transfer_matches_confirmed,
        transfer_suggestions,
        existing_entry_matches: existing_matches.len(),
        links: links.len(),
        unlinks: unlinks_count,
    };

    // Build deduplicated RevertPlan in reverse chronological order (undo stack).
    let mut owned_entry_ids: HashSet<Uuid> = HashSet::new();
    let mut touched_entries: BTreeSet<Uuid> = BTreeSet::new();
    let mut touched_bank_txns: BTreeSet<Uuid> = BTreeSet::new();
    let mut touched_matches: BTreeSet<Uuid> = BTreeSet::new();

    // 1. Confirmed transfer matches still active at end of run.
    let mut revert_transfers: Vec<RevertTransferItem> = Vec::new();
    for tm in transfer_matches.iter().rev() {
        if tm.confirmed_in_run
            && !tm.unlinked_in_run
            && let Some(je_id) = tm.journal_entry_id
            && !reversed_originals_in_run.contains(&je_id)
        {
            owned_entry_ids.insert(je_id);
            touched_entries.insert(je_id);
            touched_bank_txns.insert(tm.left_transaction_id);
            touched_bank_txns.insert(tm.right_transaction_id);
            touched_matches.insert(tm.match_id);
            revert_transfers.push(RevertTransferItem {
                match_id: tm.match_id,
                left_transaction_id: tm.left_transaction_id,
                right_transaction_id: tm.right_transaction_id,
                journal_entry_id: je_id,
                amount_cents: tm.amount_cents,
                event_id: tm.event_id,
            });
        }
    }

    // 2. Categorizations still active at end of run (latest categorization per bank row).
    let mut seen_cat_txns: HashSet<Uuid> = HashSet::new();
    let mut revert_categorizations: Vec<RevertCategorizationItem> = Vec::new();
    for cat in categorizations.iter().rev() {
        if !seen_cat_txns.insert(cat.bank_transaction_id) {
            continue;
        }
        if unlinked_bank_txns_in_run
            .get(&cat.bank_transaction_id)
            .is_some_and(|&unlink_ev| unlink_ev > cat.event_id)
        {
            continue;
        }
        if reversed_originals_in_run.contains(&cat.journal_entry_id) {
            continue;
        }
        owned_entry_ids.insert(cat.journal_entry_id);
        touched_entries.insert(cat.journal_entry_id);
        touched_bank_txns.insert(cat.bank_transaction_id);
        revert_categorizations.push(RevertCategorizationItem {
            bank_transaction_id: cat.bank_transaction_id,
            journal_entry_id: cat.journal_entry_id,
            posting_id: cat.posting_id,
            amount_cents: cat.amount_cents,
            event_id: cat.event_id,
        });
    }

    // 3. Existing-entry matches still active at end of run (latest match per bank row).
    let mut seen_match_txns: HashSet<Uuid> = HashSet::new();
    let mut revert_existing_matches: Vec<RevertBankMatchItem> = Vec::new();
    for m in existing_matches.iter().rev() {
        if !seen_match_txns.insert(m.bank_transaction_id) {
            continue;
        }
        if unlinked_bank_txns_in_run
            .get(&m.bank_transaction_id)
            .is_some_and(|&unlink_ev| unlink_ev > m.event_id)
        {
            continue;
        }
        touched_bank_txns.insert(m.bank_transaction_id);
        revert_existing_matches.push(m.clone());
    }

    // 4. Standalone posted journal entries (not owned by a transfer or categorization,
    //    not reversing entries created by a reversal, and not reversed later in the same run).
    let mut standalone_by_event: BTreeMap<i64, RevertEntryItem> = BTreeMap::new();
    let mut draft_entry_ids: Vec<Uuid> = Vec::new();
    for e in &entries {
        if e.origin == RunEntryOrigin::Reversal {
            continue;
        }
        if e.posted_in_run {
            touched_entries.insert(e.journal_entry_id);
            if !owned_entry_ids.contains(&e.journal_entry_id)
                && !reversed_originals_in_run.contains(&e.journal_entry_id)
            {
                let ev_id = entry_posted_event_id.get(&e.journal_entry_id).copied().unwrap_or(0);
                standalone_by_event.insert(
                    ev_id,
                    RevertEntryItem {
                        journal_entry_id: e.journal_entry_id,
                        total_debits_cents: e.total_debits_cents,
                        total_credits_cents: e.total_credits_cents,
                        event_id: ev_id,
                    },
                );
            }
        } else if e.created_in_run {
            touched_entries.insert(e.journal_entry_id);
            draft_entry_ids.push(e.journal_entry_id);
        }
    }
    let revert_standalone: Vec<RevertEntryItem> = standalone_by_event.into_values().rev().collect();

    let summary = RunChangesSummary {
        counts,
        totals,
        entries,
        categorizations,
        transfer_matches,
        links,
    };

    let plan = RevertPlan {
        existing_entry_matches: revert_existing_matches,
        categorizations: revert_categorizations,
        transfer_matches: revert_transfers,
        standalone_entries: revert_standalone,
        draft_entry_ids,
        all_touched_entry_ids: touched_entries.into_iter().collect(),
        all_touched_bank_txn_ids: touched_bank_txns.into_iter().collect(),
        all_touched_match_ids: touched_matches.into_iter().collect(),
        max_event_id,
        not_reverted,
    };

    (summary, plan)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::json;

    use super::*;

    #[test]
    fn enum_round_trips_and_limits() {
        for &k in RunKind::ALL {
            assert_eq!(RunKind::parse(k.as_str()), Some(k));
            assert_eq!(k.as_str().parse::<RunKind>(), Ok(k));
            assert_eq!(parse_kind_filter(Some(k.as_str())), Ok(Some(k)));
        }
        assert_eq!(parse_kind_filter(None), Ok(None));
        assert_eq!(parse_kind_filter(Some("  ")), Ok(None));
        assert_eq!(parse_kind_filter(Some("bogus")).unwrap_err().code(), "invalid_kind");

        for &s in RunStatus::ALL {
            assert_eq!(RunStatus::parse(s.as_str()), Some(s));
            assert_eq!(s.as_str().parse::<RunStatus>(), Ok(s));
            assert_eq!(parse_status_filter(Some(s.as_str())), Ok(Some(s)));
        }
        assert_eq!(parse_status_filter(None), Ok(None));
        assert_eq!(
            parse_status_filter(Some("pending")).unwrap_err().code(),
            "invalid_status"
        );

        assert_eq!(resolve_list_limit(None), Ok(DEFAULT_LIST_LIMIT));
        assert_eq!(resolve_list_limit(Some(500)), Ok(MAX_LIST_LIMIT));
        assert_eq!(resolve_list_limit(Some(0)).unwrap_err().code(), "invalid_limit");
    }

    #[test]
    fn analyzes_mixed_run_without_double_counting_entries() {
        let je_cat = Uuid::now_v7();
        let je_xfer = Uuid::now_v7();
        let je_standalone = Uuid::now_v7();
        let je_preexisting = Uuid::now_v7();
        let txn_cat = Uuid::now_v7();
        let txn_left = Uuid::now_v7();
        let txn_right = Uuid::now_v7();
        let txn_matched = Uuid::now_v7();
        let match_id = Uuid::now_v7();

        let events = vec![
            // Categorization (creates + posts je_cat, then links txn_cat)
            RunEventInput {
                id: 1,
                kind: "journal.created".into(),
                entity_id: Some(je_cat),
                payload: json!({ "journal_entry_id": je_cat, "total_debits": 4500, "total_credits": 4500 }),
            },
            RunEventInput {
                id: 2,
                kind: "journal.posted".into(),
                entity_id: Some(je_cat),
                payload: json!({ "journal_entry_id": je_cat, "total_debits": 4500, "total_credits": 4500 }),
            },
            RunEventInput {
                id: 3,
                kind: "bank_transaction.categorized".into(),
                entity_id: Some(txn_cat),
                payload: json!({
                    "bank_transaction_id": txn_cat,
                    "journal_entry_id": je_cat,
                    "amount_cents": -4500,
                    "mode": "single"
                }),
            },
            // Transfer confirm (creates + posts je_xfer, confirms match_id)
            RunEventInput {
                id: 4,
                kind: "journal.created".into(),
                entity_id: Some(je_xfer),
                payload: json!({ "journal_entry_id": je_xfer, "total_debits": 10000, "total_credits": 10000 }),
            },
            RunEventInput {
                id: 5,
                kind: "journal.posted".into(),
                entity_id: Some(je_xfer),
                payload: json!({ "journal_entry_id": je_xfer, "total_debits": 10000, "total_credits": 10000 }),
            },
            RunEventInput {
                id: 6,
                kind: "transfer.confirmed".into(),
                entity_id: Some(match_id),
                payload: json!({
                    "match_id": match_id,
                    "left_transaction_id": txn_left,
                    "right_transaction_id": txn_right,
                    "journal_entry_id": je_xfer,
                    "amount_cents": 10000
                }),
            },
            // Standalone posted journal entry
            RunEventInput {
                id: 7,
                kind: "journal.created".into(),
                entity_id: Some(je_standalone),
                payload: json!({ "journal_entry_id": je_standalone, "total_debits": 2500, "total_credits": 2500 }),
            },
            RunEventInput {
                id: 8,
                kind: "journal.posted".into(),
                entity_id: Some(je_standalone),
                payload: json!({ "journal_entry_id": je_standalone, "total_debits": 2500, "total_credits": 2500 }),
            },
            // Existing-entry match
            RunEventInput {
                id: 9,
                kind: "bank_transaction.matched".into(),
                entity_id: Some(txn_matched),
                payload: json!({
                    "bank_transaction_id": txn_matched,
                    "journal_entry_id": je_preexisting,
                    "amount_cents": -1200
                }),
            },
        ];

        let (summary, plan) = analyze_run_events(&events, 2);

        assert_eq!(summary.counts.events, 9);
        assert_eq!(summary.counts.mutation_decisions, 2);
        assert_eq!(summary.counts.entries_created, 3);
        assert_eq!(summary.counts.entries_posted, 3);
        assert_eq!(summary.counts.categorizations, 1);
        assert_eq!(summary.counts.transfer_matches, 1);
        assert_eq!(summary.counts.existing_entry_matches, 1);
        assert_eq!(summary.counts.links, 4); // 1 cat + 2 transfer sides + 1 match
        assert_eq!(summary.totals.posted_debits_cents, Cents(17_000));
        assert_eq!(summary.totals.posted_credits_cents, Cents(17_000));
        assert_eq!(summary.totals.categorizations_cents, Cents(4_500));
        assert_eq!(summary.totals.transfer_matches_cents, Cents(10_000));
        assert_eq!(summary.totals.existing_entry_matches_cents, Cents(1_200));

        // Revert plan deduplicates journal entries cleanly.
        assert_eq!(plan.categorizations.len(), 1);
        assert_eq!(plan.categorizations[0].journal_entry_id, je_cat);
        assert_eq!(plan.transfer_matches.len(), 1);
        assert_eq!(plan.transfer_matches[0].journal_entry_id, je_xfer);
        assert_eq!(plan.standalone_entries.len(), 1);
        assert_eq!(plan.standalone_entries[0].journal_entry_id, je_standalone);
        assert_eq!(plan.existing_entry_matches.len(), 1);
        assert_eq!(plan.existing_entry_matches[0].journal_entry_id, je_preexisting);
        assert_eq!(plan.max_event_id, Some(9));
    }

    #[test]
    fn dedupe_blockers_preserves_order_and_drops_duplicates() {
        let id1 = Uuid::now_v7();
        let id2 = Uuid::now_v7();
        let deduped = dedupe_blockers(vec![
            RevertBlocker {
                code: "period_closed",
                entity_type: "journal_entry",
                entity_id: id1,
                detail: "first".into(),
            },
            RevertBlocker {
                code: "period_closed",
                entity_type: "journal_entry",
                entity_id: id1,
                detail: "duplicate".into(),
            },
            RevertBlocker {
                code: "entry_edited_since_run",
                entity_type: "journal_entry",
                entity_id: id2,
                detail: "second".into(),
            },
        ]);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].detail, "first");
        assert_eq!(deduped[1].detail, "second");
    }

    proptest! {
        #[test]
        fn revert_plan_never_duplicates_journal_entry_across_buckets(
            cat_amounts in prop::collection::vec(1i64..100_000i64, 0..8),
            xfer_amounts in prop::collection::vec(1i64..100_000i64, 0..5),
            standalone_amounts in prop::collection::vec(1i64..100_000i64, 0..8),
        ) {
            let mut events = Vec::new();
            let mut next_id = 1i64;
            let mut expected_total = 0i64;

            for amt in &cat_amounts {
                let je = Uuid::now_v7();
                let txn = Uuid::now_v7();
                events.push(RunEventInput {
                    id: next_id,
                    kind: "journal.created".into(),
                    entity_id: Some(je),
                    payload: json!({ "journal_entry_id": je, "total_debits": amt, "total_credits": amt }),
                });
                next_id += 1;
                events.push(RunEventInput {
                    id: next_id,
                    kind: "journal.posted".into(),
                    entity_id: Some(je),
                    payload: json!({ "journal_entry_id": je, "total_debits": amt, "total_credits": amt }),
                });
                next_id += 1;
                events.push(RunEventInput {
                    id: next_id,
                    kind: "bank_transaction.categorized".into(),
                    entity_id: Some(txn),
                    payload: json!({ "bank_transaction_id": txn, "journal_entry_id": je, "amount_cents": -amt }),
                });
                next_id += 1;
                expected_total += amt;
            }

            for amt in &xfer_amounts {
                let je = Uuid::now_v7();
                let m = Uuid::now_v7();
                let l = Uuid::now_v7();
                let r = Uuid::now_v7();
                events.push(RunEventInput {
                    id: next_id,
                    kind: "journal.created".into(),
                    entity_id: Some(je),
                    payload: json!({ "journal_entry_id": je, "total_debits": amt, "total_credits": amt }),
                });
                next_id += 1;
                events.push(RunEventInput {
                    id: next_id,
                    kind: "journal.posted".into(),
                    entity_id: Some(je),
                    payload: json!({ "journal_entry_id": je, "total_debits": amt, "total_credits": amt }),
                });
                next_id += 1;
                events.push(RunEventInput {
                    id: next_id,
                    kind: "transfer.confirmed".into(),
                    entity_id: Some(m),
                    payload: json!({
                        "match_id": m,
                        "left_transaction_id": l,
                        "right_transaction_id": r,
                        "journal_entry_id": je,
                        "amount_cents": amt
                    }),
                });
                next_id += 1;
                expected_total += amt;
            }

            for amt in &standalone_amounts {
                let je = Uuid::now_v7();
                events.push(RunEventInput {
                    id: next_id,
                    kind: "journal.created".into(),
                    entity_id: Some(je),
                    payload: json!({ "journal_entry_id": je, "total_debits": amt, "total_credits": amt }),
                });
                next_id += 1;
                events.push(RunEventInput {
                    id: next_id,
                    kind: "journal.posted".into(),
                    entity_id: Some(je),
                    payload: json!({ "journal_entry_id": je, "total_debits": amt, "total_credits": amt }),
                });
                next_id += 1;
                expected_total += amt;
            }

            let (summary, plan) = analyze_run_events(&events, 0);
            prop_assert_eq!(summary.totals.posted_debits_cents, Cents(expected_total));
            prop_assert_eq!(summary.totals.posted_credits_cents, Cents(expected_total));
            prop_assert_eq!(plan.categorizations.len(), cat_amounts.len());
            prop_assert_eq!(plan.transfer_matches.len(), xfer_amounts.len());
            prop_assert_eq!(plan.standalone_entries.len(), standalone_amounts.len());

            // Disjoint journal entry ids across all three buckets.
            let mut seen = HashSet::new();
            for item in &plan.categorizations {
                prop_assert!(seen.insert(item.journal_entry_id));
            }
            for item in &plan.transfer_matches {
                prop_assert!(seen.insert(item.journal_entry_id));
            }
            for item in &plan.standalone_entries {
                prop_assert!(seen.insert(item.journal_entry_id));
            }
        }
    }
}
