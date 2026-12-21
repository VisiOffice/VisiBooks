//! Pure vendor contact resolution (issue #98).
//!
//! Resolves an invoice/document vendor name (and optional sending address) to a
//! single vendor contact in the exact precedence order used by the Rails inbox
//! (`Books::VendorContactResolver` + `Books::SenderContactResolver`):
//!
//! 1. Explicit merchant mapping (`normalized_merchant_name` via
//!    [`crate::merchant_mapping::normalize`]) — a human decision outranks any guess.
//! 2. Literal case-insensitive substring match against vendor contact names.
//! 3. Sending email address (unique active vendor contact whose `email` or
//!    learned `sender_addresses` matches the normalized `email_from`, provided
//!    the address is not a known multi-vendor forwarder) — outranks fuzzy
//!    containment.
//! 4. Normalized, squashed containment in either direction (minimum 4
//!    alphanumeric characters on both sides), longest contact name wins.
//!
//! No I/O, no clock, no database.

use std::collections::HashSet;

use uuid::Uuid;

use crate::contact::{self, ContactType};
use crate::merchant_mapping;

/// Minimum squashed token length for fuzzy containment matching. Shorter tokens
/// match too broadly and carry no signal.
pub const MIN_TOKEN: usize = 4;

/// Maximum near-miss candidates returned when name resolution fails.
pub const MAX_NEAR_MISS_CANDIDATES: usize = 10;

/// Minimal contact projection required for pure vendor resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorCandidate {
    pub id: Uuid,
    pub name: String,
    pub contact_type: ContactType,
    pub email: Option<String>,
    /// Learned inbound sender addresses (populated from inbox/Payvy metadata
    /// when available; see `SEAM(#101)`).
    pub sender_addresses: Vec<String>,
    pub archived: bool,
}

/// Explicit human-curated mapping from a normalized merchant name to a contact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitVendorMapping {
    pub normalized_merchant_name: String,
    pub contact_id: Uuid,
}

/// Which resolution tier matched a vendor contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorMatchKind {
    ExplicitMapping,
    LiteralName,
    SenderAddress,
    NormalizedContainment,
}

/// Outcome of resolving a vendor name / sender address to one contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedVendor {
    pub contact_id: Uuid,
    pub match_kind: VendorMatchKind,
}

/// Normalizes an email `From` header or bare email address to a lowercased
/// `local@domain` address, matching Rails `Books::SenderContactResolver.normalize`.
///
/// Extracts the first email address from RFC-style headers such as
/// `"Sam Rivera <Billing@SmallBins.example>"` or bare addresses like
/// `"orders@vendor.example"`. Returns `None` when blank or when no valid email
/// address is present.
pub fn normalize_sender_address(raw: &str) -> Option<String> {
    if raw.chars().all(char::is_whitespace) {
        return None;
    }

    // Prefer an explicit angle-bracketed address when present, matching
    // `Mail::AddressList.new(value).addresses.first`.
    let mut rest = raw;
    while let Some(open) = rest.find('<') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            break;
        };
        let inside = after_open[..close].trim();
        if let Some(addr) = extract_first_email(inside) {
            return Some(addr);
        }
        rest = &after_open[close + 1..];
    }

    extract_first_email(raw)
}

fn is_local_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_domain_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

/// Extracts the first substring matching `/[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/i`
/// and lowercases it.
fn extract_first_email(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let mut left = i;
            while left > 0 && is_local_char(bytes[left - 1]) {
                left -= 1;
            }
            let mut right = i + 1;
            while right < bytes.len() && is_domain_char(bytes[right]) {
                right += 1;
            }
            // Strip any trailing dots (e.g. sentence punctuation after an email).
            while right > i + 1 && bytes[right - 1] == b'.' {
                right -= 1;
            }
            let local = &s[left..i];
            let domain = &s[i + 1..right];
            if !local.is_empty()
                && let Some((domain_body, tld)) = domain.rsplit_once('.')
                && !domain_body.is_empty()
                && tld.len() >= 2
                && tld.bytes().all(|b| b.is_ascii_alphabetic())
            {
                return Some(s[left..right].to_ascii_lowercase());
            }
        }
        i += 1;
    }
    None
}

/// Squashes a normalized name to uppercase alphanumeric characters only,
/// matching Rails `VendorContactResolver#squash`.
pub fn squash(s: &str) -> String {
    contact::squash_contact_name(s)
}

/// Resolves a sending address to a single active vendor (`vendor` or `both`)
/// contact, matching Rails `Books::SenderContactResolver`.
///
/// Returns `None` when:
/// - `email_from` has no valid email address,
/// - the address appears in `forwarder_addresses` (delivered bills for 2+ vendors),
/// - no active vendor contact carries that address on `email` or `sender_addresses`, or
/// - two or more active vendor contacts share the address (shared mailbox).
pub fn resolve_by_sender(
    email_from: &str,
    candidates: &[VendorCandidate],
    forwarder_addresses: &[String],
) -> Option<Uuid> {
    let addr = normalize_sender_address(email_from)?;

    let is_forwarder = forwarder_addresses
        .iter()
        .any(|f| normalize_sender_address(f).as_deref() == Some(addr.as_str()));
    if is_forwarder {
        return None;
    }

    let mut matched_id: Option<Uuid> = None;
    for c in candidates {
        if !c.contact_type.is_vendor() || c.archived {
            continue;
        }
        let matches_email = c
            .email
            .as_deref()
            .and_then(normalize_sender_address)
            .as_deref()
            == Some(addr.as_str());
        let matches_learned = c
            .sender_addresses
            .iter()
            .any(|s| normalize_sender_address(s).as_deref() == Some(addr.as_str()));
        if matches_email || matches_learned {
            match matched_id {
                None => matched_id = Some(c.id),
                Some(prev) if prev == c.id => {}
                // Shared across multiple vendors: refuse to guess.
                Some(_) => return None,
            }
        }
    }

    matched_id
}

/// Resolves a vendor name and/or sending address to a single contact using the
/// exact Rails precedence:
///
/// 1. Explicit merchant mapping (`merchant_mapping::normalize(vendor_name)`)
/// 2. Literal case-insensitive substring match against vendor contact names
/// 3. Sending email address (`resolve_by_sender`)
/// 4. Normalized, squashed containment (minimum [`MIN_TOKEN`] chars), longest
///    contact name wins
pub fn resolve_vendor(
    vendor_name: Option<&str>,
    email_from: Option<&str>,
    explicit_mappings: &[ExplicitVendorMapping],
    candidates: &[VendorCandidate],
    forwarder_addresses: &[String],
) -> Option<ResolvedVendor> {
    let trimmed_name = vendor_name.map(str::trim).filter(|s| !s.is_empty());

    let Some(raw_name) = trimmed_name else {
        let from = email_from?;
        let cid = resolve_by_sender(from, candidates, forwarder_addresses)?;
        return Some(ResolvedVendor {
            contact_id: cid,
            match_kind: VendorMatchKind::SenderAddress,
        });
    };

    let normalized = merchant_mapping::normalize(raw_name);

    // 1. Explicit mapping is a human decision and outranks any guess.
    if !normalized.is_empty() {
        let existing_ids: HashSet<Uuid> = candidates.iter().map(|c| c.id).collect();
        if let Some(mapping) = explicit_mappings
            .iter()
            .find(|m| m.normalized_merchant_name == normalized && existing_ids.contains(&m.contact_id))
        {
            return Some(ResolvedVendor {
                contact_id: mapping.contact_id,
                match_kind: VendorMatchKind::ExplicitMapping,
            });
        }
    }

    // 2. Literal case-insensitive substring match against vendor/both contacts.
    let needle_lower = raw_name.to_lowercase();
    let literal = candidates
        .iter()
        .filter(|c| c.contact_type.is_vendor())
        .filter(|c| c.name.to_lowercase().contains(&needle_lower))
        .min_by_key(|c| {
            let is_exact = c.name.to_lowercase() == needle_lower;
            (!is_exact, c.archived, c.id)
        });
    if let Some(found) = literal {
        return Some(ResolvedVendor {
            contact_id: found.id,
            match_kind: VendorMatchKind::LiteralName,
        });
    }

    // 3. The envelope (sender address) outranks the containment guess below.
    if let Some(from) = email_from
        && let Some(cid) = resolve_by_sender(from, candidates, forwarder_addresses)
    {
        return Some(ResolvedVendor {
            contact_id: cid,
            match_kind: VendorMatchKind::SenderAddress,
        });
    }

    // 4. Containment in either direction on normalized, squashed names
    // (stripped of punctuation, spacing, and business suffixes). Longest
    // contact name wins.
    let target = squash(&normalized);
    if target.chars().count() < MIN_TOKEN {
        return None;
    }

    let containment = candidates
        .iter()
        .filter(|c| c.contact_type.is_vendor())
        .filter(|c| {
            let name = squash(&merchant_mapping::normalize(&c.name));
            name.chars().count() >= MIN_TOKEN && (target.contains(&name) || name.contains(&target))
        })
        .max_by(|a, b| {
            a.name
                .chars()
                .count()
                .cmp(&b.name.chars().count())
                .then_with(|| (!a.archived).cmp(&(!b.archived)))
                .then_with(|| b.id.cmp(&a.id))
        });

    containment.map(|found| ResolvedVendor {
        contact_id: found.id,
        match_kind: VendorMatchKind::NormalizedContainment,
    })
}

/// Finds up to `limit` near-miss vendor contacts matching the first word of
/// `query` (case-insensitive substring), for `vendor_not_found` error hints.
pub fn near_miss_candidates<'a>(
    query: &str,
    candidates: &'a [VendorCandidate],
    limit: usize,
) -> Vec<(Uuid, &'a str)> {
    let Some(first_word) = query.split_whitespace().next() else {
        return Vec::new();
    };
    if first_word.is_empty() || limit == 0 {
        return Vec::new();
    }
    let needle = first_word.to_lowercase();
    let mut matches: Vec<&VendorCandidate> = candidates
        .iter()
        .filter(|c| c.contact_type.is_vendor())
        .filter(|c| c.name.to_lowercase().contains(&needle))
        .collect();
    matches.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    matches.truncate(limit);
    matches.into_iter().map(|c| (c.id, c.name.as_str())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn vendor(n: u128, name: &str) -> VendorCandidate {
        VendorCandidate {
            id: id(n),
            name: name.to_owned(),
            contact_type: ContactType::Vendor,
            email: None,
            sender_addresses: Vec::new(),
            archived: false,
        }
    }

    // ── Port of Rails `spec/services/books/vendor_contact_resolver_spec.rb` ──

    fn small_bins() -> VendorCandidate {
        VendorCandidate {
            id: id(1),
            name: "Small Bins".to_owned(),
            contact_type: ContactType::Vendor,
            email: None,
            sender_addresses: vec!["billing@smallbins.example".to_owned()],
            archived: false,
        }
    }

    #[test]
    fn resolves_by_name_without_an_address() {
        let candidates = vec![small_bins()];
        let res = resolve_vendor(Some("Small Bins"), None, &[], &candidates, &[]);
        assert_eq!(
            res,
            Some(ResolvedVendor {
                contact_id: id(1),
                match_kind: VendorMatchKind::LiteralName,
            })
        );
    }

    #[test]
    fn falls_back_to_sending_address_when_page_names_nobody() {
        let candidates = vec![small_bins()];
        let res = resolve_vendor(
            Some("Customer information not provided   L.A. Dumpster"),
            Some("billing@smallbins.example"),
            &[],
            &candidates,
            &[],
        );
        assert_eq!(
            res,
            Some(ResolvedVendor {
                contact_id: id(1),
                match_kind: VendorMatchKind::SenderAddress,
            })
        );
    }

    #[test]
    fn resolves_on_address_alone_when_name_is_blank() {
        let candidates = vec![small_bins()];
        assert_eq!(
            resolve_vendor(None, Some("billing@smallbins.example"), &[], &candidates, &[]),
            Some(ResolvedVendor {
                contact_id: id(1),
                match_kind: VendorMatchKind::SenderAddress,
            })
        );
        assert_eq!(
            resolve_vendor(Some("   "), Some("billing@smallbins.example"), &[], &candidates, &[]),
            Some(ResolvedVendor {
                contact_id: id(1),
                match_kind: VendorMatchKind::SenderAddress,
            })
        );
    }

    #[test]
    fn prefers_name_on_the_page_when_it_resolves() {
        let zippy = vendor(2, "Zippy Dumpster");
        let candidates = vec![small_bins(), zippy];
        let res = resolve_vendor(
            Some("Zippy Dumpster"),
            Some("billing@smallbins.example"),
            &[],
            &candidates,
            &[],
        );
        assert_eq!(
            res,
            Some(ResolvedVendor {
                contact_id: id(2),
                match_kind: VendorMatchKind::LiteralName,
            })
        );
    }

    #[test]
    fn lets_address_outrank_containment_guess() {
        // "DUMPSTER" is contained in the page's name and would otherwise win
        // via normalized containment, but the envelope address outranks it.
        let dumpster = vendor(3, "Dumpster");
        let candidates = vec![small_bins(), dumpster];
        let res = resolve_vendor(
            Some("L.A. Dumpster Co"),
            Some("billing@smallbins.example"),
            &[],
            &candidates,
            &[],
        );
        assert_eq!(
            res,
            Some(ResolvedVendor {
                contact_id: id(1),
                match_kind: VendorMatchKind::SenderAddress,
            })
        );
    }

    #[test]
    fn returns_none_when_neither_name_nor_address_is_known() {
        let candidates = vec![small_bins()];
        let res = resolve_vendor(
            Some("L.A. Dumpster"),
            Some("nobody@example.com"),
            &[],
            &candidates,
            &[],
        );
        assert_eq!(res, None);
    }

    // ── Precedence, containment, longest-match, and explicit mapping tests ──

    #[test]
    fn explicit_merchant_mapping_outranks_literal_and_sender_and_containment() {
        let alpha = vendor(10, "Alpha Hauling");
        let beta = vendor(20, "Beta Logistics");
        let candidates = vec![alpha, beta];
        let mappings = vec![ExplicitVendorMapping {
            normalized_merchant_name: merchant_mapping::normalize("Alpha Hauling, Inc."),
            contact_id: id(20),
        }];

        let res = resolve_vendor(Some("Alpha Hauling, Inc."), None, &mappings, &candidates, &[]);
        assert_eq!(
            res,
            Some(ResolvedVendor {
                contact_id: id(20),
                match_kind: VendorMatchKind::ExplicitMapping,
            })
        );
    }

    #[test]
    fn normalized_containment_matches_short_contact_to_legal_invoice_name_and_longest_wins() {
        // "Sunpac" reaches "Sun Pac Storage Containers, Inc." across spacing and suffixes.
        // Between "Sunp" (4 chars) and "Sunpac" (6 chars), longest name wins.
        let short = vendor(1, "Sunp");
        let specific = vendor(2, "Sunpac");
        let tiny = vendor(3, "Sun"); // < MIN_TOKEN (4), ignored
        let candidates = vec![short, specific, tiny];

        let res = resolve_vendor(
            Some("Sun Pac Storage Containers, Inc."),
            None,
            &[],
            &candidates,
            &[],
        );
        assert_eq!(
            res,
            Some(ResolvedVendor {
                contact_id: id(2),
                match_kind: VendorMatchKind::NormalizedContainment,
            })
        );
    }

    #[test]
    fn short_query_under_min_token_still_resolves_literally_but_never_via_containment() {
        let rws = vendor(1, "Rapid Waste Solutions (RWS)");
        let sun = vendor(2, "Sunpac");
        let candidates = vec![rws, sun];

        // "RWS" is 3 chars (< MIN_TOKEN), resolves via literal substring match.
        assert_eq!(
            resolve_vendor(Some("RWS"), None, &[], &candidates, &[]),
            Some(ResolvedVendor {
                contact_id: id(1),
                match_kind: VendorMatchKind::LiteralName,
            })
        );

        // "SUN" is 3 chars (< MIN_TOKEN); if literal doesn't match (e.g. "S.U.N"),
        // squashed target is "SUN" (len 3 < 4), so containment must not fire.
        assert_eq!(resolve_vendor(Some("S.U.N."), None, &[], &candidates, &[]), None);
    }

    #[test]
    fn customer_only_contacts_are_excluded_from_vendor_resolution() {
        let mut cust = vendor(1, "Acme Customer");
        cust.contact_type = ContactType::Customer;
        cust.email = Some("cust@example.com".to_owned());

        let mut dual = vendor(2, "Dual Partner");
        dual.contact_type = ContactType::Both;
        dual.email = Some("dual@example.com".to_owned());

        let candidates = vec![cust, dual];
        assert_eq!(
            resolve_vendor(Some("Acme Customer"), Some("cust@example.com"), &[], &candidates, &[]),
            None
        );
        assert_eq!(
            resolve_vendor(Some("Dual Partner"), None, &[], &candidates, &[]),
            Some(ResolvedVendor {
                contact_id: id(2),
                match_kind: VendorMatchKind::LiteralName,
            })
        );
        assert_eq!(
            resolve_vendor(None, Some("dual@example.com"), &[], &candidates, &[]),
            Some(ResolvedVendor {
                contact_id: id(2),
                match_kind: VendorMatchKind::SenderAddress,
            })
        );
    }

    // ── Port of Rails `spec/services/books/sender_contact_resolver_spec.rb` ──

    #[test]
    fn sender_resolution_handles_display_name_contact_email_shared_mailbox_archived_and_forwarder() {
        let mut bins = small_bins();
        bins.email = Some("orders@company.example".to_owned());

        let mut other = vendor(2, "Other Hauler");
        other.email = Some("shared@company.example".to_owned());

        let mut shared_dup = vendor(3, "Third Hauler");
        shared_dup.email = Some("shared@company.example".to_owned());

        let mut archived = vendor(4, "Archived Vendor");
        archived.email = Some("old@archived.example".to_owned());
        archived.archived = true;

        let candidates = vec![bins.clone(), other, shared_dup, archived];

        // Learned sender address with display name and mixed case.
        assert_eq!(
            resolve_by_sender("Sam Rivera <Billing@SmallBins.example>", &candidates, &[]),
            Some(id(1))
        );
        // Contact's own email.
        assert_eq!(resolve_by_sender("orders@company.example", &candidates, &[]), Some(id(1)));
        // Unknown address.
        assert_eq!(resolve_by_sender("nobody@example.com", &candidates, &[]), None);
        // Address on more than one vendor -> None (shared mailbox).
        assert_eq!(resolve_by_sender("shared@company.example", &candidates, &[]), None);
        // Archived vendor ignored by sender resolver.
        assert_eq!(resolve_by_sender("old@archived.example", &candidates, &[]), None);
        // Forwarder address rejected even when listed on a vendor.
        let forwarders = vec!["billing@smallbins.example".to_owned()];
        assert_eq!(
            resolve_by_sender("billing@smallbins.example", &candidates, &forwarders),
            None
        );
    }

    #[test]
    fn normalize_sender_address_extracts_and_lowercases() {
        assert_eq!(
            normalize_sender_address("Sam Rivera <Billing@SmallBins.Example>"),
            Some("billing@smallbins.example".to_owned())
        );
        assert_eq!(
            normalize_sender_address("orders@vendor.example"),
            Some("orders@vendor.example".to_owned())
        );
        assert_eq!(normalize_sender_address(""), None);
        assert_eq!(normalize_sender_address("   "), None);
        assert_eq!(normalize_sender_address("not an address"), None);
        assert_eq!(normalize_sender_address("user@localhost"), None);
    }

    #[test]
    fn near_miss_candidates_matches_first_word_case_insensitively() {
        let c1 = vendor(1, "Rapid Waste Solutions (RWS)");
        let c2 = vendor(2, "Rapid Freight Co");
        let c3 = vendor(3, "Porta Stor");
        let candidates = vec![c1, c2, c3];

        let near = near_miss_candidates("Rapid Delivery Services", &candidates, 10);
        assert_eq!(near, vec![(id(2), "Rapid Freight Co"), (id(1), "Rapid Waste Solutions (RWS)")]);

        assert!(near_miss_candidates("Rapidly Wasteful", &candidates, 10).is_empty());
    }

    proptest! {
        #[test]
        fn normalize_sender_address_is_idempotent_and_lowercase(
            local in "[A-Za-z0-9._+-]{1,12}",
            host in "[A-Za-z0-9]{1,10}",
            tld in "[A-Za-z]{2,5}",
            display in "[A-Za-z ]{0,15}",
        ) {
            let header = if display.trim().is_empty() {
                format!("{local}@{host}.{tld}")
            } else {
                format!("{display} <{local}@{host}.{tld}>")
            };
            let normalized = normalize_sender_address(&header);
            let expected = format!("{local}@{host}.{tld}").to_ascii_lowercase();
            prop_assert_eq!(normalized.as_deref(), Some(expected.as_str()));
            if let Some(n) = normalized {
                let renormalized = normalize_sender_address(&n);
                prop_assert_eq!(renormalized.as_deref(), Some(n.as_str()));
            }
        }
    }
}
