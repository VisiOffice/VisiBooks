//! Stripe Connect onboarding and settings commands (issue #77):
//! - `stripe_connect.authorize`
//! - `stripe_connect.status`
//! - `stripe_connect.toggle`
//! - `stripe_connect.set_payment_methods`
//! - `stripe_connect.disconnect`

use serde::Deserialize;
use serde_json::{Value, json};
use visibooks_domain::account::{self as domain_account, AccountRuleError, AccountSubType, AccountType, NormalBalance};
use visibooks_domain::stripe_connect::{
    self as domain, DEFAULT_PAYMENT_CLEARING_ACCOUNT_NAME, DEFAULT_PROCESSING_FEE_ACCOUNT_NAME,
};
use visibooks_store::accounts::{self, NewAccount, WriteError as AccountWriteError};
use visibooks_store::settings;
use visibooks_store::stripe_connect::{self as store_connect, StripeConnectWriteError};

use super::{CommandError, Cx, parse};
use crate::stripe_connect::{DeauthorizeOutcome, StripeConnectError, validate_return_url};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "stripe_connect.authorize" => {
            let _: Empty = parse(input)?;
            authorize(cx).await
        }
        "stripe_connect.status" => {
            let _: Empty = parse(input)?;
            status(cx).await
        }
        "stripe_connect.toggle" => toggle(cx, parse(input)?).await,
        "stripe_connect.set_payment_methods" => set_payment_methods(cx, parse(input)?).await,
        "stripe_connect.disconnect" => {
            let _: Empty = parse(input)?;
            disconnect(cx).await
        }
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToggleInput {
    enabled: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPaymentMethodsInput {
    accepted_payment_methods: Vec<String>,
}

fn map_stripe_err(err: StripeConnectError) -> CommandError {
    match err {
        StripeConnectError::NotConfigured => CommandError::refused(
            "stripe_connect_not_configured",
            "Stripe Connect is not configured on this server",
        ),
        StripeConnectError::Config(msg) => CommandError::refused("stripe_connect_misconfigured", msg),
        StripeConnectError::Transport(msg)
        | StripeConnectError::HttpStatus { message: msg, .. }
        | StripeConnectError::InvalidResponse(msg) => CommandError::refused("stripe_connect_api_error", msg),
    }
}

fn map_write_err(err: StripeConnectWriteError) -> CommandError {
    match err {
        StripeConnectWriteError::DuplicateAccountId => CommandError::refused(
            "stripe_connect_account_in_use",
            "this Stripe Connect account is already linked to another company",
        ),
        StripeConnectWriteError::Db(e) => CommandError::Internal(e),
    }
}

fn map_account_rule_err(err: AccountRuleError) -> CommandError {
    CommandError::refused("payment_account_creation_failed", err.to_string())
}

fn map_account_write_err(err: AccountWriteError) -> CommandError {
    match err {
        AccountWriteError::DuplicateNumber => {
            CommandError::refused("duplicate_account_number", "payment account number already exists")
        }
        AccountWriteError::DuplicateAccountsPayable => CommandError::refused(
            "duplicate_accounts_payable",
            "company already has an accounts_payable account",
        ),
        AccountWriteError::Db(e) => CommandError::Internal(e),
    }
}

async fn authorize(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let raw_return_url = cx.stripe_connect_return_url.ok_or_else(|| {
        CommandError::refused(
            "stripe_connect_return_url_missing",
            "Stripe Connect return URL is not configured",
        )
    })?;
    let return_url = validate_return_url(raw_return_url).map_err(map_stripe_err)?;

    store_connect::lock_settings_row(&mut cx.tx, cx.company_id).await?;
    let current = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let existing_account_id = current.stripe_connect_account_id;
    let created_account = existing_account_id.is_none();

    if cx.preview {
        cx.emit(
            "stripe_connect.authorized",
            Some(cx.company_id),
            json!({
                "stripe_connect_account_id": existing_account_id,
                "created_account": created_account,
                "preview": true,
            }),
        )
        .await?;
        return Ok(json!({
            "url": Value::Null,
            "expires_at": Value::Null,
            "stripe_connect_account_id": existing_account_id,
            "created_account": created_account,
            "return_url": return_url,
        }));
    }

    let account_id = match existing_account_id {
        Some(id) => id,
        None => {
            let created = cx.stripe_connect.create_account().await.map_err(map_stripe_err)?;
            store_connect::set_account_id(&mut cx.tx, cx.company_id, &created.id, cx.now)
                .await
                .map_err(map_write_err)?;
            created.id
        }
    };

    let link = cx
        .stripe_connect
        .create_account_link(&account_id, &return_url, &return_url)
        .await
        .map_err(map_stripe_err)?;

    cx.emit(
        "stripe_connect.authorized",
        Some(cx.company_id),
        json!({
            "stripe_connect_account_id": account_id,
            "created_account": created_account,
        }),
    )
    .await?;

    Ok(json!({
        "url": link.url,
        "expires_at": link.expires_at,
        "stripe_connect_account_id": account_id,
        "created_account": created_account,
        "return_url": return_url,
    }))
}

async fn status(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    // Serialize onboarding completion: without the lock, two status polls could
    // both see `onboarded_at` unset and both try to create the payment accounts.
    store_connect::lock_settings_row(&mut cx.tx, cx.company_id).await?;
    let mut current = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let mut newly_onboarded = false;
    let mut created_clearing_account_id = None;
    let mut created_fee_account_id = None;

    if let Some(account_id) = current.stripe_connect_account_id.clone()
        && current.stripe_connect_onboarded_at.is_none()
    {
        let remote = cx
            .stripe_connect
            .retrieve_account(&account_id)
            .await
            .map_err(map_stripe_err)?;

        if remote.charges_enabled {
            // Create both the Payment Clearing asset account and the Payment
            // Processing Fees expense account (if unset) and persist onboarding
            // in one checked step in the same transaction. Any failure rolls
            // back cleanly rather than leaving one account missing.
            let mut used_numbers = accounts::list_numbers(&mut cx.tx).await?;

            let clearing_id = match current.payment_clearing_account_id {
                Some(id) => id,
                None => {
                    let number = domain_account::next_available_number(
                        AccountType::Asset,
                        used_numbers.iter().map(String::as_str),
                    )
                    .map_err(map_account_rule_err)?;
                    let acct = accounts::create(
                        &mut cx.tx,
                        cx.company_id,
                        NewAccount {
                            number: &number,
                            name: DEFAULT_PAYMENT_CLEARING_ACCOUNT_NAME,
                            account_type: AccountType::Asset,
                            sub_type: Some(AccountSubType::Clearing),
                            normal_balance: NormalBalance::Debit,
                            cash_flow_category: None,
                            is_1099_reportable: false,
                            parent_id: None,
                            counterparty_company_id: None,
                            faces_owner: false,
                        },
                        cx.now,
                    )
                    .await
                    .map_err(map_account_write_err)?;
                    used_numbers.push(acct.number.clone());
                    cx.emit(
                        "account.created",
                        Some(acct.id),
                        json!({
                            "number": acct.number,
                            "name": acct.name,
                            "account_type": acct.account_type,
                            "sub_type": acct.sub_type,
                            "source": "stripe_connect.status",
                        }),
                    )
                    .await?;
                    created_clearing_account_id = Some(acct.id);
                    acct.id
                }
            };

            let fee_id = match current.processing_fee_account_id {
                Some(id) => id,
                None => {
                    let number = domain_account::next_available_number(
                        AccountType::Expense,
                        used_numbers.iter().map(String::as_str),
                    )
                    .map_err(map_account_rule_err)?;
                    let acct = accounts::create(
                        &mut cx.tx,
                        cx.company_id,
                        NewAccount {
                            number: &number,
                            name: DEFAULT_PROCESSING_FEE_ACCOUNT_NAME,
                            account_type: AccountType::Expense,
                            sub_type: Some(AccountSubType::OtherExpense),
                            normal_balance: NormalBalance::Debit,
                            cash_flow_category: None,
                            is_1099_reportable: false,
                            parent_id: None,
                            counterparty_company_id: None,
                            faces_owner: false,
                        },
                        cx.now,
                    )
                    .await
                    .map_err(map_account_write_err)?;
                    used_numbers.push(acct.number.clone());
                    cx.emit(
                        "account.created",
                        Some(acct.id),
                        json!({
                            "number": acct.number,
                            "name": acct.name,
                            "account_type": acct.account_type,
                            "sub_type": acct.sub_type,
                            "source": "stripe_connect.status",
                        }),
                    )
                    .await?;
                    created_fee_account_id = Some(acct.id);
                    acct.id
                }
            };

            current =
                store_connect::complete_onboarding(&mut cx.tx, cx.company_id, clearing_id, fee_id, cx.now).await?;
            newly_onboarded = true;

            cx.emit(
                "stripe_connect.onboarded",
                Some(cx.company_id),
                json!({
                    "stripe_connect_account_id": account_id,
                    "onboarded_at": current.stripe_connect_onboarded_at,
                    "online_payments_enabled": current.online_payments_enabled,
                    "payment_clearing_account_id": clearing_id,
                    "processing_fee_account_id": fee_id,
                    "created_clearing_account_id": created_clearing_account_id,
                    "created_fee_account_id": created_fee_account_id,
                }),
            )
            .await?;
        }
    }

    let has_account = current.stripe_connect_account_id.is_some();
    let charges_enabled = current.stripe_connect_onboarded_at.is_some();
    let connected = has_account && charges_enabled;
    let onboarding_pending = has_account && !charges_enabled;
    let available = domain::is_available(
        current.stripe_connect_account_id.as_deref(),
        current.online_payments_enabled,
    );

    if !newly_onboarded {
        cx.emit(
            "stripe_connect.status_checked",
            Some(cx.company_id),
            json!({
                "connected": connected,
                "onboarding_pending": onboarding_pending,
                "stripe_connect_account_id": current.stripe_connect_account_id,
            }),
        )
        .await?;
    }

    Ok(json!({
        "connected": connected,
        "onboarding_pending": onboarding_pending,
        "available": available,
        "online_payments_enabled": current.online_payments_enabled,
        "accepted_payment_methods": current.accepted_payment_methods,
        "stripe_connect_account_id": current.stripe_connect_account_id,
        "onboarded_at": current.stripe_connect_onboarded_at,
        "payment_clearing_account_id": current.payment_clearing_account_id,
        "processing_fee_account_id": current.processing_fee_account_id,
        "newly_onboarded": newly_onboarded,
        "created_clearing_account_id": created_clearing_account_id,
        "created_fee_account_id": created_fee_account_id,
    }))
}

async fn toggle(cx: &mut Cx<'_>, input: ToggleInput) -> Result<Value, CommandError> {
    let before = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if before.stripe_connect_account_id.is_none() {
        return Err(CommandError::refused(
            "stripe_connect_not_connected",
            "Stripe Connect is not connected",
        ));
    }

    let target = input.enabled.unwrap_or(!before.online_payments_enabled);
    if target == before.online_payments_enabled {
        return Err(CommandError::NoChange("stripe_connect.toggle"));
    }

    let updated = store_connect::set_online_payments_enabled(&mut cx.tx, cx.company_id, target, cx.now).await?;
    let available = domain::is_available(
        updated.stripe_connect_account_id.as_deref(),
        updated.online_payments_enabled,
    );

    cx.emit(
        "stripe_connect.toggled",
        Some(cx.company_id),
        json!({
            "from": before.online_payments_enabled,
            "to": updated.online_payments_enabled,
        }),
    )
    .await?;

    Ok(json!({
        "online_payments_enabled": updated.online_payments_enabled,
        "available": available,
    }))
}

async fn set_payment_methods(cx: &mut Cx<'_>, input: SetPaymentMethodsInput) -> Result<Value, CommandError> {
    let methods =
        domain::parse_accepted_payment_methods(&input.accepted_payment_methods).map_err(CommandError::Invalid)?;

    let before = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    if before.stripe_connect_account_id.is_none() {
        return Err(CommandError::refused(
            "stripe_connect_not_connected",
            "Stripe Connect is not connected",
        ));
    }

    if methods == before.accepted_payment_methods {
        return Err(CommandError::NoChange("stripe_connect.set_payment_methods"));
    }

    let updated = store_connect::set_accepted_payment_methods(&mut cx.tx, cx.company_id, &methods, cx.now).await?;

    cx.emit(
        "stripe_connect.payment_methods_updated",
        Some(cx.company_id),
        json!({
            "from": before.accepted_payment_methods,
            "to": updated.accepted_payment_methods,
        }),
    )
    .await?;

    Ok(json!({
        "accepted_payment_methods": updated.accepted_payment_methods,
    }))
}

async fn disconnect(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let before = settings::get_or_default(&mut cx.tx, cx.company_id).await?;
    let Some(account_id) = before.stripe_connect_account_id else {
        return Err(CommandError::refused(
            "stripe_connect_not_connected",
            "Stripe Connect is not connected",
        ));
    };

    // Never delete the customer's Stripe account. Only revoke our OAuth link
    // remotely (skipped during preview), and always clear our local settings
    // even if remote deauthorization fails.
    let deauthorized_remotely = if cx.preview {
        false
    } else {
        match cx.stripe_connect.deauthorize(&account_id).await {
            Ok(DeauthorizeOutcome::Deauthorized) => true,
            Ok(DeauthorizeOutcome::Skipped) => false,
            Err(err) => {
                tracing::warn!(
                    company_id = %cx.company_id,
                    error = %err,
                    "failed to deauthorize Stripe Connect account remotely; clearing local settings"
                );
                false
            }
        }
    };

    let updated = store_connect::clear_connection(&mut cx.tx, cx.company_id, cx.now).await?;

    cx.emit(
        "stripe_connect.disconnected",
        Some(cx.company_id),
        json!({
            "previous_account_id": account_id,
            "deauthorized_remotely": deauthorized_remotely,
        }),
    )
    .await?;

    Ok(json!({
        "connected": false,
        "online_payments_enabled": updated.online_payments_enabled,
        "previous_account_id": account_id,
        "deauthorized_remotely": deauthorized_remotely,
    }))
}
