//! Imports Rails `books_payments` and `books_payment_applications` into
//! VisiBooks `payments` and `payment_applications`, recording ID mappings in
//! `import_id_map` under `"books_payments"` and `"books_payment_applications"`.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use visibooks_domain::Cents;
use visibooks_domain::payment::{
    self, ApplicationStatus, DEFAULT_CURRENCY, GlStatus, MAX_EXTERNAL_CHARS, MAX_FEE_DESCRIPTION_CHARS,
    MAX_GL_ERROR_CHARS, MAX_NOTES_CHARS, MAX_ORIGINATED_FROM_CHARS, MAX_PROCESSOR_CHARS, MAX_PROCESSOR_ID_CHARS,
    MAX_REASON_CHARS, MAX_REFERENCE_CHARS, PaymentMethod, PaymentStatus, ReceiptMode,
};
use visibooks_store::events::ActorKind;
use visibooks_store::payments::{self as store_payments, ImportPayment, ImportPaymentApplication, WriteError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::invoices::RAILS_TABLE_INVOICES;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_PAYMENTS: &str = "books_payments";
pub const RAILS_TABLE_PAYMENT_APPLICATIONS: &str = "books_payment_applications";
const RAILS_TABLE_MUTATION_DECISIONS: &str = "books_mutation_decisions";

pub struct PaymentsImporter;
pub struct PaymentApplicationsImporter;

fn clean_opt(
    rails_id: i64,
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
    outcome: &mut TableOutcome,
) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if trimmed.chars().count() > max_chars {
        outcome.flag(
            rails_id,
            "field_too_long",
            format!("Rails row {rails_id} {field} exceeds {max_chars} characters; truncated"),
        );
        Some(trimmed.chars().take(max_chars).collect())
    } else {
        Some(trimmed.to_owned())
    }
}

impl TableImporter for PaymentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_PAYMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_PAYMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_PAYMENTS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, contact_id,
                        received_at::timestamptz AS received_at,
                        amount_cents, currency, method, status,
                        payment_reference, notes, gross_amount_cents,
                        COALESCE(fee_cents, 0)::bigint AS fee_cents,
                        fee_account_id, fee_description, processor, processor_id,
                        journal_entry_id, gl_status, gl_error,
                        external_source, external_id,
                        external_created_at::timestamptz AS external_created_at,
                        external_updated_at::timestamptz AS external_updated_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_payments
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_contact_id: i64 = row.get("contact_id");
                let received_at: DateTime<Utc> = row.get("received_at");
                let raw_amount: i64 = row.get("amount_cents");
                let raw_currency: String = row.get("currency");
                let raw_method: i32 = row.get("method");
                let raw_status: i32 = row.get("status");
                let raw_ref: Option<String> = row.get("payment_reference");
                let raw_notes: Option<String> = row.get("notes");
                let raw_gross: Option<i64> = row.get("gross_amount_cents");
                let raw_fee: i64 = row.get("fee_cents");
                let rails_fee_acct_id: Option<i64> = row.get("fee_account_id");
                let raw_fee_desc: Option<String> = row.get("fee_description");
                let raw_processor: Option<String> = row.get("processor");
                let raw_processor_id: Option<String> = row.get("processor_id");
                let rails_je_id: Option<i64> = row.get("journal_entry_id");
                let raw_gl_status: Option<String> = row.get("gl_status");
                let raw_gl_error: Option<String> = row.get("gl_error");
                let raw_ext_source: Option<String> = row.get("external_source");
                let raw_ext_id: Option<String> = row.get("external_id");
                let external_created_at: Option<DateTime<Utc>> = row.get("external_created_at");
                let external_updated_at: Option<DateTime<Utc>> = row.get("external_updated_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(contact_id) = cx.lookup_id(RAILS_TABLE_CONTACTS, rails_contact_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_contact",
                        format!("Rails payment {rails_id} references contact {rails_contact_id} not found in import_id_map; skipped"),
                    );
                    continue;
                };

                if raw_amount <= 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "non_positive_amount",
                        format!("Rails payment {rails_id} has non-positive amount_cents={raw_amount}; skipped"),
                    );
                    continue;
                }
                let amount_cents = Cents(raw_amount);

                let status = match PaymentStatus::from_rails_enum(raw_status) {
                    Some(s) => s,
                    None if PaymentStatus::is_rails_refund_enum(raw_status) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unsupported_refund_status",
                            format!(
                                "Rails payment {rails_id} has refund status={raw_status} (SEAM #75: customer refunds not yet imported); skipped"
                            ),
                        );
                        continue;
                    }
                    None => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unknown_status",
                            format!("Rails payment {rails_id} has unknown status={raw_status}; skipped"),
                        );
                        continue;
                    }
                };

                let method = match PaymentMethod::from_rails_enum(raw_method) {
                    Some(m) => m,
                    None => {
                        outcome.flag(
                            rails_id,
                            "unknown_method",
                            format!("Rails payment {rails_id} has unknown method={raw_method}; defaulted to other"),
                        );
                        PaymentMethod::Other
                    }
                };

                let currency = match payment::normalize_currency(Some(&raw_currency)) {
                    Ok(c) => c,
                    Err(_) => {
                        outcome.flag(
                            rails_id,
                            "invalid_currency",
                            format!("Rails payment {rails_id} has invalid currency {raw_currency:?}; defaulted to {DEFAULT_CURRENCY}"),
                        );
                        DEFAULT_CURRENCY.to_owned()
                    }
                };

                let gross_amount_cents = match raw_gross {
                    Some(g) if g > 0 => Some(Cents(g)),
                    Some(g) => {
                        outcome.flag(
                            rails_id,
                            "invalid_gross_amount",
                            format!("Rails payment {rails_id} has non-positive gross_amount_cents={g}; cleared"),
                        );
                        None
                    }
                    None => None,
                };

                let fee_cents = if raw_fee < 0 || raw_fee > raw_amount {
                    outcome.flag(
                        rails_id,
                        "invalid_fee_cents",
                        format!(
                            "Rails payment {rails_id} has out-of-range fee_cents={raw_fee} for amount={raw_amount}; clamped"
                        ),
                    );
                    Cents(raw_fee.clamp(0, raw_amount))
                } else {
                    Cents(raw_fee)
                };

                let fee_account_id = match rails_fee_acct_id {
                    None => None,
                    Some(rid) => match cx.lookup_id(RAILS_TABLE_ACCOUNTS, rid).await? {
                        Some(uid) => Some(uid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_fee_account",
                                format!("Rails payment {rails_id} references fee_account_id={rid} not found; cleared"),
                            );
                            None
                        }
                    },
                };

                let journal_entry_id = match rails_je_id {
                    None => None,
                    Some(rid) => match cx.lookup_id(RAILS_TABLE_JOURNAL_ENTRIES, rid).await? {
                        Some(uid) => Some(uid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails payment {rails_id} references journal_entry_id={rid} not found; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let gl_status = match raw_gl_status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    None => None,
                    Some(raw) => match GlStatus::parse(raw) {
                        Some(s) => Some(s),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unknown_gl_status",
                                format!("Rails payment {rails_id} has unknown gl_status={raw:?}; cleared"),
                            );
                            None
                        }
                    },
                };

                // Infer intrinsic receipt_mode: any payment with a linked GL
                // entry or GL posting status was received through clearing;
                // otherwise A/R relief came from the bank deposit.
                let receipt_mode = if journal_entry_id.is_some() || gl_status.is_some() {
                    ReceiptMode::Clearing
                } else {
                    ReceiptMode::BankDeposit
                };

                let payment_reference = clean_opt(
                    rails_id,
                    raw_ref.as_deref(),
                    "payment_reference",
                    MAX_REFERENCE_CHARS,
                    &mut outcome,
                );
                let notes = clean_opt(rails_id, raw_notes.as_deref(), "notes", MAX_NOTES_CHARS, &mut outcome);
                let fee_description = clean_opt(
                    rails_id,
                    raw_fee_desc.as_deref(),
                    "fee_description",
                    MAX_FEE_DESCRIPTION_CHARS,
                    &mut outcome,
                );
                let processor = clean_opt(
                    rails_id,
                    raw_processor.as_deref(),
                    "processor",
                    MAX_PROCESSOR_CHARS,
                    &mut outcome,
                );
                let processor_id = clean_opt(
                    rails_id,
                    raw_processor_id.as_deref(),
                    "processor_id",
                    MAX_PROCESSOR_ID_CHARS,
                    &mut outcome,
                );
                let gl_error = clean_opt(
                    rails_id,
                    raw_gl_error.as_deref(),
                    "gl_error",
                    MAX_GL_ERROR_CHARS,
                    &mut outcome,
                );
                let external_source = clean_opt(
                    rails_id,
                    raw_ext_source.as_deref(),
                    "external_source",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );
                let external_id = clean_opt(
                    rails_id,
                    raw_ext_id.as_deref(),
                    "external_id",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );
                let originated_from = clean_opt(
                    rails_id,
                    external_source.as_deref(),
                    "originated_from",
                    MAX_ORIGINATED_FROM_CHARS,
                    &mut outcome,
                );

                let existing_id = cx.lookup_id(RAILS_TABLE_PAYMENTS, rails_id).await?;
                let imp = ImportPayment {
                    contact_id,
                    received_at,
                    amount_cents,
                    currency: &currency,
                    method,
                    status,
                    receipt_mode,
                    payment_reference: payment_reference.as_deref(),
                    notes: notes.as_deref(),
                    gross_amount_cents,
                    fee_cents,
                    fee_account_id,
                    fee_description: fee_description.as_deref(),
                    processor: processor.as_deref(),
                    processor_id: processor_id.as_deref(),
                    journal_entry_id,
                    gl_status,
                    gl_error: gl_error.as_deref(),
                    originated_from: originated_from.as_deref(),
                    external_source: external_source.as_deref(),
                    external_id: external_id.as_deref(),
                    external_created_at,
                    external_updated_at,
                    created_at,
                    updated_at,
                };

                match store_payments::import_upsert_payment_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((imported, upsert)) => {
                        cx.record_id(RAILS_TABLE_PAYMENTS, rails_id, imported.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails payment {rails_id} collides on external_source/external_id ({:?}/{:?}); skipped",
                                external_source, external_id
                            ),
                        );
                    }
                    Err(WriteError::DuplicateProcessorId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_processor_id",
                            format!(
                                "Rails payment {rails_id} collides on processor/processor_id ({:?}/{:?}); skipped",
                                processor, processor_id
                            ),
                        );
                    }
                    Err(
                        WriteError::DuplicateActiveApplication
                        | WriteError::ImmutableApplication
                        | WriteError::ImmutableRefund
                        | WriteError::ExceedsInvoiceTotal,
                    ) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails payment {rails_id} violated payment constraint; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for PaymentApplicationsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_PAYMENT_APPLICATIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_PAYMENT_APPLICATIONS);
            if !cx.rails_table_exists(RAILS_TABLE_PAYMENT_APPLICATIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT pa.id, pa.payment_id, pa.invoice_id, pa.amount_cents,
                        pa.lifecycle_status, pa.created_by_user_id,
                        pa.ended_at::timestamptz AS ended_at,
                        pa.ended_by_user_id, pa.end_reason,
                        pa.mutation_decision_id,
                        COALESCE(pa.evidence, '{}'::jsonb) AS evidence,
                        pa.created_at::timestamptz AS created_at,
                        pa.updated_at::timestamptz AS updated_at,
                        p.received_at::timestamptz AS payment_received_at
                 FROM books_payment_applications pa
                 LEFT JOIN books_payments p ON p.id = pa.payment_id
                 WHERE pa.owner_type = $1 AND pa.owner_id = $2
                 ORDER BY pa.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_payment_id: i64 = row.get("payment_id");
                let rails_invoice_id: i64 = row.get("invoice_id");
                let raw_amount: i64 = row.get("amount_cents");
                let raw_lifecycle: i32 = row.get("lifecycle_status");
                let rails_created_by: Option<i64> = row.get("created_by_user_id");
                let raw_ended_at: Option<DateTime<Utc>> = row.get("ended_at");
                let rails_ended_by: Option<i64> = row.get("ended_by_user_id");
                let raw_end_reason: Option<String> = row.get("end_reason");
                let rails_md_id: Option<i64> = row.get("mutation_decision_id");
                let evidence: Value = row.get("evidence");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");
                let payment_received_at: Option<DateTime<Utc>> = row.get("payment_received_at");

                let Some(payment_id) = cx.lookup_id(RAILS_TABLE_PAYMENTS, rails_payment_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_payment",
                        format!(
                            "Rails payment_application {rails_id} references payment {rails_payment_id} not found in import_id_map; skipped"
                        ),
                    );
                    continue;
                };

                let Some(invoice_id) = cx.lookup_id(RAILS_TABLE_INVOICES, rails_invoice_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_invoice",
                        format!(
                            "Rails payment_application {rails_id} references invoice {rails_invoice_id} not found in import_id_map; skipped"
                        ),
                    );
                    continue;
                };

                if raw_amount <= 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "non_positive_amount",
                        format!(
                            "Rails payment_application {rails_id} has non-positive amount_cents={raw_amount}; skipped"
                        ),
                    );
                    continue;
                }
                let amount_cents = Cents(raw_amount);

                let (status, fallback_reason) = match raw_lifecycle {
                    0 => (ApplicationStatus::Active, None),
                    1 => {
                        outcome.flag(
                            rails_id,
                            "reversed_mapped_to_voided",
                            format!(
                                "Rails payment_application {rails_id} had lifecycle_status=1 (reversed); imported as voided"
                            ),
                        );
                        (ApplicationStatus::Voided, Some("reversed"))
                    }
                    2 => (ApplicationStatus::Voided, Some("imported_voided")),
                    other => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "unknown_lifecycle_status",
                            format!(
                                "Rails payment_application {rails_id} has unknown lifecycle_status={other}; skipped"
                            ),
                        );
                        continue;
                    }
                };

                let applied_on = payment_received_at.unwrap_or(created_at).date_naive();

                let (created_by_kind, created_by_id) = match rails_created_by {
                    None => (None, None),
                    Some(uid) => match cx.lookup_id(RAILS_TABLE_USERS, uid).await? {
                        Some(pid) => (Some(ActorKind::Person), Some(pid)),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_created_by_user",
                                format!(
                                    "Rails payment_application {rails_id} created_by_user_id={uid} not found; cleared"
                                ),
                            );
                            (None, None)
                        }
                    },
                };

                let (voided_at, voided_by_kind, voided_by_id, void_reason) = if status == ApplicationStatus::Voided {
                    let vat = match raw_ended_at {
                        Some(t) => Some(t),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_voided_at",
                                format!(
                                    "Rails voided payment_application {rails_id} lacked ended_at; defaulted to updated_at"
                                ),
                            );
                            Some(updated_at)
                        }
                    };
                    let (vbk, vbi) = match rails_ended_by {
                        None => (None, None),
                        Some(uid) => match cx.lookup_id(RAILS_TABLE_USERS, uid).await? {
                            Some(pid) => (Some(ActorKind::Person), Some(pid)),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_ended_by_user",
                                    format!(
                                        "Rails payment_application {rails_id} ended_by_user_id={uid} not found; cleared"
                                    ),
                                );
                                (None, None)
                            }
                        },
                    };
                    let reason = match clean_opt(
                        rails_id,
                        raw_end_reason.as_deref(),
                        "end_reason",
                        MAX_REASON_CHARS,
                        &mut outcome,
                    ) {
                        Some(r) => Some(r),
                        None => {
                            let fb = fallback_reason.unwrap_or("imported_voided");
                            outcome.flag(
                                rails_id,
                                "missing_void_reason",
                                format!(
                                    "Rails voided payment_application {rails_id} lacked end_reason; defaulted to {fb:?}"
                                ),
                            );
                            Some(fb.to_owned())
                        }
                    };
                    (vat, vbk, vbi, reason)
                } else {
                    (None, None, None, None)
                };

                let mutation_decision_id = match rails_md_id {
                    None => None,
                    Some(rid) => match cx.lookup_id(RAILS_TABLE_MUTATION_DECISIONS, rid).await? {
                        Some(uid) => Some(uid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_mutation_decision",
                                format!(
                                    "Rails payment_application {rails_id} mutation_decision_id={rid} not found; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let existing_id = cx.lookup_id(RAILS_TABLE_PAYMENT_APPLICATIONS, rails_id).await?;
                let voided_on = voided_at.map(|ts| ts.date_naive().max(applied_on));
                let imp = ImportPaymentApplication {
                    payment_id,
                    invoice_id,
                    amount_cents,
                    applied_on,
                    status,
                    created_by_kind,
                    created_by_id,
                    voided_at,
                    voided_on,
                    voided_by_kind,
                    voided_by_id,
                    void_reason: void_reason.as_deref(),
                    mutation_decision_id,
                    evidence: &evidence,
                    created_at,
                    updated_at,
                };

                match store_payments::import_upsert_application_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((imported, upsert)) => {
                        cx.record_id(RAILS_TABLE_PAYMENT_APPLICATIONS, rails_id, imported.id)
                            .await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateActiveApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_active_application",
                            format!(
                                "Rails payment_application {rails_id} duplicates an active application for payment {rails_payment_id} and invoice {rails_invoice_id}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ImmutableApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "immutable_application_changed",
                            format!(
                                "Rails payment_application {rails_id} attempted to alter immutable fields of an already-imported row; skipped"
                            ),
                        );
                    }
                    Err(
                        WriteError::DuplicateExternalId
                        | WriteError::DuplicateProcessorId
                        | WriteError::ImmutableRefund,
                    ) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails payment_application {rails_id} violated constraint; skipped"),
                        );
                    }
                    Err(WriteError::ExceedsInvoiceTotal) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "exceeds_invoice_total",
                            format!(
                                "Rails payment_application {rails_id} would push active payments and credits on invoice {rails_invoice_id} past its total; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
