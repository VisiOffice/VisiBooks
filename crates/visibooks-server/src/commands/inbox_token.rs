//! Admin, person-only inbox token management commands (`inbox_token.get`,
//! `inbox_token.rotate`, `inbox_token.delete`).
//!
//! Backed by the existing `inbox_tokens` table (one active token per company,
//! stored with its SHA-256 hash for unscoped inbound webhook lookup). Raw
//! tokens and full inbox addresses are never written to the event log.

use serde::Deserialize;
use serde_json::{Value, json};
use visibooks_domain::settings as domain_settings;
use visibooks_store::settings::{self, InboxTokenError};

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    let _: Empty = parse(input)?;
    match name {
        "inbox_token.get" => get(cx).await,
        "inbox_token.rotate" => rotate(cx).await,
        "inbox_token.delete" => delete(cx).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn new_inbox_token() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("random bytes");
    hex::encode(bytes)
}

fn map_inbox_token_error(err: InboxTokenError) -> CommandError {
    match err {
        InboxTokenError::AlreadyExists => CommandError::refused(
            "inbox_token_exists",
            "an active inbox token already exists; use inbox_token.rotate to replace it",
        ),
        InboxTokenError::DuplicateHash => CommandError::Conflict("inbox token hash already exists".into()),
        InboxTokenError::Db(e) => CommandError::Internal(e),
    }
}

async fn get(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let active = settings::active_inbox_token(&mut cx.tx, cx.company_id).await?;
    let inbox_email = active
        .as_ref()
        .and_then(|t| t.token.as_deref())
        .map(|token| domain_settings::format_inbox_address(token, cx.inbox_domain));
    Ok(json!({
        "has_inbox_token": active.is_some(),
        "inbox_email": inbox_email,
        "inbox_domain": cx.inbox_domain,
        "created_at": active.as_ref().map(|t| t.created_at),
        "created_by": active.as_ref().and_then(|t| t.created_by),
    }))
}

async fn rotate(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("inbox_token.rotate"));
    };

    let existing = settings::active_inbox_token_for_update(&mut cx.tx, cx.company_id).await?;
    let raw_token = new_inbox_token();

    let record = match existing {
        Some(prev) => {
            let created = settings::rotate_inbox_token(
                &mut cx.tx,
                cx.company_id,
                prev.id,
                &raw_token,
                Some(person_id),
                cx.now,
            )
            .await
            .map_err(map_inbox_token_error)?;
            // Never write the raw token, full address or hash to the event log.
            cx.emit(
                "inbox_token.rotated",
                Some(created.id),
                json!({
                    "previous_token_id": prev.id,
                    "inbox_domain": cx.inbox_domain,
                }),
            )
            .await?;
            created
        }
        None => {
            let created = settings::create_inbox_token(&mut cx.tx, cx.company_id, &raw_token, Some(person_id), cx.now)
                .await
                .map_err(map_inbox_token_error)?;
            // Never write the raw token, full address or hash to the event log.
            cx.emit(
                "inbox_token.created",
                Some(created.id),
                json!({ "inbox_domain": cx.inbox_domain }),
            )
            .await?;
            created
        }
    };

    let inbox_email = domain_settings::format_inbox_address(&raw_token, cx.inbox_domain);
    Ok(json!({
        "has_inbox_token": true,
        "inbox_email": inbox_email,
        "inbox_domain": cx.inbox_domain,
        "created_at": record.created_at,
        "created_by": record.created_by,
    }))
}

async fn delete(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let Actor::Person { .. } = *cx.actor else {
        return Err(CommandError::PersonOnly("inbox_token.delete"));
    };

    let existing = settings::active_inbox_token_for_update(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("inbox_token"))?;

    let revoked = settings::revoke_inbox_token(&mut cx.tx, cx.company_id, existing.id, cx.now).await?;
    if !revoked {
        return Err(CommandError::NotFound("inbox_token"));
    }

    cx.emit(
        "inbox_token.deleted",
        Some(existing.id),
        json!({
            "revoked_token_id": existing.id,
            "inbox_domain": cx.inbox_domain,
        }),
    )
    .await?;

    Ok(json!({
        "has_inbox_token": false,
        "inbox_email": Value::Null,
        "inbox_domain": cx.inbox_domain,
        "deleted": true,
    }))
}
