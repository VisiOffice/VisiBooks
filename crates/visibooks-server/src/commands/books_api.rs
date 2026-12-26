//! Machine-API command handlers for the public v1 HTTP API (`/api/v1/books/...`).
//!
//! Covers ledger-posting actions (`post_invoice`, `void_invoice`, `void_payment`)
//! that remain `person_only: true` on the human/MCP `invoice.*` and `payment.*`
//! commands. Every handler enforces editor access on the API key's creator and
//! delegates directly to the single canonical implementation in `commands::invoice`
//! and `commands::payment`.

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::invoice as invoice_cmd;
use super::payment as payment_cmd;
use super::payvy::ensure_editor_access;
use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "books_api.post_invoice" => post_invoice(cx, parse(input)?).await,
        "books_api.void_invoice" => void_invoice(cx, parse(input)?).await,
        "books_api.void_payment" => void_payment(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn post_invoice(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;
    let outcome = invoice_cmd::post_invoice_in_tx(cx, input.id).await?;
    Ok(json!({
        "invoice": outcome.detail,
        "journal_entry_id": outcome.journal_entry_id,
    }))
}

async fn void_invoice(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;
    invoice_cmd::void_in_tx(cx, input.id).await
}

async fn void_payment(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    ensure_editor_access(cx).await?;
    payment_cmd::void_in_tx(cx, input.id, None, None).await
}
