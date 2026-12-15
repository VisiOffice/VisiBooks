//! Financial report queries. Every query runs inside a company-scoped [`Tx`]
//! protected by forced row-level security.
//!
//! These queries load raw ledger inputs; all report arithmetic, normal-balance
//! signing, sorting, and balance checking live in `visibooks-domain`.

use chrono::NaiveDate;
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryStatus, EntryType, PostedLine, Side};

use crate::Tx;

/// Loads all posted and reversed journal lines dated on or before `as_of`
/// (inclusive) for the current company.
///
/// Follows VisiBooks' single inclusion rule: `status IN ('posted', 'reversed')`
/// across all entry types (`standard`, `adjusting`, `closing`, `reversing`),
/// excluding drafts. Returns rows ready for [`visibooks_domain::ledger::trial_balance`].
pub async fn posted_lines_as_of(tx: &mut Tx, as_of: NaiveDate) -> anyhow::Result<Vec<PostedLine>> {
    let rows = sqlx::query(
        "SELECT
             jl.account_id,
             jl.side,
             jl.amount_cents,
             je.entry_date,
             je.status,
             je.entry_type
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE je.status IN ('posted', 'reversed')
           AND je.entry_date <= $1
         ORDER BY je.entry_date ASC, je.id ASC, jl.position ASC, jl.id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    rows.iter()
        .map(|r| {
            let raw_side: &str = r.get("side");
            let side =
                Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid journal line side in db: {raw_side}"))?;
            let raw_status: &str = r.get("status");
            let status = EntryStatus::parse(raw_status)
                .ok_or_else(|| anyhow::anyhow!("invalid journal entry status in db: {raw_status}"))?;
            let raw_type: &str = r.get("entry_type");
            let entry_type = EntryType::parse(raw_type)
                .ok_or_else(|| anyhow::anyhow!("invalid journal entry_type in db: {raw_type}"))?;
            Ok(PostedLine {
                account_id: r.get("account_id"),
                side,
                amount: Cents(r.get("amount_cents")),
                date: r.get("entry_date"),
                status,
                entry_type,
            })
        })
        .collect()
}
