//! Storage loader for 30-day receipt coverage and missing-receipt exceptions (issue #107).
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use chrono::NaiveDate;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::receipt_coverage::{
    ExclusionMatcher, ReceiptCoverageCandidate, ReceiptCoverageReport, evaluate_receipt_coverage, window_start_date,
};

use crate::{Tx, settings};

/// Loads all non-ignored negative imported transactions within the inclusive
/// window `[window_start_date(as_of, window_days), as_of]`, along with the
/// count of attachments linked directly to each transaction.
pub async fn load_candidates(
    tx: &mut Tx,
    as_of: NaiveDate,
    window_days: i64,
) -> anyhow::Result<Vec<ReceiptCoverageCandidate>> {
    let start_date = window_start_date(as_of, window_days);
    let rows = sqlx::query(
        "SELECT t.id,
                t.posted_on,
                t.description,
                t.memo,
                t.amount_cents,
                t.status,
                COUNT(a.id)::bigint AS attachment_count
         FROM imported_transactions t
         LEFT JOIN attachments a
           ON a.company_id = t.company_id
          AND a.record_type = 'imported_transaction'
          AND a.record_id = t.id
         WHERE t.status <> 'ignored'
           AND t.amount_cents < 0
           AND t.posted_on >= $1
           AND t.posted_on <= $2
         GROUP BY t.id, t.posted_on, t.description, t.memo, t.amount_cents, t.status
         ORDER BY t.posted_on DESC, t.id DESC",
    )
    .bind(start_date)
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let raw_status: &str = row.get("status");
        let status = TransactionStatus::parse(raw_status)
            .ok_or_else(|| anyhow::anyhow!("invalid imported_transactions.status in database: {raw_status:?}"))?;
        out.push(ReceiptCoverageCandidate {
            id: row.get("id"),
            posted_on: row.get("posted_on"),
            description: row.get("description"),
            memo: row.get("memo"),
            amount_cents: Cents(row.get("amount_cents")),
            status,
            attachment_count: row.get("attachment_count"),
        });
    }
    Ok(out)
}

/// Evaluates receipt backup coverage and missing-receipt exceptions for one
/// company as of `as_of`, honoring any per-company exclusion pattern override
/// configured in `company_settings`.
pub async fn evaluate_for_company(
    tx: &mut Tx,
    company_id: Uuid,
    as_of: NaiveDate,
    window_days: i64,
) -> anyhow::Result<ReceiptCoverageReport> {
    let company_settings = settings::get_or_default(tx, company_id).await?;
    let matcher =
        ExclusionMatcher::from_company_setting(company_settings.receipt_coverage_exclusion_patterns.as_deref())?;
    let candidates = load_candidates(tx, as_of, window_days).await?;
    Ok(evaluate_receipt_coverage(&candidates, as_of, window_days, &matcher))
}
