//! Imports Rails `books_company_policies` and `books_company_policy_documents`
//! rows for a company into VisiBooks `company_policies` and
//! `company_policy_documents`, copying document blobs through [`BlobCopier`].
//!
//! Legacy `personal_rule_id` references point to personal-ledger rules
//! (`owner_type = 'User'`) which wait for #61 (`SEAM(#61)`); rows carrying a
//! `personal_rule_id` are still imported and flagged `personal_rule_unimported`.

use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::attachment;
use visibooks_domain::insurance_policy::{
    self as domain, MAX_POLICY_DOCUMENT_BYTES, PaymentFrequency, PolicyDocumentContentType, PolicyDocumentKind,
    PolicyStatus, PolicyType,
};
use visibooks_store::company_policies::{self as store_policies, NewCompanyPolicy, NewCompanyPolicyDocument};
use visibooks_store::new_id;

use crate::ImportContext;
pub use crate::blobs::{BlobCopier, BlobCopyError, CopiedBlob, CopyBlobRequest};
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::rules::RAILS_TABLE_CATEGORIZATION_RULES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BOOKS_COMPANY_POLICIES: &str = "books_company_policies";
pub const RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS: &str = "books_company_policy_documents";

fn normalize_optional_text(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

pub struct CompanyPoliciesImporter;

impl TableImporter for CompanyPoliciesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BOOKS_COMPANY_POLICIES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BOOKS_COMPANY_POLICIES);
            if !cx.rails_table_exists(RAILS_TABLE_BOOKS_COMPANY_POLICIES).await? {
                return Ok(outcome);
            }

            let imported_policies = cx.load_id_map(RAILS_TABLE_BOOKS_COMPANY_POLICIES).await?;
            let accounts_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let rules_map = cx.load_id_map(RAILS_TABLE_CATEGORIZATION_RULES).await?;

            let rows = sqlx::query(
                "SELECT id, policy_type, status,
                        carrier_name, carrier_am_best_rating, admitted, surplus_lines_state,
                        broker_name, broker_email, broker_phone, agency_name,
                        policy_number, prior_policy_number,
                        effective_date, expiration_date,
                        annual_premium_cents, base_premium_cents, taxes_and_fees_cents, total_premium_cents,
                        payment_frequency,
                        ROUND(minimum_earned_pct * 1000)::integer AS minimum_earned_millipercent,
                        deductible_cents, per_occurrence_limit_cents, aggregate_limit_cents,
                        limits, endorsements, exclusions, locations, class_codes, premium_taxes,
                        named_insureds, notes, charge_pattern,
                        expense_account_id, prepaid_account_id, company_rule_id, personal_rule_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_company_policies
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY created_at ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                if imported_policies.contains_key(&rails_id) {
                    outcome.record_skipped();
                    continue;
                }

                let raw_policy_type: i32 = row.get("policy_type");
                let raw_status: i32 = row.get("status");
                let raw_freq: i32 = row.get("payment_frequency");

                let Some(policy_type) = PolicyType::from_rails_enum(raw_policy_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_policy_type",
                        format!("Rails company_policy {rails_id} has unknown policy_type {raw_policy_type}; skipped"),
                    );
                    continue;
                };

                let Some(status) = PolicyStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails company_policy {rails_id} has unknown status {raw_status}; skipped"),
                    );
                    continue;
                };

                let Some(payment_frequency) = PaymentFrequency::from_rails_enum(raw_freq) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_payment_frequency",
                        format!("Rails company_policy {rails_id} has unknown payment_frequency {raw_freq}; skipped"),
                    );
                    continue;
                };

                let carrier_name = normalize_optional_text(row.get("carrier_name"));
                let carrier_am_best_rating = normalize_optional_text(row.get("carrier_am_best_rating"));
                let admitted: Option<bool> = row.get("admitted");
                let surplus_lines_state = normalize_optional_text(row.get("surplus_lines_state"));
                let broker_name = normalize_optional_text(row.get("broker_name"));
                let broker_email = normalize_optional_text(row.get("broker_email"));
                let broker_phone = normalize_optional_text(row.get("broker_phone"));
                let agency_name = normalize_optional_text(row.get("agency_name"));
                let policy_number = normalize_optional_text(row.get("policy_number"));
                let prior_policy_number = normalize_optional_text(row.get("prior_policy_number"));
                let effective_date: Option<NaiveDate> = row.get("effective_date");
                let expiration_date: Option<NaiveDate> = row.get("expiration_date");
                let annual_premium_cents = row.get::<Option<i64>, _>("annual_premium_cents").map(Cents);
                let base_premium_cents = row.get::<Option<i64>, _>("base_premium_cents").map(Cents);
                let taxes_and_fees_cents = row.get::<Option<i64>, _>("taxes_and_fees_cents").map(Cents);
                let total_premium_cents = row.get::<Option<i64>, _>("total_premium_cents").map(Cents);
                let minimum_earned_millipercent: Option<i32> = row.get("minimum_earned_millipercent");
                let deductible_cents = row.get::<Option<i64>, _>("deductible_cents").map(Cents);
                let per_occurrence_limit_cents = row.get::<Option<i64>, _>("per_occurrence_limit_cents").map(Cents);
                let aggregate_limit_cents = row.get::<Option<i64>, _>("aggregate_limit_cents").map(Cents);
                let raw_limits: Option<Value> = row.get("limits");
                let raw_endorsements: Option<Value> = row.get("endorsements");
                let raw_exclusions: Option<Value> = row.get("exclusions");
                let raw_locations: Option<Value> = row.get("locations");
                let raw_class_codes: Option<Value> = row.get("class_codes");
                let raw_premium_taxes: Option<Value> = row.get("premium_taxes");
                let named_insureds = normalize_optional_text(row.get("named_insureds"));
                let notes = normalize_optional_text(row.get("notes"));
                let raw_charge_pattern = normalize_optional_text(row.get("charge_pattern"));
                let rails_expense_account_id: Option<i64> = row.get("expense_account_id");
                let rails_prepaid_account_id: Option<i64> = row.get("prepaid_account_id");
                let rails_company_rule_id: Option<i64> = row.get("company_rule_id");
                let rails_personal_rule_id: Option<i64> = row.get("personal_rule_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                if let Err(err) = domain::validate_non_draft_complete(
                    status,
                    Some(policy_type),
                    carrier_name.as_deref(),
                    policy_number.as_deref(),
                    effective_date,
                    expiration_date,
                    annual_premium_cents,
                ) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        err.code(),
                        format!("Rails company_policy {rails_id} failed validation ({err}); skipped"),
                    );
                    continue;
                }

                if let Err(err) = domain::validate_total_premium(total_premium_cents)
                    .and_then(|()| domain::validate_non_negative_cents("base_premium_cents", base_premium_cents))
                    .and_then(|()| domain::validate_non_negative_cents("taxes_and_fees_cents", taxes_and_fees_cents))
                    .and_then(|()| domain::validate_non_negative_cents("deductible_cents", deductible_cents))
                    .and_then(|()| {
                        domain::validate_non_negative_cents("per_occurrence_limit_cents", per_occurrence_limit_cents)
                    })
                    .and_then(|()| domain::validate_non_negative_cents("aggregate_limit_cents", aggregate_limit_cents))
                    .and_then(|()| domain::validate_minimum_earned_millipercent(minimum_earned_millipercent))
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        err.code(),
                        format!("Rails company_policy {rails_id} has invalid numeric field ({err}); skipped"),
                    );
                    continue;
                }

                let limits_val = raw_limits.unwrap_or_else(|| json!({}));
                let limits = match domain::validate_limits(&limits_val) {
                    Ok(map) => serde_json::to_value(map)?,
                    Err(err) => {
                        outcome.flag(
                            rails_id,
                            err.code(),
                            format!(
                                "Rails company_policy {rails_id} has non-standard limits ({err}); imported with empty limits"
                            ),
                        );
                        json!({})
                    }
                };
                let endorsements = raw_endorsements.filter(Value::is_array).unwrap_or_else(|| json!([]));
                let exclusions = raw_exclusions.filter(Value::is_array).unwrap_or_else(|| json!([]));
                let locations = raw_locations.filter(Value::is_array).unwrap_or_else(|| json!([]));
                let class_codes = raw_class_codes.filter(Value::is_array).unwrap_or_else(|| json!([]));
                let premium_taxes = raw_premium_taxes.filter(Value::is_array).unwrap_or_else(|| json!([]));

                if let Some(ref num) = policy_number
                    && store_policies::policy_number_exists(&mut cx.target_tx, num, None).await?
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "duplicate_policy_number",
                        format!("Rails company_policy {rails_id} has duplicate policy_number {num:?}; skipped"),
                    );
                    continue;
                }

                let charge_pattern = match raw_charge_pattern {
                    Some(raw) => match domain::validate_charge_pattern(&raw) {
                        Ok(valid) => Some(valid),
                        Err(err) => {
                            outcome.flag(
                                rails_id,
                                err.code(),
                                format!(
                                    "Rails company_policy {rails_id} has invalid charge_pattern {raw:?} ({err}); cleared"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let expense_account_id = match rails_expense_account_id {
                    Some(aid) => match accounts_map.get(&aid).copied() {
                        Some(id) => Some(id),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_expense_account",
                                format!(
                                    "Rails company_policy {rails_id} references expense_account_id {aid} \
                                     not found in imported accounts; set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let prepaid_account_id = match rails_prepaid_account_id {
                    Some(aid) => match accounts_map.get(&aid).copied() {
                        Some(id) => Some(id),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_prepaid_account",
                                format!(
                                    "Rails company_policy {rails_id} references prepaid_account_id {aid} \
                                     not found in imported accounts; set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let company_rule_id = match rails_company_rule_id {
                    Some(rid) => match rules_map.get(&rid).copied() {
                        Some(id) => Some(id),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_company_rule",
                                format!(
                                    "Rails company_policy {rails_id} references company_rule_id {rid} \
                                     not found in imported rules; set to null"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                // SEAM(#61): Personal-ledger assign rules wait for #61. Flag any
                // legacy `personal_rule_id` so cutover reports surface it.
                if let Some(prid) = rails_personal_rule_id {
                    outcome.flag(
                        rails_id,
                        "personal_rule_unimported",
                        format!(
                            "Rails company_policy {rails_id} references personal_rule_id {prid}; \
                             personal-ledger rules await #61"
                        ),
                    );
                }

                let policy_id = new_id();
                store_policies::create_with_timestamps(
                    &mut cx.target_tx,
                    cx.company_id,
                    NewCompanyPolicy {
                        id: policy_id,
                        policy_type: Some(policy_type),
                        status,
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
                        charge_pattern: charge_pattern.as_deref(),
                        expense_account_id,
                        prepaid_account_id,
                        company_rule_id,
                    },
                    created_at,
                    updated_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_BOOKS_COMPANY_POLICIES, rails_id, policy_id)
                    .await?;
                outcome.record_imported();
            }

            Ok(outcome)
        })
    }
}

pub struct CompanyPolicyDocumentsImporter {
    copier: Option<Arc<dyn BlobCopier>>,
}

impl Default for CompanyPolicyDocumentsImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl CompanyPolicyDocumentsImporter {
    pub fn new() -> Self {
        Self { copier: None }
    }

    pub fn with_copier(copier: Arc<dyn BlobCopier>) -> Self {
        Self { copier: Some(copier) }
    }
}

impl TableImporter for CompanyPolicyDocumentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS);
            if !cx
                .rails_table_exists(RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS)
                .await?
            {
                return Ok(outcome);
            }

            let imported_docs = cx.load_id_map(RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS).await?;
            let policies_map = cx.load_id_map(RAILS_TABLE_BOOKS_COMPANY_POLICIES).await?;

            let rows = sqlx::query(
                "SELECT id, company_policy_id, document_type, blob_key, sha256,
                        filename, content_type, file_size_bytes, label,
                        extraction_result, extraction_method, extraction_version,
                        extraction_duration_ms,
                        archived_at::timestamptz AS archived_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_company_policy_documents
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY created_at ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                if imported_docs.contains_key(&rails_id) {
                    outcome.record_skipped();
                    continue;
                }

                let rails_policy_id: i64 = row.get("company_policy_id");
                let raw_doc_type: i32 = row.get("document_type");
                let raw_blob_key: String = row.get("blob_key");
                let raw_sha256: Option<String> = row.get("sha256");
                let raw_filename: Option<String> = row.get("filename");
                let raw_content_type: Option<String> = row.get("content_type");
                let file_size_bytes: Option<i64> = row.get("file_size_bytes");
                let label = normalize_optional_text(row.get("label"));
                let extraction_result: Option<Value> = row.get("extraction_result");
                let extraction_method = normalize_optional_text(row.get("extraction_method"));
                let extraction_version: Option<i32> = row.get("extraction_version");
                let extraction_duration_ms: Option<i32> = row.get("extraction_duration_ms");
                let archived_at: Option<DateTime<Utc>> = row.get("archived_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&company_policy_id) = policies_map.get(&rails_policy_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_policy",
                        format!(
                            "Rails company_policy_document {rails_id} references company_policy_id {rails_policy_id} \
                             which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Some(kind) = PolicyDocumentKind::from_rails_enum(raw_doc_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_document_type",
                        format!(
                            "Rails company_policy_document {rails_id} has unknown document_type {raw_doc_type}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(content_type) = raw_content_type
                    .as_deref()
                    .and_then(|s| PolicyDocumentContentType::parse(s.trim()))
                else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unsupported_content_type",
                        format!(
                            "Rails company_policy_document {rails_id} has unsupported content_type {raw_content_type:?}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(size) = file_size_bytes.filter(|&s| s > 0 && s <= MAX_POLICY_DOCUMENT_BYTES as i64) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_file_size",
                        format!(
                            "Rails company_policy_document {rails_id} has invalid file_size_bytes {file_size_bytes:?}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(sha256) = raw_sha256.as_deref().and_then(attachment::normalize_sha256) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_sha256",
                        format!(
                            "Rails company_policy_document {rails_id} has missing or invalid sha256 {raw_sha256:?}; skipped"
                        ),
                    );
                    continue;
                };

                let Ok(filename) = raw_filename
                    .as_deref()
                    .ok_or(())
                    .and_then(|s| domain::validate_filename(s).map_err(|_| ()))
                else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_filename",
                        format!(
                            "Rails company_policy_document {rails_id} has missing or invalid filename {raw_filename:?}; skipped"
                        ),
                    );
                    continue;
                };

                let source_key = raw_blob_key.trim();
                if source_key.is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "empty_source_blob_key",
                        format!("Rails company_policy_document {rails_id} has a blank blob_key; skipped"),
                    );
                    continue;
                }

                if store_policies::find_document_by_sha256(&mut cx.target_tx, company_policy_id, &sha256)
                    .await?
                    .is_some()
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "duplicate_document",
                        format!(
                            "Rails company_policy_document {rails_id} duplicates sha256 {sha256} on policy {company_policy_id}; skipped"
                        ),
                    );
                    continue;
                }

                let doc_id = new_id();
                let dest_key = domain::document_blob_key(cx.company_id, company_policy_id, &sha256, content_type);
                let had_existing_blob =
                    store_policies::count_documents_by_blob_key(&mut cx.target_tx, &dest_key).await? > 0;

                match &self.copier {
                    Some(copier) => {
                        if !cx.dry_run {
                            let req = CopyBlobRequest {
                                source_key,
                                archived: archived_at.is_some(),
                                dest_key: &dest_key,
                                content_type: content_type.as_str(),
                                expected_sha256: &sha256,
                                expected_byte_size: Some(size as u64),
                                max_bytes: Some(MAX_POLICY_DOCUMENT_BYTES),
                            };
                            if let Err(err) = copier.copy_blob(req).await {
                                outcome.record_skipped();
                                outcome.flag(
                                    rails_id,
                                    "blob_copy_failed",
                                    format!(
                                        "Rails company_policy_document {rails_id} failed to copy blob {source_key:?}: {err}; skipped"
                                    ),
                                );
                                continue;
                            }
                            if !had_existing_blob {
                                cx.defer_blob_delete_on_rollback(copier.clone(), dest_key.clone());
                            }
                        }
                    }
                    None => {
                        outcome.flag(
                            rails_id,
                            "blob_copy_unconfigured",
                            format!(
                                "Rails company_policy_document {rails_id} metadata imported without copying blob {source_key:?} \
                                 (configure a BlobCopier with Rails bucket credentials to copy blobs)"
                            ),
                        );
                    }
                }

                store_policies::create_document_with_timestamps(
                    &mut cx.target_tx,
                    cx.company_id,
                    NewCompanyPolicyDocument {
                        id: doc_id,
                        company_policy_id,
                        kind,
                        filename: &filename,
                        content_type,
                        file_size_bytes: size,
                        sha256: &sha256,
                        blob_key: &dest_key,
                        label: label.as_deref(),
                        extraction_result: extraction_result.as_ref(),
                        extraction_method: extraction_method.as_deref(),
                        extraction_version,
                        extraction_duration_ms,
                        archived_at,
                    },
                    created_at,
                    updated_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_BOOKS_COMPANY_POLICY_DOCUMENTS, rails_id, doc_id)
                    .await?;
                outcome.record_imported();
            }

            Ok(outcome)
        })
    }
}
