use serde::Deserialize;
use serde_json::Value;
use visibooks_store::access;

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "ledger.check_invariants" => {
            let _: Empty = parse(input)?;
            check_invariants(cx).await
        }
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

async fn check_invariants(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let company = access::get_company(&mut cx.tx, cx.company_id)
        .await?
        .ok_or(CommandError::NotFound("company"))?;
    let report = crate::invariants::run_default_checks(&mut cx.tx, cx.company_id, company.name, cx.now).await?;
    serde_json::to_value(report).map_err(|e| CommandError::Internal(e.into()))
}
