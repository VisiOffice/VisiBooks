use serde::Deserialize;
use serde_json::{Value, json};
use visibooks_domain::chart::{self, ChartTemplateId};
use visibooks_store::access;
use visibooks_store::accounts::{self, NewAccount};

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "chart.templates" => templates(parse(input)?),
        "chart.seed" => seed(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplatesInput {
    template: Option<ChartTemplateId>,
}

fn templates(input: TemplatesInput) -> Result<Value, CommandError> {
    let list = match input.template {
        Some(id) => vec![id.template()],
        None => chart::all_templates(),
    };
    Ok(json!({ "templates": list }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeedInput {
    template: Option<ChartTemplateId>,
}

async fn seed(cx: &mut Cx<'_>, input: SeedInput) -> Result<Value, CommandError> {
    // Company entity_type and creation-time template are not stored on
    // `companies` yet, so when no template is named we default to
    // `standard_accrual`.
    let template = input.template.unwrap_or(ChartTemplateId::StandardAccrual);

    if template == ChartTemplateId::Blank {
        return Err(CommandError::NoChange("chart.seed"));
    }

    if !access::lock_company(&mut cx.tx, cx.company_id).await? {
        return Err(CommandError::NotFound("company"));
    }

    if accounts::has_any(&mut cx.tx).await? {
        let existing = accounts::list(&mut cx.tx, None, None).await?;
        cx.emit(
            "chart.seed_replayed",
            Some(cx.company_id),
            json!({
                "requested_template": template.as_str(),
                "existing_count": existing.len(),
            }),
        )
        .await?;
        return Ok(json!({
            "seeded": false,
            "accounts": existing,
        }));
    }

    for acct in template.accounts() {
        accounts::create(
            &mut cx.tx,
            cx.company_id,
            NewAccount {
                number: acct.number,
                name: acct.name,
                account_type: acct.account_type,
                sub_type: Some(acct.sub_type),
                normal_balance: acct.normal_balance,
                cash_flow_category: None,
                is_1099_reportable: false,
                parent_id: None,
                counterparty_company_id: None,
                faces_owner: acct.faces_owner,
            },
            cx.now,
        )
        .await
        .map_err(|e| CommandError::Internal(e.into()))?;
    }

    let created = accounts::list(&mut cx.tx, None, None).await?;
    cx.emit(
        "chart.seeded",
        Some(cx.company_id),
        json!({
            "template": template.as_str(),
            "count": created.len(),
        }),
    )
    .await?;

    Ok(json!({
        "template": template.as_str(),
        "seeded": true,
        "accounts": created,
    }))
}
