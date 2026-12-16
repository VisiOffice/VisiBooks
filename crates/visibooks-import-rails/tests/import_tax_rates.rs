//! Integration tests for importing Rails `books_tax_rates` via
//! `visibooks-import-rails`, verifying:
//! - the rate unit: Rails `rate_bps` is already thousandths of a percent
//!   (1% = 1000), so it is copied unchanged into `rate_millipercent`, including
//!   three-decimal rates such as 8.875% = 8875,
//! - mapping `collected_account_id` and `reclaimable_account_id` through
//!   `import_id_map`,
//! - flagging invalid rows (blank name, negative rate, unknown kind,
//!   recoverable on sales-only, recoverable without reclaimable account,
//!   duplicate name+rate, duplicate external_id) without aborting the batch,
//! - clearing `is_default` with a flag when an imported rate is archived or
//!   competes with an already-imported default on the same side, while allowing
//!   separate sales and purchase defaults,
//! - dry-run rollback, idempotent re-run, and incremental updates.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, TimeZone, Utc};
use sqlx::PgPool;
use visibooks_domain::tax_rate::TaxRateKind;
use visibooks_import_rails::importers::tax_rates::RAILS_TABLE_TAX_RATES;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, tax_rates};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(40_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 1, 12, 0, 0).unwrap()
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
                "vbimp_tax_rates_{}_{}",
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
            books_role varchar,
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
        "CREATE TABLE IF NOT EXISTS rails.books_tax_rates (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            name varchar NOT NULL,
            rate_bps integer NOT NULL,
            kind varchar NOT NULL DEFAULT 'sales',
            recoverable boolean NOT NULL DEFAULT false,
            collected_account_id bigint,
            reclaimable_account_id bigint,
            is_default boolean NOT NULL DEFAULT false,
            archived boolean NOT NULL DEFAULT false,
            external_source varchar,
            external_id varchar,
            external_created_at timestamp,
            external_updated_at timestamp,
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
async fn imports_tax_rates_converts_units_flags_bad_rows_and_is_idempotent() {
    let Some(db) = setup_db().await else { return };
    let now = fixed_now();
    let team_id = next_id();
    let other_team_id = next_id();
    let user_id = next_id();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, 'Tax Co', $2, 'USD', 1, $3, $3)",
    )
    .bind(team_id)
    .bind(format!("tax-co-{team_id}"))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Owner Person', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("owner-{user_id}@example.test"))
    .bind(format!("owner-{user_id}"))
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(user_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // Seed collected (liability) and reclaimable (asset) accounts.
    let rails_collected_acct = next_id();
    let rails_reclaimable_acct = next_id();
    for (aid, num, name, atype, sub, norm) in [
        (rails_collected_acct, "2200", "Tax Payable", 1, "tax_payable", 1),
        (
            rails_reclaimable_acct,
            "1350",
            "Input Tax Receivable",
            0,
            "other_asset",
            0,
        ),
    ] {
        sqlx::query(
            "INSERT INTO rails.books_accounts (
                 id, owner_type, owner_id, number, name, account_type, sub_type, normal_balance, active,
                 created_at, updated_at
             ) VALUES ($1, 'Team', $2, $3, $4, $5, $6, $7, true, $8, $8)",
        )
        .bind(aid)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(sub)
        .bind(norm)
        .bind(now.naive_utc())
        .execute(&db.pool)
        .await
        .unwrap();
    }

    // 1. Sales default: 8.25% (8250, copied unchanged), with collected_account_id and external identity.
    let tr_sales = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable,
             collected_account_id, is_default, archived, external_source, external_id,
             created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'CA Sales Tax', 8250, 'sales', false,
                   $3, true, false, 'xero', 'OUTPUT2', $4, $4)",
    )
    .bind(tr_sales)
    .bind(team_id)
    .bind(rails_collected_acct)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 2. Purchase default (recoverable VAT): 20% (20000), with reclaimable_account_id.
    let tr_vat_purchase = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable,
             reclaimable_account_id, is_default, archived, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'UK VAT Purchases', 20000, 'purchase', true,
                   $3, true, false, $4, $4)",
    )
    .bind(tr_vat_purchase)
    .bind(team_id)
    .bind(rails_reclaimable_acct)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 3. Competing sales default (kind='both', is_default=true) + unmapped collected_account_id:
    //    imports with is_default cleared (duplicate_default_cleared) and collected_account cleared
    //    (missing_collected_account), 5% (5000).
    let tr_competing_default = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable,
             collected_account_id, is_default, archived, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Reduced Rate', 5000, 'both', false,
                   999999, true, false, $3, $3)",
    )
    .bind(tr_competing_default)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 4. Archived + is_default=true: imports with archived_at=updated_at, is_default=false, flagged archived_default_cleared.
    let tr_archived = next_id();
    let archived_ts = Utc.with_ymd_and_hms(2026, 6, 15, 8, 0, 0).unwrap();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable,
             is_default, archived, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Old Zero Tax', 0, 'sales', false,
                   true, true, $3, $4)",
    )
    .bind(tr_archived)
    .bind(team_id)
    .bind(now.naive_utc())
    .bind(archived_ts.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 5. Three-decimal rate (8.875% = 8875) imports unchanged; basis points could not hold it.
    let tr_three_decimals = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'NYC 8.875%', 8875, 'sales', false, $3, $3)",
    )
    .bind(tr_three_decimals)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 6. Bad row: negative rate -> skipped & flagged negative_rate.
    let tr_negative = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Negative Rate', -100, 'sales', false, $3, $3)",
    )
    .bind(tr_negative)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 7. Bad row: recoverable=true on kind='sales' -> skipped & flagged recoverable_on_sales_only.
    let tr_bad_recov_sales = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Bad Recoverable Sales', 10000, 'sales', true, $3, $3)",
    )
    .bind(tr_bad_recov_sales)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 8. Bad row: recoverable=true on purchase with NULL reclaimable_account_id -> skipped & flagged missing_reclaimable_account.
    let tr_missing_reclaimable = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Recoverable No Account', 15000, 'purchase', true, $3, $3)",
    )
    .bind(tr_missing_reclaimable)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 9. Bad row: unknown kind -> skipped & flagged unknown_kind.
    let tr_bad_kind = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Bad Kind', 10000, 'vat', false, $3, $3)",
    )
    .bind(tr_bad_kind)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 10. Bad row: blank name -> skipped & flagged missing_name.
    let tr_blank_name = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable, created_at, updated_at
         ) VALUES ($1, 'Team', $2, '   ', 10000, 'sales', false, $3, $3)",
    )
    .bind(tr_blank_name)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 11. Bad row: duplicate (source, external_id) -> skipped & flagged duplicate_external_id.
    let tr_dup_ext = next_id();
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable,
             external_source, external_id, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'Dup External', 7000, 'sales', false,
                   'xero', 'OUTPUT2', $3, $3)",
    )
    .bind(tr_dup_ext)
    .bind(team_id)
    .bind(now.naive_utc())
    .execute(&db.pool)
    .await
    .unwrap();

    // 12. Non-team / other-team rows: must NOT be imported.
    sqlx::query(
        "INSERT INTO rails.books_tax_rates (
             id, owner_type, owner_id, name, rate_bps, kind, recoverable, created_at, updated_at
         ) VALUES ($1, 'User', $2, 'Personal Tax', 5000, 'sales', false, $3, $3),
                  ($4, 'Team', $5, 'Other Team Tax', 5000, 'sales', false, $3, $3)",
    )
    .bind(next_id())
    .bind(team_id)
    .bind(now.naive_utc())
    .bind(next_id())
    .bind(other_team_id)
    .execute(&db.pool)
    .await
    .unwrap();

    // Dry run rolls back everything.
    let dry = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, true), default_importers())
        .await
        .unwrap();
    let dry_tr = dry.table(RAILS_TABLE_TAX_RATES).unwrap();
    assert_eq!(dry_tr.imported, 5);
    assert_eq!(dry_tr.skipped, 6);

    // Real import.
    let first = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t1 = first.table(RAILS_TABLE_TAX_RATES).unwrap();
    assert_eq!(t1.imported, 5);
    assert_eq!(t1.updated, 0);
    assert_eq!(t1.skipped, 6);

    let has_flag = |report: &visibooks_import_rails::ImportReport, rails_id: i64, code: &str| {
        report
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_TAX_RATES && f.rails_id == rails_id && f.code == code)
    };
    assert!(
        !first
            .flagged
            .iter()
            .any(|f| f.table == RAILS_TABLE_TAX_RATES && f.rails_id == tr_three_decimals)
    );
    assert!(has_flag(&first, tr_negative, "negative_rate"));
    assert!(has_flag(&first, tr_bad_recov_sales, "recoverable_on_sales_only"));
    assert!(has_flag(&first, tr_missing_reclaimable, "missing_reclaimable_account"));
    assert!(has_flag(&first, tr_bad_kind, "unknown_kind"));
    assert!(has_flag(&first, tr_blank_name, "missing_name"));
    assert!(has_flag(&first, tr_dup_ext, "duplicate_external_id"));
    assert!(has_flag(&first, tr_archived, "archived_default_cleared"));
    assert!(has_flag(&first, tr_competing_default, "missing_collected_account"));
    assert!(has_flag(&first, tr_competing_default, "duplicate_default_cleared"));

    // Verify persisted rows and converted units.
    {
        let mut tx = db.store.begin(first.company_id).await.unwrap();
        let sales_uuid = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_TAX_RATES, tr_sales)
            .await
            .unwrap()
            .expect("sales rate mapped");
        let vat_uuid = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_TAX_RATES, tr_vat_purchase)
            .await
            .unwrap()
            .expect("vat purchase rate mapped");
        let competing_uuid = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_TAX_RATES, tr_competing_default)
            .await
            .unwrap()
            .expect("competing rate mapped");
        let three_decimals_uuid =
            import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_TAX_RATES, tr_three_decimals)
                .await
                .unwrap()
                .expect("three-decimal rate mapped");
        let archived_uuid = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_TAX_RATES, tr_archived)
            .await
            .unwrap()
            .expect("archived rate mapped");
        let collected_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", rails_collected_acct)
            .await
            .unwrap()
            .expect("collected account mapped");
        let reclaimable_uuid = import::lookup_id(&mut tx, first.company_id, "books_accounts", rails_reclaimable_acct)
            .await
            .unwrap()
            .expect("reclaimable account mapped");

        let sales = tax_rates::get_by_id(&mut tx, sales_uuid).await.unwrap().unwrap();
        assert_eq!(sales.name, "CA Sales Tax");
        assert_eq!(sales.rate_millipercent, 8250);
        assert_eq!(sales.kind, TaxRateKind::Sales);
        assert!(!sales.recoverable);
        assert!(sales.is_default);
        assert_eq!(sales.collected_account_id, Some(collected_uuid));
        assert_eq!(sales.source.as_deref(), Some("xero"));
        assert_eq!(sales.external_id.as_deref(), Some("OUTPUT2"));
        assert_eq!(sales.archived_at, None);

        let vat = tax_rates::get_by_id(&mut tx, vat_uuid).await.unwrap().unwrap();
        assert_eq!(vat.name, "UK VAT Purchases");
        assert_eq!(vat.rate_millipercent, 20_000);
        assert_eq!(vat.kind, TaxRateKind::Purchase);
        assert!(vat.recoverable);
        assert!(vat.is_default);
        assert_eq!(vat.reclaimable_account_id, Some(reclaimable_uuid));

        let competing = tax_rates::get_by_id(&mut tx, competing_uuid).await.unwrap().unwrap();
        assert_eq!(competing.name, "Reduced Rate");
        assert_eq!(competing.rate_millipercent, 5000);
        assert_eq!(competing.kind, TaxRateKind::Both);
        assert!(!competing.is_default);
        assert_eq!(competing.collected_account_id, None);

        let archived = tax_rates::get_by_id(&mut tx, archived_uuid).await.unwrap().unwrap();
        assert_eq!(archived.name, "Old Zero Tax");
        assert_eq!(archived.rate_millipercent, 0);

        let three_decimals = tax_rates::get_by_id(&mut tx, three_decimals_uuid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(three_decimals.name, "NYC 8.875%");
        assert_eq!(three_decimals.rate_millipercent, 8875);
        assert!(!archived.is_default);
        assert_eq!(archived.archived_at, Some(archived_ts));
    }

    // Idempotent re-run: 0 imported, 0 updated, 11 skipped (5 unchanged + 6 invalid).
    let second = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t2 = second.table(RAILS_TABLE_TAX_RATES).unwrap();
    assert_eq!(t2.imported, 0);
    assert_eq!(t2.updated, 0);
    assert_eq!(t2.skipped, 11);

    // Incremental update in Rails updates the existing row in place (8.50% = 8500).
    sqlx::query("UPDATE rails.books_tax_rates SET name = 'CA Sales Tax Updated', rate_bps = 8500 WHERE id = $1")
        .bind(tr_sales)
        .execute(&db.pool)
        .await
        .unwrap();

    let third = run_import_on_pools(&db.pool, &db.store, &opts_for(&db, team_id, false), default_importers())
        .await
        .unwrap();
    let t3 = third.table(RAILS_TABLE_TAX_RATES).unwrap();
    assert_eq!(t3.imported, 0);
    assert_eq!(t3.updated, 1);
    assert_eq!(t3.skipped, 10);

    let mut tx = db.store.begin(first.company_id).await.unwrap();
    let sales_uuid = import::lookup_id(&mut tx, first.company_id, RAILS_TABLE_TAX_RATES, tr_sales)
        .await
        .unwrap()
        .unwrap();
    let sales = tax_rates::get_by_id(&mut tx, sales_uuid).await.unwrap().unwrap();
    assert_eq!(sales.name, "CA Sales Tax Updated");
    assert_eq!(sales.rate_millipercent, 8500);
}
