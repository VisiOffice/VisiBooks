//! Who may run what. A grant gives a person one role on a company; an agent
//! key carries scopes instead. Both reduce to the permission a command needs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::commands::{CommandSpec, RiskTier};

/// A person's role on one company.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Viewer,
    Accountant,
    Admin,
    Owner,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Accountant => "accountant",
            Role::Admin => "admin",
            Role::Owner => "owner",
        }
    }

    pub fn parse(s: &str) -> Option<Role> {
        Some(match s {
            "viewer" => Role::Viewer,
            "accountant" => Role::Accountant,
            "admin" => Role::Admin,
            "owner" => Role::Owner,
            _ => return None,
        })
    }
}

/// What a command needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// See the books.
    Read,
    /// Draft and propose: things a person still signs off.
    Prepare,
    /// Post to the ledger.
    Post,
    /// Period close and reopen, controls.
    Control,
    /// Company settings, people and keys.
    Admin,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Permission::Read => "read",
            Permission::Prepare => "prepare",
            Permission::Post => "post",
            Permission::Control => "control",
            Permission::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Permission> {
        Some(match s {
            "read" => Permission::Read,
            "prepare" => Permission::Prepare,
            "post" => Permission::Post,
            "control" => Permission::Control,
            "admin" => Permission::Admin,
            _ => return None,
        })
    }
}

/// Whether a person with `role` may use `permission`.
pub fn role_allows(role: Role, permission: Permission) -> bool {
    match permission {
        Permission::Read => true,
        Permission::Prepare | Permission::Post => role >= Role::Accountant,
        Permission::Control => role >= Role::Accountant,
        Permission::Admin => role >= Role::Admin,
    }
}

/// Whether an agent key with `scopes` may use `permission`. Agent keys never
/// get `admin` or `control`: those are a person's.
pub fn scopes_allow(scopes: &[Permission], permission: Permission) -> bool {
    !matches!(permission, Permission::Admin | Permission::Control) && scopes.contains(&permission)
}

/// Whether an agent key with `scopes` and `read_only` flag may see and run `spec`.
///
/// Agent keys never reach `person_only` commands, never receive `admin` or
/// `control` permissions, and when `read_only` is true may only run `Read`
/// commands regardless of their granted scopes.
pub fn agent_allows_command(scopes: &[Permission], read_only: bool, spec: &CommandSpec) -> bool {
    !spec.person_only && (!read_only || spec.tier == RiskTier::Read) && scopes_allow(scopes, spec.permission)
}

/// Why an agent key was refused at authentication time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKeyAuthError {
    Revoked,
    Paused,
    Expired,
}

impl AgentKeyAuthError {
    pub fn code(self) -> &'static str {
        match self {
            AgentKeyAuthError::Revoked => "agent_key_revoked",
            AgentKeyAuthError::Paused => "agent_key_paused",
            AgentKeyAuthError::Expired => "agent_key_expired",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            AgentKeyAuthError::Revoked => "this agent key has been revoked",
            AgentKeyAuthError::Paused => "this agent key is paused",
            AgentKeyAuthError::Expired => "this agent key has expired",
        }
    }
}

/// Checks whether an agent key is active at `now`.
///
/// Precedence: revoked > paused > expired (`expires_at <= now`).
pub fn check_agent_key_active(
    revoked_at: Option<DateTime<Utc>>,
    paused_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<(), AgentKeyAuthError> {
    if revoked_at.is_some() {
        return Err(AgentKeyAuthError::Revoked);
    }
    if paused_at.is_some() {
        return Err(AgentKeyAuthError::Paused);
    }
    if expires_at.is_some_and(|exp| exp <= now) {
        return Err(AgentKeyAuthError::Expired);
    }
    Ok(())
}

/// Capabilities a role carries on a company.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RolePermissions {
    pub read: bool,
    pub prepare: bool,
    pub post: bool,
    pub control: bool,
    pub admin: bool,
}

pub fn permissions_for_role(role: Role) -> RolePermissions {
    RolePermissions {
        read: role_allows(role, Permission::Read),
        prepare: role_allows(role, Permission::Prepare),
        post: role_allows(role, Permission::Post),
        control: role_allows(role, Permission::Control),
        admin: role_allows(role, Permission::Admin),
    }
}

/// Scopes that an agent key may hold.
pub const AGENT_SCOPES: &[Permission] = &[Permission::Read, Permission::Prepare, Permission::Post];

pub fn is_agent_scope(permission: Permission) -> bool {
    matches!(permission, Permission::Read | Permission::Prepare | Permission::Post)
}

/// Validates and deduplicates requested agent key scopes into canonical order
/// (`read`, `prepare`, `post`). Refuses empty lists, unknown scopes, and
/// person-only scopes (`control`, `admin`).
pub fn parse_agent_scopes(raw: &[String]) -> Result<Vec<Permission>, String> {
    if raw.is_empty() {
        return Err("scopes must contain at least one of: read, prepare, post".into());
    }
    let mut seen = [false; 3];
    for s in raw {
        match Permission::parse(s) {
            Some(Permission::Read) => seen[0] = true,
            Some(Permission::Prepare) => seen[1] = true,
            Some(Permission::Post) => seen[2] = true,
            Some(Permission::Control) | Some(Permission::Admin) => {
                return Err(format!("agent keys cannot be granted the '{s}' scope"));
            }
            None => {
                return Err(format!("unknown scope '{s}'; allowed: read, prepare, post"));
            }
        }
    }
    let mut out = Vec::with_capacity(3);
    if seen[0] {
        out.push(Permission::Read);
    }
    if seen[1] {
        out.push(Permission::Prepare);
    }
    if seen[2] {
        out.push(Permission::Post);
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantPolicyError {
    /// Only an owner may assign the owner role or change/remove an existing owner.
    OwnerRequired,
    /// A company must keep at least one owner.
    LastOwner,
}

/// Policy check before setting a person's grant on a company to `new_role`.
pub fn check_grant_set(
    actor_role: Role,
    target_current_role: Option<Role>,
    new_role: Role,
    owner_count: i64,
) -> Result<(), GrantPolicyError> {
    if (new_role == Role::Owner || target_current_role == Some(Role::Owner)) && actor_role != Role::Owner {
        return Err(GrantPolicyError::OwnerRequired);
    }
    if target_current_role == Some(Role::Owner) && new_role != Role::Owner && owner_count <= 1 {
        return Err(GrantPolicyError::LastOwner);
    }
    Ok(())
}

/// Policy check before removing a person's grant from a company.
pub fn check_grant_remove(
    actor_role: Role,
    target_current_role: Role,
    owner_count: i64,
) -> Result<(), GrantPolicyError> {
    if target_current_role == Role::Owner && actor_role != Role::Owner {
        return Err(GrantPolicyError::OwnerRequired);
    }
    if target_current_role == Role::Owner && owner_count <= 1 {
        return Err(GrantPolicyError::LastOwner);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn arb_role() -> impl Strategy<Value = Role> {
        prop_oneof![
            Just(Role::Viewer),
            Just(Role::Accountant),
            Just(Role::Admin),
            Just(Role::Owner),
        ]
    }

    fn arb_permission() -> impl Strategy<Value = Permission> {
        prop_oneof![
            Just(Permission::Read),
            Just(Permission::Prepare),
            Just(Permission::Post),
            Just(Permission::Control),
            Just(Permission::Admin),
        ]
    }

    #[test]
    fn roles() {
        assert!(role_allows(Role::Viewer, Permission::Read));
        assert!(!role_allows(Role::Viewer, Permission::Prepare));
        assert!(!role_allows(Role::Viewer, Permission::Post));
        assert!(!role_allows(Role::Viewer, Permission::Control));
        assert!(!role_allows(Role::Viewer, Permission::Admin));

        assert!(role_allows(Role::Accountant, Permission::Read));
        assert!(role_allows(Role::Accountant, Permission::Prepare));
        assert!(role_allows(Role::Accountant, Permission::Post));
        assert!(role_allows(Role::Accountant, Permission::Control));
        assert!(!role_allows(Role::Accountant, Permission::Admin));

        assert!(role_allows(Role::Admin, Permission::Admin));
        assert!(role_allows(Role::Owner, Permission::Admin));
    }

    #[test]
    fn permissions_map_matches_role_allows() {
        for role in [Role::Viewer, Role::Accountant, Role::Admin, Role::Owner] {
            let p = permissions_for_role(role);
            assert_eq!(p.read, role_allows(role, Permission::Read));
            assert_eq!(p.prepare, role_allows(role, Permission::Prepare));
            assert_eq!(p.post, role_allows(role, Permission::Post));
            assert_eq!(p.control, role_allows(role, Permission::Control));
            assert_eq!(p.admin, role_allows(role, Permission::Admin));
        }
    }

    #[test]
    fn agent_scopes_never_admin() {
        let all = [
            Permission::Read,
            Permission::Prepare,
            Permission::Post,
            Permission::Control,
            Permission::Admin,
        ];
        assert!(!scopes_allow(&all, Permission::Admin));
        assert!(!scopes_allow(&all, Permission::Control));
        assert!(scopes_allow(&all, Permission::Post));
        assert!(!scopes_allow(&[Permission::Read], Permission::Prepare));
    }

    #[test]
    fn parse_agent_scopes_validates_and_normalizes() {
        let parsed = parse_agent_scopes(&["post".into(), "read".into(), "post".into()]).unwrap();
        assert_eq!(parsed, vec![Permission::Read, Permission::Post]);
        assert!(parse_agent_scopes(&[]).is_err());
        assert!(parse_agent_scopes(&["admin".into()]).is_err());
        assert!(parse_agent_scopes(&["control".into()]).is_err());
        assert!(parse_agent_scopes(&["read".into(), "admin".into()]).is_err());
        assert!(parse_agent_scopes(&["bogus".into()]).is_err());
    }

    #[test]
    fn grant_policy_protects_owners() {
        // Admin can manage non-owner roles.
        assert_eq!(check_grant_set(Role::Admin, None, Role::Viewer, 1), Ok(()));
        assert_eq!(check_grant_set(Role::Admin, Some(Role::Viewer), Role::Admin, 1), Ok(()));
        assert_eq!(check_grant_remove(Role::Admin, Role::Admin, 1), Ok(()));

        // Admin cannot grant owner or alter/remove an owner.
        assert_eq!(
            check_grant_set(Role::Admin, None, Role::Owner, 1),
            Err(GrantPolicyError::OwnerRequired)
        );
        assert_eq!(
            check_grant_set(Role::Admin, Some(Role::Owner), Role::Admin, 2),
            Err(GrantPolicyError::OwnerRequired)
        );
        assert_eq!(
            check_grant_remove(Role::Admin, Role::Owner, 2),
            Err(GrantPolicyError::OwnerRequired)
        );

        // Owner cannot demote or remove the last owner, but can when >= 2 owners exist.
        assert_eq!(
            check_grant_set(Role::Owner, Some(Role::Owner), Role::Admin, 1),
            Err(GrantPolicyError::LastOwner)
        );
        assert_eq!(
            check_grant_remove(Role::Owner, Role::Owner, 1),
            Err(GrantPolicyError::LastOwner)
        );
        assert_eq!(check_grant_set(Role::Owner, Some(Role::Owner), Role::Admin, 2), Ok(()));
        assert_eq!(check_grant_remove(Role::Owner, Role::Owner, 2), Ok(()));
    }

    #[test]
    fn agent_key_active_status_enforces_revoked_paused_expired() {
        use chrono::TimeZone;
        let now = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let past = now - chrono::Duration::seconds(1);
        let future = now + chrono::Duration::seconds(1);

        assert_eq!(check_agent_key_active(None, None, None, now), Ok(()));
        assert_eq!(check_agent_key_active(None, None, Some(future), now), Ok(()));
        assert_eq!(
            check_agent_key_active(None, None, Some(now), now),
            Err(AgentKeyAuthError::Expired)
        );
        assert_eq!(
            check_agent_key_active(None, None, Some(past), now),
            Err(AgentKeyAuthError::Expired)
        );
        assert_eq!(
            check_agent_key_active(None, Some(past), Some(past), now),
            Err(AgentKeyAuthError::Paused)
        );
        assert_eq!(
            check_agent_key_active(Some(past), Some(past), Some(past), now),
            Err(AgentKeyAuthError::Revoked)
        );
        assert_eq!(AgentKeyAuthError::Revoked.code(), "agent_key_revoked");
        assert_eq!(AgentKeyAuthError::Paused.code(), "agent_key_paused");
        assert_eq!(AgentKeyAuthError::Expired.code(), "agent_key_expired");
    }

    #[test]
    fn read_only_key_allows_only_read_tier_commands() {
        let scopes = [Permission::Read, Permission::Prepare, Permission::Post];
        for spec in crate::commands::all() {
            let allowed_rw = agent_allows_command(&scopes, false, spec);
            let allowed_ro = agent_allows_command(&scopes, true, spec);
            if spec.person_only || matches!(spec.permission, Permission::Admin | Permission::Control) {
                assert!(!allowed_rw, "{}", spec.name);
                assert!(!allowed_ro, "{}", spec.name);
            } else if spec.tier == RiskTier::Read {
                assert!(allowed_rw, "{}", spec.name);
                assert!(allowed_ro, "{}", spec.name);
            } else {
                assert!(allowed_rw, "{}", spec.name);
                assert!(!allowed_ro, "read_only must block {}", spec.name);
            }
        }
    }

    proptest! {
        #[test]
        fn read_only_key_never_allows_non_read_tier(
            scopes in prop::collection::vec(arb_permission(), 0..8),
            perm in arb_permission(),
            person_only in any::<bool>(),
            tier_idx in 0u8..3,
        ) {
            let tier = match tier_idx {
                0 => RiskTier::Read,
                1 => RiskTier::Routine,
                _ => RiskTier::Confirmed,
            };
            let spec = CommandSpec {
                name: "test.cmd",
                summary: "test",
                tier,
                person_only,
                permission: perm,
                input_schema: crate::commands::NO_INPUT,
            };
            let ok = agent_allows_command(&scopes, true, &spec);
            if tier != RiskTier::Read || person_only || matches!(perm, Permission::Admin | Permission::Control) {
                prop_assert!(!ok);
            }
        }

        #[test]
        fn role_permissions_are_monotonic(r1 in arb_role(), r2 in arb_role(), p in arb_permission()) {
            if r1 <= r2 && role_allows(r1, p) {
                prop_assert!(role_allows(r2, p));
            }
        }

        #[test]
        fn scopes_never_grant_control_or_admin(scopes in prop::collection::vec(arb_permission(), 0..8)) {
            prop_assert!(!scopes_allow(&scopes, Permission::Control));
            prop_assert!(!scopes_allow(&scopes, Permission::Admin));
        }

        #[test]
        fn parsed_agent_scopes_only_contain_allowed_and_never_duplicate(
            raw in prop::collection::vec(
                prop_oneof![Just("read".to_string()), Just("prepare".to_string()), Just("post".to_string())],
                1..8
            )
        ) {
            let parsed = parse_agent_scopes(&raw).unwrap();
            prop_assert!(!parsed.is_empty());
            prop_assert!(parsed.len() <= 3);
            for p in &parsed {
                prop_assert!(is_agent_scope(*p));
            }
            // Idempotent when re-parsed.
            let again: Vec<String> = parsed.iter().map(|p| p.as_str().to_owned()).collect();
            prop_assert_eq!(parse_agent_scopes(&again).unwrap(), parsed);
        }

        #[test]
        fn grant_set_never_leaves_zero_owners(
            actor in arb_role(),
            current in prop::option::of(arb_role()),
            next in arb_role(),
            owners in 1i64..5,
        ) {
            if check_grant_set(actor, current, next, owners).is_ok() {
                let delta = match (current == Some(Role::Owner), next == Role::Owner) {
                    (true, false) => -1,
                    (false, true) => 1,
                    _ => 0,
                };
                prop_assert!(owners + delta >= 1);
            }
        }

        #[test]
        fn grant_remove_never_leaves_zero_owners(
            actor in arb_role(),
            current in arb_role(),
            owners in 1i64..5,
        ) {
            if check_grant_remove(actor, current, owners).is_ok() {
                let remaining = if current == Role::Owner { owners - 1 } else { owners };
                prop_assert!(remaining >= 1);
            }
        }
    }
}
