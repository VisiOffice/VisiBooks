use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "feed_overlap.candidates",
        summary: "Scan a page of up to 50 pending, unposted rows on a live (non-CSV) feed mapped to a GL account, returning overlapping CSV candidates (up to 20 per row with more_candidates flag), exclusion blockers, evidence digest, and a 30-minute signed preview token. Hides rows whose saved keep decision matches current evidence.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["feed_account_id"],"properties":{"feed_account_id":{"type":"string","format":"uuid","description":"ID of a non-CSV live feed account mapped to a GL account in this company."},"after":{"type":["string","null"],"format":"uuid","description":"Optional exclusive cursor (previous page's next_after transaction ID)."}}}"#,
    },
    CommandSpec {
        name: "feed_overlap.decide",
        summary: "Record a human overlap review decision (keep as distinct, or exclude incoming duplicate against a specific displayed CSV original) under ledger/feed/row locks after verifying the 30-minute preview token, fresh evidence digest, truncation rules, and exclusion blockers. Person sign-off and confirmation required.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["feed_account_id","transaction_id","token","decision"],"properties":{"feed_account_id":{"type":"string","format":"uuid"},"transaction_id":{"type":"string","format":"uuid","description":"Incoming pending live-feed transaction ID being reviewed."},"token":{"type":"string","minLength":1,"description":"Signed 30-minute preview token returned by feed_overlap.candidates."},"decision":{"type":"string","enum":["keep","exclude"]},"original_transaction_id":{"type":["string","null"],"format":"uuid","description":"Required for exclude (must be one of the displayed CSV candidates); must be null or omitted for keep."}}}"#,
    },
];
