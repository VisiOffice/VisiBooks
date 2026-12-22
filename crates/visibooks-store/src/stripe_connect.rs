//! Persistence for per-company Stripe Connect settings and inbound Stripe
//! Connect webhook deduplication (issue #77).

use chrono::{DateTime, Utc};
use uuid::Uuid;
use visibooks_domain::stripe_connect::AcceptedPaymentMethod;

use crate::Tx;
use crate::settings::{self, CompanySettings};

#[derive(Debug, thiserror::Error)]
pub enum StripeConnectWriteError {
    #[error("Stripe Connect account ID is already linked to another company")]
    DuplicateAccountId,
    #[error(transparent)]
    Db(#[from] anyhow::Error),
}

fn map_write_err(err: sqlx::Error) -> StripeConnectWriteError {
    if let sqlx::Error::Database(ref db) = err
        && db.code().as_deref() == Some("23505")
        && db.constraint() == Some("company_settings_stripe_connect_account_unique")
    {
        return StripeConnectWriteError::DuplicateAccountId;
    }
    StripeConnectWriteError::Db(err.into())
}

/// Persists a newly created `stripe_connect_account_id` for `company_id`.
/// Must run inside a company-scoped transaction (`Store::begin(company_id)`).
pub async fn set_account_id(
    tx: &mut Tx,
    company_id: Uuid,
    account_id: &str,
    now: DateTime<Utc>,
) -> Result<CompanySettings, StripeConnectWriteError> {
    sqlx::query(
        "INSERT INTO company_settings (
             company_id,
             stripe_connect_account_id,
             created_at,
             updated_at
         )
         VALUES ($1, $2, $3, $3)
         ON CONFLICT (company_id) DO UPDATE
         SET stripe_connect_account_id = EXCLUDED.stripe_connect_account_id,
             updated_at = EXCLUDED.updated_at",
    )
    .bind(company_id)
    .bind(account_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_write_err)?;

    settings::get_or_default(tx, company_id)
        .await
        .map_err(StripeConnectWriteError::Db)
}

/// Marks a company's Stripe Connect account as onboarded, enables online
/// payments, and persists the payment clearing and processing fee account IDs
/// in one atomic update inside `tx`.
pub async fn complete_onboarding(
    tx: &mut Tx,
    company_id: Uuid,
    payment_clearing_account_id: Uuid,
    processing_fee_account_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanySettings> {
    sqlx::query(
        "UPDATE company_settings
         SET stripe_connect_onboarded_at = $2,
             online_payments_enabled = true,
             payment_clearing_account_id = $3,
             processing_fee_account_id = $4,
             updated_at = $2
         WHERE company_id = $1",
    )
    .bind(company_id)
    .bind(now)
    .bind(payment_clearing_account_id)
    .bind(processing_fee_account_id)
    .execute(&mut **tx)
    .await?;

    settings::get_or_default(tx, company_id).await
}

/// Sets `online_payments_enabled` for a connected company.
pub async fn set_online_payments_enabled(
    tx: &mut Tx,
    company_id: Uuid,
    enabled: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanySettings> {
    sqlx::query(
        "UPDATE company_settings
         SET online_payments_enabled = $2,
             updated_at = $3
         WHERE company_id = $1",
    )
    .bind(company_id)
    .bind(enabled)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    settings::get_or_default(tx, company_id).await
}

/// Sets `accepted_payment_methods` for a connected company.
pub async fn set_accepted_payment_methods(
    tx: &mut Tx,
    company_id: Uuid,
    methods: &[AcceptedPaymentMethod],
    now: DateTime<Utc>,
) -> anyhow::Result<CompanySettings> {
    let raw: Vec<&str> = methods.iter().map(|m| m.as_str()).collect();
    sqlx::query(
        "UPDATE company_settings
         SET accepted_payment_methods = $2,
             updated_at = $3
         WHERE company_id = $1",
    )
    .bind(company_id)
    .bind(&raw)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    settings::get_or_default(tx, company_id).await
}

/// Clears Stripe Connect account linkage and disables online payments while
/// preserving configured `payment_clearing_account_id`,
/// `processing_fee_account_id`, and `accepted_payment_methods`.
pub async fn clear_connection(tx: &mut Tx, company_id: Uuid, now: DateTime<Utc>) -> anyhow::Result<CompanySettings> {
    sqlx::query(
        "UPDATE company_settings
         SET stripe_connect_account_id = NULL,
             stripe_connect_onboarded_at = NULL,
             online_payments_enabled = false,
             updated_at = $2
         WHERE company_id = $1",
    )
    .bind(company_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    settings::get_or_default(tx, company_id).await
}

/// Resolves an exact Stripe Connect account ID (`acct_...`) to its `company_id`.
///
/// Works in an unscoped transaction (`Store::begin_unscoped`) as well as a
/// company-scoped transaction by temporarily setting
/// `visibooks.stripe_connect_account_id` for the narrow
/// `company_settings_stripe_account_lookup` RLS policy.
pub async fn company_for_account_id(tx: &mut Tx, account_id: &str) -> anyhow::Result<Option<Uuid>> {
    let trimmed = account_id.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    sqlx::query("SELECT set_config('visibooks.stripe_connect_account_id', $1, true)")
        .bind(trimmed)
        .execute(&mut **tx)
        .await?;

    let found: Result<Option<Uuid>, sqlx::Error> = sqlx::query_scalar(
        "SELECT company_id
         FROM company_settings
         WHERE stripe_connect_account_id = $1",
    )
    .bind(trimmed)
    .fetch_optional(&mut **tx)
    .await;

    if found.is_ok() {
        sqlx::query("SELECT set_config('visibooks.stripe_connect_account_id', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(found?)
}

/// Records an inbound Stripe webhook event ID in `processed_stripe_events`.
///
/// Returns `Ok(true)` if the event ID is new and was inserted, or `Ok(false)`
/// if it was already processed (idempotent retry/duplicate).
pub async fn record_processed_event(
    tx: &mut Tx,
    event_id: &str,
    event_type: &str,
    stripe_account_id: Option<&str>,
    processed_at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let row: Option<String> = sqlx::query_scalar(
        "INSERT INTO processed_stripe_events (event_id, event_type, stripe_account_id, processed_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (event_id) DO NOTHING
         RETURNING event_id",
    )
    .bind(event_id)
    .bind(event_type)
    .bind(stripe_account_id)
    .bind(processed_at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

/// Locks `company_id`'s `company_settings` row (if it exists) for the rest of
/// the transaction, so concurrent Stripe Connect onboarding steps (two
/// `stripe_connect.status` polls, or `authorize` racing `status`) run one at a
/// time instead of both creating accounts or connected accounts.
pub async fn lock_settings_row(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT 1 FROM company_settings WHERE company_id = $1 FOR UPDATE")
        .bind(company_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(())
}

/// Read-only check whether `event_id` has already been recorded in
/// `processed_stripe_events`. Used as an early short-circuit before calling
/// external Stripe APIs; atomic deduplication still happens via
/// [`record_processed_event`] inside the committing transaction.
pub async fn is_event_processed(tx: &mut Tx, event_id: &str) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM processed_stripe_events
             WHERE event_id = $1
         )",
    )
    .bind(event_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}
