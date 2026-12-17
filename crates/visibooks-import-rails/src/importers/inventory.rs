//! Imports Rails `books_items` and `books_inventory_movements` (team-owned rows)
//! into VisiBooks `inventory_items` and `inventory_movements`, recording
//! `import_id_map` entries for both tables.
//!
//! - `InventoryItemsImporter` runs after `books_accounts` so optional
//!   `inventory_account_id` and `cogs_account_id` remap and validate against
//!   company account types. Invalid optional fields are flagged and cleared so
//!   the item row still imports.
//! - `InventoryMovementsImporter` runs after `books_items`, `books_journal_entries`,
//!   and `books_segments`. Rows are ordered so originals precede reversals
//!   (`reversal_of_id`). Already-imported movements are skipped cleanly because
//!   `inventory_movements` is append-only.
//! - Seam for bills (#87) and debit notes (#90): movements with Rails
//!   `source_type` `"Books::BillLine"` or `"Books::DebitNoteLine"` look up
//!   `books_bill_lines` / `books_debit_note_lines` in `import_id_map` and also
//!   link `journal_entry_id` when the parent Rails bill/debit note table exists;
//!   when the line table has not been imported yet, the movement still imports
//!   with `source_id = NULL` and a flag so on-hand and GL balances still tie out.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{AccountSubType, AccountType};
use visibooks_domain::inventory::{
    DEFAULT_BASE_UNIT, MAX_EXTERNAL_CHARS, MAX_NAME_CHARS, MovementSourceType, StockQuantity, normalize_base_unit,
    normalize_optional_text, normalize_sku, validate_cogs_account, validate_inventory_account, validate_movement,
};
use visibooks_store::accounts;
use visibooks_store::inventory::{self, ImportInventoryItem, ImportInventoryMovement, WriteError};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::segments::RAILS_TABLE_SEGMENTS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_ITEMS: &str = "books_items";
pub const RAILS_TABLE_INVENTORY_MOVEMENTS: &str = "books_inventory_movements";
pub const RAILS_TABLE_BILL_LINES: &str = "books_bill_lines";
pub const RAILS_TABLE_DEBIT_NOTE_LINES: &str = "books_debit_note_lines";

pub struct InventoryItemsImporter;
pub struct InventoryMovementsImporter;

fn clean_optional_field(
    rails_id: i64,
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
    outcome: &mut TableOutcome,
) -> Option<String> {
    match normalize_optional_text(raw, field, max_chars) {
        Ok(v) => v,
        Err(_) => {
            outcome.flag(
                rails_id,
                "field_too_long",
                format!(
                    "Rails item {rails_id} has {field} longer than {max_chars} characters; \
                     imported with {field} cleared"
                ),
            );
            None
        }
    }
}

impl TableImporter for InventoryItemsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_ITEMS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_ITEMS);
            if !cx.rails_table_exists(RAILS_TABLE_ITEMS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, name, sku, base_unit, default_cost_cents,
                        inventory_account_id, cogs_account_id, active,
                        external_source, external_id,
                        external_created_at::timestamptz AS external_created_at,
                        external_updated_at::timestamptz AS external_updated_at,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_items
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_ITEMS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let account_meta: HashMap<Uuid, (AccountType, Option<AccountSubType>)> =
                accounts::list(&mut cx.target_tx, None, None)
                    .await?
                    .into_iter()
                    .map(|a| (a.id, (a.account_type, a.sub_type)))
                    .collect();

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: Option<String> = row.get("name");
                let raw_sku: Option<String> = row.get("sku");
                let raw_base_unit: Option<String> = row.get("base_unit");
                let raw_default_cost: Option<i64> = row.get("default_cost_cents");
                let rails_inventory_acct: Option<i64> = row.get("inventory_account_id");
                let rails_cogs_acct: Option<i64> = row.get("cogs_account_id");
                let active: bool = row.get("active");
                let raw_ext_source: Option<String> = row.get("external_source");
                let raw_ext_id: Option<String> = row.get("external_id");
                let external_created_at: Option<DateTime<Utc>> = row.get("external_created_at");
                let external_updated_at: Option<DateTime<Utc>> = row.get("external_updated_at");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let name = raw_name.as_deref().unwrap_or("").trim();
                let name_len = name.chars().count();
                if name_len == 0 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_name",
                        format!("Rails item {rails_id} has a blank name; skipped"),
                    );
                    continue;
                }
                if name_len > MAX_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "name_too_long",
                        format!("Rails item {rails_id} name exceeds {MAX_NAME_CHARS} characters; skipped"),
                    );
                    continue;
                }

                let sku = match normalize_sku(raw_sku.as_deref()) {
                    Ok(v) => v,
                    Err(_) => {
                        outcome.flag(
                            rails_id,
                            "sku_too_long",
                            format!("Rails item {rails_id} sku exceeds limit; imported with sku cleared"),
                        );
                        None
                    }
                };

                let base_unit = match normalize_base_unit(raw_base_unit.as_deref()) {
                    Ok(v) => v,
                    Err(_) => {
                        outcome.flag(
                            rails_id,
                            "base_unit_too_long",
                            format!(
                                "Rails item {rails_id} base_unit exceeds 32 characters; defaulted to \"{DEFAULT_BASE_UNIT}\""
                            ),
                        );
                        DEFAULT_BASE_UNIT.to_owned()
                    }
                };

                let default_cost_cents = match raw_default_cost {
                    Some(c) if c < 0 => {
                        outcome.flag(
                            rails_id,
                            "negative_default_cost",
                            format!("Rails item {rails_id} has negative default_cost_cents ({c}); cleared"),
                        );
                        None
                    }
                    other => other.map(Cents),
                };

                let inventory_account_id = match rails_inventory_acct {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(uuid) => match account_meta.get(&uuid).copied() {
                            Some((acct_type, sub_type)) if validate_inventory_account(acct_type, sub_type).is_ok() => {
                                Some(uuid)
                            }
                            Some((acct_type, sub_type)) => {
                                outcome.flag(
                                    rails_id,
                                    "invalid_inventory_account",
                                    format!(
                                        "Rails item {rails_id} references account {aid} (type {acct_type}, sub_type {sub_type:?}) which is not an inventory/other_asset asset; cleared"
                                    ),
                                );
                                None
                            }
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_inventory_account",
                                    format!(
                                        "Rails item {rails_id} references missing inventory_account_id {aid}; cleared"
                                    ),
                                );
                                None
                            }
                        },
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_inventory_account",
                                format!(
                                    "Rails item {rails_id} references unimported inventory_account_id {aid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let cogs_account_id = match rails_cogs_acct {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(uuid) => match account_meta.get(&uuid).copied() {
                            Some((acct_type, _)) if validate_cogs_account(acct_type).is_ok() => Some(uuid),
                            Some((acct_type, _)) => {
                                outcome.flag(
                                    rails_id,
                                    "invalid_cogs_account",
                                    format!(
                                        "Rails item {rails_id} references account {aid} (type {acct_type}) which is not an expense; cleared"
                                    ),
                                );
                                None
                            }
                            None => {
                                outcome.flag(
                                    rails_id,
                                    "missing_cogs_account",
                                    format!("Rails item {rails_id} references missing cogs_account_id {aid}; cleared"),
                                );
                                None
                            }
                        },
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_cogs_account",
                                format!("Rails item {rails_id} references unimported cogs_account_id {aid}; cleared"),
                            );
                            None
                        }
                    },
                };

                let external_source = clean_optional_field(
                    rails_id,
                    raw_ext_source.as_deref(),
                    "external_source",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );
                let external_id = clean_optional_field(
                    rails_id,
                    raw_ext_id.as_deref(),
                    "external_id",
                    MAX_EXTERNAL_CHARS,
                    &mut outcome,
                );

                let existing_id = existing_map.get(&rails_id).copied();
                let res = inventory::import_upsert_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportInventoryItem {
                        name,
                        sku: sku.as_deref(),
                        base_unit: &base_unit,
                        default_cost_cents,
                        inventory_account_id,
                        cogs_account_id,
                        active,
                        external_source: external_source.as_deref(),
                        external_id: external_id.as_deref(),
                        external_created_at,
                        external_updated_at,
                        created_at,
                        updated_at,
                    },
                )
                .await;

                match res {
                    Ok((imported, upsert)) => {
                        cx.record_id(RAILS_TABLE_ITEMS, rails_id, imported.id).await?;
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateSku) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_sku",
                            format!(
                                "Rails item {rails_id} conflicts with an existing sku {:?}; skipped",
                                sku
                            ),
                        );
                    }
                    Err(WriteError::DuplicateExternalId) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_external_id",
                            format!("Rails item {rails_id} conflicts on external identity; skipped"),
                        );
                    }
                    Err(WriteError::InvalidInventoryAccount)
                    | Err(WriteError::InvalidCogsAccount)
                    | Err(WriteError::DuplicateReversal)
                    | Err(WriteError::EmptyMovement) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails item {rails_id} violated a database check constraint; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                }
            }

            Ok(outcome)
        })
    }
}

struct RawMovementRow {
    rails_id: i64,
    item_id: i64,
    occurred_on: NaiveDate,
    raw_quantity: String,
    value_cents: i64,
    unit_cost_snapshot: Option<i64>,
    source_type: String,
    source_id: i64,
    segment_id: Option<i64>,
    provisional: bool,
    reversal_of_id: Option<i64>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// Orders movement rows so any `reversal_of_id` target precedes its reversal.
fn order_originals_first(rows: Vec<RawMovementRow>) -> Vec<RawMovementRow> {
    let parent_by_id: HashMap<i64, Option<i64>> = rows.iter().map(|r| (r.rails_id, r.reversal_of_id)).collect();
    let mut visited: HashSet<i64> = HashSet::new();
    let mut order: Vec<i64> = Vec::with_capacity(rows.len());

    fn visit(
        id: i64,
        parent_by_id: &HashMap<i64, Option<i64>>,
        visited: &mut HashSet<i64>,
        visiting: &mut HashSet<i64>,
        order: &mut Vec<i64>,
    ) {
        if visited.contains(&id) || visiting.contains(&id) {
            return;
        }
        visiting.insert(id);
        if let Some(Some(parent_id)) = parent_by_id.get(&id)
            && parent_by_id.contains_key(parent_id)
        {
            visit(*parent_id, parent_by_id, visited, visiting, order);
        }
        visiting.remove(&id);
        visited.insert(id);
        order.push(id);
    }

    let mut visiting = HashSet::new();
    for r in &rows {
        visit(r.rails_id, &parent_by_id, &mut visited, &mut visiting, &mut order);
    }

    let mut by_id: HashMap<i64, RawMovementRow> = rows.into_iter().map(|r| (r.rails_id, r)).collect();
    order.into_iter().filter_map(|id| by_id.remove(&id)).collect()
}

/// Best-effort lookup from Rails `books_bill_lines.id` -> parent `books_bills.journal_entry_id`.
async fn load_rails_bill_line_je_map(cx: &mut ImportContext) -> anyhow::Result<HashMap<i64, i64>> {
    if !cx.rails_table_exists("books_bill_lines").await? || !cx.rails_table_exists("books_bills").await? {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT bl.id AS line_id, b.journal_entry_id
         FROM books_bill_lines bl
         JOIN books_bills b ON b.id = bl.bill_id
         WHERE b.owner_type = $1 AND b.owner_id = $2
           AND b.journal_entry_id IS NOT NULL",
    )
    .bind(cx.rails_owner_type)
    .bind(cx.rails_company_id)
    .fetch_all(&mut *cx.rails_tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get::<i64, _>("line_id"), r.get::<i64, _>("journal_entry_id")))
        .collect())
}

/// Best-effort lookup from Rails `books_debit_note_lines.id` -> parent `books_debit_notes.journal_entry_id`.
async fn load_rails_debit_note_line_je_map(cx: &mut ImportContext) -> anyhow::Result<HashMap<i64, i64>> {
    if !cx.rails_table_exists("books_debit_note_lines").await? || !cx.rails_table_exists("books_debit_notes").await? {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT dnl.id AS line_id, dn.journal_entry_id
         FROM books_debit_note_lines dnl
         JOIN books_debit_notes dn ON dn.id = dnl.debit_note_id
         WHERE dn.owner_type = $1 AND dn.owner_id = $2
           AND dn.journal_entry_id IS NOT NULL",
    )
    .bind(cx.rails_owner_type)
    .bind(cx.rails_company_id)
    .fetch_all(&mut *cx.rails_tx)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get::<i64, _>("line_id"), r.get::<i64, _>("journal_entry_id")))
        .collect())
}

impl TableImporter for InventoryMovementsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_INVENTORY_MOVEMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_INVENTORY_MOVEMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_INVENTORY_MOVEMENTS).await? {
                return Ok(outcome);
            }

            let raw_rows = sqlx::query(
                "SELECT id, item_id, occurred_on, quantity::text AS quantity, value_cents,
                        unit_cost_snapshot, source_type, source_id, segment_id,
                        provisional, reversal_of_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_inventory_movements
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY occurred_on ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if raw_rows.is_empty() {
                return Ok(outcome);
            }

            let rows: Vec<RawMovementRow> = raw_rows
                .into_iter()
                .map(|r| RawMovementRow {
                    rails_id: r.get("id"),
                    item_id: r.get("item_id"),
                    occurred_on: r.get("occurred_on"),
                    raw_quantity: r.get("quantity"),
                    value_cents: r.get("value_cents"),
                    unit_cost_snapshot: r.get("unit_cost_snapshot"),
                    source_type: r.get("source_type"),
                    source_id: r.get("source_id"),
                    segment_id: r.get("segment_id"),
                    provisional: r.get("provisional"),
                    reversal_of_id: r.get("reversal_of_id"),
                    created_at: r.get("created_at"),
                    updated_at: r.get("updated_at"),
                })
                .collect();

            let ordered = order_originals_first(rows);

            let mut movement_map = cx.load_id_map(RAILS_TABLE_INVENTORY_MOVEMENTS).await?;
            let item_map = cx.load_id_map(RAILS_TABLE_ITEMS).await?;
            let je_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let segment_map = cx.load_id_map(RAILS_TABLE_SEGMENTS).await?;
            let bill_line_map = cx.load_id_map(RAILS_TABLE_BILL_LINES).await?;
            let debit_note_line_map = cx.load_id_map(RAILS_TABLE_DEBIT_NOTE_LINES).await?;
            let bill_line_je_map = load_rails_bill_line_je_map(cx).await?;
            let debit_note_line_je_map = load_rails_debit_note_line_je_map(cx).await?;

            for row in ordered {
                let rails_id = row.rails_id;
                if movement_map.contains_key(&rails_id) {
                    outcome.record_skipped();
                    continue;
                }

                let Some(&item_id) = item_map.get(&row.item_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unmapped_item",
                        format!(
                            "Rails inventory movement {rails_id} references unimported item_id {}; skipped",
                            row.item_id
                        ),
                    );
                    continue;
                };

                let Ok(quantity) = row.raw_quantity.parse::<StockQuantity>() else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_quantity",
                        format!(
                            "Rails inventory movement {rails_id} has invalid quantity {:?}; skipped",
                            row.raw_quantity
                        ),
                    );
                    continue;
                };

                let value_cents = Cents(row.value_cents);
                if let Err(err) = validate_movement(quantity, value_cents) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        err.code(),
                        format!("Rails inventory movement {rails_id}: {err}; skipped"),
                    );
                    continue;
                }

                let Some(source_type) = MovementSourceType::from_rails_source_type(&row.source_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unsupported_source_type",
                        format!(
                            "Rails inventory movement {rails_id} has unsupported source_type {:?}; skipped",
                            row.source_type
                        ),
                    );
                    continue;
                };

                let (source_id, journal_entry_id) = match source_type {
                    MovementSourceType::JournalEntry => {
                        let Some(&je_uuid) = je_map.get(&row.source_id) else {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "unmapped_source",
                                format!(
                                    "Rails inventory movement {rails_id} references unimported journal_entry_id {}; skipped",
                                    row.source_id
                                ),
                            );
                            continue;
                        };
                        (Some(je_uuid), Some(je_uuid))
                    }
                    MovementSourceType::BillLine => {
                        let mapped_line = bill_line_map.get(&row.source_id).copied();
                        if mapped_line.is_none() {
                            outcome.flag(
                                rails_id,
                                "source_bill_line_deferred",
                                format!(
                                    "Rails inventory movement {rails_id} references books_bill_lines id {}; \
                                     bills are not yet imported (#87), imported with source_id cleared",
                                    row.source_id
                                ),
                            );
                        }
                        let linked_je = bill_line_je_map
                            .get(&row.source_id)
                            .and_then(|je_id| je_map.get(je_id).copied());
                        (mapped_line, linked_je)
                    }
                    MovementSourceType::DebitNoteLine => {
                        let mapped_line = debit_note_line_map.get(&row.source_id).copied();
                        if mapped_line.is_none() {
                            outcome.flag(
                                rails_id,
                                "source_debit_note_line_deferred",
                                format!(
                                    "Rails inventory movement {rails_id} references books_debit_note_lines id {}; \
                                     debit notes are not yet imported (#90), imported with source_id cleared",
                                    row.source_id
                                ),
                            );
                        }
                        let linked_je = debit_note_line_je_map
                            .get(&row.source_id)
                            .and_then(|je_id| je_map.get(je_id).copied());
                        (mapped_line, linked_je)
                    }
                };

                let segment_id = match row.segment_id {
                    None => None,
                    Some(sid) => match segment_map.get(&sid).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_segment",
                                format!(
                                    "Rails inventory movement {rails_id} references unimported segment_id {sid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let reversal_of_id = match row.reversal_of_id {
                    None => None,
                    Some(orig_id) => match movement_map.get(&orig_id).copied() {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unmapped_reversal_of",
                                format!(
                                    "Rails inventory movement {rails_id} references unimported reversal_of_id {orig_id}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let res = inventory::import_insert_movement_in_savepoint(
                    &mut cx.target_tx,
                    cx.company_id,
                    ImportInventoryMovement {
                        item_id,
                        occurred_on: row.occurred_on,
                        quantity,
                        value_cents,
                        unit_cost_snapshot: row.unit_cost_snapshot.map(Cents),
                        source_type,
                        source_id,
                        journal_entry_id,
                        segment_id,
                        provisional: row.provisional,
                        reversal_of_id,
                        created_at: row.created_at,
                        updated_at: row.updated_at,
                    },
                )
                .await;

                match res {
                    Ok(inserted) => {
                        cx.record_id(RAILS_TABLE_INVENTORY_MOVEMENTS, rails_id, inserted.id)
                            .await?;
                        movement_map.insert(rails_id, inserted.id);
                        outcome.record_imported();
                    }
                    Err(WriteError::DuplicateReversal) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_reversal",
                            format!(
                                "Rails inventory movement {rails_id} reverses a movement that was already reversed; skipped"
                            ),
                        );
                    }
                    Err(WriteError::EmptyMovement) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "empty_movement",
                            format!("Rails inventory movement {rails_id} moves neither quantity nor value; skipped"),
                        );
                    }
                    Err(WriteError::Db(err)) => return Err(err),
                    Err(_) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "constraint_violation",
                            format!("Rails inventory movement {rails_id} violated a database constraint; skipped"),
                        );
                    }
                }
            }

            Ok(outcome)
        })
    }
}
