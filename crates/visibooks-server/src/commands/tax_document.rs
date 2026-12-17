use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::tax_document::{
    self, DOWNLOAD_URL_TTL_SECS, MAX_TAX_DOCUMENT_BASE64_LEN, TaxDocumentContentType, TaxDocumentKind,
};
use visibooks_store::tax_documents::{self, NewTaxDocument, TaxDocumentRow};
use visibooks_store::{contacts, new_id};

use super::{CommandError, Cx, parse};
use crate::Actor;
use crate::storage::SignedDownloadRequest;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "tax_document.list" => list(cx, parse(input)?).await,
        "tax_document.upload" => upload(cx, parse(input)?).await,
        "tax_document.download" => download(cx, parse(input)?).await,
        "tax_document.delete" => delete(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Serialize)]
struct SerializedTaxDocument {
    id: Uuid,
    year: i32,
    kind: TaxDocumentKind,
    contact_id: Option<Uuid>,
    counterparty: Option<String>,
    description: Option<String>,
    filename: String,
    content_type: TaxDocumentContentType,
    file_size_bytes: i64,
    sha256: String,
    uploaded_by: Option<Uuid>,
    archived_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn serialize_tax_document(row: TaxDocumentRow) -> SerializedTaxDocument {
    SerializedTaxDocument {
        id: row.id,
        year: row.year,
        kind: row.kind,
        contact_id: row.contact_id,
        counterparty: row.counterparty,
        description: row.description,
        filename: row.filename,
        content_type: row.content_type,
        file_size_bytes: row.file_size_bytes,
        sha256: row.sha256,
        uploaded_by: row.uploaded_by,
        archived_at: row.archived_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    year: i32,
    kind: Option<TaxDocumentKind>,
    include_archived: Option<bool>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let year = tax_document::validate_year(input.year).map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
    let include_archived = input.include_archived.unwrap_or(true);
    let rows = tax_documents::list_for_year(&mut cx.tx, year, input.kind, include_archived).await?;
    let serialized: Vec<SerializedTaxDocument> = rows.into_iter().map(serialize_tax_document).collect();
    Ok(json!({ "tax_documents": serialized }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadInput {
    year: i32,
    kind: Option<TaxDocumentKind>,
    contact_id: Option<Uuid>,
    counterparty: Option<String>,
    description: Option<String>,
    filename: String,
    content_type: String,
    content_base64: String,
}

async fn upload(cx: &mut Cx<'_>, input: UploadInput) -> Result<Value, CommandError> {
    let year = tax_document::validate_year(input.year).map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
    let filename =
        tax_document::validate_filename(&input.filename).map_err(|e| CommandError::Invalid(e.to_string()))?;
    let mut counterparty = tax_document::validate_optional_counterparty(input.counterparty.as_deref())
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
    let description = tax_document::validate_optional_description(input.description.as_deref())
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    // Check declared content type before checking payload size so unsupported
    // file types always return the Rails "File type not allowed" message.
    if TaxDocumentContentType::parse(input.content_type.trim()).is_none() {
        return Err(CommandError::refused("unsupported_file_type", "File type not allowed"));
    }

    if input.content_base64.len() > MAX_TAX_DOCUMENT_BASE64_LEN {
        return Err(CommandError::refused("file_too_large", "File must be under 20 MB"));
    }
    let bytes = BASE64_STANDARD
        .decode(&input.content_base64)
        .map_err(|_| CommandError::Invalid("content_base64 is not valid standard base64".into()))?;
    let content_type = tax_document::validate_upload(&input.content_type, &bytes)
        .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;

    if let Some(contact_id) = input.contact_id {
        let contact = contacts::get_by_id(&mut cx.tx, contact_id)
            .await?
            .ok_or(CommandError::NotFound("contact"))?;
        if counterparty.is_none() {
            counterparty = Some(contact.name);
        }
    }

    let kind = input.kind.unwrap_or_default();
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let id = new_id();
    let blob_key = tax_document::blob_key(cx.company_id, year, &sha256, content_type);
    let uploaded_by = match cx.actor {
        Actor::Person { person_id } => Some(*person_id),
        Actor::Agent { .. } | Actor::System => None,
    };
    let file_size_bytes = i64::try_from(bytes.len()).map_err(|_| CommandError::Invalid("file size overflow".into()))?;

    let had_existing_blob = tax_documents::count_by_blob_key(&mut cx.tx, &blob_key).await? > 0;

    let row = tax_documents::create(
        &mut cx.tx,
        cx.company_id,
        NewTaxDocument {
            id,
            year,
            kind,
            contact_id: input.contact_id,
            counterparty: counterparty.as_deref(),
            description: description.as_deref(),
            filename: &filename,
            content_type,
            file_size_bytes,
            sha256: &sha256,
            blob_key: &blob_key,
            uploaded_by,
            archived_at: None,
        },
        cx.now,
    )
    .await?;

    cx.emit(
        "tax_document.uploaded",
        Some(row.id),
        json!({
            "year": row.year,
            "kind": row.kind,
            "contact_id": row.contact_id,
            "counterparty": row.counterparty,
            "description": row.description,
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
        if !had_existing_blob {
            cx.defer_blob_delete_on_rollback(row.blob_key.clone());
        }
    }

    Ok(json!({ "tax_document": serialize_tax_document(row) }))
}

async fn signed_download_url_for(cx: &Cx<'_>, row: &TaxDocumentRow) -> Result<(String, &'static str), CommandError> {
    let req = SignedDownloadRequest {
        key: &row.blob_key,
        filename: &row.filename,
        content_type: row.content_type.as_str(),
        now: cx.now,
        expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
    };
    if row.archived_at.is_some() {
        // SEAM(cold-storage): Rails served archived tax documents from cold
        // archive storage (Backblaze B2 via `Storage::Archiver`). The Rust
        // server currently has a single unified `BlobStore` (`cx.blobs`),
        // which also holds archived blobs copied by `visibooks-import-rails`.
        // When a dedicated cold-storage `BlobStore` is added to `AppState`/`Cx`,
        // sign archived downloads from that store here instead of `cx.blobs`.
        let url = cx
            .blobs
            .signed_download_url(req)
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        Ok((url, "cold"))
    } else {
        let url = cx
            .blobs
            .signed_download_url(req)
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        Ok((url, "hot"))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DownloadInput {
    id: Uuid,
}

async fn download(cx: &mut Cx<'_>, input: DownloadInput) -> Result<Value, CommandError> {
    let row = tax_documents::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("tax_document"))?;
    let (download_url, storage_tier) = signed_download_url_for(cx, &row).await?;
    let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);
    let archived = row.archived_at.is_some();

    Ok(json!({
        "tax_document": serialize_tax_document(row),
        "download_url": download_url,
        "download_url_expires_at": expires_at,
        "archived": archived,
        "storage_tier": storage_tier,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    id: Uuid,
}

async fn delete(cx: &mut Cx<'_>, input: DeleteInput) -> Result<Value, CommandError> {
    let row = tax_documents::delete(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("tax_document"))?;
    let remaining_refs = tax_documents::count_by_blob_key(&mut cx.tx, &row.blob_key).await?;

    cx.emit(
        "tax_document.deleted",
        Some(row.id),
        json!({
            "year": row.year,
            "kind": row.kind,
            "contact_id": row.contact_id,
            "counterparty": row.counterparty,
            "filename": row.filename,
            "content_type": row.content_type,
            "file_size_bytes": row.file_size_bytes,
            "sha256": row.sha256,
            "archived_at": row.archived_at,
        }),
    )
    .await?;

    if remaining_refs == 0 {
        cx.defer_blob_delete_after_commit(row.blob_key);
    }

    Ok(json!({ "deleted": true, "id": row.id }))
}
