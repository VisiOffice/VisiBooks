use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction as domain_bt;
use visibooks_domain::ledger::EntrySource;
use visibooks_domain::rule::{
    self as domain, AmountMatch, DerivedRuleFromRows, PREVIEW_LIMIT, PROPOSAL_PREVIEW_SAMPLE_LIMIT,
    RULE_TYPE_CATEGORIZATION, RuleAction, RuleDefinition, RuleError, SOURCE_BOOKS_API,
};
use visibooks_domain::segment::{self as domain_seg, LineSegmentAssignment, SegmentCheckLine, SegmentInfo};
use visibooks_store::rules::{self, CategorizationRuleRow, ListRulesFilter, NewRuleVersion, RuleVersionRow};
use visibooks_store::{accounts, bank_transactions, connections, contacts, segments};

use super::bank_transaction as bank_txn_cmd;
use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "rule.list" => list(cx, parse(input)?).await,
        "rule.get" => get(cx, parse(input)?).await,
        "rule.create" => create(cx, parse(input)?).await,
        "rule.update" => update(cx, parse(input)?).await,
        "rule.deactivate" => deactivate(cx, parse(input)?).await,
        "rule.preview" => preview(cx, parse(input)?).await,
        "rule.apply" => apply(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn rule_err(e: RuleError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn require_person_id(actor: &Actor, command: &'static str) -> Result<Uuid, CommandError> {
    match actor {
        Actor::Person { person_id } => Ok(*person_id),
        Actor::Agent { .. } | Actor::System => Err(CommandError::PersonOnly(command)),
    }
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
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

fn dedupe_ids(ids: Vec<Uuid>) -> Vec<Uuid> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

pub(crate) async fn validate_references(
    cx: &mut Cx<'_>,
    category_account_id: Option<Uuid>,
    feed_account_id: Option<Uuid>,
    contact_id: Option<Uuid>,
) -> Result<(), CommandError> {
    if let Some(acct_id) = category_account_id {
        let Some(acct) = accounts::get_by_id(&mut cx.tx, acct_id).await? else {
            return Err(CommandError::refused(
                "account_not_found",
                format!("category account {acct_id} not found"),
            ));
        };
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!("category account {} ({}) is inactive", acct.number, acct.name),
            ));
        }
    }
    if let Some(feed_id) = feed_account_id
        && connections::get_feed_account(&mut cx.tx, feed_id).await?.is_none()
    {
        return Err(CommandError::refused(
            "feed_account_not_found",
            format!("feed account {feed_id} not found"),
        ));
    }
    if let Some(cid) = contact_id
        && contacts::get_by_id(&mut cx.tx, cid).await?.is_none()
    {
        return Err(CommandError::refused(
            "contact_not_found",
            format!("contact {cid} not found"),
        ));
    }
    Ok(())
}

/// Validates segment assignments attached to a categorization rule: every
/// segment must exist, match its declared segment type, be unique per segment
/// type, and not be closed.
pub(crate) async fn validate_segments_for_rule(
    cx: &mut Cx<'_>,
    category_account_id: Option<Uuid>,
    assignments: &[LineSegmentAssignment],
) -> Result<(), CommandError> {
    if assignments.is_empty() {
        return Ok(());
    }
    let mut seg_infos: BTreeMap<Uuid, SegmentInfo> = BTreeMap::new();
    let mut type_names: BTreeMap<Uuid, String> = BTreeMap::new();
    for a in assignments {
        if let Some(seg) = segments::get_segment_by_id(&mut cx.tx, a.segment_id).await? {
            if !type_names.contains_key(&seg.segment_type_id)
                && let Some(st) = segments::get_type_by_id(&mut cx.tx, seg.segment_type_id).await?
            {
                type_names.insert(st.id, st.name);
            }
            seg_infos.insert(
                seg.id,
                SegmentInfo {
                    segment_type_id: seg.segment_type_id,
                    segment_type_name: type_names.get(&seg.segment_type_id).cloned(),
                    status: seg.status,
                    name: Some(seg.name),
                },
            );
        }
    }
    let check_lines = [SegmentCheckLine {
        account_id: category_account_id.unwrap_or_else(Uuid::nil),
        account_name: Some("rule".to_owned()),
        segments: assignments.to_vec(),
    }];
    domain_seg::check_line_segments(&check_lines, &BTreeMap::new(), &seg_infos)
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))
}

/// Shared creation path used by `rule.create`, `proposal.approve` (`automation`
/// and `always_do_this`), and `business_context.answer` (`always_do_this`).
pub(crate) async fn create_rule_in_tx(
    cx: &mut Cx<'_>,
    def: &RuleDefinition,
    source: &str,
    created_by: Option<Uuid>,
    evidence: &Value,
) -> Result<(CategorizationRuleRow, RuleVersionRow), CommandError> {
    domain::validate_definition(def).map_err(rule_err)?;
    validate_references(cx, def.category_account_id, def.feed_account_id, def.contact_id).await?;
    validate_segments_for_rule(cx, def.category_account_id, &def.segments).await?;

    let created = rules::create(&mut cx.tx, cx.company_id, def, cx.now).await?;
    let snap = domain::build_rule_snapshot(def);
    let captured = rules::capture_rule_version(
        &mut cx.tx,
        cx.company_id,
        NewRuleVersion {
            rule_id: created.id,
            definition_sha256: &snap.definition_sha256,
            snapshot: &snap.snapshot,
            evidence,
            source,
            created_by,
        },
        cx.now,
    )
    .await?;

    let hydrated = rules::get(&mut cx.tx, created.id)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;

    cx.emit(
        "rule.created",
        Some(hydrated.id),
        json!({
            "rule_id": hydrated.id,
            "name": hydrated.name,
            "description_pattern": hydrated.description_pattern,
            "rule_action": hydrated.rule_action,
            "amount_match": hydrated.amount_match,
            "active": hydrated.active,
            "auto_apply": hydrated.auto_apply,
            "source": source,
            "rule_version_id": captured.version.id,
            "rule_version": captured.version.version_number,
            "definition_sha256": captured.version.definition_sha256,
        }),
    )
    .await?;

    Ok((hydrated, captured.version))
}

// ── rule.list ─────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    active: Option<bool>,
    auto_apply: Option<bool>,
    rule_action: Option<RuleAction>,
    feed_account_id: Option<Uuid>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let rows = rules::list(
        &mut cx.tx,
        &ListRulesFilter {
            active: input.active,
            auto_apply: input.auto_apply,
            rule_action: input.rule_action,
            feed_account_id: input.feed_account_id,
        },
    )
    .await?;
    Ok(json!({ "rules": rows }))
}

// ── rule.get ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let rule = rules::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;
    let versions = rules::list_versions(&mut cx.tx, rule.id).await?;
    Ok(json!({
        "rule": rule,
        "versions": versions,
    }))
}

// ── rule.create ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    description_pattern: String,
    rule_action: Option<RuleAction>,
    amount_match: Option<AmountMatch>,
    amount_value_cents: Option<i64>,
    amount_max_cents: Option<i64>,
    category_account_id: Option<Uuid>,
    feed_account_id: Option<Uuid>,
    contact_id: Option<Uuid>,
    #[serde(default)]
    segments: Vec<LineSegmentAssignment>,
    active: Option<bool>,
    auto_apply: Option<bool>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let person_id = require_person_id(cx.actor, "rule.create")?;
    let name = domain::validate_name(&input.name).map_err(rule_err)?;
    let description_pattern = domain::validate_pattern(&input.description_pattern).map_err(rule_err)?;

    let def = RuleDefinition {
        name,
        description_pattern,
        rule_action: input.rule_action.unwrap_or(RuleAction::Categorize),
        amount_match: input.amount_match.unwrap_or(AmountMatch::Any),
        amount_value_cents: input.amount_value_cents.map(Cents),
        amount_max_cents: input.amount_max_cents.map(Cents),
        category_account_id: input.category_account_id,
        feed_account_id: input.feed_account_id,
        contact_id: input.contact_id,
        segments: domain::canonical_segments(&input.segments),
        active: input.active.unwrap_or(true),
        auto_apply: input.auto_apply.unwrap_or(false),
    };

    let (rule, version) = create_rule_in_tx(cx, &def, SOURCE_BOOKS_API, Some(person_id), &json!({})).await?;

    Ok(json!({
        "rule": rule,
        "version": version,
    }))
}

// ── rule.update ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    description_pattern: Option<String>,
    rule_action: Option<RuleAction>,
    amount_match: Option<AmountMatch>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    amount_value_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    amount_max_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    category_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    feed_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    contact_id: Option<Option<Uuid>>,
    segments: Option<Vec<LineSegmentAssignment>>,
    active: Option<bool>,
    auto_apply: Option<bool>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let person_id = require_person_id(cx.actor, "rule.update")?;
    let before = rules::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;
    let before_def = before.to_definition();

    let name = match input.name {
        Some(ref raw) => domain::validate_name(raw).map_err(rule_err)?,
        None => before.name.clone(),
    };
    let description_pattern = match input.description_pattern {
        Some(ref raw) => domain::validate_pattern(raw).map_err(rule_err)?,
        None => before.description_pattern.clone(),
    };
    let rule_action = input.rule_action.unwrap_or(before.rule_action);
    let amount_match = input.amount_match.unwrap_or(before.amount_match);

    // When transitioning `rule_action` to `ignore`, clear `category_account_id`
    // unless the caller explicitly provided one (in which case validation refuses).
    let category_account_id = match input.category_account_id {
        Some(explicit) => explicit,
        None if rule_action == RuleAction::Ignore && before.rule_action != RuleAction::Ignore => None,
        None => before.category_account_id,
    };

    // Similarly clear irrelevant amount bounds when switching `amount_match`
    // unless the caller explicitly supplied them.
    let amount_value_cents = match input.amount_value_cents {
        Some(explicit) => explicit.map(Cents),
        None if amount_match == AmountMatch::Any && before.amount_match != AmountMatch::Any => None,
        None => before.amount_value_cents,
    };
    let amount_max_cents = match input.amount_max_cents {
        Some(explicit) => explicit.map(Cents),
        None if amount_match != AmountMatch::Between && before.amount_match == AmountMatch::Between => None,
        None => before.amount_max_cents,
    };

    let feed_account_id = input.feed_account_id.unwrap_or(before.feed_account_id);
    let contact_id = input.contact_id.unwrap_or(before.contact_id);
    let rule_segments = match input.segments {
        Some(segs) => domain::canonical_segments(&segs),
        None => before_def.segments.clone(),
    };
    let active = input.active.unwrap_or(before.active);
    let auto_apply = input.auto_apply.unwrap_or(before.auto_apply);

    let after_def = RuleDefinition {
        name,
        description_pattern,
        rule_action,
        amount_match,
        amount_value_cents,
        amount_max_cents,
        category_account_id,
        feed_account_id,
        contact_id,
        segments: rule_segments,
        active,
        auto_apply,
    };

    domain::validate_definition(&after_def).map_err(rule_err)?;

    if after_def == before_def {
        return Err(CommandError::NoChange("rule.update"));
    }

    // Validate only references that were added or changed so unrelated
    // historical references do not block toggling active/name.
    validate_references(
        cx,
        (after_def.category_account_id != before_def.category_account_id)
            .then_some(after_def.category_account_id)
            .flatten(),
        (after_def.feed_account_id != before_def.feed_account_id)
            .then_some(after_def.feed_account_id)
            .flatten(),
        (after_def.contact_id != before_def.contact_id)
            .then_some(after_def.contact_id)
            .flatten(),
    )
    .await?;
    if after_def.segments != before_def.segments {
        validate_segments_for_rule(cx, after_def.category_account_id, &after_def.segments).await?;
    }

    rules::update(&mut cx.tx, before.id, &after_def, cx.now)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;

    let snap = domain::build_rule_snapshot(&after_def);
    let captured = rules::capture_rule_version(
        &mut cx.tx,
        cx.company_id,
        NewRuleVersion {
            rule_id: before.id,
            definition_sha256: &snap.definition_sha256,
            snapshot: &snap.snapshot,
            evidence: &json!({}),
            source: SOURCE_BOOKS_API,
            created_by: Some(person_id),
        },
        cx.now,
    )
    .await?;

    let hydrated = rules::get(&mut cx.tx, before.id)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;

    cx.emit(
        "rule.updated",
        Some(hydrated.id),
        json!({
            "rule_id": hydrated.id,
            "rule_version_id": captured.version.id,
            "rule_version": captured.version.version_number,
            "version_created": captured.created,
            "definition_sha256": captured.version.definition_sha256,
            "active": hydrated.active,
            "auto_apply": hydrated.auto_apply,
        }),
    )
    .await?;

    Ok(json!({
        "rule": hydrated,
        "version": captured.version,
        "version_created": captured.created,
    }))
}

// ── rule.deactivate ───────────────────────────────────────────────────────────

async fn deactivate(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let person_id = require_person_id(cx.actor, "rule.deactivate")?;
    let before = rules::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;

    if !before.active && !before.auto_apply {
        return Err(CommandError::NoChange("rule.deactivate"));
    }

    let updated = rules::deactivate(&mut cx.tx, before.id, cx.now)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;

    let after_def = updated.to_definition();
    let snap = domain::build_rule_snapshot(&after_def);
    let captured = rules::capture_rule_version(
        &mut cx.tx,
        cx.company_id,
        NewRuleVersion {
            rule_id: updated.id,
            definition_sha256: &snap.definition_sha256,
            snapshot: &snap.snapshot,
            evidence: &json!({}),
            source: SOURCE_BOOKS_API,
            created_by: Some(person_id),
        },
        cx.now,
    )
    .await?;

    let hydrated = rules::get(&mut cx.tx, updated.id)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;

    cx.emit(
        "rule.deactivated",
        Some(hydrated.id),
        json!({
            "rule_id": hydrated.id,
            "rule_version_id": captured.version.id,
            "rule_version": captured.version.version_number,
            "version_created": captured.created,
            "definition_sha256": captured.version.definition_sha256,
        }),
    )
    .await?;

    Ok(json!({
        "rule": hydrated,
        "version": captured.version,
    }))
}

// ── rule.preview ──────────────────────────────────────────────────────────────

async fn preview(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let rule = rules::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;
    let def = rule.to_definition();
    let (count, transactions) = rules::preview_matches(&mut cx.tx, &def, PREVIEW_LIMIT).await?;

    Ok(json!({
        "rule_id": rule.id,
        "count": count,
        "transactions": transactions,
    }))
}

// ── rule.apply ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyInput {
    id: Uuid,
    exclude_ids: Option<Vec<Uuid>>,
    only_ids: Option<Vec<Uuid>>,
}

#[derive(Debug, Serialize)]
pub struct ApplyFailure {
    pub id: Uuid,
    pub code: &'static str,
    pub error: String,
}

#[derive(Debug)]
pub struct ApplyOutcome {
    pub rule: CategorizationRuleRow,
    pub version: RuleVersionRow,
    pub successes: Vec<Uuid>,
    pub failures: Vec<ApplyFailure>,
}

/// Categorizes one pending row through #51's single posting path
/// (`bank_transaction::categorize_row`) with lineage naming the exact rule
/// version. A locked period surfaces as a per-row `period_locked` failure.
async fn apply_categorize_row(
    cx: &mut Cx<'_>,
    rule: &CategorizationRuleRow,
    version: &RuleVersionRow,
    txn_id: Uuid,
) -> Result<Uuid, CommandError> {
    let row = bank_transactions::get_for_update(&mut cx.tx, txn_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    let account_id = rule
        .category_account_id
        .ok_or_else(|| CommandError::refused("category_account_required", "categorize rule has no category account"))?;
    let memo = row.description.clone();
    let outcome = bank_txn_cmd::categorize_row(
        cx,
        &row,
        bank_txn_cmd::Categorization {
            target: bank_txn_cmd::CategorizationTarget::Single { account_id },
            period_id: None,
            memo,
            contact_id: rule.contact_id,
            segments: rule.segment_assignments(),
            source: EntrySource::Import,
            learn_merchant_memory: true,
        },
        bank_txn_cmd::CategorizationLineage {
            rule_type: Some(RULE_TYPE_CATEGORIZATION.to_owned()),
            rule_id: Some(rule.id),
            rule_version: Some(version.version_number),
            rule_version_id: Some(version.id),
            evidence: json!({
                "application": "categorization_rule",
                "rule_name": rule.name,
                "rule_version": version.version_number,
                "rule_version_id": version.id,
                "rule_definition_sha256": version.definition_sha256,
            }),
            ..Default::default()
        },
    )
    .await?;
    Ok(outcome.transaction.id)
}

async fn apply_ignore_row(
    cx: &mut Cx<'_>,
    rule: &CategorizationRuleRow,
    version: &RuleVersionRow,
    txn_id: Uuid,
) -> Result<Uuid, CommandError> {
    let before = bank_transactions::get_for_update(&mut cx.tx, txn_id)
        .await?
        .ok_or(CommandError::NotFound("bank_transaction"))?;
    domain_bt::validate_ignore(before.status).map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let updated = bank_transactions::set_ignored(&mut cx.tx, before.id, cx.now)
        .await
        .map_err(|e| CommandError::Internal(e.into()))?
        .ok_or(CommandError::NotFound("bank_transaction"))?;

    // Every rule outcome is traceable to the exact content-addressed rule
    // version (fixing legacy Rails, where ignore wrote no lineage or event).
    cx.emit(
        "bank_transaction.ignored",
        Some(updated.id),
        json!({
            "bank_transaction_id": updated.id,
            "feed_account_id": updated.feed_account_id,
            "from_status": before.status,
            "to_status": updated.status,
            "application": "categorization_rule",
            "rule_type": RULE_TYPE_CATEGORIZATION,
            "rule_id": rule.id,
            "rule_name": rule.name,
            "rule_version": version.version_number,
            "rule_version_id": version.id,
            "rule_definition_sha256": version.definition_sha256,
        }),
    )
    .await?;

    Ok(updated.id)
}

/// Applies one categorization rule over matching pending transactions
/// oldest-first. Used by `rule.apply` and by post-import automation.
pub async fn apply_rule_in_tx(
    cx: &mut Cx<'_>,
    rule_id: Uuid,
    exclude_ids: Option<&[Uuid]>,
    only_ids: Option<&[Uuid]>,
) -> Result<ApplyOutcome, CommandError> {
    let rule = rules::get_for_update(&mut cx.tx, rule_id)
        .await?
        .ok_or(CommandError::NotFound("rule"))?;
    let def = rule.to_definition();
    let snap = domain::build_rule_snapshot(&def);

    let captured = rules::capture_rule_version(
        &mut cx.tx,
        cx.company_id,
        NewRuleVersion {
            rule_id: rule.id,
            definition_sha256: &snap.definition_sha256,
            snapshot: &snap.snapshot,
            evidence: &json!({}),
            source: SOURCE_BOOKS_API,
            created_by: actor_person_id(cx.actor),
        },
        cx.now,
    )
    .await?;
    let version = captured.version;

    let candidate_ids = rules::matching_pending_ids_oldest_first(&mut cx.tx, &def, exclude_ids, only_ids).await?;

    let mut successes = Vec::new();
    let mut failures = Vec::new();

    for txn_id in candidate_ids {
        let rule_clone = rule.clone();
        let version_clone = version.clone();
        let res = cx
            .in_savepoint("rule_apply_row", move |cx| {
                Box::pin(async move {
                    match rule_clone.rule_action {
                        RuleAction::Ignore => apply_ignore_row(cx, &rule_clone, &version_clone, txn_id).await,
                        RuleAction::Categorize => apply_categorize_row(cx, &rule_clone, &version_clone, txn_id).await,
                    }
                })
            })
            .await;

        match res {
            Ok(id) => successes.push(id),
            Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
            Err(err) => failures.push(ApplyFailure {
                id: txn_id,
                code: err.code(),
                error: err.to_string(),
            }),
        }
    }

    let final_rule = if !successes.is_empty() {
        let delta = i32::try_from(successes.len()).unwrap_or(i32::MAX);
        let updated = rules::increment_applied_count(&mut cx.tx, rule.id, delta, cx.now)
            .await?
            .ok_or(CommandError::NotFound("rule"))?;

        cx.emit(
            "rule.applied",
            Some(updated.id),
            json!({
                "rule_id": updated.id,
                "rule_name": updated.name,
                "rule_action": updated.rule_action,
                "rule_version_id": version.id,
                "rule_version": version.version_number,
                "rule_definition_sha256": version.definition_sha256,
                "applied_count": successes.len(),
                "failed_count": failures.len(),
                "transaction_ids": successes,
            }),
        )
        .await?;

        updated
    } else {
        rules::get(&mut cx.tx, rule.id)
            .await?
            .ok_or(CommandError::NotFound("rule"))?
    };

    Ok(ApplyOutcome {
        rule: final_rule,
        version,
        successes,
        failures,
    })
}

async fn apply(cx: &mut Cx<'_>, input: ApplyInput) -> Result<Value, CommandError> {
    let _person_id = require_person_id(cx.actor, "rule.apply")?;
    let exclude = input.exclude_ids.map(dedupe_ids);
    let only = input.only_ids.map(dedupe_ids);

    let outcome = apply_rule_in_tx(cx, input.id, exclude.as_deref(), only.as_deref()).await?;

    // No matching rows at all is a no-op. When rows matched but every one
    // failed, return the per-row failures instead of hiding them.
    if outcome.successes.is_empty() && outcome.failures.is_empty() {
        return Err(CommandError::NoChange("rule.apply"));
    }

    Ok(json!({
        "rule": outcome.rule,
        "version": outcome.version,
        "successes": outcome.successes,
        "failures": outcome.failures,
    }))
}

// ── "Approve and always do this" shared rule upsert & conflict check (#277) ───

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AlwaysRuleOverride {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description_pattern: Option<String>,
    #[serde(default)]
    pub rule_action: Option<RuleAction>,
    #[serde(default)]
    pub category_account_id: Option<Uuid>,
    #[serde(default)]
    pub category_account_number: Option<String>,
    #[serde(default)]
    pub amount_match: Option<AmountMatch>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    pub amount_value_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    pub amount_max_cents: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    pub feed_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    pub contact_id: Option<Option<Uuid>>,
    #[serde(default)]
    pub segments: Option<Vec<LineSegmentAssignment>>,
    #[serde(default)]
    pub auto_apply: Option<bool>,
    #[serde(default)]
    pub update_rule_id: Option<Uuid>,
}

/// Validated, conflict-checked categorization rule ready to create or update
/// atomically once the approval/answer succeeds.
pub(crate) struct PreparedAlwaysRule {
    pub definition: RuleDefinition,
    pub target_rule_id: Option<Uuid>,
}

/// Outcome of committing a [`PreparedAlwaysRule`].
pub(crate) struct AlwaysRuleOutcome {
    pub rule: CategorizationRuleRow,
    pub version: RuleVersionRow,
    pub action_taken: &'static str,
}

fn serialize_conflict_item(rule: &CategorizationRuleRow, reason: domain::RuleConflictReason) -> Value {
    json!({
        "rule_id": rule.id,
        "rule_name": rule.name,
        "rule_version": rule.rule_version,
        "description_pattern": rule.description_pattern,
        "rule_action": rule.rule_action,
        "category_account_id": rule.category_account_id,
        "category_account_number": rule.category_account_number,
        "category_account_name": rule.category_account_name,
        "amount_match": rule.amount_match,
        "amount_value_cents": rule.amount_value_cents,
        "amount_max_cents": rule.amount_max_cents,
        "feed_account_id": rule.feed_account_id,
        "feed_account_name": rule.feed_account_name,
        "contact_id": rule.contact_id,
        "contact_name": rule.contact_name,
        "segments": rule.segments,
        "reason": reason.as_str(),
        "message": reason.description(),
    })
}

/// Resolves, validates, and conflict-checks a categorization rule derived from
/// approved rows (or an `ask_owner` categorization answer) before committing.
///
/// Refuses with HTTP 409 `rule_conflict` (carrying `conflicts: [...]`) whenever
/// the candidate rule would conflict with any existing active rule.
pub(crate) async fn prepare_always_rule_in_tx(
    cx: &mut Cx<'_>,
    derived: &DerivedRuleFromRows,
    override_opt: Option<&AlwaysRuleOverride>,
) -> Result<PreparedAlwaysRule, CommandError> {
    let ov = override_opt;
    let rule_action = ov.and_then(|o| o.rule_action).unwrap_or(RuleAction::Categorize);

    // Resolve category account (supports override by ID or account number).
    let (category_account_id, category_account_name) = match rule_action {
        RuleAction::Ignore => {
            if ov.is_some_and(|o| o.category_account_id.is_some() || o.category_account_number.is_some()) {
                return Err(rule_err(RuleError::CategoryAccountNotAllowed));
            }
            (None, None)
        }
        RuleAction::Categorize => {
            let explicit_id = ov.and_then(|o| o.category_account_id);
            let explicit_num = ov.and_then(|o| o.category_account_number.as_deref());
            match (explicit_id, explicit_num) {
                (Some(_), Some(_)) => {
                    return Err(CommandError::Invalid(
                        "provide either rule.category_account_id or rule.category_account_number, not both".into(),
                    ));
                }
                (Some(id), None) => {
                    let acct = accounts::get_by_id(&mut cx.tx, id).await?.ok_or_else(|| {
                        CommandError::refused("account_not_found", format!("category account {id} not found"))
                    })?;
                    (Some(acct.id), Some(acct.name))
                }
                (None, Some(raw_num)) => {
                    let num = raw_num.trim();
                    if num.is_empty() {
                        return Err(CommandError::Invalid(
                            "rule.category_account_number cannot be blank".into(),
                        ));
                    }
                    let acct = accounts::get_by_number(&mut cx.tx, num).await?.ok_or_else(|| {
                        CommandError::refused("account_not_found", format!("category account {num} not found"))
                    })?;
                    (Some(acct.id), Some(acct.name))
                }
                (None, None) => match derived.category_account_id {
                    Some(id) => {
                        let acct = accounts::get_by_id(&mut cx.tx, id).await?.ok_or_else(|| {
                            CommandError::refused("account_not_found", format!("category account {id} not found"))
                        })?;
                        (Some(acct.id), Some(acct.name))
                    }
                    None => return Err(rule_err(RuleError::CategoryAccountRequired)),
                },
            }
        }
    };

    // Resolve description pattern.
    let description_pattern = match ov.and_then(|o| o.description_pattern.as_deref()) {
        Some(raw) => domain::validate_pattern(raw).map_err(rule_err)?,
        None => match derived.description_pattern.as_deref() {
            Some(pat) => domain::validate_pattern(pat).map_err(rule_err)?,
            None => {
                return Err(CommandError::refused(
                    domain::RuleDerivationError::CannotDerivePattern.code(),
                    domain::RuleDerivationError::CannotDerivePattern.to_string(),
                ));
            }
        },
    };

    // Resolve amount match + bounds.
    let explicit_amount =
        ov.is_some_and(|o| o.amount_match.is_some() || o.amount_value_cents.is_some() || o.amount_max_cents.is_some());
    let (amount_match, amount_value_cents, amount_max_cents) = if explicit_amount {
        let am = ov.and_then(|o| o.amount_match).unwrap_or(derived.amount_match);
        let val = match ov.and_then(|o| o.amount_value_cents) {
            Some(v) => v.map(Cents),
            None if am == AmountMatch::Any => None,
            None => derived.amount_value_cents,
        };
        let max = match ov.and_then(|o| o.amount_max_cents) {
            Some(v) => v.map(Cents),
            None if am != AmountMatch::Between => None,
            None => derived.amount_max_cents,
        };
        (am, val, max)
    } else {
        (
            derived.amount_match,
            derived.amount_value_cents,
            derived.amount_max_cents,
        )
    };

    let feed_account_id = ov.and_then(|o| o.feed_account_id).flatten();
    let contact_id = match ov.and_then(|o| o.contact_id) {
        Some(explicit) => explicit,
        None => derived.contact_id,
    };
    let rule_segments = match ov.and_then(|o| o.segments.as_ref()) {
        Some(segs) => domain::canonical_segments(segs),
        None => domain::canonical_segments(&derived.segments),
    };
    let auto_apply = ov.and_then(|o| o.auto_apply).unwrap_or(true);
    let name = match ov.and_then(|o| o.name.as_deref()) {
        Some(raw) => domain::validate_name(raw).map_err(rule_err)?,
        None => domain::default_rule_name(rule_action, &description_pattern, category_account_name.as_deref()),
    };

    let mut candidate = RuleDefinition {
        name,
        description_pattern,
        rule_action,
        amount_match,
        amount_value_cents,
        amount_max_cents,
        category_account_id,
        feed_account_id,
        contact_id,
        segments: rule_segments,
        active: true,
        auto_apply,
    };

    domain::validate_definition(&candidate).map_err(rule_err)?;
    validate_references(
        cx,
        candidate.category_account_id,
        candidate.feed_account_id,
        candidate.contact_id,
    )
    .await?;
    validate_segments_for_rule(cx, candidate.category_account_id, &candidate.segments).await?;

    let explicit_update_id = ov.and_then(|o| o.update_rule_id);
    let explicit_target = match explicit_update_id {
        Some(id) => Some(
            rules::get(&mut cx.tx, id)
                .await?
                .ok_or(CommandError::NotFound("rule"))?,
        ),
        None => None,
    };

    let active_rules = rules::list_active_oldest_first(&mut cx.tx).await?;
    let mut conflicts: Vec<Value> = Vec::new();
    for existing in &active_rules {
        if explicit_update_id == Some(existing.id) {
            continue;
        }
        let existing_def = existing.to_definition();
        if let Some(reason) = domain::detect_rule_conflict(&existing_def, &candidate) {
            conflicts.push(serialize_conflict_item(existing, reason));
        }
    }

    if !conflicts.is_empty() {
        let summary = if conflicts.len() == 1 {
            let name = conflicts[0]["rule_name"].as_str().unwrap_or("existing rule");
            let msg = conflicts[0]["message"]
                .as_str()
                .unwrap_or("conflicts with existing rule");
            format!("cannot save rule: conflicts with active rule '{name}' ({msg})")
        } else {
            format!(
                "cannot save rule: conflicts with {} existing active rules",
                conflicts.len()
            )
        };
        let mut extra = Map::new();
        extra.insert("conflicts".into(), Value::Array(conflicts));
        return Err(CommandError::ConflictWith {
            code: "rule_conflict",
            detail: summary,
            extra,
        });
    }

    // If an explicit update target was specified, update it; otherwise, if an
    // existing active rule has the same pattern & feed scope (and did not
    // conflict, so its target agrees), update that existing rule in place and
    // widen its amount range if needed.
    if let Some(target) = explicit_target {
        return Ok(PreparedAlwaysRule {
            definition: candidate,
            target_rule_id: Some(target.id),
        });
    }

    if let Some(compatible) = active_rules.iter().find(|r| {
        r.description_pattern
            .eq_ignore_ascii_case(&candidate.description_pattern)
            && r.feed_account_id == candidate.feed_account_id
            && r.rule_action == candidate.rule_action
            && r.category_account_id == candidate.category_account_id
            && domain::canonical_segments(&r.segment_assignments()) == domain::canonical_segments(&candidate.segments)
            && !matches!((r.contact_id, candidate.contact_id), (Some(a), Some(b)) if a != b)
    }) {
        if !explicit_amount {
            // A single approved row derives `Any` (one row doesn't establish a
            // range), but widening an existing amount-limited rule to `Any`
            // would match far more than was approved. Widen only to cover the
            // approved rows' actual amounts.
            let incoming = match (candidate.amount_match, derived.observed_amount_range) {
                (AmountMatch::Any, Some((lo, hi))) if compatible.amount_match != AmountMatch::Any => {
                    if lo == hi {
                        (AmountMatch::Equals, Some(lo), None)
                    } else {
                        (AmountMatch::Between, Some(lo), Some(hi))
                    }
                }
                _ => (
                    candidate.amount_match,
                    candidate.amount_value_cents,
                    candidate.amount_max_cents,
                ),
            };
            let (am, lo, hi) = domain::merge_amount_match(
                (
                    compatible.amount_match,
                    compatible.amount_value_cents,
                    compatible.amount_max_cents,
                ),
                incoming,
            );
            candidate.amount_match = am;
            candidate.amount_value_cents = lo;
            candidate.amount_max_cents = hi;
        }
        if candidate.contact_id.is_none() {
            candidate.contact_id = compatible.contact_id;
        }
        if ov.and_then(|o| o.name.as_deref()).is_none() {
            candidate.name = compatible.name.clone();
        }
        return Ok(PreparedAlwaysRule {
            definition: candidate,
            target_rule_id: Some(compatible.id),
        });
    }

    Ok(PreparedAlwaysRule {
        definition: candidate,
        target_rule_id: None,
    })
}

/// Persists a [`PreparedAlwaysRule`] (creating a new versioned rule or updating
/// the resolved existing rule with a new immutable version carrying provenance).
pub(crate) async fn commit_always_rule_in_tx(
    cx: &mut Cx<'_>,
    prepared: PreparedAlwaysRule,
    source: &str,
    person_id: Uuid,
    evidence: &Value,
) -> Result<AlwaysRuleOutcome, CommandError> {
    if let Some(target_id) = prepared.target_rule_id {
        let before = rules::get_for_update(&mut cx.tx, target_id)
            .await?
            .ok_or(CommandError::NotFound("rule"))?;
        let before_def = before.to_definition();
        if prepared.definition == before_def {
            let version = match before.current_rule_version_id {
                Some(vid) => rules::get_version(&mut cx.tx, vid)
                    .await?
                    .ok_or(CommandError::NotFound("rule_version"))?,
                None => {
                    let snap = domain::build_rule_snapshot(&prepared.definition);
                    rules::capture_rule_version(
                        &mut cx.tx,
                        cx.company_id,
                        NewRuleVersion {
                            rule_id: before.id,
                            definition_sha256: &snap.definition_sha256,
                            snapshot: &snap.snapshot,
                            evidence,
                            source,
                            created_by: Some(person_id),
                        },
                        cx.now,
                    )
                    .await?
                    .version
                }
            };
            return Ok(AlwaysRuleOutcome {
                rule: before,
                version,
                action_taken: "unchanged",
            });
        }

        rules::update(&mut cx.tx, before.id, &prepared.definition, cx.now)
            .await?
            .ok_or(CommandError::NotFound("rule"))?;

        let snap = domain::build_rule_snapshot(&prepared.definition);
        let captured = rules::capture_rule_version(
            &mut cx.tx,
            cx.company_id,
            NewRuleVersion {
                rule_id: before.id,
                definition_sha256: &snap.definition_sha256,
                snapshot: &snap.snapshot,
                evidence,
                source,
                created_by: Some(person_id),
            },
            cx.now,
        )
        .await?;

        let hydrated = rules::get(&mut cx.tx, before.id)
            .await?
            .ok_or(CommandError::NotFound("rule"))?;

        cx.emit(
            "rule.updated",
            Some(hydrated.id),
            json!({
                "rule_id": hydrated.id,
                "rule_version_id": captured.version.id,
                "rule_version": captured.version.version_number,
                "version_created": captured.created,
                "definition_sha256": captured.version.definition_sha256,
                "source": source,
                "evidence": evidence,
                "active": hydrated.active,
                "auto_apply": hydrated.auto_apply,
            }),
        )
        .await?;

        return Ok(AlwaysRuleOutcome {
            rule: hydrated,
            version: captured.version,
            action_taken: "updated",
        });
    }

    let (rule, version) = create_rule_in_tx(cx, &prepared.definition, source, Some(person_id), evidence).await?;
    Ok(AlwaysRuleOutcome {
        rule,
        version,
        action_taken: "created",
    })
}

/// Computes the past-bank-row match preview for a rule derived by "approve and
/// always do this" (#286), using the rule's own matcher across all historical
/// bank rows in the company.
pub(crate) async fn preview_always_rule_historical_matches(
    cx: &mut Cx<'_>,
    def: &RuleDefinition,
) -> Result<Value, CommandError> {
    let sample_limit = usize::try_from(PROPOSAL_PREVIEW_SAMPLE_LIMIT).unwrap_or(10);
    let (matching_count, sample_transactions) =
        rules::preview_historical_matches(&mut cx.tx, def, sample_limit).await?;
    Ok(json!({
        "matching_count": matching_count,
        "sample_limit": sample_limit,
        "sample_transactions": sample_transactions,
    }))
}
