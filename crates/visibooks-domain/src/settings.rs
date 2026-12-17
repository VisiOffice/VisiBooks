//! Company-wide settings rules, protocol capabilities and receipt inbox address formatting.

use serde::{Deserialize, Serialize};

/// Default domain used when building receipt inbox addresses.
pub const DEFAULT_INBOX_DOMAIN: &str = "inbox.visibooks.app";

/// Local-part prefix for receipt inbox addresses (`receipts+<token>@<domain>`).
pub const INBOX_LOCAL_PREFIX: &str = "receipts";

/// Default date window (inclusive, in calendar days) for transfer matching between feeds.
pub const DEFAULT_TRANSFER_MATCH_WINDOW_DAYS: i32 = 3;

/// Maximum configurable date window (in calendar days) for transfer matching between feeds.
pub const MAX_TRANSFER_MATCH_WINDOW_DAYS: i32 = 365;

/// Validates `company_settings.transfer_match_window_days`.
pub fn validate_transfer_match_window_days(days: i32) -> Result<i32, String> {
    if (0..=MAX_TRANSFER_MATCH_WINDOW_DAYS).contains(&days) {
        Ok(days)
    } else {
        Err(format!(
            "transfer_match_window_days must be between 0 and {MAX_TRANSFER_MATCH_WINDOW_DAYS} (got {days})"
        ))
    }
}

/// Accounting basis used by reports when no explicit basis is passed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountingBasis {
    #[default]
    Accrual,
    Cash,
}

impl AccountingBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountingBasis::Accrual => "accrual",
            AccountingBasis::Cash => "cash",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "accrual" => Some(AccountingBasis::Accrual),
            "cash" => Some(AccountingBasis::Cash),
            _ => None,
        }
    }
}

/// Protocol capability flags advertised by `capabilities.get`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub linked_adjustment_drafts: bool,
    pub conditional_journal_edits: bool,
}

/// Capabilities implemented by this version of the server.
pub fn current_capabilities() -> Capabilities {
    Capabilities {
        linked_adjustment_drafts: true,
        conditional_journal_edits: true,
    }
}

/// Formats a company's receipt inbox email address as `receipts+<token>@<domain>`.
pub fn format_inbox_address(token: &str, domain: &str) -> String {
    format!("{INBOX_LOCAL_PREFIX}+{token}@{}", domain.trim())
}

/// Extracts the raw inbox token from an email address of the form
/// `receipts+<token>@<domain>`.
///
/// The `receipts` prefix and domain are matched ASCII case-insensitively; the
/// token itself is returned verbatim.
pub fn parse_inbox_token<'a>(address: &'a str, expected_domain: Option<&str>) -> Option<&'a str> {
    let trimmed = address.trim();
    let (local, domain) = trimmed.split_once('@')?;
    if domain.is_empty() || domain.contains('@') {
        return None;
    }
    if let Some(expected) = expected_domain
        && !domain.eq_ignore_ascii_case(expected.trim())
    {
        return None;
    }
    let (prefix, token) = local.split_once('+')?;
    if !prefix.eq_ignore_ascii_case(INBOX_LOCAL_PREFIX) || token.is_empty() {
        return None;
    }
    Some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn accounting_basis_defaults_to_accrual_and_parses() {
        assert_eq!(AccountingBasis::default(), AccountingBasis::Accrual);
        assert_eq!(AccountingBasis::Accrual.as_str(), "accrual");
        assert_eq!(AccountingBasis::Cash.as_str(), "cash");

        assert_eq!(AccountingBasis::parse("accrual"), Some(AccountingBasis::Accrual));
        assert_eq!(AccountingBasis::parse("  CASH "), Some(AccountingBasis::Cash));
        assert_eq!(AccountingBasis::parse("modified_cash"), None);
        assert_eq!(AccountingBasis::parse(""), None);
    }

    #[test]
    fn current_capabilities_advertise_implemented_features() {
        assert_eq!(
            current_capabilities(),
            Capabilities {
                linked_adjustment_drafts: true,
                conditional_journal_edits: true,
            }
        );
    }

    #[test]
    fn inbox_address_format_and_parse() {
        let addr = format_inbox_address("abc123", DEFAULT_INBOX_DOMAIN);
        assert_eq!(addr, "receipts+abc123@inbox.visibooks.app");
        assert_eq!(parse_inbox_token(&addr, Some(DEFAULT_INBOX_DOMAIN)), Some("abc123"));
        assert_eq!(
            parse_inbox_token("RECEIPTS+abc123@INBOX.VISIBOOKS.APP", Some(DEFAULT_INBOX_DOMAIN)),
            Some("abc123")
        );
        assert_eq!(parse_inbox_token(&addr, Some("other.example.test")), None);
        assert_eq!(parse_inbox_token(&addr, None), Some("abc123"));

        // Old `bills+` prefix is not accepted.
        assert_eq!(
            parse_inbox_token("bills+abc123@inbox.visibooks.app", Some(DEFAULT_INBOX_DOMAIN)),
            None
        );
        assert_eq!(
            parse_inbox_token("receipts+@inbox.visibooks.app", Some(DEFAULT_INBOX_DOMAIN)),
            None
        );
        assert_eq!(
            parse_inbox_token("receipts@inbox.visibooks.app", Some(DEFAULT_INBOX_DOMAIN)),
            None
        );
    }

    proptest! {
        #[test]
        fn basis_round_trips(basis in prop_oneof![Just(AccountingBasis::Accrual), Just(AccountingBasis::Cash)]) {
            prop_assert_eq!(AccountingBasis::parse(basis.as_str()), Some(basis));
        }

        #[test]
        fn inbox_address_round_trips(
            token in "[a-f0-9]{16,64}",
            domain in "[a-z]{2,12}\\.[a-z]{2,8}"
        ) {
            let address = format_inbox_address(&token, &domain);
            prop_assert_eq!(parse_inbox_token(&address, Some(&domain)), Some(token.as_str()));
            prop_assert_eq!(parse_inbox_token(&address, None), Some(token.as_str()));
        }
    }
}
