use super::{CommandSpec, NO_INPUT, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "opening_balance.get",
        summary: "Read the company's ledger start date, posted opening journal entry with lines, active version, and locked flag.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "opening_balance.versions",
        summary: "List all immutable opening balance versions for this company, newest first.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: NO_INPUT,
    },
    CommandSpec {
        name: "opening_balance.save",
        summary: "Set the ledger start date and post (or correct/clear) the opening journal entry, plugging any difference to Opening Equity and recording a new immutable version. After other entries have posted, reverses the current opening entry and posts a linked replacement without editing any posted entry. Preview returns per-account balance changes. Pass empty lines to start fresh.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["ledger_start_date","lines"],"properties":{"ledger_start_date":{"type":"string","format":"date"},"lines":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["account_id"],"properties":{"account_id":{"type":"string","format":"uuid"},"debit":{"type":"integer","minimum":0,"description":"Debit amount in integer cents (default 0)."},"credit":{"type":"integer","minimum":0,"description":"Credit amount in integer cents (default 0)."},"memo":{"type":["string","null"]}}}},"evidence":{"type":"object","description":"Optional metadata recorded on the opening balance version."}}}"#,
    },
    CommandSpec {
        name: "opening_balance.import",
        summary: "Import opening balances from CSV-shaped account rows: matches accounts by name (case-insensitive) or creates them, maps positive amounts to each account's normal side, and saves with source csv_import.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Post,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["ledger_start_date","accounts"],"properties":{"ledger_start_date":{"type":"string","format":"date"},"accounts":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["name","account_type","amount"],"properties":{"name":{"type":"string","minLength":1,"maxLength":200},"account_type":{"type":"string","enum":["asset","liability","equity","revenue","expense"]},"sub_type":{"type":["string","null"]},"amount":{"type":"integer","description":"Signed balance in integer cents; positive posts to the account's normal side."}}}},"evidence":{"type":"object","description":"Optional metadata recorded on the opening balance version."}}}"#,
    },
];
