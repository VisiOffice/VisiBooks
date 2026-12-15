//! Who may run what. A grant gives a person one role on a company; an agent
//! key carries scopes instead. Both reduce to the permission a command needs.

use serde::{Deserialize, Serialize};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles() {
        assert!(role_allows(Role::Viewer, Permission::Read));
        assert!(!role_allows(Role::Viewer, Permission::Prepare));
        assert!(role_allows(Role::Accountant, Permission::Post));
        assert!(!role_allows(Role::Accountant, Permission::Admin));
        assert!(role_allows(Role::Owner, Permission::Admin));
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
}
