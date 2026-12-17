//! Integration tests for importing Rails `books_reconciliations` and
//! `books_reconciliation_items` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::json;
use sqlx::PgPool;
use visibooks_domain::Cents;
use visibooks_domain::reconciliation::{
    ReconciliationItemLifecycle, ReconciliationSourceKind, ReconciliationStatus, StaleReason,
};
use visibooks_import_rails::importers::reconciliations::{
    RAILS_TABLE_RECONCILIATION_ITEMS, RAILS_TABLE_RECONCILIATIONS,
};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, reconciliations};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(60_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap()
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
            let name = format!("vbimp_recon_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            role integer NOT NULL DEFAULT 0,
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
        "CREATE TABLE IF NOT EXISTS rails.books_periods (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            start_date date NOT NULL,
            end_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_journal_entries (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            period_id bigint NOT NULL,
            entry_date date NOT NULL,
            memo text,
            status integer NOT NULL DEFAULT 0,
            entry_type integer NOT NULL DEFAULT 0,
            source integer NOT NULL DEFAULT 0,
            kind varchar NOT NULL DEFAULT 'normal',
            contact_id bigint,
            created_by_user_id bigint,
            posted_at timestamp,
            reversal_of_id bigint,
            reversed_by_id bigint,
            adjusts_entry_id bigint,
            adjustment_reason text,
            edit_revision bigint NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_journal_lines (
            id bigint PRIMARY KEY,
            journal_entry_id bigint NOT NULL,
            account_id bigint NOT NULL,
            debit_amount_minor bigint NOT NULL DEFAULT 0,
            credit_amount_minor bigint NOT NULL DEFAULT 0,
            memo text,
            position integer,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_reconciliations (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            account_id bigint NOT NULL,
            period_id bigint NOT NULL,
            end_date date NOT NULL,
            ending_balance_minor bigint NOT NULL DEFAULT 0,
            status integer NOT NULL DEFAULT 0,
            source_kind integer NOT NULL DEFAULT 0,
            stale_reason varchar,
            snapshot_at timestamp,
            snapshot_balance_minor bigint,
            statement_document_id bigint,
            completed_at timestamp,
            completed_by_user_id bigint,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_reconciliation_items (
            id bigint PRIMARY KEY,
            reconciliation_id bigint NOT NULL,
            journal_line_id bigint,
            journal_line_reference_id bigint,
            journal_line_snapshot jsonb NOT NULL DEFAULT '{}'::jsonb,
            cleared_on date,
            lifecycle_status integer NOT NULL DEFAULT 0,
            created_by_user_id bigint,
            ended_by_user_id bigint,
            ended_at timestamp,
            end_reason varchar,
            mutation_decision_id bigint,
            evidence jsonb NOT NULL DEFAULT '{}'::jsonb,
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
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        dry_run,
        now: fixed_now(),
    }
}

#[tokio::test]
async fn imports_reconciliations_and_items_handles_conflicts_bad_rows_and_idempotency() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now().naive_utc();
    let team_id = next_id();
    let other_team_id = next_id();
    let user_id = next_id();
    let membership_id = next_id();
    let bank_id = next_id();
    let rev_id = next_id();
    let jan_period_id = next_id();
    let feb_period_id = next_id();
    let mar_period_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, created_at, updated_at)
         VALUES ($1, 'Recon Co', $2, $3, $3), ($4, 'Other Co', $5, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("recon-{team_id}"))
    .bind(now)
    .bind(other_team_id)
    .bind(format!("other-{other_team_id}"))
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Alice Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("alice-{user_id}@example.test"))
    .bind(format!("alice-{user_id}"))
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, 4, $4, $4)",
    )
    .bind(membership_id)
    .bind(team_id)
    .bind(user_id)
    .bind(now)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_accounts
             (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active, created_at, updated_at)
         VALUES
             ($1, 'Team', $2, '1010', 'Checking', 0, 'bank', 0, true, $3, $3),
             ($4, 'Team', $2, '4010', 'Revenue', 3, 'income', 1, true, $3, $3)",
    )
    .bind(bank_id)
    .bind(team_id)
    .bind(now)
    .bind(rev_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_periods
             (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES
             ($1, 'Team', $2, 'January 2026', '2026-01-01', '2026-01-31', 0, $3, $3),
             ($4, 'Team', $2, 'February 2026', '2026-02-01', '2026-02-28', 0, $3, $3),
             ($5, 'Team', $2, 'March 2026', '2026-03-01', '2026-03-31', 0, $3, $3)",
    )
    .bind(jan_period_id)
    .bind(team_id)
    .bind(now)
    .bind(feb_period_id)
    .bind(mar_period_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Two posted journal entries (Jan and Feb) with bank lines.
    let je_jan = next_id();
    let jl_jan_bank = next_id();
    let jl_jan_rev = next_id();
    let je_feb = next_id();
    let jl_feb_bank = next_id();
    let jl_feb_rev = next_id();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries
             (id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type, source, kind, posted_at, created_at, updated_at)
         VALUES
             ($1, 'Team', $2, $3, '2026-01-15', 'Jan Deposit', 1, 0, 0, 'normal', $4, $4, $4),
             ($5, 'Team', $2, $6, '2026-02-15', 'Feb Deposit', 1, 0, 0, 'normal', $4, $4, $4)",
    )
    .bind(je_jan)
    .bind(team_id)
    .bind(jan_period_id)
    .bind(now)
    .bind(je_feb)
    .bind(feb_period_id)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_lines
             (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, memo, position, created_at, updated_at)
         VALUES
             ($1, $2, $3, 10000, 0, 'Jan Deposit', 0, $4, $4),
             ($5, $2, $6, 0, 10000, 'Jan Deposit', 1, $4, $4),
             ($7, $8, $3, 25000, 0, 'Feb Deposit', 0, $4, $4),
             ($9, $8, $6, 0, 25000, 'Feb Deposit', 1, $4, $4)",
    )
    .bind(jl_jan_bank)
    .bind(je_jan)
    .bind(bank_id)
    .bind(now)
    .bind(jl_jan_rev)
    .bind(rev_id)
    .bind(jl_feb_bank)
    .bind(je_feb)
    .bind(jl_feb_rev)
    .execute(&db.pool)
    .await
    .unwrap();

    // Reconciliations:
    // 1. Jan: completed (status=1, source_kind=1 pdf_statement)
    // 2. Feb: draft (status=0, source_kind=2 feed_balance_snapshot)
    // 3. Mar: invalidated (status=3, stale_reason=period_reopened)
    // 4. Bad row: unknown status=99 (flagged & skipped)
    let recon_jan = next_id();
    let recon_feb = next_id();
    let recon_mar = next_id();
    let recon_bad = next_id();

    sqlx::query(
        "INSERT INTO rails.books_reconciliations
             (id, owner_type, owner_id, account_id, period_id, end_date, ending_balance_minor,
              status, source_kind, stale_reason, snapshot_at, snapshot_balance_minor,
              statement_document_id, completed_at, completed_by_user_id, created_at, updated_at)
         VALUES
             ($1, 'Team', $2, $3, $4, '2026-01-31', 10000, 1, 1, NULL, NULL, NULL, 777, $5, $6, $5, $5),
             ($7, 'Team', $2, $3, $8, '2026-02-28', 35000, 0, 2, NULL, $5, 35000, NULL, NULL, NULL, $5, $5),
             ($9, 'Team', $2, $3, $10, '2026-03-31', 35000, 3, 0, 'period_reopened', NULL, NULL, NULL, $5, $6, $5, $5),
             ($11, 'Team', $2, $3, $4, '2026-01-31', 0, 99, 0, NULL, NULL, NULL, NULL, NULL, NULL, $5, $5)",
    )
    .bind(recon_jan)
    .bind(team_id)
    .bind(bank_id)
    .bind(jan_period_id)
    .bind(now)
    .bind(user_id)
    .bind(recon_feb)
    .bind(feb_period_id)
    .bind(recon_mar)
    .bind(mar_period_id)
    .bind(recon_bad)
    .execute(&db.pool)
    .await
    .unwrap();

    // Items:
    // - item_jan_active: Jan completed claims jl_jan_bank
    // - item_feb_active: Feb draft claims jl_feb_bank
    // - item_feb_stale_collision: Feb draft ALSO has an active item for jl_jan_bank (should become reversed history!)
    // - item_jan_history: detached reversed historical item (journal_line_id NULL)
    // - item_bad_unmapped: active item pointing at nonexistent journal line (flagged & skipped)
    let item_jan_active = next_id();
    let item_feb_active = next_id();
    let item_feb_collision = next_id();
    let item_jan_history = next_id();
    let item_bad_unmapped = next_id();

    sqlx::query(
        "INSERT INTO rails.books_reconciliation_items
             (id, reconciliation_id, journal_line_id, journal_line_reference_id, journal_line_snapshot,
              cleared_on, lifecycle_status, created_by_user_id, ended_by_user_id, ended_at, end_reason,
              evidence, created_at, updated_at)
         VALUES
             ($1, $2, $3, $3, $4, '2026-01-15', 0, $5, NULL, NULL, NULL, '{}'::jsonb, $6, $6),
             ($7, $8, $9, $9, $10, '2026-02-15', 0, $5, NULL, NULL, NULL, '{}'::jsonb, $6, $6),
             ($11, $8, $3, $3, $4, '2026-01-15', 0, $5, NULL, NULL, NULL, '{}'::jsonb, $6, $6),
             ($12, $2, NULL, $3, $4, '2026-01-15', 1, $5, $5, $6, 'manually_uncleared', '{}'::jsonb, $6, $6),
             ($13, $8, 999999999, 999999999, '{}'::jsonb, '2026-02-15', 0, $5, NULL, NULL, NULL, '{}'::jsonb, $6, $6)",
    )
    .bind(item_jan_active)
    .bind(recon_jan)
    .bind(jl_jan_bank)
    .bind(json!({"debit_amount_minor": 10000, "credit_amount_minor": 0, "memo": "Jan Deposit"}))
    .bind(user_id)
    .bind(now)
    .bind(item_feb_active)
    .bind(recon_feb)
    .bind(jl_feb_bank)
    .bind(json!({"debit_amount_minor": 25000, "credit_amount_minor": 0, "memo": "Feb Deposit"}))
    .bind(item_feb_collision)
    .bind(item_jan_history)
    .bind(item_bad_unmapped)
    .execute(&db.pool)
    .await
    .unwrap();

    // 1. Dry-run rolls back everything.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    assert!(dry.dry_run);
    let dry_r = dry
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_RECONCILIATIONS)
        .unwrap();
    assert_eq!(dry_r.imported, 3);
    assert_eq!(dry_r.skipped, 1);

    // 2. Real import persists reconciliations and items.
    let rep = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let company_id = rep.company_id;

    let t_recons = rep
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_RECONCILIATIONS)
        .unwrap();
    assert_eq!(t_recons.imported, 3);
    assert_eq!(t_recons.skipped, 1);
    assert!(
        rep.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_RECONCILIATIONS && f.code == "unknown_status")
    );
    assert!(
        rep.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_RECONCILIATIONS && f.code == "statement_document_unmapped")
    );

    let t_items = rep
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_RECONCILIATION_ITEMS)
        .unwrap();
    assert_eq!(t_items.imported, 4);
    assert_eq!(t_items.skipped, 1);
    assert!(
        rep.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_RECONCILIATION_ITEMS && f.code == "unmapped_journal_line")
    );
    assert!(
        rep.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_RECONCILIATION_ITEMS && f.code == "draft_line_already_claimed")
    );

    // Verify rows inside RLS-scoped transaction.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let recon_map = import::all_for_table(&mut tx, company_id, RAILS_TABLE_RECONCILIATIONS)
        .await
        .unwrap();
    let jan_uuid = *recon_map.get(&recon_jan).unwrap();
    let feb_uuid = *recon_map.get(&recon_feb).unwrap();
    let mar_uuid = *recon_map.get(&recon_mar).unwrap();

    let jan_r = reconciliations::get(&mut tx, jan_uuid).await.unwrap().unwrap();
    assert_eq!(jan_r.status, ReconciliationStatus::Completed);
    assert_eq!(jan_r.source_kind, ReconciliationSourceKind::PdfStatement);
    assert_eq!(jan_r.start_date, d(2026, 1, 1));
    assert_eq!(jan_r.end_date, d(2026, 1, 31));
    assert_eq!(jan_r.ending_balance_cents, Cents(10_000));
    assert!(jan_r.completed_at.is_some());
    assert!(jan_r.completed_by.is_some());

    let feb_r = reconciliations::get(&mut tx, feb_uuid).await.unwrap().unwrap();
    assert_eq!(feb_r.status, ReconciliationStatus::Draft);
    assert_eq!(feb_r.source_kind, ReconciliationSourceKind::FeedBalanceSnapshot);
    assert_eq!(feb_r.snapshot_balance_cents, Some(Cents(35_000)));

    let mar_r = reconciliations::get(&mut tx, mar_uuid).await.unwrap().unwrap();
    assert_eq!(mar_r.status, ReconciliationStatus::Invalidated);
    assert_eq!(mar_r.stale_reason, Some(StaleReason::PeriodReopened));
    assert_eq!(mar_r.invalidation_reasons.len(), 1);
    assert_eq!(mar_r.invalidation_reasons[0].code, StaleReason::PeriodReopened);

    // Jan has 1 active item and 1 detached reversed history item.
    let jan_active = reconciliations::list_active_items(&mut tx, jan_uuid).await.unwrap();
    assert_eq!(jan_active.len(), 1);
    let jan_hist = reconciliations::list_item_history(&mut tx, jan_uuid).await.unwrap();
    assert_eq!(jan_hist.len(), 1);
    assert_eq!(jan_hist[0].lifecycle_status, ReconciliationItemLifecycle::Reversed);
    assert!(jan_hist[0].journal_line_id.is_none());
    assert!(jan_hist[0].journal_line_reference_id.is_some());

    // Feb has 1 active item (jl_feb_bank) and 1 auto-reversed collision history item.
    let feb_active = reconciliations::list_active_items(&mut tx, feb_uuid).await.unwrap();
    assert_eq!(feb_active.len(), 1);
    let feb_hist = reconciliations::list_item_history(&mut tx, feb_uuid).await.unwrap();
    assert_eq!(feb_hist.len(), 1);
    assert_eq!(feb_hist[0].lifecycle_status, ReconciliationItemLifecycle::Reversed);
    assert_eq!(
        feb_hist[0].end_reason.as_deref(),
        Some("claimed_by_completed_reconciliation")
    );
    tx.rollback().await.unwrap();

    // 3. Idempotent re-run updates existing rows without duplicating.
    let rep2 = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t_recons2 = rep2
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_RECONCILIATIONS)
        .unwrap();
    assert_eq!(t_recons2.imported, 0);
    assert_eq!(t_recons2.updated, 3);
    let t_items2 = rep2
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_RECONCILIATION_ITEMS)
        .unwrap();
    assert_eq!(t_items2.imported, 0);
    assert_eq!(t_items2.updated, 4);
}
