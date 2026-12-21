//! Imports Rails `books_debit_notes`, `books_debit_note_lines`, and
//! `books_debit_applications` into VisiBooks `debit_notes`,
//! `debit_note_lines`, and `debit_note_applications`, recording ID mappings in
//! `import_id_map` (`books_debit_notes`, `books_debit_note_lines`, and
//! `books_debit_applications`).
//!
//! `DebitNotesImporter` runs after `InventoryItemsImporter` and `BillsImporter`
//! and BEFORE `InventoryMovementsImporter`, so `InventoryMovementsImporter` can
//! resolve `Books::DebitNoteLine` movements through `books_debit_note_lines` in
//! `import_id_map`.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::debit_note::{
    self, DEFAULT_CURRENCY, DebitNoteLineCalcInput, DebitNoteStatus, MAX_DEBIT_NOTE_NUMBER_CHARS,
    MAX_DESCRIPTION_CHARS, MAX_NOTES_CHARS, MAX_REASON_CHARS,
};
use visibooks_domain::invoice::Quantity;
use visibooks_store::debit_notes::{
    self as store_debit_notes, ImportDebitNote, ImportDebitNoteApplication, ImportDebitNoteLine, WriteError,
};
use visibooks_store::new_id;
use visibooks_store::tax_rates::{self as store_tax_rates, TaxRateFilter};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::bills::RAILS_TABLE_BILLS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::inventory::{RAILS_TABLE_DEBIT_NOTE_LINES, RAILS_TABLE_ITEMS};
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::services::RAILS_TABLE_TAX_RATES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_DEBIT_NOTES: &str = "books_debit_notes";
pub const RAILS_TABLE_DEBIT_APPLICATIONS: &str = "books_debit_applications";

pub struct DebitNotesImporter;
pub struct DebitNoteApplicationsImporter;

struct RailsLineRow {
    id: i64,
    position: i32,
    account_id: Option<i64>,
    item_id: Option<i64>,
    description: Option<String>,
    quantity: String,
    unit_price_cents: i64,
    amount_cents: i64,
    tax_rate_id: Option<i64>,
    tax_rate_bps_snapshot: Option<i32>,
    tax_amount_cents: i64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

struct OwnedPreparedLine {
    rails_id: i64,
    id: Uuid,
    position: i32,
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    description: Option<String>,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_amount_cents: Cents,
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

impl TableImporter for DebitNotesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_DEBIT_NOTES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_DEBIT_NOTES);
            if !cx.rails_table_exists(RAILS_TABLE_DEBIT_NOTES).await? {
                return Ok(outcome);
            }

            let dn_rows = sqlx::query(
                "SELECT id, contact_id, debit_note_number, status, issue_date, currency,
                        reason, notes, subtotal_cents, tax_cents, total_cents,
                        amount_applied_cents, balance_remaining_cents,
                        journal_entry_id,
                        posted_at::timestamptz AS posted_at,
                        voided_at::timestamptz AS voided_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_debit_notes
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if dn_rows.is_empty() {
                return Ok(outcome);
            }

            let mut lines_by_dn: HashMap<i64, Vec<RailsLineRow>> = HashMap::new();
            if cx.rails_table_exists(RAILS_TABLE_DEBIT_NOTE_LINES).await? {
                let line_rows = sqlx::query(
                    "SELECT l.id, l.debit_note_id, l.position, l.account_id, l.item_id,
                            l.description, l.quantity::text AS quantity,
                            l.unit_price_cents, l.amount_cents,
                            l.tax_rate_id, l.tax_rate_bps_snapshot,
                            l.tax_amount_cents::bigint AS tax_amount_cents,
                            l.created_at::timestamptz AS created_at,
                            l.updated_at::timestamptz AS updated_at
                     FROM books_debit_note_lines l
                     JOIN books_debit_notes dn ON dn.id = l.debit_note_id
                     WHERE dn.owner_type = $1 AND dn.owner_id = $2
                     ORDER BY l.debit_note_id, l.position, l.id",
                )
                .bind(cx.rails_owner_type)
                .bind(cx.rails_company_id)
                .fetch_all(&mut *cx.rails_tx)
                .await?;

                for lr in line_rows {
                    let dn_id: i64 = lr.get("debit_note_id");
                    lines_by_dn.entry(dn_id).or_default().push(RailsLineRow {
                        id: lr.get("id"),
                        position: lr.get("position"),
                        account_id: lr.get("account_id"),
                        item_id: lr.get("item_id"),
                        description: lr.get("description"),
                        quantity: lr.get("quantity"),
                        unit_price_cents: lr.get("unit_price_cents"),
                        amount_cents: lr.get("amount_cents"),
                        tax_rate_id: lr.get("tax_rate_id"),
                        tax_rate_bps_snapshot: lr.get("tax_rate_bps_snapshot"),
                        tax_amount_cents: lr.get("tax_amount_cents"),
                        created_at: lr.get("created_at"),
                        updated_at: lr.get("updated_at"),
                    });
                }
            }

            let existing_dn_map = cx.load_id_map(RAILS_TABLE_DEBIT_NOTES).await?;
            let existing_line_map = cx.load_id_map(RAILS_TABLE_DEBIT_NOTE_LINES).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let item_map = cx.load_id_map(RAILS_TABLE_ITEMS).await?;
            let tax_rate_map = cx.load_id_map(RAILS_TABLE_TAX_RATES).await?;
            let journal_entry_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;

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

            for row in dn_rows {
                let rails_id: i64 = row.get("id");
                let rails_contact_id: i64 = row.get("contact_id");
                let raw_number: Option<String> = row.get("debit_note_number");
                let raw_status: i32 = row.get("status");
                let issue_date: NaiveDate = row.get("issue_date");
                let raw_currency: String = row.get("currency");
                let raw_reason: Option<String> = row.get("reason");
                let raw_notes: Option<String> = row.get("notes");
                let raw_subtotal: i64 = row.get("subtotal_cents");
                let raw_tax: i64 = row.get("tax_cents");
                let raw_total: i64 = row.get("total_cents");
                let raw_applied: i64 = row.get("amount_applied_cents");
                let raw_remaining: i64 = row.get("balance_remaining_cents");
                let rails_je_id: Option<i64> = row.get("journal_entry_id");
                let posted_at: Option<DateTime<Utc>> = row.get("posted_at");
                let voided_at: Option<DateTime<Utc>> = row.get("voided_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(contact_id) = contact_map.get(&rails_contact_id).copied() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_contact",
                        format!(
                            "Rails debit_note {rails_id} references contact {rails_contact_id} not found in import_id_map; skipped"
                        ),
                    );
                    continue;
                };

                let Some(status) = DebitNoteStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails debit_note {rails_id} has unknown status={raw_status}; skipped"),
                    );
                    continue;
                };

                if raw_subtotal < 0
                    || raw_tax < 0
                    || raw_total < 0
                    || raw_applied < 0
                    || raw_remaining < 0
                    || raw_applied > raw_total
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_amounts",
                        format!(
                            "Rails debit_note {rails_id} has invalid amounts (subtotal={raw_subtotal}, tax={raw_tax}, total={raw_total}, applied={raw_applied}, remaining={raw_remaining}); skipped"
                        ),
                    );
                    continue;
                }

                let currency = match debit_note::normalize_currency(Some(&raw_currency)) {
                    Ok(c) => c,
                    Err(_) => {
                        outcome.flag(
                            rails_id,
                            "invalid_currency",
                            format!(
                                "Rails debit_note {rails_id} has invalid currency {raw_currency:?}; defaulted to {DEFAULT_CURRENCY}"
                            ),
                        );
                        DEFAULT_CURRENCY.to_owned()
                    }
                };

                let debit_note_number = clean_opt(
                    rails_id,
                    raw_number.as_deref(),
                    "debit_note_number",
                    MAX_DEBIT_NOTE_NUMBER_CHARS,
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

                let journal_entry_id = match rails_je_id {
                    None => None,
                    Some(je_id) => match journal_entry_map.get(&je_id).copied() {
                        Some(uid) => Some(uid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails debit_note {rails_id} references unimported journal_entry_id {je_id}; imported with journal_entry_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let raw_lines = lines_by_dn.remove(&rails_id).unwrap_or_default();
                let mut prepared_lines = Vec::with_capacity(raw_lines.len());
                let mut calc_inputs = Vec::with_capacity(raw_lines.len());

                for lr in raw_lines {
                    let quantity = match lr.quantity.parse::<Quantity>() {
                        Ok(q) => q,
                        Err(_) => {
                            outcome.flag(
                                rails_id,
                                "invalid_line_quantity",
                                format!(
                                    "Rails debit_note {rails_id} line {} has invalid quantity {:?}; line skipped",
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
                                "Rails debit_note {rails_id} line {} has negative amounts; line skipped",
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
                                "Rails debit_note {rails_id} line {} has negative position {}; clamped to 0",
                                lr.id, lr.position
                            ),
                        );
                        0
                    } else {
                        lr.position
                    };

                    let description = clean_opt(
                        rails_id,
                        lr.description.as_deref(),
                        "line.description",
                        MAX_DESCRIPTION_CHARS,
                        &mut outcome,
                    );

                    let account_id = match lr.account_id {
                        None => None,
                        Some(aid) => match account_map.get(&aid).copied() {
                            Some(uid) => Some(uid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_account",
                                    format!(
                                        "Rails debit_note {rails_id} line {} references unimported account_id {aid}; cleared",
                                        lr.id
                                    ),
                                );
                                None
                            }
                        },
                    };

                    let item_id = match lr.item_id {
                        None => None,
                        Some(iid) => match item_map.get(&iid).copied() {
                            Some(uid) => Some(uid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_item",
                                    format!(
                                        "Rails debit_note {rails_id} line {} references unimported item_id {iid}; cleared",
                                        lr.id
                                    ),
                                );
                                None
                            }
                        },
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
                                        "Rails debit_note {rails_id} line {} references unimported tax_rate_id {tid}; cleared",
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
                                    "Rails debit_note {rails_id} line {} has negative tax_rate_bps_snapshot {r}; cleared",
                                    lr.id
                                ),
                            );
                            None
                        }
                    };

                    let effective_rate = tax_rate_millipercent_snapshot
                        .or_else(|| tax_rate_id.and_then(|id| tax_rate_millipercent_by_id.get(&id).copied()));
                    calc_inputs.push(DebitNoteLineCalcInput {
                        quantity,
                        unit_price: Cents(lr.unit_price_cents),
                        tax_rate_millipercent: effective_rate,
                        existing_tax_amount: Cents(lr.tax_amount_cents),
                    });

                    let line_uuid = existing_line_map.get(&lr.id).copied().unwrap_or_else(new_id);
                    prepared_lines.push(OwnedPreparedLine {
                        rails_id: lr.id,
                        id: line_uuid,
                        position,
                        account_id,
                        item_id,
                        description,
                        quantity,
                        unit_price_cents: Cents(lr.unit_price_cents),
                        amount_cents: Cents(lr.amount_cents),
                        tax_rate_id,
                        tax_rate_millipercent_snapshot,
                        tax_amount_cents: Cents(lr.tax_amount_cents),
                        created_at: lr.created_at,
                        updated_at: lr.updated_at,
                    });
                }

                // Flag totals mismatch without rewriting legacy Rails figures.
                if let Ok(recomputed) = debit_note::calculate_debit_note_totals(
                    &calc_inputs,
                    Cents(raw_tax),
                    Cents(raw_applied),
                    status,
                ) {
                    let line_diff = prepared_lines
                        .iter()
                        .zip(recomputed.lines.iter())
                        .any(|(l, c)| l.amount_cents != c.amount || l.tax_amount_cents != c.tax_amount);
                    if line_diff
                        || recomputed.subtotal != Cents(raw_subtotal)
                        || recomputed.tax != Cents(raw_tax)
                        || recomputed.total != Cents(raw_total)
                        || recomputed.balance_remaining != Cents(raw_remaining)
                    {
                        outcome.flag(
                            rails_id,
                            "totals_mismatch",
                            format!(
                                "Rails debit_note {rails_id} stored totals (subtotal={raw_subtotal}, tax={raw_tax}, total={raw_total}, remaining={raw_remaining}) differ from domain recalculation (subtotal={}, tax={}, total={}, remaining={}); preserved verbatim",
                                recomputed.subtotal.0, recomputed.tax.0, recomputed.total.0, recomputed.balance_remaining.0
                            ),
                        );
                    }
                }

                if status == DebitNoteStatus::Posted && journal_entry_id.is_none() {
                    outcome.flag(
                        rails_id,
                        "without_ledger_entry",
                        format!("Rails posted debit_note {rails_id} has no linked journal_entry_id"),
                    );
                }

                let existing_id = existing_dn_map.get(&rails_id).copied();
                let imp = ImportDebitNote {
                    contact_id,
                    debit_note_number: debit_note_number.as_deref(),
                    status,
                    issue_date,
                    currency: &currency,
                    reason: reason.as_deref(),
                    notes: notes.as_deref(),
                    subtotal_cents: Cents(raw_subtotal),
                    tax_cents: Cents(raw_tax),
                    total_cents: Cents(raw_total),
                    amount_applied_cents: Cents(raw_applied),
                    balance_remaining_cents: Cents(raw_remaining),
                    journal_entry_id,
                    posted_at,
                    voided_at,
                    created_at,
                    updated_at,
                };

                let imp_lines: Vec<ImportDebitNoteLine<'_>> = prepared_lines
                    .iter()
                    .map(|l| ImportDebitNoteLine {
                        id: l.id,
                        position: l.position,
                        account_id: l.account_id,
                        item_id: l.item_id,
                        description: l.description.as_deref(),
                        quantity: l.quantity,
                        unit_price_cents: l.unit_price_cents,
                        amount_cents: l.amount_cents,
                        tax_rate_id: l.tax_rate_id,
                        tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
                        tax_amount_cents: l.tax_amount_cents,
                        created_at: l.created_at,
                        updated_at: l.updated_at,
                    })
                    .collect();

                match store_debit_notes::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                    &imp_lines,
                )
                .await
                {
                    Ok((imported, _lines, upsert)) => {
                        cx.record_id(RAILS_TABLE_DEBIT_NOTES, rails_id, imported.id).await?;
                        for l in &prepared_lines {
                            cx.record_id(RAILS_TABLE_DEBIT_NOTE_LINES, l.rails_id, l.id).await?;
                        }
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateDebitNoteNumber) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_debit_note_number",
                            format!(
                                "Rails debit_note {rails_id} collides on debit_note_number {:?}; skipped",
                                debit_note_number
                            ),
                        );
                    }
                    Err(
                        WriteError::ImmutableDebitNote
                        | WriteError::ImmutableApplication
                        | WriteError::DuplicateActiveApplication
                        | WriteError::ExceedsDebitNoteTotal
                        | WriteError::ExceedsBillTotal,
                    ) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails debit_note {rails_id} violated debit note constraint; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for DebitNoteApplicationsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_DEBIT_APPLICATIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_DEBIT_APPLICATIONS);
            if !cx.rails_table_exists(RAILS_TABLE_DEBIT_APPLICATIONS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT da.id, da.debit_note_id, da.bill_id, da.amount_cents,
                        da.created_at::timestamptz AS created_at,
                        da.updated_at::timestamptz AS updated_at
                 FROM books_debit_applications da
                 WHERE da.owner_type = $1 AND da.owner_id = $2
                 ORDER BY da.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_dn_id: i64 = row.get("debit_note_id");
                let rails_bill_id: i64 = row.get("bill_id");
                let raw_amount: i64 = row.get("amount_cents");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(debit_note_id) = cx.lookup_id(RAILS_TABLE_DEBIT_NOTES, rails_dn_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_debit_note",
                        format!(
                            "Rails debit_application {rails_id} references debit_note {rails_dn_id} not found in import_id_map; skipped"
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
                            "Rails debit_application {rails_id} references bill {rails_bill_id} not found in import_id_map; skipped"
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
                            "Rails debit_application {rails_id} has non-positive amount_cents={raw_amount}; skipped"
                        ),
                    );
                    continue;
                }

                let applied_on = created_at.date_naive();
                let existing_id = cx.lookup_id(RAILS_TABLE_DEBIT_APPLICATIONS, rails_id).await?;

                let imp = ImportDebitNoteApplication {
                    debit_note_id,
                    bill_id,
                    amount_cents: Cents(raw_amount),
                    applied_on,
                    created_at,
                    updated_at,
                };

                match store_debit_notes::import_upsert_application_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp,
                )
                .await
                {
                    Ok((imported, upsert)) => {
                        cx.record_id(RAILS_TABLE_DEBIT_APPLICATIONS, rails_id, imported.id)
                            .await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateActiveApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_active_application",
                            format!(
                                "Rails debit_application {rails_id} duplicates an active application for debit_note {rails_dn_id} and bill {rails_bill_id}; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ExceedsDebitNoteTotal) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "exceeds_debit_note",
                            format!(
                                "Rails debit_application {rails_id} pushes debit_note {rails_dn_id} over its total; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ExceedsBillTotal) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "exceeds_bill_balance",
                            format!(
                                "Rails debit_application {rails_id} pushes bill {rails_bill_id} paid + debited over its total; skipped"
                            ),
                        );
                    }
                    Err(WriteError::ImmutableApplication) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "immutable_application_changed",
                            format!(
                                "Rails debit_application {rails_id} attempted to alter immutable fields of an already-imported row; skipped"
                            ),
                        );
                    }
                    Err(WriteError::DuplicateDebitNoteNumber | WriteError::ImmutableDebitNote) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails debit_application {rails_id} violated constraint; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}
