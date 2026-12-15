use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::permissions::{self, GrantPolicyError, Role};
use visibooks_store::access;

use super::{CommandError, Cx, parse};
use crate::{Actor, auth};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "grant.list" => {
            let _: Empty = parse(input)?;
            list_grants(cx).await
        }
        "grant.set" => set_grant(cx, parse(input)?).await,
        "grant.remove" => remove_grant(cx, parse(input)?).await,
        "agent_key.list" => list_agent_keys(cx, parse(input)?).await,
        "agent_key.create" => create_agent_key(cx, parse(input)?).await,
        "agent_key.revoke" => revoke_agent_key(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn list_grants(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let grants = access::list_grants(&mut cx.tx, cx.company_id).await?;
    Ok(json!({ "grants": grants }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetGrant {
    person_id: Uuid,
    role: Role,
}

async fn set_grant(cx: &mut Cx<'_>, input: SetGrant) -> Result<Value, CommandError> {
    let actor_role = cx
        .role
        .ok_or_else(|| CommandError::Forbidden("person role required".into()))?;
    if !access::lock_company(&mut cx.tx, cx.company_id).await? {
        return Err(CommandError::NotFound("company"));
    }
    if access::get_person(&mut cx.tx, input.person_id).await?.is_none() {
        return Err(CommandError::NotFound("person"));
    }
    let current = access::role_of(&mut cx.tx, cx.company_id, input.person_id).await?;
    let owners = access::owner_count(&mut cx.tx, cx.company_id).await?;
    permissions::check_grant_set(actor_role, current, input.role, owners).map_err(|e| match e {
        GrantPolicyError::OwnerRequired => {
            CommandError::refused("owner_required", "only an owner can assign or change an owner grant")
        }
        GrantPolicyError::LastOwner => CommandError::refused("last_owner", "cannot demote the last owner"),
    })?;
    if current == Some(input.role) {
        return Err(CommandError::NoChange("grant.set"));
    }
    access::set_grant(&mut cx.tx, cx.company_id, input.person_id, input.role, cx.now).await?;
    let grant = access::get_grant(&mut cx.tx, cx.company_id, input.person_id)
        .await?
        .ok_or(CommandError::NotFound("grant"))?;
    cx.emit(
        "grant.set",
        Some(input.person_id),
        json!({
            "person_id": input.person_id,
            "from": current.map(Role::as_str),
            "to": input.role.as_str(),
        }),
    )
    .await?;
    Ok(json!({ "grant": grant }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveGrant {
    person_id: Uuid,
}

async fn remove_grant(cx: &mut Cx<'_>, input: RemoveGrant) -> Result<Value, CommandError> {
    let actor_role = cx
        .role
        .ok_or_else(|| CommandError::Forbidden("person role required".into()))?;
    if !access::lock_company(&mut cx.tx, cx.company_id).await? {
        return Err(CommandError::NotFound("company"));
    }
    let current = access::role_of(&mut cx.tx, cx.company_id, input.person_id)
        .await?
        .ok_or(CommandError::NotFound("grant"))?;
    let owners = access::owner_count(&mut cx.tx, cx.company_id).await?;
    permissions::check_grant_remove(actor_role, current, owners).map_err(|e| match e {
        GrantPolicyError::OwnerRequired => CommandError::refused("owner_required", "only an owner can remove an owner"),
        GrantPolicyError::LastOwner => CommandError::refused("last_owner", "cannot remove the last owner"),
    })?;
    if !access::remove_grant(&mut cx.tx, cx.company_id, input.person_id).await? {
        return Err(CommandError::NotFound("grant"));
    }
    cx.emit(
        "grant.removed",
        Some(input.person_id),
        json!({ "person_id": input.person_id, "role": current.as_str() }),
    )
    .await?;
    Ok(json!({ "removed": { "person_id": input.person_id, "role": current.as_str() } }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListAgentKeys {
    #[serde(default)]
    include_revoked: bool,
}

async fn list_agent_keys(cx: &mut Cx<'_>, input: ListAgentKeys) -> Result<Value, CommandError> {
    let keys = access::list_agent_keys(&mut cx.tx, cx.company_id, input.include_revoked).await?;
    Ok(json!({ "agent_keys": keys }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAgentKey {
    name: String,
    scopes: Vec<String>,
}

async fn create_agent_key(cx: &mut Cx<'_>, input: CreateAgentKey) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("agent_key.create"));
    };
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err(CommandError::Invalid("name must be 1-120 characters".into()));
    }
    let scopes = permissions::parse_agent_scopes(&input.scopes).map_err(CommandError::Invalid)?;
    let (raw_key, key_hash) = auth::new_agent_key();
    let key = access::create_agent_key(&mut cx.tx, cx.company_id, name, &key_hash, &scopes, person_id, cx.now).await?;
    // Never write the raw key or its hash to the event log.
    let scope_names: Vec<&str> = key.scopes.iter().map(|s| s.as_str()).collect();
    cx.emit(
        "agent_key.created",
        Some(key.id),
        json!({ "name": key.name, "scopes": scope_names }),
    )
    .await?;
    Ok(json!({ "agent_key": key, "raw_key": raw_key }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeAgentKey {
    key_id: Uuid,
}

async fn revoke_agent_key(cx: &mut Cx<'_>, input: RevokeAgentKey) -> Result<Value, CommandError> {
    let existing = access::get_agent_key(&mut cx.tx, cx.company_id, input.key_id)
        .await?
        .ok_or(CommandError::NotFound("agent_key"))?;
    if existing.revoked_at.is_some() {
        return Err(CommandError::NoChange("agent_key.revoke"));
    }
    let revoked = access::revoke_agent_key(&mut cx.tx, cx.company_id, input.key_id, cx.now)
        .await?
        .ok_or(CommandError::NoChange("agent_key.revoke"))?;
    cx.emit("agent_key.revoked", Some(revoked.id), json!({ "name": revoked.name }))
        .await?;
    Ok(json!({ "agent_key": revoked }))
}
