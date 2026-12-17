use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "connection.list",
        summary: "List the company's bank/card connections, including the GL account IDs each feeds. Never returns credentials.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"provider":{"type":"string","enum":["csv","stripe_fc","mercury","ramp","stripe_balance"]},"status":{"type":"string","enum":["active","disabled","error","pending_data"]}}}"#,
    },
    CommandSpec {
        name: "connection.get",
        summary: "Fetch one bank/card connection and its feed accounts by ID. Never returns credentials.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "connection.create",
        summary: "Create a bank/card connection and its feed accounts. CSV finds or creates the company's single CSV connection; external providers verify credentials via their adapter.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["provider"],"properties":{"provider":{"type":"string","enum":["csv","stripe_fc","mercury","ramp","stripe_balance"]},"name":{"type":"string","minLength":1,"maxLength":200},"external_ref":{"type":["string","null"],"maxLength":255},"features":{"type":"object","additionalProperties":{"type":"boolean"}},"credentials":{"type":["object","null"]},"account_ids":{"type":"array","items":{"type":"string","format":"uuid"},"description":"For csv connections: GL account IDs to attach as CSV feed accounts."},"external_accounts":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["external_account_id"],"properties":{"external_account_id":{"type":"string","minLength":1,"maxLength":255},"name":{"type":"string","minLength":1,"maxLength":200},"kind":{"type":"string","enum":["bank","credit_card"]},"mask":{"type":["string","null"],"maxLength":32},"account_id":{"type":["string","null"],"format":"uuid"}}}}}}"#,
    },
    CommandSpec {
        name: "connection.update_features",
        summary: "Merge boolean feature flags into a connection's features map.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","features"],"properties":{"id":{"type":"string","format":"uuid"},"features":{"type":"object","minProperties":1,"additionalProperties":{"type":"boolean"}}}}"#,
    },
    CommandSpec {
        name: "connection.rotate_credentials",
        summary: "Merge new credential fields into an existing connection, verify them via the provider adapter, set status active, and log rotated field names (never values).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","credentials"],"properties":{"id":{"type":"string","format":"uuid"},"credentials":{"type":"object","minProperties":1}}}"#,
    },
    CommandSpec {
        name: "connection.delete",
        summary: "Permanently delete a connection, its encrypted credentials, and its feed accounts. Refused once any imported transaction exists.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "feed_account.map",
        summary: "Map a feed account to a GL account in the same company, or unmap it (account_id: null). Refuses changing a mapping with posted history unless force: true and reason are provided.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","account_id"],"properties":{"id":{"type":"string","format":"uuid"},"account_id":{"type":["string","null"],"format":"uuid"},"force":{"type":"boolean"},"reason":{"type":["string","null"],"minLength":1,"maxLength":500}}}"#,
    },
    CommandSpec {
        name: "feed_account.stale",
        summary: "Detect mapped active feeds whose last row is older than 21 days while the company had feed activity within the last 7 days, with advisory cross-feed waiting-row hints.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"as_of":{"type":"string","format":"date","description":"Optional evaluation date (YYYY-MM-DD). Defaults to today."}}}"#,
    },
];
