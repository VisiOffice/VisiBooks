use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};

use crate::store::{BoxFuture, SessionStore, StoreError};
use crate::{Identity, Session};

/// Embedded SQLx migrations for `webauth`'s own tables (`webauth_*`).
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Runs `webauth`'s Postgres migrations against `pool`.
///
/// Tracks applied migrations in `webauth_migrations` so it can share a database
/// cleanly with an application's own `_sqlx_migrations` table. Idempotent.
pub async fn migrate(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    let mut migrator = sqlx::migrate::Migrator::with_migrations(MIGRATOR.migrations.to_vec());
    migrator.dangerous_set_table_name("webauth_migrations");
    migrator.run(pool).await
}

/// PostgreSQL-backed [`SessionStore`] persisting sessions in `webauth_sessions`.
///
/// Only the SHA-256 hash of the session cookie (`Session::id`), the identity,
/// `sid`, and timestamps are stored — never the raw cookie value or any token.
#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    /// Creates a new Postgres session store using `pool`.
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Runs `webauth`'s migrations against this store's pool. Idempotent.
    pub async fn migrate(&self) -> Result<(), sqlx::migrate::MigrateError> {
        migrate(&self.pool).await
    }

    /// Returns the underlying connection pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

fn row_to_session(row: PgRow) -> Result<Session, sqlx::Error> {
    Ok(Session {
        id: row.try_get("id")?,
        identity: Identity {
            issuer: row.try_get("issuer")?,
            subject: row.try_get("subject")?,
            email: row.try_get("email")?,
            name: row.try_get("name")?,
            apps: row.try_get("apps")?,
        },
        sid: row.try_get("sid")?,
        created: row.try_get::<DateTime<Utc>, _>("created_at")?,
        expires: row.try_get::<DateTime<Utc>, _>("expires_at")?,
    })
}

impl SessionStore for PgStore {
    fn get<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        Box::pin(async move {
            if id.is_empty() {
                return Ok(None);
            }
            let row = sqlx::query(
                "SELECT id, issuer, subject, email, name, apps, sid, created_at, expires_at \
                 FROM webauth_sessions \
                 WHERE id = $1 AND expires_at > now()",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(StoreError::other)?;
            match row {
                Some(r) => row_to_session(r).map(Some).map_err(StoreError::other),
                None => Ok(None),
            }
        })
    }

    fn put<'a>(&'a self, session: &'a Session) -> BoxFuture<'a, Result<(), StoreError>> {
        let session = session.clone();
        Box::pin(async move {
            if session.id.is_empty() {
                return Err(StoreError::Other(
                    "pgstore: session with non-empty id is required".into(),
                ));
            }
            sqlx::query(
                "INSERT INTO webauth_sessions \
                 (id, issuer, subject, email, name, apps, sid, created_at, expires_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
                 ON CONFLICT (id) DO UPDATE SET \
                     issuer = EXCLUDED.issuer, \
                     subject = EXCLUDED.subject, \
                     email = EXCLUDED.email, \
                     name = EXCLUDED.name, \
                     apps = EXCLUDED.apps, \
                     sid = EXCLUDED.sid, \
                     created_at = EXCLUDED.created_at, \
                     expires_at = EXCLUDED.expires_at",
            )
            .bind(&session.id)
            .bind(&session.identity.issuer)
            .bind(&session.identity.subject)
            .bind(&session.identity.email)
            .bind(&session.identity.name)
            .bind(&session.identity.apps)
            .bind(&session.sid)
            .bind(session.created)
            .bind(session.expires)
            .execute(&self.pool)
            .await
            .map_err(StoreError::other)?;
            Ok(())
        })
    }

    fn delete<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Session>, StoreError>> {
        Box::pin(async move {
            if id.is_empty() {
                return Ok(None);
            }
            let row = sqlx::query(
                "DELETE FROM webauth_sessions \
                 WHERE id = $1 \
                 RETURNING id, issuer, subject, email, name, apps, sid, created_at, expires_at",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(StoreError::other)?;
            match row {
                Some(r) => row_to_session(r).map(Some).map_err(StoreError::other),
                None => Ok(None),
            }
        })
    }

    fn delete_expired<'a>(&'a self, now: DateTime<Utc>) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            sqlx::query("DELETE FROM webauth_sessions WHERE expires_at <= $1")
                .bind(now)
                .execute(&self.pool)
                .await
                .map_err(StoreError::other)?;
            Ok(())
        })
    }

    fn supports_end_sessions(&self) -> bool {
        true
    }

    fn end_sessions<'a>(
        &'a self,
        issuer: &'a str,
        subject: &'a str,
        sid: &'a str,
    ) -> BoxFuture<'a, Result<Vec<Session>, StoreError>> {
        Box::pin(async move {
            if subject.is_empty() && sid.is_empty() {
                return Ok(Vec::new());
            }
            let rows = if !sid.is_empty() {
                sqlx::query(
                    "DELETE FROM webauth_sessions \
                     WHERE issuer = $1 AND sid = $2 AND ($3 = '' OR subject = $3) \
                     RETURNING id, issuer, subject, email, name, apps, sid, created_at, expires_at",
                )
                .bind(issuer)
                .bind(sid)
                .bind(subject)
                .fetch_all(&self.pool)
                .await
                .map_err(StoreError::other)?
            } else {
                sqlx::query(
                    "DELETE FROM webauth_sessions \
                     WHERE issuer = $1 AND subject = $2 \
                     RETURNING id, issuer, subject, email, name, apps, sid, created_at, expires_at",
                )
                .bind(issuer)
                .bind(subject)
                .fetch_all(&self.pool)
                .await
                .map_err(StoreError::other)?
            };
            rows.into_iter()
                .map(row_to_session)
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::other)
        })
    }
}
