//! Storage queries for Stripe Connect payout settlement (issue #59).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use std::collections::HashMap;

use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::EntryStatus;
use visibooks_domain::payment::{GlStatus, PaymentStatus};
use visibooks_domain::stripe_payout::{STRIPE_CONNECT_SOURCE, StripeAwaitingPayment, StripeCandidateRow};

use crate::Tx;
use crate::accounts::{self, Account};

/// Lists pending, positive, unlinked imported bank rows eligible for Stripe
/// Connect payout matching, ordered oldest-first, respecting `exclude_ids` and
/// optional `only_ids`.
pub async fn list_candidate_rows(
    tx: &mut Tx,
    exclude_ids: &[Uuid],
    only_ids: Option<&[Uuid]>,
) -> anyhow::Result<Vec<StripeCandidateRow>> {
    let exclude_slice: Option<&[Uuid]> = (!exclude_ids.is_empty()).then_some(exclude_ids);
    let rows = sqlx::query(
        "SELECT id, posted_on, amount_cents, description
         FROM imported_transactions
         WHERE status = 'pending'
           AND journal_entry_id IS NULL
           AND amount_cents > 0
           AND ($1::uuid[] IS NULL OR NOT (id = ANY($1)))
           AND ($2::uuid[] IS NULL OR id = ANY($2))
         ORDER BY posted_on ASC, created_at ASC, id ASC",
    )
    .bind(exclude_slice)
    .bind(only_ids)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| StripeCandidateRow {
            id: r.get("id"),
            posted_on: r.get("posted_on"),
            amount_cents: Cents(r.get("amount_cents")),
            description: r.get("description"),
        })
        .collect())
}

/// Locks every customer payment recorded from Stripe Connect matching one of
/// `payment_intents` (`external_source = 'stripe_connect'`, `external_id = ANY`)
/// in deterministic UUID order (`FOR UPDATE`) and returns its current clearing
/// amount and awaiting-settlement status keyed by PaymentIntent ID.
pub async fn lock_stripe_payments_by_intents(
    tx: &mut Tx,
    payment_intents: &[String],
    clearing_account_id: Uuid,
) -> anyhow::Result<HashMap<String, StripeAwaitingPayment>> {
    if payment_intents.is_empty() {
        return Ok(HashMap::new());
    }

    // Acquire row locks in deterministic UUID order to prevent deadlocks under
    // concurrent settlement requests.
    let _locked: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM payments
         WHERE external_source = $1
           AND external_id = ANY($2)
         ORDER BY id ASC
         FOR UPDATE",
    )
    .bind(STRIPE_CONNECT_SOURCE)
    .bind(payment_intents)
    .fetch_all(&mut **tx)
    .await?;

    let rows = sqlx::query(
        "SELECT
             p.id,
             p.contact_id,
             (c.archived_at IS NOT NULL) AS contact_archived,
             p.external_id,
             p.status,
             p.gl_status,
             je.status AS journal_entry_status,
             (COALESCE((
                 SELECT SUM(jl.amount_cents)
                 FROM journal_lines jl
                 WHERE jl.journal_entry_id = je.id
                   AND je.status = 'posted'
                   AND jl.account_id = $3
             ), 0) - COALESCE((
                 SELECT SUM(rl.amount_cents)
                 FROM payment_refunds r
                 JOIN journal_lines rl ON rl.journal_entry_id = r.journal_entry_id AND rl.account_id = $3
                 WHERE r.payment_id = p.id
                   AND r.status = 'posted'
             ), 0))::bigint AS clearing_amount_cents,
             EXISTS (
                 SELECT 1
                 FROM clearing_settlements cs
                 WHERE cs.payment_kind = 'customer'
                   AND cs.payment_id = p.id
             ) AS already_settled
         FROM payments p
         JOIN contacts c ON c.id = p.contact_id
         LEFT JOIN journal_entries je ON je.id = p.journal_entry_id
         WHERE p.external_source = $1
           AND p.external_id = ANY($2)
         ORDER BY p.id ASC",
    )
    .bind(STRIPE_CONNECT_SOURCE)
    .bind(payment_intents)
    .bind(clearing_account_id)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_intent = HashMap::with_capacity(rows.len());
    for r in rows {
        let raw_status: &str = r.get("status");
        let status =
            PaymentStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid payment status: {raw_status}"))?;
        let gl_status = match r.get::<Option<&str>, _>("gl_status") {
            Some(s) => Some(GlStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid gl_status: {s}"))?),
            None => None,
        };
        let journal_entry_status = match r.get::<Option<&str>, _>("journal_entry_status") {
            Some(s) => Some(EntryStatus::parse(s).ok_or_else(|| anyhow::anyhow!("invalid entry status: {s}"))?),
            None => None,
        };
        let clearing_amount_cents = Cents(r.get("clearing_amount_cents"));
        let already_settled: bool = r.get("already_settled");
        let waiting_in_clearing = matches!(status, PaymentStatus::Confirmed | PaymentStatus::PartiallyRefunded)
            && gl_status == Some(GlStatus::Posted)
            && journal_entry_status == Some(EntryStatus::Posted)
            && !already_settled
            && clearing_amount_cents > Cents::ZERO;

        let intent: String = r.get("external_id");
        by_intent.insert(
            intent.clone(),
            StripeAwaitingPayment {
                id: r.get("id"),
                contact_id: r.get("contact_id"),
                contact_archived: r.get("contact_archived"),
                payment_intent_id: intent,
                clearing_amount_cents,
                waiting_in_clearing,
            },
        );
    }

    Ok(by_intent)
}

/// Finds the first active expense account whose name contains
/// `"processing fee"` (case-insensitive), ordered by account number then ID.
/// Never auto-creates an account.
pub async fn find_processing_fee_account(tx: &mut Tx) -> anyhow::Result<Option<Account>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM accounts
         WHERE account_type = 'expense'
           AND active = true
           AND name ILIKE '%processing fee%'
         ORDER BY number ASC, id ASC
         LIMIT 1",
    )
    .fetch_optional(&mut **tx)
    .await?;

    match id {
        Some(acct_id) => accounts::get_by_id(tx, acct_id).await,
        None => Ok(None),
    }
}

/// Returns the subset of `payout_ids` already claimed by an active Stripe payout
/// posting (`transaction_postings.rule_type = 'stripe_payout'`). A payout settles
/// one deposit at most once, so these are not offered to matching again.
pub async fn used_payout_ids(tx: &mut Tx, payout_ids: &[String]) -> anyhow::Result<std::collections::HashSet<String>> {
    if payout_ids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let used: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT evidence->>'payout_id'
         FROM transaction_postings
         WHERE lifecycle_status = 'active'
           AND rule_type = 'stripe_payout'
           AND evidence->>'payout_id' = ANY($1)",
    )
    .bind(payout_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(used.into_iter().collect())
}
