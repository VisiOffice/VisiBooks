//! Integration tests for importing Rails `books_reminder_policies`,
//! `books_reminder_steps`, and `books_invoice_reminders` (and linking
//! `books_invoices.reminder_policy_id`) via `visibooks-import-rails`.
//!
//! All company, contact, policy, and invoice fixtures are invented.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::reminder::{ReminderSeverity, ReminderStatus};
use visibooks_import_rails::importers::invoices::RAILS_TABLE_INVOICES;
use visibooks_import_rails::importers::reminders::{
    RAILS_TABLE_INVOICE_REMINDERS, RAILS_TABLE_REMINDER_POLICIES, RAILS_TABLE_REMINDER_STEPS,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, invoices, reminders};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(79_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 20, 12, 0, 0).unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

struct TestDb {
    url: String,
    store: Store,
    pool: PgPool,
}

#[allow(clippy::await_holding_lock)]
async fn setup_db() -> Option<TestDb> {
    let base = match std::env::var("TEST_DATABASE_URL") {
        Ok(v) => v,
        Err(_) => {
            println!("skipping: TEST_DATABASE_URL is not set");
            return None;
        }
    };

    let url = DB_URL
        .get_or_init(|| {
            let name = format!(
                "vbimp_reminders_{}_{}",
                std::process::id(),
                Utc::now().timestamp_millis()
            );
            let (prefix, _) = base.rsplit_once('/').expect("TEST_DATABASE_URL ends in /<db>");
            Some(format!("{prefix}/{name}"))
        })
        .clone()?;

    {
        let mut init = INITIALIZED.lock().unwrap_or_else(|e| e.into_inner());
        if !*init {
            let name = url.rsplit_once('/').unwrap().1;
            let admin = PgPool::connect(&base).await.expect("connect TEST_DATABASE_URL");
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                .execute(&admin)
                .await
                .expect("create test database");
            admin.close().await;

            let store = Store::connect(&url).await.expect("migrate target database");
            create_fake_rails_schema(store.pool()).await;
            *init = true;
        }
    }

    let store = Store::connect(&url).await.expect("connect test database");
    let pool = PgPool::connect(&url).await.expect("connect rails pool");
    Some(TestDb { url, store, pool })
}

async fn create_fake_rails_schema(pool: &PgPool) {
    let ddl = [
        "CREATE SCHEMA IF NOT EXISTS rails",
        "CREATE TABLE IF NOT EXISTS rails.teams (
            id bigint PRIMARY KEY,
            name varchar NOT NULL,
            slug varchar NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            fiscal_year_start_month integer NOT NULL DEFAULT 1,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.users (
            id bigint PRIMARY KEY,
            email varchar NOT NULL,
            name varchar,
            slug varchar NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.memberships (
            id bigint PRIMARY KEY,
            team_id bigint NOT NULL,
            user_id bigint NOT NULL,
            role integer NOT NULL,
            books_role integer,
            books_scopes text[],
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_contacts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            contact_type integer NOT NULL DEFAULT 0,
            email varchar,
            email_recipients text[] DEFAULT '{}'::text[],
            phone varchar,
            billing_address jsonb DEFAULT '{}'::jsonb,
            tax_id text,
            is_1099_eligible boolean NOT NULL DEFAULT false,
            default_expense_account_id bigint,
            archived_at timestamp,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_reminder_policies (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            is_default boolean NOT NULL DEFAULT false,
            active boolean NOT NULL DEFAULT true,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_reminder_steps (
            id bigint PRIMARY KEY,
            reminder_policy_id bigint NOT NULL,
            position integer NOT NULL,
            offset_days integer NOT NULL,
            severity integer NOT NULL DEFAULT 0,
            subject_template varchar NOT NULL,
            body_template text,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_invoices (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            contact_id bigint NOT NULL,
            invoice_number varchar,
            status integer NOT NULL DEFAULT 0,
            issue_date date NOT NULL,
            due_date date NOT NULL,
            currency varchar NOT NULL DEFAULT 'USD',
            subtotal_cents bigint NOT NULL DEFAULT 0,
            discount_cents bigint NOT NULL DEFAULT 0,
            tax_cents bigint NOT NULL DEFAULT 0,
            tax_rate_bps integer,
            total_cents bigint NOT NULL DEFAULT 0,
            amount_paid_cents bigint NOT NULL DEFAULT 0,
            balance_due_cents bigint NOT NULL DEFAULT 0,
            notes text,
            journal_entry_id bigint,
            posted_at timestamp,
            voided_at timestamp,
            last_sent_at timestamp,
            payment_token varchar,
            reminder_policy_id bigint,
            reminders_paused boolean NOT NULL DEFAULT false,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_invoice_lines (
            id bigint PRIMARY KEY,
            invoice_id bigint NOT NULL,
            position integer NOT NULL DEFAULT 0,
            description text,
            quantity numeric(12, 4) NOT NULL DEFAULT 1.0000,
            unit_price_cents bigint NOT NULL DEFAULT 0,
            amount_cents bigint NOT NULL DEFAULT 0,
            tax_rate_id bigint,
            tax_rate_bps_snapshot integer,
            tax_amount_cents bigint NOT NULL DEFAULT 0,
            service_id bigint,
            revenue_account_id bigint,
            segment_id bigint,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_invoice_reminders (
            id bigint PRIMARY KEY,
            invoice_id bigint NOT NULL,
            reminder_step_id bigint NOT NULL,
            scheduled_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            sent_at timestamp,
            suppression_reason varchar,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

fn opts_for(db: &TestDb, team_id: i64, dry_run: bool) -> ImportOptions {
    ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_policies_steps_invoice_links_and_reminders_with_flags_and_idempotency() {
    let Some(db) = setup_db().await else {
        return;
    };
    let now = fixed_now().naive_utc();
    let team_id = next_id();
    let contact_id = next_id();
    let policy_default_id = next_id();
    let policy_dup_default_id = next_id();
    let policy_custom_id = next_id();
    let policy_blank_name_id = next_id();

    let step1_id = next_id();
    let step2_id = next_id();
    let step3_id = next_id();
    let step4_id = next_id();
    let step_bad_sev_id = next_id();

    let inv_id = next_id();
    let line_id = next_id();
    let rem_sent_id = next_id();
    let rem_pending_id = next_id();
    let rem_skipped_id = next_id();
    let rem_suppressed_id = next_id();
    let rem_dup_step_id = next_id();
    let rem_bad_status_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Northwind Supply Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("northwind-{team_id}"))
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts (id, owner_type, owner_id, name, contact_type, email, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Meadowbrook Landscaping', 0, 'billing@meadowbrook.test', $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // Valid default policy, colliding second default, valid non-default, and blank-name policy.
    for (pid, name, is_def, active) in [
        (policy_default_id, "Default AR Policy", true, true),
        (policy_dup_default_id, "Conflicting Second Default", true, true),
        (policy_custom_id, "Custom Gentle", false, false),
        (policy_blank_name_id, "   ", false, true),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_reminder_policies (id, owner_type, owner_id, name, is_default, active, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $6)",
        )
        .bind(pid)
        .bind(team_id)
        .bind(name)
        .bind(is_def)
        .bind(active)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // 4 valid steps + 1 bad severity step.
    for (sid, pos, off, sev, subj, body) in [
        (step1_id, 1, -3, 0, "Upcoming {{invoice_number}}", Some("Body 1")),
        (step2_id, 2, 0, 1, "Due today {{invoice_number}}", Some("Body 2")),
        (step3_id, 3, 5, 2, "Past due {{invoice_number}}", None),
        (
            step4_id,
            4,
            14,
            3,
            "Final notice {{invoice_number}}",
            Some("Final body"),
        ),
        (step_bad_sev_id, 5, 30, 99, "Bad severity", None),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_reminder_steps (id, reminder_policy_id, position, offset_days, severity, subject_template, body_template, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(sid)
        .bind(policy_default_id)
        .bind(pos)
        .bind(off)
        .bind(sev)
        .bind(subj)
        .bind(body)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_invoices (
            id, owner_type, owner_id, contact_id, invoice_number, status, issue_date, due_date,
            currency, subtotal_cents, total_cents, amount_paid_cents, balance_due_cents,
            posted_at, reminder_policy_id, reminders_paused, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, 'INV-00010', 1, $4, $5, 'USD', 50000, 50000, 0, 50000, $6, $7, false, $6, $6)",
    )
    .bind(inv_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(d(2026, 8, 1))
    .bind(d(2026, 8, 31))
    .bind(now)
    .bind(policy_default_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_invoice_lines (id, invoice_id, position, description, quantity, unit_price_cents, amount_cents, created_at, updated_at)
         VALUES ($1, $2, 1, 'Seasonal service', 1.0000, 50000, 50000, $3, $3)",
    )
    .bind(line_id)
    .bind(inv_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4 valid reminders across all statuses + 1 duplicate (invoice, step) + 1 bad status.
    for (rid, sid, sched, status, sent_at, reason) in [
        (rem_sent_id, step1_id, d(2026, 8, 28), 1, Some(now), None),
        (rem_pending_id, step2_id, d(2026, 8, 31), 0, None, None),
        (rem_skipped_id, step3_id, d(2026, 9, 5), 2, None, Some("no_recipients")),
        (
            rem_suppressed_id,
            step4_id,
            d(2026, 9, 14),
            3,
            None,
            Some("manually_paused"),
        ),
        (rem_dup_step_id, step1_id, d(2026, 8, 29), 0, None, None),
        (rem_bad_status_id, step2_id, d(2026, 9, 1), 99, None, None),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_invoice_reminders (id, invoice_id, reminder_step_id, scheduled_date, status, sent_at, suppression_reason, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(rid)
        .bind(inv_id)
        .bind(sid)
        .bind(sched)
        .bind(status)
        .bind(sent_at)
        .bind(reason)
        .bind(now)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // Dry run rolls back everything.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    assert!(dry.dry_run);
    let pol_rep = dry.table(RAILS_TABLE_REMINDER_POLICIES).unwrap();
    assert_eq!(pol_rep.imported, 2);
    assert_eq!(pol_rep.skipped, 2);

    // Real run imports all valid rows and flags/skips invalid rows without aborting.
    let report = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let company_id = report.company_id;

    let pol_rep = report.table(RAILS_TABLE_REMINDER_POLICIES).unwrap();
    assert_eq!(pol_rep.imported, 2);
    assert_eq!(pol_rep.skipped, 2);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_REMINDER_POLICIES && f.code == "duplicate_default_policy")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_REMINDER_POLICIES && f.code == "empty_name")
    );

    let step_rep = report.table(RAILS_TABLE_REMINDER_STEPS).unwrap();
    assert_eq!(step_rep.imported, 4);
    assert_eq!(step_rep.skipped, 1);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_REMINDER_STEPS && f.code == "unknown_severity")
    );

    let inv_rep = report.table(RAILS_TABLE_INVOICES).unwrap();
    assert_eq!(inv_rep.imported, 1);

    let rem_rep = report.table(RAILS_TABLE_INVOICE_REMINDERS).unwrap();
    assert_eq!(rem_rep.imported, 4);
    assert_eq!(rem_rep.skipped, 2);
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVOICE_REMINDERS && f.code == "duplicate_invoice_step")
    );
    assert!(
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVOICE_REMINDERS && f.code == "unknown_status")
    );

    // Verify stored records inside company RLS.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let policies = reminders::list_policies(&mut tx).await.unwrap();
    assert_eq!(policies.len(), 2);
    let def_policy = reminders::get_default_policy(&mut tx, true).await.unwrap().unwrap();
    assert_eq!(def_policy.name, "Default AR Policy");

    let steps = reminders::list_steps_for_policy(&mut tx, def_policy.id).await.unwrap();
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[0].severity, ReminderSeverity::Friendly);
    assert_eq!(steps[0].offset_days, -3);
    assert_eq!(steps[0].body_template.as_deref(), Some("Body 1"));
    assert_eq!(steps[3].severity, ReminderSeverity::FinalNotice);

    let invs = invoices::list(&mut tx, Default::default()).await.unwrap();
    assert_eq!(invs.len(), 1);
    assert_eq!(invs[0].invoice.reminder_policy_id, Some(def_policy.id));

    let inv_rems = reminders::list_reminders_for_invoice(&mut tx, invs[0].invoice.id)
        .await
        .unwrap();
    assert_eq!(inv_rems.len(), 4);
    assert_eq!(inv_rems[0].reminder.status, ReminderStatus::Sent);
    assert!(inv_rems[0].reminder.sent_at.is_some());
    assert_eq!(inv_rems[1].reminder.status, ReminderStatus::Pending);
    assert_eq!(inv_rems[2].reminder.status, ReminderStatus::Skipped);
    assert_eq!(
        inv_rems[2].reminder.suppression_reason.as_deref(),
        Some("no_recipients")
    );
    assert_eq!(inv_rems[3].reminder.status, ReminderStatus::Suppressed);
    assert_eq!(
        inv_rems[3].reminder.suppression_reason.as_deref(),
        Some("manually_paused")
    );
    tx.rollback().await.unwrap();

    // Idempotent re-run: all imported rows are unchanged (0 inserted, 0 updated)!
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let pol_re = rerun.table(RAILS_TABLE_REMINDER_POLICIES).unwrap();
    assert_eq!(pol_re.imported, 0);
    assert_eq!(pol_re.updated, 0);
    let step_re = rerun.table(RAILS_TABLE_REMINDER_STEPS).unwrap();
    assert_eq!(step_re.imported, 0);
    assert_eq!(step_re.updated, 0);
    let rem_re = rerun.table(RAILS_TABLE_INVOICE_REMINDERS).unwrap();
    assert_eq!(rem_re.imported, 0);
    assert_eq!(rem_re.updated, 0);
}
