//! Imports Rails `books_invoices` and `books_invoice_lines` (team-owned rows)
//! into VisiBooks `invoices` and `invoice_lines`, recording ID mappings in
//! `import_id_map` under `"books_invoices"` and `"books_invoice_lines"`.
//!
//! Invoices and their lines are imported together so posted and void invoices
//! are inserted as drafts, populated with their lines, and transitioned to
//! their target status while respecting database immutability triggers.
//!
//! ## Totals & tax fidelity
//!
//! - Rails `books_invoices.tax_rate_bps` and `books_invoice_lines.tax_rate_bps_snapshot`
//!   already use the thousandths-of-a-percent scale (`rate_millipercent`:
//!   8.875% = `8875`), so line snapshots are copied unchanged.
//! - Legacy Rails truncated per-line tax via integer division and also allowed
//!   invoice-level `tax_rate_bps` and unchecked client-sent `tax_cents`.
//!   Imported invoices keep Rails's stored figures verbatim (never silently
//!   rewritten); any invoice whose stored line or document totals differ from
//!   [`visibooks_domain::invoice::calculate_totals`] is flagged with
//!   `totals_mismatch` in the import report.
//! - Posted invoices with no linked `journal_entry_id` are imported as-is and
//!   flagged with `without_ledger_entry`.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::invoice::{
    self, DEFAULT_CURRENCY, InvoiceLineCalcInput, InvoiceStatus, MAX_DESCRIPTION_CHARS, MAX_EXTERNAL_CHARS,
    MAX_INVOICE_NUMBER_CHARS, MAX_NOTES_CHARS, Quantity,
};
use visibooks_store::invoices::{self as store_invoices, ImportInvoice, ImportInvoiceLine, WriteError};
use visibooks_store::new_id;
use visibooks_store::tax_rates::{self as store_tax_rates, TaxRateFilter};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::reminders::RAILS_TABLE_REMINDER_POLICIES;
use crate::importers::segments::RAILS_TABLE_SEGMENTS;
use crate::importers::services::{RAILS_TABLE_SERVICES, RAILS_TABLE_TAX_RATES};
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_INVOICES: &str = "books_invoices";
pub const RAILS_TABLE_INVOICE_LINES: &str = "books_invoice_lines";

pub struct InvoicesImporter;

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
    service_id: Option<i64>,
    revenue_account_id: Option<i64>,
    segment_id: Option<i64>,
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
    service_id: Option<Uuid>,
    revenue_account_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
    external_created_at: Option<DateTime<Utc>>,
    external_updated_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn clean_optional_field(
    rails_id: i64,
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
    outcome: &mut TableOutcome,
) -> Option<String> {
    match invoice::normalize_optional_text(raw, field, max_chars) {
        Ok(v) => v,
        Err(_) => {
            outcome.flag(
                rails_id,
                "field_too_long",
                format!(
                    "Rails invoice {rails_id} has {field} longer than {max_chars} characters; \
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
            format!("Rails invoice {rails_id} notes exceeds {MAX_NOTES_CHARS} characters; truncated"),
        );
        Some(trimmed.chars().take(MAX_NOTES_CHARS).collect())
    } else {
        Some(trimmed.to_owned())
    }
}

impl TableImporter for InvoicesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_INVOICES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_INVOICES);
            if !cx.rails_table_exists(RAILS_TABLE_INVOICES).await? {
                return Ok(outcome);
            }

            let has_reminder_policy_col = cx
                .rails_column_exists(RAILS_TABLE_INVOICES, "reminder_policy_id")
                .await?;
            let policy_select = if has_reminder_policy_col {
                "reminder_policy_id"
            } else {
                "NULL::bigint AS reminder_policy_id"
            };
            let invoice_sql = format!(
                "SELECT id, contact_id, invoice_number, status, issue_date, due_date, currency, \
                        subtotal_cents, discount_cents, tax_cents, tax_rate_bps, total_cents, \
                        amount_paid_cents, balance_due_cents, notes, journal_entry_id, \
                        posted_at::timestamptz AS posted_at, \
                        voided_at::timestamptz AS voided_at, \
                        last_sent_at::timestamptz AS last_sent_at, \
                        payment_token, {policy_select}, reminders_paused, \
                        external_source, external_id, \
                        external_created_at::timestamptz AS external_created_at, \
                        external_updated_at::timestamptz AS external_updated_at, \
                        created_at::timestamptz AS created_at, \
                        updated_at::timestamptz AS updated_at \
                 FROM books_invoices \
                 WHERE owner_type = $1 AND owner_id = $2 \
                 ORDER BY id"
            );
            let invoice_rows = sqlx::query(sqlx::AssertSqlSafe(invoice_sql))
                .bind(cx.rails_owner_type)
                .bind(cx.rails_company_id)
                .fetch_all(&mut *cx.rails_tx)
                .await?;

            if invoice_rows.is_empty() {
                return Ok(outcome);
            }

            let mut lines_by_invoice: HashMap<i64, Vec<RailsLineRow>> = HashMap::new();
            if cx.rails_table_exists(RAILS_TABLE_INVOICE_LINES).await? {
                let line_rows = sqlx::query(
                    "SELECT l.id, l.invoice_id, l.position, l.description,
                            l.quantity::text AS quantity,
                            l.unit_price_cents, l.amount_cents,
                            l.tax_rate_id, l.tax_rate_bps_snapshot,
                            l.tax_amount_cents::bigint AS tax_amount_cents,
                            l.service_id, l.revenue_account_id, l.segment_id,
                            l.external_source, l.external_id,
                            l.external_created_at::timestamptz AS external_created_at,
                            l.external_updated_at::timestamptz AS external_updated_at,
                            l.created_at::timestamptz AS created_at,
                            l.updated_at::timestamptz AS updated_at
                     FROM books_invoice_lines l
                     JOIN books_invoices i ON i.id = l.invoice_id
                     WHERE i.owner_type = $1 AND i.owner_id = $2
                     ORDER BY l.invoice_id, l.position, l.id",
                )
                .bind(cx.rails_owner_type)
                .bind(cx.rails_company_id)
                .fetch_all(&mut *cx.rails_tx)
                .await?;

                for lr in line_rows {
                    let invoice_id: i64 = lr.get("invoice_id");
                    lines_by_invoice.entry(invoice_id).or_default().push(RailsLineRow {
                        id: lr.get("id"),
                        position: lr.get("position"),
                        description: lr.get("description"),
                        quantity: lr.get("quantity"),
                        unit_price_cents: lr.get("unit_price_cents"),
                        amount_cents: lr.get("amount_cents"),
                        tax_rate_id: lr.get("tax_rate_id"),
                        tax_rate_bps_snapshot: lr.get("tax_rate_bps_snapshot"),
                        tax_amount_cents: lr.get("tax_amount_cents"),
                        service_id: lr.get("service_id"),
                        revenue_account_id: lr.get("revenue_account_id"),
                        segment_id: lr.get("segment_id"),
                        external_source: lr.get("external_source"),
                        external_id: lr.get("external_id"),
                        external_created_at: lr.get("external_created_at"),
                        external_updated_at: lr.get("external_updated_at"),
                        created_at: lr.get("created_at"),
                        updated_at: lr.get("updated_at"),
                    });
                }
            }

            let existing_invoice_map = cx.load_id_map(RAILS_TABLE_INVOICES).await?;
            let existing_line_map = cx.load_id_map(RAILS_TABLE_INVOICE_LINES).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let tax_rate_map = cx.load_id_map(RAILS_TABLE_TAX_RATES).await?;
            let service_map = cx.load_id_map(RAILS_TABLE_SERVICES).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let segment_map = cx.load_id_map(RAILS_TABLE_SEGMENTS).await?;
            let journal_entry_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let reminder_policy_map = cx.load_id_map(RAILS_TABLE_REMINDER_POLICIES).await?;

            let all_tax_rates = store_tax_rates::list(
                &mut cx.target_tx,
                TaxRateFilter {
                    include_archived: true,
                    ..Default::default()
                },
            )
            .await?;
            let mut tax_rate_millipercent_by_id: HashMap<Uuid, i32> = HashMap::with_capacity(all_tax_rates.len());
            let mut active_sales_rates_by_millipercent: HashMap<i32, Vec<Uuid>> = HashMap::new();
            for tr in all_tax_rates {
                tax_rate_millipercent_by_id.insert(tr.id, tr.rate_millipercent);
                if tr.archived_at.is_none() && tr.kind.charged_on_sales() {
                    active_sales_rates_by_millipercent
                        .entry(tr.rate_millipercent)
                        .or_default()
                        .push(tr.id);
                }
            }

            for row in invoice_rows {
                let rails_id: i64 = row.get("id");
                let rails_contact_id: i64 = row.get("contact_id");
                let raw_invoice_number: Option<String> = row.get("invoice_number");
                let raw_status: i32 = row.get("status");
                let issue_date: NaiveDate = row.get("issue_date");
                let due_date: NaiveDate = row.get("due_date");
                let raw_currency: String = row.get("currency");
                let subtotal_cents = Cents(row.get::<i64, _>("subtotal_cents"));
                let discount_cents = Cents(row.get::<i64, _>("discount_cents"));
                let tax_cents = Cents(row.get::<i64, _>("tax_cents"));
                let raw_tax_rate_bps: Option<i32> = row.get("tax_rate_bps");
                let total_cents = Cents(row.get::<i64, _>("total_cents"));
                let amount_paid_cents = Cents(row.get::<i64, _>("amount_paid_cents"));
                let balance_due_cents = Cents(row.get::<i64, _>("balance_due_cents"));
                let raw_notes: Option<String> = row.get("notes");
                let rails_journal_entry_id: Option<i64> = row.get("journal_entry_id");
                let posted_at: Option<DateTime<Utc>> = row.get("posted_at");
                let voided_at: Option<DateTime<Utc>> = row.get("voided_at");
                let last_sent_at: Option<DateTime<Utc>> = row.get("last_sent_at");
                let raw_payment_token: Option<String> = row.get("payment_token");
                let rails_reminder_policy_id: Option<i64> = row.get("reminder_policy_id");
                let reminders_paused: bool = row.get("reminders_paused");
                let raw_source: Option<String> = row.get("external_source");
                let raw_external_id: Option<String> = row.get("external_id");
                let external_created_at: Option<DateTime<Utc>> = row.get("external_created_at");
                let external_updated_at: Option<DateTime<Utc>> = row.get("external_updated_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&contact_id) = contact_map.get(&rails_contact_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_contact",
                        format!(
                            "Rails invoice {rails_id} references unimported contact_id {rails_contact_id}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(status) = InvoiceStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails invoice {rails_id} has unknown status value {raw_status}; skipped"),
                    );
                    continue;
                };

                if discount_cents.is_negative() || amount_paid_cents.is_negative() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "negative_amount",
                        format!(
                            "Rails invoice {rails_id} has negative discount_cents ({}) or amount_paid_cents ({}); skipped",
                            discount_cents.0, amount_paid_cents.0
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
                                "Rails invoice {rails_id} has invalid currency {raw_currency:?}; defaulted to {DEFAULT_CURRENCY}"
                            ),
                        );
                        DEFAULT_CURRENCY.to_owned()
                    }
                };

                let invoice_number = clean_optional_field(
                    rails_id,
                    raw_invoice_number.as_deref(),
                    "invoice_number",
                    MAX_INVOICE_NUMBER_CHARS,
                    &mut outcome,
                );
                let notes = clean_notes(rails_id, raw_notes.as_deref(), &mut outcome);
                let payment_token = clean_optional_field(
                    rails_id,
                    raw_payment_token.as_deref(),
                    "payment_token",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );
                let source = clean_optional_field(
                    rails_id,
                    raw_source.as_deref(),
                    "source",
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

                // Resolve legacy invoice-level tax_rate_bps (already thousandths of a percent)
                // to a matching active sales tax rate when unambiguous.
                let default_tax_rate_id = match raw_tax_rate_bps {
                    None => None,
                    Some(rate) if rate < 0 => {
                        outcome.flag(
                            rails_id,
                            "invalid_tax_rate",
                            format!("Rails invoice {rails_id} has negative tax_rate_bps {rate}; ignored"),
                        );
                        None
                    }
                    Some(rate) => match active_sales_rates_by_millipercent.get(&rate) {
                        Some(ids) if ids.len() == 1 => Some(ids[0]),
                        _ => None,
                    },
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
                                    "Rails invoice {rails_id} references unimported journal_entry_id {je_id}; \
                                     imported with journal_entry_id cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                // Prepare lines for this invoice.
                let raw_lines = lines_by_invoice.remove(&rails_id).unwrap_or_default();
                let mut prepared_lines = Vec::with_capacity(raw_lines.len());
                let mut calc_inputs = Vec::with_capacity(raw_lines.len());

                for lr in raw_lines {
                    let description = match lr.description.as_deref().map(str::trim) {
                        Some(d) if !d.is_empty() => {
                            if d.chars().count() > MAX_DESCRIPTION_CHARS {
                                outcome.flag(
                                    rails_id,
                                    "line_field_too_long",
                                    format!(
                                        "Rails invoice {rails_id} line {} description exceeds {MAX_DESCRIPTION_CHARS} chars; truncated",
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
                                    "Rails invoice {rails_id} line {} has blank description; line skipped",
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
                                    "Rails invoice {rails_id} line {} has invalid quantity {:?}; line skipped",
                                    lr.id, lr.quantity
                                ),
                            );
                            continue;
                        }
                    };

                    let position = if lr.position < 0 {
                        outcome.flag(
                            rails_id,
                            "invalid_line_position",
                            format!(
                                "Rails invoice {rails_id} line {} has negative position {}; clamped to 0",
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
                            Some(uuid) => Some(uuid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_tax_rate",
                                    format!(
                                        "Rails invoice {rails_id} line {} references unimported tax_rate_id {tid}; cleared",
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
                                    "Rails invoice {rails_id} line {} has negative tax_rate_bps_snapshot {r}; cleared",
                                    lr.id
                                ),
                            );
                            None
                        }
                    };

                    let service_id = match lr.service_id {
                        None => None,
                        Some(sid) => match service_map.get(&sid).copied() {
                            Some(uuid) => Some(uuid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_service",
                                    format!(
                                        "Rails invoice {rails_id} line {} references unimported service_id {sid}; cleared",
                                        lr.id
                                    ),
                                );
                                None
                            }
                        },
                    };

                    let revenue_account_id = match lr.revenue_account_id {
                        None => None,
                        Some(aid) => match account_map.get(&aid).copied() {
                            Some(uuid) => Some(uuid),
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_revenue_account",
                                    format!(
                                        "Rails invoice {rails_id} line {} references unimported revenue_account_id {aid}; cleared",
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
                                        "Rails invoice {rails_id} line {} references unimported segment_id {sid}; cleared",
                                        lr.id
                                    ),
                                );
                                None
                            }
                        },
                    };

                    let line_source = clean_optional_field(
                        rails_id,
                        lr.external_source.as_deref(),
                        "line.source",
                        MAX_EXTERNAL_CHARS,
                        &mut outcome,
                    );
                    let line_external_id = clean_optional_field(
                        rails_id,
                        lr.external_id.as_deref(),
                        "line.external_id",
                        MAX_EXTERNAL_CHARS,
                        &mut outcome,
                    );

                    // Effective rate for totals verification: snapshot first, then mapped tax rate.
                    let effective_rate = tax_rate_millipercent_snapshot
                        .or_else(|| tax_rate_id.and_then(|id| tax_rate_millipercent_by_id.get(&id).copied()));
                    calc_inputs.push(InvoiceLineCalcInput {
                        quantity,
                        unit_price: Cents(lr.unit_price_cents),
                        tax_rate_millipercent: effective_rate,
                    });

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
                        service_id,
                        revenue_account_id,
                        segment_id,
                        source: line_source,
                        external_id: line_external_id,
                        external_created_at: lr.external_created_at,
                        external_updated_at: lr.external_updated_at,
                        created_at: lr.created_at,
                        updated_at: lr.updated_at,
                    });
                }

                let reminder_policy_id = match rails_reminder_policy_id {
                    Some(pid) => match reminder_policy_map.get(&pid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_reminder_policy",
                                format!(
                                    "Rails invoice {rails_id} references unimported reminder_policy_id {pid}; imported with reminder_policy_id cleared"
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let imp_invoice = ImportInvoice {
                    contact_id,
                    invoice_number: invoice_number.as_deref(),
                    status,
                    issue_date,
                    due_date,
                    currency: &currency,
                    default_tax_rate_id,
                    subtotal_cents,
                    discount_cents,
                    tax_cents,
                    total_cents,
                    amount_paid_cents,
                    balance_due_cents,
                    notes: notes.as_deref(),
                    journal_entry_id,
                    posted_at,
                    voided_at,
                    last_sent_at,
                    payment_token: payment_token.as_deref(),
                    reminder_policy_id,
                    reminders_paused,
                    source: source.as_deref(),
                    external_id: external_id.as_deref(),
                    external_created_at,
                    external_updated_at,
                    created_at,
                    updated_at,
                };

                let imp_lines: Vec<ImportInvoiceLine<'_>> = prepared_lines
                    .iter()
                    .map(|l| ImportInvoiceLine {
                        id: l.id,
                        position: l.position,
                        description: &l.description,
                        quantity: l.quantity,
                        unit_price_cents: l.unit_price_cents,
                        amount_cents: l.amount_cents,
                        tax_rate_id: l.tax_rate_id,
                        tax_rate_millipercent_snapshot: l.tax_rate_millipercent_snapshot,
                        tax_amount_cents: l.tax_amount_cents,
                        service_id: l.service_id,
                        revenue_account_id: l.revenue_account_id,
                        segment_id: l.segment_id,
                        source: l.source.as_deref(),
                        external_id: l.external_id.as_deref(),
                        external_created_at: l.external_created_at,
                        external_updated_at: l.external_updated_at,
                        created_at: l.created_at,
                        updated_at: l.updated_at,
                    })
                    .collect();

                let existing_id = existing_invoice_map.get(&rails_id).copied();
                let res = store_invoices::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    &imp_invoice,
                    &imp_lines,
                )
                .await;

                match res {
                    Ok((inv, _stored_lines, upsert)) => {
                        cx.record_id(RAILS_TABLE_INVOICES, rails_id, inv.id).await?;
                        for l in &prepared_lines {
                            cx.record_id(RAILS_TABLE_INVOICE_LINES, l.rails_id, l.id).await?;
                        }
                        outcome.record_upsert(upsert);

                        // Flag posted invoices that have no linked journal entry (e.g.
                        // migrated AR whose ledger balance sits inside the opening entry).
                        if status == InvoiceStatus::Posted && journal_entry_id.is_none() {
                            outcome.flag(
                                rails_id,
                                "without_ledger_entry",
                                format!(
                                    "Rails posted invoice {rails_id} ({}) has no journal_entry_id; \
                                     imported as-is (ledger balance may sit in opening balances)",
                                    invoice_number.as_deref().unwrap_or("unnumbered")
                                ),
                            );
                        }

                        // Recompute totals via the single pure domain calculator and flag
                        // any discrepancy (Rails line-tax truncation, legacy invoice-level
                        // tax_rate_bps, or free tax_cents) without silently modifying stored totals.
                        match invoice::calculate_totals(&calc_inputs, discount_cents, amount_paid_cents, status) {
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
                                            "Rails invoice {rails_id} stored totals (subtotal={}, tax={}, total={}, balance={}) \
                                             differ from recomputed per-line totals (subtotal={}, tax={}, total={}, balance={}); \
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
                                        "Rails invoice {rails_id} totals could not be recomputed ({err}); \
                                         kept stored Rails figures unchanged"
                                    ),
                                );
                            }
                        }
                    }
                    Err(WriteError::DuplicateInvoiceNumber) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_invoice_number",
                            format!("Rails invoice {rails_id} collides on invoice_number {invoice_number:?}; skipped"),
                        );
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!(
                                "Rails invoice {rails_id} collides on (source={source:?}, external_id={external_id:?}); skipped"
                            ),
                        );
                    }
                    Err(WriteError::DuplicatePaymentToken) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_payment_token",
                            format!("Rails invoice {rails_id} collides on payment_token; skipped"),
                        );
                    }
                    Err(WriteError::DuplicateLineExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_line_external_id",
                            format!("Rails invoice {rails_id} has duplicate line external_id values; skipped"),
                        );
                    }
                    Err(WriteError::ImmutableInvoice) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "immutable_invoice_changed",
                            format!(
                                "Rails invoice {rails_id} is already imported as {status} and immutable fields changed; skipped"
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
