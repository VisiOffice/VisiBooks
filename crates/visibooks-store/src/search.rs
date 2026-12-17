//! Global search across company-scoped ledger records.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security, and binds the escaped `ILIKE` pattern as a parameter
//! with `ESCAPE '\'`. Each record type is one small query function so future
//! phases (contacts, invoices, bills) can extend search cleanly.

use chrono::NaiveDate;
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::search::{
    AmountSearch, JOURNAL_MEMO_MAX_CHARS, MAX_LIMIT_PER_TYPE, SearchResult, SearchResultType, SearchResults,
    format_account_label, format_bank_transaction_label, format_bank_transaction_sublabel, format_invoice_label,
    is_searchable, like_substring_pattern, parse_amount_query, truncate_label,
};

use crate::Tx;

/// Runs global search across every searchable record type for the current
/// company, capping each type independently at `limit_per_type`.
pub async fn query_all(tx: &mut Tx, trimmed_query: &str, limit_per_type: i64) -> Result<SearchResults, sqlx::Error> {
    if !is_searchable(trimmed_query) {
        return Ok(SearchResults::default());
    }
    let limit = limit_per_type.clamp(1, MAX_LIMIT_PER_TYPE);
    let pattern = like_substring_pattern(trimmed_query);
    let amount = parse_amount_query(trimmed_query);

    Ok(SearchResults {
        contacts: search_contacts(tx, &pattern, limit).await?,
        accounts: search_accounts(tx, &pattern, limit).await?,
        invoices: search_invoices(tx, &pattern, limit).await?,
        journal_entries: search_journal_entries(tx, &pattern, limit).await?,
        bank_transactions: search_bank_transactions(tx, &pattern, amount, limit).await?,
        segments: search_segments(tx, &pattern, limit).await?,
        segment_types: search_segment_types(tx, &pattern, limit).await?,
        periods: search_periods(tx, &pattern, limit).await?,
    })
}

async fn search_accounts(tx: &mut Tx, pattern: &str, limit: i64) -> Result<Vec<SearchResult>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT id, number, name, account_type
           FROM accounts
           WHERE number ILIKE $1 ESCAPE '\' OR name ILIKE $1 ESCAPE '\'
           ORDER BY number ASC, id ASC
           LIMIT $2"#,
    )
    .bind(pattern)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let number: String = r.get("number");
            let name: String = r.get("name");
            SearchResult {
                kind: SearchResultType::Account,
                id: r.get("id"),
                label: format_account_label(&number, &name),
                sublabel: Some(r.get("account_type")),
            }
        })
        .collect())
}

async fn search_journal_entries(tx: &mut Tx, pattern: &str, limit: i64) -> Result<Vec<SearchResult>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT id, memo, entry_date
           FROM journal_entries
           WHERE memo ILIKE $1 ESCAPE '\'
           ORDER BY entry_date DESC, created_at DESC, id DESC
           LIMIT $2"#,
    )
    .bind(pattern)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let memo: String = r.get::<Option<String>, _>("memo").unwrap_or_default();
            let entry_date: NaiveDate = r.get("entry_date");
            SearchResult {
                kind: SearchResultType::JournalEntry,
                id: r.get("id"),
                label: truncate_label(&memo, JOURNAL_MEMO_MAX_CHARS),
                sublabel: Some(entry_date.to_string()),
            }
        })
        .collect())
}

async fn search_segments(tx: &mut Tx, pattern: &str, limit: i64) -> Result<Vec<SearchResult>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT s.id, s.name, st.name AS segment_type_name
           FROM segments s
           JOIN segment_types st ON st.id = s.segment_type_id
           WHERE s.name ILIKE $1 ESCAPE '\'
           ORDER BY s.name ASC, s.id ASC
           LIMIT $2"#,
    )
    .bind(pattern)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| SearchResult {
            kind: SearchResultType::Segment,
            id: r.get("id"),
            label: r.get("name"),
            sublabel: Some(r.get("segment_type_name")),
        })
        .collect())
}

async fn search_segment_types(tx: &mut Tx, pattern: &str, limit: i64) -> Result<Vec<SearchResult>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT id, name, code
           FROM segment_types
           WHERE name ILIKE $1 ESCAPE '\'
           ORDER BY position ASC, name ASC, id ASC
           LIMIT $2"#,
    )
    .bind(pattern)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| SearchResult {
            kind: SearchResultType::SegmentType,
            id: r.get("id"),
            label: r.get("name"),
            sublabel: Some(r.get("code")),
        })
        .collect())
}

async fn search_periods(tx: &mut Tx, pattern: &str, limit: i64) -> Result<Vec<SearchResult>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT id, name, status
           FROM periods
           WHERE name ILIKE $1 ESCAPE '\'
           ORDER BY start_date DESC, id DESC
           LIMIT $2"#,
    )
    .bind(pattern)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| SearchResult {
            kind: SearchResultType::Period,
            id: r.get("id"),
            label: r.get("name"),
            sublabel: Some(r.get("status")),
        })
        .collect())
}

async fn search_contacts(tx: &mut Tx, pattern: &str, limit: i64) -> Result<Vec<SearchResult>, sqlx::Error> {
    // Deliberately matches only `name` and `email` — never `tax_id`.
    let rows = sqlx::query(
        r#"SELECT id, name, contact_type
           FROM contacts
           WHERE name ILIKE $1 ESCAPE '\' OR email ILIKE $1 ESCAPE '\'
           ORDER BY lower(name) ASC, name ASC, id ASC
           LIMIT $2"#,
    )
    .bind(pattern)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| SearchResult {
            kind: SearchResultType::Contact,
            id: r.get("id"),
            label: r.get("name"),
            sublabel: Some(r.get("contact_type")),
        })
        .collect())
}

async fn search_bank_transactions(
    tx: &mut Tx,
    pattern: &str,
    amount: Option<AmountSearch>,
    limit: i64,
) -> Result<Vec<SearchResult>, sqlx::Error> {
    let (amount_a, amount_b) = match amount {
        Some(a) => {
            let (first, second) = a.match_cents();
            (Some(first), second)
        }
        None => (None, None),
    };
    let rows = sqlx::query(
        r#"SELECT id, posted_on, description, memo, amount_cents
           FROM imported_transactions
           WHERE description ILIKE $1 ESCAPE '\'
              OR memo ILIKE $1 ESCAPE '\'
              OR ($2::bigint IS NOT NULL AND amount_cents = $2)
              OR ($3::bigint IS NOT NULL AND amount_cents = $3)
           ORDER BY posted_on DESC, created_at DESC, id DESC
           LIMIT $4"#,
    )
    .bind(pattern)
    .bind(amount_a)
    .bind(amount_b)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let posted_on: NaiveDate = r.get("posted_on");
            let description: Option<String> = r.get("description");
            let memo: Option<String> = r.get("memo");
            let amount = Cents(r.get("amount_cents"));
            SearchResult {
                kind: SearchResultType::BankTransaction,
                id: r.get("id"),
                label: format_bank_transaction_label(description.as_deref(), memo.as_deref(), amount),
                sublabel: Some(format_bank_transaction_sublabel(posted_on, amount)),
            }
        })
        .collect())
}

async fn search_invoices(tx: &mut Tx, pattern: &str, limit: i64) -> Result<Vec<SearchResult>, sqlx::Error> {
    let rows = sqlx::query(
        r#"SELECT i.id, i.invoice_number, c.name AS contact_name
           FROM invoices i
           JOIN contacts c ON c.id = i.contact_id
           WHERE i.invoice_number ILIKE $1 ESCAPE '\'
              OR i.notes ILIKE $1 ESCAPE '\'
              OR c.name ILIKE $1 ESCAPE '\'
           ORDER BY i.issue_date DESC, i.created_at DESC, i.id DESC
           LIMIT $2"#,
    )
    .bind(pattern)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let invoice_number: Option<String> = r.get("invoice_number");
            SearchResult {
                kind: SearchResultType::Invoice,
                id: r.get("id"),
                label: format_invoice_label(invoice_number.as_deref()),
                sublabel: Some(r.get("contact_name")),
            }
        })
        .collect())
}
