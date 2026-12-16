//! Imports Rails `books_escrow_changes` and `books_loan_payments` (team-owned
//! via their parent `books_loans` row) into VisiBooks `escrow_changes` and
//! `loan_payments`, recording ID mappings in `import_id_map`.
//!
//! Runs after `books_loans`, `books_loan_schedule_periods`,
//! `books_journal_entries`, `books_imported_transactions`, and `users`.
//! Bad or orphaned rows are flagged and skipped without aborting the company
//! import.

use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::attachment::{self, AllowedContentType, MAX_ATTACHMENT_BYTES};
use visibooks_domain::loan::MAX_NOTES_CHARS;
use visibooks_domain::loan_payment::{LoanPaymentLifecycleStatus, MAX_END_REASON_CHARS};
use visibooks_store::events::ActorKind;
use visibooks_store::loan_payments::{
    self as store_lp, ImportEscrowChange, ImportLoanPayment, WriteError as LpWriteError,
};
use visibooks_store::new_id;

use crate::ImportContext;
use crate::blobs::{BlobCopier, CopyBlobRequest};
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::loans::RAILS_TABLE_LOANS;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_ESCROW_CHANGES: &str = "books_escrow_changes";
pub const RAILS_TABLE_LOAN_PAYMENTS: &str = "books_loan_payments";
const RAILS_TABLE_MUTATION_DECISIONS: &str = "books_mutation_decisions";

pub struct EscrowChangesImporter {
    copier: Option<Arc<dyn BlobCopier>>,
}

impl Default for EscrowChangesImporter {
    fn default() -> Self {
        Self::new()
    }
}

impl EscrowChangesImporter {
    pub fn new() -> Self {
        Self { copier: None }
    }

    pub fn with_copier(copier: Arc<dyn BlobCopier>) -> Self {
        Self { copier: Some(copier) }
    }
}

pub struct LoanPaymentsImporter;

fn normalize_opt_trimmed(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

impl TableImporter for EscrowChangesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_ESCROW_CHANGES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_ESCROW_CHANGES);
            if !cx.rails_table_exists(RAILS_TABLE_ESCROW_CHANGES).await?
                || !cx.rails_table_exists(RAILS_TABLE_LOANS).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT ec.id, ec.loan_id, ec.effective_date, ec.monthly_escrow_minor,
                        ec.notes, ec.filename, ec.sha256, ec.pdf_blob_key,
                        ec.archived_at::timestamptz AS archived_at,
                        ec.created_at::timestamptz AS created_at,
                        ec.updated_at::timestamptz AS updated_at
                 FROM books_escrow_changes ec
                 JOIN books_loans l ON l.id = ec.loan_id
                 WHERE l.owner_type = $1 AND l.owner_id = $2
                 ORDER BY ec.loan_id, ec.effective_date, ec.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_ESCROW_CHANGES).await?;
            let loan_map = cx.load_id_map(RAILS_TABLE_LOANS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_loan_id: i64 = row.get("loan_id");
                let effective_date: NaiveDate = row.get("effective_date");
                let monthly_escrow_minor = Cents(row.get::<i64, _>("monthly_escrow_minor"));
                let raw_notes: Option<String> = row.get("notes");
                let raw_filename: Option<String> = row.get("filename");
                let raw_sha256: Option<String> = row.get("sha256");
                let raw_pdf_blob_key: Option<String> = row.get("pdf_blob_key");
                let archived_at: Option<DateTime<Utc>> = row.get("archived_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&loan_id) = loan_map.get(&rails_loan_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_loan",
                        format!(
                            "Rails escrow_change {rails_id} references unimported loan_id {rails_loan_id}; skipped"
                        ),
                    );
                    continue;
                };

                if !monthly_escrow_minor.is_positive() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_monthly_escrow",
                        format!(
                            "Rails escrow_change {rails_id} has non-positive monthly_escrow_minor {}; skipped",
                            monthly_escrow_minor.0
                        ),
                    );
                    continue;
                }

                let notes = match normalize_opt_trimmed(raw_notes) {
                    Some(s) if s.chars().count() > MAX_NOTES_CHARS => {
                        outcome.flag(
                            rails_id,
                            "field_too_long",
                            format!("Rails escrow_change {rails_id} notes exceeds {MAX_NOTES_CHARS} chars; truncated"),
                        );
                        Some(s.chars().take(MAX_NOTES_CHARS).collect())
                    }
                    other => other,
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let target_id = existing_id.unwrap_or_else(new_id);

                let source_key = normalize_opt_trimmed(raw_pdf_blob_key);
                let mut filename: Option<String> = None;
                let mut sha256: Option<String> = None;
                let mut blob_key: Option<String> = None;
                let mut file_size_bytes: Option<i64> = None;

                if let Some(ref src_key) = source_key {
                    let valid_sha = raw_sha256.as_deref().and_then(attachment::normalize_sha256);
                    if let Some(norm_sha) = valid_sha {
                        let clean_name = raw_filename
                            .as_deref()
                            .and_then(|f| attachment::validate_filename(f).ok())
                            .unwrap_or_else(|| "escrow_notice.pdf".to_owned());
                        let dest_key = format!("companies/{}/escrow_changes/{loan_id}/{target_id}.pdf", cx.company_id);

                        if existing_id.is_none() {
                            match &self.copier {
                                Some(copier) => {
                                    if !cx.dry_run {
                                        let req = CopyBlobRequest {
                                            source_key: src_key,
                                            archived: archived_at.is_some(),
                                            dest_key: &dest_key,
                                            content_type: AllowedContentType::Pdf.as_str(),
                                            expected_sha256: &norm_sha,
                                            expected_byte_size: None,
                                            max_bytes: Some(MAX_ATTACHMENT_BYTES),
                                        };
                                        match copier.copy_blob(req).await {
                                            Ok(copied) => {
                                                cx.defer_blob_delete_on_rollback(copier.clone(), dest_key.clone());
                                                file_size_bytes = i64::try_from(copied.byte_size).ok();
                                            }
                                            Err(err) => {
                                                outcome.flag(
                                                    rails_id,
                                                    "blob_copy_failed",
                                                    format!(
                                                        "Rails escrow_change {rails_id} failed to copy PDF blob {src_key:?}: {err}; imported metadata without PDF"
                                                    ),
                                                );
                                                // Import the escrow change without broken PDF metadata.
                                                let (ec_id, upsert) = store_lp::import_upsert_escrow_change(
                                                    &mut cx.target_tx,
                                                    cx.company_id,
                                                    existing_id,
                                                    ImportEscrowChange {
                                                        id: target_id,
                                                        loan_id,
                                                        effective_date,
                                                        monthly_escrow_minor,
                                                        notes: notes.as_deref(),
                                                        filename: None,
                                                        sha256: None,
                                                        blob_key: None,
                                                        file_size_bytes: None,
                                                        created_at,
                                                        updated_at,
                                                    },
                                                )
                                                .await
                                                .map_err(|e| anyhow::anyhow!("{e}"))?;
                                                cx.record_id(RAILS_TABLE_ESCROW_CHANGES, rails_id, ec_id).await?;
                                                outcome.record_upsert(upsert);
                                                continue;
                                            }
                                        }
                                    }
                                }
                                None => {
                                    outcome.flag(
                                        rails_id,
                                        "blob_copy_unconfigured",
                                        format!(
                                            "Rails escrow_change {rails_id} PDF metadata imported without copying blob {src_key:?}"
                                        ),
                                    );
                                }
                            }
                        }

                        filename = Some(clean_name);
                        sha256 = Some(norm_sha);
                        blob_key = Some(dest_key);
                    } else {
                        outcome.flag(
                            rails_id,
                            "invalid_sha256",
                            format!(
                                "Rails escrow_change {rails_id} has invalid or missing sha256 for PDF {src_key:?}; imported without PDF"
                            ),
                        );
                    }
                }

                match store_lp::import_upsert_escrow_change(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportEscrowChange {
                        id: target_id,
                        loan_id,
                        effective_date,
                        monthly_escrow_minor,
                        notes: notes.as_deref(),
                        filename: filename.as_deref(),
                        sha256: sha256.as_deref(),
                        blob_key: blob_key.as_deref(),
                        file_size_bytes,
                        created_at,
                        updated_at,
                    },
                )
                .await
                {
                    Ok((ec_id, upsert)) => {
                        cx.record_id(RAILS_TABLE_ESCROW_CHANGES, rails_id, ec_id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(LpWriteError::Db(err)) => return Err(err),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_constraint_error",
                            format!("Rails escrow_change {rails_id} failed constraint: {other}; skipped"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for LoanPaymentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_LOAN_PAYMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_LOAN_PAYMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_LOAN_PAYMENTS).await?
                || !cx.rails_table_exists(RAILS_TABLE_LOANS).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT lp.id, lp.loan_id, lp.period_number, lp.payment_date,
                        lp.interest_minor, lp.principal_minor, lp.extra_principal_minor,
                        lp.escrow_minor, lp.total_minor, lp.journal_entry_id,
                        lp.lifecycle_status, lp.created_by_user_id, lp.ended_by_user_id,
                        lp.ended_at::timestamptz AS ended_at, lp.end_reason,
                        lp.mutation_decision_id, lp.evidence, lp.notes,
                        lp.created_at::timestamptz AS created_at,
                        lp.updated_at::timestamptz AS updated_at
                 FROM books_loan_payments lp
                 JOIN books_loans l ON l.id = lp.loan_id
                 WHERE l.owner_type = $1 AND l.owner_id = $2
                 ORDER BY lp.loan_id, lp.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_LOAN_PAYMENTS).await?;
            let loan_map = cx.load_id_map(RAILS_TABLE_LOANS).await?;
            let je_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;
            let decision_map = cx.load_id_map(RAILS_TABLE_MUTATION_DECISIONS).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_loan_id: i64 = row.get("loan_id");
                let period_number: Option<i32> = row.get("period_number");
                let payment_date: NaiveDate = row.get("payment_date");
                let interest_minor = Cents(row.get::<i64, _>("interest_minor"));
                let principal_minor = Cents(row.get::<i64, _>("principal_minor"));
                let extra_principal_minor = Cents(row.get::<i64, _>("extra_principal_minor"));
                let escrow_minor = Cents(row.get::<i64, _>("escrow_minor"));
                let total_minor = Cents(row.get::<i64, _>("total_minor"));
                let rails_je_id: Option<i64> = row.get("journal_entry_id");
                let raw_status: i32 = row.get("lifecycle_status");
                let rails_created_by: Option<i64> = row.get("created_by_user_id");
                let rails_ended_by: Option<i64> = row.get("ended_by_user_id");
                let raw_ended_at: Option<DateTime<Utc>> = row.get("ended_at");
                let raw_end_reason: Option<String> = row.get("end_reason");
                let rails_decision_id: Option<i64> = row.get("mutation_decision_id");
                let raw_evidence: Option<Value> = row.get("evidence");
                let raw_notes: Option<String> = row.get("notes");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&loan_id) = loan_map.get(&rails_loan_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_loan",
                        format!("Rails loan_payment {rails_id} references unimported loan_id {rails_loan_id}; skipped"),
                    );
                    continue;
                };

                let Some(lifecycle_status) = LoanPaymentLifecycleStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_lifecycle_status",
                        format!("Rails loan_payment {rails_id} has unknown lifecycle_status {raw_status}; skipped"),
                    );
                    continue;
                };

                if !total_minor.is_positive()
                    || interest_minor.is_negative()
                    || principal_minor.is_negative()
                    || extra_principal_minor.is_negative()
                    || escrow_minor.is_negative()
                    || interest_minor + principal_minor + extra_principal_minor + escrow_minor != total_minor
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_payment_amounts",
                        format!("Rails loan_payment {rails_id} has invalid or unbalanced payment amounts; skipped"),
                    );
                    continue;
                }

                if period_number.is_none()
                    && (!interest_minor.is_zero()
                        || !principal_minor.is_zero()
                        || !escrow_minor.is_zero()
                        || extra_principal_minor != total_minor)
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_principal_only_payment",
                        format!(
                            "Rails loan_payment {rails_id} is principal-only but not 100% extra_principal; skipped"
                        ),
                    );
                    continue;
                }

                let journal_entry_id = match rails_je_id {
                    None => None,
                    Some(rje) => match je_map.get(&rje).copied() {
                        Some(id) => Some(id),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails loan_payment {rails_id} references unimported journal_entry_id {rje}; imported without journal link"
                                ),
                            );
                            None
                        }
                    },
                };

                let (created_by_kind, created_by_id) = match rails_created_by {
                    None => (None, None),
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(pid) => (Some(ActorKind::Person), Some(pid)),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_actor",
                                format!(
                                    "Rails loan_payment {rails_id} created_by_user_id {uid} not in import_id_map; cleared"
                                ),
                            );
                            (None, None)
                        }
                    },
                };

                let (ended_by_kind, ended_by_id) = match rails_ended_by {
                    None => (None, None),
                    Some(uid) => match users_map.get(&uid).copied() {
                        Some(pid) => (Some(ActorKind::Person), Some(pid)),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_actor",
                                format!(
                                    "Rails loan_payment {rails_id} ended_by_user_id {uid} not in import_id_map; cleared"
                                ),
                            );
                            (None, None)
                        }
                    },
                };

                let ended_at = if lifecycle_status.is_active() {
                    if raw_ended_at.is_some() {
                        outcome.flag(
                            rails_id,
                            "unexpected_ended_at",
                            format!("Rails active loan_payment {rails_id} had ended_at set; cleared"),
                        );
                    }
                    None
                } else {
                    match raw_ended_at {
                        Some(ts) => Some(ts),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_ended_at",
                                format!(
                                    "Rails {lifecycle_status} loan_payment {rails_id} missing ended_at; defaulted to updated_at"
                                ),
                            );
                            Some(updated_at)
                        }
                    }
                };

                let end_reason = match normalize_opt_trimmed(raw_end_reason) {
                    Some(s) if s.chars().count() > MAX_END_REASON_CHARS => {
                        outcome.flag(
                            rails_id,
                            "field_too_long",
                            format!(
                                "Rails loan_payment {rails_id} end_reason exceeds {MAX_END_REASON_CHARS} chars; truncated"
                            ),
                        );
                        Some(s.chars().take(MAX_END_REASON_CHARS).collect())
                    }
                    other => other,
                };

                let mutation_decision_id = match rails_decision_id {
                    None => None,
                    Some(rdid) => match decision_map.get(&rdid).copied() {
                        Some(did) => Some(did),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_mutation_decision",
                                format!(
                                    "Rails loan_payment {rails_id} mutation_decision_id {rdid} not in import_id_map; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let notes = match normalize_opt_trimmed(raw_notes) {
                    Some(s) if s.chars().count() > MAX_NOTES_CHARS => {
                        outcome.flag(
                            rails_id,
                            "field_too_long",
                            format!("Rails loan_payment {rails_id} notes exceeds {MAX_NOTES_CHARS} chars; truncated"),
                        );
                        Some(s.chars().take(MAX_NOTES_CHARS).collect())
                    }
                    other => other,
                };

                let evidence = raw_evidence.unwrap_or_else(|| json!({}));
                let existing_id = existing_map.get(&rails_id).copied();

                match store_lp::import_upsert_loan_payment(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportLoanPayment {
                        loan_id,
                        period_number,
                        payment_date,
                        interest_minor,
                        principal_minor,
                        extra_principal_minor,
                        escrow_minor,
                        total_minor,
                        journal_entry_id,
                        imported_transaction_id: None,
                        escrow_change_id: None,
                        lifecycle_status,
                        created_by_kind,
                        created_by_id,
                        ended_by_kind,
                        ended_by_id,
                        ended_at,
                        end_reason: end_reason.as_deref(),
                        mutation_decision_id,
                        evidence: &evidence,
                        notes: notes.as_deref(),
                        created_at,
                        updated_at,
                    },
                )
                .await
                {
                    Ok((lp_id, upsert)) => {
                        cx.record_id(RAILS_TABLE_LOAN_PAYMENTS, rails_id, lp_id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(LpWriteError::DuplicateActivePeriod) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_active_period",
                            format!(
                                "Rails loan_payment {rails_id} collides with an existing active payment for period {:?}; skipped",
                                period_number
                            ),
                        );
                    }
                    Err(LpWriteError::Db(err)) => return Err(err),
                    Err(other) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "import_constraint_error",
                            format!("Rails loan_payment {rails_id} failed constraint: {other}; skipped"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}
