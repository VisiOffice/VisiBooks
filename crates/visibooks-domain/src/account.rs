//! Chart of accounts: account types, sub-types, normal balance side,
//! auto-numbering and intercompany tag rules. Pure domain logic, no I/O.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::Cents;

/// Step used by [`next_available_number`] before falling back to step-1 gap filling.
pub const NUMBER_STEP: u32 = 10;

/// One of the five fundamental accounting categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountType {
    Asset,
    Liability,
    Equity,
    Revenue,
    Expense,
}

impl AccountType {
    pub const ALL: [AccountType; 5] = [
        AccountType::Asset,
        AccountType::Liability,
        AccountType::Equity,
        AccountType::Revenue,
        AccountType::Expense,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AccountType::Asset => "asset",
            AccountType::Liability => "liability",
            AccountType::Equity => "equity",
            AccountType::Revenue => "revenue",
            AccountType::Expense => "expense",
        }
    }

    pub fn parse(s: &str) -> Option<AccountType> {
        Some(match s {
            "asset" => AccountType::Asset,
            "liability" => AccountType::Liability,
            "equity" => AccountType::Equity,
            "revenue" => AccountType::Revenue,
            "expense" => AccountType::Expense,
            _ => return None,
        })
    }

    /// Default normal balance side when not explicitly overridden (e.g. contra
    /// assets and owner draws override this explicitly).
    pub fn default_normal_balance(self) -> NormalBalance {
        match self {
            AccountType::Asset | AccountType::Expense => NormalBalance::Debit,
            AccountType::Liability | AccountType::Equity | AccountType::Revenue => NormalBalance::Credit,
        }
    }

    /// Base of the auto-numbering range (`base..=base+999`).
    pub fn number_base(self) -> u32 {
        match self {
            AccountType::Asset => 1000,
            AccountType::Liability => 2000,
            AccountType::Equity => 3000,
            AccountType::Revenue => 4000,
            AccountType::Expense => 5000,
        }
    }

    /// Inclusive `(base, ceiling)` range for auto-numbering.
    pub fn number_range(self) -> (u32, u32) {
        let base = self.number_base();
        (base, base + 999)
    }

    /// Sub-types allowed for this account type.
    pub fn valid_sub_types(self) -> &'static [AccountSubType] {
        use AccountSubType::*;
        match self {
            AccountType::Asset => &[
                Cash,
                Bank,
                AccountsReceivable,
                Inventory,
                Prepaid,
                FixedAsset,
                Intangible,
                ContraAsset,
                Clearing,
                OtherAsset,
            ],
            AccountType::Liability => &[
                AccountsPayable,
                CreditCard,
                Payroll,
                TaxPayable,
                ShortTermLoan,
                LongTermLoan,
                OtherLiability,
            ],
            AccountType::Equity => &[OwnersEquity, Contributions, Draws, RetainedEarnings],
            AccountType::Revenue => &[Income, OtherIncome],
            AccountType::Expense => &[
                Cogs,
                InventoryAdjustment,
                Payroll,
                Rent,
                Software,
                Marketing,
                ProfessionalFees,
                Interest,
                Tax,
                OtherExpense,
            ],
        }
    }
}

impl fmt::Display for AccountType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AccountType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "account_type",
            value: s.to_owned(),
        })
    }
}

/// Which side increases an account's balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NormalBalance {
    Debit,
    Credit,
}

impl NormalBalance {
    pub fn as_str(self) -> &'static str {
        match self {
            NormalBalance::Debit => "debit",
            NormalBalance::Credit => "credit",
        }
    }

    pub fn parse(s: &str) -> Option<NormalBalance> {
        Some(match s {
            "debit" => NormalBalance::Debit,
            "credit" => NormalBalance::Credit,
            _ => return None,
        })
    }

    /// Balance signed in this account's normal direction: positive when
    /// activity lies on the normal side.
    ///
    /// Seam for issue #16 (journal lines) and reports.
    pub fn signed_balance(self, debits: Cents, credits: Cents) -> Cents {
        match self {
            NormalBalance::Debit => debits - credits,
            NormalBalance::Credit => credits - debits,
        }
    }

    /// Converts a raw `SUM(debit - credit)` balance into the account's normal
    /// direction.
    ///
    /// Seam for issue #16 (journal lines) and reports.
    pub fn from_debit_minus_credit(self, raw: Cents) -> Cents {
        match self {
            NormalBalance::Debit => raw,
            NormalBalance::Credit => -raw,
        }
    }
}

impl fmt::Display for NormalBalance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NormalBalance {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "normal_balance",
            value: s.to_owned(),
        })
    }
}

/// Account sub-type, constrained by [`AccountType`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountSubType {
    // Asset
    Cash,
    Bank,
    AccountsReceivable,
    Inventory,
    Prepaid,
    FixedAsset,
    Intangible,
    ContraAsset,
    Clearing,
    OtherAsset,
    // Liability (note: Payroll is shared with Expense)
    AccountsPayable,
    CreditCard,
    Payroll,
    TaxPayable,
    ShortTermLoan,
    LongTermLoan,
    OtherLiability,
    // Equity
    OwnersEquity,
    Contributions,
    Draws,
    RetainedEarnings,
    // Revenue
    Income,
    OtherIncome,
    // Expense
    Cogs,
    InventoryAdjustment,
    Rent,
    Software,
    Marketing,
    ProfessionalFees,
    Interest,
    Tax,
    OtherExpense,
}

impl AccountSubType {
    pub fn as_str(self) -> &'static str {
        use AccountSubType::*;
        match self {
            Cash => "cash",
            Bank => "bank",
            AccountsReceivable => "accounts_receivable",
            Inventory => "inventory",
            Prepaid => "prepaid",
            FixedAsset => "fixed_asset",
            Intangible => "intangible",
            ContraAsset => "contra_asset",
            Clearing => "clearing",
            OtherAsset => "other_asset",
            AccountsPayable => "accounts_payable",
            CreditCard => "credit_card",
            Payroll => "payroll",
            TaxPayable => "tax_payable",
            ShortTermLoan => "short_term_loan",
            LongTermLoan => "long_term_loan",
            OtherLiability => "other_liability",
            OwnersEquity => "owners_equity",
            Contributions => "contributions",
            Draws => "draws",
            RetainedEarnings => "retained_earnings",
            Income => "income",
            OtherIncome => "other_income",
            Cogs => "cogs",
            InventoryAdjustment => "inventory_adjustment",
            Rent => "rent",
            Software => "software",
            Marketing => "marketing",
            ProfessionalFees => "professional_fees",
            Interest => "interest",
            Tax => "tax",
            OtherExpense => "other_expense",
        }
    }

    pub fn parse(s: &str) -> Option<AccountSubType> {
        use AccountSubType::*;
        Some(match s {
            "cash" => Cash,
            "bank" => Bank,
            "accounts_receivable" => AccountsReceivable,
            "inventory" => Inventory,
            "prepaid" => Prepaid,
            "fixed_asset" => FixedAsset,
            "intangible" => Intangible,
            "contra_asset" => ContraAsset,
            "clearing" => Clearing,
            "other_asset" => OtherAsset,
            "accounts_payable" => AccountsPayable,
            "credit_card" => CreditCard,
            "payroll" => Payroll,
            "tax_payable" => TaxPayable,
            "short_term_loan" => ShortTermLoan,
            "long_term_loan" => LongTermLoan,
            "other_liability" => OtherLiability,
            "owners_equity" => OwnersEquity,
            "contributions" => Contributions,
            "draws" => Draws,
            "retained_earnings" => RetainedEarnings,
            "income" => Income,
            "other_income" => OtherIncome,
            "cogs" => Cogs,
            "inventory_adjustment" => InventoryAdjustment,
            "rent" => Rent,
            "software" => Software,
            "marketing" => Marketing,
            "professional_fees" => ProfessionalFees,
            "interest" => Interest,
            "tax" => Tax,
            "other_expense" => OtherExpense,
            _ => return None,
        })
    }

    pub fn is_valid_for(self, account_type: AccountType) -> bool {
        account_type.valid_sub_types().contains(&self)
    }

    /// True for sub-types where a company may have at most one account
    /// (currently Accounts Payable control account, matching Rails).
    pub fn is_unique_per_company(self) -> bool {
        matches!(self, AccountSubType::AccountsPayable)
    }

    /// True for subledger control sub-types that cannot be posted to via linked
    /// manual journal adjustments (must go through their subledger workflow).
    pub fn is_control_sub_type(self) -> bool {
        matches!(
            self,
            AccountSubType::AccountsReceivable
                | AccountSubType::AccountsPayable
                | AccountSubType::Inventory
                | AccountSubType::InventoryAdjustment
                | AccountSubType::Payroll
                | AccountSubType::FixedAsset
        )
    }
}

impl fmt::Display for AccountSubType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AccountSubType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "sub_type",
            value: s.to_owned(),
        })
    }
}

/// Optional cash flow statement classification override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CashFlowCategory {
    Operating,
    Investing,
    Financing,
}

impl CashFlowCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            CashFlowCategory::Operating => "operating",
            CashFlowCategory::Investing => "investing",
            CashFlowCategory::Financing => "financing",
        }
    }

    pub fn parse(s: &str) -> Option<CashFlowCategory> {
        Some(match s {
            "operating" => CashFlowCategory::Operating,
            "investing" => CashFlowCategory::Investing,
            "financing" => CashFlowCategory::Financing,
            _ => return None,
        })
    }
}

impl fmt::Display for CashFlowCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CashFlowCategory {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "cash_flow_category",
            value: s.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown {kind}: {value:?}")]
pub struct ParseEnumError {
    pub kind: &'static str,
    pub value: String,
}

/// Domain rule violations for chart-of-accounts operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AccountRuleError {
    #[error("sub_type {sub_type} is not valid for account_type {account_type}")]
    InvalidSubType {
        account_type: AccountType,
        sub_type: AccountSubType,
    },
    #[error("an account cannot both face the owner and face a counterparty company")]
    IntercompanyConflict,
    #[error("an account cannot face its own company")]
    IntercompanySelf,
    #[error("no available account numbers left in the {0} range")]
    NumberRangeFull(AccountType),
}

impl AccountRuleError {
    /// Stable error code for callers.
    pub fn code(&self) -> &'static str {
        match self {
            AccountRuleError::InvalidSubType { .. } => "invalid_sub_type",
            AccountRuleError::IntercompanyConflict => "intercompany_conflict",
            AccountRuleError::IntercompanySelf => "intercompany_self",
            AccountRuleError::NumberRangeFull(_) => "account_number_range_full",
        }
    }
}

/// Resolves an account's normal balance on create: explicit value wins, else
/// defaults from `account_type`.
pub fn resolve_normal_balance(account_type: AccountType, explicit: Option<NormalBalance>) -> NormalBalance {
    explicit.unwrap_or_else(|| account_type.default_normal_balance())
}

/// Checks that `sub_type` (when present) belongs to `account_type`.
pub fn validate_sub_type(account_type: AccountType, sub_type: Option<AccountSubType>) -> Result<(), AccountRuleError> {
    if let Some(sub) = sub_type
        && !sub.is_valid_for(account_type)
    {
        return Err(AccountRuleError::InvalidSubType {
            account_type,
            sub_type: sub,
        });
    }
    Ok(())
}

/// Checks the intercompany tagging rules:
/// - an account may face another company or face the owner, never both;
/// - an account cannot face its own company.
pub fn validate_intercompany<Id: PartialEq>(
    company_id: &Id,
    counterparty_company_id: Option<&Id>,
    faces_owner: bool,
) -> Result<(), AccountRuleError> {
    if faces_owner && counterparty_company_id.is_some() {
        return Err(AccountRuleError::IntercompanyConflict);
    }
    if let Some(counterparty) = counterparty_company_id
        && counterparty == company_id
    {
        return Err(AccountRuleError::IntercompanySelf);
    }
    Ok(())
}

/// Computes the next available numeric account number for `account_type` given
/// a company's existing account numbers.
///
/// Mirrors Rails `Books::Account.next_available_number`:
/// - Range is `base..=base+999` (asset 1000, liability 2000, equity 3000,
///   revenue 4000, expense 5000).
/// - Tries `(max_used_in_range || base) + 10` first.
/// - Falls back to the first unused integer in `(base + 1)..=base + 999`.
/// - Returns [`AccountRuleError::NumberRangeFull`] when no number is free.
/// - Ignores non-numeric account numbers safely instead of failing.
pub fn next_available_number<'a>(
    account_type: AccountType,
    existing_numbers: impl IntoIterator<Item = &'a str>,
) -> Result<String, AccountRuleError> {
    let (base, ceiling) = account_type.number_range();
    let used: BTreeSet<u32> = existing_numbers
        .into_iter()
        .filter_map(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let n: u32 = trimmed.parse().ok()?;
            (base..=ceiling).contains(&n).then_some(n)
        })
        .collect();

    let candidate = used.iter().next_back().copied().unwrap_or(base) + NUMBER_STEP;
    if candidate <= ceiling && !used.contains(&candidate) {
        return Ok(candidate.to_string());
    }

    for n in (base + 1)..=ceiling {
        if !used.contains(&n) {
            return Ok(n.to_string());
        }
    }

    Err(AccountRuleError::NumberRangeFull(account_type))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn normal_balance_defaults_by_type() {
        assert_eq!(AccountType::Asset.default_normal_balance(), NormalBalance::Debit);
        assert_eq!(AccountType::Expense.default_normal_balance(), NormalBalance::Debit);
        assert_eq!(AccountType::Liability.default_normal_balance(), NormalBalance::Credit);
        assert_eq!(AccountType::Equity.default_normal_balance(), NormalBalance::Credit);
        assert_eq!(AccountType::Revenue.default_normal_balance(), NormalBalance::Credit);

        // Explicit overrides work (contra asset, owner draws).
        assert_eq!(
            resolve_normal_balance(AccountType::Asset, Some(NormalBalance::Credit)),
            NormalBalance::Credit
        );
        assert_eq!(
            resolve_normal_balance(AccountType::Equity, Some(NormalBalance::Debit)),
            NormalBalance::Debit
        );
    }

    #[test]
    fn sub_type_validation_matches_type_matrix() {
        for ty in AccountType::ALL {
            for &sub in ty.valid_sub_types() {
                assert!(validate_sub_type(ty, Some(sub)).is_ok());
                assert_eq!(AccountSubType::parse(sub.as_str()), Some(sub));
            }
            assert!(validate_sub_type(ty, None).is_ok());
        }

        // Payroll is valid for both liability and expense, invalid for asset.
        assert!(validate_sub_type(AccountType::Liability, Some(AccountSubType::Payroll)).is_ok());
        assert!(validate_sub_type(AccountType::Expense, Some(AccountSubType::Payroll)).is_ok());
        assert_eq!(
            validate_sub_type(AccountType::Asset, Some(AccountSubType::Payroll))
                .unwrap_err()
                .code(),
            "invalid_sub_type"
        );

        // Cross-type mismatches refused.
        assert!(validate_sub_type(AccountType::Asset, Some(AccountSubType::AccountsPayable)).is_err());
        assert!(validate_sub_type(AccountType::Revenue, Some(AccountSubType::Cogs)).is_err());
        assert!(validate_sub_type(AccountType::Equity, Some(AccountSubType::Cash)).is_err());
    }

    #[test]
    fn intercompany_validation_rules() {
        let a = 1u32;
        let b = 2u32;

        assert!(validate_intercompany(&a, None, false).is_ok());
        assert!(validate_intercompany(&a, None, true).is_ok());
        assert!(validate_intercompany(&a, Some(&b), false).is_ok());

        assert_eq!(
            validate_intercompany(&a, Some(&b), true).unwrap_err(),
            AccountRuleError::IntercompanyConflict
        );
        assert_eq!(
            validate_intercompany(&a, Some(&a), false).unwrap_err(),
            AccountRuleError::IntercompanySelf
        );
        assert_eq!(
            validate_intercompany(&a, Some(&a), true).unwrap_err(),
            AccountRuleError::IntercompanyConflict
        );
    }

    #[test]
    fn next_available_number_steps_by_10_then_fills_gaps() {
        // Empty chart starts at base + 10.
        assert_eq!(next_available_number(AccountType::Asset, []).unwrap(), "1010");
        assert_eq!(next_available_number(AccountType::Liability, []).unwrap(), "2010");
        assert_eq!(next_available_number(AccountType::Equity, []).unwrap(), "3010");
        assert_eq!(next_available_number(AccountType::Revenue, []).unwrap(), "4010");
        assert_eq!(next_available_number(AccountType::Expense, []).unwrap(), "5010");

        // Steps by 10 from max used in range, ignoring other ranges and non-numeric strings.
        let used = ["1000", "1010", "1050", "2000", "6900", "1010-A", "CASH"];
        assert_eq!(next_available_number(AccountType::Asset, used).unwrap(), "1060");

        // When max + 10 exceeds ceiling, falls back to first gap in (base+1)..=ceiling.
        let near_ceiling = ["1000", "1001", "1002", "1995"];
        assert_eq!(next_available_number(AccountType::Asset, near_ceiling).unwrap(), "1003");

        // Exactly at ceiling - 10 still steps by 10.
        assert_eq!(next_available_number(AccountType::Asset, ["1989"]).unwrap(), "1999");

        // Full range errors cleanly.
        let full: Vec<String> = (1001..=1999).map(|n| n.to_string()).collect();
        let err = next_available_number(AccountType::Asset, full.iter().map(String::as_str)).unwrap_err();
        assert_eq!(err, AccountRuleError::NumberRangeFull(AccountType::Asset));
        assert_eq!(err.code(), "account_number_range_full");
    }

    fn arb_account_type() -> impl Strategy<Value = AccountType> {
        prop_oneof![
            Just(AccountType::Asset),
            Just(AccountType::Liability),
            Just(AccountType::Equity),
            Just(AccountType::Revenue),
            Just(AccountType::Expense),
        ]
    }

    proptest! {
        #[test]
        fn next_available_number_never_collides_and_stays_in_range(
            ty in arb_account_type(),
            offsets in prop::collection::vec(0u32..1000u32, 0..200),
            noise in prop::collection::vec("[A-Za-z0-9_-]{0,12}", 0..20),
        ) {
            let (base, ceiling) = ty.number_range();
            let mut nums: Vec<String> = offsets.into_iter().map(|o| (base + o).to_string()).collect();
            nums.extend(noise);
            let used_in_range: BTreeSet<u32> = nums
                .iter()
                .filter_map(|s| s.parse::<u32>().ok().filter(|n| (base..=ceiling).contains(n)))
                .collect();

            let next = next_available_number(ty, nums.iter().map(String::as_str)).unwrap();
            let n: u32 = next.parse().unwrap();
            prop_assert!(n > base && n <= ceiling);
            prop_assert!(!used_in_range.contains(&n));
        }

        #[test]
        fn signed_balance_matches_from_debit_minus_credit(
            d in -1_000_000_000i64..1_000_000_000i64,
            c in -1_000_000_000i64..1_000_000_000i64,
        ) {
            let debits = Cents(d);
            let credits = Cents(c);
            let raw = debits - credits;
            prop_assert_eq!(
                NormalBalance::Debit.signed_balance(debits, credits),
                NormalBalance::Debit.from_debit_minus_credit(raw)
            );
            prop_assert_eq!(
                NormalBalance::Credit.signed_balance(debits, credits),
                NormalBalance::Credit.from_debit_minus_credit(raw)
            );
            prop_assert_eq!(
                NormalBalance::Debit.signed_balance(debits, credits),
                -NormalBalance::Credit.signed_balance(debits, credits)
            );
        }
    }
}
