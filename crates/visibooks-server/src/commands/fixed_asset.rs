use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::fixed_asset::{
    self as domain, AcquisitionSource, ActivationCheckInput, AssetCategory, AssetEconomics, AssetEventInput,
    AssetEventType, AssetStatus, CapitalizationInput, DepreciationMethod, DisposalCheckInput, DisposalLinesInput,
    DisposalMethod, DraftAssetInput, EventCostCheckInput, FixedAssetError, OperationalMetadataInput,
    ScheduledDepreciation,
};
use visibooks_domain::ledger::{EntryKind, EntrySource, EntryType, Side};
use visibooks_store::accounts::{self, Account};
use visibooks_store::fixed_assets::{
    self as store_fa, ActivateFixedAsset, AssetEventRow, DepreciationRow, DisposeFixedAsset, FixedAssetRow, ListFilter,
    NewAssetEvent, NewFixedAsset, UpdateOperationalMetadata, WriteError,
};
use visibooks_store::journal::{
    self as store_journal, JournalEntryRow, JournalLineRow, NewJournalEntry, NewJournalLine,
};
use visibooks_store::loans as store_loans;
use visibooks_store::periods::{self, PeriodError};
use visibooks_store::settings as store_settings;

use super::journal as journal_cmd;
use super::period as period_cmd;
use super::{CommandError, Cx, contact, ledger as ledger_cmd, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "fixed_asset.list" => list(cx, parse(input)?).await,
        "fixed_asset.get" => get(cx, parse(input)?).await,
        "fixed_asset.register" => register(cx, parse(input)?).await,
        "fixed_asset.create" => create(cx, parse(input)?).await,
        "fixed_asset.update" => update(cx, parse(input)?).await,
        "fixed_asset.delete" => delete(cx, parse(input)?).await,
        "fixed_asset.activate" => activate(cx, parse(input)?).await,
        "fixed_asset.post_depreciation" => post_depreciation(cx, parse(input)?).await,
        "fixed_asset.dispose" => dispose(cx, parse(input)?).await,
        "fixed_asset.add_event" => add_event(cx, parse(input)?).await,
        "fixed_asset.list_events" => list_events(cx, parse(input)?).await,
        "fixed_asset.record_event_cost" => record_event_cost(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn fa_err(e: FixedAssetError) -> CommandError {
    CommandError::refused(e.code, e.message)
}

fn map_write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateAssetNumber => {
            CommandError::refused("duplicate_asset_number", "asset_number already exists in this company")
        }
        WriteError::Immutable => CommandError::conflict_with(
            "asset_immutable",
            "Disposed or written-off assets cannot be modified",
            Map::new(),
        ),
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn map_period_err(e: PeriodError) -> CommandError {
    match e {
        PeriodError::Closed(p) => CommandError::refused(
            "period_not_open",
            format!("period '{}' ({} to {}) is closed", p.name, p.start_date, p.end_date),
        ),
        PeriodError::Overlap => CommandError::refused(
            "period_overlap",
            "cannot auto-create calendar-month period because a partial period overlaps it",
        ),
        PeriodError::Referenced => {
            CommandError::refused("period_has_entries", "period is referenced by existing ledger records")
        }
        PeriodError::Db(err) => CommandError::from(err),
    }
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn normalize_optional_text(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Distinguishes an omitted JSON field (`None`) from an explicit `null`
/// (`Some(None)`) or value (`Some(Some(v))`).
fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, from: &T, to: &T) {
    if from != to {
        changes.insert(field.to_owned(), json!({ "from": from, "to": to }));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<AssetStatus>,
    category: Option<AssetCategory>,
    #[serde(default)]
    top_level: bool,
    as_of: Option<NaiveDate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
    as_of: Option<NaiveDate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterInput {
    status: Option<AssetStatus>,
    category: Option<AssetCategory>,
    as_of: Option<NaiveDate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivateInput {
    id: Uuid,
    payment_account_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PostDepreciationInput {
    id: Option<Uuid>,
    through_date: Option<NaiveDate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    asset_number: Option<String>,
    name: String,
    description: Option<String>,
    #[serde(default)]
    category: AssetCategory,
    #[serde(default)]
    acquisition_source: AcquisitionSource,
    cost_minor: Cents,
    #[serde(default)]
    salvage_value_minor: Cents,
    life_months: Option<i32>,
    depreciation_method: Option<DepreciationMethod>,
    placed_in_service_date: Option<NaiveDate>,
    depreciation_start_date: Option<NaiveDate>,
    asset_account_id: Uuid,
    accum_depr_account_id: Option<Uuid>,
    expense_account_id: Option<Uuid>,
    gain_loss_account_id: Option<Uuid>,
    opening_accum_depreciation_minor: Option<Cents>,
    opening_date: Option<NaiveDate>,
    serial_number: Option<String>,
    location: Option<String>,
    assigned_to: Option<String>,
    vendor_contact_id: Option<Uuid>,
    warranty_start: Option<NaiveDate>,
    warranty_end: Option<NaiveDate>,
    insurance_policy_number: Option<String>,
    loan_id: Option<Uuid>,
    parent_asset_id: Option<Uuid>,
    purchase_bill_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    asset_number: Option<String>,
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    description: Option<Option<String>>,
    category: Option<AssetCategory>,
    acquisition_source: Option<AcquisitionSource>,
    cost_minor: Option<Cents>,
    salvage_value_minor: Option<Cents>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    life_months: Option<Option<i32>>,
    depreciation_method: Option<DepreciationMethod>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    placed_in_service_date: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    depreciation_start_date: Option<Option<NaiveDate>>,
    asset_account_id: Option<Uuid>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    accum_depr_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    expense_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    gain_loss_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    opening_accum_depreciation_minor: Option<Option<Cents>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    opening_date: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    serial_number: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    location: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    assigned_to: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    vendor_contact_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    warranty_start: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    warranty_end: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    insurance_policy_number: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    loan_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    parent_asset_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    purchase_bill_id: Option<Option<Uuid>>,
}

impl UpdateInput {
    /// Non-operational fields that are locked once an asset is `active`.
    fn locked_fields_provided(&self) -> Vec<&'static str> {
        let mut locked = Vec::new();
        if self.asset_number.is_some() {
            locked.push("asset_number");
        }
        if self.name.is_some() {
            locked.push("name");
        }
        if self.category.is_some() {
            locked.push("category");
        }
        if self.acquisition_source.is_some() {
            locked.push("acquisition_source");
        }
        if self.cost_minor.is_some() {
            locked.push("cost_minor");
        }
        if self.salvage_value_minor.is_some() {
            locked.push("salvage_value_minor");
        }
        if self.life_months.is_some() {
            locked.push("life_months");
        }
        if self.depreciation_method.is_some() {
            locked.push("depreciation_method");
        }
        if self.placed_in_service_date.is_some() {
            locked.push("placed_in_service_date");
        }
        if self.depreciation_start_date.is_some() {
            locked.push("depreciation_start_date");
        }
        if self.asset_account_id.is_some() {
            locked.push("asset_account_id");
        }
        if self.accum_depr_account_id.is_some() {
            locked.push("accum_depr_account_id");
        }
        if self.expense_account_id.is_some() {
            locked.push("expense_account_id");
        }
        if self.gain_loss_account_id.is_some() {
            locked.push("gain_loss_account_id");
        }
        if self.opening_accum_depreciation_minor.is_some() {
            locked.push("opening_accum_depreciation_minor");
        }
        if self.opening_date.is_some() {
            locked.push("opening_date");
        }
        if self.loan_id.is_some() {
            locked.push("loan_id");
        }
        if self.parent_asset_id.is_some() {
            locked.push("parent_asset_id");
        }
        if self.purchase_bill_id.is_some() {
            locked.push("purchase_bill_id");
        }
        locked
    }
}

async fn validate_company_accounts(
    cx: &mut Cx<'_>,
    asset_account_id: Uuid,
    accum_depr_account_id: Option<Uuid>,
    expense_account_id: Option<Uuid>,
    gain_loss_account_id: Option<Uuid>,
) -> Result<HashMap<Uuid, Account>, CommandError> {
    let mut ids = vec![asset_account_id];
    if let Some(id) = accum_depr_account_id {
        ids.push(id);
    }
    if let Some(id) = expense_account_id {
        ids.push(id);
    }
    if let Some(id) = gain_loss_account_id {
        ids.push(id);
    }
    ids.sort();
    ids.dedup();

    let found = accounts::get_many_by_ids(&mut cx.tx, &ids).await?;
    let by_id: HashMap<Uuid, Account> = found.into_iter().map(|a| (a.id, a)).collect();

    for (field, id) in [
        ("asset_account_id", Some(asset_account_id)),
        ("accum_depr_account_id", accum_depr_account_id),
        ("expense_account_id", expense_account_id),
        ("gain_loss_account_id", gain_loss_account_id),
    ] {
        if let Some(acct_id) = id {
            let acct = by_id.get(&acct_id).ok_or_else(|| {
                CommandError::refused(
                    "account_not_found",
                    format!("{field} account {acct_id} not found in this company"),
                )
            })?;
            if !acct.active {
                return Err(CommandError::refused(
                    "account_inactive",
                    format!("{field} account {} ({}) is inactive", acct.number, acct.name),
                ));
            }
        }
    }

    Ok(by_id)
}

async fn validate_connectors(
    cx: &mut Cx<'_>,
    self_id: Option<Uuid>,
    vendor_contact_id: Option<Uuid>,
    loan_id: Option<Uuid>,
    parent_asset_id: Option<Uuid>,
) -> Result<(), CommandError> {
    contact::ensure_active_contacts(cx, vendor_contact_id).await?;

    if let Some(lid) = loan_id
        && store_loans::get(&mut cx.tx, lid).await?.is_none()
    {
        return Err(CommandError::refused(
            "loan_not_found",
            format!("loan {lid} not found in this company"),
        ));
    }

    if let Some(pid) = parent_asset_id {
        if store_fa::get(&mut cx.tx, pid).await?.is_none() {
            return Err(CommandError::refused(
                "parent_asset_not_found",
                format!("parent asset {pid} not found in this company"),
            ));
        }
        if let Some(id) = self_id
            && store_fa::would_create_parent_cycle(&mut cx.tx, id, pid).await?
        {
            return Err(CommandError::refused(
                "invalid_parent_asset",
                "parent_asset_id cannot reference this asset or form a cycle",
            ));
        }
    }

    Ok(())
}

fn economics_for(
    asset: &FixedAssetRow,
    depreciations: &[DepreciationRow],
    as_of: NaiveDate,
) -> Result<AssetEconomics, CommandError> {
    let posted_dep = store_fa::active_posted_depreciation_total(depreciations);
    let effective_as_of = asset.disposal_date.map_or(as_of, |d| as_of.min(d));
    domain::compute_economics(
        asset.status,
        &asset.schedule_input(),
        posted_dep,
        asset.loan_remaining_balance_minor,
        effective_as_of,
    )
    .map_err(fa_err)
}

#[derive(Serialize)]
struct SerializedScheduleRow {
    period_number: i32,
    depreciation_date: NaiveDate,
    amount_minor: Cents,
    cumulative_depreciation_minor: Cents,
    ending_nbv_minor: Cents,
    posted: bool,
    skipped: bool,
    journal_entry_id: Option<Uuid>,
}

fn serialize_schedule(
    schedule: &[ScheduledDepreciation],
    depreciations: &[DepreciationRow],
    disposal_date: Option<NaiveDate>,
) -> Vec<SerializedScheduleRow> {
    let by_period: HashMap<i32, &DepreciationRow> = depreciations
        .iter()
        .filter(|d| d.is_active_posted())
        .map(|d| (d.period_number, d))
        .collect();
    let by_date: HashMap<NaiveDate, &DepreciationRow> = depreciations
        .iter()
        .filter(|d| d.is_active_posted())
        .map(|d| (d.depreciation_date, d))
        .collect();

    schedule
        .iter()
        .map(|p| {
            let linked = by_period
                .get(&p.period_number)
                .or_else(|| by_date.get(&p.depreciation_date))
                .copied();
            let posted = linked.is_some();
            let skipped = !posted && disposal_date.is_some_and(|d| p.depreciation_date > d);
            SerializedScheduleRow {
                period_number: p.period_number,
                depreciation_date: p.depreciation_date,
                amount_minor: p.amount_minor,
                cumulative_depreciation_minor: p.cumulative_depreciation_minor,
                ending_nbv_minor: p.ending_nbv_minor,
                posted,
                skipped,
                journal_entry_id: linked.map(|d| d.journal_entry_id),
            }
        })
        .collect()
}

fn serialize_summary(asset: &FixedAssetRow, econ: &AssetEconomics, child_count: usize) -> Value {
    json!({
        "id": asset.id,
        "asset_number": asset.asset_number,
        "name": asset.name,
        "description": asset.description,
        "status": asset.status,
        "category": asset.category,
        "acquisition_source": asset.acquisition_source,
        "cost_minor": asset.cost_minor,
        "salvage_value_minor": asset.salvage_value_minor,
        "life_months": asset.life_months,
        "depreciation_method": asset.depreciation_method,
        "monthly_depreciation_minor": econ.monthly_depreciation_minor,
        "placed_in_service_date": asset.placed_in_service_date,
        "posted_accum_depreciation_minor": if asset.status == AssetStatus::Draft { None } else { Some(econ.accumulated_depreciation_minor) },
        "net_book_value_minor": if asset.status == AssetStatus::Draft { None } else { Some(econ.net_book_value_minor) },
        "depreciation_status": econ.depreciation_status,
        "location": asset.location,
        "asset_account_id": asset.asset_account_id,
        "loan_id": asset.loan_id,
        "loan_name": asset.loan_name,
        "parent_asset_id": asset.parent_asset_id,
        "child_count": child_count,
        "created_at": asset.created_at,
    })
}

fn serialize_detail(asset: &FixedAssetRow, econ: &AssetEconomics, child_count: usize) -> Value {
    let mut obj = match serialize_summary(asset, econ, child_count) {
        Value::Object(m) => m,
        _ => unreachable!(),
    };
    obj.insert("accum_depr_account_id".into(), json!(asset.accum_depr_account_id));
    obj.insert("expense_account_id".into(), json!(asset.expense_account_id));
    obj.insert("gain_loss_account_id".into(), json!(asset.gain_loss_account_id));
    obj.insert("depreciation_start_date".into(), json!(asset.depreciation_start_date));
    obj.insert("depreciation_end_date".into(), json!(asset.depreciation_end_date));
    obj.insert(
        "last_depreciation_posted_on".into(),
        json!(asset.last_depreciation_posted_on),
    );
    obj.insert(
        "capitalization_confirmed_at".into(),
        json!(asset.capitalization_confirmed_at),
    );
    obj.insert("activated_at".into(), json!(asset.activated_at));
    obj.insert("disposal_date".into(), json!(asset.disposal_date));
    obj.insert("disposal_method".into(), json!(asset.disposal_method));
    obj.insert("disposal_proceeds_minor".into(), json!(asset.disposal_proceeds_minor));
    obj.insert(
        "in_service_journal_entry_id".into(),
        json!(asset.in_service_journal_entry_id),
    );
    obj.insert(
        "disposal_journal_entry_id".into(),
        json!(asset.disposal_journal_entry_id),
    );
    obj.insert(
        "opening_accum_depreciation_minor".into(),
        json!(asset.opening_accum_depreciation_minor),
    );
    obj.insert("opening_date".into(), json!(asset.opening_date));
    obj.insert("serial_number".into(), json!(asset.serial_number));
    obj.insert("assigned_to".into(), json!(asset.assigned_to));
    obj.insert("vendor_contact_id".into(), json!(asset.vendor_contact_id));
    obj.insert("warranty_start".into(), json!(asset.warranty_start));
    obj.insert("warranty_end".into(), json!(asset.warranty_end));
    obj.insert("insurance_policy_number".into(), json!(asset.insurance_policy_number));
    obj.insert("purchase_bill_id".into(), json!(asset.purchase_bill_id));
    obj.insert(
        "expected_accum_depreciation_minor".into(),
        if asset.status == AssetStatus::Draft {
            Value::Null
        } else {
            json!(econ.expected_accum_depreciation_minor)
        },
    );
    obj.insert("updated_at".into(), json!(asset.updated_at));
    if asset.status != AssetStatus::Draft {
        obj.insert("economics".into(), json!(econ));
    }
    Value::Object(obj)
}

fn serialize_register_row(asset: &FixedAssetRow, econ: &AssetEconomics) -> Value {
    let (posted_accum, nbv) = if asset.status == AssetStatus::Draft {
        (Cents::ZERO, asset.cost_minor)
    } else {
        (econ.accumulated_depreciation_minor, econ.net_book_value_minor)
    };
    json!({
        "id": asset.id,
        "asset_number": asset.asset_number,
        "name": asset.name,
        "category": asset.category,
        "acquisition_source": asset.acquisition_source,
        "placed_in_service_date": asset.placed_in_service_date,
        "cost_minor": asset.cost_minor,
        "salvage_value_minor": asset.salvage_value_minor,
        "posted_accum_depreciation_minor": posted_accum,
        "expected_accum_depreciation_minor": if asset.status == AssetStatus::Draft { Cents::ZERO } else { econ.expected_accum_depreciation_minor },
        "net_book_value_minor": nbv,
        "depreciation_status": econ.depreciation_status,
        "status": asset.status,
        "loan_id": asset.loan_id,
        "loan_name": asset.loan_name,
        "location": asset.location,
    })
}

fn serialize_journal_entry(entry: &JournalEntryRow, lines: &[JournalLineRow]) -> Value {
    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;
    for l in lines {
        match l.side {
            Side::Debit => total_debits += l.amount,
            Side::Credit => total_credits += l.amount,
        }
    }
    json!({
        "id": entry.id,
        "period_id": entry.period_id,
        "entry_date": entry.entry_date,
        "memo": entry.memo,
        "status": entry.status,
        "entry_type": entry.entry_type,
        "source": entry.source,
        "kind": entry.kind,
        "posted_at": entry.posted_at,
        "total_debits": total_debits,
        "total_credits": total_credits,
        "lines": lines.iter().map(|l| json!({
            "id": l.id,
            "account_id": l.account_id,
            "account_number": l.account_number,
            "account_name": l.account_name,
            "side": l.side,
            "amount": l.amount,
            "memo": l.memo,
            "position": l.position,
        })).collect::<Vec<_>>(),
    })
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let rows = store_fa::list(
        &mut cx.tx,
        ListFilter {
            status: input.status,
            category: input.category,
            top_level: input.top_level,
        },
    )
    .await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let deps_by_asset = store_fa::list_depreciations_for_assets(&mut cx.tx, &ids).await?;
    let child_counts = store_fa::child_counts_for_assets(&mut cx.tx, &ids).await?;

    let mut fixed_assets = Vec::with_capacity(rows.len());
    for row in &rows {
        let deps = deps_by_asset.get(&row.id).map(Vec::as_slice).unwrap_or(&[]);
        let econ = economics_for(row, deps, as_of)?;
        let child_count = child_counts.get(&row.id).copied().unwrap_or(0);
        fixed_assets.push(serialize_summary(row, &econ, child_count));
    }

    Ok(json!({ "fixed_assets": fixed_assets }))
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let asset = store_fa::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset"))?;
    let deps = store_fa::list_depreciations(&mut cx.tx, asset.id).await?;
    let children = store_fa::list_children(&mut cx.tx, asset.id).await?;
    let child_ids: Vec<Uuid> = children.iter().map(|c| c.id).collect();
    let child_deps = store_fa::list_depreciations_for_assets(&mut cx.tx, &child_ids).await?;
    let grand_child_counts = store_fa::child_counts_for_assets(&mut cx.tx, &child_ids).await?;

    let econ = economics_for(&asset, &deps, as_of)?;
    let sched = domain::build_depreciation_schedule(&asset.schedule_input()).map_err(fa_err)?;
    let serialized_schedule = serialize_schedule(&sched, &deps, asset.disposal_date);
    let events = store_fa::list_events(&mut cx.tx, asset.id, None).await?;

    let mut serialized_children = Vec::with_capacity(children.len());
    for child in &children {
        let cdeps = child_deps.get(&child.id).map(Vec::as_slice).unwrap_or(&[]);
        let cecon = economics_for(child, cdeps, as_of)?;
        let ccount = grand_child_counts.get(&child.id).copied().unwrap_or(0);
        serialized_children.push(serialize_summary(child, &cecon, ccount));
    }

    Ok(json!({
        "fixed_asset": serialize_detail(&asset, &econ, children.len()),
        "schedule": serialized_schedule,
        "depreciations": deps,
        "child_assets": serialized_children,
        "asset_events": events.iter().map(serialize_event).collect::<Vec<_>>(),
    }))
}

async fn register(cx: &mut Cx<'_>, input: RegisterInput) -> Result<Value, CommandError> {
    let as_of = input.as_of.unwrap_or_else(|| cx.now.date_naive());
    let rows = store_fa::list_register(&mut cx.tx, input.status, input.category).await?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let deps_by_asset = store_fa::list_depreciations_for_assets(&mut cx.tx, &ids).await?;

    let mut register_rows = Vec::with_capacity(rows.len());
    let mut total_cost = Cents::ZERO;
    let mut total_accum = Cents::ZERO;
    let mut total_nbv = Cents::ZERO;

    for row in &rows {
        let deps = deps_by_asset.get(&row.id).map(Vec::as_slice).unwrap_or(&[]);
        let econ = economics_for(row, deps, as_of)?;
        let (posted_accum, nbv) = if row.status == AssetStatus::Draft {
            (Cents::ZERO, row.cost_minor)
        } else {
            (econ.accumulated_depreciation_minor, econ.net_book_value_minor)
        };
        total_cost += row.cost_minor;
        total_accum += posted_accum;
        total_nbv += nbv;
        register_rows.push(serialize_register_row(row, &econ));
    }

    Ok(json!({
        "as_of": as_of,
        "register": register_rows,
        "totals": {
            "asset_count": rows.len(),
            "total_cost_minor": total_cost,
            "total_accumulated_depreciation_minor": total_accum,
            "total_net_book_value_minor": total_nbv,
        },
    }))
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = input.name.trim().to_owned();
    let description = normalize_optional_text(input.description.as_deref());
    let serial_number = normalize_optional_text(input.serial_number.as_deref());
    let location = normalize_optional_text(input.location.as_deref());
    let assigned_to = normalize_optional_text(input.assigned_to.as_deref());
    let insurance_policy_number = normalize_optional_text(input.insurance_policy_number.as_deref());

    let depreciation_method = input.depreciation_method.unwrap_or_else(|| {
        if input.category == AssetCategory::Land {
            DepreciationMethod::NoDepreciation
        } else {
            DepreciationMethod::StraightLine
        }
    });

    let explicit_number = input.asset_number.as_deref().map(str::trim);
    domain::validate_draft(&DraftAssetInput {
        asset_number: explicit_number,
        name: &name,
        description: description.as_deref(),
        category: input.category,
        acquisition_source: input.acquisition_source,
        cost_minor: input.cost_minor,
        salvage_value_minor: input.salvage_value_minor,
        life_months: input.life_months,
        depreciation_method,
        opening_accum_depreciation_minor: input.opening_accum_depreciation_minor,
        opening_date: input.opening_date,
        serial_number: serial_number.as_deref(),
        location: location.as_deref(),
        assigned_to: assigned_to.as_deref(),
        warranty_start: input.warranty_start,
        warranty_end: input.warranty_end,
        insurance_policy_number: insurance_policy_number.as_deref(),
    })
    .map_err(fa_err)?;

    validate_company_accounts(
        cx,
        input.asset_account_id,
        input.accum_depr_account_id,
        input.expense_account_id,
        input.gain_loss_account_id,
    )
    .await?;
    validate_connectors(cx, None, input.vendor_contact_id, input.loan_id, input.parent_asset_id).await?;
    ensure_purchase_bill(cx, input.purchase_bill_id).await?;

    let asset_number = match explicit_number {
        Some(n) => n.to_owned(),
        None => {
            let existing = store_fa::list_asset_numbers(&mut cx.tx).await?;
            domain::next_asset_number(existing.iter().map(String::as_str))
        }
    };

    let created = store_fa::create(
        &mut cx.tx,
        cx.company_id,
        NewFixedAsset {
            asset_number: &asset_number,
            name: &name,
            description: description.as_deref(),
            category: input.category,
            acquisition_source: input.acquisition_source,
            cost_minor: input.cost_minor,
            salvage_value_minor: input.salvage_value_minor,
            life_months: input.life_months,
            depreciation_method,
            placed_in_service_date: input.placed_in_service_date,
            depreciation_start_date: input.depreciation_start_date,
            asset_account_id: input.asset_account_id,
            accum_depr_account_id: input.accum_depr_account_id,
            expense_account_id: input.expense_account_id,
            gain_loss_account_id: input.gain_loss_account_id,
            opening_accum_depreciation_minor: input.opening_accum_depreciation_minor,
            opening_date: input.opening_date,
            serial_number: serial_number.as_deref(),
            location: location.as_deref(),
            assigned_to: assigned_to.as_deref(),
            vendor_contact_id: input.vendor_contact_id,
            warranty_start: input.warranty_start,
            warranty_end: input.warranty_end,
            insurance_policy_number: insurance_policy_number.as_deref(),
            loan_id: input.loan_id,
            parent_asset_id: input.parent_asset_id,
            purchase_bill_id: input.purchase_bill_id,
        },
        cx.now,
    )
    .await
    .map_err(map_write_err)?;

    cx.emit(
        "fixed_asset.created",
        Some(created.id),
        json!({
            "fixed_asset_id": created.id,
            "asset_number": created.asset_number,
            "name": created.name,
            "category": created.category,
            "acquisition_source": created.acquisition_source,
            "cost_minor": created.cost_minor,
        }),
    )
    .await?;

    let econ = economics_for(&created, &[], cx.now.date_naive())?;
    Ok(json!({
        "fixed_asset": serialize_detail(&created, &econ, 0),
    }))
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = store_fa::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset"))?;

    if before.status.is_immutable() {
        return Err(CommandError::conflict_with(
            "asset_immutable",
            format!("{} assets cannot be modified", before.status),
            Map::new(),
        ));
    }

    if before.status == AssetStatus::Active {
        return update_active_operational(cx, &before, input).await;
    }

    let asset_number = input
        .asset_number
        .as_deref()
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| before.asset_number.clone());
    let name = input
        .name
        .as_deref()
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| before.name.clone());
    let description = match input.description {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.description.clone(),
    };
    let category = input.category.unwrap_or(before.category);
    let acquisition_source = input.acquisition_source.unwrap_or(before.acquisition_source);
    let cost_minor = input.cost_minor.unwrap_or(before.cost_minor);
    let salvage_value_minor = input.salvage_value_minor.unwrap_or(before.salvage_value_minor);
    let life_months = input.life_months.unwrap_or(before.life_months);
    let depreciation_method = input.depreciation_method.unwrap_or(before.depreciation_method);
    let placed_in_service_date = input.placed_in_service_date.unwrap_or(before.placed_in_service_date);
    let depreciation_start_date = input.depreciation_start_date.unwrap_or(before.depreciation_start_date);
    let asset_account_id = input.asset_account_id.unwrap_or(before.asset_account_id);
    let accum_depr_account_id = input.accum_depr_account_id.unwrap_or(before.accum_depr_account_id);
    let expense_account_id = input.expense_account_id.unwrap_or(before.expense_account_id);
    let gain_loss_account_id = input.gain_loss_account_id.unwrap_or(before.gain_loss_account_id);
    let opening_accum_depreciation_minor = input
        .opening_accum_depreciation_minor
        .unwrap_or(before.opening_accum_depreciation_minor);
    let opening_date = input.opening_date.unwrap_or(before.opening_date);
    let serial_number = match input.serial_number {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.serial_number.clone(),
    };
    let location = match input.location {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.location.clone(),
    };
    let assigned_to = match input.assigned_to {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.assigned_to.clone(),
    };
    let vendor_contact_id = input.vendor_contact_id.unwrap_or(before.vendor_contact_id);
    let warranty_start = input.warranty_start.unwrap_or(before.warranty_start);
    let warranty_end = input.warranty_end.unwrap_or(before.warranty_end);
    let insurance_policy_number = match input.insurance_policy_number {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.insurance_policy_number.clone(),
    };
    let loan_id = input.loan_id.unwrap_or(before.loan_id);
    let parent_asset_id = input.parent_asset_id.unwrap_or(before.parent_asset_id);
    let purchase_bill_id = input.purchase_bill_id.unwrap_or(before.purchase_bill_id);

    let mut changes = Map::new();
    record_change(&mut changes, "asset_number", &before.asset_number, &asset_number);
    record_change(&mut changes, "name", &before.name, &name);
    record_change(&mut changes, "description", &before.description, &description);
    record_change(&mut changes, "category", &before.category, &category);
    record_change(
        &mut changes,
        "acquisition_source",
        &before.acquisition_source,
        &acquisition_source,
    );
    record_change(&mut changes, "cost_minor", &before.cost_minor, &cost_minor);
    record_change(
        &mut changes,
        "salvage_value_minor",
        &before.salvage_value_minor,
        &salvage_value_minor,
    );
    record_change(&mut changes, "life_months", &before.life_months, &life_months);
    record_change(
        &mut changes,
        "depreciation_method",
        &before.depreciation_method,
        &depreciation_method,
    );
    record_change(
        &mut changes,
        "placed_in_service_date",
        &before.placed_in_service_date,
        &placed_in_service_date,
    );
    record_change(
        &mut changes,
        "depreciation_start_date",
        &before.depreciation_start_date,
        &depreciation_start_date,
    );
    record_change(
        &mut changes,
        "asset_account_id",
        &before.asset_account_id,
        &asset_account_id,
    );
    record_change(
        &mut changes,
        "accum_depr_account_id",
        &before.accum_depr_account_id,
        &accum_depr_account_id,
    );
    record_change(
        &mut changes,
        "expense_account_id",
        &before.expense_account_id,
        &expense_account_id,
    );
    record_change(
        &mut changes,
        "gain_loss_account_id",
        &before.gain_loss_account_id,
        &gain_loss_account_id,
    );
    record_change(
        &mut changes,
        "opening_accum_depreciation_minor",
        &before.opening_accum_depreciation_minor,
        &opening_accum_depreciation_minor,
    );
    record_change(&mut changes, "opening_date", &before.opening_date, &opening_date);
    record_change(&mut changes, "serial_number", &before.serial_number, &serial_number);
    record_change(&mut changes, "location", &before.location, &location);
    record_change(&mut changes, "assigned_to", &before.assigned_to, &assigned_to);
    record_change(
        &mut changes,
        "vendor_contact_id",
        &before.vendor_contact_id,
        &vendor_contact_id,
    );
    record_change(&mut changes, "warranty_start", &before.warranty_start, &warranty_start);
    record_change(&mut changes, "warranty_end", &before.warranty_end, &warranty_end);
    record_change(
        &mut changes,
        "insurance_policy_number",
        &before.insurance_policy_number,
        &insurance_policy_number,
    );
    record_change(&mut changes, "loan_id", &before.loan_id, &loan_id);
    record_change(
        &mut changes,
        "parent_asset_id",
        &before.parent_asset_id,
        &parent_asset_id,
    );
    record_change(
        &mut changes,
        "purchase_bill_id",
        &before.purchase_bill_id,
        &purchase_bill_id,
    );

    if changes.is_empty() {
        return Err(CommandError::NoChange("fixed_asset.update"));
    }

    domain::validate_draft(&DraftAssetInput {
        asset_number: Some(&asset_number),
        name: &name,
        description: description.as_deref(),
        category,
        acquisition_source,
        cost_minor,
        salvage_value_minor,
        life_months,
        depreciation_method,
        opening_accum_depreciation_minor,
        opening_date,
        serial_number: serial_number.as_deref(),
        location: location.as_deref(),
        assigned_to: assigned_to.as_deref(),
        warranty_start,
        warranty_end,
        insurance_policy_number: insurance_policy_number.as_deref(),
    })
    .map_err(fa_err)?;

    validate_company_accounts(
        cx,
        asset_account_id,
        accum_depr_account_id,
        expense_account_id,
        gain_loss_account_id,
    )
    .await?;
    validate_connectors(cx, Some(before.id), vendor_contact_id, loan_id, parent_asset_id).await?;
    ensure_purchase_bill(cx, purchase_bill_id).await?;

    let updated = store_fa::update_draft(
        &mut cx.tx,
        before.id,
        NewFixedAsset {
            asset_number: &asset_number,
            name: &name,
            description: description.as_deref(),
            category,
            acquisition_source,
            cost_minor,
            salvage_value_minor,
            life_months,
            depreciation_method,
            placed_in_service_date,
            depreciation_start_date,
            asset_account_id,
            accum_depr_account_id,
            expense_account_id,
            gain_loss_account_id,
            opening_accum_depreciation_minor,
            opening_date,
            serial_number: serial_number.as_deref(),
            location: location.as_deref(),
            assigned_to: assigned_to.as_deref(),
            vendor_contact_id,
            warranty_start,
            warranty_end,
            insurance_policy_number: insurance_policy_number.as_deref(),
            loan_id,
            parent_asset_id,
            purchase_bill_id,
        },
        cx.now,
    )
    .await
    .map_err(map_write_err)?
    .ok_or(CommandError::NotFound("fixed_asset"))?;

    cx.emit(
        "fixed_asset.updated",
        Some(updated.id),
        json!({
            "fixed_asset_id": updated.id,
            "changes": changes,
        }),
    )
    .await?;

    let child_counts = store_fa::child_counts_for_assets(&mut cx.tx, &[updated.id]).await?;
    let econ = economics_for(&updated, &[], cx.now.date_naive())?;
    Ok(json!({
        "fixed_asset": serialize_detail(&updated, &econ, child_counts.get(&updated.id).copied().unwrap_or(0)),
    }))
}

async fn update_active_operational(
    cx: &mut Cx<'_>,
    before: &FixedAssetRow,
    input: UpdateInput,
) -> Result<Value, CommandError> {
    let locked = input.locked_fields_provided();
    if !locked.is_empty() {
        let mut extra = Map::new();
        extra.insert("locked_fields".into(), json!(locked));
        return Err(CommandError::conflict_with(
            "asset_locked",
            "Only operational fields can be updated on active assets",
            extra,
        ));
    }

    let description = match input.description {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.description.clone(),
    };
    let serial_number = match input.serial_number {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.serial_number.clone(),
    };
    let location = match input.location {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.location.clone(),
    };
    let assigned_to = match input.assigned_to {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.assigned_to.clone(),
    };
    let vendor_contact_id = input.vendor_contact_id.unwrap_or(before.vendor_contact_id);
    let warranty_start = input.warranty_start.unwrap_or(before.warranty_start);
    let warranty_end = input.warranty_end.unwrap_or(before.warranty_end);
    let insurance_policy_number = match input.insurance_policy_number {
        Some(v) => normalize_optional_text(v.as_deref()),
        None => before.insurance_policy_number.clone(),
    };

    let mut changes = Map::new();
    record_change(&mut changes, "description", &before.description, &description);
    record_change(&mut changes, "serial_number", &before.serial_number, &serial_number);
    record_change(&mut changes, "location", &before.location, &location);
    record_change(&mut changes, "assigned_to", &before.assigned_to, &assigned_to);
    record_change(
        &mut changes,
        "vendor_contact_id",
        &before.vendor_contact_id,
        &vendor_contact_id,
    );
    record_change(&mut changes, "warranty_start", &before.warranty_start, &warranty_start);
    record_change(&mut changes, "warranty_end", &before.warranty_end, &warranty_end);
    record_change(
        &mut changes,
        "insurance_policy_number",
        &before.insurance_policy_number,
        &insurance_policy_number,
    );

    if changes.is_empty() {
        return Err(CommandError::NoChange("fixed_asset.update"));
    }

    domain::validate_operational_metadata(&OperationalMetadataInput {
        description: description.as_deref(),
        serial_number: serial_number.as_deref(),
        location: location.as_deref(),
        assigned_to: assigned_to.as_deref(),
        warranty_start,
        warranty_end,
        insurance_policy_number: insurance_policy_number.as_deref(),
    })
    .map_err(fa_err)?;

    contact::ensure_active_contacts(cx, vendor_contact_id).await?;

    let updated = store_fa::update_operational(
        &mut cx.tx,
        before.id,
        UpdateOperationalMetadata {
            description: description.as_deref(),
            serial_number: serial_number.as_deref(),
            location: location.as_deref(),
            assigned_to: assigned_to.as_deref(),
            vendor_contact_id,
            warranty_start,
            warranty_end,
            insurance_policy_number: insurance_policy_number.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(map_write_err)?
    .ok_or(CommandError::NotFound("fixed_asset"))?;

    cx.emit(
        "fixed_asset.updated",
        Some(updated.id),
        json!({
            "fixed_asset_id": updated.id,
            "changes": changes,
            "operational_only": true,
        }),
    )
    .await?;

    let deps = store_fa::list_depreciations(&mut cx.tx, updated.id).await?;
    let child_counts = store_fa::child_counts_for_assets(&mut cx.tx, &[updated.id]).await?;
    let econ = economics_for(&updated, &deps, cx.now.date_naive())?;
    Ok(json!({
        "fixed_asset": serialize_detail(&updated, &econ, child_counts.get(&updated.id).copied().unwrap_or(0)),
    }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_fa::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset"))?;

    if before.status != AssetStatus::Draft {
        return Err(CommandError::refused(
            "asset_not_draft",
            format!("only draft assets can be deleted (current status: {})", before.status),
        ));
    }

    let deleted = store_fa::delete_draft(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(map_write_err)?;
    if !deleted {
        return Err(CommandError::refused(
            "asset_not_draft",
            "fixed asset is no longer a draft",
        ));
    }

    cx.emit(
        "fixed_asset.deleted",
        Some(before.id),
        json!({
            "fixed_asset_id": before.id,
            "asset_number": before.asset_number,
            "name": before.name,
        }),
    )
    .await?;

    Ok(json!({ "deleted": true, "id": before.id }))
}

async fn activate(cx: &mut Cx<'_>, input: ActivateInput) -> Result<Value, CommandError> {
    let before = store_fa::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset"))?;

    let has_depreciations = store_fa::has_depreciations(&mut cx.tx, before.id).await?;

    let accounts_by_id = validate_company_accounts(
        cx,
        before.asset_account_id,
        before.accum_depr_account_id,
        before.expense_account_id,
        before.gain_loss_account_id,
    )
    .await?;

    // Check optional payment_account_id when provided (cash flow).
    if let Some(pay_id) = input.payment_account_id {
        let pay_acct = accounts::get_by_id(&mut cx.tx, pay_id).await?.ok_or_else(|| {
            CommandError::refused(
                "account_not_found",
                format!("payment_account_id account {pay_id} not found in this company"),
            )
        })?;
        if !pay_acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!(
                    "payment_account_id account {} ({}) is inactive",
                    pay_acct.number, pay_acct.name
                ),
            ));
        }
    }

    // Load linked loan when loan_financed (or present).
    let linked_loan = match before.loan_id {
        Some(lid) => {
            let l = store_loans::get(&mut cx.tx, lid).await?.ok_or_else(|| {
                CommandError::refused("loan_not_found", format!("loan {lid} not found in this company"))
            })?;
            Some(l)
        }
        None => None,
    };

    let asset_acct = accounts_by_id
        .get(&before.asset_account_id)
        .ok_or_else(|| CommandError::refused("account_not_found", "asset_account_id not found"))?;
    let accum_acct = before.accum_depr_account_id.and_then(|id| accounts_by_id.get(&id));
    let expense_acct = before.expense_account_id.and_then(|id| accounts_by_id.get(&id));

    domain::validate_activation(&ActivationCheckInput {
        status: before.status,
        category: before.category,
        acquisition_source: before.acquisition_source,
        cost_minor: before.cost_minor,
        salvage_value_minor: before.salvage_value_minor,
        life_months: before.life_months,
        depreciation_method: before.depreciation_method,
        placed_in_service_date: before.placed_in_service_date,
        opening_accum_depreciation_minor: before.opening_accum_depreciation_minor,
        opening_date: before.opening_date,
        already_capitalized: before.in_service_journal_entry_id.is_some(),
        has_existing_depreciations: has_depreciations,
        asset_account_id: before.asset_account_id,
        asset_account_sub_type: asset_acct.sub_type,
        accum_depr_account_present: before.accum_depr_account_id.is_some(),
        accum_depr_account_sub_type: accum_acct.and_then(|a| a.sub_type),
        expense_account_present: before.expense_account_id.is_some(),
        expense_account_type: expense_acct.map(|a| a.account_type),
        payment_account_id: input.payment_account_id,
        loan_id: before.loan_id,
        loan_direction: linked_loan.as_ref().map(|l| l.direction),
    })
    .map_err(fa_err)?;

    let loan_liability_account_id = match (&before.acquisition_source, &linked_loan) {
        (AcquisitionSource::LoanFinanced, Some(l)) => {
            let liab = accounts::get_by_id(&mut cx.tx, l.liability_account_id)
                .await?
                .ok_or_else(|| {
                    CommandError::refused(
                        "account_not_found",
                        format!("loan liability account {} not found", l.liability_account_id),
                    )
                })?;
            if !liab.active {
                return Err(CommandError::refused(
                    "account_inactive",
                    format!("loan liability account {} ({}) is inactive", liab.number, liab.name),
                ));
            }
            Some(liab.id)
        }
        _ => None,
    };

    let opening_equity_account_id = if before.acquisition_source == AcquisitionSource::OpeningBalance {
        let plug = domain::opening_balance_equity_plug(before.cost_minor, before.opening_accum_depreciation_minor);
        if plug.is_positive() {
            Some(ledger_cmd::resolve_opening_equity_account(cx).await?.id)
        } else {
            None
        }
    } else {
        None
    };

    let cap_lines = domain::build_capitalization_lines(&CapitalizationInput {
        asset_name: &before.name,
        acquisition_source: before.acquisition_source,
        cost_minor: before.cost_minor,
        asset_account_id: before.asset_account_id,
        accum_depr_account_id: before.accum_depr_account_id,
        payment_account_id: input.payment_account_id,
        loan_name: linked_loan.as_ref().map(|l| l.name.as_str()),
        loan_liability_account_id,
        opening_accum_depreciation_minor: before.opening_accum_depreciation_minor,
        opening_equity_account_id,
    })
    .map_err(fa_err)?;

    let entry_date = match before.acquisition_source {
        AcquisitionSource::OpeningBalance => before
            .opening_date
            .ok_or_else(|| CommandError::refused("opening_date_required", "opening_date is required"))?,
        _ => before.placed_in_service_date.ok_or_else(|| {
            CommandError::refused("placed_in_service_date_required", "placed_in_service_date is required")
        })?,
    };

    let ensured = periods::ensure_open_period_for(&mut cx.tx, cx.company_id, entry_date, cx.now)
        .await
        .map_err(map_period_err)?;
    if ensured.created {
        cx.emit(
            "period.created",
            Some(ensured.period.id),
            json!({
                "name": ensured.period.name,
                "start_date": ensured.period.start_date,
                "end_date": ensured.period.end_date,
                "auto_created": true,
            }),
        )
        .await?;
    }
    let period = periods::get_for_update(&mut cx.tx, ensured.period.id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

    let store_lines: Vec<NewJournalLine<'_>> = cap_lines
        .iter()
        .enumerate()
        .map(|(idx, l)| NewJournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.as_deref(),
            contact_id: None,
            position: (idx as i32) + 1,
        })
        .collect();

    let memo = format!("Fixed asset capitalization: {} ({})", before.name, before.asset_number);
    let draft = store_journal::create(
        &mut cx.tx,
        cx.company_id,
        NewJournalEntry {
            period_id: period.id,
            entry_date,
            memo: Some(&memo),
            entry_type: EntryType::Standard,
            source: EntrySource::Manual,
            kind: EntryKind::Normal,
            contact_id: before.vendor_contact_id,
            csv_upload_id: None,
            created_by: actor_person_id(cx.actor),
        },
        &store_lines,
        cx.now,
    )
    .await?;

    let (posted_je, totals) = journal_cmd::validate_and_post_draft(cx, &draft, &period).await?;
    let posted_lines = store_journal::list_lines(&mut cx.tx, posted_je.id).await?;

    let (depr_start, depr_end) = if domain::is_depreciable(before.category, before.depreciation_method) {
        let start = domain::resolve_depreciation_start_date(
            before.acquisition_source,
            before.depreciation_start_date,
            before.opening_date,
            before.placed_in_service_date,
        );
        let sched = domain::build_depreciation_schedule(&domain::ScheduleInput {
            cost_minor: before.cost_minor,
            salvage_value_minor: before.salvage_value_minor,
            life_months: before.life_months,
            category: before.category,
            depreciation_method: before.depreciation_method,
            depreciation_start_date: start,
            opening_accum_depreciation_minor: before.opening_accum_depreciation_minor,
        })
        .map_err(fa_err)?;
        let end = sched.last().map(|p| p.depreciation_date).or(start);
        (start, end)
    } else {
        (None, None)
    };

    let activated = store_fa::activate(
        &mut cx.tx,
        before.id,
        ActivateFixedAsset {
            in_service_journal_entry_id: posted_je.id,
            depreciation_start_date: depr_start,
            depreciation_end_date: depr_end,
        },
        cx.now,
    )
    .await
    .map_err(map_write_err)?
    .ok_or_else(|| CommandError::refused("asset_not_draft", "fixed asset is no longer a draft"))?;

    cx.emit(
        "journal.posted",
        Some(posted_je.id),
        json!({
            "journal_entry_id": posted_je.id,
            "period_id": posted_je.period_id,
            "entry_date": posted_je.entry_date,
            "memo": posted_je.memo,
            "entry_type": posted_je.entry_type,
            "source": posted_je.source,
            "kind": posted_je.kind,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
            "fixed_asset_id": activated.id,
        }),
    )
    .await?;

    cx.emit(
        "fixed_asset.activated",
        Some(activated.id),
        json!({
            "fixed_asset_id": activated.id,
            "asset_number": activated.asset_number,
            "acquisition_source": activated.acquisition_source,
            "in_service_journal_entry_id": posted_je.id,
            "activated_at": activated.activated_at,
            "depreciation_start_date": activated.depreciation_start_date,
            "depreciation_end_date": activated.depreciation_end_date,
        }),
    )
    .await?;

    let child_counts = store_fa::child_counts_for_assets(&mut cx.tx, &[activated.id]).await?;
    let econ = economics_for(&activated, &[], cx.now.date_naive())?;
    let sched = domain::build_depreciation_schedule(&activated.schedule_input()).map_err(fa_err)?;

    Ok(json!({
        "fixed_asset": serialize_detail(&activated, &econ, child_counts.get(&activated.id).copied().unwrap_or(0)),
        "capitalization_entry": serialize_journal_entry(&posted_je, &posted_lines),
        "schedule": serialize_schedule(&sched, &[], activated.disposal_date),
    }))
}

#[derive(Serialize)]
struct PostedDepreciationItem {
    fixed_asset_id: Uuid,
    asset_number: String,
    period_number: i32,
    depreciation_date: NaiveDate,
    amount_minor: Cents,
    journal_entry_id: Uuid,
    depreciation_id: Uuid,
    posted_at: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
struct PostDepreciationError {
    fixed_asset_id: Uuid,
    code: &'static str,
    message: String,
}

struct AssetDepreciationOutcome {
    posted: Vec<PostedDepreciationItem>,
    already_posted_count: usize,
}

async fn post_depreciation_for_asset(
    cx: &mut Cx<'_>,
    asset_id: Uuid,
    through_date: NaiveDate,
) -> Result<AssetDepreciationOutcome, CommandError> {
    let asset = store_fa::get_for_update(&mut cx.tx, asset_id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset"))?;

    if asset.status != AssetStatus::Active {
        return Err(CommandError::refused(
            "asset_not_active",
            format!(
                "only active fixed assets can post depreciation (current status: {})",
                asset.status
            ),
        ));
    }

    if !domain::is_depreciable(asset.category, asset.depreciation_method) {
        return Err(CommandError::refused(
            "asset_not_depreciable",
            "fixed asset is not depreciable",
        ));
    }

    let accum_acct_id = asset.accum_depr_account_id.ok_or_else(|| {
        CommandError::refused(
            "accum_depr_account_required",
            "accum_depr_account_id is required to post depreciation",
        )
    })?;
    let expense_acct_id = asset.expense_account_id.ok_or_else(|| {
        CommandError::refused(
            "expense_account_required",
            "expense_account_id is required to post depreciation",
        )
    })?;

    let schedule = domain::build_depreciation_schedule(&asset.schedule_input()).map_err(fa_err)?;
    let existing = store_fa::list_depreciations(&mut cx.tx, asset.id).await?;
    let existing_periods: HashSet<i32> = existing.iter().map(|d| d.period_number).collect();
    let existing_dates: HashSet<NaiveDate> = existing.iter().map(|d| d.depreciation_date).collect();

    let total_periods = schedule.len();
    let mut posted = Vec::new();
    let mut already_posted_count = 0usize;

    for item in domain::due_depreciation_periods(&schedule, through_date, asset.disposal_date) {
        if existing_periods.contains(&item.period_number) || existing_dates.contains(&item.depreciation_date) {
            already_posted_count += 1;
            continue;
        }

        let ensured = periods::ensure_open_period_for(&mut cx.tx, cx.company_id, item.depreciation_date, cx.now)
            .await
            .map_err(map_period_err)?;
        if ensured.created {
            cx.emit(
                "period.created",
                Some(ensured.period.id),
                json!({
                    "name": ensured.period.name,
                    "start_date": ensured.period.start_date,
                    "end_date": ensured.period.end_date,
                    "auto_created": true,
                }),
            )
            .await?;
        }
        let period = periods::get_for_update(&mut cx.tx, ensured.period.id)
            .await?
            .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

        let memo = format!(
            "Depreciation ({}/{}) for {} ({})",
            item.period_number, total_periods, asset.name, asset.asset_number
        );
        let lines = [
            NewJournalLine {
                account_id: expense_acct_id,
                side: Side::Debit,
                amount: item.amount_minor,
                memo: Some("Depreciation expense"),
                contact_id: None,
                position: 1,
            },
            NewJournalLine {
                account_id: accum_acct_id,
                side: Side::Credit,
                amount: item.amount_minor,
                memo: Some("Accumulated depreciation"),
                contact_id: None,
                position: 2,
            },
        ];

        let draft = store_journal::create(
            &mut cx.tx,
            cx.company_id,
            NewJournalEntry {
                period_id: period.id,
                entry_date: item.depreciation_date,
                memo: Some(&memo),
                entry_type: EntryType::Standard,
                source: EntrySource::Rule,
                kind: EntryKind::Normal,
                contact_id: None,
                csv_upload_id: None,
                created_by: actor_person_id(cx.actor),
            },
            &lines,
            cx.now,
        )
        .await?;

        let (posted_je, totals) = journal_cmd::validate_and_post_draft(cx, &draft, &period).await?;
        let dep_row = store_fa::record_depreciation(
            &mut cx.tx,
            cx.company_id,
            asset.id,
            item.period_number,
            item.depreciation_date,
            item.amount_minor,
            posted_je.id,
            cx.now,
        )
        .await?;

        cx.emit(
            "journal.posted",
            Some(posted_je.id),
            json!({
                "journal_entry_id": posted_je.id,
                "period_id": posted_je.period_id,
                "entry_date": posted_je.entry_date,
                "memo": posted_je.memo,
                "entry_type": posted_je.entry_type,
                "source": posted_je.source,
                "kind": posted_je.kind,
                "total_debits": totals.debits,
                "total_credits": totals.credits,
                "fixed_asset_id": asset.id,
                "period_number": item.period_number,
            }),
        )
        .await?;

        cx.emit(
            "fixed_asset.depreciation_posted",
            Some(asset.id),
            json!({
                "fixed_asset_id": asset.id,
                "asset_number": asset.asset_number,
                "depreciation_id": dep_row.id,
                "journal_entry_id": posted_je.id,
                "period_number": item.period_number,
                "depreciation_date": item.depreciation_date,
                "amount_minor": item.amount_minor,
            }),
        )
        .await?;

        posted.push(PostedDepreciationItem {
            fixed_asset_id: asset.id,
            asset_number: asset.asset_number.clone(),
            period_number: item.period_number,
            depreciation_date: item.depreciation_date,
            amount_minor: item.amount_minor,
            journal_entry_id: posted_je.id,
            depreciation_id: dep_row.id,
            posted_at: posted_je.posted_at,
        });
    }

    Ok(AssetDepreciationOutcome {
        posted,
        already_posted_count,
    })
}

async fn post_depreciation(cx: &mut Cx<'_>, input: PostDepreciationInput) -> Result<Value, CommandError> {
    let through_date = input.through_date.unwrap_or_else(|| cx.now.date_naive());

    if let Some(asset_id) = input.id {
        let outcome = post_depreciation_for_asset(cx, asset_id, through_date).await?;
        if outcome.posted.is_empty() {
            return Err(CommandError::NoChange("fixed_asset.post_depreciation"));
        }

        let refreshed = store_fa::get(&mut cx.tx, asset_id)
            .await?
            .ok_or(CommandError::NotFound("fixed_asset"))?;
        let deps = store_fa::list_depreciations(&mut cx.tx, asset_id).await?;
        let child_counts = store_fa::child_counts_for_assets(&mut cx.tx, &[asset_id]).await?;
        let econ = economics_for(&refreshed, &deps, through_date)?;

        return Ok(json!({
            "through_date": through_date,
            "posted": outcome.posted,
            "already_posted_count": outcome.already_posted_count,
            "fixed_asset": serialize_detail(&refreshed, &econ, child_counts.get(&asset_id).copied().unwrap_or(0)),
        }));
    }

    // Batch mode: post due depreciation across all active depreciable assets.
    let asset_ids = store_fa::list_active_depreciable_ids(&mut cx.tx).await?;
    let mut posted: Vec<PostedDepreciationItem> = Vec::new();
    let mut already_posted_count = 0usize;
    let mut errors: Vec<PostDepreciationError> = Vec::new();

    for asset_id in asset_ids {
        let res = cx
            .in_savepoint("fa_post_depr_item", move |cx| {
                Box::pin(post_depreciation_for_asset(cx, asset_id, through_date))
            })
            .await;

        match res {
            Ok(outcome) => {
                posted.extend(outcome.posted);
                already_posted_count += outcome.already_posted_count;
            }
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(rule_err) => {
                errors.push(PostDepreciationError {
                    fixed_asset_id: asset_id,
                    code: rule_err.code(),
                    message: rule_err.to_string(),
                });
            }
        }
    }

    if posted.is_empty() && errors.is_empty() {
        return Err(CommandError::NoChange("fixed_asset.post_depreciation"));
    }

    if posted.is_empty() && !errors.is_empty() {
        cx.emit(
            "fixed_asset.depreciation_post_failed",
            Some(cx.company_id),
            json!({
                "through_date": through_date,
                "error_count": errors.len(),
                "errors": errors,
            }),
        )
        .await?;
    }

    Ok(json!({
        "through_date": through_date,
        "posted": posted,
        "already_posted_count": already_posted_count,
        "errors": errors,
    }))
}

fn serialize_event(event: &AssetEventRow) -> Value {
    json!({
        "id": event.id,
        "fixed_asset_id": event.fixed_asset_id,
        "event_type": event.event_type,
        "event_date": event.event_date,
        "cost_minor": event.cost_minor,
        "vendor_contact_id": event.vendor_contact_id,
        "journal_entry_id": event.journal_entry_id,
        "location": event.location,
        "notes": event.notes,
        "created_at": event.created_at,
        "updated_at": event.updated_at,
    })
}

async fn load_active_account(cx: &mut Cx<'_>, field: &str, account_id: Uuid) -> Result<Account, CommandError> {
    let acct = accounts::get_by_id(&mut cx.tx, account_id).await?.ok_or_else(|| {
        CommandError::refused(
            "account_not_found",
            format!("{field} account {account_id} not found in this company"),
        )
    })?;
    if !acct.active {
        return Err(CommandError::refused(
            "account_inactive",
            format!("{field} account {} ({}) is inactive", acct.number, acct.name),
        ));
    }
    Ok(acct)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisposeInput {
    id: Uuid,
    disposal_date: NaiveDate,
    disposal_method: DisposalMethod,
    #[serde(default)]
    disposal_proceeds_minor: Cents,
    proceeds_account_id: Option<Uuid>,
    gain_loss_account_id: Option<Uuid>,
    notes: Option<String>,
}

async fn dispose(cx: &mut Cx<'_>, input: DisposeInput) -> Result<Value, CommandError> {
    let asset = store_fa::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset"))?;

    let deps = store_fa::list_depreciations(&mut cx.tx, asset.id).await?;
    let opening_accum = asset.opening_accum_depreciation_minor.unwrap_or(Cents::ZERO);
    let posted_accum = opening_accum + store_fa::active_posted_depreciation_total(&deps);
    let latest_posted_depreciation_date = deps
        .iter()
        .filter(|d| d.is_active_posted())
        .map(|d| d.depreciation_date)
        .max();

    // Resolve gain/loss account: explicit -> asset's -> company setting (all company-scoped).
    let resolved_gain_loss_id = if let Some(explicit_id) = input.gain_loss_account_id {
        Some(load_active_account(cx, "gain_loss_account_id", explicit_id).await?.id)
    } else if let Some(asset_gl_id) = asset.gain_loss_account_id {
        Some(load_active_account(cx, "gain_loss_account_id", asset_gl_id).await?.id)
    } else {
        let company_settings = store_settings::get_or_default(&mut cx.tx, cx.company_id).await?;
        match company_settings.default_gain_loss_account_id {
            Some(default_id) => Some(
                load_active_account(cx, "default_gain_loss_account_id", default_id)
                    .await?
                    .id,
            ),
            None => None,
        }
    };

    let proceeds_acct = match input.proceeds_account_id {
        Some(pid) => Some(load_active_account(cx, "proceeds_account_id", pid).await?),
        None => None,
    };

    load_active_account(cx, "asset_account_id", asset.asset_account_id).await?;
    if posted_accum.is_positive()
        && let Some(accum_id) = asset.accum_depr_account_id
    {
        load_active_account(cx, "accum_depr_account_id", accum_id).await?;
    }

    let custom_notes = normalize_optional_text(input.notes.as_deref());

    domain::validate_disposal(&DisposalCheckInput {
        status: asset.status,
        already_disposed: asset.disposal_journal_entry_id.is_some(),
        placed_in_service_date: asset.placed_in_service_date,
        latest_posted_depreciation_date,
        disposal_date: input.disposal_date,
        cost_minor: asset.cost_minor,
        posted_accum_depreciation_minor: posted_accum,
        disposal_proceeds_minor: input.disposal_proceeds_minor,
        asset_account_id: asset.asset_account_id,
        accum_depr_account_id: asset.accum_depr_account_id,
        gain_loss_account_id: resolved_gain_loss_id,
        proceeds_account_id: proceeds_acct.as_ref().map(|a| a.id),
        proceeds_account_type: proceeds_acct.as_ref().map(|a| a.account_type),
        proceeds_account_sub_type: proceeds_acct.as_ref().and_then(|a| a.sub_type),
        notes: custom_notes.as_deref(),
    })
    .map_err(fa_err)?;

    let gain_loss_account_id = resolved_gain_loss_id.expect("validated present");
    let effective_proceeds_account_id = if input.disposal_proceeds_minor.is_positive() {
        proceeds_acct.as_ref().map(|a| a.id)
    } else {
        None
    };

    let built = domain::build_disposal_lines(&DisposalLinesInput {
        cost_minor: asset.cost_minor,
        posted_accum_depreciation_minor: posted_accum,
        disposal_proceeds_minor: input.disposal_proceeds_minor,
        asset_account_id: asset.asset_account_id,
        accum_depr_account_id: asset.accum_depr_account_id,
        gain_loss_account_id,
        proceeds_account_id: effective_proceeds_account_id,
    })
    .map_err(fa_err)?;

    let period = period_cmd::find_or_create_open_period_for_date(cx, input.disposal_date).await?;

    let store_lines: Vec<NewJournalLine<'_>> = built
        .lines
        .iter()
        .enumerate()
        .map(|(idx, l)| NewJournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.as_deref(),
            contact_id: None,
            position: (idx as i32) + 1,
        })
        .collect();

    let memo = format!("Disposal of fixed asset: {} ({})", asset.name, asset.asset_number);
    let draft = store_journal::create(
        &mut cx.tx,
        cx.company_id,
        NewJournalEntry {
            period_id: period.id,
            entry_date: input.disposal_date,
            memo: Some(&memo),
            entry_type: EntryType::Standard,
            source: EntrySource::Manual,
            kind: EntryKind::Normal,
            contact_id: None,
            csv_upload_id: None,
            created_by: actor_person_id(cx.actor),
        },
        &store_lines,
        cx.now,
    )
    .await?;

    let (posted_je, totals) = journal_cmd::validate_and_post_draft(cx, &draft, &period).await?;
    let posted_lines = store_journal::list_lines(&mut cx.tx, posted_je.id).await?;

    let disposed = store_fa::dispose(
        &mut cx.tx,
        asset.id,
        DisposeFixedAsset {
            disposal_date: input.disposal_date,
            disposal_method: input.disposal_method,
            disposal_proceeds_minor: input.disposal_proceeds_minor,
            disposal_journal_entry_id: posted_je.id,
        },
        cx.now,
    )
    .await
    .map_err(map_write_err)?
    .ok_or_else(|| CommandError::refused("asset_not_active", "fixed asset is no longer active"))?;

    let event_notes = custom_notes.unwrap_or_else(|| format!("Asset disposed via {}", input.disposal_method.as_str()));
    let disposal_event = store_fa::create_event(
        &mut cx.tx,
        cx.company_id,
        NewAssetEvent {
            fixed_asset_id: disposed.id,
            event_type: AssetEventType::Disposal,
            event_date: input.disposal_date,
            cost_minor: None,
            vendor_contact_id: None,
            journal_entry_id: Some(posted_je.id),
            location: None,
            notes: Some(&event_notes),
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "journal.posted",
        Some(posted_je.id),
        json!({
            "journal_entry_id": posted_je.id,
            "period_id": posted_je.period_id,
            "entry_date": posted_je.entry_date,
            "memo": posted_je.memo,
            "entry_type": posted_je.entry_type,
            "source": posted_je.source,
            "kind": posted_je.kind,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
            "fixed_asset_id": disposed.id,
        }),
    )
    .await?;

    cx.emit(
        "fixed_asset.disposed",
        Some(disposed.id),
        json!({
            "fixed_asset_id": disposed.id,
            "asset_number": disposed.asset_number,
            "disposal_date": disposed.disposal_date,
            "disposal_method": disposed.disposal_method,
            "disposal_proceeds_minor": disposed.disposal_proceeds_minor,
            "net_book_value_minor": built.net_book_value_minor,
            "gain_loss_minor": built.gain_loss_minor,
            "disposal_journal_entry_id": posted_je.id,
            "disposal_event_id": disposal_event.id,
        }),
    )
    .await?;

    let child_counts = store_fa::child_counts_for_assets(&mut cx.tx, &[disposed.id]).await?;
    let econ = economics_for(&disposed, &deps, input.disposal_date)?;

    Ok(json!({
        "fixed_asset": serialize_detail(&disposed, &econ, child_counts.get(&disposed.id).copied().unwrap_or(0)),
        "disposal_entry": serialize_journal_entry(&posted_je, &posted_lines),
        "disposal_event": serialize_event(&disposal_event),
        "summary": {
            "cost_minor": asset.cost_minor,
            "posted_accum_depreciation_minor": posted_accum,
            "net_book_value_minor": built.net_book_value_minor,
            "disposal_proceeds_minor": input.disposal_proceeds_minor,
            "gain_loss_minor": built.gain_loss_minor,
            "gain_loss_account_id": gain_loss_account_id,
            "proceeds_account_id": effective_proceeds_account_id,
        },
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddEventInput {
    fixed_asset_id: Uuid,
    event_type: AssetEventType,
    event_date: NaiveDate,
    cost_minor: Option<Cents>,
    vendor_contact_id: Option<Uuid>,
    location: Option<String>,
    notes: Option<String>,
}

async fn add_event(cx: &mut Cx<'_>, input: AddEventInput) -> Result<Value, CommandError> {
    let asset = store_fa::get(&mut cx.tx, input.fixed_asset_id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset"))?;

    let location = normalize_optional_text(input.location.as_deref());
    let notes = normalize_optional_text(input.notes.as_deref());

    domain::validate_asset_event(&AssetEventInput {
        cost_minor: input.cost_minor,
        location: location.as_deref(),
        notes: notes.as_deref(),
    })
    .map_err(fa_err)?;

    contact::ensure_active_contacts(cx, input.vendor_contact_id).await?;

    let created = store_fa::create_event(
        &mut cx.tx,
        cx.company_id,
        NewAssetEvent {
            fixed_asset_id: asset.id,
            event_type: input.event_type,
            event_date: input.event_date,
            cost_minor: input.cost_minor,
            vendor_contact_id: input.vendor_contact_id,
            journal_entry_id: None,
            location: location.as_deref(),
            notes: notes.as_deref(),
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "fixed_asset.event_added",
        Some(created.id),
        json!({
            "event_id": created.id,
            "fixed_asset_id": created.fixed_asset_id,
            "event_type": created.event_type,
            "event_date": created.event_date,
            "cost_minor": created.cost_minor,
            "vendor_contact_id": created.vendor_contact_id,
        }),
    )
    .await?;

    Ok(json!({ "asset_event": serialize_event(&created) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListEventsInput {
    fixed_asset_id: Uuid,
    event_type: Option<AssetEventType>,
}

async fn list_events(cx: &mut Cx<'_>, input: ListEventsInput) -> Result<Value, CommandError> {
    if store_fa::get(&mut cx.tx, input.fixed_asset_id).await?.is_none() {
        return Err(CommandError::NotFound("fixed_asset"));
    }
    let events = store_fa::list_events(&mut cx.tx, input.fixed_asset_id, input.event_type).await?;
    Ok(json!({
        "asset_events": events.iter().map(serialize_event).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordEventCostInput {
    fixed_asset_id: Uuid,
    event_id: Uuid,
    expense_account_id: Uuid,
    cash_account_id: Uuid,
}

async fn record_event_cost(cx: &mut Cx<'_>, input: RecordEventCostInput) -> Result<Value, CommandError> {
    let asset = store_fa::get(&mut cx.tx, input.fixed_asset_id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset"))?;

    let event = store_fa::get_event_for_update(&mut cx.tx, asset.id, input.event_id)
        .await?
        .ok_or(CommandError::NotFound("fixed_asset_event"))?;

    let expense_acct = load_active_account(cx, "expense_account_id", input.expense_account_id).await?;
    let cash_acct = load_active_account(cx, "cash_account_id", input.cash_account_id).await?;

    let cost = domain::validate_event_cost_recording(&EventCostCheckInput {
        already_recorded: event.journal_entry_id.is_some(),
        cost_minor: event.cost_minor,
        expense_account_type: expense_acct.account_type,
        cash_account_type: cash_acct.account_type,
        cash_account_sub_type: cash_acct.sub_type,
    })
    .map_err(fa_err)?;

    let domain_lines =
        domain::build_event_cost_lines(event.event_type, cost, expense_acct.id, cash_acct.id).map_err(fa_err)?;

    let period = period_cmd::find_or_create_open_period_for_date(cx, event.event_date).await?;

    let store_lines: Vec<NewJournalLine<'_>> = domain_lines
        .iter()
        .enumerate()
        .map(|(idx, l)| NewJournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.as_deref(),
            contact_id: None,
            position: (idx as i32) + 1,
        })
        .collect();

    let memo = format!(
        "{} — {} ({})",
        event.event_type.display_label(),
        asset.name,
        asset.asset_number
    );
    let draft = store_journal::create(
        &mut cx.tx,
        cx.company_id,
        NewJournalEntry {
            period_id: period.id,
            entry_date: event.event_date,
            memo: Some(&memo),
            entry_type: EntryType::Standard,
            source: EntrySource::Manual,
            kind: EntryKind::Normal,
            contact_id: event.vendor_contact_id,
            csv_upload_id: None,
            created_by: actor_person_id(cx.actor),
        },
        &store_lines,
        cx.now,
    )
    .await?;

    let updated_event = store_fa::link_event_journal_entry(&mut cx.tx, event.id, draft.id, cx.now)
        .await?
        .ok_or_else(|| CommandError::refused("cost_already_recorded", "event cost has already been recorded"))?;
    let draft_lines = store_journal::list_lines(&mut cx.tx, draft.id).await?;

    cx.emit(
        "journal.created",
        Some(draft.id),
        json!({
            "journal_entry_id": draft.id,
            "period_id": draft.period_id,
            "entry_date": draft.entry_date,
            "memo": draft.memo,
            "entry_type": draft.entry_type,
            "source": draft.source,
            "kind": draft.kind,
            "total_debits": cost,
            "total_credits": cost,
            "line_count": store_lines.len(),
            "fixed_asset_id": asset.id,
            "asset_event_id": updated_event.id,
        }),
    )
    .await?;

    cx.emit(
        "fixed_asset.event_cost_recorded",
        Some(updated_event.id),
        json!({
            "event_id": updated_event.id,
            "fixed_asset_id": asset.id,
            "journal_entry_id": draft.id,
            "cost_minor": cost,
            "expense_account_id": expense_acct.id,
            "cash_account_id": cash_acct.id,
        }),
    )
    .await?;

    Ok(json!({
        "asset_event": serialize_event(&updated_event),
        "journal_entry": serialize_journal_entry(&draft, &draft_lines),
    }))
}

/// `fixed_assets.purchase_bill_id` references `bills` (#86); refuse an unknown
/// bill cleanly instead of surfacing the foreign-key violation as an internal
/// error.
async fn ensure_purchase_bill(cx: &mut Cx<'_>, purchase_bill_id: Option<Uuid>) -> Result<(), CommandError> {
    if let Some(bid) = purchase_bill_id
        && visibooks_store::bills::get_by_id(&mut cx.tx, bid).await?.is_none()
    {
        return Err(CommandError::refused(
            "bill_not_found",
            format!("bill {bid} not found in this company"),
        ));
    }
    Ok(())
}
