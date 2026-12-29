//! Command dispatch. REST and MCP both land here, so every caller gets the
//! same permission checks, risk tiers, events and errors.
//!
//! Each area has a handler module (`commands/<area>.rs`) with
//! `pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError>`,
//! and one line in [`execute`]. The registry entry lives in
//! `visibooks_domain::commands::<area>`.

pub(crate) mod access_control;
mod account;
mod agent;
pub(crate) mod agent_run;
mod agent_session;
pub(crate) mod ap_ownership;
mod attachment;
pub mod automation;
mod balance_check;
mod bank_transaction;
mod bill;
mod billing_plan;
mod books_api;
mod business_context;
mod chart;
mod clearing;
mod company;
mod connection;
mod contact;
pub(crate) mod contact_statement;
mod credit_note;
mod csv_import;
mod debit_note;
pub mod digest;
mod document;
mod escrow_change;
pub mod exceptions;
mod existing_entry_match;
mod feed_csv_upload;
pub(crate) mod feed_overlap;
mod fixed_asset;
pub(crate) mod idempotency;
pub(crate) mod inbox;
mod inbox_token;
mod insurance_policy;
mod inventory_item;
pub(crate) mod invoice;
mod invoice_payment_match;
mod journal;
mod ledger;
mod ledger_export;
mod loan;
mod merchant_mapping;
mod notification_delivery;
mod notification_preference;
mod opening_balance;
pub(crate) mod payment;
mod payvy;
pub mod period;
mod pl_explanation;
mod proposal;
mod push_token;
mod receipt;
mod reconciliation;
mod recurring;
pub(crate) mod reminder;
mod reminder_policy;
mod report;
pub mod rule;
mod search;
mod sender_forwarder;
mod service;
mod settings;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
mod segment;
mod setup;
mod statement_schedule;
mod stripe_connect;
mod stripe_payout;
mod tax_document;
mod tax_rate;
pub mod transfer;
mod vendor;
mod vendor_credit;
mod vendor_payment;
mod webhook_delivery;
mod webhook_endpoint;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::commands::{self, CommandSpec, RiskTier};
use visibooks_domain::mutation_policy::{self, Decision};
use visibooks_domain::permissions::{self, Role};
use visibooks_store::access;
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::mutation_decisions::{self, NewMutationDecision};
use visibooks_store::{Store, Tx};

use crate::credentials::CredentialCipher;
use crate::expo_push::ExpoPush;
use crate::mailer::Mailer;
use crate::narrative_selector::NarrativeSelector;
use crate::organisations::OrganisationsClient;
use crate::provider::ProviderRegistry;
use crate::receipt_extractor::{ImagePreprocessor, Ocr, PdfText};
use crate::storage::BlobStore;
use crate::stripe_connect::StripeConnect;
use crate::stripe_payouts::StripePayouts;
use crate::webhook_client::WebhookHttpClient;
use crate::{Actor, AppState};

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("unknown command {0}")]
    Unknown(String),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(&'static str),
    /// A rule refused it. `code` is stable for callers; `detail` is for people.
    #[error("{detail}")]
    Refused { code: &'static str, detail: String },
    /// A rule refused it with structured extra fields (e.g. `details` on
    /// `exceeds_bill_balance`). Maps to HTTP 422 Unprocessable Entity.
    #[error("{detail}")]
    RefusedWith {
        code: &'static str,
        detail: String,
        extra: serde_json::Map<String, Value>,
    },
    #[error("{0}")]
    Conflict(String),
    /// A concurrency or state conflict with a stable `code` and optional
    /// structured fields (e.g. `edit_conflict` with `current_edit_version`).
    /// Maps to HTTP 409 Conflict.
    #[error("{detail}")]
    ConflictWith {
        code: &'static str,
        detail: String,
        extra: serde_json::Map<String, Value>,
    },
    #[error("{0} changed nothing")]
    NoChange(&'static str),
    #[error("{0} needs confirmation: call it in preview mode, then commit with the confirm_token it returns")]
    NeedsConfirmation(&'static str),
    #[error("{0}")]
    BadToken(String),
    #[error("only a person can run {0}; an agent can prepare it, and a person signs off")]
    PersonOnly(&'static str),
    #[error("mutation not authorized ({}): {}", decision.policy_id, decision.reason)]
    MutationNotAuthorized { decision: Box<Decision> },
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotEntitled(String),
    #[error("entitlement check unavailable; this company is read-only until entitlement can be verified")]
    EntitlementUnavailable,
    #[error("organisations check unavailable")]
    OrganisationsUnavailable,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for CommandError {
    fn from(e: sqlx::Error) -> Self {
        CommandError::Internal(e.into())
    }
}

impl CommandError {
    pub fn code(&self) -> &'static str {
        match self {
            CommandError::Unknown(_) => "unknown_command",
            CommandError::Invalid(_) => "invalid_input",
            CommandError::NotFound(_) => "not_found",
            CommandError::Refused { code, .. } | CommandError::RefusedWith { code, .. } => code,
            CommandError::Conflict(_) => "conflict",
            CommandError::ConflictWith { code, .. } => code,
            CommandError::NoChange(_) => "no_change",
            CommandError::NeedsConfirmation(_) => "needs_confirmation",
            CommandError::BadToken(_) => "bad_confirm_token",
            CommandError::PersonOnly(_) => "person_only",
            CommandError::MutationNotAuthorized { .. } => "mutation_not_authorized",
            CommandError::Forbidden(_) => "forbidden",
            CommandError::NotEntitled(_) => "not_entitled",
            CommandError::EntitlementUnavailable => "entitlement_unavailable",
            CommandError::OrganisationsUnavailable => "organisations_unavailable",
            CommandError::Internal(err) if visibooks_store::is_statement_timeout_anyhow(err) => "statement_timeout",
            CommandError::Internal(_) => "internal",
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            CommandError::Unknown(_) | CommandError::NotFound(_) => StatusCode::NOT_FOUND,
            CommandError::Invalid(_) | CommandError::Refused { .. } | CommandError::RefusedWith { .. } => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            CommandError::Conflict(_)
            | CommandError::ConflictWith { .. }
            | CommandError::NoChange(_)
            | CommandError::NeedsConfirmation(_)
            | CommandError::BadToken(_) => StatusCode::CONFLICT,
            CommandError::PersonOnly(_)
            | CommandError::MutationNotAuthorized { .. }
            | CommandError::Forbidden(_)
            | CommandError::NotEntitled(_) => StatusCode::FORBIDDEN,
            CommandError::EntitlementUnavailable | CommandError::OrganisationsUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            CommandError::Internal(err) if visibooks_store::is_statement_timeout_anyhow(err) => {
                StatusCode::GATEWAY_TIMEOUT
            }
            CommandError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn refused(code: &'static str, detail: impl Into<String>) -> Self {
        CommandError::Refused {
            code,
            detail: detail.into(),
        }
    }

    pub fn refused_with(code: &'static str, detail: impl Into<String>, extra: serde_json::Map<String, Value>) -> Self {
        CommandError::RefusedWith {
            code,
            detail: detail.into(),
            extra,
        }
    }

    pub fn conflict_with(code: &'static str, detail: impl Into<String>, extra: serde_json::Map<String, Value>) -> Self {
        CommandError::ConflictWith {
            code,
            detail: detail.into(),
            extra,
        }
    }

    pub fn extra(&self) -> Option<&serde_json::Map<String, Value>> {
        match self {
            CommandError::RefusedWith { extra, .. } | CommandError::ConflictWith { extra, .. } if !extra.is_empty() => {
                Some(extra)
            }
            _ => None,
        }
    }

    pub fn decision(&self) -> Option<&Decision> {
        match self {
            CommandError::MutationNotAuthorized { decision } => Some(decision),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Mode {
    /// Run the command and describe the effect, then roll everything back.
    Preview,
    Commit {
        confirm_token: Option<String>,
    },
}

/// What a running command can see and do.
pub struct Cx<'a> {
    pub tx: Tx,
    pub(crate) state: &'a AppState,
    pub store: &'a Store,
    pub company_id: Uuid,
    pub actor: &'a Actor,
    /// The person's role, when the actor is a person.
    pub role: Option<Role>,
    pub spec: &'static CommandSpec,
    /// The clock, read once per command. Never call `Utc::now()` in handlers.
    pub now: DateTime<Utc>,
    pub preview: bool,
    /// The persisted mutation decision authorizing this command, when run by
    /// an agent in commit mode. Attached to every event emitted by [`Cx::emit`].
    pub mutation_decision_id: Option<Uuid>,
    pub inbox_domain: &'a str,
    pub blobs: &'a Arc<dyn BlobStore>,
    pub credential_cipher: &'a CredentialCipher,
    pub providers: &'a Arc<ProviderRegistry>,
    pub mailer: &'a Arc<dyn Mailer>,
    /// Entitlement plan resolved for this company (e.g. `None`, `"free"`, `"pro"`).
    pub entitlement_plan: Option<String>,
    /// Suite organisations client when running in hosted mode.
    pub organisations: &'a Option<Arc<OrganisationsClient>>,
    /// Whether the server is running in hosted suite mode.
    pub hosted: bool,
    /// Public origin (`scheme://host[:port]`) of this server, if configured.
    pub public_origin: Option<&'a str>,
    pub stripe_payouts: &'a Arc<dyn StripePayouts>,
    pub stripe_connect: &'a Arc<dyn StripeConnect>,
    pub stripe_connect_return_url: Option<&'a str>,
    pub pause_reminders_key: &'a crate::public_invoice::PauseRemindersKey,
    pub webhook_http: &'a Arc<dyn WebhookHttpClient>,
    pub payvy_inbound_domain: Option<&'a str>,
    pub expo_push: &'a Arc<dyn ExpoPush>,
    pub email_ingest_own_domains: &'a [String],
    pub receipt_pdf_text: &'a Arc<dyn PdfText>,
    pub receipt_ocr: &'a Arc<dyn Ocr>,
    pub receipt_image_preprocessor: &'a Arc<dyn ImagePreprocessor>,
    pub narrative_selector: &'a Arc<dyn NarrativeSelector>,
    /// Active run id (agent session, system run, or revert run), attached to
    /// every event emitted by [`Cx::emit`]. `None` for ordinary person commands.
    pub run_id: Option<Uuid>,
    events: Vec<i64>,
    commit_blob_deletes: Vec<String>,
    rollback_blob_deletes: Vec<String>,
    post_commit_outbox: Vec<crate::outbox::PendingOutboxDispatch>,
    post_commit_push: Vec<Uuid>,
}

impl<'a> Cx<'a> {
    /// Schedules an `email_outbox` row for delivery ONLY after this command's
    /// database transaction commits. Ignored in preview mode or on rollback so
    /// a rolled-back transaction can never dispatch an external email.
    pub fn defer_outbox_delivery_after_commit(&mut self, dispatch: crate::outbox::PendingOutboxDispatch) {
        if !self.preview {
            self.post_commit_outbox.push(dispatch);
        }
    }

    /// Schedules a `push_outbox` row for delivery ONLY after this command's
    /// database transaction commits. Ignored in preview mode or on rollback so
    /// a rolled-back transaction can never dispatch an external mobile push.
    pub fn defer_push_delivery_after_commit(&mut self, push_id: Uuid) {
        if !self.preview {
            self.post_commit_push.push(push_id);
        }
    }

    /// Schedules a blob key to be deleted only after this command's transaction
    /// commits. Ignored in preview mode or when the transaction rolls back.
    pub fn defer_blob_delete_after_commit(&mut self, key: String) {
        if !self.preview {
            self.commit_blob_deletes.push(key);
        }
    }

    /// Schedules a blob key to be best-effort deleted if this command's
    /// transaction rolls back or fails to commit.
    pub fn defer_blob_delete_on_rollback(&mut self, key: String) {
        if !self.preview {
            self.rollback_blob_deletes.push(key);
        }
    }

    /// Appends an event in the command's transaction. Every write emits at
    /// least one; a write command that emits none is refused as `no_change`.
    pub async fn emit(&mut self, kind: &str, entity_id: Option<Uuid>, payload: Value) -> Result<i64, CommandError> {
        let (actor_kind, actor_id) = match self.actor {
            Actor::Person { person_id, .. } => (ActorKind::Person, Some(*person_id)),
            Actor::Agent { key_id, .. } => (ActorKind::Agent, Some(*key_id)),
            Actor::System => (ActorKind::System, None),
        };
        let id = events::append(
            &mut self.tx,
            NewEvent {
                company_id: self.company_id,
                kind,
                entity_id,
                actor_kind,
                actor_id,
                command: Some(self.spec.name),
                mutation_decision_id: self.mutation_decision_id,
                run_id: self.run_id,
                payload: &payload,
                at: self.now,
            },
        )
        .await?;
        self.events.push(id);
        Ok(id)
    }

    /// Runs another registered command inside the current transaction under the
    /// caller's actor, role, and locks. Enforces `person_only` and permissions.
    ///
    /// Returns a boxed future explicitly (rather than `async fn`) so recursive
    /// dispatch from `proposal` through `execute` has an explicit `Send` bound.
    pub(crate) fn run_subcommand<'b>(
        &'b mut self,
        name: &'static str,
        input: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CommandError>> + Send + 'b>> {
        Box::pin(async move {
            let spec = commands::find(name).ok_or_else(|| CommandError::Unknown(name.to_owned()))?;
            if spec.person_only && !matches!(self.actor, Actor::Person { .. }) {
                return Err(CommandError::PersonOnly(spec.name));
            }
            if let Actor::Agent { read_only: true, .. } = self.actor
                && spec.tier != RiskTier::Read
            {
                return Err(CommandError::refused("read_only_key", "this agent key is read-only"));
            }
            if !allowed(self.actor, self.role, spec) {
                return Err(CommandError::Forbidden(format!(
                    "{} needs the {} permission",
                    spec.name,
                    spec.permission.as_str()
                )));
            }
            let prev_spec = self.spec;
            self.spec = spec;
            let res = execute(self, spec.name, input).await;
            self.spec = prev_spec;
            res
        })
    }

    /// Runs `f` inside a Postgres savepoint on `self.tx`. On error, rolls back
    /// the savepoint and discards any events or deferred blob deletes recorded
    /// inside it so nothing partial is kept.
    pub(crate) async fn in_savepoint<T, F>(&mut self, name: &'static str, f: F) -> Result<T, CommandError>
    where
        F: for<'b> FnOnce(&'b mut Cx<'a>) -> Pin<Box<dyn Future<Output = Result<T, CommandError>> + Send + 'b>>,
    {
        debug_assert!(
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid savepoint name"
        );
        let events_len = self.events.len();
        let commit_blobs_len = self.commit_blob_deletes.len();
        let rollback_blobs_len = self.rollback_blob_deletes.len();
        let post_commit_outbox_len = self.post_commit_outbox.len();
        let post_commit_push_len = self.post_commit_push.len();

        sqlx::query(sqlx::AssertSqlSafe(format!("SAVEPOINT {name}")))
            .execute(&mut *self.tx)
            .await?;

        match f(self).await {
            Ok(v) => {
                sqlx::query(sqlx::AssertSqlSafe(format!("RELEASE SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await?;
                Ok(v)
            }
            Err(CommandError::Internal(err)) => {
                let _ = sqlx::query(sqlx::AssertSqlSafe(format!("ROLLBACK TO SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await;
                let _ = sqlx::query(sqlx::AssertSqlSafe(format!("RELEASE SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await;
                self.events.truncate(events_len);
                self.commit_blob_deletes.truncate(commit_blobs_len);
                self.rollback_blob_deletes.truncate(rollback_blobs_len);
                self.post_commit_outbox.truncate(post_commit_outbox_len);
                self.post_commit_push.truncate(post_commit_push_len);
                Err(CommandError::Internal(err))
            }
            Err(err) => {
                sqlx::query(sqlx::AssertSqlSafe(format!("ROLLBACK TO SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await?;
                sqlx::query(sqlx::AssertSqlSafe(format!("RELEASE SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await?;
                self.events.truncate(events_len);
                self.commit_blob_deletes.truncate(commit_blobs_len);
                self.rollback_blob_deletes.truncate(rollback_blobs_len);
                self.post_commit_outbox.truncate(post_commit_outbox_len);
                self.post_commit_push.truncate(post_commit_push_len);
                Err(err)
            }
        }
    }

    /// Runs `f` inside a Postgres savepoint with `self.preview = true` and
    /// always rolls back the savepoint and discards recorded events afterwards.
    pub(crate) async fn in_preview_savepoint<T, F>(&mut self, name: &'static str, f: F) -> Result<T, CommandError>
    where
        F: for<'b> FnOnce(&'b mut Cx<'a>) -> Pin<Box<dyn Future<Output = Result<T, CommandError>> + Send + 'b>>,
    {
        debug_assert!(
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "invalid savepoint name"
        );
        let prev_preview = self.preview;
        let events_len = self.events.len();
        let commit_blobs_len = self.commit_blob_deletes.len();
        let rollback_blobs_len = self.rollback_blob_deletes.len();

        self.preview = true;
        sqlx::query(sqlx::AssertSqlSafe(format!("SAVEPOINT {name}")))
            .execute(&mut *self.tx)
            .await?;

        let res = f(self).await;

        self.preview = prev_preview;
        self.events.truncate(events_len);
        self.commit_blob_deletes.truncate(commit_blobs_len);
        self.rollback_blob_deletes.truncate(rollback_blobs_len);

        match res {
            Err(CommandError::Internal(err)) => {
                let _ = sqlx::query(sqlx::AssertSqlSafe(format!("ROLLBACK TO SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await;
                let _ = sqlx::query(sqlx::AssertSqlSafe(format!("RELEASE SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await;
                Err(CommandError::Internal(err))
            }
            other => {
                sqlx::query(sqlx::AssertSqlSafe(format!("ROLLBACK TO SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await?;
                sqlx::query(sqlx::AssertSqlSafe(format!("RELEASE SAVEPOINT {name}")))
                    .execute(&mut *self.tx)
                    .await?;
                other
            }
        }
    }
}

/// Deserializes a command's input, refusing unknown fields where the type
/// says `#[serde(deny_unknown_fields)]`.
pub fn parse<T: DeserializeOwned>(input: Value) -> Result<T, CommandError> {
    serde_json::from_value(input).map_err(|e| CommandError::Invalid(e.to_string()))
}

/// Whether `actor` may see and run `spec` on a company where it holds `role`.
pub fn allowed(actor: &Actor, role: Option<Role>, spec: &CommandSpec) -> bool {
    match actor {
        Actor::Person { .. } => role.is_some_and(|r| permissions::role_allows(r, spec.permission)),
        Actor::Agent { scopes, read_only, .. } => permissions::agent_allows_command(scopes, *read_only, spec),
        Actor::System => true,
    }
}

/// Runs one command against one company. A commit returns the resulting
/// state plus the ids of the events it appended; a preview returns the same
/// shape (and a `confirm_token` for confirmed commands) and rolls back.
pub async fn run(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    name: &str,
    input: Value,
    mode: Mode,
) -> Result<Value, CommandError> {
    run_with_options(state, actor, company_id, name, input, mode, None, None).await
}

/// Like [`run`], binding an explicit `run_id` (an `agent_session` id for an
/// agent run, or a caller-chosen id for a multi-command system run).
pub async fn run_with_run_id(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    name: &str,
    input: Value,
    mode: Mode,
    requested_run_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    run_with_options(state, actor, company_id, name, input, mode, requested_run_id, None).await
}

/// [`run`] with both optional envelope fields: a `run_id` (#275) and an
/// `idempotency_key` (#276). REST and MCP call this.
#[allow(clippy::too_many_arguments)]
pub async fn run_with_options(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    name: &str,
    input: Value,
    mode: Mode,
    requested_run_id: Option<Uuid>,
    idempotency_key: Option<&str>,
) -> Result<Value, CommandError> {
    let spec = commands::find(name).ok_or_else(|| CommandError::Unknown(name.to_owned()))?;
    Box::pin(run_spec_inner(
        state,
        actor,
        company_id,
        spec,
        input,
        mode,
        requested_run_id,
        idempotency_key,
        |cx, input| Box::pin(execute(cx, spec.name, input)),
    ))
    .await
}

/// Runs a resolved [`CommandSpec`] through the full dispatcher pipeline
/// (access, agent mutation policy, confirm tokens, events, rollback/commit)
/// with a caller-supplied handler.
pub async fn run_spec<F>(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    spec: &'static CommandSpec,
    input: Value,
    mode: Mode,
    handler: F,
) -> Result<Value, CommandError>
where
    F: for<'a> FnOnce(&'a mut Cx<'_>, Value) -> Pin<Box<dyn Future<Output = Result<Value, CommandError>> + Send + 'a>>,
{
    Box::pin(run_spec_inner(
        state, actor, company_id, spec, input, mode, None, None, handler,
    ))
    .await
}

/// Like [`run_spec`], binding an optional caller-supplied `run_id`.
#[allow(clippy::too_many_arguments)]
pub async fn run_spec_with_run_id<F>(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    spec: &'static CommandSpec,
    input: Value,
    mode: Mode,
    requested_run_id: Option<Uuid>,
    handler: F,
) -> Result<Value, CommandError>
where
    F: for<'a> FnOnce(&'a mut Cx<'_>, Value) -> Pin<Box<dyn Future<Output = Result<Value, CommandError>> + Send + 'a>>,
{
    Box::pin(run_spec_inner(
        state,
        actor,
        company_id,
        spec,
        input,
        mode,
        requested_run_id,
        None,
        handler,
    ))
    .await
}

/// Like [`run_spec`], binding an optional idempotency key.
#[allow(clippy::too_many_arguments)]
pub async fn run_spec_with_idempotency<F>(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    spec: &'static CommandSpec,
    input: Value,
    mode: Mode,
    idempotency_key: Option<&str>,
    handler: F,
) -> Result<Value, CommandError>
where
    F: for<'a> FnOnce(&'a mut Cx<'_>, Value) -> Pin<Box<dyn Future<Output = Result<Value, CommandError>> + Send + 'a>>,
{
    Box::pin(run_spec_inner(
        state,
        actor,
        company_id,
        spec,
        input,
        mode,
        None,
        idempotency_key,
        handler,
    ))
    .await
}

/// The one dispatcher pipeline every entry point above calls. Callers box
/// its future (`Box::pin`): it is large in debug builds, and awaiting it
/// inline from nested command paths has overflowed test thread stacks.
#[allow(clippy::too_many_arguments)]
async fn run_spec_inner<F>(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    spec: &'static CommandSpec,
    input: Value,
    mode: Mode,
    requested_run_id: Option<Uuid>,
    idempotency_key: Option<&str>,
    handler: F,
) -> Result<Value, CommandError>
where
    F: for<'a> FnOnce(&'a mut Cx<'_>, Value) -> Pin<Box<dyn Future<Output = Result<Value, CommandError>> + Send + 'a>>,
{
    let idempotency_key = idempotency::validate_key(idempotency_key)?;
    if let Actor::Agent {
        company_id: key_company,
        ..
    } = actor
        && *key_company != company_id
    {
        return Err(CommandError::Forbidden(
            "this agent key belongs to another company".into(),
        ));
    }
    let entitlement_plan = if state.entitlement.requires_subject() {
        let mut pre_tx = state.store.begin_unscoped().await?;
        let subject = match actor {
            Actor::Person { person_id } => {
                // Same rule as dispatch below: membership plus a grant, or a
                // role computed from the person's organisation role.
                let role =
                    access_control::resolve_person_role_for_dispatch(state, company_id, *person_id, (state.clock)())
                        .await?;
                if role.is_none() {
                    pre_tx.rollback().await.ok();
                    return Err(CommandError::NotFound("company"));
                }
                access::get_person(&mut pre_tx, *person_id).await?.map(|p| p.subject)
            }
            // SEAM(#230): When companies belong to suite organisations (#230),
            // resolve the organisation's payer/owner subject here for agent and
            // system actors instead of the earliest company owner.
            Actor::Agent { .. } | Actor::System => access::company_owner_subject(&mut pre_tx, company_id).await?,
        };
        pre_tx.rollback().await.ok();
        crate::check_entitlement(state, subject.as_deref(), spec.allowed_in_read_only()).await?
    } else {
        None
    };
    let now = (state.clock)();
    let preview = matches!(mode, Mode::Preview);
    let role = match actor {
        Actor::Person { person_id } => {
            let role = access_control::resolve_person_role_for_dispatch(state, company_id, *person_id, now).await?;
            if role.is_none() {
                // Don't reveal whether the company exists.
                return Err(CommandError::NotFound("company"));
            }
            role
        }
        _ => None,
    };
    let mut tx = state.store.begin(company_id).await?;
    if matches!(actor, Actor::Agent { .. }) && visibooks_store::settings::is_agents_paused(&mut tx, company_id).await? {
        return Err(CommandError::refused(
            "agents_paused",
            "agent access is paused for this company",
        ));
    }
    if spec.person_only && !matches!(actor, Actor::Person { .. }) {
        return Err(CommandError::PersonOnly(spec.name));
    }
    if let Actor::Agent { read_only: true, .. } = actor
        && spec.tier != RiskTier::Read
    {
        return Err(CommandError::refused("read_only_key", "this agent key is read-only"));
    }

    let run_id = agent_run::resolve_run_for_dispatch(&mut tx, company_id, actor, spec, requested_run_id, now).await?;

    let pending_agent_decision = match actor {
        Actor::Agent { key_id, scopes, .. } if spec.tier != RiskTier::Read => {
            let decision = mutation_policy::evaluate_agent_command_spec(spec.name, Some(spec), scopes, preview);
            let evidence = build_agent_evidence(&decision, *key_id, &input)?;
            if !decision.is_auto_execute() {
                if !preview {
                    let source = format!("agent.{}", spec.name);
                    mutation_decisions::record(
                        &mut tx,
                        NewMutationDecision {
                            company_id,
                            policy_name: decision.policy_name,
                            policy_version: decision.policy_version,
                            action: &decision.action,
                            outcome: decision.outcome,
                            reason: decision.reason,
                            source: &source,
                            evidence: &evidence,
                            initiator_kind: ActorKind::Agent,
                            initiator_id: Some(*key_id),
                            subject_id: Some(company_id),
                            run_id,
                            at: now,
                        },
                    )
                    .await?;
                    tx.commit().await?;
                } else {
                    tx.rollback().await?;
                }
                return Err(CommandError::MutationNotAuthorized {
                    decision: Box::new(decision),
                });
            }
            (!preview).then_some((*key_id, decision, evidence))
        }
        _ => {
            if !allowed(actor, role, spec) {
                return Err(CommandError::Forbidden(format!(
                    "{} needs the {} permission",
                    spec.name,
                    spec.permission.as_str()
                )));
            }
            None
        }
    };

    let idempotency_claim = match idempotency::begin_in_tx(
        &mut tx,
        company_id,
        actor,
        spec,
        &input,
        preview,
        idempotency_key,
        now,
    )
    .await?
    {
        idempotency::BeginOutcome::Proceed(claim) => claim,
        idempotency::BeginOutcome::Replay(stored) => {
            tx.rollback().await?;
            return Ok(stored);
        }
    };

    if spec.tier == RiskTier::Confirmed
        && let Mode::Commit { confirm_token } = &mode
    {
        let token = confirm_token
            .as_deref()
            .ok_or(CommandError::NeedsConfirmation(spec.name))?;
        let hash = state
            .confirm
            .check(token, company_id, spec.name, &input, now)
            .map_err(CommandError::BadToken)?;
        if !events::consume_confirm_token(&mut tx, company_id, &hash, spec.name, now).await? {
            return Err(CommandError::BadToken(
                "confirm_token was already used. Preview again.".into(),
            ));
        }
    }
    let token_input = (preview && spec.tier == RiskTier::Confirmed).then(|| input.clone());

    let mutation_decision_id = if let Some((key_id, decision, evidence)) = pending_agent_decision {
        let source = format!("agent.{}", spec.name);
        let recorded = mutation_decisions::record(
            &mut tx,
            NewMutationDecision {
                company_id,
                policy_name: decision.policy_name,
                policy_version: decision.policy_version,
                action: &decision.action,
                outcome: decision.outcome,
                reason: decision.reason,
                source: &source,
                evidence: &evidence,
                initiator_kind: ActorKind::Agent,
                initiator_id: Some(key_id),
                subject_id: Some(company_id),
                run_id,
                at: now,
            },
        )
        .await?;
        Some(recorded.id)
    } else {
        None
    };

    let mut cx = Cx {
        tx,
        state,
        store: &state.store,
        company_id,
        actor,
        role,
        spec,
        now,
        preview,
        mutation_decision_id,
        inbox_domain: &state.inbox_domain,
        blobs: &state.blobs,
        credential_cipher: &state.credential_cipher,
        providers: &state.providers,
        mailer: &state.mailer,
        entitlement_plan,
        organisations: &state.organisations,
        hosted: state.is_hosted(),
        public_origin: state.public_origin.as_deref(),
        stripe_payouts: &state.stripe_payouts,
        stripe_connect: &state.stripe_connect,
        stripe_connect_return_url: state.stripe_connect_return_url.as_deref(),
        pause_reminders_key: &state.pause_reminders_key,
        webhook_http: &state.webhook_http,
        payvy_inbound_domain: state.payvy_inbound_domain.as_deref(),
        expo_push: &state.expo_push,
        email_ingest_own_domains: state
            .email_ingest
            .as_deref()
            .map(|c| c.own_sending_domains.as_slice())
            .unwrap_or(&[]),
        receipt_pdf_text: &state.receipt_pdf_text,
        receipt_ocr: &state.receipt_ocr,
        receipt_image_preprocessor: &state.receipt_image_preprocessor,
        narrative_selector: &state.narrative_selector,
        run_id,
        events: Vec::new(),
        commit_blob_deletes: Vec::new(),
        rollback_blob_deletes: Vec::new(),
        post_commit_outbox: Vec::new(),
        post_commit_push: Vec::new(),
    };
    let result = handler(&mut cx, input).await;
    let Cx {
        mut tx,
        run_id,
        mut events,
        commit_blob_deletes,
        rollback_blob_deletes,
        post_commit_outbox,
        post_commit_push,
        ..
    } = cx;
    let mut value = match result {
        Ok(v) => v,
        Err(e) => {
            tx.rollback().await?;
            cleanup_blobs(&state.blobs, &rollback_blob_deletes).await;
            return Err(e);
        }
    };
    if spec.tier != RiskTier::Read && events.is_empty() {
        tx.rollback().await?;
        cleanup_blobs(&state.blobs, &rollback_blob_deletes).await;
        return Err(CommandError::NoChange(spec.name));
    }
    if spec.tier == RiskTier::Read && !events.is_empty() {
        tx.rollback().await?;
        cleanup_blobs(&state.blobs, &rollback_blob_deletes).await;
        return Err(CommandError::Internal(anyhow::anyhow!(
            "read command {} appended events",
            spec.name
        )));
    }
    if preview {
        tx.rollback().await?;
        cleanup_blobs(&state.blobs, &rollback_blob_deletes).await;
    } else {
        // Attach the run id before the idempotency receipt stores the result,
        // so a replay returns it too.
        if let Value::Object(map) = &mut value {
            agent_run::attach_run_id(map, run_id, preview);
        }
        if let Err(e) = idempotency::finish_in_tx(
            &mut tx,
            idempotency_claim.as_ref(),
            &value,
            &events,
            mutation_decision_id,
            now,
        )
        .await
        {
            tx.rollback().await.ok();
            cleanup_blobs(&state.blobs, &rollback_blob_deletes).await;
            return Err(e);
        }
        if let Err(e) = tx.commit().await {
            cleanup_blobs(&state.blobs, &rollback_blob_deletes).await;
            return Err(e.into());
        }
        cleanup_blobs(&state.blobs, &commit_blob_deletes).await;
        if !post_commit_outbox.is_empty() {
            let delivery_actor =
                crate::outbox::DeliveryActor::from_actor(actor, spec.name, mutation_decision_id, run_id);
            crate::outbox::dispatch_post_commit_outbox(
                state,
                company_id,
                post_commit_outbox,
                now,
                &delivery_actor,
                &mut value,
                &mut events,
            )
            .await?;
            idempotency::refresh_after_outbox(
                state,
                company_id,
                idempotency_claim.as_ref(),
                &value,
                &events,
                mutation_decision_id,
                now,
            )
            .await;
        }
        if !post_commit_push.is_empty() {
            crate::push_outbox::dispatch_post_commit_push(state, company_id, post_commit_push, now).await;
        }
    }
    if let Value::Object(map) = &mut value {
        if !events.is_empty() && !preview {
            map.insert("event_ids".into(), json!(events));
        }
        if let Some(decision_id) = mutation_decision_id
            && !preview
        {
            map.insert("mutation_decision_id".into(), json!(decision_id));
        }
        if let Some(input) = token_input {
            map.insert(
                "confirm_token".into(),
                json!(state.confirm.issue(company_id, spec.name, &input, now)),
            );
        }
        if preview {
            map.insert("preview".into(), json!(true));
        }
        agent_run::attach_run_id(map, run_id, preview);
    }
    Ok(value)
}

fn build_agent_evidence(decision: &Decision, key_id: Uuid, input: &Value) -> Result<Value, CommandError> {
    let mut evidence = serde_json::to_value(&decision.evidence).map_err(|e| CommandError::Internal(e.into()))?;
    if let Some(obj) = evidence.as_object_mut() {
        let input_bytes = serde_json::to_vec(input).map_err(|e| CommandError::Internal(e.into()))?;
        obj.insert("agent_key_id".into(), json!(key_id));
        obj.insert("input_sha256".into(), json!(hex::encode(Sha256::digest(&input_bytes))));
    }
    Ok(evidence)
}

async fn cleanup_blobs(blobs: &Arc<dyn BlobStore>, keys: &[String]) {
    for key in keys {
        if let Err(err) = blobs.delete(key).await {
            tracing::warn!(blob_key = %key, error = %err, "best-effort blob delete failed");
        }
    }
}

/// Routes a command to its area's handler. Add one line per area.
async fn execute(cx: &mut Cx<'_>, name: &'static str, input: Value) -> Result<Value, CommandError> {
    let area = name.split_once('.').map(|(a, _)| a).unwrap_or(name);
    match area {
        "account" => account::run(cx, name, input).await,
        "agent" => agent::run(cx, name, input).await,
        "agent_run" => agent_run::run(cx, name, input).await,
        "agent_session" => agent_session::run(cx, name, input).await,
        "attachment" => attachment::run(cx, name, input).await,
        "automation" => automation::run(cx, name, input).await,
        "balance_check" => balance_check::run(cx, name, input).await,
        "bank_transaction" if name == "bank_transaction.suggest" => merchant_mapping::run(cx, name, input).await,
        "bank_transaction" => bank_transaction::run(cx, name, input).await,
        "business_context" => business_context::run(cx, name, input).await,
        "bill" => bill::run(cx, name, input).await,
        "billing_plan" | "scheduled_invoice" => billing_plan::run(cx, name, input).await,
        "books_api" => books_api::run(cx, name, input).await,
        "chart" => chart::run(cx, name, input).await,
        "clearing" => clearing::run(cx, name, input).await,
        "company" | "event" => company::run(cx, name, input).await,
        "contact" => contact::run(cx, name, input).await,
        "contact_statement" => contact_statement::run(cx, name, input).await,
        "credit_note" => credit_note::run(cx, name, input).await,
        "connection" | "feed_account" => connection::run(cx, name, input).await,
        "csv_import" => csv_import::run(cx, name, input).await,
        "debit_note" => debit_note::run(cx, name, input).await,
        "digest" => digest::run(cx, name, input).await,
        "digest_reply" => digest::run_reply(cx, name, input).await,
        "document" => document::run(cx, name, input).await,
        "invoice" => invoice::run(cx, name, input).await,
        "escrow_change" => escrow_change::run(cx, name, input).await,
        "exception_dismissal" => exceptions::run_dismissal(cx, name, input).await,
        "fixed_asset" => fixed_asset::run(cx, name, input).await,
        "health_snapshot" => exceptions::run_health_snapshot(cx, name, input).await,
        "idempotency" => idempotency::run(cx, name, input).await,
        "inbox" => inbox::run(cx, name, input).await,
        "inbox_token" => inbox_token::run(cx, name, input).await,
        "insurance_policy" => insurance_policy::run(cx, name, input).await,
        "inventory_item" => inventory_item::run(cx, name, input).await,
        "feed_csv_upload" => feed_csv_upload::run(cx, name, input).await,
        "feed_overlap" => feed_overlap::run(cx, name, input).await,
        "journal" => journal::run(cx, name, input).await,
        "opening_balance" => opening_balance::run(cx, name, input).await,
        "ledger" => ledger::run(cx, name, input).await,
        "ledger_export" => ledger_export::run(cx, name, input).await,
        "loan" => loan::run(cx, name, input).await,
        "merchant_mapping" => merchant_mapping::run(cx, name, input).await,
        "notification_delivery" => notification_delivery::run(cx, name, input).await,
        "notification_preference" => notification_preference::run(cx, name, input).await,
        "payment" => payment::run(cx, name, input).await,
        "payvy" => payvy::run(cx, name, input).await,
        "period" => period::run(cx, name, input).await,
        "proposal" => proposal::run(cx, name, input).await,
        "push_token" => push_token::run(cx, name, input).await,
        "receipt" => receipt::run(cx, name, input).await,
        "reconciliation" => reconciliation::run(cx, name, input).await,
        "recurring" => recurring::run(cx, name, input).await,
        "reminder" => reminder::run(cx, name, input).await,
        "reminder_policy" => reminder_policy::run(cx, name, input).await,
        "segment" | "segment_type" | "segment_requirement" | "line_segment" => segment::run(cx, name, input).await,
        // Segment gap reports live with segments; every other report in report.rs.
        "report" if matches!(name, "report.missing_segments" | "report.unassigned_lines") => {
            segment::run(cx, name, input).await
        }
        "report" => report::run(cx, name, input).await,
        "rule" => rule::run(cx, name, input).await,
        "search" => search::run(cx, name, input).await,
        "sender_forwarder" => sender_forwarder::run(cx, name, input).await,
        "service" => service::run(cx, name, input).await,
        "grant" | "agent_key" => access_control::run(cx, name, input).await,
        "settings" | "agents" | "capabilities" | "inbox_address" => settings::run(cx, name, input).await,
        "setup" => setup::run(cx, name, input).await,
        "statement_schedule" => statement_schedule::run(cx, name, input).await,
        "stripe_connect" => stripe_connect::run(cx, name, input).await,
        "tax_document" => tax_document::run(cx, name, input).await,
        "tax_rate" => tax_rate::run(cx, name, input).await,
        "transfer" => transfer::run(cx, name, input).await,
        "vendor" => vendor::run(cx, name, input).await,
        "vendor_credit" => vendor_credit::run(cx, name, input).await,
        "vendor_payment" => vendor_payment::run(cx, name, input).await,
        "webhook_delivery" => webhook_delivery::run(cx, name, input).await,
        "webhook_endpoint" => webhook_endpoint::run(cx, name, input).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

/// Runs one command against one company with an optional dispatcher-level
/// `idempotency_key` (issue #276).
pub async fn run_with_idempotency(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    name: &str,
    input: Value,
    mode: Mode,
    idempotency_key: Option<&str>,
) -> Result<Value, CommandError> {
    run_with_options(state, actor, company_id, name, input, mode, None, idempotency_key).await
}
