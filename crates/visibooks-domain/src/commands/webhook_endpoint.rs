use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "webhook_endpoint.list",
        summary: "List outbound webhook endpoints configured for this company. Never returns signing secrets.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["active","paused","disabled"]}}}"#,
    },
    CommandSpec {
        name: "webhook_endpoint.get",
        summary: "Fetch one outbound webhook endpoint by ID. Never returns the signing secret.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook_endpoint.create",
        summary: "Register an outbound webhook endpoint for books events. Generates a signing secret, stores it encrypted, and returns the raw secret once.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["url","events"],"properties":{"url":{"type":"string","minLength":1,"maxLength":2048,"description":"Destination URL (HTTPS required outside test mode; private, loopback, and link-local addresses are refused)."},"events":{"type":"array","minItems":1,"items":{"type":"string"},"description":"Non-empty list of supported books.* webhook event names."},"description":{"type":["string","null"],"maxLength":500},"owner_source":{"type":["string","null"],"maxLength":100,"description":"Optional originating system identifier used for echo suppression (events originating from this source are skipped for this endpoint)."}}}"#,
    },
    CommandSpec {
        name: "webhook_endpoint.update",
        summary: "Update an outbound webhook endpoint's URL, subscribed events, description, or echo-guard owner_source. Never returns the signing secret.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"},"url":{"type":"string","minLength":1,"maxLength":2048},"events":{"type":"array","minItems":1,"items":{"type":"string"}},"description":{"type":["string","null"],"maxLength":500},"owner_source":{"type":["string","null"],"maxLength":100}}}"#,
    },
    CommandSpec {
        name: "webhook_endpoint.pause",
        summary: "Pause an active outbound webhook endpoint so no new deliveries are queued or sent until resumed.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook_endpoint.resume",
        summary: "Resume a paused or auto-disabled outbound webhook endpoint, resetting its consecutive failure count to zero.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook_endpoint.delete",
        summary: "Permanently delete an outbound webhook endpoint and its delivery history.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook_endpoint.rotate_secret",
        summary: "Generate and store a new encrypted signing secret for an outbound webhook endpoint. Returns the new raw secret once.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
];
