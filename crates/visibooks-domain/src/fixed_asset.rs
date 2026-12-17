//! Fixed assets: register validation, activation capitalization lines,
//! derived straight-line depreciation schedules (last month absorbs rounding
//! remainder), and status/economics calculations.
//!
//! Pure domain rules: no I/O, no clock, no database.

use std::fmt;
use std::str::FromStr;

use chrono::{Datelike, Months, NaiveDate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::account::{AccountSubType, AccountType};
use crate::ledger::{JournalLine, Side};
use crate::loan::LoanDirection;

/// Maximum character length of a fixed asset name.
pub const MAX_NAME_CHARS: usize = 200;

/// Maximum character length of an asset number (e.g. `FA-0001`).
pub const MAX_ASSET_NUMBER_CHARS: usize = 64;

/// Maximum character length of an asset description.
pub const MAX_DESCRIPTION_CHARS: usize = 5_000;

/// Maximum character length of operational metadata strings (`serial_number`,
/// `location`, `assigned_to`, `insurance_policy_number`).
pub const MAX_METADATA_CHARS: usize = 200;

/// Sanity upper bound on useful life in months (100 years).
pub const MAX_LIFE_MONTHS: i32 = 1_200;

/// Lifecycle state of a fixed asset: `draft -> active -> disposed | written_off`.
/// `disposed` and `written_off` assets are immutable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetStatus {
    #[default]
    Draft,
    Active,
    Disposed,
    WrittenOff,
}

impl AssetStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            AssetStatus::Draft => "draft",
            AssetStatus::Active => "active",
            AssetStatus::Disposed => "disposed",
            AssetStatus::WrittenOff => "written_off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(AssetStatus::Draft),
            "active" => Some(AssetStatus::Active),
            "disposed" => Some(AssetStatus::Disposed),
            "written_off" => Some(AssetStatus::WrittenOff),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(AssetStatus::Draft),
            1 => Some(AssetStatus::Active),
            2 => Some(AssetStatus::Disposed),
            3 => Some(AssetStatus::WrittenOff),
            _ => None,
        }
    }

    pub const fn is_immutable(self) -> bool {
        matches!(self, AssetStatus::Disposed | AssetStatus::WrittenOff)
    }
}

impl fmt::Display for AssetStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AssetStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown fixed asset status: {s:?}"))
    }
}

/// Asset classification category. `Land` must always use `NoDepreciation`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetCategory {
    #[default]
    Equipment,
    Vehicle,
    Building,
    Land,
    Improvement,
    Furniture,
    Technology,
    Other,
}

impl AssetCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            AssetCategory::Equipment => "equipment",
            AssetCategory::Vehicle => "vehicle",
            AssetCategory::Building => "building",
            AssetCategory::Land => "land",
            AssetCategory::Improvement => "improvement",
            AssetCategory::Furniture => "furniture",
            AssetCategory::Technology => "technology",
            AssetCategory::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "equipment" => Some(AssetCategory::Equipment),
            "vehicle" => Some(AssetCategory::Vehicle),
            "building" => Some(AssetCategory::Building),
            "land" => Some(AssetCategory::Land),
            "improvement" => Some(AssetCategory::Improvement),
            "furniture" => Some(AssetCategory::Furniture),
            "technology" => Some(AssetCategory::Technology),
            "other" => Some(AssetCategory::Other),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(AssetCategory::Equipment),
            1 => Some(AssetCategory::Vehicle),
            2 => Some(AssetCategory::Building),
            3 => Some(AssetCategory::Land),
            4 => Some(AssetCategory::Improvement),
            5 => Some(AssetCategory::Furniture),
            6 => Some(AssetCategory::Technology),
            7 => Some(AssetCategory::Other),
            _ => None,
        }
    }
}

impl fmt::Display for AssetCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AssetCategory {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown fixed asset category: {s:?}"))
    }
}

/// How the asset was acquired (determines the capitalization entry on activation).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcquisitionSource {
    #[default]
    Cash,
    Bill,
    LoanFinanced,
    OpeningBalance,
}

impl AcquisitionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            AcquisitionSource::Cash => "cash",
            AcquisitionSource::Bill => "bill",
            AcquisitionSource::LoanFinanced => "loan_financed",
            AcquisitionSource::OpeningBalance => "opening_balance",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cash" => Some(AcquisitionSource::Cash),
            "bill" => Some(AcquisitionSource::Bill),
            "loan_financed" => Some(AcquisitionSource::LoanFinanced),
            "opening_balance" => Some(AcquisitionSource::OpeningBalance),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(AcquisitionSource::Cash),
            1 => Some(AcquisitionSource::Bill),
            2 => Some(AcquisitionSource::LoanFinanced),
            3 => Some(AcquisitionSource::OpeningBalance),
            _ => None,
        }
    }
}

impl fmt::Display for AcquisitionSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AcquisitionSource {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown acquisition_source: {s:?}"))
    }
}

/// Depreciation method. Land must always use `NoDepreciation`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepreciationMethod {
    #[default]
    StraightLine,
    NoDepreciation,
}

impl DepreciationMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            DepreciationMethod::StraightLine => "straight_line",
            DepreciationMethod::NoDepreciation => "no_depreciation",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "straight_line" => Some(DepreciationMethod::StraightLine),
            "no_depreciation" => Some(DepreciationMethod::NoDepreciation),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(DepreciationMethod::StraightLine),
            1 => Some(DepreciationMethod::NoDepreciation),
            _ => None,
        }
    }
}

impl fmt::Display for DepreciationMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DepreciationMethod {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown depreciation_method: {s:?}"))
    }
}

/// Disposal method (stored for Rails import parity and future #118 disposal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisposalMethod {
    Sale,
    Scrap,
    Donation,
    TradeIn,
}

impl DisposalMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            DisposalMethod::Sale => "sale",
            DisposalMethod::Scrap => "scrap",
            DisposalMethod::Donation => "donation",
            DisposalMethod::TradeIn => "trade_in",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "sale" => Some(DisposalMethod::Sale),
            "scrap" => Some(DisposalMethod::Scrap),
            "donation" => Some(DisposalMethod::Donation),
            "trade_in" => Some(DisposalMethod::TradeIn),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(DisposalMethod::Sale),
            1 => Some(DisposalMethod::Scrap),
            2 => Some(DisposalMethod::Donation),
            3 => Some(DisposalMethod::TradeIn),
            _ => None,
        }
    }
}

impl fmt::Display for DisposalMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DisposalMethod {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown disposal_method: {s:?}"))
    }
}

/// Current depreciation posture of a fixed asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepreciationStatus {
    None,
    Completed,
    InSync,
    OutOfSync,
}

impl DepreciationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            DepreciationStatus::None => "none",
            DepreciationStatus::Completed => "completed",
            DepreciationStatus::InSync => "in_sync",
            DepreciationStatus::OutOfSync => "out_of_sync",
        }
    }
}

impl fmt::Display for DepreciationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pure validation or schedule-computation error with a stable machine-readable code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct FixedAssetError {
    pub code: &'static str,
    pub message: String,
}

impl FixedAssetError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// True when the asset depreciates over time (`straight_line` and not `land`).
pub const fn is_depreciable(category: AssetCategory, method: DepreciationMethod) -> bool {
    matches!(method, DepreciationMethod::StraightLine) && !matches!(category, AssetCategory::Land)
}

/// Computes the next sequential asset number (`FA-0001`, `FA-0002`, ...) from a
/// company's existing asset numbers.
///
/// Extracts the last contiguous run of ASCII digits from each existing number
/// and increments the maximum found across all rows (avoiding lexicographical
/// wrap-around at `FA-9999` -> `FA-10000`).
pub fn next_asset_number<'a>(existing_numbers: impl IntoIterator<Item = &'a str>) -> String {
    let max_num = existing_numbers
        .into_iter()
        .filter_map(trailing_number)
        .max()
        .unwrap_or(0);
    format!("FA-{:04}", max_num.saturating_add(1))
}

fn trailing_number(s: &str) -> Option<u64> {
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    while end > 0 && !bytes[end - 1].is_ascii_digit() {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let mut start = end;
    while start > 0 && bytes[start - 1].is_ascii_digit() {
        start -= 1;
    }
    s[start..end].parse::<u64>().ok()
}

/// Inputs checked when creating or editing a draft fixed asset.
#[derive(Debug, Clone)]
pub struct DraftAssetInput<'a> {
    pub asset_number: Option<&'a str>,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub category: AssetCategory,
    pub acquisition_source: AcquisitionSource,
    pub cost_minor: Cents,
    pub salvage_value_minor: Cents,
    pub life_months: Option<i32>,
    pub depreciation_method: DepreciationMethod,
    pub opening_accum_depreciation_minor: Option<Cents>,
    pub opening_date: Option<NaiveDate>,
    pub serial_number: Option<&'a str>,
    pub location: Option<&'a str>,
    pub assigned_to: Option<&'a str>,
    pub warranty_start: Option<NaiveDate>,
    pub warranty_end: Option<NaiveDate>,
    pub insurance_policy_number: Option<&'a str>,
}

/// Inputs checked when updating operational metadata on an active fixed asset.
#[derive(Debug, Clone)]
pub struct OperationalMetadataInput<'a> {
    pub description: Option<&'a str>,
    pub serial_number: Option<&'a str>,
    pub location: Option<&'a str>,
    pub assigned_to: Option<&'a str>,
    pub warranty_start: Option<NaiveDate>,
    pub warranty_end: Option<NaiveDate>,
    pub insurance_policy_number: Option<&'a str>,
}

/// Validates operational metadata fields (shared by draft create/update and
/// active operational-only updates).
pub fn validate_operational_metadata(input: &OperationalMetadataInput<'_>) -> Result<(), FixedAssetError> {
    if let Some(desc) = input.description
        && desc.chars().count() > MAX_DESCRIPTION_CHARS
    {
        return Err(FixedAssetError::new(
            "invalid_description",
            format!("description must be at most {MAX_DESCRIPTION_CHARS} characters"),
        ));
    }
    for (field, code, val) in [
        ("serial_number", "invalid_serial_number", input.serial_number),
        ("location", "invalid_location", input.location),
        ("assigned_to", "invalid_assigned_to", input.assigned_to),
        (
            "insurance_policy_number",
            "invalid_insurance_policy_number",
            input.insurance_policy_number,
        ),
    ] {
        if let Some(s) = val
            && s.trim().chars().count() > MAX_METADATA_CHARS
        {
            return Err(FixedAssetError::new(
                code,
                format!("{field} must be at most {MAX_METADATA_CHARS} characters"),
            ));
        }
    }
    if let (Some(start), Some(end)) = (input.warranty_start, input.warranty_end)
        && end < start
    {
        return Err(FixedAssetError::new(
            "invalid_warranty_dates",
            "warranty_end cannot be before warranty_start",
        ));
    }
    Ok(())
}

/// Validates a draft fixed asset's fields (independent of DB lookups).
pub fn validate_draft(input: &DraftAssetInput<'_>) -> Result<(), FixedAssetError> {
    let trimmed_name = input.name.trim();
    if trimmed_name.is_empty() {
        return Err(FixedAssetError::new("invalid_name", "name is required"));
    }
    if trimmed_name.chars().count() > MAX_NAME_CHARS {
        return Err(FixedAssetError::new(
            "invalid_name",
            format!("name must be at most {MAX_NAME_CHARS} characters"),
        ));
    }

    if let Some(num) = input.asset_number {
        let trimmed = num.trim();
        if trimmed.is_empty() {
            return Err(FixedAssetError::new(
                "invalid_asset_number",
                "asset_number cannot be blank",
            ));
        }
        if trimmed.chars().count() > MAX_ASSET_NUMBER_CHARS {
            return Err(FixedAssetError::new(
                "invalid_asset_number",
                format!("asset_number must be at most {MAX_ASSET_NUMBER_CHARS} characters"),
            ));
        }
    }

    if !input.cost_minor.is_positive() {
        return Err(FixedAssetError::new(
            "invalid_cost",
            "cost_minor must be greater than 0",
        ));
    }
    if input.salvage_value_minor.is_negative() {
        return Err(FixedAssetError::new(
            "invalid_salvage_value",
            "salvage_value_minor must be non-negative",
        ));
    }
    if input.salvage_value_minor > input.cost_minor {
        return Err(FixedAssetError::new(
            "invalid_salvage_value",
            "salvage_value_minor cannot exceed cost_minor",
        ));
    }

    if input.category == AssetCategory::Land && input.depreciation_method != DepreciationMethod::NoDepreciation {
        return Err(FixedAssetError::new(
            "land_must_not_depreciate",
            "land assets must use depreciation_method 'no_depreciation'",
        ));
    }

    let depreciable = is_depreciable(input.category, input.depreciation_method);
    if depreciable {
        match input.life_months {
            Some(m) if (1..=MAX_LIFE_MONTHS).contains(&m) => {}
            _ => {
                return Err(FixedAssetError::new(
                    "invalid_life_months",
                    format!("life_months must be between 1 and {MAX_LIFE_MONTHS} for depreciable assets"),
                ));
            }
        }
    } else if let Some(m) = input.life_months
        && !(1..=MAX_LIFE_MONTHS).contains(&m)
    {
        return Err(FixedAssetError::new(
            "invalid_life_months",
            format!("life_months must be between 1 and {MAX_LIFE_MONTHS}"),
        ));
    }

    let depreciable_base = input.cost_minor - input.salvage_value_minor;
    if input.acquisition_source == AcquisitionSource::OpeningBalance {
        let Some(opening_accum) = input.opening_accum_depreciation_minor else {
            return Err(FixedAssetError::new(
                "opening_accum_depreciation_required",
                "opening_accum_depreciation_minor is required for opening_balance assets",
            ));
        };
        if opening_accum.is_negative() {
            return Err(FixedAssetError::new(
                "invalid_opening_accum_depreciation",
                "opening_accum_depreciation_minor must be non-negative",
            ));
        }
        if !depreciable && opening_accum.is_positive() {
            return Err(FixedAssetError::new(
                "opening_accum_not_depreciable",
                "non-depreciable assets cannot have positive opening_accum_depreciation_minor",
            ));
        }
        if opening_accum > depreciable_base {
            return Err(FixedAssetError::new(
                "opening_accum_exceeds_depreciable_base",
                "opening_accum_depreciation_minor cannot exceed cost_minor minus salvage_value_minor",
            ));
        }
        if input.opening_date.is_none() {
            return Err(FixedAssetError::new(
                "opening_date_required",
                "opening_date is required for opening_balance assets",
            ));
        }
    } else if let Some(opening_accum) = input.opening_accum_depreciation_minor {
        if opening_accum.is_negative() {
            return Err(FixedAssetError::new(
                "invalid_opening_accum_depreciation",
                "opening_accum_depreciation_minor must be non-negative",
            ));
        }
        if opening_accum > depreciable_base {
            return Err(FixedAssetError::new(
                "opening_accum_exceeds_depreciable_base",
                "opening_accum_depreciation_minor cannot exceed cost_minor minus salvage_value_minor",
            ));
        }
    }

    validate_operational_metadata(&OperationalMetadataInput {
        description: input.description,
        serial_number: input.serial_number,
        location: input.location,
        assigned_to: input.assigned_to,
        warranty_start: input.warranty_start,
        warranty_end: input.warranty_end,
        insurance_policy_number: input.insurance_policy_number,
    })?;

    Ok(())
}

/// Inputs checked before activating a draft fixed asset.
#[derive(Debug, Clone)]
pub struct ActivationCheckInput {
    pub status: AssetStatus,
    pub category: AssetCategory,
    pub acquisition_source: AcquisitionSource,
    pub cost_minor: Cents,
    pub salvage_value_minor: Cents,
    pub life_months: Option<i32>,
    pub depreciation_method: DepreciationMethod,
    pub placed_in_service_date: Option<NaiveDate>,
    pub opening_accum_depreciation_minor: Option<Cents>,
    pub opening_date: Option<NaiveDate>,
    pub already_capitalized: bool,
    pub has_existing_depreciations: bool,
    pub asset_account_id: Uuid,
    pub asset_account_sub_type: Option<AccountSubType>,
    pub accum_depr_account_present: bool,
    pub accum_depr_account_sub_type: Option<AccountSubType>,
    pub expense_account_present: bool,
    pub expense_account_type: Option<AccountType>,
    pub payment_account_id: Option<Uuid>,
    pub loan_id: Option<Uuid>,
    pub loan_direction: Option<LoanDirection>,
}

/// Validates all domain prerequisites for `fixed_asset.activate`.
pub fn validate_activation(input: &ActivationCheckInput) -> Result<(), FixedAssetError> {
    if input.status != AssetStatus::Draft {
        return Err(FixedAssetError::new(
            "asset_not_draft",
            format!("asset must be a draft to activate (current status: {})", input.status),
        ));
    }
    if input.already_capitalized {
        return Err(FixedAssetError::new(
            "already_capitalized",
            "asset already has a capitalization journal entry",
        ));
    }
    if input.has_existing_depreciations {
        return Err(FixedAssetError::new(
            "depreciation_already_exists",
            "asset already has posted depreciation entries",
        ));
    }
    if !input.cost_minor.is_positive() {
        return Err(FixedAssetError::new(
            "invalid_cost",
            "cost_minor must be greater than 0",
        ));
    }
    if input.salvage_value_minor.is_negative() || input.salvage_value_minor > input.cost_minor {
        return Err(FixedAssetError::new(
            "invalid_salvage_value",
            "salvage_value_minor must be between 0 and cost_minor",
        ));
    }
    if input.placed_in_service_date.is_none() {
        return Err(FixedAssetError::new(
            "placed_in_service_date_required",
            "placed_in_service_date is required to activate an asset",
        ));
    }
    if input.category == AssetCategory::Land && input.depreciation_method != DepreciationMethod::NoDepreciation {
        return Err(FixedAssetError::new(
            "land_must_not_depreciate",
            "land assets must use depreciation_method 'no_depreciation'",
        ));
    }
    if input.asset_account_sub_type != Some(AccountSubType::FixedAsset) {
        return Err(FixedAssetError::new(
            "invalid_asset_account_sub_type",
            "asset_account must have sub_type 'fixed_asset'",
        ));
    }

    let depreciable = is_depreciable(input.category, input.depreciation_method);
    if depreciable {
        if !input.accum_depr_account_present {
            return Err(FixedAssetError::new(
                "accum_depr_account_required",
                "accum_depr_account_id is required for depreciable assets",
            ));
        }
        if input.accum_depr_account_sub_type != Some(AccountSubType::ContraAsset) {
            return Err(FixedAssetError::new(
                "invalid_accum_depr_account_sub_type",
                "accum_depr_account must have sub_type 'contra_asset'",
            ));
        }
        if !input.expense_account_present {
            return Err(FixedAssetError::new(
                "expense_account_required",
                "expense_account_id is required for depreciable assets",
            ));
        }
        if input.expense_account_type != Some(AccountType::Expense) {
            return Err(FixedAssetError::new(
                "invalid_expense_account_type",
                "expense_account must be an expense account",
            ));
        }
        match input.life_months {
            Some(m) if (1..=MAX_LIFE_MONTHS).contains(&m) => {}
            _ => {
                return Err(FixedAssetError::new(
                    "invalid_life_months",
                    format!("life_months must be between 1 and {MAX_LIFE_MONTHS} for depreciable assets"),
                ));
            }
        }
    }

    match input.acquisition_source {
        AcquisitionSource::Bill => {
            return Err(FixedAssetError::new(
                "bills_not_available",
                "bill-backed fixed asset activation is not available until bills are implemented (#86)",
            ));
        }
        AcquisitionSource::Cash => {
            let Some(pay_id) = input.payment_account_id else {
                return Err(FixedAssetError::new(
                    "payment_account_required",
                    "payment_account_id is required to activate a cash-acquired asset",
                ));
            };
            if pay_id == input.asset_account_id {
                return Err(FixedAssetError::new(
                    "payment_account_same_as_asset",
                    "payment_account_id cannot be the same as asset_account_id",
                ));
            }
        }
        AcquisitionSource::LoanFinanced => {
            if input.payment_account_id.is_some() {
                return Err(FixedAssetError::new(
                    "unexpected_payment_account",
                    "payment_account_id is only used for cash-acquired assets",
                ));
            }
            if input.loan_id.is_none() {
                return Err(FixedAssetError::new(
                    "loan_required",
                    "a linked borrowed loan is required to activate a loan_financed asset",
                ));
            }
            if input.loan_direction != Some(LoanDirection::Borrowed) {
                return Err(FixedAssetError::new(
                    "invalid_loan_direction",
                    "loan_financed assets must link to a borrowed loan",
                ));
            }
        }
        AcquisitionSource::OpeningBalance => {
            if input.payment_account_id.is_some() {
                return Err(FixedAssetError::new(
                    "unexpected_payment_account",
                    "payment_account_id is only used for cash-acquired assets",
                ));
            }
            let Some(opening_accum) = input.opening_accum_depreciation_minor else {
                return Err(FixedAssetError::new(
                    "opening_accum_depreciation_required",
                    "opening_accum_depreciation_minor is required for opening_balance assets",
                ));
            };
            if opening_accum.is_negative() {
                return Err(FixedAssetError::new(
                    "invalid_opening_accum_depreciation",
                    "opening_accum_depreciation_minor must be non-negative",
                ));
            }
            if !depreciable && opening_accum.is_positive() {
                return Err(FixedAssetError::new(
                    "opening_accum_not_depreciable",
                    "non-depreciable assets cannot have positive opening_accum_depreciation_minor",
                ));
            }
            let depreciable_base = input.cost_minor - input.salvage_value_minor;
            if opening_accum > depreciable_base {
                return Err(FixedAssetError::new(
                    "opening_accum_exceeds_depreciable_base",
                    "opening_accum_depreciation_minor cannot exceed cost_minor minus salvage_value_minor",
                ));
            }
            if opening_accum.is_positive() {
                if !input.accum_depr_account_present {
                    return Err(FixedAssetError::new(
                        "accum_depr_account_required",
                        "accum_depr_account_id is required when opening_accum_depreciation_minor is positive",
                    ));
                }
                if input.accum_depr_account_sub_type != Some(AccountSubType::ContraAsset) {
                    return Err(FixedAssetError::new(
                        "invalid_accum_depr_account_sub_type",
                        "accum_depr_account must have sub_type 'contra_asset'",
                    ));
                }
            }
            if input.opening_date.is_none() {
                return Err(FixedAssetError::new(
                    "opening_date_required",
                    "opening_date is required for opening_balance assets",
                ));
            }
        }
    }

    Ok(())
}

/// Inputs for building the balanced capitalization journal lines on activation.
#[derive(Debug, Clone)]
pub struct CapitalizationInput<'a> {
    pub asset_name: &'a str,
    pub acquisition_source: AcquisitionSource,
    pub cost_minor: Cents,
    pub asset_account_id: Uuid,
    pub accum_depr_account_id: Option<Uuid>,
    pub payment_account_id: Option<Uuid>,
    pub loan_name: Option<&'a str>,
    pub loan_liability_account_id: Option<Uuid>,
    pub opening_accum_depreciation_minor: Option<Cents>,
    pub opening_equity_account_id: Option<Uuid>,
}

/// Computes the opening-equity plug for an `opening_balance` asset (`cost - opening_accum`).
pub fn opening_balance_equity_plug(cost_minor: Cents, opening_accum_depreciation_minor: Option<Cents>) -> Cents {
    cost_minor - opening_accum_depreciation_minor.unwrap_or(Cents::ZERO)
}

/// Builds balanced double-entry capitalization lines for `fixed_asset.activate`.
pub fn build_capitalization_lines(input: &CapitalizationInput<'_>) -> Result<Vec<JournalLine>, FixedAssetError> {
    if !input.cost_minor.is_positive() {
        return Err(FixedAssetError::new(
            "invalid_cost",
            "cost_minor must be greater than 0",
        ));
    }

    match input.acquisition_source {
        AcquisitionSource::Bill => Err(FixedAssetError::new(
            "bills_not_available",
            "bill-backed fixed asset activation is not available until bills are implemented (#86)",
        )),
        AcquisitionSource::Cash => {
            let pay_id = input.payment_account_id.ok_or_else(|| {
                FixedAssetError::new(
                    "payment_account_required",
                    "payment_account_id is required for cash acquisition",
                )
            })?;
            Ok(vec![
                JournalLine {
                    account_id: input.asset_account_id,
                    side: Side::Debit,
                    amount: input.cost_minor,
                    memo: Some(format!("Capitalize {}", input.asset_name)),
                },
                JournalLine {
                    account_id: pay_id,
                    side: Side::Credit,
                    amount: input.cost_minor,
                    memo: Some("Cash payment".to_owned()),
                },
            ])
        }
        AcquisitionSource::LoanFinanced => {
            let liability_id = input
                .loan_liability_account_id
                .ok_or_else(|| FixedAssetError::new("loan_required", "linked loan liability account is required"))?;
            let credit_memo = match input.loan_name {
                Some(name) => format!("Financed via {name}"),
                None => "Financed via loan".to_owned(),
            };
            Ok(vec![
                JournalLine {
                    account_id: input.asset_account_id,
                    side: Side::Debit,
                    amount: input.cost_minor,
                    memo: Some(format!("Capitalize {}", input.asset_name)),
                },
                JournalLine {
                    account_id: liability_id,
                    side: Side::Credit,
                    amount: input.cost_minor,
                    memo: Some(credit_memo),
                },
            ])
        }
        AcquisitionSource::OpeningBalance => {
            let opening_accum = input.opening_accum_depreciation_minor.unwrap_or(Cents::ZERO);
            if opening_accum.is_negative() || opening_accum > input.cost_minor {
                return Err(FixedAssetError::new(
                    "invalid_opening_accum_depreciation",
                    "opening_accum_depreciation_minor must be between 0 and cost_minor",
                ));
            }
            let mut lines = Vec::with_capacity(3);
            lines.push(JournalLine {
                account_id: input.asset_account_id,
                side: Side::Debit,
                amount: input.cost_minor,
                memo: Some(format!("{} — opening cost", input.asset_name)),
            });

            if opening_accum.is_positive() {
                let accum_id = input.accum_depr_account_id.ok_or_else(|| {
                    FixedAssetError::new(
                        "accum_depr_account_required",
                        "accum_depr_account_id is required when opening_accum_depreciation_minor is positive",
                    )
                })?;
                lines.push(JournalLine {
                    account_id: accum_id,
                    side: Side::Credit,
                    amount: opening_accum,
                    memo: Some(format!("{} — opening accumulated depreciation", input.asset_name)),
                });
            }

            let net = opening_balance_equity_plug(input.cost_minor, Some(opening_accum));
            if net.is_positive() {
                let equity_id = input.opening_equity_account_id.ok_or_else(|| {
                    FixedAssetError::new("opening_equity_required", "opening equity account is required")
                })?;
                lines.push(JournalLine {
                    account_id: equity_id,
                    side: Side::Credit,
                    amount: net,
                    memo: Some("Opening equity".to_owned()),
                });
            }

            Ok(lines)
        }
    }
}

/// Regular straight-line monthly depreciation rate: `(cost - salvage) / life_months`.
///
/// The final scheduled month absorbs any integer-division remainder so cumulative
/// depreciation reaches `cost - salvage` exactly.
pub fn monthly_depreciation_minor(
    cost_minor: Cents,
    salvage_value_minor: Cents,
    life_months: Option<i32>,
    category: AssetCategory,
    method: DepreciationMethod,
) -> Cents {
    if !is_depreciable(category, method) {
        return Cents::ZERO;
    }
    let Some(life) = life_months else {
        return Cents::ZERO;
    };
    if life <= 0 {
        return Cents::ZERO;
    }
    let base = (cost_minor - salvage_value_minor).0;
    if base <= 0 {
        return Cents::ZERO;
    }
    Cents(base / i64::from(life))
}

/// Returns the last calendar day of `(year, month)`.
pub fn month_end(year: i32, month: u32) -> Result<NaiveDate, FixedAssetError> {
    let first = NaiveDate::from_ymd_opt(year, month, 1)
        .ok_or_else(|| FixedAssetError::new("date_overflow", "invalid calendar month"))?;
    let next_first = first
        .checked_add_months(Months::new(1))
        .ok_or_else(|| FixedAssetError::new("date_overflow", "schedule date overflow"))?;
    next_first
        .pred_opt()
        .ok_or_else(|| FixedAssetError::new("date_overflow", "schedule date overflow"))
}

/// Returns the month-end date `offset_months` months after `start_date`'s month
/// (`offset_months = 0` is `start_date`'s own month-end).
pub fn schedule_month_end(start_date: NaiveDate, offset_months: u32) -> Result<NaiveDate, FixedAssetError> {
    let first = NaiveDate::from_ymd_opt(start_date.year(), start_date.month(), 1)
        .ok_or_else(|| FixedAssetError::new("date_overflow", "invalid start_date"))?;
    let target_first = first
        .checked_add_months(Months::new(offset_months))
        .ok_or_else(|| FixedAssetError::new("date_overflow", "schedule date overflow"))?;
    month_end(target_first.year(), target_first.month())
}

/// Resolves the effective depreciation start date for a depreciable asset.
///
/// Explicit `depreciation_start_date` always wins. Otherwise, `opening_balance`
/// assets default to `opening_date` (since prior depreciation is already captured
/// in `opening_accum_depreciation_minor`), and other sources default to
/// `placed_in_service_date`.
pub fn resolve_depreciation_start_date(
    acquisition_source: AcquisitionSource,
    depreciation_start_date: Option<NaiveDate>,
    opening_date: Option<NaiveDate>,
    placed_in_service_date: Option<NaiveDate>,
) -> Option<NaiveDate> {
    depreciation_start_date.or(match acquisition_source {
        AcquisitionSource::OpeningBalance => opening_date.or(placed_in_service_date),
        _ => placed_in_service_date,
    })
}

/// Inputs for deriving an asset's straight-line depreciation schedule.
#[derive(Debug, Clone, Copy)]
pub struct ScheduleInput {
    pub cost_minor: Cents,
    pub salvage_value_minor: Cents,
    pub life_months: Option<i32>,
    pub category: AssetCategory,
    pub depreciation_method: DepreciationMethod,
    pub depreciation_start_date: Option<NaiveDate>,
    pub opening_accum_depreciation_minor: Option<Cents>,
}

/// One monthly entry in an asset's derived straight-line depreciation schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledDepreciation {
    pub period_number: i32,
    pub depreciation_date: NaiveDate,
    pub amount_minor: Cents,
    pub cumulative_depreciation_minor: Cents,
    pub ending_nbv_minor: Cents,
}

/// Derives the complete straight-line monthly depreciation schedule directly from
/// the asset's terms, putting any integer-division rounding remainder into the
/// final month so cumulative depreciation ends at `cost - salvage` exactly.
///
/// Each scheduled period falls on the last day of its calendar month starting
/// with `depreciation_start_date`'s month, always `>= depreciation_start_date`.
pub fn build_depreciation_schedule(input: &ScheduleInput) -> Result<Vec<ScheduledDepreciation>, FixedAssetError> {
    if !is_depreciable(input.category, input.depreciation_method) {
        return Ok(Vec::new());
    }
    let Some(life) = input.life_months else {
        return Ok(Vec::new());
    };
    if life <= 0 {
        return Ok(Vec::new());
    }
    if life > MAX_LIFE_MONTHS {
        return Err(FixedAssetError::new(
            "invalid_life_months",
            format!("life_months cannot exceed {MAX_LIFE_MONTHS}"),
        ));
    }
    let Some(start_date) = input.depreciation_start_date else {
        return Ok(Vec::new());
    };

    let depreciable_base = (input.cost_minor - input.salvage_value_minor).0;
    if depreciable_base <= 0 {
        return Ok(Vec::new());
    }
    let opening = input.opening_accum_depreciation_minor.unwrap_or(Cents::ZERO).0.max(0);
    let remaining = (depreciable_base - opening).max(0);
    if remaining == 0 {
        return Ok(Vec::new());
    }

    let life_i64 = i64::from(life);
    let regular = depreciable_base / life_i64;
    let base_rem = depreciable_base % life_i64;

    let amounts: Vec<(i32, i64)> = if opening == 0 {
        if regular == 0 {
            // Very small depreciable base (< life_months cents): post entire base on the last month.
            vec![(life, remaining)]
        } else {
            let mut v = Vec::with_capacity(life as usize);
            for p in 1..=life {
                let amt = if p == life { regular + base_rem } else { regular };
                v.push((p, amt));
            }
            v
        }
    } else if regular == 0 {
        vec![(1, remaining)]
    } else {
        let full_months = remaining / regular;
        let rem = remaining % regular;
        if full_months == 0 {
            vec![(1, rem)]
        } else if full_months >= life_i64 {
            let mut v = Vec::with_capacity(life as usize);
            let last_amt = remaining - regular * (life_i64 - 1);
            for p in 1..=life {
                let amt = if p == life { last_amt } else { regular };
                v.push((p, amt));
            }
            v
        } else if rem == 0 {
            (1..=(full_months as i32)).map(|p| (p, regular)).collect()
        } else if rem <= base_rem {
            // Absorb rounding residue into the final full month.
            let count = full_months as i32;
            let mut v = Vec::with_capacity(count as usize);
            for p in 1..=count {
                let amt = if p == count { regular + rem } else { regular };
                v.push((p, amt));
            }
            v
        } else {
            let count = full_months as i32;
            let mut v = Vec::with_capacity((count + 1) as usize);
            for p in 1..=count {
                v.push((p, regular));
            }
            v.push((count + 1, rem));
            v
        }
    };

    let mut schedule = Vec::with_capacity(amounts.len());
    let mut cumulative = opening;
    for (period_number, amt) in amounts {
        cumulative += amt;
        let depreciation_date = schedule_month_end(start_date, (period_number - 1) as u32)?;
        schedule.push(ScheduledDepreciation {
            period_number,
            depreciation_date,
            amount_minor: Cents(amt),
            cumulative_depreciation_minor: Cents(cumulative),
            ending_nbv_minor: Cents(input.cost_minor.0 - cumulative),
        });
    }

    Ok(schedule)
}

/// Computes expected accumulated depreciation through `as_of` (inclusive of any
/// schedule month whose month-end `<= as_of`, plus opening accumulated depreciation).
pub fn expected_accum_depreciation_minor(input: &ScheduleInput, as_of: NaiveDate) -> Result<Cents, FixedAssetError> {
    let opening = input.opening_accum_depreciation_minor.unwrap_or(Cents::ZERO);
    if !is_depreciable(input.category, input.depreciation_method) || input.depreciation_start_date.is_none() {
        return Ok(opening);
    }
    let schedule = build_depreciation_schedule(input)?;
    let scheduled_due: i64 = schedule
        .iter()
        .filter(|p| p.depreciation_date <= as_of)
        .map(|p| p.amount_minor.0)
        .sum();
    Ok(Cents(opening.0 + scheduled_due))
}

/// Computed economics and depreciation status for one fixed asset as of a date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetEconomics {
    pub original_cost_minor: Cents,
    pub depreciable_base_minor: Cents,
    pub monthly_depreciation_minor: Cents,
    pub accumulated_depreciation_minor: Cents,
    pub expected_accum_depreciation_minor: Cents,
    pub net_book_value_minor: Cents,
    pub depreciation_status: DepreciationStatus,
    pub loan_balance_minor: Option<Cents>,
    pub equity_in_asset_minor: Option<Cents>,
}

/// Computes an asset's economics and depreciation status as of `as_of`.
///
/// `posted_depreciations_minor` is the sum of active (non-reversed) posted
/// depreciation entries linked to this asset (excluding `opening_accum_depreciation_minor`).
pub fn compute_economics(
    status: AssetStatus,
    schedule_input: &ScheduleInput,
    posted_depreciations_minor: Cents,
    loan_balance_minor: Option<Cents>,
    as_of: NaiveDate,
) -> Result<AssetEconomics, FixedAssetError> {
    let depreciable = is_depreciable(schedule_input.category, schedule_input.depreciation_method);
    let depreciable_base = if depreciable {
        (schedule_input.cost_minor - schedule_input.salvage_value_minor).max(Cents::ZERO)
    } else {
        Cents::ZERO
    };
    let monthly = monthly_depreciation_minor(
        schedule_input.cost_minor,
        schedule_input.salvage_value_minor,
        schedule_input.life_months,
        schedule_input.category,
        schedule_input.depreciation_method,
    );
    let opening = schedule_input.opening_accum_depreciation_minor.unwrap_or(Cents::ZERO);
    let posted_accum = opening + posted_depreciations_minor;
    let nbv = schedule_input.cost_minor - posted_accum;
    let expected_accum = expected_accum_depreciation_minor(schedule_input, as_of)?;

    let depreciation_status = if !depreciable || status != AssetStatus::Active {
        DepreciationStatus::None
    } else if posted_accum >= depreciable_base {
        DepreciationStatus::Completed
    } else if posted_accum == expected_accum {
        DepreciationStatus::InSync
    } else {
        DepreciationStatus::OutOfSync
    };

    let equity_in_asset_minor = loan_balance_minor.map(|bal| nbv - bal);

    Ok(AssetEconomics {
        original_cost_minor: schedule_input.cost_minor,
        depreciable_base_minor: depreciable_base,
        monthly_depreciation_minor: monthly,
        accumulated_depreciation_minor: posted_accum,
        expected_accum_depreciation_minor: expected_accum,
        net_book_value_minor: nbv,
        depreciation_status,
        loan_balance_minor,
        equity_in_asset_minor,
    })
}

/// Returns all scheduled depreciation periods due on or before `through_date`,
/// stopping at `disposal_date` when the asset has been disposed so no
/// depreciation is ever due after disposal.
pub fn due_depreciation_periods(
    schedule: &[ScheduledDepreciation],
    through_date: NaiveDate,
    disposal_date: Option<NaiveDate>,
) -> Vec<&ScheduledDepreciation> {
    let cutoff = disposal_date.map_or(through_date, |d| through_date.min(d));
    schedule.iter().filter(|p| p.depreciation_date <= cutoff).collect()
}

/// Lifecycle event type recorded against a fixed asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetEventType {
    Install,
    Maintenance,
    Repair,
    Inspection,
    Move,
    WarrantyClaim,
    Disposal,
}

impl AssetEventType {
    pub const fn as_str(self) -> &'static str {
        match self {
            AssetEventType::Install => "install",
            AssetEventType::Maintenance => "maintenance",
            AssetEventType::Repair => "repair",
            AssetEventType::Inspection => "inspection",
            AssetEventType::Move => "move",
            AssetEventType::WarrantyClaim => "warranty_claim",
            AssetEventType::Disposal => "disposal",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            AssetEventType::Install => "Install",
            AssetEventType::Maintenance => "Maintenance",
            AssetEventType::Repair => "Repair",
            AssetEventType::Inspection => "Inspection",
            AssetEventType::Move => "Move",
            AssetEventType::WarrantyClaim => "Warranty Claim",
            AssetEventType::Disposal => "Disposal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "install" => Some(AssetEventType::Install),
            "maintenance" => Some(AssetEventType::Maintenance),
            "repair" => Some(AssetEventType::Repair),
            "inspection" => Some(AssetEventType::Inspection),
            "move" => Some(AssetEventType::Move),
            "warranty_claim" => Some(AssetEventType::WarrantyClaim),
            "disposal" => Some(AssetEventType::Disposal),
            _ => None,
        }
    }

    pub const fn from_rails_enum(v: i32) -> Option<Self> {
        match v {
            0 => Some(AssetEventType::Install),
            1 => Some(AssetEventType::Maintenance),
            2 => Some(AssetEventType::Repair),
            3 => Some(AssetEventType::Inspection),
            4 => Some(AssetEventType::Move),
            5 => Some(AssetEventType::WarrantyClaim),
            6 => Some(AssetEventType::Disposal),
            _ => None,
        }
    }
}

impl fmt::Display for AssetEventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AssetEventType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown asset event type: {s:?}"))
    }
}

/// Inputs checked when creating a fixed asset lifecycle event.
#[derive(Debug, Clone)]
pub struct AssetEventInput<'a> {
    pub cost_minor: Option<Cents>,
    pub location: Option<&'a str>,
    pub notes: Option<&'a str>,
}

/// Validates a fixed asset lifecycle event's fields (independent of DB lookups).
pub fn validate_asset_event(input: &AssetEventInput<'_>) -> Result<(), FixedAssetError> {
    if let Some(cost) = input.cost_minor
        && !cost.is_positive()
    {
        return Err(FixedAssetError::new(
            "invalid_event_cost",
            "cost_minor must be greater than 0 when provided",
        ));
    }
    if let Some(loc) = input.location
        && loc.trim().chars().count() > MAX_METADATA_CHARS
    {
        return Err(FixedAssetError::new(
            "invalid_location",
            format!("location must be at most {MAX_METADATA_CHARS} characters"),
        ));
    }
    if let Some(notes) = input.notes
        && notes.chars().count() > MAX_DESCRIPTION_CHARS
    {
        return Err(FixedAssetError::new(
            "invalid_notes",
            format!("notes must be at most {MAX_DESCRIPTION_CHARS} characters"),
        ));
    }
    Ok(())
}

/// Inputs checked before drafting a journal entry for an asset event's cost.
#[derive(Debug, Clone)]
pub struct EventCostCheckInput {
    pub already_recorded: bool,
    pub cost_minor: Option<Cents>,
    pub expense_account_type: AccountType,
    pub cash_account_type: AccountType,
    pub cash_account_sub_type: Option<AccountSubType>,
}

/// Validates domain rules for `fixed_asset.record_event_cost`.
pub fn validate_event_cost_recording(input: &EventCostCheckInput) -> Result<Cents, FixedAssetError> {
    if input.already_recorded {
        return Err(FixedAssetError::new(
            "cost_already_recorded",
            "event cost has already been recorded",
        ));
    }
    let Some(cost) = input.cost_minor.filter(|c| c.is_positive()) else {
        return Err(FixedAssetError::new(
            "no_event_cost",
            "event has no positive cost to record",
        ));
    };
    if input.expense_account_type != AccountType::Expense {
        return Err(FixedAssetError::new(
            "invalid_expense_account_type",
            "expense_account_id must be an expense account",
        ));
    }
    if input.cash_account_type != AccountType::Asset
        || !matches!(
            input.cash_account_sub_type,
            Some(AccountSubType::Cash | AccountSubType::Bank)
        )
    {
        return Err(FixedAssetError::new(
            "invalid_cash_account_type",
            "cash_account_id must be a cash or bank asset account",
        ));
    }
    Ok(cost)
}

/// Builds balanced double-entry lines for recording an asset event's cost:
/// Dr `expense_account_id`, Cr `cash_account_id`.
pub fn build_event_cost_lines(
    event_type: AssetEventType,
    cost_minor: Cents,
    expense_account_id: Uuid,
    cash_account_id: Uuid,
) -> Result<Vec<JournalLine>, FixedAssetError> {
    if !cost_minor.is_positive() {
        return Err(FixedAssetError::new(
            "no_event_cost",
            "event cost_minor must be greater than 0",
        ));
    }
    Ok(vec![
        JournalLine {
            account_id: expense_account_id,
            side: Side::Debit,
            amount: cost_minor,
            memo: Some(format!("{} expense", event_type.display_label())),
        },
        JournalLine {
            account_id: cash_account_id,
            side: Side::Credit,
            amount: cost_minor,
            memo: Some("Cash payment".to_owned()),
        },
    ])
}

/// Inputs checked before disposing of an active fixed asset.
#[derive(Debug, Clone)]
pub struct DisposalCheckInput<'a> {
    pub status: AssetStatus,
    pub already_disposed: bool,
    pub placed_in_service_date: Option<NaiveDate>,
    pub latest_posted_depreciation_date: Option<NaiveDate>,
    pub disposal_date: NaiveDate,
    pub cost_minor: Cents,
    pub posted_accum_depreciation_minor: Cents,
    pub disposal_proceeds_minor: Cents,
    pub asset_account_id: Uuid,
    pub accum_depr_account_id: Option<Uuid>,
    pub gain_loss_account_id: Option<Uuid>,
    pub proceeds_account_id: Option<Uuid>,
    pub proceeds_account_type: Option<AccountType>,
    pub proceeds_account_sub_type: Option<AccountSubType>,
    pub notes: Option<&'a str>,
}

/// Validates all domain prerequisites for `fixed_asset.dispose`.
pub fn validate_disposal(input: &DisposalCheckInput<'_>) -> Result<(), FixedAssetError> {
    if input.status != AssetStatus::Active {
        return Err(FixedAssetError::new(
            "asset_not_active",
            format!("asset must be active to dispose (current status: {})", input.status),
        ));
    }
    if input.already_disposed {
        return Err(FixedAssetError::new(
            "already_disposed",
            "asset already has a disposal journal entry",
        ));
    }
    if let Some(pis) = input.placed_in_service_date
        && input.disposal_date < pis
    {
        return Err(FixedAssetError::new(
            "disposal_date_before_in_service",
            "disposal_date must be on or after placed_in_service_date",
        ));
    }
    if let Some(latest_dep) = input.latest_posted_depreciation_date
        && input.disposal_date < latest_dep
    {
        return Err(FixedAssetError::new(
            "depreciation_posted_after_disposal_date",
            format!(
                "cannot dispose asset on {} because depreciation is already posted through {}; reverse later depreciation entries first",
                input.disposal_date, latest_dep
            ),
        ));
    }
    if !input.cost_minor.is_positive() {
        return Err(FixedAssetError::new(
            "invalid_cost",
            "cost_minor must be greater than 0",
        ));
    }
    if input.posted_accum_depreciation_minor.is_negative() || input.posted_accum_depreciation_minor > input.cost_minor {
        return Err(FixedAssetError::new(
            "invalid_accum_depreciation",
            "posted accumulated depreciation must be between 0 and cost_minor",
        ));
    }
    if input.disposal_proceeds_minor.is_negative() {
        return Err(FixedAssetError::new(
            "invalid_disposal_proceeds",
            "disposal_proceeds_minor must be non-negative",
        ));
    }
    if input.posted_accum_depreciation_minor.is_positive() && input.accum_depr_account_id.is_none() {
        return Err(FixedAssetError::new(
            "accum_depr_account_required",
            "accum_depr_account_id is required when posted accumulated depreciation is positive",
        ));
    }
    if input.gain_loss_account_id.is_none() {
        return Err(FixedAssetError::new(
            "gain_loss_account_required",
            "gain/loss account is required for disposal",
        ));
    }
    if input.disposal_proceeds_minor.is_positive() {
        let Some(proceeds_id) = input.proceeds_account_id else {
            return Err(FixedAssetError::new(
                "proceeds_account_required",
                "proceeds_account_id is required when disposal_proceeds_minor is positive",
            ));
        };
        if proceeds_id == input.asset_account_id {
            return Err(FixedAssetError::new(
                "proceeds_account_same_as_asset",
                "proceeds_account_id cannot be the same as asset_account_id",
            ));
        }
        if input.proceeds_account_type != Some(AccountType::Asset)
            || input.proceeds_account_sub_type == Some(AccountSubType::ContraAsset)
        {
            return Err(FixedAssetError::new(
                "invalid_proceeds_account_type",
                "proceeds_account_id must be a non-contra asset account (e.g. cash or bank)",
            ));
        }
    }
    if let Some(notes) = input.notes
        && notes.chars().count() > MAX_DESCRIPTION_CHARS
    {
        return Err(FixedAssetError::new(
            "invalid_notes",
            format!("notes must be at most {MAX_DESCRIPTION_CHARS} characters"),
        ));
    }
    Ok(())
}

/// Inputs for building the balanced disposal journal lines.
#[derive(Debug, Clone, Copy)]
pub struct DisposalLinesInput {
    pub cost_minor: Cents,
    pub posted_accum_depreciation_minor: Cents,
    pub disposal_proceeds_minor: Cents,
    pub asset_account_id: Uuid,
    pub accum_depr_account_id: Option<Uuid>,
    pub gain_loss_account_id: Uuid,
    pub proceeds_account_id: Option<Uuid>,
}

/// Balanced disposal journal lines together with computed NBV and gain/loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisposalLinesResult {
    pub lines: Vec<JournalLine>,
    pub net_book_value_minor: Cents,
    /// `proceeds - net_book_value`: positive is a gain (credited), negative is
    /// a loss (debited), zero is break-even (no gain/loss line).
    pub gain_loss_minor: Cents,
}

/// Builds balanced double-entry disposal lines:
/// - Dr `proceeds_account_id` for `disposal_proceeds_minor` (when > 0; required)
/// - Dr `accum_depr_account_id` for `posted_accum_depreciation_minor` (when > 0)
/// - Cr `asset_account_id` for `cost_minor`
/// - Cr `gain_loss_account_id` for gain (> 0) or Dr `gain_loss_account_id` for loss (< 0)
pub fn build_disposal_lines(input: &DisposalLinesInput) -> Result<DisposalLinesResult, FixedAssetError> {
    if !input.cost_minor.is_positive() {
        return Err(FixedAssetError::new(
            "invalid_cost",
            "cost_minor must be greater than 0",
        ));
    }
    if input.posted_accum_depreciation_minor.is_negative() || input.posted_accum_depreciation_minor > input.cost_minor {
        return Err(FixedAssetError::new(
            "invalid_accum_depreciation",
            "posted accumulated depreciation must be between 0 and cost_minor",
        ));
    }
    if input.disposal_proceeds_minor.is_negative() {
        return Err(FixedAssetError::new(
            "invalid_disposal_proceeds",
            "disposal_proceeds_minor must be non-negative",
        ));
    }

    let nbv = input.cost_minor - input.posted_accum_depreciation_minor;
    let gain_loss = input.disposal_proceeds_minor - nbv;

    let mut lines = Vec::with_capacity(4);

    if input.disposal_proceeds_minor.is_positive() {
        let proceeds_id = input.proceeds_account_id.ok_or_else(|| {
            FixedAssetError::new(
                "proceeds_account_required",
                "proceeds_account_id is required when disposal_proceeds_minor is positive",
            )
        })?;
        lines.push(JournalLine {
            account_id: proceeds_id,
            side: Side::Debit,
            amount: input.disposal_proceeds_minor,
            memo: Some("Disposal proceeds".to_owned()),
        });
    }

    if input.posted_accum_depreciation_minor.is_positive() {
        let accum_id = input.accum_depr_account_id.ok_or_else(|| {
            FixedAssetError::new(
                "accum_depr_account_required",
                "accum_depr_account_id is required when posted accumulated depreciation is positive",
            )
        })?;
        lines.push(JournalLine {
            account_id: accum_id,
            side: Side::Debit,
            amount: input.posted_accum_depreciation_minor,
            memo: Some("Remove accumulated depreciation".to_owned()),
        });
    }

    lines.push(JournalLine {
        account_id: input.asset_account_id,
        side: Side::Credit,
        amount: input.cost_minor,
        memo: Some("Remove asset at cost".to_owned()),
    });

    if gain_loss.is_positive() {
        lines.push(JournalLine {
            account_id: input.gain_loss_account_id,
            side: Side::Credit,
            amount: gain_loss,
            memo: Some("Gain on disposal".to_owned()),
        });
    } else if gain_loss.is_negative() {
        lines.push(JournalLine {
            account_id: input.gain_loss_account_id,
            side: Side::Debit,
            amount: Cents(-gain_loss.0),
            memo: Some("Loss on disposal".to_owned()),
        });
    }

    Ok(DisposalLinesResult {
        lines,
        net_book_value_minor: nbv,
        gain_loss_minor: gain_loss,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{JournalEntry, validate_entry};
    use proptest::prelude::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn base_draft<'a>() -> DraftAssetInput<'a> {
        DraftAssetInput {
            asset_number: None,
            name: "Delivery Van",
            description: None,
            category: AssetCategory::Vehicle,
            acquisition_source: AcquisitionSource::Cash,
            cost_minor: Cents(120_000),
            salvage_value_minor: Cents::ZERO,
            life_months: Some(12),
            depreciation_method: DepreciationMethod::StraightLine,
            opening_accum_depreciation_minor: None,
            opening_date: None,
            serial_number: None,
            location: None,
            assigned_to: None,
            warranty_start: None,
            warranty_end: None,
            insurance_policy_number: None,
        }
    }

    #[test]
    fn draft_validation_matches_rails_model_specs() {
        assert!(validate_draft(&base_draft()).is_ok());

        // Requires name
        let mut no_name = base_draft();
        no_name.name = "   ";
        assert_eq!(validate_draft(&no_name).unwrap_err().code, "invalid_name");

        // Requires cost > 0
        let mut zero_cost = base_draft();
        zero_cost.cost_minor = Cents::ZERO;
        assert_eq!(validate_draft(&zero_cost).unwrap_err().code, "invalid_cost");

        // Salvage cannot exceed cost or be negative
        let mut neg_salvage = base_draft();
        neg_salvage.salvage_value_minor = Cents(-1);
        assert_eq!(validate_draft(&neg_salvage).unwrap_err().code, "invalid_salvage_value");
        let mut high_salvage = base_draft();
        high_salvage.salvage_value_minor = Cents(120_001);
        assert_eq!(validate_draft(&high_salvage).unwrap_err().code, "invalid_salvage_value");

        // Requires life_months > 0 for depreciable assets
        let mut zero_life = base_draft();
        zero_life.life_months = Some(0);
        assert_eq!(validate_draft(&zero_life).unwrap_err().code, "invalid_life_months");

        // Forces land to use no_depreciation
        let mut land_depr = base_draft();
        land_depr.category = AssetCategory::Land;
        land_depr.depreciation_method = DepreciationMethod::StraightLine;
        assert_eq!(validate_draft(&land_depr).unwrap_err().code, "land_must_not_depreciate");

        let mut land_ok = base_draft();
        land_ok.category = AssetCategory::Land;
        land_ok.depreciation_method = DepreciationMethod::NoDepreciation;
        land_ok.life_months = None;
        assert!(validate_draft(&land_ok).is_ok());

        // Requires opening balance fields for opening_balance source
        let mut ob_missing = base_draft();
        ob_missing.acquisition_source = AcquisitionSource::OpeningBalance;
        assert_eq!(
            validate_draft(&ob_missing).unwrap_err().code,
            "opening_accum_depreciation_required"
        );

        let mut ob_no_date = base_draft();
        ob_no_date.acquisition_source = AcquisitionSource::OpeningBalance;
        ob_no_date.opening_accum_depreciation_minor = Some(Cents(30_000));
        assert_eq!(validate_draft(&ob_no_date).unwrap_err().code, "opening_date_required");

        let mut ob_ok = ob_no_date;
        ob_ok.opening_date = Some(d(2026, 1, 1));
        assert!(validate_draft(&ob_ok).is_ok());
    }

    #[test]
    fn monthly_depreciation_matches_rails_specs() {
        assert_eq!(
            monthly_depreciation_minor(
                Cents(120_000),
                Cents::ZERO,
                Some(12),
                AssetCategory::Equipment,
                DepreciationMethod::StraightLine,
            ),
            Cents(10_000)
        );
        assert_eq!(
            monthly_depreciation_minor(
                Cents(120_000),
                Cents(12_000),
                Some(12),
                AssetCategory::Equipment,
                DepreciationMethod::StraightLine,
            ),
            Cents(9_000)
        );
        assert_eq!(
            monthly_depreciation_minor(
                Cents(60_000),
                Cents(6_000),
                Some(12),
                AssetCategory::Equipment,
                DepreciationMethod::StraightLine,
            ),
            Cents(4_500)
        );
        assert_eq!(
            monthly_depreciation_minor(
                Cents(400_000),
                Cents::ZERO,
                None,
                AssetCategory::Land,
                DepreciationMethod::NoDepreciation,
            ),
            Cents::ZERO
        );
    }

    #[test]
    fn schedule_puts_rounding_remainder_on_last_month() {
        let sched = build_depreciation_schedule(&ScheduleInput {
            cost_minor: Cents(10_000),
            salvage_value_minor: Cents::ZERO,
            life_months: Some(3),
            category: AssetCategory::Equipment,
            depreciation_method: DepreciationMethod::StraightLine,
            depreciation_start_date: Some(d(2026, 1, 1)),
            opening_accum_depreciation_minor: None,
        })
        .unwrap();

        assert_eq!(sched.len(), 3);
        assert_eq!(sched[0].depreciation_date, d(2026, 1, 31));
        assert_eq!(sched[0].amount_minor, Cents(3_333));
        assert_eq!(sched[1].depreciation_date, d(2026, 2, 28));
        assert_eq!(sched[1].amount_minor, Cents(3_333));
        assert_eq!(sched[2].depreciation_date, d(2026, 3, 31));
        assert_eq!(sched[2].amount_minor, Cents(3_334)); // takes the +1 cent remainder
        assert_eq!(sched[2].cumulative_depreciation_minor, Cents(10_000));
        assert_eq!(sched[2].ending_nbv_minor, Cents::ZERO);
    }

    #[test]
    fn expected_accum_matches_rails_specs() {
        let input = ScheduleInput {
            cost_minor: Cents(120_000),
            salvage_value_minor: Cents::ZERO,
            life_months: Some(12),
            category: AssetCategory::Equipment,
            depreciation_method: DepreciationMethod::StraightLine,
            depreciation_start_date: Some(d(2026, 1, 1)),
            opening_accum_depreciation_minor: None,
        };

        // 3 months elapsed (Jan, Feb, Mar) as of Apr 1
        assert_eq!(
            expected_accum_depreciation_minor(&input, d(2026, 4, 1)).unwrap(),
            Cents(30_000)
        );
        // Caps at full life
        assert_eq!(
            expected_accum_depreciation_minor(&input, d(2028, 1, 1)).unwrap(),
            Cents(120_000)
        );
        // Returns 0 before depreciation starts
        let later = ScheduleInput {
            depreciation_start_date: Some(d(2026, 6, 1)),
            ..input
        };
        assert_eq!(
            expected_accum_depreciation_minor(&later, d(2026, 3, 1)).unwrap(),
            Cents::ZERO
        );
    }

    #[test]
    fn asset_number_auto_sequences_past_9999() {
        assert_eq!(next_asset_number(std::iter::empty::<&str>()), "FA-0001");
        assert_eq!(next_asset_number(["FA-0001"]), "FA-0002");
        assert_eq!(next_asset_number(["FA-0001", "FA-0010", "FA-0002"]), "FA-0011");
        assert_eq!(next_asset_number(["FA-9999", "FA-10000"]), "FA-10001");
    }

    #[test]
    fn capitalization_lines_balance_for_all_sources() {
        let asset_acct = Uuid::from_u128(1);
        let pay_acct = Uuid::from_u128(2);
        let loan_acct = Uuid::from_u128(3);
        let accum_acct = Uuid::from_u128(4);
        let eq_acct = Uuid::from_u128(5);

        // Cash
        let cash_lines = build_capitalization_lines(&CapitalizationInput {
            asset_name: "Forklift",
            acquisition_source: AcquisitionSource::Cash,
            cost_minor: Cents(120_000),
            asset_account_id: asset_acct,
            accum_depr_account_id: None,
            payment_account_id: Some(pay_acct),
            loan_name: None,
            loan_liability_account_id: None,
            opening_accum_depreciation_minor: None,
            opening_equity_account_id: None,
        })
        .unwrap();
        assert_eq!(cash_lines.len(), 2);
        assert!(validate_entry(&JournalEntry::new(d(2026, 3, 1), None, cash_lines)).is_ok());

        // Loan financed
        let loan_lines = build_capitalization_lines(&CapitalizationInput {
            asset_name: "Truck",
            acquisition_source: AcquisitionSource::LoanFinanced,
            cost_minor: Cents(500_000),
            asset_account_id: asset_acct,
            accum_depr_account_id: None,
            payment_account_id: None,
            loan_name: Some("Equipment Loan"),
            loan_liability_account_id: Some(loan_acct),
            opening_accum_depreciation_minor: None,
            opening_equity_account_id: None,
        })
        .unwrap();
        assert_eq!(loan_lines.len(), 2);
        assert!(validate_entry(&JournalEntry::new(d(2026, 3, 1), None, loan_lines)).is_ok());

        // Opening balance with accumulated depreciation (3 lines)
        let ob_lines = build_capitalization_lines(&CapitalizationInput {
            asset_name: "CNC Mill",
            acquisition_source: AcquisitionSource::OpeningBalance,
            cost_minor: Cents(120_000),
            asset_account_id: asset_acct,
            accum_depr_account_id: Some(accum_acct),
            payment_account_id: None,
            loan_name: None,
            loan_liability_account_id: None,
            opening_accum_depreciation_minor: Some(Cents(30_000)),
            opening_equity_account_id: Some(eq_acct),
        })
        .unwrap();
        assert_eq!(ob_lines.len(), 3);
        assert_eq!(ob_lines[0].side, Side::Debit);
        assert_eq!(ob_lines[0].amount, Cents(120_000));
        assert_eq!(ob_lines[1].side, Side::Credit);
        assert_eq!(ob_lines[1].amount, Cents(30_000));
        assert_eq!(ob_lines[2].side, Side::Credit);
        assert_eq!(ob_lines[2].amount, Cents(90_000));
        assert!(validate_entry(&JournalEntry::new(d(2026, 1, 1), None, ob_lines)).is_ok());

        // Bill refused until #86
        let bill_err = build_capitalization_lines(&CapitalizationInput {
            asset_name: "Server",
            acquisition_source: AcquisitionSource::Bill,
            cost_minor: Cents(100_000),
            asset_account_id: asset_acct,
            accum_depr_account_id: None,
            payment_account_id: None,
            loan_name: None,
            loan_liability_account_id: None,
            opening_accum_depreciation_minor: None,
            opening_equity_account_id: None,
        })
        .unwrap_err();
        assert_eq!(bill_err.code, "bills_not_available");
    }

    #[test]
    fn economics_computes_nbv_status_and_loan_equity() {
        let sched_input = ScheduleInput {
            cost_minor: Cents(120_000),
            salvage_value_minor: Cents::ZERO,
            life_months: Some(12),
            category: AssetCategory::Equipment,
            depreciation_method: DepreciationMethod::StraightLine,
            depreciation_start_date: Some(d(2026, 1, 1)),
            opening_accum_depreciation_minor: Some(Cents(30_000)),
        };

        // Active, 3 months posted on top of 30_000 opening = 60_000; expected as of Apr 1 = 60_000 -> in_sync
        let econ = compute_economics(
            AssetStatus::Active,
            &sched_input,
            Cents(30_000),
            Some(Cents(45_000)),
            d(2026, 4, 1),
        )
        .unwrap();
        assert_eq!(econ.accumulated_depreciation_minor, Cents(60_000));
        assert_eq!(econ.net_book_value_minor, Cents(60_000));
        assert_eq!(econ.expected_accum_depreciation_minor, Cents(60_000));
        assert_eq!(econ.depreciation_status, DepreciationStatus::InSync);
        assert_eq!(econ.equity_in_asset_minor, Some(Cents(15_000)));

        // Behind schedule -> out_of_sync
        let behind = compute_economics(AssetStatus::Active, &sched_input, Cents(10_000), None, d(2026, 4, 1)).unwrap();
        assert_eq!(behind.depreciation_status, DepreciationStatus::OutOfSync);

        // Fully depreciated (30_000 opening + 90_000 posted = 120_000) -> completed
        let done = compute_economics(AssetStatus::Active, &sched_input, Cents(90_000), None, d(2026, 10, 1)).unwrap();
        assert_eq!(done.depreciation_status, DepreciationStatus::Completed);
        assert_eq!(done.net_book_value_minor, Cents::ZERO);
    }

    proptest! {
        #[test]
        fn straight_line_schedule_ends_exactly_at_cost_minus_salvage(
            cost in 1i64..100_000_000i64,
            salvage_pct in 0u32..=100u32,
            life in 1i32..=360i32,
            opening_pct in 0u32..=100u32,
            year in 2020i32..=2035i32,
            month in 1u32..=12u32,
        ) {
            let salvage = (cost * i64::from(salvage_pct)) / 100;
            let base = cost - salvage;
            let opening = (base * i64::from(opening_pct)) / 100;
            let start = NaiveDate::from_ymd_opt(year, month, 1).unwrap();

            let input = ScheduleInput {
                cost_minor: Cents(cost),
                salvage_value_minor: Cents(salvage),
                life_months: Some(life),
                category: AssetCategory::Equipment,
                depreciation_method: DepreciationMethod::StraightLine,
                depreciation_start_date: Some(start),
                opening_accum_depreciation_minor: (opening > 0).then_some(Cents(opening)),
            };
            let sched = build_depreciation_schedule(&input).unwrap();

            prop_assert!(sched.len() <= life as usize);
            let sum_posted: i64 = sched.iter().map(|p| p.amount_minor.0).sum();
            prop_assert_eq!(opening + sum_posted, base);

            for p in &sched {
                prop_assert!(p.amount_minor.is_positive());
                prop_assert!(p.depreciation_date >= start);
            }
            for win in sched.windows(2) {
                prop_assert!(win[1].period_number > win[0].period_number);
                prop_assert!(win[1].depreciation_date > win[0].depreciation_date);
                prop_assert!(win[1].cumulative_depreciation_minor > win[0].cumulative_depreciation_minor);
            }
            if let Some(last) = sched.last() {
                prop_assert_eq!(last.cumulative_depreciation_minor, Cents(base));
                prop_assert_eq!(last.ending_nbv_minor, Cents(salvage));
            }
            if opening == 0 && base >= i64::from(life) {
                prop_assert_eq!(sched.len(), life as usize);
                let regular = base / i64::from(life);
                for p in &sched[..sched.len() - 1] {
                    prop_assert_eq!(p.amount_minor, Cents(regular));
                }
                prop_assert_eq!(
                    sched.last().unwrap().amount_minor,
                    Cents(regular + (base % i64::from(life)))
                );
            }
        }

        #[test]
        fn opening_balance_capitalization_always_balances(
            cost in 1i64..100_000_000i64,
            opening_pct in 0u32..=100u32,
        ) {
            let opening = (cost * i64::from(opening_pct)) / 100;
            let lines = build_capitalization_lines(&CapitalizationInput {
                asset_name: "Asset",
                acquisition_source: AcquisitionSource::OpeningBalance,
                cost_minor: Cents(cost),
                asset_account_id: Uuid::from_u128(1),
                accum_depr_account_id: Some(Uuid::from_u128(2)),
                payment_account_id: None,
                loan_name: None,
                loan_liability_account_id: None,
                opening_accum_depreciation_minor: Some(Cents(opening)),
                opening_equity_account_id: Some(Uuid::from_u128(3)),
            }).unwrap();
            let entry = JournalEntry::new(d(2026, 1, 1), None, lines);
            prop_assert!(validate_entry(&entry).is_ok());
        }

        #[test]
        fn disposal_lines_always_balance(
            cost in 1i64..100_000_000i64,
            accum_pct in 0u32..=100u32,
            proceeds in 0i64..150_000_000i64,
        ) {
            let accum = (cost * i64::from(accum_pct)) / 100;
            let res = build_disposal_lines(&DisposalLinesInput {
                cost_minor: Cents(cost),
                posted_accum_depreciation_minor: Cents(accum),
                disposal_proceeds_minor: Cents(proceeds),
                asset_account_id: Uuid::from_u128(1),
                accum_depr_account_id: Some(Uuid::from_u128(2)),
                gain_loss_account_id: Uuid::from_u128(3),
                proceeds_account_id: Some(Uuid::from_u128(4)),
            })
            .unwrap();
            prop_assert_eq!(res.net_book_value_minor, Cents(cost - accum));
            prop_assert_eq!(res.gain_loss_minor, Cents(proceeds - (cost - accum)));
            let entry = JournalEntry::new(d(2026, 6, 15), None, res.lines);
            prop_assert!(validate_entry(&entry).is_ok());
        }
    }

    #[test]
    fn disposal_lines_match_rails_gain_loss_zero_and_breakeven_cases() {
        let asset_acct = Uuid::from_u128(1);
        let accum_acct = Uuid::from_u128(2);
        let gl_acct = Uuid::from_u128(3);
        let cash_acct = Uuid::from_u128(4);

        // Gain: cost 100k, accum 40k (NBV 60k), proceeds 80k -> gain 20k Cr
        let gain = build_disposal_lines(&DisposalLinesInput {
            cost_minor: Cents(100_000),
            posted_accum_depreciation_minor: Cents(40_000),
            disposal_proceeds_minor: Cents(80_000),
            asset_account_id: asset_acct,
            accum_depr_account_id: Some(accum_acct),
            gain_loss_account_id: gl_acct,
            proceeds_account_id: Some(cash_acct),
        })
        .unwrap();
        assert_eq!(gain.net_book_value_minor, Cents(60_000));
        assert_eq!(gain.gain_loss_minor, Cents(20_000));
        assert_eq!(gain.lines.len(), 4);
        assert_eq!(gain.lines[0].account_id, cash_acct);
        assert_eq!(gain.lines[0].side, Side::Debit);
        assert_eq!(gain.lines[0].amount, Cents(80_000));
        assert_eq!(gain.lines[1].account_id, accum_acct);
        assert_eq!(gain.lines[1].side, Side::Debit);
        assert_eq!(gain.lines[1].amount, Cents(40_000));
        assert_eq!(gain.lines[2].account_id, asset_acct);
        assert_eq!(gain.lines[2].side, Side::Credit);
        assert_eq!(gain.lines[2].amount, Cents(100_000));
        assert_eq!(gain.lines[3].account_id, gl_acct);
        assert_eq!(gain.lines[3].side, Side::Credit);
        assert_eq!(gain.lines[3].amount, Cents(20_000));

        // Loss: cost 100k, accum 20k (NBV 80k), proceeds 50k -> loss 30k Dr
        let loss = build_disposal_lines(&DisposalLinesInput {
            cost_minor: Cents(100_000),
            posted_accum_depreciation_minor: Cents(20_000),
            disposal_proceeds_minor: Cents(50_000),
            asset_account_id: asset_acct,
            accum_depr_account_id: Some(accum_acct),
            gain_loss_account_id: gl_acct,
            proceeds_account_id: Some(cash_acct),
        })
        .unwrap();
        assert_eq!(loss.gain_loss_minor, Cents(-30_000));
        assert_eq!(loss.lines[3].account_id, gl_acct);
        assert_eq!(loss.lines[3].side, Side::Debit);
        assert_eq!(loss.lines[3].amount, Cents(30_000));

        // Zero proceeds (scrap): no cash line, loss = NBV 40k
        let scrap = build_disposal_lines(&DisposalLinesInput {
            cost_minor: Cents(100_000),
            posted_accum_depreciation_minor: Cents(60_000),
            disposal_proceeds_minor: Cents::ZERO,
            asset_account_id: asset_acct,
            accum_depr_account_id: Some(accum_acct),
            gain_loss_account_id: gl_acct,
            proceeds_account_id: None,
        })
        .unwrap();
        assert_eq!(scrap.lines.len(), 3);
        assert!(scrap.lines.iter().all(|l| l.account_id != cash_acct));
        assert_eq!(scrap.lines[2].side, Side::Debit);
        assert_eq!(scrap.lines[2].amount, Cents(40_000));

        // Break-even: proceeds == NBV -> no gain/loss line
        let even = build_disposal_lines(&DisposalLinesInput {
            cost_minor: Cents(100_000),
            posted_accum_depreciation_minor: Cents(40_000),
            disposal_proceeds_minor: Cents(60_000),
            asset_account_id: asset_acct,
            accum_depr_account_id: Some(accum_acct),
            gain_loss_account_id: gl_acct,
            proceeds_account_id: Some(cash_acct),
        })
        .unwrap();
        assert_eq!(even.gain_loss_minor, Cents::ZERO);
        assert_eq!(even.lines.len(), 3);
        assert!(even.lines.iter().all(|l| l.account_id != gl_acct));

        // Proceeds > 0 without proceeds_account_id is refused (never silently omit cash line).
        let err = build_disposal_lines(&DisposalLinesInput {
            cost_minor: Cents(100_000),
            posted_accum_depreciation_minor: Cents(40_000),
            disposal_proceeds_minor: Cents(50_000),
            asset_account_id: asset_acct,
            accum_depr_account_id: Some(accum_acct),
            gain_loss_account_id: gl_acct,
            proceeds_account_id: None,
        })
        .unwrap_err();
        assert_eq!(err.code, "proceeds_account_required");
    }

    #[test]
    fn due_depreciation_periods_stops_at_disposal_date() {
        let sched = build_depreciation_schedule(&ScheduleInput {
            cost_minor: Cents(120_000),
            salvage_value_minor: Cents::ZERO,
            life_months: Some(12),
            category: AssetCategory::Equipment,
            depreciation_method: DepreciationMethod::StraightLine,
            depreciation_start_date: Some(d(2026, 1, 1)),
            opening_accum_depreciation_minor: None,
        })
        .unwrap();

        // Through Dec 31 with disposal on Apr 15 -> only Jan, Feb, Mar (month-ends <= Apr 15).
        let due = due_depreciation_periods(&sched, d(2026, 12, 31), Some(d(2026, 4, 15)));
        assert_eq!(due.len(), 3);
        assert_eq!(due.last().unwrap().depreciation_date, d(2026, 3, 31));
    }

    #[test]
    fn event_cost_validation_enforces_account_types() {
        assert_eq!(
            validate_event_cost_recording(&EventCostCheckInput {
                already_recorded: true,
                cost_minor: Some(Cents(5_000)),
                expense_account_type: AccountType::Expense,
                cash_account_type: AccountType::Asset,
                cash_account_sub_type: Some(AccountSubType::Bank),
            })
            .unwrap_err()
            .code,
            "cost_already_recorded"
        );
        assert_eq!(
            validate_event_cost_recording(&EventCostCheckInput {
                already_recorded: false,
                cost_minor: None,
                expense_account_type: AccountType::Expense,
                cash_account_type: AccountType::Asset,
                cash_account_sub_type: Some(AccountSubType::Cash),
            })
            .unwrap_err()
            .code,
            "no_event_cost"
        );
        assert_eq!(
            validate_event_cost_recording(&EventCostCheckInput {
                already_recorded: false,
                cost_minor: Some(Cents(5_000)),
                expense_account_type: AccountType::Asset,
                cash_account_type: AccountType::Asset,
                cash_account_sub_type: Some(AccountSubType::Cash),
            })
            .unwrap_err()
            .code,
            "invalid_expense_account_type"
        );
        assert_eq!(
            validate_event_cost_recording(&EventCostCheckInput {
                already_recorded: false,
                cost_minor: Some(Cents(5_000)),
                expense_account_type: AccountType::Expense,
                cash_account_type: AccountType::Asset,
                cash_account_sub_type: Some(AccountSubType::FixedAsset),
            })
            .unwrap_err()
            .code,
            "invalid_cash_account_type"
        );
        assert_eq!(
            validate_event_cost_recording(&EventCostCheckInput {
                already_recorded: false,
                cost_minor: Some(Cents(5_000)),
                expense_account_type: AccountType::Expense,
                cash_account_type: AccountType::Asset,
                cash_account_sub_type: Some(AccountSubType::Bank),
            })
            .unwrap(),
            Cents(5_000)
        );
    }
}
