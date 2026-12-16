use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::AccountType;
use visibooks_domain::service::{self, MAX_DESCRIPTION_CHARS, MAX_EXTERNAL_CHARS, ServiceValidationError};
use visibooks_store::accounts;
use visibooks_store::services::{self, NewService, ServiceFilter, UpdateService, WriteError};
use visibooks_store::tax_rates;

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "service.list" => list(cx, parse(input)?).await,
        "service.get" => get(cx, parse(input)?).await,
        "service.create" => create(cx, parse(input)?).await,
        "service.update" => update(cx, parse(input)?).await,
        "service.archive" => archive(cx, parse(input)?).await,
        "service.unarchive" => unarchive(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn validation_err(e: ServiceValidationError) -> CommandError {
    CommandError::Invalid(e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateName => CommandError::refused(
            "duplicate_service_name",
            "a service with this name already exists in this company",
        ),
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "a service with this source and external_id already exists in this company",
        ),
        WriteError::NotRevenueAccount => CommandError::refused(
            "not_revenue_account",
            "revenue_account_id must reference a revenue account",
        ),
        WriteError::UnknownTaxRate => CommandError::refused("tax_rate_not_found", "tax rate not found"),
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

async fn ensure_revenue_account(cx: &mut Cx<'_>, acct_id: Uuid) -> Result<(), CommandError> {
    let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
        return Err(CommandError::refused("account_not_found", "revenue account not found"));
    };
    if acct.account_type != AccountType::Revenue {
        return Err(CommandError::refused(
            "not_revenue_account",
            format!(
                "account '{}' has type {}, expected revenue",
                acct.name, acct.account_type
            ),
        ));
    }
    Ok(())
}

/// A service's default tax rate must exist, be charged on sales, and be active.
async fn ensure_sales_tax_rate(cx: &mut Cx<'_>, tax_rate_id: Uuid) -> Result<(), CommandError> {
    let Some(rate) = tax_rates::get_by_id(&mut cx.tx, tax_rate_id).await? else {
        return Err(CommandError::refused("tax_rate_not_found", "tax rate not found"));
    };
    if !rate.kind.charged_on_sales() {
        return Err(CommandError::refused(
            "tax_rate_not_for_sales",
            format!("tax rate '{}' is charged on purchases only", rate.name),
        ));
    }
    if rate.archived_at.is_some() {
        return Err(CommandError::refused(
            "tax_rate_archived",
            format!("tax rate '{}' is archived", rate.name),
        ));
    }
    Ok(())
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
    #[serde(default)]
    include_archived: bool,
    query: Option<String>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let services = services::list(
        &mut cx.tx,
        ServiceFilter {
            include_archived: input.include_archived,
            query: input.query.as_deref(),
        },
    )
    .await?;
    Ok(json!({ "services": services }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let service = services::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("service"))?;
    Ok(json!({ "service": service }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    description: Option<String>,
    default_unit_price_cents: Option<Cents>,
    revenue_account_id: Option<Uuid>,
    default_tax_rate_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = service::normalize_name(&input.name).map_err(validation_err)?;
    let description =
        service::normalize_optional_text(input.description.as_deref(), "description", MAX_DESCRIPTION_CHARS)
            .map_err(validation_err)?;
    let default_unit_price_cents =
        service::validate_default_unit_price(input.default_unit_price_cents).map_err(validation_err)?;
    let source = service::normalize_optional_text(input.source.as_deref(), "source", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;
    let external_id = service::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;

    if let Some(acct_id) = input.revenue_account_id {
        ensure_revenue_account(cx, acct_id).await?;
    }
    if let Some(tax_rate_id) = input.default_tax_rate_id {
        ensure_sales_tax_rate(cx, tax_rate_id).await?;
    }

    let created = services::create(
        &mut cx.tx,
        cx.company_id,
        NewService {
            name,
            description: description.as_deref(),
            default_unit_price_cents,
            revenue_account_id: input.revenue_account_id,
            default_tax_rate_id: input.default_tax_rate_id,
            source: source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    cx.emit("service.created", Some(created.id), json!({ "service": &created }))
        .await?;
    Ok(json!({ "service": created }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_unit_price_cents: Option<Option<Cents>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    revenue_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_tax_rate_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = services::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("service"))?;

    let name = match input.name {
        Some(ref raw) => service::normalize_name(raw).map_err(validation_err)?,
        None => before.name.as_str(),
    };
    let description = match input.description {
        Some(raw) => service::normalize_optional_text(raw.as_deref(), "description", MAX_DESCRIPTION_CHARS)
            .map_err(validation_err)?,
        None => before.description.clone(),
    };
    let default_unit_price_cents = match input.default_unit_price_cents {
        Some(raw) => service::validate_default_unit_price(raw).map_err(validation_err)?,
        None => before.default_unit_price_cents,
    };
    let revenue_account_id = input.revenue_account_id.unwrap_or(before.revenue_account_id);
    let default_tax_rate_id = input.default_tax_rate_id.unwrap_or(before.default_tax_rate_id);
    if let Some(tax_rate_id) = default_tax_rate_id
        && default_tax_rate_id != before.default_tax_rate_id
    {
        ensure_sales_tax_rate(cx, tax_rate_id).await?;
    }
    let source = match input.source {
        Some(raw) => {
            service::normalize_optional_text(raw.as_deref(), "source", MAX_EXTERNAL_CHARS).map_err(validation_err)?
        }
        None => before.source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => service::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_id.clone(),
    };

    if revenue_account_id != before.revenue_account_id
        && let Some(acct_id) = revenue_account_id
    {
        ensure_revenue_account(cx, acct_id).await?;
    }

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name.to_owned());
    record_change(&mut changes, "description", &before.description, &description);
    record_change(
        &mut changes,
        "default_unit_price_cents",
        &before.default_unit_price_cents,
        &default_unit_price_cents,
    );
    record_change(
        &mut changes,
        "revenue_account_id",
        &before.revenue_account_id,
        &revenue_account_id,
    );
    record_change(
        &mut changes,
        "default_tax_rate_id",
        &before.default_tax_rate_id,
        &default_tax_rate_id,
    );
    record_change(&mut changes, "source", &before.source, &source);
    record_change(&mut changes, "external_id", &before.external_id, &external_id);

    if changes.is_empty() {
        return Err(CommandError::NoChange("service.update"));
    }

    let updated = services::update(
        &mut cx.tx,
        before.id,
        UpdateService {
            name,
            description: description.as_deref(),
            default_unit_price_cents,
            revenue_account_id,
            default_tax_rate_id,
            source: source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("service"))?;

    cx.emit(
        "service.updated",
        Some(updated.id),
        json!({ "service_id": updated.id, "changes": changes }),
    )
    .await?;
    Ok(json!({ "service": updated }))
}

async fn archive(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = services::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("service"))?;
    if before.archived_at.is_some() {
        return Err(CommandError::NoChange("service.archive"));
    }

    let updated = services::set_archived(&mut cx.tx, before.id, Some(cx.now), cx.now)
        .await?
        .ok_or(CommandError::NotFound("service"))?;

    cx.emit(
        "service.archived",
        Some(updated.id),
        json!({ "service_id": updated.id, "archived_at": updated.archived_at }),
    )
    .await?;
    Ok(json!({ "service": updated }))
}

async fn unarchive(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = services::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("service"))?;
    if before.archived_at.is_none() {
        return Err(CommandError::NoChange("service.unarchive"));
    }

    let updated = services::set_archived(&mut cx.tx, before.id, None, cx.now)
        .await?
        .ok_or(CommandError::NotFound("service"))?;

    cx.emit(
        "service.unarchived",
        Some(updated.id),
        json!({ "service_id": updated.id }),
    )
    .await?;
    Ok(json!({ "service": updated }))
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}
