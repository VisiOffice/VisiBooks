//! Payment clearing (undeposited funds) settlement commands (`clearing.*`) and
//! autopilot settlement helper (issue #58).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::clearing::{
    self as domain, AwaitingCheck, AwaitingPayment, BankRowContext, ClearingError, PaymentKind, SettlePaymentInput,
};
use visibooks_domain::ledger::EntrySource;
use visibooks_store::accounts::Account;
use visibooks_store::bank_transactions::{self, ImportedTransaction};
use visibooks_store::clearing::{self as store_clearing, ClearingSettlement, NewClearingSettlement, WriteError};
use visibooks_store::events::ActorKind;
use visibooks_store::journal::JournalEntryRow;
use visibooks_store::settings;

use super::{
    CommandError, Cx, bank_transaction as bank_txn_cmd, journal as journal_cmd, parse, payment as payment_cmd,
};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "clearing.candidates" => candidates(cx, parse(input)?).await,
        "clearing.settle" => settle(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn actor_identity(actor: &Actor) -> (Option<ActorKind>, Option<Uuid>) {
    match actor {
        Actor::Person { person_id } => (Some(ActorKind::Person), Some(*person_id)),
        Actor::Agent { key_id, .. } => (Some(ActorKind::Agent), Some(*key_id)),
        Actor::System => (Some(ActorKind::System), None),
    }
}

fn domain_err(e: ClearingError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::AlreadySettled => {
            CommandError::refused("payment_already_settled", "Payment has already been settled")
        }
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

/// Resolves the company's active clearing account when present, returning
/// `Ok(None)` if no clearing account is configured or available (never creates
/// an account).
pub(crate) async fn resolve_active_clearing_account_optional(cx: &mut Cx<'_>) -> Result<Option<Account>, CommandError> {
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    match payment_cmd::resolve_clearing_account(cx, company_settings.payment_clearing_account_id).await {
        Ok(acct) => Ok(Some(acct)),
        Err(CommandError::Refused {
            code: "clearing_account_missing" | "clearing_account_inactive" | "clearing_account_not_found",
            ..
        }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Loads all awaiting clearing payments (customer and vendor) touching
/// `clearing_account_id`, optionally constrained to `date_range`.
pub(crate) async fn load_awaiting_payments(
    cx: &mut Cx<'_>,
    clearing_account_id: Uuid,
    kind_filter: Option<PaymentKind>,
    date_range: Option<(chrono::NaiveDate, chrono::NaiveDate)>,
) -> Result<Vec<AwaitingPayment>, CommandError> {
    let mut out = Vec::new();
    if kind_filter.is_none() || kind_filter == Some(PaymentKind::Customer) {
        let mut customer =
            store_clearing::list_awaiting_customer_payments(&mut cx.tx, clearing_account_id, date_range).await?;
        out.append(&mut customer);
    }
    if kind_filter.is_none() || kind_filter == Some(PaymentKind::Vendor) {
        let mut vendor =
            store_clearing::list_awaiting_vendor_payments(&mut cx.tx, clearing_account_id, date_range).await?;
        out.append(&mut vendor);
    }
    Ok(out)
}

// ── clearing.candidates ──────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidatesInput {
    imported_transaction_id: Uuid,
    limit: Option<usize>,
}

async fn candidates(cx: &mut Cx<'_>, input: CandidatesInput) -> Result<Value, CommandError> {
    let limit = domain::validate_candidates_limit(input.limit).map_err(|e| CommandError::Invalid(e.into()))?;

    let txn = bank_transactions::get(&mut cx.tx, input.imported_transaction_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let expected_kind = PaymentKind::expected_for_bank_amount(txn.amount_cents).ok();
    let clearing_acct = resolve_active_clearing_account_optional(cx).await?;

    let (ranked, groups) = match (expected_kind, &clearing_acct) {
        (Some(kind), Some(acct)) => {
            let group_window = domain::group_candidate_window(txn.posted_on);
            let awaiting = load_awaiting_payments(cx, acct.id, Some(kind), Some(group_window)).await?;
            let bank_row = BankRowContext {
                id: txn.id,
                posted_on: txn.posted_on,
                amount_cents: txn.amount_cents,
                contact_id: txn.contact_id,
            };
            let singles = domain::rank_candidates(&bank_row, &awaiting, limit);
            let grp = domain::find_candidate_groups(&bank_row, &awaiting);
            (singles, grp)
        }
        _ => (Vec::new(), Vec::new()),
    };

    Ok(json!({
        "transaction": {
            "id": txn.id,
            "posted_on": txn.posted_on,
            "description": txn.description,
            "amount_cents": txn.amount_cents,
            "amount_minor": txn.amount_cents,
            "status": txn.status,
            "contact_id": txn.contact_id,
        },
        "clearing_account_id": clearing_acct.map(|a| a.id),
        "expected_payment_kind": expected_kind,
        "groups": groups,
        "candidates": ranked,
    }))
}

// ── clearing.settle ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettleInput {
    imported_transaction_id: Uuid,
    payment_ids: Vec<Uuid>,
    payment_kind: Option<PaymentKind>,
}

#[derive(Serialize)]
struct SettledPaymentSummary {
    payment_id: Uuid,
    payment_kind: PaymentKind,
    payment_type: &'static str,
    clearing_amount_cents: Cents,
    clearing_amount_minor: Cents,
}

pub(crate) struct SettleOutcome {
    pub transaction: ImportedTransaction,
    pub journal_entry: JournalEntryRow,
    pub settlements: Vec<ClearingSettlement>,
    pub payment_kind: PaymentKind,
    pub settled_payments: Vec<(Uuid, Cents)>,
}

/// Settles one pending imported bank transaction against one or more awaiting
/// clearing payments inside the caller's transaction:
/// 1. Locks the bank row and selected payments in deterministic order.
/// 2. Validates pending status, direction, awaiting state, and exact sum.
/// 3. Inserts one `clearing_settlements` row per payment.
/// 4. Categorizes the bank row to the clearing account through the single
///    categorizer (`bank_transaction::categorize_row`).
/// 5. Emits `clearing.settled`.
pub(crate) async fn settle_in_tx(
    cx: &mut Cx<'_>,
    imported_transaction_id: Uuid,
    payment_ids: Vec<Uuid>,
    explicit_kind: Option<PaymentKind>,
    source_label: &'static str,
) -> Result<SettleOutcome, CommandError> {
    let row = bank_transactions::get_for_update(&mut cx.tx, imported_transaction_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    if row.status != TransactionStatus::Pending {
        return Err(domain_err(ClearingError::TransactionNotPending(row.status)));
    }
    let expected_kind = PaymentKind::expected_for_bank_amount(row.amount_cents).map_err(domain_err)?;

    if payment_ids.is_empty() {
        return Err(domain_err(ClearingError::NoPayments));
    }
    let mut seen = HashSet::with_capacity(payment_ids.len());
    for &pid in &payment_ids {
        if !seen.insert(pid) {
            return Err(domain_err(ClearingError::DuplicatePayment { payment_id: pid }));
        }
    }

    if let Some(kind) = explicit_kind
        && kind != expected_kind
    {
        return Err(domain_err(ClearingError::WrongPaymentDirection {
            expected: expected_kind,
        }));
    }

    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let clearing_acct = payment_cmd::resolve_clearing_account(cx, company_settings.payment_clearing_account_id).await?;

    struct ReadyPayment {
        id: Uuid,
        contact_id: Uuid,
        contact_name: String,
        contact_archived: bool,
        clearing_amount_cents: Cents,
    }

    let ready_payments: Vec<ReadyPayment> = match expected_kind {
        PaymentKind::Customer => {
            let locked =
                store_clearing::lock_customer_payments_for_settle(&mut cx.tx, &payment_ids, clearing_acct.id).await?;
            let by_id: HashMap<Uuid, _> = locked.into_iter().map(|p| (p.id, p)).collect();
            if by_id.len() != payment_ids.len() {
                let missing: Vec<Uuid> = payment_ids
                    .iter()
                    .copied()
                    .filter(|id| !by_id.contains_key(id))
                    .collect();
                if store_clearing::any_vendor_payment_exists(&mut cx.tx, &missing).await? {
                    return Err(domain_err(ClearingError::WrongPaymentDirection {
                        expected: PaymentKind::Customer,
                    }));
                }
                return Err(CommandError::NotFound("payment"));
            }

            let ordered: Vec<_> = payment_ids
                .iter()
                .map(|id| by_id.get(id).expect("verified all ids present"))
                .collect();

            let domain_inputs: Vec<SettlePaymentInput> = ordered
                .iter()
                .map(|p| SettlePaymentInput {
                    id: p.id,
                    payment_kind: PaymentKind::Customer,
                    check: AwaitingCheck {
                        payment_status: p.status,
                        gl_status: p.gl_status,
                        journal_entry_status: p.journal_entry_status,
                        clearing_amount_cents: p.clearing_amount_cents,
                        already_settled: p.already_settled,
                    },
                })
                .collect();

            domain::validate_settle(row.status, row.amount_cents, &domain_inputs).map_err(domain_err)?;

            ordered
                .into_iter()
                .map(|p| ReadyPayment {
                    id: p.id,
                    contact_id: p.contact_id,
                    contact_name: p.contact_name.clone(),
                    contact_archived: p.contact_archived,
                    clearing_amount_cents: p.clearing_amount_cents,
                })
                .collect()
        }
        PaymentKind::Vendor => {
            let locked =
                store_clearing::lock_vendor_payments_for_settle(&mut cx.tx, &payment_ids, clearing_acct.id).await?;
            let by_id: HashMap<Uuid, _> = locked.into_iter().map(|p| (p.id, p)).collect();
            if by_id.len() != payment_ids.len() {
                let missing: Vec<Uuid> = payment_ids
                    .iter()
                    .copied()
                    .filter(|id| !by_id.contains_key(id))
                    .collect();
                if store_clearing::any_customer_payment_exists(&mut cx.tx, &missing).await? {
                    return Err(domain_err(ClearingError::WrongPaymentDirection {
                        expected: PaymentKind::Vendor,
                    }));
                }
                return Err(CommandError::NotFound("vendor_payment"));
            }

            let ordered: Vec<_> = payment_ids
                .iter()
                .map(|id| by_id.get(id).expect("verified all ids present"))
                .collect();

            let domain_inputs: Vec<SettlePaymentInput> = ordered
                .iter()
                .map(|p| SettlePaymentInput {
                    id: p.id,
                    payment_kind: PaymentKind::Vendor,
                    check: AwaitingCheck::for_vendor(
                        p.status,
                        p.gl_status,
                        p.journal_entry_status,
                        p.clearing_amount_cents,
                        p.already_settled,
                    ),
                })
                .collect();

            domain::validate_settle(row.status, row.amount_cents, &domain_inputs).map_err(domain_err)?;

            ordered
                .into_iter()
                .map(|p| ReadyPayment {
                    id: p.id,
                    contact_id: p.contact_id,
                    contact_name: p.contact_name.clone(),
                    contact_archived: p.contact_archived,
                    clearing_amount_cents: p.clearing_amount_cents,
                })
                .collect()
        }
    };

    let (created_by_kind, created_by_id) = actor_identity(cx.actor);
    let mut settlements = Vec::with_capacity(ready_payments.len());
    let mut settlement_ids = Vec::with_capacity(ready_payments.len());
    let mut settled_payments = Vec::with_capacity(ready_payments.len());

    for p in &ready_payments {
        let (payment_id, vendor_payment_id) = match expected_kind {
            PaymentKind::Customer => (Some(p.id), None),
            PaymentKind::Vendor => (None, Some(p.id)),
        };
        let created = store_clearing::insert(
            &mut cx.tx,
            cx.company_id,
            NewClearingSettlement {
                imported_transaction_id: row.id,
                payment_kind: expected_kind,
                payment_id,
                vendor_payment_id,
                amount_cents: p.clearing_amount_cents,
                created_by_kind,
                created_by_id,
                mutation_decision_id: cx.mutation_decision_id,
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;
        settlement_ids.push(created.id);
        settled_payments.push((p.id, p.clearing_amount_cents));
        settlements.push(created);
    }

    let contact_names: Vec<Option<&str>> = ready_payments.iter().map(|p| Some(p.contact_name.as_str())).collect();
    let memo = domain::build_settlement_memo(expected_kind, &contact_names, ready_payments.len());
    let contact_id = ready_payments
        .first()
        .filter(|p| !p.contact_archived)
        .map(|p| p.contact_id);

    let outcome = bank_txn_cmd::categorize_row(
        cx,
        &row,
        bank_txn_cmd::Categorization {
            target: bank_txn_cmd::CategorizationTarget::Single {
                account_id: clearing_acct.id,
            },
            period_id: None,
            memo: Some(memo),
            contact_id,
            segments: Vec::new(),
            source: EntrySource::Import,
            learn_merchant_memory: false,
        },
        bank_txn_cmd::CategorizationLineage {
            actor_kind: created_by_kind,
            actor_id: created_by_id,
            mutation_decision_id: cx.mutation_decision_id,
            rule_type: Some("clearing_settlement".to_owned()),
            rule_id: None,
            rule_version: None,
            rule_version_id: None,
            evidence: json!({
                "source": source_label,
                "clearing_account_id": clearing_acct.id,
                "payment_kind": expected_kind,
                "payment_ids": payment_ids,
                "settlement_ids": settlement_ids,
            }),
        },
    )
    .await?;

    cx.emit(
        "clearing.settled",
        Some(outcome.transaction.id),
        json!({
            "imported_transaction_id": outcome.transaction.id,
            "journal_entry_id": outcome.journal_entry.id,
            "clearing_account_id": clearing_acct.id,
            "payment_kind": expected_kind,
            "payment_ids": payment_ids,
            "settlement_ids": settlement_ids,
            "amount_cents": outcome.transaction.amount_cents.abs(),
            "source": source_label,
        }),
    )
    .await?;

    Ok(SettleOutcome {
        transaction: outcome.transaction,
        journal_entry: outcome.journal_entry,
        settlements,
        payment_kind: expected_kind,
        settled_payments,
    })
}

async fn settle(cx: &mut Cx<'_>, input: SettleInput) -> Result<Value, CommandError> {
    let outcome = settle_in_tx(
        cx,
        input.imported_transaction_id,
        input.payment_ids,
        input.payment_kind,
        "clearing.settle",
    )
    .await?;

    let journal_entry_id = outcome.journal_entry.id;
    let transaction_id = outcome.transaction.id;
    let payment_kind = outcome.payment_kind;
    let journal_entry = journal_cmd::serialize_detail(cx, outcome.journal_entry).await?;
    let transaction = bank_txn_cmd::serialize_transaction_view(outcome.transaction)?;
    let payments: Vec<SettledPaymentSummary> = outcome
        .settled_payments
        .into_iter()
        .map(|(payment_id, clearing_amount_cents)| SettledPaymentSummary {
            payment_id,
            payment_kind,
            payment_type: payment_kind.rails_payment_type(),
            clearing_amount_cents,
            clearing_amount_minor: clearing_amount_cents,
        })
        .collect();

    Ok(json!({
        "settled": true,
        "transaction_id": transaction_id,
        "transaction": transaction,
        "journal_entry_id": journal_entry_id,
        "journal_entry": journal_entry,
        "settlements": outcome.settlements,
        "payments": payments,
    }))
}

// ── Nightly autopilot clearing phase ─────────────────────────────────────────

/// Settles pending bank rows against awaiting clearing payments when a row and
/// a payment are each other's ONLY exact candidate within `±14` days.
///
/// Each settlement runs inside its own Postgres savepoint so a single row's
/// business refusal (e.g. a closed period) never aborts the rest of autopilot.
pub(crate) async fn settle_unambiguous_in_autopilot(
    cx: &mut Cx<'_>,
    exclude_ids: &[Uuid],
) -> Result<usize, CommandError> {
    let Some(clearing_acct) = resolve_active_clearing_account_optional(cx).await? else {
        return Ok(0);
    };
    let awaiting = load_awaiting_payments(cx, clearing_acct.id, None, None).await?;
    if awaiting.is_empty() {
        return Ok(0);
    }
    let pending_rows = store_clearing::list_pending_rows_for_autopilot(&mut cx.tx, exclude_ids).await?;
    let pairs = domain::select_autopilot_settlements(&pending_rows, &awaiting);

    let mut settled = 0usize;
    for pair in pairs {
        let txn_id = pair.transaction_id;
        let pay_id = pair.payment_id;
        let kind = pair.payment_kind;
        match cx
            .in_savepoint("autopilot_clearing_settle", move |cx| {
                Box::pin(
                    async move { settle_in_tx(cx, txn_id, vec![pay_id], Some(kind), "automation.autopilot").await },
                )
            })
            .await
        {
            Ok(_) => settled += 1,
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(_) => {}
        }
    }

    Ok(settled)
}
