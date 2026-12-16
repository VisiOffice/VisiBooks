use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::{self, AccountSubType, AccountType, NormalBalance};
use visibooks_domain::ledger::{
    self, AccountTotals, EntryKind, EntrySource, EntryStatus, EntryType, JournalEntry, JournalLine, LedgerError,
    PeriodWindow, PostingContext, Side,
};
use visibooks_domain::opening_balance::{
    self, AccountBalanceChange, ClosedPeriodConflict, ClosedPeriodConflictReason, ClosedPeriodInfo,
    OPENING_EQUITY_ACCOUNT_NAME, OpeningBalanceAccount, OpeningBalanceSource, RawOpeningLine,
};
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
            "opening_balance_period_closed",
            format!(
                "cannot save opening balances: period '{}' ({} to {}) is closed; reopen it first",
                p.name, p.start_date, p.end_date
            ),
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

fn map_closed_period_conflict(c: ClosedPeriodConflict) -> CommandError {
    let p = c.period;
    let detail = match c.reason {
        ClosedPeriodConflictReason::StartDateInClosedPeriod => format!(
            "cannot save opening balances: period '{}' ({} to {}) covering the ledger start date is closed; reopen it first",
            p.name, p.start_date, p.end_date
        ),
        ClosedPeriodConflictReason::ExistingOpeningInClosedPeriod => format!(
            "cannot modify opening balances: period '{}' ({} to {}) containing the current opening entry is closed; reopen it first",
            p.name, p.start_date, p.end_date
        ),
        ClosedPeriodConflictReason::BalancesWouldChange => format!(
            "cannot save opening balances: closed period '{}' ({} to {}) balances would change; reopen it first",
            p.name, p.start_date, p.end_date
        ),
    };
    CommandError::refused("opening_balance_period_closed", detail)
}

async fn load_closed_periods(tx: &mut Tx) -> Result<Vec<ClosedPeriodInfo>, CommandError> {
    let closed = periods::list_closed_for_share(tx).await?;
    Ok(closed
        .into_iter()
        .map(|p| ClosedPeriodInfo {
            id: p.id,
            name: p.name,
            start_date: p.start_date,
            end_date: p.end_date,
        })
        .collect())
}

async fn compute_ledger_balance_changes(
    tx: &mut Tx,
    before_totals: &BTreeMap<Uuid, AccountTotals>,
    after_totals: &BTreeMap<Uuid, AccountTotals>,
) -> Result<Vec<AccountBalanceChange>, CommandError> {
    let mut ids_set: BTreeSet<Uuid> = BTreeSet::new();
    ids_set.extend(before_totals.keys().copied());
    ids_set.extend(after_totals.keys().copied());
    if ids_set.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Uuid> = ids_set.into_iter().collect();
    let found = accounts::get_many_by_ids(tx, &ids).await?;
    let ob_accounts: Vec<OpeningBalanceAccount> = found
        .into_iter()
        .map(|a| OpeningBalanceAccount {
            id: a.id,
            number: a.number,
            name: a.name,
            normal_balance: a.normal_balance,
        })
        .collect();
    opening_balance::compute_balance_changes(before_totals, after_totals, &ob_accounts).map_err(ledger_err)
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
        "reversal_of_id": e.reversal_of_id,
        "reversed_by_id": e.reversed_by_id,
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

async fn check_start_date_shift(
    cx: &mut Cx<'_>,
    previous_start_date: Option<NaiveDate>,
    new_start_date: NaiveDate,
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

    Ok(())
}

async fn get(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let ledger_start_date = journal::ledger_start_date(&mut cx.tx).await?;
    let opening_entry = opening_balances::get_opening_entry(&mut cx.tx).await?;
    let active_version = opening_balances::get_active_version(&mut cx.tx).await?;
    let closed_periods = load_closed_periods(&mut cx.tx).await?;
    let locked = opening_balance::has_blocking_closed_period(
        &closed_periods,
        ledger_start_date,
        opening_entry.as_ref().map(|e| (e.period_id, e.entry_date)),
    );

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
    reversed_opening_entry: Option<Value>,
    reversal_entry: Option<Value>,
    active_version: OpeningBalanceVersionRow,
    locked: bool,
    balance_changes: Vec<AccountBalanceChange>,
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

    let existing_line_rows = match existing_entry {
        Some(ref existing) => journal::list_lines(&mut cx.tx, existing.id).await?,
        None => Vec::new(),
    };
    let existing_domain_lines: Vec<JournalLine> = existing_line_rows
        .iter()
        .map(|l| JournalLine {
            account_id: l.account_id,
            side: l.side,
            amount: l.amount,
            memo: l.memo.clone(),
        })
        .collect();

    // Use a nil sentinel for a not-yet-created Opening Equity account so closed-period
    // and no_change checks run before creating any period or account rows.
    let check_oe_id = existing_oe.as_ref().map(|a| a.id).unwrap_or(Uuid::nil());
    let check_new_lines = if prepared.is_start_fresh() {
        Vec::new()
    } else {
        prepared.to_journal_lines(Some(check_oe_id))
    };

    let closed_periods = load_closed_periods(&mut cx.tx).await?;
    if let Some(conflict) = opening_balance::check_closed_period_conflict(
        &closed_periods,
        existing_entry
            .as_ref()
            .map(|e| (e.period_id, e.entry_date, existing_domain_lines.as_slice())),
        ledger_start_date,
        &check_new_lines,
    )
    .map_err(ledger_err)?
    {
        return Err(map_closed_period_conflict(conflict));
    }

    if opening_balance::is_no_change(
        previous_start_date,
        ledger_start_date,
        &existing_domain_lines,
        &check_new_lines,
    )
    .map_err(ledger_err)?
    {
        return Err(CommandError::NoChange(cx.spec.name));
    }

    let before_totals = journal::account_balances(&mut cx.tx, None).await?;
    let has_other_posted =
        opening_balances::has_other_posted_entries(&mut cx.tx, existing_entry.as_ref().map(|e| e.id)).await?;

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
    if !period.status.accepts_edits() {
        return Err(map_period_err(PeriodError::Closed(period)));
    }

    let existing_period = match existing_entry {
        Some(ref existing) if existing.period_id != period.id => {
            let p = periods::get_for_update(&mut cx.tx, existing.period_id)
                .await?
                .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;
            if !p.status.accepts_edits() {
                return Err(map_period_err(PeriodError::Closed(p)));
            }
            Some(p)
        }
        _ => None,
    };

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
            let baseline_snapshot = build_version_snapshot(&existing_line_rows);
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

    let actor_id = actor_person_id(cx.actor);
    let event_kind = if is_update {
        "opening_balance.updated"
    } else {
        "opening_balance.created"
    };

    let mut reversed_opening_row: Option<JournalEntryRow> = None;
    let mut reversal_row: Option<JournalEntryRow> = None;

    // When other posted entries exist, never edit or delete the posted opening
    // entry: reverse it through the canonical journal reversal machinery first.
    let existing_for_in_place = if has_other_posted {
        if let Some(existing) = existing_entry {
            let orig_period = existing_period.as_ref().unwrap_or(&period);
            let (updated_orig, reversal) = super::journal::reverse_entry_in_tx(cx, existing, orig_period, None).await?;
            reversed_opening_row = Some(updated_orig);
            reversal_row = Some(reversal);
        }
        None
    } else {
        existing_entry
    };

    settings::set_ledger_start_date(&mut cx.tx, cx.company_id, Some(ledger_start_date), cx.now).await?;

    let reversed_opening_entry = match reversed_opening_row.as_ref() {
        Some(entry) => {
            let lines = journal::list_lines(&mut cx.tx, entry.id).await?;
            Some(serialize_opening_entry(entry, lines))
        }
        None => None,
    };
    let reversal_entry = match reversal_row.as_ref() {
        Some(entry) => {
            let lines = journal::list_lines(&mut cx.tx, entry.id).await?;
            Some(serialize_opening_entry(entry, lines))
        }
        None => None,
    };

    if prepared.is_start_fresh() {
        if let Some(existing) = existing_for_in_place {
            opening_balances::delete_opening_entry(&mut cx.tx, existing.id).await?;
        }

        let after_totals = journal::account_balances(&mut cx.tx, None).await?;
        let balance_changes = compute_ledger_balance_changes(&mut cx.tx, &before_totals, &after_totals).await?;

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
                "reversed_opening_entry_id": reversed_opening_row.as_ref().map(|e| e.id),
                "reversal_entry_id": reversal_row.as_ref().map(|e| e.id),
                "opening_balance_version_id": version.id,
                "version_number": version.version_number,
                "ledger_start_date": version.ledger_start_date,
                "source": version.source,
                "start_fresh": true,
                "balance_changes": balance_changes,
                "reopened_reconciliation_ids": reopened_reconciliation_ids,
            }),
        )
        .await?;

        let locked = opening_balance::has_blocking_closed_period(&closed_periods, Some(ledger_start_date), None);

        return Ok(SaveResult {
            ledger_start_date,
            opening_entry: None,
            reversed_opening_entry,
            reversal_entry,
            active_version: version,
            locked,
            balance_changes,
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

    let posted_entry = match existing_for_in_place {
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

    let after_totals = journal::account_balances(&mut cx.tx, None).await?;
    let balance_changes = compute_ledger_balance_changes(&mut cx.tx, &before_totals, &after_totals).await?;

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
            "reversed_opening_entry_id": reversed_opening_row.as_ref().map(|e| e.id),
            "reversal_entry_id": reversal_row.as_ref().map(|e| e.id),
            "opening_balance_version_id": version.id,
            "version_number": version.version_number,
            "ledger_start_date": version.ledger_start_date,
            "source": version.source,
            "total_debits": totals.debits,
            "total_credits": totals.credits,
            "line_count": posted_lines.len(),
            "balance_changes": balance_changes,
            "reopened_reconciliation_ids": reopened_reconciliation_ids,
        }),
    )
    .await?;

    let locked = opening_balance::has_blocking_closed_period(
        &closed_periods,
        Some(ledger_start_date),
        Some((posted_entry.period_id, posted_entry.entry_date)),
    );

    Ok(SaveResult {
        ledger_start_date,
        opening_entry: Some(serialize_opening_entry(&posted_entry, posted_lines)),
        reversed_opening_entry,
        reversal_entry,
        active_version: version,
        locked,
        balance_changes,
        reopened_reconciliation_ids,
    })
}

async fn save(cx: &mut Cx<'_>, input: SaveInput) -> Result<Value, CommandError> {
    let evidence = normalize_evidence(input.evidence)?;
    let previous_start_date = opening_balances::lock_or_create_settings(&mut cx.tx, cx.company_id, cx.now).await?;
    let existing_entry = opening_balances::get_opening_entry_for_update(&mut cx.tx).await?;

    check_start_date_shift(cx, previous_start_date, input.ledger_start_date).await?;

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
        "reversed_opening_entry": res.reversed_opening_entry,
        "reversal_entry": res.reversal_entry,
        "active_version": res.active_version,
        "locked": res.locked,
        "balance_changes": res.balance_changes,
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

    check_start_date_shift(cx, previous_start_date, input.ledger_start_date).await?;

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
        "reversed_opening_entry": res.reversed_opening_entry,
        "reversal_entry": res.reversal_entry,
        "active_version": res.active_version,
        "locked": res.locked,
        "balance_changes": res.balance_changes,
        "reopened_reconciliation_ids": res.reopened_reconciliation_ids,
        "created_account_ids": created_account_ids,
    }))
}
