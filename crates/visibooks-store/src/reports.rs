//! Financial report queries. Every query runs inside a company-scoped [`Tx`]
//! protected by forced row-level security.
//!
//! These queries load raw ledger inputs; all report arithmetic, normal-balance
//! signing, sorting, and balance checking live in `visibooks-domain`.

use std::collections::HashSet;

use chrono::NaiveDate;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::cash_basis::{
    AccrualLine, CashBasisAccountMeta, CashBasisApplication, CashBasisApplicationKind, CashBasisFilter, CashBasisInput,
};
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

/// Shared WHERE clause for VisiBooks' single ledger-wide report inclusion rule
/// (`status IN ('posted', 'reversed')` of every entry type, excluding drafts),
/// parameterized by static bind positions (never user input).
///
/// Both line-level (`posted_lines_with_dimensions` / `posted_lines_as_of`) and
/// aggregated (`posted_totals_in_range` / `posted_totals_as_of` /
/// `posted_totals_as_of_by_entry_type` / `ledger_fingerprint_as_of`) queries
/// call this builder so there is literally ONE inclusion predicate.
fn posted_lines_where_sql(
    to_param: u32,
    from_param: u32,
    seg_type_param: u32,
    seg_param: u32,
    contact_param: Option<u32>,
    exclude_closing_param: Option<u32>,
) -> String {
    let seg_sql = segment_filter_sql(seg_type_param, seg_param);
    let mut clauses = vec![
        POSTED_LINES_INCLUSION_WHERE.to_owned(),
        format!("je.entry_date <= ${to_param}"),
        format!("(${from_param}::date IS NULL OR je.entry_date >= ${from_param})"),
        seg_sql,
    ];
    if let Some(c) = contact_param {
        clauses.push(format!("(${c}::uuid IS NULL OR je.contact_id = ${c})"));
    }
    if let Some(ec) = exclude_closing_param {
        clauses.push(format!("(NOT ${ec}::boolean OR je.entry_type <> 'closing')"));
    }
    clauses.join("\n           AND ")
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

/// A [`PostedLine`] paired with its journal line ID, entry-level `contact_id`,
/// and (when requested) the `segment_id` attached to the line for a specific
/// grouping segment type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostedLineWithDimensions {
    pub line_id: Uuid,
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
    let where_sql = posted_lines_where_sql(1, 6, 2, 3, Some(4), None);
    let sql = format!(
        "SELECT
             jl.id AS line_id,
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
         WHERE {where_sql}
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
                line_id: r.get("line_id"),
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

/// Aggregated counterpart to [`posted_lines_as_of`]: sums posted and reversed
/// journal lines per `(account_id, side)` inside Postgres using the exact same
/// shared [`posted_lines_where_sql`] inclusion rule.
///
/// Returns synthetic [`PostedLine`] rows (at most two rows per active account —
/// one for debit, one for credit — with `date = as_of`, `status = Posted`,
/// `entry_type = Standard`) ready to pass directly into existing pure domain
/// summary functions such as [`visibooks_domain::ledger::trial_balance`],
/// [`visibooks_domain::ledger::balance_sheet`], and
/// [`visibooks_domain::invariants::check_trial_balance_ties`].
pub async fn posted_totals_as_of(
    tx: &mut Tx,
    as_of: NaiveDate,
    segment: Option<SegmentFilter>,
) -> anyhow::Result<Vec<PostedLine>> {
    posted_totals_in_range(tx, None, as_of, false, segment).await
}

/// Sums posted and reversed journal lines per `(account_id, side)` inside
/// Postgres for `entry_date <= to` (and `entry_date >= from` when `from` is
/// `Some`), optionally excluding `closing` entries, sharing the exact same
/// [`posted_lines_where_sql`] inclusion rule as [`posted_lines_as_of`].
///
/// Ready to pass directly into [`visibooks_domain::ledger::trial_balance`],
/// [`visibooks_domain::ledger::balance_sheet`], and
/// [`visibooks_domain::ledger::profit_loss_totals`].
pub async fn posted_totals_in_range(
    tx: &mut Tx,
    from: Option<NaiveDate>,
    to: NaiveDate,
    exclude_closing: bool,
    segment: Option<SegmentFilter>,
) -> anyhow::Result<Vec<PostedLine>> {
    let seg = segment.unwrap_or_default();
    let where_sql = posted_lines_where_sql(1, 2, 3, 4, None, Some(5));
    let sql = format!(
        "SELECT
             jl.account_id,
             jl.side,
             SUM(jl.amount_cents)::bigint AS amount_cents
         {POSTED_LINES_FROM}
         WHERE {where_sql}
         GROUP BY jl.account_id, jl.side
         ORDER BY jl.account_id ASC, jl.side ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(to)
        .bind(from)
        .bind(seg.segment_type_id)
        .bind(seg.segment_id)
        .bind(exclude_closing)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            let raw_side: &str = r.get("side");
            let side =
                Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid journal line side in db: {raw_side}"))?;
            Ok(PostedLine {
                account_id: r.get("account_id"),
                side,
                amount: Cents(r.get("amount_cents")),
                date: to,
                status: EntryStatus::Posted,
                entry_type: EntryType::Standard,
            })
        })
        .collect()
}

/// Aggregated read grouped by `(account_id, side, entry_type)` using the exact
/// same [`posted_lines_where_sql`] inclusion rule as [`posted_lines_as_of`].
///
/// Used by summary callers (such as `intercompany_balances_agree`) that need
/// per-account totals while distinguishing `EntryType::Closing` lines on income
/// accounts from balance-sheet lines.
pub async fn posted_totals_as_of_by_entry_type(
    tx: &mut Tx,
    as_of: NaiveDate,
    segment: Option<SegmentFilter>,
) -> anyhow::Result<Vec<PostedLine>> {
    let seg = segment.unwrap_or_default();
    let where_sql = posted_lines_where_sql(1, 2, 3, 4, None, None);
    let sql = format!(
        "SELECT
             jl.account_id,
             jl.side,
             je.entry_type,
             SUM(jl.amount_cents)::bigint AS amount_cents
         {POSTED_LINES_FROM}
         WHERE {where_sql}
         GROUP BY jl.account_id, jl.side, je.entry_type
         ORDER BY jl.account_id ASC, jl.side ASC, je.entry_type ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(as_of)
        .bind(None::<NaiveDate>)
        .bind(seg.segment_type_id)
        .bind(seg.segment_id)
        .fetch_all(&mut **tx)
        .await?;

    rows.iter()
        .map(|r| {
            let raw_side: &str = r.get("side");
            let side =
                Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid journal line side in db: {raw_side}"))?;
            let raw_type: &str = r.get("entry_type");
            let entry_type = EntryType::parse(raw_type)
                .ok_or_else(|| anyhow::anyhow!("invalid journal entry_type in db: {raw_type}"))?;
            Ok(PostedLine {
                account_id: r.get("account_id"),
                side,
                amount: Cents(r.get("amount_cents")),
                date: as_of,
                status: EntryStatus::Posted,
                entry_type,
            })
        })
        .collect()
}

/// Computes the deterministic SHA-256 `ledger_fingerprint` in Postgres over
/// every eligible posted/reversed line on or before `as_of` (sharing
/// [`posted_lines_where_sql`]), matching [`visibooks_domain::ledger::ledger_fingerprint`]
/// bit-for-bit without streaming every line row to the server.
pub async fn ledger_fingerprint_as_of(
    tx: &mut Tx,
    as_of: NaiveDate,
    segment: Option<SegmentFilter>,
) -> anyhow::Result<String> {
    let seg = segment.unwrap_or_default();
    let where_sql = posted_lines_where_sql(1, 2, 3, 4, None, None);
    let sql = format!(
        "SELECT encode(
             sha256(
                 convert_to(
                     COALESCE(
                         string_agg(
                             jl.id::text
                             || ':' || to_char(je.entry_date, 'YYYY-MM-DD')
                             || ':' || jl.account_id::text
                             || ':' || (CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END)::text
                             || ':' || (CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END)::text
                             || ':' || je.status
                             || E'\\n',
                             ''
                             ORDER BY jl.id ASC, je.entry_date ASC, jl.account_id ASC,
                                      (CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END) ASC,
                                      (CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END) ASC,
                                      je.status ASC
                         ),
                         ''
                     ),
                     'UTF8'
                 )
             ),
             'hex'
         ) AS fingerprint
         {POSTED_LINES_FROM}
         WHERE {where_sql}"
    );
    let fingerprint: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(as_of)
        .bind(None::<NaiveDate>)
        .bind(seg.segment_type_id)
        .bind(seg.segment_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(fingerprint)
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

// ── Job transactions view (issue #121) ────────────────────────────────────────

/// Filter parameters for `report.job_transactions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobTransactionsFilter {
    pub segment_type_id: Uuid,
    pub segment_id: Uuid,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
}

/// One posted journal line tagged with the queried job/segment, hydrated with
/// account, contact, and source document columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobTransactionLineRow {
    pub id: Uuid,
    pub entry_date: NaiveDate,
    pub journal_entry_id: Uuid,
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: visibooks_domain::account::AccountType,
    pub side: Side,
    pub amount: Cents,
    pub line_memo: Option<String>,
    pub entry_memo: Option<String>,
    pub contact_id: Option<Uuid>,
    pub contact_name: Option<String>,
    pub bill_id: Option<Uuid>,
    pub bill_number: Option<String>,
    pub invoice_id: Option<Uuid>,
    pub invoice_number: Option<String>,
    pub imported_transaction_id: Option<Uuid>,
    pub imported_transaction_description: Option<String>,
}

/// Shared WHERE predicate for `report.job_transactions` page, totals, and
/// vendor-summary queries so all three evaluate the exact same set of lines.
///
/// Follows VisiBooks' single report inclusion rule (`POSTED_LINES_INCLUSION_WHERE`)
/// and drops reversal pairs whose original (`status = 'reversed'`) and
/// reversing (`entry_type = 'reversing'`) entries both fall inside the queried
/// `[from, to]` date window, so pairs cancel out without inflating counts or
/// debit/credit totals while cross-range void-reversals stay on their own dates
/// and match `report.profit_loss` / `report.trial_balance`.
fn job_transactions_where_sql() -> String {
    format!(
        "{POSTED_LINES_INCLUSION_WHERE}
         AND EXISTS (
             SELECT 1 FROM line_segments ls
             WHERE ls.journal_line_id = jl.id
               AND ls.segment_type_id = $1
               AND ls.segment_id = $2
         )
         AND ($3::date IS NULL OR je.entry_date >= $3)
         AND ($4::date IS NULL OR je.entry_date <= $4)
         AND NOT (
             je.status = 'reversed'
             AND je.reversed_by_id IS NOT NULL
             AND EXISTS (
                 SELECT 1 FROM journal_entries rev
                 WHERE rev.id = je.reversed_by_id
                   AND rev.status IN ('posted', 'reversed')
                   AND ($3::date IS NULL OR rev.entry_date >= $3)
                   AND ($4::date IS NULL OR rev.entry_date <= $4)
             )
         )
         AND NOT (
             je.entry_type = 'reversing'
             AND je.reversal_of_id IS NOT NULL
             AND EXISTS (
                 SELECT 1 FROM journal_entries orig
                 WHERE orig.id = je.reversal_of_id
                   AND orig.status IN ('posted', 'reversed')
                   AND ($3::date IS NULL OR orig.entry_date >= $3)
                   AND ($4::date IS NULL OR orig.entry_date <= $4)
             )
         )"
    )
}

/// Loads one newest-first page (`ORDER BY je.entry_date DESC, jl.id DESC`) of
/// journal lines tagged with the segment in `filter`, with keyset `cursor` and
/// `limit`.
pub async fn job_transactions_page(
    tx: &mut Tx,
    filter: &JobTransactionsFilter,
    cursor: Option<visibooks_domain::job_transactions::JobTransactionsCursor>,
    limit: i64,
) -> anyhow::Result<Vec<JobTransactionLineRow>> {
    let where_sql = job_transactions_where_sql();
    let sql = format!(
        "SELECT
             jl.id,
             je.entry_date,
             jl.journal_entry_id,
             jl.account_id,
             a.number AS account_number,
             a.name AS account_name,
             a.account_type,
             jl.side,
             jl.amount_cents,
             jl.memo AS line_memo,
             je.memo AS entry_memo,
             c.id AS contact_id,
             c.name AS contact_name,
             bl.id AS bill_id,
             bl.bill_number,
             inv.id AS invoice_id,
             inv.invoice_number,
             bt.id AS imported_transaction_id,
             bt.description AS imported_transaction_description
         {POSTED_LINES_FROM}
         JOIN accounts a ON a.id = jl.account_id
         LEFT JOIN contacts c ON c.id = COALESCE(jl.contact_id, je.contact_id)
         LEFT JOIN LATERAL (
             SELECT b.id, b.bill_number
             FROM bills b
             WHERE b.journal_entry_id = je.id
             ORDER BY b.id ASC
             LIMIT 1
         ) bl ON TRUE
         LEFT JOIN LATERAL (
             SELECT i.id, i.invoice_number
             FROM invoices i
             WHERE i.journal_entry_id = je.id
             ORDER BY i.id ASC
             LIMIT 1
         ) inv ON TRUE
         LEFT JOIN LATERAL (
             SELECT it.id, it.description
             FROM imported_transactions it
             WHERE it.journal_entry_id = je.id
             ORDER BY it.id ASC
             LIMIT 1
         ) bt ON TRUE
         WHERE {where_sql}
           AND (
               $5::date IS NULL
               OR je.entry_date < $5
               OR (je.entry_date = $5 AND jl.id < $6)
           )
         ORDER BY je.entry_date DESC, jl.id DESC
         LIMIT $7"
    );

    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
        .bind(filter.from)
        .bind(filter.to)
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
            let raw_acct_type: &str = r.get("account_type");
            let account_type = visibooks_domain::account::AccountType::parse(raw_acct_type)
                .ok_or_else(|| anyhow::anyhow!("invalid account_type in db: {raw_acct_type}"))?;
            Ok(JobTransactionLineRow {
                id: r.get("id"),
                entry_date: r.get("entry_date"),
                journal_entry_id: r.get("journal_entry_id"),
                account_id: r.get("account_id"),
                account_number: r.get("account_number"),
                account_name: r.get("account_name"),
                account_type,
                side,
                amount: Cents(r.get("amount_cents")),
                line_memo: r.get("line_memo"),
                entry_memo: r.get("entry_memo"),
                contact_id: r.get("contact_id"),
                contact_name: r.get("contact_name"),
                bill_id: r.get("bill_id"),
                bill_number: r.get("bill_number"),
                invoice_id: r.get("invoice_id"),
                invoice_number: r.get("invoice_number"),
                imported_transaction_id: r.get("imported_transaction_id"),
                imported_transaction_description: r.get("imported_transaction_description"),
            })
        })
        .collect()
}

/// Computes whole-range debit, credit, net, and count totals for
/// `report.job_transactions` over the entire date range (independent of paging).
pub async fn job_transactions_totals(
    tx: &mut Tx,
    filter: &JobTransactionsFilter,
) -> anyhow::Result<visibooks_domain::job_transactions::JobTransactionTotals> {
    let where_sql = job_transactions_where_sql();
    let sql = format!(
        "SELECT
             COALESCE(SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS debit_total_cents,
             COALESCE(SUM(CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS credit_total_cents,
             COUNT(*)::bigint AS transaction_count
         {POSTED_LINES_FROM}
         WHERE {where_sql}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
        .bind(filter.from)
        .bind(filter.to)
        .fetch_one(&mut **tx)
        .await?;

    let debit = Cents(row.get("debit_total_cents"));
    let credit = Cents(row.get("credit_total_cents"));
    let net = debit
        .checked_sub(credit)
        .ok_or_else(|| anyhow::anyhow!("job transactions net total overflow"))?;
    Ok(visibooks_domain::job_transactions::JobTransactionTotals {
        debit_total_cents: debit,
        credit_total_cents: credit,
        net_cents: net,
        transaction_count: row.get("transaction_count"),
    })
}

/// Computes whole-range per-contact/vendor summaries for `report.job_transactions`
/// directly in SQL over the entire date range (never truncated by page `limit`),
/// sorted by total volume (`debit_total_cents + credit_total_cents DESC`).
pub async fn job_transactions_vendor_summaries(
    tx: &mut Tx,
    filter: &JobTransactionsFilter,
) -> anyhow::Result<Vec<visibooks_domain::job_transactions::JobVendorSummary>> {
    let where_sql = job_transactions_where_sql();
    let sql = format!(
        "SELECT
             c.id AS contact_id,
             c.name AS contact_name,
             COALESCE(SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS debit_total_cents,
             COALESCE(SUM(CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END), 0)::bigint AS credit_total_cents,
             COUNT(*)::bigint AS transaction_count
         {POSTED_LINES_FROM}
         JOIN contacts c ON c.id = COALESCE(jl.contact_id, je.contact_id)
         WHERE {where_sql}
         GROUP BY c.id, c.name
         ORDER BY (
             COALESCE(SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE 0 END), 0)
             + COALESCE(SUM(CASE WHEN jl.side = 'credit' THEN jl.amount_cents ELSE 0 END), 0)
         ) DESC, c.name ASC, c.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
        .bind(filter.from)
        .bind(filter.to)
        .fetch_all(&mut **tx)
        .await?;

    Ok(rows
        .iter()
        .map(|r| visibooks_domain::job_transactions::JobVendorSummary {
            contact_id: r.get("contact_id"),
            contact_name: r.get("contact_name"),
            debit_total_cents: Cents(r.get("debit_total_cents")),
            credit_total_cents: Cents(r.get("credit_total_cents")),
            transaction_count: r.get("transaction_count"),
        })
        .collect())
}

// ── Cash-basis reporting inputs (issues #39 & #242) ───────────────────────────

/// Single shared helper loading all four cash-basis application streams
/// (`payment_applications`, `credit_note_applications`, `bill_applications`,
/// `debit_note_applications`) with `applied_on <= cutoff`.
///
/// Both `active` and `voided` rows are returned with their `applied_on`
/// recognition date and optional `voided_on` reversal date so
/// [`visibooks_domain::cash_basis::transform_to_cash_basis`] keeps every
/// application in effect for report dates `< voided_on` and recognises its
/// equal-and-opposite reversal on `voided_on`.
pub async fn load_cash_basis_applications(tx: &mut Tx, cutoff: NaiveDate) -> anyhow::Result<Vec<CashBasisApplication>> {
    let mut applications: Vec<CashBasisApplication> = Vec::new();

    // 1. Customer payment applications (confirmed/refunded/void payment, dated on applied_on).
    let pa_rows = sqlx::query(
        "SELECT pa.id,
                pa.payment_id,
                i.journal_entry_id AS source_journal_entry_id,
                i.total_cents AS source_total_cents,
                pa.amount_cents AS applied_amount_cents,
                pa.applied_on,
                pa.voided_on
         FROM payment_applications pa
         JOIN payments p ON p.id = pa.payment_id
         JOIN invoices i ON i.id = pa.invoice_id
         WHERE pa.status IN ('active', 'voided')
           AND p.status <> 'pending'
           AND i.journal_entry_id IS NOT NULL
           AND pa.applied_on <= $1
         ORDER BY pa.applied_on ASC, pa.id ASC",
    )
    .bind(cutoff)
    .fetch_all(&mut **tx)
    .await?;

    for r in &pa_rows {
        applications.push(CashBasisApplication {
            kind: CashBasisApplicationKind::PaymentApplication,
            application_id: r.get("id"),
            parent_id: r.get("payment_id"),
            source_journal_entry_id: r.get("source_journal_entry_id"),
            source_total: Cents(r.get("source_total_cents")),
            counterpart_journal_entry_id: None,
            counterpart_total: None,
            applied_amount: Cents(r.get("applied_amount_cents")),
            cash_date: r.get("applied_on"),
            voided_on: r.get("voided_on"),
        });
    }

    // 2. Credit note applications (posted/void credit note, dated on applied_on — never created_at).
    let cna_rows = sqlx::query(
        "SELECT cna.id,
                cna.credit_note_id,
                i.journal_entry_id AS source_journal_entry_id,
                i.total_cents AS source_total_cents,
                cn.journal_entry_id AS counterpart_journal_entry_id,
                cn.total_cents AS counterpart_total_cents,
                cna.amount_cents AS applied_amount_cents,
                cna.applied_on,
                cna.voided_on
         FROM credit_note_applications cna
         JOIN credit_notes cn ON cn.id = cna.credit_note_id
         JOIN invoices i ON i.id = cna.invoice_id
         WHERE cna.status IN ('active', 'voided')
           AND cn.status IN ('posted', 'void')
           AND i.journal_entry_id IS NOT NULL
           AND cn.journal_entry_id IS NOT NULL
           AND cna.applied_on <= $1
         ORDER BY cna.applied_on ASC, cna.id ASC",
    )
    .bind(cutoff)
    .fetch_all(&mut **tx)
    .await?;

    for r in &cna_rows {
        applications.push(CashBasisApplication {
            kind: CashBasisApplicationKind::CreditNoteApplication,
            application_id: r.get("id"),
            parent_id: r.get("credit_note_id"),
            source_journal_entry_id: r.get("source_journal_entry_id"),
            source_total: Cents(r.get("source_total_cents")),
            counterpart_journal_entry_id: Some(r.get("counterpart_journal_entry_id")),
            counterpart_total: Some(Cents(r.get("counterpart_total_cents"))),
            applied_amount: Cents(r.get("applied_amount_cents")),
            cash_date: r.get("applied_on"),
            voided_on: r.get("voided_on"),
        });
    }

    // 3. Vendor bill applications (confirmed/void vendor payment, dated on applied_on).
    let ba_rows = sqlx::query(
        "SELECT ba.id,
                ba.vendor_payment_id,
                b.journal_entry_id AS source_journal_entry_id,
                b.total_cents AS source_total_cents,
                ba.amount_cents AS applied_amount_cents,
                ba.applied_on,
                ba.voided_on
         FROM bill_applications ba
         JOIN vendor_payments vp ON vp.id = ba.vendor_payment_id
         JOIN bills b ON b.id = ba.bill_id
         WHERE ba.status IN ('active', 'voided')
           AND vp.status <> 'pending'
           AND b.journal_entry_id IS NOT NULL
           AND ba.applied_on <= $1
         ORDER BY ba.applied_on ASC, ba.id ASC",
    )
    .bind(cutoff)
    .fetch_all(&mut **tx)
    .await?;

    for r in &ba_rows {
        applications.push(CashBasisApplication {
            kind: CashBasisApplicationKind::BillApplication,
            application_id: r.get("id"),
            parent_id: r.get("vendor_payment_id"),
            source_journal_entry_id: r.get("source_journal_entry_id"),
            source_total: Cents(r.get("source_total_cents")),
            counterpart_journal_entry_id: None,
            counterpart_total: None,
            applied_amount: Cents(r.get("applied_amount_cents")),
            cash_date: r.get("applied_on"),
            voided_on: r.get("voided_on"),
        });
    }

    // 4. Vendor debit note applications (posted/void debit note, dated on applied_on).
    let dna_rows = sqlx::query(
        "SELECT dna.id,
                dna.debit_note_id,
                b.journal_entry_id AS source_journal_entry_id,
                b.total_cents AS source_total_cents,
                dn.journal_entry_id AS counterpart_journal_entry_id,
                dn.total_cents AS counterpart_total_cents,
                dna.amount_cents AS applied_amount_cents,
                dna.applied_on,
                dna.voided_on
         FROM debit_note_applications dna
         JOIN debit_notes dn ON dn.id = dna.debit_note_id
         JOIN bills b ON b.id = dna.bill_id
         WHERE dna.status IN ('active', 'voided')
           AND dn.status IN ('posted', 'void')
           AND b.journal_entry_id IS NOT NULL
           AND dn.journal_entry_id IS NOT NULL
           AND dna.applied_on <= $1
         ORDER BY dna.applied_on ASC, dna.id ASC",
    )
    .bind(cutoff)
    .fetch_all(&mut **tx)
    .await?;

    for r in &dna_rows {
        applications.push(CashBasisApplication {
            kind: CashBasisApplicationKind::DebitNoteApplication,
            application_id: r.get("id"),
            parent_id: r.get("debit_note_id"),
            source_journal_entry_id: r.get("source_journal_entry_id"),
            source_total: Cents(r.get("source_total_cents")),
            counterpart_journal_entry_id: Some(r.get("counterpart_journal_entry_id")),
            counterpart_total: Some(Cents(r.get("counterpart_total_cents"))),
            applied_amount: Cents(r.get("applied_amount_cents")),
            cash_date: r.get("applied_on"),
            voided_on: r.get("voided_on"),
        });
    }

    Ok(applications)
}

/// Loads accrual ledger lines (using VisiBooks' single report inclusion rule
/// [`POSTED_LINES_INCLUSION_WHERE`]), invoice/bill/credit-note/debit-note
/// posting entry IDs, and active/voided applications dated on or before
/// `cutoff` (inclusive) into a [`CashBasisInput`] ready for
/// [`visibooks_domain::cash_basis::transform_to_cash_basis`].
pub async fn load_cash_basis_inputs(
    tx: &mut Tx,
    accounts: Vec<CashBasisAccountMeta>,
    cutoff: NaiveDate,
    filter: ReportLineFilter,
    group_by_segment_type_id: Option<Uuid>,
) -> anyhow::Result<CashBasisInput> {
    let invoice_entry_rows: Vec<Uuid> =
        sqlx::query_scalar("SELECT journal_entry_id FROM invoices WHERE journal_entry_id IS NOT NULL")
            .fetch_all(&mut **tx)
            .await?;
    let invoice_entry_ids: HashSet<Uuid> = invoice_entry_rows.into_iter().collect();

    let bill_entry_rows: Vec<Uuid> =
        sqlx::query_scalar("SELECT journal_entry_id FROM bills WHERE journal_entry_id IS NOT NULL")
            .fetch_all(&mut **tx)
            .await?;
    let bill_entry_ids: HashSet<Uuid> = bill_entry_rows.into_iter().collect();

    let credit_note_entry_rows: Vec<Uuid> =
        sqlx::query_scalar("SELECT journal_entry_id FROM credit_notes WHERE journal_entry_id IS NOT NULL")
            .fetch_all(&mut **tx)
            .await?;
    let credit_note_entry_ids: HashSet<Uuid> = credit_note_entry_rows.into_iter().collect();

    let debit_note_entry_rows: Vec<Uuid> =
        sqlx::query_scalar("SELECT journal_entry_id FROM debit_notes WHERE journal_entry_id IS NOT NULL")
            .fetch_all(&mut **tx)
            .await?;
    let debit_note_entry_ids: HashSet<Uuid> = debit_note_entry_rows.into_iter().collect();

    let applications = load_cash_basis_applications(tx, cutoff).await?;
    let mut app_source_entry_ids: HashSet<Uuid> = HashSet::new();
    for app in &applications {
        app_source_entry_ids.insert(app.source_journal_entry_id);
        if let Some(cp_id) = app.counterpart_journal_entry_id {
            app_source_entry_ids.insert(cp_id);
        }
    }

    // Load accrual lines using the single report inclusion rule (posted & reversed, all entry types).
    let extra_source_ids: Vec<Uuid> = app_source_entry_ids.into_iter().collect();
    let seg_sql = segment_filter_sql(2, 3);
    let sql = format!(
        "SELECT
             jl.id,
             jl.journal_entry_id,
             je.reversal_of_id,
             jl.account_id,
             jl.side,
             jl.amount_cents,
             je.entry_date,
             je.status,
             je.entry_type,
             jl.memo AS line_memo,
             je.memo AS entry_memo,
             je.contact_id,
             jl.position,
             {seg_sql} AS matches_segment_filter,
             gls.segment_id AS group_segment_id
         {POSTED_LINES_FROM}
         LEFT JOIN line_segments gls
             ON gls.journal_line_id = jl.id
            AND gls.segment_type_id = $4
         WHERE {POSTED_LINES_INCLUSION_WHERE}
           AND (je.entry_date <= $1 OR je.id = ANY($5))
         ORDER BY je.entry_date ASC, je.id ASC, jl.position ASC, jl.id ASC"
    );
    let line_rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(cutoff)
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
        .bind(group_by_segment_type_id)
        .bind(&extra_source_ids)
        .fetch_all(&mut **tx)
        .await?;

    let mut lines = Vec::with_capacity(line_rows.len());
    for r in &line_rows {
        let raw_side: &str = r.get("side");
        let side =
            Side::parse(raw_side).ok_or_else(|| anyhow::anyhow!("invalid journal line side in db: {raw_side}"))?;
        let raw_status: &str = r.get("status");
        let status = EntryStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid journal entry status in db: {raw_status}"))?;
        let raw_type: &str = r.get("entry_type");
        let entry_type = EntryType::parse(raw_type)
            .ok_or_else(|| anyhow::anyhow!("invalid journal entry_type in db: {raw_type}"))?;
        lines.push(AccrualLine {
            id: r.get("id"),
            journal_entry_id: r.get("journal_entry_id"),
            reversal_of_id: r.get("reversal_of_id"),
            account_id: r.get("account_id"),
            side,
            amount: Cents(r.get("amount_cents")),
            entry_date: r.get("entry_date"),
            status,
            entry_type,
            line_memo: r.get("line_memo"),
            entry_memo: r.get("entry_memo"),
            contact_id: r.get("contact_id"),
            position: r.get("position"),
            matches_segment_filter: r.get("matches_segment_filter"),
            group_segment_id: r.get("group_segment_id"),
        });
    }

    Ok(CashBasisInput {
        accounts,
        lines,
        invoice_entry_ids,
        bill_entry_ids,
        credit_note_entry_ids,
        debit_note_entry_ids,
        applications,
        filter: CashBasisFilter {
            contact_id: filter.contact_id,
            segment_filtered: filter.segment_type_id.is_some() || filter.segment_id.is_some(),
        },
    })
}

/// Loads all posted and reversed non-closing detail lines for one P&L account
/// in `from..=to` (inclusive) using the exact same inclusion rule
/// ([`POSTED_LINES_INCLUSION_WHERE`]), segment filter, and contact filter as
/// [`posted_lines_with_dimensions`]. Used by `report.profit_loss_explanation`
/// (issue #110).
pub async fn posted_account_detail_lines_in_range(
    tx: &mut Tx,
    account_id: Uuid,
    from: NaiveDate,
    to: NaiveDate,
    filter: ReportLineFilter,
) -> anyhow::Result<Vec<PostedDetailLine>> {
    let seg_sql = segment_filter_sql(4, 5);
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
           AND jl.account_id = $1
           AND je.entry_date >= $2
           AND je.entry_date <= $3
           AND je.entry_type <> 'closing'
           AND {seg_sql}
           AND ($6::uuid IS NULL OR je.contact_id = $6)
         ORDER BY je.entry_date ASC, jl.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(from)
        .bind(to)
        .bind(filter.segment_type_id)
        .bind(filter.segment_id)
        .bind(filter.contact_id)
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
