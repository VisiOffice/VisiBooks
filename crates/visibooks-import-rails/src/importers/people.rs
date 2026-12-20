//! Imports Rails `users` who hold a direct membership on the company into
//! VisiBooks `people`, recording `(company_id, "users", user.id) -> person.id`
//! in `import_id_map`.

use chrono::{DateTime, Utc};
use sqlx::Row;
use visibooks_domain::organisation::{self, MemberEmailMatch};
use visibooks_store::import;

use crate::ImportContext;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_USERS: &str = "users";

pub struct PeopleImporter;

impl TableImporter for PeopleImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_USERS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let rows = sqlx::query(
                "SELECT DISTINCT u.id, u.email, u.name, u.created_at::timestamptz AS created_at
                 FROM users u
                 JOIN memberships m ON m.user_id = u.id
                 WHERE m.team_id = $1
                 ORDER BY u.id",
            )
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            let mut outcome = TableOutcome::new(RAILS_TABLE_USERS);

            for row in rows {
                let rails_user_id: i64 = row.get("id");
                let raw_email: String = row.get("email");
                let raw_name: Option<String> = row.get("name");
                let created_at: DateTime<Utc> = row.get("created_at");

                let email = raw_email.trim();
                let name = raw_name.as_deref().unwrap_or("").trim();

                if cx.hosted_org.is_some() {
                    let (suite_issuer, matched, unmatched_reason) = {
                        let hosted = cx.hosted_org.as_ref().expect("checked above");
                        match organisation::match_member_by_email(&hosted.members_by_email, email) {
                            MemberEmailMatch::Matched(member) => {
                                (hosted.suite_issuer.clone(), Some(member.clone()), None)
                            }
                            MemberEmailMatch::Blank => (
                                hosted.suite_issuer.clone(),
                                None,
                                Some((
                                    "empty_email",
                                    format!(
                                        "Rails user {rails_user_id} has a blank email address; cannot match organisation member"
                                    ),
                                )),
                            ),
                            MemberEmailMatch::Unmatched => (hosted.suite_issuer.clone(), None, None),
                            MemberEmailMatch::Ambiguous(count) => (
                                hosted.suite_issuer.clone(),
                                None,
                                Some((
                                    "ambiguous_org_member_email",
                                    format!(
                                        "Rails user {rails_user_id} ({email}) matched {count} members in the target organisation; skipped"
                                    ),
                                )),
                            ),
                        }
                    };

                    if let Some(member) = matched {
                        let member_name = if member.name.trim().is_empty() {
                            name
                        } else {
                            member.name.trim()
                        };
                        let (person, upsert) = import::upsert_person(
                            &mut cx.target_tx,
                            &suite_issuer,
                            &member.sub,
                            member.email.trim(),
                            member_name,
                            created_at,
                        )
                        .await?;
                        cx.record_id(RAILS_TABLE_USERS, rails_user_id, person.id).await?;
                        cx.hosted_org
                            .as_mut()
                            .expect("checked above")
                            .matched_members
                            .insert(rails_user_id, member);
                        outcome.record_upsert(upsert);
                    } else {
                        // Old users get no access by email alone: do not create a
                        // `people` row; `GrantsImporter` lists them under `to_invite`.
                        outcome.record_skipped();
                        if let Some((code, reason)) = unmatched_reason {
                            outcome.flag(rails_user_id, code, reason);
                        }
                        cx.hosted_org
                            .as_mut()
                            .expect("checked above")
                            .unmatched_users
                            .insert(rails_user_id, (email.to_owned(), name.to_owned()));
                    }
                    continue;
                }

                if email.is_empty() {
                    outcome.flag(
                        rails_user_id,
                        "empty_email",
                        format!("Rails user {rails_user_id} has a blank email address"),
                    );
                }
                let subject = rails_user_id.to_string();

                let (person, upsert) =
                    import::upsert_person(&mut cx.target_tx, &cx.issuer, &subject, email, name, created_at).await?;

                cx.record_id(RAILS_TABLE_USERS, rails_user_id, person.id).await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}
