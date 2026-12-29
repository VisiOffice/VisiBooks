//! Read-only Postgres loaders for the Beancount-inspired ledger validation
//! checks (issue #287, Part 3).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use std::collections::{BTreeSet, HashMap};

use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ledger::{EntryKind, EntryStatus, EntryType, Side};
use visibooks_domain::ledger_checks::{
    AccountCurrenciesInput, CloseCheckAccount, CloseCheckLine, DuplicateCandidateEntry, ParentAccountPostingInput,
    PostedClosingEntry, UnusedAccountInput,
};

use crate::{Tx, access, accounts, reports};

/// Loads every parent account (referenced as `parent_id` by at least one child)
/// along with its direct posted/reversed journal line count.
pub async fn load_parent_account_postings(tx: &mut Tx) -> anyhow::Result<Vec<ParentAccountPostingInput>> {
    let rows = sqlx::query(
        "SELECT a.id AS account_id,
                a.number,
                a.name,
                COUNT(DISTINCT c.id)::bigint AS child_count,
                COUNT(DISTINCT jl.id)::bigint AS posted_line_count
         FROM accounts a
         JOIN accounts c ON c.parent_id = a.id
         JOIN journal_lines jl ON jl.account_id = a.id
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE je.status IN ('posted', 'reversed')
         GROUP BY a.id, a.number, a.name
         ORDER BY a.number ASC, a.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| ParentAccountPostingInput {
            account_id: r.get("account_id"),
            number: r.get("number"),
            name: r.get("name"),
            child_count: r.get("child_count"),
            posted_line_count: r.get("posted_line_count"),
        })
        .collect())
}

/// Loads all accounts with child-existence and posted/reversed line counts for
/// `unused_accounts`.
pub async fn load_unused_account_candidates(tx: &mut Tx) -> anyhow::Result<Vec<UnusedAccountInput>> {
    let rows = sqlx::query(
        "SELECT a.id AS account_id,
                a.number,
                a.name,
                a.active,
                EXISTS (SELECT 1 FROM accounts c WHERE c.parent_id = a.id) AS has_children,
                (
                    SELECT COUNT(*)::bigint
                    FROM journal_lines jl
                    JOIN journal_entries je ON je.id = jl.journal_entry_id
                    WHERE jl.account_id = a.id
                      AND je.status IN ('posted', 'reversed')
                ) AS posted_line_count,
                a.created_at
         FROM accounts a
         WHERE a.active = true
         ORDER BY a.number ASC, a.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| UnusedAccountInput {
            account_id: r.get("account_id"),
            number: r.get("number"),
            name: r.get("name"),
            active: r.get("active"),
            has_children: r.get("has_children"),
            posted_line_count: r.get("posted_line_count"),
            created_at: r.get("created_at"),
        })
        .collect())
}

/// Loads active `posted` normal standard/adjusting entries and their lines for
/// `duplicate_transactions`.
pub async fn load_duplicate_candidate_entries(tx: &mut Tx) -> anyhow::Result<Vec<DuplicateCandidateEntry>> {
    let entry_rows = sqlx::query(
        "SELECT id, entry_date, memo, status, entry_type, kind
         FROM journal_entries
         WHERE status = 'posted'
           AND kind = 'normal'
           AND entry_type IN ('standard', 'adjusting')
         ORDER BY entry_date ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    if entry_rows.is_empty() {
        return Ok(Vec::new());
    }

    let line_rows = sqlx::query(
        "SELECT jl.journal_entry_id, jl.account_id, jl.side, jl.amount_cents
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE je.status = 'posted'
           AND je.kind = 'normal'
           AND je.entry_type IN ('standard', 'adjusting')",
    )
    .fetch_all(&mut **tx)
    .await?;

    let mut lines_by_entry: HashMap<Uuid, Vec<(Uuid, Side, Cents)>> = HashMap::new();
    for r in line_rows {
        let raw_side: &str = r.get("side");
        let side = Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid journal_lines.side: {raw_side}"))?;
        lines_by_entry.entry(r.get("journal_entry_id")).or_default().push((
            r.get("account_id"),
            side,
            Cents(r.get("amount_cents")),
        ));
    }

    let mut out = Vec::with_capacity(entry_rows.len());
    for r in entry_rows {
        let id: Uuid = r.get("id");
        let raw_status: &str = r.get("status");
        let status =
            EntryStatus::parse(raw_status).ok_or_else(|| anyhow::anyhow!("invalid entry status: {raw_status}"))?;
        let raw_type: &str = r.get("entry_type");
        let entry_type = EntryType::parse(raw_type).ok_or_else(|| anyhow::anyhow!("invalid entry_type: {raw_type}"))?;
        let raw_kind: &str = r.get("kind");
        let kind = EntryKind::parse(raw_kind).ok_or_else(|| anyhow::anyhow!("invalid entry kind: {raw_kind}"))?;
        out.push(DuplicateCandidateEntry {
            entry_id: id,
            entry_date: r.get("entry_date"),
            memo: r.get("memo"),
            status,
            entry_type,
            kind,
            lines: lines_by_entry.remove(&id).unwrap_or_default(),
        });
    }
    Ok(out)
}

/// Resolves the distinct originating document/ledger currencies observed on
/// posted/reversed journal lines per GL account.
///
/// Any journal entry linked to an invoice, bill, credit note, debit note,
/// customer payment, vendor payment, or imported bank transaction inherits that
/// document's `currency`; all other journal entries use `companies.base_currency`.
pub async fn load_account_currencies(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Vec<AccountCurrenciesInput>> {
    let base_currency = access::get_company(tx, company_id)
        .await?
        .map(|c| c.base_currency)
        .unwrap_or_else(|| "USD".to_owned());

    let rows = sqlx::query(
        "WITH entry_currencies AS (
             SELECT je.id AS entry_id,
                    COALESCE(
                        (SELECT i.currency FROM invoices i WHERE i.journal_entry_id = je.id LIMIT 1),
                        (SELECT b.currency FROM bills b WHERE b.journal_entry_id = je.id LIMIT 1),
                        (SELECT cn.currency FROM credit_notes cn WHERE cn.journal_entry_id = je.id LIMIT 1),
                        (SELECT dn.currency FROM debit_notes dn WHERE dn.journal_entry_id = je.id LIMIT 1),
                        (SELECT p.currency FROM payments p WHERE p.journal_entry_id = je.id LIMIT 1),
                        (SELECT vp.currency FROM vendor_payments vp WHERE vp.journal_entry_id = je.id LIMIT 1),
                        (SELECT it.currency FROM imported_transactions it WHERE it.journal_entry_id = je.id LIMIT 1),
                        $1::text
                    ) AS currency
             FROM journal_entries je
             WHERE je.status IN ('posted', 'reversed')
         )
         SELECT DISTINCT a.id AS account_id,
                a.number,
                a.name,
                UPPER(ec.currency) AS currency
         FROM journal_lines jl
         JOIN entry_currencies ec ON ec.entry_id = jl.journal_entry_id
         JOIN accounts a ON a.id = jl.account_id
         ORDER BY a.number ASC, a.id ASC",
    )
    .bind(&base_currency)
    .fetch_all(&mut **tx)
    .await?;

    let mut by_account: HashMap<Uuid, AccountCurrenciesInput> = HashMap::new();
    for r in rows {
        let account_id: Uuid = r.get("account_id");
        let currency: String = r.get("currency");
        by_account
            .entry(account_id)
            .or_insert_with(|| AccountCurrenciesInput {
                account_id,
                number: r.get("number"),
                name: r.get("name"),
                currencies: BTreeSet::new(),
            })
            .currencies
            .insert(currency);
    }

    Ok(by_account.into_values().collect())
}

/// Loads fiscal year start month, posted (non-reversed) closing entries,
/// accounts, and all posted/reversed lines via [`reports::posted_lines_as_of`]
/// for `year_end_close_zeroes_pl`.
pub async fn load_year_end_close_inputs(
    tx: &mut Tx,
    company_id: Uuid,
) -> anyhow::Result<(
    u32,
    Vec<PostedClosingEntry>,
    Vec<CloseCheckAccount>,
    Vec<CloseCheckLine>,
)> {
    let closing_rows = sqlx::query(
        "SELECT id, entry_date
         FROM journal_entries
         WHERE status = 'posted'
           AND entry_type = 'closing'
         ORDER BY entry_date ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    if closing_rows.is_empty() {
        return Ok((1, Vec::new(), Vec::new(), Vec::new()));
    }

    let closings: Vec<PostedClosingEntry> = closing_rows
        .into_iter()
        .map(|r| PostedClosingEntry {
            entry_id: r.get("id"),
            entry_date: r.get("entry_date"),
        })
        .collect();

    let fiscal_year_start_month = access::get_company(tx, company_id)
        .await?
        .map(|c| u32::try_from(c.fiscal_year_start_month).unwrap_or(1))
        .unwrap_or(1);

    let max_close_date = closings.iter().map(|c| c.entry_date).max().expect("non-empty closings");

    let all_accounts: Vec<CloseCheckAccount> = accounts::list(tx, None, None)
        .await?
        .into_iter()
        .map(|a| CloseCheckAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            account_type: a.account_type,
        })
        .collect();

    let posted_lines: Vec<CloseCheckLine> = reports::posted_lines_as_of(tx, max_close_date, None)
        .await?
        .into_iter()
        .map(|l| CloseCheckLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            date: l.date,
            entry_type: l.entry_type,
        })
        .collect();

    Ok((fiscal_year_start_month, closings, all_accounts, posted_lines))
}
