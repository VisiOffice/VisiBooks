//! Command handlers for:
//! - `digest.send_weekly_health` (weekly health digest for one company, #111/#126)
//! - `digest.send_daily` (daily/weekly books digest across a user's companies, #126)
//! - `digest.apply_reply_action` (person-permissioned booking/ignoring for a digest line, #126)
//! - `digest_reply.receive` (system command wrapper around `digest_reply::receive`, #126)

use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Duration;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::digest::{
    DailyDigestEmailInput, DailyDigestLimits, build_daily_digest, build_daily_digest_email, compute_digest_window,
    frequency_due_on, rule_pattern,
};
use visibooks_domain::ledger::EntrySource;
use visibooks_domain::mail::{OutboxStatus, daily_email_cap_for_plan, validate_email_address};
use visibooks_domain::notification::DigestFrequency;
use visibooks_domain::permissions::{Permission, role_allows};
use visibooks_domain::rule::{AmountMatch, RuleAction, RuleDefinition};
use visibooks_domain::settings::format_inbox_address;
use visibooks_store::events::ActorKind;
use visibooks_store::rules::{ListRulesFilter, NewRuleVersion};
use visibooks_store::{
    access, accounts, bank_transactions, digests as store_digests, mail as mail_store, notifications as store_notif,
    rules, settings,
};

use super::bank_transaction::{self as bank_txn_cmd, Categorization, CategorizationLineage, CategorizationTarget};
use super::{CommandError, Cx, exceptions as exc_cmd, parse, rule as rule_cmd};
use crate::Actor;
use crate::digest_reply::{self, DigestReplyBody, DigestReplyEnvelope, DigestReplyError};
use crate::mailer::OutboundEmail;
use crate::outbox::{DeliveryActor, deliver_outbox_row, filter_suppressed_recipients};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "digest.send_weekly_health" => send_weekly_health(cx, parse(input)?).await,
        "digest.send_daily" => send_daily(cx, parse(input)?).await,
        "digest.apply_reply_action" => apply_reply_action(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

pub async fn run_reply(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "digest_reply.receive" => receive_reply_command(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

// ── digest.send_weekly_health ────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendWeeklyHealthInput {
    skip_if_sent_within_days: Option<i64>,
}

async fn send_weekly_health(cx: &mut Cx<'_>, input: SendWeeklyHealthInput) -> Result<Value, CommandError> {
    if let Some(days) = input.skip_if_sent_within_days
        && !(1..=30).contains(&days)
    {
        return Err(CommandError::Invalid(
            "skip_if_sent_within_days must be between 1 and 30".into(),
        ));
    }

    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;

    let has_accounts = store_digests::company_has_accounts(&mut cx.tx).await?;
    if !has_accounts {
        cx.emit(
            "digest.weekly_health_skipped",
            Some(cx.company_id),
            json!({ "reason": "no_accounts" }),
        )
        .await?;
        return Ok(json!({
            "sent": false,
            "skip_reason": "no_accounts",
            "queued_count": 0,
            "skipped_count": 0,
            "rate_limited_count": 0,
        }));
    }

    if let Some(days) = input.skip_if_sent_within_days {
        let cutoff = cx.now - Duration::days(days);
        if store_digests::has_weekly_health_delivery_since(&mut cx.tx, cutoff).await? {
            cx.emit(
                "digest.weekly_health_skipped",
                Some(cx.company_id),
                json!({ "reason": "already_sent_recently", "within_days": days }),
            )
            .await?;
            return Ok(json!({
                "sent": false,
                "skip_reason": "already_sent_recently",
                "queued_count": 0,
                "skipped_count": 0,
                "rate_limited_count": 0,
            }));
        }
    }

    let payload =
        exc_cmd::build_weekly_health_digest_for_company(&mut cx.tx, cx.company_id, &company.name, cx.now).await?;
    let outcome =
        crate::notifications::enqueue_weekly_health_digest_in_tx(cx, &company.base_currency, &payload).await?;

    cx.emit(
        "digest.weekly_health_processed",
        Some(cx.company_id),
        json!({
            "health_score": payload.health_score,
            "direction": payload.direction,
            "subject_line": payload.subject_line,
            "queued_count": outcome.queued_count,
            "skipped_count": outcome.skipped_count,
            "rate_limited_count": outcome.rate_limited_count,
        }),
    )
    .await?;

    Ok(json!({
        "sent": outcome.queued_count > 0,
        "queued_count": outcome.queued_count,
        "skipped_count": outcome.skipped_count,
        "rate_limited_count": outcome.rate_limited_count,
        "digest": payload,
    }))
}

// ── digest.send_daily ────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendDailyInput {
    person_id: Option<Uuid>,
    #[serde(default)]
    ignore_schedule: bool,
}

fn generate_reply_token() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("random bytes");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Core daily/weekly digest generation and delivery for one person across every
/// company they can view. Used by both `digest.send_daily` and
/// [`crate::daily_digest_worker::send_daily_digests_all_users`].
pub async fn send_daily_for_person(
    state: &crate::AppState,
    person_id: Uuid,
    ignore_schedule: bool,
    limits: DailyDigestLimits,
) -> anyhow::Result<Value> {
    let now = (state.clock)();

    // 1. Load person & all companies they have a View-allowing grant on.
    let mut tx = state.store.begin_unscoped().await?;
    let Some(person) = access::get_person(&mut tx, person_id).await? else {
        tx.rollback().await.ok();
        return Ok(json!({ "sent": false, "skip_reason": "person_not_found" }));
    };
    let granted_companies = access::companies_for(&mut tx, person_id).await?;
    let last_sent = store_digests::last_sent_digest_for_person(&mut tx, person_id).await?;
    tx.rollback().await.ok();

    let Ok(valid_email) = validate_email_address(&person.email) else {
        return Ok(json!({ "sent": false, "skip_reason": "invalid_email" }));
    };

    // Check global suppression list before building/sending.
    let mut sup_tx = state.store.begin_unscoped().await?;
    let suppressed = mail_store::suppressed_addresses(&mut sup_tx, std::slice::from_ref(&valid_email)).await?;
    sup_tx.rollback().await.ok();
    if !suppressed.is_empty() {
        return Ok(json!({ "sent": false, "skip_reason": "recipient_suppressed" }));
    }

    // 2. Inspect each viewable company's settings and person's notification_settings.
    let mut effective_frequency = DigestFrequency::Off;
    let mut eligible_companies = Vec::new();
    for (company, _grant_role) in granted_companies {
        // Resolve the EFFECTIVE role through the shared resolver (hosted mode
        // and suite organisations can remove access a stale grant row still
        // shows), never the raw grant: the digest carries bank memos.
        let role = super::access_control::resolve_person_role_with_store(
            &state.store,
            state.organisations.as_ref(),
            state.is_hosted(),
            company.id,
            person_id,
            now,
        )
        .await
        .map_err(|e| anyhow::anyhow!("resolving digest access for company {}: {e}", company.id))?;
        if !role.is_some_and(|r| role_allows(r, Permission::Read)) {
            continue;
        }
        let mut ctx = state.store.begin(company.id).await?;
        let comp_settings = settings::get_or_default(&mut ctx, company.id).await?;
        let notif_settings = store_notif::get_settings(&mut ctx, person_id).await?;
        ctx.rollback().await.ok();

        let email_enabled = notif_settings.as_ref().map(|s| s.email_enabled).unwrap_or(true);
        let freq = notif_settings
            .as_ref()
            .map(|s| s.digest_frequency)
            .unwrap_or(DigestFrequency::Off);

        if email_enabled {
            match (effective_frequency, freq) {
                (_, DigestFrequency::Daily) => effective_frequency = DigestFrequency::Daily,
                (DigestFrequency::Off, DigestFrequency::Weekly) => effective_frequency = DigestFrequency::Weekly,
                _ => {}
            }
        }

        if comp_settings.books_kept_elsewhere || !email_enabled {
            continue;
        }
        eligible_companies.push((company, comp_settings.ledger_start_date));
    }

    if effective_frequency == DigestFrequency::Off {
        return Ok(json!({ "sent": false, "skip_reason": "digest_off_or_email_disabled" }));
    }
    if !ignore_schedule && !frequency_due_on(effective_frequency, now) {
        return Ok(json!({ "sent": false, "skip_reason": "not_scheduled_today" }));
    }

    let Some((covers_from, covers_to)) =
        compute_digest_window(effective_frequency, last_sent.as_ref().map(|d| d.covers_to), now)
    else {
        return Ok(json!({ "sent": false, "skip_reason": "already_covered_within_hour" }));
    };

    if eligible_companies.is_empty() {
        return Ok(json!({ "sent": false, "skip_reason": "no_eligible_companies" }));
    }

    // 3. Load company-scoped inputs one company at a time under forced RLS.
    let mut company_inputs = Vec::with_capacity(eligible_companies.len());
    for (company, ledger_start_date) in &eligible_companies {
        let mut ctx = state.store.begin(company.id).await?;
        let data = store_digests::load_digest_company_input(
            &mut ctx,
            company.id,
            company.name.clone(),
            *ledger_start_date,
            covers_from,
            covers_to,
        )
        .await?;
        ctx.rollback().await.ok();
        company_inputs.push(data);
    }

    let cfg = state.mailer.config();
    let today = now.date_naive();
    let payload = build_daily_digest(&company_inputs, covers_from, covers_to, today, &cfg.app_origin, limits);
    if payload.is_empty() {
        return Ok(json!({
            "sent": false,
            "skip_reason": "nothing_to_report",
            "covers_from": covers_from,
            "covers_to": covers_to,
        }));
    }

    // Anchor outbox company = first company that contributed content, or first eligible company.
    let outbox_company_id = payload
        .questions
        .first()
        .map(|q| q.company_id)
        .or_else(|| payload.accounts_to_fix.first().map(|a| a.company_id))
        .or_else(|| payload.companies.first().map(|c| c.company_id))
        .unwrap_or(eligible_companies[0].0.id);

    // 4. Create digest_emails record with separate signed settings token and random reply token.
    let digest_id = store_digests::new_digest_id();
    let settings_token = state.digest_settings_key.issue(digest_id, person_id, now);
    let reply_token = generate_reply_token();
    let settings_token_hash = store_digests::hash_digest_token(&settings_token);
    let reply_token_hash = store_digests::hash_digest_token(&reply_token);
    let stored_items = payload.stored_items();

    let mut dtx = state.store.begin_unscoped().await?;
    let digest_row = store_digests::insert_digest_email(
        &mut dtx,
        store_digests::NewDigestEmail {
            id: digest_id,
            person_id,
            outbox_company_id,
            frequency: effective_frequency,
            covers_from,
            covers_to,
            items: &stored_items,
            transaction_count: payload.transaction_count as i32,
            question_count: payload.question_count as i32,
            settings_token_hash: &settings_token_hash,
            reply_token_hash: &reply_token_hash,
        },
        now,
    )
    .await?;
    dtx.commit().await?;

    // 5. Render email & enqueue into email_outbox under outbox_company_id.
    let public_origin = state
        .public_origin
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&cfg.public_origin);
    let settings_url = state.digest_settings_key.settings_url(public_origin, &settings_token);
    let reply_to = format_inbox_address(&reply_token, &state.inbox_domain);

    let rendered = build_daily_digest_email(&DailyDigestEmailInput {
        from_email: &cfg.from_email,
        recipient_email: &valid_email,
        reply_to: &reply_to,
        frequency: effective_frequency,
        books_url: &cfg.app_origin,
        settings_url: &settings_url,
        today,
        digest: &payload,
    });

    let mut otx = state.store.begin(outbox_company_id).await?;
    let filtered = filter_suppressed_recipients(&mut otx, &rendered.to, &[], &[]).await?;
    if filtered.to.is_empty() {
        otx.rollback().await.ok();
        return Ok(json!({ "sent": false, "skip_reason": "recipient_suppressed" }));
    }

    let sent_date = now.date_naive();
    let cap = daily_email_cap_for_plan(None);
    let cap_attempt = mail_store::try_consume_daily_cap(&mut otx, outbox_company_id, sent_date, cap, now).await?;
    if matches!(cap_attempt, mail_store::CapAttempt::Exceeded { .. }) {
        mail_store::record_outbox(
            &mut otx,
            outbox_company_id,
            mail_store::NewOutboxEntry {
                kind: rendered.kind,
                recipients: &filtered.to,
                from_address: &rendered.from,
                subject: &rendered.subject,
                related_record_type: Some("digest_email"),
                related_record_id: Some(digest_row.id),
                status: OutboxStatus::SkippedDailyCap,
                error: Some("daily email limit reached"),
                provider_message_id: None,
                sent_at: None,
            },
            now,
        )
        .await?;
        otx.commit().await?;
        return Ok(json!({ "sent": false, "skip_reason": "rate_limited" }));
    }

    let outbound = OutboundEmail {
        kind: rendered.kind,
        from: rendered.from,
        to: filtered.to,
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: rendered.reply_to,
        subject: rendered.subject,
        text_body: rendered.text_body,
        html_body: rendered.html_body,
        headers: BTreeMap::new(),
        attachments: Vec::new(),
    };
    let outbox_payload = serde_json::to_value(&outbound)?;
    let outbox_row = mail_store::enqueue_outbox(
        &mut otx,
        outbox_company_id,
        mail_store::QueuedOutboxEntry {
            kind: outbound.kind,
            recipients: &outbound.to,
            from_address: &outbound.from,
            subject: &outbound.subject,
            related_record_type: Some("digest_email"),
            related_record_id: Some(digest_row.id),
            payload: &outbox_payload,
            sent_date: Some(sent_date),
            auto_send: true,
            attach_pdf: false,
            max_attempts: None,
        },
        now,
    )
    .await?;
    otx.commit().await?;

    let delivery = deliver_outbox_row(state, outbox_company_id, outbox_row.id, now, &DeliveryActor::system()).await?;
    let delivered_ok = matches!(
        delivery,
        crate::outbox::OutboxDeliveryOutcome::Sent { .. } | crate::outbox::OutboxDeliveryOutcome::QueuedRetry { .. }
    );
    if delivered_ok {
        let mut stx = state.store.begin_unscoped().await?;
        store_digests::mark_digest_sent(&mut stx, person_id, digest_row.id, now).await?;
        stx.commit().await?;
    }

    Ok(json!({
        "sent": delivered_ok,
        "digest_email_id": digest_row.id,
        "outbox_id": outbox_row.id,
        "settings_token": settings_token,
        "reply_token": reply_token,
        "reply_address": reply_to,
        "settings_url": settings_url,
        "frequency": effective_frequency,
        "digest": payload,
    }))
}

async fn send_daily(cx: &mut Cx<'_>, input: SendDailyInput) -> Result<Value, CommandError> {
    let target_person_id = match *cx.actor {
        Actor::System => input
            .person_id
            .ok_or_else(|| CommandError::Invalid("person_id is required when running as system".into()))?,
        Actor::Person { person_id } => {
            if let Some(requested) = input.person_id
                && requested != person_id
            {
                return Err(CommandError::Forbidden(
                    "you can only send a daily digest for yourself".into(),
                ));
            }
            person_id
        }
        Actor::Agent { .. } => return Err(CommandError::PersonOnly("digest.send_daily")),
    };

    if cx.preview {
        cx.emit(
            "digest.daily_previewed",
            Some(target_person_id),
            json!({ "person_id": target_person_id }),
        )
        .await?;
        return Ok(json!({ "person_id": target_person_id, "sent": false }));
    }

    let result = send_daily_for_person(
        cx.state,
        target_person_id,
        input.ignore_schedule,
        DailyDigestLimits::default(),
    )
    .await
    .map_err(CommandError::Internal)?;

    cx.emit(
        "digest.daily_processed",
        result["digest_email_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .or(Some(target_person_id)),
        json!({
            "person_id": target_person_id,
            "sent": result["sent"],
            "skip_reason": result.get("skip_reason"),
            "digest_email_id": result.get("digest_email_id"),
        }),
    )
    .await?;

    Ok(result)
}

// ── digest.apply_reply_action ────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyReplyActionInput {
    action: String,
    transaction_ids: Vec<Uuid>,
    account_id: Option<Uuid>,
    #[serde(default)]
    always: bool,
    digest_email_id: Option<Uuid>,
}

pub(crate) async fn run_apply_reply_action(cx: &mut Cx<'_>, input: Value) -> Result<Value, CommandError> {
    apply_reply_action(cx, parse(input)?).await
}

async fn apply_reply_action(cx: &mut Cx<'_>, input: ApplyReplyActionInput) -> Result<Value, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("digest.apply_reply_action"));
    };
    if input.transaction_ids.is_empty() {
        return Err(CommandError::Invalid("transaction_ids must not be empty".into()));
    }

    match input.action.as_str() {
        "book" => {
            let account_id = input
                .account_id
                .ok_or_else(|| CommandError::Invalid("account_id is required when action is 'book'".into()))?;
            let acct = accounts::get_by_id(&mut cx.tx, account_id)
                .await?
                .ok_or_else(|| CommandError::refused("unknown_account", "that account isn't in this company"))?;
            if !acct.active {
                return Err(CommandError::refused("account_inactive", "that account is inactive"));
            }

            let mut applied_ids = Vec::new();
            let mut error_codes: Vec<&'static str> = Vec::new();
            let mut rule_id: Option<Uuid> = None;

            for &txn_id in &input.transaction_ids {
                let want_rule = input.always && rule_id.is_none();
                let acct_name = acct.name.clone();
                let digest_id = input.digest_email_id;
                let res = cx
                    .in_savepoint("digest_reply_book", move |cx| {
                        Box::pin(async move {
                            let row = bank_transactions::get_for_update(&mut cx.tx, txn_id)
                                .await?
                                .ok_or(CommandError::NotFound("bank_transaction"))?;
                            if row.status != TransactionStatus::Pending || row.journal_entry_id.is_some() {
                                return Err(CommandError::refused("already_answered", "already booked"));
                            }
                            let outcome = bank_txn_cmd::categorize_row(
                                cx,
                                &row,
                                Categorization {
                                    target: CategorizationTarget::Single { account_id },
                                    period_id: None,
                                    memo: row.description.clone(),
                                    contact_id: row.contact_id,
                                    segments: Vec::new(),
                                    source: EntrySource::Manual,
                                    learn_merchant_memory: true,
                                },
                                CategorizationLineage {
                                    actor_kind: Some(ActorKind::Person),
                                    actor_id: Some(person_id),
                                    evidence: json!({
                                        "source": "digest_reply",
                                        "digest_email_id": digest_id,
                                    }),
                                    ..Default::default()
                                },
                            )
                            .await?;

                            let saved_rule = if want_rule {
                                remember_reply_rule(
                                    cx,
                                    person_id,
                                    row.description.as_deref().unwrap_or(""),
                                    account_id,
                                    &acct_name,
                                    digest_id,
                                )
                                .await?
                            } else {
                                None
                            };

                            Ok((outcome.transaction.id, saved_rule))
                        })
                    })
                    .await;

                match res {
                    Ok((tid, saved_rule)) => {
                        applied_ids.push(tid);
                        if rule_id.is_none() {
                            rule_id = saved_rule;
                        }
                    }
                    Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
                    Err(err) => error_codes.push(err.code()),
                }
            }

            cx.emit(
                "digest_reply.action_applied",
                input.digest_email_id.or_else(|| applied_ids.first().copied()),
                json!({
                    "action": "book",
                    "account_id": account_id,
                    "applied_count": applied_ids.len(),
                    "error_codes": error_codes,
                    "rule_id": rule_id,
                }),
            )
            .await?;

            Ok(json!({
                "applied_count": applied_ids.len(),
                "applied_ids": applied_ids,
                "error_codes": error_codes,
                "rule_saved": rule_id.is_some(),
                "rule_id": rule_id,
            }))
        }
        "ignore" => {
            let mut applied_ids = Vec::new();
            let mut error_codes: Vec<&'static str> = Vec::new();

            for &txn_id in &input.transaction_ids {
                let res = cx
                    .in_savepoint("digest_reply_ignore", move |cx| {
                        Box::pin(async move {
                            let row = bank_transactions::get_for_update(&mut cx.tx, txn_id)
                                .await?
                                .ok_or(CommandError::NotFound("bank_transaction"))?;
                            if row.status != TransactionStatus::Pending || row.journal_entry_id.is_some() {
                                return Err(CommandError::refused("already_answered", "already handled"));
                            }
                            let updated = bank_txn_cmd::ignore_one(cx, row.id).await?;
                            Ok(updated.id)
                        })
                    })
                    .await;

                match res {
                    Ok(tid) => applied_ids.push(tid),
                    Err(CommandError::Internal(err)) => return Err(CommandError::Internal(err)),
                    Err(err) => error_codes.push(err.code()),
                }
            }

            cx.emit(
                "digest_reply.action_applied",
                input.digest_email_id.or_else(|| applied_ids.first().copied()),
                json!({
                    "action": "ignore",
                    "applied_count": applied_ids.len(),
                    "error_codes": error_codes,
                }),
            )
            .await?;

            Ok(json!({
                "applied_count": applied_ids.len(),
                "applied_ids": applied_ids,
                "error_codes": error_codes,
            }))
        }
        _ => Err(CommandError::refused(
            "unsupported_digest_reply_action",
            "digest replies can only book or ignore transactions",
        )),
    }
}

/// Creates or updates a categorization rule matching `rule_pattern(description)`
/// via `rule::create_rule_in_tx` / `rules::update` + `capture_rule_version`
/// (ported from `Books::AnswerQuestion#remember`).
async fn remember_reply_rule(
    cx: &mut Cx<'_>,
    person_id: Uuid,
    description: &str,
    account_id: Uuid,
    account_name: &str,
    digest_email_id: Option<Uuid>,
) -> Result<Option<Uuid>, CommandError> {
    let pattern = rule_pattern(description);
    if pattern.trim().is_empty() {
        return Ok(None);
    }

    let existing = rules::list(
        &mut cx.tx,
        &ListRulesFilter {
            active: None,
            auto_apply: None,
            rule_action: Some(RuleAction::Categorize),
            feed_account_id: None,
        },
    )
    .await?
    .into_iter()
    .find(|r| r.description_pattern.eq_ignore_ascii_case(&pattern));

    let rule_name = format!("{pattern} \u{2192} {account_name}");
    let evidence = json!({
        "source": "digest_reply",
        "digest_email_id": digest_email_id,
    });

    if let Some(prev) = existing {
        let def = RuleDefinition {
            name: rule_name,
            description_pattern: prev.description_pattern.clone(),
            rule_action: RuleAction::Categorize,
            amount_match: prev.amount_match,
            amount_value_cents: prev.amount_value_cents,
            amount_max_cents: prev.amount_max_cents,
            category_account_id: Some(account_id),
            feed_account_id: prev.feed_account_id,
            contact_id: prev.contact_id,
            segments: prev.segment_assignments(),
            active: true,
            auto_apply: true,
        };
        if def != prev.to_definition() {
            rules::update(&mut cx.tx, prev.id, &def, cx.now).await?;
            let snap = visibooks_domain::rule::build_rule_snapshot(&def);
            let captured = rules::capture_rule_version(
                &mut cx.tx,
                cx.company_id,
                NewRuleVersion {
                    rule_id: prev.id,
                    definition_sha256: &snap.definition_sha256,
                    snapshot: &snap.snapshot,
                    evidence: &evidence,
                    source: "digest_reply",
                    created_by: Some(person_id),
                },
                cx.now,
            )
            .await?;
            cx.emit(
                "rule.updated",
                Some(prev.id),
                json!({
                    "rule_id": prev.id,
                    "name": def.name,
                    "description_pattern": def.description_pattern,
                    "category_account_id": account_id,
                    "auto_apply": true,
                    "active": true,
                    "source": "digest_reply",
                    "rule_version_id": captured.version.id,
                    "rule_version": captured.version.version_number,
                }),
            )
            .await?;
        }
        Ok(Some(prev.id))
    } else {
        let def = RuleDefinition {
            name: rule_name,
            description_pattern: pattern,
            rule_action: RuleAction::Categorize,
            amount_match: AmountMatch::Any,
            amount_value_cents: None,
            amount_max_cents: None,
            category_account_id: Some(account_id),
            feed_account_id: None,
            contact_id: None,
            segments: Vec::new(),
            active: true,
            auto_apply: true,
        };
        let (created, _) = rule_cmd::create_rule_in_tx(cx, &def, "digest_reply", Some(person_id), &evidence).await?;
        Ok(Some(created.id))
    }
}

// ── digest_reply.receive (system command) ────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiveReplyInput {
    reply_token: String,
    envelope_from: String,
    header_from: Option<String>,
    sender_auth: Option<String>,
    subject: Option<String>,
    auto_submitted: Option<String>,
    text_body: Option<String>,
    html_body: Option<String>,
}

async fn receive_reply_command(cx: &mut Cx<'_>, input: ReceiveReplyInput) -> Result<Value, CommandError> {
    if !matches!(cx.actor, Actor::System) {
        return Err(CommandError::Forbidden(
            "digest_reply.receive is a system command".into(),
        ));
    }

    if cx.preview {
        cx.emit(
            "digest_reply.previewed",
            None,
            json!({ "envelope_from": input.envelope_from }),
        )
        .await?;
        return Ok(json!({ "status": "preview" }));
    }

    let envelope = DigestReplyEnvelope {
        reply_token: input.reply_token,
        envelope_from: input.envelope_from,
        header_from: input.header_from,
        sender_auth: input.sender_auth,
        subject: input.subject,
        auto_submitted: input.auto_submitted,
    };
    let body = DigestReplyBody {
        text_body: input.text_body,
        html_body: input.html_body,
    };

    let outcome = digest_reply::receive(cx.state, envelope, body)
        .await
        .map_err(|e| match e {
            DigestReplyError::NotFound => CommandError::NotFound("digest_email"),
            DigestReplyError::Internal(err) => CommandError::Internal(err),
        })?;

    cx.emit(
        "digest_reply.received",
        Some(outcome.digest_email_id),
        json!({
            "digest_email_id": outcome.digest_email_id,
            "status": outcome.status,
            "outcomes_count": outcome.outcomes.len(),
            "unclear_count": outcome.unclear.len(),
            "result_email_outbox_id": outcome.result_email_outbox_id,
        }),
    )
    .await?;

    serde_json::to_value(outcome).map_err(|e| CommandError::Internal(e.into()))
}
