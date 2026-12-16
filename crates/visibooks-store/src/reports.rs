//! Financial report queries. Every query runs inside a company-scoped [`Tx`]
//! protected by forced row-level security.
//!
//! These queries load raw ledger inputs; all report arithmetic, normal-balance
//! signing, sorting, and balance checking live in `visibooks-domain`.

use chrono::NaiveDate;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::cash_flow::CashFlowEntryLine;
use visibooks_domain::general_ledger::{ActivityCursor, PostedDetailLine};
use visibooks_domain::ledger::{AccountTotals, EntryStatus, EntryType, PostedLine, Side};

use crate::Tx;

const POSTED_LINES_FROM: &str = "FROM journal_lines jl \
     JOIN journal_entries je ON je.id = jl.journal_entry_id";

/// VisiBooks' single ledger-wide report inclusion rule: posted and reversed
/// entries of every entry type (`standard`, `adjusting`, `closing`, `reversing`),
/// each on its own `entry_date` (drafts excluded).
const POSTED_LINES_INCLUSION_WHERE: &str = "je.status IN ('posted', 'reversed')";

/// Shared optional segment filter predicate (`EXISTS` avoids row duplication
/// when a line carries multiple segment assignments). `line_alias`,
/// `type_param`, and `seg_param` are static SQL identifiers/placeholders, never
/// user input.
fn segment_filter_sql_for(line_alias: &str, type_param: u32, seg_param: u32) -> String {
    format!(
        "( \
            (${type_param}::uuid IS NULL AND ${seg_param}::uuid IS NULL) \
            OR EXISTS ( \
                SELECT 1 FROM line_segments ls \
                WHERE ls.journal_line_id = {line_alias}.id \
                  AND (${type_param}::uuid IS NULL OR ls.segment_type_id = ${type_param}) \
                  AND (${seg_param}::uuid IS NULL OR ls.segment_id = ${seg_param}) \
            ) \
        )"
    )
}

fn segment_filter_sql(type_param: u32, seg_param: u32) -> String {
    segment_filter_sql_for("jl", type_param, seg_param)
}

/// Optional segment filter for report line queries.
///
/// Matches journal lines that have a `line_segments` assignment satisfying every
/// non-`None` criterion.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SegmentFilter {
    pub segment_type_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
}

impl SegmentFilter {
    pub fn is_empty(&self) -> bool {
        self.segment_type_id.is_none() && self.segment_id.is_none()
    }
}

/// Optional segment and contact filters for report line queries.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReportLineFilter {
    pub segment_type_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub contact_id: Option<Uuid>,
}

/// A [`PostedLine`] paired with its entry-level `contact_id` and (when
/// requested) the `segment_id` attached to the line for a specific grouping
/// segment type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostedLineWithDimensions {
    pub line: PostedLine,
    pub contact_id: Option<Uuid>,
    pub group_segment_id: Option<Uuid>,
}

/// Loads all posted and reversed journal lines dated on or before `as_of`
/// (inclusive) for the current company, optionally restricted to lines matching
/// `segment`.
///
/// Follows VisiBooks' single inclusion rule: `status IN ('posted', 'reversed')`
/// across all entry types (`standard`, `adjusting`, `closing`, `reversing`),
/// excluding drafts. Returns rows ready for [`visibooks_domain::ledger::trial_balance`],
/// [`visibooks_domain::ledger::balance_sheet`], and
/// [`visibooks_domain::ledger::profit_loss_totals`].
pub async fn posted_lines_as_of(
    tx: &mut Tx,
    as_of: NaiveDate,
    segment: Option<SegmentFilter>,
) -> anyhow::Result<Vec<PostedLine>> {
    let seg = segment.unwrap_or_default();
    let rows = posted_lines_with_dimensions(
        tx,
        None,
        as_of,
        ReportLineFilter {
            segment_type_id: seg.segment_type_id,
            segment_id: seg.segment_id,
            contact_id: None,
        },
        None,
    )
    .await?;
    Ok(rows.into_iter().map(|r| r.line).collect())
}

/// Loads posted and reversed journal lines dated in `[from, to]` (inclusive;
/// unbounded below when `from` is `None`), optionally filtered by segment and
/// entry `contact_id`, and optionally projecting each line's assignment for
/// `group_by_segment_type_id`.
///
/// Single ledger-wide inclusion rule (`status IN ('posted', 'reversed')` across
/// all entry types, excluding drafts). Because `line_segments` enforces
/// `UNIQUE (company_id, journal_line_id, segment_type_id)`, the `LEFT JOIN` on
/// `group_by_segment_type_id` yields at most one row per journal line and never
/// duplicates line amounts.
pub async fn posted_lines_with_dimensions(
    tx: &mut Tx,
    from: Option<NaiveDate>,
    to: NaiveDate,
    filter: ReportLineFilter,
    group_by_segment_type_id: Option<Uuid>,
) -> anyhow::Result<Vec<PostedLineWithDimensions>> {
    let seg_sql = segment_filter_sql(2, 3);
    let sql = format!(
        "SELECT
             jl.account_id,
             jl.side,
             jl.amount_cents,
             je.entry_date,
             je.status,
             je.entry_type,
             je.contact_id,
             gls.segment_id AS group_segment_id
         {POSTED_LINES_FROM}
         LEFT JOIN line_segments gls
             ON gls.journal_line_id = jl.id
            AND gls.segment_type_id = $5
         WHERE {POSTED_LINES_INCLUSION_WHERE}
           AND je.entry_date <= $1
           AND ($6::date IS NULL OR je.entry_date >= $6)
           AND {seg_sql}
           AND ($4::uuid IS NULL OR je.contact_id = $4)
         ORDER BY je.entry_date ASC, je.id ASC, jl.position ASC, jl.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(to)
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
        .bind(filter.contact_id)
        .bind(group_by_segment_type_id)
        .bind(from)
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
            Ok(PostedLineWithDimensions {
                line: PostedLine {
                    account_id: r.get("account_id"),
                    side,
                    amount: Cents(r.get("amount_cents")),
                    date: r.get("entry_date"),
                    status,
                    entry_type,
                },
                contact_id: r.get("contact_id"),
                group_segment_id: r.get("group_segment_id"),
            })
        })
        .collect()
}

/// Filter parameters for range-bounded general ledger and account activity
/// queries (`from <= entry_date <= to`), sharing [`posted_lines_as_of`]'s
/// inclusion rule and segment filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeLineFilter {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub account_id: Option<Uuid>,
    pub exclude_closing: bool,
    pub segment: Option<SegmentFilter>,
}

/// Sums posted and reversed debit/credit totals for `account_id` strictly
/// before `before_date` (`entry_date < before_date`), using the exact same
/// inclusion rule and optional segment filter as [`posted_lines_as_of`].
pub async fn posted_account_totals_before(
    tx: &mut Tx,
    account_id: Uuid,
    before_date: NaiveDate,
    segment: Option<SegmentFilter>,
) -> anyhow::Result<AccountTotals> {
    let filter = segment.unwrap_or_default();
    let seg_sql = segment_filter_sql(3, 4);
    let sql = format!(
        "SELECT
             COALESCE(SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS debit_cents,
             COALESCE(SUM(CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS credit_cents
         {POSTED_LINES_FROM}
         WHERE {POSTED_LINES_INCLUSION_WHERE}
           AND jl.account_id = $1
           AND je.entry_date < $2
           AND {seg_sql}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(before_date)
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
        .fetch_one(&mut **tx)
        .await?;

    Ok(AccountTotals {
        account_id,
        debit: Cents(row.get("debit_cents")),
        credit: Cents(row.get("credit_cents")),
    })
}

/// Sums posted and reversed debit/credit totals for `account_id` in
/// `filter.from..=filter.to` (inclusive), sharing [`posted_lines_as_of`]'s
/// inclusion rule, `exclude_closing` flag, and optional segment filter.
pub async fn posted_account_totals_in_range(
    tx: &mut Tx,
    account_id: Uuid,
    filter: &RangeLineFilter,
) -> anyhow::Result<AccountTotals> {
    if let Some(filter_account_id) = filter.account_id
        && filter_account_id != account_id
    {
        anyhow::bail!(
            "posted_account_totals_in_range account_id ({account_id}) does not match RangeLineFilter.account_id ({filter_account_id})"
        );
    }
    let seg = filter.segment.unwrap_or_default();
    let seg_sql = segment_filter_sql(5, 6);
    let sql = format!(
        "SELECT
             COALESCE(SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS debit_cents,
             COALESCE(SUM(CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS credit_cents
         {POSTED_LINES_FROM}
         WHERE {POSTED_LINES_INCLUSION_WHERE}
           AND je.entry_date >= $1
           AND je.entry_date <= $2
           AND jl.account_id = $3
           AND (NOT $4::boolean OR je.entry_type <> 'closing')
           AND {seg_sql}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.from)
        .bind(filter.to)
        .bind(account_id)
        .bind(filter.exclude_closing)
        .bind(seg.segment_type_id)
        .bind(seg.segment_id)
        .fetch_one(&mut **tx)
        .await?;

    Ok(AccountTotals {
        account_id,
        debit: Cents(row.get("debit_cents")),
        credit: Cents(row.get("credit_cents")),
    })
}

/// Counts posted and reversed lines matching `filter` in `from..=to`, sharing
/// [`posted_lines_as_of`]'s inclusion rule and segment filter.
pub async fn count_posted_lines_in_range(tx: &mut Tx, filter: &RangeLineFilter) -> anyhow::Result<i64> {
    let seg = filter.segment.unwrap_or_default();
    let seg_sql = segment_filter_sql(5, 6);
    let sql = format!(
        "SELECT COUNT(*)::bigint
         {POSTED_LINES_FROM}
         WHERE {POSTED_LINES_INCLUSION_WHERE}
           AND je.entry_date >= $1
           AND je.entry_date <= $2
           AND ($3::uuid IS NULL OR jl.account_id = $3)
           AND (NOT $4::boolean OR je.entry_type <> 'closing')
           AND {seg_sql}"
    );
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.account_id)
        .bind(filter.exclude_closing)
        .bind(seg.segment_type_id)
        .bind(seg.segment_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(count)
}

/// Loads posted and reversed detail lines matching `filter` in `from..=to`
/// (inclusive), with optional keyset `cursor` and `limit`, sharing
/// [`posted_lines_as_of`]'s inclusion rule and segment filter.
///
/// Single-account queries (`filter.account_id.is_some()`) order by
/// `(entry_date ASC, line_id ASC)` to match general ledger running balances and
/// keyset pagination. All-accounts queries order by
/// `(entry_date ASC, journal_entry_id ASC, position ASC, line_id ASC)` so each
/// entry's lines stay grouped together.
pub async fn posted_detail_lines_in_range(
    tx: &mut Tx,
    filter: &RangeLineFilter,
    cursor: Option<ActivityCursor>,
    limit: Option<i64>,
) -> anyhow::Result<Vec<PostedDetailLine>> {
    let seg = filter.segment.unwrap_or_default();
    let seg_sql = segment_filter_sql(5, 6);
    let order_by = if filter.account_id.is_some() {
        "je.entry_date ASC, jl.id ASC"
    } else {
        "je.entry_date ASC, je.id ASC, jl.position ASC, jl.id ASC"
    };
    let sql = format!(
        "SELECT
             jl.id,
             jl.journal_entry_id,
             jl.account_id,
             je.entry_date,
             jl.side,
             jl.amount_cents,
             je.status,
             je.entry_type,
             jl.memo AS line_memo,
             je.memo AS entry_memo,
             je.contact_id AS entry_contact_id,
             jl.position
         {POSTED_LINES_FROM}
         WHERE {POSTED_LINES_INCLUSION_WHERE}
           AND je.entry_date >= $1
           AND je.entry_date <= $2
           AND ($3::uuid IS NULL OR jl.account_id = $3)
           AND (NOT $4::boolean OR je.entry_type <> 'closing')
           AND {seg_sql}
           AND (
               $7::date IS NULL
               OR je.entry_date > $7
               OR (je.entry_date = $7 AND jl.id > $8)
           )
         ORDER BY {order_by}
         LIMIT $9"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.from)
        .bind(filter.to)
        .bind(filter.account_id)
        .bind(filter.exclude_closing)
        .bind(seg.segment_type_id)
        .bind(seg.segment_id)
        .bind(cursor.map(|c| c.entry_date))
        .bind(cursor.map(|c| c.line_id))
        .bind(limit)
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
            Ok(PostedDetailLine {
                id: r.get("id"),
                journal_entry_id: r.get("journal_entry_id"),
                account_id: r.get("account_id"),
                entry_date: r.get("entry_date"),
                side,
                amount: Cents(r.get("amount_cents")),
                status,
                entry_type,
                line_memo: r.get("line_memo"),
                entry_memo: r.get("entry_memo"),
                entry_contact_id: r.get("entry_contact_id"),
                position: r.get("position"),
            })
        })
        .collect()
}

/// Starting (through `from - 1`, i.e. `entry_date < from`) and ending (through
/// `to`, i.e. `entry_date <= to`) combined debit-minus-credit balances for
/// `cash_account_ids`, sharing [`posted_lines_as_of`]'s inclusion rule and
/// optional segment filter.
pub async fn posted_cash_balance_range(
    tx: &mut Tx,
    cash_account_ids: &[Uuid],
    from: NaiveDate,
    to: NaiveDate,
    segment: Option<SegmentFilter>,
) -> anyhow::Result<(Cents, Cents)> {
    if cash_account_ids.is_empty() {
        return Ok((Cents::ZERO, Cents::ZERO));
    }
    let filter = segment.unwrap_or_default();
    let seg_sql = segment_filter_sql(4, 5);
    let sql = format!(
        "SELECT
             COALESCE(SUM(CASE WHEN je.entry_date < $2 THEN
                 CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE -jl.amount_cents END
             ELSE 0 END), 0)::bigint AS start_cents,
             COALESCE(SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE -jl.amount_cents END), 0)::bigint AS end_cents
         {POSTED_LINES_FROM}
         WHERE {POSTED_LINES_INCLUSION_WHERE}
           AND jl.account_id = ANY($1)
           AND je.entry_date <= $3
           AND {seg_sql}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(cash_account_ids)
        .bind(from)
        .bind(to)
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
        .fetch_one(&mut **tx)
        .await?;

    Ok((Cents(row.get("start_cents")), Cents(row.get("end_cents"))))
}

/// Loads every line of posted and reversed entries in `from..=to` (inclusive)
/// that contain at least one cash line (in `cash_account_ids`) matching
/// `segment`, sharing [`posted_lines_as_of`]'s inclusion rule and segment
/// filter.
///
/// Each returned [`CashFlowEntryLine`] carries `matches_filter` indicating
/// whether that individual line satisfies `segment`, so non-cash counterpart
/// lines of the same entry remain available for category inference and pro-rata
/// splitting even when only the cash line carries the segment tag.
pub async fn posted_cash_flow_lines_in_range(
    tx: &mut Tx,
    cash_account_ids: &[Uuid],
    from: NaiveDate,
    to: NaiveDate,
    segment: Option<SegmentFilter>,
) -> anyhow::Result<Vec<CashFlowEntryLine>> {
    if cash_account_ids.is_empty() {
        return Ok(Vec::new());
    }
    let filter = segment.unwrap_or_default();
    let line_seg_sql = segment_filter_sql(4, 5);
    let cash_seg_sql = segment_filter_sql_for("cjl", 4, 5);
    let sql = format!(
        "SELECT
             jl.journal_entry_id,
             jl.account_id,
             je.entry_date,
             jl.side,
             jl.amount_cents,
             je.status,
             je.entry_type,
             {line_seg_sql} AS matches_filter
         {POSTED_LINES_FROM}
         WHERE {POSTED_LINES_INCLUSION_WHERE}
           AND je.entry_date >= $1
           AND je.entry_date <= $2
           AND EXISTS (
               SELECT 1
               FROM journal_lines cjl
               WHERE cjl.journal_entry_id = je.id
                 AND cjl.account_id = ANY($3)
                 AND {cash_seg_sql}
           )
         ORDER BY je.entry_date ASC, je.id ASC, jl.position ASC, jl.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(from)
        .bind(to)
        .bind(cash_account_ids)
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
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
            Ok(CashFlowEntryLine {
                journal_entry_id: r.get("journal_entry_id"),
                account_id: r.get("account_id"),
                side,
                amount: Cents(r.get("amount_cents")),
                date: r.get("entry_date"),
                status,
                entry_type,
                matches_filter: r.get("matches_filter"),
            })
        })
        .collect()
}

/// Counts draft journal entries for the current company.
pub async fn count_draft_entries(tx: &mut Tx) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM journal_entries WHERE status = 'draft'")
        .fetch_one(&mut **tx)
        .await?;
    Ok(count)
}
