//! Pure domain rules for company insurance policies, policy documents, renewal,
//! and premium installment tracking.
//!
//! No I/O, no clock, no database. All calculations are deterministic and use
//! exact integer arithmetic (`Cents(i64)` and millipercents).

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::str::FromStr;

use chrono::{Datelike, Duration, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::attachment::{self, AllowedContentType};
use crate::rule;

/// Minimum trimmed character length for a policy's `charge_pattern`.
pub const MIN_CHARGE_PATTERN_CHARS: usize = 4;

/// Maximum trimmed character length for a policy's `charge_pattern` (matches categorization rules).
pub const MAX_CHARGE_PATTERN_CHARS: usize = rule::MAX_PATTERN_LEN;

/// Maximum permitted policy document size: 50 MiB (52,428,800 bytes), matching Rails.
pub const MAX_POLICY_DOCUMENT_BYTES: usize = 50 * 1024 * 1024;

/// Maximum length of a base64-encoded payload that can decode to `<= MAX_POLICY_DOCUMENT_BYTES`.
pub const MAX_POLICY_DOCUMENT_BASE64_LEN: usize = MAX_POLICY_DOCUMENT_BYTES.div_ceil(3) * 4;

/// Default presigned download URL lifetime in seconds (1 hour).
pub const DOWNLOAD_URL_TTL_SECS: u64 = 3600;

/// Grace period in days before an unpaid expected installment counts as missed.
pub const INSTALLMENT_GRACE_DAYS: i64 = 10;

/// Window in days within which an identical amount on a different feed counts as a duplicate copy.
pub const INSTALLMENT_DUPLICATE_WINDOW_DAYS: i64 = 3;

/// Days before `effective_date` included in the installment charge search window.
pub const INSTALLMENT_EARLY_DAYS: i64 = 7;

/// Days ahead used for the "expiring soon" policy list summary.
pub const EXPIRING_SOON_DAYS: i64 = 60;

/// Maximum length for short text fields (carrier, policy number, broker, label, etc.).
pub const MAX_TEXT_CHARS: usize = 255;

/// Maximum length for long text fields (`named_insureds`, `notes`).
pub const MAX_LONG_TEXT_CHARS: usize = 10_000;

/// Standard coverage limit keys stored in `limits` (all values in cents).
pub const STANDARD_LIMIT_KEYS: &[&str] = &[
    "each_occurrence",
    "general_aggregate",
    "products_comp_ops",
    "personal_adv_injury",
    "damage_to_rented_premises",
    "medical_payments",
    "combined_single_limit",
    "bodily_injury_per_person",
    "bodily_injury_per_accident",
    "property_damage",
    "umbrella_each_occurrence",
    "umbrella_aggregate",
    "el_each_accident",
    "el_disease_ea_employee",
    "el_disease_policy_limit",
];

/// Coverage category of a company insurance policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyType {
    GeneralLiability,
    CommercialAuto,
    ProfessionalLiability,
    DirectorsOfficers,
    CommercialProperty,
    WorkersCompensation,
    UmbrellaExcess,
    CyberLiability,
    Epli,
    BusinessInterruption,
    CommercialCrime,
    InlandMarine,
    KeyPersonLife,
    Bop,
    Other,
}

impl PolicyType {
    pub const ALL: &'static [PolicyType] = &[
        PolicyType::GeneralLiability,
        PolicyType::CommercialAuto,
        PolicyType::ProfessionalLiability,
        PolicyType::DirectorsOfficers,
        PolicyType::CommercialProperty,
        PolicyType::WorkersCompensation,
        PolicyType::UmbrellaExcess,
        PolicyType::CyberLiability,
        PolicyType::Epli,
        PolicyType::BusinessInterruption,
        PolicyType::CommercialCrime,
        PolicyType::InlandMarine,
        PolicyType::KeyPersonLife,
        PolicyType::Bop,
        PolicyType::Other,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            PolicyType::GeneralLiability => "general_liability",
            PolicyType::CommercialAuto => "commercial_auto",
            PolicyType::ProfessionalLiability => "professional_liability",
            PolicyType::DirectorsOfficers => "directors_officers",
            PolicyType::CommercialProperty => "commercial_property",
            PolicyType::WorkersCompensation => "workers_compensation",
            PolicyType::UmbrellaExcess => "umbrella_excess",
            PolicyType::CyberLiability => "cyber_liability",
            PolicyType::Epli => "epli",
            PolicyType::BusinessInterruption => "business_interruption",
            PolicyType::CommercialCrime => "commercial_crime",
            PolicyType::InlandMarine => "inland_marine",
            PolicyType::KeyPersonLife => "key_person_life",
            PolicyType::Bop => "bop",
            PolicyType::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "general_liability" => Some(PolicyType::GeneralLiability),
            "commercial_auto" => Some(PolicyType::CommercialAuto),
            "professional_liability" => Some(PolicyType::ProfessionalLiability),
            "directors_officers" => Some(PolicyType::DirectorsOfficers),
            "commercial_property" => Some(PolicyType::CommercialProperty),
            "workers_compensation" => Some(PolicyType::WorkersCompensation),
            "umbrella_excess" => Some(PolicyType::UmbrellaExcess),
            "cyber_liability" => Some(PolicyType::CyberLiability),
            "epli" => Some(PolicyType::Epli),
            "business_interruption" => Some(PolicyType::BusinessInterruption),
            "commercial_crime" => Some(PolicyType::CommercialCrime),
            "inland_marine" => Some(PolicyType::InlandMarine),
            "key_person_life" => Some(PolicyType::KeyPersonLife),
            "bop" => Some(PolicyType::Bop),
            "other" => Some(PolicyType::Other),
            _ => None,
        }
    }

    /// Maps the legacy Rails integer enum (`0..=13`, `99 => other`).
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(PolicyType::GeneralLiability),
            1 => Some(PolicyType::CommercialAuto),
            2 => Some(PolicyType::ProfessionalLiability),
            3 => Some(PolicyType::DirectorsOfficers),
            4 => Some(PolicyType::CommercialProperty),
            5 => Some(PolicyType::WorkersCompensation),
            6 => Some(PolicyType::UmbrellaExcess),
            7 => Some(PolicyType::CyberLiability),
            8 => Some(PolicyType::Epli),
            9 => Some(PolicyType::BusinessInterruption),
            10 => Some(PolicyType::CommercialCrime),
            11 => Some(PolicyType::InlandMarine),
            12 => Some(PolicyType::KeyPersonLife),
            13 => Some(PolicyType::Bop),
            99 => Some(PolicyType::Other),
            _ => None,
        }
    }
}

impl fmt::Display for PolicyType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PolicyType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "policy_type",
            value: s.to_owned(),
        })
    }
}

/// Lifecycle status of a company insurance policy (`draft -> active -> expired | cancelled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyStatus {
    #[default]
    Draft,
    Active,
    Expired,
    Cancelled,
}

impl PolicyStatus {
    pub const ALL: &'static [PolicyStatus] = &[
        PolicyStatus::Draft,
        PolicyStatus::Active,
        PolicyStatus::Expired,
        PolicyStatus::Cancelled,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            PolicyStatus::Draft => "draft",
            PolicyStatus::Active => "active",
            PolicyStatus::Expired => "expired",
            PolicyStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(PolicyStatus::Draft),
            "active" => Some(PolicyStatus::Active),
            "expired" => Some(PolicyStatus::Expired),
            "cancelled" => Some(PolicyStatus::Cancelled),
            _ => None,
        }
    }

    /// Maps the legacy Rails integer enum (`draft: 0, active: 1, expired: 2, cancelled: 3`).
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(PolicyStatus::Draft),
            1 => Some(PolicyStatus::Active),
            2 => Some(PolicyStatus::Expired),
            3 => Some(PolicyStatus::Cancelled),
            _ => None,
        }
    }
}

impl fmt::Display for PolicyStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PolicyStatus {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "policy_status",
            value: s.to_owned(),
        })
    }
}

/// Premium payment cadence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentFrequency {
    #[default]
    Annual,
    SemiAnnual,
    Quarterly,
    Monthly,
}

impl PaymentFrequency {
    pub const ALL: &'static [PaymentFrequency] = &[
        PaymentFrequency::Annual,
        PaymentFrequency::SemiAnnual,
        PaymentFrequency::Quarterly,
        PaymentFrequency::Monthly,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            PaymentFrequency::Annual => "annual",
            PaymentFrequency::SemiAnnual => "semi_annual",
            PaymentFrequency::Quarterly => "quarterly",
            PaymentFrequency::Monthly => "monthly",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "annual" => Some(PaymentFrequency::Annual),
            "semi_annual" => Some(PaymentFrequency::SemiAnnual),
            "quarterly" => Some(PaymentFrequency::Quarterly),
            "monthly" => Some(PaymentFrequency::Monthly),
            _ => None,
        }
    }

    /// Maps the legacy Rails integer enum (`annual: 0, semi_annual: 1, quarterly: 2, monthly: 3`).
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(PaymentFrequency::Annual),
            1 => Some(PaymentFrequency::SemiAnnual),
            2 => Some(PaymentFrequency::Quarterly),
            3 => Some(PaymentFrequency::Monthly),
            _ => None,
        }
    }

    pub const fn installments_per_term(self) -> usize {
        match self {
            PaymentFrequency::Annual => 1,
            PaymentFrequency::SemiAnnual => 2,
            PaymentFrequency::Quarterly => 4,
            PaymentFrequency::Monthly => 12,
        }
    }

    pub const fn months_between_installments(self) -> u32 {
        match self {
            PaymentFrequency::Annual => 12,
            PaymentFrequency::SemiAnnual => 6,
            PaymentFrequency::Quarterly => 3,
            PaymentFrequency::Monthly => 1,
        }
    }
}

impl fmt::Display for PaymentFrequency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PaymentFrequency {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "payment_frequency",
            value: s.to_owned(),
        })
    }
}

/// Kind of document attached to a company insurance policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDocumentKind {
    #[default]
    Other,
    Proposal,
    Binder,
    DeclarationPage,
    FullPolicy,
    Endorsement,
    CertificateOfInsurance,
    Application,
    CancellationNotice,
    RenewalNotice,
    AuditWorksheet,
    Invoice,
}

impl PolicyDocumentKind {
    pub const ALL: &'static [PolicyDocumentKind] = &[
        PolicyDocumentKind::Other,
        PolicyDocumentKind::Proposal,
        PolicyDocumentKind::Binder,
        PolicyDocumentKind::DeclarationPage,
        PolicyDocumentKind::FullPolicy,
        PolicyDocumentKind::Endorsement,
        PolicyDocumentKind::CertificateOfInsurance,
        PolicyDocumentKind::Application,
        PolicyDocumentKind::CancellationNotice,
        PolicyDocumentKind::RenewalNotice,
        PolicyDocumentKind::AuditWorksheet,
        PolicyDocumentKind::Invoice,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            PolicyDocumentKind::Other => "other",
            PolicyDocumentKind::Proposal => "proposal",
            PolicyDocumentKind::Binder => "binder",
            PolicyDocumentKind::DeclarationPage => "declaration_page",
            PolicyDocumentKind::FullPolicy => "full_policy",
            PolicyDocumentKind::Endorsement => "endorsement",
            PolicyDocumentKind::CertificateOfInsurance => "certificate_of_insurance",
            PolicyDocumentKind::Application => "application",
            PolicyDocumentKind::CancellationNotice => "cancellation_notice",
            PolicyDocumentKind::RenewalNotice => "renewal_notice",
            PolicyDocumentKind::AuditWorksheet => "audit_worksheet",
            PolicyDocumentKind::Invoice => "invoice",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "other" => Some(PolicyDocumentKind::Other),
            "proposal" => Some(PolicyDocumentKind::Proposal),
            "binder" => Some(PolicyDocumentKind::Binder),
            "declaration_page" => Some(PolicyDocumentKind::DeclarationPage),
            "full_policy" => Some(PolicyDocumentKind::FullPolicy),
            "endorsement" => Some(PolicyDocumentKind::Endorsement),
            "certificate_of_insurance" => Some(PolicyDocumentKind::CertificateOfInsurance),
            "application" => Some(PolicyDocumentKind::Application),
            "cancellation_notice" => Some(PolicyDocumentKind::CancellationNotice),
            "renewal_notice" => Some(PolicyDocumentKind::RenewalNotice),
            "audit_worksheet" => Some(PolicyDocumentKind::AuditWorksheet),
            "invoice" => Some(PolicyDocumentKind::Invoice),
            _ => None,
        }
    }

    /// Maps the legacy Rails integer enum (`0..=11`).
    pub const fn from_rails_enum(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(PolicyDocumentKind::Other),
            1 => Some(PolicyDocumentKind::Proposal),
            2 => Some(PolicyDocumentKind::Binder),
            3 => Some(PolicyDocumentKind::DeclarationPage),
            4 => Some(PolicyDocumentKind::FullPolicy),
            5 => Some(PolicyDocumentKind::Endorsement),
            6 => Some(PolicyDocumentKind::CertificateOfInsurance),
            7 => Some(PolicyDocumentKind::Application),
            8 => Some(PolicyDocumentKind::CancellationNotice),
            9 => Some(PolicyDocumentKind::RenewalNotice),
            10 => Some(PolicyDocumentKind::AuditWorksheet),
            11 => Some(PolicyDocumentKind::Invoice),
            _ => None,
        }
    }
}

impl fmt::Display for PolicyDocumentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PolicyDocumentKind {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "policy_document_kind",
            value: s.to_owned(),
        })
    }
}

/// Content types permitted for company policy documents (PDF, PNG, JPEG).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PolicyDocumentContentType {
    #[serde(rename = "application/pdf")]
    Pdf,
    #[serde(rename = "image/png")]
    Png,
    #[serde(rename = "image/jpeg")]
    Jpeg,
}

impl PolicyDocumentContentType {
    pub const ALL: &'static [PolicyDocumentContentType] = &[
        PolicyDocumentContentType::Pdf,
        PolicyDocumentContentType::Png,
        PolicyDocumentContentType::Jpeg,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            PolicyDocumentContentType::Pdf => "application/pdf",
            PolicyDocumentContentType::Png => "image/png",
            PolicyDocumentContentType::Jpeg => "image/jpeg",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            PolicyDocumentContentType::Pdf => "pdf",
            PolicyDocumentContentType::Png => "png",
            PolicyDocumentContentType::Jpeg => "jpg",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "application/pdf" => Some(PolicyDocumentContentType::Pdf),
            "image/png" => Some(PolicyDocumentContentType::Png),
            "image/jpeg" => Some(PolicyDocumentContentType::Jpeg),
            _ => None,
        }
    }
}

impl fmt::Display for PolicyDocumentContentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PolicyDocumentContentType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "policy_document_content_type",
            value: s.to_owned(),
        })
    }
}

/// An endorsement attached to a policy (form number, description, category).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyEndorsement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// Errors produced by company insurance policy domain rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("only draft or active policies can be edited (policy is {status})")]
    NotEditable { status: PolicyStatus },
    #[error("only draft policies can be deleted (policy is {status})")]
    NotDeletable { status: PolicyStatus },
    #[error("only draft policies can be activated (policy is {status})")]
    NotActivatable { status: PolicyStatus },
    #[error("only active policies can be cancelled (policy is {status})")]
    NotCancellable { status: PolicyStatus },
    #[error("only active or expired policies can be renewed (policy is {status})")]
    NotRenewable { status: PolicyStatus },
    #[error("expiration_date must be after effective_date")]
    ExpirationNotAfterEffective,
    #[error("annual_premium_cents must be greater than zero")]
    AnnualPremiumNotPositive,
    #[error("total_premium_cents must be greater than zero")]
    TotalPremiumNotPositive,
    #[error("{field} cannot be negative")]
    NegativeAmount { field: &'static str },
    #[error("minimum_earned_millipercent must be between 0 and 100000")]
    InvalidMinimumEarned,
    #[error("limits must be an object mapping limit keys to non-negative integer cents")]
    InvalidLimits,
    #[error("cannot activate or save a {status} policy with missing required fields: {missing}")]
    IncompletePolicy { status: PolicyStatus, missing: String },
    #[error("The charge text must be at least {MIN_CHARGE_PATTERN_CHARS} characters")]
    ChargePatternTooShort,
    #[error("charge_pattern must be at most {MAX_CHARGE_PATTERN_CHARS} characters")]
    ChargePatternTooLong,
    #[error("{field} must be at most {max} characters")]
    TextTooLong { field: &'static str, max: usize },
    #[error("File is required")]
    EmptyFile,
    #[error("File must be under 50 MB")]
    FileTooLarge,
    #[error("File type not allowed")]
    UnsupportedFileType,
    #[error("filename must be 1-255 characters and cannot contain path separators or control characters")]
    InvalidFilename,
}

impl PolicyError {
    pub const fn code(&self) -> &'static str {
        match self {
            PolicyError::NotEditable { .. } => "policy_not_editable",
            PolicyError::NotDeletable { .. } => "policy_not_deletable",
            PolicyError::NotActivatable { .. } => "policy_not_activatable",
            PolicyError::NotCancellable { .. } => "policy_not_cancellable",
            PolicyError::NotRenewable { .. } => "policy_not_renewable",
            PolicyError::ExpirationNotAfterEffective => "invalid_dates",
            PolicyError::AnnualPremiumNotPositive => "invalid_annual_premium",
            PolicyError::TotalPremiumNotPositive => "invalid_total_premium",
            PolicyError::NegativeAmount { .. } => "negative_amount",
            PolicyError::InvalidMinimumEarned => "invalid_minimum_earned",
            PolicyError::InvalidLimits => "invalid_limits",
            PolicyError::IncompletePolicy { .. } => "incomplete_policy",
            PolicyError::ChargePatternTooShort => "charge_pattern_too_short",
            PolicyError::ChargePatternTooLong => "charge_pattern_too_long",
            PolicyError::TextTooLong { .. } => "text_too_long",
            PolicyError::EmptyFile => "empty_file",
            PolicyError::FileTooLarge => "file_too_large",
            PolicyError::UnsupportedFileType => "unsupported_file_type",
            PolicyError::InvalidFilename => "invalid_filename",
        }
    }
}

// ── State transition guards ───────────────────────────────────────────────────

/// Only `draft` or `active` policies may be edited.
pub fn validate_editable(status: PolicyStatus) -> Result<(), PolicyError> {
    if matches!(status, PolicyStatus::Draft | PolicyStatus::Active) {
        Ok(())
    } else {
        Err(PolicyError::NotEditable { status })
    }
}

/// Only `draft` policies may be deleted.
pub fn validate_deletable(status: PolicyStatus) -> Result<(), PolicyError> {
    if status == PolicyStatus::Draft {
        Ok(())
    } else {
        Err(PolicyError::NotDeletable { status })
    }
}

/// Only `draft` policies may be activated.
pub fn validate_activatable(status: PolicyStatus) -> Result<(), PolicyError> {
    if status == PolicyStatus::Draft {
        Ok(())
    } else {
        Err(PolicyError::NotActivatable { status })
    }
}

/// Only `active` policies may be cancelled.
pub fn validate_cancellable(status: PolicyStatus) -> Result<(), PolicyError> {
    if status == PolicyStatus::Active {
        Ok(())
    } else {
        Err(PolicyError::NotCancellable { status })
    }
}

/// Only `active` or `expired` policies may be renewed.
pub fn validate_renewable(status: PolicyStatus) -> Result<(), PolicyError> {
    if matches!(status, PolicyStatus::Active | PolicyStatus::Expired) {
        Ok(())
    } else {
        Err(PolicyError::NotRenewable { status })
    }
}

// ── Field validation ──────────────────────────────────────────────────────────

pub fn validate_optional_text(
    field: &'static str,
    raw: Option<&str>,
    max: usize,
) -> Result<Option<String>, PolicyError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) if s.chars().count() > max => Err(PolicyError::TextTooLong { field, max }),
        Some(s) => Ok(Some(s.to_owned())),
    }
}

pub fn validate_dates(
    effective_date: Option<NaiveDate>,
    expiration_date: Option<NaiveDate>,
) -> Result<(), PolicyError> {
    if let (Some(eff), Some(exp)) = (effective_date, expiration_date)
        && exp <= eff
    {
        return Err(PolicyError::ExpirationNotAfterEffective);
    }
    Ok(())
}

pub fn validate_annual_premium(cents: Option<Cents>) -> Result<(), PolicyError> {
    if let Some(c) = cents
        && c.0 <= 0
    {
        return Err(PolicyError::AnnualPremiumNotPositive);
    }
    Ok(())
}

pub fn validate_total_premium(cents: Option<Cents>) -> Result<(), PolicyError> {
    if let Some(c) = cents
        && c.0 <= 0
    {
        return Err(PolicyError::TotalPremiumNotPositive);
    }
    Ok(())
}

pub fn validate_non_negative_cents(field: &'static str, cents: Option<Cents>) -> Result<(), PolicyError> {
    if let Some(c) = cents
        && c.0 < 0
    {
        return Err(PolicyError::NegativeAmount { field });
    }
    Ok(())
}

pub fn validate_minimum_earned_millipercent(val: Option<i32>) -> Result<(), PolicyError> {
    if let Some(v) = val
        && !(0..=100_000).contains(&v)
    {
        return Err(PolicyError::InvalidMinimumEarned);
    }
    Ok(())
}

/// Validates that `limits` is a JSON object whose values are non-negative integer cents.
pub fn validate_limits(limits: &Value) -> Result<BTreeMap<String, i64>, PolicyError> {
    let Some(obj) = limits.as_object() else {
        return Err(PolicyError::InvalidLimits);
    };
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        let key = k.trim();
        if key.is_empty() || key.chars().count() > MAX_TEXT_CHARS {
            return Err(PolicyError::InvalidLimits);
        }
        let Some(cents) = v.as_i64() else {
            return Err(PolicyError::InvalidLimits);
        };
        if cents < 0 {
            return Err(PolicyError::InvalidLimits);
        }
        out.insert(key.to_owned(), cents);
    }
    Ok(out)
}

/// Validates a charge tracking pattern: trimmed length must be `4..=120`.
pub fn validate_charge_pattern(raw: &str) -> Result<String, PolicyError> {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count < MIN_CHARGE_PATTERN_CHARS {
        return Err(PolicyError::ChargePatternTooShort);
    }
    if count > MAX_CHARGE_PATTERN_CHARS {
        return Err(PolicyError::ChargePatternTooLong);
    }
    Ok(trimmed.to_owned())
}

/// Required completeness check for any non-draft policy (and before `activate`).
pub fn validate_non_draft_complete(
    status: PolicyStatus,
    policy_type: Option<PolicyType>,
    carrier_name: Option<&str>,
    policy_number: Option<&str>,
    effective_date: Option<NaiveDate>,
    expiration_date: Option<NaiveDate>,
    annual_premium_cents: Option<Cents>,
) -> Result<(), PolicyError> {
    validate_dates(effective_date, expiration_date)?;
    validate_annual_premium(annual_premium_cents)?;

    if status == PolicyStatus::Draft {
        return Ok(());
    }

    let mut missing = Vec::new();
    if policy_type.is_none() {
        missing.push("policy_type");
    }
    if carrier_name.map(str::trim).filter(|s| !s.is_empty()).is_none() {
        missing.push("carrier_name");
    }
    if policy_number.map(str::trim).filter(|s| !s.is_empty()).is_none() {
        missing.push("policy_number");
    }
    if effective_date.is_none() {
        missing.push("effective_date");
    }
    if expiration_date.is_none() {
        missing.push("expiration_date");
    }
    if annual_premium_cents.is_none() {
        missing.push("annual_premium_cents");
    }

    if !missing.is_empty() {
        return Err(PolicyError::IncompletePolicy {
            status,
            missing: missing.join(", "),
        });
    }
    Ok(())
}

/// Builds the categorization rule name for a tracked policy, capped to `rule::MAX_NAME_CHARS`.
pub fn tracking_rule_name(carrier_name: Option<&str>, policy_number: Option<&str>) -> String {
    let parts: Vec<&str> = [carrier_name, policy_number]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let raw = if parts.is_empty() {
        "Insurance premium".to_owned()
    } else {
        format!("Insurance premium: {}", parts.join(" "))
    };
    raw.chars().take(rule::MAX_NAME_LEN).collect()
}

// ── Endorsement detection ─────────────────────────────────────────────────────

/// Extracts non-empty `form_number` strings from a policy's `endorsements` JSON array.
pub fn endorsement_form_numbers(endorsements: &Value) -> Vec<String> {
    let Some(arr) = endorsements.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|e| e.get("form_number").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub fn has_endorsement(endorsements: &Value, form_number: &str) -> bool {
    endorsement_form_numbers(endorsements).iter().any(|f| f == form_number)
}

/// Detects standard ISO Additional Insured endorsements matching `/CG 20 1[0-9]/`.
pub fn has_additional_insured(endorsements: &Value) -> bool {
    endorsement_form_numbers(endorsements).iter().any(|form| {
        let bytes = form.as_bytes();
        let prefix = b"CG 20 1";
        bytes
            .windows(prefix.len() + 1)
            .any(|w| w.starts_with(prefix) && w[prefix.len()].is_ascii_digit())
    })
}

/// Detects standard ISO Waiver of Subrogation endorsements matching `/CG 24 04/`.
pub fn has_waiver_of_subrogation(endorsements: &Value) -> bool {
    endorsement_form_numbers(endorsements)
        .iter()
        .any(|form| form.contains("CG 24 04"))
}

// ── Dates, renewal & premium math ─────────────────────────────────────────────

/// Returns the number of days in `(year, month)` (`month` in `1..=12`).
fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    let first_of_next = NaiveDate::from_ymd_opt(next_year, next_month, 1).expect("valid next month");
    (first_of_next - Duration::days(1)).day()
}

/// Advances `date` by `months` calendar months, clamping the day to the last day
/// of the target month (matching Ruby `Date#>>`).
pub fn add_months_clamped(date: NaiveDate, months: u32) -> NaiveDate {
    let total_months = (date.month0() as u64) + u64::from(months);
    let year = date.year() + (total_months / 12) as i32;
    let month = (total_months % 12) as u32 + 1;
    let day = date.day().min(days_in_month(year, month));
    NaiveDate::from_ymd_opt(year, month, day).expect("clamped calendar date is always valid")
}

/// Computes the default renewal term `(new_effective, new_expiration)` from a
/// prior policy's expiration date (one year from prior expiration).
pub fn renewal_term(prior_expiration: NaiveDate) -> (NaiveDate, NaiveDate) {
    (prior_expiration, add_months_clamped(prior_expiration, 12))
}

/// Computes the renewed draft's policy number, appending `-R<year>` on conflict
/// (and `-R<year>-<n>` if that also conflicts).
pub fn renewal_policy_number(
    prior_policy_number: &str,
    new_effective_date: NaiveDate,
    existing_numbers: &HashSet<&str>,
) -> String {
    let base = prior_policy_number.trim();
    if !existing_numbers.contains(base) {
        return base.to_owned();
    }
    let with_year = format!("{base}-R{}", new_effective_date.year());
    if !existing_numbers.contains(with_year.as_str()) {
        return with_year;
    }
    let mut suffix = 2u32;
    loop {
        let candidate = format!("{with_year}-{suffix}");
        if !existing_numbers.contains(candidate.as_str()) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Per-installment premium using integer division (matching Rails `total / N`).
/// Uses `total_premium_cents` when present, falling back to `annual_premium_cents`.
pub fn premium_per_period_cents(
    annual_premium_cents: Option<Cents>,
    total_premium_cents: Option<Cents>,
    frequency: PaymentFrequency,
) -> Option<Cents> {
    let total = total_premium_cents.or(annual_premium_cents)?;
    Some(Cents(total.0 / frequency.installments_per_term() as i64))
}

pub fn days_until_expiration(expiration_date: Option<NaiveDate>, today: NaiveDate) -> Option<i64> {
    expiration_date.map(|exp| (exp - today).num_days())
}

pub fn is_expired(expiration_date: Option<NaiveDate>, today: NaiveDate) -> bool {
    expiration_date.is_some_and(|exp| exp < today)
}

pub fn is_expiring_within(
    status: PolicyStatus,
    expiration_date: Option<NaiveDate>,
    today: NaiveDate,
    days: i64,
) -> bool {
    status == PolicyStatus::Active
        && expiration_date.is_some_and(|exp| exp >= today && exp <= today + Duration::days(days))
}

// ── Document validation & blob keys ───────────────────────────────────────────

pub fn validate_filename(raw: &str) -> Result<String, PolicyError> {
    attachment::validate_filename(raw).map_err(|_| PolicyError::InvalidFilename)
}

/// Validates a policy document upload (PDF, PNG, or JPEG; `1..=50 MB`; magic bytes verified).
pub fn validate_document_upload(
    content_type_raw: &str,
    bytes: &[u8],
) -> Result<PolicyDocumentContentType, PolicyError> {
    let content_type =
        PolicyDocumentContentType::parse(content_type_raw.trim()).ok_or(PolicyError::UnsupportedFileType)?;

    if bytes.is_empty() {
        return Err(PolicyError::EmptyFile);
    }
    if bytes.len() > MAX_POLICY_DOCUMENT_BYTES {
        return Err(PolicyError::FileTooLarge);
    }

    let expected_sniff = match content_type {
        PolicyDocumentContentType::Pdf => AllowedContentType::Pdf,
        PolicyDocumentContentType::Png => AllowedContentType::Png,
        PolicyDocumentContentType::Jpeg => AllowedContentType::Jpeg,
    };

    if attachment::sniff_content_type(bytes) != Some(expected_sniff) {
        return Err(PolicyError::UnsupportedFileType);
    }

    Ok(content_type)
}

/// Validates a policy PDF import upload (PDF only; `1..=50 MB`; `%PDF-` magic bytes).
pub fn validate_import_pdf(content_type_raw: &str, bytes: &[u8]) -> Result<PolicyDocumentContentType, PolicyError> {
    if content_type_raw.trim() != PolicyDocumentContentType::Pdf.as_str() {
        return Err(PolicyError::UnsupportedFileType);
    }
    validate_document_upload(content_type_raw, bytes)
}

/// Builds the object storage key for a policy document:
/// `companies/<company_id>/insurance_policies/<policy_id>/<sha256>.<ext>`.
pub fn document_blob_key(
    company_id: Uuid,
    policy_id: Uuid,
    sha256: &str,
    content_type: PolicyDocumentContentType,
) -> String {
    format!(
        "companies/{company_id}/insurance_policies/{policy_id}/{sha256}.{}",
        content_type.extension()
    )
}

// ── Premium installment tracking ──────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallmentStatus {
    Complete,
    Behind,
    NotStarted,
    OnTrack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallmentSource {
    CompanyFeed,
    PersonalCard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallmentPaymentState {
    InCompanyInbox,
    Recorded,
    Assigned,
    Unassigned,
    AssignedElsewhere,
}

/// One candidate outflow row matching a policy's `charge_pattern` within the
/// installment search window (`[effective_date - 7 days, expiration_date]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallmentCandidate {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    /// Positive outflow amount in cents (`-imported_transaction.amount_cents`).
    pub amount_cents: Cents,
    pub description: Option<String>,
    pub feed_account_id: Uuid,
    pub source: InstallmentSource,
    pub state: InstallmentPaymentState,
}

/// A matched premium payment row in the installment report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallmentPayment {
    pub id: Uuid,
    pub posted_on: NaiveDate,
    pub amount_cents: i64,
    pub description: Option<String>,
    pub feed_account_id: Uuid,
    pub source: InstallmentSource,
    pub state: InstallmentPaymentState,
    pub amount_matches: bool,
    pub duplicate_of: Option<Uuid>,
}

/// Compact charge tracking summary included on policy list rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChargeTrackingSummary {
    pub status: InstallmentStatus,
    pub installments_paid: usize,
    pub installments_expected: usize,
    pub installments_missed: usize,
    pub next_expected_on: Option<NaiveDate>,
}

/// Full installment tracking report returned by `insurance_policy.installments`
/// and `insurance_policy.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum InstallmentReport {
    Off {
        tracking: bool,
    },
    On {
        tracking: bool,
        charge_pattern: String,
        status: InstallmentStatus,
        installments_expected: usize,
        installments_paid: usize,
        installments_missed: usize,
        per_installment_cents: Option<i64>,
        paid_cents: i64,
        remaining_cents: i64,
        next_expected_on: Option<NaiveDate>,
        unassigned_count: usize,
        in_company_inbox_count: usize,
        assigned_elsewhere_count: usize,
        payments: Vec<InstallmentPayment>,
    },
}

impl InstallmentReport {
    pub fn off() -> Self {
        InstallmentReport::Off { tracking: false }
    }

    pub fn summary(&self) -> Option<ChargeTrackingSummary> {
        match self {
            InstallmentReport::Off { .. } => None,
            InstallmentReport::On {
                status,
                installments_paid,
                installments_expected,
                installments_missed,
                next_expected_on,
                ..
            } => Some(ChargeTrackingSummary {
                status: *status,
                installments_paid: *installments_paid,
                installments_expected: *installments_expected,
                installments_missed: *installments_missed,
                next_expected_on: *next_expected_on,
            }),
        }
    }
}

/// Exact integer check matching Rails:
/// `(amount - per).abs <= [100, (per * 0.02).round].max`
/// using half-up integer rounding `(per * 2 + 50) / 100`.
pub fn amount_matches_installment(amount: Cents, per_installment: Option<Cents>) -> bool {
    let Some(per) = per_installment else {
        return false;
    };
    if per.0 <= 0 {
        return false;
    }
    let two_pct_rounded = (i128::from(per.0) * 2 + 50) / 100;
    let tolerance = two_pct_rounded.max(100);
    (i128::from(amount.0) - i128::from(per.0)).abs() <= tolerance
}

/// Date window `[effective_date - 7 days, expiration_date]` for matching premium charges.
pub fn installment_search_window(effective_date: NaiveDate, expiration_date: NaiveDate) -> (NaiveDate, NaiveDate) {
    (effective_date - Duration::days(INSTALLMENT_EARLY_DAYS), expiration_date)
}

/// Policy inputs needed to compute the installment schedule and status.
#[derive(Debug, Clone)]
pub struct InstallmentPolicyInput<'a> {
    pub charge_pattern: Option<&'a str>,
    pub effective_date: Option<NaiveDate>,
    pub expiration_date: Option<NaiveDate>,
    pub annual_premium_cents: Option<Cents>,
    pub total_premium_cents: Option<Cents>,
    pub payment_frequency: PaymentFrequency,
}

/// Computes the installment tracking report from candidate outflow rows.
///
/// Candidates are sorted by `(posted_on ASC, id ASC)`. A second copy of the same
/// amount arriving within 3 days through a different feed account is marked
/// `duplicate_of` the first copy and excluded from the paid count and total.
pub fn compute_installments(
    policy: &InstallmentPolicyInput<'_>,
    candidates: &[InstallmentCandidate],
    today: NaiveDate,
) -> InstallmentReport {
    let Some(pattern) = policy.charge_pattern.map(str::trim).filter(|s| !s.is_empty()) else {
        return InstallmentReport::off();
    };
    let (Some(effective_date), Some(expiration_date)) = (policy.effective_date, policy.expiration_date) else {
        return InstallmentReport::off();
    };

    let per_installment = premium_per_period_cents(
        policy.annual_premium_cents,
        policy.total_premium_cents,
        policy.payment_frequency,
    );

    let mut sorted: Vec<&InstallmentCandidate> = candidates.iter().collect();
    sorted.sort_by_key(|c| (c.posted_on, c.id));

    let mut payments: Vec<InstallmentPayment> = Vec::with_capacity(sorted.len());
    let mut kept_indices: Vec<usize> = Vec::new();

    for c in sorted {
        let twin_id = kept_indices.iter().find_map(|&idx| {
            let k = &payments[idx];
            if k.amount_cents == c.amount_cents.0
                && k.feed_account_id != c.feed_account_id
                && (k.posted_on - c.posted_on).num_days().abs() <= INSTALLMENT_DUPLICATE_WINDOW_DAYS
            {
                Some(k.id)
            } else {
                None
            }
        });

        let payment = InstallmentPayment {
            id: c.id,
            posted_on: c.posted_on,
            amount_cents: c.amount_cents.0,
            description: c.description.clone(),
            feed_account_id: c.feed_account_id,
            source: c.source,
            state: c.state,
            amount_matches: amount_matches_installment(c.amount_cents, per_installment),
            duplicate_of: twin_id,
        };
        let idx = payments.len();
        payments.push(payment);
        if twin_id.is_none() {
            kept_indices.push(idx);
        }
    }

    let counted: Vec<&InstallmentPayment> = kept_indices.iter().map(|&i| &payments[i]).collect();
    let expected = policy.payment_frequency.installments_per_term();
    let months = policy.payment_frequency.months_between_installments();
    let total = policy
        .total_premium_cents
        .or(policy.annual_premium_cents)
        .map_or(0i64, |c| c.0);
    let paid_cents: i64 = counted.iter().map(|p| p.amount_cents).sum();
    let last_posted_on = counted.last().map(|p| p.posted_on);

    let mut next_expected_on: Option<NaiveDate> = None;
    let mut missed: usize = 0;

    if counted.len() < expected {
        let mut next = last_posted_on
            .map(|d| add_months_clamped(d, months))
            .unwrap_or(effective_date);
        while next + Duration::days(INSTALLMENT_GRACE_DAYS) < today
            && next <= expiration_date
            && counted.len() + missed < expected
        {
            missed += 1;
            next = add_months_clamped(next, months);
        }
        next_expected_on = Some(next);
    }

    let status = if counted.len() >= expected || (total > 0 && paid_cents >= total - 100 * (expected as i64)) {
        InstallmentStatus::Complete
    } else if missed > 0 {
        InstallmentStatus::Behind
    } else if counted.is_empty() {
        InstallmentStatus::NotStarted
    } else {
        InstallmentStatus::OnTrack
    };

    let unassigned_count = counted
        .iter()
        .filter(|p| p.state == InstallmentPaymentState::Unassigned)
        .count();
    let in_company_inbox_count = counted
        .iter()
        .filter(|p| p.state == InstallmentPaymentState::InCompanyInbox)
        .count();
    let assigned_elsewhere_count = counted
        .iter()
        .filter(|p| p.state == InstallmentPaymentState::AssignedElsewhere)
        .count();

    InstallmentReport::On {
        tracking: true,
        charge_pattern: pattern.to_owned(),
        status,
        installments_expected: expected,
        installments_paid: counted.len(),
        installments_missed: missed,
        per_installment_cents: per_installment.map(|c| c.0),
        paid_cents,
        remaining_cents: (total - paid_cents).max(0),
        next_expected_on,
        unassigned_count,
        in_company_inbox_count,
        assigned_elsewhere_count,
        payments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn enums_round_trip_serde_and_rails_values() {
        let policy_types = [
            (0, "general_liability", PolicyType::GeneralLiability),
            (1, "commercial_auto", PolicyType::CommercialAuto),
            (2, "professional_liability", PolicyType::ProfessionalLiability),
            (3, "directors_officers", PolicyType::DirectorsOfficers),
            (4, "commercial_property", PolicyType::CommercialProperty),
            (5, "workers_compensation", PolicyType::WorkersCompensation),
            (6, "umbrella_excess", PolicyType::UmbrellaExcess),
            (7, "cyber_liability", PolicyType::CyberLiability),
            (8, "epli", PolicyType::Epli),
            (9, "business_interruption", PolicyType::BusinessInterruption),
            (10, "commercial_crime", PolicyType::CommercialCrime),
            (11, "inland_marine", PolicyType::InlandMarine),
            (12, "key_person_life", PolicyType::KeyPersonLife),
            (13, "bop", PolicyType::Bop),
            (99, "other", PolicyType::Other),
        ];
        assert_eq!(policy_types.len(), PolicyType::ALL.len());
        for (raw, wire, val) in policy_types {
            assert_eq!(PolicyType::from_rails_enum(raw), Some(val));
            assert_eq!(val.as_str(), wire);
            assert_eq!(PolicyType::parse(wire), Some(val));
            assert_eq!(wire.parse::<PolicyType>().unwrap(), val);
            let s = serde_json::to_string(&val).unwrap();
            assert_eq!(s, format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<PolicyType>(&s).unwrap(), val);
        }
        assert_eq!(PolicyType::from_rails_enum(14), None);

        let statuses = [
            (0, "draft", PolicyStatus::Draft),
            (1, "active", PolicyStatus::Active),
            (2, "expired", PolicyStatus::Expired),
            (3, "cancelled", PolicyStatus::Cancelled),
        ];
        for (raw, wire, val) in statuses {
            assert_eq!(PolicyStatus::from_rails_enum(raw), Some(val));
            assert_eq!(val.as_str(), wire);
            assert_eq!(PolicyStatus::parse(wire), Some(val));
        }

        let freqs = [
            (0, "annual", PaymentFrequency::Annual, 1, 12),
            (1, "semi_annual", PaymentFrequency::SemiAnnual, 2, 6),
            (2, "quarterly", PaymentFrequency::Quarterly, 4, 3),
            (3, "monthly", PaymentFrequency::Monthly, 12, 1),
        ];
        for (raw, wire, val, inst, months) in freqs {
            assert_eq!(PaymentFrequency::from_rails_enum(raw), Some(val));
            assert_eq!(val.as_str(), wire);
            assert_eq!(val.installments_per_term(), inst);
            assert_eq!(val.months_between_installments(), months);
        }

        let doc_kinds = [
            (0, "other", PolicyDocumentKind::Other),
            (1, "proposal", PolicyDocumentKind::Proposal),
            (2, "binder", PolicyDocumentKind::Binder),
            (3, "declaration_page", PolicyDocumentKind::DeclarationPage),
            (4, "full_policy", PolicyDocumentKind::FullPolicy),
            (5, "endorsement", PolicyDocumentKind::Endorsement),
            (
                6,
                "certificate_of_insurance",
                PolicyDocumentKind::CertificateOfInsurance,
            ),
            (7, "application", PolicyDocumentKind::Application),
            (8, "cancellation_notice", PolicyDocumentKind::CancellationNotice),
            (9, "renewal_notice", PolicyDocumentKind::RenewalNotice),
            (10, "audit_worksheet", PolicyDocumentKind::AuditWorksheet),
            (11, "invoice", PolicyDocumentKind::Invoice),
        ];
        assert_eq!(doc_kinds.len(), PolicyDocumentKind::ALL.len());
        for (raw, wire, val) in doc_kinds {
            assert_eq!(PolicyDocumentKind::from_rails_enum(raw), Some(val));
            assert_eq!(val.as_str(), wire);
            assert_eq!(PolicyDocumentKind::parse(wire), Some(val));
        }
    }

    #[test]
    fn state_transition_rules() {
        // Editable: draft, active
        assert!(validate_editable(PolicyStatus::Draft).is_ok());
        assert!(validate_editable(PolicyStatus::Active).is_ok());
        assert_eq!(
            validate_editable(PolicyStatus::Expired).unwrap_err().code(),
            "policy_not_editable"
        );
        assert_eq!(
            validate_editable(PolicyStatus::Cancelled).unwrap_err().code(),
            "policy_not_editable"
        );

        // Deletable: draft only
        assert!(validate_deletable(PolicyStatus::Draft).is_ok());
        assert_eq!(
            validate_deletable(PolicyStatus::Active).unwrap_err().code(),
            "policy_not_deletable"
        );
        assert_eq!(
            validate_deletable(PolicyStatus::Expired).unwrap_err().code(),
            "policy_not_deletable"
        );
        assert_eq!(
            validate_deletable(PolicyStatus::Cancelled).unwrap_err().code(),
            "policy_not_deletable"
        );

        // Activatable: draft only
        assert!(validate_activatable(PolicyStatus::Draft).is_ok());
        assert_eq!(
            validate_activatable(PolicyStatus::Active).unwrap_err().code(),
            "policy_not_activatable"
        );
        assert_eq!(
            validate_activatable(PolicyStatus::Expired).unwrap_err().code(),
            "policy_not_activatable"
        );
        assert_eq!(
            validate_activatable(PolicyStatus::Cancelled).unwrap_err().code(),
            "policy_not_activatable"
        );

        // Cancellable: active only
        assert!(validate_cancellable(PolicyStatus::Active).is_ok());
        assert_eq!(
            validate_cancellable(PolicyStatus::Draft).unwrap_err().code(),
            "policy_not_cancellable"
        );
        assert_eq!(
            validate_cancellable(PolicyStatus::Expired).unwrap_err().code(),
            "policy_not_cancellable"
        );
        assert_eq!(
            validate_cancellable(PolicyStatus::Cancelled).unwrap_err().code(),
            "policy_not_cancellable"
        );

        // Renewable: active, expired
        assert!(validate_renewable(PolicyStatus::Active).is_ok());
        assert!(validate_renewable(PolicyStatus::Expired).is_ok());
        assert_eq!(
            validate_renewable(PolicyStatus::Draft).unwrap_err().code(),
            "policy_not_renewable"
        );
        assert_eq!(
            validate_renewable(PolicyStatus::Cancelled).unwrap_err().code(),
            "policy_not_renewable"
        );
    }

    #[test]
    fn renewal_policy_number_appends_year_on_conflict() {
        let existing = HashSet::from(["POL-100"]);
        assert_eq!(
            renewal_policy_number("POL-100", d(2027, 4, 1), &existing),
            "POL-100-R2027"
        );

        let existing2 = HashSet::from(["POL-100", "POL-100-R2027"]);
        assert_eq!(
            renewal_policy_number("POL-100", d(2027, 4, 1), &existing2),
            "POL-100-R2027-2"
        );

        let empty = HashSet::new();
        assert_eq!(renewal_policy_number("POL-100", d(2027, 4, 1), &empty), "POL-100");
    }

    #[test]
    fn add_months_clamps_month_ends_and_leap_years() {
        assert_eq!(add_months_clamped(d(2026, 1, 31), 1), d(2026, 2, 28));
        assert_eq!(add_months_clamped(d(2024, 1, 31), 1), d(2024, 2, 29));
        assert_eq!(add_months_clamped(d(2024, 2, 29), 12), d(2025, 2, 28));
        assert_eq!(add_months_clamped(d(2026, 5, 6), 12), d(2027, 5, 6));
        assert_eq!(add_months_clamped(d(2026, 8, 27), 1), d(2026, 9, 27));
    }

    #[test]
    fn endorsement_detection_matches_iso_forms() {
        let endorsements = json!([
            { "form_number": "CG 20 10 04 13", "description": "Additional Insured - Owners", "category": "ai" },
            { "form_number": "CG 24 04 05 09", "description": "Waiver of Transfer of Rights" }
        ]);
        assert!(has_additional_insured(&endorsements));
        assert!(has_waiver_of_subrogation(&endorsements));
        assert!(has_endorsement(&endorsements, "CG 20 10 04 13"));
        assert!(!has_endorsement(&endorsements, "CG 20 37"));

        let other = json!([{ "form_number": "CG 20 37 04 13" }]);
        assert!(!has_additional_insured(&other));
        assert!(!has_waiver_of_subrogation(&other));
    }

    #[test]
    fn installments_counts_once_across_feeds_and_detects_missed() {
        // Ported from spec/requests/api/books/company_policy_charge_tracking_spec.rb
        let policy = InstallmentPolicyInput {
            charge_pattern: Some("NEXT INSUR"),
            effective_date: Some(d(2026, 5, 6)),
            expiration_date: Some(d(2027, 5, 6)),
            annual_premium_cents: Some(Cents(89_200)),
            total_premium_cents: None,
            payment_frequency: PaymentFrequency::Monthly,
        };
        let feed_a = Uuid::now_v7();
        let feed_b = Uuid::now_v7();
        let mk = |date: NaiveDate, feed: Uuid| InstallmentCandidate {
            id: Uuid::now_v7(),
            posted_on: date,
            amount_cents: Cents(7434),
            description: Some("NEXT INSUR PRO L".into()),
            feed_account_id: feed,
            source: InstallmentSource::CompanyFeed,
            state: InstallmentPaymentState::InCompanyInbox,
        };

        let candidates = vec![
            mk(d(2026, 5, 6), feed_b),
            mk(d(2026, 5, 7), feed_a), // duplicate copy within 3 days on another feed
            mk(d(2026, 5, 27), feed_a),
            mk(d(2026, 6, 27), feed_b),
            mk(d(2026, 7, 27), feed_b),
            mk(d(2026, 8, 27), feed_b),
        ];

        let report = compute_installments(&policy, &candidates, d(2026, 9, 25));
        match report {
            InstallmentReport::On {
                status,
                installments_paid,
                installments_expected,
                installments_missed,
                paid_cents,
                next_expected_on,
                in_company_inbox_count,
                payments,
                ..
            } => {
                assert_eq!(status, InstallmentStatus::OnTrack);
                assert_eq!(installments_paid, 5);
                assert_eq!(installments_expected, 12);
                assert_eq!(installments_missed, 0);
                assert_eq!(paid_cents, 5 * 7434);
                assert_eq!(next_expected_on, Some(d(2026, 9, 27)));
                assert_eq!(in_company_inbox_count, 5);
                assert_eq!(payments.iter().filter(|p| p.duplicate_of.is_some()).count(), 1);
                assert!(payments.iter().all(|p| p.amount_matches));
            }
            InstallmentReport::Off { .. } => panic!("expected tracking on"),
        }

        // Missed installments once grace period passes
        let two_paid = vec![mk(d(2026, 5, 6), feed_a), mk(d(2026, 6, 6), feed_a)];
        let behind = compute_installments(&policy, &two_paid, d(2026, 9, 1));
        match behind {
            InstallmentReport::On {
                status,
                installments_missed,
                next_expected_on,
                ..
            } => {
                assert_eq!(status, InstallmentStatus::Behind);
                assert_eq!(installments_missed, 2); // July and August
                assert_eq!(next_expected_on, Some(d(2026, 9, 6)));
            }
            InstallmentReport::Off { .. } => panic!("expected tracking on"),
        }
    }

    #[test]
    fn installments_is_off_without_charge_pattern_or_dates() {
        let no_pattern = InstallmentPolicyInput {
            charge_pattern: None,
            effective_date: Some(d(2026, 5, 6)),
            expiration_date: Some(d(2027, 5, 6)),
            annual_premium_cents: Some(Cents(10_000)),
            total_premium_cents: None,
            payment_frequency: PaymentFrequency::Annual,
        };
        assert_eq!(
            compute_installments(&no_pattern, &[], d(2026, 6, 1)),
            InstallmentReport::off()
        );

        let draft_no_dates = InstallmentPolicyInput {
            charge_pattern: Some("NEXT INSUR"),
            effective_date: None,
            expiration_date: None,
            annual_premium_cents: None,
            total_premium_cents: None,
            payment_frequency: PaymentFrequency::Annual,
        };
        assert_eq!(
            compute_installments(&draft_no_dates, &[], d(2026, 6, 1)),
            InstallmentReport::off()
        );
    }

    #[test]
    fn validates_document_uploads_and_pdf_imports() {
        assert_eq!(
            validate_document_upload("application/pdf", b"%PDF-1.4\nbody"),
            Ok(PolicyDocumentContentType::Pdf)
        );
        assert_eq!(
            validate_document_upload("image/png", &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0]),
            Ok(PolicyDocumentContentType::Png)
        );
        assert_eq!(
            validate_document_upload("image/jpeg", &[0xFF, 0xD8, 0xFF, 0xE0]),
            Ok(PolicyDocumentContentType::Jpeg)
        );
        assert_eq!(
            validate_document_upload("application/pdf", b"not a pdf"),
            Err(PolicyError::UnsupportedFileType)
        );
        assert_eq!(
            validate_import_pdf("image/png", &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            Err(PolicyError::UnsupportedFileType)
        );
        assert_eq!(
            validate_import_pdf("application/pdf", b"%PDF-1.7\nok"),
            Ok(PolicyDocumentContentType::Pdf)
        );
    }

    proptest! {
        #[test]
        fn add_months_clamped_always_moves_forward_for_positive_months(
            year in 2000i32..2090,
            month in 1u32..=12,
            day in 1u32..=28,
            delta in 1u32..=36,
        ) {
            let start = NaiveDate::from_ymd_opt(year, month, day).unwrap();
            let end = add_months_clamped(start, delta);
            prop_assert!(end > start);
        }

        #[test]
        fn renewal_policy_number_is_never_in_existing_set(
            base in "[A-Z0-9-]{3,20}",
            year in 2020i32..2050,
            extras in prop::collection::hash_set("[A-Z0-9-]{3,24}", 0..6),
        ) {
            let mut set: HashSet<&str> = extras.iter().map(String::as_str).collect();
            set.insert(&base);
            let result = renewal_policy_number(&base, NaiveDate::from_ymd_opt(year, 1, 1).unwrap(), &set);
            prop_assert!(!set.contains(result.as_str()));
            let expected_prefix = format!("{base}-R{year}");
            prop_assert!(result.starts_with(&expected_prefix));
        }

        #[test]
        fn charge_pattern_length_enforced_after_trim(raw in "\\PC{0,150}") {
            let trimmed_len = raw.trim().chars().count();
            let res = validate_charge_pattern(&raw);
            if trimmed_len < MIN_CHARGE_PATTERN_CHARS {
                prop_assert_eq!(res, Err(PolicyError::ChargePatternTooShort));
            } else if trimmed_len > MAX_CHARGE_PATTERN_CHARS {
                prop_assert_eq!(res, Err(PolicyError::ChargePatternTooLong));
            } else {
                prop_assert_eq!(res.unwrap(), raw.trim());
            }
        }
    }
}
