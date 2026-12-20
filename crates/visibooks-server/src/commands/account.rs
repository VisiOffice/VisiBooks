use std::collections::HashSet;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{self, AccountRuleError, AccountSubType, AccountType, CashFlowCategory, NormalBalance};
use visibooks_store::access;
use visibooks_store::accounts::{self, NewAccount, UpdateAccount, WriteError};
use visibooks_store::journal;

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "account.list" => list(cx, parse(input)?).await,
        "account.get" => get(cx, parse(input)?).await,
        "account.create" => create(cx, parse(input)?).await,
        "account.update" => update(cx, parse(input)?).await,
        "account.deactivate" => set_active(cx, parse(input)?, false).await,
        "account.reactivate" => set_active(cx, parse(input)?, true).await,
        "account.delete" => delete(cx, parse(input)?).await,
        "account.bulk_import" => bulk_import(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn rule_err(e: AccountRuleError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn write_err(e: WriteError, number: &str) -> CommandError {
    match e {
        WriteError::DuplicateNumber => CommandError::refused(
            "duplicate_account_number",
            format!("account number {number} already exists"),
        ),
        WriteError::DuplicateAccountsPayable => CommandError::refused(
            "duplicate_accounts_payable",
            "company already has an accounts_payable account",
        ),
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn validate_name(raw: &str) -> Result<&str, CommandError> {
    let s = raw.trim();
    if s.is_empty() || s.chars().count() > 200 {
        return Err(CommandError::Invalid("name must be 1-200 characters".into()));
    }
    Ok(s)
}

fn validate_number(raw: &str) -> Result<&str, CommandError> {
    let s = raw.trim();
    if s.is_empty() || s.chars().count() > 50 {
        return Err(CommandError::Invalid("number must be 1-50 characters".into()));
    }
    Ok(s)
}

async fn ensure_counterparty_accessible(cx: &mut Cx<'_>, counterparty_id: Uuid) -> Result<(), CommandError> {
    let accessible = match cx.actor {
        Actor::Person { person_id } => {
            super::access_control::resolve_person_role_in_tx(cx, counterparty_id, *person_id)
                .await?
                .is_some()
        }
        Actor::Agent { .. } | Actor::System => access::get_company(&mut cx.tx, counterparty_id).await?.is_some(),
    };
    if !accessible {
        return Err(CommandError::refused(
            "counterparty_not_found",
            "counterparty company not found",
        ));
    }
    Ok(())
}

#[derive(Serialize)]
struct AccountWithBalance {
    #[serde(flatten)]
    account: accounts::Account,
    balance: Cents,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    active: Option<bool>,
    account_type: Option<AccountType>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let items = accounts::list(&mut cx.tx, input.active, input.account_type).await?;
    let balances = journal::account_balances(&mut cx.tx, None).await?;
    let accounts: Vec<AccountWithBalance> = items
        .into_iter()
        .map(|account| {
            let balance = balances
                .get(&account.id)
                .map(|t| account.normal_balance.signed_balance(t.debit, t.credit))
                .unwrap_or(Cents::ZERO);
            AccountWithBalance { account, balance }
        })
        .collect();
    Ok(json!({ "accounts": accounts }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Option<Uuid>,
    number: Option<String>,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let acct = match (input.id, input.number) {
        (Some(id), None) => accounts::get_by_id(&mut cx.tx, id).await?,
        (None, Some(raw)) => {
            let number = validate_number(&raw)?;
            accounts::get_by_number(&mut cx.tx, number).await?
        }
        _ => return Err(CommandError::Invalid("provide either id or number".into())),
    }
    .ok_or(CommandError::NotFound("account"))?;
    let raw_balance = accounts::posted_balance(&mut cx.tx, acct.id).await?;
    let balance = acct.normal_balance.from_debit_minus_credit(raw_balance);
    let recent_lines = journal::recent_posted_lines_for_account(&mut cx.tx, acct.id, 50).await?;
    Ok(json!({
        "account": AccountWithBalance { account: acct, balance },
        "recent_lines": recent_lines,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    number: Option<String>,
    account_type: AccountType,
    sub_type: Option<AccountSubType>,
    normal_balance: Option<NormalBalance>,
    cash_flow_category: Option<CashFlowCategory>,
    #[serde(default)]
    is_1099_reportable: bool,
    parent_id: Option<Uuid>,
    counterparty_company_id: Option<Uuid>,
    #[serde(default)]
    faces_owner: bool,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = validate_name(&input.name)?;
    account::validate_sub_type(input.account_type, input.sub_type).map_err(rule_err)?;
    account::validate_intercompany(
        &cx.company_id,
        input.counterparty_company_id.as_ref(),
        input.faces_owner,
    )
    .map_err(rule_err)?;

    if let Some(pid) = input.parent_id
        && accounts::get_by_id(&mut cx.tx, pid).await?.is_none()
    {
        return Err(CommandError::refused("parent_not_found", "parent account not found"));
    }
    if let Some(cid) = input.counterparty_company_id {
        ensure_counterparty_accessible(cx, cid).await?;
    }

    let number = match input.number {
        Some(ref raw) => validate_number(raw)?.to_owned(),
        None => {
            let existing = accounts::list_numbers(&mut cx.tx).await?;
            account::next_available_number(input.account_type, existing.iter().map(String::as_str)).map_err(rule_err)?
        }
    };
    let normal_balance = account::resolve_normal_balance(input.account_type, input.normal_balance);

    let acct = accounts::create(
        &mut cx.tx,
        cx.company_id,
        NewAccount {
            number: &number,
            name,
            account_type: input.account_type,
            sub_type: input.sub_type,
            normal_balance,
            cash_flow_category: input.cash_flow_category,
            is_1099_reportable: input.is_1099_reportable,
            parent_id: input.parent_id,
            counterparty_company_id: input.counterparty_company_id,
            faces_owner: input.faces_owner,
        },
        cx.now,
    )
    .await
    .map_err(|e| write_err(e, &number))?;

    cx.emit("account.created", Some(acct.id), json!({ "account": acct }))
        .await?;
    Ok(json!({ "account": acct }))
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    number: Option<String>,
    account_type: Option<AccountType>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    sub_type: Option<Option<AccountSubType>>,
    normal_balance: Option<NormalBalance>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    cash_flow_category: Option<Option<CashFlowCategory>>,
    is_1099_reportable: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    parent_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    counterparty_company_id: Option<Option<Uuid>>,
    faces_owner: Option<bool>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = accounts::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;

    let name = match input.name {
        Some(ref raw) => validate_name(raw)?,
        None => before.name.as_str(),
    };
    let number = match input.number {
        Some(ref raw) => validate_number(raw)?,
        None => before.number.as_str(),
    };
    let account_type = input.account_type.unwrap_or(before.account_type);
    let type_changed = account_type != before.account_type;
    let normal_balance = match input.normal_balance {
        Some(nb) => nb,
        // Fix Rails "Don't carry over": when account_type changes without an
        // explicit normal_balance, recompute from the new type so they agree.
        None if type_changed => account_type.default_normal_balance(),
        None => before.normal_balance,
    };
    let nb_changed = normal_balance != before.normal_balance;

    if (type_changed || nb_changed) && accounts::has_journal_lines(&mut cx.tx, before.id).await? {
        return Err(CommandError::refused(
            "account_has_journal_lines",
            "cannot change account_type or normal_balance on an account with journal lines",
        ));
    }

    let sub_type = input.sub_type.unwrap_or(before.sub_type);
    let cash_flow_category = input.cash_flow_category.unwrap_or(before.cash_flow_category);
    let is_1099_reportable = input.is_1099_reportable.unwrap_or(before.is_1099_reportable);
    let parent_id = input.parent_id.unwrap_or(before.parent_id);
    let counterparty_company_id = input.counterparty_company_id.unwrap_or(before.counterparty_company_id);
    let faces_owner = input.faces_owner.unwrap_or(before.faces_owner);

    account::validate_sub_type(account_type, sub_type).map_err(rule_err)?;
    account::validate_intercompany(&cx.company_id, counterparty_company_id.as_ref(), faces_owner).map_err(rule_err)?;

    if parent_id != before.parent_id
        && let Some(pid) = parent_id
    {
        if accounts::get_by_id(&mut cx.tx, pid).await?.is_none() {
            return Err(CommandError::refused("parent_not_found", "parent account not found"));
        }
        if accounts::is_ancestor(&mut cx.tx, before.id, pid).await? {
            return Err(CommandError::refused(
                "parent_cycle",
                "parent account cannot be this account or one of its descendants",
            ));
        }
    }

    if counterparty_company_id != before.counterparty_company_id
        && let Some(cid) = counterparty_company_id
    {
        ensure_counterparty_accessible(cx, cid).await?;
    }

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name.to_owned());
    record_change(&mut changes, "number", &before.number, &number.to_owned());
    record_change(&mut changes, "account_type", &before.account_type, &account_type);
    record_change(&mut changes, "sub_type", &before.sub_type, &sub_type);
    record_change(&mut changes, "normal_balance", &before.normal_balance, &normal_balance);
    record_change(
        &mut changes,
        "cash_flow_category",
        &before.cash_flow_category,
        &cash_flow_category,
    );
    record_change(
        &mut changes,
        "is_1099_reportable",
        &before.is_1099_reportable,
        &is_1099_reportable,
    );
    record_change(&mut changes, "parent_id", &before.parent_id, &parent_id);
    record_change(
        &mut changes,
        "counterparty_company_id",
        &before.counterparty_company_id,
        &counterparty_company_id,
    );
    record_change(&mut changes, "faces_owner", &before.faces_owner, &faces_owner);

    if changes.is_empty() {
        return Err(CommandError::NoChange("account.update"));
    }

    let after = accounts::update(
        &mut cx.tx,
        before.id,
        UpdateAccount {
            number,
            name,
            account_type,
            sub_type,
            normal_balance,
            cash_flow_category,
            is_1099_reportable,
            parent_id,
            counterparty_company_id,
            faces_owner,
        },
        cx.now,
    )
    .await
    .map_err(|e| write_err(e, number))?
    .ok_or(CommandError::NotFound("account"))?;

    cx.emit("account.updated", Some(after.id), json!({ "changes": changes }))
        .await?;
    Ok(json!({ "account": after }))
}

fn record_change<T: PartialEq + serde::Serialize>(changes: &mut Map<String, Value>, field: &str, from: &T, to: &T) {
    if from != to {
        changes.insert(field.to_owned(), json!({ "from": from, "to": to }));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn set_active(cx: &mut Cx<'_>, input: IdInput, active: bool) -> Result<Value, CommandError> {
    let before = accounts::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;

    if before.active == active {
        return Err(CommandError::NoChange(cx.spec.name));
    }

    if !active {
        let balance = accounts::posted_balance(&mut cx.tx, before.id).await?;
        if !balance.is_zero() {
            return Err(CommandError::refused(
                "account_has_balance",
                "cannot deactivate an account with a non-zero balance",
            ));
        }
    }

    let updated = accounts::set_active(&mut cx.tx, before.id, active, cx.now)
        .await?
        .ok_or(CommandError::NoChange(cx.spec.name))?;

    let kind = if active {
        "account.reactivated"
    } else {
        "account.deactivated"
    };
    cx.emit(
        kind,
        Some(updated.id),
        json!({ "number": updated.number, "name": updated.name }),
    )
    .await?;
    Ok(json!({ "account": updated }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = accounts::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;

    if accounts::has_journal_lines(&mut cx.tx, before.id).await? {
        return Err(CommandError::Conflict(
            "cannot delete account with journal lines".into(),
        ));
    }

    let unlinked_children = accounts::count_children(&mut cx.tx, before.id).await?;
    if !accounts::delete(&mut cx.tx, before.id).await? {
        return Err(CommandError::NotFound("account"));
    }

    cx.emit(
        "account.deleted",
        Some(before.id),
        json!({
            "number": before.number,
            "name": before.name,
            "unlinked_children": unlinked_children,
        }),
    )
    .await?;
    Ok(json!({ "deleted": before, "unlinked_children": unlinked_children }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkImportInput {
    accounts: Vec<BulkImportRow>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BulkImportRow {
    #[serde(default)]
    name: String,
    account_type: Option<String>,
    sub_type: Option<String>,
    number: Option<String>,
}

#[derive(Serialize)]
struct SkippedAccount {
    row: usize,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<String>,
    code: &'static str,
    reason: String,
}

async fn bulk_import(cx: &mut Cx<'_>, input: BulkImportInput) -> Result<Value, CommandError> {
    if !access::lock_company(&mut cx.tx, cx.company_id).await? {
        return Err(CommandError::NotFound("company"));
    }

    let mut existing_numbers = accounts::list_numbers(&mut cx.tx).await?;
    let mut existing_number_set: HashSet<String> = existing_numbers.iter().cloned().collect();
    let mut existing_names: HashSet<String> = accounts::list_names_lower(&mut cx.tx).await?.into_iter().collect();

    let mut created = Vec::new();
    let mut skipped = Vec::new();

    for (row_idx, row) in input.accounts.into_iter().enumerate() {
        let name = row.name.trim();
        if name.is_empty() {
            continue;
        }
        let supplied_number = row
            .number
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        if name.chars().count() > 200 {
            skipped.push(SkippedAccount {
                row: row_idx,
                name: name.to_owned(),
                number: supplied_number,
                code: "invalid_name",
                reason: "name must be 1-200 characters".into(),
            });
            continue;
        }

        let name_lower = name.to_lowercase();
        if existing_names.contains(&name_lower) {
            skipped.push(SkippedAccount {
                row: row_idx,
                name: name.to_owned(),
                number: supplied_number,
                code: "already_exists",
                reason: "already exists".into(),
            });
            continue;
        }

        let account_type = match row.account_type.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match AccountType::parse(raw) {
                Some(ty) => ty,
                None => {
                    skipped.push(SkippedAccount {
                        row: row_idx,
                        name: name.to_owned(),
                        number: supplied_number,
                        code: "invalid_account_type",
                        reason: format!("unknown account_type: {raw:?}"),
                    });
                    continue;
                }
            },
            None => {
                skipped.push(SkippedAccount {
                    row: row_idx,
                    name: name.to_owned(),
                    number: supplied_number,
                    code: "invalid_account_type",
                    reason: "account_type is required".into(),
                });
                continue;
            }
        };

        let sub_type = match row.sub_type.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match AccountSubType::parse(raw) {
                Some(sub) => {
                    if let Err(err) = account::validate_sub_type(account_type, Some(sub)) {
                        skipped.push(SkippedAccount {
                            row: row_idx,
                            name: name.to_owned(),
                            number: supplied_number,
                            code: err.code(),
                            reason: err.to_string(),
                        });
                        continue;
                    }
                    Some(sub)
                }
                None => {
                    skipped.push(SkippedAccount {
                        row: row_idx,
                        name: name.to_owned(),
                        number: supplied_number,
                        code: "invalid_sub_type",
                        reason: format!("unknown sub_type: {raw:?}"),
                    });
                    continue;
                }
            },
            None => None,
        };

        let number = match supplied_number {
            Some(num) => {
                if num.chars().count() > 50 {
                    skipped.push(SkippedAccount {
                        row: row_idx,
                        name: name.to_owned(),
                        number: Some(num),
                        code: "invalid_number",
                        reason: "number must be 1-50 characters".into(),
                    });
                    continue;
                }
                // Fix Rails "Don't carry over": report number collisions explicitly
                // instead of silently assigning a different number.
                if existing_number_set.contains(&num) {
                    skipped.push(SkippedAccount {
                        row: row_idx,
                        name: name.to_owned(),
                        number: Some(num.clone()),
                        code: "duplicate_account_number",
                        reason: format!("account number {num} already exists"),
                    });
                    continue;
                }
                num
            }
            None => match account::next_available_number(account_type, existing_numbers.iter().map(String::as_str)) {
                Ok(num) => num,
                Err(err) => {
                    skipped.push(SkippedAccount {
                        row: row_idx,
                        name: name.to_owned(),
                        number: None,
                        code: err.code(),
                        reason: err.to_string(),
                    });
                    continue;
                }
            },
        };

        let normal_balance = account_type.default_normal_balance();
        match accounts::create_in_savepoint(
            &mut cx.tx,
            cx.company_id,
            NewAccount {
                number: &number,
                name,
                account_type,
                sub_type,
                normal_balance,
                cash_flow_category: None,
                is_1099_reportable: false,
                parent_id: None,
                counterparty_company_id: None,
                faces_owner: false,
            },
            cx.now,
        )
        .await
        {
            Ok(acct) => {
                existing_names.insert(name_lower);
                existing_number_set.insert(acct.number.clone());
                existing_numbers.push(acct.number.clone());
                created.push(acct);
            }
            Err(WriteError::DuplicateNumber) => {
                skipped.push(SkippedAccount {
                    row: row_idx,
                    name: name.to_owned(),
                    number: Some(number.clone()),
                    code: "duplicate_account_number",
                    reason: format!("account number {number} already exists"),
                });
            }
            Err(WriteError::DuplicateAccountsPayable) => {
                skipped.push(SkippedAccount {
                    row: row_idx,
                    name: name.to_owned(),
                    number: Some(number),
                    code: "duplicate_accounts_payable",
                    reason: "company already has an accounts_payable account".into(),
                });
            }
            Err(WriteError::Db(err)) => return Err(CommandError::Internal(err)),
        }
    }

    if created.is_empty() && skipped.is_empty() {
        return Err(CommandError::NoChange("account.bulk_import"));
    }

    let created_ids: Vec<Uuid> = created.iter().map(|a| a.id).collect();
    cx.emit(
        "account.bulk_imported",
        Some(cx.company_id),
        json!({
            "created_count": created.len(),
            "skipped_count": skipped.len(),
            "created_account_ids": created_ids,
        }),
    )
    .await?;

    Ok(json!({
        "created_count": created.len(),
        "skipped_count": skipped.len(),
        "created": created,
        "skipped": skipped,
    }))
}
