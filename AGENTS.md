# AGENTS.md

VisiBooks: open-source, spreadsheet-first double-entry accounting, agent-first. Rust workspace; web app to come in `web/`.
This replaces an older Rails implementation. **Each GitHub issue describes what the Rails code does today**, and
that issue is your spec. Match its behavior and rules, and fix what its "Don't carry over" section names; don't
copy the Rails design.

## Layout

- `crates/visibooks-domain`: pure rules. No I/O, no clock, no database. Money, permissions, the command registry,
  and every calculation that can be tested without Postgres (posting rules, balances, reports from rows).
- `crates/visibooks-store`: Postgres via sqlx. Migrations in `crates/visibooks-store/migrations/`.
- `crates/visibooks-server`: axum. Command handlers, REST, MCP, auth. Integration tests in `tests/`.

## Rules that hold the design together

- **Every action is a command.** Registry entries live in `visibooks-domain/src/commands/<area>.rs`
  (`pub const COMMANDS`) and are listed once in `AREAS` in `commands.rs`. Handlers live in
  `visibooks-server/src/commands/<area>.rs` (`pub async fn run(cx, name, input)`) and are routed with one line in
  `execute` in `commands/mod.rs`. Never add a REST route or UI path that writes outside a command: MCP tools are
  generated from the registry, so a bypass is invisible to agents. Names are `<area>.<verb>`, lowercase snake_case.
- **People sign off, agents prepare.** Posting something an agent proposed, closing or reopening a period, settings,
  people and keys are `person_only: true`. Don't clear `person_only` to make an agent flow easier.
- **Risk tiers.** `Read` changes nothing (and must not emit events). `Routine` writes and is logged. `Confirmed`
  (irreversible or high-stakes) needs preview → `confirm_token` → commit; the dispatcher enforces it.
- **Writes return the new state and append an event in the same transaction** with `cx.emit(kind, entity_id,
  payload)`. A write command that emits nothing fails as `no_change`: a write that changes nothing is an error.
- **Preview** runs the real command and rolls back. Don't special-case preview in handlers unless an effect leaves
  the database (email, HTTP): skip those when `cx.preview`.
- **Money is `Cents(i64)`** (`visibooks_domain::Cents`). No floats anywhere near money. Parse amounts from strings
  with `"12.34".parse::<Cents>()`, which refuses more than two decimals rather than rounding. Store as `bigint`.
- **Row-level security per company.** Every table holding a company's data has `company_id uuid NOT NULL
  REFERENCES companies(id)` and, in its migration, `SELECT visibooks_enable_rls('<table>');`. The test
  `every_company_table_has_forced_rls` fails otherwise. Company queries run in `cx.tx` (scoped by
  `Store::begin(company_id)`); still write `company_id` on insert.
- **The clock is `cx.now`.** Never call `Utc::now()` in a command or in the domain. Tests move time with
  `app.set_now(..)`.
- **Ledger rules.** A journal entry balances (enforce in the domain and in the database). Posted entries never
  change: a correction is a reversal plus a new entry, linked. A closed period refuses postings into it.
- **Ids are UUIDv7** from `visibooks_store::new_id()`.
- **Queries** are runtime `sqlx::query(...)` with binds, never `query!` macros and never string-built SQL from
  input. Dynamic SQL needs `sqlx::AssertSqlSafe` and must not include input.
- **Errors**: use `CommandError` variants. `CommandError::refused("stable_code", "what a person reads")` for a rule
  saying no; keep codes stable, callers depend on them. `Invalid` for malformed input.
- **Input types** are `#[derive(Deserialize)] #[serde(deny_unknown_fields)]` structs parsed with `parse(input)?`,
  and the registry's `input_schema` must describe the same fields.

## Migrations

One file per change, named `<YYYYMMDDHHMMSS>_<issue>_<what>.sql` with a timestamp later than every existing
migration (use the current UTC time). Never edit a migration that is on `main`; add a new one.

- **Backfills against forced-RLS tables.** Migrations run as the non-bypass app role with no `visibooks.company_id`
  set, so a bare `UPDATE`, `INSERT`, or `DELETE` against any table with `FORCE ROW LEVEL SECURITY` silently matches
  zero rows. Any data-changing statement in a migration that writes or reads a forced-RLS table must run through
  `SELECT visibooks_without_forced_rls('<table>', $$ ... $$)` (or
  `SELECT visibooks_without_forced_rls_tables(ARRAY['<t1>', '<t2>']::regclass[], $$ ... $$)` when the statement
  touches multiple forced-RLS tables). Never write raw `NO FORCE ROW LEVEL SECURITY` in a new migration; the lint
  test `migrations_guard_backfills_against_forced_rls` enforces this. Test every migration backfill across two
  companies with `MigrationTestDb::before(<version>)`.

## Tests

- `docker compose up -d --wait` starts Postgres on 127.0.0.1:5447. Load `.env.example` into the environment
  (`set -a; . ./.env.example; set +a`) so `TEST_DATABASE_URL` is set. Each test process creates its own database.
- Server integration tests use `tests/common/mod.rs`: `TestApp::new()`, `app.person(..)`, `app.company(..)`,
  `app.grant(..)`, `app.agent(..)`, `app.run(..)`, `app.preview(..)`, `app.confirm(..)`, `code(..)`. Start each
  test with `let Some(app) = TestApp::new().await else { return };`. Put an area's tests in
  `crates/visibooks-server/tests/<area>.rs`.
- Domain logic gets unit tests in the domain crate; use `proptest` for invariants (balancing, round trips).
- Port the behavior pinned by the Rails specs the issue lists as test cases.

## Before you push

```
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

All three must pass. CI runs the same and fails if any database test skipped.

## Pull requests

- One issue per branch and pull request. Title: what it does. Body: `Closes #<n>`, what you built, what you
  deliberately left out and why, and any question for the reviewer.
- Keep to the issue's scope. If you need something another open issue owns, build the smallest piece you need
  and say so in the PR.
- This repository is public. Never commit secrets, real customer, vendor or person names, real amounts from
  anyone's books, email addresses or internal hostnames. Test data is invented.
- Don't edit `AGENTS.md`, CI or the foundation (`commands/mod.rs` dispatch, `auth.rs`, the foundation migration)
  beyond adding your area's lines, unless the issue is about them.
