use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::DateTime;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::attachment::{
    self, AllowedContentType, DOWNLOAD_URL_TTL_SECS, MAX_ATTACHMENT_BASE64_LEN, RecordType,
};
use visibooks_store::attachments::{self, AttachmentRow, NewAttachment};
use visibooks_store::{bank_transactions, journal, new_id};

use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::storage::SignedDownloadRequest;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "attachment.list" => list(cx, parse(input)?).await,
        "attachment.get" => get(cx, parse(input)?).await,
        "attachment.create" => create(cx, parse(input)?).await,
        "attachment.delete" => delete(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Serialize)]
struct SerializedAttachment {
    id: Uuid,
    record_type: RecordType,
    record_id: Uuid,
    filename: String,
    content_type: AllowedContentType,
    file_size_bytes: i64,
    sha256: String,
    uploaded_by: Option<Uuid>,
    created_at: DateTime<Utc>,
}

fn serialize_attachment(row: AttachmentRow) -> SerializedAttachment {
    SerializedAttachment {
        id: row.id,
        record_type: row.record_type,
        record_id: row.record_id,
        filename: row.filename,
        content_type: row.content_type,
        file_size_bytes: row.file_size_bytes,
        sha256: row.sha256,
        uploaded_by: row.uploaded_by,
        created_at: row.created_at,
    }
}

async fn ensure_record_exists(cx: &mut Cx<'_>, record_type: RecordType, record_id: Uuid) -> Result<(), CommandError> {
    match record_type {
        RecordType::JournalEntry => {
            if journal::get(&mut cx.tx, record_id).await?.is_none() {
                return Err(CommandError::NotFound("journal_entry"));
            }
            Ok(())
        }
        RecordType::ImportedTransaction => {
            if bank_transactions::get(&mut cx.tx, record_id).await?.is_none() {
                return Err(CommandError::NotFound("imported_transaction"));
            }
            Ok(())
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    record_type: RecordType,
    record_id: Uuid,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    ensure_record_exists(cx, input.record_type, input.record_id).await?;
    let rows = attachments::list_for_record(&mut cx.tx, input.record_type, input.record_id).await?;
    let serialized: Vec<SerializedAttachment> = rows.into_iter().map(serialize_attachment).collect();
    Ok(json!({ "attachments": serialized }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let row = attachments::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("attachment"))?;
    let download_url = cx
        .blobs
        .signed_download_url(SignedDownloadRequest {
            key: &row.blob_key,
            filename: &row.filename,
            content_type: row.content_type.as_str(),
            now: cx.now,
            expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
        })
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);
    Ok(json!({
        "attachment": serialize_attachment(row),
        "download_url": download_url,
        "download_url_expires_at": expires_at,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    record_type: RecordType,
    record_id: Uuid,
    filename: String,
    content_base64: String,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let filename = attachment::validate_filename(&input.filename).map_err(|e| CommandError::Invalid(e.to_string()))?;

    if input.content_base64.len() > MAX_ATTACHMENT_BASE64_LEN {
        return Err(CommandError::refused(
            "file_too_large",
            "attachment exceeds maximum size of 20 MB",
        ));
    }
    let bytes = BASE64_STANDARD
        .decode(&input.content_base64)
        .map_err(|_| CommandError::Invalid("content_base64 is not valid standard base64".into()))?;
    let content_type =
        attachment::validate_upload_bytes(&bytes).map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    ensure_record_exists(cx, input.record_type, input.record_id).await?;

    let sha256 = hex::encode(Sha256::digest(&bytes));
    let id = new_id();
    let blob_key = attachment::blob_key(cx.company_id, input.record_type, input.record_id, id, content_type);
    let uploaded_by = match cx.actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    };
    let file_size_bytes = i64::try_from(bytes.len()).map_err(|_| CommandError::Invalid("file size overflow".into()))?;

    let row = attachments::create(
        &mut cx.tx,
        cx.company_id,
        NewAttachment {
            id,
            record_type: input.record_type,
            record_id: input.record_id,
            filename: &filename,
            content_type,
            file_size_bytes,
            sha256: &sha256,
            blob_key: &blob_key,
            uploaded_by,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "attachment.created",
        Some(row.id),
        json!({
            "record_type": row.record_type,
            "record_id": row.record_id,
            "filename": row.filename,
            "content_type": row.content_type,
            "file_size_bytes": row.file_size_bytes,
            "sha256": row.sha256,
        }),
    )
    .await?;

    if !cx.preview {
        cx.blobs
            .put(&row.blob_key, &bytes, row.content_type.as_str())
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        cx.defer_blob_delete_on_rollback(row.blob_key.clone());
    }

    Ok(json!({ "attachment": serialize_attachment(row) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    id: Uuid,
}

async fn delete(cx: &mut Cx<'_>, input: DeleteInput) -> Result<Value, CommandError> {
    let row = attachments::delete(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("attachment"))?;

    cx.emit(
        "attachment.deleted",
        Some(row.id),
        json!({
            "record_type": row.record_type,
            "record_id": row.record_id,
            "filename": row.filename,
            "content_type": row.content_type,
            "file_size_bytes": row.file_size_bytes,
            "sha256": row.sha256,
        }),
    )
    .await?;

    cx.defer_blob_delete_after_commit(row.blob_key);

    Ok(json!({ "deleted": true, "id": row.id }))
}
