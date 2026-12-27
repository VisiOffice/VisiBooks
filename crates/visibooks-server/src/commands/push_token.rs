//! Per-user mobile device push token commands (`push_token.list`,
//! `push_token.register`, `push_token.remove`) for the signed-in person only
//! (issue #111).

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::notification::{PushPlatform, normalize_device_name, validate_expo_push_token};
use visibooks_store::notifications as store_notif;

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "push_token.list" => list(cx, parse(input)?).await,
        "push_token.register" => register(cx, parse(input)?).await,
        "push_token.remove" => remove(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn require_person(actor: &Actor, command: &'static str) -> Result<Uuid, CommandError> {
    match *actor {
        Actor::Person { person_id } => Ok(person_id),
        Actor::Agent { .. } | Actor::System => Err(CommandError::PersonOnly(command)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

async fn list(cx: &mut Cx<'_>, _input: EmptyInput) -> Result<Value, CommandError> {
    let person_id = require_person(cx.actor, "push_token.list")?;
    let tokens = store_notif::list_push_tokens_for_person(&mut cx.tx, person_id).await?;
    Ok(json!({ "push_tokens": tokens }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterInput {
    token: String,
    platform: Option<PushPlatform>,
    device_name: Option<String>,
}

async fn register(cx: &mut Cx<'_>, input: RegisterInput) -> Result<Value, CommandError> {
    let person_id = require_person(cx.actor, "push_token.register")?;
    let token = validate_expo_push_token(&input.token).map_err(|e| CommandError::Invalid(e.to_string()))?;
    let device_name =
        normalize_device_name(input.device_name.as_deref()).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let row = store_notif::upsert_push_token(
        &mut cx.tx,
        person_id,
        &token,
        input.platform,
        device_name.as_deref(),
        cx.now,
    )
    .await?;

    cx.emit(
        "push_token.registered",
        Some(row.id),
        json!({
            "push_token_id": row.id,
            "person_id": person_id,
            "platform": row.platform,
            "device_name": row.device_name,
        }),
    )
    .await?;

    Ok(json!({ "push_token": row }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveInput {
    id: Option<Uuid>,
    token: Option<String>,
}

async fn remove(cx: &mut Cx<'_>, input: RemoveInput) -> Result<Value, CommandError> {
    let person_id = require_person(cx.actor, "push_token.remove")?;
    let removed = match (input.id, input.token.as_deref()) {
        (Some(id), None) => store_notif::remove_push_token_by_id(&mut cx.tx, person_id, id).await?,
        (None, Some(raw_token)) => {
            let trimmed = raw_token.trim();
            if trimmed.is_empty() {
                return Err(CommandError::Invalid("token must not be empty".into()));
            }
            store_notif::remove_push_token_by_value(&mut cx.tx, person_id, trimmed).await?
        }
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid("provide either id or token, not both".into()));
        }
        (None, None) => {
            return Err(CommandError::Invalid("provide either id or token".into()));
        }
    };

    let removed = removed.ok_or(CommandError::NotFound("push_token"))?;

    cx.emit(
        "push_token.removed",
        Some(removed.id),
        json!({
            "push_token_id": removed.id,
            "person_id": person_id,
        }),
    )
    .await?;

    Ok(json!({
        "removed": true,
        "push_token": removed,
    }))
}
