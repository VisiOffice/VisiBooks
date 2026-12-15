use serde::Deserialize;
use serde_json::{Value, json};
use visibooks_store::{access, accounts};

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "setup.status" => {
            let _: Empty = parse(input)?;
            status(cx).await
        }
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn status(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let has_accounts = accounts::has_any(&mut cx.tx).await?;
    let members_count = access::grant_count(&mut cx.tx, cx.company_id).await?;

    let has_ledger_start_date = visibooks_store::journal::ledger_start_date(&mut cx.tx).await?.is_some();
    let has_opening_balances: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM journal_entries WHERE kind = 'opening' AND status = 'posted')",
    )
    .fetch_one(&mut *cx.tx)
    .await
    .map_err(|e| CommandError::Internal(e.into()))?;

    // Seam for issue #40 (bank connections and feed accounts): true once the
    // company has at least one bank connection.
    let has_connections = false;

    Ok(json!({
        "has_accounts": has_accounts,
        "has_ledger_start_date": has_ledger_start_date,
        "has_opening_balances": has_opening_balances,
        "has_connections": has_connections,
        "members_count": members_count,
    }))
}
