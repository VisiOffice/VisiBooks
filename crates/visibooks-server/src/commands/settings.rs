use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::account::{AccountSubType, AccountType};
use visibooks_domain::settings::{self as domain_settings, AccountingBasis};
use visibooks_store::accounts;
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

fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

async fn validate_settings_account(
    cx: &mut Cx<'_>,
    account_id: Uuid,
    expected_type: AccountType,
    wrong_type_code: &'static str,
    label: &'static str,
) -> Result<(), CommandError> {
    let Some(acct) = accounts::get_by_id(&mut cx.tx, account_id).await? else {
        return Err(CommandError::refused(
            "account_not_found",
            format!("{label} account not found"),
        ));
    };
    if !acct.active {
        return Err(CommandError::refused(
            "account_inactive",
            format!("{label} account '{}' is inactive", acct.name),
        ));
    }
    if acct.account_type != expected_type {
        return Err(CommandError::refused(
            wrong_type_code,
            format!(
                "{label} account '{}' has type {}, expected {}",
                acct.name, acct.account_type, expected_type
            ),
        ));
    }
    Ok(())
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
    #[serde(default, deserialize_with = "deserialize_patch")]
    ar_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    tax_payable_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    sales_discounts_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_revenue_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_gain_loss_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    ap_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    payment_clearing_account_id: Option<Option<Uuid>>,
    auto_send_on_post: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    processing_fee_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    receipt_coverage_exclusion_patterns: Option<Option<Vec<String>>>,
    recurring_auto_post_enabled: Option<bool>,
    autopilot_enabled: Option<bool>,
    enabled_optional_checks: Option<Vec<String>>,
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
    if let Some(v) = input.ar_account_id {
        if let Some(id) = v {
            validate_settings_account(cx, id, AccountType::Asset, "invalid_ar_account", "accounts receivable").await?;
            // AR must be the receivable control account: a plain asset (a bank
            // account) would silently take receivable postings.
            let sub_type = accounts::get_by_id(&mut cx.tx, id).await?.and_then(|a| a.sub_type);
            if sub_type != Some(AccountSubType::AccountsReceivable) {
                return Err(CommandError::refused(
                    "invalid_ar_account",
                    "accounts receivable account must have sub_type accounts_receivable",
                ));
            }
        }
        if v != before.ar_account_id {
            changes.insert("ar_account_id".into(), json!({ "from": before.ar_account_id, "to": v }));
            next.ar_account_id = v;
        }
    }
    if let Some(v) = input.tax_payable_account_id {
        if let Some(id) = v {
            validate_settings_account(
                cx,
                id,
                AccountType::Liability,
                "invalid_tax_payable_account",
                "tax payable",
            )
            .await?;
        }
        if v != before.tax_payable_account_id {
            changes.insert(
                "tax_payable_account_id".into(),
                json!({ "from": before.tax_payable_account_id, "to": v }),
            );
            next.tax_payable_account_id = v;
        }
    }
    if let Some(v) = input.sales_discounts_account_id {
        if let Some(id) = v {
            validate_settings_account(
                cx,
                id,
                AccountType::Revenue,
                "invalid_sales_discounts_account",
                "sales discounts",
            )
            .await?;
        }
        if v != before.sales_discounts_account_id {
            changes.insert(
                "sales_discounts_account_id".into(),
                json!({ "from": before.sales_discounts_account_id, "to": v }),
            );
            next.sales_discounts_account_id = v;
        }
    }
    if let Some(v) = input.default_revenue_account_id {
        if let Some(id) = v {
            validate_settings_account(
                cx,
                id,
                AccountType::Revenue,
                "invalid_default_revenue_account",
                "default revenue",
            )
            .await?;
        }
        if v != before.default_revenue_account_id {
            changes.insert(
                "default_revenue_account_id".into(),
                json!({ "from": before.default_revenue_account_id, "to": v }),
            );
            next.default_revenue_account_id = v;
        }
    }
    if let Some(v) = input.default_gain_loss_account_id
        && v != before.default_gain_loss_account_id
    {
        if let Some(acct_id) = v {
            let acct = accounts::get_by_id(&mut cx.tx, acct_id).await?.ok_or_else(|| {
                CommandError::refused(
                    "account_not_found",
                    format!("default_gain_loss_account_id account {acct_id} not found in this company"),
                )
            })?;
            if !acct.active {
                return Err(CommandError::refused(
                    "account_inactive",
                    format!(
                        "default_gain_loss_account_id account {} ({}) is inactive",
                        acct.number, acct.name
                    ),
                ));
            }
        }
        changes.insert(
            "default_gain_loss_account_id".into(),
            json!({ "from": before.default_gain_loss_account_id, "to": v }),
        );
        next.default_gain_loss_account_id = v;
    }
    if let Some(v) = input.ap_account_id {
        if let Some(id) = v {
            validate_settings_account(cx, id, AccountType::Liability, "invalid_ap_account", "accounts payable").await?;
            let sub_type = accounts::get_by_id(&mut cx.tx, id).await?.and_then(|a| a.sub_type);
            if sub_type != Some(AccountSubType::AccountsPayable) {
                return Err(CommandError::refused(
                    "invalid_ap_account",
                    "accounts payable account must have sub_type accounts_payable",
                ));
            }
        }
        if v != before.ap_account_id {
            changes.insert("ap_account_id".into(), json!({ "from": before.ap_account_id, "to": v }));
            next.ap_account_id = v;
        }
    }
    if let Some(v) = input.payment_clearing_account_id {
        if let Some(id) = v {
            validate_settings_account(
                cx,
                id,
                AccountType::Asset,
                "invalid_payment_clearing_account",
                "payment clearing",
            )
            .await?;
        }
        if v != before.payment_clearing_account_id {
            changes.insert(
                "payment_clearing_account_id".into(),
                json!({ "from": before.payment_clearing_account_id, "to": v }),
            );
            next.payment_clearing_account_id = v;
        }
    }
    if let Some(v) = input.auto_send_on_post
        && v != before.auto_send_on_post
    {
        changes.insert(
            "auto_send_on_post".into(),
            json!({ "from": before.auto_send_on_post, "to": v }),
        );
        next.auto_send_on_post = v;
    }
    if let Some(v) = input.processing_fee_account_id {
        if let Some(id) = v {
            validate_settings_account(
                cx,
                id,
                AccountType::Expense,
                "invalid_processing_fee_account",
                "processing fee",
            )
            .await?;
        }
        if v != before.processing_fee_account_id {
            changes.insert(
                "processing_fee_account_id".into(),
                json!({ "from": before.processing_fee_account_id, "to": v }),
            );
            next.processing_fee_account_id = v;
        }
    }
    if let Some(v) = input.receipt_coverage_exclusion_patterns {
        let normalized = match v {
            Some(patterns) => Some(
                visibooks_domain::receipt_coverage::validate_exclusion_patterns(&patterns)
                    .map_err(|e| CommandError::Invalid(e.to_string()))?,
            ),
            None => None,
        };
        if normalized != before.receipt_coverage_exclusion_patterns {
            changes.insert(
                "receipt_coverage_exclusion_patterns".into(),
                json!({
                    "from": before.receipt_coverage_exclusion_patterns,
                    "to": normalized,
                }),
            );
            next.receipt_coverage_exclusion_patterns = normalized;
        }
    }
    if let Some(v) = input.recurring_auto_post_enabled
        && v != before.recurring_auto_post_enabled
    {
        changes.insert(
            "recurring_auto_post_enabled".into(),
            json!({ "from": before.recurring_auto_post_enabled, "to": v }),
        );
        next.recurring_auto_post_enabled = v;
    }
    if let Some(v) = input.autopilot_enabled
        && v != before.autopilot_enabled
    {
        changes.insert(
            "autopilot_enabled".into(),
            json!({ "from": before.autopilot_enabled, "to": v }),
        );
        next.autopilot_enabled = v;
    }
    if let Some(v) = input.enabled_optional_checks {
        let normalized = visibooks_domain::invariants::validate_enabled_optional_checks(&v)
            .map_err(|msg| CommandError::refused("unknown_optional_check", msg))?;
        if normalized != before.enabled_optional_checks {
            changes.insert(
                "enabled_optional_checks".into(),
                json!({
                    "from": before.enabled_optional_checks,
                    "to": normalized,
                }),
            );
            next.enabled_optional_checks = normalized;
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
