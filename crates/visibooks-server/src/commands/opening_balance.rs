use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{self, AccountSubType, AccountType, NormalBalance};
use visibooks_domain::ledger::{
    self, EntryKind, EntrySource, EntryStatus, EntryType, JournalEntry, JournalLine, LedgerError, PeriodWindow,
    PostingContext, Side,
};
use visibooks_domain::opening_balance::{self, OPENING_EQUITY_ACCOUNT_NAME, OpeningBalanceSource, RawOpeningLine};
use visibooks_store::Tx;
use visibooks_store::accounts::{self, Account, NewAccount, WriteError};
use visibooks_store::journal::{self, JournalEntryRow, JournalLineRow, NewJournalEntry, NewJournalLine};
use visibooks_store::opening_balances::{self, NewOpeningBalanceVersion, OpeningBalanceVersionRow};
use visibooks_store::periods::{self, Period, PeriodError};
use visibooks_store::settings;

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "opening_balance.get" => {
            let _: Empty = parse(input)?;
            get(cx).await
        }
        "opening_balance.versions" => {
            let _: Empty = parse(input)?;
            versions(cx).await
        }
        "opening_balance.save" => save(cx, parse(input)?).await,
        "opening_balance.import" => import_csv(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveLineInput {
    account_id: Uuid,
    #[serde(default)]
    debit: Cents,
    #[serde(default)]
    credit: Cents,
    memo: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveInput {
    ledger_start_date: NaiveDate,
    lines: Vec<SaveLineInput>,
    evidence: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportAccountInput {
    name: String,
    account_type: AccountType,
    sub_type: Option<AccountSubType>,
    amount: Cents,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportInput {
    ledger_start_date: NaiveDate,
    accounts: Vec<ImportAccountInput>,
    evidence: Option<Value>,
}

#[derive(Serialize)]
struct SerializedOpeningLine {
    id: Uuid,
    account_id: Uuid,
    account_number: String,
    account_name: String,
    side: Side,
    amount: Cents,
    memo: Option<String>,
    position: i32,
}

fn ledger_err(e: LedgerError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn map_period_err(e: PeriodError) -> CommandError {
    match e {
        PeriodError::Closed(p) => CommandError::refused(
            "period_not_open",
            format!("period '{}' ({} to {}) is closed", p.name, p.start_date, p.end_date),
        ),
        PeriodError::Overlap => CommandError::refused(
            "period_overlap",
            "cannot auto-create calendar-month period because a partial period overlaps it",
        ),
        PeriodError::Referenced => {
            CommandError::refused("period_has_entries", "period is referenced by existing ledger records")
        }
        PeriodError::Db(err) => CommandError::from(err),
    }
}

fn map_account_write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateNumber => {
            CommandError::refused("duplicate_account_number", "account number already exists")
        }
        WriteError::DuplicateAccountsPayable => CommandError::refused(
            "duplicate_accounts_payable",
            "company already has an accounts_payable account",
        ),
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn period_window(p: &Period) -> PeriodWindow {
    PeriodWindow {
        start_date: p.start_date,
        end_date: p.end_date,
        status: p.status.into(),
    }
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn normalize_memo(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn normalize_evidence(raw: Option<Value>) -> Result<Value, CommandError> {
    match raw {
        None => Ok(json!({})),
        Some(v) if v.is_object() => Ok(v),
        Some(_) => Err(CommandError::Invalid("evidence must be a JSON object".into())),
    }
}

fn serialize_opening_entry(e: &JournalEntryRow, lines: Vec<JournalLineRow>) -> Value {
    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;
    for l in &lines {
        match l.side {
            Side::Debit => total_debits += l.amount,
            Side::Credit => total_credits += l.amount,
        }
    }
    let serialized_lines: Vec<SerializedOpeningLine> = lines
        .into_iter()
        .map(|l| SerializedOpeningLine {
            id: l.id,
            account_id: l.account_id,
            account_number: l.account_number,
            account_name: l.account_name,
            side: l.side,
            amount: l.amount,
            memo: l.memo,
            position: l.position,
        })
        .collect();

    json!({
        "id": e.id,
        "edit_version": e.edit_version(),
        "edit_revision": e.edit_revision,
        "period_id": e.period_id,
        "entry_date": e.entry_date,
        "memo": e.memo,
        "status": e.status,
        "entry_type": e.entry_type,
        "source": e.source,
        "kind": e.kind,
        "created_by": e.created_by,
        "posted_at": e.posted_at,
        "total_debits": total_debits,
        "total_credits": total_credits,
        "lines": serialized_lines,
        "created_at": e.created_at,
        "updated_at": e.updated_at,
    })
}

fn build_version_snapshot(lines: &[JournalLineRow]) -> Value {
    let items: Vec<Value> = lines
        .iter()
        .map(|l| {
            let (debit_minor, credit_minor) = match l.side {
                Side::Debit => (l.amount.0, 0),
                Side::Credit => (0, l.amount.0),
            };
            json!({
                "journal_line_reference_id": l.id,
                "account_id": l.account_id,
                "account_number": l.account_number,
                "account_name": l.account_name,
                "side": l.side,
                "amount": l.amount,
                "debit_amount_minor": debit_minor,
                "credit_amount_minor": credit_minor,
                "memo": l.memo,
                "position": l.position,
            })
        })
        .collect();
    json!({ "lines": items })
}

/// Seam for reconciliations (not yet implemented): when replacing or removing an
/// existing opening entry, tombstone active reconciliation items clearing its
/// lines (`status = 'reversed'`, `end_reason = 'opening_balance_replaced'`),
/// detach inactive items, reopen affected completed reconciliations with reason
/// `"opening_balance_edited"`, and return the reopened reconciliation IDs.
async fn detach_and_reopen_reconciliations(_tx: &mut Tx, _opening_entry_id: Uuid) -> Result<Vec<Uuid>, CommandError> {
    Ok(Vec::new())
}

async fn validate_line_accounts(cx: &mut Cx<'_>, lines: &[JournalLine]) -> Result<(), CommandError> {
    if lines.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = lines
        .iter()
        .map(|l| l.account_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let found = accounts::get_many_by_ids(&mut cx.tx, &ids).await?;
    let by_id: HashMap<Uuid, Account> = found.into_iter().map(|a| (a.id, a)).collect();

    for line in lines {
        let Some(acct) = by_id.get(&line.account_id) else {
            return Err(CommandError::refused(
                "account_not_found",
                format!("account {} not found", line.account_id),
            ));
        };
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!(
                    "account {} ({}) is inactive and cannot receive postings",
                    acct.number, acct.name
                ),
            ));
        }
    }
    Ok(())
}

async fn ensure_opening_equity_account(cx: &mut Cx<'_>, existing: Option<Account>) -> Result<Account, CommandError> {
    if let Some(acct) = existing {
        if !acct.active {
            return Err(CommandError::refused(
                "account_inactive",
                format!(
                    "account {} ({}) is inactive and cannot receive opening balance offset",
                    acct.number, acct.name
                ),
            ));
        }
        return Ok(acct);
    }

    let used_numbers = accounts::list_numbers(&mut cx.tx).await?;
    let number = account::next_available_number(AccountType::Equity, used_numbers.iter().map(String::as_str))
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    let created = accounts::create(
        &mut cx.tx,
        cx.company_id,
        NewAccount {
            number: &number,
            name: OPENING_EQUITY_ACCOUNT_NAME,
            account_type: AccountType::Equity,
            sub_type: Some(AccountSubType::OwnersEquity),
            normal_balance: NormalBalance::Credit,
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

    cx.emit(
        "account.created",
        Some(created.id),
        json!({
            "account_id": created.id,
            "number": created.number,
            "name": created.name,
            "account_type": created.account_type,
            "sub_type": created.sub_type,
            "auto_created": true,
        }),
    )
    .await?;

    Ok(created)
}

async fn check_start_date_shift_and_lock(
    cx: &mut Cx<'_>,
    previous_start_date: Option<NaiveDate>,
    new_start_date: NaiveDate,
    existing_entry_id: Option<Uuid>,
) -> Result<(), CommandError> {
    if let Some((old_date, target_date)) =
        opening_balance::forward_start_date_shift(previous_start_date, new_start_date)
    {
        let orphaned =
            opening_balances::count_normal_posted_entries_in_range(&mut cx.tx, old_date, target_date).await?;
        if orphaned > 0 {
            return Err(CommandError::refused(
                "start_date_shift_refused",
                format!(
                    "cannot move ledger start date forward from {old_date} to {target_date}: \
                     {orphaned} posted entry(ies) exist before {target_date}"
                ),
            ));
        }
    }

    if opening_balances::has_other_posted_entries(&mut cx.tx, existing_entry_id).await? {
        return Err(CommandError::refused(
            "opening_balance_locked",
            "opening balances are locked because other posted entries exist",
        ));
    }

    Ok(())
}

async fn get(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let ledger_start_date = journal::ledger_start_date(&mut cx.tx).await?;
    let opening_entry = opening_balances::get_opening_entry(&mut cx.tx).await?;
    let active_version = opening_balances::get_active_version(&mut cx.tx).await?;
    let locked = opening_balances::has_other_posted_entries(&mut cx.tx, opening_entry.as_ref().map(|e| e.id)).await?;

    let serialized_entry = match opening_entry {
        Some(entry) => {
            let lines = journal::list_lines(&mut cx.tx, entry.id).await?;
            Some(serialize_opening_entry(&entry, lines))
        }
        None => None,
    };

    // Seam for loans (not yet implemented): populate loan principal & escrow
    // opening balance suggestions once the `loans` table exists.
    let loan_suggestions: Vec<Value> = Vec::new();

    Ok(json!({
        "ledger_start_date": ledger_start_date,
        "opening_entry": serialized_entry,
        "active_version": active_version,
        "locked": locked,
        "loan_suggestions": loan_suggestions,
    }))
}

async fn versions(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let rows = opening_balances::list_versions(&mut cx.tx).await?;
    Ok(json!({ "versions": rows }))
}

struct SaveResult {
    ledger_start_date: NaiveDate,
    opening_entry: Option<Value>,
    active_version: OpeningBalanceVersionRow,
    reopened_reconciliation_ids: Vec<Uuid>,
}

#[allow(clippy::too_many_arguments)]
async fn save_under_lock(
    cx: &mut Cx<'_>,
    previous_start_date: Option<NaiveDate>,
    existing_entry: Option<JournalEntryRow>,
    ledger_start_date: NaiveDate,
    raw_lines: &[RawOpeningLine],
    version_source: OpeningBalanceSource,
    entry_source: EntrySource,
    evidence: &Value,
) -> Result<SaveResult, CommandError> {
    let existing_oe = opening_balances::find_account_by_name_ci(&mut cx.tx, OPENING_EQUITY_ACCOUNT_NAME).await?;
    let prepared =
        opening_balance::build_opening_lines(raw_lines, existing_oe.as_ref().map(|a| a.id)).map_err(ledger_err)?;

    validate_line_accounts(cx, &prepared.lines).await?;

    let ensured_period = periods::ensure_open_period_for(&mut cx.tx, cx.company_id, ledger_start_date, cx.now)
        .await
        .map_err(map_period_err)?;
    if ensured_period.created {
        cx.emit(
            "period.created",
            Some(ensured_period.period.id),
            json!({
                "name": ensured_period.period.name,
                "start_date": ensured_period.period.start_date,
                "end_date": ensured_period.period.end_date,
                "auto_created": true,
            }),
        )
        .await?;
    }
    let period = periods::get_for_update(&mut cx.tx, ensured_period.period.id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

    let opening_equity_id = if prepared.plug.is_some() {
        Some(ensure_opening_equity_account(cx, existing_oe).await?.id)
    } else {
        existing_oe.map(|a| a.id)
    };

    let prior_active_version = opening_balances::get_active_version(&mut cx.tx).await?;
    let is_update = existing_entry.is_some() || prior_active_version.is_some();
    let mut reopened_reconciliation_ids = Vec::new();

    if let Some(ref existing) = existing_entry {
        if prior_active_version.is_none() {
            let existing_lines = journal::list_lines(&mut cx.tx, existing.id).await?;
            let baseline_snapshot = build_version_snapshot(&existing_lines);
            let baseline_evidence = json!({ "captured_before_first_versioned_edit": true });
            opening_balances::record_version(
                &mut cx.tx,
                cx.company_id,
                NewOpeningBalanceVersion {
                    ledger_start_date: previous_start_date.unwrap_or(existing.entry_date),
                    journal_entry_reference_id: Some(existing.id),
                    source: OpeningBalanceSource::Legacy,
                    created_by: None,
                    snapshot: &baseline_snapshot,
                    evidence: &baseline_evidence,
                },
                cx.now,
            )
            .await?;
        }
        reopened_reconciliation_ids = detach_and_reopen_reconciliations(&mut cx.tx, existing.id).await?;
    }

    settings::set_ledger_start_date(&mut cx.tx, cx.company_id, Some(ledger_start_date), cx.now).await?;

    let actor_id = actor_person_id(cx.actor);
    let event_kind = if is_update {
        "opening_balance.updated"
    } else {
        "opening_balance.created"
    };

    if prepared.is_start_fresh() {
        if let Some(existing) = existing_entry {
            opening_balances::delete_opening_entry(&mut cx.tx, existing.id).await?;
        }

        let empty_snapshot = json!({ "lines": [] });
        let version = opening_balances::record_version(
            &mut cx.tx,
            cx.company_id,
            NewOpeningBalanceVersion {
                ledger_start_date,
                journal_entry_reference_id: None,
                source: version_source,
                created_by: actor_id,
                snapshot: &empty_snapshot,
                evidence,
            },
            cx.now,
        )
        .await?;

        cx.emit(
            event_kind,
            Some(version.id),
            json!({
                "journal_entry_id": Value::Null,
                "opening_balance_version_id": version.id,
                "version_number": version.version_number,
                "ledger_start_date": version.ledger_start_date,
                "source": version.source,
                "start_fresh": true,
                "reopened_reconciliation_ids": reopened_reconciliation_ids,
            }),
        )
        .await?;

        return Ok(SaveResult {
            ledger_start_date,
            opening_entry: None,
            active_version: version,
            reopened_reconciliation_ids,
        });
    }

    let memo = opening_balance::opening_entry_memo(ledger_start_date);
    let final_lines = prepared.into_journal_lines(opening_equity_id);
    let domain_entry = JournalEntry::new(ledger_start_date, Some(memo.clone()), final_lines.clone());
    let totals = ledger::validate_for_posting(
        &domain_entry,
        PostingContext {
            status: EntryStatus::Draft,
            kind: EntryKind::Opening,
            period: period_window(&period),
            ledger_start_date: Some(ledger_start_date),
            require_ledger_start_date: true,
        },
    )
    .map_err(ledger_err)?;

    let store_lines: Vec<NewJournalLine<'_>> = final_lines
        .iter()
        .enumerate()
        .map(|(idx, l)| NewJournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.as_deref(),
            contact_id: None,
            position: (idx as i32) + 1,
        })
        .collect();

    let posted_entry = match existing_entry {
        Some(existing) => {
            opening_balances::replace_opening_entry(
                &mut cx.tx,
                cx.company_id,
                &existing,
                period.id,
                ledger_start_date,
                &memo,
                entry_source,
                actor_id,
                &store_lines,
                cx.now,
            )
            .await?
        }
        None => {
            let draft = journal::create(
                &mut cx.tx,
                cx.company_id,
                NewJournalEntry {
                    period_id: period.id,
                    entry_date: ledger_start_date,
                    memo: Some(&memo),
                    entry_type: EntryType::Standard,
                    source: entry_source,
                    kind: EntryKind::Opening,
                    contact_id: None,
                    created_by: actor_id,
                    csv_upload_id: None,
                },
                &store_lines,
                cx.now,
            )
            .await?;

            journal::mark_posted(&mut cx.tx, draft.id, cx.now)
                .await?
                .ok_or_else(|| CommandError::refused("entry_not_draft", "opening entry could not be posted"))?
        }
    };

    let posted_lines = journal::list_lines(&mut cx.tx, posted_entry.id).await?;
    let snapshot = build_version_snapshot(&posted_lines);
    let version = opening_balances::record_version(
        &mut cx.tx,
        cx.company_id,
        NewOpeningBalanceVersion {
            ledger_start_date,
            journal_entry_reference_id: Some(posted_entry.id),
            source: version_source,
            created_by: actor_id,
            snapshot: &snapshot,
            evidence,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        event_kind,
        Some(posted_entry.id),
        json!({
            "journal_entry_id": posted_entry.id,
            "opening_balance_version_id": version.id,
            "version_number": version.version_number,
            "ledger_start_date": version.ledger_start_date,
            "source": version.source,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
            "line_count": posted_lines.len(),
            "reopened_reconciliation_ids": reopened_reconciliation_ids,
        }),
    )
    .await?;

    Ok(SaveResult {
        ledger_start_date,
        opening_entry: Some(serialize_opening_entry(&posted_entry, posted_lines)),
        active_version: version,
        reopened_reconciliation_ids,
    })
}

async fn save(cx: &mut Cx<'_>, input: SaveInput) -> Result<Value, CommandError> {
    let evidence = normalize_evidence(input.evidence)?;
    let previous_start_date = opening_balances::lock_or_create_settings(&mut cx.tx, cx.company_id, cx.now).await?;
    let existing_entry = opening_balances::get_opening_entry_for_update(&mut cx.tx).await?;

    check_start_date_shift_and_lock(
        cx,
        previous_start_date,
        input.ledger_start_date,
        existing_entry.as_ref().map(|e| e.id),
    )
    .await?;

    let raw_lines: Vec<RawOpeningLine> = input
        .lines
        .into_iter()
        .map(|l| RawOpeningLine {
            account_id: l.account_id,
            debit: l.debit,
            credit: l.credit,
            memo: normalize_memo(l.memo.as_deref()),
        })
        .collect();

    let res = save_under_lock(
        cx,
        previous_start_date,
        existing_entry,
        input.ledger_start_date,
        &raw_lines,
        OpeningBalanceSource::Manual,
        EntrySource::Manual,
        &evidence,
    )
    .await?;

    Ok(json!({
        "ledger_start_date": res.ledger_start_date,
        "opening_entry": res.opening_entry,
        "active_version": res.active_version,
        "locked": false,
        "reopened_reconciliation_ids": res.reopened_reconciliation_ids,
    }))
}

async fn import_csv(cx: &mut Cx<'_>, input: ImportInput) -> Result<Value, CommandError> {
    let evidence = normalize_evidence(input.evidence)?;

    // Validate row shapes up front before creating accounts.
    for (idx, row) in input.accounts.iter().enumerate() {
        let trimmed = row.name.trim();
        if trimmed.is_empty() || trimmed.len() > 200 {
            return Err(CommandError::Invalid(format!(
                "account row {} name must be 1..=200 characters",
                idx + 1
            )));
        }
        account::validate_sub_type(row.account_type, row.sub_type)
            .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
    }

    let previous_start_date = opening_balances::lock_or_create_settings(&mut cx.tx, cx.company_id, cx.now).await?;
    let existing_entry = opening_balances::get_opening_entry_for_update(&mut cx.tx).await?;

    check_start_date_shift_and_lock(
        cx,
        previous_start_date,
        input.ledger_start_date,
        existing_entry.as_ref().map(|e| e.id),
    )
    .await?;

    let mut raw_lines = Vec::with_capacity(input.accounts.len());
    let mut created_account_ids = Vec::new();

    for row in input.accounts {
        if row.amount.is_zero() {
            continue;
        }
        let name = row.name.trim();
        let acct = match opening_balances::find_account_by_name_ci(&mut cx.tx, name).await? {
            Some(found) => {
                if !found.active {
                    return Err(CommandError::refused(
                        "account_inactive",
                        format!(
                            "account {} ({}) is inactive and cannot receive postings",
                            found.number, found.name
                        ),
                    ));
                }
                found
            }
            None => {
                let used_numbers = accounts::list_numbers(&mut cx.tx).await?;
                let number = account::next_available_number(row.account_type, used_numbers.iter().map(String::as_str))
                    .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
                let normal_balance = account::resolve_normal_balance(row.account_type, None);
                let created = accounts::create(
                    &mut cx.tx,
                    cx.company_id,
                    NewAccount {
                        number: &number,
                        name,
                        account_type: row.account_type,
                        sub_type: row.sub_type,
                        normal_balance,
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

                cx.emit(
                    "account.created",
                    Some(created.id),
                    json!({
                        "account_id": created.id,
                        "number": created.number,
                        "name": created.name,
                        "account_type": created.account_type,
                        "sub_type": created.sub_type,
                        "auto_created": true,
                        "source": "opening_balance_csv_import",
                    }),
                )
                .await?;
                created_account_ids.push(created.id);
                created
            }
        };

        let Some((debit, credit)) =
            opening_balance::amount_to_debit_credit(acct.normal_balance, row.amount).map_err(ledger_err)?
        else {
            continue;
        };

        raw_lines.push(RawOpeningLine {
            account_id: acct.id,
            debit,
            credit,
            memo: None,
        });
    }

    let res = save_under_lock(
        cx,
        previous_start_date,
        existing_entry,
        input.ledger_start_date,
        &raw_lines,
        OpeningBalanceSource::CsvImport,
        EntrySource::Import,
        &evidence,
    )
    .await?;

    Ok(json!({
        "ledger_start_date": res.ledger_start_date,
        "opening_entry": res.opening_entry,
        "active_version": res.active_version,
        "locked": false,
        "reopened_reconciliation_ids": res.reopened_reconciliation_ids,
        "created_account_ids": created_account_ids,
    }))
}
