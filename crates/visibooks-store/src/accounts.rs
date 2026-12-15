//! Chart of accounts storage. Every query runs inside a company-scoped [`Tx`]
//! protected by row-level security.

use std::fmt;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType, CashFlowCategory, NormalBalance};

use crate::{Tx, new_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub sub_type: Option<AccountSubType>,
    pub normal_balance: NormalBalance,
    pub active: bool,
    pub cash_flow_category: Option<CashFlowCategory>,
    pub is_1099_reportable: bool,
    pub parent_id: Option<Uuid>,
    pub counterparty_company_id: Option<Uuid>,
    pub faces_owner: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const SELECT_COLS: &str = "id, number, name, account_type, sub_type, normal_balance, active, \
     cash_flow_category, is_1099_reportable, parent_id, \
     counterparty_company_id, faces_owner, created_at, updated_at";

fn from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<Account> {
    let raw_type: &str = r.get("account_type");
    let account_type =
        AccountType::parse(raw_type).ok_or_else(|| anyhow::anyhow!("invalid account_type in db: {raw_type}"))?;
    let sub_type = match r.get::<Option<&str>, _>("sub_type") {
        Some(s) => Some(AccountSubType::parse(s).ok_or_else(|| anyhow::anyhow!("invalid sub_type in db: {s}"))?),
        None => None,
    };
    let raw_nb: &str = r.get("normal_balance");
    let normal_balance =
        NormalBalance::parse(raw_nb).ok_or_else(|| anyhow::anyhow!("invalid normal_balance in db: {raw_nb}"))?;
    let cash_flow_category = match r.get::<Option<&str>, _>("cash_flow_category") {
        Some(s) => {
            Some(CashFlowCategory::parse(s).ok_or_else(|| anyhow::anyhow!("invalid cash_flow_category in db: {s}"))?)
        }
        None => None,
    };

    Ok(Account {
        id: r.get("id"),
        number: r.get("number"),
        name: r.get("name"),
        account_type,
        sub_type,
        normal_balance,
        active: r.get("active"),
        cash_flow_category,
        is_1099_reportable: r.get("is_1099_reportable"),
        parent_id: r.get("parent_id"),
        counterparty_company_id: r.get("counterparty_company_id"),
        faces_owner: r.get("faces_owner"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateNumber,
    DuplicateAccountsPayable,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateNumber => f.write_str("duplicate account number"),
            WriteError::DuplicateAccountsPayable => f.write_str("company already has an accounts_payable account"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_sqlx_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e
        && db_err.code().as_deref() == Some("23505")
    {
        match db_err.constraint() {
            Some("accounts_company_number_unique") => return WriteError::DuplicateNumber,
            Some("accounts_unique_ap_per_company") => return WriteError::DuplicateAccountsPayable,
            _ => {}
        }
    }
    WriteError::Db(e.into())
}

pub struct NewAccount<'a> {
    pub number: &'a str,
    pub name: &'a str,
    pub account_type: AccountType,
    pub sub_type: Option<AccountSubType>,
    pub normal_balance: NormalBalance,
    pub cash_flow_category: Option<CashFlowCategory>,
    pub is_1099_reportable: bool,
    pub parent_id: Option<Uuid>,
    pub counterparty_company_id: Option<Uuid>,
    pub faces_owner: bool,
}

pub struct UpdateAccount<'a> {
    pub number: &'a str,
    pub name: &'a str,
    pub account_type: AccountType,
    pub sub_type: Option<AccountSubType>,
    pub normal_balance: NormalBalance,
    pub cash_flow_category: Option<CashFlowCategory>,
    pub is_1099_reportable: bool,
    pub parent_id: Option<Uuid>,
    pub counterparty_company_id: Option<Uuid>,
    pub faces_owner: bool,
}

/// Lists accounts in the current company ordered by number.
pub async fn list(
    tx: &mut Tx,
    active: Option<bool>,
    account_type: Option<AccountType>,
) -> anyhow::Result<Vec<Account>> {
    let sql = format!(
        "SELECT {SELECT_COLS} FROM accounts \
         WHERE ($1::boolean IS NULL OR active = $1) \
           AND ($2::text IS NULL OR account_type = $2) \
         ORDER BY number ASC, id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(active)
        .bind(account_type.map(AccountType::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Account>> {
    let sql = format!("SELECT {SELECT_COLS} FROM accounts WHERE id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

pub async fn get_many_by_ids(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Account>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT {SELECT_COLS} FROM accounts WHERE id = ANY($1)");
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(from_row).collect()
}

pub async fn get_by_number(tx: &mut Tx, number: &str) -> anyhow::Result<Option<Account>> {
    let sql = format!("SELECT {SELECT_COLS} FROM accounts WHERE number = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(number)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// True if the current company has at least one account (active or inactive).
pub async fn has_any(tx: &mut Tx) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT EXISTS (SELECT 1 FROM accounts) AS found")
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("found"))
}

/// All account numbers currently used in this company (for auto-numbering).
pub async fn list_numbers(tx: &mut Tx) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query("SELECT number FROM accounts").fetch_all(&mut **tx).await?;
    Ok(rows.into_iter().map(|r| r.get("number")).collect())
}

/// All lowercased account names currently used in this company (for
/// case-insensitive duplicate detection in bulk import).
pub async fn list_names_lower(tx: &mut Tx) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query("SELECT LOWER(name) AS name FROM accounts")
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.into_iter().map(|r| r.get("name")).collect())
}

async fn create_on(
    conn: &mut PgConnection,
    company_id: Uuid,
    new: NewAccount<'_>,
    now: DateTime<Utc>,
) -> Result<Account, WriteError> {
    let id = new_id();
    let sql = format!(
        "INSERT INTO accounts ( \
             id, company_id, number, name, account_type, sub_type, normal_balance, \
             active, cash_flow_category, is_1099_reportable, parent_id, \
             counterparty_company_id, faces_owner, created_at, updated_at \
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, true, $8, $9, $10, $11, $12, $13, $13) \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(company_id)
        .bind(new.number)
        .bind(new.name)
        .bind(new.account_type.as_str())
        .bind(new.sub_type.map(AccountSubType::as_str))
        .bind(new.normal_balance.as_str())
        .bind(new.cash_flow_category.map(CashFlowCategory::as_str))
        .bind(new.is_1099_reportable)
        .bind(new.parent_id)
        .bind(new.counterparty_company_id)
        .bind(new.faces_owner)
        .bind(now)
        .fetch_one(conn)
        .await
        .map_err(map_sqlx_err)?;
    from_row(&row).map_err(WriteError::Db)
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewAccount<'_>,
    now: DateTime<Utc>,
) -> Result<Account, WriteError> {
    create_on(tx, company_id, new, now).await
}

/// Inserts an account inside a Postgres savepoint so a constraint failure
/// rolls back only this row without poisoning the enclosing transaction.
pub async fn create_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewAccount<'_>,
    now: DateTime<Utc>,
) -> Result<Account, WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
    match create_on(&mut sp, company_id, new, now).await {
        Ok(acct) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            Ok(acct)
        }
        Err(err) => {
            if let Err(rb_err) = sp.rollback().await {
                return Err(WriteError::Db(rb_err.into()));
            }
            Err(err)
        }
    }
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    u: UpdateAccount<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Account>, WriteError> {
    let sql = format!(
        "UPDATE accounts SET \
             number = $2, name = $3, account_type = $4, sub_type = $5, \
             normal_balance = $6, cash_flow_category = $7, is_1099_reportable = $8, \
             parent_id = $9, counterparty_company_id = $10, faces_owner = $11, \
             updated_at = $12 \
         WHERE id = $1 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(u.number)
        .bind(u.name)
        .bind(u.account_type.as_str())
        .bind(u.sub_type.map(AccountSubType::as_str))
        .bind(u.normal_balance.as_str())
        .bind(u.cash_flow_category.map(CashFlowCategory::as_str))
        .bind(u.is_1099_reportable)
        .bind(u.parent_id)
        .bind(u.counterparty_company_id)
        .bind(u.faces_owner)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_sqlx_err)?;
    row.as_ref().map(from_row).transpose().map_err(WriteError::Db)
}

pub async fn set_active(tx: &mut Tx, id: Uuid, active: bool, now: DateTime<Utc>) -> anyhow::Result<Option<Account>> {
    let sql = format!(
        "UPDATE accounts SET active = $2, updated_at = $3 \
         WHERE id = $1 AND active <> $2 \
         RETURNING {SELECT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(active)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(from_row).transpose()
}

/// True if `candidate_ancestor` equals `node` or appears anywhere in `node`'s
/// ancestor chain. Used to refuse cycles when assigning `parent_id`.
pub async fn is_ancestor(tx: &mut Tx, candidate_ancestor: Uuid, node: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "WITH RECURSIVE chain AS (
             SELECT id, parent_id FROM accounts WHERE id = $1
             UNION ALL
             SELECT a.id, a.parent_id FROM accounts a JOIN chain c ON a.id = c.parent_id
         )
         SELECT EXISTS (SELECT 1 FROM chain WHERE id = $2) AS found",
    )
    .bind(node)
    .bind(candidate_ancestor)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("found"))
}

pub async fn count_children(tx: &mut Tx, parent_id: Uuid) -> anyhow::Result<i64> {
    let row = sqlx::query("SELECT count(*) AS n FROM accounts WHERE parent_id = $1")
        .bind(parent_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("n"))
}

/// Deletes an account. Child accounts have `parent_id` set to NULL via the FK.
pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM accounts WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// Whether this account has any journal lines (draft, posted, or reversed).
pub async fn has_journal_lines(tx: &mut Tx, account_id: Uuid) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT EXISTS (SELECT 1 FROM journal_lines WHERE account_id = $1) AS found")
        .bind(account_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(row.get("found"))
}

/// Raw posted balance (`SUM(debit_cents - credit_cents)`) for an account across
/// posted and reversed journal entries.
///
/// Pair with [`NormalBalance::from_debit_minus_credit`] for normal-side display.
pub async fn posted_balance(tx: &mut Tx, account_id: Uuid) -> anyhow::Result<Cents> {
    let row = sqlx::query(
        "SELECT COALESCE(
             SUM(CASE WHEN jl.side = 'debit' THEN jl.amount_cents ELSE -jl.amount_cents END),
             0
         )::bigint AS balance_cents
         FROM journal_lines jl
         JOIN journal_entries je ON je.id = jl.journal_entry_id
         WHERE jl.account_id = $1
           AND je.status IN ('posted', 'reversed')",
    )
    .bind(account_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Cents(row.get("balance_cents")))
}
