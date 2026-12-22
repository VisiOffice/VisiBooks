//! Stripe Connect payout settlement step for the post-import automation
//! pipeline (issue #59).
//!
//! Explains bank deposits that represent a Stripe Connect payout covering one
//! or more customer payments (net of fees), categorizing each deposit through
//! the single categorizer (`bank_transaction::categorize_row`) and recording
//! one `clearing_settlements` row per payment in the same transaction.

use std::collections::HashSet;

use serde::Serialize;
use serde_json::json;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountType;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::clearing::PaymentKind;
use visibooks_domain::ledger::EntrySource;
use visibooks_domain::stripe_payout::{
    self as domain, PAYMENT_BALANCE_TXN_TYPES, StripeBalanceTransaction, StripePayout,
};
use visibooks_store::accounts::{self, Account};
use visibooks_store::clearing::{self as store_clearing, NewClearingSettlement, WriteError as ClearingWriteError};
use visibooks_store::events::ActorKind;
use visibooks_store::{bank_transactions, settings, stripe_payouts as store_stripe};

use super::{CommandError, Cx, bank_transaction as bank_txn_cmd, payment as payment_cmd};
use crate::Actor;

/// One bank row skipped during Stripe Connect payout settlement, with a stable
/// machine code and human-readable reason.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct StripePayoutSkip {
    pub transaction_id: Uuid,
    pub payout_id: Option<String>,
    pub code: &'static str,
    pub reason: String,
}

/// Outcome of running Stripe Connect payout settlement inside `cx.tx`.
#[derive(Debug, Clone, Default)]
pub(crate) struct StripePayoutSettleOutcome {
    pub claimed_ids: Vec<Uuid>,
    pub skipped: Vec<StripePayoutSkip>,
}

fn actor_identity(actor: &Actor) -> (Option<ActorKind>, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (Some(ActorKind::Person), Some(*person_id)),
        Actor::Agent { key_id, .. } => (Some(ActorKind::Agent), Some(*key_id)),
        Actor::System => (Some(ActorKind::System), None),
    }
}

fn clearing_write_err(e: ClearingWriteError) -> CommandError {
    match e {
        ClearingWriteError::AlreadySettled => {
            CommandError::refused("payment_already_settled", "payment has already been settled")
        }
        ClearingWriteError::Db(err) => CommandError::Internal(err),
    }
}

/// Resolves the processing fee expense account per the single fee-account rule:
/// 1. `company_settings.processing_fee_account_id` (must exist, active expense)
/// 2. First active expense account whose name contains `"processing fee"`
/// 3. Otherwise refused with `processing_fee_account_missing` (never auto-created)
pub(crate) async fn resolve_processing_fee_account(
    cx: &mut Cx<'_>,
    configured_id: Option<Uuid>,
) -> Result<Account, CommandError> {
    if let Some(id) = configured_id {
        let Some(acct) = accounts::get_by_id(&mut cx.tx, id).await? else {
            return Err(CommandError::refused(
                "processing_fee_account_not_found",
                "configured processing fee account not found",
            ));
        };
        if !acct.active {
            return Err(CommandError::refused(
                "processing_fee_account_inactive",
                format!("configured processing fee account '{}' is inactive", acct.name),
            ));
        }
        if acct.account_type != AccountType::Expense {
            return Err(CommandError::refused(
                "invalid_processing_fee_account",
                format!(
                    "configured processing fee account '{}' has type {}, expected expense",
                    acct.name, acct.account_type
                ),
            ));
        }
        return Ok(acct);
    }

    if let Some(found) = store_stripe::find_processing_fee_account(&mut cx.tx).await? {
        return Ok(found);
    }

    Err(CommandError::refused(
        "processing_fee_account_missing",
        "no processing fee expense account: set processing_fee_account_id or add an active expense account named Payment Processing Fees",
    ))
}

fn record_skip(
    skipped: &mut Vec<StripePayoutSkip>,
    transaction_id: Uuid,
    payout_id: Option<String>,
    code: &'static str,
    reason: String,
) {
    tracing::info!(
        transaction_id = %transaction_id,
        payout_id = ?payout_id,
        code,
        reason = %reason,
        "stripe payout settlement skipped"
    );
    skipped.push(StripePayoutSkip {
        transaction_id,
        payout_id,
        code,
        reason,
    });
}

/// Runs Stripe Connect payout settlement inside `cx.tx` for pending, positive,
/// unlinked bank rows not in `exclude_ids` (and restricted to `only_ids` when
/// provided).
///
/// Each deposit is settled inside its own savepoint so any refusal (closed
/// period, missing fee account, unknown payment, etc.) rolls back cleanly and
/// is recorded with a reason without aborting other rows or later pipeline
/// steps.
pub(crate) async fn settle_in_tx(
    cx: &mut Cx<'_>,
    exclude_ids: &HashSet<Uuid>,
    only_ids: Option<&HashSet<Uuid>>,
) -> Result<StripePayoutSettleOutcome, CommandError> {
    if !cx.stripe_payouts.is_configured() {
        return Ok(StripePayoutSettleOutcome::default());
    }

    // Payouts are read ONLY from this company's own connected account
    // (`company_settings.stripe_connect_account_id`, set by Stripe Connect
    // onboarding). There is no server-wide fallback: a company that has not
    // connected Stripe gets no payout settlement, and automation skips quietly.
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let Some(connected_account_id) = company_settings.stripe_connect_account_id else {
        return Ok(StripePayoutSettleOutcome::default());
    };

    if let Some(only) = only_ids
        && only.is_empty()
    {
        return Ok(StripePayoutSettleOutcome::default());
    }

    let exclude_vec: Vec<Uuid> = exclude_ids.iter().copied().collect();
    let only_vec: Option<Vec<Uuid>> = only_ids.map(|s| s.iter().copied().collect());
    let candidates = store_stripe::list_candidate_rows(&mut cx.tx, &exclude_vec, only_vec.as_deref()).await?;

    let Some((from, to)) = domain::payout_query_window(&candidates) else {
        return Ok(StripePayoutSettleOutcome::default());
    };

    let mut claimed_ids = Vec::new();
    let mut skipped = Vec::new();

    let payouts = match cx
        .stripe_payouts
        .list_paid_payouts(&connected_account_id, from, to)
        .await
    {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!(
                company_id = %cx.company_id,
                error = %err,
                "failed to list Stripe Connect payouts"
            );
            let reason = format!("failed to list Stripe payouts: {err}");
            for row in &candidates {
                record_skip(&mut skipped, row.id, None, "stripe_api_error", reason.clone());
            }
            emit_reconciled_event(cx, &claimed_ids, &skipped).await?;
            return Ok(StripePayoutSettleOutcome { claimed_ids, skipped });
        }
    };

    // "Exactly one UNUSED payout": a payout already settled against an earlier
    // deposit must not compete again, or it would make a later identical-amount
    // payout look ambiguous forever.
    let payout_ids: Vec<String> = payouts.iter().map(|p| p.id.clone()).collect();
    let used = store_stripe::used_payout_ids(&mut cx.tx, &payout_ids).await?;
    let payouts: Vec<StripePayout> = payouts.into_iter().filter(|p| !used.contains(&p.id)).collect();

    let match_outcome = domain::match_rows_to_payouts(&candidates, &payouts);
    for s in match_outcome.skipped {
        let payout_id = s.reason.payout_id().map(str::to_owned);
        let code = s.reason.code();
        let reason = s.reason.to_string();
        record_skip(&mut skipped, s.transaction_id, payout_id, code, reason);
    }

    for matched in match_outcome.matched {
        let txn_id = matched.transaction_id;
        let payout = matched.payout;
        let payout_id = payout.id.clone();

        let balance_txns = match cx
            .stripe_payouts
            .list_balance_transactions(&connected_account_id, &payout_id)
            .await
        {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(
                    company_id = %cx.company_id,
                    transaction_id = %txn_id,
                    payout_id = %payout_id,
                    error = %err,
                    "failed to list Stripe balance transactions for payout"
                );
                record_skip(
                    &mut skipped,
                    txn_id,
                    Some(payout_id),
                    "stripe_api_error",
                    format!("failed to list Stripe balance transactions: {err}"),
                );
                continue;
            }
        };

        let payout_for_sp = payout.clone();
        let res = cx
            .in_savepoint("automation_stripe_payout_settle", move |cx| {
                Box::pin(async move { settle_matched_row_in_tx(cx, txn_id, payout_for_sp, balance_txns).await })
            })
            .await;

        match res {
            Ok(true) => claimed_ids.push(txn_id),
            Ok(false) => {}
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => {
                record_skip(&mut skipped, txn_id, Some(payout_id), err.code(), err.to_string());
            }
        }
    }

    emit_reconciled_event(cx, &claimed_ids, &skipped).await?;

    Ok(StripePayoutSettleOutcome { claimed_ids, skipped })
}

async fn emit_reconciled_event(
    cx: &mut Cx<'_>,
    claimed_ids: &[Uuid],
    skipped: &[StripePayoutSkip],
) -> Result<(), CommandError> {
    cx.emit(
        "stripe_payout.reconciled",
        None,
        json!({
            "matched_count": claimed_ids.len(),
            "matched_transaction_ids": claimed_ids,
            "skipped_count": skipped.len(),
            "skipped": skipped,
        }),
    )
    .await?;
    Ok(())
}

async fn settle_matched_row_in_tx(
    cx: &mut Cx<'_>,
    txn_id: Uuid,
    payout: StripePayout,
    balance_txns: Vec<StripeBalanceTransaction>,
) -> Result<bool, CommandError> {
    let row = bank_transactions::get_for_update(&mut cx.tx, txn_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    if row.status != TransactionStatus::Pending || row.journal_entry_id.is_some() || row.amount_cents <= Cents::ZERO {
        return Ok(false);
    }

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let clearing_acct = payment_cmd::resolve_clearing_account(cx, company_settings.payment_clearing_account_id).await?;

    let intents: Vec<String> = balance_txns
        .iter()
        .filter(|bt| PAYMENT_BALANCE_TXN_TYPES.contains(&bt.kind.as_str()))
        .filter_map(|bt| bt.payment_intent_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let payments_by_intent =
        store_stripe::lock_stripe_payments_by_intents(&mut cx.tx, &intents, clearing_acct.id).await?;

    let explained = domain::explain_payout(&payout, row.amount_cents, &balance_txns, &payments_by_intent)
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let fee_acct = if explained.fee_split_cents != Cents::ZERO {
        Some(resolve_processing_fee_account(cx, company_settings.processing_fee_account_id).await?)
    } else {
        None
    };

    let (created_by_kind, created_by_id) = actor_identity(cx.actor);
    let mut settlement_ids = Vec::with_capacity(explained.payments.len());
    let mut payment_ids = Vec::with_capacity(explained.payments.len());
    let mut payment_intent_ids = Vec::with_capacity(explained.payments.len());

    for p in &explained.payments {
        let created = store_clearing::insert(
            &mut cx.tx,
            cx.company_id,
            NewClearingSettlement {
                imported_transaction_id: row.id,
                payment_kind: PaymentKind::Customer,
                payment_id: Some(p.payment_id),
                vendor_payment_id: None,
                amount_cents: p.clearing_amount_cents,
                created_by_kind,
                created_by_id,
                mutation_decision_id: cx.mutation_decision_id,
            },
            cx.now,
        )
        .await
        .map_err(clearing_write_err)?;
        settlement_ids.push(created.id);
        payment_ids.push(p.payment_id);
        payment_intent_ids.push(p.payment_intent_id.clone());
    }

    let memo = domain::build_payout_memo(&explained.payout_id, explained.payments.len());

    // Only attach a single contact to the journal entry when every settled
    // payment belongs to the same active contact.
    let single_contact_id = {
        let first = &explained.payments[0];
        if !first.contact_archived && explained.payments.iter().all(|p| p.contact_id == first.contact_id) {
            Some(first.contact_id)
        } else {
            None
        }
    };

    let target = if explained.payments.len() == 1 && explained.fee_split_cents == Cents::ZERO {
        bank_txn_cmd::CategorizationTarget::Single {
            account_id: clearing_acct.id,
        }
    } else {
        let mut splits = Vec::with_capacity(explained.payments.len() + usize::from(fee_acct.is_some()));
        for p in &explained.payments {
            splits.push(bank_txn_cmd::CategorizationSplit {
                account_id: clearing_acct.id,
                amount: p.clearing_amount_cents,
                memo: Some(format!("Stripe payment {}", p.payment_intent_id)),
                segments: Vec::new(),
            });
        }
        if let Some(ref fee_account) = fee_acct {
            splits.push(bank_txn_cmd::CategorizationSplit {
                account_id: fee_account.id,
                amount: explained.fee_split_cents,
                memo: Some("Stripe processing fees".to_owned()),
                segments: Vec::new(),
            });
        }
        bank_txn_cmd::CategorizationTarget::Splits(splits)
    };

    let fee_account_id = fee_acct.as_ref().map(|a| a.id);
    let outcome = bank_txn_cmd::categorize_row(
        cx,
        &row,
        bank_txn_cmd::Categorization {
            target,
            period_id: None,
            memo: Some(memo),
            contact_id: single_contact_id,
            segments: Vec::new(),
            source: EntrySource::Import,
            learn_merchant_memory: false,
        },
        bank_txn_cmd::CategorizationLineage {
            actor_kind: created_by_kind,
            actor_id: created_by_id,
            mutation_decision_id: cx.mutation_decision_id,
            rule_type: Some("stripe_payout".to_owned()),
            rule_id: None,
            rule_version: None,
            rule_version_id: None,
            evidence: json!({
                "source": "stripe_payout_settle",
                "payout_id": explained.payout_id,
                "clearing_account_id": clearing_acct.id,
                "fee_account_id": fee_account_id,
                "fee_split_cents": explained.fee_split_cents,
                "payment_ids": payment_ids,
                "payment_intent_ids": payment_intent_ids,
                "settlement_ids": settlement_ids,
            }),
        },
    )
    .await?;

    cx.emit(
        "stripe_payout.settled",
        Some(outcome.transaction.id),
        json!({
            "imported_transaction_id": outcome.transaction.id,
            "journal_entry_id": outcome.journal_entry.id,
            "payout_id": explained.payout_id,
            "clearing_account_id": clearing_acct.id,
            "fee_account_id": fee_account_id,
            "fee_cents": -explained.fee_split_cents.0,
            "deposit_cents": outcome.transaction.amount_cents,
            "payment_ids": payment_ids,
            "payment_intent_ids": payment_intent_ids,
            "settlement_ids": settlement_ids,
        }),
    )
    .await?;

    Ok(true)
}
