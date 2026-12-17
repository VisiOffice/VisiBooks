//! Pure job cost transaction view types, pagination cursor, and source-document
//! labeling rules (issue #121).
//!
//! No I/O, no clock, and no database.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Cents;
use crate::general_ledger::truncate_memo;

/// Default and maximum number of lines returned per page of `report.job_transactions`.
pub const JOB_TRANSACTIONS_DEFAULT_LIMIT: usize = 500;
pub const JOB_TRANSACTIONS_MAX_LIMIT: usize = 500;

/// Maximum Unicode character length of bank transaction descriptions used as
/// `source_label` (matching Rails `description&.truncate(50)`).
pub const BANK_SOURCE_LABEL_MAX_CHARS: usize = 50;

/// Opaque keyset pagination cursor for `report.job_transactions`
/// (`ORDER BY entry_date DESC, line_id DESC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobTransactionsCursor {
    pub entry_date: NaiveDate,
    pub line_id: Uuid,
}

impl JobTransactionsCursor {
    pub fn encode(self) -> String {
        format!("{}:{}", self.entry_date, self.line_id)
    }

    pub fn decode(raw: &str) -> Result<Self, &'static str> {
        let (date_str, id_str) = raw.split_once(':').ok_or("invalid cursor format")?;
        let entry_date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").map_err(|_| "invalid cursor date")?;
        let line_id = Uuid::parse_str(id_str).map_err(|_| "invalid cursor line id")?;
        Ok(Self { entry_date, line_id })
    }
}

/// Source document kind shown on each job transaction line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobTransactionSourceType {
    Bill,
    Invoice,
    Bank,
    Journal,
}

/// Resolved source document reference for a journal entry hitting a job segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobTransactionSource {
    pub source_type: JobTransactionSourceType,
    pub source_label: String,
    pub source_id: Uuid,
}

/// Raw optional document links joined from the database for one journal entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobTransactionSourceInputs<'a> {
    pub journal_entry_id: Uuid,
    // SEAM(#86): when bills land, supply `bill_id` and `bill_number` from `bills`
    // joined on `bills.journal_entry_id = je.id`.
    pub bill_id: Option<Uuid>,
    pub bill_number: Option<&'a str>,
    pub invoice_id: Option<Uuid>,
    pub invoice_number: Option<&'a str>,
    pub imported_transaction_id: Option<Uuid>,
    pub imported_transaction_description: Option<&'a str>,
}

/// Resolves the canonical source document (`bill` > `invoice` > `bank` > `journal`)
/// and human-readable label for a journal entry.
pub fn resolve_source_document(inputs: JobTransactionSourceInputs<'_>) -> JobTransactionSource {
    if let Some(bill_id) = inputs.bill_id {
        let label = match inputs.bill_number.map(str::trim).filter(|s| !s.is_empty()) {
            Some(num) => format!("Bill {num}"),
            None => "Bill".to_owned(),
        };
        return JobTransactionSource {
            source_type: JobTransactionSourceType::Bill,
            source_label: label,
            source_id: bill_id,
        };
    }

    if let Some(invoice_id) = inputs.invoice_id {
        let label = match inputs.invoice_number.map(str::trim).filter(|s| !s.is_empty()) {
            Some(num) => format!("Invoice {num}"),
            None => "Invoice".to_owned(),
        };
        return JobTransactionSource {
            source_type: JobTransactionSourceType::Invoice,
            source_label: label,
            source_id: invoice_id,
        };
    }

    if let Some(txn_id) = inputs.imported_transaction_id {
        let label = match inputs
            .imported_transaction_description
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(desc) => truncate_memo(desc, BANK_SOURCE_LABEL_MAX_CHARS),
            None => "Bank transaction".to_owned(),
        };
        return JobTransactionSource {
            source_type: JobTransactionSourceType::Bank,
            source_label: label,
            source_id: txn_id,
        };
    }

    JobTransactionSource {
        source_type: JobTransactionSourceType::Journal,
        source_label: format!("JE #{}", inputs.journal_entry_id),
        source_id: inputs.journal_entry_id,
    }
}

/// Whole-range totals for `report.job_transactions`, computed over all matching
/// lines in the queried date range (never truncated by page `limit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct JobTransactionTotals {
    pub debit_total_cents: Cents,
    pub credit_total_cents: Cents,
    pub net_cents: Cents,
    pub transaction_count: i64,
}

/// Per-contact/vendor summary for `report.job_transactions`, computed over the
/// whole queried date range and sorted by volume (`debit + credit` DESC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobVendorSummary {
    pub contact_id: Uuid,
    pub contact_name: String,
    pub debit_total_cents: Cents,
    pub credit_total_cents: Cents,
    pub transaction_count: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn cursor_round_trips_and_rejects_malformed() {
        let id = Uuid::now_v7();
        let cursor = JobTransactionsCursor {
            entry_date: NaiveDate::from_ymd_opt(2026, 4, 8).unwrap(),
            line_id: id,
        };
        let encoded = cursor.encode();
        assert_eq!(JobTransactionsCursor::decode(&encoded), Ok(cursor));

        assert!(JobTransactionsCursor::decode("").is_err());
        assert!(JobTransactionsCursor::decode("not-a-date:not-a-uuid").is_err());
        assert!(JobTransactionsCursor::decode("2026-04-08").is_err());
        assert!(JobTransactionsCursor::decode("2026-04-08:not-a-uuid").is_err());
    }

    #[test]
    fn source_document_precedence_and_label_formatting() {
        let je_id = Uuid::now_v7();
        let bill_id = Uuid::now_v7();
        let inv_id = Uuid::now_v7();
        let txn_id = Uuid::now_v7();

        // Bill takes highest precedence.
        let bill = resolve_source_document(JobTransactionSourceInputs {
            journal_entry_id: je_id,
            bill_id: Some(bill_id),
            bill_number: Some("BILL-42"),
            invoice_id: Some(inv_id),
            invoice_number: Some("INV-1"),
            imported_transaction_id: Some(txn_id),
            imported_transaction_description: Some("ACME SUPPLY"),
        });
        assert_eq!(bill.source_type, JobTransactionSourceType::Bill);
        assert_eq!(bill.source_label, "Bill BILL-42");
        assert_eq!(bill.source_id, bill_id);

        // Invoice next.
        let inv = resolve_source_document(JobTransactionSourceInputs {
            journal_entry_id: je_id,
            bill_id: None,
            bill_number: None,
            invoice_id: Some(inv_id),
            invoice_number: Some("INV-1001"),
            imported_transaction_id: Some(txn_id),
            imported_transaction_description: Some("DEPOSIT"),
        });
        assert_eq!(inv.source_type, JobTransactionSourceType::Invoice);
        assert_eq!(inv.source_label, "Invoice INV-1001");
        assert_eq!(inv.source_id, inv_id);

        // Bank truncates descriptions over 50 chars.
        let long_desc = "A".repeat(70);
        let bank = resolve_source_document(JobTransactionSourceInputs {
            journal_entry_id: je_id,
            bill_id: None,
            bill_number: None,
            invoice_id: None,
            invoice_number: None,
            imported_transaction_id: Some(txn_id),
            imported_transaction_description: Some(&long_desc),
        });
        assert_eq!(bank.source_type, JobTransactionSourceType::Bank);
        assert_eq!(bank.source_label.chars().count(), 50);
        assert!(bank.source_label.ends_with("..."));
        assert_eq!(bank.source_id, txn_id);

        // Fallback to manual journal entry.
        let je = resolve_source_document(JobTransactionSourceInputs {
            journal_entry_id: je_id,
            bill_id: None,
            bill_number: None,
            invoice_id: None,
            invoice_number: None,
            imported_transaction_id: None,
            imported_transaction_description: None,
        });
        assert_eq!(je.source_type, JobTransactionSourceType::Journal);
        assert_eq!(je.source_label, format!("JE #{je_id}"));
        assert_eq!(je.source_id, je_id);
    }

    proptest! {
        #[test]
        fn cursor_encode_decode_round_trip(
            days in -10_000i64..=10_000i64,
            uuid_bytes in any::<[u8; 16]>(),
        ) {
            let base = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
            let entry_date = base + chrono::Duration::days(days);
            let line_id = Uuid::from_bytes(uuid_bytes);
            let c = JobTransactionsCursor { entry_date, line_id };
            prop_assert_eq!(JobTransactionsCursor::decode(&c.encode()), Ok(c));
        }
    }
}
