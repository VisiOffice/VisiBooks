//! Imports Rails `books_periods` into VisiBooks `periods`.
//!
//! Maps Rails `status` (`open: 0`, `closed: 1`, `locked: 2`) to VisiBooks
//! `PeriodStatus` (`open` / `closed`). Because VisiBooks intentionally omits
//! the unused Rails `locked` status, any `locked` (2) row is imported as
//! `closed` and flagged (`locked_status_mapped_to_closed`). Unknown statuses,
//! invalid names or date ranges, and overlapping periods are skipped and
//! flagged without aborting the company import.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::Row;
use visibooks_domain::period::{PeriodStatus, validate_dates, validate_name};
use visibooks_store::periods::{self, PeriodError};

use crate::ImportContext;
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub const RAILS_TABLE_PERIODS: &str = "books_periods";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TranslatedPeriodStatus {
    status: PeriodStatus,
    was_locked: bool,
}

/// Translates Rails `Books::Period` `status` enum (`open: 0, closed: 1, locked: 2`).
fn translate_status(raw: i32) -> Option<TranslatedPeriodStatus> {
    Some(match raw {
        0 => TranslatedPeriodStatus {
            status: PeriodStatus::Open,
            was_locked: false,
        },
        1 => TranslatedPeriodStatus {
            status: PeriodStatus::Closed,
            was_locked: false,
        },
        2 => TranslatedPeriodStatus {
            status: PeriodStatus::Closed,
            was_locked: true,
        },
        _ => return None,
    })
}

pub struct PeriodsImporter;

impl TableImporter for PeriodsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_PERIODS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_PERIODS);
            if !cx.rails_table_exists(RAILS_TABLE_PERIODS).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, name, start_date, end_date, status,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_periods
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY start_date ASC, id ASC",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: String = row.get("name");
                let start_date: NaiveDate = row.get("start_date");
                let end_date: NaiveDate = row.get("end_date");
                let raw_status: i32 = row.get("status");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Ok(name) = validate_name(&raw_name) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!("Rails period {rails_id} has invalid name {raw_name:?}; skipped"),
                    );
                    continue;
                };

                if validate_dates(start_date, end_date).is_err() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_date_range",
                        format!(
                            "Rails period {rails_id} has end_date {end_date} before start_date {start_date}; skipped"
                        ),
                    );
                    continue;
                }

                let Some(translated) = translate_status(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails period {rails_id} has unknown status value {raw_status}; skipped"),
                    );
                    continue;
                };

                let existing_id = cx.lookup_id(RAILS_TABLE_PERIODS, rails_id).await?;
                match periods::upsert_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    name,
                    start_date,
                    end_date,
                    translated.status,
                    created_at,
                    updated_at,
                )
                .await
                {
                    Ok((period, upsert)) => {
                        cx.record_id(RAILS_TABLE_PERIODS, rails_id, period.id).await?;
                        outcome.record_upsert(upsert);
                        if translated.was_locked {
                            outcome.flag(
                                rails_id,
                                "locked_status_mapped_to_closed",
                                format!(
                                    "Rails period {rails_id} ('{name}') had legacy status 'locked' (2); \
                                     imported as 'closed'"
                                ),
                            );
                        }
                    }
                    Err(PeriodError::Overlap) => {
                        outcome.record_skipped();
                        outcome.flag(
                            rails_id,
                            "overlapping_period",
                            format!(
                                "Rails period {rails_id} ('{name}', {start_date}..={end_date}) \
                                 overlaps an existing period; skipped"
                            ),
                        );
                    }
                    Err(e) => return Err(e.into()),
                }
            }

            Ok(outcome)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_rails_period_status_enum() {
        assert_eq!(
            translate_status(0),
            Some(TranslatedPeriodStatus {
                status: PeriodStatus::Open,
                was_locked: false,
            })
        );
        assert_eq!(
            translate_status(1),
            Some(TranslatedPeriodStatus {
                status: PeriodStatus::Closed,
                was_locked: false,
            })
        );
        assert_eq!(
            translate_status(2),
            Some(TranslatedPeriodStatus {
                status: PeriodStatus::Closed,
                was_locked: true,
            })
        );
        assert_eq!(translate_status(-1), None);
        assert_eq!(translate_status(3), None);
    }
}
