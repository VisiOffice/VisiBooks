//! Imports Rails `books_vendor_payments` and `books_bill_applications` into
//! VisiBooks `vendor_payments` and `bill_applications`, recording ID mappings
//! in `import_id_map` under `"books_vendor_payments"` and
//! `"books_bill_applications"`.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::payment::{ApplicationStatus, GlStatus};
use visibooks_domain::vendor_payment::{
    self, DEFAULT_CURRENCY, MAX_EXTERNAL_CHARS, MAX_GL_ERROR_CHARS, MAX_NOTES_CHARS, MAX_ORIGINATED_FROM_CHARS,
    MAX_REASON_CHARS, MAX_REFERENCE_CHARS, VendorPaymentMethod, VendorPaymentStatus,
};
use visibooks_store::events::ActorKind;
use visibooks_store::vendor_payments::{self as store_vp, ImportBillApplication, ImportVendorPayment, WriteError};

use crate::ImportContext;
use crate::importers::bills::RAILS_TABLE_BILLS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_VENDOR_PAYMENTS: &str = "books_vendor_payments";
pub const RAILS_TABLE_BILL_APPLICATIONS: &str = "books_bill_applications";
const RAILS_TABLE_MUTATION_DECISIONS: &str = "books_mutation_decisions";

pub struct VendorPaymentsImporter;
pub struct BillApplicationsImporter;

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

impl TableImporter for VendorPaymentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_VENDOR_PAYMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_VENDOR_PAYMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_VENDOR_PAYMENTS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, contact_id,
                        paid_at::timestamptz AS paid_at,
                        amount_cents, currency, method, status,
                        payment_reference, notes, duplicate_of_vendor_payment_id,
                        journal_entry_id, gl_status, gl_error,
                        external_source, external_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_vendor_payments
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            // Deferred self-links resolved after all vendor payments in the
            // company have been imported, so forward references succeed cleanly.
            let mut pending_duplicates: Vec<(i64, Uuid, i64, DateTime<Utc>)> = Vec::new();

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_contact_id: i64 = row.get("contact_id");
                let paid_at: DateTime<Utc> = row.get("paid_at");
                let raw_amount: i64 = row.get("amount_cents");
                let raw_currency: String = row.get("currency");
                let raw_method: i32 = row.get("method");
                let raw_status: i32 = row.get("status");
                let raw_ref: Option<String> = row.get("payment_reference");
                let raw_notes: Option<String> = row.get("notes");
                let rails_dup_id: Option<i64> = row.get("duplicate_of_vendor_payment_id");
                let rails_je_id: Option<i64> = row.get("journal_entry_id");
                let raw_gl_status: Option<String> = row.get("gl_status");
                let raw_gl_error: Option<String> = row.get("gl_error");
                let raw_ext_source: Option<String> = row.get("external_source");
                let raw_ext_id: Option<String> = row.get("external_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(contact_id) = cx.lookup_id(RAILS_TABLE_CONTACTS, rails_contact_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_contact",
                        format!(
                            "Rails vendor_payment {rails_id} references contact {rails_contact_id} not found in import_id_map; skipped"
                        ),
                    );
                    continue;
                };

                if raw_amount <= 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "non_positive_amount",
                        format!("Rails vendor_payment {rails_id} has non-positive amount_cents={raw_amount}; skipped"),
                    );
                    continue;
                }
                let amount_cents = Cents(raw_amount);

                let Some(status) = VendorPaymentStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails vendor_payment {rails_id} has unknown status={raw_status}; skipped"),
                    );
                    continue;
                };

                let method = match VendorPaymentMethod::from_rails_enum(raw_method) {
                    Some((m, None)) => m,
                    Some((m, Some(legacy))) => {
                        outcome.flag(
                            rails_id,
                            "legacy_method_mapped",
                            format!(
                                "Rails vendor_payment {rails_id} had legacy method={legacy:?} ({raw_method}); mapped to other"
                            ),
                        );
                        m
                    }
                    None => {
                        outcome.flag(
                            rails_id,
                            "unknown_method",
                            format!(
                                "Rails vendor_payment {rails_id} has unknown method={raw_method}; defaulted to other"
                            ),
                        );
                        VendorPaymentMethod::Other
                    }
                };

                let currency = match vendor_payment::normalize_currency(Some(&raw_currency)) {
                    Ok(c) => c,
                    Err(_) => {
                        outcome.flag(
                            rails_id,
                            "invalid_currency",
                            format!(
                                "Rails vendor_payment {rails_id} has invalid currency {raw_currency:?}; defaulted to {DEFAULT_CURRENCY}"
                            ),
                        );
                        DEFAULT_CURRENCY.to_owned()
                    }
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
                                    "Rails vendor_payment {rails_id} references journal_entry_id={rid} not found; cleared"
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
                                format!("Rails vendor_payment {rails_id} has unknown gl_status={raw:?}; cleared"),
                            );
                            None
                        }
                    },
                };

                let payment_reference = clean_opt(
                    rails_id,
                    raw_ref.as_deref(),
                    "payment_reference",
                    MAX_REFERENCE_CHARS,
                    &mut outcome,
                );
                let notes = clean_opt(rails_id, raw_notes.as_deref(), "notes", MAX_NOTES_CHARS, &mut outcome);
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

                // Resolve duplicate_of immediately if already in the map (e.g.
                // backward ref or re-import); otherwise defer to pass 2.
                let mut duplicate_of_vendor_payment_id = None;
                let mut defer_dup = None;
                if let Some(dup_rails_id) = rails_dup_id {
                    if dup_rails_id == rails_id {
                        outcome.flag(
                            rails_id,
                            "duplicate_of_self",
                            format!("Rails vendor_payment {rails_id} references itself as duplicate_of; cleared"),
                        );
                    } else if let Some(uid) = cx.lookup_id(RAILS_TABLE_VENDOR_PAYMENTS, dup_rails_id).await? {
                        duplicate_of_vendor_payment_id = Some(uid);
                    } else {
                        defer_dup = Some(dup_rails_id);
                    }
                }

                let existing_id = cx.lookup_id(RAILS_TABLE_VENDOR_PAYMENTS, rails_id).await?;
                let imp = ImportVendorPayment {
                    contact_id,
                    paid_at,
                    amount_cents,
                    currency: &currency,
                    method,
                    status,
                    payment_reference: payment_reference.as_deref(),
                    notes: notes.as_deref(),
                    duplicate_of_vendor_payment_id,
                    journal_entry_id,
                    gl_status,
                    gl_error: gl_error.as_deref(),
                    originated_from: originated_from.as_deref(),
                    external_source: external_source.as_deref(),
                    external_id: external_id.as_deref(),
                    created_at,
                    updated_at,
                };

                match store_vp::import_upsert_vendor_payment_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((imported, upsert)) => {
                        cx.record_id(RAILS_TABLE_VENDOR_PAYMENTS, rails_id, imported.id).await?;
                        outcome.record_upsert(upsert);
                        if let Some(dup_rails_id) = defer_dup {
                            pending_duplicates.push((rails_id, imported.id, dup_rails_id, updated_at));
                        }
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails vendor_payment {rails_id} collides on external_source/external_id ({:?}/{:?}); skipped",
                                external_source, external_id
                            ),
                        );
                    }
                    Err(WriteError::DuplicateActiveApplication | WriteError::ImmutableApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails vendor_payment {rails_id} violated vendor_payment constraint; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            // Pass 2: link forward `duplicate_of_vendor_payment_id` references.
            for (rails_id, vp_id, dup_rails_id, updated_at) in pending_duplicates {
                match cx.lookup_id(RAILS_TABLE_VENDOR_PAYMENTS, dup_rails_id).await? {
                    Some(target_id) if target_id != vp_id => {
                        store_vp::import_set_duplicate_of(&mut cx.target_tx, vp_id, Some(target_id), updated_at)
                            .await?;
                    }
                    _ => {
                        outcome.flag(
                            rails_id,
                            "missing_duplicate_of",
                            format!(
                                "Rails vendor_payment {rails_id} references duplicate_of_vendor_payment_id={dup_rails_id} not found; cleared"
                            ),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for BillApplicationsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BILL_APPLICATIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BILL_APPLICATIONS);
            if !cx.rails_table_exists(RAILS_TABLE_BILL_APPLICATIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT ba.id, ba.vendor_payment_id, ba.bill_id, ba.amount_cents,
                        ba.lifecycle_status, ba.created_by_user_id,
                        ba.ended_at::timestamptz AS ended_at,
                        ba.ended_by_user_id, ba.end_reason,
                        ba.mutation_decision_id,
                        COALESCE(ba.evidence, '{}'::jsonb) AS evidence,
                        ba.created_at::timestamptz AS created_at,
                        ba.updated_at::timestamptz AS updated_at,
                        vp.paid_at::timestamptz AS payment_paid_at
                 FROM books_bill_applications ba
                 LEFT JOIN books_vendor_payments vp ON vp.id = ba.vendor_payment_id
                 WHERE ba.owner_type = $1 AND ba.owner_id = $2
                 ORDER BY ba.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_vp_id: i64 = row.get("vendor_payment_id");
                let rails_bill_id: i64 = row.get("bill_id");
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
                let payment_paid_at: Option<DateTime<Utc>> = row.get("payment_paid_at");

                let Some(vendor_payment_id) = cx.lookup_id(RAILS_TABLE_VENDOR_PAYMENTS, rails_vp_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_vendor_payment",
                        format!(
                            "Rails bill_application {rails_id} references vendor_payment {rails_vp_id} not found in import_id_map; skipped"
                        ),
                    );
                    continue;
                };

                let Some(bill_id) = cx.lookup_id(RAILS_TABLE_BILLS, rails_bill_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_bill",
                        format!(
                            "Rails bill_application {rails_id} references bill {rails_bill_id} not found in import_id_map; skipped"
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
                            "Rails bill_application {rails_id} has non-positive amount_cents={raw_amount}; skipped"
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
                                "Rails bill_application {rails_id} had lifecycle_status=1 (reversed); imported as voided"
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
                            format!("Rails bill_application {rails_id} has unknown lifecycle_status={other}; skipped"),
                        );
                        continue;
                    }
                };

                let applied_on = payment_paid_at.unwrap_or(created_at).date_naive();

                let (created_by_kind, created_by_id) = match rails_created_by {
                    None => (None, None),
                    Some(uid) => match cx.lookup_id(RAILS_TABLE_USERS, uid).await? {
                        Some(pid) => (Some(ActorKind::Person), Some(pid)),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_created_by_user",
                                format!(
                                    "Rails bill_application {rails_id} created_by_user_id={uid} not found; cleared"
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
                                    "Rails voided bill_application {rails_id} lacked ended_at; defaulted to updated_at"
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
                                        "Rails bill_application {rails_id} ended_by_user_id={uid} not found; cleared"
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
                                    "Rails voided bill_application {rails_id} lacked end_reason; defaulted to {fb:?}"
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
                                    "Rails bill_application {rails_id} mutation_decision_id={rid} not found; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let existing_id = cx.lookup_id(RAILS_TABLE_BILL_APPLICATIONS, rails_id).await?;
                let voided_on = voided_at.map(|ts| ts.date_naive().max(applied_on));
                let imp = ImportBillApplication {
                    vendor_payment_id,
                    bill_id,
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

                match store_vp::import_upsert_bill_application_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((imported, upsert)) => {
                        cx.record_id(RAILS_TABLE_BILL_APPLICATIONS, rails_id, imported.id)
                            .await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateActiveApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_active_application",
                            format!(
                                "Rails bill_application {rails_id} duplicates an active application for vendor_payment {rails_vp_id} and bill {rails_bill_id}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ImmutableApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "immutable_application_changed",
                            format!(
                                "Rails bill_application {rails_id} attempted to alter immutable fields of an already-imported row; skipped"
                            ),
                        );
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails bill_application {rails_id} violated constraint; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
