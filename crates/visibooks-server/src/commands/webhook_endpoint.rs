//! Outbound webhook endpoint management commands (`webhook_endpoint.*`, issue #85).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::webhook::{
    WebhookEndpointStatus, WebhookValidationError, normalize_optional_description, normalize_optional_owner_source,
    validate_subscribed_events,
};
use visibooks_store::new_id;
use visibooks_store::webhooks::{self as store_wh, NewWebhookEndpoint, UpdateWebhookEndpoint, WebhookEndpoint};

use super::{CommandError, Cx, parse};
use crate::webhook_client::{
    EndpointUrlCheckError, WebhookSecretCipher, generate_webhook_secret, validate_and_resolve_endpoint_url,
};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "webhook_endpoint.list" => list(cx, parse(input)?).await,
        "webhook_endpoint.get" => get(cx, parse(input)?).await,
        "webhook_endpoint.create" => create(cx, parse(input)?).await,
        "webhook_endpoint.update" => update(cx, parse(input)?).await,
        "webhook_endpoint.pause" => pause(cx, parse(input)?).await,
        "webhook_endpoint.resume" => resume(cx, parse(input)?).await,
        "webhook_endpoint.delete" => delete(cx, parse(input)?).await,
        "webhook_endpoint.rotate_secret" => rotate_secret(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

/// Safe public projection of a webhook endpoint. Never includes signing secrets.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct WebhookEndpointView {
    pub id: Uuid,
    pub url: String,
    pub description: Option<String>,
    pub events: Vec<String>,
    pub status: WebhookEndpointStatus,
    pub owner_source: Option<String>,
    pub consecutive_failures: i32,
    pub last_delivery_at: Option<DateTime<Utc>>,
    pub disabled_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<WebhookEndpoint> for WebhookEndpointView {
    fn from(ep: WebhookEndpoint) -> Self {
        Self {
            id: ep.id,
            url: ep.url,
            description: ep.description,
            events: ep.events,
            status: ep.status,
            owner_source: ep.owner_source,
            consecutive_failures: ep.consecutive_failures,
            last_delivery_at: ep.last_delivery_at,
            disabled_at: ep.disabled_at,
            created_at: ep.created_at,
            updated_at: ep.updated_at,
        }
    }
}

fn map_validation_err(err: WebhookValidationError) -> CommandError {
    CommandError::refused(err.code(), err.to_string())
}

fn map_url_check_err(err: EndpointUrlCheckError) -> CommandError {
    match err {
        EndpointUrlCheckError::Validation(v) => map_validation_err(v),
        EndpointUrlCheckError::DnsFailed(msg) => {
            CommandError::refused("webhook_url_unresolvable", format!("DNS lookup failed: {msg}"))
        }
    }
}

fn deserialize_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<WebhookEndpointStatus>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let endpoints: Vec<WebhookEndpointView> = store_wh::list_endpoints(&mut cx.tx, input.status)
        .await?
        .into_iter()
        .map(WebhookEndpointView::from)
        .collect();
    Ok(json!({ "webhook_endpoints": endpoints }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let ep = store_wh::get_endpoint_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("webhook_endpoint"))?;
    Ok(json!({ "webhook_endpoint": WebhookEndpointView::from(ep) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    url: String,
    events: Vec<String>,
    description: Option<String>,
    owner_source: Option<String>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let (url, _addrs) = validate_and_resolve_endpoint_url(cx.webhook_http.as_ref(), &input.url)
        .await
        .map_err(map_url_check_err)?;
    let events = validate_subscribed_events(&input.events).map_err(map_validation_err)?;
    let description = normalize_optional_description(input.description.as_deref()).map_err(map_validation_err)?;
    let owner_source = normalize_optional_owner_source(input.owner_source.as_deref()).map_err(map_validation_err)?;

    let endpoint_id = new_id();
    let raw_secret = generate_webhook_secret().map_err(CommandError::Internal)?;
    let secret_cipher = WebhookSecretCipher::from_credential_cipher(cx.credential_cipher);
    let ciphertext = secret_cipher
        .encrypt(cx.company_id, endpoint_id, &raw_secret)
        .map_err(CommandError::Internal)?;

    // Record the event-log head so newly created endpoints only receive events
    // committed after their creation (never historical replay).
    let head_event_id = store_wh::max_event_id(&mut cx.tx).await?;
    store_wh::ensure_cursor_initialized(&mut cx.tx, cx.company_id, head_event_id, cx.now).await?;

    let created = store_wh::create_endpoint(
        &mut cx.tx,
        cx.company_id,
        NewWebhookEndpoint {
            id: endpoint_id,
            url: &url,
            description: description.as_deref(),
            events: &events,
            owner_source: owner_source.as_deref(),
            secret_ciphertext: &ciphertext,
            created_after_event_id: head_event_id,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "webhook_endpoint.created",
        Some(created.id),
        json!({
            "webhook_endpoint_id": created.id,
            "url": created.url,
            "events": created.events,
            "owner_source": created.owner_source,
        }),
    )
    .await?;

    let view = WebhookEndpointView::from(created);
    if cx.preview {
        Ok(json!({ "webhook_endpoint": view }))
    } else {
        Ok(json!({
            "webhook_endpoint": view,
            "secret": raw_secret,
        }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    url: Option<String>,
    events: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    owner_source: Option<Option<String>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = store_wh::get_endpoint_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    let url = match input.url {
        Some(raw) => {
            let (normalized, _addrs) = validate_and_resolve_endpoint_url(cx.webhook_http.as_ref(), &raw)
                .await
                .map_err(map_url_check_err)?;
            normalized
        }
        None => before.url.clone(),
    };
    let events = match input.events {
        Some(raw) => validate_subscribed_events(&raw).map_err(map_validation_err)?,
        None => before.events.clone(),
    };
    let description = match input.description {
        Some(patch) => normalize_optional_description(patch.as_deref()).map_err(map_validation_err)?,
        None => before.description.clone(),
    };
    let owner_source = match input.owner_source {
        Some(patch) => normalize_optional_owner_source(patch.as_deref()).map_err(map_validation_err)?,
        None => before.owner_source.clone(),
    };

    if url == before.url
        && events == before.events
        && description == before.description
        && owner_source == before.owner_source
    {
        return Err(CommandError::NoChange("webhook_endpoint.update"));
    }

    let updated = store_wh::update_endpoint(
        &mut cx.tx,
        before.id,
        UpdateWebhookEndpoint {
            url: &url,
            description: description.as_deref(),
            events: &events,
            owner_source: owner_source.as_deref(),
        },
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    cx.emit(
        "webhook_endpoint.updated",
        Some(updated.id),
        json!({
            "webhook_endpoint_id": updated.id,
            "url": updated.url,
            "events": updated.events,
            "owner_source": updated.owner_source,
        }),
    )
    .await?;

    Ok(json!({ "webhook_endpoint": WebhookEndpointView::from(updated) }))
}

async fn pause(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_wh::get_endpoint_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    match before.status {
        WebhookEndpointStatus::Paused => return Err(CommandError::NoChange("webhook_endpoint.pause")),
        WebhookEndpointStatus::Disabled => {
            return Err(CommandError::refused(
                "endpoint_disabled",
                "disabled endpoint cannot be paused; resume it first",
            ));
        }
        WebhookEndpointStatus::Active => {}
    }

    let updated = store_wh::set_endpoint_status(
        &mut cx.tx,
        before.id,
        WebhookEndpointStatus::Paused,
        false,
        None,
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    cx.emit(
        "webhook_endpoint.paused",
        Some(updated.id),
        json!({ "webhook_endpoint_id": updated.id }),
    )
    .await?;

    Ok(json!({ "webhook_endpoint": WebhookEndpointView::from(updated) }))
}

async fn resume(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_wh::get_endpoint_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    if before.status == WebhookEndpointStatus::Active {
        return Err(CommandError::NoChange("webhook_endpoint.resume"));
    }

    // Advance this endpoint's watermark to the current event-log head so
    // events committed while it was paused or disabled are never replayed
    // retroactively upon resume (without touching other endpoints' cursor).
    let head_event_id = store_wh::max_event_id(&mut cx.tx).await?;
    let updated = store_wh::set_endpoint_status(
        &mut cx.tx,
        before.id,
        WebhookEndpointStatus::Active,
        true,
        Some(head_event_id),
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    cx.emit(
        "webhook_endpoint.resumed",
        Some(updated.id),
        json!({
            "webhook_endpoint_id": updated.id,
            "previous_status": before.status,
            "previous_consecutive_failures": before.consecutive_failures,
        }),
    )
    .await?;

    Ok(json!({ "webhook_endpoint": WebhookEndpointView::from(updated) }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_wh::get_endpoint_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    store_wh::delete_endpoint(&mut cx.tx, before.id).await?;

    cx.emit(
        "webhook_endpoint.deleted",
        Some(before.id),
        json!({
            "webhook_endpoint_id": before.id,
            "url": before.url,
        }),
    )
    .await?;

    Ok(json!({
        "deleted": true,
        "webhook_endpoint_id": before.id,
    }))
}

async fn rotate_secret(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = store_wh::get_endpoint_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    let raw_secret = generate_webhook_secret().map_err(CommandError::Internal)?;
    let secret_cipher = WebhookSecretCipher::from_credential_cipher(cx.credential_cipher);
    let ciphertext = secret_cipher
        .encrypt(cx.company_id, before.id, &raw_secret)
        .map_err(CommandError::Internal)?;

    let updated = store_wh::rotate_endpoint_secret(&mut cx.tx, before.id, &ciphertext, cx.now)
        .await?
        .ok_or(CommandError::NotFound("webhook_endpoint"))?;

    cx.emit(
        "webhook_endpoint.secret_rotated",
        Some(updated.id),
        json!({ "webhook_endpoint_id": updated.id }),
    )
    .await?;

    let view = WebhookEndpointView::from(updated);
    if cx.preview {
        Ok(json!({ "webhook_endpoint": view }))
    } else {
        Ok(json!({
            "webhook_endpoint": view,
            "secret": raw_secret,
        }))
    }
}
