use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::tax_rate::{self, MAX_EXTERNAL_CHARS, TaxRateKind, TaxRateRuleError, TaxSide};
use visibooks_store::accounts;
use visibooks_store::tax_rates::{self, NewTaxRate, TaxRateFilter, UpdateTaxRate, WriteError};

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "tax_rate.list" => list(cx, parse(input)?).await,
        "tax_rate.get" => get(cx, parse(input)?).await,
        "tax_rate.create" => create(cx, parse(input)?).await,
        "tax_rate.update" => update(cx, parse(input)?).await,
        "tax_rate.archive" => archive(cx, parse(input)?).await,
        "tax_rate.unarchive" => unarchive(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn rule_err(e: TaxRateRuleError) -> CommandError {
    if e.is_input_error() {
        CommandError::Invalid(e.to_string())
    } else {
        CommandError::refused(e.code(), e.to_string())
    }
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateNameRate => CommandError::refused(
            "duplicate_tax_rate",
            "a tax rate with this name and rate already exists in this company",
        ),
        WriteError::DefaultAlreadySet(TaxSide::Sales) => CommandError::refused(
            "default_already_set",
            "another active tax rate is already the default for sales",
        ),
        WriteError::DefaultAlreadySet(TaxSide::Purchase) => CommandError::refused(
            "default_already_set",
            "another active tax rate is already the default for purchases",
        ),
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "a tax rate with this source and external_id already exists in this company",
        ),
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    side: Option<TaxSide>,
    #[serde(default)]
    include_archived: bool,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let tax_rates = tax_rates::list(
        &mut cx.tx,
        TaxRateFilter {
            side: input.side,
            include_archived: input.include_archived,
        },
    )
    .await?;
    Ok(json!({ "tax_rates": tax_rates }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let tax_rate = tax_rates::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("tax_rate"))?;
    Ok(json!({ "tax_rate": tax_rate }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    rate_millipercent: i32,
    #[serde(default)]
    kind: TaxRateKind,
    #[serde(default)]
    recoverable: bool,
    collected_account_id: Option<Uuid>,
    reclaimable_account_id: Option<Uuid>,
    #[serde(default)]
    is_default: bool,
    source: Option<String>,
    external_id: Option<String>,
}

async fn ensure_account_exists(cx: &mut Cx<'_>, account_id: Option<Uuid>, label: &str) -> Result<(), CommandError> {
    if let Some(acct_id) = account_id
        && accounts::get_by_id(&mut cx.tx, acct_id).await?.is_none()
    {
        return Err(CommandError::refused(
            "account_not_found",
            format!("{label} account not found"),
        ));
    }
    Ok(())
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = tax_rate::normalize_name(&input.name).map_err(rule_err)?;
    tax_rate::validate_tax_rate(
        input.kind,
        input.rate_millipercent,
        input.recoverable,
        input.reclaimable_account_id,
    )
    .map_err(rule_err)?;
    let source =
        tax_rate::normalize_optional_text(input.source.as_deref(), "source", MAX_EXTERNAL_CHARS).map_err(rule_err)?;
    let external_id =
        tax_rate::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(rule_err)?;

    ensure_account_exists(cx, input.collected_account_id, "collected").await?;
    ensure_account_exists(cx, input.reclaimable_account_id, "reclaimable").await?;

    let created = tax_rates::create(
        &mut cx.tx,
        cx.company_id,
        NewTaxRate {
            name,
            rate_millipercent: input.rate_millipercent,
            kind: input.kind,
            recoverable: input.recoverable,
            collected_account_id: input.collected_account_id,
            reclaimable_account_id: input.reclaimable_account_id,
            is_default: input.is_default,
            source: source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    cx.emit("tax_rate.created", Some(created.id), json!({ "tax_rate": &created }))
        .await?;
    Ok(json!({ "tax_rate": created }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    rate_millipercent: Option<i32>,
    kind: Option<TaxRateKind>,
    recoverable: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    collected_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    reclaimable_account_id: Option<Option<Uuid>>,
    is_default: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = tax_rates::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("tax_rate"))?;

    let name = match input.name {
        Some(ref raw) => tax_rate::normalize_name(raw).map_err(rule_err)?,
        None => before.name.as_str(),
    };
    let rate_millipercent = input.rate_millipercent.unwrap_or(before.rate_millipercent);
    let kind = input.kind.unwrap_or(before.kind);
    let recoverable = input.recoverable.unwrap_or(before.recoverable);
    let collected_account_id = input.collected_account_id.unwrap_or(before.collected_account_id);
    let reclaimable_account_id = input.reclaimable_account_id.unwrap_or(before.reclaimable_account_id);
    let is_default = input.is_default.unwrap_or(before.is_default);
    let source = match input.source {
        Some(raw) => {
            tax_rate::normalize_optional_text(raw.as_deref(), "source", MAX_EXTERNAL_CHARS).map_err(rule_err)?
        }
        None => before.source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => {
            tax_rate::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS).map_err(rule_err)?
        }
        None => before.external_id.clone(),
    };

    tax_rate::validate_tax_rate(kind, rate_millipercent, recoverable, reclaimable_account_id).map_err(rule_err)?;

    if before.is_archived() && is_default {
        return Err(CommandError::refused(
            "tax_rate_archived",
            "cannot set an archived tax rate as default; unarchive it first",
        ));
    }

    if collected_account_id != before.collected_account_id {
        ensure_account_exists(cx, collected_account_id, "collected").await?;
    }
    if reclaimable_account_id != before.reclaimable_account_id {
        ensure_account_exists(cx, reclaimable_account_id, "reclaimable").await?;
    }

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name.to_owned());
    record_change(
        &mut changes,
        "rate_millipercent",
        &before.rate_millipercent,
        &rate_millipercent,
    );
    record_change(&mut changes, "kind", &before.kind, &kind);
    record_change(&mut changes, "recoverable", &before.recoverable, &recoverable);
    record_change(
        &mut changes,
        "collected_account_id",
        &before.collected_account_id,
        &collected_account_id,
    );
    record_change(
        &mut changes,
        "reclaimable_account_id",
        &before.reclaimable_account_id,
        &reclaimable_account_id,
    );
    record_change(&mut changes, "is_default", &before.is_default, &is_default);
    record_change(&mut changes, "source", &before.source, &source);
    record_change(&mut changes, "external_id", &before.external_id, &external_id);

    if changes.is_empty() {
        return Err(CommandError::NoChange("tax_rate.update"));
    }

    let updated = tax_rates::update(
        &mut cx.tx,
        before.id,
        UpdateTaxRate {
            name,
            rate_millipercent,
            kind,
            recoverable,
            collected_account_id,
            reclaimable_account_id,
            is_default,
            source: source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("tax_rate"))?;

    cx.emit(
        "tax_rate.updated",
        Some(updated.id),
        json!({ "tax_rate_id": updated.id, "changes": changes }),
    )
    .await?;
    Ok(json!({ "tax_rate": updated }))
}

async fn archive(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = tax_rates::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("tax_rate"))?;
    if before.is_archived() {
        return Err(CommandError::NoChange("tax_rate.archive"));
    }

    let updated = tax_rates::archive(&mut cx.tx, before.id, cx.now)
        .await?
        .ok_or(CommandError::NotFound("tax_rate"))?;

    cx.emit(
        "tax_rate.archived",
        Some(updated.id),
        json!({
            "tax_rate_id": updated.id,
            "archived_at": updated.archived_at,
            "cleared_default": before.is_default,
        }),
    )
    .await?;
    Ok(json!({ "tax_rate": updated }))
}

async fn unarchive(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = tax_rates::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("tax_rate"))?;
    if !before.is_archived() {
        return Err(CommandError::NoChange("tax_rate.unarchive"));
    }

    let updated = tax_rates::unarchive(&mut cx.tx, before.id, cx.now)
        .await?
        .ok_or(CommandError::NotFound("tax_rate"))?;

    cx.emit(
        "tax_rate.unarchived",
        Some(updated.id),
        json!({ "tax_rate_id": updated.id }),
    )
    .await?;
    Ok(json!({ "tax_rate": updated }))
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}
