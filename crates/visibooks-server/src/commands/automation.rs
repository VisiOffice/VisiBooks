//! Post-import automation pipeline, nightly autopilot pass (issue #55), and
//! automation stats (issue #65).
//!
//! Every automated posting and audit event emitted by the pipeline or nightly
//! autopilot is attributed to `Actor::System` (never to "the first member of
//! the company"), while recording `run_id`, `trigger`, and `triggered_by_*`
//! metadata on the run event.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;

use chrono::Duration;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::automation::{
    AUTOPILOT_PHASES, AutopilotPhase, POST_IMPORT_PIPELINE, PipelineStep, auto_handled_pct,
};
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::ledger::EntrySource;
use visibooks_domain::merchant_mapping as domain_mm;
use visibooks_domain::transfer::{MatchStatus, MatchType};
use visibooks_store::events::ActorKind;
use visibooks_store::{
    agent_runs, automation as store_auto, bank_transactions, merchant_mappings, new_id, rules, settings, transfers,
};

use super::{CommandError, Cx, bank_transaction as bank_txn_cmd, clearing, loan, parse, rule, stripe_payout, transfer};
use crate::Actor;

static SYSTEM_ACTOR: Actor = Actor::System;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "automation.run" => run_command(cx, parse(input)?).await,
        "automation.autopilot" => autopilot(cx, parse(input)?).await,
        "automation.stats" => stats(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn caller_identity(actor: &Actor) -> (ActorKind, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (ActorKind::Person, Some(*person_id)),
        Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id)),
        Actor::System => (ActorKind::System, None),
    }
}

fn dedupe_ids(ids: &[Uuid]) -> Vec<Uuid> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

/// Options controlling one run of the post-import automation pipeline.
#[derive(Debug, Clone)]
pub struct PostImportOptions<'a> {
    /// When `Some`, restrict processing to these pending transaction IDs
    /// (e.g. rows created by one feed sync). When `None`, sweep the entire
    /// pending backlog (CSV confirm, manual reprocess, nightly autopilot).
    pub only_ids: Option<&'a [Uuid]>,
    /// Optional additional transaction IDs to skip (merged with overlap-held
    /// rows and rows claimed by earlier steps).
    pub exclude_ids: Option<&'a [Uuid]>,
    /// Number of rows newly created by the triggering import. When > 0, an
    /// `import_completed` event is appended for `automation.stats`.
    pub imported_count: usize,
    /// Human-readable trigger name recorded on run and import events.
    pub trigger: &'a str,
    /// Optional entity that triggered the run (e.g. `feed_csv_upload_id` or
    /// `connection_id`).
    pub source_entity_id: Option<Uuid>,
}

/// Per-row refusal encountered inside a pipeline step (e.g. `period_locked` or
/// `ledger_start_date_missing`) without failing the rest of the run.
#[derive(Debug, Clone, Serialize)]
pub struct AutomationRowFailure {
    pub step: PipelineStep,
    pub transaction_id: Uuid,
    pub code: &'static str,
    pub error: String,
}

/// Full report returned by [`run_post_import_in_tx`] and `automation.run`.
#[derive(Debug, Clone, Serialize)]
pub struct PostImportReport {
    pub run_id: Uuid,
    pub trigger: String,
    pub pipeline_steps: &'static [PipelineStep],
    pub imported_count: usize,
    pub transfer_matches: usize,
    pub check_matched: usize,
    pub loan_matched: usize,
    pub stripe_payout_matched: usize,
    pub auto_applied: usize,
    pub merchant_applied: usize,
    pub overlap_review_deferred: usize,
    pub ai_eligible_pending: i64,
    pub ai_queued: bool,
    pub pending_count: i64,
    pub auto_handled_pct: f64,
    pub failures: Vec<AutomationRowFailure>,
}

/// Outcome of an isolated post-import automation hook (used by
/// `feed_csv_upload.confirm` and future API feed syncs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostImportOutcome {
    pub run_id: Option<Uuid>,
    pub transfer_matches: usize,
    pub check_matched: usize,
    pub loan_matched: usize,
    pub stripe_payout_matched: usize,
    pub auto_applied: usize,
    pub merchant_applied: usize,
    pub pending_count: i64,
    pub failed: bool,
}

impl PostImportOutcome {
    pub fn failed_empty() -> Self {
        Self {
            run_id: None,
            transfer_matches: 0,
            check_matched: 0,
            loan_matched: 0,
            stripe_payout_matched: 0,
            auto_applied: 0,
            merchant_applied: 0,
            pending_count: 0,
            failed: true,
        }
    }
}

/// Returns transaction IDs held by an unresolved CSV-to-live overlap (both
/// sides: the incoming live row and any pending CSV candidate rows) from the
/// persisted overlap-hold tables so every automation step skips them.
async fn overlap_review_deferred_ids(cx: &mut Cx<'_>) -> Result<Vec<Uuid>, CommandError> {
    super::feed_overlap::deferred_transaction_ids_in_tx(cx).await
}

/// Runs the ONE ordered post-import automation pipeline inside `cx.tx`.
///
/// Every automated posting and audit event executes under `Actor::System`
/// (restoring `cx.actor`, `cx.role`, and `cx.mutation_decision_id` on return),
/// while recording `run_id`, `trigger`, and `triggered_by_*` on the run event.
pub async fn run_post_import_in_tx(
    cx: &mut Cx<'_>,
    opts: PostImportOptions<'_>,
) -> Result<PostImportReport, CommandError> {
    let (triggered_by_kind, triggered_by_id) = caller_identity(cx.actor);
    let prev_actor = cx.actor;
    let prev_role = cx.role;
    let prev_decision = cx.mutation_decision_id;
    let prev_run_id = cx.run_id;

    cx.actor = &SYSTEM_ACTOR;
    cx.role = None;
    cx.mutation_decision_id = None;

    let res = run_post_import_as_system(cx, opts, triggered_by_kind, triggered_by_id).await;

    cx.actor = prev_actor;
    cx.role = prev_role;
    cx.mutation_decision_id = prev_decision;
    cx.run_id = prev_run_id;

    res
}

async fn run_post_import_as_system(
    cx: &mut Cx<'_>,
    opts: PostImportOptions<'_>,
    triggered_by_kind: ActorKind,
    triggered_by_id: Option<Uuid>,
) -> Result<PostImportReport, CommandError> {
    let run_id = match cx.run_id {
        Some(existing) => existing,
        None => {
            let id = new_id();
            agent_runs::ensure_system_run(&mut cx.tx, cx.company_id, id, Some(opts.trigger), cx.now).await?;
            cx.run_id = Some(id);
            id
        }
    };
    let only_ids_deduped: Option<Vec<Uuid>> = opts.only_ids.map(dedupe_ids);
    let only_ids_set: Option<HashSet<Uuid>> = only_ids_deduped.as_ref().map(|v| v.iter().copied().collect());

    let overlap_ids = overlap_review_deferred_ids(cx).await?;
    let overlap_review_deferred = overlap_ids.len();

    let mut skip_ids: HashSet<Uuid> = overlap_ids.into_iter().collect();
    if let Some(extra) = opts.exclude_ids {
        skip_ids.extend(extra.iter().copied());
    }

    let mut transfer_matches: usize = 0;
    let check_matched: usize = 0;
    let mut loan_matched: usize = 0;
    let mut stripe_payout_matched: usize = 0;
    let mut auto_applied: usize = 0;
    let mut merchant_applied: usize = 0;
    let mut ai_eligible_pending: i64 = 0;
    let ai_queued = false;
    let mut failures: Vec<AutomationRowFailure> = Vec::new();

    for &step in POST_IMPORT_PIPELINE {
        match step {
            PipelineStep::TransferMatching => {
                // Transfer pairs first, so later steps never categorize either side.
                let exclude: Vec<Uuid> = skip_ids.iter().copied().collect();
                let outcome = transfer::suggest_transfers_in_tx(
                    cx,
                    transfer::SuggestOptions {
                        window_days: None,
                        exclude_ids: &exclude,
                        focus_ids: only_ids_deduped.as_deref(),
                    },
                )
                .await?;
                transfer_matches = outcome.matches.len();
                skip_ids.extend(transfers::list_active_transaction_ids(&mut cx.tx).await?);
            }
            PipelineStep::PrintedCheckMatch => {
                // SEAM(checks): printed checks are not yet built. Once check
                // entries exist, match pending rows whose description carries a
                // check number (e.g. "CHECK #1234", "CHK 1234") on the same bank
                // GL account at the exact amount and add claimed IDs to `skip_ids`.
            }
            PipelineStep::LoanPaymentMatch => {
                let loan_outcome = loan::scan_active_loans_in_tx(cx, &skip_ids, only_ids_set.as_ref()).await?;
                loan_matched = loan_outcome.claimed_ids.len();
                skip_ids.extend(loan_outcome.claimed_ids);
                for skip in loan_outcome.skipped {
                    failures.push(AutomationRowFailure {
                        step,
                        transaction_id: skip.transaction_id,
                        code: skip.code,
                        error: skip.error,
                    });
                }
            }
            // Note: legacy Rails step 4 (single-customer Rentvine payment-gateway
            // deposit explanation) is intentionally not carried over.
            PipelineStep::StripePayoutSettle => {
                let outcome = stripe_payout::settle_in_tx(cx, &skip_ids, only_ids_set.as_ref()).await?;
                stripe_payout_matched = outcome.claimed_ids.len();
                skip_ids.extend(outcome.claimed_ids);
                for skip in outcome.skipped {
                    failures.push(AutomationRowFailure {
                        step,
                        transaction_id: skip.transaction_id,
                        code: skip.code,
                        error: skip.reason,
                    });
                }
            }
            PipelineStep::AutoApplyRules => {
                let auto_rules = rules::list_auto_apply(&mut cx.tx).await?;
                for rule_row in auto_rules {
                    let exclude_vec: Vec<Uuid> = skip_ids.iter().copied().collect();
                    let outcome =
                        rule::apply_rule_in_tx(cx, rule_row.id, Some(&exclude_vec), only_ids_deduped.as_deref())
                            .await?;
                    auto_applied += outcome.successes.len();
                    skip_ids.extend(outcome.successes);
                    for f in outcome.failures {
                        failures.push(AutomationRowFailure {
                            step,
                            transaction_id: f.id,
                            code: f.code,
                            error: f.error,
                        });
                    }
                }
            }
            PipelineStep::MerchantMappings => {
                let exclude_vec: Vec<Uuid> = skip_ids.iter().copied().collect();
                let candidates = store_auto::list_pending_candidates_oldest_first(
                    &mut cx.tx,
                    &exclude_vec,
                    only_ids_deduped.as_deref(),
                )
                .await?;

                for candidate in candidates {
                    if skip_ids.contains(&candidate.id) {
                        continue;
                    }
                    let normalized = domain_mm::normalize_opt(candidate.description.as_deref());
                    if normalized.is_empty() {
                        continue;
                    }
                    let Some(mapping) = merchant_mappings::find_auto_apply_eligible(&mut cx.tx, &normalized).await?
                    else {
                        continue;
                    };
                    let Some(account_id) = mapping.default_account_id else {
                        continue;
                    };

                    let txn_id = candidate.id;
                    let mapping_id = mapping.id;
                    let contact_id = mapping.contact_id;
                    let evidence = json!({
                        "application": "merchant_mapping",
                        "automation_run_id": run_id,
                        "merchant_mapping_id": mapping.id,
                        "normalized_merchant_name": mapping.normalized_merchant_name,
                        "confidence_score": mapping.confidence_score,
                        "use_count": mapping.use_count,
                    });

                    let res = cx
                        .in_savepoint("automation_merchant_apply", move |cx| {
                            Box::pin(async move {
                                let row = bank_transactions::get_for_update(&mut cx.tx, txn_id)
                                    .await?
                                    .ok_or(CommandError::NotFound("bank_transaction"))?;
                                if row.status != TransactionStatus::Pending {
                                    return Ok(false);
                                }
                                let memo = row.description.clone();
                                bank_txn_cmd::categorize_row(
                                    cx,
                                    &row,
                                    bank_txn_cmd::Categorization {
                                        target: bank_txn_cmd::CategorizationTarget::Single { account_id },
                                        period_id: None,
                                        memo,
                                        contact_id,
                                        segments: Vec::new(),
                                        source: EntrySource::Import,
                                        learn_merchant_memory: false,
                                    },
                                    bank_txn_cmd::CategorizationLineage {
                                        actor_kind: Some(ActorKind::System),
                                        actor_id: None,
                                        mutation_decision_id: None,
                                        rule_type: Some("merchant_mapping".to_owned()),
                                        rule_id: Some(mapping_id),
                                        rule_version: None,
                                        rule_version_id: None,
                                        evidence,
                                    },
                                )
                                .await?;
                                merchant_mappings::mark_auto_applied(&mut cx.tx, mapping_id, cx.now).await?;
                                Ok(true)
                            })
                        })
                        .await;

                    match res {
                        Ok(true) => {
                            merchant_applied += 1;
                            skip_ids.insert(txn_id);
                        }
                        Ok(false) => {}
                        Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
                        Err(err) => {
                            failures.push(AutomationRowFailure {
                                step,
                                transaction_id: txn_id,
                                code: err.code(),
                                error: err.to_string(),
                            });
                        }
                    }
                }
            }
            PipelineStep::AiBatchCategorize => {
                // SEAM(#54): when AI categorization is enabled and remaining
                // eligible pending rows exist, enqueue the async batch AI job
                // (skipping external enqueue when `cx.preview`).
                let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
                if company_settings.ai_enabled && company_settings.ai_categorization_enabled {
                    let exclude_vec: Vec<Uuid> = skip_ids.iter().copied().collect();
                    ai_eligible_pending =
                        store_auto::count_pending_filtered(&mut cx.tx, &exclude_vec, only_ids_deduped.as_deref())
                            .await?;
                }
            }
        }
    }

    let pending_count = store_auto::count_pending(&mut cx.tx).await?;
    let total_handled = (check_matched + loan_matched + stripe_payout_matched + auto_applied + merchant_applied) as u64;
    let pct = if opts.imported_count > 0 {
        auto_handled_pct(total_handled, opts.imported_count as u64)
    } else {
        0.0
    };

    cx.emit(
        "automation.run_completed",
        Some(run_id),
        json!({
            "run_id": run_id,
            "trigger": opts.trigger,
            "source_entity_id": opts.source_entity_id,
            "triggered_by_kind": triggered_by_kind,
            "triggered_by_id": triggered_by_id,
            "scoped": only_ids_deduped.is_some(),
            "imported_count": opts.imported_count,
            "transfer_matches": transfer_matches,
            "check_matched": check_matched,
            "loan_matched": loan_matched,
            "stripe_payout_matched": stripe_payout_matched,
            "auto_applied": auto_applied,
            "merchant_applied": merchant_applied,
            "overlap_review_deferred": overlap_review_deferred,
            "ai_eligible_pending": ai_eligible_pending,
            "ai_queued": ai_queued,
            "pending_count": pending_count,
            "auto_handled_pct": pct,
            "failure_count": failures.len(),
        }),
    )
    .await?;

    if opts.imported_count > 0 {
        cx.emit(
            "import_completed",
            opts.source_entity_id.or(Some(run_id)),
            json!({
                "run_id": run_id,
                "trigger": opts.trigger,
                "source_entity_id": opts.source_entity_id,
                "triggered_by_kind": triggered_by_kind,
                "triggered_by_id": triggered_by_id,
                "imported_count": opts.imported_count,
                "transfer_matches": transfer_matches,
                "check_matched": check_matched,
                "loan_matched": loan_matched,
                "stripe_payout_matched": stripe_payout_matched,
                "auto_applied": auto_applied,
                "merchant_applied": merchant_applied,
                "overlap_review_deferred": overlap_review_deferred,
                "pending_count": pending_count,
                "auto_handled_pct": pct,
            }),
        )
        .await?;
    }

    Ok(PostImportReport {
        run_id,
        trigger: opts.trigger.to_owned(),
        pipeline_steps: POST_IMPORT_PIPELINE,
        imported_count: opts.imported_count,
        transfer_matches,
        check_matched,
        loan_matched,
        stripe_payout_matched,
        auto_applied,
        merchant_applied,
        overlap_review_deferred,
        ai_eligible_pending,
        ai_queued,
        pending_count,
        auto_handled_pct: pct,
        failures,
    })
}

/// Runs the post-import pipeline inside a savepoint so any error rolls back
/// only the automation step, records `automation.post_import_failed`, and
/// returns `PostImportOutcome { failed: true, .. }` without ever failing or
/// rolling back the triggering import.
pub async fn run_post_import_isolated(cx: &mut Cx<'_>, opts: PostImportOptions<'_>) -> PostImportOutcome {
    let only_ids: Option<Vec<Uuid>> = opts.only_ids.map(|s| s.to_vec());
    let exclude_ids: Option<Vec<Uuid>> = opts.exclude_ids.map(|s| s.to_vec());
    let imported_count = opts.imported_count;
    let trigger = opts.trigger.to_owned();
    let source_entity_id = opts.source_entity_id;

    let trigger_for_closure = trigger.clone();
    run_post_import_isolated_with(cx, source_entity_id, &trigger, imported_count, move |cx| {
        Box::pin(async move {
            run_post_import_in_tx(
                cx,
                PostImportOptions {
                    only_ids: only_ids.as_deref(),
                    exclude_ids: exclude_ids.as_deref(),
                    imported_count,
                    trigger: &trigger_for_closure,
                    source_entity_id,
                },
            )
            .await
        })
    })
    .await
}

/// Executes an arbitrary post-import callback inside a savepoint. On error,
/// rolls back only the savepoint, logs the error, records an
/// `automation.post_import_failed` system event, and returns
/// `PostImportOutcome { failed: true, .. }`.
pub async fn run_post_import_isolated_with<F>(
    cx: &mut Cx<'_>,
    source_entity_id: Option<Uuid>,
    trigger: &str,
    imported_count: usize,
    f: F,
) -> PostImportOutcome
where
    F: for<'b> FnOnce(
        &'b mut Cx<'_>,
    ) -> Pin<Box<dyn Future<Output = Result<PostImportReport, CommandError>> + Send + 'b>>,
{
    match cx.in_savepoint("post_import_automation", f).await {
        Ok(report) => PostImportOutcome {
            run_id: Some(report.run_id),
            transfer_matches: report.transfer_matches,
            check_matched: report.check_matched,
            loan_matched: report.loan_matched,
            stripe_payout_matched: report.stripe_payout_matched,
            auto_applied: report.auto_applied,
            merchant_applied: report.merchant_applied,
            pending_count: report.pending_count,
            failed: false,
        },
        Err(err) => {
            tracing::error!(
                source_entity_id = ?source_entity_id,
                trigger,
                error = %err,
                "post-import automation failed; import remains committed"
            );
            let (triggered_by_kind, triggered_by_id) = caller_identity(cx.actor);
            let prev_actor = cx.actor;
            let prev_role = cx.role;
            let prev_decision = cx.mutation_decision_id;
            cx.actor = &SYSTEM_ACTOR;
            cx.role = None;
            cx.mutation_decision_id = None;

            let _ = cx
                .emit(
                    "automation.post_import_failed",
                    source_entity_id,
                    json!({
                        "trigger": trigger,
                        "source_entity_id": source_entity_id,
                        "imported_count": imported_count,
                        "triggered_by_kind": triggered_by_kind,
                        "triggered_by_id": triggered_by_id,
                        "error_code": err.code(),
                        "error": err.to_string(),
                    }),
                )
                .await;

            cx.actor = prev_actor;
            cx.role = prev_role;
            cx.mutation_decision_id = prev_decision;

            PostImportOutcome::failed_empty()
        }
    }
}

// ── automation.run ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunInput {
    only_ids: Option<Vec<Uuid>>,
    exclude_ids: Option<Vec<Uuid>>,
    imported_count: Option<usize>,
}

async fn run_command(cx: &mut Cx<'_>, input: RunInput) -> Result<Value, CommandError> {
    let report = run_post_import_in_tx(
        cx,
        PostImportOptions {
            only_ids: input.only_ids.as_deref(),
            exclude_ids: input.exclude_ids.as_deref(),
            imported_count: input.imported_count.unwrap_or(0),
            trigger: "automation.run",
            source_entity_id: None,
        },
    )
    .await?;

    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}

// ── automation.autopilot ──────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

async fn autopilot(cx: &mut Cx<'_>, _input: EmptyInput) -> Result<Value, CommandError> {
    let (triggered_by_kind, triggered_by_id) = caller_identity(cx.actor);
    let prev_actor = cx.actor;
    let prev_role = cx.role;
    let prev_decision = cx.mutation_decision_id;
    let prev_run_id = cx.run_id;

    cx.actor = &SYSTEM_ACTOR;
    cx.role = None;
    cx.mutation_decision_id = None;

    let res = autopilot_as_system(cx, triggered_by_kind, triggered_by_id).await;

    cx.actor = prev_actor;
    cx.role = prev_role;
    cx.mutation_decision_id = prev_decision;
    cx.run_id = prev_run_id;

    res
}

async fn autopilot_as_system(
    cx: &mut Cx<'_>,
    triggered_by_kind: ActorKind,
    triggered_by_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    let run_id = match cx.run_id {
        Some(existing) => existing,
        None => {
            let id = new_id();
            agent_runs::ensure_system_run(&mut cx.tx, cx.company_id, id, Some("automation.autopilot"), cx.now).await?;
            cx.run_id = Some(id);
            id
        }
    };
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;

    let skip_reason = if company_settings.books_kept_elsewhere {
        Some("books_kept_elsewhere")
    } else if company_settings.ledger_start_date.is_none() {
        Some("ledger_start_date_missing")
    } else if !company_settings.autopilot_enabled {
        Some("autopilot_disabled")
    } else {
        None
    };

    if let Some(reason) = skip_reason {
        let pending_count = store_auto::count_pending(&mut cx.tx).await?;
        cx.emit(
            "automation.autopilot_completed",
            Some(run_id),
            json!({
                "run_id": run_id,
                "skipped": true,
                "skip_reason": reason,
                "triggered_by_kind": triggered_by_kind,
                "triggered_by_id": triggered_by_id,
                "transfers_confirmed": 0,
                "clearing_settled": 0,
                "pending_count": pending_count,
            }),
        )
        .await?;

        return Ok(json!({
            "run_id": run_id,
            "skipped": true,
            "skip_reason": reason,
            "phases": AUTOPILOT_PHASES,
            "transfers_confirmed": 0,
            "clearing_settled": 0,
            "processed": Value::Null,
            "pending_count": pending_count,
        }));
    }

    let mut transfers_confirmed: usize = 0;
    let mut clearing_settled: usize = 0;
    let mut processed: Option<PostImportReport> = None;

    for &phase in AUTOPILOT_PHASES {
        match phase {
            AutopilotPhase::TransferConfirm => {
                transfers_confirmed = confirm_unambiguous_transfers(cx).await?;
            }
            AutopilotPhase::ClearingSettle => {
                let held = overlap_review_deferred_ids(cx).await?;
                clearing_settled = clearing::settle_unambiguous_in_autopilot(cx, &held).await?;
            }
            AutopilotPhase::PostImportBacklog => {
                let report = run_post_import_as_system(
                    cx,
                    PostImportOptions {
                        only_ids: None,
                        exclude_ids: None,
                        imported_count: 0,
                        trigger: "automation.autopilot",
                        source_entity_id: Some(run_id),
                    },
                    triggered_by_kind,
                    triggered_by_id,
                )
                .await?;
                processed = Some(report);
            }
        }
    }

    let pending_count = processed.as_ref().map(|p| p.pending_count).unwrap_or(0);

    cx.emit(
        "automation.autopilot_completed",
        Some(run_id),
        json!({
            "run_id": run_id,
            "skipped": false,
            "skip_reason": Value::Null,
            "triggered_by_kind": triggered_by_kind,
            "triggered_by_id": triggered_by_id,
            "transfers_confirmed": transfers_confirmed,
            "clearing_settled": clearing_settled,
            "post_import_run_id": processed.as_ref().map(|p| p.run_id),
            "loan_matched": processed.as_ref().map_or(0, |p| p.loan_matched),
            "auto_applied": processed.as_ref().map_or(0, |p| p.auto_applied),
            "merchant_applied": processed.as_ref().map_or(0, |p| p.merchant_applied),
            "pending_count": pending_count,
        }),
    )
    .await?;

    Ok(json!({
        "run_id": run_id,
        "skipped": false,
        "skip_reason": Value::Null,
        "phases": AUTOPILOT_PHASES,
        "transfers_confirmed": transfers_confirmed,
        "clearing_settled": clearing_settled,
        "processed": processed,
        "pending_count": pending_count,
    }))
}

// ── automation.stats ──────────────────────────────────────────────────────────

async fn stats(cx: &mut Cx<'_>, _input: EmptyInput) -> Result<Value, CommandError> {
    let since_30d = cx.now - Duration::days(30);
    let summary = store_auto::fetch_automation_stats(&mut cx.tx, since_30d).await?;
    serde_json::to_value(summary).map_err(|e| CommandError::Internal(e.into()))
}

/// Nightly transfer step: re-run the matcher over the whole backlog, then
/// confirm each suggested pair that is unambiguous: both rows still pending,
/// exact opposite amounts, and exactly two pending rows in the company carry
/// that amount inside the matcher window around the pair. Anything else stays
/// suggested for a person.
async fn confirm_unambiguous_transfers(cx: &mut Cx<'_>) -> Result<usize, CommandError> {
    let held = overlap_review_deferred_ids(cx).await?;
    let suggested_run = transfer::suggest_transfers_in_tx(
        cx,
        transfer::SuggestOptions {
            window_days: None,
            exclude_ids: &held,
            focus_ids: None,
        },
    )
    .await?;
    let window = Duration::days(i64::from(suggested_run.window_days));
    let pending = transfers::list_pending_candidates(&mut cx.tx, &held).await?;
    let suggested = transfers::list(
        &mut cx.tx,
        &transfers::ListFilter {
            status: Some(MatchStatus::Suggested),
            match_type: Some(MatchType::Transfer),
            limit: 10_000,
            ..Default::default()
        },
    )
    .await?;

    let mut confirmed = 0;
    for m in suggested {
        let (l, r) = (&m.left_transaction, &m.right_transaction);
        if l.status != TransactionStatus::Pending
            || r.status != TransactionStatus::Pending
            || l.amount_cents.0 != -r.amount_cents.0
        {
            continue;
        }
        let from = l.posted_on.min(r.posted_on) - window;
        let to = l.posted_on.max(r.posted_on) + window;
        let abs = l.amount_cents.0.abs();
        let carriers = pending
            .iter()
            .filter(|c| c.amount.0.abs() == abs && c.posted_on >= from && c.posted_on <= to)
            .count();
        if carriers != 2 {
            continue;
        }
        let id = m.id;
        match cx
            .in_savepoint("autopilot_transfer_confirm", move |cx| {
                Box::pin(async move { transfer::confirm_by_id_in_tx(cx, id, None).await })
            })
            .await
        {
            Ok(_) => confirmed += 1,
            Err(CommandError::Internal(e)) => return Err(CommandError::Internal(e)),
            Err(_) => {}
        }
    }
    Ok(confirmed)
}
