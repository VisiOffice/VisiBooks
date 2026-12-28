# Deploying VisiBooks (Kamal 2)

VisiBooks is deployed as a stateless Rust API/MCP container (`visibooks-server`,
with `visibooks-import-rails` bundled in the same image) alongside a Postgres 17
accessory managed by **Kamal 2**. No web UI is built yet; this runbook brings up
the API and MCP server with a healthy `GET /health` endpoint on a fresh Debian
host with Docker.

Images are built **off the target server** (on your deploying machine or a
dedicated remote Docker builder) and pushed to `ghcr.io/visioffice/visibooks`.
The target server never compiles Rust or runs `cargo`.

> **Public repository rule:** Never commit hostnames, IP addresses, domains,
> usernames, registry tokens, passwords, or secrets. Keep `.kamal/secrets`
> local (it is gitignored) and inject secrets from your password manager at
> deploy time.

---

## 1. Prerequisites

- **Target host:** A Debian 12+ (`linux/amd64`) host reachable over SSH
  (placeholder IP `203.0.113.10` below) with Docker installed (or `root` SSH
  access so `kamal setup` can install Docker).
- **DNS:** An `A`/`AAAA` record pointing your domain (placeholder
  `books.example.com`) to the target host.
- **Deploying machine:**
  - Docker with Buildx (`docker buildx version`)
  - Kamal 2 (`kamal version`, tested with Kamal 2.12)
  - A GitHub PAT with `write:packages` and `read:packages` for `ghcr.io`
  - Your password manager CLI (for example `vp run --env ...` or `op run`)

---

## 2. Configure Environment & Secrets

1. Review [deploy/env.example](../deploy/env.example) for every setting the
   server and `config/deploy.yml` accept, marked required vs optional.
2. Copy `.kamal/secrets.example` to `.kamal/secrets` (gitignored):

   ```bash
   cp .kamal/secrets.example .kamal/secrets
   ```

3. Generate strong secrets and store them in your password manager (never in
   git):

   ```bash
   # Postgres superuser password (admin/backups only; app never uses this role)
   openssl rand -hex 24

   # App role (`visibooks`, NOSUPERUSER NOBYPASSRLS) password
   # Using hex avoids URL-encoding issues in DATABASE_URL.
   openssl rand -hex 24

   # Master key (>= 32 bytes hex) for confirm tokens, download signatures, and
   # at-rest credential encryption. Keep this stable across deploys.
   openssl rand -hex 32
   ```

4. Supply both deploy-time environment variables and secrets via your password
   manager when invoking Kamal:

   ```bash
   export VISIBOOKS_DEPLOY_HOST="203.0.113.10"
   export VISIBOOKS_DEPLOY_DOMAIN="books.example.com"
   export VISIBOOKS_REGISTRY_USERNAME="your-github-username"
   # Safe test defaults:
   export VISIBOOKS_OUTBOUND="off"
   export VISIBOOKS_MAIL_BACKEND="recording"
   export VISIBOOKS_STORAGE_BACKEND="local"

   # Validate the rendered Kamal config without touching any server:
   vp run --env <your-env-spec> -- kamal config
   ```

   If any required site-specific variable (`VISIBOOKS_DEPLOY_HOST`,
   `VISIBOOKS_DEPLOY_DOMAIN`, `VISIBOOKS_REGISTRY_USERNAME`) is missing or
   blank, `config/deploy.yml` raises an explicit error naming the variable.

### Optional: Building on a Remote Docker Builder

By default `config/deploy.yml` builds locally for `linux/amd64`. If you deploy
from an Apple Silicon laptop or want faster `linux/amd64` Rust builds on a
dedicated build host, set:

```bash
export VISIBOOKS_BUILDER_REMOTE="ssh://docker@builder.example.com"
```

Kamal will build on that remote host (`local: false`) and push the image to
`ghcr.io`; the target production/test host still only pulls pre-built images.

---

## 3. TLS Topologies

`config/deploy.yml` supports two proxy modes through environment variables:

### Mode A: Direct TLS via `kamal-proxy` (default, fresh host)

Use this when nothing else listens on ports `80` and `443` on the target host.
`kamal-proxy` obtains and renews Let's Encrypt certificates for
`VISIBOOKS_DEPLOY_DOMAIN` automatically.

```bash
export VISIBOOKS_PROXY_SSL="true"
export VISIBOOKS_PROXY_HTTP_PORT="80"
export VISIBOOKS_PROXY_HTTPS_PORT="443"
# Leave VISIBOOKS_PROXY_BIND_IP unset
```

### Mode B: Behind an Existing TLS-Terminating Proxy (Caddy / Nginx / Traefik)

Use this when the host already runs another reverse proxy on ports `80`/`443`.
Bind `kamal-proxy` to loopback on alternate ports and disable its built-in TLS
while forwarding proxy headers:

```bash
export VISIBOOKS_PROXY_SSL="false"
export VISIBOOKS_PROXY_FORWARD_HEADERS="true"
export VISIBOOKS_PROXY_HTTP_PORT="8080"
export VISIBOOKS_PROXY_HTTPS_PORT="8443"
export VISIBOOKS_PROXY_BIND_IP="127.0.0.1"
```

Then route `books.example.com` from your outer proxy to `127.0.0.1:8080`.
Example Caddy site block:

```caddyfile
books.example.com {
    reverse_proxy 127.0.0.1:8080 {
        header_up Host {host}
        header_up X-Forwarded-Proto {scheme}
    }
}
```

Example Nginx `location` block:

```nginx
location / {
    proxy_pass http://127.0.0.1:8080;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
}
```

In both modes, if you enable suite OIDC sign-in, set
`VISIBOOKS_AUTH_PUBLIC_ORIGIN="https://books.example.com"` and
`VISIBOOKS_AUTH_PRODUCTION="true"` so cookies use `__Host-` + `Secure`.

---

## 4. First-Time Setup

Run all Kamal commands with your password manager wrapper (shown below with
`vp run --env <your-env-spec> -- ...`).

### Step 1: Bootstrap the host, proxy, and Postgres 17 accessory

```bash
# Ensure Docker is installed, log in to ghcr.io, boot kamal-proxy, boot Postgres,
# build and push the image, and start the app container:
vp run --env <your-env-spec> -- kamal setup
```

(Alternatively, to bring up Postgres before the first app container starts:
`kamal server bootstrap`, `kamal proxy boot`, `kamal accessory boot db`,
`kamal build push`, then run migrations below and `kamal deploy`.)

### Step 2: Verify the Postgres role enforces Row-Level Security

The Postgres 17 accessory runs [deploy/postgres-init.sh](../deploy/postgres-init.sh)
on first initialization to create the `visibooks` role with
`NOSUPERUSER NOBYPASSRLS` and make it the owner of the `visibooks` database.
Verify that RLS cannot be bypassed:

```bash
vp run --env <your-env-spec> -- kamal accessory exec db --reuse \
  "psql -U postgres -tAc \"SELECT rolname, rolsuper, rolbypassrls FROM pg_roles WHERE rolname = 'visibooks'\""
```

Expected output:

```text
visibooks|f|f
```

Confirm Postgres is **not** published on any host port (`docker ps` on the host
should show `5432/tcp` with no `0.0.0.0:5432->` binding).

### Step 3: Run database migrations explicitly

Startup migrations are disabled in `config/deploy.yml`
(`VISIBOOKS_MIGRATE_ON_BOOT=false`). Run migrations explicitly:

```bash
vp run --env <your-env-spec> -- kamal app exec --primary --reuse "visibooks-server migrate"
```

This applies both VisiBooks ledger migrations and `webauth` session table
migrations idempotently.

### Step 4: Verify `/health` and startup logs

```bash
curl -fsS https://books.example.com/health
# Expected: {"ok":true}

vp run --env <your-env-spec> -- kamal app logs -n 50
```

Confirm the JSON startup logs show:
- `"startup migrations disabled (VISIBOOKS_MIGRATE_ON_BOOT=false)"`
- `"outbound network delivery is disabled (VISIBOOKS_OUTBOUND=off)"`
- `"listening"` on `0.0.0.0:8090`

---

## 5. Creating the First Person and Company

### With Suite OIDC Sign-In (`VISIBOOKS_AUTH_*` configured)

1. Register `https://books.example.com/auth/callback` as an allowed redirect URI
   on your suite OIDC client (`VISIBOOKS_AUTH_CLIENT_ID`).
2. Visit `https://books.example.com/auth/login` in a browser and sign in through
   the suite issuer. First sign-in automatically creates your `people` row
   keyed by `(issuer, subject)` and sets the session cookie.
3. Verify your session:

   ```bash
   curl -fsS -b cookies.txt https://books.example.com/api/auth/session
   ```

4. Create your first company (include `"organisation_id"` in hosted suite mode;
   omit it in self-hosted mode):

   ```bash
   curl -fsS -b cookies.txt -X POST https://books.example.com/api/companies \
     -H "Content-Type: application/json" \
     -d '{
       "name": "Northwind LLC",
       "base_currency": "USD",
       "fiscal_year_start_month": 1,
       "organisation_id": "00000000-0000-0000-0000-000000000000"
     }'
   ```

5. Open the company's books before posting journal entries (nothing posts until
   `opening_balance.save` sets `ledger_start_date`). Because
   `opening_balance.save` is a `Confirmed` command, preview first and then
   commit with the returned `confirm_token`:

   ```bash
   COMPANY_ID="<company-uuid-from-step-4>"

   # Preview to obtain confirm_token
   curl -fsS -b cookies.txt -X POST \
     "https://books.example.com/api/companies/${COMPANY_ID}/commands/opening_balance.save" \
     -H "Content-Type: application/json" \
     -d '{"preview": true, "input": {"ledger_start_date": "2026-01-01", "lines": []}}'

   # Commit with confirm_token
   curl -fsS -b cookies.txt -X POST \
     "https://books.example.com/api/companies/${COMPANY_ID}/commands/opening_balance.save" \
     -H "Content-Type: application/json" \
     -d '{"confirm_token": "<token>", "input": {"ledger_start_date": "2026-01-01", "lines": []}}'
   ```

### Importing an Existing Company from Legacy Rails

The container bundles `visibooks-import-rails`. Follow
[docs/cutover.md](cutover.md) and run it inside the container via
`kamal app exec --primary --reuse "visibooks-import-rails ..."` with
`RAILS_DATABASE_URL` supplied on the command line (never stored permanently in
container config).

---

## 6. Routine Deploy

Migrations run as an explicit step before deploying the new container.

```bash
# 1. Build for linux/amd64 off the server and push to ghcr.io
vp run --env <your-env-spec> -- kamal build push

# 2. Run pending migrations using the newly pushed image (before traffic swaps)
vp run --env <your-env-spec> -- kamal app exec --primary "visibooks-server migrate"
# (Or, if re-running migrations on the already-running container:)
# vp run --env <your-env-spec> -- kamal app exec --primary --reuse "visibooks-server migrate"

# 3. Deploy the pre-built image (gapless swap after /health passes)
vp run --env <your-env-spec> -- kamal deploy --skip-push

# 4. Verify health and logs
curl -fsS https://books.example.com/health
vp run --env <your-env-spec> -- kamal app logs -n 40
```

---

## 7. Rollback

List recent deployed versions and roll back to a known-good Git SHA:

```bash
vp run --env <your-env-spec> -- kamal app containers
vp run --env <your-env-spec> -- kamal rollback <previous-git-sha>
```

> **Note on migrations:** VisiBooks migrations are forward-only. Keep schema
> changes additive (expand-contract) so an older binary can still run against a
> migrated database during a rollback. If a migration is not backward-compatible,
> restore the pre-deploy database backup (Section 8) before rolling back.

---

## 8. Backup and Restore

Back up **both** the Postgres database and the `visibooks_blobs` Docker volume
(for local blob storage). Store backups off-host and encrypted.

### Backup Postgres (`pg_dump` from the accessory)

```bash
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"

ssh "${VISIBOOKS_DEPLOY_SSH_USER:-root}@${VISIBOOKS_DEPLOY_HOST}" \
  "docker exec visibooks-db pg_dump -U postgres -Fc visibooks" \
  > "visibooks-db-${STAMP}.dump"
```

### Backup Local Blob Storage Volume (`visibooks_blobs`)

```bash
ssh "${VISIBOOKS_DEPLOY_SSH_USER:-root}@${VISIBOOKS_DEPLOY_HOST}" \
  "docker run --rm -v visibooks_blobs:/data:ro debian:bookworm-slim tar -C /data -czf - ." \
  > "visibooks-blobs-${STAMP}.tar.gz"
```

### Restore Postgres and Blobs

1. Stop the app container so no writes occur during restore:

   ```bash
   vp run --env <your-env-spec> -- kamal app stop
   ```

2. Recreate the `visibooks` database owned by the non-superuser `visibooks`
   role and restore the dump:

   ```bash
   ssh "${VISIBOOKS_DEPLOY_SSH_USER:-root}@${VISIBOOKS_DEPLOY_HOST}" \
     "docker exec -i visibooks-db psql -U postgres -v ON_ERROR_STOP=1 -c \
       'DROP DATABASE IF EXISTS visibooks; CREATE DATABASE visibooks OWNER visibooks;'"

   ssh "${VISIBOOKS_DEPLOY_SSH_USER:-root}@${VISIBOOKS_DEPLOY_HOST}" \
     "docker exec -i visibooks-db pg_restore -U postgres --no-owner --role=visibooks -d visibooks" \
     < "visibooks-db-${STAMP}.dump"
   ```

   Verify `rolsuper = f` and `rolbypassrls = f` on `visibooks` again after
   restore (Section 4, Step 2).

3. Restore the `visibooks_blobs` volume and ensure UID/GID `10001:10001`
   (`visibooks:visibooks`) owns the files:

   ```bash
   ssh "${VISIBOOKS_DEPLOY_SSH_USER:-root}@${VISIBOOKS_DEPLOY_HOST}" \
     "docker run --rm -i -v visibooks_blobs:/data debian:bookworm-slim \
       sh -c 'rm -rf /data/* && tar -C /data -xzf - && chown -R 10001:10001 /data'" \
     < "visibooks-blobs-${STAMP}.tar.gz"
   ```

4. Start the app container and verify `/health`:

   ```bash
   vp run --env <your-env-spec> -- kamal app start
   curl -fsS https://books.example.com/health
   ```

---

## 9. Upgrading Postgres

### Minor Upgrades (e.g. 17.x to 17.y)

1. Take a fresh `pg_dump` backup (Section 8).
2. Reboot the accessory so Docker pulls the latest `postgres:17` patch image:

   ```bash
   vp run --env <your-env-spec> -- kamal accessory reboot db
   ```

3. Verify `/health` and run `SELECT version();` inside `visibooks-db`.

### Major Upgrades (e.g. Postgres 17 to 18)

Postgres data directories are not binary-compatible across major versions.

1. Stop the app container (`kamal app stop`) and take a verified `pg_dump -Fc`
   backup (Section 8).
2. Stop and remove the old accessory (`kamal accessory remove db`) and rename
   or archive the old `visibooks_pgdata` volume (keep it until the upgrade is
   verified).
3. Update `accessories.db.image` in `config/deploy.yml` to the new major
   version (e.g. `docker.io/library/postgres:18`) and boot the fresh accessory
   (`kamal accessory boot db`).
4. Verify `visibooks` has `rolsuper = f` and `rolbypassrls = f`.
5. Restore the `pg_dump` backup into the new instance (Section 8) and run
   `ANALYZE` across the database.
6. Start the app (`kamal app start`) and verify `/health` and a test query.

---

## 10. The Outbound Safety Switch (`VISIBOOKS_OUTBOUND`)

`VISIBOOKS_OUTBOUND` accepts `off` or `on` and defaults to **`off`** in both
the `Dockerfile` and `config/deploy.yml`. The server logs the active mode once
at startup.

### Behavior when `VISIBOOKS_OUTBOUND=off`

| Component | Behavior when `off` |
| --- | --- |
| Email (`Mailer` / AWS SES) | Uses `DisabledMailer` (never constructs `SesMailer` or reads SES secrets; sends refuse cleanly) |
| Mobile push (`ExpoPush`) | Uses `DisabledExpoPush` (never constructs `HttpExpoPush`) |
| Outbound webhooks (including Payvy webhooks) | Uses `DisabledWebhookHttpClient` (no DNS lookup, no HTTP POST) |
| Stripe (`StripePayouts`, `StripeConnect`, checkout) | Uses unconfigured stubs (never constructs HTTP clients or reads Stripe keys) |
| AWS SES SNS webhook cert fetch / confirm | Uses `DisabledSnsHttpClient` |
| Receipt cloud OCR (Google Document AI) | Uses `UnconfiguredOcr` (local `pdftotext`/`lopdf` extraction still runs) |
| Outbound workers (`outbox_retry`, `push_outbox`, `statement_schedule`, `invoice_reminders`, `webhook_delivery`, `weekly_health_digest`, `daily_digest`) | **Do not spawn** (queued rows stay untouched instead of failing or exhausting retries) |
| Local workers (`billing_plans`, `health_snapshots`, `receipt_extraction`) | Spawn normally (local DB and local PDF text only) |
| Scheduler (`recurring.post_due_auto`, nightly autopilot) | Spawns, but every pass is skipped: no leases taken and no scheduled entries posted, so a test server never changes company books on its own |
| Health, OIDC sign-in, companies, ledger/MCP/REST APIs | Work normally |

### Enabling Outbound Delivery

Before setting `VISIBOOKS_OUTBOUND=on` on a test or production server:

1. Verify test-mode credentials (Stripe `sk_test_...`, SES sandbox or verified
   test domain, test webhook endpoints).
2. Export `VISIBOOKS_OUTBOUND=on` alongside the required transport settings in
   your deploy environment and secrets.
3. Run `kamal env push` and `kamal app boot` (or a routine `kamal deploy`), then
   confirm the startup log prints `"outbound network delivery is enabled (VISIBOOKS_OUTBOUND=on)"`.

---

## 11. Database Pool and Request Timeouts

All optional; defaults shown. Set them in `deploy/env` (they pass through `config/deploy.yml` only when set).

| Variable | Default | Meaning |
| --- | --- | --- |
| `VISIBOOKS_DB_MAX_CONNECTIONS` | `20` | Postgres pool size. Keep it below the accessory's `max_connections` (100 by default). |
| `VISIBOOKS_DB_ACQUIRE_TIMEOUT_SECS` | `10` | How long a request waits for a pool connection. |
| `VISIBOOKS_DB_STATEMENT_TIMEOUT_MS` | `30000` | `statement_timeout` for request transactions (`0` disables). The ledger export uses a 300-second limit. `visibooks-server migrate` and `visibooks-import-rails` run without a statement timeout. |
| `VISIBOOKS_REQUEST_TIMEOUT_SECS` | `60` | HTTP request timeout (`0` disables). A timed-out request returns 504 with its `x-request-id`. |
| `VISIBOOKS_LONG_REQUEST_TIMEOUT_SECS` | `300` | HTTP timeout for ledger exports, CSV imports and consolidations (`0` exempts them). |

## 12. Logging and Error Reporting

- By default in `Dockerfile` and `config/deploy.yml`, the server writes
  **structured JSON logs** to `stdout` (`VISIBOOKS_LOG_FORMAT=json`, filtered
  by `RUST_LOG=info`).
- Docker rotates container stdout logs (`max-size=10m` by default in Kamal).
  Inspect recent logs with `kamal app logs` or attach a host log shipper
  (Vector, Fluent Bit, Promtail, etc.) to forward Docker JSON logs to your log
  aggregator and alert on `"level":"ERROR"` events.
- No external error-reporting SDK crate (such as Sentry) is bundled in order to
  avoid heavy dependencies and extra outbound network paths; structured JSON
  error events on `stdout` are the single source of truth.
