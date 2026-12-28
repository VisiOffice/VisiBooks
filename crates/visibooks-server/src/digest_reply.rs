//! Inbound reply processing for daily/weekly books digest emails (issue #126).
//!
//! Public entry point called by the email ingest webhook (#100) and the
//! `digest_reply.receive` system command:
//! ```ignore
//! digest_reply::receive(cx, envelope, body).await
//! ```
//!
//! Security & ledger invariants:
//! - Accepted ONLY from the digest email's recipient (exact envelope sender, or
//!   matching `From:` header when DKIM or DMARC passed for the recipient's
//!   domain per trusted `sender_auth`). Refused replies are appended to
//!   `digest_emails.replies` with nothing sent back and nothing mutated.
//! - Runs a deterministic parser first (`"3 is merchant fees"`, `"3 merchant
//!   fees always"`, `"ignore 4"`, `"2, the guess is right"`), falling back to
//!   an optional model reader (`DigestReplyReader`, disabled by default) only
//!   for unresolved clauses.
//! - Every proposed action (from either the deterministic parser or a model
//!   reader) is strictly validated against THIS digest email's line numbers and
//!   THAT line's company's active accounts; anything else becomes `unclear`.
//!   It can NEVER pay, approve, delete, or move money.
//! - Booking executes `digest.apply_reply_action` as `Actor::Person { person_id }`
//!   so permission checks (`Permission::Edit`), closed-period checks,
//!   `bank_transaction::categorize_row`, and `rule.*` creation are enforced
//!   identically to answering in the app.
//! - Every reply, reading, and outcome is appended to `digest_emails.replies`,
//!   and a plain-text result email is sent back to the recipient through
//!   `email_outbox` (with suppression check).

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::bank_transaction::TransactionStatus;
use visibooks_domain::digest::{
    DigestCompanyAccount, DigestReplyLine, DigestReplyResultEmailInput, RawInterpretedReply, ReplyActionOutcome,
    ReplyUnclear, SenderVerification, ValidatedReplyAction, build_digest_reply_result_email, extract_reply_body,
    humanize_reply_error, is_auto_submitted, parse_reply_deterministically, squish, truncate_ellipsis,
    validate_interpreted_reply, verify_reply_sender,
};
use visibooks_domain::mail::{OutboxStatus, daily_email_cap_for_plan};
use visibooks_domain::settings::format_inbox_address;
use visibooks_store::{access, bank_transactions, digests as store_digests, mail as mail_store};

use crate::commands::{self, Mode};
use crate::mailer::{BoxFuture, OutboundEmail};
use crate::outbox::{DeliveryActor, deliver_outbox_row, filter_suppressed_recipients};
use crate::{Actor, AppState};

const MAX_ACCOUNTS_PER_COMPANY: i64 = 400;

// ── Inbound envelope & body types (seam contract with #100) ──────────────────

/// Envelope and authentication metadata for an inbound digest reply.
///
/// The email ingest webhook (#100) constructs this from the inbound request
/// after routing `reply_token` to a digest email.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestReplyEnvelope {
    /// Raw reply token extracted from the inbound address (e.g.
    /// `receipts+<reply_token>@inbox.visibooks.app`).
    pub reply_token: String,
    /// SMTP envelope sender (`MAIL FROM` / `email_from`).
    pub envelope_from: String,
    /// Optional RFC 5322 `From:` header value (used when envelope is a bounce
    /// address such as Amazon SES).
    #[serde(default)]
    pub header_from: Option<String>,
    /// Optional `ARC-Authentication-Results` / `Authentication-Results` header
    /// recorded by the inbound MX (e.g. Cloudflare Email Routing).
    #[serde(default)]
    pub sender_auth: Option<String>,
    /// Original email subject (reused as `Re: <subject>` on the result email).
    #[serde(default)]
    pub subject: Option<String>,
    /// Optional `Auto-Submitted` header value (out-of-office replies are ignored).
    #[serde(default)]
    pub auto_submitted: Option<String>,
}

/// Text and/or HTML body of an inbound digest reply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestReplyBody {
    #[serde(default)]
    pub text_body: Option<String>,
    #[serde(default)]
    pub html_body: Option<String>,
}

/// Structured result returned by [`receive`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestReplyOutcome {
    pub digest_email_id: Uuid,
    pub status: String,
    pub text: Option<String>,
    pub note: Option<String>,
    pub outcomes: Vec<ReplyActionOutcome>,
    pub unclear: Vec<ReplyUnclear>,
    pub result_email_outbox_id: Option<Uuid>,
}

#[derive(Debug, Error)]
pub enum DigestReplyError {
    #[error("unknown digest reply token")]
    NotFound,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

// ── Optional model reader trait (disabled by default) ────────────────────────

/// Structured request passed to an optional [`DigestReplyReader`] model backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DigestReplyReaderRequest {
    pub reply_text: String,
    pub lines: Vec<DigestReplyLine>,
    pub accounts_by_company: HashMap<Uuid, Vec<DigestCompanyAccount>>,
}

/// Optional LLM/model reader for ambiguous digest replies.
///
/// Disabled by default ([`DisabledDigestReplyReader`]); tests can inject
/// [`FakeDigestReplyReader`]. Outputs are ALWAYS validated through
/// [`validate_interpreted_reply`] and can NEVER widen the action set beyond
/// `book` (to that company's active account) or `ignore` on the email's lines.
pub trait DigestReplyReader: Send + Sync {
    fn is_enabled(&self) -> bool;
    fn interpret<'a>(&'a self, request: DigestReplyReaderRequest)
    -> BoxFuture<'a, Result<RawInterpretedReply, String>>;
}

/// Default reader: disabled, so only the deterministic parser runs.
#[derive(Debug, Default)]
pub struct DisabledDigestReplyReader;

impl DigestReplyReader for DisabledDigestReplyReader {
    fn is_enabled(&self) -> bool {
        false
    }

    fn interpret<'a>(
        &'a self,
        _request: DigestReplyReaderRequest,
    ) -> BoxFuture<'a, Result<RawInterpretedReply, String>> {
        Box::pin(async { Err("digest reply model reader is disabled".to_owned()) })
    }
}

/// In-memory programmable fake [`DigestReplyReader`] for integration tests.
#[derive(Debug, Default)]
pub struct FakeDigestReplyReader {
    responses: Mutex<Vec<Result<RawInterpretedReply, String>>>,
    requests: Mutex<Vec<DigestReplyReaderRequest>>,
}

impl FakeDigestReplyReader {
    pub fn with_response(response: Result<RawInterpretedReply, String>) -> Self {
        Self {
            responses: Mutex::new(vec![response]),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn push_response(&self, response: Result<RawInterpretedReply, String>) {
        self.responses.lock().unwrap_or_else(|e| e.into_inner()).push(response);
    }

    pub fn recorded_requests(&self) -> Vec<DigestReplyReaderRequest> {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl DigestReplyReader for FakeDigestReplyReader {
    fn is_enabled(&self) -> bool {
        true
    }

    fn interpret<'a>(
        &'a self,
        request: DigestReplyReaderRequest,
    ) -> BoxFuture<'a, Result<RawInterpretedReply, String>> {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).push(request);
        let mut queue = self.responses.lock().unwrap_or_else(|e| e.into_inner());
        let resp = if queue.is_empty() {
            Ok(RawInterpretedReply::default())
        } else {
            queue.remove(0)
        };
        Box::pin(async move { resp })
    }
}

// ── Public token lookup helper for #100 routing ──────────────────────────────

/// Returns true if `raw_token` matches an existing `digest_emails.reply_token_hash`
/// (allows #100's `route_only` webhook check to recognize digest replies without
/// exposing the digest record).
pub async fn has_reply_token(state: &AppState, raw_token: &str) -> anyhow::Result<bool> {
    let mut tx = state.store.begin_unscoped().await?;
    let found = store_digests::find_digest_by_reply_token(&mut tx, raw_token).await?;
    tx.rollback().await.ok();
    Ok(found.is_some())
}

// ── Main entry point: digest_reply::receive(cx, envelope, body) ──────────────

/// Processes an inbound reply to a daily/weekly books digest email.
///
/// Called directly by #100's email ingest webhook (`digest_reply::receive(&state, envelope, body)`)
/// and by the `digest_reply.receive` system command.
pub async fn receive(
    cx: &AppState,
    envelope: DigestReplyEnvelope,
    body: DigestReplyBody,
) -> Result<DigestReplyOutcome, DigestReplyError> {
    let now = (cx.clock)();

    // 1. Resolve digest_email by exact reply_token SHA-256 hash.
    let mut tx = cx.store.begin_unscoped().await.map_err(DigestReplyError::Internal)?;
    let digest = store_digests::find_digest_by_reply_token(&mut tx, &envelope.reply_token)
        .await
        .map_err(DigestReplyError::Internal)?;
    let Some(digest) = digest else {
        tx.rollback().await.ok();
        return Err(DigestReplyError::NotFound);
    };
    let person = access::get_person(&mut tx, digest.person_id)
        .await
        .map_err(DigestReplyError::Internal)?;
    tx.rollback().await.ok();

    let Some(person) = person else {
        return Err(DigestReplyError::NotFound);
    };

    // 2. Ignore out-of-office / auto-submitted messages silently.
    if is_auto_submitted(envelope.auto_submitted.as_deref()) {
        return Ok(DigestReplyOutcome {
            digest_email_id: digest.id,
            status: "ignored_auto_submitted".to_owned(),
            text: None,
            note: Some("Ignored auto-submitted message.".to_owned()),
            outcomes: Vec::new(),
            unclear: Vec::new(),
            result_email_outbox_id: None,
        });
    }

    // 3. Verify sender matches recipient (exact envelope sender OR authenticated From header).
    let (effective_from, envelope_from_opt) = match verify_reply_sender(
        &person.email,
        &envelope.envelope_from,
        envelope.header_from.as_deref(),
        envelope.sender_auth.as_deref(),
    ) {
        SenderVerification::Accepted {
            effective_from,
            envelope_from,
        } => (effective_from, envelope_from),
        SenderVerification::Refused {
            effective_from,
            envelope_from,
            note,
        } => {
            append_reply_record(
                cx,
                &digest,
                "refused",
                effective_from.as_deref(),
                envelope_from.as_deref(),
                envelope.sender_auth.as_deref(),
                None,
                Some(&note),
                &[],
                &[],
                now,
            )
            .await?;
            // Security invariant: refused replies send NOTHING back.
            return Ok(DigestReplyOutcome {
                digest_email_id: digest.id,
                status: "refused".to_owned(),
                text: None,
                note: Some(note),
                outcomes: Vec::new(),
                unclear: Vec::new(),
                result_email_outbox_id: None,
            });
        }
    };

    // 4. Extract unquoted reply text.
    let Some(reply_text) = extract_reply_body(body.text_body.as_deref(), body.html_body.as_deref()) else {
        let note = "I couldn't find an answer above the quoted email. Nothing was changed.".to_owned();
        append_reply_record(
            cx,
            &digest,
            "empty",
            Some(&effective_from),
            envelope_from_opt.as_deref(),
            None,
            None,
            Some(&note),
            &[],
            &[],
            now,
        )
        .await?;
        let outbox_id = send_reply_result_email(
            cx,
            &digest,
            &person.email,
            &envelope.reply_token,
            envelope.subject.as_deref(),
            Some(&note),
            &[],
            &[],
            now,
        )
        .await?;
        return Ok(DigestReplyOutcome {
            digest_email_id: digest.id,
            status: "empty".to_owned(),
            text: None,
            note: Some(note),
            outcomes: Vec::new(),
            unclear: Vec::new(),
            result_email_outbox_id: outbox_id,
        });
    };

    // 5. Hydrate digest lines & per-company active accounts (RLS-scoped per company).
    let (lines, accounts_by_company) = hydrate_lines_and_accounts(cx, &digest).await?;
    if lines.is_empty() {
        let note = "I couldn't read your reply just now (nothing_to_answer). Nothing was changed; reply again or answer in VisiBooks.".to_owned();
        append_reply_record(
            cx,
            &digest,
            "unread",
            Some(&effective_from),
            envelope_from_opt.as_deref(),
            None,
            Some(&reply_text),
            Some(&note),
            &[],
            &[],
            now,
        )
        .await?;
        let outbox_id = send_reply_result_email(
            cx,
            &digest,
            &person.email,
            &envelope.reply_token,
            envelope.subject.as_deref(),
            Some(&note),
            &[],
            &[],
            now,
        )
        .await?;
        return Ok(DigestReplyOutcome {
            digest_email_id: digest.id,
            status: "unread".to_owned(),
            text: Some(reply_text),
            note: Some(note),
            outcomes: Vec::new(),
            unclear: Vec::new(),
            result_email_outbox_id: outbox_id,
        });
    }

    // 6. Interpret reply: deterministic parser first, optional model reader fallback
    //    only when enabled and deterministic parsing left unresolved clauses.
    let deterministic = parse_reply_deterministically(&reply_text, &lines, &accounts_by_company);
    let raw_reply = if deterministic.unresolved_clauses.is_empty() {
        deterministic.raw
    } else if cx.digest_reply_reader.is_enabled() {
        let req = DigestReplyReaderRequest {
            reply_text: reply_text.clone(),
            lines: lines.clone(),
            accounts_by_company: accounts_by_company.clone(),
        };
        match cx.digest_reply_reader.interpret(req).await {
            Ok(model_raw) => model_raw,
            Err(err) => {
                let note = format!(
                    "I couldn't read your reply just now ({err}). Nothing was changed; reply again or answer in VisiBooks."
                );
                append_reply_record(
                    cx,
                    &digest,
                    "unread",
                    Some(&effective_from),
                    envelope_from_opt.as_deref(),
                    None,
                    Some(&reply_text),
                    Some(&note),
                    &[],
                    &[],
                    now,
                )
                .await?;
                let outbox_id = send_reply_result_email(
                    cx,
                    &digest,
                    &person.email,
                    &envelope.reply_token,
                    envelope.subject.as_deref(),
                    Some(&note),
                    &[],
                    &[],
                    now,
                )
                .await?;
                return Ok(DigestReplyOutcome {
                    digest_email_id: digest.id,
                    status: "unread".to_owned(),
                    text: Some(reply_text),
                    note: Some(note),
                    outcomes: Vec::new(),
                    unclear: Vec::new(),
                    result_email_outbox_id: outbox_id,
                });
            }
        }
    } else {
        let mut raw = deterministic.raw;
        for unresolved in deterministic.unresolved_clauses {
            raw.unclear.push(ReplyUnclear {
                numbers: Vec::new(),
                said: truncate_ellipsis(&unresolved, 200),
                why: "I couldn't tell what you wanted me to do with this.".to_owned(),
            });
        }
        raw
    };

    // 7. Strictly validate actions against THIS digest's lines & each company's accounts.
    let validated = validate_interpreted_reply(&raw_reply, &lines, &accounts_by_company);

    // 8. Execute each validated action under the replying person's permissions.
    let mut outcomes = Vec::with_capacity(validated.actions.len());
    for action in validated.actions {
        outcomes.push(execute_validated_action(cx, digest.person_id, digest.id, action).await);
    }

    // 9. Append audit record and email outcomes back to the recipient.
    append_reply_record(
        cx,
        &digest,
        "applied",
        Some(&effective_from),
        envelope_from_opt.as_deref(),
        None,
        Some(&reply_text),
        None,
        &outcomes,
        &validated.unclear,
        now,
    )
    .await?;

    let outbox_id = send_reply_result_email(
        cx,
        &digest,
        &person.email,
        &envelope.reply_token,
        envelope.subject.as_deref(),
        None,
        &outcomes,
        &validated.unclear,
        now,
    )
    .await?;

    Ok(DigestReplyOutcome {
        digest_email_id: digest.id,
        status: "applied".to_owned(),
        text: Some(reply_text),
        note: None,
        outcomes,
        unclear: validated.unclear,
        result_email_outbox_id: outbox_id,
    })
}

async fn hydrate_lines_and_accounts(
    state: &AppState,
    digest: &store_digests::DigestEmailRow,
) -> Result<(Vec<DigestReplyLine>, HashMap<Uuid, Vec<DigestCompanyAccount>>), DigestReplyError> {
    let mut company_ids: Vec<Uuid> = Vec::new();
    for item in &digest.items {
        if !company_ids.contains(&item.company_id) {
            company_ids.push(item.company_id);
        }
    }

    let mut accounts_by_company: HashMap<Uuid, Vec<DigestCompanyAccount>> = HashMap::new();
    let mut guesses_by_company: HashMap<Uuid, HashMap<Uuid, (Uuid, String)>> = HashMap::new();

    for &cid in &company_ids {
        let mut tx = state.store.begin(cid).await.map_err(DigestReplyError::Internal)?;
        let accts = store_digests::list_active_company_accounts(&mut tx, MAX_ACCOUNTS_PER_COMPANY)
            .await
            .map_err(DigestReplyError::Internal)?;
        let guesses = store_digests::load_pending_categorization_guesses(&mut tx)
            .await
            .map_err(DigestReplyError::Internal)?;
        tx.rollback().await.ok();
        accounts_by_company.insert(cid, accts);
        guesses_by_company.insert(cid, guesses);
    }

    let mut lines = Vec::new();
    for item in &digest.items {
        let txn_ids = item.transaction_ids();
        if txn_ids.is_empty() {
            continue;
        }
        let mut tx = state
            .store
            .begin(item.company_id)
            .await
            .map_err(DigestReplyError::Internal)?;
        let (rows, _) = bank_transactions::list(
            &mut tx,
            &bank_transactions::ListFilter {
                status: None,
                ids: Some(&txn_ids),
                feed_account_id: None,
                account_id: None,
                from: None,
                to: None,
                amount: None,
                query: None,
                batch_ref: None,
                cursor: None,
                limit: txn_ids.len().max(1),
            },
        )
        .await
        .map_err(DigestReplyError::Internal)?;
        tx.rollback().await.ok();

        if rows.is_empty() {
            continue;
        }

        let first = &rows[0];
        let desc = first
            .contact_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let s = squish(first.description.as_deref().unwrap_or(""));
                (!s.is_empty()).then_some(s)
            })
            .unwrap_or_else(|| "Transaction".to_owned());
        let description: String = desc.chars().take(80).collect();

        let total_cents = Cents(rows.iter().fold(0i64, |acc, r| acc.saturating_add(r.amount_cents.0)));
        let booked = !rows
            .iter()
            .any(|r| r.status == TransactionStatus::Pending && r.journal_entry_id.is_none());

        // Prefer live pending categorization proposal guess; fall back to stored guess_account_id.
        let mut guess_counts: BTreeMap<Uuid, (usize, String)> = BTreeMap::new();
        if let Some(comp_guesses) = guesses_by_company.get(&item.company_id) {
            for r in &rows {
                if let Some((aid, name)) = comp_guesses.get(&r.id) {
                    let entry = guess_counts.entry(*aid).or_insert_with(|| (0, name.clone()));
                    entry.0 += 1;
                }
            }
        }
        let (guess_account_id, guess_account_name) = match guess_counts
            .into_iter()
            .max_by(|(id_a, (cnt_a, _)), (id_b, (cnt_b, _))| cnt_a.cmp(cnt_b).then_with(|| id_b.cmp(id_a)))
        {
            Some((aid, (_, name))) => (Some(aid), Some(name)),
            None => match item.guess_account_id {
                Some(aid) => {
                    let name = accounts_by_company
                        .get(&item.company_id)
                        .and_then(|list| list.iter().find(|a| a.id == aid))
                        .map(|a| a.name.clone());
                    (Some(aid), name)
                }
                None => (None, None),
            },
        };

        lines.push(DigestReplyLine {
            n: item.n,
            company_id: item.company_id,
            company_name: item.company_name.clone(),
            transaction_ids: rows.iter().map(|r| r.id).collect(),
            description,
            count: rows.len(),
            total_cents,
            booked,
            guess_account_id,
            guess_account_name,
        });
    }

    Ok((lines, accounts_by_company))
}

async fn execute_validated_action(
    state: &AppState,
    person_id: Uuid,
    digest_email_id: Uuid,
    action: ValidatedReplyAction,
) -> ReplyActionOutcome {
    let actor = Actor::Person { person_id };
    match action {
        ValidatedReplyAction::Book { line, account, always } => {
            let label = format!("{} ({})", truncate_ellipsis(&line.description, 40), line.company_name);
            let spec = visibooks_domain::commands::find("digest.apply_reply_action")
                .expect("digest.apply_reply_action is registered");
            let res = commands::run_spec(
                state,
                &actor,
                line.company_id,
                spec,
                json!({
                    "action": "book",
                    "transaction_ids": line.transaction_ids,
                    "account_id": account.id,
                    "always": always,
                    "digest_email_id": digest_email_id,
                }),
                Mode::Commit { confirm_token: None },
                |cx, input| Box::pin(commands::digest::run_apply_reply_action(cx, input)),
            )
            .await;

            match res {
                Ok(val) => {
                    let booked = val["applied_count"].as_u64().unwrap_or(0) as usize;
                    let rule_saved = val["rule_saved"].as_bool().unwrap_or(false);
                    let errors: Vec<String> = val["error_codes"]
                        .as_array()
                        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                        .unwrap_or_default();
                    let text = if booked == 0 {
                        let reason = dominant_error_reason(&errors);
                        format!("{label}: not booked, {reason}.")
                    } else {
                        let what = if line.count == 1 {
                            "booked".to_owned()
                        } else if booked == line.count {
                            format!("{} booked", line.count)
                        } else {
                            format!("{booked} of {} booked", line.count)
                        };
                        let mut s = format!("{label}: {what} to {}.", account.name);
                        if !errors.is_empty() {
                            s.push_str(&format!(" The rest weren't: {}.", dominant_error_reason(&errors)));
                        }
                        if rule_saved {
                            s.push_str(" Rule saved: future ones book the same way.");
                        }
                        s
                    };
                    ReplyActionOutcome {
                        n: line.n,
                        done: booked > 0,
                        text,
                    }
                }
                Err(err) => ReplyActionOutcome {
                    n: line.n,
                    done: false,
                    text: format!("{label}: not booked, {}.", humanize_reply_error(err.code())),
                },
            }
        }
        ValidatedReplyAction::Ignore { line } => {
            let label = format!("{} ({})", truncate_ellipsis(&line.description, 40), line.company_name);
            let spec = visibooks_domain::commands::find("digest.apply_reply_action")
                .expect("digest.apply_reply_action is registered");
            let res = commands::run_spec(
                state,
                &actor,
                line.company_id,
                spec,
                json!({
                    "action": "ignore",
                    "transaction_ids": line.transaction_ids,
                    "digest_email_id": digest_email_id,
                }),
                Mode::Commit { confirm_token: None },
                |cx, input| Box::pin(commands::digest::run_apply_reply_action(cx, input)),
            )
            .await;

            match res {
                Ok(val) => {
                    let count = val["applied_count"].as_u64().unwrap_or(0) as usize;
                    let text = if count == 0 {
                        format!("{label}: nothing to ignore, it was already handled.")
                    } else if count == 1 {
                        format!("{label}: ignored.")
                    } else {
                        format!("{label}: {count} ignored.")
                    };
                    ReplyActionOutcome {
                        n: line.n,
                        done: count > 0,
                        text,
                    }
                }
                Err(err) => ReplyActionOutcome {
                    n: line.n,
                    done: false,
                    text: format!("{label}: not ignored, {}.", humanize_reply_error(err.code())),
                },
            }
        }
    }
}

fn dominant_error_reason(codes: &[String]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for c in codes {
        *counts.entry(c.as_str()).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .max_by(|(a, ca), (b, cb)| ca.cmp(cb).then_with(|| b.cmp(a)))
        .map(|(code, _)| humanize_reply_error(code))
        .unwrap_or_else(|| "the books refused the entry".to_owned())
}

#[allow(clippy::too_many_arguments)]
async fn append_reply_record(
    state: &AppState,
    digest: &store_digests::DigestEmailRow,
    status: &str,
    from: Option<&str>,
    envelope_from: Option<&str>,
    sender_auth: Option<&str>,
    text: Option<&str>,
    note: Option<&str>,
    outcomes: &[ReplyActionOutcome],
    unclear: &[ReplyUnclear],
    now: DateTime<Utc>,
) -> Result<(), DigestReplyError> {
    let mut entry = serde_json::Map::new();
    entry.insert("received_at".into(), json!(now.to_rfc3339()));
    if let Some(f) = from {
        entry.insert("from".into(), json!(f));
    }
    if let Some(env_f) = envelope_from
        && Some(env_f) != from
    {
        entry.insert("envelope_from".into(), json!(env_f));
    }
    if status == "refused"
        && let Some(auth) = sender_auth.map(str::trim).filter(|s| !s.is_empty())
    {
        let snippet: String = auth.chars().take(500).collect();
        entry.insert("sender_auth".into(), json!(snippet));
    }
    entry.insert("status".into(), json!(status));
    if let Some(t) = text {
        entry.insert("text".into(), json!(t));
    }
    if let Some(n) = note {
        entry.insert("note".into(), json!(n));
    }
    entry.insert("outcomes".into(), json!(outcomes));
    entry.insert("unclear".into(), json!(unclear));

    let mut tx = state.store.begin_unscoped().await.map_err(DigestReplyError::Internal)?;
    store_digests::append_digest_reply(&mut tx, digest.person_id, digest.id, &Value::Object(entry), now)
        .await
        .map_err(DigestReplyError::Internal)?;
    tx.commit().await.map_err(|e| DigestReplyError::Internal(e.into()))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn send_reply_result_email(
    state: &AppState,
    digest: &store_digests::DigestEmailRow,
    recipient_email: &str,
    reply_token: &str,
    original_subject: Option<&str>,
    note: Option<&str>,
    outcomes: &[ReplyActionOutcome],
    unclear: &[ReplyUnclear],
    now: DateTime<Utc>,
) -> Result<Option<Uuid>, DigestReplyError> {
    let cfg = state.mailer.config();
    let reply_to = format_inbox_address(reply_token, &state.inbox_domain);
    let rendered = build_digest_reply_result_email(&DigestReplyResultEmailInput {
        from_email: &cfg.from_email,
        recipient_email,
        reply_to: &reply_to,
        original_subject,
        note,
        outcomes,
        unclear,
        books_url: &cfg.app_origin,
    });

    let company_id = digest.outbox_company_id;
    let mut tx = state
        .store
        .begin(company_id)
        .await
        .map_err(DigestReplyError::Internal)?;

    let filtered = filter_suppressed_recipients(&mut tx, &rendered.to, &[], &[])
        .await
        .map_err(DigestReplyError::Internal)?;
    if filtered.to.is_empty() {
        tx.rollback().await.ok();
        return Ok(None);
    }

    let sent_date = now.date_naive();
    let cap = daily_email_cap_for_plan(None);
    let cap_attempt = mail_store::try_consume_daily_cap(&mut tx, company_id, sent_date, cap, now)
        .await
        .map_err(DigestReplyError::Internal)?;
    if matches!(cap_attempt, mail_store::CapAttempt::Exceeded { .. }) {
        let row = mail_store::record_outbox(
            &mut tx,
            company_id,
            mail_store::NewOutboxEntry {
                kind: rendered.kind,
                recipients: &filtered.to,
                from_address: &rendered.from,
                subject: &rendered.subject,
                related_record_type: Some("digest_email"),
                related_record_id: Some(digest.id),
                status: OutboxStatus::SkippedDailyCap,
                error: Some("daily email limit reached"),
                provider_message_id: None,
                sent_at: None,
            },
            now,
        )
        .await
        .map_err(DigestReplyError::Internal)?;
        tx.commit().await.map_err(|e| DigestReplyError::Internal(e.into()))?;
        return Ok(Some(row.id));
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
    let payload = serde_json::to_value(&outbound).map_err(|e| DigestReplyError::Internal(e.into()))?;
    let row = mail_store::enqueue_outbox(
        &mut tx,
        company_id,
        mail_store::QueuedOutboxEntry {
            kind: outbound.kind,
            recipients: &outbound.to,
            from_address: &outbound.from,
            subject: &outbound.subject,
            related_record_type: Some("digest_email"),
            related_record_id: Some(digest.id),
            payload: &payload,
            sent_date: Some(sent_date),
            auto_send: true,
            attach_pdf: false,
            max_attempts: None,
        },
        now,
    )
    .await
    .map_err(DigestReplyError::Internal)?;
    tx.commit().await.map_err(|e| DigestReplyError::Internal(e.into()))?;

    let _ = deliver_outbox_row(state, company_id, row.id, now, &DeliveryActor::system()).await;
    Ok(Some(row.id))
}
