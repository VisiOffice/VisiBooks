use std::collections::HashSet;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::insurance_policy::{
    self as domain, ChargeTrackingSummary, DOWNLOAD_URL_TTL_SECS, EXPIRING_SOON_DAYS, InstallmentCandidate,
    InstallmentPaymentState, InstallmentPolicyInput, InstallmentReport, InstallmentSource, MAX_LONG_TEXT_CHARS,
    MAX_POLICY_DOCUMENT_BASE64_LEN, MAX_TEXT_CHARS, PaymentFrequency, PolicyDocumentContentType, PolicyDocumentKind,
    PolicyError, PolicyStatus, PolicyType,
};
use visibooks_domain::permissions::{self, Permission};
use visibooks_domain::rule::RuleAction;
use visibooks_store::company_policies::{
    self, CompanyPolicyDocumentRow, CompanyPolicyRow, ListPoliciesFilter, NewCompanyPolicy, NewCompanyPolicyDocument,
    UpdateCompanyPolicy,
};
use visibooks_store::rules::{self, CategorizationRuleRow};
use visibooks_store::{accounts, new_id};

use super::rule as rule_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::storage::SignedDownloadRequest;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "insurance_policy.list" => list(cx, parse(input)?).await,
        "insurance_policy.get" => get(cx, parse(input)?).await,
        "insurance_policy.create" => create(cx, parse(input)?).await,
        "insurance_policy.update" => update(cx, parse(input)?).await,
        "insurance_policy.delete" => delete(cx, parse(input)?).await,
        "insurance_policy.activate" => activate(cx, parse(input)?).await,
        "insurance_policy.cancel" => cancel(cx, parse(input)?).await,
        "insurance_policy.renew" => renew(cx, parse(input)?).await,
        "insurance_policy.import" => import_pdf(cx, parse(input)?).await,
        "insurance_policy.document_upload" => document_upload(cx, parse(input)?).await,
        "insurance_policy.document_list" => document_list(cx, parse(input)?).await,
        "insurance_policy.document_download" => document_download(cx, parse(input)?).await,
        "insurance_policy.document_delete" => document_delete(cx, parse(input)?).await,
        "insurance_policy.track_charges" => track_charges(cx, parse(input)?).await,
        "insurance_policy.installments" => installments(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn policy_err(e: PolicyError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

/// Distinguishes an omitted JSON field (`None`) from an explicit `null`
/// (`Some(None)`) or value (`Some(Some(v))`).
fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn validate_json_array(field: &'static str, v: &Value) -> Result<(), CommandError> {
    if !v.is_array() {
        return Err(CommandError::Invalid(format!("{field} must be a JSON array")));
    }
    Ok(())
}

async fn validate_account_ref(
    cx: &mut Cx<'_>,
    field: &'static str,
    account_id: Option<Uuid>,
) -> Result<(), CommandError> {
    let Some(id) = account_id else {
        return Ok(());
    };
    let Some(acct) = accounts::get_by_id(&mut cx.tx, id).await? else {
        return Err(CommandError::refused(
            "account_not_found",
            format!("{field} {id} was not found in this company's chart"),
        ));
    };
    if !acct.active {
        return Err(CommandError::refused(
            "account_inactive",
            format!("{field} {} ({}) is inactive", acct.number, acct.name),
        ));
    }
    Ok(())
}

// ── Serialization & helpers ───────────────────────────────────────────────────

#[derive(Serialize)]
struct SerializedRuleSummary {
    id: Uuid,
    name: String,
    active: bool,
    auto_apply: bool,
    rule_action: RuleAction,
    applied_count: i32,
}

fn serialize_rule_summary(rule: CategorizationRuleRow) -> SerializedRuleSummary {
    SerializedRuleSummary {
        id: rule.id,
        name: rule.name,
        active: rule.active,
        auto_apply: rule.auto_apply,
        rule_action: rule.rule_action,
        applied_count: rule.applied_count,
    }
}

#[derive(Serialize)]
struct SerializedDocument {
    id: Uuid,
    company_policy_id: Uuid,
    kind: PolicyDocumentKind,
    filename: String,
    content_type: PolicyDocumentContentType,
    file_size_bytes: i64,
    sha256: String,
    label: Option<String>,
    extraction_result: Option<Value>,
    extraction_method: Option<String>,
    extraction_version: Option<i32>,
    extraction_duration_ms: Option<i32>,
    archived_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn serialize_document(doc: CompanyPolicyDocumentRow) -> SerializedDocument {
    SerializedDocument {
        id: doc.id,
        company_policy_id: doc.company_policy_id,
        kind: doc.kind,
        filename: doc.filename,
        content_type: doc.content_type,
        file_size_bytes: doc.file_size_bytes,
        sha256: doc.sha256,
        label: doc.label,
        extraction_result: doc.extraction_result,
        extraction_method: doc.extraction_method,
        extraction_version: doc.extraction_version,
        extraction_duration_ms: doc.extraction_duration_ms,
        archived_at: doc.archived_at,
        created_at: doc.created_at,
        updated_at: doc.updated_at,
    }
}

#[derive(Serialize)]
struct SerializedPolicyListItem {
    id: Uuid,
    policy_type: Option<PolicyType>,
    status: PolicyStatus,
    carrier_name: Option<String>,
    carrier_am_best_rating: Option<String>,
    admitted: Option<bool>,
    broker_name: Option<String>,
    agency_name: Option<String>,
    policy_number: Option<String>,
    prior_policy_number: Option<String>,
    effective_date: Option<NaiveDate>,
    expiration_date: Option<NaiveDate>,
    annual_premium_cents: Option<i64>,
    total_premium_cents: Option<i64>,
    payment_frequency: PaymentFrequency,
    deductible_cents: Option<i64>,
    per_occurrence_limit_cents: Option<i64>,
    aggregate_limit_cents: Option<i64>,
    days_until_expiration: Option<i64>,
    documents_count: i64,
    charge_pattern: Option<String>,
    charge_tracking: Option<ChargeTrackingSummary>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn serialize_policy_list_item(
    policy: &CompanyPolicyRow,
    today: NaiveDate,
    charge_tracking: Option<ChargeTrackingSummary>,
) -> SerializedPolicyListItem {
    SerializedPolicyListItem {
        id: policy.id,
        policy_type: policy.policy_type,
        status: policy.status,
        carrier_name: policy.carrier_name.clone(),
        carrier_am_best_rating: policy.carrier_am_best_rating.clone(),
        admitted: policy.admitted,
        broker_name: policy.broker_name.clone(),
        agency_name: policy.agency_name.clone(),
        policy_number: policy.policy_number.clone(),
        prior_policy_number: policy.prior_policy_number.clone(),
        effective_date: policy.effective_date,
        expiration_date: policy.expiration_date,
        annual_premium_cents: policy.annual_premium_cents.map(|c| c.0),
        total_premium_cents: policy.total_premium_cents.map(|c| c.0),
        payment_frequency: policy.payment_frequency,
        deductible_cents: policy.deductible_cents.map(|c| c.0),
        per_occurrence_limit_cents: policy.per_occurrence_limit_cents.map(|c| c.0),
        aggregate_limit_cents: policy.aggregate_limit_cents.map(|c| c.0),
        days_until_expiration: domain::days_until_expiration(policy.expiration_date, today),
        documents_count: policy.documents_count,
        charge_pattern: policy.charge_pattern.clone(),
        charge_tracking,
        created_at: policy.created_at,
        updated_at: policy.updated_at,
    }
}

#[derive(Serialize)]
struct SerializedPolicyDetail {
    id: Uuid,
    policy_type: Option<PolicyType>,
    status: PolicyStatus,
    carrier_name: Option<String>,
    carrier_am_best_rating: Option<String>,
    admitted: Option<bool>,
    surplus_lines_state: Option<String>,
    broker_name: Option<String>,
    broker_email: Option<String>,
    broker_phone: Option<String>,
    agency_name: Option<String>,
    policy_number: Option<String>,
    prior_policy_number: Option<String>,
    effective_date: Option<NaiveDate>,
    expiration_date: Option<NaiveDate>,
    annual_premium_cents: Option<i64>,
    base_premium_cents: Option<i64>,
    taxes_and_fees_cents: Option<i64>,
    total_premium_cents: Option<i64>,
    payment_frequency: PaymentFrequency,
    premium_per_period_cents: Option<i64>,
    minimum_earned_millipercent: Option<i32>,
    deductible_cents: Option<i64>,
    per_occurrence_limit_cents: Option<i64>,
    aggregate_limit_cents: Option<i64>,
    limits: Value,
    endorsements: Value,
    endorsement_form_numbers: Vec<String>,
    additional_insured: bool,
    waiver_of_subrogation: bool,
    exclusions: Value,
    locations: Value,
    class_codes: Value,
    premium_taxes: Value,
    named_insureds: Option<String>,
    notes: Option<String>,
    expense_account_id: Option<Uuid>,
    prepaid_account_id: Option<Uuid>,
    charge_pattern: Option<String>,
    days_until_expiration: Option<i64>,
    documents_count: i64,
    charge_tracking: InstallmentReport,
    company_rule: Option<SerializedRuleSummary>,
    personal_rule: Option<SerializedRuleSummary>,
    documents: Vec<SerializedDocument>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

async fn compute_policy_installments(
    cx: &mut Cx<'_>,
    policy: &CompanyPolicyRow,
) -> Result<InstallmentReport, CommandError> {
    let input = InstallmentPolicyInput {
        charge_pattern: policy.charge_pattern.as_deref(),
        effective_date: policy.effective_date,
        expiration_date: policy.expiration_date,
        annual_premium_cents: policy.annual_premium_cents,
        total_premium_cents: policy.total_premium_cents,
        payment_frequency: policy.payment_frequency,
    };

    let Some(pattern) = input.charge_pattern.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(InstallmentReport::off());
    };
    let (Some(effective_date), Some(expiration_date)) = (input.effective_date, input.expiration_date) else {
        return Ok(InstallmentReport::off());
    };

    let (start, end) = domain::installment_search_window(effective_date, expiration_date);
    let company_rows = company_policies::find_company_charge_candidates(&mut cx.tx, pattern, start, end).await?;

    let candidates: Vec<InstallmentCandidate> = company_rows
        .into_iter()
        .map(|row| InstallmentCandidate {
            id: row.id,
            posted_on: row.posted_on,
            amount_cents: Cents(-row.amount_cents.0),
            description: row.description,
            feed_account_id: row.feed_account_id,
            source: InstallmentSource::CompanyFeed,
            state: if row.status == "pending" {
                InstallmentPaymentState::InCompanyInbox
            } else {
                InstallmentPaymentState::Recorded
            },
        })
        .collect();

    // SEAM(#61): When the owner/personal ledger (#61) lands, also include:
    //   1. Personal-card outflows already assigned/allocated to this company
    //      (`state = Assigned`, `source = PersonalCard`), regardless of owner.
    //   2. Unassigned personal-card outflows belonging to the requesting viewer
    //      (`Actor::Person { person_id }`, `state = Unassigned` or
    //      `AssignedElsewhere`, `source = PersonalCard`).
    // Privacy invariant: NEVER query or return another person's unassigned
    // personal-ledger rows, and agents have no personal ledger to read.

    Ok(domain::compute_installments(&input, &candidates, cx.now.date_naive()))
}

async fn resolve_linked_company_rule(
    cx: &mut Cx<'_>,
    policy: &CompanyPolicyRow,
) -> Result<Option<CategorizationRuleRow>, CommandError> {
    if let Some(rule_id) = policy.company_rule_id {
        return Ok(rules::get(&mut cx.tx, rule_id).await?);
    }
    let Some(pattern) = policy
        .charge_pattern
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let Some(rule_id) = company_policies::find_linked_company_rule_id(&mut cx.tx, pattern).await? else {
        return Ok(None);
    };
    Ok(rules::get(&mut cx.tx, rule_id).await?)
}

async fn serialize_policy_detail(
    cx: &mut Cx<'_>,
    policy: &CompanyPolicyRow,
) -> Result<SerializedPolicyDetail, CommandError> {
    let today = cx.now.date_naive();
    let charge_tracking = compute_policy_installments(cx, policy).await?;
    let company_rule = resolve_linked_company_rule(cx, policy)
        .await?
        .map(serialize_rule_summary);
    // SEAM(#61): When the owner/personal ledger (#61) lands, resolve the
    // requesting viewer's own linked `assign` rule (`policy.personal_rule_id`
    // if owned by the viewer, else an active `assign` rule on the viewer's
    // personal ledger targeting this company with matching `description_pattern`).
    let personal_rule = None;
    let documents: Vec<SerializedDocument> = company_policies::list_documents(&mut cx.tx, policy.id)
        .await?
        .into_iter()
        .map(serialize_document)
        .collect();

    Ok(SerializedPolicyDetail {
        id: policy.id,
        policy_type: policy.policy_type,
        status: policy.status,
        carrier_name: policy.carrier_name.clone(),
        carrier_am_best_rating: policy.carrier_am_best_rating.clone(),
        admitted: policy.admitted,
        surplus_lines_state: policy.surplus_lines_state.clone(),
        broker_name: policy.broker_name.clone(),
        broker_email: policy.broker_email.clone(),
        broker_phone: policy.broker_phone.clone(),
        agency_name: policy.agency_name.clone(),
        policy_number: policy.policy_number.clone(),
        prior_policy_number: policy.prior_policy_number.clone(),
        effective_date: policy.effective_date,
        expiration_date: policy.expiration_date,
        annual_premium_cents: policy.annual_premium_cents.map(|c| c.0),
        base_premium_cents: policy.base_premium_cents.map(|c| c.0),
        taxes_and_fees_cents: policy.taxes_and_fees_cents.map(|c| c.0),
        total_premium_cents: policy.total_premium_cents.map(|c| c.0),
        payment_frequency: policy.payment_frequency,
        premium_per_period_cents: domain::premium_per_period_cents(
            policy.annual_premium_cents,
            policy.total_premium_cents,
            policy.payment_frequency,
        )
        .map(|c| c.0),
        minimum_earned_millipercent: policy.minimum_earned_millipercent,
        deductible_cents: policy.deductible_cents.map(|c| c.0),
        per_occurrence_limit_cents: policy.per_occurrence_limit_cents.map(|c| c.0),
        aggregate_limit_cents: policy.aggregate_limit_cents.map(|c| c.0),
        limits: policy.limits.clone(),
        endorsements: policy.endorsements.clone(),
        endorsement_form_numbers: domain::endorsement_form_numbers(&policy.endorsements),
        additional_insured: domain::has_additional_insured(&policy.endorsements),
        waiver_of_subrogation: domain::has_waiver_of_subrogation(&policy.endorsements),
        exclusions: policy.exclusions.clone(),
        locations: policy.locations.clone(),
        class_codes: policy.class_codes.clone(),
        premium_taxes: policy.premium_taxes.clone(),
        named_insureds: policy.named_insureds.clone(),
        notes: policy.notes.clone(),
        expense_account_id: policy.expense_account_id,
        prepaid_account_id: policy.prepaid_account_id,
        charge_pattern: policy.charge_pattern.clone(),
        days_until_expiration: domain::days_until_expiration(policy.expiration_date, today),
        documents_count: documents.len() as i64,
        charge_tracking,
        company_rule,
        personal_rule,
        documents,
        created_at: policy.created_at,
        updated_at: policy.updated_at,
    })
}

// ── insurance_policy.list ─────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<PolicyStatus>,
    policy_type: Option<PolicyType>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let today = cx.now.date_naive();
    let rows = company_policies::list(
        &mut cx.tx,
        ListPoliciesFilter {
            status: input.status,
            policy_type: input.policy_type,
        },
    )
    .await?;

    let mut total_annual_premium_cents: i64 = 0;
    let mut active_count: usize = 0;
    let mut serialized = Vec::with_capacity(rows.len());

    for row in &rows {
        if row.status == PolicyStatus::Active {
            active_count += 1;
            total_annual_premium_cents += row.annual_premium_cents.map_or(0, |c| c.0);
        }
        let summary = if row.charge_pattern.is_some() {
            compute_policy_installments(cx, row).await?.summary()
        } else {
            None
        };
        serialized.push(serialize_policy_list_item(row, today, summary));
    }

    let expiring_soon_count = company_policies::count_expiring_within(&mut cx.tx, today, EXPIRING_SOON_DAYS).await?;

    Ok(json!({
        "company_policies": serialized,
        "summary": {
            "total_annual_premium_cents": total_annual_premium_cents,
            "active_count": active_count,
            "expiring_soon_count": expiring_soon_count,
        }
    }))
}

// ── insurance_policy.get ──────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let policy = company_policies::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;
    let detail = serialize_policy_detail(cx, &policy).await?;
    Ok(json!({ "company_policy": detail }))
}

// ── insurance_policy.create ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    policy_type: Option<PolicyType>,
    status: Option<PolicyStatus>,
    carrier_name: Option<String>,
    carrier_am_best_rating: Option<String>,
    admitted: Option<bool>,
    surplus_lines_state: Option<String>,
    broker_name: Option<String>,
    broker_email: Option<String>,
    broker_phone: Option<String>,
    agency_name: Option<String>,
    policy_number: Option<String>,
    prior_policy_number: Option<String>,
    effective_date: Option<NaiveDate>,
    expiration_date: Option<NaiveDate>,
    annual_premium_cents: Option<i64>,
    base_premium_cents: Option<i64>,
    taxes_and_fees_cents: Option<i64>,
    total_premium_cents: Option<i64>,
    payment_frequency: Option<PaymentFrequency>,
    minimum_earned_millipercent: Option<i32>,
    deductible_cents: Option<i64>,
    per_occurrence_limit_cents: Option<i64>,
    aggregate_limit_cents: Option<i64>,
    limits: Option<Value>,
    endorsements: Option<Value>,
    exclusions: Option<Value>,
    locations: Option<Value>,
    class_codes: Option<Value>,
    premium_taxes: Option<Value>,
    named_insureds: Option<String>,
    notes: Option<String>,
    expense_account_id: Option<Uuid>,
    prepaid_account_id: Option<Uuid>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let status = input.status.unwrap_or(PolicyStatus::Draft);
    if !matches!(status, PolicyStatus::Draft | PolicyStatus::Active) {
        return Err(CommandError::refused(
            "invalid_initial_status",
            "new policies can only be created as draft or active",
        ));
    }

    let carrier_name = domain::validate_optional_text("carrier_name", input.carrier_name.as_deref(), MAX_TEXT_CHARS)
        .map_err(policy_err)?;
    let carrier_am_best_rating = domain::validate_optional_text(
        "carrier_am_best_rating",
        input.carrier_am_best_rating.as_deref(),
        MAX_TEXT_CHARS,
    )
    .map_err(policy_err)?;
    let surplus_lines_state = domain::validate_optional_text(
        "surplus_lines_state",
        input.surplus_lines_state.as_deref(),
        MAX_TEXT_CHARS,
    )
    .map_err(policy_err)?;
    let broker_name = domain::validate_optional_text("broker_name", input.broker_name.as_deref(), MAX_TEXT_CHARS)
        .map_err(policy_err)?;
    let broker_email = domain::validate_optional_text("broker_email", input.broker_email.as_deref(), MAX_TEXT_CHARS)
        .map_err(policy_err)?;
    let broker_phone = domain::validate_optional_text("broker_phone", input.broker_phone.as_deref(), MAX_TEXT_CHARS)
        .map_err(policy_err)?;
    let agency_name = domain::validate_optional_text("agency_name", input.agency_name.as_deref(), MAX_TEXT_CHARS)
        .map_err(policy_err)?;
    let policy_number = domain::validate_optional_text("policy_number", input.policy_number.as_deref(), MAX_TEXT_CHARS)
        .map_err(policy_err)?;
    let prior_policy_number = domain::validate_optional_text(
        "prior_policy_number",
        input.prior_policy_number.as_deref(),
        MAX_TEXT_CHARS,
    )
    .map_err(policy_err)?;
    let named_insureds =
        domain::validate_optional_text("named_insureds", input.named_insureds.as_deref(), MAX_LONG_TEXT_CHARS)
            .map_err(policy_err)?;
    let notes =
        domain::validate_optional_text("notes", input.notes.as_deref(), MAX_LONG_TEXT_CHARS).map_err(policy_err)?;

    let annual_premium_cents = input.annual_premium_cents.map(Cents);
    let base_premium_cents = input.base_premium_cents.map(Cents);
    let taxes_and_fees_cents = input.taxes_and_fees_cents.map(Cents);
    let total_premium_cents = input.total_premium_cents.map(Cents);
    let deductible_cents = input.deductible_cents.map(Cents);
    let per_occurrence_limit_cents = input.per_occurrence_limit_cents.map(Cents);
    let aggregate_limit_cents = input.aggregate_limit_cents.map(Cents);

    domain::validate_non_draft_complete(
        status,
        input.policy_type,
        carrier_name.as_deref(),
        policy_number.as_deref(),
        input.effective_date,
        input.expiration_date,
        annual_premium_cents,
    )
    .map_err(policy_err)?;
    domain::validate_total_premium(total_premium_cents).map_err(policy_err)?;
    domain::validate_non_negative_cents("base_premium_cents", base_premium_cents).map_err(policy_err)?;
    domain::validate_non_negative_cents("taxes_and_fees_cents", taxes_and_fees_cents).map_err(policy_err)?;
    domain::validate_non_negative_cents("deductible_cents", deductible_cents).map_err(policy_err)?;
    domain::validate_non_negative_cents("per_occurrence_limit_cents", per_occurrence_limit_cents)
        .map_err(policy_err)?;
    domain::validate_non_negative_cents("aggregate_limit_cents", aggregate_limit_cents).map_err(policy_err)?;
    domain::validate_minimum_earned_millipercent(input.minimum_earned_millipercent).map_err(policy_err)?;

    let limits_raw = input.limits.unwrap_or_else(|| json!({}));
    let limits_map = domain::validate_limits(&limits_raw).map_err(policy_err)?;
    let limits = serde_json::to_value(limits_map).map_err(|e| CommandError::Internal(e.into()))?;

    let endorsements = input.endorsements.unwrap_or_else(|| json!([]));
    let exclusions = input.exclusions.unwrap_or_else(|| json!([]));
    let locations = input.locations.unwrap_or_else(|| json!([]));
    let class_codes = input.class_codes.unwrap_or_else(|| json!([]));
    let premium_taxes = input.premium_taxes.unwrap_or_else(|| json!([]));
    validate_json_array("endorsements", &endorsements)?;
    validate_json_array("exclusions", &exclusions)?;
    validate_json_array("locations", &locations)?;
    validate_json_array("class_codes", &class_codes)?;
    validate_json_array("premium_taxes", &premium_taxes)?;

    if let Some(ref num) = policy_number
        && company_policies::policy_number_exists(&mut cx.tx, num, None).await?
    {
        return Err(CommandError::refused(
            "duplicate_policy_number",
            format!("policy_number {num:?} already exists in this company"),
        ));
    }

    validate_account_ref(cx, "expense_account_id", input.expense_account_id).await?;
    validate_account_ref(cx, "prepaid_account_id", input.prepaid_account_id).await?;

    let id = new_id();
    let row = company_policies::create(
        &mut cx.tx,
        cx.company_id,
        NewCompanyPolicy {
            id,
            policy_type: input.policy_type,
            status,
            carrier_name: carrier_name.as_deref(),
            carrier_am_best_rating: carrier_am_best_rating.as_deref(),
            admitted: input.admitted,
            surplus_lines_state: surplus_lines_state.as_deref(),
            broker_name: broker_name.as_deref(),
            broker_email: broker_email.as_deref(),
            broker_phone: broker_phone.as_deref(),
            agency_name: agency_name.as_deref(),
            policy_number: policy_number.as_deref(),
            prior_policy_number: prior_policy_number.as_deref(),
            effective_date: input.effective_date,
            expiration_date: input.expiration_date,
            annual_premium_cents,
            base_premium_cents,
            taxes_and_fees_cents,
            total_premium_cents,
            payment_frequency: input.payment_frequency.unwrap_or_default(),
            minimum_earned_millipercent: input.minimum_earned_millipercent,
            deductible_cents,
            per_occurrence_limit_cents,
            aggregate_limit_cents,
            limits: &limits,
            endorsements: &endorsements,
            exclusions: &exclusions,
            locations: &locations,
            class_codes: &class_codes,
            premium_taxes: &premium_taxes,
            named_insureds: named_insureds.as_deref(),
            notes: notes.as_deref(),
            charge_pattern: None,
            expense_account_id: input.expense_account_id,
            prepaid_account_id: input.prepaid_account_id,
            company_rule_id: None,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "insurance_policy.created",
        Some(row.id),
        json!({
            "policy_id": row.id,
            "status": row.status,
            "policy_type": row.policy_type,
            "carrier_name": row.carrier_name,
            "policy_number": row.policy_number,
        }),
    )
    .await?;

    let detail = serialize_policy_detail(cx, &row).await?;
    Ok(json!({ "company_policy": detail }))
}

// ── insurance_policy.update ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    #[serde(default, deserialize_with = "deserialize_patch")]
    policy_type: Option<Option<PolicyType>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    carrier_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    carrier_am_best_rating: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    admitted: Option<Option<bool>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    surplus_lines_state: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    broker_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    broker_email: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    broker_phone: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    agency_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    policy_number: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    prior_policy_number: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    effective_date: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    expiration_date: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    annual_premium_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    base_premium_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    taxes_and_fees_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    total_premium_cents: Option<Option<i64>>,
    payment_frequency: Option<PaymentFrequency>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    minimum_earned_millipercent: Option<Option<i32>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    deductible_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    per_occurrence_limit_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    aggregate_limit_cents: Option<Option<i64>>,
    limits: Option<Value>,
    endorsements: Option<Value>,
    exclusions: Option<Value>,
    locations: Option<Value>,
    class_codes: Option<Value>,
    premium_taxes: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    named_insureds: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    notes: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    expense_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    prepaid_account_id: Option<Option<Uuid>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = company_policies::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;

    domain::validate_editable(before.status).map_err(policy_err)?;

    let policy_type = input.policy_type.unwrap_or(before.policy_type);
    let carrier_name = match input.carrier_name {
        Some(v) => domain::validate_optional_text("carrier_name", v.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?,
        None => before.carrier_name.clone(),
    };
    let carrier_am_best_rating = match input.carrier_am_best_rating {
        Some(v) => domain::validate_optional_text("carrier_am_best_rating", v.as_deref(), MAX_TEXT_CHARS)
            .map_err(policy_err)?,
        None => before.carrier_am_best_rating.clone(),
    };
    let admitted = input.admitted.unwrap_or(before.admitted);
    let surplus_lines_state = match input.surplus_lines_state {
        Some(v) => {
            domain::validate_optional_text("surplus_lines_state", v.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?
        }
        None => before.surplus_lines_state.clone(),
    };
    let broker_name = match input.broker_name {
        Some(v) => domain::validate_optional_text("broker_name", v.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?,
        None => before.broker_name.clone(),
    };
    let broker_email = match input.broker_email {
        Some(v) => domain::validate_optional_text("broker_email", v.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?,
        None => before.broker_email.clone(),
    };
    let broker_phone = match input.broker_phone {
        Some(v) => domain::validate_optional_text("broker_phone", v.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?,
        None => before.broker_phone.clone(),
    };
    let agency_name = match input.agency_name {
        Some(v) => domain::validate_optional_text("agency_name", v.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?,
        None => before.agency_name.clone(),
    };
    let policy_number = match input.policy_number {
        Some(v) => domain::validate_optional_text("policy_number", v.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?,
        None => before.policy_number.clone(),
    };
    let prior_policy_number = match input.prior_policy_number {
        Some(v) => {
            domain::validate_optional_text("prior_policy_number", v.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?
        }
        None => before.prior_policy_number.clone(),
    };
    let effective_date = input.effective_date.unwrap_or(before.effective_date);
    let expiration_date = input.expiration_date.unwrap_or(before.expiration_date);
    let annual_premium_cents = input
        .annual_premium_cents
        .map(|opt| opt.map(Cents))
        .unwrap_or(before.annual_premium_cents);
    let base_premium_cents = input
        .base_premium_cents
        .map(|opt| opt.map(Cents))
        .unwrap_or(before.base_premium_cents);
    let taxes_and_fees_cents = input
        .taxes_and_fees_cents
        .map(|opt| opt.map(Cents))
        .unwrap_or(before.taxes_and_fees_cents);
    let total_premium_cents = input
        .total_premium_cents
        .map(|opt| opt.map(Cents))
        .unwrap_or(before.total_premium_cents);
    let payment_frequency = input.payment_frequency.unwrap_or(before.payment_frequency);
    let minimum_earned_millipercent = input
        .minimum_earned_millipercent
        .unwrap_or(before.minimum_earned_millipercent);
    let deductible_cents = input
        .deductible_cents
        .map(|opt| opt.map(Cents))
        .unwrap_or(before.deductible_cents);
    let per_occurrence_limit_cents = input
        .per_occurrence_limit_cents
        .map(|opt| opt.map(Cents))
        .unwrap_or(before.per_occurrence_limit_cents);
    let aggregate_limit_cents = input
        .aggregate_limit_cents
        .map(|opt| opt.map(Cents))
        .unwrap_or(before.aggregate_limit_cents);

    let limits = match input.limits {
        Some(raw) => {
            let map = domain::validate_limits(&raw).map_err(policy_err)?;
            serde_json::to_value(map).map_err(|e| CommandError::Internal(e.into()))?
        }
        None => before.limits.clone(),
    };
    let endorsements = match input.endorsements {
        Some(v) => {
            validate_json_array("endorsements", &v)?;
            v
        }
        None => before.endorsements.clone(),
    };
    let exclusions = match input.exclusions {
        Some(v) => {
            validate_json_array("exclusions", &v)?;
            v
        }
        None => before.exclusions.clone(),
    };
    let locations = match input.locations {
        Some(v) => {
            validate_json_array("locations", &v)?;
            v
        }
        None => before.locations.clone(),
    };
    let class_codes = match input.class_codes {
        Some(v) => {
            validate_json_array("class_codes", &v)?;
            v
        }
        None => before.class_codes.clone(),
    };
    let premium_taxes = match input.premium_taxes {
        Some(v) => {
            validate_json_array("premium_taxes", &v)?;
            v
        }
        None => before.premium_taxes.clone(),
    };
    let named_insureds = match input.named_insureds {
        Some(v) => {
            domain::validate_optional_text("named_insureds", v.as_deref(), MAX_LONG_TEXT_CHARS).map_err(policy_err)?
        }
        None => before.named_insureds.clone(),
    };
    let notes = match input.notes {
        Some(v) => domain::validate_optional_text("notes", v.as_deref(), MAX_LONG_TEXT_CHARS).map_err(policy_err)?,
        None => before.notes.clone(),
    };
    let expense_account_id = input.expense_account_id.unwrap_or(before.expense_account_id);
    let prepaid_account_id = input.prepaid_account_id.unwrap_or(before.prepaid_account_id);

    domain::validate_non_draft_complete(
        before.status,
        policy_type,
        carrier_name.as_deref(),
        policy_number.as_deref(),
        effective_date,
        expiration_date,
        annual_premium_cents,
    )
    .map_err(policy_err)?;
    domain::validate_total_premium(total_premium_cents).map_err(policy_err)?;
    domain::validate_non_negative_cents("base_premium_cents", base_premium_cents).map_err(policy_err)?;
    domain::validate_non_negative_cents("taxes_and_fees_cents", taxes_and_fees_cents).map_err(policy_err)?;
    domain::validate_non_negative_cents("deductible_cents", deductible_cents).map_err(policy_err)?;
    domain::validate_non_negative_cents("per_occurrence_limit_cents", per_occurrence_limit_cents)
        .map_err(policy_err)?;
    domain::validate_non_negative_cents("aggregate_limit_cents", aggregate_limit_cents).map_err(policy_err)?;
    domain::validate_minimum_earned_millipercent(minimum_earned_millipercent).map_err(policy_err)?;

    let unchanged = policy_type == before.policy_type
        && carrier_name == before.carrier_name
        && carrier_am_best_rating == before.carrier_am_best_rating
        && admitted == before.admitted
        && surplus_lines_state == before.surplus_lines_state
        && broker_name == before.broker_name
        && broker_email == before.broker_email
        && broker_phone == before.broker_phone
        && agency_name == before.agency_name
        && policy_number == before.policy_number
        && prior_policy_number == before.prior_policy_number
        && effective_date == before.effective_date
        && expiration_date == before.expiration_date
        && annual_premium_cents == before.annual_premium_cents
        && base_premium_cents == before.base_premium_cents
        && taxes_and_fees_cents == before.taxes_and_fees_cents
        && total_premium_cents == before.total_premium_cents
        && payment_frequency == before.payment_frequency
        && minimum_earned_millipercent == before.minimum_earned_millipercent
        && deductible_cents == before.deductible_cents
        && per_occurrence_limit_cents == before.per_occurrence_limit_cents
        && aggregate_limit_cents == before.aggregate_limit_cents
        && limits == before.limits
        && endorsements == before.endorsements
        && exclusions == before.exclusions
        && locations == before.locations
        && class_codes == before.class_codes
        && premium_taxes == before.premium_taxes
        && named_insureds == before.named_insureds
        && notes == before.notes
        && expense_account_id == before.expense_account_id
        && prepaid_account_id == before.prepaid_account_id;

    if unchanged {
        return Err(CommandError::NoChange("insurance_policy.update"));
    }

    if policy_number != before.policy_number
        && let Some(ref num) = policy_number
        && company_policies::policy_number_exists(&mut cx.tx, num, Some(before.id)).await?
    {
        return Err(CommandError::refused(
            "duplicate_policy_number",
            format!("policy_number {num:?} already exists in this company"),
        ));
    }

    if expense_account_id != before.expense_account_id {
        validate_account_ref(cx, "expense_account_id", expense_account_id).await?;
    }
    if prepaid_account_id != before.prepaid_account_id {
        validate_account_ref(cx, "prepaid_account_id", prepaid_account_id).await?;
    }

    let updated = company_policies::update(
        &mut cx.tx,
        before.id,
        UpdateCompanyPolicy {
            policy_type,
            carrier_name: carrier_name.as_deref(),
            carrier_am_best_rating: carrier_am_best_rating.as_deref(),
            admitted,
            surplus_lines_state: surplus_lines_state.as_deref(),
            broker_name: broker_name.as_deref(),
            broker_email: broker_email.as_deref(),
            broker_phone: broker_phone.as_deref(),
            agency_name: agency_name.as_deref(),
            policy_number: policy_number.as_deref(),
            prior_policy_number: prior_policy_number.as_deref(),
            effective_date,
            expiration_date,
            annual_premium_cents,
            base_premium_cents,
            taxes_and_fees_cents,
            total_premium_cents,
            payment_frequency,
            minimum_earned_millipercent,
            deductible_cents,
            per_occurrence_limit_cents,
            aggregate_limit_cents,
            limits: &limits,
            endorsements: &endorsements,
            exclusions: &exclusions,
            locations: &locations,
            class_codes: &class_codes,
            premium_taxes: &premium_taxes,
            named_insureds: named_insureds.as_deref(),
            notes: notes.as_deref(),
            expense_account_id,
            prepaid_account_id,
        },
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("insurance_policy"))?;

    cx.emit(
        "insurance_policy.updated",
        Some(updated.id),
        json!({
            "policy_id": updated.id,
            "status": updated.status,
            "policy_number": updated.policy_number,
        }),
    )
    .await?;

    let detail = serialize_policy_detail(cx, &updated).await?;
    Ok(json!({ "company_policy": detail }))
}

// ── insurance_policy.delete ───────────────────────────────────────────────────

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = company_policies::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;

    domain::validate_deletable(before.status).map_err(policy_err)?;

    let docs = company_policies::list_documents(&mut cx.tx, before.id).await?;
    let blob_keys: Vec<String> = docs.into_iter().map(|d| d.blob_key).collect();

    company_policies::delete(&mut cx.tx, before.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;

    for key in blob_keys {
        if company_policies::count_documents_by_blob_key(&mut cx.tx, &key).await? == 0 {
            cx.defer_blob_delete_after_commit(key);
        }
    }

    cx.emit(
        "insurance_policy.deleted",
        Some(before.id),
        json!({
            "policy_id": before.id,
            "policy_number": before.policy_number,
            "carrier_name": before.carrier_name,
        }),
    )
    .await?;

    Ok(json!({ "deleted": true, "id": before.id }))
}

// ── insurance_policy.activate ─────────────────────────────────────────────────

async fn activate(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = company_policies::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;

    domain::validate_activatable(before.status).map_err(policy_err)?;
    domain::validate_non_draft_complete(
        PolicyStatus::Active,
        before.policy_type,
        before.carrier_name.as_deref(),
        before.policy_number.as_deref(),
        before.effective_date,
        before.expiration_date,
        before.annual_premium_cents,
    )
    .map_err(policy_err)?;

    let updated = company_policies::set_status(
        &mut cx.tx,
        before.id,
        PolicyStatus::Active,
        before.notes.as_deref(),
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("insurance_policy"))?;

    cx.emit(
        "insurance_policy.activated",
        Some(updated.id),
        json!({
            "policy_id": updated.id,
            "policy_number": updated.policy_number,
            "effective_date": updated.effective_date,
            "expiration_date": updated.expiration_date,
        }),
    )
    .await?;

    let detail = serialize_policy_detail(cx, &updated).await?;
    Ok(json!({ "company_policy": detail }))
}

// ── insurance_policy.cancel ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelInput {
    id: Uuid,
    reason: Option<String>,
}

async fn cancel(cx: &mut Cx<'_>, input: CancelInput) -> Result<Value, CommandError> {
    let before = company_policies::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;

    domain::validate_cancellable(before.status).map_err(policy_err)?;

    let reason = domain::validate_optional_text("reason", input.reason.as_deref(), 1000).map_err(policy_err)?;
    let new_notes = match (&before.notes, &reason) {
        (Some(existing), Some(r)) => Some(format!("{existing}\nCancelled: {r}")),
        (None, Some(r)) => Some(format!("Cancelled: {r}")),
        (existing, None) => existing.clone(),
    };

    let updated = company_policies::set_status(
        &mut cx.tx,
        before.id,
        PolicyStatus::Cancelled,
        new_notes.as_deref(),
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("insurance_policy"))?;

    cx.emit(
        "insurance_policy.cancelled",
        Some(updated.id),
        json!({
            "policy_id": updated.id,
            "policy_number": updated.policy_number,
            "reason": reason,
        }),
    )
    .await?;

    let detail = serialize_policy_detail(cx, &updated).await?;
    Ok(json!({ "company_policy": detail }))
}

// ── insurance_policy.renew ────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewInput {
    id: Uuid,
    policy_number: Option<String>,
    effective_date: Option<NaiveDate>,
    expiration_date: Option<NaiveDate>,
    annual_premium_cents: Option<i64>,
}

async fn renew(cx: &mut Cx<'_>, input: RenewInput) -> Result<Value, CommandError> {
    let prior = company_policies::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;

    domain::validate_renewable(prior.status).map_err(policy_err)?;

    let (default_eff, default_exp) = match prior.expiration_date {
        Some(exp) => {
            let (eff, next_exp) = domain::renewal_term(exp);
            (Some(eff), Some(next_exp))
        }
        None => (None, None),
    };
    let new_effective = input.effective_date.or(default_eff);
    let new_expiration = input.expiration_date.or_else(|| {
        if input.effective_date.is_some() {
            new_effective.map(|d| domain::add_months_clamped(d, 12))
        } else {
            default_exp
        }
    });
    let new_annual_premium = input.annual_premium_cents.map(Cents).or(prior.annual_premium_cents);

    domain::validate_dates(new_effective, new_expiration).map_err(policy_err)?;
    domain::validate_annual_premium(new_annual_premium).map_err(policy_err)?;

    let new_policy_number =
        match domain::validate_optional_text("policy_number", input.policy_number.as_deref(), MAX_TEXT_CHARS)
            .map_err(policy_err)?
        {
            Some(explicit) => {
                if company_policies::policy_number_exists(&mut cx.tx, &explicit, None).await? {
                    return Err(CommandError::refused(
                        "duplicate_policy_number",
                        format!("policy_number {explicit:?} already exists in this company"),
                    ));
                }
                Some(explicit)
            }
            None => match prior.policy_number.as_deref() {
                Some(prior_num) => {
                    let existing = company_policies::existing_policy_numbers(&mut cx.tx).await?;
                    let existing_set: HashSet<&str> = existing.iter().map(String::as_str).collect();
                    let year_anchor = new_effective.unwrap_or_else(|| cx.now.date_naive());
                    Some(domain::renewal_policy_number(prior_num, year_anchor, &existing_set))
                }
                None => None,
            },
        };

    let empty_arr = json!([]);
    let new_id_val = new_id();
    let renewed = company_policies::create(
        &mut cx.tx,
        cx.company_id,
        NewCompanyPolicy {
            id: new_id_val,
            policy_type: prior.policy_type,
            status: PolicyStatus::Draft,
            carrier_name: prior.carrier_name.as_deref(),
            carrier_am_best_rating: prior.carrier_am_best_rating.as_deref(),
            admitted: prior.admitted,
            surplus_lines_state: prior.surplus_lines_state.as_deref(),
            broker_name: prior.broker_name.as_deref(),
            broker_email: prior.broker_email.as_deref(),
            broker_phone: prior.broker_phone.as_deref(),
            agency_name: prior.agency_name.as_deref(),
            policy_number: new_policy_number.as_deref(),
            prior_policy_number: prior.policy_number.as_deref(),
            effective_date: new_effective,
            expiration_date: new_expiration,
            annual_premium_cents: new_annual_premium,
            base_premium_cents: None,
            taxes_and_fees_cents: None,
            total_premium_cents: None,
            payment_frequency: prior.payment_frequency,
            minimum_earned_millipercent: prior.minimum_earned_millipercent,
            deductible_cents: prior.deductible_cents,
            per_occurrence_limit_cents: prior.per_occurrence_limit_cents,
            aggregate_limit_cents: prior.aggregate_limit_cents,
            limits: &prior.limits,
            endorsements: &empty_arr,
            exclusions: &empty_arr,
            locations: &prior.locations,
            class_codes: &prior.class_codes,
            premium_taxes: &empty_arr,
            named_insureds: prior.named_insureds.as_deref(),
            notes: None,
            charge_pattern: None,
            expense_account_id: prior.expense_account_id,
            prepaid_account_id: prior.prepaid_account_id,
            company_rule_id: None,
        },
        cx.now,
    )
    .await?;

    let updated_prior = if prior.status == PolicyStatus::Active {
        company_policies::set_status(
            &mut cx.tx,
            prior.id,
            PolicyStatus::Expired,
            prior.notes.as_deref(),
            cx.now,
        )
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?
    } else {
        prior
    };

    cx.emit(
        "insurance_policy.renewed",
        Some(renewed.id),
        json!({
            "policy_id": renewed.id,
            "prior_policy_id": updated_prior.id,
            "policy_number": renewed.policy_number,
            "prior_policy_number": renewed.prior_policy_number,
            "prior_status": updated_prior.status,
        }),
    )
    .await?;

    let renewed_detail = serialize_policy_detail(cx, &renewed).await?;
    let prior_detail = serialize_policy_detail(cx, &updated_prior).await?;
    Ok(json!({
        "company_policy": renewed_detail,
        "prior_policy": prior_detail,
    }))
}

// ── insurance_policy.import ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportInput {
    filename: String,
    content_type: String,
    content_base64: String,
    kind: Option<PolicyDocumentKind>,
    label: Option<String>,
    policy_type: Option<PolicyType>,
    carrier_name: Option<String>,
    policy_number: Option<String>,
    effective_date: Option<NaiveDate>,
    expiration_date: Option<NaiveDate>,
    annual_premium_cents: Option<i64>,
}

async fn import_pdf(cx: &mut Cx<'_>, input: ImportInput) -> Result<Value, CommandError> {
    let filename = domain::validate_filename(&input.filename).map_err(|e| CommandError::Invalid(e.to_string()))?;
    let label = domain::validate_optional_text("label", input.label.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?;
    let carrier_name = domain::validate_optional_text("carrier_name", input.carrier_name.as_deref(), MAX_TEXT_CHARS)
        .map_err(policy_err)?;
    let policy_number = domain::validate_optional_text("policy_number", input.policy_number.as_deref(), MAX_TEXT_CHARS)
        .map_err(policy_err)?;
    let annual_premium_cents = input.annual_premium_cents.map(Cents);

    domain::validate_dates(input.effective_date, input.expiration_date).map_err(policy_err)?;
    domain::validate_annual_premium(annual_premium_cents).map_err(policy_err)?;

    if input.content_type.trim() != PolicyDocumentContentType::Pdf.as_str() {
        return Err(CommandError::refused("unsupported_file_type", "File type not allowed"));
    }
    if input.content_base64.len() > MAX_POLICY_DOCUMENT_BASE64_LEN {
        return Err(CommandError::refused("file_too_large", "File must be under 50 MB"));
    }
    let bytes = BASE64_STANDARD
        .decode(&input.content_base64)
        .map_err(|_| CommandError::Invalid("content_base64 is not valid standard base64".into()))?;
    let content_type = domain::validate_import_pdf(&input.content_type, &bytes).map_err(policy_err)?;

    if let Some(ref num) = policy_number
        && company_policies::policy_number_exists(&mut cx.tx, num, None).await?
    {
        return Err(CommandError::refused(
            "duplicate_policy_number",
            format!("policy_number {num:?} already exists in this company"),
        ));
    }

    let empty_obj = json!({});
    let empty_arr = json!([]);
    let policy_id = new_id();
    let policy = company_policies::create(
        &mut cx.tx,
        cx.company_id,
        NewCompanyPolicy {
            id: policy_id,
            policy_type: input.policy_type,
            status: PolicyStatus::Draft,
            carrier_name: carrier_name.as_deref(),
            carrier_am_best_rating: None,
            admitted: None,
            surplus_lines_state: None,
            broker_name: None,
            broker_email: None,
            broker_phone: None,
            agency_name: None,
            policy_number: policy_number.as_deref(),
            prior_policy_number: None,
            effective_date: input.effective_date,
            expiration_date: input.expiration_date,
            annual_premium_cents,
            base_premium_cents: None,
            taxes_and_fees_cents: None,
            total_premium_cents: None,
            payment_frequency: PaymentFrequency::Annual,
            minimum_earned_millipercent: None,
            deductible_cents: None,
            per_occurrence_limit_cents: None,
            aggregate_limit_cents: None,
            limits: &empty_obj,
            endorsements: &empty_arr,
            exclusions: &empty_arr,
            locations: &empty_arr,
            class_codes: &empty_arr,
            premium_taxes: &empty_arr,
            named_insureds: None,
            notes: None,
            charge_pattern: None,
            expense_account_id: None,
            prepaid_account_id: None,
            company_rule_id: None,
        },
        cx.now,
    )
    .await?;

    let sha256 = hex::encode(Sha256::digest(&bytes));
    let doc_id = new_id();
    let blob_key = domain::document_blob_key(cx.company_id, policy.id, &sha256, content_type);
    let file_size_bytes = i64::try_from(bytes.len()).map_err(|_| CommandError::Invalid("file size overflow".into()))?;
    let had_existing_blob = company_policies::count_documents_by_blob_key(&mut cx.tx, &blob_key).await? > 0;

    let doc = company_policies::create_document(
        &mut cx.tx,
        cx.company_id,
        NewCompanyPolicyDocument {
            id: doc_id,
            company_policy_id: policy.id,
            kind: input.kind.unwrap_or(PolicyDocumentKind::FullPolicy),
            filename: &filename,
            content_type,
            file_size_bytes,
            sha256: &sha256,
            blob_key: &blob_key,
            label: label.as_deref(),
            extraction_result: None,
            extraction_method: None,
            extraction_version: None,
            extraction_duration_ms: None,
            archived_at: None,
        },
        cx.now,
    )
    .await?;

    // SEAM(#105): Once the AI document extractor (#105) lands, enqueue async
    // policy extraction for `doc.id` here (skipping when `cx.preview`). The
    // extractor must only populate blank fields on `draft` policies and never
    // overwrite user-supplied edits.

    cx.emit(
        "insurance_policy.imported",
        Some(policy.id),
        json!({
            "policy_id": policy.id,
            "document_id": doc.id,
            "filename": doc.filename,
            "sha256": doc.sha256,
            "extraction_pending": true,
        }),
    )
    .await?;

    if !cx.preview {
        cx.blobs
            .put(&doc.blob_key, &bytes, doc.content_type.as_str())
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        if !had_existing_blob {
            cx.defer_blob_delete_on_rollback(doc.blob_key.clone());
        }
    }

    let detail = serialize_policy_detail(cx, &policy).await?;
    Ok(json!({
        "company_policy": detail,
        "document": serialize_document(doc),
        "extraction_pending": true,
    }))
}

// ── insurance_policy.document_* ───────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentUploadInput {
    company_policy_id: Uuid,
    kind: Option<PolicyDocumentKind>,
    label: Option<String>,
    filename: String,
    content_type: String,
    content_base64: String,
}

async fn document_upload(cx: &mut Cx<'_>, input: DocumentUploadInput) -> Result<Value, CommandError> {
    let policy = company_policies::get(&mut cx.tx, input.company_policy_id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;

    let filename = domain::validate_filename(&input.filename).map_err(|e| CommandError::Invalid(e.to_string()))?;
    let label = domain::validate_optional_text("label", input.label.as_deref(), MAX_TEXT_CHARS).map_err(policy_err)?;

    if PolicyDocumentContentType::parse(input.content_type.trim()).is_none() {
        return Err(CommandError::refused("unsupported_file_type", "File type not allowed"));
    }
    if input.content_base64.len() > MAX_POLICY_DOCUMENT_BASE64_LEN {
        return Err(CommandError::refused("file_too_large", "File must be under 50 MB"));
    }
    let bytes = BASE64_STANDARD
        .decode(&input.content_base64)
        .map_err(|_| CommandError::Invalid("content_base64 is not valid standard base64".into()))?;
    let content_type = domain::validate_document_upload(&input.content_type, &bytes).map_err(policy_err)?;

    let sha256 = hex::encode(Sha256::digest(&bytes));
    if company_policies::find_document_by_sha256(&mut cx.tx, policy.id, &sha256)
        .await?
        .is_some()
    {
        return Err(CommandError::refused(
            "duplicate_document",
            "duplicate file already uploaded for this policy",
        ));
    }

    let doc_id = new_id();
    let blob_key = domain::document_blob_key(cx.company_id, policy.id, &sha256, content_type);
    let file_size_bytes = i64::try_from(bytes.len()).map_err(|_| CommandError::Invalid("file size overflow".into()))?;
    let had_existing_blob = company_policies::count_documents_by_blob_key(&mut cx.tx, &blob_key).await? > 0;

    let doc = company_policies::create_document(
        &mut cx.tx,
        cx.company_id,
        NewCompanyPolicyDocument {
            id: doc_id,
            company_policy_id: policy.id,
            kind: input.kind.unwrap_or_default(),
            filename: &filename,
            content_type,
            file_size_bytes,
            sha256: &sha256,
            blob_key: &blob_key,
            label: label.as_deref(),
            extraction_result: None,
            extraction_method: None,
            extraction_version: None,
            extraction_duration_ms: None,
            archived_at: None,
        },
        cx.now,
    )
    .await?;

    // SEAM(#105): When `content_type == PolicyDocumentContentType::Pdf`,
    // enqueue async policy field extraction for `doc.id` once #105 lands
    // (skipping when `cx.preview`).

    cx.emit(
        "insurance_policy.document_uploaded",
        Some(doc.id),
        json!({
            "company_policy_id": policy.id,
            "document_id": doc.id,
            "kind": doc.kind,
            "filename": doc.filename,
            "content_type": doc.content_type,
            "file_size_bytes": doc.file_size_bytes,
            "sha256": doc.sha256,
        }),
    )
    .await?;

    if !cx.preview {
        cx.blobs
            .put(&doc.blob_key, &bytes, doc.content_type.as_str())
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        if !had_existing_blob {
            cx.defer_blob_delete_on_rollback(doc.blob_key.clone());
        }
    }

    Ok(json!({ "document": serialize_document(doc) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentListInput {
    company_policy_id: Uuid,
}

async fn document_list(cx: &mut Cx<'_>, input: DocumentListInput) -> Result<Value, CommandError> {
    company_policies::get(&mut cx.tx, input.company_policy_id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;
    let docs: Vec<SerializedDocument> = company_policies::list_documents(&mut cx.tx, input.company_policy_id)
        .await?
        .into_iter()
        .map(serialize_document)
        .collect();
    Ok(json!({ "documents": docs }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentIdInput {
    company_policy_id: Uuid,
    id: Uuid,
}

async fn document_download(cx: &mut Cx<'_>, input: DocumentIdInput) -> Result<Value, CommandError> {
    let doc = company_policies::get_document(&mut cx.tx, input.company_policy_id, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy_document"))?;
    let url = cx
        .blobs
        .signed_download_url(SignedDownloadRequest {
            key: &doc.blob_key,
            filename: &doc.filename,
            content_type: doc.content_type.as_str(),
            now: cx.now,
            expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
        })
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);

    Ok(json!({
        "document": serialize_document(doc),
        "download_url": url,
        "download_url_expires_at": expires_at,
    }))
}

async fn document_delete(cx: &mut Cx<'_>, input: DocumentIdInput) -> Result<Value, CommandError> {
    let doc = company_policies::delete_document(&mut cx.tx, input.company_policy_id, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy_document"))?;

    if company_policies::count_documents_by_blob_key(&mut cx.tx, &doc.blob_key).await? == 0 {
        cx.defer_blob_delete_after_commit(doc.blob_key);
    }

    cx.emit(
        "insurance_policy.document_deleted",
        Some(doc.id),
        json!({
            "company_policy_id": doc.company_policy_id,
            "document_id": doc.id,
            "filename": doc.filename,
            "sha256": doc.sha256,
        }),
    )
    .await?;

    Ok(json!({ "deleted": true, "id": doc.id }))
}

// ── insurance_policy.track_charges ────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackChargesInput {
    id: Uuid,
    charge_pattern: String,
    expense_account_id: Option<Uuid>,
    apply_now: Option<bool>,
    create_rules: Option<bool>,
}

async fn track_charges(cx: &mut Cx<'_>, input: TrackChargesInput) -> Result<Value, CommandError> {
    let pattern = domain::validate_charge_pattern(&input.charge_pattern).map_err(policy_err)?;
    let create_rules = input.create_rules.unwrap_or(true);
    let apply_now = input.apply_now.unwrap_or(false);

    let before = company_policies::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;

    if let Some(acct_id) = input.expense_account_id {
        validate_account_ref(cx, "expense_account_id", Some(acct_id)).await?;
    }
    let expense_account_id = input.expense_account_id.or(before.expense_account_id).ok_or_else(|| {
        CommandError::refused(
            "expense_account_required",
            "Choose the expense account the premium is booked to",
        )
    })?;
    if input.expense_account_id.is_none() {
        validate_account_ref(cx, "expense_account_id", Some(expense_account_id)).await?;
    }

    let mut company_rule_id = before.company_rule_id;
    let mut rule_mutated = false;

    if create_rules {
        // Creating, updating, or applying categorization rules requires a person
        // with `post` permission (matching `rule.create`/`rule.update`/`rule.apply`).
        if !matches!(cx.actor, Actor::Person { .. }) {
            return Err(CommandError::PersonOnly("rule.create"));
        }
        if !cx.role.is_some_and(|r| permissions::role_allows(r, Permission::Post)) {
            return Err(CommandError::Forbidden(
                "creating or updating categorization rules needs the post permission".into(),
            ));
        }

        let rule_name = domain::tracking_rule_name(before.carrier_name.as_deref(), before.policy_number.as_deref());

        // SEAM(#61): When the owner/personal ledger (#61) lands:
        // - Create/update the company rule when company feeds carry matching
        //   outflows OR when the requesting person's personal ledger has no
        //   matching outflows (company card is the default assumption).
        // - Create/update a personal `assign` rule on the requesting person's
        //   own ledger ONLY when their own card carries matching outflows.
        //   Never inspect or touch any other person's ledger.
        if let Some(existing_id) = company_rule_id {
            let existing = rules::get(&mut cx.tx, existing_id)
                .await?
                .ok_or(CommandError::NotFound("rule"))?;
            let needs_update = existing.name != rule_name
                || existing.description_pattern != pattern
                || existing.rule_action != RuleAction::Categorize
                || existing.category_account_id != Some(expense_account_id)
                || !existing.active
                || !existing.auto_apply;
            if needs_update {
                cx.run_subcommand(
                    "rule.update",
                    json!({
                        "id": existing_id,
                        "name": rule_name,
                        "description_pattern": pattern,
                        "rule_action": "categorize",
                        "category_account_id": expense_account_id,
                        "active": true,
                        "auto_apply": true,
                    }),
                )
                .await?;
                rule_mutated = true;
            }
        } else {
            let created = cx
                .run_subcommand(
                    "rule.create",
                    json!({
                        "name": rule_name,
                        "description_pattern": pattern,
                        "rule_action": "categorize",
                        "category_account_id": expense_account_id,
                        "active": true,
                        "auto_apply": true,
                    }),
                )
                .await?;
            let created_id: Uuid =
                serde_json::from_value(created["rule"]["id"].clone()).map_err(|e| CommandError::Internal(e.into()))?;
            company_rule_id = Some(created_id);
            rule_mutated = true;
        }
    }

    let policy_changed = before.charge_pattern.as_deref() != Some(pattern.as_str())
        || before.expense_account_id != Some(expense_account_id)
        || before.company_rule_id != company_rule_id;

    let updated = if policy_changed {
        company_policies::update_charge_tracking(
            &mut cx.tx,
            before.id,
            &pattern,
            expense_account_id,
            company_rule_id,
            cx.now,
        )
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?
    } else {
        before
    };

    let mut applied_company: usize = 0;
    let mut failures: Vec<rule_cmd::ApplyFailure> = Vec::new();
    if apply_now
        && create_rules
        && let Some(rule_id) = updated.company_rule_id
    {
        let outcome = rule_cmd::apply_rule_in_tx(cx, rule_id, None, None).await?;
        applied_company = outcome.successes.len();
        failures = outcome.failures;
        // SEAM(#61): Also apply the requesting person's own personal `assign`
        // rule when present and report its count under `applied.personal`.
    }

    if !policy_changed && !rule_mutated && applied_company == 0 && failures.is_empty() {
        return Err(CommandError::NoChange("insurance_policy.track_charges"));
    }

    cx.emit(
        "insurance_policy.charge_tracking_updated",
        Some(updated.id),
        json!({
            "policy_id": updated.id,
            "charge_pattern": updated.charge_pattern,
            "expense_account_id": updated.expense_account_id,
            "company_rule_id": updated.company_rule_id,
            "create_rules": create_rules,
            "apply_now": apply_now,
            "applied_company": applied_company,
            "failed_count": failures.len(),
        }),
    )
    .await?;

    let detail = serialize_policy_detail(cx, &updated).await?;
    Ok(json!({
        "company_policy": detail,
        "applied": {
            "company": applied_company,
            "personal": 0,
            "failures": failures,
        }
    }))
}

// ── insurance_policy.installments ─────────────────────────────────────────────

async fn installments(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let policy = company_policies::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("insurance_policy"))?;
    let report = compute_policy_installments(cx, &policy).await?;
    Ok(json!({
        "company_policy_id": policy.id,
        "charge_tracking": report,
    }))
}
