//! Imports Rails `books_credit_notes`, `books_credit_note_lines`, and
//! `books_credit_applications` into VisiBooks `credit_notes`,
//! `credit_note_lines`, and `credit_note_applications`, recording ID mappings
//! in `import_id_map`.
//!
//! Credit notes and their lines are imported together so posted and void credit
//! notes are inserted as drafts, populated with their lines, and transitioned
//! to their target status while respecting database immutability triggers.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::credit_note::{
    self, CreditNoteStatus, DEFAULT_CURRENCY, MAX_CREDIT_NOTE_NUMBER_CHARS, MAX_DESCRIPTION_CHARS, MAX_EXTERNAL_CHARS,
    MAX_NOTES_CHARS, MAX_ORIGINATED_FROM_CHARS, MAX_REASON_CHARS,
};
use visibooks_domain::invoice::{self, InvoiceLineCalcInput, Quantity};
use visibooks_domain::payment::ApplicationStatus;
use visibooks_store::credit_notes::{
    self as store_credit_notes, ImportCreditNote, ImportCreditNoteApplication, ImportCreditNoteLine, WriteError,
};
use visibooks_store::new_id;
use visibooks_store::tax_rates::{self as store_tax_rates, TaxRateFilter};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::invoices::RAILS_TABLE_INVOICES;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::payments::RAILS_TABLE_PAYMENTS;
use crate::importers::services::RAILS_TABLE_TAX_RATES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_CREDIT_NOTES: &str = "books_credit_notes";
pub const RAILS_TABLE_CREDIT_NOTE_LINES: &str = "books_credit_note_lines";
pub const RAILS_TABLE_CREDIT_APPLICATIONS: &str = "books_credit_applications";

pub struct CreditNotesImporter;
pub struct CreditNoteApplicationsImporter;

struct RailsLineRow {
    id: i64,
    position: i32,
    description: Option<String>,
    quantity: String,
    unit_price_cents: i64,
    amount_cents: i64,
    tax_rate_id: Option<i64>,
    tax_rate_bps_snapshot: Option<i32>,
    tax_amount_cents: i64,
    revenue_account_id: Option<i64>,
    external_source: Option<String>,
    external_id: Option<String>,
    external_created_at: Option<DateTime<Utc>>,
    external_updated_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

struct OwnedPreparedLine {
    rails_id: i64,
    id: Uuid,
    position: i32,
    description: String,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_amount_cents: Cents,
    revenue_account_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
    external_created_at: Option<DateTime<Utc>>,
    external_updated_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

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

impl TableImporter for CreditNotesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_CREDIT_NOTES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_CREDIT_NOTES);
            if !cx.rails_table_exists(RAILS_TABLE_CREDIT_NOTES).await? {
                return Ok(outcome);
            }

            let cn_rows = sqlx::query(
                "SELECT id, contact_id, credit_note_number, status, issue_date, currency,
                        reason, notes, subtotal_cents, total_cents,
                        amount_applied_cents, balance_remaining_cents,
                        refunded_payment_id, journal_entry_id,
                        posted_at::timestamptz AS posted_at,
                        voided_at::timestamptz AS voided_at,
                        external_source, external_id,
                        external_created_at::timestamptz AS external_created_at,
                        external_updated_at::timestamptz AS external_updated_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_credit_notes
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if cn_rows.is_empty() {
                return Ok(outcome);
            }

            let mut lines_by_cn: HashMap<i64, Vec<RailsLineRow>> = HashMap::new();
            if cx.rails_table_exists(RAILS_TABLE_CREDIT_NOTE_LINES).await? {
                let line_rows = sqlx::query(
                    "SELECT l.id, l.credit_note_id, l.position, l.description,
                            l.quantity::text AS quantity,
                            l.unit_price_cents, l.amount_cents,
                            l.tax_rate_id, l.tax_rate_bps_snapshot,
                            l.tax_amount_cents::bigint AS tax_amount_cents,
                            l.revenue_account_id,
                            l.external_source, l.external_id,
                            l.external_created_at::timestamptz AS external_created_at,
                            l.external_updated_at::timestamptz AS external_updated_at,
                            l.created_at::timestamptz AS created_at,
                            l.updated_at::timestamptz AS updated_at
                     FROM books_credit_note_lines l
                     JOIN books_credit_notes cn ON cn.id = l.credit_note_id
                     WHERE cn.owner_type = $1 AND cn.owner_id = $2
                     ORDER BY l.credit_note_id, l.position, l.id",
                )
                .bind(cx.rails_owner_type)
                .bind(cx.rails_company_id)
                .fetch_all(&mut *cx.rails_tx)
                .await?;

                for lr in line_rows {
                    let cn_id: i64 = lr.get("credit_note_id");
                    lines_by_cn.entry(cn_id).or_default().push(RailsLineRow {
                        id: lr.get("id"),
                        position: lr.get("position"),
                        description: lr.get("description"),
                        quantity: lr.get("quantity"),
                        unit_price_cents: lr.get("unit_price_cents"),
                        amount_cents: lr.get("amount_cents"),
                        tax_rate_id: lr.get("tax_rate_id"),
                        tax_rate_bps_snapshot: lr.get("tax_rate_bps_snapshot"),
                        tax_amount_cents: lr.get("tax_amount_cents"),
                        revenue_account_id: lr.get("revenue_account_id"),
                        external_source: lr.get("external_source"),
                        external_id: lr.get("external_id"),
                        external_created_at: lr.get("external_created_at"),
                        external_updated_at: lr.get("external_updated_at"),
                        created_at: lr.get("created_at"),
                        updated_at: lr.get("updated_at"),
                    });
                }
            }

            let existing_cn_map = cx.load_id_map(RAILS_TABLE_CREDIT_NOTES).await?;
            let existing_line_map = cx.load_id_map(RAILS_TABLE_CREDIT_NOTE_LINES).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let tax_rate_map = cx.load_id_map(RAILS_TABLE_TAX_RATES).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let journal_entry_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let payment_map = cx.load_id_map(RAILS_TABLE_PAYMENTS).await?;

            let all_tax_rates = store_tax_rates::list(
                &mut cx.target_tx,
                TaxRateFilter {
                    include_archived: true,
                    ..Default::default()
                },
            )
            .await?;
            let tax_rate_millipercent_by_id: HashMap<Uuid, i32> = all_tax_rates
                .into_iter()
                .map(|tr| (tr.id, tr.rate_millipercent))
                .collect();

            for row in cn_rows {
                let rails_id: i64 = row.get("id");
                let rails_contact_id: i64 = row.get("contact_id");
                let raw_number: Option<String> = row.get("credit_note_number");
                let raw_status: i32 = row.get("status");
                let issue_date: NaiveDate = row.get("issue_date");
                let raw_currency: String = row.get("currency");
                let raw_reason: Option<String> = row.get("reason");
                let raw_notes: Option<String> = row.get("notes");
                let raw_subtotal: i64 = row.get("subtotal_cents");
                let raw_total: i64 = row.get("total_cents");
                let raw_applied: i64 = row.get("amount_applied_cents");
                let raw_remaining: i64 = row.get("balance_remaining_cents");
                let rails_refunded_payment_id: Option<i64> = row.get("refunded_payment_id");
                let rails_je_id: Option<i64> = row.get("journal_entry_id");
                let posted_at: Option<DateTime<Utc>> = row.get("posted_at");
                let voided_at: Option<DateTime<Utc>> = row.get("voided_at");
                let raw_ext_source: Option<String> = row.get("external_source");
                let raw_ext_id: Option<String> = row.get("external_id");
                let external_created_at: Option<DateTime<Utc>> = row.get("external_created_at");
                let external_updated_at: Option<DateTime<Utc>> = row.get("external_updated_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(contact_id) = contact_map.get(&rails_contact_id).copied() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_contact",
                        format!(
                            "Rails credit_note {rails_id} references contact {rails_contact_id} not found in import_id_map; skipped"
                        ),
                    );
                    continue;
                };

                let Some(status) = CreditNoteStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails credit_note {rails_id} has unknown status={raw_status}; skipped"),
                    );
                    continue;
                };

                if raw_subtotal < 0 || raw_total < 0 || raw_applied < 0 || raw_remaining < 0 || raw_applied > raw_total
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_amounts",
                        format!(
                            "Rails credit_note {rails_id} has invalid amounts (subtotal={raw_subtotal}, total={raw_total}, applied={raw_applied}, remaining={raw_remaining}); skipped"
                        ),
                    );
                    continue;
                }

                let currency = match invoice::normalize_currency(Some(&raw_currency)) {
                    Ok(c) => c,
                    Err(_) => {
                        outcome.flag(
                            rails_id,
                            "invalid_currency",
                            format!(
                                "Rails credit_note {rails_id} has invalid currency {raw_currency:?}; defaulted to {DEFAULT_CURRENCY}"
                            ),
                        );
                        DEFAULT_CURRENCY.to_owned()
                    }
                };

                let credit_note_number = clean_opt(
                    rails_id,
                    raw_number.as_deref(),
                    "credit_note_number",
                    MAX_CREDIT_NOTE_NUMBER_CHARS,
                    &mut outcome,
                );
                let reason = clean_opt(
                    rails_id,
                    raw_reason.as_deref(),
                    "reason",
                    MAX_REASON_CHARS,
                    &mut outcome,
                );
                let notes = clean_opt(rails_id, raw_notes.as_deref(), "notes", MAX_NOTES_CHARS, &mut outcome);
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

                let journal_entry_id = match rails_je_id {
                    None => None,
                    Some(je_id) => match journal_entry_map.get(&je_id).copied() {
                        Some(uid) => Some(uid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails credit_note {rails_id} references unimported journal_entry_id {je_id}; imported with journal_entry_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let refunded_payment_id = match rails_refunded_payment_id {
                    None => None,
                    Some(pid) => match payment_map.get(&pid).copied() {
                        Some(uid) => Some(uid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_refunded_payment",
                                format!(
                                    "Rails credit_note {rails_id} references unimported refunded_payment_id {pid}; imported with refunded_payment_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                // Prepare lines.
                let raw_lines = lines_by_cn.remove(&rails_id).unwrap_or_default();
                let mut prepared_lines = Vec::with_capacity(raw_lines.len());
                let mut calc_inputs = Vec::with_capacity(raw_lines.len());
                let mut lines_tax_sum: i64 = 0;

                for lr in raw_lines {
                    let description = match lr.description.as_deref().map(str::trim) {
                        Some(d) if !d.is_empty() => {
                            if d.chars().count() > MAX_DESCRIPTION_CHARS {
                                outcome.flag(
                                    rails_id,
                                    "line_field_too_long",
                                    format!(
                                        "Rails credit_note {rails_id} line {} description exceeds {MAX_DESCRIPTION_CHARS} chars; truncated",
                                        lr.id
                                    ),
                                );
                                d.chars().take(MAX_DESCRIPTION_CHARS).collect()
                            } else {
                                d.to_owned()
                            }
                        }
                        _ => {
                            outcome.flag(
                                rails_id,
                                "invalid_line_description",
                                format!(
                                    "Rails credit_note {rails_id} line {} has blank description; line skipped",
                                    lr.id
                                ),
                            );
                            continue;
                        }
                    };

                    let quantity = match lr.quantity.parse::<Quantity>() {
                        Ok(q) => q,
                        Err(_) => {
                            outcome.flag(
                                rails_id,
                                "invalid_line_quantity",
                                format!(
                                    "Rails credit_note {rails_id} line {} has invalid quantity {:?}; line skipped",
                                    lr.id, lr.quantity
                                ),
                            );
                            continue;
                        }
                    };

                    if lr.unit_price_cents < 0 || lr.amount_cents < 0 || lr.tax_amount_cents < 0 {
                        outcome.flag(
                            rails_id,
                            "invalid_line_amounts",
                            format!(
                                "Rails credit_note {rails_id} line {} has negative amounts; line skipped",
                                lr.id
                            ),
                        );
                        continue;
                    }

                    let position = if lr.position < 0 {
                        outcome.flag(
                            rails_id,
                            "invalid_line_position",
                            format!(
                                "Rails credit_note {rails_id} line {} has negative position {}; clamped to 0",
                                lr.id, lr.position
                            ),
                        );
                        0
                    } else {
                        lr.position
                    };

                    let tax_rate_id = match lr.tax_rate_id {
                        None => None,
                        Some(tid) => match tax_rate_map.get(&tid).copied() {
                            Some(uid) => Some(uid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_tax_rate",
                                    format!(
                                        "Rails credit_note {rails_id} line {} references unimported tax_rate_id {tid}; cleared",
                                        lr.id
                                    ),
                                );
                                None
                            }
                        },
                    };

                    let tax_rate_millipercent_snapshot = match lr.tax_rate_bps_snapshot {
                        None => None,
                        Some(r) if r >= 0 => Some(r),
                        Some(r) => {
                            outcome.flag(
                                rails_id,
                                "invalid_tax_rate_snapshot",
                                format!(
                                    "Rails credit_note {rails_id} line {} has negative tax_rate_bps_snapshot {r}; cleared",
                                    lr.id
                                ),
                            );
                            None
                        }
                    };

                    let revenue_account_id = match lr.revenue_account_id {
                        None => None,
                        Some(aid) => match account_map.get(&aid).copied() {
                            Some(uid) => Some(uid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_revenue_account",
                                    format!(
                                        "Rails credit_note {rails_id} line {} references unimported revenue_account_id {aid}; cleared",
                                        lr.id
                                    ),
                                );
                                None
                            }
                        },
                    };

                    let line_ext_source = clean_opt(
                        rails_id,
                        lr.external_source.as_deref(),
                        "line.external_source",
                        MAX_EXTERNAL_CHARS,
                        &mut outcome,
                    );
                    let line_ext_id = clean_opt(
                        rails_id,
                        lr.external_id.as_deref(),
                        "line.external_id",
                        MAX_EXTERNAL_CHARS,
                        &mut outcome,
                    );

                    let effective_rate = tax_rate_millipercent_snapshot
                        .or_else(|| tax_rate_id.and_then(|id| tax_rate_millipercent_by_id.get(&id).copied()));
                    calc_inputs.push(InvoiceLineCalcInput {
                        quantity,
                        unit_price: Cents(lr.unit_price_cents),
                        tax_rate_millipercent: effective_rate,
                    });
                    lines_tax_sum = lines_tax_sum.saturating_add(lr.tax_amount_cents);

                    let line_uuid = existing_line_map.get(&lr.id).copied().unwrap_or_else(new_id);
                    prepared_lines.push(OwnedPreparedLine {
                        rails_id: lr.id,
                        id: line_uuid,
                        position,
                        description,
                        quantity,
                        unit_price_cents: Cents(lr.unit_price_cents),
                        amount_cents: Cents(lr.amount_cents),
                        tax_rate_id,
                        tax_rate_millipercent_snapshot,
                        tax_amount_cents: Cents(lr.tax_amount_cents),
                        revenue_account_id,
                        external_source: line_ext_source,
                        external_id: line_ext_id,
                        external_created_at: lr.external_created_at,
                        external_updated_at: lr.external_updated_at,
                        created_at: lr.created_at,
                        updated_at: lr.updated_at,
                    });
                }

                // Derive tax_cents from stored total - subtotal (matching Rails), falling back to line tax sum.
                let derived_tax = if raw_total >= raw_subtotal {
                    raw_total - raw_subtotal
                } else {
                    lines_tax_sum
                };

                // Flag totals mismatch without silently rewriting legacy Rails figures.
                if let Ok(recomputed) =
                    credit_note::calculate_credit_note_totals(&calc_inputs, Cents(raw_applied), status)
                {
                    let line_diff = prepared_lines
                        .iter()
                        .zip(recomputed.lines.iter())
                        .any(|(l, c)| l.amount_cents != c.amount || l.tax_amount_cents != c.tax_amount);
                    if line_diff
                        || recomputed.subtotal != Cents(raw_subtotal)
                        || recomputed.tax != Cents(derived_tax)
                        || recomputed.total != Cents(raw_total)
                        || recomputed.balance_remaining != Cents(raw_remaining)
                    {
                        outcome.flag(
                            rails_id,
                            "totals_mismatch",
                            format!(
                                "Rails credit_note {rails_id} stored totals (subtotal={raw_subtotal}, tax={derived_tax}, total={raw_total}, remaining={raw_remaining}) differ from domain recalculation (subtotal={}, tax={}, total={}, remaining={}); preserved verbatim",
                                recomputed.subtotal.0, recomputed.tax.0, recomputed.total.0, recomputed.balance_remaining.0
                            ),
                        );
                    }
                }

                if status == CreditNoteStatus::Posted && journal_entry_id.is_none() {
                    outcome.flag(
                        rails_id,
                        "without_ledger_entry",
                        format!("Rails posted credit_note {rails_id} has no linked journal_entry_id"),
                    );
                }

                let existing_id = existing_cn_map.get(&rails_id).copied();
                let imp = ImportCreditNote {
                    contact_id,
                    credit_note_number: credit_note_number.as_deref(),
                    status,
                    issue_date,
                    currency: &currency,
                    reason: reason.as_deref(),
                    notes: notes.as_deref(),
                    subtotal_cents: Cents(raw_subtotal),
                    tax_cents: Cents(derived_tax),
                    total_cents: Cents(raw_total),
                    amount_applied_cents: Cents(raw_applied),
                    balance_remaining_cents: Cents(raw_remaining),
                    journal_entry_id,
                    refunded_payment_id,
                    posted_at,
                    voided_at,
                    originated_from: originated_from.as_deref(),
                    external_source: external_source.as_deref(),
                    external_id: external_id.as_deref(),
                    external_created_at,
                    external_updated_at,
                    created_at,
                    updated_at,
                };

                let imp_lines: Vec<ImportCreditNoteLine<'_>> = prepared_lines
                    .iter()
                    .map(|l| ImportCreditNoteLine {
                        id: l.id,
                        position: l.position,
                        description: &l.description,
                        quantity: l.quantity,
                        unit_price_cents: l.unit_price_cents,
                        amount_cents: l.amount_cents,
                        tax_rate_id: l.tax_rate_id,
                        tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
                        tax_amount_cents: l.tax_amount_cents,
                        revenue_account_id: l.revenue_account_id,
                        external_source: l.external_source.as_deref(),
                        external_id: l.external_id.as_deref(),
                        external_created_at: l.external_created_at,
                        external_updated_at: l.external_updated_at,
                        created_at: l.created_at,
                        updated_at: l.updated_at,
                    })
                    .collect();

                match store_credit_notes::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                    &imp_lines,
                )
                .await
                {
                    Ok((imported, _lines, upsert)) => {
                        cx.record_id(RAILS_TABLE_CREDIT_NOTES, rails_id, imported.id).await?;
                        for l in &prepared_lines {
                            cx.record_id(RAILS_TABLE_CREDIT_NOTE_LINES, l.rails_id, l.id).await?;
                        }
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateCreditNoteNumber) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_credit_note_number",
                            format!(
                                "Rails credit_note {rails_id} collides on credit_note_number {:?}; skipped",
                                credit_note_number
                            ),
                        );
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails credit_note {rails_id} collides on external_source/external_id ({:?}/{:?}); skipped",
                                external_source, external_id
                            ),
                        );
                    }
                    Err(WriteError::DuplicateLineExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_line_external_id",
                            format!(
                                "Rails credit_note {rails_id} has colliding line external_source/external_id; skipped"
                            ),
                        );
                    }
                    Err(
                        WriteError::ImmutableCreditNote
                        | WriteError::ImmutableApplication
                        | WriteError::DuplicateActiveApplication
                        | WriteError::ExceedsCreditNoteTotal
                        | WriteError::ExceedsInvoiceTotal,
                    ) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails credit_note {rails_id} violated credit note constraint; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for CreditNoteApplicationsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_CREDIT_APPLICATIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_CREDIT_APPLICATIONS);
            if !cx.rails_table_exists(RAILS_TABLE_CREDIT_APPLICATIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT ca.id, ca.credit_note_id, ca.invoice_id, ca.amount_cents,
                        ca.created_at::timestamptz AS created_at,
                        ca.updated_at::timestamptz AS updated_at,
                        cn.issue_date AS cn_issue_date
                 FROM books_credit_applications ca
                 LEFT JOIN books_credit_notes cn ON cn.id = ca.credit_note_id
                 WHERE ca.owner_type = $1 AND ca.owner_id = $2
                 ORDER BY ca.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_cn_id: i64 = row.get("credit_note_id");
                let rails_invoice_id: i64 = row.get("invoice_id");
                let raw_amount: i64 = row.get("amount_cents");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(credit_note_id) = cx.lookup_id(RAILS_TABLE_CREDIT_NOTES, rails_cn_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_credit_note",
                        format!(
                            "Rails credit_application {rails_id} references credit_note {rails_cn_id} not found in import_id_map; skipped"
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
                            "Rails credit_application {rails_id} references invoice {rails_invoice_id} not found in import_id_map; skipped"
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
                            "Rails credit_application {rails_id} has non-positive amount_cents={raw_amount}; skipped"
                        ),
                    );
                    continue;
                }

                // Rails dates a credit application by when it was made
                // (`created_at`), which is the date cash-basis reporting uses.
                let applied_on = created_at.date_naive();
                let existing_id = cx.lookup_id(RAILS_TABLE_CREDIT_APPLICATIONS, rails_id).await?;

                let imp = ImportCreditNoteApplication {
                    credit_note_id,
                    invoice_id,
                    amount_cents: Cents(raw_amount),
                    applied_on,
                    status: ApplicationStatus::Active,
                    created_by_kind: None,
                    created_by_id: None,
                    voided_at: None,
                    voided_on: None,
                    voided_by_kind: None,
                    voided_by_id: None,
                    void_reason: None,
                    mutation_decision_id: None,
                    created_at,
                    updated_at,
                };

                match store_credit_notes::import_upsert_application_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((imported, upsert)) => {
                        cx.record_id(RAILS_TABLE_CREDIT_APPLICATIONS, rails_id, imported.id)
                            .await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateActiveApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_active_application",
                            format!(
                                "Rails credit_application {rails_id} duplicates an active application for credit_note {rails_cn_id} and invoice {rails_invoice_id}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ExceedsCreditNoteTotal) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "exceeds_credit_note",
                            format!(
                                "Rails credit_application {rails_id} pushes credit_note {rails_cn_id} over its total; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ExceedsInvoiceTotal) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "exceeds_invoice_balance",
                            format!(
                                "Rails credit_application {rails_id} pushes invoice {rails_invoice_id} paid + credited over its total; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ImmutableApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "immutable_application_changed",
                            format!(
                                "Rails credit_application {rails_id} attempted to alter immutable fields of an already-imported row; skipped"
                            ),
                        );
                    }
                    Err(
                        WriteError::DuplicateCreditNoteNumber
                        | WriteError::DuplicateExternalId
                        | WriteError::DuplicateLineExternalId
                        | WriteError::ImmutableCreditNote,
                    ) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails credit_application {rails_id} violated constraint; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
