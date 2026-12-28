#!/usr/bin/env bash
# First-boot initialization for the Postgres 17 Kamal accessory.
#
# Creates a dedicated application role that is NOT a superuser and CANNOT
# bypass row-level security (NOSUPERUSER NOBYPASSRLS), and makes it the owner
# of the application database so `visibooks-server migrate` can apply schema
# migrations while Postgres genuinely enforces FORCE ROW LEVEL SECURITY on
# every company table.
set -euo pipefail

: "${VISIBOOKS_DB_USER:=visibooks}"
: "${VISIBOOKS_DB_NAME:=visibooks}"
: "${VISIBOOKS_DB_PASSWORD:?VISIBOOKS_DB_PASSWORD must be set in .kamal/secrets}"

if [ "$VISIBOOKS_DB_PASSWORD" = "visibooks" ]; then
  echo "ERROR: refusing to initialize database with the default dev password 'visibooks'" >&2
  exit 1
fi

psql -v ON_ERROR_STOP=1 \
  --username "$POSTGRES_USER" \
  --dbname "$POSTGRES_DB" \
  --set=app_user="$VISIBOOKS_DB_USER" \
  --set=app_db="$VISIBOOKS_DB_NAME" \
  --set=app_pass="$VISIBOOKS_DB_PASSWORD" <<'SQL'
SELECT format(
  'CREATE ROLE %I LOGIN PASSWORD %L NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE',
  :'app_user',
  :'app_pass'
)
WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = :'app_user')
\gexec

SELECT format(
  'CREATE DATABASE %I OWNER %I',
  :'app_db',
  :'app_user'
)
WHERE NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = :'app_db')
\gexec
SQL
