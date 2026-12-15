//! Imports Rails `users` who hold a direct membership on the company into
//! VisiBooks `people`, recording `(company_id, "users", user.id) -> person.id`
//! in `import_id_map`.

use chrono::{DateTime, Utc};
use sqlx::Row;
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
                if email.is_empty() {
                    outcome.flag(
                        rails_user_id,
                        "empty_email",
                        format!("Rails user {rails_user_id} has a blank email address"),
                    );
                }
                let name = raw_name.as_deref().unwrap_or("").trim();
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
