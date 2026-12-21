use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "vendor_credit.list",
        summary: "List vendor credit on account (confirmed vendor payments with unapplied remainders, oldest first), for one vendor or across the whole company.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"contact_id":{"type":["string","null"],"format":"uuid","description":"Optional vendor contact UUID. Omit to return credit held across all vendors."}}}"#,
    },
    CommandSpec {
        name: "vendor_credit.draw_down",
        summary: "Spend a vendor's available credit on account oldest-first against one posted bill up to the bill's remaining balance (or optional limit_cents), through the existing bill application path without posting to the ledger or emailing the vendor.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid","description":"Posted bill UUID to apply available credit against."},"limit_cents":{"type":["integer","null"],"minimum":1,"description":"Optional cap in integer cents on how much credit to draw down."}}}"#,
    },
];
