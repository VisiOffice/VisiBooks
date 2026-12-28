//! Suite membership webhook handler, hourly membership reconciler, invitation
//! acceptance routes, and paid-seat helpers (issue #231).

use std::collections::HashSet;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, HeaderValue, REFERRER_POLICY};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;
use visibooks_domain::suite_membership::{
    PendingGrantClaimCheck, PendingGrantClaimError, SeatOutcomeSummary, WebhookEvent, check_pending_grant_claim,
    parse_webhook_event, seat_refusal, verify_webhook_signature,
};
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::{Tx, access, suite_membership as store_membership};

use crate::commands::CommandError;
use crate::organisations::{AddSeatOutcome, ListMembersResult, OrganisationsClient};
use crate::{Actor, AppState, auth, error_response};

/// Inbound suite membership webhook route path.
pub const MEMBERSHIP_WEBHOOK_PATH: &str = "/hooks/visi";
/// Maximum accepted webhook request body size (64 KiB).
pub const MAX_WEBHOOK_BODY_BYTES: usize = 64 * 1024;
/// Default interval for the background organisation-members reconciler (1 hour).
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(3600);
/// Retain processed webhook ids for 7 days (suite requires at least 48 hours).
const WEBHOOK_DEDUPE_RETENTION_DAYS: i64 = 7;

/// Configuration for verifying inbound suite membership webhooks.
///
/// Secrets are never exposed through `Debug` or logs.
#[derive(Clone)]
pub struct WebhookConfig {
    secrets: Vec<Vec<u8>>,
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("secret_count", &self.secrets.len())
            .field("secrets", &"[REDACTED]")
            .finish()
    }
}

impl WebhookConfig {
    pub fn new(primary_secret: impl AsRef<[u8]>) -> anyhow::Result<Self> {
        let primary = primary_secret.as_ref();
        if primary.is_empty() {
            anyhow::bail!("membership webhook secret must not be empty");
        }
        Ok(Self {
            secrets: vec![primary.to_vec()],
        })
    }

    /// Adds a previous signing secret to accept during zero-downtime rotation.
    pub fn with_previous(mut self, previous_secret: impl AsRef<[u8]>) -> anyhow::Result<Self> {
        let prev = previous_secret.as_ref();
        if prev.is_empty() {
            anyhow::bail!("previous membership webhook secret must not be empty");
        }
        self.secrets.push(prev.to_vec());
        Ok(self)
    }

    pub fn secret_slices(&self) -> Vec<&[u8]> {
        self.secrets.iter().map(Vec::as_slice).collect()
    }
}

// ── Shared membership-change effects ─────────────────────────────────────────

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MemberLeftSummary {
    pub grants_removed: usize,
    pub keys_revoked: usize,
    pub keys_flagged: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AppDisabledSummary {
    pub keys_suspended: usize,
}

/// Applies the `member.left` effects for `(organisation_id, subject)` inside an
/// open unscoped transaction: removes that person's grants in the organisation's
/// companies, revokes only the agent keys they own, and flags the companies'
/// remaining active agent keys for owner review.
pub async fn apply_member_left_in_tx(
    tx: &mut Tx,
    organisation_id: Uuid,
    subject: &str,
    source: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<MemberLeftSummary> {
    let companies = access::companies_in_organisation(tx, organisation_id).await?;
    if companies.is_empty() {
        return Ok(MemberLeftSummary::default());
    }
    let people = access::people_by_subject(tx, subject).await?;
    if people.is_empty() {
        return Ok(MemberLeftSummary::default());
    }
    let person_ids: Vec<Uuid> = people.iter().map(|p| p.id).collect();
    let mut summary = MemberLeftSummary::default();

    for company in companies {
        sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
            .bind(company.id.to_string())
            .execute(&mut **tx)
            .await?;

        for person in &people {
            if let Some(role) = access::role_of(tx, company.id, person.id).await?
                && access::remove_grant(tx, company.id, person.id).await?
            {
                summary.grants_removed += 1;
                events::append(
                    tx,
                    NewEvent {
                        company_id: company.id,
                        kind: "grant.removed",
                        entity_id: Some(person.id),
                        actor_kind: ActorKind::System,
                        actor_id: None,
                        command: None,
                        mutation_decision_id: None,
                        run_id: None,
                        payload: &json!({
                            "person_id": person.id,
                            "subject": subject,
                            "role": role.as_str(),
                            "reason": "member_left",
                            "source": source,
                            "organisation_id": organisation_id,
                        }),
                        at: now,
                    },
                )
                .await?;
            }

            let revoked = access::revoke_agent_keys_owned_by(tx, company.id, person.id, now).await?;
            for key in revoked {
                summary.keys_revoked += 1;
                events::append(
                    tx,
                    NewEvent {
                        company_id: company.id,
                        kind: "agent_key.revoked",
                        entity_id: Some(key.id),
                        actor_kind: ActorKind::System,
                        actor_id: None,
                        command: None,
                        mutation_decision_id: None,
                        run_id: None,
                        payload: &json!({
                            "name": key.name,
                            "owner_person_id": person.id,
                            "subject": subject,
                            "reason": "member_left",
                            "source": source,
                            "organisation_id": organisation_id,
                        }),
                        at: now,
                    },
                )
                .await?;
            }
        }

        let flagged = access::flag_other_agent_keys_for_review(tx, company.id, &person_ids, "member_left", now).await?;
        for key in flagged {
            summary.keys_flagged += 1;
            events::append(
                tx,
                NewEvent {
                    company_id: company.id,
                    kind: "agent_key.flagged_for_review",
                    entity_id: Some(key.id),
                    actor_kind: ActorKind::System,
                    actor_id: None,
                    command: None,
                    mutation_decision_id: None,
                    run_id: None,
                    payload: &json!({
                        "name": key.name,
                        "reason": "member_left",
                        "left_subject": subject,
                        "source": source,
                        "organisation_id": organisation_id,
                    }),
                    at: now,
                },
            )
            .await?;
        }
    }

    sqlx::query("SELECT set_config('visibooks.company_id', '', true)")
        .execute(&mut **tx)
        .await?;

    Ok(summary)
}

/// Applies the `app.disabled` effects for `organisation_id` inside an open
/// unscoped transaction: suspends every active, non-paused agent key across
/// the organisation's companies.
pub async fn apply_app_disabled_in_tx(
    tx: &mut Tx,
    organisation_id: Uuid,
    source: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<AppDisabledSummary> {
    let companies = access::companies_in_organisation(tx, organisation_id).await?;
    if companies.is_empty() {
        return Ok(AppDisabledSummary::default());
    }
    let mut summary = AppDisabledSummary::default();

    for company in companies {
        sqlx::query("SELECT set_config('visibooks.company_id', $1, true)")
            .bind(company.id.to_string())
            .execute(&mut **tx)
            .await?;

        let suspended = access::suspend_company_agent_keys(tx, company.id, now).await?;
        for key in suspended {
            summary.keys_suspended += 1;
            events::append(
                tx,
                NewEvent {
                    company_id: company.id,
                    kind: "agent_key.suspended",
                    entity_id: Some(key.id),
                    actor_kind: ActorKind::System,
                    actor_id: None,
                    command: None,
                    mutation_decision_id: None,
                    run_id: None,
                    payload: &json!({
                        "name": key.name,
                        "reason": "app_disabled",
                        "source": source,
                        "organisation_id": organisation_id,
                    }),
                    at: now,
                },
            )
            .await?;
        }
    }

    sqlx::query("SELECT set_config('visibooks.company_id', '', true)")
        .execute(&mut **tx)
        .await?;

    Ok(summary)
}

// ── Inbound webhook handler ──────────────────────────────────────────────────

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Handles `POST /hooks/visi` for signed suite membership events.
///
/// Only mounted in hosted mode with a configured webhook secret.
pub async fn handle_webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if !state.is_hosted() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(cfg) = state.membership_webhook.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let now = (state.clock)();
    let secrets = cfg.secret_slices();
    let ts_hdr = header_str(&headers, "visi-webhook-timestamp");
    let sig_hdr = header_str(&headers, "visi-webhook-signature");
    let id_hdr = header_str(&headers, "visi-webhook-id");

    // 1. Verify timestamp window and constant-time HMAC over `timestamp.body`
    //    BEFORE parsing JSON.
    if let Err(err) = verify_webhook_signature(&secrets, ts_hdr, sig_hdr, &body, now) {
        tracing::warn!(code = err.code(), "suite membership webhook rejected");
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "code": err.code(), "message": err.to_string() } })),
        )
            .into_response();
    }

    // 2. Parse and validate the payload.
    let event = match parse_webhook_event(id_hdr, &body) {
        Ok(ev) => ev,
        Err(err) => {
            tracing::warn!(code = err.code(), "suite membership webhook payload invalid");
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "code": err.code(), "message": err.to_string() } })),
            )
                .into_response();
        }
    };

    // 3. Dedupe by event id and apply DB effects in one transaction.
    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(err) => {
            tracing::error!(error = ?err, "failed to open transaction for membership webhook");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
            )
                .into_response();
        }
    };

    let inserted = match store_membership::record_webhook_event(
        &mut tx,
        event.id(),
        event.event_type(),
        event.organisation_id(),
        event.occurred_at(),
        now,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            tx.rollback().await.ok();
            tracing::error!(error = ?err, event_id = %event.id(), "failed to record webhook event id");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
            )
                .into_response();
        }
    };

    if !inserted {
        tx.rollback().await.ok();
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "duplicate": true,
                "event_id": event.id(),
                "type": event.event_type(),
            })),
        )
            .into_response();
    }

    let apply_res: anyhow::Result<()> = match &event {
        WebhookEvent::MemberLeft {
            organisation_id, sub, ..
        } => apply_member_left_in_tx(&mut tx, *organisation_id, sub, "webhook", now)
            .await
            .map(|_| ()),
        WebhookEvent::AppDisabled { organisation_id, .. } => {
            apply_app_disabled_in_tx(&mut tx, *organisation_id, "webhook", now)
                .await
                .map(|_| ())
        }
        WebhookEvent::MemberRoleChanged { .. }
        | WebhookEvent::AppEnabled { .. }
        | WebhookEvent::MemberJoined { .. } => Ok(()),
    };

    if let Err(err) = apply_res {
        tx.rollback().await.ok();
        tracing::error!(
            error = ?err,
            event_id = %event.id(),
            event_type = event.event_type(),
            "failed to apply membership webhook"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
        )
            .into_response();
    }

    if let Err(err) = tx.commit().await {
        tracing::error!(error = ?err, event_id = %event.id(), "failed to commit membership webhook");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "code": "internal", "message": "internal error" } })),
        )
            .into_response();
    }

    // 4. Drop cached memberships immediately after commit.
    if let Some(org_client) = state.organisations.as_ref() {
        match &event {
            WebhookEvent::MemberLeft {
                organisation_id, sub, ..
            }
            | WebhookEvent::MemberRoleChanged {
                organisation_id, sub, ..
            }
            | WebhookEvent::MemberJoined {
                organisation_id, sub, ..
            } => {
                org_client.invalidate_member(sub, *organisation_id);
            }
            WebhookEvent::AppDisabled { organisation_id, .. } | WebhookEvent::AppEnabled { organisation_id, .. } => {
                org_client.invalidate_organisation(*organisation_id);
            }
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "duplicate": false,
            "event_id": event.id(),
            "type": event.event_type(),
        })),
    )
        .into_response()
}

// ── Hourly organisation-members reconciler ───────────────────────────────────

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    pub organisations_checked: usize,
    pub organisations_disabled: usize,
    pub members_removed: usize,
    pub grants_removed: usize,
    pub keys_revoked: usize,
    pub keys_flagged: usize,
    pub keys_suspended: usize,
    pub webhook_events_pruned: u64,
    pub errors: usize,
}

/// Reconciles one organisation against the suite's authoritative member list
/// (`GET /api/apps/organisations/{id}/members`), applying `member.left` for
/// anyone gone and `app.disabled` when the organisation no longer has VisiBooks
/// enabled.
pub async fn reconcile_organisation(state: &AppState, org_id: Uuid) -> anyhow::Result<ReconcileReport> {
    let mut report = ReconcileReport::default();
    let Some(org_client) = state.organisations.as_ref() else {
        return Ok(report);
    };
    let now = (state.clock)();
    report.organisations_checked = 1;

    match org_client.list_members(org_id).await {
        Ok(ListMembersResult::Members(members)) => {
            let active_subs: HashSet<String> = members.into_iter().map(|m| m.sub).collect();
            let mut tx = state.store.begin_unscoped().await?;
            let local_people = access::people_with_access_in_organisation(&mut tx, org_id).await?;
            let gone_subs: Vec<String> = local_people
                .into_iter()
                .map(|p| p.subject)
                .filter(|sub| !active_subs.contains(sub))
                .collect();
            if gone_subs.is_empty() {
                tx.rollback().await.ok();
                return Ok(report);
            }
            let mut unique_gone: Vec<String> = Vec::new();
            for sub in gone_subs {
                if !unique_gone.contains(&sub) {
                    unique_gone.push(sub);
                }
            }
            for sub in &unique_gone {
                let s = apply_member_left_in_tx(&mut tx, org_id, sub, "reconcile", now).await?;
                report.members_removed += 1;
                report.grants_removed += s.grants_removed;
                report.keys_revoked += s.keys_revoked;
                report.keys_flagged += s.keys_flagged;
            }
            tx.commit().await?;
            for sub in &unique_gone {
                org_client.invalidate_member(sub, org_id);
            }
        }
        Ok(ListMembersResult::AppNotEnabled | ListMembersResult::NotFound) => {
            let mut tx = state.store.begin_unscoped().await?;
            let s = apply_app_disabled_in_tx(&mut tx, org_id, "reconcile", now).await?;
            tx.commit().await?;
            org_client.invalidate_organisation(org_id);
            report.organisations_disabled += 1;
            report.keys_suspended += s.keys_suspended;
        }
        Err(err) => {
            report.errors += 1;
            tracing::warn!(
                organisation_id = %org_id,
                error = %err,
                "membership reconciliation failed for organisation; keeping current access"
            );
        }
    }

    Ok(report)
}

/// Reconciles every organisation that owns at least one company against the
/// suite's authoritative member list (`GET /api/apps/organisations/{id}/members`),
/// applying `member.left` for anyone gone and `app.disabled` when the
/// organisation no longer has VisiBooks enabled.
pub async fn reconcile_organisations(state: &AppState) -> anyhow::Result<ReconcileReport> {
    let mut report = ReconcileReport::default();
    if state.organisations.is_none() {
        return Ok(report);
    }
    let now = (state.clock)();

    // Prune old webhook dedupe rows (keep >= 7 days, well over the 48h requirement).
    let cutoff = now - chrono::Duration::days(WEBHOOK_DEDUPE_RETENTION_DAYS);
    let mut prune_tx = state.store.begin_unscoped().await?;
    report.webhook_events_pruned = store_membership::prune_old_webhook_events(&mut prune_tx, cutoff).await?;
    let org_ids = access::distinct_company_organisations(&mut prune_tx).await?;
    prune_tx.commit().await?;

    for org_id in org_ids {
        let org_report = reconcile_organisation(state, org_id).await?;
        report.organisations_checked += org_report.organisations_checked;
        report.organisations_disabled += org_report.organisations_disabled;
        report.members_removed += org_report.members_removed;
        report.grants_removed += org_report.grants_removed;
        report.keys_revoked += org_report.keys_revoked;
        report.keys_flagged += org_report.keys_flagged;
        report.keys_suspended += org_report.keys_suspended;
        report.errors += org_report.errors;
    }

    Ok(report)
}

/// Background scheduler that runs [`reconcile_organisations`] hourly, modeled
/// on `webauth`'s session sweeper (`watch::channel` + `interval_at` + clean
/// shutdown via [`Self::close`]).
pub struct MembershipReconciler {
    stop_tx: watch::Sender<bool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl MembershipReconciler {
    pub fn start(state: AppState) -> Self {
        Self::start_with_interval(state, RECONCILE_INTERVAL)
    }

    pub fn start_with_interval(state: AppState, interval: Duration) -> Self {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            let start = tokio::time::Instant::now() + interval;
            let mut ticker = tokio::time::interval_at(start, interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    _ = ticker.tick() => {
                        match reconcile_organisations(&state).await {
                            Ok(report) => {
                                if report.members_removed > 0
                                    || report.organisations_disabled > 0
                                    || report.errors > 0
                                {
                                    tracing::info!(
                                        organisations_checked = report.organisations_checked,
                                        organisations_disabled = report.organisations_disabled,
                                        members_removed = report.members_removed,
                                        grants_removed = report.grants_removed,
                                        keys_revoked = report.keys_revoked,
                                        keys_flagged = report.keys_flagged,
                                        keys_suspended = report.keys_suspended,
                                        errors = report.errors,
                                        "suite membership reconcile completed"
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = ?err, "suite membership reconcile run failed");
                            }
                        }
                    }
                }
            }
        });
        Self {
            stop_tx,
            handle: Mutex::new(Some(handle)),
        }
    }

    /// Stops the background reconciliation loop cleanly. Safe to call more than once.
    pub async fn close(&self) {
        let _ = self.stop_tx.send(true);
        let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

// ── Paid seat helper ─────────────────────────────────────────────────────────

/// Asks the suite to ensure a paid seat covers `subject` in `organisation_id`,
/// mapping every refusal code into a plain sentence.
pub async fn request_seat_for_member(
    org_client: &OrganisationsClient,
    organisation_id: Uuid,
    subject: &str,
) -> SeatOutcomeSummary {
    match org_client.add_organisation_seat(organisation_id, subject).await {
        Ok(AddSeatOutcome::Added {
            seat_count,
            seats_used,
            max_seats,
        }) => SeatOutcomeSummary::Added {
            added: true,
            seat_count,
            seats_used,
            max_seats,
        },
        Ok(AddSeatOutcome::AlreadyCovered {
            seat_count,
            seats_used,
            max_seats,
        }) => SeatOutcomeSummary::Covered {
            added: false,
            seat_count,
            seats_used,
            max_seats,
        },
        Ok(AddSeatOutcome::Refused { error, .. }) => {
            let (code, message) = seat_refusal(error.as_deref());
            SeatOutcomeSummary::Refused {
                added: false,
                code,
                message,
            }
        }
        Err(err) => {
            tracing::warn!(
                organisation_id = %organisation_id,
                error = %err,
                "failed to request paid seat from suite"
            );
            SeatOutcomeSummary::Unavailable {
                added: false,
                code: "seat_service_unavailable",
                message: "The billing service could not be reached right now. Ask an owner to check seats on the Billing page.",
            }
        }
    }
}

// ── Invitation acceptance routes ─────────────────────────────────────────────

#[derive(Deserialize)]
pub struct InvitationAcceptQuery {
    pub company_id: Option<Uuid>,
    pub organisation_id: Option<Uuid>,
}

#[derive(Deserialize)]
pub struct InvitationAcceptQueryWithId {
    pub invitation_id: Option<Uuid>,
    pub company_id: Option<Uuid>,
    pub organisation_id: Option<Uuid>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct InvitationAcceptBody {
    pub company_id: Option<Uuid>,
    pub organisation_id: Option<Uuid>,
}

#[derive(Serialize)]
struct ClaimedGrantItem {
    company_id: Uuid,
    organisation_id: Uuid,
    invitation_id: Uuid,
    grant: access::GrantRecord,
    seat: SeatOutcomeSummary,
}

fn no_store_no_referrer(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    resp
}

/// Resolves an authenticated person for a browser `GET` invitation route.
/// Returns `Ok(Some(person_id))` when signed in, `Ok(None)` when unauthenticated,
/// or `Err(Response)` if an agent key or error was encountered.
async fn resolve_browser_person(state: &AppState, headers: &HeaderMap) -> Result<Option<Uuid>, Response> {
    if headers.contains_key(axum::http::header::AUTHORIZATION) {
        return Err(no_store_no_referrer(error_response(&CommandError::Forbidden(
            "only a person can accept an invitation".into(),
        ))));
    }
    if let Some(ref webauth) = state.webauth
        && let Some(session) = webauth.current(headers).await
    {
        let now = (state.clock)();
        return match auth::resolve_identity(&state.store, &session.identity, now).await {
            Ok(resolved) => Ok(Some(resolved.person.id)),
            Err(err) => Err(no_store_no_referrer(error_response(&CommandError::Internal(err)))),
        };
    }
    if state.dev_auth
        && let Some(id) = headers
            .get("x-dev-person")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| Uuid::parse_str(v).ok())
    {
        return Ok(Some(id));
    }
    Ok(None)
}

/// Browser landing route: `GET /invitations/{invitation_id}`.
///
/// If the browser is not signed in and `webauth` is configured, starts OIDC
/// sign-in returning to this exact URL so the pending grant is claimed once
/// the person's identity and verified email are established.
pub async fn handle_invitation_link(
    State(state): State<AppState>,
    Path(invitation_id): Path<Uuid>,
    Query(q): Query<InvitationAcceptQuery>,
    headers: HeaderMap,
) -> Response {
    if !state.is_hosted() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let person_id = match resolve_browser_person(&state, &headers).await {
        Ok(Some(pid)) => pid,
        Ok(None) => {
            if let Some(ref webauth) = state.webauth {
                let mut return_path = format!("/invitations/{invitation_id}");
                let mut sep = '?';
                if let Some(cid) = q.company_id {
                    return_path.push_str(&format!("{sep}company_id={cid}"));
                    sep = '&';
                }
                if let Some(oid) = q.organisation_id {
                    return_path.push_str(&format!("{sep}organisation_id={oid}"));
                }
                return no_store_no_referrer(webauth.begin_login(&headers, &return_path, "invitation", false));
            }
            return no_store_no_referrer(error_response(&CommandError::Forbidden(
                "sign in to accept this invitation".into(),
            )));
        }
        Err(resp) => return resp,
    };
    no_store_no_referrer(claim_invitation(&state, person_id, invitation_id, q.company_id, q.organisation_id).await)
}

/// Browser landing route: `GET /invitations/accept?invitation_id=<uuid>[&company_id=<uuid>]`.
pub async fn handle_invitation_accept_query(
    State(state): State<AppState>,
    Query(q): Query<InvitationAcceptQueryWithId>,
    headers: HeaderMap,
) -> Response {
    if !state.is_hosted() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(invitation_id) = q.invitation_id else {
        return no_store_no_referrer(error_response(&CommandError::Invalid(
            "invitation_id query parameter is required".into(),
        )));
    };
    let person_id = match resolve_browser_person(&state, &headers).await {
        Ok(Some(pid)) => pid,
        Ok(None) => {
            if let Some(ref webauth) = state.webauth {
                let mut return_path = format!("/invitations/accept?invitation_id={invitation_id}");
                if let Some(cid) = q.company_id {
                    return_path.push_str(&format!("&company_id={cid}"));
                }
                if let Some(oid) = q.organisation_id {
                    return_path.push_str(&format!("&organisation_id={oid}"));
                }
                return no_store_no_referrer(webauth.begin_login(&headers, &return_path, "invitation", false));
            }
            return no_store_no_referrer(error_response(&CommandError::Forbidden(
                "sign in to accept this invitation".into(),
            )));
        }
        Err(resp) => return resp,
    };
    no_store_no_referrer(claim_invitation(&state, person_id, invitation_id, q.company_id, q.organisation_id).await)
}

/// Authenticated API route: `POST /api/invitations/{invitation_id}/accept`.
pub async fn handle_invitation_accept_post(
    State(state): State<AppState>,
    actor: auth::Authenticated,
    Path(invitation_id): Path<Uuid>,
    body: Bytes,
) -> Response {
    if !state.is_hosted() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Actor::Person { person_id } = actor.0 else {
        return no_store_no_referrer(error_response(&CommandError::Forbidden(
            "only a person can accept an invitation".into(),
        )));
    };
    let parsed: InvitationAcceptBody = if body.is_empty() {
        InvitationAcceptBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(err) => {
                return no_store_no_referrer(error_response(&CommandError::Invalid(err.to_string())));
            }
        }
    };
    no_store_no_referrer(
        claim_invitation(
            &state,
            person_id,
            invitation_id,
            parsed.company_id,
            parsed.organisation_id,
        )
        .await,
    )
}

fn claim_error_response(err: PendingGrantClaimError) -> Response {
    let status = match err {
        PendingGrantClaimError::AlreadyAccepted => StatusCode::CONFLICT,
        PendingGrantClaimError::Expired => StatusCode::UNPROCESSABLE_ENTITY,
        PendingGrantClaimError::InvitationMismatch => StatusCode::NOT_FOUND,
        PendingGrantClaimError::OrganisationMismatch
        | PendingGrantClaimError::NotOrganisationMember
        | PendingGrantClaimError::EmailMismatch => StatusCode::FORBIDDEN,
    };
    (
        status,
        Json(json!({ "error": { "code": err.code(), "message": err.to_string() } })),
    )
        .into_response()
}

/// Verifies suite membership, invitation id, verified email, and organisation,
/// converts matching pending grant(s) into real company grant(s), and requests
/// a paid seat from the suite.
pub async fn claim_invitation(
    state: &AppState,
    person_id: Uuid,
    invitation_id: Uuid,
    expected_company_id: Option<Uuid>,
    expected_organisation_id: Option<Uuid>,
) -> Response {
    let Some(org_client) = state.organisations.as_ref() else {
        return error_response(&CommandError::OrganisationsUnavailable);
    };
    let now = (state.clock)();

    // 1. Load signed-in person (verified OIDC subject and email).
    let mut tx = match state.store.begin_unscoped().await {
        Ok(tx) => tx,
        Err(e) => return error_response(&e.into()),
    };
    let person = match access::get_person(&mut tx, person_id).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            tx.rollback().await.ok();
            return error_response(&CommandError::Forbidden("person not found".into()));
        }
        Err(e) => {
            tx.rollback().await.ok();
            return error_response(&e.into());
        }
    };

    // 2. Find candidate company(ies) to inspect for `invitation_id`.
    let candidate_companies: Vec<access::Company> = if let Some(cid) = expected_company_id {
        let found = match access::get_company(&mut tx, cid).await {
            Ok(c) => c,
            Err(e) => {
                tx.rollback().await.ok();
                return error_response(&e.into());
            }
        };
        tx.rollback().await.ok();
        match found {
            Some(c) => vec![c],
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "error": {
                            "code": "invitation_not_found",
                            "message": "No pending invitation matches that invitation id."
                        }
                    })),
                )
                    .into_response();
            }
        }
    } else {
        tx.rollback().await.ok();
        let enabled_orgs = match org_client.list_organisations(&person.subject, now).await {
            Ok(list) => list,
            Err(err) => {
                tracing::error!(error = %err, "failed to list suite organisations while claiming invitation");
                return error_response(&CommandError::OrganisationsUnavailable);
            }
        };
        let mut org_ids: Vec<Uuid> = enabled_orgs
            .into_iter()
            .filter(|m| m.app_enabled)
            .map(|m| m.organisation_id)
            .collect();
        if let Some(exp_org) = expected_organisation_id
            && !org_ids.contains(&exp_org)
        {
            org_ids.push(exp_org);
        }
        if org_ids.is_empty() {
            return claim_error_response(PendingGrantClaimError::NotOrganisationMember);
        }
        let mut tx = match state.store.begin_unscoped().await {
            Ok(tx) => tx,
            Err(e) => return error_response(&e.into()),
        };
        let mut companies = Vec::new();
        for oid in org_ids {
            match access::companies_in_organisation(&mut tx, oid).await {
                Ok(mut list) => companies.append(&mut list),
                Err(e) => {
                    tx.rollback().await.ok();
                    return error_response(&e.into());
                }
            }
        }
        tx.rollback().await.ok();
        companies
    };

    // 3. Locate pending grants matching `invitation_id` under company RLS.
    let mut matches: Vec<(access::Company, store_membership::PendingGrant)> = Vec::new();
    for company in candidate_companies {
        let mut tx = match state.store.begin(company.id).await {
            Ok(tx) => tx,
            Err(e) => return error_response(&e.into()),
        };
        let found = match store_membership::get_pending_grant_by_invitation(&mut tx, company.id, invitation_id).await {
            Ok(p) => p,
            Err(e) => {
                tx.rollback().await.ok();
                return error_response(&e.into());
            }
        };
        tx.rollback().await.ok();
        if let Some(pending) = found {
            matches.push((company, pending));
        }
    }

    if matches.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": {
                    "code": "invitation_not_found",
                    "message": "No pending invitation matches that invitation id."
                }
            })),
        )
            .into_response();
    }

    // 4. Confirm live membership with the suite for every matched organisation
    //    (fresh check, bypassing cached membership) and verify all invariants.
    let mut confirmed_orgs: HashSet<Uuid> = HashSet::new();
    let mut checked_orgs: HashSet<Uuid> = HashSet::new();
    for (company, pending) in &matches {
        if checked_orgs.insert(pending.organisation_id) {
            org_client.invalidate_member(&person.subject, pending.organisation_id);
            match org_client
                .membership(&person.subject, pending.organisation_id, now)
                .await
            {
                Ok(Some(m)) if m.app_enabled => {
                    confirmed_orgs.insert(pending.organisation_id);
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        organisation_id = %pending.organisation_id,
                        "failed to confirm suite membership while claiming invitation"
                    );
                    return error_response(&CommandError::OrganisationsUnavailable);
                }
            }
        }

        let check = PendingGrantClaimCheck {
            pending_invitation_id: pending.invitation_id,
            pending_email: &pending.email,
            pending_organisation_id: pending.organisation_id,
            pending_expires_at: pending.expires_at,
            pending_accepted_at: pending.accepted_at,
            company_organisation_id: company.organisation_id,
            requested_invitation_id: invitation_id,
            expected_organisation_id,
            verified_email: &person.email,
            is_confirmed_org_member: confirmed_orgs.contains(&pending.organisation_id),
            now,
        };
        if let Err(err) = check_pending_grant_claim(&check) {
            return claim_error_response(err);
        }
    }

    // 5. Convert each pending grant into a real company grant and request a seat
    //    once per organisation.
    let mut claimed: Vec<ClaimedGrantItem> = Vec::new();
    let mut seat_by_org: std::collections::HashMap<Uuid, SeatOutcomeSummary> = std::collections::HashMap::new();

    for (company, _) in matches {
        let mut tx = match state.store.begin(company.id).await {
            Ok(tx) => tx,
            Err(e) => return error_response(&e.into()),
        };
        if let Err(e) = access::lock_company(&mut tx, company.id).await {
            tx.rollback().await.ok();
            return error_response(&e.into());
        }
        let pending = match store_membership::lock_pending_grant_by_invitation(&mut tx, company.id, invitation_id).await
        {
            Ok(Some(p)) => p,
            Ok(None) => {
                tx.rollback().await.ok();
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "error": {
                            "code": "invitation_not_found",
                            "message": "No pending invitation matches that invitation id."
                        }
                    })),
                )
                    .into_response();
            }
            Err(e) => {
                tx.rollback().await.ok();
                return error_response(&e.into());
            }
        };

        let recheck = PendingGrantClaimCheck {
            pending_invitation_id: pending.invitation_id,
            pending_email: &pending.email,
            pending_organisation_id: pending.organisation_id,
            pending_expires_at: pending.expires_at,
            pending_accepted_at: pending.accepted_at,
            company_organisation_id: company.organisation_id,
            requested_invitation_id: invitation_id,
            expected_organisation_id,
            verified_email: &person.email,
            is_confirmed_org_member: confirmed_orgs.contains(&pending.organisation_id),
            now,
        };
        if let Err(err) = check_pending_grant_claim(&recheck) {
            tx.rollback().await.ok();
            return claim_error_response(err);
        }

        if let Err(e) = access::set_grant(&mut tx, company.id, person_id, pending.role, now).await {
            tx.rollback().await.ok();
            return error_response(&e.into());
        }
        if let Err(e) = store_membership::mark_pending_grant_accepted(&mut tx, pending.id, person_id, now).await {
            tx.rollback().await.ok();
            return error_response(&e.into());
        }
        let grant = match access::get_grant(&mut tx, company.id, person_id).await {
            Ok(Some(g)) => g,
            Ok(None) => {
                tx.rollback().await.ok();
                return error_response(&CommandError::NotFound("grant"));
            }
            Err(e) => {
                tx.rollback().await.ok();
                return error_response(&e.into());
            }
        };
        if let Err(e) = events::append(
            &mut tx,
            NewEvent {
                company_id: company.id,
                kind: "grant.invitation_accepted",
                entity_id: Some(person_id),
                actor_kind: ActorKind::Person,
                actor_id: Some(person_id),
                command: None,
                mutation_decision_id: None,
                run_id: None,
                payload: &json!({
                    "person_id": person_id,
                    "invitation_id": invitation_id,
                    "organisation_id": pending.organisation_id,
                    "email": pending.email,
                    "role": pending.role.as_str(),
                }),
                at: now,
            },
        )
        .await
        {
            tx.rollback().await.ok();
            return error_response(&e.into());
        }
        if let Err(e) = tx.commit().await {
            return error_response(&CommandError::from(e));
        }

        let seat = if let Some(existing) = seat_by_org.get(&pending.organisation_id) {
            existing.clone()
        } else {
            let outcome = request_seat_for_member(org_client, pending.organisation_id, &person.subject).await;
            seat_by_org.insert(pending.organisation_id, outcome.clone());
            outcome
        };

        if let SeatOutcomeSummary::Refused { code, message, .. } = &seat
            && let Ok(mut event_tx) = state.store.begin(company.id).await
        {
            let _ = events::append(
                &mut event_tx,
                NewEvent {
                    company_id: company.id,
                    kind: "grant.seat_refused",
                    entity_id: Some(person_id),
                    actor_kind: ActorKind::System,
                    actor_id: None,
                    command: None,
                    mutation_decision_id: None,
                    run_id: None,
                    payload: &json!({
                        "person_id": person_id,
                        "subject": person.subject,
                        "organisation_id": pending.organisation_id,
                        "invitation_id": invitation_id,
                        "code": code,
                        "message": message,
                    }),
                    at: now,
                },
            )
            .await;
            let _ = event_tx.commit().await;
        }

        claimed.push(ClaimedGrantItem {
            company_id: company.id,
            organisation_id: pending.organisation_id,
            invitation_id,
            grant,
            seat,
        });
    }

    let first = &claimed[0];
    let body: Value = json!({
        "company_id": first.company_id,
        "organisation_id": first.organisation_id,
        "invitation_id": first.invitation_id,
        "grant": first.grant,
        "seat": first.seat,
        "grants": claimed,
    });
    (StatusCode::OK, Json(body)).into_response()
}
