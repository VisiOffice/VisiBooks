use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::merchant_mapping::{
    self as domain, MAX_SUGGESTIONS, MappingCandidate, MerchantMappingError, MerchantSuggestion, RuleCandidate,
};
use visibooks_store::events::ActorKind;
use visibooks_store::merchant_mappings::{
    self, ActorRef, MerchantMapping, NewMerchantMapping, UpdateMerchantMapping, WriteError,
};
use visibooks_store::{accounts, bank_transactions, contacts, rules};

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "merchant_mapping.list" => list(cx, parse(input)?).await,
        "merchant_mapping.get" => get(cx, parse(input)?).await,
        "merchant_mapping.create" => create(cx, parse(input)?).await,
        "merchant_mapping.update" => update(cx, parse(input)?).await,
        "merchant_mapping.delete" => delete(cx, parse(input)?).await,
        "bank_transaction.suggest" => suggest(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

pub(crate) fn actor_ref(actor: &Actor) -> ActorRef {
    match actor {
        Actor::Person { person_id } => ActorRef::person(*person_id),
        Actor::Agent { key_id, .. } => ActorRef::agent(*key_id),
        Actor::System => ActorRef::system(),
    }
}

fn domain_err(e: MerchantMappingError) -> CommandError {
    if e.is_input_error() {
        CommandError::Invalid(e.to_string())
    } else {
        CommandError::refused(e.code(), e.to_string())
    }
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateNormalizedName => CommandError::refused(
            "duplicate_merchant_mapping",
            "a merchant mapping with this normalized_merchant_name already exists in this company",
        ),
        WriteError::ForeignKeyViolation(constraint) => {
            CommandError::refused("reference_not_found", format!("invalid reference ({constraint})"))
        }
        WriteError::Db(err) => CommandError::Internal(err),
    }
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

#[derive(Serialize)]
struct MerchantMappingView {
    id: Uuid,
    normalized_merchant_name: String,
    contact_id: Option<Uuid>,
    contact_name: Option<String>,
    default_account_id: Option<Uuid>,
    default_account_name: Option<String>,
    confidence_score: f64,
    use_count: i32,
    override_count: i32,
    override_rate: f64,
    auto_apply_eligible: bool,
    high_override_rate: bool,
    last_used_at: Option<DateTime<Utc>>,
    last_override_at: Option<DateTime<Utc>>,
    last_auto_applied_at: Option<DateTime<Utc>>,
    created_by_kind: Option<ActorKind>,
    created_by_id: Option<Uuid>,
    created_by_name: Option<String>,
    last_used_by_kind: Option<ActorKind>,
    last_used_by_id: Option<Uuid>,
    last_used_by_name: Option<String>,
    last_override_by_kind: Option<ActorKind>,
    last_override_by_id: Option<Uuid>,
    last_override_by_name: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn view(m: MerchantMapping) -> MerchantMappingView {
    let override_rate = m.rounded_override_rate();
    let auto_apply_eligible = m.auto_apply_eligible();
    let high_override_rate = m.high_override_rate();
    MerchantMappingView {
        id: m.id,
        normalized_merchant_name: m.normalized_merchant_name,
        contact_id: m.contact_id,
        contact_name: m.contact_name,
        default_account_id: m.default_account_id,
        default_account_name: m.default_account_name,
        confidence_score: m.confidence_score,
        use_count: m.use_count,
        override_count: m.override_count,
        override_rate,
        auto_apply_eligible,
        high_override_rate,
        last_used_at: m.last_used_at,
        last_override_at: m.last_override_at,
        last_auto_applied_at: m.last_auto_applied_at,
        created_by_kind: m.created_by_kind,
        created_by_id: m.created_by_id,
        created_by_name: m.created_by_name,
        last_used_by_kind: m.last_used_by_kind,
        last_used_by_id: m.last_used_by_id,
        last_used_by_name: m.last_used_by_name,
        last_override_by_kind: m.last_override_by_kind,
        last_override_by_id: m.last_override_by_id,
        last_override_by_name: m.last_override_by_name,
        created_at: m.created_at,
        updated_at: m.updated_at,
    }
}

async fn ensure_contact_exists(cx: &mut Cx<'_>, contact_id: Option<Uuid>) -> Result<(), CommandError> {
    if let Some(cid) = contact_id
        && contacts::get_by_id(&mut cx.tx, cid).await?.is_none()
    {
        return Err(CommandError::refused("contact_not_found", "contact not found"));
    }
    Ok(())
}

async fn ensure_account_exists(cx: &mut Cx<'_>, account_id: Option<Uuid>) -> Result<(), CommandError> {
    if let Some(aid) = account_id
        && accounts::get_by_id(&mut cx.tx, aid).await?.is_none()
    {
        return Err(CommandError::refused("account_not_found", "default account not found"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

async fn list(cx: &mut Cx<'_>, _input: EmptyInput) -> Result<Value, CommandError> {
    let rows = merchant_mappings::list(&mut cx.tx).await?;
    let views: Vec<MerchantMappingView> = rows.into_iter().map(view).collect();
    Ok(json!({ "merchant_mappings": views }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let mapping = merchant_mappings::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("merchant_mapping"))?;
    Ok(json!({ "merchant_mapping": view(mapping) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    normalized_merchant_name: String,
    contact_id: Option<Uuid>,
    default_account_id: Option<Uuid>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = domain::validate_merchant_name(&input.normalized_merchant_name).map_err(domain_err)?;
    ensure_contact_exists(cx, input.contact_id).await?;
    ensure_account_exists(cx, input.default_account_id).await?;

    let created = merchant_mappings::create(
        &mut cx.tx,
        cx.company_id,
        NewMerchantMapping {
            normalized_merchant_name: name,
            contact_id: input.contact_id,
            default_account_id: input.default_account_id,
            created_by: Some(actor_ref(cx.actor)),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let out = view(created);
    cx.emit(
        "merchant_mapping.created",
        Some(out.id),
        json!({ "merchant_mapping": &out }),
    )
    .await?;
    Ok(json!({ "merchant_mapping": out }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    normalized_merchant_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    contact_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_account_id: Option<Option<Uuid>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = merchant_mappings::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("merchant_mapping"))?;

    let normalized_merchant_name = match input.normalized_merchant_name {
        Some(ref raw) => domain::validate_merchant_name(raw).map_err(domain_err)?,
        None => before.normalized_merchant_name.as_str(),
    };
    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    let default_account_id = input.default_account_id.unwrap_or(before.default_account_id);

    if contact_id != before.contact_id {
        ensure_contact_exists(cx, contact_id).await?;
    }
    if default_account_id != before.default_account_id {
        ensure_account_exists(cx, default_account_id).await?;
    }

    let mut changes = Map::new();
    record_change(
        &mut changes,
        "normalized_merchant_name",
        &before.normalized_merchant_name,
        &normalized_merchant_name.to_owned(),
    );
    record_change(&mut changes, "contact_id", &before.contact_id, &contact_id);
    record_change(
        &mut changes,
        "default_account_id",
        &before.default_account_id,
        &default_account_id,
    );

    if changes.is_empty() {
        return Err(CommandError::NoChange("merchant_mapping.update"));
    }

    let updated = merchant_mappings::update(
        &mut cx.tx,
        before.id,
        UpdateMerchantMapping {
            normalized_merchant_name,
            contact_id,
            default_account_id,
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("merchant_mapping"))?;

    let out = view(updated);
    cx.emit(
        "merchant_mapping.updated",
        Some(out.id),
        json!({ "merchant_mapping_id": out.id, "changes": changes }),
    )
    .await?;
    Ok(json!({ "merchant_mapping": out }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = merchant_mappings::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("merchant_mapping"))?;
    let id = before.id;
    let before_view = view(before);

    let deleted = merchant_mappings::delete(&mut cx.tx, id).await?;
    if !deleted {
        return Err(CommandError::NotFound("merchant_mapping"));
    }

    cx.emit(
        "merchant_mapping.deleted",
        Some(id),
        json!({ "merchant_mapping": &before_view }),
    )
    .await?;
    Ok(json!({ "deleted": true, "id": id }))
}

async fn suggest(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let txn = bank_transactions::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    let description = txn.description.as_deref();
    if description.is_none_or(|d| d.trim().is_empty()) {
        return Ok(json!({
            "transaction_id": txn.id,
            "normalized_merchant_name": "",
            "suggestions": [],
            "top_suggestion": null,
        }));
    }

    let normalized = domain::normalize_opt(description);

    // Layer 1: exact normalized merchant mapping.
    let exact_candidate: Option<MappingCandidate> = if normalized.is_empty() {
        None
    } else {
        merchant_mappings::get_by_normalized_name(&mut cx.tx, &normalized)
            .await?
            .map(|m| m.to_candidate())
    };

    // Layer 2: active categorization rules with a contact whose
    // description_pattern matches `txn.description` (case-insensitive substring),
    // yielding `SuggestionSource::Rule` with confidence 0.9.
    // Receipts are not yet built, so receipt merchant text and alignment bonuses
    // remain deferred.
    let rule_candidates: Vec<RuleCandidate> = rules::list_active_with_contact(&mut cx.tx)
        .await?
        .into_iter()
        .filter_map(|r| {
            let contact_id = r.contact_id?;
            let contact_name = r.contact_name?;
            Some(RuleCandidate {
                description_pattern: r.description_pattern,
                contact_id,
                contact_name,
                category_account_id: r.category_account_id,
                category_account_name: r.category_account_name,
                applied_count: r.applied_count,
            })
        })
        .collect();
    let rule_suggestions: Vec<MerchantSuggestion> = domain::match_rule_suggestions(description, &rule_candidates);

    // Layer 3: fuzzy token fallback when fewer than MAX_SUGGESTIONS so far.
    let so_far = usize::from(exact_candidate.is_some()) + rule_suggestions.len();
    let fuzzy_candidates: Vec<MappingCandidate> = if so_far < MAX_SUGGESTIONS && !normalized.is_empty() {
        let tokens = domain::fuzzy_tokens(&normalized);
        if tokens.is_empty() {
            Vec::new()
        } else {
            merchant_mappings::find_fuzzy_candidates(&mut cx.tx, &normalized, &tokens, (MAX_SUGGESTIONS * 3) as i64)
                .await?
                .into_iter()
                .map(|m| m.to_candidate())
                .collect()
        }
    } else {
        Vec::new()
    };

    let suggestions = domain::assemble_suggestions(
        &normalized,
        exact_candidate.as_ref(),
        rule_suggestions,
        &fuzzy_candidates,
    );
    let top_suggestion = domain::compute_top_suggestion(&normalized, &suggestions);

    Ok(json!({
        "transaction_id": txn.id,
        "normalized_merchant_name": normalized,
        "suggestions": suggestions,
        "top_suggestion": top_suggestion,
    }))
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}
