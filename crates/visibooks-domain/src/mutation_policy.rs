//! Versioned mutation authorization policies for agents and AI.
//!
//! No agent or AI accounting mutation executes without a server-issued
//! [`Decision`] from a versioned policy. A model may propose an action and
//! supply confidence as evidence, but never authorizes itself.
//!
//! Pure domain logic: no I/O, no clock, no database.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::account::{AccountSubType, ParseEnumError};
use crate::commands::{self, CommandSpec, RiskTier};
use crate::permissions::{self, Permission};

pub const AGENT_COMMAND_POLICY_NAME: &str = "AGENT_COMMAND";
pub const AGENT_COMMAND_POLICY_VERSION: i32 = 1;
pub const AGENT_COMMAND_V1: &str = "AGENT_COMMAND_V1";

pub const AGENT_APPROVAL_POLICY_NAME: &str = "AGENT_APPROVAL";
pub const AGENT_APPROVAL_POLICY_VERSION: i32 = 1;
pub const AGENT_APPROVAL_V1: &str = "AGENT_APPROVAL_V1";

pub const AGENT_CAT_POLICY_NAME: &str = "AGENT_CAT";
pub const AGENT_CAT_POLICY_VERSION: i32 = 1;
pub const AGENT_CAT_V1: &str = "AGENT_CAT_V1";

pub const AUTO_CAT_POLICY_NAME: &str = "AUTO_CAT";
pub const AUTO_CAT_POLICY_VERSION: i32 = 1;
pub const AUTO_CAT_V1: &str = "AUTO_CAT_V1";

/// Minimum model confidence required for `AUTO_CAT_V1` auto-execution
/// (together with corroborated merchant booking history).
pub const AUTO_CAT_MIN_CONFIDENCE: f64 = 0.8;

/// Minimum prior confirmed bookings of the merchant to the suggested account
/// required for `AUTO_CAT_V1` auto-execution.
pub const AUTO_CAT_MIN_PRIOR_BOOKINGS: u32 = 2;

/// Minimum share (80%, checked exactly as `prior_count * 5 >= merchant_count * 4`)
/// of the merchant's prior confirmed bookings that went to the suggested account.
pub const AUTO_CAT_MIN_HISTORY_SHARE: f64 = 0.8;

/// Authorization outcome produced by every mutation policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    AutoExecute,
    RequireApproval,
    Reject,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::AutoExecute => "auto_execute",
            Outcome::RequireApproval => "require_approval",
            Outcome::Reject => "reject",
        }
    }

    pub fn parse(s: &str) -> Option<Outcome> {
        Some(match s {
            "auto_execute" => Outcome::AutoExecute,
            "require_approval" => Outcome::RequireApproval,
            "reject" => Outcome::Reject,
            _ => return None,
        })
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Outcome {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "mutation_outcome",
            value: s.to_owned(),
        })
    }
}

/// Structured evidence captured alongside a [`Decision`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum PolicyEvidence {
    AgentCommand(AgentCommandEvidence),
    AgentApproval(AgentApprovalEvidence),
    AgentCategorization(AgentCategorizationEvidence),
    AutoCat(AutoCatEvidence),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentCommandEvidence {
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<RiskTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person_only: Option<bool>,
    pub preview: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_scope: Option<&'static str>,
    pub scope_authorized: bool,
    pub server_validation: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentApprovalEvidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<Uuid>,
    pub verb: String,
    pub human_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentCategorizationEvidence {
    pub item_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<Uuid>,
    pub human_approved: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AutoCatEvidence {
    pub model_confidence: f64,
    pub prior_confirmed_matches: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merchant_prior_bookings: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_confirmed_on: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_account_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_gl_account_id: Option<Uuid>,
    pub target_has_feed: bool,
}

/// A versioned, server-issued authorization decision returned by every policy
/// evaluator.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Decision {
    pub policy_id: &'static str,
    pub policy_name: &'static str,
    pub policy_version: i32,
    pub action: String,
    pub outcome: Outcome,
    pub reason: &'static str,
    pub evidence: PolicyEvidence,
}

impl Decision {
    pub fn is_auto_execute(&self) -> bool {
        self.outcome == Outcome::AutoExecute
    }

    pub fn is_require_approval(&self) -> bool {
        self.outcome == Outcome::RequireApproval
    }

    pub fn is_rejected(&self) -> bool {
        self.outcome == Outcome::Reject
    }

    pub fn warning(&self) -> Option<&'static str> {
        self.is_rejected().then_some(self.reason)
    }
}

/// Evaluates `AGENT_COMMAND_V1` against the command registry.
///
/// Rules:
/// - unknown command -> `reject` (`unknown_command`)
/// - agent key lacks the command's required scope -> `reject` (`scope_missing`)
/// - preview mode -> `auto_execute` (`preview_only`)
/// - `person_only` command -> `reject` (`person_only`)
/// - otherwise -> `auto_execute` (`scoped_direct`)
pub fn evaluate_agent_command(command: &str, scopes: &[Permission], preview: bool) -> Decision {
    evaluate_agent_command_spec(command, commands::find(command), scopes, preview)
}

/// Evaluates `AGENT_COMMAND_V1` against an already-resolved [`CommandSpec`].
pub fn evaluate_agent_command_spec(
    command: &str,
    spec: Option<&CommandSpec>,
    scopes: &[Permission],
    preview: bool,
) -> Decision {
    let Some(spec) = spec else {
        return Decision {
            policy_id: AGENT_COMMAND_V1,
            policy_name: AGENT_COMMAND_POLICY_NAME,
            policy_version: AGENT_COMMAND_POLICY_VERSION,
            action: command.to_owned(),
            outcome: Outcome::Reject,
            reason: "unknown_command",
            evidence: PolicyEvidence::AgentCommand(AgentCommandEvidence {
                command: command.to_owned(),
                tier: None,
                person_only: None,
                preview,
                required_scope: None,
                scope_authorized: false,
                server_validation: "required",
            }),
        };
    };

    let scope_authorized = permissions::scopes_allow(scopes, spec.permission);
    let evidence = PolicyEvidence::AgentCommand(AgentCommandEvidence {
        command: command.to_owned(),
        tier: Some(spec.tier),
        person_only: Some(spec.person_only),
        preview,
        required_scope: Some(spec.permission.as_str()),
        scope_authorized,
        server_validation: "required",
    });

    let (outcome, reason) = if !scope_authorized {
        (Outcome::Reject, "scope_missing")
    } else if preview {
        (Outcome::AutoExecute, "preview_only")
    } else if spec.person_only {
        (Outcome::Reject, "person_only")
    } else {
        (Outcome::AutoExecute, "scoped_direct")
    };

    Decision {
        policy_id: AGENT_COMMAND_V1,
        policy_name: AGENT_COMMAND_POLICY_NAME,
        policy_version: AGENT_COMMAND_POLICY_VERSION,
        action: command.to_owned(),
        outcome,
        reason,
        evidence,
    }
}

/// Evaluates `AGENT_APPROVAL_V1`: proposal execution auto-executes only after
/// human approval.
pub fn evaluate_agent_approval(verb: &str, human_approved: bool, proposal_id: Option<Uuid>) -> Decision {
    let (outcome, reason) = if human_approved {
        (Outcome::AutoExecute, "human_approval")
    } else {
        (Outcome::RequireApproval, "human_approval_required")
    };

    Decision {
        policy_id: AGENT_APPROVAL_V1,
        policy_name: AGENT_APPROVAL_POLICY_NAME,
        policy_version: AGENT_APPROVAL_POLICY_VERSION,
        action: "agent_proposal_execution".to_owned(),
        outcome,
        reason,
        evidence: PolicyEvidence::AgentApproval(AgentApprovalEvidence {
            proposal_id,
            verb: verb.to_owned(),
            human_approved,
        }),
    }
}

/// Evaluates `AGENT_CAT_V1`: agent categorization batches auto-execute only
/// after human approval.
pub fn evaluate_agent_categorization(human_approved: bool, item_count: usize, proposal_id: Option<Uuid>) -> Decision {
    let (outcome, reason) = if human_approved {
        (Outcome::AutoExecute, "human_approval")
    } else {
        (Outcome::RequireApproval, "agent_proposal_required")
    };

    Decision {
        policy_id: AGENT_CAT_V1,
        policy_name: AGENT_CAT_POLICY_NAME,
        policy_version: AGENT_CAT_POLICY_VERSION,
        action: "agent_categorization".to_owned(),
        outcome,
        reason,
        evidence: PolicyEvidence::AgentCategorization(AgentCategorizationEvidence {
            item_count,
            proposal_id,
            human_approved,
        }),
    }
}

/// Target account attributes needed by `AUTO_CAT_V1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoCatAccount {
    pub id: Uuid,
    pub active: bool,
    pub sub_type: Option<AccountSubType>,
}

/// Model suggestion inputs for `AUTO_CAT_V1`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoCatSuggestion {
    pub account_id: Option<Uuid>,
    pub confidence: f64,
}

/// Corroborating merchant booking history for `AUTO_CAT_V1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AutoCatHistory {
    /// Prior confirmed bookings of this merchant to the suggested account.
    pub prior_count: u32,
    /// Total prior confirmed bookings of this merchant across all accounts.
    /// When `None` or `Some(0)`, all prior bookings are treated as matching
    /// (share = 1.0).
    pub merchant_count: Option<u32>,
    pub last_posted_on: Option<NaiveDate>,
}

/// Inputs to [`evaluate_auto_cat`].
#[derive(Debug, Clone)]
pub struct AutoCatInput<'a> {
    pub suggestion: Option<AutoCatSuggestion>,
    pub account: Option<AutoCatAccount>,
    pub history: AutoCatHistory,
    pub own_gl_account_id: Option<Uuid>,
    pub feed_gl_account_ids: &'a HashSet<Uuid>,
}

/// Transfer-type accounts (`bank`, `cash`, `credit_card`) that must not be
/// auto-categorized as a one-sided expense/revenue posting when the counterpart
/// already has its own feed.
pub fn is_transfer_sub_type(sub_type: Option<AccountSubType>) -> bool {
    matches!(
        sub_type,
        Some(AccountSubType::Bank | AccountSubType::Cash | AccountSubType::CreditCard)
    )
}

/// Evaluates `AUTO_CAT_V1` for an AI categorization suggestion.
///
/// Rules:
/// - missing suggestion -> `reject` (`missing_suggestion`)
/// - missing or inactive target account -> `reject` (`inactive_or_missing_account`)
/// - target account equals the feed's own GL account -> `reject` (`same_account`)
/// - target is a transfer sub-type (`bank`, `cash`, `credit_card`) that has its
///   own feed -> `reject` (`counterpart_feed`)
/// - confidence >= 0.8 AND >= 2 prior confirmed bookings:
///   - share < 80% (`prior_count * 5 < merchant_count * 4`) -> `require_approval` (`mixed_history`)
///   - otherwise -> `auto_execute` (`corroborated_history`)
/// - otherwise -> `require_approval` (`insufficient_evidence`)
pub fn evaluate_auto_cat(input: &AutoCatInput<'_>) -> Decision {
    let confidence = input.suggestion.map_or(0.0, |s| s.confidence);
    let prior_count = input.history.prior_count;
    let merchant_count = input.history.merchant_count.filter(|&n| n > 0);
    let target_account_id = input
        .account
        .map(|a| a.id)
        .or_else(|| input.suggestion.and_then(|s| s.account_id));
    let target_has_feed = target_account_id.is_some_and(|id| input.feed_gl_account_ids.contains(&id));

    let evidence = PolicyEvidence::AutoCat(AutoCatEvidence {
        model_confidence: confidence,
        prior_confirmed_matches: prior_count,
        merchant_prior_bookings: merchant_count,
        last_confirmed_on: input.history.last_posted_on,
        target_account_id,
        own_gl_account_id: input.own_gl_account_id,
        target_has_feed,
    });

    let make = |outcome: Outcome, reason: &'static str| Decision {
        policy_id: AUTO_CAT_V1,
        policy_name: AUTO_CAT_POLICY_NAME,
        policy_version: AUTO_CAT_POLICY_VERSION,
        action: "ai_categorization".to_owned(),
        outcome,
        reason,
        evidence,
    };

    if input.suggestion.is_none() {
        return make(Outcome::Reject, "missing_suggestion");
    }

    let Some(account) = input.account.filter(|a| a.active) else {
        return make(Outcome::Reject, "inactive_or_missing_account");
    };

    if input.own_gl_account_id == Some(account.id) {
        return make(Outcome::Reject, "same_account");
    }

    if is_transfer_sub_type(account.sub_type) && target_has_feed {
        return make(Outcome::Reject, "counterpart_feed");
    }

    if confidence.is_finite() && confidence >= AUTO_CAT_MIN_CONFIDENCE && prior_count >= AUTO_CAT_MIN_PRIOR_BOOKINGS {
        if let Some(m) = merchant_count
            && u64::from(prior_count) * 5 < u64::from(m) * 4
        {
            return make(Outcome::RequireApproval, "mixed_history");
        }
        return make(Outcome::AutoExecute, "corroborated_history");
    }

    make(Outcome::RequireApproval, "insufficient_evidence")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::NO_INPUT;
    use proptest::prelude::*;

    fn expense_account() -> AutoCatAccount {
        AutoCatAccount {
            id: Uuid::now_v7(),
            active: true,
            sub_type: Some(AccountSubType::OtherExpense),
        }
    }

    fn eval_auto_cat(
        confidence: f64,
        prior_count: u32,
        merchant_count: Option<u32>,
        target: AutoCatAccount,
        own_gl_account_id: Option<Uuid>,
        feed_gl_account_ids: &HashSet<Uuid>,
    ) -> Decision {
        evaluate_auto_cat(&AutoCatInput {
            suggestion: Some(AutoCatSuggestion {
                account_id: Some(target.id),
                confidence,
            }),
            account: Some(target),
            history: AutoCatHistory {
                prior_count,
                merchant_count,
                last_posted_on: None,
            },
            own_gl_account_id,
            feed_gl_account_ids,
        })
    }

    // --- AUTO_CAT_V1 (ported from spec/services/books/mutation_policy_spec.rb) ---

    #[test]
    fn auto_cat_requires_approval_for_raw_model_confidence_without_history() {
        let acct = expense_account();
        let feeds = HashSet::new();
        let d = eval_auto_cat(0.75, 0, None, acct, None, &feeds);

        assert_eq!(d.outcome, Outcome::RequireApproval);
        assert_eq!(d.reason, "insufficient_evidence");
        assert_eq!(d.policy_id, "AUTO_CAT_V1");
        assert_eq!(d.policy_name, "AUTO_CAT");
        assert_eq!(d.policy_version, 1);
    }

    #[test]
    fn auto_cat_does_not_treat_high_confidence_as_authorization_by_itself() {
        let acct = expense_account();
        let feeds = HashSet::new();
        let d = eval_auto_cat(0.99, 0, None, acct, None, &feeds);

        assert!(d.is_require_approval());
        assert_eq!(d.reason, "insufficient_evidence");

        // Still insufficient with only 1 prior booking.
        let one = eval_auto_cat(0.99, 1, Some(1), acct, None, &feeds);
        assert!(one.is_require_approval());
        assert_eq!(one.reason, "insufficient_evidence");
    }

    #[test]
    fn auto_cat_allows_corroborated_history_to_auto_execute() {
        let acct = expense_account();
        let feeds = HashSet::new();
        let d = eval_auto_cat(0.85, 2, None, acct, None, &feeds);

        assert!(d.is_auto_execute());
        assert_eq!(d.reason, "corroborated_history");

        // Exact boundary: confidence == 0.8, prior_count == 2, share == 80% (4/5).
        let exact = eval_auto_cat(0.8, 4, Some(5), acct, None, &feeds);
        assert!(exact.is_auto_execute());
        assert_eq!(exact.reason, "corroborated_history");
    }

    #[test]
    fn auto_cat_asks_when_merchant_history_is_split_across_accounts() {
        let acct = expense_account();
        let feeds = HashSet::new();

        let mixed = eval_auto_cat(0.95, 2, Some(6), acct, None, &feeds);
        assert!(mixed.is_require_approval());
        assert_eq!(mixed.reason, "mixed_history");

        let consistent = eval_auto_cat(0.95, 5, Some(6), acct, None, &feeds);
        assert!(consistent.is_auto_execute());
        assert_eq!(consistent.reason, "corroborated_history");

        // 79% is mixed; 80% is corroborated.
        assert_eq!(
            eval_auto_cat(0.95, 79, Some(100), acct, None, &feeds).reason,
            "mixed_history"
        );
        assert_eq!(
            eval_auto_cat(0.95, 80, Some(100), acct, None, &feeds).reason,
            "corroborated_history"
        );
    }

    #[test]
    fn auto_cat_rejects_same_account() {
        let acct = expense_account();
        let feeds = HashSet::new();
        let d = eval_auto_cat(0.99, 5, Some(5), acct, Some(acct.id), &feeds);

        assert!(d.is_rejected());
        assert_eq!(d.reason, "same_account");
        assert_eq!(d.warning(), Some("same_account"));
    }

    #[test]
    fn auto_cat_rejects_transfer_type_targets_with_their_own_feed() {
        for sub_type in [AccountSubType::Bank, AccountSubType::Cash, AccountSubType::CreditCard] {
            let target = AutoCatAccount {
                id: Uuid::now_v7(),
                active: true,
                sub_type: Some(sub_type),
            };
            let feeds = HashSet::from([target.id]);
            let d = eval_auto_cat(0.99, 5, Some(5), target, None, &feeds);
            assert!(d.is_rejected(), "{sub_type:?} with feed must reject");
            assert_eq!(d.reason, "counterpart_feed");

            // Without a feed on the target, it is not rejected as counterpart_feed.
            let empty_feeds = HashSet::new();
            let ok = eval_auto_cat(0.99, 5, Some(5), target, None, &empty_feeds);
            assert!(ok.is_auto_execute(), "{sub_type:?} without feed may auto-execute");
        }

        // Non-transfer account types are not rejected by counterpart_feed.
        let exp = expense_account();
        let feeds = HashSet::from([exp.id]);
        let ok = eval_auto_cat(0.99, 5, Some(5), exp, None, &feeds);
        assert!(ok.is_auto_execute());
    }

    #[test]
    fn auto_cat_rejects_missing_suggestion_and_inactive_or_missing_account() {
        let acct = expense_account();
        let feeds = HashSet::new();

        let missing_suggestion = evaluate_auto_cat(&AutoCatInput {
            suggestion: None,
            account: Some(acct),
            history: AutoCatHistory {
                prior_count: 5,
                merchant_count: Some(5),
                last_posted_on: None,
            },
            own_gl_account_id: None,
            feed_gl_account_ids: &feeds,
        });
        assert!(missing_suggestion.is_rejected());
        assert_eq!(missing_suggestion.reason, "missing_suggestion");

        let missing_account = evaluate_auto_cat(&AutoCatInput {
            suggestion: Some(AutoCatSuggestion {
                account_id: Some(acct.id),
                confidence: 0.99,
            }),
            account: None,
            history: AutoCatHistory {
                prior_count: 5,
                merchant_count: Some(5),
                last_posted_on: None,
            },
            own_gl_account_id: None,
            feed_gl_account_ids: &feeds,
        });
        assert!(missing_account.is_rejected());
        assert_eq!(missing_account.reason, "inactive_or_missing_account");

        let inactive = AutoCatAccount { active: false, ..acct };
        let inactive_decision = eval_auto_cat(0.99, 5, Some(5), inactive, None, &feeds);
        assert!(inactive_decision.is_rejected());
        assert_eq!(inactive_decision.reason, "inactive_or_missing_account");

        // NaN confidence never auto-executes.
        let nan_decision = eval_auto_cat(f64::NAN, 5, Some(5), acct, None, &feeds);
        assert!(nan_decision.is_require_approval());
        assert_eq!(nan_decision.reason, "insufficient_evidence");
    }

    // --- AGENT_COMMAND_V1 ---

    const AGENT_DIRECT_SPEC: CommandSpec = CommandSpec {
        name: "journal.draft",
        summary: "Synthetic direct agent write for unit tests.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: NO_INPUT,
    };

    #[test]
    fn agent_command_authorizes_scoped_direct_without_model_confidence() {
        let d = evaluate_agent_command_spec(
            AGENT_DIRECT_SPEC.name,
            Some(&AGENT_DIRECT_SPEC),
            &[Permission::Read, Permission::Prepare],
            false,
        );
        assert!(d.is_auto_execute());
        assert_eq!(d.policy_id, "AGENT_COMMAND_V1");
        assert_eq!(d.action, "journal.draft");
        assert_eq!(d.reason, "scoped_direct");

        let json = serde_json::to_value(&d).unwrap();
        assert_eq!(json["policy_id"], "AGENT_COMMAND_V1");
        assert!(json["evidence"].get("model_confidence").is_none());
    }

    #[test]
    fn agent_command_authorizes_preview_as_preview_only() {
        let d = evaluate_agent_command_spec(
            AGENT_DIRECT_SPEC.name,
            Some(&AGENT_DIRECT_SPEC),
            &[Permission::Prepare],
            true,
        );
        assert!(d.is_auto_execute());
        assert_eq!(d.reason, "preview_only");
    }

    #[test]
    fn agent_command_rejects_unknown_missing_scope_and_person_only() {
        let unknown = evaluate_agent_command("rewrite.the_ledger", &[Permission::Post], false);
        assert!(unknown.is_rejected());
        assert_eq!(unknown.reason, "unknown_command");

        // Existing registry command requiring Post: key only has Read -> scope_missing.
        let unscoped = evaluate_agent_command("account.create", &[Permission::Read], false);
        assert!(unscoped.is_rejected());
        assert_eq!(unscoped.reason, "scope_missing");

        // Control-scoped command is never allowed for agents -> scope_missing.
        let control = evaluate_agent_command(
            "period.create",
            &[Permission::Read, Permission::Prepare, Permission::Post],
            false,
        );
        assert!(control.is_rejected());
        assert_eq!(control.reason, "scope_missing");

        // Scoped but person_only on commit -> person_only.
        let person_only = evaluate_agent_command("account.create", &[Permission::Post], false);
        assert!(person_only.is_rejected());
        assert_eq!(person_only.reason, "person_only");
    }

    #[test]
    fn every_registry_command_is_classified_by_agent_command_policy() {
        // Replaces Rails agent_mutation_surface_spec.rb: every registered command
        // resolves to a deterministic AGENT_COMMAND_V1 decision, never unknown_command.
        let scopes = [Permission::Read, Permission::Prepare, Permission::Post];
        for spec in commands::all() {
            let d = evaluate_agent_command(spec.name, &scopes, false);
            assert_eq!(d.policy_id, "AGENT_COMMAND_V1");
            assert_ne!(d.reason, "unknown_command", "{}", spec.name);
            if spec.person_only || !permissions::scopes_allow(&scopes, spec.permission) {
                assert!(d.is_rejected(), "{}", spec.name);
            } else {
                assert!(d.is_auto_execute(), "{}", spec.name);
            }
        }
    }

    // --- AGENT_APPROVAL_V1 & AGENT_CAT_V1 ---

    #[test]
    fn agent_approval_requires_human_approval() {
        let proposal_id = Uuid::now_v7();
        let pending = evaluate_agent_approval("journal_entry", false, None);
        assert!(pending.is_require_approval());
        assert_eq!(pending.reason, "human_approval_required");
        assert_eq!(pending.policy_id, "AGENT_APPROVAL_V1");

        let approved = evaluate_agent_approval("journal_entry", true, Some(proposal_id));
        assert!(approved.is_auto_execute());
        assert_eq!(approved.reason, "human_approval");
        assert_eq!(approved.policy_id, "AGENT_APPROVAL_V1");
    }

    #[test]
    fn agent_categorization_requires_human_approval() {
        let proposal_id = Uuid::now_v7();
        let pending = evaluate_agent_categorization(false, 3, None);
        assert!(pending.is_require_approval());
        assert_eq!(pending.reason, "agent_proposal_required");
        assert_eq!(pending.policy_id, "AGENT_CAT_V1");

        let approved = evaluate_agent_categorization(true, 3, Some(proposal_id));
        assert!(approved.is_auto_execute());
        assert_eq!(approved.reason, "human_approval");
        assert_eq!(approved.policy_id, "AGENT_CAT_V1");
    }

    // --- Property tests ---

    proptest! {
        #[test]
        fn auto_cat_never_auto_executes_below_thresholds(
            confidence in -1.0f64..2.0f64,
            prior_count in 0u32..50u32,
            extra_merchant in 0u32..50u32,
            active in any::<bool>(),
            same_account in any::<bool>(),
            has_feed in any::<bool>(),
            is_bank in any::<bool>(),
        ) {
            let id = Uuid::now_v7();
            let target = AutoCatAccount {
                id,
                active,
                sub_type: Some(if is_bank { AccountSubType::Bank } else { AccountSubType::OtherExpense }),
            };
            let merchant_count = prior_count.saturating_add(extra_merchant);
            let feeds = if has_feed { HashSet::from([id]) } else { HashSet::new() };
            let own = if same_account { Some(id) } else { None };

            let d = eval_auto_cat(confidence, prior_count, Some(merchant_count), target, own, &feeds);

            if d.is_auto_execute() {
                prop_assert!(active);
                prop_assert!(!same_account);
                prop_assert!(!(is_bank && has_feed));
                prop_assert!(confidence >= AUTO_CAT_MIN_CONFIDENCE);
                prop_assert!(prior_count >= AUTO_CAT_MIN_PRIOR_BOOKINGS);
                if merchant_count > 0 {
                    prop_assert!(u64::from(prior_count) * 5 >= u64::from(merchant_count) * 4);
                }
            }
        }

        #[test]
        fn agent_command_never_auto_executes_without_scope(
            has_read in any::<bool>(),
            has_prepare in any::<bool>(),
            has_post in any::<bool>(),
            preview in any::<bool>(),
            person_only in any::<bool>(),
        ) {
            let mut scopes = Vec::new();
            if has_read { scopes.push(Permission::Read); }
            if has_prepare { scopes.push(Permission::Prepare); }
            if has_post { scopes.push(Permission::Post); }

            let spec = CommandSpec {
                name: "test.write",
                summary: "test",
                tier: RiskTier::Routine,
                person_only,
                permission: Permission::Post,
                input_schema: NO_INPUT,
            };
            let d = evaluate_agent_command_spec(spec.name, Some(&spec), &scopes, preview);
            if !has_post {
                prop_assert!(d.is_rejected());
                prop_assert_eq!(d.reason, "scope_missing");
            } else if preview {
                prop_assert!(d.is_auto_execute());
                prop_assert_eq!(d.reason, "preview_only");
            } else if person_only {
                prop_assert!(d.is_rejected());
                prop_assert_eq!(d.reason, "person_only");
            } else {
                prop_assert!(d.is_auto_execute());
                prop_assert_eq!(d.reason, "scoped_direct");
            }
        }
    }
}
