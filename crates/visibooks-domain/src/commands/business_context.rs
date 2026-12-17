use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "business_context.ask",
        summary: "Queue one concise business question for the owner (deduplicated per context_key; reuses answered entity-scope memory instead of asking again). Requires why_it_matters of at least 5 characters.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["context_key","question","why_it_matters"],"properties":{"context_key":{"type":"string","minLength":2,"maxLength":120,"description":"Stable lowercase identifier, e.g. merchant:home-depot:purpose"},"title":{"type":["string","null"],"maxLength":120,"description":"Optional short summary shown in Review screens."},"question":{"type":"string","minLength":5,"maxLength":1000},"why_it_matters":{"type":"string","minLength":5,"maxLength":2000,"description":"Which accounting treatment depends on this answer."},"options":{"type":"array","maxItems":6,"items":{"type":"string"},"description":"Optional short choices (at most 6)."},"resources":{"type":"array","maxItems":20,"items":{"type":"object","additionalProperties":false,"required":["type","id"],"properties":{"type":{"type":"string"},"id":{"type":["string","integer"]},"label":{"type":["string","null"]}}}}}}"#,
    },
    CommandSpec {
        name: "business_context.record_decision",
        summary: "Record a business decision directly stated by the owner in conversation. Created immediately as answered with provenance agent_reported and default memory_scope entity.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["context_key","question","answer","source_note"],"properties":{"context_key":{"type":"string","minLength":2,"maxLength":120},"title":{"type":["string","null"],"maxLength":120},"question":{"type":"string","minLength":5,"maxLength":1000},"answer":{"type":"string","minLength":1},"memory_scope":{"type":["string","null"],"enum":["once","entity",null],"description":"Defaults to entity."},"why_it_matters":{"type":["string","null"],"maxLength":2000},"source_note":{"type":"string","minLength":5,"maxLength":1000,"description":"Where and when the owner stated this decision."},"resources":{"type":"array","maxItems":20,"items":{"type":"object","additionalProperties":false,"required":["type","id"],"properties":{"type":{"type":"string"},"id":{"type":["string","integer"]},"label":{"type":["string","null"]}}}}}}"#,
    },
    CommandSpec {
        name: "business_context.answer",
        summary: "Answer a pending business context question as a person (default memory_scope once, answer_source owner_review). Entity-scope answers supersede earlier answered entity memory for the same key.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id","answer"],"properties":{"id":{"type":"string","format":"uuid"},"answer":{"type":"string","minLength":1},"memory_scope":{"type":["string","null"],"enum":["once","entity",null],"description":"Defaults to once."}}}"#,
    },
    CommandSpec {
        name: "business_context.dismiss",
        summary: "Dismiss a pending business context question as a person.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "business_context.create",
        summary: "Record a person-confirmed business ruling directly as answered memory (default memory_scope entity, answer_source owner_review), superseding earlier answered entity memory for the same key.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["context_key","question","answer"],"properties":{"context_key":{"type":"string","minLength":2,"maxLength":120},"title":{"type":["string","null"],"maxLength":120},"question":{"type":"string","minLength":5,"maxLength":1000},"answer":{"type":"string","minLength":1},"memory_scope":{"type":["string","null"],"enum":["once","entity",null],"description":"Defaults to entity."},"why_it_matters":{"type":["string","null"],"maxLength":2000},"source_note":{"type":["string","null"],"maxLength":1000},"client":{"type":["string","null"],"maxLength":64,"description":"Client name used in the default source_note when omitted (defaults to desktop)."},"resources":{"type":"array","maxItems":20,"items":{"type":"object","additionalProperties":false,"required":["type","id"],"properties":{"type":{"type":"string"},"id":{"type":["string","integer"]},"label":{"type":["string","null"]}}}}}}"#,
    },
    CommandSpec {
        name: "business_context.list",
        summary: "List business contexts newest first, optionally filtered by status (up to 200).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":["string","null"],"enum":["pending","answered","dismissed","superseded",null]},"limit":{"type":["integer","null"],"minimum":1,"maximum":200}}}"#,
    },
    CommandSpec {
        name: "business_context.get_context",
        summary: "Read remembered business context. With context_key, returns pending and answered rows for that key; with status, rows in that status; otherwise only answered entity-scope memory. Supports optional text search q and limit (default 50, max 200).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"context_key":{"type":["string","null"]},"status":{"type":["string","null"],"enum":["pending","answered","dismissed","superseded",null]},"q":{"type":["string","null"],"description":"Case-insensitive search across question, answer, and context_key."},"limit":{"type":["integer","null"],"minimum":1,"maximum":200}}}"#,
    },
];
