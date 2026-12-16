use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_store::access;
use visibooks_store::events::{self, ListEventsFilter};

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
        Actor::Agent { scopes, read_only, .. } => {
            json!({
                "kind": "agent",
                "scopes": scopes.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                "read_only": read_only,
            })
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
    kind: Option<String>,
    since: Option<DateTime<Utc>>,
    before: Option<i64>,
    entity_id: Option<Uuid>,
    limit: Option<i64>,
}

async fn list_events(cx: &mut Cx<'_>, input: ListEvents) -> Result<Value, CommandError> {
    let kind = match input.kind.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(CommandError::Invalid("kind must not be empty".into()));
            }
            Some(trimmed)
        }
        None => None,
    };
    if let Some(before) = input.before
        && before < 1
    {
        return Err(CommandError::Invalid("before must be >= 1".into()));
    }
    let page = events::list(
        &mut cx.tx,
        ListEventsFilter {
            kind,
            since: input.since,
            before: input.before,
            entity_id: input.entity_id,
            limit: input.limit,
        },
    )
    .await?;
    Ok(json!({
        "events": page.events,
        "has_more": page.has_more,
        "next_before": page.next_before,
    }))
}
