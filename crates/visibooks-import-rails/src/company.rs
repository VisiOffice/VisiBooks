//! Company importer: translates a Rails `teams` row into VisiBooks `companies`,
//! scopes the target transaction to the resulting `company_id`, and records the
//! mapping in `import_id_map`.

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_store::{Tx, import};

use crate::report::TableOutcome;

pub const RAILS_TABLE_TEAMS: &str = "teams";
const MAX_COMPANY_NAME_CHARS: usize = 200;

#[derive(Debug, PartialEq, Eq)]
struct NormalizedCompany {
    name: String,
    base_currency: String,
    fiscal_year_start_month: i16,
    flags: Vec<(&'static str, String)>,
}

fn normalize_company(
    rails_id: i64,
    raw_name: &str,
    raw_currency: &str,
    raw_fy_start: i32,
) -> anyhow::Result<NormalizedCompany> {
    let mut flags = Vec::new();

    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        bail!("Rails team {rails_id} has an empty name");
    }
    let name = if trimmed.chars().count() > MAX_COMPANY_NAME_CHARS {
        let truncated: String = trimmed.chars().take(MAX_COMPANY_NAME_CHARS).collect();
        flags.push((
            "company_name_truncated",
            format!("Rails team name exceeded {MAX_COMPANY_NAME_CHARS} characters and was truncated"),
        ));
        truncated
    } else {
        trimmed.to_owned()
    };

    let currency_candidate = raw_currency.trim().to_ascii_uppercase();
    let base_currency = if currency_candidate.len() == 3 && currency_candidate.bytes().all(|b| b.is_ascii_uppercase()) {
        currency_candidate
    } else {
        flags.push((
            "invalid_currency_defaulted",
            format!("Rails team currency {raw_currency:?} is not a 3-letter ISO code; defaulted to USD"),
        ));
        "USD".to_owned()
    };

    let fiscal_year_start_month = if (1..=12).contains(&raw_fy_start) {
        raw_fy_start as i16
    } else {
        flags.push((
            "invalid_fiscal_year_start_month_defaulted",
            format!("Rails team fiscal_year_start_month {raw_fy_start} is outside 1..=12; defaulted to 1"),
        ));
        1
    };

    Ok(NormalizedCompany {
        name,
        base_currency,
        fiscal_year_start_month,
        flags,
    })
}

/// Imports the Rails `teams` row identified by `rails_company_id` into
/// VisiBooks `companies`, scopes `target_tx` to the company's RLS context, and
/// records the id mapping.
pub async fn import_company(
    rails_tx: &mut Tx,
    target_tx: &mut Tx,
    rails_company_id: i64,
    now: DateTime<Utc>,
) -> anyhow::Result<(Uuid, TableOutcome)> {
    import_company_in_organisation(rails_tx, target_tx, rails_company_id, None, now).await
}

/// Imports the Rails `teams` row identified by `rails_company_id` into
/// VisiBooks `companies`, optionally linking it to `organisation_id`, scopes
/// `target_tx` to the company's RLS context, and records the id mapping.
pub async fn import_company_in_organisation(
    rails_tx: &mut Tx,
    target_tx: &mut Tx,
    rails_company_id: i64,
    organisation_id: Option<Uuid>,
    now: DateTime<Utc>,
) -> anyhow::Result<(Uuid, TableOutcome)> {
    let row = sqlx::query(
        "SELECT id, name, currency, fiscal_year_start_month, created_at::timestamptz AS created_at
         FROM teams
         WHERE id = $1",
    )
    .bind(rails_company_id)
    .fetch_optional(&mut **rails_tx)
    .await
    .context("query Rails teams table")?
    .with_context(|| format!("Rails company (teams.id={rails_company_id}) not found"))?;

    let raw_name: String = row.get("name");
    let raw_currency: String = row.get("currency");
    let raw_fy_start: i32 = row.get("fiscal_year_start_month");
    let created_at: DateTime<Utc> = row.get("created_at");

    let normalized = normalize_company(rails_company_id, &raw_name, &raw_currency, raw_fy_start)?;

    let existing_id = import::find_company_by_rails_id(target_tx, RAILS_TABLE_TEAMS, rails_company_id).await?;

    let (company, upsert) = import::upsert_company_in_organisation(
        target_tx,
        existing_id,
        &normalized.name,
        &normalized.base_currency,
        normalized.fiscal_year_start_month,
        organisation_id,
        created_at,
    )
    .await
    .context("upsert VisiBooks company")?;

    import::set_company_scope(target_tx, company.id).await?;
    import::record_id(
        target_tx,
        company.id,
        RAILS_TABLE_TEAMS,
        rails_company_id,
        company.id,
        now,
    )
    .await?;

    let mut outcome = TableOutcome::new(RAILS_TABLE_TEAMS);
    outcome.record_upsert(upsert);
    for (code, reason) in normalized.flags {
        outcome.flag(rails_company_id, code, reason);
    }

    Ok((company.id, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_valid_company_cleanly() {
        let n = normalize_company(1, "  Acme Widgets  ", "cad", 7).unwrap();
        assert_eq!(n.name, "Acme Widgets");
        assert_eq!(n.base_currency, "CAD");
        assert_eq!(n.fiscal_year_start_month, 7);
        assert!(n.flags.is_empty());
    }

    #[test]
    fn rejects_empty_company_name() {
        assert!(normalize_company(1, "   ", "USD", 1).is_err());
    }

    #[test]
    fn flags_bad_currency_fy_and_long_name() {
        let long = "A".repeat(250);
        let n = normalize_company(9, &long, "us$", 13).unwrap();
        assert_eq!(n.name.chars().count(), 200);
        assert_eq!(n.base_currency, "USD");
        assert_eq!(n.fiscal_year_start_month, 1);
        let codes: Vec<&str> = n.flags.iter().map(|(c, _)| *c).collect();
        assert_eq!(
            codes,
            vec![
                "company_name_truncated",
                "invalid_currency_defaulted",
                "invalid_fiscal_year_start_month_defaulted",
            ]
        );
    }
}
