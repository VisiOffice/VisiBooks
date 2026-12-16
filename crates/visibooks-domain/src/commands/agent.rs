use chrono::{DateTime, NaiveDate, Utc};

use super::{CommandSpec, RiskTier};
use crate::permissions::Permission;

pub const COMMANDS: &[CommandSpec] = &[CommandSpec {
    name: "agent.activity",
    summary: "Recent activity by agents on this company, newest first. Filtered view of the event log by agent actor.",
    tier: RiskTier::Read,
    person_only: false,
    permission: Permission::Read,
    input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"since":{"type":"string","format":"date-time"},"before":{"type":"integer","minimum":1},"agent_key_id":{"type":"string","format":"uuid"},"limit":{"type":"integer","minimum":1,"maximum":200}}}"#,
}];

/// Parses `since` for `agent.activity`, accepting either an RFC 3339 timestamp
/// (e.g. `2026-02-01T12:00:00Z`) or a calendar date (`YYYY-MM-DD`, interpreted
/// as midnight UTC).
pub fn parse_activity_since(raw: &str) -> Result<DateTime<Utc>, String> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        && let Some(ndt) = date.and_hms_opt(0, 0, 0)
    {
        return Ok(ndt.and_utc());
    }
    Err("since must be an RFC 3339 timestamp or YYYY-MM-DD date".into())
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::parse_activity_since;

    #[test]
    fn parses_rfc3339_and_plain_date_and_rejects_invalid() {
        assert_eq!(
            parse_activity_since("2026-02-01T14:30:00Z").unwrap(),
            Utc.with_ymd_and_hms(2026, 2, 1, 14, 30, 0).unwrap()
        );
        assert_eq!(
            parse_activity_since("2026-02-01T16:30:00+02:00").unwrap(),
            Utc.with_ymd_and_hms(2026, 2, 1, 14, 30, 0).unwrap()
        );
        assert_eq!(
            parse_activity_since("2026-02-01").unwrap(),
            Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap()
        );
        assert!(parse_activity_since("").is_err());
        assert!(parse_activity_since("not-a-timestamp").is_err());
        assert!(parse_activity_since("2026-02-30").is_err());
    }
}
