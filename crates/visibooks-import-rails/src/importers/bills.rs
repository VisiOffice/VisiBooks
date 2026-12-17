//! Imports Rails `books_bills` and `books_bill_lines` (team-owned rows) into
//! VisiBooks `bills` and `bill_lines`, recording ID mappings in `import_id_map`
//! under `"books_bills"` and `"books_bill_lines"`.
//!
//! Bills and their lines are imported together so posted and void bills are
//! inserted as drafts, populated with lines, and transitioned to their target
//! status while respecting database immutability triggers.
//!
//! ## Status mapping
//!
//! Rails AP-workflow and payment-progress statuses collapse into VisiBooks's
//! three-state model:
//! - `0` (`draft`) -> `draft`
//! - `1` (`posted`) -> `posted`
//! - `2` (`void`) -> `void`
//! - `3` (`matched`), `4` (`approved`), `5` (`partially_paid`), `6` (`closed`)
//!   -> `posted` (preserving `amount_paid_cents` / `balance_due_cents` and
//!   recording a `status_collapsed` flag).
//!
//! ## Totals & tax fidelity
//!
//! Stored Rails totals and line tax amounts are preserved verbatim; any row
//! whose stored figures differ from [`visibooks_domain::bill::calculate_totals`]
//! is flagged with `totals_mismatch` rather than silently rewritten.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bill::{
    self, BillLineCalcInput, BillStatus, DEFAULT_CURRENCY, ItemDisposition, MAX_BILL_NUMBER_CHARS,
    MAX_DESCRIPTION_CHARS, MAX_EXTERNAL_CHARS, MAX_NOTES_CHARS, MAX_PO_NUMBER_CHARS, MAX_VENDOR_INVOICE_NUMBER_CHARS,
};
use visibooks_domain::invoice::Quantity;
use visibooks_store::bills::{self as store_bills, ImportBill, ImportBillLine, WriteError};
use visibooks_store::new_id;
use visibooks_store::segments as store_segments;
use visibooks_store::tax_rates::{self as store_tax_rates, TaxRateFilter};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::inventory::RAILS_TABLE_ITEMS;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::segments::RAILS_TABLE_SEGMENTS;
use crate::importers::services::RAILS_TABLE_TAX_RATES;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BILLS: &str = "books_bills";
pub const RAILS_TABLE_BILL_LINES: &str = "books_bill_lines";

pub struct BillsImporter;

struct RailsBillLineRow {
    id: i64,
    position: i32,
    account_id: Option<i64>,
    item_id: Option<i64>,
    disposition: Option<String>,
    description: Option<String>,
    quantity: String,
    unit_price_cents: i64,
    amount_cents: i64,
    tax_rate_id: Option<i64>,
    tax_rate_bps_snapshot: Option<i32>,
    tax_amount_cents: i64,
    segment_id: Option<i64>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

struct OwnedPreparedLine {
    rails_id: i64,
    id: Uuid,
    position: i32,
    account_id: Option<Uuid>,
    item_id: Option<Uuid>,
    disposition: Option<ItemDisposition>,
    description: Option<String>,
    quantity: Quantity,
    unit_price_cents: Cents,
    amount_cents: Cents,
    tax_rate_id: Option<Uuid>,
    tax_rate_millipercent_snapshot: Option<i32>,
    tax_amount_cents: Cents,
    segment_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

async fn rails_column_exists(cx: &mut ImportContext, table: &str, column: &str) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM pg_attribute
             WHERE attrelid = to_regclass($1)
               AND attname = $2
               AND NOT attisdropped
         )",
    )
    .bind(table)
    .bind(column)
    .fetch_one(&mut *cx.rails_tx)
    .await?;
    Ok(exists)
}

fn clean_optional_field(
    rails_id: i64,
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
    outcome: &mut TableOutcome,
) -> Option<String> {
    match bill::normalize_optional_text(raw, field, max_chars) {
        Ok(v) => v,
        Err(_) => {
            outcome.flag(
                rails_id,
                "field_too_long",
                format!(
                    "Rails bill {rails_id} has {field} longer than {max_chars} characters; \
                     imported with {field} cleared"
                ),
            );
            None
        }
    }
}

fn clean_notes(rails_id: i64, raw: Option<&str>, outcome: &mut TableOutcome) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if trimmed.chars().count() > MAX_NOTES_CHARS {
        outcome.flag(
            rails_id,
            "field_too_long",
            format!("Rails bill {rails_id} notes exceeds {MAX_NOTES_CHARS} characters; truncated"),
        );
        Some(trimmed.chars().take(MAX_NOTES_CHARS).collect())
    } else {
        Some(trimmed.to_owned())
    }
}

impl TableImporter for BillsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BILLS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BILLS);
            if !cx.rails_table_exists(RAILS_TABLE_BILLS).await? {
                return Ok(outcome);
            }
            // Minimal stub tables in other integration tests (e.g. import_inventory.rs)
            // only define `(id, owner_type, owner_id, journal_entry_id)` without bill
            // columns; skip cleanly if the full Rails table is not present.
            if !rails_column_exists(cx, RAILS_TABLE_BILLS, "contact_id").await? {
                return Ok(outcome);
            }

            let bill_rows = sqlx::query(
                "SELECT id, contact_id, bill_number, vendor_invoice_number, po_number, status,
                        issue_date, due_date, currency, subtotal_cents, tax_cents, total_cents,
                        amount_paid_cents, balance_due_cents, notes, journal_entry_id,
                        posted_at::timestamptz AS posted_at,
                        voided_at::timestamptz AS voided_at,
                        external_source, external_id,
                        COALESCE(metadata, '{}'::jsonb) AS metadata,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_bills
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if bill_rows.is_empty() {
                return Ok(outcome);
            }

            let mut lines_by_bill: HashMap<i64, Vec<RailsBillLineRow>> = HashMap::new();
            if cx.rails_table_exists(RAILS_TABLE_BILL_LINES).await?
                && rails_column_exists(cx, RAILS_TABLE_BILL_LINES, "unit_price_cents").await?
            {
                let line_rows = sqlx::query(
                    "SELECT l.id, l.bill_id, l.position, l.account_id, l.item_id, l.disposition,
                            l.description, l.quantity::text AS quantity,
                            l.unit_price_cents, l.amount_cents,
                            l.tax_rate_id, l.tax_rate_bps_snapshot,
                            l.tax_amount_cents::bigint AS tax_amount_cents,
                            l.segment_id,
                            l.created_at::timestamptz AS created_at,
                            l.updated_at::timestamptz AS updated_at
                     FROM books_bill_lines l
                     JOIN books_bills b ON b.id = l.bill_id
                     WHERE b.owner_type = $1 AND b.owner_id = $2
                     ORDER BY l.bill_id, l.position, l.id",
                )
                .bind(cx.rails_owner_type)
                .bind(cx.rails_company_id)
                .fetch_all(&mut *cx.rails_tx)
                .await?;

                for lr in line_rows {
                    let bill_id: i64 = lr.get("bill_id");
                    lines_by_bill.entry(bill_id).or_default().push(RailsBillLineRow {
                        id: lr.get("id"),
                        position: lr.get("position"),
                        account_id: lr.get("account_id"),
                        item_id: lr.get("item_id"),
                        disposition: lr.get("disposition"),
                        description: lr.get("description"),
                        quantity: lr.get("quantity"),
                        unit_price_cents: lr.get("unit_price_cents"),
                        amount_cents: lr.get("amount_cents"),
                        tax_rate_id: lr.get("tax_rate_id"),
                        tax_rate_bps_snapshot: lr.get("tax_rate_bps_snapshot"),
                        tax_amount_cents: lr.get("tax_amount_cents"),
                        segment_id: lr.get("segment_id"),
                        created_at: lr.get("created_at"),
                        updated_at: lr.get("updated_at"),
                    });
                }
            }

            let existing_bill_map = cx.load_id_map(RAILS_TABLE_BILLS).await?;
            let existing_line_map = cx.load_id_map(RAILS_TABLE_BILL_LINES).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let item_map = cx.load_id_map(RAILS_TABLE_ITEMS).await?;
            let tax_rate_map = cx.load_id_map(RAILS_TABLE_TAX_RATES).await?;
            let segment_map = cx.load_id_map(RAILS_TABLE_SEGMENTS).await?;
            let journal_entry_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;

            // Load tax rate millipercents for totals fidelity checks.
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

            // Load segment -> segment_type.code for disposition defaulting on item lines.
            let seg_types: HashMap<Uuid, String> = store_segments::list_types(&mut cx.target_tx, None)
                .await?
                .into_iter()
                .map(|st| (st.id, st.code))
                .collect();
            let seg_type_code_by_seg_id: HashMap<Uuid, String> =
                store_segments::list_segments(&mut cx.target_tx, None, None, None, false)
                    .await?
                    .into_iter()
                    .filter_map(|s| seg_types.get(&s.segment_type_id).map(|code| (s.id, code.clone())))
                    .collect();

            for row in bill_rows {
                let rails_id: i64 = row.get("id");
                let rails_contact_id: i64 = row.get("contact_id");
                let raw_bill_number: Option<String> = row.get("bill_number");
                let raw_vendor_invoice_number: Option<String> = row.get("vendor_invoice_number");
                let raw_po_number: Option<String> = row.get("po_number");
                let raw_status: i32 = row.get("status");
                let issue_date: NaiveDate = row.get("issue_date");
                let due_date: NaiveDate = row.get("due_date");
                let raw_currency: String = row.get("currency");
                let subtotal_cents = Cents(row.get::<i64, _>("subtotal_cents"));
                let tax_cents = Cents(row.get::<i64, _>("tax_cents"));
                let total_cents = Cents(row.get::<i64, _>("total_cents"));
                let amount_paid_cents = Cents(row.get::<i64, _>("amount_paid_cents"));
                let balance_due_cents = Cents(row.get::<i64, _>("balance_due_cents"));
                let raw_notes: Option<String> = row.get("notes");
                let rails_journal_entry_id: Option<i64> = row.get("journal_entry_id");
                let posted_at: Option<DateTime<Utc>> = row.get("posted_at");
                let voided_at: Option<DateTime<Utc>> = row.get("voided_at");
                let raw_external_source: Option<String> = row.get("external_source");
                let raw_external_id: Option<String> = row.get("external_id");
                let raw_metadata: Value = row.get("metadata");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&contact_id) = contact_map.get(&rails_contact_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_contact",
                        format!("Rails bill {rails_id} references unimported contact_id {rails_contact_id}; skipped"),
                    );
                    continue;
                };

                let Some((status, collapsed_from)) = BillStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails bill {rails_id} has unknown status value {raw_status}; skipped"),
                    );
                    continue;
                };

                if amount_paid_cents.is_negative() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "negative_amount_paid",
                        format!(
                            "Rails bill {rails_id} has negative amount_paid_cents ({}); skipped",
                            amount_paid_cents.0
                        ),
                    );
                    continue;
                }

                let currency = match bill::normalize_currency(Some(&raw_currency)) {
                    Ok(c) => c,
                    Err(_) => {
                        outcome.flag(
                            rails_id,
                            "invalid_currency",
                            format!(
                                "Rails bill {rails_id} has invalid currency {raw_currency:?}; defaulted to {DEFAULT_CURRENCY}"
                            ),
                        );
                        DEFAULT_CURRENCY.to_owned()
                    }
                };

                let bill_number = clean_optional_field(
                    rails_id,
                    raw_bill_number.as_deref(),
                    "bill_number",
                    MAX_BILL_NUMBER_CHARS,
                    &mut outcome,
                );
                let vendor_invoice_number = clean_optional_field(
                    rails_id,
                    raw_vendor_invoice_number.as_deref(),
                    "vendor_invoice_number",
                    MAX_VENDOR_INVOICE_NUMBER_CHARS,
                    &mut outcome,
                );
                let po_number = clean_optional_field(
                    rails_id,
                    raw_po_number.as_deref(),
                    "po_number",
                    MAX_PO_NUMBER_CHARS,
                    &mut outcome,
                );
                let notes = clean_notes(rails_id, raw_notes.as_deref(), &mut outcome);
                let external_source = clean_optional_field(
                    rails_id,
                    raw_external_source.as_deref(),
                    "external_source",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );
                let external_id = clean_optional_field(
                    rails_id,
                    raw_external_id.as_deref(),
                    "external_id",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );
                let metadata = if raw_metadata.is_object() {
                    raw_metadata
                } else {
                    outcome.flag(
                        rails_id,
                        "invalid_metadata",
                        format!("Rails bill {rails_id} has non-object metadata; defaulted to {{}}"),
                    );
                    json!({})
                };

                let journal_entry_id = match rails_journal_entry_id {
                    None => None,
                    Some(je_id) => match journal_entry_map.get(&je_id).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails bill {rails_id} references unimported journal_entry_id {je_id}; \
                                     imported with journal_entry_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                // Prepare lines.
                let raw_lines = lines_by_bill.remove(&rails_id).unwrap_or_default();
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
                                    "Rails bill {rails_id} line {} has invalid quantity {:?}; line skipped",
                                    lr.id, lr.quantity
                                ),
                            );
                            continue;
                        }
                    };

                    if lr.unit_price_cents < 0 {
                        outcome.flag(
                            rails_id,
                            "negative_unit_price",
                            format!(
                                "Rails bill {rails_id} line {} has negative unit_price_cents ({}); line skipped",
                                lr.id, lr.unit_price_cents
                            ),
                        );
                        continue;
                    }

                    let position = if lr.position < 0 {
                        outcome.flag(
                            rails_id,
                            "invalid_line_position",
                            format!(
                                "Rails bill {rails_id} line {} has negative position {}; clamped to 0",
                                lr.id, lr.position
                            ),
                        );
                        0
                    } else {
                        lr.position
                    };

                    let description = lr.description.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(|d| {
                        if d.chars().count() > MAX_DESCRIPTION_CHARS {
                            outcome.flag(
                                rails_id,
                                "line_field_too_long",
                                format!(
                                    "Rails bill {rails_id} line {} description exceeds {MAX_DESCRIPTION_CHARS} chars; truncated",
                                    lr.id
                                ),
                            );
                            d.chars().take(MAX_DESCRIPTION_CHARS).collect()
                        } else {
                            d.to_owned()
                        }
                    });

                    let account_id = match lr.account_id {
                        None => None,
                        Some(aid) => match account_map.get(&aid).copied() {
                            Some(uuid) => Some(uuid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_account",
                                    format!(
                                        "Rails bill {rails_id} line {} references unimported account_id {aid}; cleared",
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
                            Some(uuid) => Some(uuid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_item",
                                    format!(
                                        "Rails bill {rails_id} line {} references unimported item_id {iid}; cleared",
                                        lr.id
                                    ),
                                );
                                None
                            }
                        },
                    };

                    let segment_id = match lr.segment_id {
                        None => None,
                        Some(sid) => match segment_map.get(&sid).copied() {
                            Some(uuid) => Some(uuid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_segment",
                                    format!(
                                        "Rails bill {rails_id} line {} references unimported segment_id {sid}; cleared",
                                        lr.id
                                    ),
                                );
                                None
                            }
                        },
                    };

                    let disposition = if item_id.is_none() {
                        if lr.disposition.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                            outcome.flag(
                                rails_id,
                                "disposition_without_item",
                                format!(
                                    "Rails bill {rails_id} line {} has disposition {:?} without an item; cleared",
                                    lr.id, lr.disposition
                                ),
                            );
                        }
                        None
                    } else {
                        let seg_code = segment_id
                            .and_then(|sid| seg_type_code_by_seg_id.get(&sid))
                            .map(String::as_str);
                        match lr.disposition.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            Some("direct_to_job") => {
                                if segment_id.is_some() {
                                    Some(ItemDisposition::DirectToJob)
                                } else {
                                    outcome.flag(
                                        rails_id,
                                        "direct_to_job_missing_segment",
                                        format!(
                                            "Rails bill {rails_id} line {} is direct_to_job without a segment; defaulted to stock",
                                            lr.id
                                        ),
                                    );
                                    Some(ItemDisposition::Stock)
                                }
                            }
                            Some("stock") => Some(ItemDisposition::Stock),
                            Some(other) => {
                                outcome.flag(
                                    rails_id,
                                    "invalid_disposition",
                                    format!(
                                        "Rails bill {rails_id} line {} has unknown disposition {other:?}; defaulted",
                                        lr.id
                                    ),
                                );
                                bill::resolve_item_disposition(item_id, None, seg_code)
                                    .unwrap_or(Some(ItemDisposition::Stock))
                            }
                            None => bill::resolve_item_disposition(item_id, None, seg_code)
                                .unwrap_or(Some(ItemDisposition::Stock)),
                        }
                    };

                    let tax_rate_id = match lr.tax_rate_id {
                        None => None,
                        Some(tid) => match tax_rate_map.get(&tid).copied() {
                            Some(uuid) => Some(uuid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_tax_rate",
                                    format!(
                                        "Rails bill {rails_id} line {} references unimported tax_rate_id {tid}; cleared",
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
                                    "Rails bill {rails_id} line {} has negative tax_rate_bps_snapshot {r}; cleared",
                                    lr.id
                                ),
                            );
                            None
                        }
                    };

                    let effective_rate = tax_rate_millipercent_snapshot
                        .or_else(|| tax_rate_id.and_then(|id| tax_rate_millipercent_by_id.get(&id).copied()));
                    calc_inputs.push(BillLineCalcInput {
                        quantity,
                        unit_price: Cents(lr.unit_price_cents),
                        tax_rate_millipercent: effective_rate,
                        existing_tax_amount: Cents(lr.tax_amount_cents.max(0)),
                    });

                    let line_uuid = existing_line_map.get(&lr.id).copied().unwrap_or_else(new_id);
                    prepared_lines.push(OwnedPreparedLine {
                        rails_id: lr.id,
                        id: line_uuid,
                        position,
                        account_id,
                        item_id,
                        disposition,
                        description,
                        quantity,
                        unit_price_cents: Cents(lr.unit_price_cents),
                        amount_cents: Cents(lr.amount_cents),
                        tax_rate_id,
                        tax_rate_millipercent_snapshot,
                        tax_amount_cents: Cents(lr.tax_amount_cents),
                        segment_id,
                        created_at: lr.created_at,
                        updated_at: lr.updated_at,
                    });
                }

                let imp_bill = ImportBill {
                    contact_id,
                    bill_number: bill_number.as_deref(),
                    vendor_invoice_number: vendor_invoice_number.as_deref(),
                    status,
                    issue_date,
                    due_date,
                    currency: &currency,
                    po_number: po_number.as_deref(),
                    subtotal_cents,
                    tax_cents,
                    total_cents,
                    amount_paid_cents,
                    balance_due_cents,
                    notes: notes.as_deref(),
                    journal_entry_id,
                    posted_at,
                    voided_at,
                    external_source: external_source.as_deref(),
                    external_id: external_id.as_deref(),
                    metadata: &metadata,
                    created_at,
                    updated_at,
                };

                let imp_lines: Vec<ImportBillLine<'_>> = prepared_lines
                    .iter()
                    .map(|l| ImportBillLine {
                        id: l.id,
                        position: l.position,
                        account_id: l.account_id,
                        item_id: l.item_id,
                        disposition: l.disposition,
                        description: l.description.as_deref(),
                        quantity: l.quantity,
                        unit_price_cents: l.unit_price_cents,
                        amount_cents: l.amount_cents,
                        tax_rate_id: l.tax_rate_id,
                        tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
                        tax_amount_cents: l.tax_amount_cents,
                        segment_id: l.segment_id,
                        created_at: l.created_at,
                        updated_at: l.updated_at,
                    })
                    .collect();

                let existing_id = existing_bill_map.get(&rails_id).copied();
                let res = store_bills::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp_bill,
                    &imp_lines,
                )
                .await;

                match res {
                    Ok((imported, _stored_lines, upsert)) => {
                        cx.record_id(RAILS_TABLE_BILLS, rails_id, imported.id).await?;
                        for l in &prepared_lines {
                            cx.record_id(RAILS_TABLE_BILL_LINES, l.rails_id, l.id).await?;
                        }
                        outcome.record_upsert(upsert);

                        if let Some(orig_status) = collapsed_from {
                            outcome.flag(
                                rails_id,
                                "status_collapsed",
                                format!(
                                    "Rails bill {rails_id} status '{orig_status}' mapped to 'posted' \
                                     (payment progress preserved in amount_paid_cents/balance_due_cents)"
                                ),
                            );
                        }

                        if status == BillStatus::Posted && journal_entry_id.is_none() {
                            outcome.flag(
                                rails_id,
                                "without_ledger_entry",
                                format!(
                                    "Rails posted bill {rails_id} ({}) has no journal_entry_id; \
                                     imported as-is",
                                    bill_number.as_deref().unwrap_or("unnumbered")
                                ),
                            );
                        }

                        if !tax_cents.is_negative() {
                            match bill::calculate_totals(&calc_inputs, tax_cents, amount_paid_cents, status) {
                                Ok(recomputed) => {
                                    let line_diff = prepared_lines
                                        .iter()
                                        .zip(recomputed.lines.iter())
                                        .any(|(l, c)| l.amount_cents != c.amount || l.tax_amount_cents != c.tax_amount);
                                    let doc_diff = subtotal_cents != recomputed.subtotal
                                        || tax_cents != recomputed.tax
                                        || total_cents != recomputed.total
                                        || balance_due_cents != recomputed.balance_due;
                                    if line_diff || doc_diff {
                                        outcome.flag(
                                            rails_id,
                                            "totals_mismatch",
                                            format!(
                                                "Rails bill {rails_id} stored totals (subtotal={}, tax={}, total={}, balance={}) \
                                                 differ from recomputed totals (subtotal={}, tax={}, total={}, balance={}); \
                                                 kept stored Rails figures unchanged",
                                                subtotal_cents.0,
                                                tax_cents.0,
                                                total_cents.0,
                                                balance_due_cents.0,
                                                recomputed.subtotal.0,
                                                recomputed.tax.0,
                                                recomputed.total.0,
                                                recomputed.balance_due.0,
                                            ),
                                        );
                                    }
                                }
                                Err(err) => {
                                    outcome.flag(
                                        rails_id,
                                        "totals_mismatch",
                                        format!(
                                            "Rails bill {rails_id} totals could not be recomputed ({err}); \
                                             kept stored Rails figures unchanged"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    Err(WriteError::DuplicateBillNumber) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_bill_number",
                            format!("Rails bill {rails_id} collides on bill_number {bill_number:?}; skipped"),
                        );
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails bill {rails_id} collides on (external_source={external_source:?}, external_id={external_id:?}); skipped"
                            ),
                        );
                    }
                    Err(WriteError::ImmutableBill) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "immutable_bill_changed",
                            format!(
                                "Rails bill {rails_id} is already imported as {status} and immutable fields changed; skipped"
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
