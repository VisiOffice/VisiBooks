use serde::Deserialize;
use serde_json::Value;
use visibooks_domain::document_classifier::{self, ClassifyInput};

use super::{CommandError, Cx, parse};

pub async fn run(_cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "document.classify" => classify(parse(input)?),
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClassifyCommandInput {
    filename: Option<String>,
    content_type: Option<String>,
    subject: Option<String>,
    sender: Option<String>,
    body_text: Option<String>,
    first_page_text: Option<String>,
}

fn classify(input: ClassifyCommandInput) -> Result<Value, CommandError> {
    let result = document_classifier::classify(&ClassifyInput {
        filename: input.filename.as_deref().unwrap_or(""),
        content_type: input.content_type.as_deref().unwrap_or(""),
        subject: input.subject.as_deref(),
        sender: input.sender.as_deref(),
        body_text: input.body_text.as_deref(),
        first_page_text: input.first_page_text.as_deref(),
    });
    serde_json::to_value(result).map_err(|e| CommandError::Internal(e.into()))
}
