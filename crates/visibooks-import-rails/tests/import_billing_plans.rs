//! Integration tests for importing Rails `books_billing_plans`,
//! `books_billing_plan_segments`, and `books_scheduled_invoices` via
//! `visibooks-import-rails` (issue #82).

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::billing_plan::{
    BillingFrequency, BillingPlanStatus, DueMode, EscalationPercentage, EscalationType, ScheduledInvoiceStatus,
    SegmentStatus,
};
use visibooks_import_rails::importers::billing_plans::{
    RAILS_TABLE_BILLING_PLAN_SEGMENTS, RAILS_TABLE_BILLING_PLANS, RAILS_TABLE_SCHEDULED_INVOICES,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, billing_plans as store_bp, import};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(82_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 20, 12, 0, 0).unwrap()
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
                "vbimp_billplans_{}_{}",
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
        "CREATE TABLE IF NOT EXISTS rails.books_accounts (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            number varchar NOT NULL,
            name varchar NOT NULL,
            account_type integer NOT NULL,
            sub_type varchar,
            normal_balance integer NOT NULL,
            active boolean NOT NULL DEFAULT true,
            cash_flow_category varchar,
            is_1099_reportable boolean NOT NULL DEFAULT false,
            parent_id bigint,
            counterparty_entity_id bigint,
            faces_owner boolean NOT NULL DEFAULT false,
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
            email_recipients text[] DEFAULT '{}',
            phone varchar,
            billing_address jsonb DEFAULT '{}',
            tax_id varchar,
            is_1099_eligible boolean NOT NULL DEFAULT false,
            default_expense_account_id bigint,
            external_source varchar,
            external_id varchar,
            archived_at timestamp,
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
            default_tax_rate_id bigint,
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
            description varchar NOT NULL,
            quantity numeric(12, 4) NOT NULL DEFAULT 1,
            unit_price_cents bigint NOT NULL,
            amount_cents bigint NOT NULL,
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
        "CREATE TABLE IF NOT EXISTS rails.books_billing_plans (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            contact_id bigint NOT NULL,
            name varchar NOT NULL,
            description text,
            status integer NOT NULL DEFAULT 0,
            effective_start date NOT NULL,
            effective_end date,
            currency varchar NOT NULL DEFAULT 'USD',
            revenue_account_id bigint,
            due_mode varchar NOT NULL DEFAULT 'net_terms',
            net_terms_days integer NOT NULL DEFAULT 30,
            due_day_of_month integer,
            schedule_horizon_months integer NOT NULL DEFAULT 3,
            auto_post_due_invoices boolean NOT NULL DEFAULT false,
            auto_send_posted_invoices boolean NOT NULL DEFAULT false,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_billing_plan_segments (
            id bigint PRIMARY KEY,
            billing_plan_id bigint NOT NULL,
            position integer NOT NULL,
            line_description varchar NOT NULL,
            amount_cents bigint NOT NULL,
            frequency integer NOT NULL DEFAULT 0,
            start_date date NOT NULL,
            end_date date,
            billing_day integer NOT NULL DEFAULT 1,
            status integer NOT NULL DEFAULT 0,
            escalation_type integer NOT NULL DEFAULT 0,
            escalation_amount_cents bigint NOT NULL DEFAULT 0,
            escalation_percentage numeric(8, 4) NOT NULL DEFAULT 0.0,
            escalation_interval_months integer NOT NULL DEFAULT 12,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_scheduled_invoices (
            id bigint PRIMARY KEY,
            billing_plan_id bigint NOT NULL,
            billing_plan_segment_id bigint NOT NULL,
            invoice_id bigint,
            status integer NOT NULL DEFAULT 0,
            scheduled_date date NOT NULL,
            amount_cents bigint NOT NULL,
            line_description varchar NOT NULL,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.expect("create fake rails table");
    }
}

#[tokio::test]
async fn imports_billing_plans_segments_and_scheduled_invoices_idempotently() {
    let Some(db) = setup_db().await else {
        return;
    };
    let _ = &db.url;

    let team_id = next_id();
    let user_id = next_id();
    let rev_acct_id = next_id();
    let contact_id = next_id();
    let invoice_id = next_id();
    let plan_active_id = next_id();
    let plan_bad_contact_id = next_id();
    let seg_active_id = next_id();
    let seg_inactive_id = next_id();
    let seg_bad_amount_id = next_id();
    let si_posted_id = next_id();
    let si_pending_id = next_id();
    let si_skipped_id = next_id();
    let si_bad_status_id = next_id();

    let ts = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Northwind Holdings', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("northwind-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Pat Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("pat-{user_id}@northwind.example"))
    .bind(format!("pat-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 0, 3, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_accounts
            (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, '4000', 'Lease Income', 3, 'income', 1, true, $3, $3)",
    )
    .bind(rev_acct_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_contacts
            (id, owner_type, owner_id, name, contact_type, email, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Beacon Retail LLC', 0, 'ap@beacon.example', $3, $3)",
    )
    .bind(contact_id)
    .bind(team_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_invoices
            (id, owner_type, owner_id, contact_id, invoice_number, status, issue_date, due_date, currency,
             subtotal_cents, discount_cents, tax_cents, total_cents, amount_paid_cents, balance_due_cents,
             created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, 'INV-82001', 1, '2026-01-01', '2026-01-15', 'USD',
                 250000, 0, 0, 250000, 0, 250000, $4, $4)",
    )
    .bind(invoice_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Valid billing plan + one with unmapped contact (should skip & flag)
    sqlx::query(
        "INSERT INTO rails.books_billing_plans
            (id, owner_type, owner_id, contact_id, name, description, status,
             effective_start, effective_end, currency, revenue_account_id,
             due_mode, net_terms_days, due_day_of_month, schedule_horizon_months,
             auto_post_due_invoices, auto_send_posted_invoices, created_at, updated_at)
         VALUES
            ($1, 'Team', $2, $3, 'Suite 400 Lease', 'Annual escalating office lease', 0,
             '2026-01-01', NULL, 'USD', $4,
             'day_of_month', 30, 15, 6, true, true, $5, $5),
            ($6, 'Team', $2, 999999, 'Broken Plan', NULL, 0,
             '2026-01-01', NULL, 'USD', NULL,
             'net_terms', 30, NULL, 3, false, false, $5, $5)",
    )
    .bind(plan_active_id)
    .bind(team_id)
    .bind(contact_id)
    .bind(rev_acct_id)
    .bind(ts)
    .bind(plan_bad_contact_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Segments: active with 3.25% percentage escalation, inactive option term, and one invalid amount (0)
    sqlx::query(
        "INSERT INTO rails.books_billing_plan_segments
            (id, billing_plan_id, position, line_description, amount_cents, frequency,
             start_date, end_date, billing_day, status, escalation_type,
             escalation_amount_cents, escalation_percentage, escalation_interval_months,
             created_at, updated_at)
         VALUES
            ($1, $2, 1, 'Base Suite Rent', 250000, 0,
             '2026-01-01', NULL, 1, 0, 2,
             0, 3.2500, 12, $5, $5),
            ($3, $2, 2, 'Option Renewal Term', 300000, 1,
             '2029-01-01', '2030-12-31', 1, 1, 1,
             10000, 0.0000, 12, $5, $5),
            ($4, $2, 3, 'Zero Amount Bad Row', 0, 0,
             '2026-01-01', NULL, 1, 0, 0,
             0, 0.0000, 12, $5, $5)",
    )
    .bind(seg_active_id)
    .bind(plan_active_id)
    .bind(seg_inactive_id)
    .bind(seg_bad_amount_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Scheduled invoices: posted (linked to invoice), pending, skipped, and bad status
    sqlx::query(
        "INSERT INTO rails.books_scheduled_invoices
            (id, billing_plan_id, billing_plan_segment_id, invoice_id, status,
             scheduled_date, amount_cents, line_description, created_at, updated_at)
         VALUES
            ($1, $2, $3, $4, 1, '2026-01-01', 250000, 'Base Suite Rent', $8, $8),
            ($5, $2, $3, NULL, 0, '2026-02-01', 250000, 'Base Suite Rent', $8, $8),
            ($6, $2, $3, NULL, 2, '2026-03-01', 250000, 'Base Suite Rent', $8, $8),
            ($7, $2, $3, NULL, 99, '2026-04-01', 250000, 'Invalid Status Row', $8, $8)",
    )
    .bind(si_posted_id)
    .bind(plan_active_id)
    .bind(seg_active_id)
    .bind(invoice_id)
    .bind(si_pending_id)
    .bind(si_skipped_id)
    .bind(si_bad_status_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        dry_run: false,
        now: fixed_now(),
    };

    // Dry run rolls back everything cleanly.
    let dry_report = run_import_on_pools(
        &db.pool,
        &db.store,
        &ImportOptions {
            dry_run: true,
            ..opts.clone()
        },
        default_importers(),
    )
    .await
    .expect("dry run should succeed");
    assert_eq!(dry_report.table(RAILS_TABLE_BILLING_PLANS).unwrap().imported, 1);
    assert_eq!(dry_report.table(RAILS_TABLE_BILLING_PLANS).unwrap().skipped, 1);

    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import should succeed");

    let plans_table = report.table(RAILS_TABLE_BILLING_PLANS).unwrap();
    assert_eq!(plans_table.imported, 1);
    assert_eq!(plans_table.skipped, 1);

    let segs_table = report.table(RAILS_TABLE_BILLING_PLAN_SEGMENTS).unwrap();
    assert_eq!(segs_table.imported, 2);
    assert_eq!(segs_table.skipped, 1);

    let si_table = report.table(RAILS_TABLE_SCHEDULED_INVOICES).unwrap();
    assert_eq!(si_table.imported, 3);
    assert_eq!(si_table.skipped, 1);

    let flag_codes: Vec<(&str, &str)> = report
        .flagged
        .iter()
        .map(|f| (f.table.as_str(), f.code.as_str()))
        .collect();
    assert!(flag_codes.contains(&(RAILS_TABLE_BILLING_PLANS, "missing_contact")));
    assert!(flag_codes.contains(&(RAILS_TABLE_BILLING_PLAN_SEGMENTS, "invalid_amount_cents")));
    assert!(flag_codes.contains(&(RAILS_TABLE_SCHEDULED_INVOICES, "unknown_status")));

    // Verify stored rows & exact values
    let company_id = report.company_id;
    let mut tx = db.store.begin(company_id).await.unwrap();
    let plan_uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_BILLING_PLANS, plan_active_id)
        .await
        .unwrap()
        .unwrap();

    let plan = store_bp::get_plan_by_id(&mut tx, plan_uuid).await.unwrap().unwrap();
    assert_eq!(plan.name, "Suite 400 Lease");
    assert_eq!(plan.status, BillingPlanStatus::Active);
    assert_eq!(plan.due_mode, DueMode::DayOfMonth);
    assert_eq!(plan.due_day_of_month, Some(15));
    assert_eq!(plan.schedule_horizon_months, 6);
    assert!(plan.auto_post_due_invoices);
    assert!(plan.auto_send_posted_invoices);
    assert!(plan.revenue_account_id.is_some());

    let segments = store_bp::list_segments_for_plan(&mut tx, plan_uuid).await.unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0].status, SegmentStatus::Active);
    assert_eq!(segments[0].frequency, BillingFrequency::Monthly);
    assert_eq!(segments[0].escalation_type, EscalationType::Percentage);
    assert_eq!(
        segments[0].escalation_percentage,
        EscalationPercentage::from_ppm(32_500).unwrap()
    );
    assert_eq!(segments[1].status, SegmentStatus::Inactive);
    assert_eq!(segments[1].frequency, BillingFrequency::Quarterly);
    assert_eq!(segments[1].escalation_type, EscalationType::FixedAmount);
    assert_eq!(segments[1].escalation_amount_cents, Cents(10_000));

    let scheduled = store_bp::list_scheduled_invoices(&mut tx, Some(plan_uuid), None)
        .await
        .unwrap();
    assert_eq!(scheduled.len(), 3);
    assert_eq!(scheduled[0].status, ScheduledInvoiceStatus::Posted);
    assert_eq!(
        scheduled[0].scheduled_date,
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
    );
    assert!(scheduled[0].invoice_id.is_some());
    assert_eq!(scheduled[1].status, ScheduledInvoiceStatus::Pending);
    assert_eq!(scheduled[2].status, ScheduledInvoiceStatus::Skipped);
    tx.rollback().await.ok();

    // Second run is idempotent (updates existing rows, inserts 0 new rows).
    let report2 = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("re-import should succeed");
    let plans2 = report2.table(RAILS_TABLE_BILLING_PLANS).unwrap();
    assert_eq!(plans2.imported, 0);
    assert_eq!(plans2.updated, 1);

    let si2 = report2.table(RAILS_TABLE_SCHEDULED_INVOICES).unwrap();
    assert_eq!(si2.imported, 0);
    assert_eq!(si2.updated, 3);
}
