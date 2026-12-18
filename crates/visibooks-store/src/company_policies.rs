//! Postgres storage for company insurance policies and policy documents.
//!
//! Every query runs inside a company-scoped [`Tx`] protected by forced
//! row-level security.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::insurance_policy::{
    PaymentFrequency, PolicyDocumentContentType, PolicyDocumentKind, PolicyStatus, PolicyType,
};
use visibooks_domain::search::like_substring_pattern;

use crate::Tx;

const POLICY_SELECT: &str = "SELECT p.id,
         p.policy_type,
         p.status,
         p.carrier_name,
         p.carrier_am_best_rating,
         p.admitted,
         p.surplus_lines_state,
         p.broker_name,
         p.broker_email,
         p.broker_phone,
         p.agency_name,
         p.policy_number,
         p.prior_policy_number,
         p.effective_date,
         p.expiration_date,
         p.annual_premium_cents,
         p.base_premium_cents,
         p.taxes_and_fees_cents,
         p.total_premium_cents,
         p.payment_frequency,
         p.minimum_earned_millipercent,
         p.deductible_cents,
         p.per_occurrence_limit_cents,
         p.aggregate_limit_cents,
         p.limits,
         p.endorsements,
         p.exclusions,
         p.locations,
         p.class_codes,
         p.premium_taxes,
         p.named_insureds,
         p.notes,
         p.charge_pattern,
         p.expense_account_id,
         p.prepaid_account_id,
         p.company_rule_id,
         (SELECT COUNT(*)::bigint FROM company_policy_documents d WHERE d.company_policy_id = p.id) AS documents_count,
         p.created_at,
         p.updated_at
     FROM company_policies p";

const DOCUMENT_COLS: &str = "id, company_policy_id, kind, filename, content_type, file_size_bytes, \
     sha256, blob_key, label, extraction_result, extraction_method, extraction_version, \
     extraction_duration_ms, archived_at, created_at, updated_at";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompanyPolicyRow {
    pub id: Uuid,
    pub policy_type: Option<PolicyType>,
    pub status: PolicyStatus,
    pub carrier_name: Option<String>,
    pub carrier_am_best_rating: Option<String>,
    pub admitted: Option<bool>,
    pub surplus_lines_state: Option<String>,
    pub broker_name: Option<String>,
    pub broker_email: Option<String>,
    pub broker_phone: Option<String>,
    pub agency_name: Option<String>,
    pub policy_number: Option<String>,
    pub prior_policy_number: Option<String>,
    pub effective_date: Option<NaiveDate>,
    pub expiration_date: Option<NaiveDate>,
    pub annual_premium_cents: Option<Cents>,
    pub base_premium_cents: Option<Cents>,
    pub taxes_and_fees_cents: Option<Cents>,
    pub total_premium_cents: Option<Cents>,
    pub payment_frequency: PaymentFrequency,
    pub minimum_earned_millipercent: Option<i32>,
    pub deductible_cents: Option<Cents>,
    pub per_occurrence_limit_cents: Option<Cents>,
    pub aggregate_limit_cents: Option<Cents>,
    pub limits: Value,
    pub endorsements: Value,
    pub exclusions: Value,
    pub locations: Value,
    pub class_codes: Value,
    pub premium_taxes: Value,
    pub named_insureds: Option<String>,
    pub notes: Option<String>,
    pub charge_pattern: Option<String>,
    pub expense_account_id: Option<Uuid>,
    pub prepaid_account_id: Option<Uuid>,
    pub company_rule_id: Option<Uuid>,
    pub documents_count: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewCompanyPolicy<'a> {
    pub id: Uuid,
    pub policy_type: Option<PolicyType>,
    pub status: PolicyStatus,
    pub carrier_name: Option<&'a str>,
    pub carrier_am_best_rating: Option<&'a str>,
    pub admitted: Option<bool>,
    pub surplus_lines_state: Option<&'a str>,
    pub broker_name: Option<&'a str>,
    pub broker_email: Option<&'a str>,
    pub broker_phone: Option<&'a str>,
    pub agency_name: Option<&'a str>,
    pub policy_number: Option<&'a str>,
    pub prior_policy_number: Option<&'a str>,
    pub effective_date: Option<NaiveDate>,
    pub expiration_date: Option<NaiveDate>,
    pub annual_premium_cents: Option<Cents>,
    pub base_premium_cents: Option<Cents>,
    pub taxes_and_fees_cents: Option<Cents>,
    pub total_premium_cents: Option<Cents>,
    pub payment_frequency: PaymentFrequency,
    pub minimum_earned_millipercent: Option<i32>,
    pub deductible_cents: Option<Cents>,
    pub per_occurrence_limit_cents: Option<Cents>,
    pub aggregate_limit_cents: Option<Cents>,
    pub limits: &'a Value,
    pub endorsements: &'a Value,
    pub exclusions: &'a Value,
    pub locations: &'a Value,
    pub class_codes: &'a Value,
    pub premium_taxes: &'a Value,
    pub named_insureds: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub charge_pattern: Option<&'a str>,
    pub expense_account_id: Option<Uuid>,
    pub prepaid_account_id: Option<Uuid>,
    pub company_rule_id: Option<Uuid>,
}

pub struct UpdateCompanyPolicy<'a> {
    pub policy_type: Option<PolicyType>,
    pub carrier_name: Option<&'a str>,
    pub carrier_am_best_rating: Option<&'a str>,
    pub admitted: Option<bool>,
    pub surplus_lines_state: Option<&'a str>,
    pub broker_name: Option<&'a str>,
    pub broker_email: Option<&'a str>,
    pub broker_phone: Option<&'a str>,
    pub agency_name: Option<&'a str>,
    pub policy_number: Option<&'a str>,
    pub prior_policy_number: Option<&'a str>,
    pub effective_date: Option<NaiveDate>,
    pub expiration_date: Option<NaiveDate>,
    pub annual_premium_cents: Option<Cents>,
    pub base_premium_cents: Option<Cents>,
    pub taxes_and_fees_cents: Option<Cents>,
    pub total_premium_cents: Option<Cents>,
    pub payment_frequency: PaymentFrequency,
    pub minimum_earned_millipercent: Option<i32>,
    pub deductible_cents: Option<Cents>,
    pub per_occurrence_limit_cents: Option<Cents>,
    pub aggregate_limit_cents: Option<Cents>,
    pub limits: &'a Value,
    pub endorsements: &'a Value,
    pub exclusions: &'a Value,
    pub locations: &'a Value,
    pub class_codes: &'a Value,
    pub premium_taxes: &'a Value,
    pub named_insureds: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub expense_account_id: Option<Uuid>,
    pub prepaid_account_id: Option<Uuid>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ListPoliciesFilter {
    pub status: Option<PolicyStatus>,
    pub policy_type: Option<PolicyType>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompanyPolicyDocumentRow {
    pub id: Uuid,
    pub company_policy_id: Uuid,
    pub kind: PolicyDocumentKind,
    pub filename: String,
    pub content_type: PolicyDocumentContentType,
    pub file_size_bytes: i64,
    pub sha256: String,
    pub blob_key: String,
    pub label: Option<String>,
    pub extraction_result: Option<Value>,
    pub extraction_method: Option<String>,
    pub extraction_version: Option<i32>,
    pub extraction_duration_ms: Option<i32>,
    pub archived_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewCompanyPolicyDocument<'a> {
    pub id: Uuid,
    pub company_policy_id: Uuid,
    pub kind: PolicyDocumentKind,
    pub filename: &'a str,
    pub content_type: PolicyDocumentContentType,
    pub file_size_bytes: i64,
    pub sha256: &'a str,
    pub blob_key: &'a str,
    pub label: Option<&'a str>,
    pub extraction_result: Option<&'a Value>,
    pub extraction_method: Option<&'a str>,
    pub extraction_version: Option<i32>,
    pub extraction_duration_ms: Option<i32>,
    pub archived_at: Option<DateTime<Utc>>,
}

/// Candidate outflow row from `imported_transactions` on the company's feeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedChargeRow {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    pub amount_cents: Cents,
    pub description: Option<String>,
    pub feed_account_id: Uuid,
    pub status: String,
}

fn policy_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<CompanyPolicyRow> {
    let raw_type: Option<&str> = r.get("policy_type");
    let policy_type = raw_type
        .map(|s| PolicyType::parse(s).ok_or_else(|| anyhow::anyhow!("invalid company_policies.policy_type: {s:?}")))
        .transpose()?;

    let raw_status: &str = r.get("status");
    let status = PolicyStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid company_policies.status: {raw_status:?}"))?;

    let raw_freq: &str = r.get("payment_frequency");
    let payment_frequency = PaymentFrequency::parse(raw_freq)
        .ok_or_else(|| anyhow::anyhow!("invalid company_policies.payment_frequency: {raw_freq:?}"))?;

    Ok(CompanyPolicyRow {
        id: r.get("id"),
        policy_type,
        status,
        carrier_name: r.get("carrier_name"),
        carrier_am_best_rating: r.get("carrier_am_best_rating"),
        admitted: r.get("admitted"),
        surplus_lines_state: r.get("surplus_lines_state"),
        broker_name: r.get("broker_name"),
        broker_email: r.get("broker_email"),
        broker_phone: r.get("broker_phone"),
        agency_name: r.get("agency_name"),
        policy_number: r.get("policy_number"),
        prior_policy_number: r.get("prior_policy_number"),
        effective_date: r.get("effective_date"),
        expiration_date: r.get("expiration_date"),
        annual_premium_cents: r.get::<Option<i64>, _>("annual_premium_cents").map(Cents),
        base_premium_cents: r.get::<Option<i64>, _>("base_premium_cents").map(Cents),
        taxes_and_fees_cents: r.get::<Option<i64>, _>("taxes_and_fees_cents").map(Cents),
        total_premium_cents: r.get::<Option<i64>, _>("total_premium_cents").map(Cents),
        payment_frequency,
        minimum_earned_millipercent: r.get("minimum_earned_millipercent"),
        deductible_cents: r.get::<Option<i64>, _>("deductible_cents").map(Cents),
        per_occurrence_limit_cents: r.get::<Option<i64>, _>("per_occurrence_limit_cents").map(Cents),
        aggregate_limit_cents: r.get::<Option<i64>, _>("aggregate_limit_cents").map(Cents),
        limits: r.get("limits"),
        endorsements: r.get("endorsements"),
        exclusions: r.get("exclusions"),
        locations: r.get("locations"),
        class_codes: r.get("class_codes"),
        premium_taxes: r.get("premium_taxes"),
        named_insureds: r.get("named_insureds"),
        notes: r.get("notes"),
        charge_pattern: r.get("charge_pattern"),
        expense_account_id: r.get("expense_account_id"),
        prepaid_account_id: r.get("prepaid_account_id"),
        company_rule_id: r.get("company_rule_id"),
        documents_count: r.get("documents_count"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn document_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<CompanyPolicyDocumentRow> {
    let raw_kind: &str = r.get("kind");
    let kind = PolicyDocumentKind::parse(raw_kind)
        .ok_or_else(|| anyhow::anyhow!("invalid company_policy_documents.kind: {raw_kind:?}"))?;
    let raw_ct: &str = r.get("content_type");
    let content_type = PolicyDocumentContentType::parse(raw_ct)
        .ok_or_else(|| anyhow::anyhow!("invalid company_policy_documents.content_type: {raw_ct:?}"))?;

    Ok(CompanyPolicyDocumentRow {
        id: r.get("id"),
        company_policy_id: r.get("company_policy_id"),
        kind,
        filename: r.get("filename"),
        content_type,
        file_size_bytes: r.get("file_size_bytes"),
        sha256: r.get("sha256"),
        blob_key: r.get("blob_key"),
        label: r.get("label"),
        extraction_result: r.get("extraction_result"),
        extraction_method: r.get("extraction_method"),
        extraction_version: r.get("extraction_version"),
        extraction_duration_ms: r.get("extraction_duration_ms"),
        archived_at: r.get("archived_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

// ── Policy queries ────────────────────────────────────────────────────────────

pub async fn list(tx: &mut Tx, filter: ListPoliciesFilter) -> anyhow::Result<Vec<CompanyPolicyRow>> {
    let sql = format!(
        "{POLICY_SELECT}
         WHERE ($1::text IS NULL OR p.status = $1)
           AND ($2::text IS NULL OR p.policy_type = $2)
         ORDER BY p.expiration_date ASC NULLS LAST, p.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(PolicyStatus::as_str))
        .bind(filter.policy_type.map(PolicyType::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(policy_from_row).collect()
}

/// Counts active policies expiring within `[today, today + days]`.
pub async fn count_expiring_within(tx: &mut Tx, today: NaiveDate, days: i64) -> anyhow::Result<i64> {
    let end = today + Duration::days(days);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint
         FROM company_policies
         WHERE status = 'active'
           AND expiration_date IS NOT NULL
           AND expiration_date >= $1
           AND expiration_date <= $2",
    )
    .bind(today)
    .bind(end)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CompanyPolicyRow>> {
    let sql = format!("{POLICY_SELECT} WHERE p.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(policy_from_row).transpose()
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CompanyPolicyRow>> {
    let locked: Option<Uuid> = sqlx::query_scalar("SELECT id FROM company_policies WHERE id = $1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(policy_id) = locked else {
        return Ok(None);
    };
    get(tx, policy_id).await
}

pub async fn policy_number_exists(tx: &mut Tx, policy_number: &str, exclude_id: Option<Uuid>) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM company_policies
             WHERE policy_number = $1
               AND ($2::uuid IS NULL OR id <> $2)
         )",
    )
    .bind(policy_number)
    .bind(exclude_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

pub async fn existing_policy_numbers(tx: &mut Tx) -> anyhow::Result<Vec<String>> {
    let nums: Vec<String> = sqlx::query_scalar(
        "SELECT policy_number
         FROM company_policies
         WHERE policy_number IS NOT NULL",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(nums)
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewCompanyPolicy<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanyPolicyRow> {
    create_with_timestamps(tx, company_id, new, now, now).await
}

pub async fn create_with_timestamps(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewCompanyPolicy<'_>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> anyhow::Result<CompanyPolicyRow> {
    sqlx::query(
        "INSERT INTO company_policies (
             id, company_id, policy_type, status,
             carrier_name, carrier_am_best_rating, admitted, surplus_lines_state,
             broker_name, broker_email, broker_phone, agency_name,
             policy_number, prior_policy_number,
             effective_date, expiration_date,
             annual_premium_cents, base_premium_cents, taxes_and_fees_cents, total_premium_cents,
             payment_frequency, minimum_earned_millipercent,
             deductible_cents, per_occurrence_limit_cents, aggregate_limit_cents,
             limits, endorsements, exclusions, locations, class_codes, premium_taxes,
             named_insureds, notes, charge_pattern,
             expense_account_id, prepaid_account_id, company_rule_id,
             created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4,
             $5, $6, $7, $8,
             $9, $10, $11, $12,
             $13, $14,
             $15, $16,
             $17, $18, $19, $20,
             $21, $22,
             $23, $24, $25,
             $26, $27, $28, $29, $30, $31,
             $32, $33, $34,
             $35, $36, $37,
             $38, $39
         )",
    )
    .bind(new.id)
    .bind(company_id)
    .bind(new.policy_type.map(PolicyType::as_str))
    .bind(new.status.as_str())
    .bind(new.carrier_name)
    .bind(new.carrier_am_best_rating)
    .bind(new.admitted)
    .bind(new.surplus_lines_state)
    .bind(new.broker_name)
    .bind(new.broker_email)
    .bind(new.broker_phone)
    .bind(new.agency_name)
    .bind(new.policy_number)
    .bind(new.prior_policy_number)
    .bind(new.effective_date)
    .bind(new.expiration_date)
    .bind(new.annual_premium_cents.map(|c| c.0))
    .bind(new.base_premium_cents.map(|c| c.0))
    .bind(new.taxes_and_fees_cents.map(|c| c.0))
    .bind(new.total_premium_cents.map(|c| c.0))
    .bind(new.payment_frequency.as_str())
    .bind(new.minimum_earned_millipercent)
    .bind(new.deductible_cents.map(|c| c.0))
    .bind(new.per_occurrence_limit_cents.map(|c| c.0))
    .bind(new.aggregate_limit_cents.map(|c| c.0))
    .bind(new.limits)
    .bind(new.endorsements)
    .bind(new.exclusions)
    .bind(new.locations)
    .bind(new.class_codes)
    .bind(new.premium_taxes)
    .bind(new.named_insureds)
    .bind(new.notes)
    .bind(new.charge_pattern)
    .bind(new.expense_account_id)
    .bind(new.prepaid_account_id)
    .bind(new.company_rule_id)
    .bind(created_at)
    .bind(updated_at)
    .execute(&mut **tx)
    .await?;

    get(tx, new.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("inserted company_policy {} disappeared", new.id))
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    patch: UpdateCompanyPolicy<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<CompanyPolicyRow>> {
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE company_policies
         SET policy_type = $2,
             carrier_name = $3,
             carrier_am_best_rating = $4,
             admitted = $5,
             surplus_lines_state = $6,
             broker_name = $7,
             broker_email = $8,
             broker_phone = $9,
             agency_name = $10,
             policy_number = $11,
             prior_policy_number = $12,
             effective_date = $13,
             expiration_date = $14,
             annual_premium_cents = $15,
             base_premium_cents = $16,
             taxes_and_fees_cents = $17,
             total_premium_cents = $18,
             payment_frequency = $19,
             minimum_earned_millipercent = $20,
             deductible_cents = $21,
             per_occurrence_limit_cents = $22,
             aggregate_limit_cents = $23,
             limits = $24,
             endorsements = $25,
             exclusions = $26,
             locations = $27,
             class_codes = $28,
             premium_taxes = $29,
             named_insureds = $30,
             notes = $31,
             expense_account_id = $32,
             prepaid_account_id = $33,
             updated_at = $34
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(patch.policy_type.map(PolicyType::as_str))
    .bind(patch.carrier_name)
    .bind(patch.carrier_am_best_rating)
    .bind(patch.admitted)
    .bind(patch.surplus_lines_state)
    .bind(patch.broker_name)
    .bind(patch.broker_email)
    .bind(patch.broker_phone)
    .bind(patch.agency_name)
    .bind(patch.policy_number)
    .bind(patch.prior_policy_number)
    .bind(patch.effective_date)
    .bind(patch.expiration_date)
    .bind(patch.annual_premium_cents.map(|c| c.0))
    .bind(patch.base_premium_cents.map(|c| c.0))
    .bind(patch.taxes_and_fees_cents.map(|c| c.0))
    .bind(patch.total_premium_cents.map(|c| c.0))
    .bind(patch.payment_frequency.as_str())
    .bind(patch.minimum_earned_millipercent)
    .bind(patch.deductible_cents.map(|c| c.0))
    .bind(patch.per_occurrence_limit_cents.map(|c| c.0))
    .bind(patch.aggregate_limit_cents.map(|c| c.0))
    .bind(patch.limits)
    .bind(patch.endorsements)
    .bind(patch.exclusions)
    .bind(patch.locations)
    .bind(patch.class_codes)
    .bind(patch.premium_taxes)
    .bind(patch.named_insureds)
    .bind(patch.notes)
    .bind(patch.expense_account_id)
    .bind(patch.prepaid_account_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;

    match updated {
        Some(pid) => get(tx, pid).await,
        None => Ok(None),
    }
}

pub async fn set_status(
    tx: &mut Tx,
    id: Uuid,
    status: PolicyStatus,
    notes: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<CompanyPolicyRow>> {
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE company_policies
         SET status = $2,
             notes = $3,
             updated_at = $4
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(notes)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;

    match updated {
        Some(pid) => get(tx, pid).await,
        None => Ok(None),
    }
}

pub async fn update_charge_tracking(
    tx: &mut Tx,
    id: Uuid,
    charge_pattern: &str,
    expense_account_id: Uuid,
    company_rule_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<CompanyPolicyRow>> {
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE company_policies
         SET charge_pattern = $2,
             expense_account_id = $3,
             company_rule_id = $4,
             updated_at = $5
         WHERE id = $1
         RETURNING id",
    )
    .bind(id)
    .bind(charge_pattern)
    .bind(expense_account_id)
    .bind(company_rule_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;

    match updated {
        Some(pid) => get(tx, pid).await,
        None => Ok(None),
    }
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CompanyPolicyRow>> {
    let existing = get(tx, id).await?;
    let Some(row) = existing else {
        return Ok(None);
    };
    sqlx::query("DELETE FROM company_policies WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(Some(row))
}

// ── Document queries ──────────────────────────────────────────────────────────

pub async fn list_documents(tx: &mut Tx, company_policy_id: Uuid) -> anyhow::Result<Vec<CompanyPolicyDocumentRow>> {
    let sql = format!(
        "SELECT {DOCUMENT_COLS}
         FROM company_policy_documents
         WHERE company_policy_id = $1
         ORDER BY created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_policy_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(document_from_row).collect()
}

pub async fn get_document(
    tx: &mut Tx,
    company_policy_id: Uuid,
    id: Uuid,
) -> anyhow::Result<Option<CompanyPolicyDocumentRow>> {
    let sql = format!(
        "SELECT {DOCUMENT_COLS}
         FROM company_policy_documents
         WHERE company_policy_id = $1 AND id = $2"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_policy_id)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(document_from_row).transpose()
}

pub async fn find_document_by_sha256(
    tx: &mut Tx,
    company_policy_id: Uuid,
    sha256: &str,
) -> anyhow::Result<Option<CompanyPolicyDocumentRow>> {
    let sql = format!(
        "SELECT {DOCUMENT_COLS}
         FROM company_policy_documents
         WHERE company_policy_id = $1 AND sha256 = $2"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_policy_id)
        .bind(sha256)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(document_from_row).transpose()
}

pub async fn count_documents_by_blob_key(tx: &mut Tx, blob_key: &str) -> anyhow::Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint
         FROM company_policy_documents
         WHERE blob_key = $1",
    )
    .bind(blob_key)
    .fetch_one(&mut **tx)
    .await?;
    Ok(count)
}

pub async fn create_document(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewCompanyPolicyDocument<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanyPolicyDocumentRow> {
    create_document_with_timestamps(tx, company_id, new, now, now).await
}

pub async fn create_document_with_timestamps(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewCompanyPolicyDocument<'_>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> anyhow::Result<CompanyPolicyDocumentRow> {
    let sql = format!(
        "INSERT INTO company_policy_documents (
             id, company_id, company_policy_id, kind, filename, content_type,
             file_size_bytes, sha256, blob_key, label,
             extraction_result, extraction_method, extraction_version,
             extraction_duration_ms, archived_at, created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6,
             $7, $8, $9, $10,
             $11, $12, $13,
             $14, $15, $16, $17
         )
         RETURNING {DOCUMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new.id)
        .bind(company_id)
        .bind(new.company_policy_id)
        .bind(new.kind.as_str())
        .bind(new.filename)
        .bind(new.content_type.as_str())
        .bind(new.file_size_bytes)
        .bind(new.sha256)
        .bind(new.blob_key)
        .bind(new.label)
        .bind(new.extraction_result)
        .bind(new.extraction_method)
        .bind(new.extraction_version)
        .bind(new.extraction_duration_ms)
        .bind(new.archived_at)
        .bind(created_at)
        .bind(updated_at)
        .fetch_one(&mut **tx)
        .await?;
    document_from_row(&row)
}

pub async fn delete_document(
    tx: &mut Tx,
    company_policy_id: Uuid,
    id: Uuid,
) -> anyhow::Result<Option<CompanyPolicyDocumentRow>> {
    let sql = format!(
        "DELETE FROM company_policy_documents
         WHERE company_policy_id = $1 AND id = $2
         RETURNING {DOCUMENT_COLS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_policy_id)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(document_from_row).transpose()
}

// ── Linked rules & installment candidates ─────────────────────────────────────

/// Finds the oldest active `categorize` rule whose `description_pattern` matches
/// `charge_pattern` case-insensitively (matching Rails `LinkedRules#company_rule`).
pub async fn find_linked_company_rule_id(tx: &mut Tx, charge_pattern: &str) -> anyhow::Result<Option<Uuid>> {
    let id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id
         FROM categorization_rules
         WHERE active = true
           AND rule_action = 'categorize'
           AND LOWER(description_pattern) = LOWER($1)
         ORDER BY created_at ASC, id ASC
         LIMIT 1",
    )
    .bind(charge_pattern)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(id)
}

/// Finds non-ignored outflow transactions on this company's feeds matching
/// `charge_pattern` (case-insensitive substring) within `[start_date, end_date]`.
pub async fn find_company_charge_candidates(
    tx: &mut Tx,
    charge_pattern: &str,
    start_date: NaiveDate,
    end_date: NaiveDate,
) -> anyhow::Result<Vec<MatchedChargeRow>> {
    let like_pat = like_substring_pattern(&charge_pattern.to_lowercase());
    let rows = sqlx::query(
        "SELECT id, posted_on, amount_cents, description, feed_account_id, status
         FROM imported_transactions
         WHERE status <> 'ignored'
           AND amount_cents < 0
           AND description IS NOT NULL
           AND LOWER(description) LIKE $1 ESCAPE '\\'
           AND posted_on >= $2
           AND posted_on <= $3
         ORDER BY posted_on ASC, id ASC",
    )
    .bind(&like_pat)
    .bind(start_date)
    .bind(end_date)
    .fetch_all(&mut **tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| MatchedChargeRow {
            id: r.get("id"),
            posted_on: r.get("posted_on"),
            amount_cents: Cents(r.get("amount_cents")),
            description: r.get("description"),
            feed_account_id: r.get("feed_account_id"),
            status: r.get("status"),
        })
        .collect())
}
