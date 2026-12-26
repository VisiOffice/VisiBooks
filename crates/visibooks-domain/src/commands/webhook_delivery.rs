use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "webhook_delivery.list",
        summary: "List outbound webhook deliveries for one webhook endpoint, newest first, with optional status/event filtering and pagination.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["webhook_endpoint_id"],"properties":{"webhook_endpoint_id":{"type":"string","format":"uuid"},"status":{"type":"string","enum":["pending","sending","success","failed","deduplicated","suppressed"]},"event_type":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":100},"offset":{"type":"integer","minimum":0}}}"#,
    },
    CommandSpec {
        name: "webhook_delivery.get",
        summary: "Fetch one outbound webhook delivery by ID, including status, HTTP status, truncated response body, and error message.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook_delivery.redeliver",
        summary: "Queue a manual redelivery for an existing webhook delivery, preserving the original event_id and payload body. Refused if the endpoint is not active or the delivery was suppressed.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook_delivery.dispatch",
        summary: "Run the event-log webhook dispatcher and deliver all due pending webhooks for this company.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"limit":{"type":"integer","minimum":1,"maximum":200,"description":"Maximum event-log rows and pending deliveries to process in one pass (default 100)."}}}"#,
    },
];
