//! Pure Beancount ledger export formatter and in-repo reader/validator (issue #287).
//!
//! No I/O, no clock, and no database. Formats a company's posted ledger snapshot
//! into a single deterministic UTF-8 `.beancount` text file accepted by
//! `bean-check`, and provides a self-contained parser/validator so integration
//! tests can verify round-trip fidelity without any external Beancount
//! dependency.
//!
//! Design highlights:
//! - Deterministic bytes: same books always produce the exact same UTF-8 output
//!   (no export timestamps or random export IDs in the file body).
//! - Five canonical roots (`Assets`, `Liabilities`, `Equity`, `Income`,
//!   `Expenses`), with parent accounts rendered as colon-separated path segments
//!   and names sanitized to `^[A-Z][A-Za-z0-9-]*$`.
//! - Exact decimal amounts from integer [`Cents`] (never floats), with debit
//!   postings positive and credit postings negative.
//! - One transaction per `posted` or `reversed` entry (reversals and reversed
//!   entries both included, each on its own `entry_date`), carrying payee from
//!   contact, narration from memo, `visibooks-id`, `visibooks-number`, and
//!   posting-level segment metadata.
//! - A `balance` assertion after each completed reconciliation (emitted on
//!   `end_date + 1 day` because Beancount evaluates `balance` directives at the
//!   start of their date before that day's transactions), whenever the book
//!   balance through `end_date` agrees with the statement balance.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use chrono::NaiveDate;
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountType, NormalBalance};
use crate::ledger::{EntryKind, EntryStatus, EntryType, Side};
use crate::ledger_export::{ExportCompany, ExportLimits, LedgerExportError};
use crate::reconciliation::{ReconciliationSourceKind, normalize_statement_balance};

/// Beancount export format version recorded in `ledger_exports.format_version`.
pub const BEANCOUNT_FORMAT_VERSION: u32 = 1;

/// MIME type for Beancount exports.
pub const BEANCOUNT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";

/// Builds the object storage key for a Beancount export file.
pub fn beancount_blob_key(company_id: Uuid, export_id: Uuid) -> String {
    format!("companies/{company_id}/ledger_exports/{export_id}.beancount")
}

/// Builds the download filename for a Beancount export file.
pub fn beancount_filename(company_id: Uuid, as_of: NaiveDate) -> String {
    format!("visibooks-ledger-{company_id}-{as_of}.beancount")
}

/// Maps a VisiBooks [`AccountType`] to its Beancount root account name.
pub const fn beancount_root(account_type: AccountType) -> &'static str {
    match account_type {
        AccountType::Asset => "Assets",
        AccountType::Liability => "Liabilities",
        AccountType::Equity => "Equity",
        AccountType::Revenue => "Income",
        AccountType::Expense => "Expenses",
    }
}

/// Sanitizes an arbitrary account name into a single valid Beancount path
/// segment matching `^[A-Z][A-Za-z0-9-]*$`.
///
/// Rules:
/// - Apostrophes (`'` and `’`) are stripped so `"Owner's Equity"` becomes
///   `"Owners-Equity"` rather than `"Owner-S-Equity"`.
/// - Contiguous runs of ASCII alphanumeric characters become hyphen-separated
///   tokens; the first ASCII letter of each token is uppercased while inner
///   casing (such as `COGS`, `AR`, `AP`, `LLC`) is preserved.
/// - If the result is empty, falls back to `"Account-<sanitized_number>"` (or
///   `"Account"` if `fallback_number` has no ASCII alphanumerics).
/// - If the result starts with an ASCII digit, `'A'` is prepended so every
///   version of `bean-check` (v2 and v3) accepts the component.
pub fn sanitize_account_segment(name: &str, fallback_number: &str) -> String {
    let words = extract_ascii_words(name);
    let mut seg = if words.is_empty() {
        let num_words = extract_ascii_words(fallback_number);
        if num_words.is_empty() {
            "Account".to_owned()
        } else {
            format!("Account-{}", num_words.join("-"))
        }
    } else {
        words
            .into_iter()
            .map(|w| capitalize_first_ascii(&w))
            .collect::<Vec<_>>()
            .join("-")
    };

    if seg.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        seg.insert(0, 'A');
    }
    seg
}

/// Sanitizes a number or code into an ASCII alphanumeric/hyphen suffix for
/// deterministic collision disambiguation.
fn sanitize_suffix(raw: &str) -> String {
    let words = extract_ascii_words(raw);
    if words.is_empty() {
        "Alt".to_owned()
    } else {
        words.join("-")
    }
}

fn extract_ascii_words(raw: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if matches!(ch, '\'' | '\u{2019}') {
            continue;
        }
        if ch.is_ascii_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn capitalize_first_ascii(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => {
            let mut out = String::with_capacity(word.len());
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
            out
        }
    }
}

/// Sanitizes a segment-type code into a valid Beancount metadata key suffix
/// (`^[a-z0-9][a-z0-9-]*$`), returning `"segment-<suffix>"`.
pub fn segment_metadata_key(segment_type_code: &str) -> String {
    let mut suffix = String::new();
    let mut prev_hyphen = true;
    for ch in segment_type_code.chars() {
        if ch.is_ascii_alphanumeric() {
            suffix.push(ch.to_ascii_lowercase());
            prev_hyphen = false;
        } else if !prev_hyphen {
            suffix.push('-');
            prev_hyphen = true;
        }
    }
    while suffix.ends_with('-') {
        suffix.pop();
    }
    if suffix.is_empty() {
        "segment".to_owned()
    } else {
        format!("segment-{suffix}")
    }
}

/// Formats integer [`Cents`] as an exact signed decimal string with two decimal
/// places (e.g. `Cents(10_000)` -> `"100.00"`, `Cents(-5)` -> `"-0.05"`).
pub fn format_cents_decimal(cents: Cents) -> String {
    let sign = if cents.is_negative() { "-" } else { "" };
    let abs = cents.0.unsigned_abs();
    format!("{sign}{}.{:02}", abs / 100, abs % 100)
}

/// Formats a UTF-8 string as a Beancount double-quoted string literal.
pub fn format_beancount_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Validates a Beancount account name against strict `bean-check` syntax:
/// one of the five canonical roots followed by one or more `:[A-Z][A-Za-z0-9-]*`
/// components.
pub fn is_valid_beancount_account(name: &str) -> bool {
    let mut parts = name.split(':');
    let Some(root) = parts.next() else {
        return false;
    };
    if !matches!(root, "Assets" | "Liabilities" | "Equity" | "Income" | "Expenses") {
        return false;
    }
    let mut count = 0usize;
    for part in parts {
        count += 1;
        let bytes = part.as_bytes();
        if bytes.is_empty() || !bytes[0].is_ascii_uppercase() {
            return false;
        }
        if !bytes[1..].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') {
            return false;
        }
    }
    count >= 1
}

/// Validates a Beancount metadata key (`^[a-z][a-zA-Z0-9_-]*$`).
pub fn is_valid_metadata_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
}

/// Validates a Beancount commodity symbol (`^[A-Z][A-Z0-9'._-]{0,23}$`,
/// e.g. `"USD"`).
pub fn is_valid_commodity(sym: &str) -> bool {
    let bytes = sym.as_bytes();
    if bytes.is_empty() || bytes.len() > 24 || !bytes[0].is_ascii_uppercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(*b, b'\'' | b'.' | b'_' | b'-'))
}

// ── Snapshot Input Models ────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeancountAccount {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub normal_balance: NormalBalance,
    pub active: bool,
    pub parent_id: Option<Uuid>,
    pub created_date: NaiveDate,
    pub updated_date: NaiveDate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeancountLineSegment {
    pub segment_type_code: String,
    pub segment_type_name: String,
    pub segment_code: String,
    pub segment_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeancountJournalLine {
    pub id: Uuid,
    pub journal_entry_id: Uuid,
    pub account_id: Uuid,
    pub position: i32,
    pub side: Side,
    pub amount: Cents,
    pub memo: Option<String>,
    pub segments: Vec<BeancountLineSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeancountJournalEntry {
    pub id: Uuid,
    pub entry_date: NaiveDate,
    pub memo: Option<String>,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    pub kind: EntryKind,
    /// Optional contact name used as the Beancount transaction payee.
    pub contact_name: Option<String>,
    /// Optional linked business document number (invoice/bill/credit/debit note);
    /// falls back to a deterministic `JE-0001` sequence in canonical order.
    pub document_number: Option<String>,
    /// Entry commodity / currency (typically `company.base_currency`, e.g. `"USD"`).
    pub currency: String,
    pub reversal_of_id: Option<Uuid>,
    pub reversed_by_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeancountReconciliation {
    pub id: Uuid,
    pub account_id: Uuid,
    pub end_date: NaiveDate,
    pub ending_balance_cents: Cents,
    pub source_kind: ReconciliationSourceKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeancountSnapshot {
    pub company: ExportCompany,
    pub ledger_start_date: Option<NaiveDate>,
    pub accounts: Vec<BeancountAccount>,
    pub journal_entries: Vec<BeancountJournalEntry>,
    pub journal_lines: Vec<BeancountJournalLine>,
    pub completed_reconciliations: Vec<BeancountReconciliation>,
}

/// Output of [`format_beancount`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltBeancountExport {
    pub content: String,
    pub account_mapping: BTreeMap<Uuid, String>,
    pub balance_assertions_emitted: usize,
    pub balance_assertions_skipped: usize,
}

/// Deterministically maps every account in `accounts` to a unique, valid
/// Beancount account name (`Root:Parent:Child`).
pub fn build_account_name_map(accounts: &[BeancountAccount]) -> Result<BTreeMap<Uuid, String>, LedgerExportError> {
    let by_id: HashMap<Uuid, &BeancountAccount> = accounts.iter().map(|a| (a.id, a)).collect();

    // Compute ancestor chains (root-most first, ending with self) with cycle protection.
    let mut chains: Vec<(usize, &BeancountAccount, Vec<&BeancountAccount>)> = Vec::with_capacity(accounts.len());
    for acct in accounts {
        let mut chain: Vec<&BeancountAccount> = Vec::new();
        let mut visited = HashSet::new();
        let mut cur = Some(acct_ref(&by_id, acct.id)?);
        while let Some(node) = cur {
            if !visited.insert(node.id) {
                return Err(LedgerExportError::IntegrityMismatch(format!(
                    "cycle detected in account parent chain for account {}",
                    acct.id
                )));
            }
            chain.push(node);
            cur = match node.parent_id {
                Some(pid) => Some(acct_ref(&by_id, pid).map_err(|_| {
                    LedgerExportError::IntegrityMismatch(format!(
                        "account {} references unknown parent account {pid}",
                        node.id
                    ))
                })?),
                None => None,
            };
        }
        chain.reverse();
        chains.push((chain.len(), acct, chain));
    }

    // Sort deterministically: parents before children, then account number, then UUID.
    chains.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.number.cmp(&b.1.number))
            .then_with(|| a.1.id.cmp(&b.1.id))
    });

    // Assign a sanitized local segment per account, disambiguating full paths on collision.
    let mut chosen_segment: HashMap<Uuid, String> = HashMap::with_capacity(accounts.len());
    let mut used_full_names: HashSet<String> = HashSet::with_capacity(accounts.len());
    let mut result: BTreeMap<Uuid, String> = BTreeMap::new();

    for (_, acct, chain) in chains {
        let root = beancount_root(acct.account_type);
        let mut prefix_parts = Vec::with_capacity(chain.len());
        prefix_parts.push(root.to_owned());
        for ancestor in &chain[..chain.len() - 1] {
            let seg = chosen_segment
                .get(&ancestor.id)
                .cloned()
                .unwrap_or_else(|| sanitize_account_segment(&ancestor.name, &ancestor.number));
            prefix_parts.push(seg);
        }

        let base_leaf = sanitize_account_segment(&acct.name, &acct.number);
        let mut candidate_leaf = base_leaf.clone();
        let mut candidate_full = format!("{}:{candidate_leaf}", prefix_parts.join(":"));

        if used_full_names.contains(&candidate_full) {
            let suffix = sanitize_suffix(&acct.number);
            candidate_leaf = format!("{base_leaf}-{suffix}");
            candidate_full = format!("{}:{candidate_leaf}", prefix_parts.join(":"));
            let mut n = 2usize;
            while used_full_names.contains(&candidate_full) {
                candidate_leaf = format!("{base_leaf}-{suffix}-{n}");
                candidate_full = format!("{}:{candidate_leaf}", prefix_parts.join(":"));
                n += 1;
            }
        }

        debug_assert!(
            is_valid_beancount_account(&candidate_full),
            "generated invalid beancount account name: {candidate_full}"
        );
        used_full_names.insert(candidate_full.clone());
        chosen_segment.insert(acct.id, candidate_leaf);
        result.insert(acct.id, candidate_full);
    }

    Ok(result)
}

fn acct_ref<'a>(
    by_id: &HashMap<Uuid, &'a BeancountAccount>,
    id: Uuid,
) -> Result<&'a BeancountAccount, LedgerExportError> {
    by_id
        .get(&id)
        .copied()
        .ok_or_else(|| LedgerExportError::IntegrityMismatch(format!("unknown account {id}")))
}

/// Formats a complete, verified, deterministic UTF-8 Beancount ledger file from
/// `snapshot`.
pub fn format_beancount(
    snapshot: &BeancountSnapshot,
    limits: ExportLimits,
) -> Result<BuiltBeancountExport, LedgerExportError> {
    if snapshot.accounts.len() > limits.max_rows_per_table {
        return Err(LedgerExportError::TooLarge(format!(
            "accounts has {} rows, exceeding the limit of {}",
            snapshot.accounts.len(),
            limits.max_rows_per_table
        )));
    }
    if snapshot.journal_entries.len() > limits.max_rows_per_table {
        return Err(LedgerExportError::TooLarge(format!(
            "journal_entries has {} rows, exceeding the limit of {}",
            snapshot.journal_entries.len(),
            limits.max_rows_per_table
        )));
    }
    if snapshot.journal_lines.len() > limits.max_rows_per_table {
        return Err(LedgerExportError::TooLarge(format!(
            "journal_lines has {} rows, exceeding the limit of {}",
            snapshot.journal_lines.len(),
            limits.max_rows_per_table
        )));
    }

    let base_currency = snapshot.company.base_currency.trim().to_ascii_uppercase();
    if !is_valid_commodity(&base_currency) {
        return Err(LedgerExportError::IntegrityMismatch(format!(
            "invalid company base_currency for Beancount: {base_currency:?}"
        )));
    }

    let account_map = build_account_name_map(&snapshot.accounts)?;
    let accounts_by_id: HashMap<Uuid, &BeancountAccount> = snapshot.accounts.iter().map(|a| (a.id, a)).collect();

    // Validate entries (no drafts) and group lines per entry.
    let mut entries: Vec<&BeancountJournalEntry> = Vec::with_capacity(snapshot.journal_entries.len());
    let mut entry_ids: HashSet<Uuid> = HashSet::with_capacity(snapshot.journal_entries.len());
    for entry in &snapshot.journal_entries {
        if entry.status == EntryStatus::Draft {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "draft journal entry {} appeared in Beancount snapshot",
                entry.id
            )));
        }
        let cur = entry.currency.trim().to_ascii_uppercase();
        if !is_valid_commodity(&cur) {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "journal entry {} has invalid currency {:?}",
                entry.id, entry.currency
            )));
        }
        entry_ids.insert(entry.id);
        entries.push(entry);
    }

    // Canonical entry order: (entry_date ASC, id ASC).
    entries.sort_by(|a, b| a.entry_date.cmp(&b.entry_date).then_with(|| a.id.cmp(&b.id)));

    let mut lines_by_entry: HashMap<Uuid, Vec<&BeancountJournalLine>> = HashMap::new();
    for line in &snapshot.journal_lines {
        if !entry_ids.contains(&line.journal_entry_id) {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "journal line {} references unknown entry {}",
                line.id, line.journal_entry_id
            )));
        }
        if !accounts_by_id.contains_key(&line.account_id) {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "journal line {} references unknown account {}",
                line.id, line.account_id
            )));
        }
        if !line.amount.is_positive() {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "journal line {} has non-positive amount {}",
                line.id, line.amount
            )));
        }
        lines_by_entry.entry(line.journal_entry_id).or_default().push(line);
    }

    // Sort lines within each entry deterministically and check per-entry balance.
    for entry in &entries {
        let lines = lines_by_entry.entry(entry.id).or_default();
        lines.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
        if lines.len() < 2 {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "posted journal entry {} has fewer than 2 lines",
                entry.id
            )));
        }
        let mut net: i128 = 0;
        for l in lines.iter() {
            match l.side {
                Side::Debit => net += i128::from(l.amount.0),
                Side::Credit => net -= i128::from(l.amount.0),
            }
        }
        if net != 0 {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "posted journal entry {} is unbalanced by {} cents",
                entry.id, net
            )));
        }
    }

    // Track per-account earliest/latest activity dates and currencies used so
    // `open` and `close` dates always satisfy `bean-check`.
    let mut earliest_date: HashMap<Uuid, NaiveDate> = HashMap::new();
    let mut latest_date: HashMap<Uuid, NaiveDate> = HashMap::new();
    let mut currencies_by_account: HashMap<Uuid, BTreeSet<String>> = HashMap::new();

    for entry in &entries {
        let cur = entry.currency.trim().to_ascii_uppercase();
        if let Some(lines) = lines_by_entry.get(&entry.id) {
            for l in lines {
                earliest_date
                    .entry(l.account_id)
                    .and_modify(|d| *d = (*d).min(entry.entry_date))
                    .or_insert(entry.entry_date);
                latest_date
                    .entry(l.account_id)
                    .and_modify(|d| *d = (*d).max(entry.entry_date))
                    .or_insert(entry.entry_date);
                currencies_by_account
                    .entry(l.account_id)
                    .or_default()
                    .insert(cur.clone());
            }
        }
    }

    // Deduplicate/sort completed reconciliations deterministically and pre-compute
    // book balances through each reconciliation's `end_date` so emitted `balance`
    // assertions are guaranteed accepted by `bean-check`.
    let mut recons: Vec<&BeancountReconciliation> = snapshot.completed_reconciliations.iter().collect();
    recons.sort_by(|a, b| {
        a.end_date
            .cmp(&b.end_date)
            .then_with(|| account_map.get(&a.account_id).cmp(&account_map.get(&b.account_id)))
            .then_with(|| a.id.cmp(&b.id))
    });

    // Check which reconciliations match the book balance through `end_date` (single currency).
    struct PreparedBalanceAssertion<'a> {
        recon: &'a BeancountReconciliation,
        assertion_date: NaiveDate,
        expected_net_debit: Cents,
        book_net_debit: Cents,
        currency: String,
        matches_book: bool,
    }

    let mut prepared_recons: Vec<PreparedBalanceAssertion<'_>> = Vec::with_capacity(recons.len());
    for recon in recons {
        let Some(acct) = accounts_by_id.get(&recon.account_id) else {
            return Err(LedgerExportError::IntegrityMismatch(format!(
                "completed reconciliation {} references unknown account {}",
                recon.id, recon.account_id
            )));
        };
        let assertion_date = recon.end_date.succ_opt().ok_or_else(|| {
            LedgerExportError::IntegrityMismatch(format!(
                "reconciliation {} end_date {} overflows next day",
                recon.id, recon.end_date
            ))
        })?;
        let expected_net_debit = normalize_statement_balance(recon.ending_balance_cents, acct.normal_balance);

        // Compute net debit balance of `recon.account_id` in `base_currency` through `recon.end_date`.
        // Beancount's `balance` directive asserts the account INCLUDING all of its
        // sub-accounts, so lines on descendant accounts count toward the book total.
        let recon_name = account_map[&recon.account_id].as_str();
        let recon_prefix = format!("{recon_name}:");
        let in_subtree = |account_id: &Uuid| -> bool {
            account_id == &recon.account_id
                || account_map
                    .get(account_id)
                    .is_some_and(|n| n.starts_with(recon_prefix.as_str()))
        };
        let mut book_net: i128 = 0;
        let mut mixed_currencies = false;
        for entry in &entries {
            if entry.entry_date > recon.end_date {
                break;
            }
            if let Some(lines) = lines_by_entry.get(&entry.id) {
                for l in lines {
                    if in_subtree(&l.account_id) {
                        if !entry.currency.eq_ignore_ascii_case(&base_currency) {
                            mixed_currencies = true;
                        }
                        match l.side {
                            Side::Debit => book_net += i128::from(l.amount.0),
                            Side::Credit => book_net -= i128::from(l.amount.0),
                        }
                    }
                }
            }
        }
        let book_net_debit = Cents(
            i64::try_from(book_net)
                .map_err(|_| LedgerExportError::IntegrityMismatch("account balance overflow".into()))?,
        );
        let matches_book = !mixed_currencies && book_net_debit == expected_net_debit;

        if matches_book {
            earliest_date
                .entry(recon.account_id)
                .and_modify(|d| *d = (*d).min(assertion_date))
                .or_insert(assertion_date);
            latest_date
                .entry(recon.account_id)
                .and_modify(|d| *d = (*d).max(assertion_date))
                .or_insert(assertion_date);
            currencies_by_account
                .entry(recon.account_id)
                .or_default()
                .insert(base_currency.clone());
        }

        prepared_recons.push(PreparedBalanceAssertion {
            recon,
            assertion_date,
            expected_net_debit,
            book_net_debit,
            currency: base_currency.clone(),
            matches_book,
        });
    }

    // Compute open_date and (for inactive accounts) close_date per account.
    struct AccountLifecycle<'a> {
        acct: &'a BeancountAccount,
        beancount_name: &'a str,
        open_date: NaiveDate,
        close_date: Option<NaiveDate>,
        currencies: Vec<String>,
    }

    let mut lifecycles: Vec<AccountLifecycle<'_>> = Vec::with_capacity(snapshot.accounts.len());
    for acct in &snapshot.accounts {
        let mut open_date = acct.created_date;
        if let Some(start) = snapshot.ledger_start_date {
            open_date = open_date.min(start);
        }
        if let Some(&first_used) = earliest_date.get(&acct.id) {
            open_date = open_date.min(first_used);
        }

        let close_date = if !acct.active {
            let mut close = open_date.max(acct.updated_date);
            if let Some(&last_used) = latest_date.get(&acct.id) {
                close = close.max(last_used);
            }
            Some(close)
        } else {
            None
        };

        let currencies: Vec<String> = match currencies_by_account.get(&acct.id) {
            Some(set) if !set.is_empty() => set.iter().cloned().collect(),
            _ => vec![base_currency.clone()],
        };

        lifecycles.push(AccountLifecycle {
            acct,
            beancount_name: account_map[&acct.id].as_str(),
            open_date,
            close_date,
            currencies,
        });
    }

    lifecycles.sort_by(|a, b| {
        a.open_date
            .cmp(&b.open_date)
            .then_with(|| a.beancount_name.cmp(b.beancount_name))
            .then_with(|| a.acct.id.cmp(&b.acct.id))
    });

    // Begin rendering UTF-8 Beancount file.
    let mut out = String::new();
    let _ = writeln!(
        out,
        "; VisiBooks Beancount ledger export (format v{BEANCOUNT_FORMAT_VERSION})"
    );
    let _ = writeln!(
        out,
        "option \"title\" {}",
        format_beancount_string(&snapshot.company.name)
    );
    let _ = writeln!(
        out,
        "option \"operating_currency\" {}",
        format_beancount_string(&base_currency)
    );

    // 1. Account open directives
    if !lifecycles.is_empty() {
        out.push('\n');
        let _ = writeln!(out, "; Accounts");
        for lc in &lifecycles {
            let _ = writeln!(
                out,
                "{} open {} {}",
                lc.open_date,
                lc.beancount_name,
                lc.currencies.join(",")
            );
            let _ = writeln!(
                out,
                "  visibooks-account-id: {}",
                format_beancount_string(&lc.acct.id.to_string())
            );
            let _ = writeln!(
                out,
                "  visibooks-account-number: {}",
                format_beancount_string(&lc.acct.number)
            );
        }
    }

    // 2. Interleave transactions and balance assertions in strict chronological order.
    // On the same date, balance assertions precede transactions (matching Beancount's
    // evaluation order at start-of-day).
    enum TimelineItem<'a> {
        Balance(usize),
        Entry(usize, &'a BeancountJournalEntry),
    }

    let mut timeline: Vec<(NaiveDate, u8, Uuid, TimelineItem<'_>)> =
        Vec::with_capacity(entries.len() + prepared_recons.len());
    for (idx, p) in prepared_recons.iter().enumerate() {
        timeline.push((p.assertion_date, 0, p.recon.id, TimelineItem::Balance(idx)));
    }
    for (idx, entry) in entries.iter().enumerate() {
        timeline.push((entry.entry_date, 1, entry.id, TimelineItem::Entry(idx, entry)));
    }
    timeline.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));

    let mut balance_assertions_emitted = 0usize;
    let mut balance_assertions_skipped = 0usize;

    if !timeline.is_empty() {
        out.push('\n');
        let _ = writeln!(out, "; Transactions and balance assertions");
        for (_, _, _, item) in timeline {
            match item {
                TimelineItem::Balance(idx) => {
                    let p = &prepared_recons[idx];
                    let acct_name = &account_map[&p.recon.account_id];
                    out.push('\n');
                    if p.matches_book {
                        balance_assertions_emitted += 1;
                        let _ = writeln!(
                            out,
                            "{} balance {} {} {}",
                            p.assertion_date,
                            acct_name,
                            format_cents_decimal(p.expected_net_debit),
                            p.currency
                        );
                        let _ = writeln!(
                            out,
                            "  visibooks-reconciliation-id: {}",
                            format_beancount_string(&p.recon.id.to_string())
                        );
                        let _ = writeln!(
                            out,
                            "  visibooks-statement-date: {}",
                            format_beancount_string(&p.recon.end_date.to_string())
                        );
                        let _ = writeln!(
                            out,
                            "  visibooks-source-kind: {}",
                            format_beancount_string(p.recon.source_kind.as_str())
                        );
                    } else {
                        balance_assertions_skipped += 1;
                        let _ = writeln!(
                            out,
                            "; skipped balance assertion for {} on {} (statement_date={}, reconciliation={}): statement {} {} differs from book {} {} (uncleared items)",
                            acct_name,
                            p.assertion_date,
                            p.recon.end_date,
                            p.recon.id,
                            format_cents_decimal(p.expected_net_debit),
                            p.currency,
                            format_cents_decimal(p.book_net_debit),
                            p.currency
                        );
                    }
                }
                TimelineItem::Entry(seq_idx, entry) => {
                    let currency = entry.currency.trim().to_ascii_uppercase();
                    let payee = entry.contact_name.as_deref().map(str::trim).filter(|s| !s.is_empty());
                    let narration = entry.memo.as_deref().map(str::trim).filter(|s| !s.is_empty());

                    out.push('\n');
                    match (payee, narration) {
                        (Some(p), Some(n)) => {
                            let _ = writeln!(
                                out,
                                "{} * {} {}",
                                entry.entry_date,
                                format_beancount_string(p),
                                format_beancount_string(n)
                            );
                        }
                        (Some(p), None) => {
                            let _ = writeln!(out, "{} * {} \"\"", entry.entry_date, format_beancount_string(p));
                        }
                        (None, Some(n)) => {
                            let _ = writeln!(out, "{} * {}", entry.entry_date, format_beancount_string(n));
                        }
                        (None, None) => {
                            let _ = writeln!(out, "{} * \"\"", entry.entry_date);
                        }
                    }

                    let number = entry
                        .document_number
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("JE-{:04}", seq_idx + 1));

                    let _ = writeln!(
                        out,
                        "  visibooks-id: {}",
                        format_beancount_string(&entry.id.to_string())
                    );
                    let _ = writeln!(out, "  visibooks-number: {}", format_beancount_string(&number));
                    let _ = writeln!(
                        out,
                        "  visibooks-status: {}",
                        format_beancount_string(entry.status.as_str())
                    );
                    let _ = writeln!(
                        out,
                        "  visibooks-entry-type: {}",
                        format_beancount_string(entry.entry_type.as_str())
                    );
                    if entry.kind == EntryKind::Opening {
                        let _ = writeln!(out, "  visibooks-kind: \"opening\"");
                    }
                    if let Some(orig) = entry.reversal_of_id {
                        let _ = writeln!(
                            out,
                            "  visibooks-reversal-of: {}",
                            format_beancount_string(&orig.to_string())
                        );
                    }
                    if let Some(rev) = entry.reversed_by_id {
                        let _ = writeln!(
                            out,
                            "  visibooks-reversed-by: {}",
                            format_beancount_string(&rev.to_string())
                        );
                    }

                    if let Some(lines) = lines_by_entry.get(&entry.id) {
                        for line in lines {
                            let acct_name = &account_map[&line.account_id];
                            let signed = match line.side {
                                Side::Debit => line.amount,
                                Side::Credit => -line.amount,
                            };
                            let _ = writeln!(out, "  {acct_name}  {} {currency}", format_cents_decimal(signed));
                            if let Some(line_memo) = line.memo.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                let _ = writeln!(out, "    visibooks-memo: {}", format_beancount_string(line_memo));
                            }
                            let mut segs: Vec<&BeancountLineSegment> = line.segments.iter().collect();
                            segs.sort_by(|a, b| {
                                a.segment_type_code
                                    .cmp(&b.segment_type_code)
                                    .then_with(|| a.segment_code.cmp(&b.segment_code))
                            });
                            for seg in segs {
                                let key = segment_metadata_key(&seg.segment_type_code);
                                let val = if !seg.segment_code.trim().is_empty() {
                                    seg.segment_code.trim()
                                } else {
                                    seg.segment_name.trim()
                                };
                                let _ = writeln!(out, "    {key}: {}", format_beancount_string(val));
                            }
                        }
                    }
                }
            }

            if out.len() > limits.max_output_bytes {
                return Err(LedgerExportError::TooLarge(format!(
                    "Beancount export exceeds limit of {} bytes",
                    limits.max_output_bytes
                )));
            }
        }
    }

    // 3. Close directives for inactive accounts
    let mut closes: Vec<(NaiveDate, &str, Uuid)> = lifecycles
        .iter()
        .filter_map(|lc| lc.close_date.map(|d| (d, lc.beancount_name, lc.acct.id)))
        .collect();
    closes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)).then_with(|| a.2.cmp(&b.2)));

    if !closes.is_empty() {
        out.push('\n');
        let _ = writeln!(out, "; Closed accounts");
        for (close_date, name, id) in closes {
            let _ = writeln!(out, "{close_date} close {name}");
            let _ = writeln!(
                out,
                "  visibooks-account-id: {}",
                format_beancount_string(&id.to_string())
            );
        }
    }

    if out.len() > limits.max_output_bytes {
        return Err(LedgerExportError::TooLarge(format!(
            "Beancount export exceeds limit of {} bytes",
            limits.max_output_bytes
        )));
    }

    Ok(BuiltBeancountExport {
        content: out,
        account_mapping: account_map,
        balance_assertions_emitted,
        balance_assertions_skipped,
    })
}

// ── Self-Contained In-Repo Beancount Reader & Validator ──────────────────────

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BeancountParseError {
    #[error("line {line}: {message}")]
    Syntax { line: usize, message: String },
    #[error("validation error: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOpen {
    pub date: NaiveDate,
    pub account: String,
    pub currencies: Vec<String>,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedClose {
    pub date: NaiveDate,
    pub account: String,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBalance {
    pub date: NaiveDate,
    pub account: String,
    pub amount: Cents,
    pub currency: String,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPosting {
    pub account: String,
    pub amount: Cents,
    pub currency: String,
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTransaction {
    pub date: NaiveDate,
    pub flag: char,
    pub payee: Option<String>,
    pub narration: String,
    pub metadata: BTreeMap<String, String>,
    pub postings: Vec<ParsedPosting>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBeancount {
    pub options: BTreeMap<String, String>,
    pub opens: Vec<ParsedOpen>,
    pub closes: Vec<ParsedClose>,
    pub balances: Vec<ParsedBalance>,
    pub transactions: Vec<ParsedTransaction>,
}

/// Parses a Beancount file produced by [`format_beancount`] and validates core
/// `bean-check` invariants:
/// - valid account names, metadata keys, commodities, and exact decimal amounts
/// - every account opened once before first use and never used after `close`
/// - every posting uses an allowed currency for its account (if constrained)
/// - every transaction balances to zero per commodity
/// - every `balance` assertion matches the accumulated balance strictly before
///   its directive date.
pub fn parse_and_validate_beancount(input: &str) -> Result<ParsedBeancount, BeancountParseError> {
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0usize;

    let mut options: BTreeMap<String, String> = BTreeMap::new();
    let mut opens: Vec<ParsedOpen> = Vec::new();
    let mut closes: Vec<ParsedClose> = Vec::new();
    let mut balances: Vec<ParsedBalance> = Vec::new();
    let mut transactions: Vec<ParsedTransaction> = Vec::new();

    while i < lines.len() {
        let line_no = i + 1;
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            i += 1;
            continue;
        }

        if let Some(rest) = line.strip_prefix("option ") {
            let (key, rest) = parse_quoted_string(rest.trim_start(), line_no)?;
            let (val, trailing) = parse_quoted_string(rest.trim_start(), line_no)?;
            if !trailing.trim().is_empty() {
                return Err(BeancountParseError::Syntax {
                    line: line_no,
                    message: format!("unexpected trailing text on option: {trailing:?}"),
                });
            }
            options.insert(key, val);
            i += 1;
            continue;
        }

        // Directive starts with YYYY-MM-DD
        if line.len() < 11 || !line.is_char_boundary(10) {
            return Err(BeancountParseError::Syntax {
                line: line_no,
                message: format!("expected date directive, got {line:?}"),
            });
        }
        let date = NaiveDate::parse_from_str(&line[..10], "%Y-%m-%d").map_err(|e| BeancountParseError::Syntax {
            line: line_no,
            message: format!("invalid date: {e}"),
        })?;
        let rest = line[10..].trim_start();

        if let Some(after) = rest.strip_prefix("open ") {
            let mut parts = after.split_whitespace();
            let account = parts
                .next()
                .ok_or_else(|| BeancountParseError::Syntax {
                    line: line_no,
                    message: "missing account on open directive".into(),
                })?
                .to_owned();
            if !is_valid_beancount_account(&account) {
                return Err(BeancountParseError::Syntax {
                    line: line_no,
                    message: format!("invalid account name: {account}"),
                });
            }
            let currencies: Vec<String> = match parts.next() {
                Some(raw) => raw
                    .split(',')
                    .map(|c| {
                        if !is_valid_commodity(c) {
                            return Err(BeancountParseError::Syntax {
                                line: line_no,
                                message: format!("invalid commodity: {c}"),
                            });
                        }
                        Ok(c.to_owned())
                    })
                    .collect::<Result<_, _>>()?,
                None => Vec::new(),
            };
            i += 1;
            let metadata = parse_indented_metadata(&lines, &mut i, 2)?;
            opens.push(ParsedOpen {
                date,
                account,
                currencies,
                metadata,
            });
        } else if let Some(after) = rest.strip_prefix("close ") {
            let account = after.trim().to_owned();
            if !is_valid_beancount_account(&account) {
                return Err(BeancountParseError::Syntax {
                    line: line_no,
                    message: format!("invalid account name on close: {account}"),
                });
            }
            i += 1;
            let metadata = parse_indented_metadata(&lines, &mut i, 2)?;
            closes.push(ParsedClose {
                date,
                account,
                metadata,
            });
        } else if let Some(after) = rest.strip_prefix("balance ") {
            let mut parts = after.split_whitespace();
            let account = parts
                .next()
                .ok_or_else(|| BeancountParseError::Syntax {
                    line: line_no,
                    message: "missing account on balance directive".into(),
                })?
                .to_owned();
            if !is_valid_beancount_account(&account) {
                return Err(BeancountParseError::Syntax {
                    line: line_no,
                    message: format!("invalid account name on balance: {account}"),
                });
            }
            let amt_str = parts.next().ok_or_else(|| BeancountParseError::Syntax {
                line: line_no,
                message: "missing amount on balance directive".into(),
            })?;
            let amount: Cents = amt_str.parse().map_err(|e| BeancountParseError::Syntax {
                line: line_no,
                message: format!("invalid decimal amount {amt_str:?}: {e}"),
            })?;
            let currency = parts
                .next()
                .ok_or_else(|| BeancountParseError::Syntax {
                    line: line_no,
                    message: "missing currency on balance directive".into(),
                })?
                .to_owned();
            if !is_valid_commodity(&currency) {
                return Err(BeancountParseError::Syntax {
                    line: line_no,
                    message: format!("invalid currency on balance: {currency}"),
                });
            }
            i += 1;
            let metadata = parse_indented_metadata(&lines, &mut i, 2)?;
            balances.push(ParsedBalance {
                date,
                account,
                amount,
                currency,
                metadata,
            });
        } else if let Some(after) = rest.strip_prefix("* ").or_else(|| rest.strip_prefix("! ")) {
            let flag = rest.chars().next().unwrap();
            let (first_str, after_first) = parse_quoted_string(after.trim_start(), line_no)?;
            let after_first = after_first.trim_start();
            let (payee, narration) = if after_first.starts_with('"') {
                let (second_str, trailing) = parse_quoted_string(after_first, line_no)?;
                if !trailing.trim().is_empty() {
                    return Err(BeancountParseError::Syntax {
                        line: line_no,
                        message: format!("unexpected trailing text on transaction: {trailing:?}"),
                    });
                }
                (Some(first_str), second_str)
            } else {
                if !after_first.is_empty() {
                    return Err(BeancountParseError::Syntax {
                        line: line_no,
                        message: format!("unexpected trailing text on transaction: {after_first:?}"),
                    });
                }
                (None, first_str)
            };

            i += 1;
            let mut txn_meta = BTreeMap::new();
            let mut postings = Vec::new();
            while i < lines.len() {
                let sub_line_no = i + 1;
                let sub = lines[i];
                if sub.trim().is_empty() {
                    break;
                }
                if !sub.starts_with("  ") {
                    break;
                }
                let inner = sub[2..].trim_start();
                if inner.starts_with(';') {
                    i += 1;
                    continue;
                }
                // Distinguish metadata (`lowercase-key: "value"`) from posting (`Root:...  amount CURRENCY`).
                if sub.starts_with("  ") && !sub.starts_with("    ") && is_metadata_line(inner) {
                    let (k, v) = parse_metadata_kv(inner, sub_line_no)?;
                    txn_meta.insert(k, v);
                    i += 1;
                } else if sub.starts_with("  ") && !sub.starts_with("    ") {
                    let mut parts = inner.split_whitespace();
                    let account = parts
                        .next()
                        .ok_or_else(|| BeancountParseError::Syntax {
                            line: sub_line_no,
                            message: "missing account on posting".into(),
                        })?
                        .to_owned();
                    if !is_valid_beancount_account(&account) {
                        return Err(BeancountParseError::Syntax {
                            line: sub_line_no,
                            message: format!("invalid account on posting: {account}"),
                        });
                    }
                    let amt_str = parts.next().ok_or_else(|| BeancountParseError::Syntax {
                        line: sub_line_no,
                        message: "missing amount on posting".into(),
                    })?;
                    let amount: Cents = amt_str.parse().map_err(|e| BeancountParseError::Syntax {
                        line: sub_line_no,
                        message: format!("invalid posting amount {amt_str:?}: {e}"),
                    })?;
                    let currency = parts
                        .next()
                        .ok_or_else(|| BeancountParseError::Syntax {
                            line: sub_line_no,
                            message: "missing currency on posting".into(),
                        })?
                        .to_owned();
                    if !is_valid_commodity(&currency) {
                        return Err(BeancountParseError::Syntax {
                            line: sub_line_no,
                            message: format!("invalid posting currency: {currency}"),
                        });
                    }
                    i += 1;
                    let posting_meta = parse_indented_metadata(&lines, &mut i, 4)?;
                    postings.push(ParsedPosting {
                        account,
                        amount,
                        currency,
                        metadata: posting_meta,
                    });
                } else {
                    return Err(BeancountParseError::Syntax {
                        line: sub_line_no,
                        message: format!("unexpected indentation inside transaction: {sub:?}"),
                    });
                }
            }

            transactions.push(ParsedTransaction {
                date,
                flag,
                payee,
                narration,
                metadata: txn_meta,
                postings,
            });
        } else {
            return Err(BeancountParseError::Syntax {
                line: line_no,
                message: format!("unrecognized directive: {rest:?}"),
            });
        }
    }

    let parsed = ParsedBeancount {
        options,
        opens,
        closes,
        balances,
        transactions,
    };
    validate_parsed_beancount(&parsed)?;
    Ok(parsed)
}

fn validate_parsed_beancount(doc: &ParsedBeancount) -> Result<(), BeancountParseError> {
    let mut open_dates: HashMap<&str, (NaiveDate, HashSet<&str>)> = HashMap::new();
    for o in &doc.opens {
        if open_dates.contains_key(o.account.as_str()) {
            return Err(BeancountParseError::Validation(format!(
                "duplicate open directive for account {}",
                o.account
            )));
        }
        let currencies: HashSet<&str> = o.currencies.iter().map(String::as_str).collect();
        open_dates.insert(o.account.as_str(), (o.date, currencies));
    }

    let mut close_dates: HashMap<&str, NaiveDate> = HashMap::new();
    for c in &doc.closes {
        let Some((open_date, _)) = open_dates.get(c.account.as_str()) else {
            return Err(BeancountParseError::Validation(format!(
                "close directive for unopened account {}",
                c.account
            )));
        };
        if c.date < *open_date {
            return Err(BeancountParseError::Validation(format!(
                "account {} closed on {} before open date {}",
                c.account, c.date, open_date
            )));
        }
        if close_dates.insert(c.account.as_str(), c.date).is_some() {
            return Err(BeancountParseError::Validation(format!(
                "duplicate close directive for account {}",
                c.account
            )));
        }
    }

    // Validate transactions: active account windows, currency constraints, and balance per commodity.
    for txn in &doc.transactions {
        if txn.postings.len() < 2 {
            return Err(BeancountParseError::Validation(format!(
                "transaction on {} has fewer than 2 postings",
                txn.date
            )));
        }
        let mut sums: BTreeMap<&str, i128> = BTreeMap::new();
        for p in &txn.postings {
            let Some((open_date, allowed_cur)) = open_dates.get(p.account.as_str()) else {
                return Err(BeancountParseError::Validation(format!(
                    "posting on {} references unopened account {}",
                    txn.date, p.account
                )));
            };
            if txn.date < *open_date {
                return Err(BeancountParseError::Validation(format!(
                    "posting on {} precedes open date {} for {}",
                    txn.date, open_date, p.account
                )));
            }
            if let Some(&close_date) = close_dates.get(p.account.as_str())
                && txn.date > close_date
            {
                return Err(BeancountParseError::Validation(format!(
                    "posting on {} is after close date {} for {}",
                    txn.date, close_date, p.account
                )));
            }
            if !allowed_cur.is_empty() && !allowed_cur.contains(p.currency.as_str()) {
                return Err(BeancountParseError::Validation(format!(
                    "posting currency {} not allowed for account {}",
                    p.currency, p.account
                )));
            }
            *sums.entry(p.currency.as_str()).or_insert(0) += i128::from(p.amount.0);
        }
        for (cur, total) in sums {
            if total != 0 {
                return Err(BeancountParseError::Validation(format!(
                    "transaction on {} does not balance for {cur}: residual {total} cents",
                    txn.date
                )));
            }
        }
    }

    // Validate balance assertions (evaluated strictly before `bal.date`, and
    // including every sub-account, as `bean-check` does).
    for bal in &doc.balances {
        let Some((open_date, allowed_cur)) = open_dates.get(bal.account.as_str()) else {
            return Err(BeancountParseError::Validation(format!(
                "balance assertion on {} references unopened account {}",
                bal.date, bal.account
            )));
        };
        if bal.date < *open_date {
            return Err(BeancountParseError::Validation(format!(
                "balance assertion on {} precedes open date {} for {}",
                bal.date, open_date, bal.account
            )));
        }
        if let Some(&close_date) = close_dates.get(bal.account.as_str())
            && bal.date > close_date
        {
            return Err(BeancountParseError::Validation(format!(
                "balance assertion on {} is after close date {} for {}",
                bal.date, close_date, bal.account
            )));
        }
        if !allowed_cur.is_empty() && !allowed_cur.contains(bal.currency.as_str()) {
            return Err(BeancountParseError::Validation(format!(
                "balance assertion currency {} not allowed for account {}",
                bal.currency, bal.account
            )));
        }

        let mut actual: i128 = 0;
        for txn in &doc.transactions {
            if txn.date < bal.date {
                for p in &txn.postings {
                    let in_subtree = p.account == bal.account
                        || p.account
                            .strip_prefix(bal.account.as_str())
                            .is_some_and(|rest| rest.starts_with(':'));
                    if in_subtree && p.currency == bal.currency {
                        actual += i128::from(p.amount.0);
                    }
                }
            }
        }
        if actual != i128::from(bal.amount.0) {
            return Err(BeancountParseError::Validation(format!(
                "balance assertion failed for {} on {}: expected {} {}, actual {} {}",
                bal.account,
                bal.date,
                format_cents_decimal(bal.amount),
                bal.currency,
                format_cents_decimal(Cents(actual as i64)),
                bal.currency
            )));
        }
    }

    Ok(())
}

fn is_metadata_line(trimmed: &str) -> bool {
    let Some((key, _)) = trimmed.split_once(':') else {
        return false;
    };
    is_valid_metadata_key(key)
}

fn parse_metadata_kv(trimmed: &str, line_no: usize) -> Result<(String, String), BeancountParseError> {
    let (key, rest) = trimmed.split_once(':').ok_or_else(|| BeancountParseError::Syntax {
        line: line_no,
        message: format!("expected metadata key: value, got {trimmed:?}"),
    })?;
    if !is_valid_metadata_key(key) {
        return Err(BeancountParseError::Syntax {
            line: line_no,
            message: format!("invalid metadata key: {key:?}"),
        });
    }
    let val_raw = rest.trim_start();
    let (val, trailing) = parse_quoted_string(val_raw, line_no)?;
    if !trailing.trim().is_empty() {
        return Err(BeancountParseError::Syntax {
            line: line_no,
            message: format!("unexpected trailing text in metadata: {trailing:?}"),
        });
    }
    Ok((key.to_owned(), val))
}

fn parse_indented_metadata(
    lines: &[&str],
    i: &mut usize,
    indent: usize,
) -> Result<BTreeMap<String, String>, BeancountParseError> {
    let prefix = " ".repeat(indent);
    let mut map = BTreeMap::new();
    while *i < lines.len() {
        let line_no = *i + 1;
        let line = lines[*i];
        if !line.starts_with(&prefix) {
            break;
        }
        let inner = line[indent..].trim_start();
        if inner.is_empty() || inner.starts_with(';') {
            *i += 1;
            continue;
        }
        if !is_metadata_line(inner) {
            break;
        }
        let (k, v) = parse_metadata_kv(inner, line_no)?;
        map.insert(k, v);
        *i += 1;
    }
    Ok(map)
}

fn parse_quoted_string(input: &str, line_no: usize) -> Result<(String, &str), BeancountParseError> {
    let Some(rest) = input.strip_prefix('"') else {
        return Err(BeancountParseError::Syntax {
            line: line_no,
            message: format!("expected opening quote, got {input:?}"),
        });
    };
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => {
                return Ok((out, &rest[idx + 1..]));
            }
            '\\' => {
                let Some((_, esc)) = chars.next() else {
                    return Err(BeancountParseError::Syntax {
                        line: line_no,
                        message: "unterminated escape in string literal".into(),
                    });
                };
                match esc {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
    Err(BeancountParseError::Syntax {
        line: line_no,
        message: "unterminated quoted string".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn uid(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn sanitize_account_segment_handles_punctuation_digits_acronyms_and_empty() {
        assert_eq!(
            sanitize_account_segment("Operating Checking", "1010"),
            "Operating-Checking"
        );
        assert_eq!(sanitize_account_segment("Owner's Equity", "3000"), "Owners-Equity");
        assert_eq!(sanitize_account_segment("COGS", "5000"), "COGS");
        assert_eq!(sanitize_account_segment("401(k) Payable", "2100"), "A401-K-Payable");
        assert_eq!(sanitize_account_segment("=UNTRUSTED()", "0010"), "UNTRUSTED");
        assert_eq!(sanitize_account_segment("---!!!---", "9999"), "Account-9999");
        assert_eq!(sanitize_account_segment("   ", ""), "Account");
    }

    #[test]
    fn account_mapping_preserves_hierarchy_and_resolves_collisions_deterministically() {
        let bank_parent = uid(1);
        let checking = uid(2);
        let dup_a = uid(3);
        let dup_b = uid(4);
        let accounts = vec![
            BeancountAccount {
                id: bank_parent,
                number: "1000".into(),
                name: "Bank Accounts".into(),
                account_type: AccountType::Asset,
                normal_balance: NormalBalance::Debit,
                active: true,
                parent_id: None,
                created_date: d(2026, 1, 1),
                updated_date: d(2026, 1, 1),
            },
            BeancountAccount {
                id: checking,
                number: "1010".into(),
                name: "Operating Checking".into(),
                account_type: AccountType::Asset,
                normal_balance: NormalBalance::Debit,
                active: true,
                parent_id: Some(bank_parent),
                created_date: d(2026, 1, 1),
                updated_date: d(2026, 1, 1),
            },
            BeancountAccount {
                id: dup_a,
                number: "5010".into(),
                name: "Office & Supplies".into(),
                account_type: AccountType::Expense,
                normal_balance: NormalBalance::Debit,
                active: true,
                parent_id: None,
                created_date: d(2026, 1, 1),
                updated_date: d(2026, 1, 1),
            },
            BeancountAccount {
                id: dup_b,
                number: "5020".into(),
                name: "Office / Supplies".into(),
                account_type: AccountType::Expense,
                normal_balance: NormalBalance::Debit,
                active: true,
                parent_id: None,
                created_date: d(2026, 1, 1),
                updated_date: d(2026, 1, 1),
            },
        ];

        let map = build_account_name_map(&accounts).unwrap();
        assert_eq!(map[&bank_parent], "Assets:Bank-Accounts");
        assert_eq!(map[&checking], "Assets:Bank-Accounts:Operating-Checking");
        assert_eq!(map[&dup_a], "Expenses:Office-Supplies");
        assert_eq!(map[&dup_b], "Expenses:Office-Supplies-5020");
        for name in map.values() {
            assert!(is_valid_beancount_account(name), "invalid name: {name}");
        }
    }

    #[test]
    fn full_export_round_trips_through_reader_and_is_byte_deterministic() {
        let bank_parent = uid(10);
        let checking = uid(11);
        let cc = uid(12);
        let equity = uid(13);
        let rev = uid(14);
        let exp = uid(15);
        let closed_exp = uid(16);

        let e_open = uid(100);
        let e_sale = uid(101);
        let e_orig = uid(102);
        let e_rev = uid(103);
        let e_cc = uid(104);

        let snapshot = BeancountSnapshot {
            company: ExportCompany {
                id: uid(1),
                name: "Northwind \"Workshop\" LLC".into(),
                base_currency: "USD".into(),
                fiscal_year_start_month: 1,
            },
            ledger_start_date: Some(d(2026, 1, 1)),
            accounts: vec![
                BeancountAccount {
                    id: bank_parent,
                    number: "1000".into(),
                    name: "Bank".into(),
                    account_type: AccountType::Asset,
                    normal_balance: NormalBalance::Debit,
                    active: true,
                    parent_id: None,
                    created_date: d(2026, 1, 10),
                    updated_date: d(2026, 1, 10),
                },
                BeancountAccount {
                    id: checking,
                    number: "1010".into(),
                    name: "Operating Checking".into(),
                    account_type: AccountType::Asset,
                    normal_balance: NormalBalance::Debit,
                    active: true,
                    parent_id: Some(bank_parent),
                    created_date: d(2026, 1, 10),
                    updated_date: d(2026, 1, 10),
                },
                BeancountAccount {
                    id: cc,
                    number: "2100".into(),
                    name: "Corporate Card".into(),
                    account_type: AccountType::Liability,
                    normal_balance: NormalBalance::Credit,
                    active: true,
                    parent_id: None,
                    created_date: d(2026, 1, 10),
                    updated_date: d(2026, 1, 10),
                },
                BeancountAccount {
                    id: equity,
                    number: "3000".into(),
                    name: "Owner's Equity".into(),
                    account_type: AccountType::Equity,
                    normal_balance: NormalBalance::Credit,
                    active: true,
                    parent_id: None,
                    created_date: d(2026, 1, 10),
                    updated_date: d(2026, 1, 10),
                },
                BeancountAccount {
                    id: rev,
                    number: "4000".into(),
                    name: "Service Revenue".into(),
                    account_type: AccountType::Revenue,
                    normal_balance: NormalBalance::Credit,
                    active: true,
                    parent_id: None,
                    created_date: d(2026, 1, 10),
                    updated_date: d(2026, 1, 10),
                },
                BeancountAccount {
                    id: exp,
                    number: "5000".into(),
                    name: "Software Subscriptions".into(),
                    account_type: AccountType::Expense,
                    normal_balance: NormalBalance::Debit,
                    active: true,
                    parent_id: None,
                    created_date: d(2026, 1, 10),
                    updated_date: d(2026, 1, 10),
                },
                BeancountAccount {
                    id: closed_exp,
                    number: "5900".into(),
                    name: "Legacy Expense".into(),
                    account_type: AccountType::Expense,
                    normal_balance: NormalBalance::Debit,
                    active: false,
                    parent_id: None,
                    created_date: d(2026, 1, 10),
                    updated_date: d(2026, 2, 15),
                },
            ],
            journal_entries: vec![
                BeancountJournalEntry {
                    id: e_open,
                    entry_date: d(2026, 1, 1),
                    memo: Some("Opening balances".into()),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                    kind: EntryKind::Opening,
                    contact_name: None,
                    document_number: None,
                    currency: "USD".into(),
                    reversal_of_id: None,
                    reversed_by_id: None,
                },
                BeancountJournalEntry {
                    id: e_sale,
                    entry_date: d(2026, 1, 15),
                    memo: Some("January retainer".into()),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                    kind: EntryKind::Normal,
                    contact_name: Some("Harbor Builders".into()),
                    document_number: Some("INV-1001".into()),
                    currency: "USD".into(),
                    reversal_of_id: None,
                    reversed_by_id: None,
                },
                BeancountJournalEntry {
                    id: e_orig,
                    entry_date: d(2026, 1, 20),
                    memo: Some("Duplicate charge".into()),
                    status: EntryStatus::Reversed,
                    entry_type: EntryType::Standard,
                    kind: EntryKind::Normal,
                    contact_name: Some("Metro Dumpster".into()),
                    document_number: None,
                    currency: "USD".into(),
                    reversal_of_id: None,
                    reversed_by_id: Some(e_rev),
                },
                BeancountJournalEntry {
                    id: e_rev,
                    entry_date: d(2026, 1, 21),
                    memo: Some("Reversal of: Duplicate charge".into()),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Reversing,
                    kind: EntryKind::Normal,
                    contact_name: None,
                    document_number: None,
                    currency: "USD".into(),
                    reversal_of_id: Some(e_orig),
                    reversed_by_id: None,
                },
                BeancountJournalEntry {
                    id: e_cc,
                    entry_date: d(2026, 1, 31),
                    memo: Some("Cloud hosting".into()),
                    status: EntryStatus::Posted,
                    entry_type: EntryType::Standard,
                    kind: EntryKind::Normal,
                    contact_name: Some("Pine Cloud".into()),
                    document_number: Some("BILL-42".into()),
                    currency: "USD".into(),
                    reversal_of_id: None,
                    reversed_by_id: None,
                },
            ],
            journal_lines: vec![
                BeancountJournalLine {
                    id: uid(200),
                    journal_entry_id: e_open,
                    account_id: checking,
                    position: 1,
                    side: Side::Debit,
                    amount: Cents(100_000),
                    memo: None,
                    segments: vec![],
                },
                BeancountJournalLine {
                    id: uid(201),
                    journal_entry_id: e_open,
                    account_id: equity,
                    position: 2,
                    side: Side::Credit,
                    amount: Cents(100_000),
                    memo: None,
                    segments: vec![],
                },
                BeancountJournalLine {
                    id: uid(202),
                    journal_entry_id: e_sale,
                    account_id: checking,
                    position: 1,
                    side: Side::Debit,
                    amount: Cents(50_000),
                    memo: Some("Wire deposit".into()),
                    segments: vec![BeancountLineSegment {
                        segment_type_code: "dept".into(),
                        segment_type_name: "Department".into(),
                        segment_code: "OPS".into(),
                        segment_name: "Operations".into(),
                    }],
                },
                BeancountJournalLine {
                    id: uid(203),
                    journal_entry_id: e_sale,
                    account_id: rev,
                    position: 2,
                    side: Side::Credit,
                    amount: Cents(50_000),
                    memo: None,
                    segments: vec![],
                },
                BeancountJournalLine {
                    id: uid(204),
                    journal_entry_id: e_orig,
                    account_id: closed_exp,
                    position: 1,
                    side: Side::Debit,
                    amount: Cents(7_500),
                    memo: None,
                    segments: vec![],
                },
                BeancountJournalLine {
                    id: uid(205),
                    journal_entry_id: e_orig,
                    account_id: checking,
                    position: 2,
                    side: Side::Credit,
                    amount: Cents(7_500),
                    memo: None,
                    segments: vec![],
                },
                BeancountJournalLine {
                    id: uid(206),
                    journal_entry_id: e_rev,
                    account_id: closed_exp,
                    position: 1,
                    side: Side::Credit,
                    amount: Cents(7_500),
                    memo: None,
                    segments: vec![],
                },
                BeancountJournalLine {
                    id: uid(207),
                    journal_entry_id: e_rev,
                    account_id: checking,
                    position: 2,
                    side: Side::Debit,
                    amount: Cents(7_500),
                    memo: None,
                    segments: vec![],
                },
                BeancountJournalLine {
                    id: uid(208),
                    journal_entry_id: e_cc,
                    account_id: exp,
                    position: 1,
                    side: Side::Debit,
                    amount: Cents(12_505),
                    memo: None,
                    segments: vec![],
                },
                BeancountJournalLine {
                    id: uid(209),
                    journal_entry_id: e_cc,
                    account_id: cc,
                    position: 2,
                    side: Side::Credit,
                    amount: Cents(12_505),
                    memo: None,
                    segments: vec![],
                },
            ],
            completed_reconciliations: vec![
                BeancountReconciliation {
                    id: uid(300),
                    account_id: checking,
                    end_date: d(2026, 1, 31),
                    ending_balance_cents: Cents(150_000),
                    source_kind: ReconciliationSourceKind::Manual,
                },
                // Credit-normal liability: $125.05 owed -> -125.05 USD in Beancount!
                BeancountReconciliation {
                    id: uid(301),
                    account_id: cc,
                    end_date: d(2026, 1, 31),
                    ending_balance_cents: Cents(12_505),
                    source_kind: ReconciliationSourceKind::PdfStatement,
                },
            ],
        };

        let built_a = format_beancount(&snapshot, ExportLimits::DEFAULT).unwrap();
        let mut reversed_snapshot = snapshot.clone();
        reversed_snapshot.accounts.reverse();
        reversed_snapshot.journal_entries.reverse();
        reversed_snapshot.journal_lines.reverse();
        reversed_snapshot.completed_reconciliations.reverse();
        let built_b = format_beancount(&reversed_snapshot, ExportLimits::DEFAULT).unwrap();

        // Identical bytes regardless of input ordering.
        assert_eq!(built_a.content, built_b.content);
        assert_eq!(built_a.balance_assertions_emitted, 2);
        assert_eq!(built_a.balance_assertions_skipped, 0);

        // Parse & validate with our in-repo bean-check validator.
        let parsed = parse_and_validate_beancount(&built_a.content).unwrap();
        assert_eq!(parsed.options["title"], "Northwind \"Workshop\" LLC");
        assert_eq!(parsed.options["operating_currency"], "USD");
        assert_eq!(parsed.opens.len(), 7);
        assert_eq!(parsed.closes.len(), 1);
        assert_eq!(parsed.closes[0].account, "Expenses:Legacy-Expense");
        assert_eq!(parsed.transactions.len(), 5);
        assert_eq!(parsed.balances.len(), 2);

        // Verify payee, narration, document number, and line segment metadata.
        let sale = parsed
            .transactions
            .iter()
            .find(|t| t.metadata["visibooks-id"] == e_sale.to_string())
            .unwrap();
        assert_eq!(sale.payee.as_deref(), Some("Harbor Builders"));
        assert_eq!(sale.narration, "January retainer");
        assert_eq!(sale.metadata["visibooks-number"], "INV-1001");
        assert_eq!(sale.postings[0].account, "Assets:Bank:Operating-Checking");
        assert_eq!(sale.postings[0].amount, Cents(50_000));
        assert_eq!(sale.postings[0].metadata["segment-dept"], "OPS");
        assert_eq!(sale.postings[0].metadata["visibooks-memo"], "Wire deposit");

        // Verify both reversed entry and its reversal exist on their own dates.
        let orig = parsed
            .transactions
            .iter()
            .find(|t| t.metadata["visibooks-id"] == e_orig.to_string())
            .unwrap();
        assert_eq!(orig.date, d(2026, 1, 20));
        assert_eq!(orig.metadata["visibooks-status"], "reversed");
        let rev_txn = parsed
            .transactions
            .iter()
            .find(|t| t.metadata["visibooks-id"] == e_rev.to_string())
            .unwrap();
        assert_eq!(rev_txn.date, d(2026, 1, 21));
        assert_eq!(rev_txn.metadata["visibooks-reversal-of"], e_orig.to_string());

        // Verify credit-card balance assertion is negative (credit balance) on 2026-02-01.
        let cc_bal = parsed
            .balances
            .iter()
            .find(|b| b.account == "Liabilities:Corporate-Card")
            .unwrap();
        assert_eq!(cc_bal.date, d(2026, 2, 1));
        assert_eq!(cc_bal.amount, Cents(-12_505));
        assert_eq!(cc_bal.metadata["visibooks-statement-date"], "2026-01-31");
    }

    #[test]
    fn validator_balance_assertion_includes_sub_accounts() {
        let text = "\
2026-01-01 open Assets:Bank USD
2026-01-01 open Assets:Bank:Savings USD
2026-01-01 open Equity:Opening USD

2026-01-05 * \"Opening\"
  Assets:Bank  100.00 USD
  Assets:Bank:Savings  50.00 USD
  Equity:Opening  -150.00 USD

2026-02-01 balance Assets:Bank 150.00 USD
";
        parse_and_validate_beancount(text).expect("parent balance includes its sub-account");

        let wrong = text.replace("balance Assets:Bank 150.00", "balance Assets:Bank 100.00");
        assert!(parse_and_validate_beancount(&wrong).is_err());

        // A sibling whose name merely shares the prefix is not a sub-account.
        let sibling = text
            .replace("Assets:Bank:Savings", "Assets:BankTwo")
            .replace("balance Assets:Bank 150.00", "balance Assets:Bank 100.00");
        parse_and_validate_beancount(&sibling).expect("prefix-sharing sibling is excluded");
    }

    proptest! {
        #[test]
        fn format_cents_decimal_round_trips_exact_cents(raw in -1_000_000_000_000i64..=1_000_000_000_000i64) {
            let cents = Cents(raw);
            let s = format_cents_decimal(cents);
            let parsed: Cents = s.parse().unwrap();
            prop_assert_eq!(parsed, cents);
        }

        #[test]
        fn sanitized_account_names_always_pass_beancount_validator(
            raw_name in ".{0,60}",
            raw_num in "[0-9A-Za-z-]{1,12}",
        ) {
            let seg = sanitize_account_segment(&raw_name, &raw_num);
            for ty in [
                AccountType::Asset,
                AccountType::Liability,
                AccountType::Equity,
                AccountType::Revenue,
                AccountType::Expense,
            ] {
                let full = format!("{}:{seg}", beancount_root(ty));
                prop_assert!(is_valid_beancount_account(&full), "invalid: {full}");
            }
        }
    }
}
