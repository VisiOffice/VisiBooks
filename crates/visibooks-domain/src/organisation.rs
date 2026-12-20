//! Pure rules for suite organisation membership and hosted company access.
//!
//! On hosted VisiBooks every company belongs to one Visi suite organisation.
//! A person reaches a hosted company only when both hold:
//! 1. They are a current member of the company's organisation (with VisiBooks
//!    enabled for that organisation).
//! 2. They have a VisiBooks role there: the organisation's owner gets computed
//!    [`Role::Owner`], its admins get computed [`Role::Admin`], and everyone
//!    else needs an explicit grant.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::permissions::Role;

/// A person's role in a Visi suite organisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrgRole {
    Member,
    Admin,
    Owner,
}

impl OrgRole {
    pub fn as_str(self) -> &'static str {
        match self {
            OrgRole::Member => "member",
            OrgRole::Admin => "admin",
            OrgRole::Owner => "owner",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "member" => Some(OrgRole::Member),
            "admin" => Some(OrgRole::Admin),
            "owner" => Some(OrgRole::Owner),
            _ => None,
        }
    }

    /// Only an organisation's owner or admin may create or import companies in it.
    pub fn can_manage_companies(self) -> bool {
        matches!(self, OrgRole::Owner | OrgRole::Admin)
    }

    /// Computed VisiBooks company role derived from organisation membership
    /// alone. Never written to `grants`.
    pub fn computed_company_role(self) -> Option<Role> {
        match self {
            OrgRole::Owner => Some(Role::Owner),
            OrgRole::Admin => Some(Role::Admin),
            OrgRole::Member => None,
        }
    }
}

/// One organisation entry returned by `GET /api/apps/organisations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgMembership {
    pub organisation_id: Uuid,
    pub name: String,
    pub role: OrgRole,
    pub app_enabled: bool,
}

/// One current verified-email member returned by
/// `GET /api/apps/organisations/{organisation_id}/members`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgMember {
    pub sub: String,
    pub name: String,
    pub email: String,
    pub role: OrgRole,
    #[serde(default)]
    pub joined_at: Option<DateTime<Utc>>,
}

/// Computes a person's effective VisiBooks role on a hosted company belonging
/// to a suite organisation.
///
/// - `org_role` is `Some(role)` only when the person is a current member of the
///   company's organisation **and** the organisation has `app_enabled: true`.
/// - When `org_role` is `None`, access is always refused (`None`), even if a
///   stale row remains in `grants`.
/// - Otherwise, organisation owners get [`Role::Owner`], organisation admins
///   get at least [`Role::Admin`] (or [`Role::Owner`] if explicitly granted),
///   and ordinary members get only their explicit grant (or `None` if none).
pub fn effective_hosted_role(org_role: Option<OrgRole>, explicit_grant: Option<Role>) -> Option<Role> {
    let org_role = org_role?;
    match (org_role.computed_company_role(), explicit_grant) {
        (Some(computed), Some(grant)) => Some(computed.max(grant)),
        (Some(computed), None) => Some(computed),
        (None, Some(grant)) => Some(grant),
        (None, None) => None,
    }
}

/// Normalizes an email address for case-insensitive matching against verified
/// suite member emails.
pub fn normalize_email(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Result of matching a legacy Rails user's email against current members of
/// the target suite organisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberEmailMatch<'a> {
    /// Blank email; cannot match.
    Blank,
    /// No current organisation member holds this verified email.
    Unmatched,
    /// Exactly one current organisation member matches.
    Matched(&'a OrgMember),
    /// Multiple organisation members share this email; refused rather than
    /// guessing.
    Ambiguous(usize),
}

/// Indexes organisation members by normalized lowercase email.
pub fn index_members_by_email(members: &[OrgMember]) -> HashMap<String, Vec<OrgMember>> {
    let mut map: HashMap<String, Vec<OrgMember>> = HashMap::new();
    for member in members {
        let key = normalize_email(&member.email);
        if !key.is_empty() {
            map.entry(key).or_default().push(member.clone());
        }
    }
    map
}

/// Matches a raw email against an email-indexed member map.
pub fn match_member_by_email<'a>(
    members_by_email: &'a HashMap<String, Vec<OrgMember>>,
    raw_email: &str,
) -> MemberEmailMatch<'a> {
    let key = normalize_email(raw_email);
    if key.is_empty() {
        return MemberEmailMatch::Blank;
    }
    match members_by_email.get(&key).map(Vec::as_slice) {
        None | Some([]) => MemberEmailMatch::Unmatched,
        Some([only]) => MemberEmailMatch::Matched(only),
        Some(many) => MemberEmailMatch::Ambiguous(many.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn arb_org_role() -> impl Strategy<Value = OrgRole> {
        prop_oneof![Just(OrgRole::Member), Just(OrgRole::Admin), Just(OrgRole::Owner)]
    }

    fn arb_role() -> impl Strategy<Value = Role> {
        prop_oneof![
            Just(Role::Viewer),
            Just(Role::Accountant),
            Just(Role::Admin),
            Just(Role::Owner),
        ]
    }

    #[test]
    fn org_role_parsing_and_computed_roles() {
        assert_eq!(OrgRole::parse("owner"), Some(OrgRole::Owner));
        assert_eq!(OrgRole::parse("admin"), Some(OrgRole::Admin));
        assert_eq!(OrgRole::parse("member"), Some(OrgRole::Member));
        assert_eq!(OrgRole::parse("guest"), None);
        assert_eq!(OrgRole::parse(""), None);

        assert!(OrgRole::Owner.can_manage_companies());
        assert!(OrgRole::Admin.can_manage_companies());
        assert!(!OrgRole::Member.can_manage_companies());

        assert_eq!(OrgRole::Owner.computed_company_role(), Some(Role::Owner));
        assert_eq!(OrgRole::Admin.computed_company_role(), Some(Role::Admin));
        assert_eq!(OrgRole::Member.computed_company_role(), None);
    }

    #[test]
    fn effective_hosted_role_matrix() {
        // Non-member (or app_enabled=false): never gets access even with a stale owner grant.
        assert_eq!(effective_hosted_role(None, None), None);
        assert_eq!(effective_hosted_role(None, Some(Role::Viewer)), None);
        assert_eq!(effective_hosted_role(None, Some(Role::Owner)), None);

        // Org owner: computed Owner without any grant.
        assert_eq!(effective_hosted_role(Some(OrgRole::Owner), None), Some(Role::Owner));
        assert_eq!(
            effective_hosted_role(Some(OrgRole::Owner), Some(Role::Viewer)),
            Some(Role::Owner)
        );

        // Org admin: computed Admin without any grant; explicit Owner grant still elevates.
        assert_eq!(effective_hosted_role(Some(OrgRole::Admin), None), Some(Role::Admin));
        assert_eq!(
            effective_hosted_role(Some(OrgRole::Admin), Some(Role::Viewer)),
            Some(Role::Admin)
        );
        assert_eq!(
            effective_hosted_role(Some(OrgRole::Admin), Some(Role::Owner)),
            Some(Role::Owner)
        );

        // Org member: requires an explicit grant.
        assert_eq!(effective_hosted_role(Some(OrgRole::Member), None), None);
        assert_eq!(
            effective_hosted_role(Some(OrgRole::Member), Some(Role::Viewer)),
            Some(Role::Viewer)
        );
        assert_eq!(
            effective_hosted_role(Some(OrgRole::Member), Some(Role::Accountant)),
            Some(Role::Accountant)
        );
        assert_eq!(
            effective_hosted_role(Some(OrgRole::Member), Some(Role::Admin)),
            Some(Role::Admin)
        );
        assert_eq!(
            effective_hosted_role(Some(OrgRole::Member), Some(Role::Owner)),
            Some(Role::Owner)
        );
    }

    #[test]
    fn member_email_matching_is_case_insensitive_and_detects_ambiguity() {
        let members = vec![
            OrgMember {
                sub: "sub-1".into(),
                name: "Alice".into(),
                email: "Alice@Example.Test".into(),
                role: OrgRole::Member,
                joined_at: None,
            },
            OrgMember {
                sub: "sub-2".into(),
                name: "Dup A".into(),
                email: "dup@example.test".into(),
                role: OrgRole::Member,
                joined_at: None,
            },
            OrgMember {
                sub: "sub-3".into(),
                name: "Dup B".into(),
                email: "DUP@example.test".into(),
                role: OrgRole::Member,
                joined_at: None,
            },
        ];
        let index = index_members_by_email(&members);
        assert_eq!(match_member_by_email(&index, "   "), MemberEmailMatch::Blank);
        assert_eq!(
            match_member_by_email(&index, "nobody@example.test"),
            MemberEmailMatch::Unmatched
        );
        assert_eq!(
            match_member_by_email(&index, "  alice@example.test "),
            MemberEmailMatch::Matched(&members[0])
        );
        assert_eq!(
            match_member_by_email(&index, "dup@example.test"),
            MemberEmailMatch::Ambiguous(2)
        );
    }

    proptest! {
        #[test]
        fn non_member_never_gets_access(grant in prop::option::of(arb_role())) {
            prop_assert_eq!(effective_hosted_role(None, grant), None);
        }

        #[test]
        fn org_owner_always_gets_owner(grant in prop::option::of(arb_role())) {
            prop_assert_eq!(effective_hosted_role(Some(OrgRole::Owner), grant), Some(Role::Owner));
        }

        #[test]
        fn org_admin_gets_at_least_admin(grant in prop::option::of(arb_role())) {
            let role = effective_hosted_role(Some(OrgRole::Admin), grant).unwrap();
            prop_assert!(role >= Role::Admin);
        }

        #[test]
        fn org_member_gets_exact_grant(grant in prop::option::of(arb_role())) {
            prop_assert_eq!(effective_hosted_role(Some(OrgRole::Member), grant), grant);
        }

        #[test]
        fn effective_role_is_monotonic_in_org_role_and_grant(
            o1 in arb_org_role(),
            o2 in arb_org_role(),
            g1 in prop::option::of(arb_role()),
            g2 in prop::option::of(arb_role()),
        ) {
            if o1 <= o2 && g1 <= g2 {
                prop_assert!(effective_hosted_role(Some(o1), g1) <= effective_hosted_role(Some(o2), g2));
            }
        }
    }
}
