//! Integration tests for importing Rails `books_agent_proposals` via
//! `visibooks-import-rails`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use visibooks_domain::proposal::{ProposalStatus, TITLE_MAX};
use visibooks_import_rails::importers::agent_proposals::RAILS_TABLE_AGENT_PROPOSALS;
use visibooks_import_rails::importers::journal_entries::{RAILS_TABLE_ACCOUNTS, RAILS_TABLE_JOURNAL_ENTRIES};
use visibooks_import_rails::importers::people::RAILS_TABLE_USERS;
use visibooks_import_rails::{DEFAULT_ISSUER, ImportOptions, default_importers, run_import_on_pools};
use visibooks_store::{Store, import, proposals};

static DB_URL: OnceLock<Option<String>> = OnceLock::new();
static INITIALIZED: Mutex<bool> = Mutex::new(false);
static NEXT_ID: AtomicI64 = AtomicI64::new(50_000);

fn next_id() -> i64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 10, 0, 0).unwrap()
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
            let name = format!("vbimpprop_{}_{}", std::process::id(), Utc::now().timestamp_millis());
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
            books_scopes varchar[],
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
        "CREATE TABLE IF NOT EXISTS rails.books_agent_proposals (
            id bigint PRIMARY KEY,
            owner_type varchar NOT NULL,
            owner_id bigint NOT NULL,
            api_key_id bigint NOT NULL,
            verb varchar NOT NULL,
            title varchar,
            rationale text NOT NULL,
            payload jsonb NOT NULL DEFAULT '{}'::jsonb,
            preview jsonb NOT NULL DEFAULT '{}'::jsonb,
            status integer NOT NULL DEFAULT 0,
            result jsonb NOT NULL DEFAULT '{}'::jsonb,
            reviewed_by_user_id bigint,
            reviewed_at timestamp,
            executed_at timestamp,
            created_at timestamp NOT NULL,
            updated_at timestamp NOT NULL
        )",
    ];
    for stmt in ddl {
        sqlx::query(stmt).execute(pool).await.unwrap();
    }
}

#[allow(clippy::too_many_arguments)]
async fn insert_proposal(
    pool: &PgPool,
    team_id: i64,
    verb: &str,
    title: Option<&str>,
    rationale: &str,
    payload: &Value,
    preview: &Value,
    status: i32,
    result: &Value,
    reviewed_by_user_id: Option<i64>,
    reviewed_at: Option<DateTime<Utc>>,
    executed_at: Option<DateTime<Utc>>,
) -> i64 {
    let id = next_id();
    let ts = fixed_now().naive_utc();
    sqlx::query(
        "INSERT INTO rails.books_agent_proposals (
             id, owner_type, owner_id, api_key_id, verb, title, rationale,
             payload, preview, status, result, reviewed_by_user_id,
             reviewed_at, executed_at, created_at, updated_at
         ) VALUES (
             $1, 'Team', $2, 777, $3, $4, $5,
             $6, $7, $8, $9, $10,
             $11, $12, $13, $13
         )",
    )
    .bind(id)
    .bind(team_id)
    .bind(verb)
    .bind(title)
    .bind(rationale)
    .bind(payload)
    .bind(preview)
    .bind(status)
    .bind(result)
    .bind(reviewed_by_user_id)
    .bind(reviewed_at.map(|t| t.naive_utc()))
    .bind(executed_at.map(|t| t.naive_utc()))
    .bind(ts)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn imports_pending_and_decided_journal_proposals_and_decided_history_for_other_kinds() {
    let Some(db) = setup_db().await else {
        return;
    };

    let team_id = next_id();
    let user_id = next_id();
    let mem_id = next_id();
    let bank_id = next_id();
    let expense_id = next_id();
    let period_id = next_id();
    let je_id = next_id();
    let ts = fixed_now().naive_utc();

    sqlx::query(
        "INSERT INTO rails.teams (id, name, slug, currency, fiscal_year_start_month, created_at, updated_at)
         VALUES ($1, $2, $3, 'USD', 1, $4, $4)",
    )
    .bind(team_id)
    .bind(format!("Proposal Co {team_id}"))
    .bind(format!("prop-{team_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.users (id, email, name, slug, created_at, updated_at)
         VALUES ($1, $2, 'Alice Reviewer', $3, $4, $4)",
    )
    .bind(user_id)
    .bind(format!("alice-{user_id}@example.test"))
    .bind(format!("alice-{user_id}"))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.memberships (id, team_id, user_id, role, created_at, updated_at)
         VALUES ($1, $2, $3, 2, $4, $4)",
    )
    .bind(mem_id)
    .bind(team_id)
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    // Bank (asset=0, normal_balance debit=0) and Supplies (expense=4, normal_balance debit=0).
    for (aid, num, name, atype) in [(bank_id, "1010", "Checking", 0), (expense_id, "5010", "Supplies", 4)] {
        sqlx::query(
            "INSERT INTO rails.books_accounts (
                 id, owner_type, owner_id, number, name, account_type, normal_balance,
                 active, created_at, updated_at
             ) VALUES ($1, 'Team', $2, $3, $4, $5, 0, true, $6, $6)",
        )
        .bind(aid)
        .bind(team_id)
        .bind(num)
        .bind(name)
        .bind(atype)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO rails.books_periods (
             id, owner_type, owner_id, name, start_date, end_date, status, created_at, updated_at
         ) VALUES ($1, 'Team', $2, 'February 2026', $3, $4, 0, $5, $5)",
    )
    .bind(period_id)
    .bind(team_id)
    .bind(d(2026, 2, 1))
    .bind(d(2026, 2, 28))
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO rails.books_journal_entries (
             id, owner_type, owner_id, period_id, entry_date, memo, status, entry_type,
             source, kind, created_by_user_id, posted_at, created_at, updated_at
         ) VALUES ($1, 'Team', $2, $3, $4, 'Approved JE', 1, 0, 0, 'normal', $5, $6, $6, $6)",
    )
    .bind(je_id)
    .bind(team_id)
    .bind(period_id)
    .bind(d(2026, 2, 15))
    .bind(user_id)
    .bind(ts)
    .execute(&db.pool)
    .await
    .unwrap();

    for (pos, aid, dr, cr) in [(1, expense_id, 12_000i64, 0i64), (2, bank_id, 0, 12_000)] {
        sqlx::query(
            "INSERT INTO rails.books_journal_lines (
                 id, journal_entry_id, account_id, debit_amount_minor, credit_amount_minor,
                 position, created_at, updated_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
        )
        .bind(next_id())
        .bind(je_id)
        .bind(aid)
        .bind(dr)
        .bind(cr)
        .bind(pos)
        .bind(ts)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    let rails_je_payload = json!({
        "entry_date": "2026-02-20",
        "memo": "Accrue February insurance",
        "entry_type": "standard",
        "lines": [
            { "account_id": expense_id, "debit_minor": 12_000, "credit_minor": 0, "position": 1 },
            { "account_id": bank_id, "debit_minor": 0, "credit_minor": 12_000, "position": 2 },
        ]
    });
    let rails_preview = json!({
        "entry_date": "2026-02-20",
        "total_minor": 12_000,
    });
    let reviewed_ts = Utc.with_ymd_and_hms(2026, 2, 21, 12, 0, 0).unwrap();

    // 1. Pending journal_entry with over-long title -> imported & payload translated.
    let long_title = format!("  {}  ", "T".repeat(200));
    let pending_je = insert_proposal(
        &db.pool,
        team_id,
        "journal_entry",
        Some(&long_title),
        "Monthly insurance accrual queued in Rails before cutover.",
        &rails_je_payload,
        &rails_preview,
        0,
        &json!({}),
        None,
        None,
        None,
    )
    .await;

    // 2. Approved journal_entry -> imported, result.journal_entry_id remapped, reviewer mapped.
    let approved_je = insert_proposal(
        &db.pool,
        team_id,
        "journal_entry",
        Some("Approved accrual"),
        "Monthly insurance accrual already approved in Rails.",
        &rails_je_payload,
        &rails_preview,
        1,
        &json!({ "journal_entry_id": je_id }),
        Some(user_id),
        Some(reviewed_ts),
        Some(reviewed_ts),
    )
    .await;

    // 3. Rejected journal_entry -> imported with reason.
    let rejected_je = insert_proposal(
        &db.pool,
        team_id,
        "journal_entry",
        None,
        "Duplicate accrual proposal rejected by reviewer.",
        &rails_je_payload,
        &rails_preview,
        2,
        &json!({ "reason": "wrong account" }),
        Some(user_id),
        Some(reviewed_ts),
        None,
    )
    .await;

    // 4. Decided non-journal_entry kinds (automation approved, reversal failed) -> imported as history.
    let decided_auto = insert_proposal(
        &db.pool,
        team_id,
        "automation",
        Some("Staples rule"),
        "Three prior Staples charges went to office supplies.",
        &json!({ "name": "Staples", "description_pattern": "STAPLES" }),
        &json!({ "action": "Categorize to 5010 Supplies" }),
        1,
        &json!({ "automation_id": 42 }),
        Some(user_id),
        Some(reviewed_ts),
        Some(reviewed_ts),
    )
    .await;

    let decided_rev = insert_proposal(
        &db.pool,
        team_id,
        "reversal",
        Some("Reverse duplicate"),
        "Duplicate vendor bill entry needed reversal.",
        &json!({ "journal_entry_id": je_id }),
        &json!({}),
        4,
        &json!({ "errors": ["Period is closed"] }),
        Some(user_id),
        Some(reviewed_ts),
        None,
    )
    .await;

    // 5. Pending reversal -> imported & payload.journal_entry_id remapped to UUID.
    let pending_rev = insert_proposal(
        &db.pool,
        team_id,
        "reversal",
        Some("Pending reversal"),
        "Pending reversal proposal is importable and executable in issue 37.",
        &json!({ "journal_entry_id": je_id }),
        &json!({}),
        0,
        &json!({}),
        None,
        None,
        None,
    )
    .await;

    // 6. Pending journal_entry with closing entry_type -> imported & translated.
    let pending_closing = insert_proposal(
        &db.pool,
        team_id,
        "journal_entry",
        Some("Year-end close"),
        "Pending closing journal entry is importable and executable in issue 37.",
        &json!({
            "entry_date": "2026-02-28",
            "entry_type": "closing",
            "memo": "2026 year-end close: income to equity",
            "lines": [
                { "account_id": expense_id, "debit_minor": 1000, "credit_minor": 0, "position": 1 },
                { "account_id": bank_id, "debit_minor": 0, "credit_minor": 1000, "position": 2 },
            ]
        }),
        &json!({}),
        0,
        &json!({}),
        None,
        None,
        None,
    )
    .await;

    // 7. Approved reversal -> imported with reversed_entry_id and reversal_entry_id remapped.
    let approved_rev = insert_proposal(
        &db.pool,
        team_id,
        "reversal",
        Some("Approved reversal"),
        "Approved reversal entry with both result entry ids remapped.",
        &json!({ "journal_entry_id": je_id }),
        &json!({}),
        1,
        &json!({ "reversed_entry_id": je_id, "reversal_entry_id": je_id }),
        Some(user_id),
        Some(reviewed_ts),
        Some(reviewed_ts),
    )
    .await;

    // 8. Pending unsupported kind (automation) -> FLAGGED and skipped.
    let pending_auto = insert_proposal(
        &db.pool,
        team_id,
        "automation",
        Some("Pending automation"),
        "Pending automation proposal belongs to a later phase.",
        &json!({ "name": "Staples", "description_pattern": "STAPLES" }),
        &json!({}),
        0,
        &json!({}),
        None,
        None,
        None,
    )
    .await;

    // 9. Pending reversal referencing an unmapped journal_entry -> FLAGGED and skipped.
    let unmapped_pending_rev = insert_proposal(
        &db.pool,
        team_id,
        "reversal",
        Some("Missing target reversal"),
        "Pending reversal referencing a non-existent journal entry.",
        &json!({ "journal_entry_id": 999_999_999i64 }),
        &json!({}),
        0,
        &json!({}),
        None,
        None,
        None,
    )
    .await;

    // 10. Legacy expired status (3) -> FLAGGED and skipped.
    let expired_row = insert_proposal(
        &db.pool,
        team_id,
        "journal_entry",
        Some("Expired row"),
        "Hypothetical expired status row from legacy Rails DB.",
        &rails_je_payload,
        &rails_preview,
        3,
        &json!({}),
        None,
        None,
        None,
    )
    .await;

    // 11. Invalid short rationale -> FLAGGED and skipped (does not abort import).
    let bad_rationale = insert_proposal(
        &db.pool,
        team_id,
        "journal_entry",
        None,
        "short",
        &rails_je_payload,
        &rails_preview,
        0,
        &json!({}),
        None,
        None,
        None,
    )
    .await;

    let opts = ImportOptions {
        rails_url: db.url.clone(),
        target_url: db.url.clone(),
        rails_company_id: team_id,
        dry_run: false,
        rails_schema: Some("rails".into()),
        issuer: DEFAULT_ISSUER.into(),
        now: fixed_now(),
    };

    let report = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("import succeeds");

    let table_rep = report
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_AGENT_PROPOSALS)
        .expect("agent_proposals table report");

    // 8 imported (pending_je, approved_je, rejected_je, decided_auto, decided_rev,
    //   pending_rev, pending_closing, approved_rev),
    // 4 skipped (pending_auto, unmapped_pending_rev, expired_row, bad_rationale).
    assert_eq!(table_rep.imported, 8);
    assert_eq!(table_rep.skipped, 4);

    let flag_codes: Vec<(i64, &str)> = report
        .flagged
        .iter()
        .filter(|f| f.table == RAILS_TABLE_AGENT_PROPOSALS)
        .map(|f| (f.rails_id, f.code.as_str()))
        .collect();
    assert!(flag_codes.contains(&(pending_auto, "unsupported_pending_kind")));
    assert!(flag_codes.contains(&(unmapped_pending_rev, "missing_journal_entry")));
    assert!(flag_codes.contains(&(expired_row, "unsupported_expired_status")));
    assert!(flag_codes.contains(&(bad_rationale, "invalid_rationale")));

    // Inspect imported rows inside company-scoped transaction.
    let mut tx = db.store.begin(report.company_id).await.unwrap();
    let prop_map = import::all_for_table(&mut tx, report.company_id, RAILS_TABLE_AGENT_PROPOSALS)
        .await
        .unwrap();
    let acct_map = import::all_for_table(&mut tx, report.company_id, RAILS_TABLE_ACCOUNTS)
        .await
        .unwrap();
    let user_map = import::all_for_table(&mut tx, report.company_id, RAILS_TABLE_USERS)
        .await
        .unwrap();
    let je_map = import::all_for_table(&mut tx, report.company_id, RAILS_TABLE_JOURNAL_ENTRIES)
        .await
        .unwrap();

    // Pending journal_entry has trimmed title and translated VisiBooks journal.create payload.
    let pending_uuid = prop_map[&pending_je];
    let pending_row = proposals::get(&mut tx, pending_uuid).await.unwrap().unwrap();
    assert_eq!(pending_row.status, ProposalStatus::Pending);
    assert_eq!(pending_row.title.as_deref().unwrap().chars().count(), TITLE_MAX);
    assert!(pending_row.proposed_by.is_none());
    assert_eq!(pending_row.payload["entry_date"], "2026-02-20");
    assert_eq!(pending_row.payload["entry_type"], "standard");
    assert_eq!(pending_row.payload["memo"], "Accrue February insurance");
    let lines = pending_row.payload["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["account_id"], acct_map[&expense_id].to_string());
    assert_eq!(lines[0]["side"], "debit");
    assert_eq!(lines[0]["amount"], 12_000);
    assert_eq!(lines[1]["account_id"], acct_map[&bank_id].to_string());
    assert_eq!(lines[1]["side"], "credit");
    assert_eq!(lines[1]["amount"], 12_000);

    // Approved journal_entry has mapped reviewer and remapped journal_entry_id in result.
    let approved_row = proposals::get(&mut tx, prop_map[&approved_je]).await.unwrap().unwrap();
    assert_eq!(approved_row.status, ProposalStatus::Approved);
    assert_eq!(approved_row.reviewed_by, Some(user_map[&user_id]));
    assert_eq!(approved_row.reviewed_at, Some(reviewed_ts));
    assert_eq!(approved_row.executed_at, Some(reviewed_ts));
    assert_eq!(approved_row.result["journal_entry_id"], je_map[&je_id].to_string());

    // Rejected journal_entry preserved reason.
    let rejected_row = proposals::get(&mut tx, prop_map[&rejected_je]).await.unwrap().unwrap();
    assert_eq!(rejected_row.status, ProposalStatus::Rejected);
    assert_eq!(rejected_row.result["reason"], "wrong account");
    assert!(rejected_row.executed_at.is_none());

    // Pending reversal has remapped journal_entry_id UUID.
    let pending_rev_row = proposals::get(&mut tx, prop_map[&pending_rev]).await.unwrap().unwrap();
    assert_eq!(pending_rev_row.kind, "reversal");
    assert_eq!(pending_rev_row.status, ProposalStatus::Pending);
    assert_eq!(pending_rev_row.payload["journal_entry_id"], je_map[&je_id].to_string());

    // Pending closing journal_entry preserved entry_type="closing" and translated lines.
    let pending_closing_row = proposals::get(&mut tx, prop_map[&pending_closing])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending_closing_row.kind, "journal_entry");
    assert_eq!(pending_closing_row.status, ProposalStatus::Pending);
    assert_eq!(pending_closing_row.payload["entry_type"], "closing");
    assert_eq!(pending_closing_row.payload["entry_date"], "2026-02-28");
    let clines = pending_closing_row.payload["lines"].as_array().unwrap();
    assert_eq!(clines.len(), 2);
    assert_eq!(clines[0]["account_id"], acct_map[&expense_id].to_string());
    assert_eq!(clines[0]["side"], "debit");
    assert_eq!(clines[0]["amount"], 1000);
    assert_eq!(clines[1]["account_id"], acct_map[&bank_id].to_string());
    assert_eq!(clines[1]["side"], "credit");
    assert_eq!(clines[1]["amount"], 1000);

    // Approved reversal has both reversed_entry_id and reversal_entry_id remapped.
    let approved_rev_row = proposals::get(&mut tx, prop_map[&approved_rev]).await.unwrap().unwrap();
    assert_eq!(approved_rev_row.kind, "reversal");
    assert_eq!(approved_rev_row.status, ProposalStatus::Approved);
    assert_eq!(approved_rev_row.payload["journal_entry_id"], je_map[&je_id].to_string());
    assert_eq!(approved_rev_row.result["reversed_entry_id"], je_map[&je_id].to_string());
    assert_eq!(approved_rev_row.result["reversal_entry_id"], je_map[&je_id].to_string());

    // Decided non-journal_entry history imported cleanly.
    let auto_row = proposals::get(&mut tx, prop_map[&decided_auto]).await.unwrap().unwrap();
    assert_eq!(auto_row.kind, "automation");
    assert_eq!(auto_row.status, ProposalStatus::Approved);

    let rev_row = proposals::get(&mut tx, prop_map[&decided_rev]).await.unwrap().unwrap();
    assert_eq!(rev_row.kind, "reversal");
    assert_eq!(rev_row.status, ProposalStatus::Failed);
    assert_eq!(rev_row.payload["journal_entry_id"], je_map[&je_id].to_string());

    tx.rollback().await.unwrap();

    // Idempotency: re-running import inserts 0 and updates 0.
    let rerun = run_import_on_pools(&db.pool, &db.store, &opts, default_importers())
        .await
        .expect("rerun succeeds");
    let rerun_rep = rerun
        .tables
        .iter()
        .find(|t| t.table == RAILS_TABLE_AGENT_PROPOSALS)
        .unwrap();
    assert_eq!(rerun_rep.imported, 0);
    assert_eq!(rerun_rep.updated, 0);
    // 8 unchanged + 4 bad/unsupported = 12 skipped on rerun.
    assert_eq!(rerun_rep.skipped, 12);
}
