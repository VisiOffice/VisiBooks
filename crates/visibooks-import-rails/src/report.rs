//! Structured JSON report produced by a Rails import run.

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use visibooks_domain::permissions::Role;
use visibooks_store::import::UpsertOutcome;

/// A legacy Rails user who held a company role but is not a current member of
/// the target suite organisation and therefore received no access during a
/// hosted import. Listed in [`ImportReport::to_invite`] so an organisation
/// owner or admin can invite them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToInvite {
    pub rails_user_id: i64,
    pub email: String,
    pub name: String,
    pub role: Role,
}

/// Complete report for importing one Rails company.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportReport {
    pub rails_company_id: i64,
    pub company_id: Uuid,
    pub dry_run: bool,
    pub tables: Vec<TableReport>,
    pub totals: TableCounts,
    pub flagged: Vec<FlaggedItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organisation_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to_invite: Vec<ToInvite>,
}

impl ImportReport {
    pub fn new(rails_company_id: i64, company_id: Uuid, dry_run: bool) -> Self {
        Self {
            rails_company_id,
            company_id,
            dry_run,
            tables: Vec::new(),
            totals: TableCounts::default(),
            flagged: Vec::new(),
            organisation_id: None,
            to_invite: Vec::new(),
        }
    }

    pub fn push_table(&mut self, outcome: TableOutcome) {
        let flagged_count = outcome.flagged.len() as u64;
        self.totals.imported += outcome.imported;
        self.totals.updated += outcome.updated;
        self.totals.skipped += outcome.skipped;
        self.totals.flagged += flagged_count;
        self.tables.push(TableReport {
            table: outcome.table,
            imported: outcome.imported,
            updated: outcome.updated,
            skipped: outcome.skipped,
            flagged: flagged_count,
        });
        self.flagged.extend(outcome.flagged);
    }

    pub fn table(&self, name: &str) -> Option<&TableReport> {
        self.tables.iter().find(|t| t.table == name)
    }
}

/// Summary counts across one or more tables.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableCounts {
    pub imported: u64,
    pub updated: u64,
    pub skipped: u64,
    pub flagged: u64,
}

/// Per-table counts included in [`ImportReport`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableReport {
    pub table: String,
    pub imported: u64,
    pub updated: u64,
    pub skipped: u64,
    pub flagged: u64,
}

/// A row or condition that was translated with caveats, fixed, or skipped, and
/// must be surfaced to a person rather than changed silently.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlaggedItem {
    pub table: String,
    pub rails_id: i64,
    pub code: String,
    pub reason: String,
}

/// Mutable accumulator returned by each [`crate::TableImporter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableOutcome {
    pub table: String,
    pub imported: u64,
    pub updated: u64,
    pub skipped: u64,
    pub flagged: Vec<FlaggedItem>,
}

impl TableOutcome {
    pub fn new(table: impl Into<String>) -> Self {
        Self {
            table: table.into(),
            imported: 0,
            updated: 0,
            skipped: 0,
            flagged: Vec::new(),
        }
    }

    pub fn record_upsert(&mut self, outcome: UpsertOutcome) {
        match outcome {
            UpsertOutcome::Inserted => self.imported += 1,
            UpsertOutcome::Updated => self.updated += 1,
            UpsertOutcome::Unchanged => self.skipped += 1,
        }
    }

    pub fn record_imported(&mut self) {
        self.imported += 1;
    }

    pub fn record_updated(&mut self) {
        self.updated += 1;
    }

    pub fn record_skipped(&mut self) {
        self.skipped += 1;
    }

    pub fn flag(&mut self, rails_id: i64, code: impl Into<String>, reason: impl Into<String>) {
        self.flagged.push(FlaggedItem {
            table: self.table.clone(),
            rails_id,
            code: code.into(),
            reason: reason.into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_aggregates_totals_and_serializes_to_json() {
        let cid = Uuid::now_v7();
        let mut report = ImportReport::new(42, cid, false);

        let mut teams = TableOutcome::new("teams");
        teams.record_imported();
        report.push_table(teams);

        let mut memberships = TableOutcome::new("memberships");
        memberships.record_imported();
        memberships.record_updated();
        memberships.record_skipped();
        memberships.flag(10, "unknown_role", "unsupported role 99");
        report.push_table(memberships);

        assert_eq!(report.totals.imported, 2);
        assert_eq!(report.totals.updated, 1);
        assert_eq!(report.totals.skipped, 1);
        assert_eq!(report.totals.flagged, 1);
        assert_eq!(report.flagged.len(), 1);
        assert_eq!(report.table("memberships").unwrap().flagged, 1);

        let json = serde_json::to_string(&report).unwrap();
        let roundtrip: ImportReport = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, report);
    }
}
