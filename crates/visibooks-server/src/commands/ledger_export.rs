use std::io::{Cursor, Write as _};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::beancount::{
    self, BEANCOUNT_CONTENT_TYPE, BEANCOUNT_FORMAT_VERSION, beancount_blob_key, beancount_filename,
};
use visibooks_domain::ledger_export::{
    self, DOWNLOAD_URL_TTL_SECS, ExportFormat, ExportLimits, ExportRowCounts, FORMAT_VERSION, LIST_DEFAULT_LIMIT,
    LIST_MAX_LIMIT, LedgerExportError,
};
use visibooks_domain::permissions::{self, Permission};
use visibooks_store::ledger_exports::{self as store, LedgerExportRow, NewLedgerExport, SnapshotLoadError};
use visibooks_store::new_id;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::storage::SignedDownloadRequest;

const ZIP_CONTENT_TYPE: &str = "application/zip";

fn content_type_for(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Archive => ZIP_CONTENT_TYPE,
        ExportFormat::Beancount => BEANCOUNT_CONTENT_TYPE,
    }
}

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "ledger_export.create" => create(cx, parse(input)?).await,
        "ledger_export.list" => list(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    #[serde(default)]
    format: ExportFormat,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    limit: Option<i64>,
}

#[derive(Serialize)]
struct SerializedLedgerExport {
    id: Uuid,
    format: ExportFormat,
    format_version: i32,
    filename: String,
    snapshot_at: DateTime<Utc>,
    as_of: NaiveDate,
    database_snapshot: String,
    sha256: String,
    byte_size: i64,
    uncompressed_bytes: i64,
    row_counts: ExportRowCounts,
    created_by: Option<Uuid>,
    created_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct SerializedLedgerExportListItem {
    #[serde(flatten)]
    export: SerializedLedgerExport,
    download_url: String,
    download_url_expires_at: DateTime<Utc>,
}

fn serialize_export(row: LedgerExportRow) -> SerializedLedgerExport {
    SerializedLedgerExport {
        id: row.id,
        format: row.format,
        format_version: row.format_version,
        filename: row.filename,
        snapshot_at: row.snapshot_at,
        as_of: row.as_of,
        database_snapshot: row.database_snapshot,
        sha256: row.sha256,
        byte_size: row.byte_size,
        uncompressed_bytes: row.uncompressed_bytes,
        row_counts: row.row_counts,
        created_by: row.created_by,
        created_at: row.created_at,
    }
}

fn pack_zip(files: &[(String, Vec<u8>)]) -> anyhow::Result<Vec<u8>> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in files {
            writer.start_file(name, options)?;
            writer.write_all(bytes)?;
        }
        writer.finish()?;
    }
    Ok(cursor.into_inner())
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    match input.format {
        ExportFormat::Archive => create_archive(cx).await,
        ExportFormat::Beancount => create_beancount(cx).await,
    }
}

async fn create_archive(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    if !store::try_lock_company(&mut cx.tx, cx.company_id).await? {
        return Err(CommandError::refused(
            "export_in_progress",
            "another ledger export is already running for this company; try again shortly",
        ));
    }

    let as_of = cx.now.date_naive();
    let limits = ExportLimits::DEFAULT;

    // Capture the entire ledger snapshot and live report outputs inside ONE
    // REPEATABLE READ, READ ONLY transaction scoped to this company, using the
    // long-running timeout budget so large exports are not cut short by the
    // ordinary request statement timeout.
    let mut snap_tx = cx
        .store
        .begin_repeatable_read_only_with_timeout(cx.company_id, cx.state.http_timeouts.long_running)
        .await?;
    let loaded = match store::load_snapshot(&mut snap_tx, cx.company_id, limits).await {
        Ok(loaded) => loaded,
        Err(SnapshotLoadError::TooLarge(msg)) => {
            snap_tx.rollback().await.ok();
            return Err(CommandError::refused("export_too_large", msg));
        }
        Err(SnapshotLoadError::CompanyNotFound) => {
            snap_tx.rollback().await.ok();
            return Err(CommandError::NotFound("company"));
        }
        Err(SnapshotLoadError::Db(err)) => {
            snap_tx.rollback().await.ok();
            return Err(CommandError::Internal(err));
        }
    };

    let from = ledger_export::earliest_eligible_date(&loaded.snapshot.journal_entries, as_of);
    let account_order: Vec<Uuid> = loaded.snapshot.accounts.iter().map(|a| a.id).collect();
    let live_reports = store::load_live_reports(&mut snap_tx, from, as_of, &account_order).await;
    snap_tx.rollback().await.ok();
    let (live_tb, live_gl) = live_reports?;

    let export_id = new_id();
    let now = cx.now;
    let database_snapshot = loaded.database_snapshot.clone();
    let snapshot = loaded.snapshot;
    let (as_of_built, filename, row_counts, uncompressed_bytes_usize, zip_bytes, sha256) =
        tokio::task::spawn_blocking(move || -> Result<_, CommandError> {
            let built = ledger_export::build_export_files(
                export_id,
                &snapshot,
                &live_tb,
                &live_gl,
                now,
                &database_snapshot,
                limits,
            )
            .map_err(|e| match e {
                LedgerExportError::TooLarge(msg) => CommandError::refused("export_too_large", msg),
                LedgerExportError::IntegrityMismatch(msg) => CommandError::refused("export_integrity_mismatch", msg),
            })?;
            let zip_bytes = pack_zip(&built.files).map_err(CommandError::Internal)?;
            let sha256 = hex::encode(Sha256::digest(&zip_bytes));
            Ok((
                built.as_of,
                built.filename,
                built.row_counts,
                built.uncompressed_bytes,
                zip_bytes,
                sha256,
            ))
        })
        .await
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("ledger export worker panicked: {e}")))??;

    let byte_size =
        i64::try_from(zip_bytes.len()).map_err(|_| CommandError::Invalid("archive size overflow".into()))?;
    let uncompressed_bytes = i64::try_from(uncompressed_bytes_usize)
        .map_err(|_| CommandError::Invalid("uncompressed size overflow".into()))?;

    // Recheck authorization on cx.tx (READ COMMITTED) after snapshot
    // generation before persisting or delivering a permanent copy.
    if let Actor::Person { person_id } = cx.actor {
        let current_role = super::access_control::resolve_person_role_in_tx(cx, cx.company_id, *person_id).await?;
        if !current_role.is_some_and(|r| permissions::role_allows(r, Permission::Admin)) {
            return Err(CommandError::Forbidden(
                "ledger_export.create needs the admin permission".into(),
            ));
        }
    }

    let blob_key = ledger_export::blob_key(cx.company_id, export_id);
    let created_by = match cx.actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    };

    let row = store::create(
        &mut cx.tx,
        cx.company_id,
        NewLedgerExport {
            id: export_id,
            format: ExportFormat::Archive,
            format_version: FORMAT_VERSION as i32,
            snapshot_at: cx.now,
            as_of: as_of_built,
            database_snapshot: &loaded.database_snapshot,
            filename: &filename,
            blob_key: &blob_key,
            sha256: &sha256,
            byte_size,
            uncompressed_bytes,
            row_counts: &row_counts,
            created_by,
        },
        cx.now,
    )
    .await?;

    // Audit event must succeed before storing the blob or delivering a URL.
    cx.emit(
        "ledger_export.generated",
        Some(row.id),
        json!({
            "export_id": row.id,
            "format": row.format,
            "format_version": row.format_version,
            "snapshot_at": row.snapshot_at,
            "as_of": row.as_of,
            "database_snapshot": row.database_snapshot,
            "sha256": row.sha256,
            "byte_size": row.byte_size,
            "uncompressed_bytes": row.uncompressed_bytes,
        }),
    )
    .await?;

    if cx.preview {
        return Ok(json!({
            "export": serialize_export(row),
        }));
    }

    cx.blobs
        .put(&row.blob_key, &zip_bytes, ZIP_CONTENT_TYPE)
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    cx.defer_blob_delete_on_rollback(row.blob_key.clone());

    let download_url = cx
        .blobs
        .signed_download_url(SignedDownloadRequest {
            key: &row.blob_key,
            filename: &row.filename,
            content_type: ZIP_CONTENT_TYPE,
            now: cx.now,
            expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
        })
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);

    Ok(json!({
        "export": serialize_export(row),
        "download_url": download_url,
        "download_url_expires_at": expires_at,
    }))
}

async fn create_beancount(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    if !store::try_lock_company(&mut cx.tx, cx.company_id).await? {
        return Err(CommandError::refused(
            "export_in_progress",
            "another ledger export is already running for this company; try again shortly",
        ));
    }

    let as_of = cx.now.date_naive();
    let limits = ExportLimits::DEFAULT;

    let mut snap_tx = cx
        .store
        .begin_repeatable_read_only_with_timeout(cx.company_id, cx.state.http_timeouts.long_running)
        .await?;
    let loaded = match store::load_beancount_snapshot(&mut snap_tx, cx.company_id, limits).await {
        Ok(loaded) => loaded,
        Err(SnapshotLoadError::TooLarge(msg)) => {
            snap_tx.rollback().await.ok();
            return Err(CommandError::refused("export_too_large", msg));
        }
        Err(SnapshotLoadError::CompanyNotFound) => {
            snap_tx.rollback().await.ok();
            return Err(CommandError::NotFound("company"));
        }
        Err(SnapshotLoadError::Db(err)) => {
            snap_tx.rollback().await.ok();
            return Err(CommandError::Internal(err));
        }
    };
    snap_tx.rollback().await.ok();

    let export_id = new_id();
    let company_id = cx.company_id;
    let period_count = loaded.period_count;
    let snapshot = loaded.snapshot;
    let row_counts = ExportRowCounts {
        accounts: snapshot.accounts.len(),
        periods: period_count,
        journal_entries: snapshot.journal_entries.len(),
        journal_lines: snapshot.journal_lines.len(),
        trial_balance: 0,
        general_ledger: 0,
        general_ledger_balances: 0,
    };

    let (beancount_bytes, sha256, balance_assertions_emitted, balance_assertions_skipped) =
        tokio::task::spawn_blocking(move || -> Result<_, CommandError> {
            let built = beancount::format_beancount(&snapshot, limits).map_err(|e| match e {
                LedgerExportError::TooLarge(msg) => CommandError::refused("export_too_large", msg),
                LedgerExportError::IntegrityMismatch(msg) => CommandError::refused("export_integrity_mismatch", msg),
            })?;
            let bytes = built.content.into_bytes();
            let sha256 = hex::encode(Sha256::digest(&bytes));
            Ok((
                bytes,
                sha256,
                built.balance_assertions_emitted,
                built.balance_assertions_skipped,
            ))
        })
        .await
        .map_err(|e| CommandError::Internal(anyhow::anyhow!("beancount export worker panicked: {e}")))??;

    let byte_size =
        i64::try_from(beancount_bytes.len()).map_err(|_| CommandError::Invalid("export size overflow".into()))?;

    // Recheck authorization on cx.tx (READ COMMITTED) after snapshot
    // generation before persisting or delivering a permanent copy.
    if let Actor::Person { person_id } = cx.actor {
        let current_role = super::access_control::resolve_person_role_in_tx(cx, cx.company_id, *person_id).await?;
        if !current_role.is_some_and(|r| permissions::role_allows(r, Permission::Admin)) {
            return Err(CommandError::Forbidden(
                "ledger_export.create needs the admin permission".into(),
            ));
        }
    }

    let filename = beancount_filename(company_id, as_of);
    let blob_key = beancount_blob_key(company_id, export_id);
    let created_by = match cx.actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    };

    let row = store::create(
        &mut cx.tx,
        cx.company_id,
        NewLedgerExport {
            id: export_id,
            format: ExportFormat::Beancount,
            format_version: BEANCOUNT_FORMAT_VERSION as i32,
            snapshot_at: cx.now,
            as_of,
            database_snapshot: &loaded.database_snapshot,
            filename: &filename,
            blob_key: &blob_key,
            sha256: &sha256,
            byte_size,
            uncompressed_bytes: byte_size,
            row_counts: &row_counts,
            created_by,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "ledger_export.generated",
        Some(row.id),
        json!({
            "export_id": row.id,
            "format": row.format,
            "format_version": row.format_version,
            "snapshot_at": row.snapshot_at,
            "as_of": row.as_of,
            "database_snapshot": row.database_snapshot,
            "sha256": row.sha256,
            "byte_size": row.byte_size,
            "uncompressed_bytes": row.uncompressed_bytes,
            "balance_assertions_emitted": balance_assertions_emitted,
            "balance_assertions_skipped": balance_assertions_skipped,
        }),
    )
    .await?;

    if cx.preview {
        return Ok(json!({
            "export": serialize_export(row),
            "balance_assertions_emitted": balance_assertions_emitted,
            "balance_assertions_skipped": balance_assertions_skipped,
        }));
    }

    cx.blobs
        .put(&row.blob_key, &beancount_bytes, BEANCOUNT_CONTENT_TYPE)
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    cx.defer_blob_delete_on_rollback(row.blob_key.clone());

    let download_url = cx
        .blobs
        .signed_download_url(SignedDownloadRequest {
            key: &row.blob_key,
            filename: &row.filename,
            content_type: BEANCOUNT_CONTENT_TYPE,
            now: cx.now,
            expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
        })
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);

    Ok(json!({
        "export": serialize_export(row),
        "download_url": download_url,
        "download_url_expires_at": expires_at,
        "balance_assertions_emitted": balance_assertions_emitted,
        "balance_assertions_skipped": balance_assertions_skipped,
    }))
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let limit = match input.limit {
        Some(n) if !(1..=LIST_MAX_LIMIT).contains(&n) => {
            return Err(CommandError::Invalid(format!(
                "limit must be between 1 and {LIST_MAX_LIMIT}"
            )));
        }
        Some(n) => n,
        None => LIST_DEFAULT_LIMIT,
    };

    let rows = store::list(&mut cx.tx, limit).await?;
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let download_url = cx
            .blobs
            .signed_download_url(SignedDownloadRequest {
                key: &row.blob_key,
                filename: &row.filename,
                content_type: content_type_for(row.format),
                now: cx.now,
                expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
            })
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        items.push(SerializedLedgerExportListItem {
            export: serialize_export(row),
            download_url,
            download_url_expires_at: expires_at,
        });
    }

    Ok(json!({ "exports": items }))
}
