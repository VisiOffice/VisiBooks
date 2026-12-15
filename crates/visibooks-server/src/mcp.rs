//! MCP over HTTP (JSON-RPC 2.0). Tools are generated from the command
//! registry: an agent sees exactly the commands its key allows, and
//! person-only commands never appear. A tool named `period_close` runs
//! `period.close`.

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use visibooks_domain::commands::{self, CommandSpec, RiskTier};

use crate::auth::Authenticated;
use crate::commands::{Mode, allowed};
use crate::{Actor, AppState};

pub const PROTOCOL_VERSION: &str = "2025-06-18";

pub fn tool_name(spec: &CommandSpec) -> String {
    spec.name.replace('.', "_")
}

fn tool(spec: &CommandSpec) -> Value {
    let mut schema: Value = serde_json::from_str(spec.input_schema).expect("registry schemas are tested");
    let mut description = spec.summary.to_owned();
    if spec.tier != RiskTier::Read {
        schema["properties"]["preview"] =
            json!({ "type": "boolean", "description": "Run it, report the effect, and change nothing." });
    }
    if spec.tier == RiskTier::Confirmed {
        schema["properties"]["confirm_token"] =
            json!({ "type": "string", "description": "From a preview of the same input. Required to commit." });
        description.push_str(" Confirmed: preview first, then commit with the confirm_token.");
    }
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("additionalProperties");
    }
    json!({
        "name": tool_name(spec),
        "description": description,
        "inputSchema": schema,
        "annotations": { "readOnlyHint": spec.tier == RiskTier::Read }
    })
}

pub fn tools_for(actor: &Actor) -> Vec<Value> {
    commands::all().filter(|s| allowed(actor, None, s)).map(tool).collect()
}

pub async fn handle(State(state): State<AppState>, actor: Authenticated, Json(req): Json<Value>) -> Response {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let Actor::Agent { company_id, .. } = &actor.0 else {
        return rpc_error(id, -32001, "MCP needs an agent key");
    };
    let company_id = *company_id;
    let method = req["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "visibooks", "version": env!("CARGO_PKG_VERSION") }
        }),
        "notifications/initialized" => return axum::http::StatusCode::ACCEPTED.into_response(),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools_for(&actor.0) }),
        "tools/call" => {
            let name = req["params"]["name"].as_str().unwrap_or("");
            let Some(spec) = commands::all().find(|s| tool_name(s) == name) else {
                return rpc_error(id, -32602, &format!("unknown tool {name}"));
            };
            let mut args = req["params"]["arguments"].clone();
            if args.is_null() {
                args = json!({});
            }
            let preview = args
                .as_object_mut()
                .and_then(|m| m.remove("preview"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let token = args
                .as_object_mut()
                .and_then(|m| m.remove("confirm_token"))
                .and_then(|v| v.as_str().map(str::to_owned));
            let mode = if preview {
                Mode::Preview
            } else {
                Mode::Commit { confirm_token: token }
            };
            match crate::commands::run(&state, &actor.0, company_id, spec.name, args, mode).await {
                Ok(v) => {
                    json!({ "content": [{ "type": "text", "text": v.to_string() }], "structuredContent": v })
                }
                Err(e) => {
                    let msg = match &e {
                        crate::commands::CommandError::Internal(_) => "internal error".to_owned(),
                        other => other.to_string(),
                    };
                    let mut err = json!({ "code": e.code(), "message": msg });
                    if let Some(extra) = e.extra()
                        && let Some(obj) = err.as_object_mut()
                    {
                        for (k, v) in extra {
                            obj.insert(k.clone(), v.clone());
                        }
                    }
                    if let Some(decision) = e.decision() {
                        err["decision"] = json!(decision);
                    }
                    json!({ "isError": true, "content": [{ "type": "text", "text": err.to_string() }] })
                }
            }
        }
        _ => return rpc_error(id, -32601, &format!("method not found: {method}")),
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn rpc_error(id: Value, code: i64, message: &str) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })).into_response()
}
