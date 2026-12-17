//! Fixed assets and derived depreciation posting storage.
//!
//! Every query runs inside a company-scoped [`Tx`] from [`crate::Store::begin`],
//! protected by forced row-level security.

use std::collections::{HashMap, HashSet};
use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::fixed_asset::{
    AcquisitionSource, AssetCategory, AssetEventType, AssetStatus, DepreciationMethod, DisposalMethod, ScheduleInput,
};
use visibooks_domain::ledger::EntryStatus;

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FixedAssetRow {
    pub id: Uuid,
    pub asset_number: String,
    pub name: String,
    pub description: Option<String>,
    pub status: AssetStatus,
    pub category: AssetCategory,
    pub acquisition_source: AcquisitionSource,
    pub cost_minor: Cents,
    pub salvage_value_minor: Cents,
    pub life_months: Option<i32>,
    pub depreciation_method: DepreciationMethod,
    pub placed_in_service_date: Option<NaiveDate>,
    pub depreciation_start_date: Option<NaiveDate>,
    pub depreciation_end_date: Option<NaiveDate>,
    pub last_depreciation_posted_on: Option<NaiveDate>,
    pub asset_account_id: Uuid,
    pub accum_depr_account_id: Option<Uuid>,
    pub expense_account_id: Option<Uuid>,
    pub gain_loss_account_id: Option<Uuid>,
    pub in_service_journal_entry_id: Option<Uuid>,
    pub disposal_journal_entry_id: Option<Uuid>,
    pub disposal_date: Option<NaiveDate>,
    pub disposal_method: Option<DisposalMethod>,
    pub disposal_proceeds_minor: Option<Cents>,
    pub opening_accum_depreciation_minor: Option<Cents>,
    pub opening_date: Option<NaiveDate>,
    pub capitalization_confirmed_at: Option<DateTime<Utc>>,
    pub activated_at: Option<DateTime<Utc>>,
    pub serial_number: Option<String>,
    pub location: Option<String>,
    pub assigned_to: Option<String>,
    pub vendor_contact_id: Option<Uuid>,
    pub warranty_start: Option<NaiveDate>,
    pub warranty_end: Option<NaiveDate>,
    pub insurance_policy_number: Option<String>,
    pub loan_id: Option<Uuid>,
    pub loan_name: Option<String>,
    /// Seam for #116 (loan payments): currently equals the linked loan's
    /// `principal_cents`; once `loan_payments` lands, subtract posted principal
    /// payments to get the live remaining loan balance.
    pub loan_remaining_balance_minor: Option<Cents>,
    pub parent_asset_id: Option<Uuid>,
    pub purchase_bill_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl FixedAssetRow {
    pub fn schedule_input(&self) -> ScheduleInput {
        let start = visibooks_domain::fixed_asset::resolve_depreciation_start_date(
            self.acquisition_source,
            self.depreciation_start_date,
            self.opening_date,
            self.placed_in_service_date,
        );
        ScheduleInput {
            cost_minor: self.cost_minor,
            salvage_value_minor: self.salvage_value_minor,
            life_months: self.life_months,
            category: self.category,
            depreciation_method: self.depreciation_method,
            depreciation_start_date: start,
            opening_accum_depreciation_minor: self.opening_accum_depreciation_minor,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DepreciationRow {
    pub id: Uuid,
    pub fixed_asset_id: Uuid,
    pub period_number: i32,
    pub depreciation_date: NaiveDate,
    pub amount_minor: Cents,
    pub journal_entry_id: Uuid,
    pub journal_entry_status: EntryStatus,
    pub created_at: DateTime<Utc>,
}

impl DepreciationRow {
    /// True when the linked journal entry is still active (posted, not reversed).
    pub fn is_active_posted(&self) -> bool {
        self.journal_entry_status == EntryStatus::Posted
    }
}

/// Sums active (non-reversed) posted depreciation amounts from `rows`.
pub fn active_posted_depreciation_total(rows: &[DepreciationRow]) -> Cents {
    let sum: i64 = rows
        .iter()
        .filter(|r| r.is_active_posted())
        .map(|r| r.amount_minor.0)
        .sum();
    Cents(sum)
}

#[derive(Debug, Default)]
pub struct ListFilter {
    pub status: Option<AssetStatus>,
    pub category: Option<AssetCategory>,
    pub top_level: bool,
}

pub struct NewFixedAsset<'a> {
    pub asset_number: &'a str,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub category: AssetCategory,
    pub acquisition_source: AcquisitionSource,
    pub cost_minor: Cents,
    pub salvage_value_minor: Cents,
    pub life_months: Option<i32>,
    pub depreciation_method: DepreciationMethod,
    pub placed_in_service_date: Option<NaiveDate>,
    pub depreciation_start_date: Option<NaiveDate>,
    pub asset_account_id: Uuid,
    pub accum_depr_account_id: Option<Uuid>,
    pub expense_account_id: Option<Uuid>,
    pub gain_loss_account_id: Option<Uuid>,
    pub opening_accum_depreciation_minor: Option<Cents>,
    pub opening_date: Option<NaiveDate>,
    pub serial_number: Option<&'a str>,
    pub location: Option<&'a str>,
    pub assigned_to: Option<&'a str>,
    pub vendor_contact_id: Option<Uuid>,
    pub warranty_start: Option<NaiveDate>,
    pub warranty_end: Option<NaiveDate>,
    pub insurance_policy_number: Option<&'a str>,
    pub loan_id: Option<Uuid>,
    pub parent_asset_id: Option<Uuid>,
    pub purchase_bill_id: Option<Uuid>,
}

pub struct UpdateOperationalMetadata<'a> {
    pub description: Option<&'a str>,
    pub serial_number: Option<&'a str>,
    pub location: Option<&'a str>,
    pub assigned_to: Option<&'a str>,
    pub vendor_contact_id: Option<Uuid>,
    pub warranty_start: Option<NaiveDate>,
    pub warranty_end: Option<NaiveDate>,
    pub insurance_policy_number: Option<&'a str>,
}

pub struct ActivateFixedAsset {
    pub in_service_journal_entry_id: Uuid,
    pub depreciation_start_date: Option<NaiveDate>,
    pub depreciation_end_date: Option<NaiveDate>,
}

pub struct ImportFixedAsset<'a> {
    pub asset_number: &'a str,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub status: AssetStatus,
    pub category: AssetCategory,
    pub acquisition_source: AcquisitionSource,
    pub cost_minor: Cents,
    pub salvage_value_minor: Cents,
    pub life_months: Option<i32>,
    pub depreciation_method: DepreciationMethod,
    pub placed_in_service_date: Option<NaiveDate>,
    pub depreciation_start_date: Option<NaiveDate>,
    pub depreciation_end_date: Option<NaiveDate>,
    pub last_depreciation_posted_on: Option<NaiveDate>,
    pub asset_account_id: Uuid,
    pub accum_depr_account_id: Option<Uuid>,
    pub expense_account_id: Option<Uuid>,
    pub gain_loss_account_id: Option<Uuid>,
    pub in_service_journal_entry_id: Option<Uuid>,
    pub disposal_journal_entry_id: Option<Uuid>,
    pub disposal_date: Option<NaiveDate>,
    pub disposal_method: Option<DisposalMethod>,
    pub disposal_proceeds_minor: Option<Cents>,
    pub opening_accum_depreciation_minor: Option<Cents>,
    pub opening_date: Option<NaiveDate>,
    pub capitalization_confirmed_at: Option<DateTime<Utc>>,
    pub activated_at: Option<DateTime<Utc>>,
    pub serial_number: Option<&'a str>,
    pub location: Option<&'a str>,
    pub assigned_to: Option<&'a str>,
    pub vendor_contact_id: Option<Uuid>,
    pub warranty_start: Option<NaiveDate>,
    pub warranty_end: Option<NaiveDate>,
    pub insurance_policy_number: Option<&'a str>,
    pub loan_id: Option<Uuid>,
    pub parent_asset_id: Option<Uuid>,
    pub purchase_bill_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct ImportFixedAssetDepreciation {
    pub fixed_asset_id: Uuid,
    pub period_number: i32,
    pub depreciation_date: NaiveDate,
    pub amount_minor: Cents,
    pub journal_entry_id: Uuid,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum WriteError {
    DuplicateAssetNumber,
    Immutable,
    Db(anyhow::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WriteError::DuplicateAssetNumber => f.write_str("asset_number already exists in this company"),
            WriteError::Immutable => f.write_str("disposed or written-off fixed asset is immutable"),
            WriteError::Db(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for WriteError {}

fn map_write_err(e: sqlx::Error) -> WriteError {
    if let sqlx::Error::Database(ref db_err) = e {
        if db_err.code().as_deref() == Some("23505")
            && db_err.constraint() == Some("fixed_assets_company_number_unique")
        {
            return WriteError::DuplicateAssetNumber;
        }
        if db_err.code().as_deref() == Some("23514")
            && (db_err.message().contains("cannot modify a") || db_err.message().contains("cannot delete a"))
        {
            return WriteError::Immutable;
        }
    }
    WriteError::Db(e.into())
}

const SELECT_ASSET_SQL: &str = "
    SELECT fa.id,
           fa.asset_number,
           fa.name,
           fa.description,
           fa.status,
           fa.category,
           fa.acquisition_source,
           fa.cost_cents,
           fa.salvage_value_cents,
           fa.life_months,
           fa.depreciation_method,
           fa.placed_in_service_date,
           fa.depreciation_start_date,
           fa.depreciation_end_date,
           fa.last_depreciation_posted_on,
           fa.asset_account_id,
           fa.accum_depr_account_id,
           fa.expense_account_id,
           fa.gain_loss_account_id,
           fa.in_service_journal_entry_id,
           fa.disposal_journal_entry_id,
           fa.disposal_date,
           fa.disposal_method,
           fa.disposal_proceeds_cents,
           fa.opening_accum_depreciation_cents,
           fa.opening_date,
           fa.capitalization_confirmed_at,
           fa.activated_at,
           fa.serial_number,
           fa.location,
           fa.assigned_to,
           fa.vendor_contact_id,
           fa.warranty_start,
           fa.warranty_end,
           fa.insurance_policy_number,
           fa.loan_id,
           l.name AS loan_name,
           l.principal_cents AS loan_principal_cents,
           fa.parent_asset_id,
           fa.purchase_bill_id,
           fa.created_at,
           fa.updated_at
    FROM fixed_assets fa
    LEFT JOIN loans l ON l.company_id = fa.company_id AND l.id = fa.loan_id
";

fn asset_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<FixedAssetRow> {
    let raw_status: &str = r.get("status");
    let status = AssetStatus::parse(raw_status)
        .ok_or_else(|| anyhow::anyhow!("invalid fixed_assets.status in db: {raw_status:?}"))?;
    let raw_category: &str = r.get("category");
    let category = AssetCategory::parse(raw_category)
        .ok_or_else(|| anyhow::anyhow!("invalid fixed_assets.category in db: {raw_category:?}"))?;
    let raw_source: &str = r.get("acquisition_source");
    let acquisition_source = AcquisitionSource::parse(raw_source)
        .ok_or_else(|| anyhow::anyhow!("invalid fixed_assets.acquisition_source in db: {raw_source:?}"))?;
    let raw_method: &str = r.get("depreciation_method");
    let depreciation_method = DepreciationMethod::parse(raw_method)
        .ok_or_else(|| anyhow::anyhow!("invalid fixed_assets.depreciation_method in db: {raw_method:?}"))?;
    let raw_disposal_method: Option<&str> = r.get("disposal_method");
    let disposal_method = match raw_disposal_method {
        None => None,
        Some(s) => Some(
            DisposalMethod::parse(s)
                .ok_or_else(|| anyhow::anyhow!("invalid fixed_assets.disposal_method in db: {s:?}"))?,
        ),
    };

    Ok(FixedAssetRow {
        id: r.get("id"),
        asset_number: r.get("asset_number"),
        name: r.get("name"),
        description: r.get("description"),
        status,
        category,
        acquisition_source,
        cost_minor: Cents(r.get("cost_cents")),
        salvage_value_minor: Cents(r.get("salvage_value_cents")),
        life_months: r.get("life_months"),
        depreciation_method,
        placed_in_service_date: r.get("placed_in_service_date"),
        depreciation_start_date: r.get("depreciation_start_date"),
        depreciation_end_date: r.get("depreciation_end_date"),
        last_depreciation_posted_on: r.get("last_depreciation_posted_on"),
        asset_account_id: r.get("asset_account_id"),
        accum_depr_account_id: r.get("accum_depr_account_id"),
        expense_account_id: r.get("expense_account_id"),
        gain_loss_account_id: r.get("gain_loss_account_id"),
        in_service_journal_entry_id: r.get("in_service_journal_entry_id"),
        disposal_journal_entry_id: r.get("disposal_journal_entry_id"),
        disposal_date: r.get("disposal_date"),
        disposal_method,
        disposal_proceeds_minor: r.get::<Option<i64>, _>("disposal_proceeds_cents").map(Cents),
        opening_accum_depreciation_minor: r.get::<Option<i64>, _>("opening_accum_depreciation_cents").map(Cents),
        opening_date: r.get("opening_date"),
        capitalization_confirmed_at: r.get("capitalization_confirmed_at"),
        activated_at: r.get("activated_at"),
        serial_number: r.get("serial_number"),
        location: r.get("location"),
        assigned_to: r.get("assigned_to"),
        vendor_contact_id: r.get("vendor_contact_id"),
        warranty_start: r.get("warranty_start"),
        warranty_end: r.get("warranty_end"),
        insurance_policy_number: r.get("insurance_policy_number"),
        loan_id: r.get("loan_id"),
        loan_name: r.get("loan_name"),
        loan_remaining_balance_minor: r.get::<Option<i64>, _>("loan_principal_cents").map(Cents),
        parent_asset_id: r.get("parent_asset_id"),
        purchase_bill_id: r.get("purchase_bill_id"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

fn depreciation_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<DepreciationRow> {
    let raw_je_status: &str = r.get("journal_entry_status");
    let journal_entry_status = EntryStatus::parse(raw_je_status)
        .ok_or_else(|| anyhow::anyhow!("invalid journal_entries.status in db: {raw_je_status:?}"))?;
    Ok(DepreciationRow {
        id: r.get("id"),
        fixed_asset_id: r.get("fixed_asset_id"),
        period_number: r.get("period_number"),
        depreciation_date: r.get("depreciation_date"),
        amount_minor: Cents(r.get("amount_cents")),
        journal_entry_id: r.get("journal_entry_id"),
        journal_entry_status,
        created_at: r.get("created_at"),
    })
}

/// Lists fixed assets for the current company newest first.
pub async fn list(tx: &mut Tx, filter: ListFilter) -> anyhow::Result<Vec<FixedAssetRow>> {
    let sql = format!(
        "{SELECT_ASSET_SQL}
         WHERE ($1::text IS NULL OR fa.status = $1)
           AND ($2::text IS NULL OR fa.category = $2)
           AND (NOT $3 OR fa.parent_asset_id IS NULL)
         ORDER BY fa.created_at DESC, fa.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(filter.status.map(AssetStatus::as_str))
        .bind(filter.category.map(AssetCategory::as_str))
        .bind(filter.top_level)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(asset_from_row).collect()
}

/// Lists fixed assets for the register ordered by `asset_number ASC`.
pub async fn list_register(
    tx: &mut Tx,
    status: Option<AssetStatus>,
    category: Option<AssetCategory>,
) -> anyhow::Result<Vec<FixedAssetRow>> {
    let sql = format!(
        "{SELECT_ASSET_SQL}
         WHERE ($1::text IS NULL OR fa.status = $1)
           AND ($2::text IS NULL OR fa.category = $2)
         ORDER BY fa.asset_number ASC, fa.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(status.map(AssetStatus::as_str))
        .bind(category.map(AssetCategory::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(asset_from_row).collect()
}

/// Lists all active depreciable assets ordered by `asset_number ASC` for batch
/// depreciation posting.
pub async fn list_active_depreciable_ids(tx: &mut Tx) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT id
         FROM fixed_assets
         WHERE status = 'active'
           AND depreciation_method = 'straight_line'
           AND category <> 'land'
         ORDER BY asset_number ASC, id ASC",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| r.get("id")).collect())
}

/// Lists direct child assets of `parent_asset_id` ordered by `name ASC`.
pub async fn list_children(tx: &mut Tx, parent_asset_id: Uuid) -> anyhow::Result<Vec<FixedAssetRow>> {
    let sql = format!(
        "{SELECT_ASSET_SQL}
         WHERE fa.parent_asset_id = $1
         ORDER BY fa.name ASC, fa.id ASC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(parent_asset_id)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(asset_from_row).collect()
}

/// Returns direct child asset counts keyed by parent asset ID.
pub async fn child_counts_for_assets(tx: &mut Tx, asset_ids: &[Uuid]) -> anyhow::Result<HashMap<Uuid, usize>> {
    let mut out = HashMap::new();
    if asset_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        "SELECT parent_asset_id, COUNT(*)::bigint AS n
         FROM fixed_assets
         WHERE parent_asset_id = ANY($1)
         GROUP BY parent_asset_id",
    )
    .bind(asset_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in rows {
        let pid: Uuid = r.get("parent_asset_id");
        let n: i64 = r.get("n");
        out.insert(pid, usize::try_from(n).unwrap_or(0));
    }
    Ok(out)
}

/// Lists all existing `asset_number` values in the current company for
/// sequential auto-numbering (`FA-0001`, `FA-0002`, ...).
pub async fn list_asset_numbers(tx: &mut Tx) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query("SELECT asset_number FROM fixed_assets")
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.into_iter().map(|r| r.get("asset_number")).collect())
}

/// Fetches a single fixed asset by ID.
pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<FixedAssetRow>> {
    let sql = format!("{SELECT_ASSET_SQL} WHERE fa.id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(asset_from_row).transpose()
}

/// Locks (`FOR UPDATE OF fa`) and fetches a single fixed asset by ID.
pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<FixedAssetRow>> {
    let sql = format!("{SELECT_ASSET_SQL} WHERE fa.id = $1 FOR UPDATE OF fa");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(asset_from_row).transpose()
}

/// Returns true if setting `asset_id`'s parent to `candidate_parent_id` would
/// create a cycle (including self-parenting).
pub async fn would_create_parent_cycle(tx: &mut Tx, asset_id: Uuid, candidate_parent_id: Uuid) -> anyhow::Result<bool> {
    if asset_id == candidate_parent_id {
        return Ok(true);
    }
    let mut visited = HashSet::new();
    let mut cursor = Some(candidate_parent_id);
    while let Some(cur) = cursor {
        if cur == asset_id {
            return Ok(true);
        }
        if !visited.insert(cur) {
            break;
        }
        let row = sqlx::query("SELECT parent_asset_id FROM fixed_assets WHERE id = $1")
            .bind(cur)
            .fetch_optional(&mut **tx)
            .await?;
        cursor = row.and_then(|r| r.get("parent_asset_id"));
    }
    Ok(false)
}

/// Inserts a new draft fixed asset.
pub async fn create(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewFixedAsset<'_>,
    now: DateTime<Utc>,
) -> Result<FixedAssetRow, WriteError> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO fixed_assets (
             id, company_id, asset_number, name, description, status, category,
             acquisition_source, cost_cents, salvage_value_cents, life_months,
             depreciation_method, placed_in_service_date, depreciation_start_date,
             asset_account_id, accum_depr_account_id, expense_account_id, gain_loss_account_id,
             opening_accum_depreciation_cents, opening_date,
             serial_number, location, assigned_to, vendor_contact_id,
             warranty_start, warranty_end, insurance_policy_number,
             loan_id, parent_asset_id, purchase_bill_id,
             created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, 'draft', $6,
             $7, $8, $9, $10,
             $11, $12, $13,
             $14, $15, $16, $17,
             $18, $19,
             $20, $21, $22, $23,
             $24, $25, $26,
             $27, $28, $29,
             $30, $30
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(input.asset_number)
    .bind(input.name)
    .bind(input.description)
    .bind(input.category.as_str())
    .bind(input.acquisition_source.as_str())
    .bind(input.cost_minor.0)
    .bind(input.salvage_value_minor.0)
    .bind(input.life_months)
    .bind(input.depreciation_method.as_str())
    .bind(input.placed_in_service_date)
    .bind(input.depreciation_start_date)
    .bind(input.asset_account_id)
    .bind(input.accum_depr_account_id)
    .bind(input.expense_account_id)
    .bind(input.gain_loss_account_id)
    .bind(input.opening_accum_depreciation_minor.map(|c| c.0))
    .bind(input.opening_date)
    .bind(input.serial_number)
    .bind(input.location)
    .bind(input.assigned_to)
    .bind(input.vendor_contact_id)
    .bind(input.warranty_start)
    .bind(input.warranty_end)
    .bind(input.insurance_policy_number)
    .bind(input.loan_id)
    .bind(input.parent_asset_id)
    .bind(input.purchase_bill_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    get(tx, id)
        .await
        .map_err(WriteError::Db)?
        .ok_or_else(|| WriteError::Db(anyhow::anyhow!("newly inserted fixed asset {id} vanished")))
}

/// Updates all editable fields on a draft fixed asset.
pub async fn update_draft(
    tx: &mut Tx,
    id: Uuid,
    input: NewFixedAsset<'_>,
    now: DateTime<Utc>,
) -> Result<Option<FixedAssetRow>, WriteError> {
    let done = sqlx::query(
        "UPDATE fixed_assets
         SET asset_number = $2,
             name = $3,
             description = $4,
             category = $5,
             acquisition_source = $6,
             cost_cents = $7,
             salvage_value_cents = $8,
             life_months = $9,
             depreciation_method = $10,
             placed_in_service_date = $11,
             depreciation_start_date = $12,
             asset_account_id = $13,
             accum_depr_account_id = $14,
             expense_account_id = $15,
             gain_loss_account_id = $16,
             opening_accum_depreciation_cents = $17,
             opening_date = $18,
             serial_number = $19,
             location = $20,
             assigned_to = $21,
             vendor_contact_id = $22,
             warranty_start = $23,
             warranty_end = $24,
             insurance_policy_number = $25,
             loan_id = $26,
             parent_asset_id = $27,
             purchase_bill_id = $28,
             updated_at = $29
         WHERE id = $1 AND status = 'draft'",
    )
    .bind(id)
    .bind(input.asset_number)
    .bind(input.name)
    .bind(input.description)
    .bind(input.category.as_str())
    .bind(input.acquisition_source.as_str())
    .bind(input.cost_minor.0)
    .bind(input.salvage_value_minor.0)
    .bind(input.life_months)
    .bind(input.depreciation_method.as_str())
    .bind(input.placed_in_service_date)
    .bind(input.depreciation_start_date)
    .bind(input.asset_account_id)
    .bind(input.accum_depr_account_id)
    .bind(input.expense_account_id)
    .bind(input.gain_loss_account_id)
    .bind(input.opening_accum_depreciation_minor.map(|c| c.0))
    .bind(input.opening_date)
    .bind(input.serial_number)
    .bind(input.location)
    .bind(input.assigned_to)
    .bind(input.vendor_contact_id)
    .bind(input.warranty_start)
    .bind(input.warranty_end)
    .bind(input.insurance_policy_number)
    .bind(input.loan_id)
    .bind(input.parent_asset_id)
    .bind(input.purchase_bill_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

/// Updates operational metadata fields only on an active fixed asset.
pub async fn update_operational(
    tx: &mut Tx,
    id: Uuid,
    input: UpdateOperationalMetadata<'_>,
    now: DateTime<Utc>,
) -> Result<Option<FixedAssetRow>, WriteError> {
    let done = sqlx::query(
        "UPDATE fixed_assets
         SET description = $2,
             serial_number = $3,
             location = $4,
             assigned_to = $5,
             vendor_contact_id = $6,
             warranty_start = $7,
             warranty_end = $8,
             insurance_policy_number = $9,
             updated_at = $10
         WHERE id = $1 AND status = 'active'",
    )
    .bind(id)
    .bind(input.description)
    .bind(input.serial_number)
    .bind(input.location)
    .bind(input.assigned_to)
    .bind(input.vendor_contact_id)
    .bind(input.warranty_start)
    .bind(input.warranty_end)
    .bind(input.insurance_policy_number)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

/// Transitions a draft fixed asset to `active`, linking its capitalization JE
/// and stamping `capitalization_confirmed_at`, `activated_at`, and depreciation
/// start/end dates.
pub async fn activate(
    tx: &mut Tx,
    id: Uuid,
    params: ActivateFixedAsset,
    now: DateTime<Utc>,
) -> Result<Option<FixedAssetRow>, WriteError> {
    let done = sqlx::query(
        "UPDATE fixed_assets
         SET status = 'active',
             in_service_journal_entry_id = $2,
             depreciation_start_date = $3,
             depreciation_end_date = $4,
             capitalization_confirmed_at = $5,
             activated_at = $5,
             updated_at = $5
         WHERE id = $1 AND status = 'draft'",
    )
    .bind(id)
    .bind(params.in_service_journal_entry_id)
    .bind(params.depreciation_start_date)
    .bind(params.depreciation_end_date)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

/// Nullifies `parent_asset_id` on non-immutable children and deletes a draft
/// fixed asset. Returns `false` if the asset does not exist or is not a draft.
pub async fn delete_draft(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> Result<bool, WriteError> {
    sqlx::query(
        "UPDATE fixed_assets
         SET parent_asset_id = NULL, updated_at = $2
         WHERE parent_asset_id = $1 AND status IN ('draft', 'active')",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    let done = sqlx::query("DELETE FROM fixed_assets WHERE id = $1 AND status = 'draft'")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(map_write_err)?;
    Ok(done.rows_affected() == 1)
}

/// Lists posted depreciation link rows for one fixed asset ordered by `period_number ASC`.
pub async fn list_depreciations(tx: &mut Tx, fixed_asset_id: Uuid) -> anyhow::Result<Vec<DepreciationRow>> {
    let rows = sqlx::query(
        "SELECT d.id,
                d.fixed_asset_id,
                d.period_number,
                d.depreciation_date,
                d.amount_cents,
                d.journal_entry_id,
                je.status AS journal_entry_status,
                d.created_at
         FROM fixed_asset_depreciations d
         JOIN journal_entries je ON je.company_id = d.company_id AND je.id = d.journal_entry_id
         WHERE d.fixed_asset_id = $1
         ORDER BY d.period_number ASC, d.depreciation_date ASC",
    )
    .bind(fixed_asset_id)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(depreciation_from_row).collect()
}

/// Batch-loads posted depreciation link rows for multiple fixed assets.
pub async fn list_depreciations_for_assets(
    tx: &mut Tx,
    asset_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<DepreciationRow>>> {
    let mut out: HashMap<Uuid, Vec<DepreciationRow>> = HashMap::new();
    if asset_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        "SELECT d.id,
                d.fixed_asset_id,
                d.period_number,
                d.depreciation_date,
                d.amount_cents,
                d.journal_entry_id,
                je.status AS journal_entry_status,
                d.created_at
         FROM fixed_asset_depreciations d
         JOIN journal_entries je ON je.company_id = d.company_id AND je.id = d.journal_entry_id
         WHERE d.fixed_asset_id = ANY($1)
         ORDER BY d.fixed_asset_id ASC, d.period_number ASC, d.depreciation_date ASC",
    )
    .bind(asset_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in rows {
        let dep = depreciation_from_row(&r)?;
        out.entry(dep.fixed_asset_id).or_default().push(dep);
    }
    Ok(out)
}

/// Returns true if any depreciation entry row already exists for `fixed_asset_id`.
pub async fn has_depreciations(tx: &mut Tx, fixed_asset_id: Uuid) -> anyhow::Result<bool> {
    let row =
        sqlx::query("SELECT EXISTS(SELECT 1 FROM fixed_asset_depreciations WHERE fixed_asset_id = $1) AS has_any")
            .bind(fixed_asset_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(row.get("has_any"))
}

/// Records one posted depreciation entry link and advances `last_depreciation_posted_on`.
#[allow(clippy::too_many_arguments)]
pub async fn record_depreciation(
    tx: &mut Tx,
    company_id: Uuid,
    fixed_asset_id: Uuid,
    period_number: i32,
    depreciation_date: NaiveDate,
    amount_minor: Cents,
    journal_entry_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<DepreciationRow> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO fixed_asset_depreciations (
             id, company_id, fixed_asset_id, period_number,
             depreciation_date, amount_cents, journal_entry_id, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(company_id)
    .bind(fixed_asset_id)
    .bind(period_number)
    .bind(depreciation_date)
    .bind(amount_minor.0)
    .bind(journal_entry_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        "UPDATE fixed_assets
         SET last_depreciation_posted_on = GREATEST(COALESCE(last_depreciation_posted_on, $2), $2),
             updated_at = $3
         WHERE id = $1 AND status = 'active'",
    )
    .bind(fixed_asset_id)
    .bind(depreciation_date)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    Ok(DepreciationRow {
        id,
        fixed_asset_id,
        period_number,
        depreciation_date,
        amount_minor,
        journal_entry_id,
        journal_entry_status: EntryStatus::Posted,
        created_at: now,
    })
}

/// Inserts or updates a fixed asset imported from Rails inside a savepoint so a
/// single bad row never aborts the outer import transaction.
pub async fn import_upsert_asset(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    row: ImportFixedAsset<'_>,
) -> Result<(FixedAssetRow, UpsertOutcome), WriteError> {
    if let Some(id) = existing_id
        && let Some(before) = get(tx, id).await.map_err(WriteError::Db)?
    {
        let unchanged = before.asset_number == row.asset_number
            && before.name == row.name
            && before.description.as_deref() == row.description
            && before.status == row.status
            && before.category == row.category
            && before.acquisition_source == row.acquisition_source
            && before.cost_minor == row.cost_minor
            && before.salvage_value_minor == row.salvage_value_minor
            && before.life_months == row.life_months
            && before.depreciation_method == row.depreciation_method
            && before.placed_in_service_date == row.placed_in_service_date
            && before.depreciation_start_date == row.depreciation_start_date
            && before.depreciation_end_date == row.depreciation_end_date
            && before.last_depreciation_posted_on == row.last_depreciation_posted_on
            && before.asset_account_id == row.asset_account_id
            && before.accum_depr_account_id == row.accum_depr_account_id
            && before.expense_account_id == row.expense_account_id
            && before.gain_loss_account_id == row.gain_loss_account_id
            && before.in_service_journal_entry_id == row.in_service_journal_entry_id
            && before.disposal_journal_entry_id == row.disposal_journal_entry_id
            && before.disposal_date == row.disposal_date
            && before.disposal_method == row.disposal_method
            && before.disposal_proceeds_minor == row.disposal_proceeds_minor
            && before.opening_accum_depreciation_minor == row.opening_accum_depreciation_minor
            && before.opening_date == row.opening_date
            && before.capitalization_confirmed_at == row.capitalization_confirmed_at
            && before.activated_at == row.activated_at
            && before.serial_number.as_deref() == row.serial_number
            && before.location.as_deref() == row.location
            && before.assigned_to.as_deref() == row.assigned_to
            && before.vendor_contact_id == row.vendor_contact_id
            && before.warranty_start == row.warranty_start
            && before.warranty_end == row.warranty_end
            && before.insurance_policy_number.as_deref() == row.insurance_policy_number
            && before.loan_id == row.loan_id
            && before.parent_asset_id == row.parent_asset_id
            && before.purchase_bill_id == row.purchase_bill_id;

        if unchanged {
            return Ok((before, UpsertOutcome::Unchanged));
        }

        let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
        let res = sqlx::query(
            "UPDATE fixed_assets
             SET asset_number = $2,
                 name = $3,
                 description = $4,
                 status = $5,
                 category = $6,
                 acquisition_source = $7,
                 cost_cents = $8,
                 salvage_value_cents = $9,
                 life_months = $10,
                 depreciation_method = $11,
                 placed_in_service_date = $12,
                 depreciation_start_date = $13,
                 depreciation_end_date = $14,
                 last_depreciation_posted_on = $15,
                 asset_account_id = $16,
                 accum_depr_account_id = $17,
                 expense_account_id = $18,
                 gain_loss_account_id = $19,
                 in_service_journal_entry_id = $20,
                 disposal_journal_entry_id = $21,
                 disposal_date = $22,
                 disposal_method = $23,
                 disposal_proceeds_cents = $24,
                 opening_accum_depreciation_cents = $25,
                 opening_date = $26,
                 capitalization_confirmed_at = $27,
                 activated_at = $28,
                 serial_number = $29,
                 location = $30,
                 assigned_to = $31,
                 vendor_contact_id = $32,
                 warranty_start = $33,
                 warranty_end = $34,
                 insurance_policy_number = $35,
                 loan_id = $36,
                 parent_asset_id = $37,
                 purchase_bill_id = $38,
                 updated_at = $39
             WHERE id = $1",
        )
        .bind(id)
        .bind(row.asset_number)
        .bind(row.name)
        .bind(row.description)
        .bind(row.status.as_str())
        .bind(row.category.as_str())
        .bind(row.acquisition_source.as_str())
        .bind(row.cost_minor.0)
        .bind(row.salvage_value_minor.0)
        .bind(row.life_months)
        .bind(row.depreciation_method.as_str())
        .bind(row.placed_in_service_date)
        .bind(row.depreciation_start_date)
        .bind(row.depreciation_end_date)
        .bind(row.last_depreciation_posted_on)
        .bind(row.asset_account_id)
        .bind(row.accum_depr_account_id)
        .bind(row.expense_account_id)
        .bind(row.gain_loss_account_id)
        .bind(row.in_service_journal_entry_id)
        .bind(row.disposal_journal_entry_id)
        .bind(row.disposal_date)
        .bind(row.disposal_method.map(DisposalMethod::as_str))
        .bind(row.disposal_proceeds_minor.map(|c| c.0))
        .bind(row.opening_accum_depreciation_minor.map(|c| c.0))
        .bind(row.opening_date)
        .bind(row.capitalization_confirmed_at)
        .bind(row.activated_at)
        .bind(row.serial_number)
        .bind(row.location)
        .bind(row.assigned_to)
        .bind(row.vendor_contact_id)
        .bind(row.warranty_start)
        .bind(row.warranty_end)
        .bind(row.insurance_policy_number)
        .bind(row.loan_id)
        .bind(row.parent_asset_id)
        .bind(row.purchase_bill_id)
        .bind(row.updated_at)
        .execute(&mut *sp)
        .await;

        match res {
            Ok(_) => {
                sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
                let updated = get(tx, id)
                    .await
                    .map_err(WriteError::Db)?
                    .ok_or_else(|| WriteError::Db(anyhow::anyhow!("updated fixed asset {id} vanished")))?;
                return Ok((updated, UpsertOutcome::Updated));
            }
            Err(e) => {
                sp.rollback().await.ok();
                return Err(map_write_err(e));
            }
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let mut sp = tx.begin().await.map_err(|e| WriteError::Db(e.into()))?;
    let res = sqlx::query(
        "INSERT INTO fixed_assets (
             id, company_id, asset_number, name, description, status, category,
             acquisition_source, cost_cents, salvage_value_cents, life_months,
             depreciation_method, placed_in_service_date, depreciation_start_date,
             depreciation_end_date, last_depreciation_posted_on,
             asset_account_id, accum_depr_account_id, expense_account_id, gain_loss_account_id,
             in_service_journal_entry_id, disposal_journal_entry_id,
             disposal_date, disposal_method, disposal_proceeds_cents,
             opening_accum_depreciation_cents, opening_date,
             capitalization_confirmed_at, activated_at,
             serial_number, location, assigned_to, vendor_contact_id,
             warranty_start, warranty_end, insurance_policy_number,
             loan_id, parent_asset_id, purchase_bill_id,
             created_at, updated_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6, $7,
             $8, $9, $10, $11,
             $12, $13, $14,
             $15, $16,
             $17, $18, $19, $20,
             $21, $22,
             $23, $24, $25,
             $26, $27,
             $28, $29,
             $30, $31, $32, $33,
             $34, $35, $36,
             $37, $38, $39,
             $40, $41
         )",
    )
    .bind(id)
    .bind(company_id)
    .bind(row.asset_number)
    .bind(row.name)
    .bind(row.description)
    .bind(row.status.as_str())
    .bind(row.category.as_str())
    .bind(row.acquisition_source.as_str())
    .bind(row.cost_minor.0)
    .bind(row.salvage_value_minor.0)
    .bind(row.life_months)
    .bind(row.depreciation_method.as_str())
    .bind(row.placed_in_service_date)
    .bind(row.depreciation_start_date)
    .bind(row.depreciation_end_date)
    .bind(row.last_depreciation_posted_on)
    .bind(row.asset_account_id)
    .bind(row.accum_depr_account_id)
    .bind(row.expense_account_id)
    .bind(row.gain_loss_account_id)
    .bind(row.in_service_journal_entry_id)
    .bind(row.disposal_journal_entry_id)
    .bind(row.disposal_date)
    .bind(row.disposal_method.map(DisposalMethod::as_str))
    .bind(row.disposal_proceeds_minor.map(|c| c.0))
    .bind(row.opening_accum_depreciation_minor.map(|c| c.0))
    .bind(row.opening_date)
    .bind(row.capitalization_confirmed_at)
    .bind(row.activated_at)
    .bind(row.serial_number)
    .bind(row.location)
    .bind(row.assigned_to)
    .bind(row.vendor_contact_id)
    .bind(row.warranty_start)
    .bind(row.warranty_end)
    .bind(row.insurance_policy_number)
    .bind(row.loan_id)
    .bind(row.parent_asset_id)
    .bind(row.purchase_bill_id)
    .bind(row.created_at)
    .bind(row.updated_at)
    .execute(&mut *sp)
    .await;

    match res {
        Ok(_) => {
            sp.commit().await.map_err(|e| WriteError::Db(e.into()))?;
            let inserted = get(tx, id)
                .await
                .map_err(WriteError::Db)?
                .ok_or_else(|| WriteError::Db(anyhow::anyhow!("imported fixed asset {id} vanished")))?;
            Ok((inserted, UpsertOutcome::Inserted))
        }
        Err(e) => {
            sp.rollback().await.ok();
            Err(map_write_err(e))
        }
    }
}

/// Inserts or updates a fixed asset depreciation link imported from Rails
/// inside a savepoint so a single bad row never aborts the outer import.
pub async fn import_upsert_depreciation(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    row: ImportFixedAssetDepreciation,
) -> anyhow::Result<(Uuid, UpsertOutcome)> {
    let existing = if let Some(id) = existing_id {
        sqlx::query(
            "SELECT id, fixed_asset_id, period_number, depreciation_date, amount_cents, journal_entry_id
             FROM fixed_asset_depreciations
             WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
    } else {
        sqlx::query(
            "SELECT id, fixed_asset_id, period_number, depreciation_date, amount_cents, journal_entry_id
             FROM fixed_asset_depreciations
             WHERE journal_entry_id = $1 OR (fixed_asset_id = $2 AND period_number = $3)
             LIMIT 1",
        )
        .bind(row.journal_entry_id)
        .bind(row.fixed_asset_id)
        .bind(row.period_number)
        .fetch_optional(&mut **tx)
        .await?
    };

    if let Some(found) = existing {
        let id: Uuid = found.get("id");
        let cur_asset: Uuid = found.get("fixed_asset_id");
        let cur_period: i32 = found.get("period_number");
        let cur_date: NaiveDate = found.get("depreciation_date");
        let cur_amount: i64 = found.get("amount_cents");
        let cur_je: Uuid = found.get("journal_entry_id");

        if cur_asset == row.fixed_asset_id
            && cur_period == row.period_number
            && cur_date == row.depreciation_date
            && cur_amount == row.amount_minor.0
            && cur_je == row.journal_entry_id
        {
            return Ok((id, UpsertOutcome::Unchanged));
        }

        let mut sp = tx.begin().await?;
        sqlx::query(
            "UPDATE fixed_asset_depreciations
             SET fixed_asset_id = $2,
                 period_number = $3,
                 depreciation_date = $4,
                 amount_cents = $5,
                 journal_entry_id = $6
             WHERE id = $1",
        )
        .bind(id)
        .bind(row.fixed_asset_id)
        .bind(row.period_number)
        .bind(row.depreciation_date)
        .bind(row.amount_minor.0)
        .bind(row.journal_entry_id)
        .execute(&mut *sp)
        .await?;
        sp.commit().await?;
        return Ok((id, UpsertOutcome::Updated));
    }

    let id = existing_id.unwrap_or_else(new_id);
    let mut sp = tx.begin().await?;
    sqlx::query(
        "INSERT INTO fixed_asset_depreciations (
             id, company_id, fixed_asset_id, period_number,
             depreciation_date, amount_cents, journal_entry_id, created_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(company_id)
    .bind(row.fixed_asset_id)
    .bind(row.period_number)
    .bind(row.depreciation_date)
    .bind(row.amount_minor.0)
    .bind(row.journal_entry_id)
    .bind(row.created_at)
    .execute(&mut *sp)
    .await?;
    sp.commit().await?;
    Ok((id, UpsertOutcome::Inserted))
}

/// Parameters for marking an active fixed asset as disposed.
pub struct DisposeFixedAsset {
    pub disposal_date: NaiveDate,
    pub disposal_method: DisposalMethod,
    pub disposal_proceeds_minor: Cents,
    pub disposal_journal_entry_id: Uuid,
}

/// Transitions an active fixed asset to `disposed` with its disposal fields
/// and disposal journal entry link.
pub async fn dispose(
    tx: &mut Tx,
    id: Uuid,
    params: DisposeFixedAsset,
    now: DateTime<Utc>,
) -> Result<Option<FixedAssetRow>, WriteError> {
    let done = sqlx::query(
        "UPDATE fixed_assets
         SET status = 'disposed',
             disposal_date = $2,
             disposal_method = $3,
             disposal_proceeds_cents = $4,
             disposal_journal_entry_id = $5,
             updated_at = $6
         WHERE id = $1 AND status = 'active'",
    )
    .bind(id)
    .bind(params.disposal_date)
    .bind(params.disposal_method.as_str())
    .bind(params.disposal_proceeds_minor.0)
    .bind(params.disposal_journal_entry_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    if done.rows_affected() == 0 {
        return Ok(None);
    }
    get(tx, id).await.map_err(WriteError::Db)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetEventRow {
    pub id: Uuid,
    pub fixed_asset_id: Uuid,
    pub event_type: AssetEventType,
    pub event_date: NaiveDate,
    pub cost_minor: Option<Cents>,
    pub vendor_contact_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub location: Option<String>,
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct NewAssetEvent<'a> {
    pub fixed_asset_id: Uuid,
    pub event_type: AssetEventType,
    pub event_date: NaiveDate,
    pub cost_minor: Option<Cents>,
    pub vendor_contact_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub location: Option<&'a str>,
    pub notes: Option<&'a str>,
}

pub struct ImportAssetEvent<'a> {
    pub fixed_asset_id: Uuid,
    pub event_type: AssetEventType,
    pub event_date: NaiveDate,
    pub cost_minor: Option<Cents>,
    pub vendor_contact_id: Option<Uuid>,
    pub journal_entry_id: Option<Uuid>,
    pub location: Option<&'a str>,
    pub notes: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn event_from_row(r: &sqlx::postgres::PgRow) -> anyhow::Result<AssetEventRow> {
    let raw_type: &str = r.get("event_type");
    let event_type = AssetEventType::parse(raw_type)
        .ok_or_else(|| anyhow::anyhow!("invalid fixed_asset_events.event_type in db: {raw_type:?}"))?;
    Ok(AssetEventRow {
        id: r.get("id"),
        fixed_asset_id: r.get("fixed_asset_id"),
        event_type,
        event_date: r.get("event_date"),
        cost_minor: r.get::<Option<i64>, _>("cost_cents").map(Cents),
        vendor_contact_id: r.get("vendor_contact_id"),
        journal_entry_id: r.get("journal_entry_id"),
        location: r.get("location"),
        notes: r.get("notes"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

const SELECT_EVENT_SQL: &str = "
    SELECT id,
           fixed_asset_id,
           event_type,
           event_date,
           cost_cents,
           vendor_contact_id,
           journal_entry_id,
           location,
           notes,
           created_at,
           updated_at
    FROM fixed_asset_events
";

/// Inserts a new lifecycle event for a fixed asset.
pub async fn create_event(
    tx: &mut Tx,
    company_id: Uuid,
    input: NewAssetEvent<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<AssetEventRow> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO fixed_asset_events (
             id, company_id, fixed_asset_id, event_type, event_date,
             cost_cents, vendor_contact_id, journal_entry_id,
             location, notes, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11)
         RETURNING id, fixed_asset_id, event_type, event_date, cost_cents,
                   vendor_contact_id, journal_entry_id, location, notes,
                   created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(input.fixed_asset_id)
    .bind(input.event_type.as_str())
    .bind(input.event_date)
    .bind(input.cost_minor.map(|c| c.0))
    .bind(input.vendor_contact_id)
    .bind(input.journal_entry_id)
    .bind(input.location)
    .bind(input.notes)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    event_from_row(&row)
}

/// Lists lifecycle events for a fixed asset ordered newest `event_date` first.
pub async fn list_events(
    tx: &mut Tx,
    fixed_asset_id: Uuid,
    event_type: Option<AssetEventType>,
) -> anyhow::Result<Vec<AssetEventRow>> {
    let sql = format!(
        "{SELECT_EVENT_SQL}
         WHERE fixed_asset_id = $1
           AND ($2::text IS NULL OR event_type = $2)
         ORDER BY event_date DESC, created_at DESC, id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(fixed_asset_id)
        .bind(event_type.map(AssetEventType::as_str))
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(event_from_row).collect()
}

/// Locks (`FOR UPDATE`) and fetches one lifecycle event belonging to `fixed_asset_id`.
pub async fn get_event_for_update(
    tx: &mut Tx,
    fixed_asset_id: Uuid,
    event_id: Uuid,
) -> anyhow::Result<Option<AssetEventRow>> {
    let sql = format!(
        "{SELECT_EVENT_SQL}
         WHERE fixed_asset_id = $1 AND id = $2
         FOR UPDATE"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(fixed_asset_id)
        .bind(event_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(event_from_row).transpose()
}

/// Links a drafted cost journal entry to an unrecorded asset event.
pub async fn link_event_journal_entry(
    tx: &mut Tx,
    event_id: Uuid,
    journal_entry_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<AssetEventRow>> {
    let row = sqlx::query(
        "UPDATE fixed_asset_events
         SET journal_entry_id = $2,
             updated_at = $3
         WHERE id = $1 AND journal_entry_id IS NULL
         RETURNING id, fixed_asset_id, event_type, event_date, cost_cents,
                   vendor_contact_id, journal_entry_id, location, notes,
                   created_at, updated_at",
    )
    .bind(event_id)
    .bind(journal_entry_id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(event_from_row).transpose()
}

/// Inserts or updates a fixed asset lifecycle event imported from Rails inside
/// a savepoint so a single bad row never aborts the outer import.
pub async fn import_upsert_event(
    tx: &mut Tx,
    company_id: Uuid,
    existing_id: Option<Uuid>,
    row: ImportAssetEvent<'_>,
) -> anyhow::Result<(AssetEventRow, UpsertOutcome)> {
    if let Some(id) = existing_id {
        let sql = format!("{SELECT_EVENT_SQL} WHERE id = $1");
        if let Some(found) = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
        {
            let before = event_from_row(&found)?;
            let unchanged = before.fixed_asset_id == row.fixed_asset_id
                && before.event_type == row.event_type
                && before.event_date == row.event_date
                && before.cost_minor == row.cost_minor
                && before.vendor_contact_id == row.vendor_contact_id
                && before.journal_entry_id == row.journal_entry_id
                && before.location.as_deref() == row.location
                && before.notes.as_deref() == row.notes;
            if unchanged {
                return Ok((before, UpsertOutcome::Unchanged));
            }

            let mut sp = tx.begin().await?;
            let updated_row = sqlx::query(
                "UPDATE fixed_asset_events
                 SET fixed_asset_id = $2,
                     event_type = $3,
                     event_date = $4,
                     cost_cents = $5,
                     vendor_contact_id = $6,
                     journal_entry_id = $7,
                     location = $8,
                     notes = $9,
                     updated_at = $10
                 WHERE id = $1
                 RETURNING id, fixed_asset_id, event_type, event_date, cost_cents,
                           vendor_contact_id, journal_entry_id, location, notes,
                           created_at, updated_at",
            )
            .bind(id)
            .bind(row.fixed_asset_id)
            .bind(row.event_type.as_str())
            .bind(row.event_date)
            .bind(row.cost_minor.map(|c| c.0))
            .bind(row.vendor_contact_id)
            .bind(row.journal_entry_id)
            .bind(row.location)
            .bind(row.notes)
            .bind(row.updated_at)
            .fetch_one(&mut *sp)
            .await?;
            sp.commit().await?;
            return Ok((event_from_row(&updated_row)?, UpsertOutcome::Updated));
        }
    }

    let id = existing_id.unwrap_or_else(new_id);
    let mut sp = tx.begin().await?;
    let inserted_row = sqlx::query(
        "INSERT INTO fixed_asset_events (
             id, company_id, fixed_asset_id, event_type, event_date,
             cost_cents, vendor_contact_id, journal_entry_id,
             location, notes, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         RETURNING id, fixed_asset_id, event_type, event_date, cost_cents,
                   vendor_contact_id, journal_entry_id, location, notes,
                   created_at, updated_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(row.fixed_asset_id)
    .bind(row.event_type.as_str())
    .bind(row.event_date)
    .bind(row.cost_minor.map(|c| c.0))
    .bind(row.vendor_contact_id)
    .bind(row.journal_entry_id)
    .bind(row.location)
    .bind(row.notes)
    .bind(row.created_at)
    .bind(row.updated_at)
    .fetch_one(&mut *sp)
    .await?;
    sp.commit().await?;
    Ok((event_from_row(&inserted_row)?, UpsertOutcome::Inserted))
}
