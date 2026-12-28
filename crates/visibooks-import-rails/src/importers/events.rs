//! Imports historic Rails `books_events` rows for a company into VisiBooks
//! `events`, preserving the original `event_type` as `kind`, resolving
//! `actor_id` through `import_id_map` (`users`), and keeping `payload` and
//! `created_at` intact.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::Row;
use visibooks_store::events::{self, ActorKind, NewEvent};
use visibooks_store::new_id;

use crate::ImportContext;
use crate::importers::people::RAILS_TABLE_USERS;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_BOOKS_EVENTS: &str = "books_events";

pub struct EventsImporter;

impl TableImporter for EventsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_BOOKS_EVENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_BOOKS_EVENTS);
            if !cx.rails_table_exists(RAILS_TABLE_BOOKS_EVENTS).await? {
                return Ok(outcome);
            }

            let imported_events = cx.load_id_map(RAILS_TABLE_BOOKS_EVENTS).await?;
            let users_map = cx.load_id_map(RAILS_TABLE_USERS).await?;

            let rows = sqlx::query(
                "SELECT id, event_type, actor_id, payload, created_at::timestamptz AS created_at
                 FROM books_events
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY created_at ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_event_id: i64 = row.get("id");
                if imported_events.contains_key(&rails_event_id) {
                    outcome.record_skipped();
                    continue;
                }

                let raw_event_type: String = row.get("event_type");
                let kind = raw_event_type.trim();
                if kind.is_empty() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_event_id,
                        "empty_event_type",
                        format!("Rails books_event {rails_event_id} has a blank event_type; skipped"),
                    );
                    continue;
                }

                let rails_actor_id: Option<i64> = row.get("actor_id");
                let (actor_kind, actor_id) = match rails_actor_id {
                    Some(uid) => match users_map.get(&uid) {
                        Some(&person_id) => (ActorKind::Person, Some(person_id)),
                        None => {
                            outcome.flag(
                                rails_event_id,
                                "unmapped_actor",
                                format!(
                                    "Rails books_event {rails_event_id} references user {uid} \
                                     which is not in import_id_map; imported with system actor"
                                ),
                            );
                            (ActorKind::System, None)
                        }
                    },
                    None => (ActorKind::System, None),
                };

                let raw_payload: Option<Value> = row.get("payload");
                let payload = match raw_payload {
                    Some(p) => p,
                    None => {
                        outcome.flag(
                            rails_event_id,
                            "null_payload_defaulted",
                            format!("Rails books_event {rails_event_id} had a NULL payload; defaulted to {{}}"),
                        );
                        json!({})
                    }
                };

                let created_at: DateTime<Utc> = row.get("created_at");

                events::append(
                    &mut cx.target_tx,
                    NewEvent {
                        company_id: cx.company_id,
                        kind,
                        entity_id: None,
                        actor_kind,
                        actor_id,
                        command: None,
                        mutation_decision_id: None,
                        run_id: None,
                        payload: &payload,
                        at: created_at,
                    },
                )
                .await?;

                cx.record_id(RAILS_TABLE_BOOKS_EVENTS, rails_event_id, new_id()).await?;
                outcome.record_imported();
            }

            Ok(outcome)
        })
    }
}
