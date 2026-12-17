//! Integration tests for importing Rails `books_items` and
//! `books_inventory_movements` via `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::inventory::{MovementSourceType, StockQuantity};
use visibooks_import_rails::importers::inventory::{RAILS_TABLE_INVENTORY_MOVEMENTS, RAILS_TABLE_ITEMS};
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, inventory};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(70_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 15, 12, 0, 0).unwrap()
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
                "vbimp_inventory_{}_{}",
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
        "CREATE TABLE IF NOT EXISTS rails.books_periods (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            start_date date NOT NULL,
            end_date date NOT NULL,
            status integer NOT NULL DEFAULT 0,
            closed_at timestamp,
            closed_by_user_id bigint,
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
            csv_upload_id bigint,
            created_by_user_id bigint,
            posted_at timestamp,
            posted_by_user_id bigint,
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
            contact_id bigint,
            position integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_segment_types (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            code varchar NOT NULL,
            name varchar NOT NULL,
            position integer NOT NULL DEFAULT 0,
            active boolean NOT NULL DEFAULT true,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_segments (
            id bigint PRIMARY KEY,
            segment_type_id bigint NOT NULL,
            code varchar NOT NULL,
            name varchar NOT NULL,
            parent_id bigint,
            active boolean NOT NULL DEFAULT true,
            status integer NOT NULL DEFAULT 0,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_bills (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            journal_entry_id bigint
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_bill_lines (
            id bigint PRIMARY KEY,
            bill_id bigint NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_items (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            sku varchar,
            base_unit varchar NOT NULL DEFAULT 'each',
            default_cost_cents bigint,
            inventory_account_id bigint,
            cogs_account_id bigint,
            active boolean NOT NULL DEFAULT true,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS rails.books_inventory_movements (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            item_id bigint NOT NULL,
            occurred_on date NOT NULL,
            quantity numeric(12, 4) NOT NULL DEFAULT 0.0,
            value_cents bigint NOT NULL DEFAULT 0,
            unit_cost_snapshot bigint,
            source_type varchar NOT NULL,
            source_id bigint NOT NULL,
            segment_id bigint,
            provisional boolean NOT NULL DEFAULT false,
            reversal_of_id bigint,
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
        dry_run,
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    }
}

async fn seed_company_prereqs(pool: &PgPool, team_id: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
    let t = fixed_now().naive_utc();
    let user_id = next_id();
    let mem_id = next_id();
    let inv_acct = next_id();
    let bank_acct = next_id();
    let cogs_acct = next_id();
    let period_id = next_id();
    let je_bill = next_id();
    let je_issue = next_id();
    let seg_type_id = next_id();
    let seg_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $4)",
    )
    .bind(team_id)
    .bind(format!("Inv Team {team_id}"))
    .bind(format!("inv-team-{team_id}"))
    .bind(t)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Owner', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind(format!("owner-{user_id}"))
    .bind(t)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, books_role, created_at, updated_at)
         VALUES ($1, $2, $3, 0, 2, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(t)
    .execute(pool)
    .await
    .unwrap();

    // Accounts: Inventory (asset/inventory), Bank (asset/bank), COGS (expense/cogs)
    for (id, num, name, atype, sub, nb) in [
        (inv_acct, "1200", "Inventory", 0, "inventory", 0),
        (bank_acct, "1010", "Checking", 0, "bank", 0),
        (cogs_acct, "5000", "Cost of Goods Sold", 4, "cogs", 0),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts
             (id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(id)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(sub)
        .bind(nb)
        .bind(t)
        .execute(pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_periods (id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'March 2026', '2026-03-01', '2026-03-31', 0, $3, $3)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(t)
    .execute(pool)
    .await
    .unwrap();

    for (je_id, dr_acct, cr_acct, amt, date) in [
        (je_bill, inv_acct, bank_acct, 1_200_000i64, d(2026, 3, 6)),
        (je_issue, cogs_acct, inv_acct, 480_000i64, d(2026, 3, 20)),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_journal_entries
             (id, owner_type, owner_id, period_id, entry_date, memo, status, posted_at, created_at, updated_at)
             VALUES ($1, 'Team', $2, $3, $4, 'Stock JE', 1, $5, $5, $5)",
        )
        .bind(je_id)
        .bind(team_id)
        .bind(period_id)
        .bind(date)
        .bind(t)
        .execute(pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO rails.books_journal_lines
             (id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor, position, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 0, 0, $5, $5),
                    ($6, $2, $7, 0, $4, 1, $5, $5)",
        )
        .bind(next_id())
        .bind(je_id)
        .bind(dr_acct)
        .bind(amt)
        .bind(t)
        .bind(next_id())
        .bind(cr_acct)
        .execute(pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_segment_types (id, owner_type, owner_id, code, name, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'job', 'Job', $3, $3)",
    )
    .bind(seg_type_id)
    .bind(team_id)
    .bind(t)
    .execute(pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_segments (id, segment_type_id, code, name, created_at, updated_at)
         VALUES ($1, $2, 'J-1', 'Baker Street', $3, $3)",
    )
    .bind(seg_id)
    .bind(seg_type_id)
    .bind(t)
    .execute(pool)
    .await
    .unwrap();

    (inv_acct, bank_acct, cogs_acct, je_bill, je_issue, seg_id, period_id)
}

#[tokio::test]
async fn imports_items_and_movements_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else {
        return;
    };
    let team_id = next_id();
    let other_team_id = next_id();
    let t = fixed_now().naive_utc();

    let (inv_acct, bank_acct, cogs_acct, je_bill, je_issue, seg_id, _) = seed_company_prereqs(&db.pool, team_id).await;

    // Seed a bill and bill_line pointing at je_bill.
    let bill_id = next_id();
    let bill_line_id = next_id();
    sqlx::query(
        "INSERT INTO rails.books_bills (id, owner_type, owner_id, journal_entry_id) VALUES ($1, 'Team', $2, $3)",
    )
    .bind(bill_id)
    .bind(team_id)
    .bind(je_bill)
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO rails.books_bill_lines (id, bill_id) VALUES ($1, $2)")
        .bind(bill_line_id)
        .bind(bill_id)
        .execute(&db.pool)
        .await
        .unwrap();

    // 1) Good item with accounts, SKU, mixed-case unit, default cost.
    let item_condenser = next_id();
    sqlx::query(
        "INSERT INTO rails.books_items
         (id, owner_type, owner_id, name, sku, base_unit, default_cost_cents, inventory_account_id, cogs_account_id, active, external_source, external_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, '3-ton condenser', 'CD-3T', '  EACH ', 120000, $3, $4, true, 'qbo', 'ext-1', $5, $5)",
    )
    .bind(item_condenser)
    .bind(team_id)
    .bind(inv_acct)
    .bind(cogs_acct)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // 2) Item with bad optional fields (bank acct for stock, negative default cost, blank sku) -> still imports with fields cleared & flagged.
    let item_repaired = next_id();
    sqlx::query(
        "INSERT INTO rails.books_items
         (id, owner_type, owner_id, name, sku, base_unit, default_cost_cents, inventory_account_id, cogs_account_id, active, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Line set', '   ', 'FT', -500, $3, $4, false, $5, $5)",
    )
    .bind(item_repaired)
    .bind(team_id)
    .bind(bank_acct)
    .bind(inv_acct)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // 3) Bad item: blank name -> skipped & flagged.
    let item_blank = next_id();
    sqlx::query(
        "INSERT INTO rails.books_items (id, owner_type, owner_id, name, created_at, updated_at)
         VALUES ($1, 'Team', $2, '   ', $3, $3)",
    )
    .bind(item_blank)
    .bind(team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // 4) Bad item: duplicate SKU -> skipped & flagged.
    let item_dup_sku = next_id();
    sqlx::query(
        "INSERT INTO rails.books_items (id, owner_type, owner_id, name, sku, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Twin condenser', 'CD-3T', $3, $3)",
    )
    .bind(item_dup_sku)
    .bind(team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // 5) Other team's item -> ignored.
    sqlx::query(
        "INSERT INTO rails.books_items (id, owner_type, owner_id, name, sku, created_at, updated_at)
         VALUES ($1, 'Team', $2, 'Stranger', 'CD-3T', $3, $3)",
    )
    .bind(next_id())
    .bind(other_team_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // Movements:
    // a) Receipt from Books::BillLine (deferred source_id, links journal_entry_id via books_bills).
    let mv_receipt = next_id();
    sqlx::query(
        "INSERT INTO rails.books_inventory_movements
         (id, owner_type, owner_id, item_id, occurred_on, quantity, value_cents, unit_cost_snapshot, source_type, source_id, provisional, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-06', 10.0000, 1200000, 120000, 'Books::BillLine', $4, false, $5, $5)",
    )
    .bind(mv_receipt)
    .bind(team_id)
    .bind(item_condenser)
    .bind(bill_line_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // b) Issue from Books::JournalEntry with segment.
    let mv_issue = next_id();
    sqlx::query(
        "INSERT INTO rails.books_inventory_movements
         (id, owner_type, owner_id, item_id, occurred_on, quantity, value_cents, unit_cost_snapshot, source_type, source_id, segment_id, provisional, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-20', -4.0000, -480000, 120000, 'Books::JournalEntry', $4, $5, false, $6, $6)",
    )
    .bind(mv_issue)
    .bind(team_id)
    .bind(item_condenser)
    .bind(je_issue)
    .bind(seg_id)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // c) Reversal of mv_issue (linked via reversal_of_id).
    let mv_reversal = next_id();
    sqlx::query(
        "INSERT INTO rails.books_inventory_movements
         (id, owner_type, owner_id, item_id, occurred_on, quantity, value_cents, unit_cost_snapshot, source_type, source_id, segment_id, provisional, reversal_of_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-25', 4.0000, 480000, 120000, 'Books::JournalEntry', $4, $5, false, $6, $7, $7)",
    )
    .bind(mv_reversal)
    .bind(team_id)
    .bind(item_condenser)
    .bind(je_issue)
    .bind(seg_id)
    .bind(mv_issue)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // d) Bad movement: zero quantity AND zero value -> skipped & flagged.
    let mv_empty = next_id();
    sqlx::query(
        "INSERT INTO rails.books_inventory_movements
         (id, owner_type, owner_id, item_id, occurred_on, quantity, value_cents, source_type, source_id, created_at, updated_at)
         VALUES ($1, 'Team', $2, $3, '2026-03-26', 0.0000, 0, 'Books::JournalEntry', $4, $5, $5)",
    )
    .bind(mv_empty)
    .bind(team_id)
    .bind(item_condenser)
    .bind(je_issue)
    .bind(t)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry-run rolls back cleanly.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .expect("dry run succeeds");
    assert!(dry.dry_run);
    let dry_items = dry.table(RAILS_TABLE_ITEMS).unwrap();
    assert_eq!(dry_items.imported, 2);
    assert_eq!(dry_items.skipped, 2);
    let dry_mvs = dry.table(RAILS_TABLE_INVENTORY_MOVEMENTS).unwrap();
    assert_eq!(dry_mvs.imported, 3);
    assert_eq!(dry_mvs.skipped, 1);

    // Real import commits.
    let real = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .expect("real import succeeds");
    let company_id = real.company_id;

    let item_tbl = real.table(RAILS_TABLE_ITEMS).unwrap();
    assert_eq!(item_tbl.imported, 2);
    assert_eq!(item_tbl.skipped, 2);
    assert!(
        real.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ITEMS && f.code == "missing_name")
    );
    assert!(
        real.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ITEMS && f.code == "duplicate_sku")
    );
    assert!(
        real.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ITEMS && f.code == "negative_default_cost")
    );
    assert!(
        real.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ITEMS && f.code == "invalid_inventory_account")
    );
    assert!(
        real.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_ITEMS && f.code == "invalid_cogs_account")
    );

    let mv_tbl = real.table(RAILS_TABLE_INVENTORY_MOVEMENTS).unwrap();
    assert_eq!(mv_tbl.imported, 3);
    assert_eq!(mv_tbl.skipped, 1);
    assert!(
        real.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVENTORY_MOVEMENTS && f.code == "source_bill_line_deferred")
    );
    assert!(
        real.flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_INVENTORY_MOVEMENTS && f.code == "empty_movement")
    );

    // Verify stored items, movements, and on-hand.
    let mut tx = db.store.begin(company_id).await.unwrap();
    let condenser_id: Uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_ITEMS, item_condenser)
        .await
        .unwrap()
        .unwrap();
    let repaired_id: Uuid = import::lookup_id(&mut tx, company_id, RAILS_TABLE_ITEMS, item_repaired)
        .await
        .unwrap()
        .unwrap();

    let condenser = inventory::get_by_id(&mut tx, condenser_id).await.unwrap().unwrap();
    assert_eq!(condenser.name, "3-ton condenser");
    assert_eq!(condenser.sku.as_deref(), Some("CD-3T"));
    assert_eq!(condenser.base_unit, "each");
    assert_eq!(condenser.default_cost_cents, Some(Cents(120_000)));
    assert!(condenser.inventory_account_id.is_some());
    assert!(condenser.cogs_account_id.is_some());
    assert!(condenser.active);

    let repaired = inventory::get_by_id(&mut tx, repaired_id).await.unwrap().unwrap();
    assert_eq!(repaired.sku, None);
    assert_eq!(repaired.base_unit, "ft");
    assert_eq!(repaired.default_cost_cents, None);
    assert_eq!(repaired.inventory_account_id, None);
    assert_eq!(repaired.cogs_account_id, None);
    assert!(!repaired.active);

    let mvs = inventory::list_movements_for_item(&mut tx, condenser_id, 50)
        .await
        .unwrap();
    assert_eq!(mvs.len(), 3);
    // Newest first: reversal (Mar 25), issue (Mar 20), receipt (Mar 6).
    assert!(mvs[0].movement.reversal_of_id.is_some());
    assert_eq!(mvs[0].segment_name.as_deref(), Some("Baker Street"));
    assert_eq!(mvs[1].movement.source_type, MovementSourceType::JournalEntry);
    assert_eq!(mvs[2].movement.source_type, MovementSourceType::BillLine);
    assert_eq!(mvs[2].movement.source_id, None);
    assert!(mvs[2].movement.journal_entry_id.is_some());

    // On-hand after receipt (10), issue (-4), reversal (+4) = 10 @ 1_200_000.
    let held = inventory::on_hand_for_item(&mut tx, condenser_id, None).await.unwrap();
    assert_eq!(held.quantity, "10".parse::<StockQuantity>().unwrap());
    assert_eq!(held.value_cents, Cents(1_200_000));
    assert_eq!(held.unit_cost_cents, Some(Cents(120_000)));
    tx.rollback().await.unwrap();

    // Idempotent re-run: items unchanged, movements skipped without violating append-only trigger.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .expect("idempotent rerun succeeds");
    let rerun_items = rerun.table(RAILS_TABLE_ITEMS).unwrap();
    assert_eq!(rerun_items.imported, 0);
    assert_eq!(rerun_items.updated, 0);
    assert_eq!(rerun_items.skipped, 4);
    let rerun_mvs = rerun.table(RAILS_TABLE_INVENTORY_MOVEMENTS).unwrap();
    assert_eq!(rerun_mvs.imported, 0);
    assert_eq!(rerun_mvs.skipped, 4);
}
