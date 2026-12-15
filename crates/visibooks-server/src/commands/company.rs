use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_store::{access, events};

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "company.get" => get(cx).await,
        "company.rename" => rename(cx, parse(input)?).await,
        "event.list" => list_events(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

async fn get(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let c = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let access = match cx.actor {
        Actor::Person { .. } => json!({
            "kind": "person",
            "role": cx.role.map(|r| r.as_str()),
            "permissions": cx.role.map(visibooks_domain::permissions::permissions_for_role),
        }),
        Actor::Agent { scopes, .. } => {
            json!({ "kind": "agent", "scopes": scopes.iter().map(|s| s.as_str()).collect::<Vec<_>>() })
        }
        Actor::System => json!({ "kind": "system" }),
    };
    Ok(json!({ "company": c, "access": access }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    name: String,
}

async fn rename(cx: &mut Cx<'_>, input: Rename) -> Result<Value, CommandError> {
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(CommandError::Invalid("name must be 1-200 characters".into()));
    }
    let before = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    if !access::rename_company(&mut cx.tx, cx.company_id, name).await? {
        return Err(CommandError::NoChange("company.rename"));
    }
    cx.emit(
        "company.renamed",
        Some(cx.company_id),
        json!({ "from": before.name, "to": name }),
    )
    .await?;
    get(cx).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListEvents {
    before_id: Option<i64>,
    limit: Option<i64>,
    entity_id: Option<Uuid>,
}

async fn list_events(cx: &mut Cx<'_>, input: ListEvents) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(50).clamp(1, 200);
    let list = events::list(&mut cx.tx, input.before_id, input.entity_id, limit).await?;
    let next = (list.len() as i64 == limit)
        .then(|| list.last().map(|e| e.id))
        .flatten();
    Ok(json!({ "events": list, "next_before_id": next }))
}
