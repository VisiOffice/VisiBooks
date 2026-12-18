use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "clearing.candidates",
        summary: "List awaiting clearing payments that an imported bank transaction could be settling (up to 10 singles within ±14 days scored by amount gap, days apart, and contact match, plus up to 5 same-contact same-day groups summing to the exact amount within 180 days back).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["imported_transaction_id"],"properties":{"imported_transaction_id":{"type":"string","format":"uuid","description":"Imported bank/card transaction ID."},"limit":{"type":"integer","minimum":1,"maximum":100,"default":10,"description":"Maximum single-payment candidates to return (default 10, max 100)."}}}"#,
    },
    CommandSpec {
        name: "clearing.settle",
        summary: "Settle a pending imported bank transaction against one or more awaiting clearing payments whose clearing amounts sum exactly to |transaction amount|. Inserts one clearing_settlements row per payment and categorizes the bank row to the clearing account in one transaction.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["imported_transaction_id","payment_ids"],"properties":{"imported_transaction_id":{"type":"string","format":"uuid","description":"Pending imported bank/card transaction ID."},"payment_ids":{"type":"array","minItems":1,"items":{"type":"string","format":"uuid"},"description":"One or more awaiting payment IDs whose clearing amounts sum exactly to |transaction amount|."},"payment_kind":{"type":["string","null"],"enum":["customer","vendor",null],"description":"Optional explicit payment kind; defaults to customer for inflows and vendor for outflows."}}}"#,
    },
];
