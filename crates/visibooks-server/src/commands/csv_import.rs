use std::collections::HashSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::csv_import::{
    self, AccountRef, CsvUploadStatus, ExistingPeriodRef, GroupingMode, MAX_CSV_BYTES, MAX_CSV_ROWS, PreviewEntry,
};
use visibooks_domain::ledger::{
    self, EntryKind, EntrySource, EntryType, JournalEntry, JournalLine, LedgerError, PeriodWindow, Side,
};
use visibooks_store::accounts;
use visibooks_store::csv_uploads::{self, CreateError, CsvUploadRow, NewCsvUpload};
use visibooks_store::journal::{self, JournalEntryListItem, NewJournalEntry, NewJournalLine};
use visibooks_store::new_id;
use visibooks_store::periods::{self, Period, PeriodError};

use super::{CommandError, Cx, parse};
use crate::Actor;

/// Maximum base64 length (without whitespace) that can decode to `MAX_CSV_BYTES`.
const MAX_BASE64_LEN: usize = MAX_CSV_BYTES.div_ceil(3) * 4;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "csv_import.preview" => preview(cx, parse(input)?).await,
        "csv_import.confirm" => confirm(cx, parse(input)?).await,
        "csv_import.cancel" => cancel(cx, parse(input)?).await,
        "csv_import.list" => list(cx, parse(input)?).await,
        "csv_import.get" => get(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn actor_person_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    }
}

fn ledger_err(e: LedgerError) -> CommandError {
    CommandError::refused(e.code(), e.to_string())
}

fn period_window(p: &Period) -> PeriodWindow {
    PeriodWindow {
        start_date: p.start_date,
        end_date: p.end_date,
        status: p.status.into(),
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
    if bytes.len() > MAX_CSV_BYTES {
        return Err(CommandError::refused("file_too_large", "file must be at most 10 MB"));
    }
    Ok(bytes)
}

fn duplicate_upload_err(existing_id: Uuid) -> CommandError {
    CommandError::refused(
        "duplicate_upload",
        format!("this file has already been uploaded (csv_upload_id: {existing_id})"),
    )
}

async fn load_account_refs(cx: &mut Cx<'_>) -> Result<Vec<AccountRef>, CommandError> {
    let accts = accounts::list(&mut cx.tx, None, None).await?;
    Ok(accts
        .into_iter()
        .map(|a| AccountRef {
            id: a.id,
            number: a.number,
            name: a.name,
            active: a.active,
        })
        .collect())
}

fn serialize_upload(u: &CsvUploadRow) -> Value {
    json!({
        "id": u.id,
        "created_by": u.created_by,
        "filename": u.filename,
        "sha256": u.sha256,
        "byte_size": u.byte_size,
        "row_count": u.row_count,
        "entry_count": u.entry_count,
        "imported_count": u.imported_count,
        "skipped_count": u.skipped_count,
        "status": u.status,
        "column_mapping": u.column_mapping,
        "grouping_mode": u.grouping_mode,
        "created_at": u.created_at,
        "updated_at": u.updated_at,
    })
}

fn serialize_entry_summary(item: JournalEntryListItem) -> Value {
    let e = item.entry;
    let edit_version = e.edit_version();
    json!({
        "id": e.id,
        "edit_version": edit_version,
        "edit_revision": e.edit_revision,
        "period_id": e.period_id,
        "entry_date": e.entry_date,
        "memo": e.memo,
        "status": e.status,
        "entry_type": e.entry_type,
        "source": e.source,
        "kind": e.kind,
        "contact_id": e.contact_id,
        "csv_upload_id": e.csv_upload_id,
        "created_by": e.created_by,
        "posted_at": e.posted_at,
        "total_debits": item.total_debits,
        "total_credits": item.total_credits,
        "account_summaries": item.account_summaries,
        "created_at": e.created_at,
        "updated_at": e.updated_at,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewInput {
    filename: String,
    content_base64: String,
    grouping_mode: Option<GroupingMode>,
}

async fn preview(cx: &mut Cx<'_>, input: PreviewInput) -> Result<Value, CommandError> {
    let filename = validate_filename(&input.filename)?;
    let bytes = decode_csv_base64(&input.content_base64)?;
    let raw_text = std::str::from_utf8(&bytes).map_err(|_| CommandError::Invalid("file must be valid UTF-8".into()))?;
    let text = csv_import::strip_bom(raw_text);

    let parsed = csv_import::parse_csv(text);
    if parsed.rows.len() > MAX_CSV_ROWS {
        return Err(CommandError::refused(
            "too_many_rows",
            format!("CSV exceeds maximum of {MAX_CSV_ROWS} rows"),
        ));
    }

    let sha256 = hex::encode(Sha256::digest(text.as_bytes()));
    if let Some(existing) = csv_uploads::find_by_sha256(&mut cx.tx, &sha256).await? {
        return Err(duplicate_upload_err(existing.id));
    }

    let grouping_mode = input.grouping_mode.unwrap_or_else(|| parsed.default_grouping_mode());
    let account_refs = load_account_refs(cx).await?;
    let ledger_start_date = journal::ledger_start_date(&mut cx.tx).await?;
    let today = cx.now.date_naive();

    let preview = csv_import::build_preview(&parsed.rows, grouping_mode, &account_refs, ledger_start_date, today);

    let existing_periods: Vec<ExistingPeriodRef> = periods::list(&mut cx.tx, None)
        .await?
        .into_iter()
        .map(|p| ExistingPeriodRef {
            id: p.id,
            name: p.name,
            start_date: p.start_date,
            end_date: p.end_date,
            status: p.status,
        })
        .collect();
    let period_analysis = csv_import::analyze_periods(&preview.entries, &existing_periods);

    let column_mapping_json =
        serde_json::to_value(&parsed.column_mapping).map_err(|e| CommandError::Internal(e.into()))?;
    let row_count = i32::try_from(parsed.rows.len()).map_err(|e| CommandError::Internal(e.into()))?;
    let entry_count = i32::try_from(preview.entries.len()).map_err(|e| CommandError::Internal(e.into()))?;
    let byte_size = i64::try_from(bytes.len()).map_err(|e| CommandError::Internal(e.into()))?;
    let id = new_id();
    let blob_key = csv_import::blob_key(cx.company_id, id);

    let upload = csv_uploads::create(
        &mut cx.tx,
        cx.company_id,
        NewCsvUpload {
            id,
            created_by: actor_person_id(cx.actor),
            filename,
            sha256: &sha256,
            byte_size,
            blob_key: Some(&blob_key),
            raw_csv: None,
            row_count,
            entry_count,
            column_mapping: &column_mapping_json,
            grouping_mode,
        },
        cx.now,
    )
    .await
    .map_err(|e| match e {
        CreateError::DuplicateSha256(id) => duplicate_upload_err(id),
        CreateError::Db(err) => CommandError::Internal(err),
    })?;

    cx.emit(
        "csv_import.previewed",
        Some(upload.id),
        json!({
            "csv_upload_id": upload.id,
            "filename": upload.filename,
            "sha256": upload.sha256,
            "byte_size": upload.byte_size,
            "row_count": upload.row_count,
            "grouping_mode": grouping_mode,
            "total_valid": preview.total_valid,
            "total_invalid": preview.total_invalid,
        }),
    )
    .await?;

    if !cx.preview {
        cx.blobs
            .put(&blob_key, &bytes, "text/csv")
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        cx.defer_blob_delete_on_rollback(blob_key);
    }

    Ok(json!({
        "csv_upload_id": upload.id,
        "csv_upload": serialize_upload(&upload),
        "grouping_mode": grouping_mode,
        "delimiter": parsed.delimiter.as_str(),
        "column_mapping": parsed.column_mapping,
        "detected_columns": parsed.headers,
        "warnings": parsed.warnings,
        "entries": preview.entries,
        "total_valid": preview.total_valid,
        "total_invalid": preview.total_invalid,
        "periods_existing": period_analysis.existing,
        "periods_to_create": period_analysis.to_create,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmInput {
    id: Uuid,
    entry_indices: Option<Vec<usize>>,
    grouping_mode: Option<GroupingMode>,
}

async fn confirm(cx: &mut Cx<'_>, input: ConfirmInput) -> Result<Value, CommandError> {
    let loaded = csv_uploads::get_for_update_with_data(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("csv_upload"))?;
    let upload = loaded.upload;

    match upload.status {
        CsvUploadStatus::Cancelled => {
            return Err(CommandError::refused("upload_cancelled", "upload has been cancelled"));
        }
        CsvUploadStatus::Imported => {
            let existing_entries = journal::list_by_csv_upload(&mut cx.tx, upload.id).await?;
            let serialized: Vec<Value> = existing_entries.into_iter().map(serialize_entry_summary).collect();
            cx.emit(
                "csv_import.confirm_replayed",
                Some(upload.id),
                json!({
                    "csv_upload_id": upload.id,
                    "imported_count": upload.imported_count,
                    "skipped_count": upload.skipped_count,
                }),
            )
            .await?;
            return Ok(json!({
                "csv_upload_id": upload.id,
                "csv_upload": serialize_upload(&upload),
                "already_imported": true,
                "imported_count": upload.imported_count,
                "skipped_count": upload.skipped_count,
                "journal_entries": serialized,
            }));
        }
        CsvUploadStatus::Pending => {}
    }

    let raw_bytes = if let Some(ref key) = upload.blob_key {
        cx.blobs
            .get(key)
            .await
            .map_err(|e| CommandError::Internal(e.into()))?
            .or(loaded.raw_csv)
    } else {
        loaded.raw_csv
    }
    .ok_or_else(|| CommandError::refused("csv_file_missing", "stored CSV bytes are unavailable for this upload"))?;
    let raw_text = std::str::from_utf8(&raw_bytes)
        .map_err(|_| CommandError::Internal(anyhow::anyhow!("stored csv_upload {} is not valid UTF-8", upload.id)))?;
    let text = csv_import::strip_bom(raw_text);
    let parsed = csv_import::parse_csv(text);

    let grouping_mode = input.grouping_mode.unwrap_or(upload.grouping_mode);
    let account_refs = load_account_refs(cx).await?;
    let ledger_start_date = journal::ledger_start_date(&mut cx.tx).await?;
    let today = cx.now.date_naive();

    let preview = csv_import::build_preview(&parsed.rows, grouping_mode, &account_refs, ledger_start_date, today);

    let selected: Vec<&PreviewEntry> = match input.entry_indices {
        Some(indices) => {
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for idx in indices {
                if idx >= preview.entries.len() {
                    return Err(CommandError::Invalid(format!(
                        "entry index {idx} is out of range (0..{})",
                        preview.entries.len()
                    )));
                }
                if seen.insert(idx) {
                    let entry = &preview.entries[idx];
                    if entry.valid {
                        out.push(entry);
                    }
                }
            }
            out
        }
        None => preview.entries.iter().filter(|e| e.valid).collect(),
    };

    let mut created_ids: Vec<Uuid> = Vec::with_capacity(selected.len());
    let mut skipped: usize = 0;

    for entry in selected {
        let entry_date = entry
            .date
            .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("valid preview entry missing date")))?;

        let period = match periods::ensure_open_period_for(&mut cx.tx, cx.company_id, entry_date, cx.now).await {
            Ok(ensured) => {
                if ensured.created {
                    cx.emit(
                        "period.created",
                        Some(ensured.period.id),
                        json!({
                            "name": ensured.period.name,
                            "start_date": ensured.period.start_date,
                            "end_date": ensured.period.end_date,
                            "auto_created": true,
                        }),
                    )
                    .await?;
                }
                let locked = periods::get_for_update(&mut cx.tx, ensured.period.id)
                    .await?
                    .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;
                if !locked.status.accepts_edits() {
                    skipped += 1;
                    continue;
                }
                locked
            }
            Err(PeriodError::Closed(_)) => {
                skipped += 1;
                continue;
            }
            Err(PeriodError::Overlap) => {
                return Err(CommandError::refused(
                    "period_overlap",
                    "cannot auto-create calendar-month period because a partial period overlaps it",
                ));
            }
            Err(PeriodError::Referenced) => {
                return Err(CommandError::refused(
                    "period_has_entries",
                    "period is referenced by existing ledger records",
                ));
            }
            Err(PeriodError::Db(err)) => return Err(CommandError::from(err)),
        };

        let mut domain_lines = Vec::new();
        let mut store_lines = Vec::new();
        let mut pos: i32 = 0;

        for line in &entry.lines {
            if line.debit.is_zero() && line.credit.is_zero() {
                continue;
            }
            let account_id = line
                .account_id
                .ok_or_else(|| CommandError::Internal(anyhow::anyhow!("valid preview line missing account_id")))?;
            let (side, amount) = if line.debit.is_positive() {
                (Side::Debit, line.debit)
            } else {
                (Side::Credit, line.credit)
            };
            pos += 1;
            domain_lines.push(JournalLine {
                account_id,
                side,
                amount,
                memo: line.memo.clone(),
            });
            store_lines.push(NewJournalLine {
                account_id,
                side,
                amount,
                memo: line.memo.as_deref(),
                contact_id: None,
                position: pos,
            });
        }

        let domain_entry = JournalEntry::new(entry_date, entry.memo.clone(), domain_lines);
        let totals = ledger::validate_draft(&domain_entry, period_window(&period)).map_err(ledger_err)?;

        let created = journal::create(
            &mut cx.tx,
            cx.company_id,
            NewJournalEntry {
                period_id: period.id,
                entry_date,
                memo: entry.memo.as_deref(),
                entry_type: EntryType::Standard,
                source: EntrySource::Import,
                kind: EntryKind::Normal,
                contact_id: None,
                csv_upload_id: Some(upload.id),
                created_by: actor_person_id(cx.actor),
            },
            &store_lines,
            cx.now,
        )
        .await?;

        cx.emit(
            "journal.created",
            Some(created.id),
            json!({
                "journal_entry_id": created.id,
                "csv_upload_id": upload.id,
                "csv_filename": upload.filename,
                "csv_sha256": upload.sha256,
                "period_id": created.period_id,
                "entry_date": created.entry_date,
                "memo": created.memo,
                "entry_type": created.entry_type,
                "source": created.source,
                "kind": created.kind,
                "total_debits": totals.debits,
                "total_credits": totals.credits,
                "line_count": store_lines.len(),
            }),
        )
        .await?;

        created_ids.push(created.id);
    }

    let imported_count = i32::try_from(created_ids.len()).map_err(|e| CommandError::Internal(e.into()))?;
    let skipped_count = i32::try_from(skipped).map_err(|e| CommandError::Internal(e.into()))?;

    let updated = csv_uploads::mark_imported(
        &mut cx.tx,
        upload.id,
        grouping_mode,
        imported_count,
        imported_count,
        skipped_count,
        cx.now,
    )
    .await?
    .ok_or_else(|| CommandError::refused("already_imported", "upload is no longer pending"))?;

    cx.emit(
        "csv_import.confirmed",
        Some(updated.id),
        json!({
            "csv_upload_id": updated.id,
            "grouping_mode": grouping_mode,
            "imported_count": updated.imported_count,
            "skipped_count": updated.skipped_count,
            "journal_entry_ids": created_ids,
        }),
    )
    .await?;

    let entries = journal::list_by_csv_upload(&mut cx.tx, updated.id).await?;
    let serialized: Vec<Value> = entries.into_iter().map(serialize_entry_summary).collect();

    Ok(json!({
        "csv_upload_id": updated.id,
        "csv_upload": serialize_upload(&updated),
        "already_imported": false,
        "imported_count": updated.imported_count,
        "skipped_count": updated.skipped_count,
        "journal_entries": serialized,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn cancel(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = csv_uploads::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("csv_upload"))?;

    match before.status {
        CsvUploadStatus::Imported => {
            return Err(CommandError::refused(
                "already_imported",
                "cannot cancel a CSV upload that has already been imported",
            ));
        }
        CsvUploadStatus::Cancelled => {
            return Err(CommandError::NoChange("csv_import.cancel"));
        }
        CsvUploadStatus::Pending => {}
    }

    let cancelled = csv_uploads::mark_cancelled(&mut cx.tx, before.id, cx.now)
        .await?
        .ok_or(CommandError::NoChange("csv_import.cancel"))?;

    cx.emit(
        "csv_import.cancelled",
        Some(cancelled.id),
        json!({
            "csv_upload_id": cancelled.id,
            "filename": cancelled.filename,
        }),
    )
    .await?;

    Ok(json!({ "csv_upload": serialize_upload(&cancelled) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    status: Option<CsvUploadStatus>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let uploads = csv_uploads::list(&mut cx.tx, input.status).await?;
    let serialized: Vec<Value> = uploads.iter().map(serialize_upload).collect();
    Ok(json!({ "csv_uploads": serialized }))
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let upload = csv_uploads::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("csv_upload"))?;
    let entries = journal::list_by_csv_upload(&mut cx.tx, upload.id).await?;
    let serialized: Vec<Value> = entries.into_iter().map(serialize_entry_summary).collect();
    Ok(json!({
        "csv_upload": serialize_upload(&upload),
        "journal_entries": serialized,
    }))
}
