//! Pure accounting lineage types, subject validation, and classification rules.
//!
//! No I/O, no clock, no database. VisiBooks reports only persisted
//! relationships and never infers links from memos, amounts, or dates.
//!
//! `not_applicable` is distinct from `missing`: a manual person-authored entry
//! needs neither an automation policy nor a posting rule, whereas an
//! agent-authored entry requires an authorization and a rule-sourced entry
//! requires a rule and rule version.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::bank_transaction::TransactionStatus;
use crate::ledger::{EntrySource, EntryStatus, EntryType, Side};

/// Validation error for lineage subject selection.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LineageError {
    #[error("provide exactly one lineage subject: journal_entry_id, journal_line_id, or bank_transaction_id")]
    InvalidSubject,
}

impl LineageError {
    pub const fn code(&self) -> &'static str {
        match self {
            LineageError::InvalidSubject => "invalid_lineage_subject",
        }
    }
}

/// Validated lineage subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineageSubject {
    JournalEntry(Uuid),
    JournalLine(Uuid),
    BankTransaction(Uuid),
}

/// Validates that the caller supplied exactly one supported lineage subject.
pub fn select_subject(
    journal_entry_id: Option<Uuid>,
    journal_line_id: Option<Uuid>,
    bank_transaction_id: Option<Uuid>,
) -> Result<LineageSubject, LineageError> {
    let count = usize::from(journal_entry_id.is_some())
        + usize::from(journal_line_id.is_some())
        + usize::from(bank_transaction_id.is_some());
    if count != 1 {
        return Err(LineageError::InvalidSubject);
    }
    if let Some(id) = journal_entry_id {
        Ok(LineageSubject::JournalEntry(id))
    } else if let Some(id) = journal_line_id {
        Ok(LineageSubject::JournalLine(id))
    } else if let Some(id) = bank_transaction_id {
        Ok(LineageSubject::BankTransaction(id))
    } else {
        Err(LineageError::InvalidSubject)
    }
}

/// Overall lineage completeness for a resolved subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineageStatus {
    Complete,
    Partial,
    Missing,
}

/// Availability status for an individual lineage component (`origin`,
/// `authorization`, `actor`, `rule`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentStatus {
    Known,
    Missing,
    NotApplicable,
}

/// Lifecycle state of a journal entry or bank transaction in lineage responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleState {
    Draft,
    Active,
    Reversed,
    Voided,
    Pending,
    Ignored,
}

/// Classifies a journal entry's lifecycle state from its persisted ledger
/// status and whether its reversal was a void reversal.
pub fn classify_lifecycle_state(status: EntryStatus, is_void_reversal: bool) -> LifecycleState {
    match status {
        EntryStatus::Draft => LifecycleState::Draft,
        EntryStatus::Posted => LifecycleState::Active,
        EntryStatus::Reversed if is_void_reversal => LifecycleState::Voided,
        EntryStatus::Reversed => LifecycleState::Reversed,
    }
}

/// A typed reference to a persisted record, optionally carrying its display
/// name and/or original Rails table + id resolved through `import_id_map`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecordRef {
    #[serde(rename = "type")]
    pub record_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rails_table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rails_id: Option<i64>,
}

impl RecordRef {
    pub fn typed(record_type: impl Into<String>, id: Uuid) -> Self {
        Self {
            record_type: record_type.into(),
            id: Some(id),
            name: None,
            rails_table: None,
            rails_id: None,
        }
    }

    pub fn named(record_type: impl Into<String>, id: Uuid, name: Option<String>) -> Self {
        Self {
            record_type: record_type.into(),
            id: Some(id),
            name: name.filter(|s| !s.trim().is_empty()),
            rails_table: None,
            rails_id: None,
        }
    }

    pub fn singleton(record_type: impl Into<String>) -> Self {
        Self {
            record_type: record_type.into(),
            id: None,
            name: None,
            rails_table: None,
            rails_id: None,
        }
    }

    pub fn rails_import(rails_table: impl Into<String>, rails_id: i64) -> Self {
        Self {
            record_type: "rails_import".to_owned(),
            id: None,
            name: None,
            rails_table: Some(rails_table.into()),
            rails_id: Some(rails_id),
        }
    }

    pub fn with_rails_origin(mut self, rails_table: impl Into<String>, rails_id: i64) -> Self {
        self.rails_table = Some(rails_table.into());
        self.rails_id = Some(rails_id);
        self
    }
}

/// One component in the lineage response (`origin`, `authorization`, `actor`,
/// or `rule`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Component<T> {
    pub status: ComponentStatus,
    pub records: Vec<T>,
}

impl<T> Component<T> {
    pub fn known(records: Vec<T>) -> Self {
        Self {
            status: ComponentStatus::Known,
            records,
        }
    }

    pub fn missing() -> Self {
        Self {
            status: ComponentStatus::Missing,
            records: Vec::new(),
        }
    }

    pub fn not_applicable() -> Self {
        Self {
            status: ComponentStatus::NotApplicable,
            records: Vec::new(),
        }
    }
}

/// Opening-balance boundary metadata attached to an opening balance origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpeningBoundary {
    pub version_number: i32,
    pub ledger_start_date: NaiveDate,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes_id: Option<Uuid>,
    pub snapshot: Value,
    pub evidence: Value,
}

/// One persisted origin record describing how the journal entry was produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OriginRecord {
    pub record: RecordRef,
    pub relationship: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boundary: Option<OpeningBoundary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grouping_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_date: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recurring_entry: Option<RecordRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_version: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposed_by: Option<RecordRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_by: Option<RecordRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executed_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adjustment_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub void_reversal: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imported_at: Option<DateTime<Utc>>,
}

impl OriginRecord {
    pub fn new(record: RecordRef, relationship: impl Into<String>) -> Self {
        Self {
            record,
            relationship: relationship.into(),
            lifecycle_status: Some("active".to_owned()),
            ended_at: None,
            end_reason: None,
            boundary: None,
            sha256: None,
            grouping_mode: None,
            scheduled_date: None,
            recurring_entry: None,
            rule_version: None,
            proposal_kind: None,
            rationale: None,
            proposed_by: None,
            reviewed_by: None,
            reviewed_at: None,
            executed_at: None,
            adjustment_reason: None,
            void_reversal: None,
            imported_at: None,
        }
    }
}

/// One persisted authorization record: either an immutable mutation decision
/// (carrying policy name + version) or a human proposal approval when an
/// imported approved proposal has a persisted `reviewed_by` person without a
/// `mutation_decisions` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthorizationRecord {
    MutationDecision {
        id: Uuid,
        policy_name: String,
        policy_version: i32,
        policy_id: String,
        action: String,
        outcome: String,
        reason: String,
        source: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        initiator: Option<RecordRef>,
        evidence: Value,
        created_at: DateTime<Utc>,
    },
    ProposalApproval {
        proposal: RecordRef,
        approved_by: RecordRef,
        #[serde(skip_serializing_if = "Option::is_none")]
        reviewed_at: Option<DateTime<Utc>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        executed_at: Option<DateTime<Utc>>,
    },
}

/// One persisted rule (and immutable rule version when recorded) that governed
/// the entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleRecord {
    pub record: RecordRef,
    pub relationship: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_record: Option<RecordRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Value>,
}

/// One link in the entry's durable lifecycle history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LifecycleLink {
    pub relationship: String,
    pub record: RecordRef,
    pub lifecycle_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
}

/// Lifecycle state and durable link history of a journal entry or bank transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineageLifecycle {
    pub status: LifecycleState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_status: Option<EntryStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transaction_status: Option<TransactionStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub posted_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reversal_of_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reversed_by_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adjusts_entry_id: Option<Uuid>,
    pub links: Vec<LifecycleLink>,
}

/// Accounting context returned when the subject is a single journal line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineAccounting {
    pub journal_entry: RecordRef,
    pub account: RecordRef,
    pub side: Side,
    pub amount: Cents,
    pub debit: Cents,
    pub credit: Cents,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<String>,
}

impl LineAccounting {
    pub fn from_line(
        journal_entry: RecordRef,
        account: RecordRef,
        side: Side,
        amount: Cents,
        memo: Option<String>,
    ) -> Self {
        let (debit, credit) = match side {
            Side::Debit => (amount, Cents::ZERO),
            Side::Credit => (Cents::ZERO, amount),
        };
        Self {
            journal_entry,
            account,
            side,
            amount,
            debit,
            credit,
            memo,
        }
    }
}

/// One event entry in the lineage evidence section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvidenceEvent {
    pub id: i64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub actor_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutation_decision_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub payload: Value,
}

/// Persisted application link tying an invoice or bill posting entry to the
/// payment or credit note application that drives cash-basis recognition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CashBasisApplicationEvidence {
    pub application_type: String,
    pub application_id: Uuid,
    pub parent: RecordRef,
    pub applied_amount: Cents,
    pub source_total: Cents,
    pub cash_date: NaiveDate,
    pub lifecycle_status: String,
}

/// Durable event and relationship evidence supporting the resolved lineage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineageEvidence {
    pub events: Vec<EvidenceEvent>,
    /// Bank transaction posting links.
    pub posting_links: Vec<Value>,
    /// Persisted payment, credit-note, and bill applications linked to this
    /// entry's source invoice or bill (used for cash-basis synthetic line lineage).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cash_basis_applications: Vec<CashBasisApplicationEvidence>,
}

/// Complete resolved lineage payload returned by `ledger.lineage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineageResolution {
    pub subject: RecordRef,
    pub lineage_status: LineageStatus,
    pub lifecycle: LineageLifecycle,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accounting: Option<LineAccounting>,
    pub origin: Component<OriginRecord>,
    pub authorization: Component<AuthorizationRecord>,
    pub actor: Component<RecordRef>,
    pub rule: Component<RuleRecord>,
    pub evidence: LineageEvidence,
    pub missing: Vec<String>,
}

/// Inputs required to run pure lineage classification for a journal entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassificationFacts {
    pub entry_source: EntrySource,
    pub entry_type: EntryType,
    pub has_reversal_of: bool,
    pub has_origin: bool,
    pub has_actor: bool,
    pub has_authorization: bool,
    pub has_rule: bool,
    pub has_rule_missing_version: bool,
    pub policy_expected: bool,
}

/// Pure result of classifying a journal entry's lineage completeness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageClassification {
    pub lineage_status: LineageStatus,
    pub origin_status: ComponentStatus,
    pub authorization_status: ComponentStatus,
    pub actor_status: ComponentStatus,
    pub rule_status: ComponentStatus,
    pub missing: Vec<String>,
}

/// Whether an event implies an agent/AI mutation policy authorization is
/// expected.
pub fn event_expects_authorization(kind: &str, actor_kind: &str) -> bool {
    actor_kind == "agent" || kind.starts_with("agent.") || kind.starts_with("ai_") || kind.starts_with("proposal.")
}

/// Whether a journal entry is expected to link to a posting rule.
///
/// Reversal entries inherit their original entry's `source` column, so a
/// reversing entry (`reversal_of_id` set or `entry_type == Reversing`) does
/// not itself require a posting rule.
pub fn entry_expects_rule(source: EntrySource, entry_type: EntryType, has_reversal_of: bool) -> bool {
    source == EntrySource::Rule && !has_reversal_of && entry_type != EntryType::Reversing
}

/// Pure classification of component statuses, `missing` fields, and overall
/// `lineage_status` (`complete | partial | missing`).
pub fn classify(facts: ClassificationFacts) -> LineageClassification {
    let rule_expected = entry_expects_rule(facts.entry_source, facts.entry_type, facts.has_reversal_of);

    let origin_status = if facts.has_origin {
        ComponentStatus::Known
    } else {
        ComponentStatus::Missing
    };

    let actor_status = if facts.has_actor {
        ComponentStatus::Known
    } else {
        ComponentStatus::Missing
    };

    let authorization_status = if facts.has_authorization {
        ComponentStatus::Known
    } else if facts.policy_expected {
        ComponentStatus::Missing
    } else {
        ComponentStatus::NotApplicable
    };

    let rule_status = if facts.has_rule {
        ComponentStatus::Known
    } else if rule_expected {
        ComponentStatus::Missing
    } else {
        ComponentStatus::NotApplicable
    };

    let mut missing = Vec::new();
    if !facts.has_origin {
        missing.push("origin".to_owned());
    }
    if !facts.has_actor {
        missing.push("actor".to_owned());
    }
    if facts.policy_expected && !facts.has_authorization {
        missing.push("authorization".to_owned());
    }
    if rule_expected && !facts.has_rule {
        missing.push("rule".to_owned());
    }
    if facts.has_rule && facts.has_rule_missing_version {
        missing.push("rule.version".to_owned());
    }

    let lineage_status = if missing.is_empty() {
        LineageStatus::Complete
    } else if !facts.has_origin && !facts.has_actor {
        LineageStatus::Missing
    } else {
        LineageStatus::Partial
    };

    LineageClassification {
        lineage_status,
        origin_status,
        authorization_status,
        actor_status,
        rule_status,
        missing,
    }
}

/// Builds a [`LineageResolution`] by applying [`classify`] to assembled
/// persisted records.
#[allow(clippy::too_many_arguments)]
pub fn build_resolution(
    subject: RecordRef,
    lifecycle: LineageLifecycle,
    accounting: Option<LineAccounting>,
    entry_source: EntrySource,
    entry_type: EntryType,
    has_reversal_of: bool,
    policy_expected: bool,
    origins: Vec<OriginRecord>,
    authorizations: Vec<AuthorizationRecord>,
    actors: Vec<RecordRef>,
    rules: Vec<RuleRecord>,
    evidence: LineageEvidence,
) -> LineageResolution {
    let facts = ClassificationFacts {
        entry_source,
        entry_type,
        has_reversal_of,
        has_origin: !origins.is_empty(),
        has_actor: !actors.is_empty(),
        has_authorization: !authorizations.is_empty(),
        has_rule: !rules.is_empty(),
        has_rule_missing_version: rules.iter().any(|r| r.version.is_none()),
        policy_expected,
    };
    let c = classify(facts);

    LineageResolution {
        subject,
        lineage_status: c.lineage_status,
        lifecycle,
        accounting,
        origin: Component {
            status: c.origin_status,
            records: origins,
        },
        authorization: Component {
            status: c.authorization_status,
            records: authorizations,
        },
        actor: Component {
            status: c.actor_status,
            records: actors,
        },
        rule: Component {
            status: c.rule_status,
            records: rules,
        },
        evidence,
        missing: c.missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn select_subject_requires_exactly_one_supported_subject() {
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let c = Uuid::now_v7();

        assert_eq!(select_subject(Some(a), None, None), Ok(LineageSubject::JournalEntry(a)));
        assert_eq!(select_subject(None, Some(b), None), Ok(LineageSubject::JournalLine(b)));

        let err_none = select_subject(None, None, None).unwrap_err();
        assert_eq!(err_none, LineageError::InvalidSubject);
        assert_eq!(err_none.code(), "invalid_lineage_subject");

        let err_both = select_subject(Some(a), Some(b), None).unwrap_err();
        assert_eq!(err_both, LineageError::InvalidSubject);
        assert_eq!(err_both.code(), "invalid_lineage_subject");

        let err_all = select_subject(Some(a), Some(b), Some(c)).unwrap_err();
        assert_eq!(err_all, LineageError::InvalidSubject);
        assert_eq!(err_all.code(), "invalid_lineage_subject");

        assert_eq!(
            select_subject(None, None, Some(c)),
            Ok(LineageSubject::BankTransaction(c))
        );
    }

    #[test]
    fn manual_entry_needs_no_rule_or_authorization() {
        let c = classify(ClassificationFacts {
            entry_source: EntrySource::Manual,
            entry_type: EntryType::Standard,
            has_reversal_of: false,
            has_origin: true,
            has_actor: true,
            has_authorization: false,
            has_rule: false,
            has_rule_missing_version: false,
            policy_expected: false,
        });

        assert_eq!(c.lineage_status, LineageStatus::Complete);
        assert_eq!(c.origin_status, ComponentStatus::Known);
        assert_eq!(c.actor_status, ComponentStatus::Known);
        assert_eq!(c.authorization_status, ComponentStatus::NotApplicable);
        assert_eq!(c.rule_status, ComponentStatus::NotApplicable);
        assert!(c.missing.is_empty());
    }

    #[test]
    fn missing_origin_and_actor_is_missing_status_with_not_applicable_auth() {
        let c = classify(ClassificationFacts {
            entry_source: EntrySource::Import,
            entry_type: EntryType::Standard,
            has_reversal_of: false,
            has_origin: false,
            has_actor: false,
            has_authorization: false,
            has_rule: false,
            has_rule_missing_version: false,
            policy_expected: false,
        });

        assert_eq!(c.lineage_status, LineageStatus::Missing);
        assert_eq!(c.origin_status, ComponentStatus::Missing);
        assert_eq!(c.actor_status, ComponentStatus::Missing);
        assert_eq!(c.authorization_status, ComponentStatus::NotApplicable);
        assert_eq!(c.rule_status, ComponentStatus::NotApplicable);
        assert_eq!(c.missing, vec!["origin", "actor"]);
    }

    #[test]
    fn agent_authored_entry_requires_authorization() {
        let without_auth = classify(ClassificationFacts {
            entry_source: EntrySource::Manual,
            entry_type: EntryType::Standard,
            has_reversal_of: false,
            has_origin: true,
            has_actor: true,
            has_authorization: false,
            has_rule: false,
            has_rule_missing_version: false,
            policy_expected: true,
        });
        assert_eq!(without_auth.lineage_status, LineageStatus::Partial);
        assert_eq!(without_auth.authorization_status, ComponentStatus::Missing);
        assert_eq!(without_auth.missing, vec!["authorization"]);

        let with_auth = classify(ClassificationFacts {
            has_authorization: true,
            ..ClassificationFacts {
                entry_source: EntrySource::Manual,
                entry_type: EntryType::Standard,
                has_reversal_of: false,
                has_origin: true,
                has_actor: true,
                has_authorization: true,
                has_rule: false,
                has_rule_missing_version: false,
                policy_expected: true,
            }
        });
        assert_eq!(with_auth.lineage_status, LineageStatus::Complete);
        assert_eq!(with_auth.authorization_status, ComponentStatus::Known);
        assert!(with_auth.missing.is_empty());
    }

    #[test]
    fn rule_sourced_entry_requires_rule_and_version_except_reversals() {
        let missing_rule = classify(ClassificationFacts {
            entry_source: EntrySource::Rule,
            entry_type: EntryType::Standard,
            has_reversal_of: false,
            has_origin: false,
            has_actor: true,
            has_authorization: false,
            has_rule: false,
            has_rule_missing_version: false,
            policy_expected: false,
        });
        assert_eq!(missing_rule.lineage_status, LineageStatus::Partial);
        assert_eq!(missing_rule.rule_status, ComponentStatus::Missing);
        assert_eq!(missing_rule.missing, vec!["origin", "rule"]);

        let missing_version = classify(ClassificationFacts {
            entry_source: EntrySource::Rule,
            entry_type: EntryType::Standard,
            has_reversal_of: false,
            has_origin: true,
            has_actor: true,
            has_authorization: false,
            has_rule: true,
            has_rule_missing_version: true,
            policy_expected: false,
        });
        assert_eq!(missing_version.lineage_status, LineageStatus::Partial);
        assert_eq!(missing_version.rule_status, ComponentStatus::Known);
        assert_eq!(missing_version.missing, vec!["rule.version"]);

        let complete_rule = classify(ClassificationFacts {
            entry_source: EntrySource::Rule,
            entry_type: EntryType::Standard,
            has_reversal_of: false,
            has_origin: true,
            has_actor: true,
            has_authorization: false,
            has_rule: true,
            has_rule_missing_version: false,
            policy_expected: false,
        });
        assert_eq!(complete_rule.lineage_status, LineageStatus::Complete);
        assert_eq!(complete_rule.rule_status, ComponentStatus::Known);
        assert!(complete_rule.missing.is_empty());

        let reversal_of_rule = classify(ClassificationFacts {
            entry_source: EntrySource::Rule,
            entry_type: EntryType::Reversing,
            has_reversal_of: true,
            has_origin: true,
            has_actor: true,
            has_authorization: false,
            has_rule: false,
            has_rule_missing_version: false,
            policy_expected: false,
        });
        assert_eq!(reversal_of_rule.lineage_status, LineageStatus::Complete);
        assert_eq!(reversal_of_rule.rule_status, ComponentStatus::NotApplicable);
        assert!(reversal_of_rule.missing.is_empty());
    }

    #[test]
    fn lifecycle_state_distinguishes_draft_active_reversed_and_voided() {
        assert_eq!(
            classify_lifecycle_state(EntryStatus::Draft, false),
            LifecycleState::Draft
        );
        assert_eq!(
            classify_lifecycle_state(EntryStatus::Draft, true),
            LifecycleState::Draft
        );
        assert_eq!(
            classify_lifecycle_state(EntryStatus::Posted, false),
            LifecycleState::Active
        );
        assert_eq!(
            classify_lifecycle_state(EntryStatus::Posted, true),
            LifecycleState::Active
        );
        assert_eq!(
            classify_lifecycle_state(EntryStatus::Reversed, false),
            LifecycleState::Reversed
        );
        assert_eq!(
            classify_lifecycle_state(EntryStatus::Reversed, true),
            LifecycleState::Voided
        );
    }

    #[test]
    fn event_authorization_expectation_rules() {
        assert!(event_expects_authorization("journal.created", "agent"));
        assert!(event_expects_authorization("agent.categorize", "person"));
        assert!(event_expects_authorization("ai_categorization", "system"));
        assert!(event_expects_authorization("proposal.approved", "person"));
        assert!(!event_expects_authorization("journal.created", "person"));
        assert!(!event_expects_authorization("journal.posted", "person"));
        assert!(!event_expects_authorization("recurring.entry_posted", "system"));
    }

    fn arb_source() -> impl Strategy<Value = EntrySource> {
        prop_oneof![
            Just(EntrySource::Manual),
            Just(EntrySource::Import),
            Just(EntrySource::Rule),
            Just(EntrySource::OwnerAllocation),
        ]
    }

    fn arb_entry_type() -> impl Strategy<Value = EntryType> {
        prop_oneof![
            Just(EntryType::Standard),
            Just(EntryType::Adjusting),
            Just(EntryType::Closing),
            Just(EntryType::Reversing),
        ]
    }

    proptest! {
        #[test]
        fn classification_invariants_always_hold(
            entry_source in arb_source(),
            entry_type in arb_entry_type(),
            has_reversal_of in any::<bool>(),
            has_origin in any::<bool>(),
            has_actor in any::<bool>(),
            has_authorization in any::<bool>(),
            has_rule in any::<bool>(),
            has_rule_missing_version in any::<bool>(),
            policy_expected in any::<bool>(),
        ) {
            let c = classify(ClassificationFacts {
                entry_source,
                entry_type,
                has_reversal_of,
                has_origin,
                has_actor,
                has_authorization,
                has_rule,
                has_rule_missing_version,
                policy_expected,
            });

            // Complete iff nothing is missing.
            prop_assert_eq!(c.lineage_status == LineageStatus::Complete, c.missing.is_empty());

            // Missing iff something is missing AND both origin and actor are absent.
            prop_assert_eq!(
                c.lineage_status == LineageStatus::Missing,
                !c.missing.is_empty() && !has_origin && !has_actor
            );

            // NotApplicable never introduces a missing field for that component.
            if c.authorization_status == ComponentStatus::NotApplicable {
                prop_assert!(!c.missing.iter().any(|m| m == "authorization"));
            }
            if c.rule_status == ComponentStatus::NotApplicable {
                prop_assert!(!c.missing.iter().any(|m| m == "rule" || m == "rule.version"));
            }

            // Missing component status always appears in `missing`.
            prop_assert_eq!(c.origin_status == ComponentStatus::Missing, c.missing.iter().any(|m| m == "origin"));
            prop_assert_eq!(c.actor_status == ComponentStatus::Missing, c.missing.iter().any(|m| m == "actor"));
            prop_assert_eq!(
                c.authorization_status == ComponentStatus::Missing,
                c.missing.iter().any(|m| m == "authorization")
            );
            prop_assert_eq!(c.rule_status == ComponentStatus::Missing, c.missing.iter().any(|m| m == "rule"));
        }
    }
}
