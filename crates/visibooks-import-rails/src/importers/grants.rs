//! Imports Rails `memberships` for the company into VisiBooks `grants`,
//! translating Rails `role` / `books_role` / `books_scopes` and flagging any
//! permission broadening, unsupported scopes, unknown roles, or firm-only
//! access rather than changing access silently.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::organisation::OrgRole;
use visibooks_domain::permissions::Role;
use visibooks_store::import;

use crate::ImportContext;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::{TableOutcome, ToInvite};

pub const RAILS_TABLE_MEMBERSHIPS: &str = "memberships";

#[derive(Debug, PartialEq, Eq)]
struct TranslatedMembership {
    role: Role,
    flags: Vec<(&'static str, String)>,
}

#[derive(Debug, PartialEq, Eq)]
enum RoleTranslationError {
    UnknownBooksRole(i32),
    UnknownLegacyRole(i32),
}

/// Translates a Rails `memberships` row (`role`, `books_role`, `books_scopes`)
/// according to `Membership#effective_books_role` in Rails.
///
/// Rails enums:
/// - `role`: `viewer = 0`, `editor = 1`, `admin = 2`
/// - `books_role`: `viewer = 0`, `auditor = 1`, `bookkeeper = 2`,
///   `controller = 3`, `admin = 4`
fn translate_membership_role(
    legacy_role: i32,
    books_role: Option<i32>,
    books_scopes: Option<&[String]>,
) -> Result<TranslatedMembership, RoleTranslationError> {
    let (role, effective_name, is_admin, broadened_bookkeeper) = match books_role {
        Some(0) => (Role::Viewer, "viewer", false, false),
        Some(1) => (Role::Viewer, "auditor", false, false),
        Some(2) => (Role::Accountant, "bookkeeper", false, true),
        Some(3) => (Role::Accountant, "controller", false, false),
        Some(4) => (Role::Admin, "admin", true, false),
        Some(other) => return Err(RoleTranslationError::UnknownBooksRole(other)),
        None => match legacy_role {
            0 => (Role::Viewer, "viewer", false, false),
            1 => (Role::Accountant, "bookkeeper (legacy editor)", false, true),
            2 => (Role::Admin, "admin", true, false),
            other => return Err(RoleTranslationError::UnknownLegacyRole(other)),
        },
    };

    let mut flags = Vec::new();
    if broadened_bookkeeper {
        flags.push((
            "role_broadened_bookkeeper_to_accountant",
            format!(
                "Rails effective role '{effective_name}' (edit without period control) \
                 mapped to VisiBooks 'accountant' (includes control)"
            ),
        ));
    }

    if !is_admin && let Some(scopes) = books_scopes {
        let non_empty: Vec<&str> = scopes
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !non_empty.is_empty() {
            flags.push((
                "books_scopes_not_supported",
                format!(
                    "Rails books_scopes [{}] are not enforced on VisiBooks grants; \
                     member received full '{}' role access",
                    non_empty.join(", "),
                    role.as_str()
                ),
            ));
        }
    }

    Ok(TranslatedMembership { role, flags })
}

fn firm_role_label(role: i32) -> &'static str {
    match role {
        0 => "owner",
        1 => "manager",
        2 => "staff",
        _ => "unknown",
    }
}

pub struct GrantsImporter;

impl TableImporter for GrantsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_MEMBERSHIPS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let rows = sqlx::query(
                "SELECT id, user_id, role, books_role, books_scopes, created_at::timestamptz AS created_at
                 FROM memberships
                 WHERE team_id = $1
                 ORDER BY id",
            )
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            let mut outcome = TableOutcome::new(RAILS_TABLE_MEMBERSHIPS);

            if rows.is_empty() {
                outcome.flag(
                    cx.rails_company_id,
                    "no_memberships",
                    "Rails team has no direct memberships; company imported without user grants",
                );
            }

            for row in rows {
                let membership_id: i64 = row.get("id");
                let rails_user_id: i64 = row.get("user_id");
                let legacy_role: i32 = row.get("role");
                let books_role: Option<i32> = row.get("books_role");
                let books_scopes: Option<Vec<String>> = row.get("books_scopes");
                let created_at: DateTime<Utc> = row.get("created_at");

                let translated = match translate_membership_role(legacy_role, books_role, books_scopes.as_deref()) {
                    Ok(t) => t,
                    Err(RoleTranslationError::UnknownBooksRole(v)) => {
                        outcome.record_skipped();
                        outcome.flag(
                            membership_id,
                            "unknown_books_role",
                            format!("Rails membership {membership_id} has unknown books_role value {v}; skipped"),
                        );
                        continue;
                    }
                    Err(RoleTranslationError::UnknownLegacyRole(v)) => {
                        outcome.record_skipped();
                        outcome.flag(
                            membership_id,
                            "unknown_role",
                            format!("Rails membership {membership_id} has unknown role value {v}; skipped"),
                        );
                        continue;
                    }
                };

                if cx.hosted_org.is_some() {
                    let matched_org_role = cx
                        .hosted_org
                        .as_ref()
                        .expect("checked above")
                        .matched_members
                        .get(&rails_user_id)
                        .map(|m| m.role);

                    match matched_org_role {
                        Some(OrgRole::Owner | OrgRole::Admin) => {
                            // Organisation owners and admins receive computed
                            // VisiBooks roles from live membership; never write
                            // a stored `grants` row for them.
                            outcome.record_skipped();
                            continue;
                        }
                        Some(OrgRole::Member) => {
                            let Some(person_id) = cx.lookup_id(RAILS_TABLE_USERS, rails_user_id).await? else {
                                outcome.record_skipped();
                                outcome.flag(
                                    membership_id,
                                    "missing_user",
                                    format!(
                                        "Rails membership {membership_id} references user {rails_user_id} \
                                         which was not found in imported users"
                                    ),
                                );
                                continue;
                            };
                            let upsert = import::upsert_grant(
                                &mut cx.target_tx,
                                cx.company_id,
                                person_id,
                                translated.role,
                                created_at,
                            )
                            .await?;
                            cx.record_id(RAILS_TABLE_MEMBERSHIPS, membership_id, person_id).await?;
                            outcome.record_upsert(upsert);
                            for (code, reason) in translated.flags {
                                outcome.flag(membership_id, code, reason);
                            }
                            continue;
                        }
                        None => {
                            // Not a current member of the target organisation:
                            // grant no access and record in `to_invite`.
                            let (email, name) = match cx
                                .hosted_org
                                .as_ref()
                                .expect("checked above")
                                .unmatched_users
                                .get(&rails_user_id)
                                .cloned()
                            {
                                Some(pair) => pair,
                                None => {
                                    let u = sqlx::query("SELECT email, name FROM users WHERE id = $1")
                                        .bind(rails_user_id)
                                        .fetch_optional(&mut *cx.rails_tx)
                                        .await?;
                                    match u {
                                        Some(r) => (
                                            r.get::<String, _>("email").trim().to_owned(),
                                            r.get::<Option<String>, _>("name")
                                                .as_deref()
                                                .unwrap_or("")
                                                .trim()
                                                .to_owned(),
                                        ),
                                        None => {
                                            outcome.record_skipped();
                                            outcome.flag(
                                                membership_id,
                                                "missing_user",
                                                format!(
                                                    "Rails membership {membership_id} references user {rails_user_id} \
                                                     which does not exist in Rails users"
                                                ),
                                            );
                                            continue;
                                        }
                                    }
                                }
                            };
                            outcome.record_skipped();
                            let to_invite = &mut cx.hosted_org.as_mut().expect("checked above").to_invite;
                            if !to_invite.iter().any(|entry| entry.rails_user_id == rails_user_id) {
                                to_invite.push(ToInvite {
                                    rails_user_id,
                                    email: email.clone(),
                                    name,
                                    role: translated.role,
                                });
                            }
                            outcome.flag(
                                membership_id,
                                "to_invite",
                                format!(
                                    "Rails user {rails_user_id} ({email}) is not a member of the target organisation; \
                                     invite to grant '{}' access",
                                    translated.role.as_str()
                                ),
                            );
                            continue;
                        }
                    }
                }

                let Some(person_id) = cx.lookup_id(RAILS_TABLE_USERS, rails_user_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        membership_id,
                        "missing_user",
                        format!(
                            "Rails membership {membership_id} references user {rails_user_id} \
                             which was not found in imported users"
                        ),
                    );
                    continue;
                };

                let upsert =
                    import::upsert_grant(&mut cx.target_tx, cx.company_id, person_id, translated.role, created_at)
                        .await?;

                cx.record_id(RAILS_TABLE_MEMBERSHIPS, membership_id, person_id).await?;
                outcome.record_upsert(upsert);

                for (code, reason) in translated.flags {
                    outcome.flag(membership_id, code, reason);
                }
            }

            // Surface firm-based access (from `Books::OwnerAccess`) without
            // silently granting direct company roles.
            if cx.rails_table_exists("firm_entities").await? && cx.rails_table_exists("firm_memberships").await? {
                let firm_rows = sqlx::query(
                    "SELECT DISTINCT fm.id, fm.user_id, fm.role, u.email
                     FROM firm_entities fe
                     JOIN firm_memberships fm ON fm.firm_id = fe.firm_id
                     JOIN users u ON u.id = fm.user_id
                     WHERE fe.team_id = $1
                       AND fe.status = 0
                       AND (fm.role IN (0, 1) OR fe.assigned_user_id = fm.user_id)
                       AND NOT EXISTS (
                           SELECT 1 FROM memberships m
                           WHERE m.team_id = $1 AND m.user_id = fm.user_id
                       )
                     ORDER BY fm.id",
                )
                .bind(cx.rails_company_id)
                .fetch_all(&mut *cx.rails_tx)
                .await?;

                for row in firm_rows {
                    let fm_id: i64 = row.get("id");
                    let user_id: i64 = row.get("user_id");
                    let role: i32 = row.get("role");
                    let email: String = row.get("email");
                    outcome.flag(
                        fm_id,
                        "firm_access_not_imported",
                        format!(
                            "Rails user {user_id} ({email}) had firm-derived access (firm role '{}') \
                             without a direct team membership; review and grant explicitly if needed",
                            firm_role_label(role)
                        ),
                    );
                }
            }

            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_legacy_roles_when_books_role_is_absent() {
        let viewer = translate_membership_role(0, None, None).unwrap();
        assert_eq!(viewer.role, Role::Viewer);
        assert!(viewer.flags.is_empty());

        let editor = translate_membership_role(1, None, None).unwrap();
        assert_eq!(editor.role, Role::Accountant);
        assert_eq!(editor.flags.len(), 1);
        assert_eq!(editor.flags[0].0, "role_broadened_bookkeeper_to_accountant");

        let admin = translate_membership_role(2, None, None).unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert!(admin.flags.is_empty());
    }

    #[test]
    fn prefers_explicit_books_role_over_legacy_role() {
        let auditor = translate_membership_role(2, Some(1), None).unwrap();
        assert_eq!(auditor.role, Role::Viewer);
        assert!(auditor.flags.is_empty());

        let bookkeeper = translate_membership_role(0, Some(2), None).unwrap();
        assert_eq!(bookkeeper.role, Role::Accountant);
        assert_eq!(bookkeeper.flags.len(), 1);
        assert_eq!(bookkeeper.flags[0].0, "role_broadened_bookkeeper_to_accountant");

        let controller = translate_membership_role(1, Some(3), None).unwrap();
        assert_eq!(controller.role, Role::Accountant);
        assert!(controller.flags.is_empty());

        let admin = translate_membership_role(0, Some(4), None).unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert!(admin.flags.is_empty());
    }

    #[test]
    fn flags_non_empty_books_scopes_for_non_admins_only() {
        let scopes = vec!["ap".to_owned(), "gl".to_owned()];

        let controller = translate_membership_role(1, Some(3), Some(&scopes)).unwrap();
        assert_eq!(controller.role, Role::Accountant);
        assert_eq!(controller.flags.len(), 1);
        assert_eq!(controller.flags[0].0, "books_scopes_not_supported");

        // In Rails, admins ignore books_scopes (`effective_books_scopes` returns nil).
        let admin = translate_membership_role(2, Some(4), Some(&scopes)).unwrap();
        assert_eq!(admin.role, Role::Admin);
        assert!(admin.flags.is_empty());
    }

    #[test]
    fn rejects_unknown_role_values() {
        assert_eq!(
            translate_membership_role(99, None, None),
            Err(RoleTranslationError::UnknownLegacyRole(99))
        );
        assert_eq!(
            translate_membership_role(0, Some(42), None),
            Err(RoleTranslationError::UnknownBooksRole(42))
        );
    }
}
