//! Pure rules for per-vendor AP ownership (`visibooks` vs `payvy`), Payvy
//! inbound email address validation, explicit recording context, and AP
//! ownership / Payvy-posted bill guards.
//!
//! No I/O, no clock, no database.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::account::ParseEnumError;
use crate::contact::ContactType;
use crate::payvy::EXTERNAL_SOURCE_PAYVY;

pub const MAX_INBOUND_DOMAIN_LEN: usize = 253;
pub const MAX_INBOUND_LOCAL_LEN: usize = 64;
pub const MAX_INBOUND_ADDRESS_LEN: usize = 254;

/// Which system owns the AP workflow for a vendor contact.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApOwner {
    #[default]
    Visibooks,
    Payvy,
}

impl ApOwner {
    pub const fn as_str(self) -> &'static str {
        match self {
            ApOwner::Visibooks => "visibooks",
            ApOwner::Payvy => "payvy",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "visibooks" => ApOwner::Visibooks,
            "payvy" => ApOwner::Payvy,
            _ => return None,
        })
    }

    pub const fn is_visibooks(self) -> bool {
        matches!(self, ApOwner::Visibooks)
    }

    pub const fn is_payvy(self) -> bool {
        matches!(self, ApOwner::Payvy)
    }
}

impl fmt::Display for ApOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApOwner {
    type Err = ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseEnumError {
            kind: "ap_owner",
            value: s.to_owned(),
        })
    }
}

/// Explicit recording context derived from the command being executed.
///
/// Never ambient or thread-local state: callers derive this from the
/// authenticated command name and pass it explicitly into the shared guard.
/// Only the Payvy ledger recording commands (`payvy.post_bill` and
/// `payvy.post_vendor_payment`) carry [`RecordingContext::PayvyLedger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingContext {
    /// Normal VisiBooks command (UI, REST, MCP, agent, or system).
    Standard,
    /// Authenticated Payvy ledger recording command (`payvy.post_bill` or
    /// `payvy.post_vendor_payment`). Permits bookkeeping, never destructive
    /// contact mutations or external payment dispatch.
    PayvyLedger,
}

impl RecordingContext {
    pub fn for_command(command_name: &str) -> Self {
        match command_name {
            "payvy.post_bill" | "payvy.post_vendor_payment" => RecordingContext::PayvyLedger,
            _ => RecordingContext::Standard,
        }
    }

    pub const fn is_payvy_ledger(self) -> bool {
        matches!(self, RecordingContext::PayvyLedger)
    }
}

/// Guarded mutation category evaluated by the shared AP ownership guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardAction {
    /// Creating a bill, moving a draft bill to/from a vendor, or posting a bill.
    /// Requires the vendor(s) to be VisiBooks-owned outside `PayvyLedger`.
    BillWrite,
    /// Settling or reducing the balance of a bill (vendor payment application,
    /// debit note application, vendor credit draw-down, etc.). Refuses any bill
    /// with `external_source == "payvy"` outside `PayvyLedger`.
    BillSettle,
    /// Merging or deleting a vendor contact, or changing a Payvy-owned vendor's
    /// `contact_type` to `customer`. Never bypassed by `PayvyLedger`.
    ContactDestructive,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApOwnershipError {
    #[error("Only the company owner or a direct workspace admin may change AP ownership")]
    AdminRequired,
    #[error("AP ownership requires a vendor contact")]
    VendorRequired,
    #[error("Payvy inbound domain is not configured on this server")]
    InboundDomainNotConfigured,
    #[error("Use a single email address on the configured Payvy inbound domain")]
    InvalidInboundAddress,
    #[error("Configure the company's Payvy inbound address first")]
    InboundAddressRequired,
    #[error("Resolve pending vendor payments before switching AP ownership")]
    PendingVendorPayments,
    #[error("Pay or void open Payvy bills before switching AP ownership")]
    OpenPayvyBills,
    #[error("Reconcile uncleared Payvy payments before switching AP ownership")]
    UnclearedPayvyPayments,
    #[error("AP is managed by Payvy for this vendor")]
    VendorManagedByPayvy,
    #[error("Payvy posted this bill; it is paid through Payvy")]
    PayvyPostedBill,
    #[error("Switch AP ownership before merging or deleting this vendor")]
    ContactProtectedByPayvy,
}

impl ApOwnershipError {
    pub const fn code(&self) -> &'static str {
        match self {
            ApOwnershipError::AdminRequired => "ap_ownership_admin_required",
            ApOwnershipError::VendorRequired => "ap_ownership_requires_vendor",
            ApOwnershipError::InboundDomainNotConfigured => "payvy_inbound_domain_not_configured",
            ApOwnershipError::InvalidInboundAddress => "invalid_payvy_inbound_address",
            ApOwnershipError::InboundAddressRequired => "payvy_inbound_address_required",
            ApOwnershipError::PendingVendorPayments => "pending_vendor_payments",
            ApOwnershipError::OpenPayvyBills => "open_payvy_bills",
            ApOwnershipError::UnclearedPayvyPayments => "uncleared_payvy_payments",
            ApOwnershipError::VendorManagedByPayvy => "ap_owner_payvy",
            ApOwnershipError::PayvyPostedBill => "payvy_posted_bill",
            ApOwnershipError::ContactProtectedByPayvy => "ap_owner_payvy",
        }
    }
}

fn is_valid_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'.' | b'!'
                | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'/'
                | b'='
                | b'?'
                | b'^'
                | b'_'
                | b'`'
                | b'{'
                | b'|'
                | b'}'
                | b'~'
                | b'-'
        )
}

fn is_valid_domain_label(label: &str) -> bool {
    if label.is_empty() || label.len() > 63 {
        return false;
    }
    let bytes = label.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

/// Validates and canonicalizes a configured Payvy inbound domain
/// (e.g. `"in.payvy.example"`). Must have at least two valid DNS labels.
pub fn validate_inbound_domain(raw: &str) -> Result<String, ApOwnershipError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_INBOUND_DOMAIN_LEN {
        return Err(ApOwnershipError::InboundDomainNotConfigured);
    }
    let lower = trimmed.to_ascii_lowercase();
    let labels: Vec<&str> = lower.split('.').collect();
    if labels.len() < 2 || !labels.iter().all(|l| is_valid_domain_label(l)) {
        return Err(ApOwnershipError::InboundDomainNotConfigured);
    }
    Ok(lower)
}

/// Validates a single Payvy inbound email address against the server's
/// configured Payvy inbound domain. Refuses when the domain is unset.
pub fn validate_inbound_address(raw: &str, configured_domain: Option<&str>) -> Result<String, ApOwnershipError> {
    let Some(domain_raw) = configured_domain.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(ApOwnershipError::InboundDomainNotConfigured);
    };
    let domain = validate_inbound_domain(domain_raw)?;

    if raw.is_empty() || raw.len() > MAX_INBOUND_ADDRESS_LEN {
        return Err(ApOwnershipError::InvalidInboundAddress);
    }
    let Some((local, host)) = raw.split_once('@') else {
        return Err(ApOwnershipError::InvalidInboundAddress);
    };
    if local.is_empty()
        || local.len() > MAX_INBOUND_LOCAL_LEN
        || !local.bytes().all(is_valid_local_byte)
        || host.contains('@')
        || !host.eq_ignore_ascii_case(&domain)
    {
        return Err(ApOwnershipError::InvalidInboundAddress);
    }

    Ok(format!("{local}@{domain}"))
}

/// Basic single-address validation used during Rails import (where the runtime
/// Payvy inbound domain is not configured). Trims whitespace, maps blank to
/// `Ok(None)`, and verifies valid `local@domain` shape without spaces or
/// multiple addresses.
pub fn validate_imported_inbound_address(raw: Option<&str>) -> Result<Option<String>, ApOwnershipError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.len() > MAX_INBOUND_ADDRESS_LEN {
        return Err(ApOwnershipError::InvalidInboundAddress);
    }
    let Some((local, host)) = trimmed.split_once('@') else {
        return Err(ApOwnershipError::InvalidInboundAddress);
    };
    if local.is_empty()
        || local.len() > MAX_INBOUND_LOCAL_LEN
        || !local.bytes().all(is_valid_local_byte)
        || host.contains('@')
    {
        return Err(ApOwnershipError::InvalidInboundAddress);
    }
    let domain = validate_inbound_domain(host).map_err(|_| ApOwnershipError::InvalidInboundAddress)?;
    Ok(Some(format!("{local}@{domain}")))
}

/// Returns true iff `external_source` marks a Payvy-posted bill.
pub fn is_payvy_bill(external_source: Option<&str>) -> bool {
    external_source == Some(EXTERNAL_SOURCE_PAYVY)
}

/// Pure vendor AP-ownership guard evaluated on a locked contact row.
pub fn check_vendor_owned_for_action(
    ap_owner: ApOwner,
    action: GuardAction,
    recording: RecordingContext,
) -> Result<(), ApOwnershipError> {
    if !ap_owner.is_payvy() {
        return Ok(());
    }
    match action {
        GuardAction::BillWrite if recording.is_payvy_ledger() => Ok(()),
        GuardAction::BillWrite => Err(ApOwnershipError::VendorManagedByPayvy),
        GuardAction::ContactDestructive => Err(ApOwnershipError::ContactProtectedByPayvy),
        GuardAction::BillSettle => Ok(()),
    }
}

/// Pure Payvy-posted bill guard evaluated on a locked bill row.
///
/// A bill with `external_source == "payvy"` can be settled only inside the
/// Payvy ledger recording context, regardless of the vendor's current
/// `ap_owner`.
pub fn check_bill_settlement(
    bill_external_source: Option<&str>,
    recording: RecordingContext,
) -> Result<(), ApOwnershipError> {
    if is_payvy_bill(bill_external_source) && !recording.is_payvy_ledger() {
        return Err(ApOwnershipError::PayvyPostedBill);
    }
    Ok(())
}

/// Snapshot of locked database state checked before switching `ap_owner`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchPreconditions<'a> {
    pub contact_type: ContactType,
    pub current_owner: ApOwner,
    pub target_owner: ApOwner,
    pub configured_inbound_domain: Option<&'a str>,
    pub existing_inbound_address: Option<&'a str>,
    pub requested_inbound_address: Option<&'a str>,
    pub has_pending_vendor_payments: bool,
    pub has_open_payvy_bills: bool,
    pub has_uncleared_payvy_payments: bool,
}

/// Validated outcome of checking AP ownership switch preconditions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchDecision {
    pub effective_inbound_address: Option<String>,
    pub inbound_address_changed: bool,
    pub owner_changed: bool,
}

/// Evaluates all pure rules for `contact.set_ap_ownership` against locked
/// contact/settings state and live precondition flags.
pub fn evaluate_switch(input: &SwitchPreconditions<'_>) -> Result<SwitchDecision, ApOwnershipError> {
    if !input.contact_type.is_vendor() {
        return Err(ApOwnershipError::VendorRequired);
    }

    let mut effective_inbound = input.existing_inbound_address.map(str::to_owned);
    let mut inbound_changed = false;

    if let Some(raw_addr) = input.requested_inbound_address {
        let validated = validate_inbound_address(raw_addr, input.configured_inbound_domain)?;
        if effective_inbound.as_deref() != Some(validated.as_str()) {
            effective_inbound = Some(validated);
            inbound_changed = true;
        }
    }

    if input.target_owner == ApOwner::Payvy {
        if input
            .configured_inbound_domain
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            return Err(ApOwnershipError::InboundDomainNotConfigured);
        }
        let Some(ref addr) = effective_inbound else {
            return Err(ApOwnershipError::InboundAddressRequired);
        };
        // Ensure a previously stored address still matches the server's
        // configured Payvy inbound domain.
        let canonical = validate_inbound_address(addr, input.configured_inbound_domain)?;
        if effective_inbound.as_deref() != Some(canonical.as_str()) {
            effective_inbound = Some(canonical);
            inbound_changed = true;
        }
        if input.has_pending_vendor_payments {
            return Err(ApOwnershipError::PendingVendorPayments);
        }
    }

    if input.current_owner == ApOwner::Payvy && input.target_owner == ApOwner::Visibooks {
        if input.has_open_payvy_bills {
            return Err(ApOwnershipError::OpenPayvyBills);
        }
        if input.has_uncleared_payvy_payments {
            return Err(ApOwnershipError::UnclearedPayvyPayments);
        }
    }

    Ok(SwitchDecision {
        effective_inbound_address: effective_inbound,
        inbound_address_changed: inbound_changed,
        owner_changed: input.current_owner != input.target_owner,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn ap_owner_round_trips_and_defaults_to_visibooks() {
        assert_eq!(ApOwner::default(), ApOwner::Visibooks);
        assert!(ApOwner::Visibooks.is_visibooks());
        assert!(!ApOwner::Visibooks.is_payvy());
        assert!(ApOwner::Payvy.is_payvy());
        assert!(!ApOwner::Payvy.is_visibooks());

        for (owner, s) in [(ApOwner::Visibooks, "visibooks"), (ApOwner::Payvy, "payvy")] {
            assert_eq!(owner.as_str(), s);
            assert_eq!(ApOwner::parse(s), Some(owner));
            assert_eq!(s.parse::<ApOwner>().unwrap(), owner);
            assert_eq!(owner.to_string(), s);
        }
        assert_eq!(ApOwner::parse("other"), None);
        assert!("other".parse::<ApOwner>().is_err());
    }

    #[test]
    fn recording_context_only_activates_for_payvy_recording_commands() {
        assert_eq!(
            RecordingContext::for_command("payvy.post_bill"),
            RecordingContext::PayvyLedger
        );
        assert_eq!(
            RecordingContext::for_command("payvy.post_vendor_payment"),
            RecordingContext::PayvyLedger
        );
        for cmd in [
            "bill.create",
            "bill.update",
            "bill.post",
            "bill.bulk_post",
            "vendor_payment.apply",
            "vendor_credit.draw_down",
            "debit_note.apply",
            "contact.merge",
            "contact.delete",
            "payvy.void_bill",
            "payvy.list_contacts",
        ] {
            assert_eq!(
                RecordingContext::for_command(cmd),
                RecordingContext::Standard,
                "{cmd} must run in Standard context"
            );
        }
    }

    #[test]
    fn inbound_address_validates_against_configured_domain() {
        // Unset domain always refuses.
        assert_eq!(
            validate_inbound_address("acme@in.payvy.example", None),
            Err(ApOwnershipError::InboundDomainNotConfigured)
        );
        assert_eq!(
            validate_inbound_address("acme@in.payvy.example", Some("   ")),
            Err(ApOwnershipError::InboundDomainNotConfigured)
        );

        // Valid single address on configured domain.
        assert_eq!(
            validate_inbound_address("northwind+ap@in.payvy.example", Some("in.payvy.example")),
            Ok("northwind+ap@in.payvy.example".to_owned())
        );
        assert_eq!(
            validate_inbound_address("Northwind@IN.PAYVY.EXAMPLE", Some("in.payvy.example")),
            Ok("Northwind@in.payvy.example".to_owned())
        );

        // Wrong domain, subdomains, multiple addresses, display names, whitespace rejected.
        for bad in [
            "",
            "bad@evil.example",
            "bad@sub.in.payvy.example",
            "a@in.payvy.example, b@in.payvy.example",
            "Name <a@in.payvy.example>",
            " a@in.payvy.example",
            "a@in.payvy.example ",
            "@in.payvy.example",
            "a@@in.payvy.example",
            "a\nb@in.payvy.example",
        ] {
            assert_eq!(
                validate_inbound_address(bad, Some("in.payvy.example")),
                Err(ApOwnershipError::InvalidInboundAddress),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn guards_enforce_recording_context_and_bill_source() {
        // Payvy-owned vendor blocks BillWrite in Standard, allows in PayvyLedger.
        assert_eq!(
            check_vendor_owned_for_action(ApOwner::Payvy, GuardAction::BillWrite, RecordingContext::Standard),
            Err(ApOwnershipError::VendorManagedByPayvy)
        );
        assert_eq!(
            check_vendor_owned_for_action(ApOwner::Payvy, GuardAction::BillWrite, RecordingContext::PayvyLedger),
            Ok(())
        );
        // Destructive contact actions are NEVER bypassed by recording context.
        assert_eq!(
            check_vendor_owned_for_action(
                ApOwner::Payvy,
                GuardAction::ContactDestructive,
                RecordingContext::Standard
            ),
            Err(ApOwnershipError::ContactProtectedByPayvy)
        );
        assert_eq!(
            check_vendor_owned_for_action(
                ApOwner::Payvy,
                GuardAction::ContactDestructive,
                RecordingContext::PayvyLedger
            ),
            Err(ApOwnershipError::ContactProtectedByPayvy)
        );
        // VisiBooks-owned vendor allows all actions.
        for action in [
            GuardAction::BillWrite,
            GuardAction::BillSettle,
            GuardAction::ContactDestructive,
        ] {
            assert_eq!(
                check_vendor_owned_for_action(ApOwner::Visibooks, action, RecordingContext::Standard),
                Ok(())
            );
        }

        // Payvy-posted bill blocks settlement in Standard, allows in PayvyLedger.
        assert_eq!(
            check_bill_settlement(Some("payvy"), RecordingContext::Standard),
            Err(ApOwnershipError::PayvyPostedBill)
        );
        assert_eq!(
            check_bill_settlement(Some("payvy"), RecordingContext::PayvyLedger),
            Ok(())
        );
        assert_eq!(check_bill_settlement(None, RecordingContext::Standard), Ok(()));
        assert_eq!(
            check_bill_settlement(Some("manual"), RecordingContext::Standard),
            Ok(())
        );
    }

    #[test]
    fn switch_preconditions_match_activation_and_rollback_rules() {
        let base = SwitchPreconditions {
            contact_type: ContactType::Vendor,
            current_owner: ApOwner::Visibooks,
            target_owner: ApOwner::Payvy,
            configured_inbound_domain: Some("in.payvy.example"),
            existing_inbound_address: None,
            requested_inbound_address: Some("northwind@in.payvy.example"),
            has_pending_vendor_payments: false,
            has_open_payvy_bills: false,
            has_uncleared_payvy_payments: false,
        };

        // Customer refused.
        assert_eq!(
            evaluate_switch(&SwitchPreconditions {
                contact_type: ContactType::Customer,
                ..base.clone()
            }),
            Err(ApOwnershipError::VendorRequired)
        );

        // Missing inbound domain refused on activation.
        assert_eq!(
            evaluate_switch(&SwitchPreconditions {
                configured_inbound_domain: None,
                ..base.clone()
            }),
            Err(ApOwnershipError::InboundDomainNotConfigured)
        );

        // Missing inbound address refused on activation.
        assert_eq!(
            evaluate_switch(&SwitchPreconditions {
                requested_inbound_address: None,
                ..base.clone()
            }),
            Err(ApOwnershipError::InboundAddressRequired)
        );

        // Pending vendor payments block activation.
        assert_eq!(
            evaluate_switch(&SwitchPreconditions {
                has_pending_vendor_payments: true,
                ..base.clone()
            }),
            Err(ApOwnershipError::PendingVendorPayments)
        );

        // Clean activation succeeds.
        let ok = evaluate_switch(&base).unwrap();
        assert!(ok.owner_changed);
        assert!(ok.inbound_address_changed);
        assert_eq!(
            ok.effective_inbound_address.as_deref(),
            Some("northwind@in.payvy.example")
        );

        // Rollback blocked by open Payvy bills or uncleared Payvy payments.
        let rollback = SwitchPreconditions {
            current_owner: ApOwner::Payvy,
            target_owner: ApOwner::Visibooks,
            configured_inbound_domain: None, // Rollback works even if domain isn't set!
            existing_inbound_address: Some("northwind@in.payvy.example"),
            requested_inbound_address: None,
            ..base.clone()
        };
        assert_eq!(
            evaluate_switch(&SwitchPreconditions {
                has_open_payvy_bills: true,
                ..rollback.clone()
            }),
            Err(ApOwnershipError::OpenPayvyBills)
        );
        assert_eq!(
            evaluate_switch(&SwitchPreconditions {
                has_uncleared_payvy_payments: true,
                ..rollback.clone()
            }),
            Err(ApOwnershipError::UnclearedPayvyPayments)
        );
        let rolled = evaluate_switch(&rollback).unwrap();
        assert!(rolled.owner_changed);
        assert!(!rolled.inbound_address_changed);
    }

    proptest! {
        #[test]
        fn valid_inbound_addresses_always_end_with_configured_domain(
            local in "[a-zA-Z0-9._+-]{1,32}",
            domain_a in "[a-z]{2,10}",
            domain_b in "[a-z]{2,8}",
        ) {
            let domain = format!("{domain_a}.{domain_b}");
            let raw = format!("{local}@{domain}");
            let validated = validate_inbound_address(&raw, Some(&domain)).unwrap();
            let suffix = format!("@{domain}");
            prop_assert!(validated.ends_with(&suffix));
            prop_assert_eq!(validate_inbound_address(&validated, Some(&domain)).unwrap(), validated);
        }

        #[test]
        fn payvy_bill_settlement_never_succeeds_outside_payvy_recording_context(
            cmd in "[a-z_]{1,16}\\.[a-z_]{1,24}"
        ) {
            let ctx = RecordingContext::for_command(&cmd);
            let res = check_bill_settlement(Some("payvy"), ctx);
            if cmd == "payvy.post_bill" || cmd == "payvy.post_vendor_payment" {
                prop_assert!(res.is_ok());
            } else {
                prop_assert_eq!(res, Err(ApOwnershipError::PayvyPostedBill));
            }
        }
    }
}
