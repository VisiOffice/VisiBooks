//! Command dispatch. REST and MCP both land here, so every caller gets the
//! same permission checks, risk tiers, events and errors.
//!
//! Each area has a handler module (`commands/<area>.rs`) with
//! `pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError>`,
//! and one line in [`execute`]. The registry entry lives in
//! `visibooks_domain::commands::<area>`.

mod access_control;
mod account;
mod company;
pub mod period;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::commands::{self, CommandSpec, RiskTier};
use visibooks_domain::permissions::{self, Role};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{Tx, access};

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
    #[error("{0}")]
    Conflict(String),
    #[error("{0} changed nothing")]
    NoChange(&'static str),
    #[error("{0} needs confirmation: call it in preview mode, then commit with the confirm_token it returns")]
    NeedsConfirmation(&'static str),
    #[error("{0}")]
    BadToken(String),
    #[error("only a person can run {0}; an agent can prepare it, and a person signs off")]
    PersonOnly(&'static str),
    #[error("{0}")]
    Forbidden(String),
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
            CommandError::Refused { code, .. } => code,
            CommandError::Conflict(_) => "conflict",
            CommandError::NoChange(_) => "no_change",
            CommandError::NeedsConfirmation(_) => "needs_confirmation",
            CommandError::BadToken(_) => "bad_confirm_token",
            CommandError::PersonOnly(_) => "person_only",
            CommandError::Forbidden(_) => "forbidden",
            CommandError::Internal(_) => "internal",
        }
    }

    pub fn status(&self) -> StatusCode {
        match self {
            CommandError::Unknown(_) | CommandError::NotFound(_) => StatusCode::NOT_FOUND,
            CommandError::Invalid(_) | CommandError::Refused { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            CommandError::Conflict(_)
            | CommandError::NoChange(_)
            | CommandError::NeedsConfirmation(_)
            | CommandError::BadToken(_) => StatusCode::CONFLICT,
            CommandError::PersonOnly(_) | CommandError::Forbidden(_) => StatusCode::FORBIDDEN,
            CommandError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn refused(code: &'static str, detail: impl Into<String>) -> Self {
        CommandError::Refused {
            code,
            detail: detail.into(),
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
    pub company_id: Uuid,
    pub actor: &'a Actor,
    /// The person's role, when the actor is a person.
    pub role: Option<Role>,
    pub spec: &'static CommandSpec,
    /// The clock, read once per command. Never call `Utc::now()` in handlers.
    pub now: DateTime<Utc>,
    pub preview: bool,
    events: Vec<i64>,
}

impl Cx<'_> {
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
                payload: &payload,
                at: self.now,
            },
        )
        .await?;
        self.events.push(id);
        Ok(id)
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
        Actor::Agent { scopes, .. } => !spec.person_only && permissions::scopes_allow(scopes, spec.permission),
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
    let spec = commands::find(name).ok_or_else(|| CommandError::Unknown(name.to_owned()))?;
    if spec.person_only && !matches!(actor, Actor::Person { .. }) {
        return Err(CommandError::PersonOnly(spec.name));
    }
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
    let now = (state.clock)();
    let mut tx = state.store.begin(company_id).await?;
    let role = match actor {
        Actor::Person { person_id } => {
            let role = access::role_of(&mut tx, company_id, *person_id).await?;
            if role.is_none() {
                // Don't reveal whether the company exists.
                return Err(CommandError::NotFound("company"));
            }
            role
        }
        _ => None,
    };
    if !allowed(actor, role, spec) {
        return Err(CommandError::Forbidden(format!(
            "{} needs the {} permission",
            spec.name,
            spec.permission.as_str()
        )));
    }

    let preview = matches!(mode, Mode::Preview);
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

    let mut cx = Cx {
        tx,
        company_id,
        actor,
        role,
        spec,
        now,
        preview,
        events: Vec::new(),
    };
    let result = execute(&mut cx, spec.name, input).await;
    let Cx { tx, events, .. } = cx;
    let mut value = match result {
        Ok(v) => v,
        Err(e) => {
            tx.rollback().await?;
            return Err(e);
        }
    };
    if spec.tier != RiskTier::Read && events.is_empty() {
        tx.rollback().await?;
        return Err(CommandError::NoChange(spec.name));
    }
    if spec.tier == RiskTier::Read && !events.is_empty() {
        tx.rollback().await?;
        return Err(CommandError::Internal(anyhow::anyhow!(
            "read command {} appended events",
            spec.name
        )));
    }
    if preview {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    if let Value::Object(map) = &mut value {
        if !events.is_empty() && !preview {
            map.insert("event_ids".into(), json!(events));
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
    }
    Ok(value)
}

/// Routes a command to its area's handler. Add one line per area.
async fn execute(cx: &mut Cx<'_>, name: &'static str, input: Value) -> Result<Value, CommandError> {
    let area = name.split_once('.').map(|(a, _)| a).unwrap_or(name);
    match area {
        "account" => account::run(cx, name, input).await,
        "company" | "event" => company::run(cx, name, input).await,
        "period" => period::run(cx, name, input).await,
        "grant" | "agent_key" => access_control::run(cx, name, input).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}
