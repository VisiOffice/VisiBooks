mod common;

use chrono::{NaiveDate, TimeZone, Utc};
use common::MigrationTestDb;
use serde_json::json;
use sqlx::Row;
use uuid::Uuid;

const MIGRATION_242_VOIDED_ON: i64 = 20261222032403;
const MIGRATION_286_OWNER_DECISIONS: i64 = 20261229143825;
const MIGRATION_291_WITHOUT_FORCED_RLS: i64 = 20261231212409;

async fn assert_forced_rls_intact(pool: &sqlx::PgPool, table: &str) {
    let row = sqlx::query(
        "SELECT c.relrowsecurity, c.relforcerowsecurity
         FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relname = $1",
    )
    .bind(table)
    .fetch_one(pool)
    .await
    .unwrap_or_else(|e| panic!("inspect pg_class for {table}: {e}"));
    assert!(
        row.get::<bool, _>("relrowsecurity") && row.get::<bool, _>("relforcerowsecurity"),
        "{table} must keep ENABLE + FORCE ROW LEVEL SECURITY"
    );
}

#[tokio::test]
async fn backfill_286_autopilot_reaches_rows_in_multiple_companies() {
    let Some(db) = MigrationTestDb::before(MIGRATION_286_OWNER_DECISIONS).await else {
        return;
    };
    let now = Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap();

    // Seed three companies through the non-bypass app role with company_id set:
    // 1. Northwind LLC: default autopilot_enabled = true, no settings.updated event -> must flip to false.
    // 2. Cedar Ridge Services: autopilot_enabled = true, only an agent event -> must flip to false.
    // 3. Harbor Bakery: autopilot_enabled = true, person turned it off then explicitly back on -> must stay true.
    let northwind = db.seed_company("Northwind LLC", now).await;
    let cedar_ridge = db.seed_company("Cedar Ridge Services", now).await;
    let harbor_bakery = db.seed_company("Harbor Bakery", now).await;

    for company in [northwind, cedar_ridge, harbor_bakery] {
        let mut tx = db.begin_company(company).await;
        sqlx::query(
            "INSERT INTO company_settings (company_id, autopilot_enabled, created_at, updated_at)
             VALUES ($1, true, $2, $2)",
        )
        .bind(company)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Cedar Ridge: an agent event does not count as an explicit person opt-in.
    {
        let mut tx = db.begin_company(cedar_ridge).await;
        sqlx::query(
            "INSERT INTO events (company_id, kind, entity_id, actor_kind, actor_id, command, payload, created_at)
             VALUES ($1, 'settings.updated', $1, 'agent', $2, 'settings.update', $3, $4)",
        )
        .bind(cedar_ridge)
        .bind(visibooks_store::new_id())
        .bind(json!({ "changes": { "autopilot_enabled": { "from": false, "to": true } } }))
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Harbor Bakery: earlier person event turned autopilot off, latest person event turned it on.
    {
        let person_id = visibooks_store::new_id();
        let mut tx = db.begin_company(harbor_bakery).await;
        sqlx::query(
            "INSERT INTO events (company_id, kind, entity_id, actor_kind, actor_id, command, payload, created_at)
             VALUES
                ($1, 'settings.updated', $1, 'person', $2, 'settings.update', $3, $4),
                ($1, 'settings.updated', $1, 'person', $2, 'settings.update', $5, $6)",
        )
        .bind(harbor_bakery)
        .bind(person_id)
        .bind(json!({ "changes": { "autopilot_enabled": { "from": true, "to": false } } }))
        .bind(now)
        .bind(json!({ "changes": { "autopilot_enabled": { "from": false, "to": true } } }))
        .bind(now + chrono::Duration::minutes(5))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Run #286 and all subsequent migrations.
    db.run_remaining()
        .await
        .expect("run remaining migrations through latest");

    // Verify rows in all three companies were reached by #286's backfill.
    for (company, expected, label) in [
        (northwind, false, "Northwind LLC (no opt-in event)"),
        (cedar_ridge, false, "Cedar Ridge Services (agent event ignored)"),
        (harbor_bakery, true, "Harbor Bakery (latest person event opted in)"),
    ] {
        let mut tx = db.begin_company(company).await;
        let enabled: bool = sqlx::query("SELECT autopilot_enabled FROM company_settings WHERE company_id = $1")
            .bind(company)
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("autopilot_enabled");
        assert_eq!(enabled, expected, "{label}");
        tx.commit().await.unwrap();
    }

    // Forced RLS must still be intact and unscoped reads must still see zero rows.
    assert_forced_rls_intact(db.store.pool(), "company_settings").await;
    assert_forced_rls_intact(db.store.pool(), "events").await;
    let mut unscoped = db.store.begin_unscoped().await.unwrap();
    let visible: i64 = sqlx::query("SELECT count(*) AS n FROM company_settings")
        .fetch_one(&mut *unscoped)
        .await
        .unwrap()
        .get("n");
    assert_eq!(visible, 0, "unscoped query must see zero rows under forced RLS");
    unscoped.commit().await.unwrap();

    db.cleanup().await;
}

/// Helper to seed a minimal contact, invoice, payment, and voided
/// `payment_applications` row for one company through the app role with
/// `visibooks.company_id` set.
async fn seed_voided_payment_application(
    db: &MigrationTestDb,
    company_id: Uuid,
    contact_name: &str,
    applied_on: NaiveDate,
    voided_at: chrono::DateTime<Utc>,
    explicit_voided_on: Option<NaiveDate>,
) -> Uuid {
    let contact_id = visibooks_store::new_id();
    let invoice_id = visibooks_store::new_id();
    let payment_id = visibooks_store::new_id();
    let app_id = visibooks_store::new_id();
    let created_at = voided_at - chrono::Duration::days(1);

    let mut tx = db.begin_company(company_id).await;
    sqlx::query(
        "INSERT INTO contacts (id, company_id, name, contact_type, created_at, updated_at)
         VALUES ($1, $2, $3, 'customer', $4, $4)",
    )
    .bind(contact_id)
    .bind(company_id)
    .bind(contact_name)
    .bind(created_at)
    .execute(&mut *tx)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO invoices (id, company_id, contact_id, status, issue_date, due_date, total_cents, created_at, updated_at)
         VALUES ($1, $2, $3, 'posted', $4, $4, 10000, $5, $5)",
    )
    .bind(invoice_id)
    .bind(company_id)
    .bind(contact_id)
    .bind(applied_on)
    .bind(created_at)
    .execute(&mut *tx)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO payments (id, company_id, contact_id, received_at, amount_cents, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 10000, $4, $4)",
    )
    .bind(payment_id)
    .bind(company_id)
    .bind(contact_id)
    .bind(created_at)
    .execute(&mut *tx)
    .await
    .unwrap();

    if let Some(voided_on) = explicit_voided_on {
        sqlx::query(
            "INSERT INTO payment_applications (
                 id, company_id, payment_id, invoice_id, amount_cents, applied_on,
                 status, voided_at, voided_on, void_reason, created_at, updated_at
             )
             VALUES ($1, $2, $3, $4, 10000, $5, 'voided', $6, $7, 'Customer refund reversal', $8, $6)",
        )
        .bind(app_id)
        .bind(company_id)
        .bind(payment_id)
        .bind(invoice_id)
        .bind(applied_on)
        .bind(voided_at)
        .bind(voided_on)
        .bind(created_at)
        .execute(&mut *tx)
        .await
        .unwrap();
    } else {
        sqlx::query(
            "INSERT INTO payment_applications (
                 id, company_id, payment_id, invoice_id, amount_cents, applied_on,
                 status, voided_at, void_reason, created_at, updated_at
             )
             VALUES ($1, $2, $3, $4, 10000, $5, 'voided', $6, 'Customer refund reversal', $7, $6)",
        )
        .bind(app_id)
        .bind(company_id)
        .bind(payment_id)
        .bind(invoice_id)
        .bind(applied_on)
        .bind(voided_at)
        .bind(created_at)
        .execute(&mut *tx)
        .await
        .unwrap();
    }

    tx.commit().await.unwrap();
    app_id
}

/// Demonstrates two things using the backfill harness on `#242`'s `voided_on`
/// backfill:
/// 1. Because `20261222032403_242_application_voided_on.sql` (immutable on
///    `main`) did not lift forced RLS around its `UPDATE payment_applications`,
///    seeding voided rows for two companies before `#242` causes `#242` to fail
///    loudly on `payment_applications_lifecycle_consistency` — confirming both
///    that the harness catches real forced-RLS backfill bugs and that no DB
///    that ran `#242` could have silently missed voided rows.
/// 2. Running the same `voided_on = GREATEST((voided_at AT TIME ZONE 'UTC')::date, applied_on)`
///    backfill through `visibooks_without_forced_rls` reaches voided rows in
///    both companies and leaves forced RLS intact.
#[tokio::test]
async fn backfill_242_voided_on_caught_by_harness_and_reaches_both_companies_with_helper() {
    // Part 1: #242 on main fails loudly when voided rows exist in two companies.
    {
        let Some(db) = MigrationTestDb::before(MIGRATION_242_VOIDED_ON).await else {
            return;
        };
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let pinecrest = db.seed_company("Pinecrest Consulting", now).await;
        let redwood = db.seed_company("Redwood Supply Co", now).await;

        seed_voided_payment_application(
            &db,
            pinecrest,
            "Meadowlark Studio",
            NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
            Utc.with_ymd_and_hms(2026, 1, 20, 15, 0, 0).unwrap(),
            None,
        )
        .await;
        seed_voided_payment_application(
            &db,
            redwood,
            "Riverbend Builders",
            NaiveDate::from_ymd_opt(2026, 1, 25).unwrap(),
            Utc.with_ymd_and_hms(2026, 1, 20, 15, 0, 0).unwrap(),
            None,
        )
        .await;

        let err = db
            .run_to(MIGRATION_242_VOIDED_ON)
            .await
            .expect_err("#242 without lifting forced RLS must fail on CHECK constraint when voided rows exist");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("payment_applications_lifecycle_consistency"),
            "expected payment_applications_lifecycle_consistency check violation, got: {msg}"
        );

        db.cleanup().await;
    }

    // Part 2: Running the exact #242 voided_on formula through `visibooks_without_forced_rls`
    // reaches voided rows in both companies cleanly.
    {
        let Some(db) = MigrationTestDb::before(MIGRATION_291_WITHOUT_FORCED_RLS).await else {
            return;
        };
        db.run_remaining().await.expect("apply #291 helper migration");

        let now = Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap();
        let maple = db.seed_company("Maple Works", now).await;
        let summit = db.seed_company("Summit Logistics", now).await;

        // Maple: voided_at (Jan 20) > applied_on (Jan 10) -> GREATEST should pick Jan 20.
        // Seed initial voided_on = Jan 10 (stale) so we verify the backfill updates it.
        let maple_app = seed_voided_payment_application(
            &db,
            maple,
            "Bluejay Retail",
            NaiveDate::from_ymd_opt(2026, 1, 10).unwrap(),
            Utc.with_ymd_and_hms(2026, 1, 20, 15, 0, 0).unwrap(),
            Some(NaiveDate::from_ymd_opt(2026, 1, 10).unwrap()),
        )
        .await;
        // Summit: applied_on (Jan 25) > voided_at (Jan 20) -> GREATEST should pick Jan 25.
        // Seed initial voided_on = Feb 10 (stale) so we verify the backfill updates it.
        let summit_app = seed_voided_payment_application(
            &db,
            summit,
            "Granite Depot",
            NaiveDate::from_ymd_opt(2026, 1, 25).unwrap(),
            Utc.with_ymd_and_hms(2026, 1, 20, 15, 0, 0).unwrap(),
            Some(NaiveDate::from_ymd_opt(2026, 2, 10).unwrap()),
        )
        .await;

        // Run as unscoped app role (same conditions as a migration).
        sqlx::query(
            "SELECT visibooks_without_forced_rls(
                 'payment_applications',
                 $$
                     ALTER TABLE payment_applications DISABLE TRIGGER payment_applications_guard_append_only_trigger;
                     UPDATE payment_applications
                     SET voided_on = GREATEST((voided_at AT TIME ZONE 'UTC')::date, applied_on)
                     WHERE status = 'voided';
                     ALTER TABLE payment_applications ENABLE TRIGGER payment_applications_guard_append_only_trigger;
                 $$
             )",
        )
        .execute(db.store.pool())
        .await
        .expect("run #242-style voided_on backfill via visibooks_without_forced_rls");

        for (company, app_id, expected_date, label) in [
            (
                maple,
                maple_app,
                NaiveDate::from_ymd_opt(2026, 1, 20).unwrap(),
                "Maple Works (voided_at > applied_on)",
            ),
            (
                summit,
                summit_app,
                NaiveDate::from_ymd_opt(2026, 1, 25).unwrap(),
                "Summit Logistics (applied_on > voided_at)",
            ),
        ] {
            let mut tx = db.begin_company(company).await;
            let got: NaiveDate = sqlx::query("SELECT voided_on FROM payment_applications WHERE id = $1")
                .bind(app_id)
                .fetch_one(&mut *tx)
                .await
                .unwrap()
                .get("voided_on");
            assert_eq!(got, expected_date, "{label}");
            tx.commit().await.unwrap();
        }

        assert_forced_rls_intact(db.store.pool(), "payment_applications").await;
        db.cleanup().await;
    }
}

#[tokio::test]
async fn without_forced_rls_restores_rls_on_error_and_validates_inputs() {
    let Some(db) = MigrationTestDb::before(MIGRATION_291_WITHOUT_FORCED_RLS).await else {
        return;
    };
    db.run_remaining().await.expect("apply #291 helper migration");

    let now = Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap();
    let alpha = db.seed_company("Alpha Timber", now).await;
    let beta = db.seed_company("Beta Hardware", now).await;

    for company in [alpha, beta] {
        let mut tx = db.begin_company(company).await;
        sqlx::query(
            "INSERT INTO company_settings (company_id, autopilot_enabled, created_at, updated_at)
             VALUES ($1, true, $2, $2)",
        )
        .bind(company)
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // 1. Multi-table helper reaches both companies across both tables.
    {
        let mut tx = db.begin_company(beta).await;
        sqlx::query(
            "INSERT INTO events (company_id, kind, entity_id, actor_kind, actor_id, command, payload, created_at)
             VALUES ($1, 'settings.updated', $1, 'person', $2, 'settings.update', $3, $4)",
        )
        .bind(beta)
        .bind(visibooks_store::new_id())
        .bind(json!({ "changes": { "autopilot_enabled": { "to": true } } }))
        .bind(now)
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    sqlx::query(
        "SELECT visibooks_without_forced_rls_tables(
             ARRAY['company_settings', 'events']::regclass[],
             $$
                 UPDATE company_settings cs
                 SET autopilot_enabled = false
                 WHERE NOT EXISTS (
                     SELECT 1 FROM events e
                     WHERE e.company_id = cs.company_id
                       AND e.kind = 'settings.updated'
                 )
             $$
         )",
    )
    .execute(db.store.pool())
    .await
    .expect("multi-table helper backfill");

    for (company, expected) in [(alpha, false), (beta, true)] {
        let mut tx = db.begin_company(company).await;
        let enabled: bool = sqlx::query("SELECT autopilot_enabled FROM company_settings WHERE company_id = $1")
            .bind(company)
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("autopilot_enabled");
        assert_eq!(enabled, expected);
        tx.commit().await.unwrap();
    }

    // 2. When `stmt` raises an error caught in the SAME transaction, both the
    //    partial write and NO FORCE are rolled back so FORCE RLS remains active.
    {
        let mut tx = db.store.begin_unscoped().await.unwrap();
        sqlx::query(
            "DO $$
             BEGIN
                 PERFORM visibooks_without_forced_rls(
                     'company_settings',
                     'UPDATE company_settings SET autopilot_enabled = true; SELECT 1 / 0;'
                 );
                 RAISE EXCEPTION 'expected division_by_zero';
             EXCEPTION WHEN division_by_zero THEN
                 NULL;
             END $$",
        )
        .execute(&mut *tx)
        .await
        .expect("caught error inside same transaction");

        let rls_row = sqlx::query(
            "SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE oid = 'company_settings'::regclass",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(rls_row.get::<bool, _>("relrowsecurity"));
        assert!(
            rls_row.get::<bool, _>("relforcerowsecurity"),
            "FORCE RLS must remain active in the same transaction after a caught error"
        );

        let visible: i64 = sqlx::query("SELECT count(*) AS n FROM company_settings")
            .fetch_one(&mut *tx)
            .await
            .unwrap()
            .get("n");
        assert_eq!(visible, 0, "unscoped SELECT must still see 0 rows in same transaction");
        tx.commit().await.unwrap();

        // Alpha's autopilot_enabled must still be false (partial update rolled back).
        let mut alpha_tx = db.begin_company(alpha).await;
        let enabled: bool = sqlx::query("SELECT autopilot_enabled FROM company_settings WHERE company_id = $1")
            .bind(alpha)
            .fetch_one(&mut *alpha_tx)
            .await
            .unwrap()
            .get("autopilot_enabled");
        assert!(!enabled, "partial write before error must have rolled back");
        alpha_tx.commit().await.unwrap();
    }

    // 3. Refuses non-RLS table (`agent_keys`), empty table list, blank statement,
    //    and any statement that tries to DISABLE ROW LEVEL SECURITY.
    let err_non_rls = sqlx::query("SELECT visibooks_without_forced_rls('agent_keys', 'SELECT 1')")
        .execute(db.store.pool())
        .await
        .expect_err("non-RLS table must be rejected");
    assert!(
        err_non_rls
            .to_string()
            .contains("does not have forced row-level security enabled"),
        "unexpected error: {err_non_rls}"
    );

    let err_empty = sqlx::query("SELECT visibooks_without_forced_rls_tables(ARRAY[]::regclass[], 'SELECT 1')")
        .execute(db.store.pool())
        .await
        .expect_err("empty table array must be rejected");
    assert!(err_empty.to_string().contains("at least one table"), "{err_empty}");

    let err_blank = sqlx::query("SELECT visibooks_without_forced_rls('company_settings', '   ')")
        .execute(db.store.pool())
        .await
        .expect_err("blank SQL must be rejected");
    assert!(err_blank.to_string().contains("non-empty SQL statement"), "{err_blank}");

    let err_disable = sqlx::query(
        "SELECT visibooks_without_forced_rls(
             'company_settings',
             'ALTER TABLE company_settings DISABLE ROW LEVEL SECURITY'
         )",
    )
    .execute(db.store.pool())
    .await
    .expect_err("statement disabling RLS must be rejected and rolled back");
    assert!(
        err_disable.to_string().contains("lost forced row-level security"),
        "{err_disable}"
    );
    assert_forced_rls_intact(db.store.pool(), "company_settings").await;
    assert_forced_rls_intact(db.store.pool(), "events").await;

    db.cleanup().await;
}
