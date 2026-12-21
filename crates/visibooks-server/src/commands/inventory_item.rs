use std::collections::HashSet;

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{self, AccountSubType, AccountType};
use visibooks_domain::inventory::{
    self as domain, CostingError, DEFAULT_ADJUSTMENT_ACCOUNT_NAME, DEFAULT_COGS_ACCOUNT_NAME,
    DEFAULT_INVENTORY_ACCOUNT_NAME, InventoryValidationError, JOB_SEGMENT_CODE, MAX_EXTERNAL_CHARS, MAX_MEMO_CHARS,
    MAX_REASON_CHARS, MovementSourceType, OnHandSummary, ShelfState, StockQuantity,
};
use visibooks_domain::ledger::{EntrySource, EntryType, Side};
use visibooks_domain::settings::AccountingBasis;
use visibooks_store::accounts::{self, Account, NewAccount};
use visibooks_store::inventory::{
    self, InventoryItem, ItemFilter, NewInventoryItem, NewInventoryMovement, UpdateInventoryItem, WriteError,
};
use visibooks_store::{segments, settings};

use super::journal::{LineInput, LineSegmentInput, PostEntryParams, create_and_post_entry_in_tx};
use super::period::find_or_create_open_period_for_date;
use super::{CommandError, Cx, parse};

const DEFAULT_MOVEMENT_LIMIT: i64 = 500;
const MAX_MOVEMENT_LIMIT: i64 = 500;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "inventory_item.list" => list(cx, parse(input)?).await,
        "inventory_item.get" => get(cx, parse(input)?).await,
        "inventory_item.create" => create(cx, parse(input)?).await,
        "inventory_item.update" => update(cx, parse(input)?).await,
        "inventory_item.archive" => archive(cx, parse(input)?).await,
        "inventory_item.unarchive" => unarchive(cx, parse(input)?).await,
        "inventory_item.setup_accounts" => {
            let _: EmptyInput = parse(input)?;
            setup_accounts(cx).await
        }
        "inventory_item.receive" => receive(cx, parse(input)?).await,
        "inventory_item.movements" => movements(cx, parse(input)?).await,
        "inventory_item.on_hand" => on_hand(cx, parse(input)?).await,
        "inventory_item.issue" => issue(cx, parse(input)?).await,
        "inventory_item.adjust" => adjust(cx, parse(input)?).await,
        "inventory_item.count" => count(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn validation_err(e: InventoryValidationError) -> CommandError {
    match e {
        InventoryValidationError::InvalidInventoryAccount
        | InventoryValidationError::InvalidCogsAccount
        | InventoryValidationError::NonPositiveReceiptQuantity
        | InventoryValidationError::AmbiguousReceiptCost
        | InventoryValidationError::MissingReceiptCost
        | InventoryValidationError::NonPositiveReceiptCost => CommandError::refused(e.code(), e.to_string()),
        other => CommandError::Invalid(other.to_string()),
    }
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateSku => CommandError::refused(
            "duplicate_sku",
            "an inventory item with this sku already exists in this company",
        ),
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "an inventory item with this external_source and external_id already exists in this company",
        ),
        WriteError::InvalidInventoryAccount => CommandError::refused(
            "invalid_inventory_account",
            "inventory_account_id must be an inventory or other-asset asset account",
        ),
        WriteError::InvalidCogsAccount => {
            CommandError::refused("invalid_cogs_account", "cogs_account_id must be an expense account")
        }
        WriteError::DuplicateReversal => {
            CommandError::refused("already_reversed", "inventory movement has already been reversed")
        }
        WriteError::EmptyMovement => {
            CommandError::refused("empty_movement", "movement must change either quantity or value")
        }
        WriteError::Db(err) => CommandError::Internal(err),
    }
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

async fn ensure_inventory_account(cx: &mut Cx<'_>, acct_id: Uuid) -> Result<Account, CommandError> {
    let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
        return Err(CommandError::refused(
            "account_not_found",
            "inventory account not found in this company",
        ));
    };
    domain::validate_inventory_account(acct.account_type, acct.sub_type).map_err(validation_err)?;
    Ok(acct)
}

async fn ensure_cogs_account(cx: &mut Cx<'_>, acct_id: Uuid) -> Result<Account, CommandError> {
    let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
        return Err(CommandError::refused(
            "account_not_found",
            "cogs account not found in this company",
        ));
    };
    domain::validate_cogs_account(acct.account_type).map_err(validation_err)?;
    Ok(acct)
}

/// Resolves the stock asset account for `item` without implicitly creating any
/// account (per issue #119 "Don't carry over").
pub(crate) async fn resolve_stock_account(cx: &mut Cx<'_>, item: &InventoryItem) -> Result<Account, CommandError> {
    if let Some(acct_id) = item.inventory_account_id {
        let acct = ensure_inventory_account(cx, acct_id).await?;
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!("inventory account '{}' is inactive", acct.name),
            ));
        }
        return Ok(acct);
    }

    let asset_accounts = accounts::list(&mut cx.tx, Some(true), Some(AccountType::Asset)).await?;
    asset_accounts
        .into_iter()
        .find(|a| a.sub_type == Some(AccountSubType::Inventory))
        .ok_or_else(|| {
            CommandError::refused(
                "inventory_account_missing",
                "no active inventory asset account found; run inventory_item.setup_accounts or set inventory_account_id on the item",
            )
        })
}

/// Resolves all stock account IDs used by this company: every `asset` account
/// with `sub_type = inventory`, plus every `inventory_account_id` named on any item.
pub(crate) async fn stock_account_ids(tx: &mut visibooks_store::Tx) -> anyhow::Result<HashSet<Uuid>> {
    let mut ids = HashSet::new();
    for id in inventory::distinct_item_inventory_account_ids(tx).await? {
        ids.insert(id);
    }
    for acct in accounts::list(tx, None, Some(AccountType::Asset)).await? {
        if acct.sub_type == Some(AccountSubType::Inventory) {
            ids.insert(acct.id);
        }
    }
    Ok(ids)
}

/// Reverses all unreversed inventory movements associated with `original_entry_id`
/// (dated at `reversal_date`), locking touched items in id order first.
///
/// Called from [`super::journal::apply_reversal_side_effects`] so reversing any
/// entry that moved stock keeps on-hand valuation tied to the stock GL accounts.
pub(crate) async fn reverse_movements_for_entry(
    cx: &mut Cx<'_>,
    original_entry_id: Uuid,
    reversal_entry_id: Uuid,
    reversal_date: NaiveDate,
) -> Result<usize, CommandError> {
    let pending = inventory::unreversed_movements_for_entry(&mut cx.tx, original_entry_id).await?;
    if pending.is_empty() {
        return Ok(0);
    }

    let item_ids: Vec<Uuid> = pending.iter().map(|m| m.item_id).collect();
    inventory::lock_items(&mut cx.tx, &item_ids).await?;

    // Re-query under lock so concurrent reversals cannot race.
    let to_reverse = inventory::unreversed_movements_for_entry(&mut cx.tx, original_entry_id).await?;
    if to_reverse.is_empty() {
        return Ok(0);
    }

    let mut reversed_ids = Vec::with_capacity(to_reverse.len());
    for m in &to_reverse {
        let inv_qty = m
            .quantity
            .checked_neg()
            .ok_or_else(|| CommandError::refused("valuation_overflow", "quantity negation overflow"))?;
        let inv_val = m
            .value_cents
            .0
            .checked_neg()
            .map(Cents)
            .ok_or_else(|| CommandError::refused("valuation_overflow", "value negation overflow"))?;

        let rev = inventory::insert_movement(
            &mut cx.tx,
            cx.company_id,
            NewInventoryMovement {
                item_id: m.item_id,
                occurred_on: reversal_date,
                quantity: inv_qty,
                value_cents: inv_val,
                unit_cost_snapshot: m.unit_cost_snapshot,
                source_type: m.source_type,
                source_id: m.source_id,
                journal_entry_id: Some(reversal_entry_id),
                segment_id: m.segment_id,
                provisional: false,
                reversal_of_id: Some(m.id),
            },
            cx.now,
        )
        .await
        .map_err(write_err)?;
        reversed_ids.push(rev.id);
    }

    cx.emit(
        "inventory_item.movements_reversed",
        Some(original_entry_id),
        json!({
            "original_journal_entry_id": original_entry_id,
            "reversal_journal_entry_id": reversal_entry_id,
            "occurred_on": reversal_date,
            "reversal_movement_ids": reversed_ids,
        }),
    )
    .await?;

    Ok(reversed_ids.len())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    #[serde(default)]
    include_inactive: bool,
    query: Option<String>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let items = inventory::list(
        &mut cx.tx,
        ItemFilter {
            include_inactive: input.include_inactive,
            query: input.query.as_deref(),
        },
    )
    .await?;
    Ok(json!({ "items": items }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
    as_of: Option<NaiveDate>,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let item = inventory::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("inventory_item"))?;
    let on_hand = inventory::on_hand_for_item(&mut cx.tx, item.id, input.as_of).await?;
    Ok(json!({
        "item": item,
        "on_hand": on_hand,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    sku: Option<String>,
    base_unit: Option<String>,
    default_cost_cents: Option<Cents>,
    inventory_account_id: Option<Uuid>,
    cogs_account_id: Option<Uuid>,
    active: Option<bool>,
    external_source: Option<String>,
    external_id: Option<String>,
    #[serde(default)]
    idempotent: bool,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = domain::normalize_name(&input.name).map_err(validation_err)?;
    let sku = domain::normalize_sku(input.sku.as_deref()).map_err(validation_err)?;
    let base_unit = domain::normalize_base_unit(input.base_unit.as_deref()).map_err(validation_err)?;
    let default_cost_cents = domain::validate_default_cost(input.default_cost_cents).map_err(validation_err)?;
    let external_source =
        domain::normalize_optional_text(input.external_source.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?;
    let external_id = domain::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;

    if input.idempotent {
        let existing = match sku.as_deref() {
            Some(s) => inventory::find_by_sku(&mut cx.tx, s).await?,
            None => inventory::find_by_lower_name(&mut cx.tx, name).await?,
        };
        if let Some(found) = existing {
            cx.emit(
                "inventory_item.create_replayed",
                Some(found.id),
                json!({
                    "item_id": found.id,
                    "matched_by": if sku.is_some() { "sku" } else { "name" },
                }),
            )
            .await?;
            return Ok(json!({ "created": false, "item": found }));
        }
    }

    if let Some(acct_id) = input.inventory_account_id {
        ensure_inventory_account(cx, acct_id).await?;
    }
    if let Some(acct_id) = input.cogs_account_id {
        ensure_cogs_account(cx, acct_id).await?;
    }

    let created = inventory::create(
        &mut cx.tx,
        cx.company_id,
        NewInventoryItem {
            name,
            sku: sku.as_deref(),
            base_unit: &base_unit,
            default_cost_cents,
            inventory_account_id: input.inventory_account_id,
            cogs_account_id: input.cogs_account_id,
            active: input.active.unwrap_or(true),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    cx.emit("inventory_item.created", Some(created.id), json!({ "item": &created }))
        .await?;
    Ok(json!({ "created": true, "item": created }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    sku: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    base_unit: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_cost_cents: Option<Option<Cents>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    inventory_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    cogs_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = inventory::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("inventory_item"))?;

    let name = match input.name {
        Some(ref raw) => domain::normalize_name(raw).map_err(validation_err)?,
        None => before.name.as_str(),
    };
    let sku = match input.sku {
        Some(raw) => domain::normalize_sku(raw.as_deref()).map_err(validation_err)?,
        None => before.sku.clone(),
    };
    let base_unit = match input.base_unit {
        Some(raw) => domain::normalize_base_unit(raw.as_deref()).map_err(validation_err)?,
        None => before.base_unit.clone(),
    };
    let default_cost_cents = match input.default_cost_cents {
        Some(raw) => domain::validate_default_cost(raw).map_err(validation_err)?,
        None => before.default_cost_cents,
    };
    let inventory_account_id = input.inventory_account_id.unwrap_or(before.inventory_account_id);
    let cogs_account_id = input.cogs_account_id.unwrap_or(before.cogs_account_id);
    let external_source = match input.external_source {
        Some(raw) => domain::normalize_optional_text(raw.as_deref(), "external_source", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => domain::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_id.clone(),
    };

    if inventory_account_id != before.inventory_account_id
        && let Some(acct_id) = inventory_account_id
    {
        ensure_inventory_account(cx, acct_id).await?;
    }
    if cogs_account_id != before.cogs_account_id
        && let Some(acct_id) = cogs_account_id
    {
        ensure_cogs_account(cx, acct_id).await?;
    }

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name.to_owned());
    record_change(&mut changes, "sku", &before.sku, &sku);
    record_change(&mut changes, "base_unit", &before.base_unit, &base_unit);
    record_change(
        &mut changes,
        "default_cost_cents",
        &before.default_cost_cents,
        &default_cost_cents,
    );
    record_change(
        &mut changes,
        "inventory_account_id",
        &before.inventory_account_id,
        &inventory_account_id,
    );
    record_change(
        &mut changes,
        "cogs_account_id",
        &before.cogs_account_id,
        &cogs_account_id,
    );
    record_change(
        &mut changes,
        "external_source",
        &before.external_source,
        &external_source,
    );
    record_change(&mut changes, "external_id", &before.external_id, &external_id);

    if changes.is_empty() {
        return Err(CommandError::NoChange("inventory_item.update"));
    }

    let updated = inventory::update(
        &mut cx.tx,
        before.id,
        UpdateInventoryItem {
            name,
            sku: sku.as_deref(),
            base_unit: &base_unit,
            default_cost_cents,
            inventory_account_id,
            cogs_account_id,
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("inventory_item"))?;

    cx.emit(
        "inventory_item.updated",
        Some(updated.id),
        json!({ "item_id": updated.id, "changes": changes }),
    )
    .await?;
    Ok(json!({ "item": updated }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn archive(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = inventory::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("inventory_item"))?;
    if !before.active {
        return Err(CommandError::NoChange("inventory_item.archive"));
    }

    let updated = inventory::set_active(&mut cx.tx, before.id, false, cx.now)
        .await?
        .ok_or(CommandError::NotFound("inventory_item"))?;

    cx.emit(
        "inventory_item.archived",
        Some(updated.id),
        json!({ "item_id": updated.id }),
    )
    .await?;
    Ok(json!({ "item": updated }))
}

async fn unarchive(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = inventory::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("inventory_item"))?;
    if before.active {
        return Err(CommandError::NoChange("inventory_item.unarchive"));
    }

    let updated = inventory::set_active(&mut cx.tx, before.id, true, cx.now)
        .await?
        .ok_or(CommandError::NotFound("inventory_item"))?;

    cx.emit(
        "inventory_item.unarchived",
        Some(updated.id),
        json!({ "item_id": updated.id }),
    )
    .await?;
    Ok(json!({ "item": updated }))
}

async fn setup_accounts(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let existing = accounts::list(&mut cx.tx, None, None).await?;
    let mut existing_numbers: Vec<String> = existing.iter().map(|a| a.number.clone()).collect();

    let mut created_ids: Vec<Uuid> = Vec::new();

    let find_or_create = |existing: &[Account], acct_type: AccountType, sub_type: AccountSubType| -> Option<Account> {
        existing
            .iter()
            .find(|a| a.account_type == acct_type && a.sub_type == Some(sub_type))
            .cloned()
    };

    let inventory_account = match find_or_create(&existing, AccountType::Asset, AccountSubType::Inventory) {
        Some(acct) => acct,
        None => {
            let number =
                account::next_available_number(AccountType::Asset, existing_numbers.iter().map(String::as_str))
                    .map_err(|_| {
                        CommandError::refused("account_range_exhausted", "no available asset account number")
                    })?;
            let created = accounts::create(
                &mut cx.tx,
                cx.company_id,
                NewAccount {
                    number: &number,
                    name: DEFAULT_INVENTORY_ACCOUNT_NAME,
                    account_type: AccountType::Asset,
                    sub_type: Some(AccountSubType::Inventory),
                    normal_balance: AccountType::Asset.default_normal_balance(),
                    cash_flow_category: None,
                    is_1099_reportable: false,
                    parent_id: None,
                    counterparty_company_id: None,
                    faces_owner: false,
                },
                cx.now,
            )
            .await
            .map_err(|e| CommandError::Internal(anyhow::anyhow!("failed to create Inventory account: {e:?}")))?;
            existing_numbers.push(created.number.clone());
            created_ids.push(created.id);
            created
        }
    };

    let cogs_account = match find_or_create(&existing, AccountType::Expense, AccountSubType::Cogs) {
        Some(acct) => acct,
        None => {
            let number =
                account::next_available_number(AccountType::Expense, existing_numbers.iter().map(String::as_str))
                    .map_err(|_| {
                        CommandError::refused("account_range_exhausted", "no available expense account number")
                    })?;
            let created = accounts::create(
                &mut cx.tx,
                cx.company_id,
                NewAccount {
                    number: &number,
                    name: DEFAULT_COGS_ACCOUNT_NAME,
                    account_type: AccountType::Expense,
                    sub_type: Some(AccountSubType::Cogs),
                    normal_balance: AccountType::Expense.default_normal_balance(),
                    cash_flow_category: None,
                    is_1099_reportable: false,
                    parent_id: None,
                    counterparty_company_id: None,
                    faces_owner: false,
                },
                cx.now,
            )
            .await
            .map_err(|e| CommandError::Internal(anyhow::anyhow!("failed to create COGS account: {e:?}")))?;
            existing_numbers.push(created.number.clone());
            created_ids.push(created.id);
            created
        }
    };

    let adjustment_account = match find_or_create(&existing, AccountType::Expense, AccountSubType::InventoryAdjustment)
    {
        Some(acct) => acct,
        None => {
            let number =
                account::next_available_number(AccountType::Expense, existing_numbers.iter().map(String::as_str))
                    .map_err(|_| {
                        CommandError::refused("account_range_exhausted", "no available expense account number")
                    })?;
            let created = accounts::create(
                &mut cx.tx,
                cx.company_id,
                NewAccount {
                    number: &number,
                    name: DEFAULT_ADJUSTMENT_ACCOUNT_NAME,
                    account_type: AccountType::Expense,
                    sub_type: Some(AccountSubType::InventoryAdjustment),
                    normal_balance: AccountType::Expense.default_normal_balance(),
                    cash_flow_category: None,
                    is_1099_reportable: false,
                    parent_id: None,
                    counterparty_company_id: None,
                    faces_owner: false,
                },
                cx.now,
            )
            .await
            .map_err(|e| {
                CommandError::Internal(anyhow::anyhow!("failed to create Inventory Adjustments account: {e:?}"))
            })?;
            created_ids.push(created.id);
            created
        }
    };

    if created_ids.is_empty() {
        return Err(CommandError::NoChange("inventory_item.setup_accounts"));
    }

    cx.emit(
        "inventory_item.accounts_setup",
        Some(cx.company_id),
        json!({
            "created_account_ids": created_ids,
            "inventory_account_id": inventory_account.id,
            "cogs_account_id": cogs_account.id,
            "adjustment_account_id": adjustment_account.id,
        }),
    )
    .await?;

    Ok(json!({
        "inventory_account": inventory_account,
        "cogs_account": cogs_account,
        "adjustment_account": adjustment_account,
        "created_account_ids": created_ids,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiveInput {
    item_id: Uuid,
    quantity: StockQuantity,
    total_cost_cents: Option<Cents>,
    unit_cost_cents: Option<Cents>,
    offset_account_id: Uuid,
    occurred_on: Option<NaiveDate>,
    contact_id: Option<Uuid>,
    segment_id: Option<Uuid>,
    memo: Option<String>,
}

async fn receive(cx: &mut Cx<'_>, input: ReceiveInput) -> Result<Value, CommandError> {
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if company_settings.default_basis != AccountingBasis::Accrual {
        return Err(CommandError::refused(
            "inventory_requires_accrual",
            "inventory tracking requires accrual-basis books",
        ));
    }

    let cost = domain::resolve_receipt_cost(input.quantity, input.total_cost_cents, input.unit_cost_cents)
        .map_err(validation_err)?;
    let memo =
        domain::normalize_optional_text(input.memo.as_deref(), "memo", MAX_MEMO_CHARS).map_err(validation_err)?;

    // Lock the item row before touching the shelf (always in id order).
    let locked = inventory::lock_items(&mut cx.tx, &[input.item_id]).await?;
    let item = locked
        .into_iter()
        .next()
        .ok_or(CommandError::NotFound("inventory_item"))?;
    if !item.active {
        return Err(CommandError::refused(
            "item_inactive",
            format!("inventory item '{}' is archived", item.name),
        ));
    }

    let stock_account = resolve_stock_account(cx, &item).await?;
    let offset_account = accounts::get_by_id(&mut cx.tx, input.offset_account_id)
        .await?
        .ok_or_else(|| CommandError::refused("account_not_found", "offset account not found in this company"))?;
    if !offset_account.active {
        return Err(CommandError::refused(
            "account_inactive",
            format!("offset account '{}' is inactive", offset_account.name),
        ));
    }

    // Dr Stock / Cr Stock would net the stock account to zero while the shelf grew.
    let all_stock_ids = stock_account_ids(&mut cx.tx).await?;
    if offset_account.id == stock_account.id || all_stock_ids.contains(&offset_account.id) {
        return Err(CommandError::refused(
            "offset_is_stock_account",
            "offset_account_id cannot be an inventory stock account",
        ));
    }

    let debit_segments = match input.segment_id {
        Some(seg_id) => {
            let seg = segments::get_segment_by_id(&mut cx.tx, seg_id)
                .await?
                .ok_or(CommandError::NotFound("segment"))?;
            if !seg.active {
                return Err(CommandError::refused(
                    "segment_inactive",
                    format!("segment '{}' is inactive", seg.name),
                ));
            }
            vec![LineSegmentInput {
                segment_type_id: seg.segment_type_id,
                segment_id: seg.id,
            }]
        }
        None => Vec::new(),
    };

    let occurred_on = input.occurred_on.unwrap_or_else(|| cx.now.date_naive());
    let period = find_or_create_open_period_for_date(cx, occurred_on).await?;

    let entry_memo = memo.unwrap_or_else(|| format!("Receive {} {} {}", input.quantity, item.base_unit, item.name));

    let (entry, _totals) = create_and_post_entry_in_tx(
        cx,
        PostEntryParams {
            period,
            entry_date: occurred_on,
            memo: Some(entry_memo),
            entry_type: EntryType::Standard,
            source: EntrySource::Manual,
            contact_id: input.contact_id,
            lines: vec![
                LineInput {
                    account_id: stock_account.id,
                    side: Side::Debit,
                    amount: cost.value,
                    memo: None,
                    contact_id: input.contact_id,
                    position: Some(0),
                    segments: debit_segments,
                },
                LineInput {
                    account_id: offset_account.id,
                    side: Side::Credit,
                    amount: cost.value,
                    memo: None,
                    contact_id: input.contact_id,
                    position: Some(1),
                    segments: Vec::new(),
                },
            ],
        },
    )
    .await?;

    let movement = inventory::insert_movement(
        &mut cx.tx,
        cx.company_id,
        NewInventoryMovement {
            item_id: item.id,
            occurred_on,
            quantity: input.quantity,
            value_cents: cost.value,
            unit_cost_snapshot: cost.unit_cost_snapshot,
            source_type: MovementSourceType::JournalEntry,
            source_id: Some(entry.id),
            journal_entry_id: Some(entry.id),
            segment_id: input.segment_id,
            provisional: false,
            reversal_of_id: None,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let on_hand = inventory::on_hand_for_item(&mut cx.tx, item.id, None).await?;

    cx.emit(
        "inventory_item.received",
        Some(item.id),
        json!({
            "item_id": item.id,
            "movement_id": movement.id,
            "journal_entry_id": entry.id,
            "occurred_on": occurred_on,
            "quantity": input.quantity,
            "value_cents": cost.value,
            "unit_cost_cents": cost.unit_cost_snapshot,
            "stock_account_id": stock_account.id,
            "offset_account_id": offset_account.id,
        }),
    )
    .await?;

    Ok(json!({
        "item": item,
        "movement": movement,
        "journal_entry_id": entry.id,
        "on_hand": on_hand,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MovementsInput {
    item_id: Uuid,
    limit: Option<i64>,
}

async fn movements(cx: &mut Cx<'_>, input: MovementsInput) -> Result<Value, CommandError> {
    let _item = inventory::get_by_id(&mut cx.tx, input.item_id)
        .await?
        .ok_or(CommandError::NotFound("inventory_item"))?;

    let limit = input
        .limit
        .unwrap_or(DEFAULT_MOVEMENT_LIMIT)
        .clamp(1, MAX_MOVEMENT_LIMIT);
    let rows = inventory::list_movements_for_item(&mut cx.tx, input.item_id, limit).await?;

    let serialized: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let m = row.movement;
            json!({
                "id": m.id,
                "item_id": m.item_id,
                "occurred_on": m.occurred_on,
                "quantity": m.quantity,
                "value_cents": m.value_cents,
                "unit_cost_cents": m.unit_cost_snapshot,
                "provisional": m.provisional,
                "reversal": m.reversal_of_id.is_some(),
                "reversal_of_id": m.reversal_of_id,
                "source_kind": m.source_type,
                "source_id": m.source_id,
                "journal_entry_id": m.journal_entry_id,
                "segment_id": m.segment_id,
                "segment_name": row.segment_name,
                "created_at": m.created_at,
            })
        })
        .collect();

    Ok(json!({ "movements": serialized }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OnHandInput {
    item_id: Option<Uuid>,
    as_of: Option<NaiveDate>,
    #[serde(default)]
    include_inactive: bool,
}

async fn on_hand(cx: &mut Cx<'_>, input: OnHandInput) -> Result<Value, CommandError> {
    let items = match input.item_id {
        Some(id) => {
            let item = inventory::get_by_id(&mut cx.tx, id)
                .await?
                .ok_or(CommandError::NotFound("inventory_item"))?;
            vec![item]
        }
        None => {
            inventory::list(
                &mut cx.tx,
                ItemFilter {
                    include_inactive: input.include_inactive,
                    query: None,
                },
            )
            .await?
        }
    };

    let holdings = inventory::on_hand_by_item(&mut cx.tx, input.as_of).await?;

    let empty_summary = OnHandSummary {
        quantity: StockQuantity::ZERO,
        value_cents: Cents::ZERO,
        unit_cost_cents: None,
        negative: false,
        provisional_movements: 0,
    };

    let mut total_value_cents: i64 = 0;
    let mut negative_item_count: usize = 0;
    let mut provisional_movement_count: i64 = 0;

    let rows: Vec<Value> = items
        .into_iter()
        .map(|item| {
            let held = holdings.get(&item.id).copied().unwrap_or(empty_summary);
            total_value_cents = total_value_cents.saturating_add(held.value_cents.0);
            if held.negative {
                negative_item_count += 1;
            }
            provisional_movement_count = provisional_movement_count.saturating_add(held.provisional_movements);

            json!({
                "id": item.id,
                "sku": item.sku,
                "name": item.name,
                "base_unit": item.base_unit,
                "active": item.active,
                "default_cost_cents": item.default_cost_cents,
                "inventory_account_id": item.inventory_account_id,
                "cogs_account_id": item.cogs_account_id,
                "external_source": item.external_source,
                "quantity": held.quantity,
                "value_cents": held.value_cents,
                "unit_cost_cents": held.unit_cost_cents,
                "negative": held.negative,
                "provisional_movements": held.provisional_movements,
            })
        })
        .collect();

    Ok(json!({
        "as_of": input.as_of,
        "items": rows,
        "total_value_cents": total_value_cents,
        "negative_item_count": negative_item_count,
        "provisional_movement_count": provisional_movement_count,
    }))
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}

// ── Issue to job, adjust, and physical count (issue #120) ─────────────────────

fn costing_err(e: CostingError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

async fn require_accrual_books(cx: &mut Cx<'_>) -> Result<(), CommandError> {
    let company_settings = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if company_settings.default_basis != AccountingBasis::Accrual {
        return Err(CommandError::refused(
            "inventory_requires_accrual",
            "inventory tracking requires accrual-basis books; this company reports on cash",
        ));
    }
    Ok(())
}

/// Resolves the COGS expense account for `item` without implicitly creating any
/// account (per issue #119).
pub(crate) async fn resolve_cogs_account(cx: &mut Cx<'_>, item: &InventoryItem) -> Result<Account, CommandError> {
    if let Some(acct_id) = item.cogs_account_id {
        let acct = ensure_cogs_account(cx, acct_id).await?;
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!("cogs account '{}' is inactive", acct.name),
            ));
        }
        return Ok(acct);
    }

    let expense_accounts = accounts::list(&mut cx.tx, Some(true), Some(AccountType::Expense)).await?;
    expense_accounts
        .into_iter()
        .find(|a| a.sub_type == Some(AccountSubType::Cogs))
        .ok_or_else(|| {
            CommandError::refused(
                "cogs_account_missing",
                "no active cost of goods sold account found; run inventory_item.setup_accounts or set cogs_account_id on the item",
            )
        })
}

/// Resolves the default Inventory Adjustments expense account without implicitly
/// creating any account (per issue #119).
async fn resolve_adjustment_account(cx: &mut Cx<'_>) -> Result<Account, CommandError> {
    let expense_accounts = accounts::list(&mut cx.tx, Some(true), Some(AccountType::Expense)).await?;
    expense_accounts
        .into_iter()
        .find(|a| a.sub_type == Some(AccountSubType::InventoryAdjustment))
        .ok_or_else(|| {
            CommandError::refused(
                "inventory_adjustment_account_missing",
                "no active inventory adjustments account found; run inventory_item.setup_accounts or pass offset_account_id",
            )
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueInput {
    item_id: Uuid,
    segment_id: Uuid,
    quantity: StockQuantity,
    occurred_on: Option<NaiveDate>,
    memo: Option<String>,
}

async fn issue(cx: &mut Cx<'_>, input: IssueInput) -> Result<Value, CommandError> {
    require_accrual_books(cx).await?;

    if !input.quantity.is_positive() {
        return Err(CommandError::refused(
            "non_positive_quantity",
            "quantity must be strictly positive",
        ));
    }
    if StockQuantity::from_row_scaled(input.quantity.scaled()).is_none() {
        return Err(CommandError::Invalid(
            "quantity exceeds numeric(12, 4) storage bounds".into(),
        ));
    }
    let neg_qty = input
        .quantity
        .checked_neg()
        .ok_or_else(|| CommandError::refused("valuation_overflow", "quantity negation overflow"))?;

    let memo =
        domain::normalize_optional_text(input.memo.as_deref(), "memo", MAX_MEMO_CHARS).map_err(validation_err)?;

    // Resolve and validate the job segment. Unlike Rails (which accepted any
    // company segment), VisiBooks requires the segment's type code to be `job`.
    let seg = segments::get_segment_by_id(&mut cx.tx, input.segment_id)
        .await?
        .ok_or(CommandError::NotFound("segment"))?;
    let seg_type = segments::get_type_by_id(&mut cx.tx, seg.segment_type_id)
        .await?
        .ok_or(CommandError::NotFound("segment_type"))?;
    if seg_type.code != JOB_SEGMENT_CODE {
        return Err(CommandError::refused(
            "segment_not_job",
            format!(
                "segment '{}' belongs to segment type '{}', not '{}'",
                seg.name, seg_type.code, JOB_SEGMENT_CODE
            ),
        ));
    }
    if !seg.active {
        return Err(CommandError::refused(
            "segment_inactive",
            format!("job segment '{}' is inactive", seg.name),
        ));
    }
    if !seg.accepts_postings() {
        return Err(CommandError::refused(
            "segment_closed",
            format!("job segment '{}' is closed to postings", seg.name),
        ));
    }

    // Lock the item row before reading the shelf so concurrent issues cannot
    // double-price against the same stock.
    let locked = inventory::lock_items(&mut cx.tx, &[input.item_id]).await?;
    let item = locked
        .into_iter()
        .next()
        .ok_or(CommandError::NotFound("inventory_item"))?;
    if !item.active {
        return Err(CommandError::refused(
            "item_inactive",
            format!("inventory item '{}' is archived", item.name),
        ));
    }

    let occurred_on = input.occurred_on.unwrap_or_else(|| cx.now.date_naive());

    // Refuse backdating behind an outbound movement already costed on a later date.
    if let Some(latest_outbound_on) = inventory::latest_outbound_after(&mut cx.tx, item.id, occurred_on).await? {
        return Err(CommandError::refused(
            "backdated_outbound",
            format!(
                "{} has already left the shelf after {} (latest outbound movement on {}); recosting what went out earlier is not supported yet",
                item.name, occurred_on, latest_outbound_on
            ),
        ));
    }

    let on_hand_as_of = inventory::on_hand_for_item(&mut cx.tx, item.id, Some(occurred_on)).await?;
    let shelf = ShelfState {
        quantity: on_hand_as_of.quantity,
        value: on_hand_as_of.value_cents,
    };
    let last_known = inventory::last_positive_unit_cost(&mut cx.tx, item.id, occurred_on).await?;
    let cost = domain::cost_outbound(&item.name, shelf, input.quantity, last_known, item.default_cost_cents)
        .map_err(costing_err)?;
    if cost.value.0 <= 0 {
        return Err(CommandError::refused(
            "no_cost_basis",
            format!(
                "no positive cost basis for {}: nothing with a positive cost has been received and default cost is not positive",
                item.name
            ),
        ));
    }

    let stock_account = resolve_stock_account(cx, &item).await?;
    let cogs_account = resolve_cogs_account(cx, &item).await?;
    let period = find_or_create_open_period_for_date(cx, occurred_on).await?;

    let entry_memo = memo.unwrap_or_else(|| format!("{} × {} → {}", input.quantity, item.name, seg.name));

    let (entry, _totals) = create_and_post_entry_in_tx(
        cx,
        PostEntryParams {
            period,
            entry_date: occurred_on,
            memo: Some(entry_memo),
            entry_type: EntryType::Standard,
            source: EntrySource::Manual,
            contact_id: None,
            lines: vec![
                LineInput {
                    account_id: cogs_account.id,
                    side: Side::Debit,
                    amount: cost.value,
                    memo: Some(item.name.clone()),
                    contact_id: None,
                    position: Some(0),
                    segments: vec![LineSegmentInput {
                        segment_type_id: seg.segment_type_id,
                        segment_id: seg.id,
                    }],
                },
                LineInput {
                    account_id: stock_account.id,
                    side: Side::Credit,
                    amount: cost.value,
                    memo: Some(format!("Issued to {}", seg.name)),
                    contact_id: None,
                    position: Some(1),
                    segments: Vec::new(),
                },
            ],
        },
    )
    .await?;

    let neg_value = cost
        .value
        .0
        .checked_neg()
        .map(Cents)
        .ok_or_else(|| CommandError::refused("valuation_overflow", "cost negation overflow"))?;

    let movement = inventory::insert_movement(
        &mut cx.tx,
        cx.company_id,
        NewInventoryMovement {
            item_id: item.id,
            occurred_on,
            quantity: neg_qty,
            value_cents: neg_value,
            unit_cost_snapshot: Some(cost.unit_cost),
            source_type: MovementSourceType::JournalEntry,
            source_id: Some(entry.id),
            journal_entry_id: Some(entry.id),
            segment_id: Some(seg.id),
            provisional: cost.provisional,
            reversal_of_id: None,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let on_hand = inventory::on_hand_for_item(&mut cx.tx, item.id, None).await?;

    cx.emit(
        "inventory_item.issued",
        Some(item.id),
        json!({
            "item_id": item.id,
            "movement_id": movement.id,
            "journal_entry_id": entry.id,
            "segment_id": seg.id,
            "occurred_on": occurred_on,
            "quantity": input.quantity,
            "cost_cents": cost.value,
            "unit_cost_cents": cost.unit_cost,
            "provisionally_costed": cost.provisional,
            "cogs_account_id": cogs_account.id,
            "stock_account_id": stock_account.id,
        }),
    )
    .await?;

    Ok(json!({
        "issued": true,
        "item_id": item.id,
        "item": item,
        "segment_id": seg.id,
        "journal_entry_id": entry.id,
        "movement": movement,
        "cost_cents": cost.value,
        "unit_cost_cents": cost.unit_cost,
        "provisionally_costed": cost.provisional,
        "on_hand": on_hand,
    }))
}

struct AdjustmentPosting {
    journal_entry_id: Uuid,
    movement: inventory::InventoryMovement,
    value_cents: Cents,
    unit_cost_cents: Cents,
    provisional: bool,
}

#[allow(clippy::too_many_arguments)]
async fn adjust_locked_in_tx(
    cx: &mut Cx<'_>,
    item: &InventoryItem,
    quantity_delta: StockQuantity,
    reason: &str,
    occurred_on: NaiveDate,
    offset_account_id: Option<Uuid>,
    unit_cost_cents: Option<Cents>,
    memo: Option<String>,
) -> Result<AdjustmentPosting, CommandError> {
    require_accrual_books(cx).await?;

    if quantity_delta.is_zero() {
        return Err(CommandError::refused(
            "zero_adjustment",
            "an adjustment of zero changes nothing",
        ));
    }
    if StockQuantity::from_row_scaled(quantity_delta.scaled()).is_none() {
        return Err(CommandError::Invalid(
            "quantity_delta exceeds numeric(12, 4) storage bounds".into(),
        ));
    }

    let trimmed_reason = reason.trim();
    if trimmed_reason.is_empty() {
        return Err(CommandError::refused("missing_reason", "an adjustment needs a reason"));
    }
    if trimmed_reason.chars().count() > MAX_REASON_CHARS {
        return Err(CommandError::Invalid(format!(
            "reason must be at most {MAX_REASON_CHARS} characters"
        )));
    }

    if let Some(u) = unit_cost_cents
        && u.0 <= 0
    {
        return Err(CommandError::refused(
            "non_positive_cost",
            "unit_cost_cents must be strictly positive",
        ));
    }

    let stock_account = resolve_stock_account(cx, item).await?;
    let offset_account = match offset_account_id {
        Some(id) => accounts::get_by_id(&mut cx.tx, id)
            .await?
            .ok_or(CommandError::NotFound("account"))?,
        None => resolve_adjustment_account(cx).await?,
    };
    if !offset_account.active {
        return Err(CommandError::refused(
            "account_inactive",
            format!("offset account '{}' is inactive", offset_account.name),
        ));
    }

    let all_stock_ids = stock_account_ids(&mut cx.tx).await?;
    if offset_account.id == stock_account.id || all_stock_ids.contains(&offset_account.id) {
        return Err(CommandError::refused(
            "offset_is_stock_account",
            "offset_account_id cannot be an inventory account",
        ));
    }

    if let Some(latest_outbound_on) = inventory::latest_outbound_after(&mut cx.tx, item.id, occurred_on).await? {
        return Err(CommandError::refused(
            "backdated_outbound",
            format!(
                "{} has already left the shelf after {} (latest outbound movement on {}); adjust on a later date, or what went out would need recosting",
                item.name, occurred_on, latest_outbound_on
            ),
        ));
    }

    let on_hand_as_of = inventory::on_hand_for_item(&mut cx.tx, item.id, Some(occurred_on)).await?;
    let shelf = ShelfState {
        quantity: on_hand_as_of.quantity,
        value: on_hand_as_of.value_cents,
    };

    let (value_abs, signed_value, unit_cost, provisional) = if quantity_delta.is_negative() {
        let abs_qty = quantity_delta
            .checked_abs()
            .ok_or_else(|| CommandError::refused("valuation_overflow", "quantity overflow"))?;
        let last_known = inventory::last_positive_unit_cost(&mut cx.tx, item.id, occurred_on).await?;
        let cost = domain::cost_outbound(&item.name, shelf, abs_qty, last_known, item.default_cost_cents)
            .map_err(costing_err)?;
        if cost.value.0 <= 0 {
            return Err(CommandError::refused(
                "no_cost_basis",
                format!("no positive cost basis for {}", item.name),
            ));
        }
        let neg = cost
            .value
            .0
            .checked_neg()
            .map(Cents)
            .ok_or_else(|| CommandError::refused("valuation_overflow", "cost negation overflow"))?;
        (cost.value, neg, cost.unit_cost, cost.provisional)
    } else {
        let cost = domain::cost_adjustment_in(
            &item.name,
            shelf,
            quantity_delta,
            unit_cost_cents,
            item.default_cost_cents,
        )
        .map_err(costing_err)?;
        (cost.value, cost.value, cost.unit_cost, cost.provisional)
    };

    let period = find_or_create_open_period_for_date(cx, occurred_on).await?;
    let entry_memo = memo.unwrap_or_else(|| format!("{}: {}", item.name, trimmed_reason));

    let lines = if quantity_delta.is_positive() {
        vec![
            LineInput {
                account_id: stock_account.id,
                side: Side::Debit,
                amount: value_abs,
                memo: Some(trimmed_reason.to_owned()),
                contact_id: None,
                position: Some(0),
                segments: Vec::new(),
            },
            LineInput {
                account_id: offset_account.id,
                side: Side::Credit,
                amount: value_abs,
                memo: Some(item.name.clone()),
                contact_id: None,
                position: Some(1),
                segments: Vec::new(),
            },
        ]
    } else {
        vec![
            LineInput {
                account_id: offset_account.id,
                side: Side::Debit,
                amount: value_abs,
                memo: Some(item.name.clone()),
                contact_id: None,
                position: Some(0),
                segments: Vec::new(),
            },
            LineInput {
                account_id: stock_account.id,
                side: Side::Credit,
                amount: value_abs,
                memo: Some(trimmed_reason.to_owned()),
                contact_id: None,
                position: Some(1),
                segments: Vec::new(),
            },
        ]
    };

    let (entry, _totals) = create_and_post_entry_in_tx(
        cx,
        PostEntryParams {
            period,
            entry_date: occurred_on,
            memo: Some(entry_memo),
            entry_type: EntryType::Standard,
            source: EntrySource::Manual,
            contact_id: None,
            lines,
        },
    )
    .await?;

    let movement = inventory::insert_movement(
        &mut cx.tx,
        cx.company_id,
        NewInventoryMovement {
            item_id: item.id,
            occurred_on,
            quantity: quantity_delta,
            value_cents: signed_value,
            unit_cost_snapshot: Some(unit_cost),
            source_type: MovementSourceType::JournalEntry,
            source_id: Some(entry.id),
            journal_entry_id: Some(entry.id),
            segment_id: None,
            provisional,
            reversal_of_id: None,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    cx.emit(
        "inventory_item.adjusted",
        Some(item.id),
        json!({
            "item_id": item.id,
            "movement_id": movement.id,
            "journal_entry_id": entry.id,
            "occurred_on": occurred_on,
            "quantity_delta": quantity_delta,
            "reason": trimmed_reason,
            "value_cents": signed_value,
            "unit_cost_cents": unit_cost,
            "provisionally_costed": provisional,
            "stock_account_id": stock_account.id,
            "offset_account_id": offset_account.id,
        }),
    )
    .await?;

    Ok(AdjustmentPosting {
        journal_entry_id: entry.id,
        movement,
        value_cents: signed_value,
        unit_cost_cents: unit_cost,
        provisional,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdjustInput {
    item_id: Uuid,
    quantity_delta: StockQuantity,
    reason: String,
    occurred_on: Option<NaiveDate>,
    offset_account_id: Option<Uuid>,
    unit_cost_cents: Option<Cents>,
    memo: Option<String>,
}

async fn adjust(cx: &mut Cx<'_>, input: AdjustInput) -> Result<Value, CommandError> {
    let memo =
        domain::normalize_optional_text(input.memo.as_deref(), "memo", MAX_MEMO_CHARS).map_err(validation_err)?;

    // Lock the item row before reading the shelf.
    let locked = inventory::lock_items(&mut cx.tx, &[input.item_id]).await?;
    let item = locked
        .into_iter()
        .next()
        .ok_or(CommandError::NotFound("inventory_item"))?;
    if !item.active {
        return Err(CommandError::refused(
            "item_inactive",
            format!("inventory item '{}' is archived", item.name),
        ));
    }

    let occurred_on = input.occurred_on.unwrap_or_else(|| cx.now.date_naive());
    let posted = adjust_locked_in_tx(
        cx,
        &item,
        input.quantity_delta,
        &input.reason,
        occurred_on,
        input.offset_account_id,
        input.unit_cost_cents,
        memo,
    )
    .await?;

    let on_hand = inventory::on_hand_for_item(&mut cx.tx, item.id, None).await?;

    Ok(json!({
        "adjusted": true,
        "item_id": item.id,
        "item": item,
        "journal_entry_id": posted.journal_entry_id,
        "movement": posted.movement,
        "value_cents": posted.value_cents,
        "unit_cost_cents": posted.unit_cost_cents,
        "provisionally_costed": posted.provisional,
        "on_hand": on_hand,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CountInput {
    item_id: Uuid,
    counted_quantity: StockQuantity,
    occurred_on: Option<NaiveDate>,
    offset_account_id: Option<Uuid>,
    unit_cost_cents: Option<Cents>,
    memo: Option<String>,
}

async fn count(cx: &mut Cx<'_>, input: CountInput) -> Result<Value, CommandError> {
    if input.counted_quantity.is_negative() {
        return Err(CommandError::refused("negative_count", "a count cannot be negative"));
    }
    if StockQuantity::from_row_scaled(input.counted_quantity.scaled()).is_none() {
        return Err(CommandError::Invalid(
            "counted_quantity exceeds numeric(12, 4) storage bounds".into(),
        ));
    }
    if let Some(u) = input.unit_cost_cents
        && u.0 <= 0
    {
        return Err(CommandError::refused(
            "non_positive_cost",
            "unit_cost_cents must be strictly positive",
        ));
    }
    let memo =
        domain::normalize_optional_text(input.memo.as_deref(), "memo", MAX_MEMO_CHARS).map_err(validation_err)?;

    // Validate an explicitly named offset account belongs to this company even
    // when the count ends up agreeing, so foreign account IDs always 404.
    if let Some(offset_id) = input.offset_account_id
        && accounts::get_by_id(&mut cx.tx, offset_id).await?.is_none()
    {
        return Err(CommandError::NotFound("account"));
    }

    // Reading the shelf and posting any variance adjustment MUST happen under
    // one item row lock so a concurrent receipt or issue cannot slip between.
    let locked = inventory::lock_items(&mut cx.tx, &[input.item_id]).await?;
    let item = locked
        .into_iter()
        .next()
        .ok_or(CommandError::NotFound("inventory_item"))?;
    if !item.active {
        return Err(CommandError::refused(
            "item_inactive",
            format!("inventory item '{}' is archived", item.name),
        ));
    }

    let occurred_on = input.occurred_on.unwrap_or_else(|| cx.now.date_naive());
    let expected = inventory::on_hand_for_item(&mut cx.tx, item.id, Some(occurred_on))
        .await?
        .quantity;
    let variance = input
        .counted_quantity
        .checked_sub(expected)
        .ok_or_else(|| CommandError::refused("valuation_overflow", "count variance overflow"))?;

    let posted = if variance.is_zero() {
        None
    } else {
        let reason = format!("Physical count {occurred_on}");
        Some(
            adjust_locked_in_tx(
                cx,
                &item,
                variance,
                &reason,
                occurred_on,
                input.offset_account_id,
                input.unit_cost_cents,
                memo,
            )
            .await?,
        )
    };

    let matched = variance.is_zero();
    cx.emit(
        "inventory_counted",
        Some(item.id),
        json!({
            "item_id": item.id,
            "counted_on": occurred_on,
            "counted_quantity": input.counted_quantity,
            "expected_quantity": expected,
            "variance": variance,
            "matched": matched,
            "journal_entry_id": posted.as_ref().map(|p| p.journal_entry_id),
        }),
    )
    .await?;

    let on_hand = inventory::on_hand_for_item(&mut cx.tx, item.id, None).await?;

    let mut out = Map::new();
    out.insert("counted".into(), json!(true));
    out.insert("matched".into(), json!(matched));
    out.insert("item_id".into(), json!(item.id));
    out.insert("item".into(), json!(item));
    out.insert("counted_quantity".into(), json!(input.counted_quantity));
    out.insert("expected_quantity".into(), json!(expected));
    out.insert("variance".into(), json!(variance));
    if let Some(p) = posted {
        out.insert("journal_entry_id".into(), json!(p.journal_entry_id));
        out.insert("movement".into(), json!(p.movement));
        out.insert("value_cents".into(), json!(p.value_cents));
        out.insert("unit_cost_cents".into(), json!(p.unit_cost_cents));
        out.insert("provisionally_costed".into(), json!(p.provisional));
    }
    out.insert("on_hand".into(), json!(on_hand));

    Ok(Value::Object(out))
}
