use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "agent_session.open",
        summary: "Open a new agent working session on this company's books.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"agent":{"type":["string","null"],"enum":["claude","codex","gemini","grok","connector","other",null],"description":"Agent running the session. Defaults to other."},"client":{"type":["string","null"],"enum":["desktop","web","connector",null],"description":"Client surface opening the session. Defaults to desktop."},"external_session_id":{"type":["string","null"],"maxLength":512,"description":"Optional client-side session identifier."},"started_at":{"type":["string","null"],"format":"date-time","description":"Optional RFC 3339 start timestamp. Defaults to now."}}}"#,
    },
    CommandSpec {
        name: "agent_session.checkpoint",
        summary: "Checkpoint an agent session with progress, decisions, open items, change summary, counters, or end it.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"summary":{"type":["string","null"],"maxLength":4000},"decisions":{"type":"array","maxItems":50,"items":{"type":"string"}},"open_items":{"type":"array","maxItems":50,"items":{"type":"string"}},"change_summary":{"type":"object"},"turns":{"type":"integer","minimum":0},"tool_calls":{"type":"integer","minimum":0},"external_session_id":{"type":["string","null"],"maxLength":512},"ended":{"type":"boolean","description":"When true, marks the session ended and stamps ended_at if not already set."}}}"#,
    },
    CommandSpec {
        name: "agent_session.list",
        summary: "List agent sessions for this company, newest first.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"since":{"type":"string","format":"date-time","description":"Only include sessions with started_at >= since (RFC 3339 or YYYY-MM-DD)."},"agent":{"type":"string","enum":["claude","codex","gemini","grok","connector","other"]},"limit":{"type":"integer","minimum":1,"maximum":200,"description":"Maximum sessions to return (default 30, max 200)."}}}"#,
    },
    CommandSpec {
        name: "agent_session.get",
        summary: "Fetch one agent session by id.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
