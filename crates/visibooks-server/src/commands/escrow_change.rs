use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::attachment::{self, AllowedContentType, DOWNLOAD_URL_TTL_SECS, MAX_ATTACHMENT_BASE64_LEN};
use visibooks_domain::loan::SchedulePeriod;
use visibooks_domain::loan_payment::{self, EscrowChangePoint, RecordedPaymentRef};
use visibooks_store::loan_payments::{self as store_lp, EscrowChangeRow, NewEscrowChange, WriteError as LpWriteError};
use visibooks_store::loans as store_loans;
use visibooks_store::new_id;

use super::{CommandError, Cx, parse};
use crate::storage::SignedDownloadRequest;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "escrow_change.list" => list(cx, parse(input)?).await,
        "escrow_change.get" => get(cx, parse(input)?).await,
        "escrow_change.create" => create(cx, parse(input)?).await,
        "escrow_change.delete" => delete(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn normalize_optional_text(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

#[derive(Serialize)]
pub(crate) struct SerializedEscrowChange<'a> {
    id: Uuid,
    loan_id: Uuid,
    effective_date: NaiveDate,
    monthly_escrow_minor: Cents,
    has_pdf: bool,
    filename: Option<&'a str>,
    sha256: Option<&'a str>,
    file_size_bytes: Option<i64>,
    notes: Option<&'a str>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

pub(crate) fn serialize_escrow_change(row: &EscrowChangeRow) -> Value {
    serde_json::to_value(SerializedEscrowChange {
        id: row.id,
        loan_id: row.loan_id,
        effective_date: row.effective_date,
        monthly_escrow_minor: row.monthly_escrow_minor,
        has_pdf: row.blob_key.is_some(),
        filename: row.filename.as_deref(),
        sha256: row.sha256.as_deref(),
        file_size_bytes: row.file_size_bytes,
        notes: row.notes.as_deref(),
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
    .expect("SerializedEscrowChange serialization is infallible")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    loan_id: Uuid,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    if store_loans::get(&mut cx.tx, input.loan_id).await?.is_none() {
        return Err(CommandError::NotFound("loan"));
    }
    let rows = store_lp::list_escrow_changes(&mut cx.tx, input.loan_id).await?;
    let serialized: Vec<Value> = rows.iter().map(serialize_escrow_change).collect();
    Ok(json!({ "escrow_changes": serialized }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: GetInput) -> Result<Value, CommandError> {
    let row = store_lp::get_escrow_change(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("escrow_change"))?;

    let (pdf_url, pdf_url_expires_at) = if let Some(ref blob_key) = row.blob_key {
        let filename = row.filename.as_deref().unwrap_or("escrow_notice.pdf");
        let url = cx
            .blobs
            .signed_download_url(SignedDownloadRequest {
                key: blob_key,
                filename,
                content_type: AllowedContentType::Pdf.as_str(),
                now: cx.now,
                expires_in: Duration::from_secs(DOWNLOAD_URL_TTL_SECS),
            })
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        let expires_at = cx.now + chrono::Duration::seconds(DOWNLOAD_URL_TTL_SECS as i64);
        (Some(url), Some(expires_at))
    } else {
        (None, None)
    };

    Ok(json!({
        "escrow_change": serialize_escrow_change(&row),
        "pdf_url": pdf_url,
        "pdf_url_expires_at": pdf_url_expires_at,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    loan_id: Uuid,
    effective_date: NaiveDate,
    monthly_escrow_minor: Cents,
    notes: Option<String>,
    filename: Option<String>,
    content_base64: Option<String>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let loan_row = store_loans::get_for_update(&mut cx.tx, input.loan_id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;

    let notes = normalize_optional_text(input.notes.as_deref());
    loan_payment::validate_escrow_change(
        loan_row.direction,
        loan_row.escrow_account_id.is_some(),
        input.monthly_escrow_minor,
        notes.as_deref(),
    )
    .map_err(|e| CommandError::refused(e.code, e.message))?;

    let id = new_id();

    let uploaded_pdf = match (input.filename.as_deref(), input.content_base64.as_deref()) {
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            return Err(CommandError::Invalid(
                "provide both filename and content_base64 when attaching a PDF".into(),
            ));
        }
        (Some(raw_filename), Some(raw_b64)) => {
            let filename =
                attachment::validate_filename(raw_filename).map_err(|e| CommandError::Invalid(e.to_string()))?;
            if raw_b64.len() > MAX_ATTACHMENT_BASE64_LEN {
                return Err(CommandError::refused(
                    "file_too_large",
                    "attachment exceeds maximum size of 20 MB",
                ));
            }
            let bytes = BASE64_STANDARD
                .decode(raw_b64)
                .map_err(|_| CommandError::Invalid("content_base64 is not valid standard base64".into()))?;
            let content_type = attachment::validate_upload_bytes(&bytes)
                .map_err(|e| CommandError::refused(e.code(), e.to_string()))?;
            if content_type != AllowedContentType::Pdf {
                return Err(CommandError::refused(
                    "unsupported_file_type",
                    "escrow change attachment must be a PDF",
                ));
            }
            let sha256 = hex::encode(Sha256::digest(&bytes));
            let file_size_bytes =
                i64::try_from(bytes.len()).map_err(|_| CommandError::Invalid("file size overflow".into()))?;
            let blob_key = format!("companies/{}/escrow_changes/{}/{id}.pdf", cx.company_id, loan_row.id);
            Some((filename, sha256, blob_key, file_size_bytes, bytes))
        }
    };

    let created = store_lp::create_escrow_change(
        &mut cx.tx,
        cx.company_id,
        NewEscrowChange {
            id,
            loan_id: loan_row.id,
            effective_date: input.effective_date,
            monthly_escrow_minor: input.monthly_escrow_minor,
            notes: notes.as_deref(),
            filename: uploaded_pdf.as_ref().map(|(f, ..)| f.as_str()),
            sha256: uploaded_pdf.as_ref().map(|(_, s, ..)| s.as_str()),
            blob_key: uploaded_pdf.as_ref().map(|(_, _, k, ..)| k.as_str()),
            file_size_bytes: uploaded_pdf.as_ref().map(|(_, _, _, sz, _)| *sz),
        },
        cx.now,
    )
    .await
    .map_err(|e| match e {
        LpWriteError::Db(err) => CommandError::Internal(err),
        other => CommandError::refused("escrow_change_error", other.to_string()),
    })?;

    cx.emit(
        "escrow_change.created",
        Some(created.id),
        json!({
            "escrow_change_id": created.id,
            "loan_id": created.loan_id,
            "effective_date": created.effective_date,
            "monthly_escrow_minor": created.monthly_escrow_minor,
            "has_pdf": created.blob_key.is_some(),
            "sha256": created.sha256,
        }),
    )
    .await?;

    if let Some((_, _, ref blob_key, _, ref bytes)) = uploaded_pdf
        && !cx.preview
    {
        cx.blobs
            .put(blob_key, bytes, AllowedContentType::Pdf.as_str())
            .await
            .map_err(|e| CommandError::Internal(e.into()))?;
        cx.defer_blob_delete_on_rollback(blob_key.clone());
    }

    Ok(json!({ "escrow_change": serialize_escrow_change(&created) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    id: Uuid,
    loan_id: Option<Uuid>,
}

async fn delete(cx: &mut Cx<'_>, input: DeleteInput) -> Result<Value, CommandError> {
    let change = store_lp::get_escrow_change_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("escrow_change"))?;

    if let Some(lid) = input.loan_id
        && change.loan_id != lid
    {
        return Err(CommandError::NotFound("escrow_change"));
    }

    // Lock the parent loan so a concurrent payment cannot rely on this change
    // while we check and delete it.
    let loan_row = store_loans::get_for_update(&mut cx.tx, change.loan_id)
        .await?
        .ok_or(CommandError::NotFound("loan"))?;

    if store_lp::has_referencing_payments(&mut cx.tx, change.id).await? {
        return Err(CommandError::refused(
            "escrow_change_in_use",
            "cannot delete an escrow change that a recorded payment relied on",
        ));
    }

    let all_changes: Vec<EscrowChangePoint> = store_lp::list_escrow_changes(&mut cx.tx, loan_row.id)
        .await?
        .iter()
        .map(EscrowChangeRow::to_point)
        .collect();
    let periods: Vec<SchedulePeriod> = store_loans::list_schedule_periods(&mut cx.tx, loan_row.id)
        .await?
        .iter()
        .map(|sp| sp.to_domain())
        .collect();
    let payments: Vec<RecordedPaymentRef> = store_lp::list_all_payments(&mut cx.tx, loan_row.id)
        .await?
        .iter()
        .map(|p| p.to_recorded_ref())
        .collect();

    if loan_payment::is_escrow_change_relied_on(
        change.id,
        loan_row.monthly_escrow_minor,
        &all_changes,
        &periods,
        &payments,
    ) {
        return Err(CommandError::refused(
            "escrow_change_in_use",
            "cannot delete an escrow change that a recorded payment relied on",
        ));
    }

    let deleted = store_lp::delete_escrow_change(&mut cx.tx, change.id)
        .await
        .map_err(|e| match e {
            LpWriteError::EscrowChangeInUse => CommandError::refused(
                "escrow_change_in_use",
                "cannot delete an escrow change that a recorded payment relied on",
            ),
            LpWriteError::Db(err) => CommandError::Internal(err),
            other => CommandError::refused("escrow_change_error", other.to_string()),
        })?
        .ok_or(CommandError::NotFound("escrow_change"))?;

    cx.emit(
        "escrow_change.deleted",
        Some(deleted.id),
        json!({
            "escrow_change_id": deleted.id,
            "loan_id": deleted.loan_id,
            "effective_date": deleted.effective_date,
            "monthly_escrow_minor": deleted.monthly_escrow_minor,
        }),
    )
    .await?;

    if let Some(blob_key) = deleted.blob_key {
        cx.defer_blob_delete_after_commit(blob_key);
    }

    Ok(json!({ "deleted": true, "id": deleted.id }))
}
