use std::collections::HashSet;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::account::NormalBalance;
use visibooks_domain::balance_check::{BalanceCheckSource, extract_csv_closing_balance};
use visibooks_domain::feed_csv::{
    self, BankCsvParseError, DOWNLOAD_URL_TTL_SECS, FeedCsvUploadStatus, FingerprintedRow, MAX_FEED_CSV_BYTES,
    MAX_FEED_CSV_ROWS,
};
use visibooks_store::accounts;
use visibooks_store::balance_checks::{self as store_balance_checks, NewBalanceCheck, UpsertBalanceCheckOutcome};
use visibooks_store::bank_transactions::{self, InsertOutcome, NewImportedTransaction};
use visibooks_store::connections;
use visibooks_store::feed_csv_uploads::{self, CreatePreviewOutcome, FeedCsvUploadRow, MarkImported, NewFeedCsvUpload};
use visibooks_store::new_id;

use super::{CommandError, Cx, automation, parse};
use crate::Actor;
use crate::storage::SignedDownloadRequest;

/// Maximum base64 length (without whitespace) that can decode to `MAX_FEED_CSV_BYTES`.
const MAX_BASE64_LEN: usize = MAX_FEED_CSV_BYTES.div_ceil(3) * 4;

const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 200;
const PRIOR_RANGES_LIMIT: usize = 5;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "feed_csv_upload.preview" => preview(cx, parse(input)?).await,
        "feed_csv_upload.confirm" => confirm(cx, parse(input)?).await,
        "feed_csv_upload.get" => get(cx, parse(input)?).await,
        "feed_csv_upload.list" => list(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn validate_filename(raw: &str) -> Result<&str, CommandError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > 255 {
        return Err(CommandError::Invalid("filename must be 1-255 characters".into()));
    }
    Ok(trimmed)
}

fn decode_csv_base64(raw: &str) -> Result<Vec<u8>, CommandError> {
    let stripped: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if stripped.is_empty() {
        return Err(CommandError::Invalid("file is empty".into()));
    }
    if stripped.len() > MAX_BASE64_LEN {
        return Err(CommandError::refused("file_too_large", "file must be at most 10 MB"));
    }
    let bytes = BASE64_STANDARD
        .decode(&stripped)
        .map_err(|e| CommandError::Invalid(format!("invalid base64 content: {e}")))?;
    if bytes.is_empty() {
        return Err(CommandError::Invalid("file is empty".into()));
    }
    if bytes.len() > MAX_FEED_CSV_BYTES {
        return Err(CommandError::refused("file_too_large", "file must be at most 10 MB"));
    }
    Ok(bytes)
}

fn serialize_upload(u: &FeedCsvUploadRow) -> Value {
    json!({
        "id": u.id,
        "feed_account_id": u.feed_account_id,
        "created_by": u.created_by,
        "prior_upload_id": u.prior_upload_id,
        "filename": u.filename,
        "sha256": u.sha256,
        "byte_size": u.byte_size,
        "status": u.status,
        "column_mapping": u.column_mapping,
        "row_count": u.row_count,
        "imported_count": u.imported_count,
        "duplicate_count": u.duplicate_count,
        "error_count": u.error_count,
        "min_date": u.min_date,
        "max_date": u.max_date,
        "confirm_digest": u.confirm_digest,
        "normalized_sha256": u.normalized_sha256,
        "has_original_file": u.csv_blob_key.is_some(),
        "has_normalized_artifact": u.status == FeedCsvUploadStatus::Imported && u.normalized_blob_key.is_some(),
        "created_at": u.created_at,
        "updated_at": u.updated_at,
    })
}

fn normalized_download_filename(original_filename: &str) -> String {
    let stem = original_filename
        .trim()
        .rsplit_once('.')
        .map(|(s, _)| s)
        .filter(|s| !s.is_empty())
        .unwrap_or("feed_csv_upload");
    format!("{stem}.normalized.json")
}

/// Outcome of the post-import automation hook (owned by issue #55).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostImportOutcome {
    pub run_id: Option<Uuid>,
    pub transfer_matches: usize,
    pub check_matched: usize,
    pub loan_matched: usize,
    pub stripe_payout_matched: usize,
    pub auto_applied: usize,
    pub merchant_applied: usize,
    pub pending_count: i64,
    pub failed: bool,
}

impl From<automation::PostImportOutcome> for PostImportOutcome {
    fn from(o: automation::PostImportOutcome) -> Self {
        Self {
            run_id: o.run_id,
            transfer_matches: o.transfer_matches,
            check_matched: o.check_matched,
            loan_matched: o.loan_matched,
            stripe_payout_matched: o.stripe_payout_matched,
            auto_applied: o.auto_applied,
            merchant_applied: o.merchant_applied,
            pending_count: o.pending_count,
            failed: o.failed,
        }
    }
}

/// Runs the post-import automation pipeline over the company's pending bank
/// inbox backlog inside an isolated savepoint so any failure is recorded and
/// reported (`post_import_failed: true`) without failing the CSV import.
async fn run_post_import_hook(
    cx: &mut Cx<'_>,
    _feed_account_id: Uuid,
    upload_id: Uuid,
    imported_count: usize,
) -> PostImportOutcome {
    automation::run_post_import_isolated(
        cx,
        automation::PostImportOptions {
            only_ids: None,
            exclude_ids: None,
            imported_count,
            trigger: "feed_csv_upload.confirm",
            source_entity_id: Some(upload_id),
        },
    )
    .await
    .into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewInput {
    feed_account_id: Uuid,
    filename: String,
    content_base64: String,
}

async fn preview(cx: &mut Cx<'_>, input: PreviewInput) -> Result<Value, CommandError> {
    let filename = validate_filename(&input.filename)?;
    let bytes = decode_csv_base64(&input.content_base64)?;
    let raw_text = std::str::from_utf8(&bytes).map_err(|_| CommandError::Invalid("file must be valid UTF-8".into()))?;
    let text = feed_csv::strip_bom(raw_text);
    let sha256 = feed_csv::sha256_hex(text.as_bytes());

    let feed_account = connections::get_feed_account(&mut cx.tx, input.feed_account_id)
        .await?
        .ok_or(CommandError::NotFound("feed_account"))?;

    let parsed = feed_csv::parse_bank_csv(text).map_err(|e| match e {
        BankCsvParseError::MalformedCsv(msg) => CommandError::refused("malformed_csv", msg),
    })?;

    if parsed.rows.len() > MAX_FEED_CSV_ROWS {
        return Err(CommandError::refused(
            "too_many_rows",
            format!("CSV exceeds maximum of {MAX_FEED_CSV_ROWS} rows"),
        ));
    }

    if !parsed.column_mapping.has_required_columns() {
        return Err(CommandError::refused(
            "missing_required_columns",
            "CSV must have a date column and an amount column (or debit/credit columns)",
        ));
    }

    let column_mapping_json =
        serde_json::to_value(&parsed.column_mapping).map_err(|e| CommandError::Internal(e.into()))?;
    let row_count = i32::try_from(parsed.rows.len()).map_err(|e| CommandError::Internal(e.into()))?;
    let byte_size = i64::try_from(text.len()).map_err(|e| CommandError::Internal(e.into()))?;
    let csv_blob_key = feed_csv::raw_blob_key(cx.company_id, &sha256);

    // Reuse an already-active `previewed` session for (feed_account, sha256);
    // if the file was previously `imported` (or `cancelled`), start a BRAND NEW
    // `previewed` session linked to the earlier upload via `prior_upload_id`
    // rather than resetting the earlier imported session.
    let (upload, reused_session) = if let Some(active) =
        feed_csv_uploads::find_previewed_by_feed_and_sha256(&mut cx.tx, feed_account.id, &sha256).await?
    {
        let refreshed = feed_csv_uploads::refresh_preview(
            &mut cx.tx,
            active.id,
            filename,
            &csv_blob_key,
            byte_size,
            &column_mapping_json,
            row_count,
            cx.now,
        )
        .await?
        .unwrap_or(active);
        (refreshed, true)
    } else {
        let prior_upload_id = feed_csv_uploads::find_latest_by_feed_and_sha256(&mut cx.tx, feed_account.id, &sha256)
            .await?
            .map(|u| u.id);
        let outcome = feed_csv_uploads::create_preview(
            &mut cx.tx,
            cx.company_id,
            NewFeedCsvUpload {
                id: new_id(),
                feed_account_id: feed_account.id,
                created_by: actor_person_id(cx.actor),
                prior_upload_id,
                csv_blob_key: Some(&csv_blob_key),
                filename,
                sha256: &sha256,
                byte_size,
                column_mapping: &column_mapping_json,
                row_count,
            },
            cx.now,
        )
        .await?;
        match outcome {
            CreatePreviewOutcome::Created(row) => (row, false),
            CreatePreviewOutcome::ExistingPreviewed(existing) => {
                let refreshed = feed_csv_uploads::refresh_preview(
                    &mut cx.tx,
                    existing.id,
                    filename,
                    &csv_blob_key,
                    byte_size,
                    &column_mapping_json,
                    row_count,
                    cx.now,
                )
                .await?
                .unwrap_or(existing);
                (refreshed, true)
            }
        }
    };

    // Store raw CSV bytes content-addressed by SHA-256. Only defer rollback
    // deletion when we are creating the object for the first time so rolling
    // back a re-upload cannot delete an earlier upload's file.
    if !cx.preview {
        let already_stored = cx
            .blobs
            .get(&csv_blob_key)
            .await
            .map_err(|e| CommandError::Internal(e.into()))?
            .is_some();
        cx.blobs
            .put(&csv_blob_key, text.as_bytes(), "text/csv")
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        if !already_stored {
            cx.defer_blob_delete_on_rollback(csv_blob_key.clone());
        }
    }

    let has_txn_id = parsed.has_txn_id();
    let has_balance = parsed.has_balance();
    let fp_batch = feed_csv::fingerprint_rows(&parsed.rows, has_txn_id, has_balance);

    let candidate_fps: Vec<String> = fp_batch.rows.iter().filter_map(|r| r.fingerprint.clone()).collect();
    let unique_dates: Vec<NaiveDate> = fp_batch
        .rows
        .iter()
        .filter(|r| r.fingerprint.is_some())
        .filter_map(|r| r.date)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let existing_fps = feed_csv_uploads::existing_external_ids(&mut cx.tx, feed_account.id, &candidate_fps).await?;
    let existing_date_amounts =
        feed_csv_uploads::existing_date_amounts(&mut cx.tx, feed_account.id, &unique_dates).await?;

    let classified = feed_csv::classify_preview_rows(&fp_batch.rows, &existing_fps, &existing_date_amounts);

    let mut warnings = parsed.warnings;
    warnings.extend(fp_batch.warnings);
    warnings.extend(classified.warnings);

    let prior_ranges =
        feed_csv_uploads::list_recent_imported_ranges(&mut cx.tx, feed_account.id, PRIOR_RANGES_LIMIT).await?;

    cx.emit(
        "feed_csv_upload.previewed",
        Some(upload.id),
        json!({
            "feed_csv_upload_id": upload.id,
            "feed_account_id": feed_account.id,
            "prior_upload_id": upload.prior_upload_id,
            "reused_session": reused_session,
            "filename": upload.filename,
            "sha256": upload.sha256,
            "byte_size": upload.byte_size,
            "row_count": upload.row_count,
            "new_count": classified.new_count,
            "duplicate_count": classified.duplicate_count,
            "cross_source_count": classified.cross_source_count,
            "error_count": classified.error_count,
        }),
    )
    .await?;

    Ok(json!({
        "feed_csv_upload_id": upload.id,
        "feed_csv_upload": serialize_upload(&upload),
        "feed_account_id": feed_account.id,
        "prior_upload_id": upload.prior_upload_id,
        "reused_session": reused_session,
        "delimiter": parsed.delimiter.as_str(),
        "column_mapping": parsed.column_mapping,
        "detected_columns": parsed.detected_columns,
        "has_txn_id": has_txn_id,
        "has_balance": has_balance,
        "rows": classified.rows,
        "stats": classified.stats,
        "new_count": classified.new_count,
        "duplicate_count": classified.duplicate_count,
        "cross_source_count": classified.cross_source_count,
        "error_count": classified.error_count,
        "warnings": warnings,
        "prior_ranges": prior_ranges,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmInput {
    id: Uuid,
    row_indices: Vec<usize>,
    invert_signs: Option<bool>,
}

async fn confirm(cx: &mut Cx<'_>, input: ConfirmInput) -> Result<Value, CommandError> {
    if input.row_indices.is_empty() {
        return Err(CommandError::Invalid("row_indices must not be empty".into()));
    }

    let upload = feed_csv_uploads::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("feed_csv_upload"))?;

    if upload.status == FeedCsvUploadStatus::Cancelled {
        return Err(CommandError::refused("upload_cancelled", "upload has been cancelled"));
    }

    let feed_account = connections::get_feed_account(&mut cx.tx, upload.feed_account_id)
        .await?
        .ok_or(CommandError::NotFound("feed_account"))?;

    let confirm_digest = feed_csv::compute_confirm_digest(&input.row_indices);

    // Check selection conflict before re-reading the blob if already imported
    // with a different digest.
    if upload.status == FeedCsvUploadStatus::Imported
        && upload.confirm_digest.as_deref() != Some(confirm_digest.as_str())
    {
        let mut extra = serde_json::Map::new();
        extra.insert("feed_csv_upload_id".into(), json!(upload.id));
        if let Some(ref existing_digest) = upload.confirm_digest {
            extra.insert("confirm_digest".into(), json!(existing_digest));
        }
        return Err(CommandError::conflict_with(
            "confirm_selection_conflict",
            "upload already confirmed with different selection",
            extra,
        ));
    }

    // Re-read the stored original CSV from blob storage and re-parse + fingerprint.
    let csv_blob_key = upload.csv_blob_key.as_deref().ok_or_else(|| {
        CommandError::refused(
            "csv_file_missing",
            "original CSV file is not stored in blob storage for this upload",
        )
    })?;
    let raw_bytes = cx
        .blobs
        .get(csv_blob_key)
        .await
        .map_err(|e| CommandError::Internal(e.into()))?
        .ok_or_else(|| {
            CommandError::refused(
                "csv_file_missing",
                "original CSV file could not be found in blob storage",
            )
        })?;
    let raw_text = std::str::from_utf8(&raw_bytes)
        .map_err(|_| CommandError::Internal(anyhow::anyhow!("stored CSV blob is not valid UTF-8")))?;
    let text = feed_csv::strip_bom(raw_text);

    let parsed = feed_csv::parse_bank_csv(text).map_err(|e| match e {
        BankCsvParseError::MalformedCsv(msg) => CommandError::refused("malformed_csv", msg),
    })?;
    let fp_batch = feed_csv::fingerprint_rows(&parsed.rows, parsed.has_txn_id(), parsed.has_balance());

    let mut sorted_indices = input.row_indices.clone();
    sorted_indices.sort_unstable();
    sorted_indices.dedup();
    for &idx in &sorted_indices {
        if idx >= fp_batch.rows.len() {
            return Err(CommandError::Invalid(format!(
                "row index {idx} is out of range (0..{})",
                fp_batch.rows.len()
            )));
        }
    }

    let selected_rows: Vec<&FingerprintedRow> = sorted_indices.iter().map(|&idx| &fp_batch.rows[idx]).collect();

    // Idempotent replay when already imported with the exact same selection digest.
    if upload.status == FeedCsvUploadStatus::Imported {
        let selected_fps: Vec<String> = selected_rows.iter().filter_map(|r| r.fingerprint.clone()).collect();
        let existing_ids =
            feed_csv_uploads::list_transaction_ids_by_external_ids(&mut cx.tx, feed_account.id, &selected_fps).await?;

        cx.emit(
            "feed_csv_upload.confirm_replayed",
            Some(upload.id),
            json!({
                "feed_csv_upload_id": upload.id,
                "feed_account_id": feed_account.id,
                "confirm_digest": confirm_digest,
                "imported_count": upload.imported_count,
                "duplicate_count": upload.duplicate_count,
                "error_count": upload.error_count,
            }),
        )
        .await?;

        return Ok(json!({
            "feed_csv_upload_id": upload.id,
            "feed_csv_upload": serialize_upload(&upload),
            "imported_count": upload.imported_count,
            "duplicate_count": upload.duplicate_count,
            "error_count": upload.error_count,
            "imported_transaction_ids": existing_ids,
            "transfer_matches": 0,
            "auto_applied": 0,
            "post_import_failed": false,
            "idempotent_replay": true,
        }));
    }

    let invert_signs = input.invert_signs.unwrap_or(false);
    let mut created_ids: Vec<Uuid> = Vec::new();

    for row in &selected_rows {
        let (Some(fp), Some(date), Some(raw_amount)) = (row.fingerprint.as_deref(), row.date, row.amount_cents) else {
            continue;
        };
        let amount = if invert_signs {
            Cents(
                raw_amount
                    .0
                    .checked_neg()
                    .ok_or_else(|| CommandError::refused("amount_overflow", "cannot invert minimum integer amount"))?,
            )
        } else {
            raw_amount
        };
        let raw_payload = serde_json::to_value(&row.mapped_values).map_err(|e| CommandError::Internal(e.into()))?;

        let outcome = bank_transactions::insert_imported(
            &mut cx.tx,
            cx.company_id,
            &NewImportedTransaction {
                connection_id: feed_account.connection_id,
                feed_account_id: feed_account.id,
                external_id: fp,
                posted_on: date,
                description: row.description.as_deref(),
                amount,
                currency: &feed_account.currency,
                raw_payload: &raw_payload,
                memo: None,
                contact_id: None,
                batch_ref: None,
            },
            cx.now,
        )
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;

        if let InsertOutcome::Inserted(txn) = outcome {
            created_ids.push(txn.id);
        }
    }

    let imported_count = created_ids.len();
    let duplicate_count = selected_rows.len().saturating_sub(imported_count);
    let error_count = fp_batch.rows.iter().filter(|r| r.fingerprint.is_none()).count();

    let mut min_date: Option<NaiveDate> = None;
    let mut max_date: Option<NaiveDate> = None;
    for row in &selected_rows {
        if let Some(d) = row.date {
            min_date = Some(min_date.map_or(d, |m| m.min(d)));
            max_date = Some(max_date.map_or(d, |m| m.max(d)));
        }
    }

    let (artifact_json, normalized_sha256) =
        feed_csv::build_normalized_artifact(&selected_rows, &upload.column_mapping, feed_account.id, cx.now);
    let normalized_blob_key = feed_csv::normalized_blob_key(cx.company_id, &normalized_sha256);

    if !cx.preview {
        let already_stored = cx
            .blobs
            .get(&normalized_blob_key)
            .await
            .map_err(|e| CommandError::Internal(e.into()))?
            .is_some();
        cx.blobs
            .put(&normalized_blob_key, artifact_json.as_bytes(), "application/json")
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        if !already_stored {
            cx.defer_blob_delete_on_rollback(normalized_blob_key.clone());
        }
    }

    let imported_count_i32 = i32::try_from(imported_count).map_err(|e| CommandError::Internal(e.into()))?;
    let duplicate_count_i32 = i32::try_from(duplicate_count).map_err(|e| CommandError::Internal(e.into()))?;
    let error_count_i32 = i32::try_from(error_count).map_err(|e| CommandError::Internal(e.into()))?;

    let updated = feed_csv_uploads::mark_imported(
        &mut cx.tx,
        upload.id,
        MarkImported {
            imported_count: imported_count_i32,
            duplicate_count: duplicate_count_i32,
            error_count: error_count_i32,
            min_date,
            max_date,
            confirm_digest: &confirm_digest,
            normalized_sha256: &normalized_sha256,
            normalized_blob_key: &normalized_blob_key,
        },
        cx.now,
    )
    .await?
    .ok_or_else(|| CommandError::Conflict("upload status changed concurrently".into()))?;

    cx.emit(
        "feed_csv_upload.confirmed",
        Some(updated.id),
        json!({
            "feed_csv_upload_id": updated.id,
            "feed_account_id": feed_account.id,
            "imported_count": updated.imported_count,
            "duplicate_count": updated.duplicate_count,
            "error_count": updated.error_count,
            "invert_signs": invert_signs,
            "min_date": updated.min_date,
            "max_date": updated.max_date,
            "confirm_digest": confirm_digest,
            "normalized_sha256": normalized_sha256,
        }),
    )
    .await?;

    let post_import = run_post_import_hook(cx, feed_account.id, updated.id, imported_count).await;

    // Issue #287 Part 2: When a CSV statement includes a running closing balance
    // for a mapped bank/card account, record it as a balance check (never posted).
    let mut recorded_balance_check_id: Option<Uuid> = None;
    if let Some(account_id) = feed_account.account_id
        && let Some((closing_date, raw_closing)) = extract_csv_closing_balance(&selected_rows)
        && let Some(account) = accounts::get_by_id(&mut cx.tx, account_id).await?
    {
        let expected_cents = if account.normal_balance == NormalBalance::Credit && raw_closing.is_negative() {
            -raw_closing
        } else {
            raw_closing
        };
        let (bc, outcome) = store_balance_checks::upsert(
            &mut cx.tx,
            cx.company_id,
            NewBalanceCheck {
                account_id,
                check_date: closing_date,
                expected_cents,
                source: BalanceCheckSource::CsvUpload,
                source_id: Some(updated.id),
                feed_account_id: Some(feed_account.id),
                note: Some(&updated.filename),
                created_by: actor_person_id(cx.actor),
            },
            cx.now,
        )
        .await?;
        recorded_balance_check_id = Some(bc.id);
        let event_kind = match outcome {
            UpsertBalanceCheckOutcome::Inserted => Some("balance_check.recorded"),
            UpsertBalanceCheckOutcome::Updated => Some("balance_check.updated"),
            UpsertBalanceCheckOutcome::Unchanged => None,
        };
        if let Some(kind) = event_kind {
            cx.emit(
                kind,
                Some(bc.id),
                json!({
                    "balance_check_id": bc.id,
                    "account_id": bc.account_id,
                    "check_date": bc.check_date,
                    "expected_cents": bc.expected_cents,
                    "source": bc.source,
                    "source_id": bc.source_id,
                    "feed_account_id": bc.feed_account_id,
                }),
            )
            .await?;
        }
    }

    Ok(json!({
        "feed_csv_upload_id": updated.id,
        "feed_csv_upload": serialize_upload(&updated),
        "imported_count": updated.imported_count,
        "duplicate_count": updated.duplicate_count,
        "error_count": updated.error_count,
        "imported_transaction_ids": created_ids,
        "recorded_balance_check_id": recorded_balance_check_id,
        "transfer_matches": post_import.transfer_matches,
        "check_matched": post_import.check_matched,
        "loan_matched": post_import.loan_matched,
        "stripe_payout_matched": post_import.stripe_payout_matched,
        "auto_applied": post_import.auto_applied,
        "merchant_applied": post_import.merchant_applied,
        "pending_count": post_import.pending_count,
        "automation_run_id": post_import.run_id,
        "post_import_failed": post_import.failed,
        "idempotent_replay": false,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let upload = feed_csv_uploads::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("feed_csv_upload"))?;

    let ttl = Duration::from_secs(DOWNLOAD_URL_TTL_SECS);
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);

    let original_download_url = match upload.csv_blob_key.as_deref() {
        Some(key) => Some(
            cx.blobs
                .signed_download_url(SignedDownloadRequest {
                    key,
                    filename: &upload.filename,
                    content_type: "text/csv",
                    now: cx.now,
                    expires_in: ttl,
                })
                .await
                .map_err(|e| CommandError::Internal(e.into()))?,
        ),
        None => None,
    };

    let normalized_download_url = if upload.status == FeedCsvUploadStatus::Imported
        && let Some(key) = upload.normalized_blob_key.as_deref()
    {
        let norm_name = normalized_download_filename(&upload.filename);
        Some(
            cx.blobs
                .signed_download_url(SignedDownloadRequest {
                    key,
                    filename: &norm_name,
                    content_type: "application/json",
                    now: cx.now,
                    expires_in: ttl,
                })
                .await
                .map_err(|e| CommandError::Internal(e.into()))?,
        )
    } else {
        None
    };

    Ok(json!({
        "feed_csv_upload": serialize_upload(&upload),
        "original_download_url": original_download_url,
        "normalized_download_url": normalized_download_url,
        "download_url_expires_at": if original_download_url.is_some() || normalized_download_url.is_some() {
            Some(expires_at)
        } else {
            None
        },
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    feed_account_id: Option<Uuid>,
    status: Option<FeedCsvUploadStatus>,
    limit: Option<usize>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    if limit == 0 || limit > MAX_LIST_LIMIT {
        return Err(CommandError::Invalid(format!(
            "limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    let rows = feed_csv_uploads::list(&mut cx.tx, input.feed_account_id, input.status, limit).await?;
    let serialized: Vec<Value> = rows.iter().map(serialize_upload).collect();
    Ok(json!({ "feed_csv_uploads": serialized }))
}
