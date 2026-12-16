//! Pure contact rules: customer/vendor/both classification, field
//! normalization, tax ID masking, and posted-line summary aggregation.
//!
//! No I/O, no clock, no database.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::ParseEnumError;
use crate::ledger::Side;

pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_EMAIL_CHARS: usize = 254;
pub const MAX_PHONE_CHARS: usize = 64;
pub const MAX_TAX_ID_CHARS: usize = 64;
pub const MAX_EXTERNAL_CHARS: usize = 200;

/// Which side(s) of the books a contact belongs to.
///
/// Intentionally does not implement `Default`: callers must specify
/// `contact_type` explicitly instead of silently defaulting to `customer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactType {
    Customer,
    Vendor,
    Both,
}

impl ContactType {
    pub fn as_str(self) -> &'static str {
        match self {
            ContactType::Customer => "customer",
            ContactType::Vendor => "vendor",
            ContactType::Both => "both",
        }
    }

    pub fn parse(s: &str) -> Option<ContactType> {
        Some(match s {
            "customer" => ContactType::Customer,
            "vendor" => ContactType::Vendor,
            "both" => ContactType::Both,
            _ => return None,
        })
    }

    /// Maps Rails `Books::Contact` `enum :contact_type, { customer: 0, vendor: 1, both: 2 }`.
    pub fn from_rails_enum(raw: i32) -> Option<ContactType> {
        Some(match raw {
            0 => ContactType::Customer,
            1 => ContactType::Vendor,
            2 => ContactType::Both,
            _ => return None,
        })
    }

    pub fn is_customer(self) -> bool {
        matches!(self, ContactType::Customer | ContactType::Both)
    }

    pub fn is_vendor(self) -> bool {
        matches!(self, ContactType::Vendor | ContactType::Both)
    }
}

impl fmt::Display for ContactType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ContactType {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "contact_type",
            value: s.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ContactValidationError {
    #[error("name must be 1-{MAX_NAME_CHARS} characters")]
    InvalidName,
    #[error("{field} must be at most {max_chars} characters")]
    FieldTooLong { field: &'static str, max_chars: usize },
    #[error("billing_address must be a JSON object")]
    InvalidBillingAddress,
}

/// Trims and validates a contact's required display name.
pub fn normalize_name(raw: &str) -> Result<&str, ContactValidationError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > MAX_NAME_CHARS {
        return Err(ContactValidationError::InvalidName);
    }
    Ok(trimmed)
}

/// Trims an optional text field, storing blank/whitespace-only values as `None`
/// (database `NULL`), and enforces a character length limit.
pub fn normalize_optional_text(
    raw: Option<&str>,
    field: &'static str,
    max_chars: usize,
) -> Result<Option<String>, ContactValidationError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > max_chars {
        return Err(ContactValidationError::FieldTooLong { field, max_chars });
    }
    Ok(Some(trimmed.to_owned()))
}

/// Normalizes extra email recipients: trims whitespace, drops blanks, enforces
/// max length, and deduplicates case-insensitively while preserving order.
pub fn normalize_email_recipients(raw: &[String]) -> Result<Vec<String>, ContactValidationError> {
    let mut seen = HashSet::with_capacity(raw.len());
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > MAX_EMAIL_CHARS {
            return Err(ContactValidationError::FieldTooLong {
                field: "email_recipients",
                max_chars: MAX_EMAIL_CHARS,
            });
        }
        let key = trimmed.to_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_owned());
        }
    }
    Ok(out)
}

/// Validates and defaults `billing_address` to an empty JSON object (`{}`).
pub fn normalize_billing_address(raw: Option<Value>) -> Result<Value, ContactValidationError> {
    match raw {
        None | Some(Value::Null) => Ok(Value::Object(Map::new())),
        Some(v @ Value::Object(_)) => Ok(v),
        Some(_) => Err(ContactValidationError::InvalidBillingAddress),
    }
}

/// Masks a tax ID for display in `contact.get`, keeping only the last 4
/// alphanumeric characters prefixed with `"****"`. Values with 4 or fewer
/// alphanumeric characters are masked completely as `"****"` so the full tax
/// ID is never revealed.
pub fn mask_tax_id(raw: &str) -> String {
    let alnum: Vec<char> = raw.chars().filter(|c| c.is_alphanumeric()).collect();
    if alnum.len() <= 4 {
        return "****".to_owned();
    }
    let last4: String = alnum[alnum.len() - 4..].iter().collect();
    format!("****{last4}")
}

/// Masks an optional stored `tax_id`, returning `None` when absent or blank.
pub fn mask_optional_tax_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(mask_tax_id)
}

/// Minimal posted journal line projection used to build [`ContactSummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContactJournalLineInput {
    pub journal_entry_id: Uuid,
    pub side: Side,
    pub amount: Cents,
}

/// Ledger activity summary returned by `contact.get`.
///
/// Covers posted/reversed journal lines tagged to the contact; AR/AP invoice
/// and bill totals will extend this when issues #70 and #86 land.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ContactSummary {
    pub journal_entry_count: usize,
    pub journal_line_count: usize,
    pub total_debits: Cents,
    pub total_credits: Cents,
}

/// Aggregates posted/reversed journal lines tagged to a contact by side.
pub fn summarize_lines(lines: &[ContactJournalLineInput]) -> ContactSummary {
    let mut entries = HashSet::new();
    let mut total_debits = Cents::ZERO;
    let mut total_credits = Cents::ZERO;

    for line in lines {
        entries.insert(line.journal_entry_id);
        match line.side {
            Side::Debit => total_debits += line.amount,
            Side::Credit => total_credits += line.amount,
        }
    }

    ContactSummary {
        journal_entry_count: entries.len(),
        journal_line_count: lines.len(),
        total_debits,
        total_credits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn contact_type_parses_and_maps_rails_enum() {
        for (raw, expected, s) in [
            (0, ContactType::Customer, "customer"),
            (1, ContactType::Vendor, "vendor"),
            (2, ContactType::Both, "both"),
        ] {
            assert_eq!(ContactType::from_rails_enum(raw), Some(expected));
            assert_eq!(expected.as_str(), s);
            assert_eq!(ContactType::parse(s), Some(expected));
            assert_eq!(s.parse::<ContactType>().unwrap(), expected);
            assert_eq!(expected.to_string(), s);
        }
        assert_eq!(ContactType::from_rails_enum(-1), None);
        assert_eq!(ContactType::from_rails_enum(3), None);
        assert_eq!(ContactType::parse("other"), None);
        assert!("other".parse::<ContactType>().is_err());

        assert!(ContactType::Customer.is_customer());
        assert!(!ContactType::Customer.is_vendor());
        assert!(!ContactType::Vendor.is_customer());
        assert!(ContactType::Vendor.is_vendor());
        assert!(ContactType::Both.is_customer());
        assert!(ContactType::Both.is_vendor());
    }

    #[test]
    fn normalize_fields_and_blanks() {
        assert_eq!(normalize_name("  Acme Corp  ").unwrap(), "Acme Corp");
        assert_eq!(normalize_name("   "), Err(ContactValidationError::InvalidName));
        assert_eq!(
            normalize_name(&"a".repeat(MAX_NAME_CHARS + 1)),
            Err(ContactValidationError::InvalidName)
        );

        assert_eq!(normalize_optional_text(None, "email", MAX_EMAIL_CHARS).unwrap(), None);
        assert_eq!(
            normalize_optional_text(Some("   "), "email", MAX_EMAIL_CHARS).unwrap(),
            None
        );
        assert_eq!(
            normalize_optional_text(Some("  ap@example.test  "), "email", MAX_EMAIL_CHARS).unwrap(),
            Some("ap@example.test".to_owned())
        );

        let recipients = normalize_email_recipients(&[
            "  billing@example.test ".into(),
            "".into(),
            "   ".into(),
            "BILLING@example.test".into(),
            "ops@example.test".into(),
        ])
        .unwrap();
        assert_eq!(recipients, vec!["billing@example.test", "ops@example.test"]);

        assert_eq!(normalize_billing_address(None).unwrap(), json!({}));
        assert_eq!(normalize_billing_address(Some(Value::Null)).unwrap(), json!({}));
        assert_eq!(
            normalize_billing_address(Some(json!({"city": "Portland"}))).unwrap(),
            json!({"city": "Portland"})
        );
        assert_eq!(
            normalize_billing_address(Some(json!(["not", "an", "object"]))),
            Err(ContactValidationError::InvalidBillingAddress)
        );
    }

    #[test]
    fn tax_id_masking_keeps_only_last_four_alnum() {
        assert_eq!(mask_tax_id("12-3456789"), "****6789");
        assert_eq!(mask_tax_id("123-45-6789"), "****6789");
        assert_eq!(mask_tax_id("12-345-678"), "****5678");
        assert_eq!(mask_tax_id("AB123456"), "****3456");
        assert_eq!(mask_tax_id("1234"), "****");
        assert_eq!(mask_tax_id("12-34"), "****");
        assert_eq!(mask_tax_id("12"), "****");
        assert_eq!(mask_tax_id("----"), "****");
        assert_eq!(mask_optional_tax_id(None), None);
        assert_eq!(mask_optional_tax_id(Some("   ")), None);
        assert_eq!(mask_optional_tax_id(Some(" 12-3456789 ")), Some("****6789".to_owned()));
    }

    #[test]
    fn summarize_lines_totals_by_side_and_counts_distinct_entries() {
        let e1 = Uuid::from_u128(1);
        let e2 = Uuid::from_u128(2);
        let summary = summarize_lines(&[
            ContactJournalLineInput {
                journal_entry_id: e1,
                side: Side::Debit,
                amount: Cents(10_000),
            },
            ContactJournalLineInput {
                journal_entry_id: e1,
                side: Side::Credit,
                amount: Cents(10_000),
            },
            ContactJournalLineInput {
                journal_entry_id: e2,
                side: Side::Debit,
                amount: Cents(2_500),
            },
        ]);
        assert_eq!(summary.journal_entry_count, 2);
        assert_eq!(summary.journal_line_count, 3);
        assert_eq!(summary.total_debits, Cents(12_500));
        assert_eq!(summary.total_credits, Cents(10_000));
    }

    proptest! {
        #[test]
        fn mask_tax_id_always_masks_prefix_and_never_reveals_full_alnum_value(raw in ".*") {
            let masked = mask_tax_id(&raw);
            prop_assert!(masked.starts_with("****"));
            let revealed: String = masked.chars().skip(4).collect();
            let alnum: Vec<char> = raw.chars().filter(|c| c.is_alphanumeric()).collect();
            if alnum.len() <= 4 {
                prop_assert!(revealed.is_empty());
            } else {
                prop_assert_eq!(revealed.chars().count(), 4);
                let expected: String = alnum[alnum.len() - 4..].iter().collect();
                prop_assert_eq!(revealed.as_str(), expected.as_str());
                // Never exposes the entire alphanumeric sequence.
                let full_alnum: String = alnum.iter().collect();
                prop_assert_ne!(revealed.as_str(), full_alnum.as_str());
            }
        }

        #[test]
        fn normalize_email_recipients_is_idempotent(
            raw in prop::collection::vec("[a-zA-Z0-9 .@_-]{0,30}", 0..12)
        ) {
            let once = normalize_email_recipients(&raw).unwrap();
            let twice = normalize_email_recipients(&once).unwrap();
            prop_assert_eq!(&once, &twice);
            let mut seen = HashSet::new();
            for item in &once {
                prop_assert!(!item.is_empty());
                prop_assert_eq!(item.trim(), item.as_str());
                prop_assert!(seen.insert(item.to_lowercase()));
            }
        }

        #[test]
        fn summarize_lines_conserves_total_and_is_order_invariant(
            lines in prop::collection::vec(
                (1u128..6, any::<bool>(), 1i64..1_000_000),
                0..40,
            )
        ) {
            let items: Vec<ContactJournalLineInput> = lines
                .iter()
                .map(|&(eid, is_debit, amt)| ContactJournalLineInput {
                    journal_entry_id: Uuid::from_u128(eid),
                    side: if is_debit { Side::Debit } else { Side::Credit },
                    amount: Cents(amt),
                })
                .collect();
            let sum_all: Cents = items.iter().map(|l| l.amount).sum();
            let s1 = summarize_lines(&items);
            prop_assert_eq!(s1.total_debits + s1.total_credits, sum_all);
            prop_assert_eq!(s1.journal_line_count, items.len());
            prop_assert!(s1.journal_entry_count <= s1.journal_line_count);

            let mut rev = items.clone();
            rev.reverse();
            prop_assert_eq!(summarize_lines(&rev), s1);
        }
    }
}
