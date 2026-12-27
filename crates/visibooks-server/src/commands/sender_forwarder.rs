use serde::Deserialize;
use serde_json::{Value, json};
use visibooks_domain::sender_resolution::{ForwarderSource, MAX_FORWARDER_NOTE_CHARS, normalize_sender_address};
use visibooks_store::sender_resolution;

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "sender_forwarder.list" => list(cx, parse(input)?).await,
        "sender_forwarder.add" => add(cx, parse(input)?).await,
        "sender_forwarder.remove" => remove(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddInput {
    address: String,
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveInput {
    address: String,
}

fn normalize_note(raw: Option<&str>) -> Result<Option<String>, CommandError> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if text.chars().count() > MAX_FORWARDER_NOTE_CHARS {
        return Err(CommandError::Invalid(format!(
            "note must be at most {MAX_FORWARDER_NOTE_CHARS} characters"
        )));
    }
    Ok(Some(text.to_owned()))
}

async fn list(cx: &mut Cx<'_>, _input: EmptyInput) -> Result<Value, CommandError> {
    let forwarders = sender_resolution::list_forwarders(&mut cx.tx).await?;
    Ok(json!({ "forwarders": forwarders }))
}

async fn add(cx: &mut Cx<'_>, input: AddInput) -> Result<Value, CommandError> {
    let address = normalize_sender_address(&input.address)
        .ok_or_else(|| CommandError::Invalid("address must contain a valid email address".into()))?;
    let note = normalize_note(input.note.as_deref())?;

    if let Some(existing) = sender_resolution::get_forwarder(&mut cx.tx, &address).await? {
        if existing.source == ForwarderSource::Manual && existing.note == note {
            return Err(CommandError::NoChange("sender_forwarder.add"));
        }
        let updated = sender_resolution::update_forwarder_note(&mut cx.tx, &address, note.as_deref(), cx.now)
            .await?
            .ok_or(CommandError::NotFound("sender_forwarder"))?;
        cx.emit(
            "sender_forwarder.updated",
            Some(updated.id),
            json!({
                "forwarder_id": updated.id,
                "address": updated.address,
                "source": updated.source,
                "note": updated.note,
            }),
        )
        .await?;
        return Ok(json!({ "forwarder": updated }));
    }

    let created =
        sender_resolution::insert_manual_forwarder(&mut cx.tx, cx.company_id, &address, note.as_deref(), cx.now)
            .await?
            .ok_or(CommandError::NoChange("sender_forwarder.add"))?;

    cx.emit(
        "sender_forwarder.added",
        Some(created.id),
        json!({
            "forwarder_id": created.id,
            "address": created.address,
            "source": created.source,
            "note": created.note,
        }),
    )
    .await?;

    Ok(json!({ "forwarder": created }))
}

async fn remove(cx: &mut Cx<'_>, input: RemoveInput) -> Result<Value, CommandError> {
    let address = normalize_sender_address(&input.address)
        .ok_or_else(|| CommandError::Invalid("address must contain a valid email address".into()))?;

    let existing = sender_resolution::get_forwarder(&mut cx.tx, &address)
        .await?
        .ok_or(CommandError::NotFound("sender_forwarder"))?;

    let removed = sender_resolution::remove_forwarder(&mut cx.tx, &address).await?;
    if !removed {
        return Err(CommandError::NotFound("sender_forwarder"));
    }

    cx.emit(
        "sender_forwarder.removed",
        Some(existing.id),
        json!({
            "forwarder_id": existing.id,
            "address": existing.address,
            "source": existing.source,
        }),
    )
    .await?;

    Ok(json!({
        "removed": true,
        "address": existing.address,
    }))
}
