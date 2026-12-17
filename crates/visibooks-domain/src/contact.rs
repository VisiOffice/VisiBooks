//! Pure contact rules: customer/vendor/both classification, field
//! normalization, tax ID masking, and posted-line summary aggregation.
//!
//! No I/O, no clock, no database.

use std::collections::{HashMap, HashSet};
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
pub const MIN_SQUASH_EXACT_LEN: usize = 4;
pub const MIN_SQUASH_CONTAINMENT_LEN: usize = 6;
pub const DUPLICATES_DEFAULT_LIMIT: usize = 25;
pub const DUPLICATES_MAX_LIMIT: usize = 100;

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

/// Squashes a contact name for duplicate detection and fuzzy search:
/// uppercase and strip all non-alphanumeric characters.
pub fn squash_contact_name(name: &str) -> String {
    // Upper-case first, then filter: some characters upper-case into a letter
    // plus a combining mark (e.g. U+1E96 -> "H" + U+0331), and the mark must go.
    name.chars()
        .flat_map(char::to_uppercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Returns true if `contact_name` fuzzy-matches an already-squashed query:
/// both squashed strings must have length >= [`MIN_SQUASH_EXACT_LEN`] and one
/// must contain the other.
pub fn matches_fuzzy_query(contact_name: &str, squashed_query: &str) -> bool {
    if squashed_query.chars().count() < MIN_SQUASH_EXACT_LEN {
        return false;
    }
    let squashed_name = squash_contact_name(contact_name);
    squashed_name.chars().count() >= MIN_SQUASH_EXACT_LEN
        && (squashed_name.contains(squashed_query) || squashed_query.contains(&squashed_name))
}

/// Minimal contact input for pure duplicate group detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuplicateCandidate<'a> {
    pub id: Uuid,
    pub name: &'a str,
}

/// Finds likely duplicate groups from a deterministically ordered slice of contacts:
/// 1. Exact squashed-name groups (squashed length >= 4, size >= 2), preserving
///    first-seen group order and input order within each group.
/// 2. Containment pairs where at least one member was not already paired in an
///    exact group, squashed names differ, both squashed lengths are >= 6, and
///    one contains the other.
pub fn find_duplicate_groups(candidates: &[DuplicateCandidate<'_>]) -> Vec<Vec<Uuid>> {
    let keyed: Vec<(Uuid, String, usize)> = candidates
        .iter()
        .filter_map(|c| {
            let k = squash_contact_name(c.name);
            let len = k.chars().count();
            (len >= MIN_SQUASH_EXACT_LEN).then_some((c.id, k, len))
        })
        .collect();

    let mut group_order: Vec<String> = Vec::new();
    let mut by_key: HashMap<String, Vec<Uuid>> = HashMap::new();
    for (id, key, _) in &keyed {
        let entry = by_key.entry(key.clone()).or_insert_with(|| {
            group_order.push(key.clone());
            Vec::new()
        });
        entry.push(*id);
    }

    let mut groups: Vec<Vec<Uuid>> = Vec::new();
    let mut seen_in_exact: HashSet<Uuid> = HashSet::new();
    for key in group_order {
        if let Some(ids) = by_key.remove(&key)
            && ids.len() > 1
        {
            seen_in_exact.extend(ids.iter().copied());
            groups.push(ids);
        }
    }

    for i in 0..keyed.len() {
        let (id_a, ref ka, len_a) = keyed[i];
        for (id_b, kb, len_b) in &keyed[i + 1..] {
            if seen_in_exact.contains(&id_a) && seen_in_exact.contains(id_b) {
                continue;
            }
            if ka == kb || len_a.min(*len_b) < MIN_SQUASH_CONTAINMENT_LEN {
                continue;
            }
            if ka.contains(kb.as_str()) || kb.contains(ka.as_str()) {
                groups.push(vec![id_a, *id_b]);
            }
        }
    }

    groups
}

/// Returns true when a contact is linked to an upstream external system
/// (`source` or `external_id` is non-blank).
pub fn is_externally_sourced(source: Option<&str>, external_id: Option<&str>) -> bool {
    source.is_some_and(|s| !s.trim().is_empty()) || external_id.is_some_and(|s| !s.trim().is_empty())
}

/// Returns true when a `billing_address` JSON value is empty (`{}` or `null`).
pub fn is_blank_billing_address(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

/// Mergeable profile fields of a contact used to compute blank-field fills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeProfile {
    pub email: Option<String>,
    pub phone: Option<String>,
    pub tax_id: Option<String>,
    pub default_expense_account_id: Option<Uuid>,
    pub billing_address: Value,
    pub is_1099_eligible: bool,
}

/// Result of merging blank survivor fields from the merged contact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeFieldPlan {
    pub merged_profile: MergeProfile,
    pub fills: Vec<&'static str>,
}

fn is_blank_opt(s: Option<&str>) -> bool {
    s.map(str::trim).filter(|v| !v.is_empty()).is_none()
}

/// Computes the resulting survivor fields and the list of field names filled
/// from `merged` into `survivor`:
/// - Blank survivor fields (`email`, `phone`, `tax_id`,
///   `default_expense_account_id`, `billing_address`) are copied from `merged`.
/// - `is_1099_eligible` becomes `true` if either contact was 1099-eligible.
pub fn plan_merge_fills(survivor: &MergeProfile, merged: &MergeProfile) -> MergeFieldPlan {
    let mut fills = Vec::new();

    let email = if is_blank_opt(survivor.email.as_deref()) && !is_blank_opt(merged.email.as_deref()) {
        fills.push("email");
        merged.email.clone()
    } else {
        survivor.email.clone()
    };

    let phone = if is_blank_opt(survivor.phone.as_deref()) && !is_blank_opt(merged.phone.as_deref()) {
        fills.push("phone");
        merged.phone.clone()
    } else {
        survivor.phone.clone()
    };

    let tax_id = if is_blank_opt(survivor.tax_id.as_deref()) && !is_blank_opt(merged.tax_id.as_deref()) {
        fills.push("tax_id");
        merged.tax_id.clone()
    } else {
        survivor.tax_id.clone()
    };

    let default_expense_account_id =
        if survivor.default_expense_account_id.is_none() && merged.default_expense_account_id.is_some() {
            fills.push("default_expense_account_id");
            merged.default_expense_account_id
        } else {
            survivor.default_expense_account_id
        };

    let billing_address =
        if is_blank_billing_address(&survivor.billing_address) && !is_blank_billing_address(&merged.billing_address) {
            fills.push("billing_address");
            merged.billing_address.clone()
        } else {
            survivor.billing_address.clone()
        };

    let is_1099_eligible = if !survivor.is_1099_eligible && merged.is_1099_eligible {
        fills.push("is_1099_eligible");
        true
    } else {
        survivor.is_1099_eligible
    };

    MergeFieldPlan {
        merged_profile: MergeProfile {
            email,
            phone,
            tax_id,
            default_expense_account_id,
            billing_address,
            is_1099_eligible,
        },
        fills,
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

    #[test]
    fn squash_drops_combining_marks_produced_by_upper_casing() {
        assert_eq!(squash_contact_name("\u{1E96}"), "H");
        assert_eq!(squash_contact_name("Stra\u{DF}e Co."), "STRASSECO");
        assert_eq!(squash_contact_name("\u{1F52}"), "\u{03A5}");
        assert_eq!(squash_contact_name(&squash_contact_name("\u{1F52}")), "\u{03A5}");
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

        #[test]
        fn squash_contact_name_is_idempotent_and_alphanumeric_only(raw in ".*") {
            let once = squash_contact_name(&raw);
            let twice = squash_contact_name(&once);
            prop_assert_eq!(&once, &twice);
            for ch in once.chars() {
                prop_assert!(ch.is_alphanumeric());
                prop_assert!(!ch.is_ascii_lowercase());
                prop_assert!(ch.to_uppercase().eq(std::iter::once(ch)));
            }
        }

        #[test]
        fn find_duplicate_groups_respects_size_and_length_invariants(
            names in prop::collection::vec("[a-zA-Z0-9 /.-]{0,24}", 0..20)
        ) {
            let items: Vec<(Uuid, String)> = names
                .into_iter()
                .enumerate()
                .map(|(i, n)| (Uuid::from_u128((i + 1) as u128), n))
                .collect();
            let candidates: Vec<DuplicateCandidate<'_>> = items
                .iter()
                .map(|(id, name)| DuplicateCandidate { id: *id, name: name.as_str() })
                .collect();
            let by_id: HashMap<Uuid, &str> = candidates.iter().map(|c| (c.id, c.name)).collect();

            let groups = find_duplicate_groups(&candidates);
            for group in &groups {
                prop_assert!(group.len() >= 2);
                let squashed: Vec<String> = group.iter().map(|id| squash_contact_name(by_id[id])).collect();
                for s in &squashed {
                    prop_assert!(s.chars().count() >= MIN_SQUASH_EXACT_LEN);
                }
                let all_same = squashed.iter().all(|s| s == &squashed[0]);
                if !all_same {
                    prop_assert_eq!(group.len(), 2);
                    let a = &squashed[0];
                    let b = &squashed[1];
                    prop_assert!(a.chars().count() >= MIN_SQUASH_CONTAINMENT_LEN);
                    prop_assert!(b.chars().count() >= MIN_SQUASH_CONTAINMENT_LEN);
                    prop_assert!(a.contains(b.as_str()) || b.contains(a.as_str()));
                }
            }
        }

        #[test]
        fn plan_merge_fills_never_overwrites_present_survivor_fields(
            s_email in prop::option::of("[a-z]{1,8}@example.test"),
            m_email in prop::option::of("[a-z]{1,8}@example.test"),
            s_phone in prop::option::of("[0-9]{7,10}"),
            m_phone in prop::option::of("[0-9]{7,10}"),
            s_tax in prop::option::of("[0-9]{9}"),
            m_tax in prop::option::of("[0-9]{9}"),
            s_acct in prop::option::of(1u128..10),
            m_acct in prop::option::of(1u128..10),
            s_has_addr in any::<bool>(),
            m_has_addr in any::<bool>(),
            s_1099 in any::<bool>(),
            m_1099 in any::<bool>(),
        ) {
            let survivor = MergeProfile {
                email: s_email.clone(),
                phone: s_phone.clone(),
                tax_id: s_tax.clone(),
                default_expense_account_id: s_acct.map(Uuid::from_u128),
                billing_address: if s_has_addr { json!({"city": "Denver"}) } else { json!({}) },
                is_1099_eligible: s_1099,
            };
            let merged = MergeProfile {
                email: m_email,
                phone: m_phone,
                tax_id: m_tax,
                default_expense_account_id: m_acct.map(Uuid::from_u128),
                billing_address: if m_has_addr { json!({"city": "Austin"}) } else { json!({}) },
                is_1099_eligible: m_1099,
            };

            let plan = plan_merge_fills(&survivor, &merged);
            if s_email.is_some() { prop_assert_eq!(&plan.merged_profile.email, &survivor.email); }
            if s_phone.is_some() { prop_assert_eq!(&plan.merged_profile.phone, &survivor.phone); }
            if s_tax.is_some() { prop_assert_eq!(&plan.merged_profile.tax_id, &survivor.tax_id); }
            if s_acct.is_some() { prop_assert_eq!(plan.merged_profile.default_expense_account_id, survivor.default_expense_account_id); }
            if s_has_addr { prop_assert_eq!(&plan.merged_profile.billing_address, &survivor.billing_address); }
            prop_assert_eq!(plan.merged_profile.is_1099_eligible, s_1099 || m_1099);
            prop_assert_eq!(plan.fills.is_empty(), plan.merged_profile == survivor);
        }
    }

    #[test]
    fn squash_and_fuzzy_match_cover_rails_examples() {
        assert_eq!(squash_contact_name("Cedar-Storage"), "CEDARSTORAGE");
        assert_eq!(squash_contact_name("Cedar Storage"), "CEDARSTORAGE");
        assert_eq!(
            squash_contact_name("Northwind Salvage / CopperWorks"),
            "NORTHWINDSALVAGECOPPERWORKS"
        );
        assert_eq!(squash_contact_name("Copper Works"), "COPPERWORKS");
        assert_eq!(squash_contact_name("50%"), "50");

        let q = squash_contact_name("Copper Works");
        assert!(matches_fuzzy_query("Northwind Salvage / CopperWorks", &q));
        assert!(!matches_fuzzy_query("Cedar Storage", &q));
        assert!(!matches_fuzzy_query("Northwind Salvage", &squash_contact_name("AAA")));
    }

    #[test]
    fn duplicate_groups_match_exact_and_containment_thresholds() {
        let id = |n: u128| Uuid::from_u128(n);
        let candidates = vec![
            DuplicateCandidate {
                id: id(1),
                name: "Northwind Salvage",
            },
            DuplicateCandidate {
                id: id(2),
                name: "Northwind Salvage / CopperWorks",
            },
            DuplicateCandidate { id: id(3), name: "AB" },
            DuplicateCandidate { id: id(4), name: "A-B" },
            DuplicateCandidate {
                id: id(5),
                name: "Acme",
            },
            DuplicateCandidate {
                id: id(6),
                name: "Acme Optical",
            },
            DuplicateCandidate {
                id: id(7),
                name: "Cedar Storage",
            },
            DuplicateCandidate {
                id: id(8),
                name: "Cedar-Storage",
            },
        ];
        let groups = find_duplicate_groups(&candidates);
        assert_eq!(groups, vec![vec![id(7), id(8)], vec![id(1), id(2)]]);
    }

    #[test]
    fn duplicate_groups_allow_exact_member_to_pair_with_unseen_containment_candidate() {
        let id = |n: u128| Uuid::from_u128(n);
        let candidates = vec![
            DuplicateCandidate {
                id: id(1),
                name: "Cedar Storage",
            },
            DuplicateCandidate {
                id: id(2),
                name: "Cedar-Storage",
            },
            DuplicateCandidate {
                id: id(3),
                name: "Cedar Storage West",
            },
        ];
        let groups = find_duplicate_groups(&candidates);
        assert_eq!(groups, vec![vec![id(1), id(2)], vec![id(1), id(3)], vec![id(2), id(3)]]);
    }

    #[test]
    fn plan_merge_fills_fills_blanks_and_preserves_existing_values() {
        let acct1 = Uuid::from_u128(10);
        let acct2 = Uuid::from_u128(20);
        let survivor = MergeProfile {
            email: Some("keep@example.test".into()),
            phone: None,
            tax_id: None,
            default_expense_account_id: None,
            billing_address: json!({}),
            is_1099_eligible: false,
        };
        let merged = MergeProfile {
            email: Some("discard@example.test".into()),
            phone: Some("555-0100".into()),
            tax_id: Some("12-3456789".into()),
            default_expense_account_id: Some(acct2),
            billing_address: json!({ "city": "Portland" }),
            is_1099_eligible: true,
        };

        let plan = plan_merge_fills(&survivor, &merged);
        assert_eq!(
            plan.fills,
            vec![
                "phone",
                "tax_id",
                "default_expense_account_id",
                "billing_address",
                "is_1099_eligible"
            ]
        );
        assert_eq!(plan.merged_profile.email.as_deref(), Some("keep@example.test"));
        assert_eq!(plan.merged_profile.phone.as_deref(), Some("555-0100"));
        assert_eq!(plan.merged_profile.tax_id.as_deref(), Some("12-3456789"));
        assert_eq!(plan.merged_profile.default_expense_account_id, Some(acct2));
        assert_eq!(plan.merged_profile.billing_address, json!({ "city": "Portland" }));
        assert!(plan.merged_profile.is_1099_eligible);

        // When survivor already has values, nothing is overwritten.
        let full_survivor = MergeProfile {
            email: Some("keep@example.test".into()),
            phone: Some("555-9999".into()),
            tax_id: Some("99-9999999".into()),
            default_expense_account_id: Some(acct1),
            billing_address: json!({ "city": "Seattle" }),
            is_1099_eligible: true,
        };
        let noop = plan_merge_fills(&full_survivor, &merged);
        assert!(noop.fills.is_empty());
        assert_eq!(noop.merged_profile, full_survivor);

        assert!(is_externally_sourced(Some("sync_erp"), None));
        assert!(is_externally_sourced(None, Some("ext-1")));
        assert!(is_externally_sourced(Some("sync_erp"), Some("ext-1")));
        assert!(!is_externally_sourced(None, None));
        assert!(!is_externally_sourced(Some("   "), Some("")));
    }
}
