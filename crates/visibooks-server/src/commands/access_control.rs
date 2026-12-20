use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::organisation;
use visibooks_domain::permissions::{self, GrantPolicyError, Role};
use visibooks_store::access::{self, NewAgentKey, UpdateAgentKey};

use super::{CommandError, Cx, parse};
use crate::organisations::OrganisationsClient;
use crate::{Actor, AppState, auth};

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
        "agent_key.update" => update_agent_key(cx, parse(input)?).await,
        "agent_key.pause" => pause_agent_key(cx, parse(input)?).await,
        "agent_key.resume" => resume_agent_key(cx, parse(input)?).await,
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
    let owners = effective_owner_count(&mut cx.tx, cx.company_id).await?;
    permissions::check_grant_set(actor_role, current, input.role, owners).map_err(|e| match e {
        GrantPolicyError::OwnerRequired => {
            CommandError::refused("owner_required", "only an owner can assign or change an owner grant")
        }
        GrantPolicyError::LastOwner => CommandError::refused("last_owner", "cannot demote the last owner"),
    })?;
    // SEAM(#231): inviting people who are not yet in the organisation, pending
    // grants keyed by invitation id, and adding paid seats live in #231.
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
    let owners = effective_owner_count(&mut cx.tx, cx.company_id).await?;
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

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAgentKey {
    name: String,
    scopes: Vec<String>,
    #[serde(default)]
    read_only: bool,
    expires_at: Option<DateTime<Utc>>,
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
    if let Some(exp) = input.expires_at
        && exp <= cx.now
    {
        return Err(CommandError::Invalid("expires_at must be in the future".into()));
    }
    let (raw_key, key_hash) = auth::new_agent_key();
    let key = access::create_agent_key_with_options(
        &mut cx.tx,
        NewAgentKey {
            company_id: cx.company_id,
            name,
            key_hash: &key_hash,
            scopes: &scopes,
            read_only: input.read_only,
            expires_at: input.expires_at,
            created_by: person_id,
            now: cx.now,
        },
    )
    .await?;
    // Never write the raw key or its hash to the event log.
    let scope_names: Vec<&str> = key.scopes.iter().map(|s| s.as_str()).collect();
    cx.emit(
        "agent_key.created",
        Some(key.id),
        json!({
            "name": key.name,
            "scopes": scope_names,
            "read_only": key.read_only,
            "expires_at": key.expires_at,
        }),
    )
    .await?;
    Ok(json!({ "agent_key": key, "raw_key": raw_key }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateAgentKeyInput {
    key_id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    expires_at: Option<Option<DateTime<Utc>>>,
    read_only: Option<bool>,
    scopes: Option<Vec<String>>,
}

async fn update_agent_key(cx: &mut Cx<'_>, input: UpdateAgentKeyInput) -> Result<Value, CommandError> {
    let existing = access::get_agent_key(&mut cx.tx, cx.company_id, input.key_id)
        .await?
        .ok_or(CommandError::NotFound("agent_key"))?;
    if existing.revoked_at.is_some() {
        return Err(CommandError::refused(
            "agent_key_revoked",
            "cannot update a revoked agent key",
        ));
    }

    let mut changes = Map::new();
    let mut next_name = existing.name.clone();
    let mut next_scopes = existing.scopes.clone();
    let mut next_read_only = existing.read_only;
    let mut next_expires_at = existing.expires_at;

    if let Some(raw_name) = input.name {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 120 {
            return Err(CommandError::Invalid("name must be 1-120 characters".into()));
        }
        if trimmed != existing.name {
            changes.insert("name".into(), json!({ "from": existing.name, "to": trimmed }));
            next_name = trimmed.to_owned();
        }
    }

    if let Some(patch_exp) = input.expires_at {
        if let Some(exp) = patch_exp
            && exp <= cx.now
        {
            return Err(CommandError::Invalid("expires_at must be in the future".into()));
        }
        if patch_exp != existing.expires_at {
            changes.insert(
                "expires_at".into(),
                json!({ "from": existing.expires_at, "to": patch_exp }),
            );
            next_expires_at = patch_exp;
        }
    }

    if let Some(ro) = input.read_only
        && ro != existing.read_only
    {
        changes.insert("read_only".into(), json!({ "from": existing.read_only, "to": ro }));
        next_read_only = ro;
    }

    if let Some(raw_scopes) = input.scopes {
        let parsed = permissions::parse_agent_scopes(&raw_scopes).map_err(CommandError::Invalid)?;
        if parsed != existing.scopes {
            let from_names: Vec<&str> = existing.scopes.iter().map(|s| s.as_str()).collect();
            let to_names: Vec<&str> = parsed.iter().map(|s| s.as_str()).collect();
            changes.insert("scopes".into(), json!({ "from": from_names, "to": to_names }));
            next_scopes = parsed;
        }
    }

    if changes.is_empty() {
        return Err(CommandError::NoChange("agent_key.update"));
    }

    let updated = access::update_agent_key(
        &mut cx.tx,
        cx.company_id,
        input.key_id,
        UpdateAgentKey {
            name: &next_name,
            scopes: &next_scopes,
            read_only: next_read_only,
            expires_at: next_expires_at,
            now: cx.now,
        },
    )
    .await?
    .ok_or(CommandError::NotFound("agent_key"))?;

    cx.emit(
        "agent_key.updated",
        Some(updated.id),
        json!({ "name": updated.name, "changes": Value::Object(changes) }),
    )
    .await?;
    Ok(json!({ "agent_key": updated }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyIdInput {
    key_id: Uuid,
}

async fn pause_agent_key(cx: &mut Cx<'_>, input: KeyIdInput) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("agent_key.pause"));
    };
    let existing = access::get_agent_key(&mut cx.tx, cx.company_id, input.key_id)
        .await?
        .ok_or(CommandError::NotFound("agent_key"))?;
    if existing.revoked_at.is_some() {
        return Err(CommandError::refused(
            "agent_key_revoked",
            "cannot pause a revoked agent key",
        ));
    }
    if existing.paused_at.is_some() {
        return Err(CommandError::NoChange("agent_key.pause"));
    }
    let paused = access::pause_agent_key(&mut cx.tx, cx.company_id, input.key_id, person_id, cx.now)
        .await?
        .ok_or(CommandError::NoChange("agent_key.pause"))?;
    cx.emit(
        "agent_key.paused",
        Some(paused.id),
        json!({ "name": paused.name, "paused_by": person_id, "paused_at": cx.now }),
    )
    .await?;
    Ok(json!({ "agent_key": paused }))
}

async fn resume_agent_key(cx: &mut Cx<'_>, input: KeyIdInput) -> Result<Value, CommandError> {
    let existing = access::get_agent_key(&mut cx.tx, cx.company_id, input.key_id)
        .await?
        .ok_or(CommandError::NotFound("agent_key"))?;
    if existing.revoked_at.is_some() {
        return Err(CommandError::refused(
            "agent_key_revoked",
            "cannot resume a revoked agent key",
        ));
    }
    if existing.paused_at.is_none() {
        return Err(CommandError::NoChange("agent_key.resume"));
    }
    let resumed = access::resume_agent_key(&mut cx.tx, cx.company_id, input.key_id, cx.now)
        .await?
        .ok_or(CommandError::NoChange("agent_key.resume"))?;
    cx.emit("agent_key.resumed", Some(resumed.id), json!({ "name": resumed.name }))
        .await?;
    Ok(json!({ "agent_key": resumed }))
}

async fn revoke_agent_key(cx: &mut Cx<'_>, input: KeyIdInput) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("agent_key.revoke"));
    };
    let existing = access::get_agent_key(&mut cx.tx, cx.company_id, input.key_id)
        .await?
        .ok_or(CommandError::NotFound("agent_key"))?;
    if existing.revoked_at.is_some() {
        return Err(CommandError::NoChange("agent_key.revoke"));
    }
    let revoked = access::revoke_agent_key(&mut cx.tx, cx.company_id, input.key_id, Some(person_id), cx.now)
        .await?
        .ok_or(CommandError::NoChange("agent_key.revoke"))?;
    cx.emit(
        "agent_key.revoked",
        Some(revoked.id),
        json!({ "name": revoked.name, "revoked_by": person_id }),
    )
    .await?;
    Ok(json!({ "agent_key": revoked }))
}

/// Counts owners for the last-owner invariant. Hosted companies belonging to
/// a suite organisation always have at least one computed organisation owner
/// in addition to any explicit `grants` rows.
async fn effective_owner_count(tx: &mut visibooks_store::Tx, company_id: Uuid) -> Result<i64, CommandError> {
    let stored = access::owner_count(tx, company_id).await?;
    let has_org = access::get_company(tx, company_id)
        .await?
        .is_some_and(|c| c.organisation_id.is_some());
    Ok(if has_org { stored + 1 } else { stored })
}

/// Single access-check rule for resolving a person's effective role on a
/// company.
///
/// - On self-hosted installs (`!hosted`), returns the stored `grants` role.
/// - On hosted installs (`hosted`), for any company linked to an organisation
///   (`organisation_id = Some(org_id)`), requires current membership in that
///   organisation with `app_enabled: true`, computes `owner` for the
///   organisation owner and `admin` for organisation admins without writing to
///   `grants`, and requires an explicit grant for regular members. Non-members
///   (including `not_a_member`) get `None` even if a stale grant exists.
async fn evaluate_person_role(
    organisations: Option<&Arc<OrganisationsClient>>,
    hosted: bool,
    company_org_id: Option<Uuid>,
    person_subject: Option<&str>,
    grant_role: Option<Role>,
    now: DateTime<Utc>,
) -> Result<Option<Role>, CommandError> {
    if !hosted {
        return Ok(grant_role);
    }
    let Some(org_id) = company_org_id else {
        return Ok(grant_role);
    };
    let Some(subject) = person_subject else {
        return Ok(None);
    };
    let org_client = organisations.ok_or(CommandError::OrganisationsUnavailable)?;
    let membership = org_client.membership(subject, org_id, now).await.map_err(|err| {
        tracing::error!(error = %err, organisation_id = %org_id, "organisations membership check failed");
        CommandError::OrganisationsUnavailable
    })?;
    let org_role = membership.filter(|m| m.app_enabled).map(|m| m.role);
    Ok(organisation::effective_hosted_role(org_role, grant_role))
}

/// Resolves a person's effective role on `company_id` for command dispatch
/// without holding a Postgres transaction open across the suite HTTP call.
pub(crate) async fn resolve_person_role_for_dispatch(
    state: &AppState,
    company_id: Uuid,
    person_id: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<Role>, CommandError> {
    let hosted = state.is_hosted();
    let mut tx = state.store.begin_unscoped().await?;
    if !hosted {
        let role = access::role_of(&mut tx, company_id, person_id).await?;
        tx.rollback().await.ok();
        return Ok(role);
    }
    let company = access::get_company(&mut tx, company_id).await?;
    let Some(company) = company else {
        tx.rollback().await.ok();
        return Ok(None);
    };
    let grant_role = access::role_of(&mut tx, company_id, person_id).await?;
    let person_subject = if company.organisation_id.is_some() {
        access::get_person(&mut tx, person_id).await?.map(|p| p.subject)
    } else {
        None
    };
    tx.rollback().await.ok();

    evaluate_person_role(
        state.organisations.as_ref(),
        hosted,
        company.organisation_id,
        person_subject.as_deref(),
        grant_role,
        now,
    )
    .await
}

/// Resolves a person's effective role on `company_id` inside an existing
/// command context (used by commands that recheck access or check access on a
/// second company, e.g. `ledger_export.create` and intercompany accounts).
pub(crate) async fn resolve_person_role_in_tx(
    cx: &mut Cx<'_>,
    company_id: Uuid,
    person_id: Uuid,
) -> Result<Option<Role>, CommandError> {
    if !cx.hosted {
        return Ok(access::role_of(&mut cx.tx, company_id, person_id).await?);
    }
    let Some(company) = access::get_company(&mut cx.tx, company_id).await? else {
        return Ok(None);
    };
    let grant_role = access::role_of(&mut cx.tx, company_id, person_id).await?;
    let person_subject = if company.organisation_id.is_some() {
        access::get_person(&mut cx.tx, person_id).await?.map(|p| p.subject)
    } else {
        None
    };
    evaluate_person_role(
        cx.organisations.as_ref(),
        cx.hosted,
        company.organisation_id,
        person_subject.as_deref(),
        grant_role,
        cx.now,
    )
    .await
}
