//! Company-wide settings and receipt inbox token storage.
//!
//! All company-scoped functions expect a transaction from [`crate::Store::begin`].
//! [`company_for_inbox_token`] and [`company_for_inbox_token_hash`] work in an
//! unscoped transaction as well, using the narrow `inbox_token_hash_lookup` RLS
//! policy to resolve a single active SHA-256 token hash to its company.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{Acquire, Row};
use uuid::Uuid;
use visibooks_domain::settings::{AccountingBasis, DEFAULT_TRANSFER_MATCH_WINDOW_DAYS};
use visibooks_domain::stripe_connect::{
    AcceptedPaymentMethod, default_accepted_payment_methods, parse_accepted_payment_methods,
};

use crate::import::UpsertOutcome;
use crate::{Tx, new_id};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompanySettings {
    pub default_basis: AccountingBasis,
    pub books_kept_elsewhere: bool,
    pub ai_enabled: bool,
    pub ai_categorization_enabled: bool,
    pub ai_narratives_enabled: bool,
    pub agents_paused: bool,
    pub agents_paused_by: Option<Uuid>,
    pub agents_paused_by_name: Option<String>,
    pub agents_paused_at: Option<DateTime<Utc>>,
    pub segmentation_enabled: bool,
    pub require_full_classification: bool,
    pub transfer_match_window_days: i32,
    pub ledger_start_date: Option<NaiveDate>,
    pub ar_account_id: Option<Uuid>,
    pub tax_payable_account_id: Option<Uuid>,
    pub sales_discounts_account_id: Option<Uuid>,
    pub default_revenue_account_id: Option<Uuid>,
    pub default_gain_loss_account_id: Option<Uuid>,
    pub ap_account_id: Option<Uuid>,
    pub payment_clearing_account_id: Option<Uuid>,
    pub auto_send_on_post: bool,
    pub processing_fee_account_id: Option<Uuid>,
    pub stripe_connect_account_id: Option<String>,
    pub stripe_connect_onboarded_at: Option<DateTime<Utc>>,
    pub online_payments_enabled: bool,
    pub accepted_payment_methods: Vec<AcceptedPaymentMethod>,
    pub payvy_inbound_address: Option<String>,
    pub receipt_coverage_exclusion_patterns: Option<Vec<String>>,
    pub recurring_auto_post_enabled: bool,
    pub autopilot_enabled: bool,
    pub enabled_optional_checks: Vec<String>,
}

impl Default for CompanySettings {
    fn default() -> Self {
        Self {
            default_basis: AccountingBasis::Accrual,
            books_kept_elsewhere: false,
            ai_enabled: false,
            ai_categorization_enabled: false,
            ai_narratives_enabled: false,
            agents_paused: false,
            agents_paused_by: None,
            agents_paused_by_name: None,
            agents_paused_at: None,
            segmentation_enabled: false,
            require_full_classification: false,
            transfer_match_window_days: DEFAULT_TRANSFER_MATCH_WINDOW_DAYS,
            ledger_start_date: None,
            ar_account_id: None,
            tax_payable_account_id: None,
            sales_discounts_account_id: None,
            default_revenue_account_id: None,
            default_gain_loss_account_id: None,
            ap_account_id: None,
            payment_clearing_account_id: None,
            auto_send_on_post: false,
            processing_fee_account_id: None,
            stripe_connect_account_id: None,
            stripe_connect_onboarded_at: None,
            online_payments_enabled: false,
            accepted_payment_methods: default_accepted_payment_methods(),
            payvy_inbound_address: None,
            receipt_coverage_exclusion_patterns: None,
            recurring_auto_post_enabled: true,
            autopilot_enabled: false,
            enabled_optional_checks: Vec::new(),
        }
    }
}

/// Editable fields updated via `settings.update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsValues {
    pub default_basis: AccountingBasis,
    pub books_kept_elsewhere: bool,
    pub ai_enabled: bool,
    pub ai_categorization_enabled: bool,
    pub ai_narratives_enabled: bool,
    pub segmentation_enabled: bool,
    pub require_full_classification: bool,
    pub transfer_match_window_days: i32,
    pub ar_account_id: Option<Uuid>,
    pub tax_payable_account_id: Option<Uuid>,
    pub sales_discounts_account_id: Option<Uuid>,
    pub default_revenue_account_id: Option<Uuid>,
    pub default_gain_loss_account_id: Option<Uuid>,
    pub ap_account_id: Option<Uuid>,
    pub payment_clearing_account_id: Option<Uuid>,
    pub auto_send_on_post: bool,
    pub processing_fee_account_id: Option<Uuid>,
    pub receipt_coverage_exclusion_patterns: Option<Vec<String>>,
    pub recurring_auto_post_enabled: bool,
    pub autopilot_enabled: bool,
    pub enabled_optional_checks: Vec<String>,
}

impl From<&CompanySettings> for SettingsValues {
    fn from(s: &CompanySettings) -> Self {
        Self {
            default_basis: s.default_basis,
            books_kept_elsewhere: s.books_kept_elsewhere,
            ai_enabled: s.ai_enabled,
            ai_categorization_enabled: s.ai_categorization_enabled,
            ai_narratives_enabled: s.ai_narratives_enabled,
            segmentation_enabled: s.segmentation_enabled,
            require_full_classification: s.require_full_classification,
            transfer_match_window_days: s.transfer_match_window_days,
            ar_account_id: s.ar_account_id,
            tax_payable_account_id: s.tax_payable_account_id,
            sales_discounts_account_id: s.sales_discounts_account_id,
            default_revenue_account_id: s.default_revenue_account_id,
            default_gain_loss_account_id: s.default_gain_loss_account_id,
            ap_account_id: s.ap_account_id,
            payment_clearing_account_id: s.payment_clearing_account_id,
            auto_send_on_post: s.auto_send_on_post,
            processing_fee_account_id: s.processing_fee_account_id,
            receipt_coverage_exclusion_patterns: s.receipt_coverage_exclusion_patterns.clone(),
            recurring_auto_post_enabled: s.recurring_auto_post_enabled,
            autopilot_enabled: s.autopilot_enabled,
            enabled_optional_checks: s.enabled_optional_checks.clone(),
        }
    }
}

/// Complete settings row payload used by `visibooks-import-rails`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSettings {
    pub default_basis: AccountingBasis,
    pub books_kept_elsewhere: bool,
    pub ai_enabled: bool,
    pub ai_categorization_enabled: bool,
    pub ai_narratives_enabled: bool,
    pub agents_paused: bool,
    pub agents_paused_by: Option<Uuid>,
    pub agents_paused_at: Option<DateTime<Utc>>,
    pub segmentation_enabled: bool,
    pub require_full_classification: bool,
    pub ledger_start_date: Option<NaiveDate>,
    pub default_gain_loss_account_id: Option<Uuid>,
    pub payment_clearing_account_id: Option<Uuid>,
    pub auto_send_on_post: bool,
    pub processing_fee_account_id: Option<Uuid>,
    pub stripe_connect_account_id: Option<String>,
    pub stripe_connect_onboarded_at: Option<DateTime<Utc>>,
    pub online_payments_enabled: bool,
    pub accepted_payment_methods: Vec<AcceptedPaymentMethod>,
    pub payvy_inbound_address: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn row_to_settings(r: &sqlx::postgres::PgRow) -> anyhow::Result<CompanySettings> {
    let raw_basis: &str = r.get("default_basis");
    let default_basis = AccountingBasis::parse(raw_basis)
        .ok_or_else(|| anyhow::anyhow!("invalid default_basis in database: {raw_basis:?}"))?;
    let paused_by_name: Option<String> = r.get("agents_paused_by_name");
    let paused_by_email: Option<String> = r.get("agents_paused_by_email");
    let agents_paused_by_name = paused_by_name
        .filter(|n| !n.trim().is_empty())
        .or_else(|| paused_by_email.filter(|e| !e.trim().is_empty()));
    let raw_methods: Vec<String> = r.get("accepted_payment_methods");
    let accepted_payment_methods = parse_accepted_payment_methods(&raw_methods)
        .map_err(|e| anyhow::anyhow!("invalid accepted_payment_methods in database: {e}"))?;
    Ok(CompanySettings {
        default_basis,
        books_kept_elsewhere: r.get("books_kept_elsewhere"),
        ai_enabled: r.get("ai_enabled"),
        ai_categorization_enabled: r.get("ai_categorization_enabled"),
        ai_narratives_enabled: r.get("ai_narratives_enabled"),
        agents_paused: r.get("agents_paused"),
        agents_paused_by: r.get("agents_paused_by"),
        agents_paused_by_name,
        agents_paused_at: r.get("agents_paused_at"),
        segmentation_enabled: r.get("segmentation_enabled"),
        require_full_classification: r.get("require_full_classification"),
        transfer_match_window_days: r.get("transfer_match_window_days"),
        ledger_start_date: r.get("ledger_start_date"),
        ar_account_id: r.get("ar_account_id"),
        tax_payable_account_id: r.get("tax_payable_account_id"),
        sales_discounts_account_id: r.get("sales_discounts_account_id"),
        default_revenue_account_id: r.get("default_revenue_account_id"),
        default_gain_loss_account_id: r.get("default_gain_loss_account_id"),
        ap_account_id: r.get("ap_account_id"),
        payment_clearing_account_id: r.get("payment_clearing_account_id"),
        auto_send_on_post: r.get("auto_send_on_post"),
        processing_fee_account_id: r.get("processing_fee_account_id"),
        stripe_connect_account_id: r.get("stripe_connect_account_id"),
        stripe_connect_onboarded_at: r.get("stripe_connect_onboarded_at"),
        online_payments_enabled: r.get("online_payments_enabled"),
        accepted_payment_methods,
        payvy_inbound_address: r.get("payvy_inbound_address"),
        receipt_coverage_exclusion_patterns: r.get("receipt_coverage_exclusion_patterns"),
        recurring_auto_post_enabled: r.get("recurring_auto_post_enabled"),
        autopilot_enabled: r.get("autopilot_enabled"),
        enabled_optional_checks: r.get("enabled_optional_checks"),
    })
}

const SELECT_SETTINGS_SQL: &str = "
    SELECT cs.default_basis,
           cs.books_kept_elsewhere,
           cs.ai_enabled,
           cs.ai_categorization_enabled,
           cs.ai_narratives_enabled,
           cs.agents_paused,
           cs.agents_paused_by,
           p.name AS agents_paused_by_name,
           p.email AS agents_paused_by_email,
           cs.agents_paused_at,
           cs.segmentation_enabled,
           cs.require_full_classification,
           cs.transfer_match_window_days,
           cs.ledger_start_date,
           cs.ar_account_id,
           cs.tax_payable_account_id,
           cs.sales_discounts_account_id,
           cs.default_revenue_account_id,
           cs.default_gain_loss_account_id,
           cs.ap_account_id,
           cs.payment_clearing_account_id,
           cs.auto_send_on_post,
           cs.processing_fee_account_id,
           cs.stripe_connect_account_id,
           cs.stripe_connect_onboarded_at,
           cs.online_payments_enabled,
           cs.accepted_payment_methods,
           cs.payvy_inbound_address,
           cs.receipt_coverage_exclusion_patterns,
           cs.recurring_auto_post_enabled,
           cs.autopilot_enabled,
           cs.enabled_optional_checks
    FROM company_settings cs
    LEFT JOIN people p ON p.id = cs.agents_paused_by
    WHERE cs.company_id = $1
";

/// Fetches the company's settings row if one has been created.
pub async fn get(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Option<CompanySettings>> {
    let row = sqlx::query(SELECT_SETTINGS_SQL)
        .bind(company_id)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_settings).transpose()
}

/// Fetches the company's settings, or returns defaults when no row exists yet.
pub async fn get_or_default(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<CompanySettings> {
    Ok(get(tx, company_id).await?.unwrap_or_default())
}

/// Returns whether agents are currently paused for `company_id`.
pub async fn is_agents_paused(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<bool> {
    let paused: Option<bool> = sqlx::query_scalar("SELECT agents_paused FROM company_settings WHERE company_id = $1")
        .bind(company_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(paused.unwrap_or(false))
}

/// Upserts editable company settings fields while preserving `agents_paused*`
/// and `ledger_start_date`.
pub async fn upsert_settings(
    tx: &mut Tx,
    company_id: Uuid,
    values: &SettingsValues,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanySettings> {
    sqlx::query(
        "INSERT INTO company_settings (
             company_id,
             default_basis,
             books_kept_elsewhere,
             ai_enabled,
             ai_categorization_enabled,
             ai_narratives_enabled,
             segmentation_enabled,
             require_full_classification,
             transfer_match_window_days,
             ar_account_id,
             tax_payable_account_id,
             sales_discounts_account_id,
             default_revenue_account_id,
             default_gain_loss_account_id,
             ap_account_id,
             payment_clearing_account_id,
             auto_send_on_post,
             processing_fee_account_id,
             receipt_coverage_exclusion_patterns,
             recurring_auto_post_enabled,
             autopilot_enabled,
             enabled_optional_checks,
             created_at,
             updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $23)
         ON CONFLICT (company_id) DO UPDATE
         SET default_basis = EXCLUDED.default_basis,
             books_kept_elsewhere = EXCLUDED.books_kept_elsewhere,
             ai_enabled = EXCLUDED.ai_enabled,
             ai_categorization_enabled = EXCLUDED.ai_categorization_enabled,
             ai_narratives_enabled = EXCLUDED.ai_narratives_enabled,
             segmentation_enabled = EXCLUDED.segmentation_enabled,
             require_full_classification = EXCLUDED.require_full_classification,
             transfer_match_window_days = EXCLUDED.transfer_match_window_days,
             ar_account_id = EXCLUDED.ar_account_id,
             tax_payable_account_id = EXCLUDED.tax_payable_account_id,
             sales_discounts_account_id = EXCLUDED.sales_discounts_account_id,
             default_revenue_account_id = EXCLUDED.default_revenue_account_id,
             default_gain_loss_account_id = EXCLUDED.default_gain_loss_account_id,
             ap_account_id = EXCLUDED.ap_account_id,
             payment_clearing_account_id = EXCLUDED.payment_clearing_account_id,
             auto_send_on_post = EXCLUDED.auto_send_on_post,
             processing_fee_account_id = EXCLUDED.processing_fee_account_id,
             receipt_coverage_exclusion_patterns = EXCLUDED.receipt_coverage_exclusion_patterns,
             recurring_auto_post_enabled = EXCLUDED.recurring_auto_post_enabled,
             autopilot_enabled = EXCLUDED.autopilot_enabled,
             enabled_optional_checks = EXCLUDED.enabled_optional_checks,
             updated_at = EXCLUDED.updated_at",
    )
    .bind(company_id)
    .bind(values.default_basis.as_str())
    .bind(values.books_kept_elsewhere)
    .bind(values.ai_enabled)
    .bind(values.ai_categorization_enabled)
    .bind(values.ai_narratives_enabled)
    .bind(values.segmentation_enabled)
    .bind(values.require_full_classification)
    .bind(values.transfer_match_window_days)
    .bind(values.ar_account_id)
    .bind(values.tax_payable_account_id)
    .bind(values.sales_discounts_account_id)
    .bind(values.default_revenue_account_id)
    .bind(values.default_gain_loss_account_id)
    .bind(values.ap_account_id)
    .bind(values.payment_clearing_account_id)
    .bind(values.auto_send_on_post)
    .bind(values.processing_fee_account_id)
    .bind(&values.receipt_coverage_exclusion_patterns)
    .bind(values.recurring_auto_post_enabled)
    .bind(values.autopilot_enabled)
    .bind(&values.enabled_optional_checks)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    get_or_default(tx, company_id).await
}

/// Pauses or resumes all agents for `company_id`.
pub async fn set_agents_paused(
    tx: &mut Tx,
    company_id: Uuid,
    paused: bool,
    paused_by: Option<Uuid>,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanySettings> {
    if paused {
        sqlx::query(
            "INSERT INTO company_settings (
                 company_id,
                 agents_paused,
                 agents_paused_by,
                 agents_paused_at,
                 created_at,
                 updated_at
             )
             VALUES ($1, true, $2, $3, $3, $3)
             ON CONFLICT (company_id) DO UPDATE
             SET agents_paused = true,
                 agents_paused_by = EXCLUDED.agents_paused_by,
                 agents_paused_at = EXCLUDED.agents_paused_at,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(company_id)
        .bind(paused_by)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE company_settings
             SET agents_paused = false,
                 agents_paused_by = NULL,
                 agents_paused_at = NULL,
                 updated_at = $2
             WHERE company_id = $1",
        )
        .bind(company_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }

    get_or_default(tx, company_id).await
}

/// Sets or clears `ledger_start_date` (used by opening balances).
pub async fn set_ledger_start_date(
    tx: &mut Tx,
    company_id: Uuid,
    ledger_start_date: Option<NaiveDate>,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanySettings> {
    sqlx::query(
        "INSERT INTO company_settings (company_id, ledger_start_date, created_at, updated_at)
         VALUES ($1, $2, $3, $3)
         ON CONFLICT (company_id) DO UPDATE
         SET ledger_start_date = EXCLUDED.ledger_start_date,
             updated_at = EXCLUDED.updated_at",
    )
    .bind(company_id)
    .bind(ledger_start_date)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    get_or_default(tx, company_id).await
}

/// Idempotent upsert for `visibooks-import-rails`.
pub async fn upsert_imported_settings(
    tx: &mut Tx,
    company_id: Uuid,
    input: &ImportSettings,
) -> anyhow::Result<UpsertOutcome> {
    let methods: Vec<&str> = input.accepted_payment_methods.iter().map(|m| m.as_str()).collect();
    if let Some(existing) = get(tx, company_id).await? {
        let same = existing.default_basis == input.default_basis
            && existing.books_kept_elsewhere == input.books_kept_elsewhere
            && existing.ai_enabled == input.ai_enabled
            && existing.ai_categorization_enabled == input.ai_categorization_enabled
            && existing.ai_narratives_enabled == input.ai_narratives_enabled
            && existing.agents_paused == input.agents_paused
            && existing.agents_paused_by == input.agents_paused_by
            && existing.agents_paused_at == input.agents_paused_at
            && existing.segmentation_enabled == input.segmentation_enabled
            && existing.require_full_classification == input.require_full_classification
            && existing.ledger_start_date == input.ledger_start_date
            && existing.default_gain_loss_account_id == input.default_gain_loss_account_id
            && existing.payment_clearing_account_id == input.payment_clearing_account_id
            && existing.auto_send_on_post == input.auto_send_on_post
            && existing.processing_fee_account_id == input.processing_fee_account_id
            && existing.stripe_connect_account_id == input.stripe_connect_account_id
            && existing.stripe_connect_onboarded_at == input.stripe_connect_onboarded_at
            && existing.online_payments_enabled == input.online_payments_enabled
            && existing.accepted_payment_methods == input.accepted_payment_methods
            && existing.payvy_inbound_address == input.payvy_inbound_address;
        if same {
            return Ok(UpsertOutcome::Unchanged);
        }

        sqlx::query(
            "UPDATE company_settings
             SET default_basis = $2,
                 books_kept_elsewhere = $3,
                 ai_enabled = $4,
                 ai_categorization_enabled = $5,
                 ai_narratives_enabled = $6,
                 agents_paused = $7,
                 agents_paused_by = $8,
                 agents_paused_at = $9,
                 segmentation_enabled = $10,
                 require_full_classification = $11,
                 ledger_start_date = $12,
                 default_gain_loss_account_id = $13,
                 payment_clearing_account_id = $14,
                 auto_send_on_post = $15,
                 processing_fee_account_id = $16,
                 stripe_connect_account_id = $17,
                 stripe_connect_onboarded_at = $18,
                 online_payments_enabled = $19,
                 accepted_payment_methods = $20,
                 payvy_inbound_address = $21,
                 updated_at = $22
             WHERE company_id = $1",
        )
        .bind(company_id)
        .bind(input.default_basis.as_str())
        .bind(input.books_kept_elsewhere)
        .bind(input.ai_enabled)
        .bind(input.ai_categorization_enabled)
        .bind(input.ai_narratives_enabled)
        .bind(input.agents_paused)
        .bind(input.agents_paused_by)
        .bind(input.agents_paused_at)
        .bind(input.segmentation_enabled)
        .bind(input.require_full_classification)
        .bind(input.ledger_start_date)
        .bind(input.default_gain_loss_account_id)
        .bind(input.payment_clearing_account_id)
        .bind(input.auto_send_on_post)
        .bind(input.processing_fee_account_id)
        .bind(&input.stripe_connect_account_id)
        .bind(input.stripe_connect_onboarded_at)
        .bind(input.online_payments_enabled)
        .bind(&methods)
        .bind(&input.payvy_inbound_address)
        .bind(input.updated_at)
        .execute(&mut **tx)
        .await?;
        return Ok(UpsertOutcome::Updated);
    }

    sqlx::query(
        "INSERT INTO company_settings (
             company_id,
             default_basis,
             books_kept_elsewhere,
             ai_enabled,
             ai_categorization_enabled,
             ai_narratives_enabled,
             agents_paused,
             agents_paused_by,
             agents_paused_at,
             segmentation_enabled,
             require_full_classification,
             ledger_start_date,
             default_gain_loss_account_id,
             payment_clearing_account_id,
             auto_send_on_post,
             processing_fee_account_id,
             stripe_connect_account_id,
             stripe_connect_onboarded_at,
             online_payments_enabled,
             accepted_payment_methods,
             payvy_inbound_address,
             created_at,
             updated_at
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23)",
    )
    .bind(company_id)
    .bind(input.default_basis.as_str())
    .bind(input.books_kept_elsewhere)
    .bind(input.ai_enabled)
    .bind(input.ai_categorization_enabled)
    .bind(input.ai_narratives_enabled)
    .bind(input.agents_paused)
    .bind(input.agents_paused_by)
    .bind(input.agents_paused_at)
    .bind(input.segmentation_enabled)
    .bind(input.require_full_classification)
    .bind(input.ledger_start_date)
    .bind(input.default_gain_loss_account_id)
    .bind(input.payment_clearing_account_id)
    .bind(input.auto_send_on_post)
    .bind(input.processing_fee_account_id)
    .bind(&input.stripe_connect_account_id)
    .bind(input.stripe_connect_onboarded_at)
    .bind(input.online_payments_enabled)
    .bind(&methods)
    .bind(&input.payvy_inbound_address)
    .bind(input.created_at)
    .bind(input.updated_at)
    .execute(&mut **tx)
    .await?;

    Ok(UpsertOutcome::Inserted)
}

/// A receipt inbox token. The token is kept out of serialization; callers turn
/// it into the inbox address explicitly.
#[derive(Debug, Clone, Serialize)]
pub struct InboxTokenRecord {
    pub id: Uuid,
    #[serde(skip)]
    pub token: Option<String>,
    pub company_id: Uuid,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Debug, thiserror::Error)]
pub enum InboxTokenError {
    #[error("company already has an active inbox address")]
    AlreadyExists,
    #[error("inbox token hash already exists")]
    DuplicateHash,
    #[error(transparent)]
    Db(#[from] anyhow::Error),
}

fn map_inbox_token_err(err: sqlx::Error) -> InboxTokenError {
    if let sqlx::Error::Database(db) = &err
        && db.code().as_deref() == Some("23505")
    {
        match db.constraint() {
            Some("inbox_tokens_one_active_per_company") => return InboxTokenError::AlreadyExists,
            Some("inbox_tokens_token_hash_key") => return InboxTokenError::DuplicateHash,
            _ => {}
        }
    }
    InboxTokenError::Db(err.into())
}

fn row_to_inbox_token(r: &sqlx::postgres::PgRow) -> InboxTokenRecord {
    InboxTokenRecord {
        id: r.get("id"),
        token: r.get("token"),
        company_id: r.get("company_id"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        revoked_at: r.get("revoked_at"),
    }
}

/// SHA-256 hash stored in `inbox_tokens.token_hash`.
pub fn hash_inbox_token(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Returns the active (unrevoked) inbox token metadata for `company_id`, if any.
pub async fn active_inbox_token(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Option<InboxTokenRecord>> {
    let row = sqlx::query(
        "SELECT id, token, company_id, created_by, created_at, revoked_at
         FROM inbox_tokens
         WHERE company_id = $1 AND revoked_at IS NULL",
    )
    .bind(company_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(row_to_inbox_token))
}

/// Locks and returns the active inbox token metadata for `company_id`.
pub async fn active_inbox_token_for_update(tx: &mut Tx, company_id: Uuid) -> anyhow::Result<Option<InboxTokenRecord>> {
    let row = sqlx::query(
        "SELECT id, token, company_id, created_by, created_at, revoked_at
         FROM inbox_tokens
         WHERE company_id = $1 AND revoked_at IS NULL
         FOR UPDATE",
    )
    .bind(company_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(row_to_inbox_token))
}

/// Inserts a new active inbox token (and its hash) for `company_id`.
pub async fn create_inbox_token(
    tx: &mut Tx,
    company_id: Uuid,
    token: &str,
    created_by: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<InboxTokenRecord, InboxTokenError> {
    let id = new_id();
    let row = sqlx::query(
        "INSERT INTO inbox_tokens (id, company_id, token_hash, token, created_by, created_at)
         VALUES ($1, $2, $3, $6, $4, $5)
         RETURNING id, token, company_id, created_by, created_at, revoked_at",
    )
    .bind(id)
    .bind(company_id)
    .bind(hash_inbox_token(token))
    .bind(created_by)
    .bind(now)
    .bind(token)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_inbox_token_err)?;
    Ok(row_to_inbox_token(&row))
}

/// Revokes `old_token_id` and inserts a new active inbox token hash in the same
/// transaction so the old token immediately stops resolving.
pub async fn rotate_inbox_token(
    tx: &mut Tx,
    company_id: Uuid,
    old_token_id: Uuid,
    new_token: &str,
    created_by: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<InboxTokenRecord, InboxTokenError> {
    sqlx::query(
        "UPDATE inbox_tokens
         SET revoked_at = $3
         WHERE id = $1 AND company_id = $2 AND revoked_at IS NULL",
    )
    .bind(old_token_id)
    .bind(company_id)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(map_inbox_token_err)?;

    create_inbox_token(tx, company_id, new_token, created_by, now).await
}

/// Idempotent upsert of an imported inbox token hash for `company_id`.
///
/// Runs inside a savepoint so a cross-company `token_hash` uniqueness conflict
/// rolls back cleanly without aborting the outer import transaction.
pub async fn upsert_imported_inbox_token(
    tx: &mut Tx,
    company_id: Uuid,
    token: &str,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<UpsertOutcome, InboxTokenError> {
    let token_hash = hash_inbox_token(token);
    let token_hash = token_hash.as_slice();
    let mut sp = tx.begin().await.map_err(map_inbox_token_err)?;

    let existing = sqlx::query(
        "SELECT id, token_hash
         FROM inbox_tokens
         WHERE company_id = $1 AND revoked_at IS NULL
         FOR UPDATE",
    )
    .bind(company_id)
    .fetch_optional(&mut *sp)
    .await
    .map_err(map_inbox_token_err)?;

    let outcome = if let Some(row) = existing {
        let existing_id: Uuid = row.get("id");
        let existing_hash: Vec<u8> = row.get("token_hash");
        if existing_hash == token_hash {
            UpsertOutcome::Unchanged
        } else {
            sqlx::query(
                "UPDATE inbox_tokens
                 SET revoked_at = $3
                 WHERE id = $1 AND company_id = $2 AND revoked_at IS NULL",
            )
            .bind(existing_id)
            .bind(company_id)
            .bind(now)
            .execute(&mut *sp)
            .await
            .map_err(map_inbox_token_err)?;

            let inserted = sqlx::query(
                "INSERT INTO inbox_tokens (id, company_id, token_hash, token, created_by, created_at)
                 VALUES ($1, $2, $3, $5, NULL, $4)
                 ON CONFLICT (token_hash) DO NOTHING",
            )
            .bind(new_id())
            .bind(company_id)
            .bind(token_hash)
            .bind(now)
            .bind(token)
            .execute(&mut *sp)
            .await
            .map_err(map_inbox_token_err)?;

            if inserted.rows_affected() == 0 {
                sp.rollback().await.map_err(map_inbox_token_err)?;
                return Err(InboxTokenError::DuplicateHash);
            }
            UpsertOutcome::Updated
        }
    } else {
        let inserted = sqlx::query(
            "INSERT INTO inbox_tokens (id, company_id, token_hash, token, created_by, created_at)
             VALUES ($1, $2, $3, $5, NULL, $4)
             ON CONFLICT (token_hash) DO NOTHING",
        )
        .bind(new_id())
        .bind(company_id)
        .bind(token_hash)
        .bind(created_at)
        .bind(token)
        .execute(&mut *sp)
        .await
        .map_err(map_inbox_token_err)?;

        if inserted.rows_affected() == 0 {
            sp.rollback().await.map_err(map_inbox_token_err)?;
            return Err(InboxTokenError::DuplicateHash);
        }
        UpsertOutcome::Inserted
    };

    sp.commit().await.map_err(map_inbox_token_err)?;
    Ok(outcome)
}

/// Resolves a raw receipt inbox token to its `company_id` if active (unrevoked).
///
/// Works in an unscoped transaction (`Store::begin_unscoped`) as well as a
/// company-scoped transaction by temporarily setting `visibooks.inbox_token_hash`
/// for the `inbox_token_hash_lookup` RLS policy.
pub async fn company_for_inbox_token(tx: &mut Tx, token: &str) -> anyhow::Result<Option<Uuid>> {
    if token.is_empty() {
        return Ok(None);
    }
    let hash = hash_inbox_token(token);
    company_for_inbox_token_hash(tx, &hash).await
}

/// Resolves a 32-byte SHA-256 inbox token hash to its `company_id` if active.
pub async fn company_for_inbox_token_hash(tx: &mut Tx, token_hash: &[u8]) -> anyhow::Result<Option<Uuid>> {
    if token_hash.len() != 32 {
        return Ok(None);
    }
    let hex_hash = hex::encode(token_hash);
    sqlx::query("SELECT set_config('visibooks.inbox_token_hash', $1, true)")
        .bind(&hex_hash)
        .execute(&mut **tx)
        .await?;

    let found: Result<Option<Uuid>, sqlx::Error> = sqlx::query_scalar(
        "SELECT company_id
         FROM inbox_tokens
         WHERE token_hash = $1 AND revoked_at IS NULL",
    )
    .bind(token_hash)
    .fetch_optional(&mut **tx)
    .await;

    if found.is_ok() {
        sqlx::query("SELECT set_config('visibooks.inbox_token_hash', '', true)")
            .execute(&mut **tx)
            .await?;
    }

    Ok(found?)
}

/// Ensures a `company_settings` row exists for `company_id` and locks it
/// `FOR UPDATE` inside `tx`. Used by `contact.set_ap_ownership` to serialize
/// atomic AP ownership switches and inbound address updates.
pub async fn lock_or_create_for_update(
    tx: &mut Tx,
    company_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanySettings> {
    sqlx::query(
        "INSERT INTO company_settings (company_id, created_at, updated_at)
         VALUES ($1, $2, $2)
         ON CONFLICT (company_id) DO NOTHING",
    )
    .bind(company_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let sql = format!("{SELECT_SETTINGS_SQL} FOR UPDATE OF cs");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company_id)
        .fetch_one(&mut **tx)
        .await?;
    row_to_settings(&row)
}

/// Updates `payvy_inbound_address` on an already-locked `company_settings` row.
pub async fn set_payvy_inbound_address(
    tx: &mut Tx,
    company_id: Uuid,
    payvy_inbound_address: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<CompanySettings> {
    sqlx::query(
        "UPDATE company_settings
         SET payvy_inbound_address = $2,
             updated_at = $3
         WHERE company_id = $1",
    )
    .bind(company_id)
    .bind(payvy_inbound_address)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    get_or_default(tx, company_id).await
}

/// Revokes an active inbox token without creating a replacement.
pub async fn revoke_inbox_token(
    tx: &mut Tx,
    company_id: Uuid,
    token_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE inbox_tokens
         SET revoked_at = $3
         WHERE id = $1 AND company_id = $2 AND revoked_at IS NULL",
    )
    .bind(token_id)
    .bind(company_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Returns the optional invariant check names enabled for `company_id` (empty when unset).
pub async fn enabled_optional_checks(tx: &mut Tx, company_id: Uuid) -> Result<Vec<String>, sqlx::Error> {
    let checks: Option<Vec<String>> =
        sqlx::query_scalar("SELECT enabled_optional_checks FROM company_settings WHERE company_id = $1")
            .bind(company_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(checks.unwrap_or_default())
}
