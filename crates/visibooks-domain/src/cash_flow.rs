//! Direct-method Cash Flow Statement calculation, category inference, and
//! integer-cent pro-rata splitting.
//!
//! Pure rules with no I/O, no clock, and no database. Uses VisiBooks' single
//! ledger-wide inclusion rule: posted and reversed entries (`EntryStatus::Posted`
//! and `EntryStatus::Reversed`) of every entry type are each counted on their
//! own `date`, while `Draft` entries are excluded.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountSubType, AccountType, CashFlowCategory};
use crate::ledger::{EntryStatus, EntryType, LedgerError, Side};

/// Cash flow reporting method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CashFlowMethod {
    Direct,
}

/// Direct-method cash flow statement section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CashFlowSection {
    Operating,
    Investing,
    Financing,
    Other,
}

impl From<CashFlowCategory> for CashFlowSection {
    fn from(cat: CashFlowCategory) -> Self {
        match cat {
            CashFlowCategory::Operating => CashFlowSection::Operating,
            CashFlowCategory::Investing => CashFlowSection::Investing,
            CashFlowCategory::Financing => CashFlowSection::Financing,
        }
    }
}

/// Account metadata required to compute a direct-method Cash Flow Statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashFlowAccount {
    pub id: Uuid,
    pub number: String,
    pub name: String,
    pub account_type: AccountType,
    pub sub_type: Option<AccountSubType>,
    pub cash_flow_category: Option<CashFlowCategory>,
    pub active: bool,
}

impl CashFlowAccount {
    /// True for cash and bank accounts (`sub_type` is `cash` or `bank`),
    /// regardless of `active` status so inactive accounts with activity are
    /// never silently dropped.
    pub fn is_cash_account(&self) -> bool {
        matches!(self.sub_type, Some(AccountSubType::Cash | AccountSubType::Bank))
    }
}

/// Classifies a non-cash counterpart account into its cash flow section.
///
/// Precedence:
/// 1. Explicit `cash_flow_category` override on the account always wins.
/// 2. `Revenue` or `Expense` account type -> `Operating`.
/// 3. Working-capital sub-types (`AccountsReceivable`, `Inventory`, `Prepaid`,
///    `AccountsPayable`, `CreditCard`, `Payroll`, `TaxPayable`) -> `Operating`:
///    under the direct method, collections from customers and payments to
///    suppliers, card issuers, employees, and tax authorities are operating
///    cash flows even when they settle an AR/AP balance.
/// 4. `FixedAsset` or `Intangible` sub-type -> `Investing`.
/// 5. `Equity` account type, or `ShortTermLoan`, `LongTermLoan`,
///    `Contributions`, `Draws`, `OwnersEquity`, `RetainedEarnings` sub-type ->
///    `Financing`.
/// 6. Everything else (e.g. clearing, contra, other assets/liabilities) ->
///    `Other`.
pub fn classify_counterpart(account: &CashFlowAccount) -> CashFlowSection {
    if let Some(override_cat) = account.cash_flow_category {
        return override_cat.into();
    }

    if matches!(account.account_type, AccountType::Revenue | AccountType::Expense) {
        return CashFlowSection::Operating;
    }

    if matches!(
        account.sub_type,
        Some(
            AccountSubType::AccountsReceivable
                | AccountSubType::Inventory
                | AccountSubType::Prepaid
                | AccountSubType::AccountsPayable
                | AccountSubType::CreditCard
                | AccountSubType::Payroll
                | AccountSubType::TaxPayable
        )
    ) {
        return CashFlowSection::Operating;
    }

    if matches!(
        account.sub_type,
        Some(AccountSubType::FixedAsset | AccountSubType::Intangible)
    ) {
        return CashFlowSection::Investing;
    }

    if account.account_type == AccountType::Equity
        || matches!(
            account.sub_type,
            Some(
                AccountSubType::ShortTermLoan
                    | AccountSubType::LongTermLoan
                    | AccountSubType::Contributions
                    | AccountSubType::Draws
                    | AccountSubType::OwnersEquity
                    | AccountSubType::RetainedEarnings
            )
        )
    {
        return CashFlowSection::Financing;
    }

    CashFlowSection::Other
}

/// One journal line belonging to a posted or reversed entry, used as input to
/// [`cash_flow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashFlowEntryLine {
    pub journal_entry_id: Uuid,
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub date: NaiveDate,
    pub status: EntryStatus,
    pub entry_type: EntryType,
    /// Whether this line matches the active report filter (e.g. segment
    /// filter). Only matching cash lines contribute cash movements; non-cash
    /// lines of the same entry remain available as counterparts for category
    /// inference and pro-rata splitting even when `matches_filter` is `false`.
    pub matches_filter: bool,
}

impl CashFlowEntryLine {
    /// Signed cash impact of this line: debit increases cash (`+amount`),
    /// credit decreases cash (`-amount`).
    pub fn signed_cash_delta(&self) -> Result<Cents, LedgerError> {
        match self.side {
            Side::Debit => Ok(self.amount),
            Side::Credit => self
                .amount
                .0
                .checked_neg()
                .map(Cents)
                .ok_or(LedgerError::AmountOverflow),
        }
    }
}

/// One counterpart's weight for pro-rata splitting of a cash line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitWeight<'a> {
    pub account_id: Uuid,
    pub account_number: &'a str,
    pub weight: Cents,
}

/// One non-zero allocated piece of a cash line after pro-rata splitting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitAllocation {
    pub account_id: Uuid,
    /// Signed cash amount (positive = inflow, negative = outflow).
    pub amount: Cents,
}

/// Splits `cash_delta` (signed: positive for inflow, negative for outflow) pro
/// rata across `counterparts` in integer cents using the largest-remainder
/// method.
///
/// Duplicate `account_id` entries in `counterparts` are summed before
/// splitting. Ties in remainder break deterministically by `account_number`
/// ascending, then `account_id` ascending.
///
/// Zero-cent allocations are omitted. When `counterparts` contains at least one
/// positive weight and `cash_delta != 0`, the sum of returned allocation
/// amounts is guaranteed to equal `cash_delta` exactly.
pub fn split_pro_rata(
    cash_delta: Cents,
    counterparts: &[SplitWeight<'_>],
) -> Result<Vec<SplitAllocation>, LedgerError> {
    if cash_delta.is_zero() || counterparts.is_empty() {
        return Ok(Vec::new());
    }

    let abs_signed = cash_delta.0.checked_abs().ok_or(LedgerError::AmountOverflow)?;
    let total_abs = abs_signed as u64;
    let is_inflow = cash_delta.is_positive();

    // Aggregate counterpart weights by account_id so multiple lines to the same
    // account receive one exact proportion and deterministic ordering is unique.
    let mut by_account: HashMap<Uuid, (&str, Cents)> = HashMap::new();
    for cp in counterparts {
        if !cp.weight.is_positive() {
            continue;
        }
        let entry = by_account
            .entry(cp.account_id)
            .or_insert((cp.account_number, Cents::ZERO));
        entry.1 = entry.1.checked_add(cp.weight).ok_or(LedgerError::AmountOverflow)?;
    }

    if by_account.is_empty() {
        return Ok(Vec::new());
    }

    let mut total_weight: u128 = 0;
    for (_, weight) in by_account.values() {
        total_weight = total_weight
            .checked_add(weight.0 as u128)
            .ok_or(LedgerError::AmountOverflow)?;
    }

    struct Share<'a> {
        account_id: Uuid,
        account_number: &'a str,
        base: u64,
        rem: u128,
    }

    let mut shares: Vec<Share<'_>> = Vec::with_capacity(by_account.len());
    let mut allocated: u64 = 0;
    for (account_id, (account_number, weight)) in by_account {
        let num = (total_abs as u128) * (weight.0 as u128);
        let base = (num / total_weight) as u64;
        let rem = num % total_weight;
        allocated = allocated.checked_add(base).ok_or(LedgerError::AmountOverflow)?;
        shares.push(Share {
            account_id,
            account_number,
            base,
            rem,
        });
    }

    // Largest-remainder distribution: higher remainder first, then deterministic
    // tie-break by account_number ascending, then account_id ascending.
    shares.sort_by(|a, b| {
        (Reverse(a.rem), a.account_number, a.account_id).cmp(&(Reverse(b.rem), b.account_number, b.account_id))
    });

    let leftover = (total_abs - allocated) as usize;
    debug_assert!(leftover < shares.len());
    for share in shares.iter_mut().take(leftover) {
        share.base += 1;
    }

    // Return allocations in deterministic account order, omitting zero shares.
    shares.sort_by(|a, b| (a.account_number, a.account_id).cmp(&(b.account_number, b.account_id)));

    let mut out = Vec::with_capacity(shares.len());
    for share in shares {
        if share.base == 0 {
            continue;
        }
        let signed = if is_inflow {
            Cents(share.base as i64)
        } else {
            Cents(-(share.base as i64))
        };
        out.push(SplitAllocation {
            account_id: share.account_id,
            amount: signed,
        });
    }

    Ok(out)
}

/// Per-account cash flow summary inside one [`CashFlowBucket`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashFlowAccountRow {
    pub account_id: Uuid,
    pub account_number: String,
    pub account_name: String,
    pub account_type: AccountType,
    pub sub_type: Option<AccountSubType>,
    pub cash_flow_category: Option<CashFlowCategory>,
    pub active: bool,
    pub inflows: Cents,
    pub outflows: Cents,
    pub net: Cents,
}

/// Totals and per-account breakdown for one cash flow section
/// (`operating`, `investing`, `financing`, or `other`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashFlowBucket {
    pub inflows: Cents,
    pub outflows: Cents,
    pub net: Cents,
    pub accounts: Vec<CashFlowAccountRow>,
}

/// Direct-method Cash Flow Statement over `from..=to` (inclusive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashFlowReport {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub method: CashFlowMethod,
    pub operating: CashFlowBucket,
    pub investing: CashFlowBucket,
    pub financing: CashFlowBucket,
    pub other: CashFlowBucket,
    pub net_change: Cents,
    pub cash_start: Cents,
    pub cash_end: Cents,
    pub in_balance: bool,
    pub warnings: Vec<String>,
}

/// Default Cash Flow date range for `today`: first day of `today`'s month
/// through `today` inclusive (matching `report.profit_loss`).
pub fn default_date_range(today: NaiveDate) -> (NaiveDate, NaiveDate) {
    let from = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).expect("day 1 of any valid month is valid");
    (from, today)
}

#[derive(Default)]
struct BucketAccumulator {
    inflows: Cents,
    outflows: Cents,
    per_account: HashMap<Uuid, (Cents, Cents)>,
}

impl BucketAccumulator {
    fn record(&mut self, account_id: Uuid, signed_amount: Cents) -> Result<(), LedgerError> {
        if signed_amount.is_zero() {
            return Ok(());
        }
        let entry = self.per_account.entry(account_id).or_insert((Cents::ZERO, Cents::ZERO));
        if signed_amount.is_positive() {
            self.inflows = self
                .inflows
                .checked_add(signed_amount)
                .ok_or(LedgerError::AmountOverflow)?;
            entry.0 = entry.0.checked_add(signed_amount).ok_or(LedgerError::AmountOverflow)?;
        } else {
            let outflow = signed_amount
                .0
                .checked_abs()
                .map(Cents)
                .ok_or(LedgerError::AmountOverflow)?;
            self.outflows = self.outflows.checked_add(outflow).ok_or(LedgerError::AmountOverflow)?;
            entry.1 = entry.1.checked_add(outflow).ok_or(LedgerError::AmountOverflow)?;
        }
        Ok(())
    }

    fn finish(self, account_map: &HashMap<Uuid, &CashFlowAccount>) -> Result<CashFlowBucket, LedgerError> {
        let mut rows: Vec<CashFlowAccountRow> = Vec::with_capacity(self.per_account.len());
        for (account_id, (inflows, outflows)) in self.per_account {
            if inflows.is_zero() && outflows.is_zero() {
                continue;
            }
            let acct = account_map
                .get(&account_id)
                .copied()
                .ok_or(LedgerError::UnknownAccount { account_id })?;
            let net = inflows.checked_sub(outflows).ok_or(LedgerError::AmountOverflow)?;
            rows.push(CashFlowAccountRow {
                account_id: acct.id,
                account_number: acct.number.clone(),
                account_name: acct.name.clone(),
                account_type: acct.account_type,
                sub_type: acct.sub_type,
                cash_flow_category: acct.cash_flow_category,
                active: acct.active,
                inflows,
                outflows,
                net,
            });
        }
        rows.sort_by(|a, b| (a.account_number.as_str(), a.account_id).cmp(&(b.account_number.as_str(), b.account_id)));

        let net = self
            .inflows
            .checked_sub(self.outflows)
            .ok_or(LedgerError::AmountOverflow)?;
        Ok(CashFlowBucket {
            inflows: self.inflows,
            outflows: self.outflows,
            net,
            accounts: rows,
        })
    }
}

/// Computes the direct-method Cash Flow Statement for `from..=to` (inclusive)
/// from entry-grouped posted/reversed lines and starting/ending cash balances.
///
/// For each matching cash line in `from..=to`:
/// - Non-cash lines in the same entry on the **opposite side** of the cash line
///   are preferred as counterparts (so e.g. a cash down payment alongside a
///   loan on a fixed-asset purchase attributes the cash outflow to the asset,
///   and a cash receipt net of a merchant fee attributes the cash inflow to
///   revenue).
/// - If no opposite-side non-cash lines exist (for example, a multi-cash entry
///   with a non-cash line on the same side), all non-cash lines in the entry
///   are used as counterparts.
/// - When non-cash counterparts exist, the cash line is split pro rata in
///   integer cents via [`split_pro_rata`], and each share is placed in the
///   section determined by [`classify_counterpart`] for that counterpart.
/// - When an entry has no non-cash lines (e.g. a bank-to-bank transfer), the
///   cash line is placed in `other` under the cash account itself.
pub fn cash_flow(
    lines: &[CashFlowEntryLine],
    accounts: &[CashFlowAccount],
    from: NaiveDate,
    to: NaiveDate,
    cash_start: Cents,
    cash_end: Cents,
) -> Result<CashFlowReport, LedgerError> {
    if to < from {
        return Err(LedgerError::InvalidPeriodRange {
            start_date: from,
            end_date: to,
        });
    }

    let account_map: HashMap<Uuid, &CashFlowAccount> = accounts.iter().map(|a| (a.id, a)).collect();

    // Group eligible posted/reversed lines within `from..=to` by journal entry.
    let mut by_entry: BTreeMap<Uuid, Vec<&CashFlowEntryLine>> = BTreeMap::new();
    for line in lines {
        if !matches!(line.status, EntryStatus::Posted | EntryStatus::Reversed) {
            continue;
        }
        if line.date < from || line.date > to {
            continue;
        }
        if !account_map.contains_key(&line.account_id) {
            return Err(LedgerError::UnknownAccount {
                account_id: line.account_id,
            });
        }
        by_entry.entry(line.journal_entry_id).or_default().push(line);
    }

    let mut operating = BucketAccumulator::default();
    let mut investing = BucketAccumulator::default();
    let mut financing = BucketAccumulator::default();
    let mut other = BucketAccumulator::default();

    for entry_lines in by_entry.values() {
        let mut cash_lines = Vec::new();
        let mut non_cash_lines = Vec::new();
        for &line in entry_lines {
            let acct = account_map[&line.account_id];
            if acct.is_cash_account() {
                if line.matches_filter {
                    cash_lines.push(line);
                }
            } else {
                non_cash_lines.push(line);
            }
        }

        if cash_lines.is_empty() {
            continue;
        }

        for cash_line in cash_lines {
            let delta = cash_line.signed_cash_delta()?;
            if delta.is_zero() {
                continue;
            }

            if non_cash_lines.is_empty() {
                // Inter-cash movement (e.g. bank-to-bank transfer): classify as
                // `other` under the cash account itself.
                other.record(cash_line.account_id, delta)?;
                continue;
            }

            let opposite = cash_line.side.flip();
            let opposite_weights: Vec<SplitWeight<'_>> = non_cash_lines
                .iter()
                .filter(|l| l.side == opposite && l.amount.is_positive())
                .map(|l| {
                    let acct = account_map[&l.account_id];
                    SplitWeight {
                        account_id: acct.id,
                        account_number: acct.number.as_str(),
                        weight: l.amount,
                    }
                })
                .collect();

            let weights: Vec<SplitWeight<'_>> = if !opposite_weights.is_empty() {
                opposite_weights
            } else {
                non_cash_lines
                    .iter()
                    .filter(|l| l.amount.is_positive())
                    .map(|l| {
                        let acct = account_map[&l.account_id];
                        SplitWeight {
                            account_id: acct.id,
                            account_number: acct.number.as_str(),
                            weight: l.amount,
                        }
                    })
                    .collect()
            };

            if weights.is_empty() {
                other.record(cash_line.account_id, delta)?;
                continue;
            }

            let allocations = split_pro_rata(delta, &weights)?;
            for alloc in allocations {
                let acct = account_map[&alloc.account_id];
                let bucket = match classify_counterpart(acct) {
                    CashFlowSection::Operating => &mut operating,
                    CashFlowSection::Investing => &mut investing,
                    CashFlowSection::Financing => &mut financing,
                    CashFlowSection::Other => &mut other,
                };
                bucket.record(alloc.account_id, alloc.amount)?;
            }
        }
    }

    let operating = operating.finish(&account_map)?;
    let investing = investing.finish(&account_map)?;
    let financing = financing.finish(&account_map)?;
    let other = other.finish(&account_map)?;

    let net_change = operating
        .net
        .checked_add(investing.net)
        .and_then(|v| v.checked_add(financing.net))
        .and_then(|v| v.checked_add(other.net))
        .ok_or(LedgerError::AmountOverflow)?;

    let balance_change = cash_end.checked_sub(cash_start).ok_or(LedgerError::AmountOverflow)?;
    let in_balance = net_change == balance_change;

    let mut warnings = Vec::new();
    if !in_balance {
        warnings.push(format!(
            "cash flow out of balance: net_change ({}) != cash_end - cash_start ({})",
            net_change.0, balance_change.0
        ));
    }

    Ok(CashFlowReport {
        from,
        to,
        method: CashFlowMethod::Direct,
        operating,
        investing,
        financing,
        other,
        net_change,
        cash_start,
        cash_end,
        in_balance,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn acct(
        id: u128,
        number: &str,
        name: &str,
        account_type: AccountType,
        sub_type: Option<AccountSubType>,
        cash_flow_category: Option<CashFlowCategory>,
        active: bool,
    ) -> CashFlowAccount {
        CashFlowAccount {
            id: Uuid::from_u128(id),
            number: number.to_owned(),
            name: name.to_owned(),
            account_type,
            sub_type,
            cash_flow_category,
            active,
        }
    }

    fn line(entry_id: u128, account_id: u128, side: Side, amount: i64, date: NaiveDate) -> CashFlowEntryLine {
        CashFlowEntryLine {
            journal_entry_id: Uuid::from_u128(entry_id),
            account_id: Uuid::from_u128(account_id),
            side,
            amount: Cents(amount),
            date,
            status: EntryStatus::Posted,
            entry_type: EntryType::Standard,
            matches_filter: true,
        }
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn classify_counterpart_rules_and_overrides() {
        // Explicit override always wins.
        let ap_op = acct(
            1,
            "2010",
            "AP",
            AccountType::Liability,
            Some(AccountSubType::AccountsPayable),
            Some(CashFlowCategory::Operating),
            true,
        );
        assert_eq!(classify_counterpart(&ap_op), CashFlowSection::Operating);

        let fa_op = acct(
            2,
            "1510",
            "Supplies",
            AccountType::Asset,
            Some(AccountSubType::FixedAsset),
            Some(CashFlowCategory::Operating),
            true,
        );
        assert_eq!(classify_counterpart(&fa_op), CashFlowSection::Operating);

        let rev_fin = acct(
            3,
            "4010",
            "Special Rev",
            AccountType::Revenue,
            Some(AccountSubType::Income),
            Some(CashFlowCategory::Financing),
            true,
        );
        assert_eq!(classify_counterpart(&rev_fin), CashFlowSection::Financing);

        // Revenue and Expense -> Operating.
        let rev = acct(
            4,
            "4010",
            "Rev",
            AccountType::Revenue,
            Some(AccountSubType::Income),
            None,
            true,
        );
        let exp = acct(
            5,
            "5010",
            "Exp",
            AccountType::Expense,
            Some(AccountSubType::Rent),
            None,
            true,
        );
        let rev_none = acct(6, "4020", "Rev", AccountType::Revenue, None, None, true);
        assert_eq!(classify_counterpart(&rev), CashFlowSection::Operating);
        assert_eq!(classify_counterpart(&exp), CashFlowSection::Operating);
        assert_eq!(classify_counterpart(&rev_none), CashFlowSection::Operating);

        // FixedAsset and Intangible -> Investing.
        let fa = acct(
            7,
            "1510",
            "Equip",
            AccountType::Asset,
            Some(AccountSubType::FixedAsset),
            None,
            true,
        );
        let intang = acct(
            8,
            "1610",
            "Patents",
            AccountType::Asset,
            Some(AccountSubType::Intangible),
            None,
            true,
        );
        assert_eq!(classify_counterpart(&fa), CashFlowSection::Investing);
        assert_eq!(classify_counterpart(&intang), CashFlowSection::Investing);

        // Equity and LongTermLoan / owner sub-types -> Financing.
        let eq = acct(9, "3010", "Equity", AccountType::Equity, None, None, true);
        let loan = acct(
            10,
            "2510",
            "Loan",
            AccountType::Liability,
            Some(AccountSubType::LongTermLoan),
            None,
            true,
        );
        let draws = acct(
            11,
            "3020",
            "Draws",
            AccountType::Equity,
            Some(AccountSubType::Draws),
            None,
            true,
        );
        let contrib = acct(
            12,
            "3030",
            "Contrib",
            AccountType::Equity,
            Some(AccountSubType::Contributions),
            None,
            true,
        );
        let re = acct(
            13,
            "3040",
            "RE",
            AccountType::Equity,
            Some(AccountSubType::RetainedEarnings),
            None,
            true,
        );
        assert_eq!(classify_counterpart(&eq), CashFlowSection::Financing);
        assert_eq!(classify_counterpart(&loan), CashFlowSection::Financing);
        assert_eq!(classify_counterpart(&draws), CashFlowSection::Financing);
        assert_eq!(classify_counterpart(&contrib), CashFlowSection::Financing);
        assert_eq!(classify_counterpart(&re), CashFlowSection::Financing);

        // Other asset/liability sub-types -> Other.
        let ar = acct(
            14,
            "1200",
            "AR",
            AccountType::Asset,
            Some(AccountSubType::AccountsReceivable),
            None,
            true,
        );
        let ap = acct(
            15,
            "2010",
            "AP",
            AccountType::Liability,
            Some(AccountSubType::AccountsPayable),
            None,
            true,
        );
        let stl = acct(
            16,
            "2400",
            "ST Loan",
            AccountType::Liability,
            Some(AccountSubType::ShortTermLoan),
            None,
            true,
        );
        assert_eq!(classify_counterpart(&ar), CashFlowSection::Operating);
        assert_eq!(classify_counterpart(&ap), CashFlowSection::Operating);
        assert_eq!(classify_counterpart(&stl), CashFlowSection::Financing);
    }

    #[test]
    fn split_pro_rata_largest_remainder_and_deterministic_ties() {
        // $1.00 split equally 3 ways -> 34, 33, 33 with tie broken by account_number then id.
        let id_a = Uuid::from_u128(10);
        let id_b = Uuid::from_u128(20);
        let id_c = Uuid::from_u128(5);
        let weights = [
            SplitWeight {
                account_id: id_b,
                account_number: "5020",
                weight: Cents(100),
            },
            SplitWeight {
                account_id: id_a,
                account_number: "5010",
                weight: Cents(100),
            },
            SplitWeight {
                account_id: id_c,
                account_number: "5010",
                weight: Cents(100),
            },
        ];
        // For account_number "5010", id_c (5) < id_a (10), so id_c gets the extra cent.
        let allocs = split_pro_rata(Cents(-100), &weights).unwrap();
        assert_eq!(
            allocs,
            vec![
                SplitAllocation {
                    account_id: id_c,
                    amount: Cents(-34)
                },
                SplitAllocation {
                    account_id: id_a,
                    amount: Cents(-33)
                },
                SplitAllocation {
                    account_id: id_b,
                    amount: Cents(-33)
                },
            ]
        );

        // Remainder ordering beats account_number: weights 1 and 2 on $0.01 (1 cent)
        // -> weight 2 has remainder 2 > remainder 1, so weight 2 gets the cent even
        // though its account number is higher.
        let w2 = [
            SplitWeight {
                account_id: id_a,
                account_number: "1000",
                weight: Cents(1),
            },
            SplitWeight {
                account_id: id_b,
                account_number: "9000",
                weight: Cents(2),
            },
        ];
        let allocs2 = split_pro_rata(Cents(1), &w2).unwrap();
        assert_eq!(
            allocs2,
            vec![SplitAllocation {
                account_id: id_b,
                amount: Cents(1)
            }]
        );

        // Duplicate account_id lines are aggregated before splitting.
        let dup = [
            SplitWeight {
                account_id: id_a,
                account_number: "4010",
                weight: Cents(100),
            },
            SplitWeight {
                account_id: id_a,
                account_number: "4010",
                weight: Cents(100),
            },
            SplitWeight {
                account_id: id_b,
                account_number: "5010",
                weight: Cents(100),
            },
        ];
        // 101 * (2/3) = 67.33 (rem 1), 101 * (1/3) = 33.67 (rem 2) -> id_b gets 34, id_a gets 67.
        let allocs3 = split_pro_rata(Cents(101), &dup).unwrap();
        assert_eq!(
            allocs3,
            vec![
                SplitAllocation {
                    account_id: id_a,
                    amount: Cents(67)
                },
                SplitAllocation {
                    account_id: id_b,
                    amount: Cents(34)
                },
            ]
        );
    }

    #[test]
    fn compound_entry_splits_pro_rata_across_categories_and_respects_per_account_override() {
        let accounts = vec![
            acct(
                1,
                "1010",
                "Cash",
                AccountType::Asset,
                Some(AccountSubType::Cash),
                None,
                true,
            ),
            acct(
                2,
                "5010",
                "Rent",
                AccountType::Expense,
                Some(AccountSubType::Rent),
                None,
                true,
            ),
            acct(
                3,
                "1510",
                "Equipment",
                AccountType::Asset,
                Some(AccountSubType::FixedAsset),
                None,
                true,
            ),
            acct(
                4,
                "2010",
                "AP Operating",
                AccountType::Liability,
                Some(AccountSubType::AccountsPayable),
                Some(CashFlowCategory::Operating),
                true,
            ),
        ];

        // Single compound payment of $1,000:
        // - $300 Rent (Operating)
        // - $500 Equipment (Investing)
        // - $200 AP with override=Operating (does NOT hijack Equipment!)
        let lines = vec![
            line(100, 1, Side::Credit, 100_000, d(2026, 2, 10)),
            line(100, 2, Side::Debit, 30_000, d(2026, 2, 10)),
            line(100, 3, Side::Debit, 50_000, d(2026, 2, 10)),
            line(100, 4, Side::Debit, 20_000, d(2026, 2, 10)),
        ];

        let r = cash_flow(
            &lines,
            &accounts,
            d(2026, 2, 1),
            d(2026, 2, 28),
            Cents(200_000),
            Cents(100_000),
        )
        .unwrap();
        assert!(r.in_balance);
        assert!(r.warnings.is_empty());
        assert_eq!(r.operating.outflows, Cents(50_000));
        assert_eq!(r.operating.net, Cents(-50_000));
        assert_eq!(r.operating.accounts.len(), 2);
        assert_eq!(r.operating.accounts[0].account_number, "2010");
        assert_eq!(r.operating.accounts[0].outflows, Cents(20_000));
        assert_eq!(r.operating.accounts[1].account_number, "5010");
        assert_eq!(r.operating.accounts[1].outflows, Cents(30_000));

        assert_eq!(r.investing.outflows, Cents(50_000));
        assert_eq!(r.investing.net, Cents(-50_000));
        assert_eq!(r.investing.accounts.len(), 1);
        assert_eq!(r.investing.accounts[0].account_number, "1510");

        assert_eq!(r.financing.net, Cents::ZERO);
        assert_eq!(r.other.net, Cents::ZERO);
        assert_eq!(r.net_change, Cents(-100_000));
    }

    #[test]
    fn opposite_side_counterparts_preferred_and_same_side_fallback_works() {
        let accounts = vec![
            acct(
                1,
                "1010",
                "Cash",
                AccountType::Asset,
                Some(AccountSubType::Cash),
                None,
                true,
            ),
            acct(
                2,
                "1020",
                "Bank",
                AccountType::Asset,
                Some(AccountSubType::Bank),
                None,
                true,
            ),
            acct(
                3,
                "1510",
                "Equipment",
                AccountType::Asset,
                Some(AccountSubType::FixedAsset),
                None,
                true,
            ),
            acct(
                4,
                "2510",
                "Bank Loan",
                AccountType::Liability,
                Some(AccountSubType::LongTermLoan),
                None,
                true,
            ),
            acct(
                5,
                "4010",
                "Revenue",
                AccountType::Revenue,
                Some(AccountSubType::Income),
                None,
                true,
            ),
            acct(
                6,
                "5020",
                "Merchant Fee",
                AccountType::Expense,
                Some(AccountSubType::OtherExpense),
                None,
                true,
            ),
        ];

        // Entry 1: Buy $10,000 equipment with $2,000 cash down + $8,000 loan.
        // Cash Credit $2,000 -> opposite side is Equipment Debit $10,000 (Investing), NOT Loan.
        // Entry 2: Collect $97 cash + $3 merchant fee for $100 revenue.
        // Cash Debit $97 -> opposite side is Revenue Credit $100 (Operating inflow $97).
        // Entry 3: Dr Bank $1,000, Cr Cash $400, Cr Revenue $600.
        // Bank Debit $1,000 -> opposite side Revenue (+$1,000).
        // Cash Credit $400 -> no Debit non-cash, falls back to all non-cash -> Revenue (-$400).
        let lines = vec![
            line(1, 3, Side::Debit, 1_000_000, d(2026, 2, 5)),
            line(1, 1, Side::Credit, 200_000, d(2026, 2, 5)),
            line(1, 4, Side::Credit, 800_000, d(2026, 2, 5)),
            line(2, 1, Side::Debit, 9_700, d(2026, 2, 6)),
            line(2, 6, Side::Debit, 300, d(2026, 2, 6)),
            line(2, 5, Side::Credit, 10_000, d(2026, 2, 6)),
            line(3, 2, Side::Debit, 100_000, d(2026, 2, 7)),
            line(3, 1, Side::Credit, 40_000, d(2026, 2, 7)),
            line(3, 5, Side::Credit, 60_000, d(2026, 2, 7)),
        ];

        // Net cash change = -200_000 + 9_700 + 100_000 - 40_000 = -130_300
        let r = cash_flow(
            &lines,
            &accounts,
            d(2026, 2, 1),
            d(2026, 2, 28),
            Cents(500_000),
            Cents(369_700),
        )
        .unwrap();
        assert!(r.in_balance);
        assert_eq!(r.investing.outflows, Cents(200_000));
        assert_eq!(r.financing.inflows, Cents::ZERO);
        assert_eq!(r.financing.outflows, Cents::ZERO);
        assert_eq!(r.operating.inflows, Cents(109_700)); // 9_700 + 100_000
        assert_eq!(r.operating.outflows, Cents(40_000));
        assert_eq!(r.operating.net, Cents(69_700));
        assert_eq!(r.net_change, Cents(-130_300));
    }

    #[test]
    fn out_of_balance_sets_flag_and_emits_warning() {
        let accounts = vec![
            acct(
                1,
                "1010",
                "Cash",
                AccountType::Asset,
                Some(AccountSubType::Cash),
                None,
                true,
            ),
            acct(
                2,
                "4010",
                "Rev",
                AccountType::Revenue,
                Some(AccountSubType::Income),
                None,
                true,
            ),
        ];
        let lines = vec![
            line(1, 1, Side::Debit, 10_000, d(2026, 2, 5)),
            line(1, 2, Side::Credit, 10_000, d(2026, 2, 5)),
        ];
        let r = cash_flow(&lines, &accounts, d(2026, 2, 1), d(2026, 2, 28), Cents(0), Cents(9_999)).unwrap();
        assert!(!r.in_balance);
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].contains("out of balance"));
    }

    #[test]
    fn inactive_cash_account_with_activity_included_and_invalid_range_rejected() {
        let accounts = vec![
            acct(
                1,
                "1010",
                "Old Bank",
                AccountType::Asset,
                Some(AccountSubType::Bank),
                None,
                false,
            ),
            acct(
                2,
                "4010",
                "Rev",
                AccountType::Revenue,
                Some(AccountSubType::Income),
                None,
                false,
            ),
        ];
        let lines = vec![
            line(1, 1, Side::Debit, 25_000, d(2026, 2, 10)),
            line(1, 2, Side::Credit, 25_000, d(2026, 2, 10)),
        ];
        let r = cash_flow(
            &lines,
            &accounts,
            d(2026, 2, 1),
            d(2026, 2, 28),
            Cents(10_000),
            Cents(35_000),
        )
        .unwrap();
        assert!(r.in_balance);
        assert_eq!(r.operating.inflows, Cents(25_000));
        assert!(!r.operating.accounts[0].active);

        assert_eq!(
            cash_flow(
                &lines,
                &accounts,
                d(2026, 3, 1),
                d(2026, 2, 1),
                Cents::ZERO,
                Cents::ZERO
            )
            .unwrap_err(),
            LedgerError::InvalidPeriodRange {
                start_date: d(2026, 3, 1),
                end_date: d(2026, 2, 1),
            }
        );
    }

    proptest! {
        #[test]
        fn split_pro_rata_always_sums_to_cash_delta_and_is_order_independent(
            delta in -10_000_000i64..=10_000_000i64,
            raw_weights in prop::collection::vec((1u128..=8u128, 1i64..=1_000_000i64), 1..15),
        ) {
            let cash_delta = Cents(delta);
            let numbers: Vec<String> = raw_weights.iter().map(|(id, _)| format!("{}", 1000 + (*id % 4))).collect();
            let weights: Vec<SplitWeight<'_>> = raw_weights
                .iter()
                .zip(numbers.iter())
                .map(|((id, w), num)| SplitWeight {
                    account_id: Uuid::from_u128(*id),
                    account_number: num.as_str(),
                    weight: Cents(*w),
                })
                .collect();

            let allocs = split_pro_rata(cash_delta, &weights).unwrap();
            let sum: Cents = allocs.iter().map(|a| a.amount).sum();
            prop_assert_eq!(sum, cash_delta);

            for a in &allocs {
                prop_assert!(!a.amount.is_zero());
                prop_assert_eq!(a.amount.0.signum(), cash_delta.0.signum());
            }

            // Reversing input order must yield identical allocations.
            let mut reversed = weights.clone();
            reversed.reverse();
            let allocs_rev = split_pro_rata(cash_delta, &reversed).unwrap();
            prop_assert_eq!(allocs, allocs_rev);
        }

        #[test]
        fn cash_flow_always_ties_and_bucket_rows_sum_to_bucket_totals(
            entries in prop::collection::vec(
                (
                    1u32..=28u32, // day in Feb 2026
                    prop_oneof![Just(Side::Debit), Just(Side::Credit)],
                    1i64..=50_000i64,
                    prop::collection::vec((2usize..=7usize, 1i64..=50_000i64), 0..5),
                    prop::bool::ANY,
                ),
                0..25
            ),
            opening_cash in -500_000i64..=500_000i64,
        ) {
            let accounts = vec![
                acct(1, "1010", "Cash", AccountType::Asset, Some(AccountSubType::Cash), None, true),
                acct(2, "1020", "Bank", AccountType::Asset, Some(AccountSubType::Bank), None, false),
                acct(3, "4010", "Revenue", AccountType::Revenue, Some(AccountSubType::Income), None, true),
                acct(4, "5010", "Rent", AccountType::Expense, Some(AccountSubType::Rent), None, true),
                acct(5, "1510", "Equipment", AccountType::Asset, Some(AccountSubType::FixedAsset), None, true),
                acct(6, "2510", "Loan", AccountType::Liability, Some(AccountSubType::LongTermLoan), None, true),
                acct(7, "2010", "AP", AccountType::Liability, Some(AccountSubType::AccountsPayable), Some(CashFlowCategory::Operating), true),
            ];

            let mut lines = Vec::new();
            let mut cash_delta_total = Cents::ZERO;

            for (idx, (day, cash_side, cash_amt, cps, is_reversed)) in entries.into_iter().enumerate() {
                let entry_id = (idx as u128) + 1;
                let date = d(2026, 2, day);
                let status = if is_reversed { EntryStatus::Reversed } else { EntryStatus::Posted };
                lines.push(CashFlowEntryLine {
                    journal_entry_id: Uuid::from_u128(entry_id),
                    account_id: Uuid::from_u128(1),
                    side: cash_side,
                    amount: Cents(cash_amt),
                    date,
                    status,
                    entry_type: EntryType::Standard,
                    matches_filter: true,
                });
                cash_delta_total += match cash_side {
                    Side::Debit => Cents(cash_amt),
                    Side::Credit => Cents(-cash_amt),
                };

                if cps.is_empty() {
                    // Inter-cash transfer against Bank (account 2).
                    lines.push(CashFlowEntryLine {
                        journal_entry_id: Uuid::from_u128(entry_id),
                        account_id: Uuid::from_u128(2),
                        side: cash_side.flip(),
                        amount: Cents(cash_amt),
                        date,
                        status,
                        entry_type: EntryType::Standard,
                        matches_filter: true,
                    });
                    cash_delta_total += match cash_side.flip() {
                        Side::Debit => Cents(cash_amt),
                        Side::Credit => Cents(-cash_amt),
                    };
                } else {
                    for (cp_acct, cp_amt) in cps {
                        let cp_id = cp_acct as u128;
                        lines.push(CashFlowEntryLine {
                            journal_entry_id: Uuid::from_u128(entry_id),
                            account_id: Uuid::from_u128(cp_id),
                            side: cash_side.flip(),
                            amount: Cents(cp_amt),
                            date,
                            status,
                            entry_type: EntryType::Standard,
                            matches_filter: true,
                        });
                        if cp_id == 2 {
                            cash_delta_total += match cash_side.flip() {
                                Side::Debit => Cents(cp_amt),
                                Side::Credit => Cents(-cp_amt),
                            };
                        }
                    }
                }
            }

            let cash_start = Cents(opening_cash);
            let cash_end = cash_start + cash_delta_total;
            let report = cash_flow(&lines, &accounts, d(2026, 2, 1), d(2026, 2, 28), cash_start, cash_end).unwrap();

            prop_assert!(report.in_balance);
            prop_assert!(report.warnings.is_empty());
            prop_assert_eq!(report.net_change, cash_end - cash_start);
            prop_assert_eq!(
                report.net_change,
                report.operating.net + report.investing.net + report.financing.net + report.other.net
            );

            for bucket in [&report.operating, &report.investing, &report.financing, &report.other] {
                prop_assert_eq!(bucket.net, bucket.inflows - bucket.outflows);
                let row_in: Cents = bucket.accounts.iter().map(|r| r.inflows).sum();
                let row_out: Cents = bucket.accounts.iter().map(|r| r.outflows).sum();
                let row_net: Cents = bucket.accounts.iter().map(|r| r.net).sum();
                prop_assert_eq!(row_in, bucket.inflows);
                prop_assert_eq!(row_out, bucket.outflows);
                prop_assert_eq!(row_net, bucket.net);
                for row in &bucket.accounts {
                    prop_assert!(!row.inflows.is_zero() || !row.outflows.is_zero());
                    prop_assert_eq!(row.net, row.inflows - row.outflows);
                }
            }
        }
    }
}
