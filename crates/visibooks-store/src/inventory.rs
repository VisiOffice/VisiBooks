//! Inventory items and append-only stock movement ledger persistence.
//!
//! Every query runs inside an RLS-scoped [`Tx`].

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::{Acquire, PgConnection, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::inventory::{MovementSourceType, OnHandSummary, ShelfState, StockQuantity};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

/// Stored inventory item row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InventoryItem {
    pub id: Uuid,
    pub name: String,
    pub sku: Option<String>,
    pub base_unit: String,
    pub default_cost_cents: Option<Cents>,
    pub inventory_account_id: Option<Uuid>,
    pub cogs_account_id: Option<Uuid>,
    pub active: bool,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Stored append-only inventory movement row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InventoryMovement {
    pub id: Uuid,
    pub item_id: Uuid,
    pub occurred_on: NaiveDate,
    pub quantity: StockQuantity,
    pub value_cents: Cents,
    pub unit_cost_snapshot: Option<Cents>,
    pub source_type: MovementSourceType,
    pub source_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub provisional: bool,
    pub reversal_of_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Movement row enriched with its optional segment display name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovementRowWithSegment {
    pub movement: InventoryMovement,
    pub segment_name: Option<String>,
}

/// Filter options for [`list`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ItemFilter<'a> {
    pub include_inactive: bool,
    pub query: Option<&'a str>,
}

/// Parameters for creating an inventory item.
pub struct NewInventoryItem<'a> {
    pub name: &'a str,
    pub sku: Option<&'a str>,
    pub base_unit: &'a str,
    pub default_cost_cents: Option<Cents>,
    pub inventory_account_id: Option<Uuid>,
    pub cogs_account_id: Option<Uuid>,
    pub active: bool,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

/// Parameters for updating an inventory item.
pub struct UpdateInventoryItem<'a> {
    pub name: &'a str,
    pub sku: Option<&'a str>,
    pub base_unit: &'a str,
    pub default_cost_cents: Option<Cents>,
    pub inventory_account_id: Option<Uuid>,
    pub cogs_account_id: Option<Uuid>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
}

/// Parameters for importing an inventory item from Rails.
pub struct ImportInventoryItem<'a> {
    pub name: &'a str,
    pub sku: Option<&'a str>,
    pub base_unit: &'a str,
    pub default_cost_cents: Option<Cents>,
    pub inventory_account_id: Option<Uuid>,
    pub cogs_account_id: Option<Uuid>,
    pub active: bool,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub external_created_at: Option<DateTime<Utc>>,
    pub external_updated_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Parameters for inserting a new append-only stock movement.
pub struct NewInventoryMovement {
    pub item_id: Uuid,
    pub occurred_on: NaiveDate,
    pub quantity: StockQuantity,
    pub value_cents: Cents,
    pub unit_cost_snapshot: Option<Cents>,
    pub source_type: MovementSourceType,
    pub source_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub provisional: bool,
    pub reversal_of_id: Option<Uuid>,
}

/// Parameters for importing a historic stock movement from Rails.
pub struct ImportInventoryMovement {
    pub item_id: Uuid,
    pub occurred_on: NaiveDate,
    pub quantity: StockQuantity,
    pub value_cents: Cents,
    pub unit_cost_snapshot: Option<Cents>,
    pub source_type: MovementSourceType,
    pub source_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub segment_id: Option<Uuid>,
    pub provisional: bool,
    pub reversal_of_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateSku,
    DuplicateExternalId,
    InvalidInventoryAccount,
    InvalidCogsAccount,
    DuplicateReversal,
    EmptyMovement,
    Db(anyhow::Error),
}

impl From<sqlx::Error> for WriteError {
    fn from(e: sqlx::Error) -> Self {
        if let sqlx::Error::Database(db) = &e {
            if db.code().as_deref() == Some("23505") {
                return match db.constraint() {
                    Some("inventory_items_company_sku_unique") => WriteError::DuplicateSku,
                    Some(
                        "inventory_items_company_external_unique"
                        | "inventory_items_company_external_id_no_source_unique",
                    ) => WriteError::DuplicateExternalId,
                    Some("inventory_movements_company_reversal_of_unique") => WriteError::DuplicateReversal,
                    _ => WriteError::Db(e.into()),
                };
            }
            if db.code().as_deref() == Some("23514") {
                return match db.constraint() {
                    Some("inventory_items_inventory_account_invalid") => WriteError::InvalidInventoryAccount,
                    Some("inventory_items_cogs_account_invalid") => WriteError::InvalidCogsAccount,
                    Some("inventory_movements_moves_something") => WriteError::EmptyMovement,
                    _ => WriteError::Db(e.into()),
                };
            }
        }
        WriteError::Db(e.into())
    }
}

macro_rules! item_cols {
    () => {
        "id, name, sku, base_unit, default_cost_cents, inventory_account_id, \
         cogs_account_id, active, external_source, external_id, external_created_at, \
         external_updated_at, created_at, updated_at"
    };
}

macro_rules! movement_cols {
    () => {
        "id, item_id, occurred_on, quantity::text AS quantity, value_cents, \
         unit_cost_snapshot, source_type, source_id, journal_entry_id, segment_id, provisional, \
         reversal_of_id, created_at, updated_at"
    };
}

macro_rules! movement_cols_aliased {
    () => {
        "m.id, m.item_id, m.occurred_on, m.quantity::text AS quantity, \
         m.value_cents, m.unit_cost_snapshot, m.source_type, m.source_id, m.journal_entry_id, \
         m.segment_id, m.provisional, m.reversal_of_id, m.created_at, m.updated_at"
    };
}

fn item_from_row(r: &sqlx::postgres::PgRow) -> InventoryItem {
    let default_cost_cents: Option<i64> = r.get("default_cost_cents");
    InventoryItem {
        id: r.get("id"),
        name: r.get("name"),
        sku: r.get("sku"),
        base_unit: r.get("base_unit"),
        default_cost_cents: default_cost_cents.map(Cents),
        inventory_account_id: r.get("inventory_account_id"),
        cogs_account_id: r.get("cogs_account_id"),
        active: r.get("active"),
        external_source: r.get("external_source"),
        external_id: r.get("external_id"),
        external_created_at: r.get("external_created_at"),
        external_updated_at: r.get("external_updated_at"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

fn movement_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<InventoryMovement> {
    let raw_qty: String = r.get("quantity");
    let quantity: StockQuantity = raw_qty
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid inventory_movement quantity in db ({raw_qty:?}): {e}"))?;
    let raw_source_type: &str = r.get("source_type");
    let source_type = MovementSourceType::parse(raw_source_type)
        .ok_or_else(|| anyhow::anyhow!("invalid inventory_movement source_type in db: {raw_source_type}"))?;
    let unit_cost_snapshot: Option<i64> = r.get("unit_cost_snapshot");
    Ok(InventoryMovement {
        id: r.get("id"),
        item_id: r.get("item_id"),
        occurred_on: r.get("occurred_on"),
        quantity,
        value_cents: Cents(r.get("value_cents")),
        unit_cost_snapshot: unit_cost_snapshot.map(Cents),
        source_type,
        source_id: r.get("source_id"),
        journal_entry_id: r.get("journal_entry_id"),
        segment_id: r.get("segment_id"),
        provisional: r.get("provisional"),
        reversal_of_id: r.get("reversal_of_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    out
}

/// Lists inventory items ordered by case-insensitive name, optionally including
/// inactive rows and/or filtering by a case-insensitive substring on name or SKU.
pub async fn list(tx: &mut Tx, filter: ItemFilter<'_>) -> anyhow::Result<Vec<InventoryItem>> {
    let pattern = filter
        .query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(|q| format!("%{}%", escape_like(q)));

    let rows = sqlx::query(concat!(
        "SELECT ",
        item_cols!(),
        " FROM inventory_items \
         WHERE ($1 OR active) \
           AND ($2::text IS NULL OR name ILIKE $2 ESCAPE '\\' OR COALESCE(sku, '') ILIKE $2 ESCAPE '\\') \
         ORDER BY lower(name), name, id"
    ))
    .bind(filter.include_inactive)
    .bind(pattern.as_deref())
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(item_from_row).collect())
}

async fn get_by_id_on(conn: &mut PgConnection, id: Uuid) -> anyhow::Result<Option<InventoryItem>> {
    let row = sqlx::query(concat!("SELECT ", item_cols!(), " FROM inventory_items WHERE id = $1"))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    Ok(row.as_ref().map(item_from_row))
}

pub async fn get_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<InventoryItem>> {
    get_by_id_on(tx, id).await
}

pub async fn find_by_sku(tx: &mut Tx, sku: &str) -> anyhow::Result<Option<InventoryItem>> {
    let row = sqlx::query(concat!("SELECT ", item_cols!(), " FROM inventory_items WHERE sku = $1"))
        .bind(sku)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(item_from_row))
}

pub async fn find_by_lower_name(tx: &mut Tx, name: &str) -> anyhow::Result<Option<InventoryItem>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        item_cols!(),
        " FROM inventory_items WHERE lower(name) = lower($1) ORDER BY id LIMIT 1"
    ))
    .bind(name)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(item_from_row))
}

/// Locks inventory item rows in deterministic ascending UUID order (`FOR UPDATE`)
/// before reading or mutating the shelf, preventing deadlocks and concurrent
/// double-costing against the same shelf.
pub async fn lock_items(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<InventoryItem>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut sorted: Vec<Uuid> = ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let rows = sqlx::query(concat!(
        "SELECT ",
        item_cols!(),
        " FROM inventory_items WHERE id = ANY($1) ORDER BY id FOR UPDATE"
    ))
    .bind(&sorted)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(item_from_row).collect())
}

pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewInventoryItem<'_>,
    at: DateTime<Utc>,
) -> Result<InventoryItem, WriteError> {
    let id = new_id();
    let row = sqlx::query(concat!(
        "INSERT INTO inventory_items (
            id, company_id, name, sku, base_unit, default_cost_cents,
            inventory_account_id, cogs_account_id, active,
            external_source, external_id, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $12)
         RETURNING ",
        item_cols!()
    ))
    .bind(id)
    .bind(company_id)
    .bind(new.name)
    .bind(new.sku)
    .bind(new.base_unit)
    .bind(new.default_cost_cents.map(|c| c.0))
    .bind(new.inventory_account_id)
    .bind(new.cogs_account_id)
    .bind(new.active)
    .bind(new.external_source)
    .bind(new.external_id)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(item_from_row(&row))
}

pub async fn update(
    tx: &mut Tx,
    id: Uuid,
    upd: UpdateInventoryItem<'_>,
    at: DateTime<Utc>,
) -> Result<Option<InventoryItem>, WriteError> {
    let row = sqlx::query(concat!(
        "UPDATE inventory_items
         SET name = $2,
             sku = $3,
             base_unit = $4,
             default_cost_cents = $5,
             inventory_account_id = $6,
             cogs_account_id = $7,
             external_source = $8,
             external_id = $9,
             updated_at = $10
         WHERE id = $1
         RETURNING ",
        item_cols!()
    ))
    .bind(id)
    .bind(upd.name)
    .bind(upd.sku)
    .bind(upd.base_unit)
    .bind(upd.default_cost_cents.map(|c| c.0))
    .bind(upd.inventory_account_id)
    .bind(upd.cogs_account_id)
    .bind(upd.external_source)
    .bind(upd.external_id)
    .bind(at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(item_from_row))
}

pub async fn set_active(
    tx: &mut Tx,
    id: Uuid,
    active: bool,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<InventoryItem>> {
    let row = sqlx::query(concat!(
        "UPDATE inventory_items SET active = $2, updated_at = $3 WHERE id = $1 RETURNING ",
        item_cols!()
    ))
    .bind(id)
    .bind(active)
    .bind(at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(item_from_row))
}

async fn import_upsert_on(
    conn: &mut PgConnection,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    row: ImportInventoryItem<'_>,
) -> Result<(InventoryItem, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id
        && let Some(cur) = get_by_id_on(conn, id).await.map_err(WriteError::Db)?
    {
        let same = cur.name == row.name
            && cur.sku.as_deref() == row.sku
            && cur.base_unit == row.base_unit
            && cur.default_cost_cents == row.default_cost_cents
            && cur.inventory_account_id == row.inventory_account_id
            && cur.cogs_account_id == row.cogs_account_id
            && cur.active == row.active
            && cur.external_source.as_deref() == row.external_source
            && cur.external_id.as_deref() == row.external_id
            && cur.external_created_at == row.external_created_at
            && cur.external_updated_at == row.external_updated_at;
        if same {
            return Ok((cur, UpsertOutcome::Unchanged));
        }

        let updated = sqlx::query(concat!(
            "UPDATE inventory_items
             SET name = $2,
                 sku = $3,
                 base_unit = $4,
                 default_cost_cents = $5,
                 inventory_account_id = $6,
                 cogs_account_id = $7,
                 active = $8,
                 external_source = $9,
                 external_id = $10,
                 external_created_at = $11,
                 external_updated_at = $12,
                 updated_at = $13
             WHERE id = $1
             RETURNING ",
            item_cols!()
        ))
        .bind(id)
        .bind(row.name)
        .bind(row.sku)
        .bind(row.base_unit)
        .bind(row.default_cost_cents.map(|c| c.0))
        .bind(row.inventory_account_id)
        .bind(row.cogs_account_id)
        .bind(row.active)
        .bind(row.external_source)
        .bind(row.external_id)
        .bind(row.external_created_at)
        .bind(row.external_updated_at)
        .bind(row.updated_at)
        .fetch_one(&mut *conn)
        .await?;
        return Ok((item_from_row(&updated), UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    let inserted = sqlx::query(concat!(
        "INSERT INTO inventory_items (
            id, company_id, name, sku, base_unit, default_cost_cents,
            inventory_account_id, cogs_account_id, active,
            external_source, external_id, external_created_at, external_updated_at,
            created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         RETURNING ",
        item_cols!()
    ))
    .bind(id)
    .bind(company_id)
    .bind(row.name)
    .bind(row.sku)
    .bind(row.base_unit)
    .bind(row.default_cost_cents.map(|c| c.0))
    .bind(row.inventory_account_id)
    .bind(row.cogs_account_id)
    .bind(row.active)
    .bind(row.external_source)
    .bind(row.external_id)
    .bind(row.external_created_at)
    .bind(row.external_updated_at)
    .bind(row.created_at)
    .bind(row.updated_at)
    .fetch_one(&mut *conn)
    .await?;
    Ok((item_from_row(&inserted), UpsertOutcome::Inserted))
}

/// Idempotent import upsert for a Rails `books_items` row.
pub async fn import_upsert(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    row: ImportInventoryItem<'_>,
) -> Result<(InventoryItem, UpsertOutcome), WriteError> {
    import_upsert_on(tx, company_id, existing_id, row).await
}

/// Distinct `inventory_account_id` values named on any item in this company.
pub async fn distinct_item_inventory_account_ids(tx: &mut Tx) -> anyhow::Result<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT inventory_account_id
         FROM inventory_items
         WHERE inventory_account_id IS NOT NULL
         ORDER BY inventory_account_id",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids)
}

/// Appends one row to the immutable stock movement ledger.
pub async fn insert_movement(
    tx: &mut Tx,
    company_id: Uuid,
    new: NewInventoryMovement,
    at: DateTime<Utc>,
) -> Result<InventoryMovement, WriteError> {
    let id = new_id();
    let row = sqlx::query(concat!(
        "INSERT INTO inventory_movements (
            id, company_id, item_id, occurred_on, quantity, value_cents,
            unit_cost_snapshot, source_type, source_id, journal_entry_id,
            segment_id, provisional, reversal_of_id, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5::numeric(12, 4), $6, $7, $8, $9, $10, $11, $12, $13, $14, $14)
         RETURNING ",
        movement_cols!()
    ))
    .bind(id)
    .bind(company_id)
    .bind(new.item_id)
    .bind(new.occurred_on)
    .bind(new.quantity.to_string())
    .bind(new.value_cents.0)
    .bind(new.unit_cost_snapshot.map(|c| c.0))
    .bind(new.source_type.as_str())
    .bind(new.source_id)
    .bind(new.journal_entry_id)
    .bind(new.segment_id)
    .bind(new.provisional)
    .bind(new.reversal_of_id)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    movement_from_row(&row).map_err(WriteError::Db)
}

async fn import_insert_movement_on(
    conn: &mut PgConnection,
    company_id: Uuid,
    row: ImportInventoryMovement,
) -> Result<InventoryMovement, WriteError> {
    let id = new_id();
    let inserted = sqlx::query(concat!(
        "INSERT INTO inventory_movements (
            id, company_id, item_id, occurred_on, quantity, value_cents,
            unit_cost_snapshot, source_type, source_id, journal_entry_id,
            segment_id, provisional, reversal_of_id, created_at, updated_at
         )
         VALUES ($1, $2, $3, $4, $5::numeric(12, 4), $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         RETURNING ",
        movement_cols!()
    ))
    .bind(id)
    .bind(company_id)
    .bind(row.item_id)
    .bind(row.occurred_on)
    .bind(row.quantity.to_string())
    .bind(row.value_cents.0)
    .bind(row.unit_cost_snapshot.map(|c| c.0))
    .bind(row.source_type.as_str())
    .bind(row.source_id)
    .bind(row.journal_entry_id)
    .bind(row.segment_id)
    .bind(row.provisional)
    .bind(row.reversal_of_id)
    .bind(row.created_at)
    .bind(row.updated_at)
    .fetch_one(conn)
    .await?;
    movement_from_row(&inserted).map_err(WriteError::Db)
}

/// Inserts a historic Rails movement row preserving timestamps.
pub async fn import_insert_movement(
    tx: &mut Tx,
    company_id: Uuid,
    row: ImportInventoryMovement,
) -> Result<InventoryMovement, WriteError> {
    import_insert_movement_on(tx, company_id, row).await
}

/// Lists movements for one item newest first (`occurred_on DESC, id DESC`).
pub async fn list_movements_for_item(
    tx: &mut Tx,
    item_id: Uuid,
    limit: i64,
) -> anyhow::Result<Vec<MovementRowWithSegment>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        movement_cols_aliased!(),
        ", s.name AS segment_name
         FROM inventory_movements m
         LEFT JOIN segments s ON s.company_id = m.company_id AND s.id = m.segment_id
         WHERE m.item_id = $1
         ORDER BY m.occurred_on DESC, m.id DESC
         LIMIT $2"
    ))
    .bind(item_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(MovementRowWithSegment {
            movement: movement_from_row(r)?,
            segment_name: r.get("segment_name"),
        });
    }
    Ok(out)
}

/// Computes exact on-hand summary for a single item (optionally as of `as_of`).
pub async fn on_hand_for_item(tx: &mut Tx, item_id: Uuid, as_of: Option<NaiveDate>) -> anyhow::Result<OnHandSummary> {
    let row = sqlx::query(
        "SELECT COALESCE(SUM(quantity), 0)::text AS quantity,
                COALESCE(SUM(value_cents), 0)::bigint AS value_cents,
                COUNT(*) FILTER (WHERE provisional)::bigint AS provisional_movements
         FROM inventory_movements
         WHERE item_id = $1
           AND ($2::date IS NULL OR occurred_on <= $2)",
    )
    .bind(item_id)
    .bind(as_of)
    .fetch_one(&mut **tx)
    .await?;

    let raw_qty: String = row.get("quantity");
    let quantity: StockQuantity = raw_qty
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid summed quantity ({raw_qty:?}): {e}"))?;
    let value_cents = Cents(row.get("value_cents"));
    let provisional_movements: i64 = row.get("provisional_movements");
    let shelf = ShelfState {
        quantity,
        value: value_cents,
    };

    Ok(OnHandSummary {
        quantity,
        value_cents,
        unit_cost_cents: shelf.unit_cost_cents().map_err(|e| anyhow::anyhow!(e))?,
        negative: shelf.is_negative(),
        provisional_movements,
    })
}

/// Computes exact on-hand summaries for all items with movements in this company
/// in a single aggregate query (optionally as of `as_of`).
pub async fn on_hand_by_item(tx: &mut Tx, as_of: Option<NaiveDate>) -> anyhow::Result<HashMap<Uuid, OnHandSummary>> {
    let rows = sqlx::query(
        "SELECT item_id,
                COALESCE(SUM(quantity), 0)::text AS quantity,
                COALESCE(SUM(value_cents), 0)::bigint AS value_cents,
                COUNT(*) FILTER (WHERE provisional)::bigint AS provisional_movements
         FROM inventory_movements
         WHERE ($1::date IS NULL OR occurred_on <= $1)
         GROUP BY item_id",
    )
    .bind(as_of)
    .fetch_all(&mut **tx)
    .await?;

    let mut out = HashMap::with_capacity(rows.len());
    for r in &rows {
        let item_id: Uuid = r.get("item_id");
        let raw_qty: String = r.get("quantity");
        let quantity: StockQuantity = raw_qty
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid summed quantity ({raw_qty:?}): {e}"))?;
        let value_cents = Cents(r.get("value_cents"));
        let provisional_movements: i64 = r.get("provisional_movements");
        let shelf = ShelfState {
            quantity,
            value: value_cents,
        };
        out.insert(
            item_id,
            OnHandSummary {
                quantity,
                value_cents,
                unit_cost_cents: shelf.unit_cost_cents().map_err(|e| anyhow::anyhow!(e))?,
                negative: shelf.is_negative(),
                provisional_movements,
            },
        );
    }
    Ok(out)
}

/// Most recent positive-quantity movement's `unit_cost_snapshot` on or before `as_of`.
pub async fn last_positive_unit_cost(tx: &mut Tx, item_id: Uuid, as_of: NaiveDate) -> anyhow::Result<Option<Cents>> {
    let cost: Option<i64> = sqlx::query_scalar(
        "SELECT unit_cost_snapshot
         FROM inventory_movements
         WHERE item_id = $1
           AND quantity > 0
           AND occurred_on <= $2
           AND unit_cost_snapshot IS NOT NULL
         ORDER BY occurred_on DESC, id DESC
         LIMIT 1",
    )
    .bind(item_id)
    .bind(as_of)
    .fetch_optional(&mut **tx)
    .await?
    .flatten();
    Ok(cost.map(Cents))
}

/// Latest outbound (`quantity < 0`) movement date strictly after `date`, if any.
pub async fn latest_outbound_after(tx: &mut Tx, item_id: Uuid, date: NaiveDate) -> anyhow::Result<Option<NaiveDate>> {
    let latest: Option<NaiveDate> = sqlx::query_scalar(
        "SELECT MAX(occurred_on)
         FROM inventory_movements
         WHERE item_id = $1
           AND quantity < 0
           AND occurred_on > $2",
    )
    .bind(item_id)
    .bind(date)
    .fetch_one(&mut **tx)
    .await?;
    Ok(latest)
}

/// Original (non-reversal) movements linked to `journal_entry_id` that have not
/// yet been reversed.
pub async fn unreversed_movements_for_entry(
    tx: &mut Tx,
    journal_entry_id: Uuid,
) -> anyhow::Result<Vec<InventoryMovement>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        movement_cols_aliased!(),
        " FROM inventory_movements m
         WHERE (m.journal_entry_id = $1 OR (m.source_type = 'journal_entry' AND m.source_id = $1))
           AND m.reversal_of_id IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM inventory_movements r
               WHERE r.reversal_of_id = m.id
           )
         ORDER BY m.item_id, m.id"
    ))
    .bind(journal_entry_id)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(movement_from_row).collect()
}

/// Company-wide sum of movement `value_cents` and total movement count (used by
/// the `inventory_ties_to_its_movements` invariant check).
pub async fn company_movement_totals(tx: &mut Tx) -> anyhow::Result<(Cents, i64)> {
    let row = sqlx::query(
        "SELECT COALESCE(SUM(value_cents), 0)::bigint AS total_value_cents,
                COUNT(*)::bigint AS movement_count
         FROM inventory_movements",
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok((Cents(row.get("total_value_cents")), row.get("movement_count")))
}

/// Runs [`import_upsert`] inside a Postgres savepoint so a constraint failure
/// on one bad row rolls back only that row without poisoning `tx`.
pub async fn import_upsert_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    row: ImportInventoryItem<'_>,
) -> Result<(InventoryItem, UpsertOutcome), WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
    match import_upsert_on(&mut sp, company_id, existing_id, row).await {
        Ok(res) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            Ok(res)
        }
        Err(err) => {
            let _ = sp.rollback().await;
            Err(err)
        }
    }
}

/// Runs [`import_insert_movement`] inside a Postgres savepoint so a constraint
/// failure on one bad row rolls back only that row without poisoning `tx`.
pub async fn import_insert_movement_in_savepoint(
    tx: &mut Tx,
    company_id: Uuid,
    row: ImportInventoryMovement,
) -> Result<InventoryMovement, WriteError> {
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
    match import_insert_movement_on(&mut sp, company_id, row).await {
        Ok(res) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            Ok(res)
        }
        Err(err) => {
            let _ = sp.rollback().await;
            Err(err)
        }
    }
}

/// Company-wide deficit and unreversed provisional movement snapshot for the
/// `nothing_is_issued_from_an_empty_shelf` invariant check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyShelfSnapshot {
    pub deficits: Vec<visibooks_domain::inventory::DeficitItem>,
    pub provisional_count: i64,
    pub provisional_value_abs: Cents,
    pub affected_item_count: usize,
    pub oldest_on: Option<NaiveDate>,
}

/// Loads all items with negative on-hand quantity and all unreversed
/// provisional movements for the current company.
pub async fn empty_shelf_snapshot(tx: &mut Tx) -> anyhow::Result<EmptyShelfSnapshot> {
    let deficit_rows = sqlx::query(
        "SELECT m.item_id,
                i.name AS item_name,
                (-SUM(m.quantity))::text AS short_by,
                MIN(m.occurred_on) AS oldest_on
         FROM inventory_movements m
         JOIN inventory_items i ON i.id = m.item_id
         GROUP BY m.item_id, i.name
         HAVING SUM(m.quantity) < 0
         ORDER BY i.name ASC, m.item_id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;

    let mut affected_items = std::collections::HashSet::new();
    let mut deficits = Vec::with_capacity(deficit_rows.len());
    let mut deficit_oldest: Option<NaiveDate> = None;

    for r in &deficit_rows {
        let item_id: Uuid = r.get("item_id");
        let name: String = r.get("item_name");
        let raw_short_by: String = r.get("short_by");
        let short_by: StockQuantity = raw_short_by
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid deficit quantity ({raw_short_by:?}): {e}"))?;
        let oldest: Option<NaiveDate> = r.get("oldest_on");
        if let Some(d) = oldest {
            deficit_oldest = Some(match deficit_oldest {
                Some(cur) => cur.min(d),
                None => d,
            });
        }
        affected_items.insert(item_id);
        deficits.push(visibooks_domain::inventory::DeficitItem { name, short_by });
    }

    let prov_row = sqlx::query(
        "SELECT COUNT(*)::bigint AS provisional_count,
                COALESCE(ABS(SUM(m.value_cents)), 0)::bigint AS provisional_value_abs,
                MIN(m.occurred_on) AS oldest_on,
                COALESCE(ARRAY_AGG(DISTINCT m.item_id), ARRAY[]::uuid[]) AS item_ids
         FROM inventory_movements m
         WHERE m.provisional = TRUE
           AND NOT EXISTS (
               SELECT 1 FROM inventory_movements r
               WHERE r.reversal_of_id = m.id
           )",
    )
    .fetch_one(&mut **tx)
    .await?;

    let provisional_count: i64 = prov_row.get("provisional_count");
    let provisional_value_abs = Cents(prov_row.get("provisional_value_abs"));
    let provisional_oldest: Option<NaiveDate> = prov_row.get("oldest_on");
    let prov_item_ids: Vec<Uuid> = prov_row.get("item_ids");
    for id in prov_item_ids {
        affected_items.insert(id);
    }

    Ok(EmptyShelfSnapshot {
        deficits,
        provisional_count,
        provisional_value_abs,
        affected_item_count: affected_items.len(),
        oldest_on: provisional_oldest.or(deficit_oldest),
    })
}
