use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "vendor.get",
    summary: "Fetch one vendor's complete payables picture by contact_id or name (resolved via explicit merchant mapping, literal name match, optional email_from sender address, and normalized containment): vendor details, credit on account with source payments, open non-void bills (oldest first) with balance due, net due after credit, and gl_recorded flag, plus recent non-void payments with bill applications.",
    tier: RiskTier::Read,
    person_only: false,
    permission: Permission::Read,
    input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"contact_id":{"type":["string","null"],"format":"uuid","description":"Vendor contact UUID. Provide contact_id or name."},"name":{"type":["string","null"],"description":"Vendor name as printed on an invoice; resolved via merchant mapping, literal substring, optional email_from sender address, and normalized containment."},"email_from":{"type":["string","null"],"description":"Optional sender email address or From header consulted after literal name match and before fuzzy containment."},"payments_limit":{"type":["integer","null"],"minimum":1,"maximum":50,"default":12,"description":"Maximum recent non-void payments to include (default 12, max 50)."}}}"#,
}];
