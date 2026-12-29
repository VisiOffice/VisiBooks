//! Postgres storage for recorded statement / feed-sync balance checks (issue #287).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security (`balance_checks`). Balance checks are recorded
//! observations only and never post to the ledger.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::NormalBalance;
use visibooks_domain::balance_check::{BalanceCheckRecordInput, BalanceCheckSource};

use crate::{Tx, accounts, connections, new_id};

const COLS: &str = "id, account_id, check_date, expected_cents, source, source_id, \
                    feed_account_id, note, created_by, created_at, updated_at";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BalanceCheckRow {
    pub id: Uuid,
    pub account_id: Uuid,
    pub check_date: NaiveDate,
    pub expected_cents: Cents,
    pub source: BalanceCheckSource,
    pub source_id: Option<Uuid>,
    pub feed_account_id: Option<Uuid>,
    pub note: Option<String>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewBalanceCheck<'a> {
    pub account_id: Uuid,
    pub check_date: NaiveDate,
    pub expected_cents: Cents,
    pub source: BalanceCheckSource,
    pub source_id: Option<Uuid>,
    pub feed_account_id: Option<Uuid>,
    pub note: Option<&'a str>,
    pub created_by: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertBalanceCheckOutcome {
    Inserted,
    Updated,
    Unchanged,
}

fn row_from_pg(r: &PgRow) -> anyhow::Result<BalanceCheckRow> {
    let raw_source: &str = r.get("source");
    let source = BalanceCheckSource::parse(raw_source)
        .ok_or_else(|| anyhow::anyhow!("invalid balance_checks.source in db: {raw_source}"))?;
    Ok(BalanceCheckRow {
        id: r.get("id"),
        account_id: r.get("account_id"),
        check_date: r.get("check_date"),
        expected_cents: Cents(r.get("expected_cents")),
        source,
        source_id: r.get("source_id"),
        feed_account_id: r.get("feed_account_id"),
        note: r.get("note"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

/// Inserts or updates a balance check keyed by `(company_id, account_id, check_date, source)`.
///
/// Returns `(row, UpsertBalanceCheckOutcome)` so callers can detect no-op
/// writes and emit accurate events.
pub async fn upsert(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewBalanceCheck<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<(BalanceCheckRow, UpsertBalanceCheckOutcome)> {
    let existing_sql = format!(
        "SELECT {COLS} FROM balance_checks
         WHERE account_id = $1 AND check_date = $2 AND source = $3
         FOR UPDATE"
    );
    if let Some(existing_row) = sqlx::query(sqlx::AssertSqlSafe(existing_sql))
        .bind(input.account_id)
        .bind(input.check_date)
        .bind(input.source.as_str())
        .fetch_optional(&mut **tx)
        .await?
    {
        let existing = row_from_pg(&existing_row)?;
        if existing.expected_cents == input.expected_cents
            && existing.source_id == input.source_id
            && existing.feed_account_id == input.feed_account_id
            && existing.note.as_deref() == input.note
        {
            return Ok((existing, UpsertBalanceCheckOutcome::Unchanged));
        }
        let update_sql = format!(
            "UPDATE balance_checks
             SET expected_cents = $2,
                 source_id = $3,
                 feed_account_id = $4,
                 note = $5,
                 updated_at = $6
             WHERE id = $1
             RETURNING {COLS}"
        );
        let updated = sqlx::query(sqlx::AssertSqlSafe(update_sql))
            .bind(existing.id)
            .bind(input.expected_cents.0)
            .bind(input.source_id)
            .bind(input.feed_account_id)
            .bind(input.note)
            .bind(now)
            .fetch_one(&mut **tx)
            .await?;
        return Ok((row_from_pg(&updated)?, UpsertBalanceCheckOutcome::Updated));
    }

    let id = new_id();
    let insert_sql = format!(
        "INSERT INTO balance_checks (
             id, company_id, account_id, check_date, expected_cents,
             source, source_id, feed_account_id, note, created_by,
             created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)
         RETURNING {COLS}"
    );
    let inserted = sqlx::query(sqlx::AssertSqlSafe(insert_sql))
        .bind(id)
        .bind(company_id)
        .bind(input.account_id)
        .bind(input.check_date)
        .bind(input.expected_cents.0)
        .bind(input.source.as_str())
        .bind(input.source_id)
        .bind(input.feed_account_id)
        .bind(input.note)
        .bind(input.created_by)
        .bind(now)
        .fetch_one(&mut **tx)
        .await?;
    Ok((row_from_pg(&inserted)?, UpsertBalanceCheckOutcome::Inserted))
}

/// Records a `feed_sync` balance check when an external bank/card feed sync
/// reports a closing balance (`provider_balance_net_debit`, in debit-minus-credit
/// sign convention matching `feed_accounts.balance_cents`) for `feed_account_id`.
///
/// Returns `Ok(None)` if the feed account does not exist or is not currently
/// mapped to a GL account.
///
/// SEAM(#41, #42, #43, #44): Call this helper from each live provider sync
/// whenever `feed_accounts.balance_cents` / `balance_as_of` is updated.
pub async fn record_from_feed_sync(
    tx: &mut Tx,
    company_id: Uuid,
    feed_account_id: Uuid,
    check_date: NaiveDate,
    provider_balance_net_debit: Cents,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<(BalanceCheckRow, UpsertBalanceCheckOutcome)>> {
    let Some(feed) = connections::get_feed_account(tx, feed_account_id).await? else {
        return Ok(None);
    };
    let Some(account_id) = feed.account_id else {
        return Ok(None);
    };
    let Some(account) = accounts::get_by_id(tx, account_id).await? else {
        return Ok(None);
    };
    let expected_cents = account
        .normal_balance
        .from_debit_minus_credit(provider_balance_net_debit);
    let saved = upsert(
        tx,
        company_id,
        NewBalanceCheck {
            account_id,
            check_date,
            expected_cents,
            source: BalanceCheckSource::FeedSync,
            source_id: None,
            feed_account_id: Some(feed.id),
            note: None,
            created_by: None,
        },
        now,
    )
    .await?;
    Ok(Some(saved))
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<BalanceCheckRow>> {
    let sql = format!("SELECT {COLS} FROM balance_checks WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_from_pg).transpose()
}

pub async fn list(
    tx: &mut Tx,
    account_id: Option<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
) -> anyhow::Result<Vec<BalanceCheckRow>> {
    let sql = format!(
        "SELECT {COLS} FROM balance_checks
         WHERE ($1::uuid IS NULL OR account_id = $1)
           AND ($2::date IS NULL OR check_date >= $2)
           AND ($3::date IS NULL OR check_date <= $3)
         ORDER BY check_date DESC, created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(account_id)
        .bind(from)
        .bind(to)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(row_from_pg).collect()
}

/// Loads recorded balance checks (optionally filtered to `check_date <= as_of`)
/// joined with GL account metadata for pure domain evaluation.
pub async fn load_for_evaluation(
    tx: &mut Tx,
    as_of: Option<NaiveDate>,
) -> anyhow::Result<Vec<BalanceCheckRecordInput>> {
    let rows = sqlx::query(
        "SELECT bc.id, bc.account_id, a.number AS account_number, a.name AS account_name,
                a.normal_balance, bc.check_date, bc.expected_cents, bc.source,
                bc.source_id, bc.feed_account_id, bc.note
         FROM balance_checks bc
         JOIN accounts a ON a.id = bc.account_id
         WHERE ($1::date IS NULL OR bc.check_date <= $1)
         ORDER BY bc.check_date DESC, a.number ASC, bc.id ASC",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let raw_nb: &str = r.get("normal_balance");
        let normal_balance = NormalBalance::parse(raw_nb)
            .ok_or_else(|| anyhow::anyhow!("invalid accounts.normal_balance in db: {raw_nb}"))?;
        let raw_source: &str = r.get("source");
        let source = BalanceCheckSource::parse(raw_source)
            .ok_or_else(|| anyhow::anyhow!("invalid balance_checks.source in db: {raw_source}"))?;
        out.push(BalanceCheckRecordInput {
            id: r.get("id"),
            account_id: r.get("account_id"),
            account_number: r.get("account_number"),
            account_name: r.get("account_name"),
            normal_balance,
            check_date: r.get("check_date"),
            expected_cents: Cents(r.get("expected_cents")),
            source,
            source_id: r.get("source_id"),
            feed_account_id: r.get("feed_account_id"),
            note: r.get("note"),
        });
    }
    Ok(out)
}
