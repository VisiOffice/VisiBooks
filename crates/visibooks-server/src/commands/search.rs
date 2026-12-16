use serde::Deserialize;
use serde_json::{Value, json};
use visibooks_domain::search::{self as domain_search, SearchResults};
use visibooks_store::search;

use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "search.query" => query(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryInput {
    q: String,
    limit_per_type: Option<i64>,
}

async fn query(cx: &mut Cx<'_>, input: QueryInput) -> Result<Value, CommandError> {
    let limit_per_type = domain_search::validate_limit_per_type(input.limit_per_type)
        .map_err(|e| CommandError::Invalid(e.to_string()))?;
    let trimmed = domain_search::normalize_query(&input.q);
    let results = if domain_search::is_searchable(trimmed) {
        search::query_all(&mut cx.tx, trimmed, limit_per_type).await?
    } else {
        SearchResults::default()
    };
    Ok(json!({
        "query": trimmed,
        "results": results,
    }))
}
