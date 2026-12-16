//! Ledger export snapshot queries, advisory locking, live report loading, and
//! export archive metadata persistence.
//!
//! Snapshot reads and live report verification run inside one company-scoped
//! `REPEATABLE READ, READ ONLY` transaction opened via
//! [`crate::Store::begin_repeatable_read_only`].

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType, NormalBalance};
use visibooks_domain::general_ledger::{self, AccountGeneralLedger, PostedDetailLine};
use visibooks_domain::ledger::{
    self, AccountTotals, EntryKind, EntrySource, EntryStatus, EntryType, Side, TrialBalance, TrialBalanceAccount,
};
use visibooks_domain::ledger_export::{
    ExportAccount, ExportCompany, ExportJournalEntry, ExportJournalLine, ExportLimits, ExportPeriod, ExportRowCounts,
    ExportSnapshot,
};
use visibooks_domain::period::PeriodStatus;

use crate::reports::RangeLineFilter;
use crate::{Tx, access, accounts, reports};

/// Two-key advisory lock namespace constant (matches Rails' ledger export lock
/// class ID so single-bigint advisory locks live in a disjoint namespace).
pub const LEDGER_EXPORT_LOCK_NAMESPACE: i32 = 1_447_646_025;

/// Acquires a nonblocking, per-company, transaction-scoped advisory lock so at
/// most one ledger export runs per company at a time.
pub async fn try_lock_company(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<bool> {
    let acquired: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1, hashtext('ledger_export:' || $2::text))")
            .bind(LEDGER_EXPORT_LOCK_NAMESPACE)
            .bind(company_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(acquired)
}

/// Snapshot loaded from Postgres inside a `REPEATABLE READ, READ ONLY` transaction.
#[derive(Debug, Clone)]
pub struct LoadedSnapshot {
    pub database_snapshot: String,
    pub snapshot: ExportSnapshot,
    pub source_bytes: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotLoadError {
    #[error("{0}")]
    TooLarge(String),
    #[error("company not found")]
    CompanyNotFound,
    #[error(transparent)]
    Db(#[from] anyhow::Error),
}

async fn check_table_bounds(
    tx: &mut Tx,
    table: &'static str,
    select_cols: &'static str,
    from_where: &'static str,
    limits: ExportLimits,
    cumulative_source_bytes: &mut usize,
) -> Result<(), SnapshotLoadError> {
    let limit_plus_one = i64::try_from(limits.max_rows_per_table)
        .unwrap_or(i64::MAX - 1)
        .saturating_add(1);
    let count_sql = format!("SELECT COUNT(*)::bigint FROM (SELECT 1 {from_where} LIMIT $1) ledger_export_count");
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
        .bind(limit_plus_one)
        .fetch_one(&mut **tx)
        .await
        .map_err(anyhow::Error::from)?;
    if count as usize > limits.max_rows_per_table {
        return Err(SnapshotLoadError::TooLarge(format!(
            "table {table} exceeds the limit of {} rows per table",
            limits.max_rows_per_table
        )));
    }

    let bytes_sql = format!(
        "SELECT COALESCE(SUM(octet_length(row_to_json(ledger_rows)::text)), 0)::bigint \
         FROM (SELECT {select_cols} {from_where}) ledger_rows"
    );
    let bytes: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(bytes_sql))
        .fetch_one(&mut **tx)
        .await
        .map_err(anyhow::Error::from)?;
    let bytes_usize = usize::try_from(bytes.max(0)).unwrap_or(usize::MAX);
    *cumulative_source_bytes = cumulative_source_bytes.saturating_add(bytes_usize);
    if *cumulative_source_bytes > limits.max_source_bytes {
        return Err(SnapshotLoadError::TooLarge(format!(
            "ledger source data exceeds the limit of {} bytes",
            limits.max_source_bytes
        )));
    }

    Ok(())
}

/// Loads all allowlisted source tables for `company_id` inside an already-opened
/// `REPEATABLE READ, READ ONLY` transaction scoped to `company_id`.
pub async fn load_snapshot(
    tx: &mut Tx,
    company_id: Uuid,
    limits: ExportLimits,
) -> Result<LoadedSnapshot, SnapshotLoadError> {
    let database_snapshot: String = sqlx::query_scalar("SELECT pg_current_snapshot()::text")
        .fetch_one(&mut **tx)
        .await
        .map_err(anyhow::Error::from)?;

    let company = access::get_company(tx, company_id)
        .await?
        .ok_or(SnapshotLoadError::CompanyNotFound)?;

    let mut source_bytes = 0usize;

    // 1. Accounts (including inactive)
    const ACCOUNT_SELECT: &str = "id, number, name, account_type, normal_balance, active, parent_id, sub_type";
    const ACCOUNT_FROM: &str = "FROM accounts";
    check_table_bounds(tx, "accounts", ACCOUNT_SELECT, ACCOUNT_FROM, limits, &mut source_bytes).await?;

    // 2. Periods
    const PERIOD_SELECT: &str = "id, name, start_date, end_date, status";
    const PERIOD_FROM: &str = "FROM periods";
    check_table_bounds(tx, "periods", PERIOD_SELECT, PERIOD_FROM, limits, &mut source_bytes).await?;

    // 3. Posted and reversed journal entries (all entry types, no drafts)
    const ENTRY_SELECT: &str = "id, period_id, entry_date, memo, status, entry_type, kind, source, \
                                posted_at, reversal_of_id, reversed_by_id, adjusts_entry_id, adjustment_reason";
    const ENTRY_FROM: &str = "FROM journal_entries WHERE status IN ('posted', 'reversed')";
    check_table_bounds(
        tx,
        "journal_entries",
        ENTRY_SELECT,
        ENTRY_FROM,
        limits,
        &mut source_bytes,
    )
    .await?;

    // 4. Lines belonging to exported entries
    const LINE_SELECT: &str =
        "jl.id, jl.journal_entry_id, jl.account_id, jl.position, jl.memo, jl.side, jl.amount_cents";
    const LINE_FROM: &str = "FROM journal_lines jl \
                             JOIN journal_entries je ON je.id = jl.journal_entry_id \
                             WHERE je.status IN ('posted', 'reversed')";
    check_table_bounds(tx, "journal_lines", LINE_SELECT, LINE_FROM, limits, &mut source_bytes).await?;

    let account_rows = sqlx::query(
        "SELECT id, number, name, account_type, normal_balance, active, parent_id, sub_type
         FROM accounts
         ORDER BY id ASC",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(anyhow::Error::from)?;

    let mut export_accounts = Vec::with_capacity(account_rows.len());
    for r in &account_rows {
        let raw_type: &str = r.get("account_type");
        let account_type =
            AccountType::parse(raw_type).ok_or_else(|| anyhow::anyhow!("invalid account_type in db: {raw_type}"))?;
        let raw_nb: &str = r.get("normal_balance");
        let normal_balance =
            NormalBalance::parse(raw_nb).ok_or_else(|| anyhow::anyhow!("invalid normal_balance in db: {raw_nb}"))?;
        let sub_type = match r.get::<Option<&str>, _>("sub_type") {
            Some(s) => Some(AccountSubType::parse(s).ok_or_else(|| anyhow::anyhow!("invalid sub_type in db: {s}"))?),
            None => None,
        };
        export_accounts.push(ExportAccount {
            id: r.get("id"),
            number: r.get("number"),
            name: r.get("name"),
            account_type,
            normal_balance,
            active: r.get("active"),
            parent_id: r.get("parent_id"),
            sub_type,
        });
    }

    let period_rows = sqlx::query(
        "SELECT id, name, start_date, end_date, status
         FROM periods
         ORDER BY id ASC",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(anyhow::Error::from)?;

    let mut export_periods = Vec::with_capacity(period_rows.len());
    for r in &period_rows {
        let raw_status: &str = r.get("status");
        let status = PeriodStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid period status in db: {raw_status}"))?;
        export_periods.push(ExportPeriod {
            id: r.get("id"),
            name: r.get("name"),
            start_date: r.get("start_date"),
            end_date: r.get("end_date"),
            status,
        });
    }

    let entry_rows = sqlx::query(
        "SELECT id, period_id, entry_date, memo, status, entry_type, kind, source,
                posted_at, reversal_of_id, reversed_by_id, adjusts_entry_id, adjustment_reason
         FROM journal_entries
         WHERE status IN ('posted', 'reversed')
         ORDER BY id ASC",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(anyhow::Error::from)?;

    let mut export_entries = Vec::with_capacity(entry_rows.len());
    for r in &entry_rows {
        let raw_status: &str = r.get("status");
        let status = EntryStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid journal entry status in db: {raw_status}"))?;
        let raw_type: &str = r.get("entry_type");
        let entry_type = EntryType::parse(raw_type)
            .ok_or_else(|| anyhow::anyhow!("invalid journal entry_type in db: {raw_type}"))?;
        let raw_kind: &str = r.get("kind");
        let kind = EntryKind::parse(raw_kind)
            .ok_or_else(|| anyhow::anyhow!("invalid journal entry kind in db: {raw_kind}"))?;
        let raw_source: &str = r.get("source");
        let source = EntrySource::parse(raw_source)
            .ok_or_else(|| anyhow::anyhow!("invalid journal entry source in db: {raw_source}"))?;
        export_entries.push(ExportJournalEntry {
            id: r.get("id"),
            period_id: r.get("period_id"),
            entry_date: r.get("entry_date"),
            memo: r.get("memo"),
            status,
            entry_type,
            kind,
            source,
            posted_at: r.get("posted_at"),
            reversal_of_id: r.get("reversal_of_id"),
            reversed_by_id: r.get("reversed_by_id"),
            adjusts_entry_id: r.get("adjusts_entry_id"),
            adjustment_reason: r.get("adjustment_reason"),
        });
    }

    let line_rows = sqlx::query(
        "SELECT jl.id, jl.journal_entry_id, jl.account_id, jl.position, jl.memo, jl.side, jl.amount_cents
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE je.status IN ('posted', 'reversed')
         ORDER BY jl.id ASC",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(anyhow::Error::from)?;

    let mut export_lines = Vec::with_capacity(line_rows.len());
    for r in &line_rows {
        let raw_side: &str = r.get("side");
        let side =
            Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid journal line side in db: {raw_side}"))?;
        export_lines.push(ExportJournalLine::from_side_amount(
            r.get("id"),
            r.get("journal_entry_id"),
            r.get("account_id"),
            r.get("position"),
            r.get("memo"),
            side,
            Cents(r.get("amount_cents")),
        ));
    }

    Ok(LoadedSnapshot {
        database_snapshot,
        snapshot: ExportSnapshot {
            company: ExportCompany {
                id: company.id,
                name: company.name,
                base_currency: company.base_currency,
                fiscal_year_start_month: company.fiscal_year_start_month,
            },
            accounts: export_accounts,
            periods: export_periods,
            journal_entries: export_entries,
            journal_lines: export_lines,
        },
        source_bytes,
    })
}

/// Computes the live Trial Balance and per-account General Ledgers inside the
/// same `REPEATABLE READ, READ ONLY` transaction using the standard report
/// store queries (`reports::posted_lines_as_of` and
/// `reports::posted_detail_lines_in_range`).
pub async fn load_live_reports(
    tx: &mut Tx,
    from: NaiveDate,
    as_of: NaiveDate,
    account_order: &[Uuid],
) -> anyhow::Result<(TrialBalance, Vec<AccountGeneralLedger>)> {
    let live_accounts: Vec<TrialBalanceAccount> = accounts::list(tx, None, None)
        .await?
        .into_iter()
        .map(|a| TrialBalanceAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            account_type: a.account_type,
            normal_balance: a.normal_balance,
            active: a.active,
        })
        .collect();

    let live_tb_lines = reports::posted_lines_as_of(tx, as_of, None).await?;
    let live_tb = ledger::trial_balance(&live_tb_lines, &live_accounts, as_of)?;

    let filter = RangeLineFilter {
        from,
        to: as_of,
        account_id: None,
        exclude_closing: false,
        segment: None,
    };
    let live_detail_lines = reports::posted_detail_lines_in_range(tx, &filter, None, None).await?;

    let mut lines_by_account: HashMap<Uuid, Vec<PostedDetailLine>> = HashMap::new();
    for line in live_detail_lines {
        lines_by_account.entry(line.account_id).or_default().push(line);
    }

    let mut accounts_by_id: HashMap<Uuid, TrialBalanceAccount> = live_accounts.into_iter().map(|a| (a.id, a)).collect();

    let mut ordered_accounts: Vec<TrialBalanceAccount> = Vec::with_capacity(accounts_by_id.len());
    for id in account_order {
        if let Some(acct) = accounts_by_id.remove(id) {
            ordered_accounts.push(acct);
        }
    }
    // Append any extra accounts found in the live query (will trigger mismatch in verification).
    let mut remaining: Vec<TrialBalanceAccount> = accounts_by_id.into_values().collect();
    remaining.sort_by_key(|a| a.id);
    ordered_accounts.extend(remaining);

    // Compute opening totals strictly before `from` from `live_tb_lines` (which
    // already loaded every posted/reversed line on or before `as_of` under the
    // single inclusion rule), avoiding N+1 queries for large charts of accounts.
    let mut opening_by_account: HashMap<Uuid, (Cents, Cents)> = HashMap::new();
    for line in &live_tb_lines {
        if line.date < from {
            let totals = opening_by_account
                .entry(line.account_id)
                .or_insert((Cents::ZERO, Cents::ZERO));
            match line.side {
                Side::Debit => totals.0 += line.amount,
                Side::Credit => totals.1 += line.amount,
            }
        }
    }

    let mut live_gl = Vec::with_capacity(ordered_accounts.len());
    for acct in &ordered_accounts {
        let (debit, credit) = opening_by_account
            .get(&acct.id)
            .copied()
            .unwrap_or((Cents::ZERO, Cents::ZERO));
        let opening_totals = AccountTotals {
            account_id: acct.id,
            debit,
            credit,
        };
        let acct_lines = lines_by_account.get(&acct.id).map(Vec::as_slice).unwrap_or(&[]);
        let gl = general_ledger::account_general_ledger(acct, opening_totals, acct_lines, from, as_of, false)?;
        live_gl.push(gl);
    }

    Ok((live_tb, live_gl))
}

// ── Persisted Export Metadata ─────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerExportRow {
    pub id: Uuid,
    pub format_version: i32,
    pub snapshot_at: DateTime<Utc>,
    pub as_of: NaiveDate,
    pub database_snapshot: String,
    pub filename: String,
    pub blob_key: String,
    pub sha256: String,
    pub byte_size: i64,
    pub uncompressed_bytes: i64,
    pub row_counts: ExportRowCounts,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

pub struct NewLedgerExport<'a> {
    pub id: Uuid,
    pub format_version: i32,
    pub snapshot_at: DateTime<Utc>,
    pub as_of: NaiveDate,
    pub database_snapshot: &'a str,
    pub filename: &'a str,
    pub blob_key: &'a str,
    pub sha256: &'a str,
    pub byte_size: i64,
    pub uncompressed_bytes: i64,
    pub row_counts: &'a ExportRowCounts,
    pub created_by: Option<Uuid>,
}

fn row_from_pg(r: &sqlx::postgres::PgRow) -> anyhow::Result<LedgerExportRow> {
    let raw_counts: serde_json::Value = r.get("row_counts");
    let row_counts: ExportRowCounts = serde_json::from_value(raw_counts)?;
    Ok(LedgerExportRow {
        id: r.get("id"),
        format_version: r.get("format_version"),
        snapshot_at: r.get("snapshot_at"),
        as_of: r.get("as_of"),
        database_snapshot: r.get("database_snapshot"),
        filename: r.get("filename"),
        blob_key: r.get("blob_key"),
        sha256: r.get("sha256"),
        byte_size: r.get("byte_size"),
        uncompressed_bytes: r.get("uncompressed_bytes"),
        row_counts,
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    })
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewLedgerExport<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<LedgerExportRow> {
    let row_counts_json = serde_json::to_value(new.row_counts)?;
    let r = sqlx::query(
        "INSERT INTO ledger_exports (
             id, company_id, format_version, snapshot_at, as_of, database_snapshot,
             filename, blob_key, sha256, byte_size, uncompressed_bytes, row_counts,
             created_by, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         RETURNING id, format_version, snapshot_at, as_of, database_snapshot,
                   filename, blob_key, sha256, byte_size, uncompressed_bytes, row_counts,
                   created_by, created_at",
    )
    .bind(new.id)
    .bind(company_id)
    .bind(new.format_version)
    .bind(new.snapshot_at)
    .bind(new.as_of)
    .bind(new.database_snapshot)
    .bind(new.filename)
    .bind(new.blob_key)
    .bind(new.sha256)
    .bind(new.byte_size)
    .bind(new.uncompressed_bytes)
    .bind(row_counts_json)
    .bind(new.created_by)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    row_from_pg(&r)
}

pub async fn list(tx: &mut Tx, limit: i64) -> anyhow::Result<Vec<LedgerExportRow>> {
    let rows = sqlx::query(
        "SELECT id, format_version, snapshot_at, as_of, database_snapshot,
                filename, blob_key, sha256, byte_size, uncompressed_bytes, row_counts,
                created_by, created_at
         FROM ledger_exports
         ORDER BY created_at DESC, id DESC
         LIMIT $1",
    )
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(row_from_pg).collect()
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<LedgerExportRow>> {
    let row = sqlx::query(
        "SELECT id, format_version, snapshot_at, as_of, database_snapshot,
                filename, blob_key, sha256, byte_size, uncompressed_bytes, row_counts,
                created_by, created_at
         FROM ledger_exports
         WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(row_from_pg).transpose()
}
