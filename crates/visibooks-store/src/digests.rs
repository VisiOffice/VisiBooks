//! Storage for daily/weekly books digest emails, reply logs, opted-in user
//! discovery, and company-scoped digest data loaders (issues #126, #111).
//!
//! `digest_emails` is owned by `person_id` (a single digest spans every
//! company the user can view) and enforces FORCED row-level security via
//! `visibooks.current_person_id`, plus two narrow SELECT-only token lookup
//! policies (`visibooks.digest_reply_token_hash` and
//! `visibooks.digest_settings_token_hash`). Every helper sets its
//! transaction-local GUC and resets it immediately before returning.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::connection::{ConnectionStatus, Provider};
use visibooks_domain::digest::{
    DigestCompanyAccount, DigestCompanyInput, DigestConnectionInput, DigestFeedAccountInput, DigestTransactionInput,
    StoredDigestItem,
};
use visibooks_domain::notification::DigestFrequency;

use crate::{Tx, new_id};

// ── Persisted digest email record ────────────────────────────────────────────

/// One persisted row in `digest_emails`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DigestEmailRow {
    pub id: Uuid,
    pub person_id: Uuid,
    pub outbox_company_id: Uuid,
    pub frequency: DigestFrequency,
    pub covers_from: DateTime<Utc>,
    pub covers_to: DateTime<Utc>,
    pub items: Vec<StoredDigestItem>,
    pub replies: Vec<Value>,
    pub transaction_count: i32,
    pub question_count: i32,
    pub sent_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input for inserting a new `digest_emails` record.
pub struct NewDigestEmail<'a> {
    pub id: Uuid,
    pub person_id: Uuid,
    pub outbox_company_id: Uuid,
    pub frequency: DigestFrequency,
    pub covers_from: DateTime<Utc>,
    pub covers_to: DateTime<Utc>,
    pub items: &'a [StoredDigestItem],
    pub transaction_count: i32,
    pub question_count: i32,
    pub settings_token_hash: &'a [u8],
    pub reply_token_hash: &'a [u8],
}

/// One opted-in `(company_id, person_id, digest_frequency)` row discovered by
/// the daily digest worker via the narrow `notification_settings_digest_worker_lookup`
/// RLS policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DigestOptInRow {
    pub company_id: Uuid,
    pub person_id: Uuid,
    pub frequency: DigestFrequency,
}

const DIGEST_COLS: &str = "id, person_id, outbox_company_id, frequency, covers_from, covers_to, \
    items, replies, transaction_count, question_count, sent_at, created_at, updated_at";

/// SHA-256 digest of a raw settings or reply token (32 bytes).
pub fn hash_digest_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn digest_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<DigestEmailRow> {
    let raw_freq: &str = r.get("frequency");
    let frequency = DigestFrequency::parse(raw_freq)
        .ok_or_else(|| anyhow::anyhow!("invalid digest_emails.frequency: {raw_freq:?}"))?;
    let items_val: Value = r.get("items");
    let items: Vec<StoredDigestItem> = serde_json::from_value(items_val)?;
    let replies_val: Value = r.get("replies");
    let replies: Vec<Value> = serde_json::from_value(replies_val)?;
    Ok(DigestEmailRow {
        id: r.get("id"),
        person_id: r.get("person_id"),
        outbox_company_id: r.get("outbox_company_id"),
        frequency,
        covers_from: r.get("covers_from"),
        covers_to: r.get("covers_to"),
        items,
        replies,
        transaction_count: r.get("transaction_count"),
        question_count: r.get("question_count"),
        sent_at: r.get("sent_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

async fn set_person_rls(tx: &mut Tx, person_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT set_config('visibooks.current_person_id', $1, true)")
        .bind(person_id.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn clear_person_rls(tx: &mut Tx) {
    let _ = sqlx::query("SELECT set_config('visibooks.current_person_id', '', true)")
        .execute(&mut **tx)
        .await;
}

/// Inserts a new `digest_emails` row scoped to `entry.person_id` under forced RLS.
pub async fn insert_digest_email(
    tx: &mut Tx,
    entry: NewDigestEmail<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<DigestEmailRow> {
    set_person_rls(tx, entry.person_id).await?;
    let items_val = serde_json::to_value(entry.items)?;
    let sql = format!(
        "INSERT INTO digest_emails ( \
             id, person_id, outbox_company_id, frequency, covers_from, covers_to, \
             items, replies, transaction_count, question_count, \
             settings_token_hash, reply_token_hash, sent_at, created_at, updated_at \
         ) VALUES ( \
             $1, $2, $3, $4, $5, $6, \
             $7, '[]'::jsonb, $8, $9, \
             $10, $11, NULL, $12, $12 \
         ) RETURNING {DIGEST_COLS}"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(entry.id)
        .bind(entry.person_id)
        .bind(entry.outbox_company_id)
        .bind(entry.frequency.as_str())
        .bind(entry.covers_from)
        .bind(entry.covers_to)
        .bind(&items_val)
        .bind(entry.transaction_count)
        .bind(entry.question_count)
        .bind(entry.settings_token_hash)
        .bind(entry.reply_token_hash)
        .bind(now)
        .fetch_one(&mut **tx)
        .await;
    clear_person_rls(tx).await;
    digest_from_row(&res?)
}

/// Marks a `digest_emails` row as sent at `sent_at`.
pub async fn mark_digest_sent(
    tx: &mut Tx,
    person_id: Uuid,
    digest_id: Uuid,
    sent_at: DateTime<Utc>,
) -> anyhow::Result<Option<DigestEmailRow>> {
    set_person_rls(tx, person_id).await?;
    let sql = format!(
        "UPDATE digest_emails \
         SET sent_at = $2, updated_at = $2 \
         WHERE id = $1 \
         RETURNING {DIGEST_COLS}"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(digest_id)
        .bind(sent_at)
        .fetch_optional(&mut **tx)
        .await;
    clear_person_rls(tx).await;
    res?.as_ref().map(digest_from_row).transpose()
}

/// Returns the most recently sent digest email for `person_id`, ordered by `covers_to DESC`.
pub async fn last_sent_digest_for_person(tx: &mut Tx, person_id: Uuid) -> anyhow::Result<Option<DigestEmailRow>> {
    set_person_rls(tx, person_id).await?;
    let sql = format!(
        "SELECT {DIGEST_COLS} \
         FROM digest_emails \
         WHERE person_id = $1 AND sent_at IS NOT NULL \
         ORDER BY covers_to DESC, id DESC \
         LIMIT 1"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(person_id)
        .fetch_optional(&mut **tx)
        .await;
    clear_person_rls(tx).await;
    res?.as_ref().map(digest_from_row).transpose()
}

/// Lists all digest emails for `person_id`, newest first.
pub async fn list_digests_for_person(tx: &mut Tx, person_id: Uuid, limit: i64) -> anyhow::Result<Vec<DigestEmailRow>> {
    set_person_rls(tx, person_id).await?;
    let sql = format!(
        "SELECT {DIGEST_COLS} \
         FROM digest_emails \
         WHERE person_id = $1 \
         ORDER BY created_at DESC, id DESC \
         LIMIT $2"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(person_id)
        .bind(limit.clamp(1, 100))
        .fetch_all(&mut **tx)
        .await;
    clear_person_rls(tx).await;
    let rows = res?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(digest_from_row(row)?);
    }
    Ok(out)
}

/// Fetches a digest email by its ID under `person_id`'s forced RLS scope.
pub async fn get_digest_for_person(
    tx: &mut Tx,
    person_id: Uuid,
    digest_id: Uuid,
) -> anyhow::Result<Option<DigestEmailRow>> {
    set_person_rls(tx, person_id).await?;
    let sql = format!("SELECT {DIGEST_COLS} FROM digest_emails WHERE id = $1");
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(digest_id)
        .fetch_optional(&mut **tx)
        .await;
    clear_person_rls(tx).await;
    res?.as_ref().map(digest_from_row).transpose()
}

/// Appends one reply audit entry to `digest_emails.replies` under a `FOR UPDATE`
/// row lock within `person_id`'s forced RLS scope.
pub async fn append_digest_reply(
    tx: &mut Tx,
    person_id: Uuid,
    digest_id: Uuid,
    reply_entry: &Value,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<DigestEmailRow>> {
    set_person_rls(tx, person_id).await?;
    let entry_array = serde_json::json!([reply_entry]);
    let sql = format!(
        "UPDATE digest_emails \
         SET replies = replies || $2::jsonb, \
             updated_at = $3 \
         WHERE id = $1 \
         RETURNING {DIGEST_COLS}"
    );
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(digest_id)
        .bind(&entry_array)
        .bind(now)
        .fetch_optional(&mut **tx)
        .await;
    clear_person_rls(tx).await;
    res?.as_ref().map(digest_from_row).transpose()
}

/// Resolves a raw reply token to its `digest_emails` row using the narrow
/// SELECT-only `digest_emails_reply_token_lookup` RLS policy.
pub async fn find_digest_by_reply_token(tx: &mut Tx, raw_token: &str) -> anyhow::Result<Option<DigestEmailRow>> {
    let trimmed = raw_token.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let hash = hash_digest_token(trimmed);
    let hex_hash = hex::encode(&hash);
    sqlx::query("SELECT set_config('visibooks.digest_reply_token_hash', $1, true)")
        .bind(&hex_hash)
        .execute(&mut **tx)
        .await?;
    let sql = format!("SELECT {DIGEST_COLS} FROM digest_emails WHERE reply_token_hash = $1");
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&hash)
        .fetch_optional(&mut **tx)
        .await;
    let _ = sqlx::query("SELECT set_config('visibooks.digest_reply_token_hash', '', true)")
        .execute(&mut **tx)
        .await;
    res?.as_ref().map(digest_from_row).transpose()
}

/// Resolves a raw settings token to its `digest_emails` row using the narrow
/// SELECT-only `digest_emails_settings_token_lookup` RLS policy.
pub async fn find_digest_by_settings_token(tx: &mut Tx, raw_token: &str) -> anyhow::Result<Option<DigestEmailRow>> {
    let trimmed = raw_token.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let hash = hash_digest_token(trimmed);
    let hex_hash = hex::encode(&hash);
    sqlx::query("SELECT set_config('visibooks.digest_settings_token_hash', $1, true)")
        .bind(&hex_hash)
        .execute(&mut **tx)
        .await?;
    let sql = format!("SELECT {DIGEST_COLS} FROM digest_emails WHERE settings_token_hash = $1");
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&hash)
        .fetch_optional(&mut **tx)
        .await;
    let _ = sqlx::query("SELECT set_config('visibooks.digest_settings_token_hash', '', true)")
        .execute(&mut **tx)
        .await;
    res?.as_ref().map(digest_from_row).transpose()
}

// ── Worker discovery ─────────────────────────────────────────────────────────

/// Lists opted-in `(company_id, person_id, digest_frequency)` rows across
/// companies using the narrow `notification_settings_digest_worker_lookup`
/// SELECT-only RLS policy. Must be called inside `Store::begin_unscoped()`.
pub async fn list_opted_in_digest_settings(tx: &mut Tx) -> anyhow::Result<Vec<DigestOptInRow>> {
    sqlx::query("SELECT set_config('visibooks.digest_worker', '1', true)")
        .execute(&mut **tx)
        .await?;
    let res = sqlx::query(
        "SELECT company_id, person_id, digest_frequency
         FROM notification_settings
         WHERE email_enabled = true
           AND digest_frequency IN ('daily', 'weekly')
         ORDER BY person_id ASC, company_id ASC",
    )
    .fetch_all(&mut **tx)
    .await;
    let _ = sqlx::query("SELECT set_config('visibooks.digest_worker', '', true)")
        .execute(&mut **tx)
        .await;
    let rows = res?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let raw_freq: &str = r.get("digest_frequency");
        let Some(frequency) = DigestFrequency::parse(raw_freq) else {
            continue;
        };
        out.push(DigestOptInRow {
            company_id: r.get("company_id"),
            person_id: r.get("person_id"),
            frequency,
        });
    }
    Ok(out)
}

// ── Company-scoped data loaders (run inside Store::begin(company_id)) ────────

/// Returns true if the scoped company has at least one account in its chart of
/// accounts (matches Rails `WeeklyHealthDigestJob#collect_books_owners`).
pub async fn company_has_accounts(tx: &mut Tx) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM accounts)")
        .fetch_one(&mut **tx)
        .await?;
    Ok(exists)
}

/// Returns true if a `weekly_health` email delivery (`sent` or `skipped`) was
/// already logged for this company on or after `since`.
pub async fn has_weekly_health_delivery_since(tx: &mut Tx, since: DateTime<Utc>) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM notification_deliveries
             WHERE notification_type = 'weekly_health'
               AND channel = 'email'
               AND created_at >= $1
         )",
    )
    .bind(since)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Loads all active accounts in the scoped company for digest reply account matching.
pub async fn list_active_company_accounts(tx: &mut Tx, limit: i64) -> anyhow::Result<Vec<DigestCompanyAccount>> {
    let rows = sqlx::query(
        "SELECT id, number, name, account_type
         FROM accounts
         WHERE active = true
         ORDER BY number ASC, id ASC
         LIMIT $1",
    )
    .bind(limit.clamp(1, 500))
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| DigestCompanyAccount {
            id: r.get("id"),
            number: r.get("number"),
            name: r.get("name"),
            account_type: r.get("account_type"),
        })
        .collect())
}

/// Loads pending categorization guesses from `agent_proposals`
/// (`kind = 'categorization' AND status = 'pending'`) for the scoped company,
/// returning `transaction_id -> (account_id, account_name)` from the latest proposal.
pub async fn load_pending_categorization_guesses(tx: &mut Tx) -> anyhow::Result<HashMap<Uuid, (Uuid, String)>> {
    let rows = sqlx::query(
        "SELECT payload
         FROM agent_proposals
         WHERE kind = 'categorization' AND status = 'pending'
         ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    let mut raw_guesses: HashMap<Uuid, Uuid> = HashMap::new();
    for r in rows {
        let payload: Value = r.get("payload");
        if let Some(items) = payload.get("items").and_then(Value::as_array) {
            for item in items {
                let txn_id = item
                    .get("transaction_id")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok());
                let acct_id = item
                    .get("account_id")
                    .and_then(Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok());
                if let (Some(tid), Some(aid)) = (txn_id, acct_id) {
                    raw_guesses.insert(tid, aid);
                }
            }
        }
    }

    if raw_guesses.is_empty() {
        return Ok(HashMap::new());
    }

    let acct_ids: Vec<Uuid> = raw_guesses.values().copied().collect();
    let acct_rows = sqlx::query("SELECT id, name FROM accounts WHERE id = ANY($1) AND active = true")
        .bind(&acct_ids)
        .fetch_all(&mut **tx)
        .await?;
    let names: HashMap<Uuid, String> = acct_rows.into_iter().map(|r| (r.get("id"), r.get("name"))).collect();

    let mut out = HashMap::new();
    for (tid, aid) in raw_guesses {
        if let Some(name) = names.get(&aid) {
            out.insert(tid, (aid, name.clone()));
        }
    }
    Ok(out)
}

/// Loads counter-account names for a set of journal entry IDs in the scoped
/// company: `journal_entry_id -> Vec<(account_id, account_name)>` ordered by position.
async fn load_journal_line_accounts(
    tx: &mut Tx,
    je_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<(Uuid, String)>>> {
    if je_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT jl.journal_entry_id, jl.account_id, a.name AS account_name
         FROM journal_lines jl
         JOIN accounts a ON a.id = jl.account_id
         WHERE jl.journal_entry_id = ANY($1)
         ORDER BY jl.journal_entry_id ASC, jl.position ASC, jl.id ASC",
    )
    .bind(je_ids)
    .fetch_all(&mut **tx)
    .await?;

    let mut map: HashMap<Uuid, Vec<(Uuid, String)>> = HashMap::new();
    for r in rows {
        map.entry(r.get("journal_entry_id"))
            .or_default()
            .push((r.get("account_id"), r.get("account_name")));
    }
    Ok(map)
}

/// Loads all company-scoped inputs needed by [`visibooks_domain::digest::build_daily_digest`]
/// inside an already-open company-scoped transaction (`Store::begin(company_id)`).
pub async fn load_digest_company_input(
    tx: &mut Tx,
    company_id: Uuid,
    company_name: String,
    ledger_start_date: Option<NaiveDate>,
    since: DateTime<Utc>,
    until_time: DateTime<Utc>,
) -> anyhow::Result<DigestCompanyInput> {
    // 1. Last posted_on per feed_account and per connection
    let feed_max_rows = sqlx::query(
        "SELECT feed_account_id, MAX(posted_on) AS last_posted_on
         FROM imported_transactions
         GROUP BY feed_account_id",
    )
    .fetch_all(&mut **tx)
    .await?;
    let last_by_feed: HashMap<Uuid, Option<NaiveDate>> = feed_max_rows
        .into_iter()
        .map(|r| (r.get("feed_account_id"), r.get("last_posted_on")))
        .collect();

    let conn_max_rows = sqlx::query(
        "SELECT connection_id, MAX(posted_on) AS last_posted_on
         FROM imported_transactions
         GROUP BY connection_id",
    )
    .fetch_all(&mut **tx)
    .await?;
    let last_by_conn: HashMap<Uuid, Option<NaiveDate>> = conn_max_rows
        .into_iter()
        .map(|r| (r.get("connection_id"), r.get("last_posted_on")))
        .collect();

    // 2. Feed accounts joined with connections & GL accounts
    let feed_rows = sqlx::query(
        "SELECT fa.id AS feed_account_id,
                fa.connection_id,
                fa.name AS feed_name,
                fa.account_id AS gl_account_id,
                a.name AS gl_account_name,
                COALESCE(a.active, false) AS gl_account_active,
                c.provider,
                c.status AS connection_status
         FROM feed_accounts fa
         JOIN connections c ON c.id = fa.connection_id
         LEFT JOIN accounts a ON a.id = fa.account_id
         ORDER BY fa.name ASC, fa.id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    let mut mapped_gl_by_conn: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    let mut feed_accounts = Vec::with_capacity(feed_rows.len());
    for r in feed_rows {
        let feed_account_id: Uuid = r.get("feed_account_id");
        let connection_id: Uuid = r.get("connection_id");
        let gl_account_id: Option<Uuid> = r.get("gl_account_id");
        if let Some(aid) = gl_account_id {
            let list = mapped_gl_by_conn.entry(connection_id).or_default();
            if !list.contains(&aid) {
                list.push(aid);
            }
        }
        let raw_provider: &str = r.get("provider");
        let Some(provider) = Provider::parse(raw_provider) else {
            continue;
        };
        let raw_status: &str = r.get("connection_status");
        let Some(connection_status) = ConnectionStatus::parse(raw_status) else {
            continue;
        };
        feed_accounts.push(DigestFeedAccountInput {
            feed_account_id,
            connection_id,
            provider,
            connection_status,
            feed_name: r.get("feed_name"),
            gl_account_id,
            gl_account_name: r.get("gl_account_name"),
            gl_account_active: r.get("gl_account_active"),
            last_posted_on: last_by_feed.get(&feed_account_id).copied().flatten(),
        });
    }

    // 3. Connections
    let conn_rows = sqlx::query(
        "SELECT id, name, provider, status, last_error
         FROM connections
         ORDER BY name ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;
    let mut connections = Vec::with_capacity(conn_rows.len());
    for r in conn_rows {
        let id: Uuid = r.get("id");
        let raw_provider: &str = r.get("provider");
        let Some(provider) = Provider::parse(raw_provider) else {
            continue;
        };
        let raw_status: &str = r.get("status");
        let Some(status) = ConnectionStatus::parse(raw_status) else {
            continue;
        };
        connections.push(DigestConnectionInput {
            id,
            name: r.get("name"),
            provider,
            status,
            last_error: r.get("last_error"),
            last_posted_on: last_by_conn.get(&id).copied().flatten(),
            mapped_gl_account_ids: mapped_gl_by_conn.remove(&id).unwrap_or_default(),
        });
    }

    // 4. Pending categorization guesses
    let guesses = load_pending_categorization_guesses(tx).await?;

    // 5. Pending unbooked rows with created_at < until_time
    let pending_rows_db = sqlx::query(
        "SELECT t.id,
                t.feed_account_id,
                a.name AS feed_gl_account_name,
                t.posted_on,
                t.created_at,
                t.description,
                ct.name AS contact_name,
                t.amount_cents,
                t.currency,
                t.status,
                t.resolution_type,
                t.journal_entry_id
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         LEFT JOIN accounts a ON a.id = fa.account_id
         LEFT JOIN contacts ct ON ct.id = t.contact_id
         WHERE t.status = 'pending'
           AND t.journal_entry_id IS NULL
           AND t.created_at < $1
           AND (t.resolution_type IS NULL OR t.resolution_type <> 'feed_overlap_duplicate')
         ORDER BY t.posted_on ASC, t.id ASC",
    )
    .bind(until_time)
    .fetch_all(&mut **tx)
    .await?;

    let mut unbooked_pending_rows = Vec::with_capacity(pending_rows_db.len());
    for r in pending_rows_db {
        let id: Uuid = r.get("id");
        let raw_status: &str = r.get("status");
        let Some(status) = TransactionStatus::parse(raw_status) else {
            continue;
        };
        let (guess_account_id, guess_account_name) = match guesses.get(&id) {
            Some((aid, name)) => (Some(*aid), Some(name.clone())),
            None => (None, None),
        };
        unbooked_pending_rows.push(DigestTransactionInput {
            id,
            feed_account_id: r.get("feed_account_id"),
            feed_gl_account_name: r.get("feed_gl_account_name"),
            posted_on: r.get("posted_on"),
            created_at: r.get("created_at"),
            description: r.get("description"),
            contact_name: r.get("contact_name"),
            amount_cents: Cents(r.get("amount_cents")),
            currency: r.get("currency"),
            status,
            resolution_type: r.get("resolution_type"),
            journal_entry_id: r.get("journal_entry_id"),
            booked_account_names: Vec::new(),
            guess_account_id,
            guess_account_name,
        });
    }

    // 6. Window transactions (`since <= created_at < until_time`)
    let window_rows_db = sqlx::query(
        "SELECT t.id,
                t.feed_account_id,
                fa.account_id AS feed_gl_account_id,
                a.name AS feed_gl_account_name,
                t.posted_on,
                t.created_at,
                t.description,
                ct.name AS contact_name,
                t.amount_cents,
                t.currency,
                t.status,
                t.resolution_type,
                t.journal_entry_id
         FROM imported_transactions t
         JOIN feed_accounts fa ON fa.id = t.feed_account_id
         LEFT JOIN accounts a ON a.id = fa.account_id
         LEFT JOIN contacts ct ON ct.id = t.contact_id
         WHERE t.created_at >= $1
           AND t.created_at < $2
           AND (t.resolution_type IS NULL OR t.resolution_type <> 'feed_overlap_duplicate')
         ORDER BY t.posted_on ASC, t.id ASC",
    )
    .bind(since)
    .bind(until_time)
    .fetch_all(&mut **tx)
    .await?;

    let je_ids: Vec<Uuid> = window_rows_db
        .iter()
        .filter_map(|r| r.get::<Option<Uuid>, _>("journal_entry_id"))
        .collect();
    let je_accounts = load_journal_line_accounts(tx, &je_ids).await?;

    let mut window_transactions = Vec::with_capacity(window_rows_db.len());
    for r in window_rows_db {
        let id: Uuid = r.get("id");
        let raw_status: &str = r.get("status");
        let Some(status) = TransactionStatus::parse(raw_status) else {
            continue;
        };
        let feed_gl_account_id: Option<Uuid> = r.get("feed_gl_account_id");
        let journal_entry_id: Option<Uuid> = r.get("journal_entry_id");
        let booked_account_names = journal_entry_id
            .and_then(|je_id| je_accounts.get(&je_id))
            .map(|lines| {
                lines
                    .iter()
                    .filter(|(aid, _)| Some(*aid) != feed_gl_account_id)
                    .map(|(_, name)| name.clone())
                    .collect()
            })
            .unwrap_or_default();

        window_transactions.push(DigestTransactionInput {
            id,
            feed_account_id: r.get("feed_account_id"),
            feed_gl_account_name: r.get("feed_gl_account_name"),
            posted_on: r.get("posted_on"),
            created_at: r.get("created_at"),
            description: r.get("description"),
            contact_name: r.get("contact_name"),
            amount_cents: Cents(r.get("amount_cents")),
            currency: r.get("currency"),
            status,
            resolution_type: r.get("resolution_type"),
            journal_entry_id,
            booked_account_names,
            guess_account_id: None,
            guess_account_name: None,
        });
    }

    Ok(DigestCompanyInput {
        company_id,
        company_name,
        ledger_start_date,
        connections,
        feed_accounts,
        unbooked_pending_rows,
        window_transactions,
    })
}

/// Generates a new UUIDv7 for a digest email record.
pub fn new_digest_id() -> Uuid {
    new_id()
}
