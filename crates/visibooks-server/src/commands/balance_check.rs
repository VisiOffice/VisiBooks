//! Command handlers for recorded statement / feed-sync balance checks (issue #287).
//!
//! Balance checks are recorded observations only (`balance_checks` table) —
//! they NEVER create or post journal entries.

use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::balance_check::{
    self as domain_bc, BalanceCheckEvaluation, BalanceCheckRecordInput, BalanceCheckSource,
};
use visibooks_store::balance_checks::{self as store_bc, BalanceCheckRow, NewBalanceCheck, UpsertBalanceCheckOutcome};
use visibooks_store::{accounts, connections, reports};

use super::{CommandError, Cx, parse};
use crate::Actor;

const MAX_NOTE_CHARS: usize = 1_000;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "balance_check.record" => record(cx, parse(input)?).await,
        "balance_check.list" => list(cx, parse(input)?).await,
        "balance_check.get" => get(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn normalize_note(raw: Option<&str>) -> Result<Option<String>, CommandError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.chars().count() > MAX_NOTE_CHARS {
        return Err(CommandError::Invalid(format!(
            "note must be at most {MAX_NOTE_CHARS} characters"
        )));
    }
    Ok(Some(s.to_owned()))
}

fn serialize_check(row: &BalanceCheckRow, eval: &BalanceCheckEvaluation) -> Value {
    json!({
        "id": row.id,
        "account_id": row.account_id,
        "account_number": eval.account_number,
        "account_name": eval.account_name,
        "account": eval.account,
        "check_date": row.check_date,
        "expected_cents": row.expected_cents,
        "ledger_balance_cents": eval.ledger_balance_cents,
        "difference_cents": eval.difference_cents,
        "matches": eval.matches,
        "source": row.source,
        "source_id": row.source_id,
        "feed_account_id": row.feed_account_id,
        "note": row.note,
        "created_by": row.created_by,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

async fn evaluate_row(cx: &mut Cx<'_>, row: &BalanceCheckRow) -> Result<BalanceCheckEvaluation, CommandError> {
    let account = accounts::get_by_id(&mut cx.tx, row.account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;
    let lines = reports::posted_lines_as_of(&mut cx.tx, row.check_date, None).await?;
    let input = BalanceCheckRecordInput {
        id: row.id,
        account_id: row.account_id,
        account_number: account.number,
        account_name: account.name,
        normal_balance: account.normal_balance,
        check_date: row.check_date,
        expected_cents: row.expected_cents,
        source: row.source,
        source_id: row.source_id,
        feed_account_id: row.feed_account_id,
        note: row.note.clone(),
    };
    let eval = domain_bc::evaluate_all_balance_checks(&[input], &lines)
        .into_iter()
        .next()
        .expect("single input produces single evaluation");
    Ok(eval)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordInput {
    account_id: Option<Uuid>,
    feed_account_id: Option<Uuid>,
    check_date: NaiveDate,
    expected_cents: Cents,
    #[serde(default)]
    source: BalanceCheckSource,
    source_id: Option<Uuid>,
    note: Option<String>,
}

async fn record(cx: &mut Cx<'_>, input: RecordInput) -> Result<Value, CommandError> {
    let note = normalize_note(input.note.as_deref())?;

    let (account_id, feed_account_id) = match (input.account_id, input.feed_account_id) {
        (None, None) => {
            return Err(CommandError::Invalid(
                "provide either account_id or feed_account_id".into(),
            ));
        }
        (Some(aid), None) => (aid, None),
        (None, Some(fid)) => {
            let feed = connections::get_feed_account(&mut cx.tx, fid)
                .await?
                .ok_or(CommandError::NotFound("feed_account"))?;
            let mapped = feed.account_id.ok_or_else(|| {
                CommandError::refused(
                    "feed_account_not_mapped",
                    "feed account must be mapped to a GL account before recording a balance check",
                )
            })?;
            (mapped, Some(feed.id))
        }
        (Some(aid), Some(fid)) => {
            let feed = connections::get_feed_account(&mut cx.tx, fid)
                .await?
                .ok_or(CommandError::NotFound("feed_account"))?;
            if feed.account_id != Some(aid) {
                return Err(CommandError::refused(
                    "feed_account_mismatch",
                    "feed_account_id is not mapped to the given account_id",
                ));
            }
            (aid, Some(feed.id))
        }
    };

    let _account = accounts::get_by_id(&mut cx.tx, account_id)
        .await?
        .ok_or(CommandError::NotFound("account"))?;

    let (saved, outcome) = store_bc::upsert(
        &mut cx.tx,
        cx.company_id,
        NewBalanceCheck {
            account_id,
            check_date: input.check_date,
            expected_cents: input.expected_cents,
            source: input.source,
            source_id: input.source_id,
            feed_account_id,
            note: note.as_deref(),
            created_by: actor_person_id(cx.actor),
        },
        cx.now,
    )
    .await?;

    let (event_kind, created) = match outcome {
        UpsertBalanceCheckOutcome::Unchanged => return Err(CommandError::NoChange("balance_check.record")),
        UpsertBalanceCheckOutcome::Inserted => ("balance_check.recorded", true),
        UpsertBalanceCheckOutcome::Updated => ("balance_check.updated", false),
    };

    let eval = evaluate_row(cx, &saved).await?;

    cx.emit(
        event_kind,
        Some(saved.id),
        json!({
            "balance_check_id": saved.id,
            "account_id": saved.account_id,
            "check_date": saved.check_date,
            "expected_cents": saved.expected_cents,
            "ledger_balance_cents": eval.ledger_balance_cents,
            "difference_cents": eval.difference_cents,
            "matches": eval.matches,
            "source": saved.source,
            "source_id": saved.source_id,
            "feed_account_id": saved.feed_account_id,
        }),
    )
    .await?;

    Ok(json!({
        "balance_check": serialize_check(&saved, &eval),
        "created": created,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    account_id: Option<Uuid>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    #[serde(default)]
    mismatches_only: bool,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    if let (Some(from), Some(to)) = (input.from, input.to)
        && to < from
    {
        return Err(CommandError::Invalid("to date must be on or after from date".into()));
    }

    let rows = store_bc::list(&mut cx.tx, input.account_id, input.from, input.to).await?;
    if rows.is_empty() {
        return Ok(json!({ "balance_checks": [] }));
    }

    let max_date = rows.iter().map(|r| r.check_date).max().expect("non-empty rows");
    let lines = reports::posted_lines_as_of(&mut cx.tx, max_date, None).await?;
    let all_accounts = accounts::list(&mut cx.tx, None, None).await?;
    let acct_by_id: std::collections::HashMap<Uuid, accounts::Account> =
        all_accounts.into_iter().map(|a| (a.id, a)).collect();

    let eval_inputs: Vec<BalanceCheckRecordInput> = rows
        .iter()
        .filter_map(|r| {
            let a = acct_by_id.get(&r.account_id)?;
            Some(BalanceCheckRecordInput {
                id: r.id,
                account_id: r.account_id,
                account_number: a.number.clone(),
                account_name: a.name.clone(),
                normal_balance: a.normal_balance,
                check_date: r.check_date,
                expected_cents: r.expected_cents,
                source: r.source,
                source_id: r.source_id,
                feed_account_id: r.feed_account_id,
                note: r.note.clone(),
            })
        })
        .collect();

    let evals = domain_bc::evaluate_all_balance_checks(&eval_inputs, &lines);
    let eval_by_id: std::collections::HashMap<Uuid, BalanceCheckEvaluation> =
        evals.into_iter().map(|e| (e.id, e)).collect();

    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(eval) = eval_by_id.get(&row.id) else {
            continue;
        };
        if input.mismatches_only && eval.matches {
            continue;
        }
        out.push(serialize_check(row, eval));
    }

    Ok(json!({ "balance_checks": out }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let row = store_bc::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("balance_check"))?;
    let eval = evaluate_row(cx, &row).await?;
    Ok(json!({ "balance_check": serialize_check(&row, &eval) }))
}
