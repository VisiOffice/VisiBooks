//! Starter chart-of-accounts templates. Pure data matching the Rails
//! `Books::ChartSeeder` templates: account numbers, names, types, sub-types,
//! normal balance sides and owner-facing flags.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::account::{AccountSubType, AccountType, NormalBalance, ParseEnumError};

/// Identifier for a starter chart-of-accounts template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartTemplateId {
    StandardAccrual,
    CashBasis,
    Property,
    Personal,
    Fiduciary,
    Blank,
}

impl ChartTemplateId {
    pub const ALL: [ChartTemplateId; 6] = [
        ChartTemplateId::StandardAccrual,
        ChartTemplateId::CashBasis,
        ChartTemplateId::Property,
        ChartTemplateId::Personal,
        ChartTemplateId::Fiduciary,
        ChartTemplateId::Blank,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ChartTemplateId::StandardAccrual => "standard_accrual",
            ChartTemplateId::CashBasis => "cash_basis",
            ChartTemplateId::Property => "property",
            ChartTemplateId::Personal => "personal",
            ChartTemplateId::Fiduciary => "fiduciary",
            ChartTemplateId::Blank => "blank",
        }
    }

    pub fn parse(s: &str) -> Option<ChartTemplateId> {
        Some(match s {
            "standard_accrual" => ChartTemplateId::StandardAccrual,
            "cash_basis" => ChartTemplateId::CashBasis,
            "property" => ChartTemplateId::Property,
            "personal" => ChartTemplateId::Personal,
            "fiduciary" => ChartTemplateId::Fiduciary,
            "blank" => ChartTemplateId::Blank,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            ChartTemplateId::StandardAccrual => "Standard Small Business",
            ChartTemplateId::CashBasis => "Cash-Basis",
            ChartTemplateId::Property => "Property",
            ChartTemplateId::Personal => "Personal Budget",
            ChartTemplateId::Fiduciary => "Estate / Trust (Form 1041)",
            ChartTemplateId::Blank => "Blank",
        }
    }

    pub fn accounts(self) -> &'static [TemplateAccount] {
        match self {
            ChartTemplateId::StandardAccrual => STANDARD_ACCRUAL,
            ChartTemplateId::CashBasis => CASH_BASIS,
            ChartTemplateId::Property => PROPERTY,
            ChartTemplateId::Personal => PERSONAL,
            ChartTemplateId::Fiduciary => FIDUCIARY,
            ChartTemplateId::Blank => BLANK,
        }
    }

    pub fn template(self) -> ChartTemplate {
        let accounts = self.accounts();
        ChartTemplate {
            id: self,
            label: self.label(),
            account_count: accounts.len(),
            accounts,
        }
    }
}

impl fmt::Display for ChartTemplateId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ChartTemplateId {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "chart_template",
            value: s.to_owned(),
        })
    }
}

/// One account definition inside a starter chart template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TemplateAccount {
    pub number: &'static str,
    pub name: &'static str,
    pub account_type: AccountType,
    pub sub_type: AccountSubType,
    pub normal_balance: NormalBalance,
    pub faces_owner: bool,
}

impl TemplateAccount {
    const fn new(
        number: &'static str,
        name: &'static str,
        account_type: AccountType,
        sub_type: AccountSubType,
    ) -> Self {
        let normal_balance = match account_type {
            AccountType::Asset | AccountType::Expense => NormalBalance::Debit,
            AccountType::Liability | AccountType::Equity | AccountType::Revenue => NormalBalance::Credit,
        };
        Self {
            number,
            name,
            account_type,
            sub_type,
            normal_balance,
            faces_owner: false,
        }
    }

    const fn with_normal_balance(mut self, normal_balance: NormalBalance) -> Self {
        self.normal_balance = normal_balance;
        self
    }

    const fn facing_owner(mut self) -> Self {
        self.faces_owner = true;
        self
    }
}

/// A starter chart template with its metadata and account list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ChartTemplate {
    pub id: ChartTemplateId,
    pub label: &'static str,
    pub account_count: usize,
    pub accounts: &'static [TemplateAccount],
}

/// All starter chart templates in display order.
pub fn all_templates() -> Vec<ChartTemplate> {
    ChartTemplateId::ALL
        .into_iter()
        .map(ChartTemplateId::template)
        .collect()
}

pub const BLANK: &[TemplateAccount] = &[];

pub const STANDARD_ACCRUAL: &[TemplateAccount] = &[
    // Assets
    TemplateAccount::new("1000", "Cash", AccountType::Asset, AccountSubType::Cash),
    TemplateAccount::new("1010", "Bank", AccountType::Asset, AccountSubType::Bank),
    TemplateAccount::new(
        "1100",
        "Accounts Receivable",
        AccountType::Asset,
        AccountSubType::AccountsReceivable,
    ),
    TemplateAccount::new("1200", "Prepaid Expenses", AccountType::Asset, AccountSubType::Prepaid),
    TemplateAccount::new("1300", "Fixed Assets", AccountType::Asset, AccountSubType::FixedAsset),
    TemplateAccount::new(
        "1400",
        "Accumulated Depreciation",
        AccountType::Asset,
        AccountSubType::ContraAsset,
    )
    .with_normal_balance(NormalBalance::Credit),
    // Liabilities
    TemplateAccount::new(
        "2000",
        "Accounts Payable",
        AccountType::Liability,
        AccountSubType::AccountsPayable,
    ),
    TemplateAccount::new(
        "2100",
        "Credit Card",
        AccountType::Liability,
        AccountSubType::CreditCard,
    ),
    TemplateAccount::new(
        "2200",
        "Payroll Liabilities",
        AccountType::Liability,
        AccountSubType::Payroll,
    ),
    TemplateAccount::new(
        "2300",
        "Sales Tax Payable",
        AccountType::Liability,
        AccountSubType::TaxPayable,
    ),
    TemplateAccount::new(
        "2400",
        "Due To / Due From",
        AccountType::Liability,
        AccountSubType::OtherLiability,
    )
    .facing_owner(),
    // Equity
    TemplateAccount::new(
        "3000",
        "Owner's Equity",
        AccountType::Equity,
        AccountSubType::OwnersEquity,
    ),
    TemplateAccount::new(
        "3100",
        "Owner Contributions",
        AccountType::Equity,
        AccountSubType::Contributions,
    ),
    TemplateAccount::new("3200", "Owner Draw", AccountType::Equity, AccountSubType::Draws)
        .with_normal_balance(NormalBalance::Debit),
    // Revenue
    TemplateAccount::new("4000", "Revenue", AccountType::Revenue, AccountSubType::Income),
    TemplateAccount::new(
        "4100",
        "Other Income",
        AccountType::Revenue,
        AccountSubType::OtherIncome,
    ),
    // Expenses
    TemplateAccount::new("5000", "Cost of Goods Sold", AccountType::Expense, AccountSubType::Cogs),
    TemplateAccount::new("6000", "Payroll Expense", AccountType::Expense, AccountSubType::Payroll),
    TemplateAccount::new("6100", "Rent", AccountType::Expense, AccountSubType::Rent),
    TemplateAccount::new("6200", "Software", AccountType::Expense, AccountSubType::Software),
    TemplateAccount::new("6300", "Marketing", AccountType::Expense, AccountSubType::Marketing),
    TemplateAccount::new(
        "6400",
        "Professional Fees",
        AccountType::Expense,
        AccountSubType::ProfessionalFees,
    ),
    TemplateAccount::new(
        "6500",
        "Interest Expense",
        AccountType::Expense,
        AccountSubType::Interest,
    ),
    TemplateAccount::new(
        "6900",
        "Other Expense",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
];

pub const CASH_BASIS: &[TemplateAccount] = &[
    // Assets
    TemplateAccount::new("1000", "Cash", AccountType::Asset, AccountSubType::Cash),
    TemplateAccount::new("1010", "Bank", AccountType::Asset, AccountSubType::Bank),
    TemplateAccount::new("1050", "Undeposited Funds", AccountType::Asset, AccountSubType::Cash),
    TemplateAccount::new("1200", "Prepaid Expenses", AccountType::Asset, AccountSubType::Prepaid),
    TemplateAccount::new("1300", "Fixed Assets", AccountType::Asset, AccountSubType::FixedAsset),
    TemplateAccount::new(
        "1400",
        "Accumulated Depreciation",
        AccountType::Asset,
        AccountSubType::ContraAsset,
    )
    .with_normal_balance(NormalBalance::Credit),
    // Liabilities
    TemplateAccount::new(
        "2100",
        "Credit Card",
        AccountType::Liability,
        AccountSubType::CreditCard,
    ),
    TemplateAccount::new(
        "2200",
        "Payroll Liabilities",
        AccountType::Liability,
        AccountSubType::Payroll,
    ),
    TemplateAccount::new(
        "2300",
        "Sales Tax Payable",
        AccountType::Liability,
        AccountSubType::TaxPayable,
    ),
    // Equity
    TemplateAccount::new(
        "3000",
        "Owner's Equity",
        AccountType::Equity,
        AccountSubType::OwnersEquity,
    ),
    TemplateAccount::new(
        "3100",
        "Owner Contributions",
        AccountType::Equity,
        AccountSubType::Contributions,
    ),
    TemplateAccount::new("3200", "Owner Draw", AccountType::Equity, AccountSubType::Draws)
        .with_normal_balance(NormalBalance::Debit),
    // Revenue
    TemplateAccount::new("4000", "Revenue", AccountType::Revenue, AccountSubType::Income),
    TemplateAccount::new(
        "4100",
        "Other Income",
        AccountType::Revenue,
        AccountSubType::OtherIncome,
    ),
    // Expenses
    TemplateAccount::new("5000", "Cost of Goods Sold", AccountType::Expense, AccountSubType::Cogs),
    TemplateAccount::new("6000", "Payroll Expense", AccountType::Expense, AccountSubType::Payroll),
    TemplateAccount::new(
        "6900",
        "Other Expense",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "6950",
        "Owner Distributions",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
];

pub const PROPERTY: &[TemplateAccount] = &[
    // Assets
    TemplateAccount::new("1000", "Cash", AccountType::Asset, AccountSubType::Cash),
    TemplateAccount::new("1010", "Bank", AccountType::Asset, AccountSubType::Bank),
    TemplateAccount::new(
        "1050",
        "Cash \u{2014} Security Deposits",
        AccountType::Asset,
        AccountSubType::Cash,
    ),
    TemplateAccount::new(
        "1300",
        "Fixed Assets \u{2014} Property",
        AccountType::Asset,
        AccountSubType::FixedAsset,
    ),
    TemplateAccount::new(
        "1400",
        "Accumulated Depreciation",
        AccountType::Asset,
        AccountSubType::ContraAsset,
    )
    .with_normal_balance(NormalBalance::Credit),
    // Liabilities
    TemplateAccount::new(
        "2000",
        "Tenant Security Deposits Payable",
        AccountType::Liability,
        AccountSubType::OtherLiability,
    ),
    TemplateAccount::new(
        "2100",
        "Credit Card",
        AccountType::Liability,
        AccountSubType::CreditCard,
    ),
    TemplateAccount::new(
        "2200",
        "Mortgage Payable",
        AccountType::Liability,
        AccountSubType::LongTermLoan,
    ),
    TemplateAccount::new(
        "2300",
        "Property Tax Payable",
        AccountType::Liability,
        AccountSubType::TaxPayable,
    ),
    // Equity
    TemplateAccount::new(
        "3000",
        "Owner's Equity",
        AccountType::Equity,
        AccountSubType::OwnersEquity,
    ),
    TemplateAccount::new(
        "3100",
        "Owner Contributions",
        AccountType::Equity,
        AccountSubType::Contributions,
    ),
    TemplateAccount::new("3200", "Owner Draw", AccountType::Equity, AccountSubType::Draws)
        .with_normal_balance(NormalBalance::Debit),
    // Revenue
    TemplateAccount::new("4000", "Rental Income", AccountType::Revenue, AccountSubType::Income),
    TemplateAccount::new("4100", "Late Fees", AccountType::Revenue, AccountSubType::OtherIncome),
    TemplateAccount::new(
        "4200",
        "Other Income",
        AccountType::Revenue,
        AccountSubType::OtherIncome,
    ),
    // Expenses
    TemplateAccount::new(
        "5000",
        "Repairs & Maintenance",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "5100",
        "Property Management",
        AccountType::Expense,
        AccountSubType::ProfessionalFees,
    ),
    TemplateAccount::new("5200", "Insurance", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "5300",
        "Property Taxes",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new("5400", "Utilities", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "5500",
        "HOA/Condo Fees",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "6000",
        "Interest \u{2014} Mortgage",
        AccountType::Expense,
        AccountSubType::Interest,
    ),
];

pub const PERSONAL: &[TemplateAccount] = &[
    // Assets
    TemplateAccount::new("1000", "Checking", AccountType::Asset, AccountSubType::Bank),
    TemplateAccount::new("1010", "Savings", AccountType::Asset, AccountSubType::Bank),
    TemplateAccount::new("1020", "Emergency Fund", AccountType::Asset, AccountSubType::Bank),
    TemplateAccount::new("1100", "Cash & ATM", AccountType::Asset, AccountSubType::Cash),
    // Liabilities
    TemplateAccount::new(
        "2000",
        "Credit Card",
        AccountType::Liability,
        AccountSubType::CreditCard,
    ),
    TemplateAccount::new("2100", "Mortgage", AccountType::Liability, AccountSubType::LongTermLoan),
    TemplateAccount::new(
        "2200",
        "Auto Loan",
        AccountType::Liability,
        AccountSubType::LongTermLoan,
    ),
    TemplateAccount::new(
        "2300",
        "Student Loans",
        AccountType::Liability,
        AccountSubType::LongTermLoan,
    ),
    TemplateAccount::new(
        "2400",
        "Other Debt",
        AccountType::Liability,
        AccountSubType::OtherLiability,
    )
    .facing_owner(),
    // Equity
    TemplateAccount::new("3000", "Net Worth", AccountType::Equity, AccountSubType::OwnersEquity),
    // Income
    TemplateAccount::new("4000", "Paychecks", AccountType::Revenue, AccountSubType::Income),
    TemplateAccount::new("4100", "Interest", AccountType::Revenue, AccountSubType::OtherIncome),
    TemplateAccount::new(
        "4200",
        "Business Income",
        AccountType::Revenue,
        AccountSubType::OtherIncome,
    ),
    TemplateAccount::new(
        "4300",
        "Other Income",
        AccountType::Revenue,
        AccountSubType::OtherIncome,
    ),
    // Housing
    TemplateAccount::new("5000", "Mortgage / Rent", AccountType::Expense, AccountSubType::Rent),
    TemplateAccount::new(
        "5010",
        "Home Improvement",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    // Bills & Utilities
    TemplateAccount::new(
        "5100",
        "Gas & Electric",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new("5110", "Water", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "5120",
        "Internet & Cable",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new("5130", "Phone", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new("5140", "Subscriptions", AccountType::Expense, AccountSubType::Software),
    // Auto & Transport
    TemplateAccount::new(
        "5200",
        "Auto Payment",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new("5210", "Gas", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "5220",
        "Auto Maintenance",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "5230",
        "Parking & Tolls",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "5240",
        "Public Transit",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "5250",
        "Taxi & Ride Shares",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    // Food & Dining
    TemplateAccount::new("5300", "Groceries", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "5310",
        "Restaurants & Bars",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "5320",
        "Coffee Shops",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    // Health & Wellness
    TemplateAccount::new("5400", "Medical", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new("5410", "Dentist", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new("5420", "Fitness", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "5430",
        "Personal Care",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    // Shopping
    TemplateAccount::new("5500", "Shopping", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new("5510", "Clothing", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "5520",
        "Electronics",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "5530",
        "Furniture & Housewares",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    // Children
    TemplateAccount::new("5600", "Child Care", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "5610",
        "Child Activities",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    // Travel & Lifestyle
    TemplateAccount::new(
        "6000",
        "Travel & Vacation",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "6010",
        "Entertainment",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new("6020", "Pets", AccountType::Expense, AccountSubType::OtherExpense),
    // Gifts & Donations
    TemplateAccount::new("6100", "Gifts", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new("6110", "Charity", AccountType::Expense, AccountSubType::OtherExpense),
    // Education
    TemplateAccount::new("6200", "Education", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new(
        "6210",
        "Student Loan Payment",
        AccountType::Expense,
        AccountSubType::Interest,
    ),
    // Financial
    TemplateAccount::new("6300", "Insurance", AccountType::Expense, AccountSubType::OtherExpense),
    TemplateAccount::new("6310", "Taxes", AccountType::Expense, AccountSubType::Tax),
    TemplateAccount::new(
        "6320",
        "Financial Fees",
        AccountType::Expense,
        AccountSubType::ProfessionalFees,
    ),
    TemplateAccount::new(
        "6330",
        "Loan Repayment",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    // Other
    TemplateAccount::new(
        "6900",
        "Miscellaneous",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "6910",
        "Uncategorized",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
];

/// Estates and non-grantor trusts filing Form 1041. Revenue and expense
/// accounts are named and ordered to match the return's own lines so the
/// trial balance maps onto it without a reclassification step.
pub const FIDUCIARY: &[TemplateAccount] = &[
    // Assets
    TemplateAccount::new("1000", "Cash", AccountType::Asset, AccountSubType::Cash),
    TemplateAccount::new("1010", "Brokerage Account", AccountType::Asset, AccountSubType::Bank),
    TemplateAccount::new(
        "1100",
        "Accrued Income Receivable",
        AccountType::Asset,
        AccountSubType::AccountsReceivable,
    ),
    TemplateAccount::new(
        "1500",
        "Investment in Partnership",
        AccountType::Asset,
        AccountSubType::OtherAsset,
    ),
    TemplateAccount::new(
        "1510",
        "Investment in Securities",
        AccountType::Asset,
        AccountSubType::OtherAsset,
    ),
    TemplateAccount::new("1600", "Real Property", AccountType::Asset, AccountSubType::FixedAsset),
    // Liabilities
    TemplateAccount::new(
        "2000",
        "Accounts Payable",
        AccountType::Liability,
        AccountSubType::AccountsPayable,
    ),
    TemplateAccount::new(
        "2100",
        "Income Tax Payable",
        AccountType::Liability,
        AccountSubType::TaxPayable,
    ),
    TemplateAccount::new(
        "2200",
        "Distributions Payable",
        AccountType::Liability,
        AccountSubType::OtherLiability,
    ),
    // Equity
    TemplateAccount::new(
        "3000",
        "Trust Principal (Corpus)",
        AccountType::Equity,
        AccountSubType::OwnersEquity,
    ),
    TemplateAccount::new(
        "3100",
        "Contributions to Corpus",
        AccountType::Equity,
        AccountSubType::Contributions,
    ),
    TemplateAccount::new(
        "3200",
        "Distributions to Beneficiaries",
        AccountType::Equity,
        AccountSubType::Draws,
    )
    .with_normal_balance(NormalBalance::Debit),
    TemplateAccount::new(
        "3300",
        "Accumulated Income",
        AccountType::Equity,
        AccountSubType::RetainedEarnings,
    ),
    // Income — Form 1041 lines 1 through 8
    TemplateAccount::new("4000", "Interest Income", AccountType::Revenue, AccountSubType::Income),
    TemplateAccount::new("4010", "Dividend Income", AccountType::Revenue, AccountSubType::Income),
    TemplateAccount::new("4020", "Business Income", AccountType::Revenue, AccountSubType::Income),
    TemplateAccount::new(
        "4030",
        "Capital Gain (Loss)",
        AccountType::Revenue,
        AccountSubType::OtherIncome,
    ),
    TemplateAccount::new(
        "4040",
        "Rents, Royalties, Partnerships & Other Estates",
        AccountType::Revenue,
        AccountSubType::Income,
    ),
    TemplateAccount::new("4050", "Farm Income", AccountType::Revenue, AccountSubType::Income),
    TemplateAccount::new(
        "4100",
        "Other Income",
        AccountType::Revenue,
        AccountSubType::OtherIncome,
    ),
    // Deductions — Form 1041 lines 10 through 15
    TemplateAccount::new(
        "5000",
        "Interest Expense",
        AccountType::Expense,
        AccountSubType::Interest,
    ),
    TemplateAccount::new("5100", "Taxes", AccountType::Expense, AccountSubType::Tax),
    TemplateAccount::new(
        "5200",
        "Fiduciary Fees",
        AccountType::Expense,
        AccountSubType::ProfessionalFees,
    ),
    TemplateAccount::new(
        "5300",
        "Charitable Deduction",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
    TemplateAccount::new(
        "5400",
        "Attorney, Accountant & Return Preparer Fees",
        AccountType::Expense,
        AccountSubType::ProfessionalFees,
    ),
    TemplateAccount::new(
        "5500",
        "Investment & Custodial Fees",
        AccountType::Expense,
        AccountSubType::ProfessionalFees,
    ),
    TemplateAccount::new(
        "5900",
        "Other Deductions",
        AccountType::Expense,
        AccountSubType::OtherExpense,
    ),
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::account::validate_sub_type;

    #[test]
    fn template_ids_round_trip() {
        for id in ChartTemplateId::ALL {
            assert_eq!(ChartTemplateId::parse(id.as_str()), Some(id));
            assert_eq!(id.to_string().parse::<ChartTemplateId>().unwrap(), id);
        }
        assert!(ChartTemplateId::parse("unknown").is_none());
    }

    #[test]
    fn every_template_obeys_account_invariants() {
        for id in ChartTemplateId::ALL {
            let accounts = id.accounts();
            let mut numbers = HashSet::new();
            let mut names = HashSet::new();
            let mut ap_count = 0usize;

            for a in accounts {
                assert!(!a.number.is_empty() && a.number.len() <= 50, "{id}: bad number");
                assert!(!a.name.is_empty() && a.name.chars().count() <= 200, "{id}: bad name");
                assert!(numbers.insert(a.number), "{id}: duplicate account number {}", a.number);
                assert!(
                    names.insert(a.name.to_lowercase()),
                    "{id}: duplicate account name {}",
                    a.name
                );
                assert!(
                    validate_sub_type(a.account_type, Some(a.sub_type)).is_ok(),
                    "{id}: {} ({}) has invalid sub_type {}",
                    a.number,
                    a.name,
                    a.sub_type
                );
                if a.sub_type.is_unique_per_company() {
                    ap_count += 1;
                }
            }

            assert!(ap_count <= 1, "{id}: more than one accounts_payable account");
            // Numbers are in ascending order within each template.
            let num_list: Vec<&str> = accounts.iter().map(|a| a.number).collect();
            let mut sorted = num_list.clone();
            sorted.sort_unstable();
            assert_eq!(num_list, sorted, "{id}: template accounts not sorted by number");
        }
    }

    #[test]
    fn template_counts_contra_sides_and_owner_facing_match_rails() {
        assert_eq!(STANDARD_ACCRUAL.len(), 24);
        assert_eq!(CASH_BASIS.len(), 18);
        assert_eq!(PROPERTY.len(), 22);
        assert_eq!(PERSONAL.len(), 53);
        assert_eq!(FIDUCIARY.len(), 27);
        assert_eq!(BLANK.len(), 0);

        // Ports Rails chart_seeder_spec.rb: account type counts for standard_accrual.
        let count_type = |ty: AccountType| STANDARD_ACCRUAL.iter().filter(|a| a.account_type == ty).count();
        assert_eq!(count_type(AccountType::Asset), 6);
        assert_eq!(count_type(AccountType::Liability), 5);
        assert_eq!(count_type(AccountType::Equity), 3);
        assert_eq!(count_type(AccountType::Revenue), 2);
        assert_eq!(count_type(AccountType::Expense), 8);

        // Contra normal balances across templates.
        for tmpl in [STANDARD_ACCRUAL, CASH_BASIS, PROPERTY] {
            let accum = tmpl.iter().find(|a| a.number == "1400").unwrap();
            assert_eq!(accum.normal_balance, NormalBalance::Credit);
            let draw = tmpl.iter().find(|a| a.number == "3200").unwrap();
            assert_eq!(draw.normal_balance, NormalBalance::Debit);
        }
        let dist = FIDUCIARY.iter().find(|a| a.number == "3200").unwrap();
        assert_eq!(dist.normal_balance, NormalBalance::Debit);

        // Owner-facing tags match Rails: 2400 in standard_accrual and personal only.
        let owner_facing = |tmpl: &[TemplateAccount]| -> Vec<&str> {
            tmpl.iter().filter(|a| a.faces_owner).map(|a| a.number).collect()
        };
        assert_eq!(owner_facing(STANDARD_ACCRUAL), vec!["2400"]);
        assert_eq!(owner_facing(PERSONAL), vec!["2400"]);
        assert!(owner_facing(CASH_BASIS).is_empty());
        assert!(owner_facing(PROPERTY).is_empty());
        assert!(owner_facing(FIDUCIARY).is_empty());
    }
}
