//! Imports Rails `books_accounts` into VisiBooks `accounts`.
//!
//! Runs in two passes so child accounts that appear before their parent in
//! Rails order resolve cleanly without foreign-key failures:
//! 1. Validate every row and upsert all non-parent columns in a savepoint,
//!    recording `(company_id, "books_accounts", rails_id) -> account.id`.
//! 2. Detect self-parents, missing parents, and parent cycles, then apply
//!    `parent_id` updates where needed.
//!
//! Unmappable required fields (`account_type`, `normal_balance`, blank/oversized
//! `number` or `name`) and unique-constraint conflicts (`duplicate_number`,
//! `duplicate_accounts_payable`) skip and flag the individual row without
//! aborting the company import. Unmappable optional classifications (`sub_type`,
//! `cash_flow_category`, intercompany tags, broken parent links) are cleared
//! and flagged so historical journal lines referencing the account still import.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::account::{AccountSubType, AccountType, CashFlowCategory, NormalBalance};
use visibooks_store::accounts::{self, ImportAccount, WriteError};
use visibooks_store::import::{self, UpsertOutcome};

use crate::ImportContext;
use crate::company::RAILS_TABLE_TEAMS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_ACCOUNTS: &str = "books_accounts";

const MAX_NUMBER_CHARS: usize = 50;
const MAX_NAME_CHARS: usize = 200;

/// Translates Rails `Books::Account` `account_type` enum (`asset: 0..expense: 4`).
fn translate_account_type(raw: i32) -> Option<AccountType> {
    Some(match raw {
        0 => AccountType::Asset,
        1 => AccountType::Liability,
        2 => AccountType::Equity,
        3 => AccountType::Revenue,
        4 => AccountType::Expense,
        _ => return None,
    })
}

/// Translates Rails `Books::Account` `normal_balance` enum (`debit: 0, credit: 1`).
fn translate_normal_balance(raw: i32) -> Option<NormalBalance> {
    Some(match raw {
        0 => NormalBalance::Debit,
        1 => NormalBalance::Credit,
        _ => return None,
    })
}

/// Parses and validates an optional Rails `sub_type` string against `account_type`.
///
/// Blank strings normalize to `None` without flagging. Unrecognized or
/// cross-type values return `(None, Some((code, reason)))` so the account
/// imports with `sub_type = NULL` and a clear flag.
fn resolve_sub_type(
    rails_id: i64,
    raw: Option<&str>,
    account_type: AccountType,
) -> (Option<AccountSubType>, Option<(&'static str, String)>) {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let Some(parsed) = AccountSubType::parse(trimmed) else {
        return (
            None,
            Some((
                "unknown_sub_type",
                format!(
                    "Rails account {rails_id} has unrecognized sub_type {trimmed:?}; \
                     imported with sub_type cleared"
                ),
            )),
        );
    };
    if !parsed.is_valid_for(account_type) {
        return (
            None,
            Some((
                "invalid_sub_type",
                format!(
                    "Rails account {rails_id} has sub_type '{}' which is invalid for account_type '{}'; \
                     imported with sub_type cleared",
                    parsed.as_str(),
                    account_type.as_str()
                ),
            )),
        );
    }
    (Some(parsed), None)
}

/// Parses an optional Rails `cash_flow_category` string.
///
/// Blank strings normalize to `None` without flagging; unrecognized values
/// return `(None, Some((code, reason)))`.
fn resolve_cash_flow_category(
    rails_id: i64,
    raw: Option<&str>,
) -> (Option<CashFlowCategory>, Option<(&'static str, String)>) {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    match CashFlowCategory::parse(trimmed) {
        Some(cat) => (Some(cat), None),
        None => (
            None,
            Some((
                "unknown_cash_flow_category",
                format!(
                    "Rails account {rails_id} has unrecognized cash_flow_category {trimmed:?}; \
                     imported with cash_flow_category cleared"
                ),
            )),
        ),
    }
}

/// Returns the set of node ids that lie strictly on a cycle in a functional
/// `child -> parent` graph. Nodes merely pointing *into* a cycle are excluded
/// so once cycle nodes have their parent cleared, descendants stay attached.
fn find_cycle_nodes(edges: &HashMap<i64, i64>) -> HashSet<i64> {
    // 0 = unvisited, 1 = on current DFS path, 2 = finished
    let mut state: HashMap<i64, u8> = HashMap::with_capacity(edges.len());
    let mut in_cycle: HashSet<i64> = HashSet::new();

    let mut keys: Vec<i64> = edges.keys().copied().collect();
    keys.sort_unstable();

    for start in keys {
        if state.get(&start).copied().unwrap_or(0) != 0 {
            continue;
        }
        let mut path: Vec<i64> = Vec::new();
        let mut pos: HashMap<i64, usize> = HashMap::new();
        let mut cur = start;

        loop {
            match state.get(&cur).copied().unwrap_or(0) {
                0 => {
                    pos.insert(cur, path.len());
                    path.push(cur);
                    state.insert(cur, 1);
                    match edges.get(&cur).copied() {
                        Some(next) => cur = next,
                        None => break,
                    }
                }
                1 => {
                    if let Some(&idx) = pos.get(&cur) {
                        for &node in &path[idx..] {
                            in_cycle.insert(node);
                        }
                    }
                    break;
                }
                _ => break,
            }
        }

        for node in path {
            state.insert(node, 2);
        }
    }

    in_cycle
}

struct PassOneAccount {
    rails_id: i64,
    uuid: Uuid,
    current_parent_id: Option<Uuid>,
    rails_parent_id: Option<i64>,
    updated_at: DateTime<Utc>,
    upsert: UpsertOutcome,
}

pub struct AccountsImporter;

impl TableImporter for AccountsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_ACCOUNTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_ACCOUNTS);
            if !cx.rails_table_exists(RAILS_TABLE_ACCOUNTS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, number, name, account_type, sub_type, normal_balance, active,
                        cash_flow_category, is_1099_reportable, parent_id,
                        counterparty_entity_id, faces_owner,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_accounts
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let existing_map = cx.load_id_map(RAILS_TABLE_ACCOUNTS).await?;
            let mut present_map = existing_map.clone();
            let mut counterparty_cache: HashMap<i64, Option<Uuid>> = HashMap::new();
            let mut pass1: Vec<PassOneAccount> = Vec::with_capacity(rows.len());

            // Pass 1: validate and upsert all non-parent fields.
            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_number: String = row.get("number");
                let raw_name: String = row.get("name");
                let raw_account_type: i32 = row.get("account_type");
                let raw_sub_type: Option<String> = row.get("sub_type");
                let raw_normal_balance: i32 = row.get("normal_balance");
                let active: bool = row.get("active");
                let raw_cash_flow: Option<String> = row.get("cash_flow_category");
                let is_1099_reportable: bool = row.get("is_1099_reportable");
                let rails_parent_id: Option<i64> = row.get("parent_id");
                let rails_counterparty_id: Option<i64> = row.get("counterparty_entity_id");
                let raw_faces_owner: bool = row.get("faces_owner");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let number = raw_number.trim();
                let number_len = number.chars().count();
                if number_len == 0 || number_len > MAX_NUMBER_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_number",
                        format!(
                            "Rails account {rails_id} has invalid number {raw_number:?} \
                             (must be 1..={MAX_NUMBER_CHARS} characters); skipped"
                        ),
                    );
                    continue;
                }

                let name = raw_name.trim();
                let name_len = name.chars().count();
                if name_len == 0 || name_len > MAX_NAME_CHARS {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!(
                            "Rails account {rails_id} has invalid name {raw_name:?} \
                             (must be 1..={MAX_NAME_CHARS} characters); skipped"
                        ),
                    );
                    continue;
                }

                let Some(account_type) = translate_account_type(raw_account_type) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_account_type",
                        format!("Rails account {rails_id} has unknown account_type value {raw_account_type}; skipped"),
                    );
                    continue;
                };

                let Some(normal_balance) = translate_normal_balance(raw_normal_balance) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_normal_balance",
                        format!(
                            "Rails account {rails_id} has unknown normal_balance value {raw_normal_balance}; skipped"
                        ),
                    );
                    continue;
                };

                let mut row_flags: Vec<(&'static str, String)> = Vec::new();

                let (sub_type, sub_flag) = resolve_sub_type(rails_id, raw_sub_type.as_deref(), account_type);
                if let Some(f) = sub_flag {
                    row_flags.push(f);
                }

                let (cash_flow_category, cf_flag) = resolve_cash_flow_category(rails_id, raw_cash_flow.as_deref());
                if let Some(f) = cf_flag {
                    row_flags.push(f);
                }

                let (faces_owner, counterparty_company_id) = match (raw_faces_owner, rails_counterparty_id) {
                    (true, Some(cp_id)) => {
                        row_flags.push((
                            "intercompany_conflict",
                            format!(
                                "Rails account {rails_id} sets both faces_owner=true and \
                                 counterparty_entity_id={cp_id}; cleared both intercompany tags"
                            ),
                        ));
                        (false, None)
                    }
                    (false, Some(cp_id)) if cp_id == cx.rails_company_id => {
                        row_flags.push((
                            "intercompany_self",
                            format!(
                                "Rails account {rails_id} has counterparty_entity_id={cp_id} pointing \
                                 to its own company; cleared counterparty_company_id"
                            ),
                        ));
                        (false, None)
                    }
                    (false, Some(cp_id)) => {
                        let mapped = if let Some(&cached) = counterparty_cache.get(&cp_id) {
                            cached
                        } else {
                            let found = import::lookup_other_company_by_rails_id(
                                &mut cx.target_tx,
                                cx.company_id,
                                RAILS_TABLE_TEAMS,
                                cp_id,
                            )
                            .await?;
                            counterparty_cache.insert(cp_id, found);
                            found
                        };
                        if mapped.is_none() {
                            row_flags.push((
                                "unmapped_counterparty_company",
                                format!(
                                    "Rails account {rails_id} references counterparty_entity_id={cp_id} \
                                     which has not been imported into VisiBooks yet; cleared \
                                     counterparty_company_id (rerun after importing company {cp_id})"
                                ),
                            ));
                        }
                        (false, mapped)
                    }
                    (faces, None) => (faces, None),
                };

                let existing_id = existing_map.get(&rails_id).copied();
                let import_acct = ImportAccount {
                    number,
                    name,
                    account_type,
                    sub_type,
                    normal_balance,
                    active,
                    cash_flow_category,
                    is_1099_reportable,
                    counterparty_company_id,
                    faces_owner,
                    created_at,
                    updated_at,
                };

                match accounts::upsert_for_import(&mut cx.target_tx, cx.company_id, existing_id, &import_acct).await {
                    Ok((saved, upsert)) => {
                        cx.record_id(RAILS_TABLE_ACCOUNTS, rails_id, saved.id).await?;
                        present_map.insert(rails_id, saved.id);
                        for (code, reason) in row_flags {
                            outcome.flag(rails_id, code, reason);
                        }
                        pass1.push(PassOneAccount {
                            rails_id,
                            uuid: saved.id,
                            current_parent_id: saved.parent_id,
                            rails_parent_id,
                            updated_at,
                            upsert,
                        });
                    }
                    Err(WriteError::DuplicateNumber) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_number",
                            format!("Rails account {rails_id} duplicates existing account number '{number}'; skipped"),
                        );
                    }
                    Err(WriteError::DuplicateAccountsPayable) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "duplicate_accounts_payable",
                            format!(
                                "Rails account {rails_id} ('{number}') has sub_type 'accounts_payable' \
                                 which conflicts with an existing AP control account; skipped"
                            ),
                        );
                    }
                    Err(WriteError::Db(e)) => return Err(e),
                }
            }

            // Pass 2: resolve parent links once every account exists.
            let mut parent_edges: HashMap<i64, i64> = HashMap::new();
            for acct in &pass1 {
                if let Some(pid) = acct.rails_parent_id
                    && pid != acct.rails_id
                    && present_map.contains_key(&pid)
                {
                    parent_edges.insert(acct.rails_id, pid);
                }
            }
            let cycle_nodes = find_cycle_nodes(&parent_edges);

            for acct in pass1 {
                let desired_parent_id = match acct.rails_parent_id {
                    None => None,
                    Some(pid) if pid == acct.rails_id => {
                        outcome.flag(
                            acct.rails_id,
                            "self_parent",
                            format!("Rails account {} had itself as parent; parent cleared", acct.rails_id),
                        );
                        None
                    }
                    Some(_) if cycle_nodes.contains(&acct.rails_id) => {
                        outcome.flag(
                            acct.rails_id,
                            "parent_cycle",
                            format!(
                                "Rails account {} participates in a parent cycle; parent cleared",
                                acct.rails_id
                            ),
                        );
                        None
                    }
                    Some(pid) => match present_map.get(&pid).copied() {
                        Some(parent_uuid) => Some(parent_uuid),
                        None => {
                            outcome.flag(
                                acct.rails_id,
                                "missing_parent",
                                format!(
                                    "Rails account {} references parent {pid} which was not imported; \
                                     parent cleared",
                                    acct.rails_id
                                ),
                            );
                            None
                        }
                    },
                };

                let final_upsert = if acct.current_parent_id != desired_parent_id {
                    accounts::set_parent_for_import(&mut cx.target_tx, acct.uuid, desired_parent_id, acct.updated_at)
                        .await?;
                    match acct.upsert {
                        UpsertOutcome::Inserted => UpsertOutcome::Inserted,
                        UpsertOutcome::Updated | UpsertOutcome::Unchanged => UpsertOutcome::Updated,
                    }
                } else {
                    acct.upsert
                };

                outcome.record_upsert(final_upsert);
            }

            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_rails_account_type_and_normal_balance_enums() {
        assert_eq!(translate_account_type(0), Some(AccountType::Asset));
        assert_eq!(translate_account_type(1), Some(AccountType::Liability));
        assert_eq!(translate_account_type(2), Some(AccountType::Equity));
        assert_eq!(translate_account_type(3), Some(AccountType::Revenue));
        assert_eq!(translate_account_type(4), Some(AccountType::Expense));
        assert_eq!(translate_account_type(-1), None);
        assert_eq!(translate_account_type(5), None);

        assert_eq!(translate_normal_balance(0), Some(NormalBalance::Debit));
        assert_eq!(translate_normal_balance(1), Some(NormalBalance::Credit));
        assert_eq!(translate_normal_balance(2), None);
    }

    #[test]
    fn resolves_sub_type_and_flags_unknown_or_mismatched() {
        assert_eq!(resolve_sub_type(1, None, AccountType::Asset), (None, None));
        assert_eq!(resolve_sub_type(1, Some("   "), AccountType::Asset), (None, None));
        assert_eq!(
            resolve_sub_type(1, Some("bank"), AccountType::Asset),
            (Some(AccountSubType::Bank), None)
        );
        // Payroll is valid for both Liability and Expense.
        assert_eq!(
            resolve_sub_type(1, Some("payroll"), AccountType::Liability),
            (Some(AccountSubType::Payroll), None)
        );
        assert_eq!(
            resolve_sub_type(1, Some("payroll"), AccountType::Expense),
            (Some(AccountSubType::Payroll), None)
        );

        let (sub, flag) = resolve_sub_type(7, Some("mystery"), AccountType::Asset);
        assert_eq!(sub, None);
        assert_eq!(flag.unwrap().0, "unknown_sub_type");

        let (sub, flag) = resolve_sub_type(8, Some("accounts_payable"), AccountType::Asset);
        assert_eq!(sub, None);
        assert_eq!(flag.unwrap().0, "invalid_sub_type");
    }

    #[test]
    fn resolves_cash_flow_category_and_flags_unknown() {
        assert_eq!(resolve_cash_flow_category(1, None), (None, None));
        assert_eq!(resolve_cash_flow_category(1, Some("  ")), (None, None));
        assert_eq!(
            resolve_cash_flow_category(1, Some("operating")),
            (Some(CashFlowCategory::Operating), None)
        );
        assert_eq!(
            resolve_cash_flow_category(1, Some("investing")),
            (Some(CashFlowCategory::Investing), None)
        );
        assert_eq!(
            resolve_cash_flow_category(1, Some("financing")),
            (Some(CashFlowCategory::Financing), None)
        );
        let (cat, flag) = resolve_cash_flow_category(3, Some("other"));
        assert_eq!(cat, None);
        assert_eq!(flag.unwrap().0, "unknown_cash_flow_category");
    }

    #[test]
    fn detects_parent_cycles_without_clearing_tails() {
        // Acyclic chain: 1 -> 2 -> 3
        let acyclic = HashMap::from([(1, 2), (2, 3)]);
        assert!(find_cycle_nodes(&acyclic).is_empty());

        // 2-cycle with tail pointing into it: 5 -> 10 -> 20 -> 10, plus 30 -> 20
        let with_tail = HashMap::from([(5, 10), (10, 20), (20, 10), (30, 20)]);
        let cyc = find_cycle_nodes(&with_tail);
        assert_eq!(cyc, HashSet::from([10, 20]));
    }
}
