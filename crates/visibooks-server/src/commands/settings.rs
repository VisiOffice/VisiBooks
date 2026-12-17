use serde::Deserialize;
use serde_json::{Map, Value, json};
use visibooks_domain::settings::{self as domain_settings, AccountingBasis};
use visibooks_store::settings::{self, InboxTokenError, SettingsValues};

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "settings.get" => {
            let _: Empty = parse(input)?;
            get_settings(cx).await
        }
        "settings.update" => update_settings(cx, parse(input)?).await,
        "agents.pause" => {
            let _: Empty = parse(input)?;
            pause_agents(cx).await
        }
        "agents.resume" => {
            let _: Empty = parse(input)?;
            resume_agents(cx).await
        }
        "capabilities.get" => {
            let _: Empty = parse(input)?;
            get_capabilities().await
        }
        "inbox_address.get" => {
            let _: Empty = parse(input)?;
            get_inbox_address(cx).await
        }
        "inbox_address.create" => {
            let _: Empty = parse(input)?;
            create_inbox_address(cx).await
        }
        "inbox_address.rotate" => {
            let _: Empty = parse(input)?;
            rotate_inbox_address(cx).await
        }
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn get_settings(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let current = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    Ok(json!({ "settings": current }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateSettings {
    default_basis: Option<AccountingBasis>,
    books_kept_elsewhere: Option<bool>,
    ai_enabled: Option<bool>,
    ai_categorization_enabled: Option<bool>,
    ai_narratives_enabled: Option<bool>,
    segmentation_enabled: Option<bool>,
    require_full_classification: Option<bool>,
    transfer_match_window_days: Option<i32>,
}

async fn update_settings(cx: &mut Cx<'_>, input: UpdateSettings) -> Result<Value, CommandError> {
    let before = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let mut next = SettingsValues::from(&before);
    let mut changes = Map::new();

    if let Some(v) = input.default_basis
        && v != before.default_basis
    {
        changes.insert("default_basis".into(), json!({ "from": before.default_basis, "to": v }));
        next.default_basis = v;
    }
    if let Some(v) = input.books_kept_elsewhere
        && v != before.books_kept_elsewhere
    {
        changes.insert(
            "books_kept_elsewhere".into(),
            json!({ "from": before.books_kept_elsewhere, "to": v }),
        );
        next.books_kept_elsewhere = v;
    }
    if let Some(v) = input.ai_enabled
        && v != before.ai_enabled
    {
        changes.insert("ai_enabled".into(), json!({ "from": before.ai_enabled, "to": v }));
        next.ai_enabled = v;
    }
    if let Some(v) = input.ai_categorization_enabled
        && v != before.ai_categorization_enabled
    {
        changes.insert(
            "ai_categorization_enabled".into(),
            json!({ "from": before.ai_categorization_enabled, "to": v }),
        );
        next.ai_categorization_enabled = v;
    }
    if let Some(v) = input.ai_narratives_enabled
        && v != before.ai_narratives_enabled
    {
        changes.insert(
            "ai_narratives_enabled".into(),
            json!({ "from": before.ai_narratives_enabled, "to": v }),
        );
        next.ai_narratives_enabled = v;
    }
    if let Some(v) = input.segmentation_enabled
        && v != before.segmentation_enabled
    {
        changes.insert(
            "segmentation_enabled".into(),
            json!({ "from": before.segmentation_enabled, "to": v }),
        );
        next.segmentation_enabled = v;
    }
    if let Some(v) = input.require_full_classification
        && v != before.require_full_classification
    {
        changes.insert(
            "require_full_classification".into(),
            json!({ "from": before.require_full_classification, "to": v }),
        );
        next.require_full_classification = v;
    }
    if let Some(v) = input.transfer_match_window_days {
        let valid = domain_settings::validate_transfer_match_window_days(v).map_err(CommandError::Invalid)?;
        if valid != before.transfer_match_window_days {
            changes.insert(
                "transfer_match_window_days".into(),
                json!({ "from": before.transfer_match_window_days, "to": valid }),
            );
            next.transfer_match_window_days = valid;
        }
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("settings.update"));
    }

    let updated = settings::upsert_settings(&mut cx.tx, cx.company_id, &next, cx.now).await?;
    cx.emit(
        "settings.updated",
        Some(cx.company_id),
        json!({ "changes": Value::Object(changes) }),
    )
    .await?;
    Ok(json!({ "settings": updated }))
}

async fn pause_agents(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("agents.pause"));
    };
    let before = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if before.agents_paused {
        return Err(CommandError::NoChange("agents.pause"));
    }
    let updated = settings::set_agents_paused(&mut cx.tx, cx.company_id, true, Some(person_id), cx.now).await?;
    cx.emit(
        "agent.all_paused",
        Some(cx.company_id),
        json!({
            "paused": true,
            "paused_by": person_id,
            "paused_at": cx.now,
        }),
    )
    .await?;
    Ok(json!({ "settings": updated }))
}

async fn resume_agents(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("agents.resume"));
    };
    let before = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if !before.agents_paused {
        return Err(CommandError::NoChange("agents.resume"));
    }
    let updated = settings::set_agents_paused(&mut cx.tx, cx.company_id, false, None, cx.now).await?;
    cx.emit(
        "agent.all_resumed",
        Some(cx.company_id),
        json!({
            "paused": false,
            "resumed_by": person_id,
            "resumed_at": cx.now,
        }),
    )
    .await?;
    Ok(json!({ "settings": updated }))
}

async fn get_capabilities() -> Result<Value, CommandError> {
    Ok(json!({ "capabilities": domain_settings::current_capabilities() }))
}

fn new_inbox_token() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("random bytes");
    hex::encode(bytes)
}

fn map_inbox_token_error(err: InboxTokenError) -> CommandError {
    match err {
        InboxTokenError::AlreadyExists => CommandError::refused(
            "inbox_address_exists",
            "an inbox address already exists; use inbox_address.rotate to replace it",
        ),
        InboxTokenError::DuplicateHash => CommandError::Conflict("inbox token hash already exists".into()),
        InboxTokenError::Db(e) => CommandError::Internal(e),
    }
}

async fn get_inbox_address(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let active = settings::active_inbox_token(&mut cx.tx, cx.company_id).await?;
    let inbox_email = active
        .as_ref()
        .and_then(|t| t.token.as_deref())
        .map(|token| domain_settings::format_inbox_address(token, cx.inbox_domain));
    Ok(json!({
        "has_inbox_address": active.is_some(),
        "inbox_email": inbox_email,
        "inbox_domain": cx.inbox_domain,
        "created_at": active.as_ref().map(|t| t.created_at),
        "created_by": active.as_ref().and_then(|t| t.created_by),
    }))
}

async fn create_inbox_address(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("inbox_address.create"));
    };
    if settings::active_inbox_token_for_update(&mut cx.tx, cx.company_id)
        .await?
        .is_some()
    {
        return Err(CommandError::refused(
            "inbox_address_exists",
            "an inbox address already exists; use inbox_address.rotate to replace it",
        ));
    }
    let raw_token = new_inbox_token();
    let record = settings::create_inbox_token(&mut cx.tx, cx.company_id, &raw_token, Some(person_id), cx.now)
        .await
        .map_err(map_inbox_token_error)?;
    // Never write the raw token, full address or hash to the event log.
    cx.emit(
        "inbox_address.created",
        Some(record.id),
        json!({ "inbox_domain": cx.inbox_domain }),
    )
    .await?;
    let inbox_email = domain_settings::format_inbox_address(&raw_token, cx.inbox_domain);
    Ok(json!({
        "has_inbox_address": true,
        "inbox_email": inbox_email,
        "inbox_domain": cx.inbox_domain,
        "created_at": record.created_at,
        "created_by": record.created_by,
    }))
}

async fn rotate_inbox_address(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("inbox_address.rotate"));
    };
    let existing = settings::active_inbox_token_for_update(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("inbox_address"))?;
    let raw_token = new_inbox_token();
    let record = settings::rotate_inbox_token(
        &mut cx.tx,
        cx.company_id,
        existing.id,
        &raw_token,
        Some(person_id),
        cx.now,
    )
    .await
    .map_err(map_inbox_token_error)?;
    // Never write the raw token, full address or hash to the event log.
    cx.emit(
        "inbox_address.rotated",
        Some(record.id),
        json!({
            "previous_token_id": existing.id,
            "inbox_domain": cx.inbox_domain,
        }),
    )
    .await?;
    let inbox_email = domain_settings::format_inbox_address(&raw_token, cx.inbox_domain);
    Ok(json!({
        "has_inbox_address": true,
        "inbox_email": inbox_email,
        "inbox_domain": cx.inbox_domain,
        "created_at": record.created_at,
        "created_by": record.created_by,
    }))
}
