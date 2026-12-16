use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::commands::agent::parse_activity_since;
use visibooks_store::events::{self, AgentActivityFilter};

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "agent.activity" => activity(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityInput {
    since: Option<String>,
    before: Option<i64>,
    agent_key_id: Option<Uuid>,
    limit: Option<i64>,
}

async fn activity(cx: &mut Cx<'_>, input: ActivityInput) -> Result<Value, CommandError> {
    let since = match input.since.as_deref() {
        Some(raw) => Some(parse_activity_since(raw).map_err(CommandError::Invalid)?),
        None => None,
    };
    if let Some(before) = input.before
        && before < 1
    {
        return Err(CommandError::Invalid("before must be >= 1".into()));
    }
    let page = events::list_agent_activity(
        &mut cx.tx,
        AgentActivityFilter {
            since,
            before: input.before,
            agent_key_id: input.agent_key_id,
            limit: input.limit,
        },
    )
    .await?;
    Ok(json!({
        "events": page.events,
        "has_more": page.has_more,
        "next_before": page.next_before,
    }))
}
