//! Imports Rails `books_fixed_assets` and their posted depreciation history
//! (derived from `books_scheduled_entries` linked through each asset's
//! `recurring_journal_entry_id`) into VisiBooks `fixed_assets` and
//! `fixed_asset_depreciations`.
//!
//! Runs after `books_accounts`, `books_contacts`, `books_journal_entries`, and
//! `books_loans` so every foreign key resolves through `import_id_map`. Bad
//! rows are flagged and skipped without aborting the company import.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::fixed_asset::{
    self as domain, AcquisitionSource, AssetCategory, AssetEventType, AssetStatus, DepreciationMethod, DisposalMethod,
    DraftAssetInput, MAX_ASSET_NUMBER_CHARS, MAX_DESCRIPTION_CHARS, MAX_METADATA_CHARS, MAX_NAME_CHARS,
};
use visibooks_store::fixed_assets::{
    self as store_fa, ImportAssetEvent, ImportFixedAsset, ImportFixedAssetDepreciation, WriteError,
};

use crate::ImportContext;
use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
use crate::importers::contacts::RAILS_TABLE_CONTACTS;
use crate::importers::journal_entries::RAILS_TABLE_JOURNAL_ENTRIES;
use crate::importers::loans::RAILS_TABLE_LOANS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_FIXED_ASSETS: &str = "books_fixed_assets";
pub const RAILS_TABLE_FIXED_ASSET_DEPRECIATIONS: &str = "books_fixed_asset_depreciations";
pub const RAILS_TABLE_ASSET_EVENTS: &str = "books_asset_events";

const RAILS_TABLE_SCHEDULED_ENTRIES: &str = "books_scheduled_entries";
const RAILS_TABLE_JOURNAL_LINES: &str = "books_journal_lines";

pub struct FixedAssetsImporter;
pub struct FixedAssetDepreciationsImporter;
pub struct FixedAssetEventsImporter;

fn normalize_opt_trimmed(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn truncate_field(
    outcome: &mut TableOutcome,
    rails_id: i64,
    field: &str,
    raw: Option<String>,
    max_chars: usize,
) -> Option<String> {
    match normalize_opt_trimmed(raw) {
        Some(s) if s.chars().count() > max_chars => {
            outcome.flag(
                rails_id,
                "field_too_long",
                format!("Rails fixed_asset {rails_id} {field} exceeds {max_chars} chars; truncated"),
            );
            Some(s.chars().take(max_chars).collect())
        }
        other => other,
    }
}

struct RawAssetRow {
    rails_id: i64,
    asset_number: Option<String>,
    name: Option<String>,
    description: Option<String>,
    status: i32,
    category: i32,
    acquisition_source: i32,
    cost_minor: i64,
    salvage_value_minor: i64,
    life_months: Option<i32>,
    depreciation_method: i32,
    placed_in_service_date: Option<NaiveDate>,
    depreciation_start_date: Option<NaiveDate>,
    depreciation_end_date: Option<NaiveDate>,
    last_depreciation_posted_on: Option<NaiveDate>,
    asset_account_id: i64,
    accum_depr_account_id: Option<i64>,
    expense_account_id: Option<i64>,
    gain_loss_account_id: Option<i64>,
    in_service_journal_entry_id: Option<i64>,
    disposal_journal_entry_id: Option<i64>,
    disposal_date: Option<NaiveDate>,
    disposal_method: Option<i32>,
    disposal_proceeds_minor: Option<i64>,
    opening_accum_depreciation_minor: Option<i64>,
    opening_date: Option<NaiveDate>,
    capitalization_confirmed_at: Option<DateTime<Utc>>,
    activated_at: Option<DateTime<Utc>>,
    serial_number: Option<String>,
    location: Option<String>,
    assigned_to: Option<String>,
    vendor_contact_id: Option<i64>,
    warranty_start: Option<NaiveDate>,
    warranty_end: Option<NaiveDate>,
    insurance_policy_number: Option<String>,
    loan_id: Option<i64>,
    parent_asset_id: Option<i64>,
    purchase_bill_id: Option<i64>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// Orders rows so parents precede children where acyclic, allowing immutable
/// (`disposed` / `written_off`) child rows to receive `parent_asset_id` on
/// INSERT without a second-pass UPDATE.
fn order_parents_first(rows: Vec<RawAssetRow>) -> Vec<RawAssetRow> {
    let parent_by_id: HashMap<i64, Option<i64>> = rows.iter().map(|r| (r.rails_id, r.parent_asset_id)).collect();
    let mut visited: HashSet<i64> = HashSet::new();
    let mut order: Vec<i64> = Vec::with_capacity(rows.len());

    fn visit(
        id: i64,
        parent_by_id: &HashMap<i64, Option<i64>>,
        visited: &mut HashSet<i64>,
        visiting: &mut HashSet<i64>,
        order: &mut Vec<i64>,
    ) {
        if visited.contains(&id) || !visiting.insert(id) {
            return;
        }
        if let Some(Some(pid)) = parent_by_id.get(&id)
            && parent_by_id.contains_key(pid)
            && *pid != id
        {
            visit(*pid, parent_by_id, visited, visiting, order);
        }
        visiting.remove(&id);
        visited.insert(id);
        order.push(id);
    }

    let mut visiting = HashSet::new();
    for r in &rows {
        visit(r.rails_id, &parent_by_id, &mut visited, &mut visiting, &mut order);
    }

    let mut by_id: HashMap<i64, RawAssetRow> = rows.into_iter().map(|r| (r.rails_id, r)).collect();
    order.into_iter().filter_map(|id| by_id.remove(&id)).collect()
}

impl TableImporter for FixedAssetsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_FIXED_ASSETS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_FIXED_ASSETS);
            if !cx.rails_table_exists(RAILS_TABLE_FIXED_ASSETS).await? {
                return Ok(outcome);
            }

            let raw_rows = sqlx::query(
                "SELECT id, asset_number, name, description, status, category,
                        acquisition_source, cost_minor, salvage_value_minor, life_months,
                        depreciation_method, placed_in_service_date,
                        depreciation_start_date, depreciation_end_date,
                        last_depreciation_posted_on,
                        asset_account_id, accum_depr_account_id, expense_account_id,
                        gain_loss_account_id,
                        in_service_journal_entry_id, disposal_journal_entry_id,
                        disposal_date, disposal_method, disposal_proceeds_minor,
                        opening_accum_depreciation_minor, opening_date,
                        capitalization_confirmed_at::timestamptz AS capitalization_confirmed_at,
                        activated_at::timestamptz AS activated_at,
                        serial_number, location, assigned_to, vendor_contact_id,
                        warranty_start, warranty_end, insurance_policy_number,
                        loan_id, parent_asset_id, purchase_bill_id,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_fixed_assets
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if raw_rows.is_empty() {
                return Ok(outcome);
            }

            let rows: Vec<RawAssetRow> = raw_rows
                .into_iter()
                .map(|r| RawAssetRow {
                    rails_id: r.get("id"),
                    asset_number: r.get("asset_number"),
                    name: r.get("name"),
                    description: r.get("description"),
                    status: r.get("status"),
                    category: r.get("category"),
                    acquisition_source: r.get("acquisition_source"),
                    cost_minor: r.get("cost_minor"),
                    salvage_value_minor: r.get("salvage_value_minor"),
                    life_months: r.get("life_months"),
                    depreciation_method: r.get("depreciation_method"),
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
                    disposal_method: r.get("disposal_method"),
                    disposal_proceeds_minor: r.get("disposal_proceeds_minor"),
                    opening_accum_depreciation_minor: r.get("opening_accum_depreciation_minor"),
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
                    parent_asset_id: r.get("parent_asset_id"),
                    purchase_bill_id: r.get("purchase_bill_id"),
                    created_at: r.get("created_at"),
                    updated_at: r.get("updated_at"),
                })
                .collect();

            let ordered = order_parents_first(rows);

            let mut asset_map = cx.load_id_map(RAILS_TABLE_FIXED_ASSETS).await?;
            let account_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let je_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;
            let loan_map = cx.load_id_map(RAILS_TABLE_LOANS).await?;

            for row in ordered {
                let rails_id = row.rails_id;

                let name = row.name.as_deref().unwrap_or("").trim().to_owned();
                if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!(
                            "Rails fixed_asset {rails_id} has invalid name (empty or > {MAX_NAME_CHARS} chars); skipped"
                        ),
                    );
                    continue;
                }

                let asset_number = row.asset_number.as_deref().unwrap_or("").trim().to_owned();
                if asset_number.is_empty() || asset_number.chars().count() > MAX_ASSET_NUMBER_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_asset_number",
                        format!(
                            "Rails fixed_asset {rails_id} has invalid asset_number (empty or > {MAX_ASSET_NUMBER_CHARS} chars); skipped"
                        ),
                    );
                    continue;
                }

                let Some(status) = AssetStatus::from_rails_enum(row.status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!(
                            "Rails fixed_asset {rails_id} has unknown status {}; skipped",
                            row.status
                        ),
                    );
                    continue;
                };

                let Some(category) = AssetCategory::from_rails_enum(row.category) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_category",
                        format!(
                            "Rails fixed_asset {rails_id} has unknown category {}; skipped",
                            row.category
                        ),
                    );
                    continue;
                };

                let Some(acquisition_source) = AcquisitionSource::from_rails_enum(row.acquisition_source) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_acquisition_source",
                        format!(
                            "Rails fixed_asset {rails_id} has unknown acquisition_source {}; skipped",
                            row.acquisition_source
                        ),
                    );
                    continue;
                };

                let Some(depreciation_method) = DepreciationMethod::from_rails_enum(row.depreciation_method) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_depreciation_method",
                        format!(
                            "Rails fixed_asset {rails_id} has unknown depreciation_method {}; skipped",
                            row.depreciation_method
                        ),
                    );
                    continue;
                };

                let disposal_method = match row.disposal_method {
                    None => None,
                    Some(v) => match DisposalMethod::from_rails_enum(v) {
                        Some(m) => Some(m),
                        None => {
                            outcome.flag(
                                rails_id,
                                "unknown_disposal_method",
                                format!("Rails fixed_asset {rails_id} has unknown disposal_method {v}; cleared"),
                            );
                            None
                        }
                    },
                };

                let disposal_proceeds_minor = match row.disposal_proceeds_minor {
                    Some(v) if v < 0 => {
                        outcome.flag(
                            rails_id,
                            "invalid_disposal_proceeds",
                            format!("Rails fixed_asset {rails_id} has negative disposal_proceeds_minor {v}; cleared"),
                        );
                        None
                    }
                    other => other.map(Cents),
                };

                let Some(&asset_account_id) = account_map.get(&row.asset_account_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_account",
                        format!(
                            "Rails fixed_asset {rails_id} references unimported asset_account_id {}; skipped",
                            row.asset_account_id
                        ),
                    );
                    continue;
                };

                let accum_depr_account_id = match row.accum_depr_account_id {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "missing_account",
                                format!(
                                    "Rails fixed_asset {rails_id} references unimported accum_depr_account_id {aid}; skipped"
                                ),
                            );
                            continue;
                        }
                    },
                };

                let expense_account_id = match row.expense_account_id {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "missing_account",
                                format!(
                                    "Rails fixed_asset {rails_id} references unimported expense_account_id {aid}; skipped"
                                ),
                            );
                            continue;
                        }
                    },
                };

                let gain_loss_account_id = match row.gain_loss_account_id {
                    None => None,
                    Some(aid) => match account_map.get(&aid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.record_skipped();
                            outcome.flag(
                                rails_id,
                                "missing_account",
                                format!(
                                    "Rails fixed_asset {rails_id} references unimported gain_loss_account_id {aid}; skipped"
                                ),
                            );
                            continue;
                        }
                    },
                };

                let in_service_journal_entry_id = match row.in_service_journal_entry_id {
                    None => None,
                    Some(jid) => match je_map.get(&jid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails fixed_asset {rails_id} references unimported in_service_journal_entry_id {jid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let disposal_journal_entry_id = match row.disposal_journal_entry_id {
                    None => None,
                    Some(jid) => match je_map.get(&jid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails fixed_asset {rails_id} references unimported disposal_journal_entry_id {jid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let vendor_contact_id = match row.vendor_contact_id {
                    None => None,
                    Some(cid) => match contact_map.get(&cid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_contact",
                                format!(
                                    "Rails fixed_asset {rails_id} references unimported vendor_contact_id {cid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let loan_id = match row.loan_id {
                    None => None,
                    Some(lid) => match loan_map.get(&lid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_loan",
                                format!("Rails fixed_asset {rails_id} references unimported loan_id {lid}; cleared"),
                            );
                            None
                        }
                    },
                };

                let parent_asset_id = match row.parent_asset_id {
                    None => None,
                    Some(pid) if pid == rails_id => {
                        outcome.flag(
                            rails_id,
                            "invalid_parent_asset",
                            format!("Rails fixed_asset {rails_id} references itself as parent_asset_id; cleared"),
                        );
                        None
                    }
                    Some(pid) => match asset_map.get(&pid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_parent_asset",
                                format!(
                                    "Rails fixed_asset {rails_id} references unimported or cyclic parent_asset_id {pid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                // Seam for #86 (bills): purchase_bill_id cannot be remapped until bills land.
                if let Some(bid) = row.purchase_bill_id {
                    outcome.flag(
                        rails_id,
                        "purchase_bill_deferred",
                        format!(
                            "Rails fixed_asset {rails_id} references purchase_bill_id {bid}; bills are not yet imported (#86), imported with purchase_bill_id cleared"
                        ),
                    );
                }

                let description = truncate_field(
                    &mut outcome,
                    rails_id,
                    "description",
                    row.description,
                    MAX_DESCRIPTION_CHARS,
                );
                let serial_number = truncate_field(
                    &mut outcome,
                    rails_id,
                    "serial_number",
                    row.serial_number,
                    MAX_METADATA_CHARS,
                );
                let location = truncate_field(&mut outcome, rails_id, "location", row.location, MAX_METADATA_CHARS);
                let assigned_to = truncate_field(
                    &mut outcome,
                    rails_id,
                    "assigned_to",
                    row.assigned_to,
                    MAX_METADATA_CHARS,
                );
                let insurance_policy_number = truncate_field(
                    &mut outcome,
                    rails_id,
                    "insurance_policy_number",
                    row.insurance_policy_number,
                    MAX_METADATA_CHARS,
                );

                let (warranty_start, warranty_end) = match (row.warranty_start, row.warranty_end) {
                    (Some(s), Some(e)) if e < s => {
                        outcome.flag(
                            rails_id,
                            "invalid_warranty_dates",
                            format!("Rails fixed_asset {rails_id} has warranty_end before warranty_start; cleared warranty_end"),
                        );
                        (Some(s), None)
                    }
                    other => other,
                };

                let cost_minor = Cents(row.cost_minor);
                let salvage_value_minor = Cents(row.salvage_value_minor);
                let opening_accum_depreciation_minor = row.opening_accum_depreciation_minor.map(Cents);

                if let Err(err) = domain::validate_draft(&DraftAssetInput {
                    asset_number: Some(&asset_number),
                    name: &name,
                    description: description.as_deref(),
                    category,
                    acquisition_source,
                    cost_minor,
                    salvage_value_minor,
                    life_months: row.life_months,
                    depreciation_method,
                    opening_accum_depreciation_minor,
                    opening_date: row.opening_date,
                    serial_number: serial_number.as_deref(),
                    location: location.as_deref(),
                    assigned_to: assigned_to.as_deref(),
                    warranty_start,
                    warranty_end,
                    insurance_policy_number: insurance_policy_number.as_deref(),
                }) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_fixed_asset",
                        format!(
                            "Rails fixed_asset {rails_id} failed validation ({}): {}; skipped",
                            err.code, err.message
                        ),
                    );
                    continue;
                }

                let existing_id = asset_map.get(&rails_id).copied();
                let upsert_res = store_fa::import_upsert_asset(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportFixedAsset {
                        asset_number: &asset_number,
                        name: &name,
                        description: description.as_deref(),
                        status,
                        category,
                        acquisition_source,
                        cost_minor,
                        salvage_value_minor,
                        life_months: row.life_months,
                        depreciation_method,
                        placed_in_service_date: row.placed_in_service_date,
                        depreciation_start_date: row.depreciation_start_date,
                        depreciation_end_date: row.depreciation_end_date,
                        last_depreciation_posted_on: row.last_depreciation_posted_on,
                        asset_account_id,
                        accum_depr_account_id,
                        expense_account_id,
                        gain_loss_account_id,
                        in_service_journal_entry_id,
                        disposal_journal_entry_id,
                        disposal_date: row.disposal_date,
                        disposal_method,
                        disposal_proceeds_minor,
                        opening_accum_depreciation_minor,
                        opening_date: row.opening_date,
                        capitalization_confirmed_at: row.capitalization_confirmed_at,
                        activated_at: row.activated_at,
                        serial_number: serial_number.as_deref(),
                        location: location.as_deref(),
                        assigned_to: assigned_to.as_deref(),
                        vendor_contact_id,
                        warranty_start,
                        warranty_end,
                        insurance_policy_number: insurance_policy_number.as_deref(),
                        loan_id,
                        parent_asset_id,
                        purchase_bill_id: None,
                        created_at: row.created_at,
                        updated_at: row.updated_at,
                    },
                )
                .await;

                match upsert_res {
                    Ok((imported, upsert)) => {
                        cx.record_id(RAILS_TABLE_FIXED_ASSETS, rails_id, imported.id).await?;
                        asset_map.insert(rails_id, imported.id);
                        outcome.record_upsert(upsert);
                    }
                    Err(WriteError::DuplicateAssetNumber) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_asset_number",
                            format!("Rails fixed_asset {rails_id} collides on asset_number {asset_number:?}; skipped"),
                        );
                    }
                    Err(WriteError::Immutable) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "asset_immutable",
                            format!(
                                "Rails fixed_asset {rails_id} is already disposed or written_off in VisiBooks and cannot be updated; skipped"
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

impl TableImporter for FixedAssetDepreciationsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_FIXED_ASSET_DEPRECIATIONS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_FIXED_ASSET_DEPRECIATIONS);
            if !cx.rails_table_exists(RAILS_TABLE_FIXED_ASSETS).await?
                || !cx.rails_table_exists(RAILS_TABLE_SCHEDULED_ENTRIES).await?
                || !cx.rails_table_exists(RAILS_TABLE_JOURNAL_LINES).await?
            {
                return Ok(outcome);
            }

            // In Rails, fixed asset depreciation history lives in posted
            // `books_scheduled_entries` (status = 1) linked via
            // `books_fixed_assets.recurring_journal_entry_id`.
            let rows = sqlx::query(
                "SELECT se.id AS scheduled_entry_id,
                        fa.id AS fixed_asset_id,
                        se.scheduled_date,
                        se.journal_entry_id,
                        se.created_at::timestamptz AS created_at,
                        COALESCE(
                            (SELECT SUM(jl.credit_amount_minor)
                             FROM books_journal_lines jl
                             WHERE jl.journal_entry_id = se.journal_entry_id
                               AND fa.accum_depr_account_id IS NOT NULL
                               AND jl.account_id = fa.accum_depr_account_id),
                            (SELECT SUM(jl.credit_amount_minor)
                             FROM books_journal_lines jl
                             WHERE jl.journal_entry_id = se.journal_entry_id),
                            0
                        )::bigint AS amount_minor
                 FROM books_scheduled_entries se
                 JOIN books_fixed_assets fa
                   ON fa.recurring_journal_entry_id = se.recurring_journal_entry_id
                 WHERE fa.owner_type = $1
                   AND fa.owner_id = $2
                   AND se.status = 1
                   AND se.journal_entry_id IS NOT NULL
                 ORDER BY fa.id ASC, se.scheduled_date ASC, se.id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_FIXED_ASSET_DEPRECIATIONS).await?;
            let asset_map = cx.load_id_map(RAILS_TABLE_FIXED_ASSETS).await?;
            let je_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;

            let mut period_counter_by_asset: HashMap<Uuid, i32> = HashMap::new();

            for row in rows {
                let rails_se_id: i64 = row.get("scheduled_entry_id");
                let rails_asset_id: i64 = row.get("fixed_asset_id");
                let depreciation_date: NaiveDate = row.get("scheduled_date");
                let rails_je_id: i64 = row.get("journal_entry_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let amount_minor = Cents(row.get::<i64, _>("amount_minor"));

                let Some(&fixed_asset_id) = asset_map.get(&rails_asset_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_se_id,
                        "missing_fixed_asset",
                        format!(
                            "Rails scheduled depreciation {rails_se_id} references unimported fixed_asset_id {rails_asset_id}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(&journal_entry_id) = je_map.get(&rails_je_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_se_id,
                        "missing_journal_entry",
                        format!(
                            "Rails scheduled depreciation {rails_se_id} references unimported journal_entry_id {rails_je_id}; skipped"
                        ),
                    );
                    continue;
                };

                if !amount_minor.is_positive() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_se_id,
                        "invalid_depreciation_amount",
                        format!(
                            "Rails scheduled depreciation {rails_se_id} has non-positive amount {}; skipped",
                            amount_minor.0
                        ),
                    );
                    continue;
                }

                let period_number = {
                    let entry = period_counter_by_asset.entry(fixed_asset_id).or_insert(0);
                    *entry += 1;
                    *entry
                };

                let existing_id = existing_map.get(&rails_se_id).copied();
                let (dep_id, upsert) = store_fa::import_upsert_depreciation(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportFixedAssetDepreciation {
                        fixed_asset_id,
                        period_number,
                        depreciation_date,
                        amount_minor,
                        journal_entry_id,
                        created_at,
                    },
                )
                .await?;

                cx.record_id(RAILS_TABLE_FIXED_ASSET_DEPRECIATIONS, rails_se_id, dep_id)
                    .await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}

impl TableImporter for FixedAssetEventsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_ASSET_EVENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_ASSET_EVENTS);
            if !cx.rails_table_exists(RAILS_TABLE_ASSET_EVENTS).await?
                || !cx.rails_table_exists(RAILS_TABLE_FIXED_ASSETS).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT ae.id,
                        ae.fixed_asset_id,
                        ae.event_type,
                        ae.event_date,
                        ae.cost_minor,
                        ae.vendor_contact_id,
                        ae.journal_entry_id,
                        ae.location,
                        ae.notes,
                        ae.created_at::timestamptz AS created_at,
                        ae.updated_at::timestamptz AS updated_at
                 FROM books_asset_events ae
                 JOIN books_fixed_assets fa ON fa.id = ae.fixed_asset_id
                 WHERE fa.owner_type = $1 AND fa.owner_id = $2
                 ORDER BY ae.id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_ASSET_EVENTS).await?;
            let asset_map = cx.load_id_map(RAILS_TABLE_FIXED_ASSETS).await?;
            let contact_map = cx.load_id_map(RAILS_TABLE_CONTACTS).await?;
            let je_map = cx.load_id_map(RAILS_TABLE_JOURNAL_ENTRIES).await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_asset_id: i64 = row.get("fixed_asset_id");
                let raw_event_type: i32 = row.get("event_type");
                let event_date: NaiveDate = row.get("event_date");
                let raw_cost: Option<i64> = row.get("cost_minor");
                let raw_vendor_id: Option<i64> = row.get("vendor_contact_id");
                let raw_je_id: Option<i64> = row.get("journal_entry_id");
                let raw_location: Option<String> = row.get("location");
                let raw_notes: Option<String> = row.get("notes");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&fixed_asset_id) = asset_map.get(&rails_asset_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_fixed_asset",
                        format!(
                            "Rails asset_event {rails_id} references unimported fixed_asset_id {rails_asset_id}; skipped"
                        ),
                    );
                    continue;
                };

                let Some(event_type) = AssetEventType::from_rails_enum(raw_event_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_event_type",
                        format!("Rails asset_event {rails_id} has unknown event_type {raw_event_type}; skipped"),
                    );
                    continue;
                };

                let cost_minor = match raw_cost {
                    None => None,
                    Some(c) if c > 0 => Some(Cents(c)),
                    Some(c) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "invalid_event_cost",
                            format!("Rails asset_event {rails_id} has non-positive cost_minor {c}; skipped"),
                        );
                        continue;
                    }
                };

                let vendor_contact_id = match raw_vendor_id {
                    None => None,
                    Some(cid) => match contact_map.get(&cid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_contact",
                                format!(
                                    "Rails asset_event {rails_id} references unimported vendor_contact_id {cid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let journal_entry_id = match raw_je_id {
                    None => None,
                    Some(jid) => match je_map.get(&jid).copied() {
                        Some(u) => Some(u),
                        None => {
                            outcome.flag(
                                rails_id,
                                "missing_journal_entry",
                                format!(
                                    "Rails asset_event {rails_id} references unimported journal_entry_id {jid}; cleared"
                                ),
                            );
                            None
                        }
                    },
                };

                let location = truncate_field(&mut outcome, rails_id, "location", raw_location, MAX_METADATA_CHARS);
                let notes = truncate_field(&mut outcome, rails_id, "notes", raw_notes, MAX_DESCRIPTION_CHARS);

                let existing_id = existing_map.get(&rails_id).copied();
                let (event, upsert) = store_fa::import_upsert_event(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    ImportAssetEvent {
                        fixed_asset_id,
                        event_type,
                        event_date,
                        cost_minor,
                        vendor_contact_id,
                        journal_entry_id,
                        location: location.as_deref(),
                        notes: notes.as_deref(),
                        created_at,
                        updated_at,
                    },
                )
                .await?;

                cx.record_id(RAILS_TABLE_ASSET_EVENTS, rails_id, event.id).await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}
