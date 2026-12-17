//! Unit and property tests for `visibooks_domain::feed_csv`.
//!
//! Ports every parser fixture and counterparty case from the Rails specs using
//! invented test data, plus Ruby-verified SHA-256 reference vectors proving
//! byte-for-byte fingerprint parity with Rails `Books::BankCsvImporter`.

use std::collections::{BTreeMap, HashSet};

use chrono::{NaiveDate, TimeZone, Utc};
use proptest::prelude::*;
use serde_json::json;
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::feed_csv::{
    BankCsvDelimiter, DedupeKind, ParsedBankRow, PreviewRowStatus, build_normalized_artifact, classify_preview_rows,
    clean_bank_description, compute_base_fingerprint, compute_confirm_digest, fingerprint_rows, parse_bank_csv,
    parse_bank_date,
};

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

// ── 01..13 Bank CSV parser fixtures (ported from bank_csv_parser_spec.rb) ────

#[test]
fn fixture_01_comma_quoted_descriptions() {
    let csv = "\u{feff}Date,Description,Amount\n\
               2026-01-15,\"Coffee, Pastries & More\",-4.50\n\
               2026-01-16,\"ONLINE RETAIL*XYZ999, Portland OR\",-29.99\n\
               2026-01-17,\"Payroll Deposit, Inc.\",2500.00\n";
    let res = parse_bank_csv(csv).unwrap();
    assert_eq!(res.delimiter, BankCsvDelimiter::Comma);
    assert_eq!(res.rows.len(), 3);
    assert_eq!(res.rows[0].description.as_deref(), Some("Coffee, Pastries & More"));
    assert!(res.rows[1].description.as_deref().unwrap().contains("ONLINE RETAIL"));
    assert_eq!(res.rows[0].amount_cents, Some(Cents(-450)));
    assert_eq!(res.rows[1].amount_cents, Some(Cents(-2999)));
    assert_eq!(res.rows[2].amount_cents, Some(Cents(250_000)));
    assert!(res.warnings.is_empty());
}

#[test]
fn fixture_02_tab_delimited_with_balance() {
    let tsv = "Posted_Date\tDescription\tAmount\tBalance\n\
               2026-02-01\tOpening Balance\t0.00\t10000.00\n\
               2026-02-03\tRent Payment\t-1500.00\t8500.00\n\
               2026-02-05\tClient Invoice\t3200.00\t11700.00\n\
               2026-02-10\tUtilities\t-250.00\t11450.00\n";
    let res = parse_bank_csv(tsv).unwrap();
    assert_eq!(res.delimiter, BankCsvDelimiter::Tab);
    assert_eq!(res.rows.len(), 4);
    assert!(res.detected_columns.contains(&"balance".to_owned()));
    assert_eq!(res.rows[0].balance_cents, Some(Cents(1_000_000)));
    assert_eq!(res.rows[3].balance_cents, Some(Cents(1_145_000)));
    assert!(res.column_mapping.date.is_some());
    assert_eq!(res.rows[0].date, Some(d(2026, 2, 1)));
}

#[test]
fn fixture_03_currency_symbols_and_parenthesized_negatives() {
    let csv = "Transaction_Date,Memo,Amount\n\
               2026-03-01,Office Supplies,\"$1,234.56\"\n\
               2026-03-02,Client Refund,($12.50)\n\
               2026-03-03,Consulting Income,\"€5,000.00\"\n\
               2026-03-04,Software Plan,(£99.00)\n";
    let res = parse_bank_csv(csv).unwrap();
    assert_eq!(res.rows[0].amount_cents, Some(Cents(123_456)));
    assert_eq!(res.rows[1].amount_cents, Some(Cents(-1250)));
    assert_eq!(res.rows[2].amount_cents, Some(Cents(500_000)));
    assert_eq!(res.rows[3].amount_cents, Some(Cents(-9900)));
}

#[test]
fn fixture_04_skips_empty_and_whitespace_only_rows() {
    let csv = "Date,Description,Amount\n\
               2026-04-01,Normal Transaction,-50.00\n\
               ,,\n\
               2026-04-03,   ,-25.00\n\
               2026-04-05,Another Normal,100.00\n";
    let res = parse_bank_csv(csv).unwrap();
    assert_eq!(res.rows.len(), 3);
    assert_eq!(res.rows[0].amount_cents, Some(Cents(-5000)));
    assert_eq!(res.rows[1].description, None);
    assert_eq!(res.rows[2].amount_cents, Some(Cents(10_000)));
}

#[test]
fn fixture_05_single_amount_mixed_signs_and_payee_alias() {
    let csv = "Date,Payee,Amount\n\
               2026-05-01,Grocery Store,-85.23\n\
               2026-05-01,Direct Deposit,3000.00\n\
               2026-05-02,Fuel Station,-45.00\n\
               2026-05-03,Refund,12.50\n";
    let res = parse_bank_csv(csv).unwrap();
    assert!(res.column_mapping.description.is_some());
    assert_eq!(res.rows[0].description.as_deref(), Some("Grocery Store"));
    assert_eq!(res.rows[0].amount_cents, Some(Cents(-8523)));
    assert_eq!(res.rows[1].amount_cents, Some(Cents(300_000)));
}

#[test]
fn fixture_06_separate_debit_credit_columns() {
    let csv = "Date,Narrative,Debit,Credit\n\
               2026-06-01,Opening Balance,,5000.00\n\
               2026-06-02,Rent,1500.00,\n\
               2026-06-03,Client Payment,,2000.00\n\
               2026-06-04,Office Supplies,75.00,\n\
               2026-06-05,Interest,,3.25\n";
    let res = parse_bank_csv(csv).unwrap();
    assert!(res.column_mapping.debit.is_some());
    assert!(res.column_mapping.credit.is_some());
    assert_eq!(res.rows[0].amount_cents, Some(Cents(500_000)));
    assert_eq!(res.rows[1].amount_cents, Some(Cents(-150_000)));
    assert_eq!(res.rows[4].amount_cents, Some(Cents(325)));
    assert_eq!(res.rows[0].description.as_deref(), Some("Opening Balance"));
}

#[test]
fn fixture_07_balance_column_without_txn_id() {
    let csv = "Date,Description,Amount,Running_Balance\n\
               2026-07-01,Starting Balance,0.00,10000.00\n\
               2026-07-02,Rent Payment,-1500.00,8500.00\n\
               2026-07-03,Freelance Income,2000.00,10500.00\n\
               2026-07-04,Coffee,-5.00,10495.00\n\
               2026-07-05,Coffee,-5.00,10490.00\n";
    let res = parse_bank_csv(csv).unwrap();
    assert!(res.detected_columns.contains(&"balance".to_owned()));
    assert!(!res.detected_columns.contains(&"txn_id".to_owned()));
    assert_eq!(res.rows[0].balance_cents, Some(Cents(1_000_000)));
    assert_eq!(res.rows[4].balance_cents, Some(Cents(1_049_000)));
    let coffees: Vec<_> = res
        .rows
        .iter()
        .filter(|r| r.description.as_deref() == Some("Coffee"))
        .collect();
    assert_eq!(coffees.len(), 2);
    assert_ne!(coffees[0].balance_cents, coffees[1].balance_cents);
}

#[test]
fn fixture_08_txn_id_reference_column() {
    let csv = "Date,Description,Amount,Reference_Number\n\
               2026-08-01,Payroll Deposit,3500.00,REF-001\n\
               2026-08-02,Cloud Hosting,-150.00,REF-002\n\
               2026-08-03,Client Payment,1200.00,REF-003\n\
               2026-08-04,Rideshare,-25.00,REF-004\n";
    let res = parse_bank_csv(csv).unwrap();
    assert!(res.detected_columns.contains(&"txn_id".to_owned()));
    assert_eq!(res.rows[0].txn_id.as_deref(), Some("REF-001"));
    assert_eq!(res.rows[3].txn_id.as_deref(), Some("REF-004"));
}

#[test]
fn fixture_09_and_10_intra_batch_collision_and_overlap() {
    let csv09 = "Date,Description,Amount\n\
                 2026-09-01,Morning Coffee,-5.00\n\
                 2026-09-01,Morning Coffee,-5.00\n\
                 2026-09-01,Morning Coffee,-5.00\n\
                 2026-09-02,Lunch,-15.00\n";
    let res09 = parse_bank_csv(csv09).unwrap();
    let coffees: Vec<_> = res09
        .rows
        .iter()
        .filter(|r| r.description.as_deref() == Some("Morning Coffee"))
        .collect();
    assert_eq!(coffees.len(), 3);
    assert!(coffees.iter().all(|r| r.amount_cents == Some(Cents(-500))));

    let csv10 = "Date,Description,Amount\n\
                 2026-09-01,Morning Coffee,-5.00\n\
                 2026-09-02,Lunch,-15.00\n\
                 2026-09-03,New Transaction,-20.00\n";
    let res10 = parse_bank_csv(csv10).unwrap();
    assert_eq!(res10.rows.len(), 3);
    assert_eq!(res10.rows[0].description.as_deref(), Some("Morning Coffee"));
    assert_eq!(res10.rows[0].amount_cents, Some(Cents(-500)));
}

#[test]
fn fixture_11_brokerage_export_with_preamble_parenthetical_suffixes_and_footer() {
    let csv = "\n\n\
               Run Date,Action,Symbol,Description,Type,Price ($),Quantity,Commission ($),Fees ($),Accrued Interest ($),Amount ($),Cash Balance ($),Settlement Date\n\
               12/31/2025,\"INTEREST EARNED SWEEP DEPOSIT AT EXAMPLE BANK (QABCD) (Cash)\",QABCD,\"SWEEP DEPOSIT EXAMPLE BANK\",Cash,,0.000,,,,0.01,5.97,\n\
               11/28/2025,\"INTEREST EARNED SWEEP DEPOSIT AT EXAMPLE BANK (QABCD) (Cash)\",QABCD,\"SWEEP DEPOSIT EXAMPLE BANK\",Cash,,0.000,,,,0.01,5.96,\n\
               08/06/2025,\"BILL PAYMENT EXAMPLE BANK (Cash)\", ,\"No Description\",Cash,,0.000,,,,-1564,5.83,\n\
               08/05/2025,\"TRANSFERRED FROM ACCT X00-000001-1 (Cash)\", ,\"No Description\",Cash,,0.000,,,,1564,1569.83,\n\
               \n\n\n\
               \"The data and information in this spreadsheet is provided for your use only.\"\n\
               \"Brokerage services are provided by Example Brokerage LLC, 100 Main St, Example City, EX 00001.\"\n\
               \n\
               Date downloaded 02/28/2026 7:56 pm\n";
    let res = parse_bank_csv(csv).unwrap();
    assert!(res.column_mapping.date.is_some());
    assert!(res.column_mapping.amount.is_some());
    assert_eq!(res.rows.len(), 4);
    assert_eq!(res.rows[0].date, Some(d(2025, 12, 31)));
    assert!(res.rows[0].description.as_deref().unwrap().contains("INTEREST EARNED"));
    assert!(res.detected_columns.contains(&"amount".to_owned()));
    assert!(res.detected_columns.contains(&"balance".to_owned()));
    assert_eq!(res.rows[0].amount_cents, Some(Cents(1)));
    assert_eq!(res.rows[2].amount_cents, Some(Cents(-156_400)));
    assert_eq!(res.rows[3].amount_cents, Some(Cents(156_400)));
    assert_eq!(res.rows[0].balance_cents, Some(Cents(597)));
    assert!(res.warnings.is_empty());
}

#[test]
fn fixture_12_p2p_statement_with_preamble_empty_first_col_iso_datetime_and_multiline_quoted_footer() {
    let csv = "Account Statement - (@exampleuser) ,,,,,,,,,,,,,,,,,,,,,\n\
               Account Activity,,,,,,,,,,,,,,,,,,,,,\n\
               ,ID,Datetime,Type,Status,Note,From,To,Amount (total),Amount (tip),Amount (tax),Amount (fee),Tax Rate,Tax Exempt,Funding Source,Destination,Beginning Balance,Ending Balance,Statement Period Fees,Terminal Location,Year to Date Fees,Disclaimer\n\
               ,,,,,,,,,,,,,,,,\"$6,405.99\",,,,,\n\
               ,4241974967460862829,2025-01-09T19:27:02,Standard Transfer,Issued,,,,\"- $3,895.00\",,,,,,,Example Bank *0004,,,,Wallet,,\n\
               ,4242726860910870152,2025-01-10T20:20:54,Payment,Complete,Lunch,Alex Taylor,Patel Cafe,- $5.00,,0,,0,,Wallet balance,,,,,Wallet,,\n\
               ,4255011766327691532,2025-01-27T19:08:49,Payment,Complete,Lunch,Alex Taylor,Patel Cafe,- $10.00,,0,,0,,Wallet balance,,,,,Wallet,,\n\
               ,4255750030110185829,2025-01-28T19:35:37,Payment,Complete,Lunch,Alex Taylor,Patel Cafe,- $5.00,,0,,0,,Wallet balance,,,,,Wallet,,\n\
               ,4255885617932889511,2025-01-29T00:05:00,Payment,Complete,6 hours - studio,Alex Taylor,Sam Rivera,- $150.00,,0,,0,,Wallet balance,,,,,Wallet,,\n\
               ,4274902949967991474,2025-01-30T05:49:03,Payment,Complete,March,Jordan Reed,Alex Taylor,\"+ $3,895.00\",,0,,0,,,Wallet balance,,,,Wallet,,\n\
               ,,,,,,,,,,,,,,,,,\"$2,340.99\",$0.00,,$0.00,\"In case of errors or questions about your\n\
                       electronic transfers:\n\
                       - Call support at 800-555-0199\n\
                       - Write to Example Resolution Dept\n\
                         100 Market Plaza, Suite 800, Example City, EX 00001\n\
                       Contact us as soon as you can if your statement is wrong.\n\
                       \"\n";

    let res = parse_bank_csv(csv).unwrap();
    assert!(res.column_mapping.date.is_some());
    assert!(res.column_mapping.amount.is_some());
    assert!(res.column_mapping.description.is_some());
    assert!(res.column_mapping.counterparty.is_some());
    assert!(res.detected_columns.contains(&"txn_id".to_owned()));
    // 1 balance preamble error row + 6 transaction rows = 7; multiline disclaimer footer trimmed!
    assert_eq!(res.rows.len(), 7);
    assert!(!res.rows[0].errors.is_empty());
    assert_eq!(res.rows[1].date, Some(d(2025, 1, 9)));
    assert_eq!(res.rows[1].txn_id.as_deref(), Some("4241974967460862829"));
    assert_eq!(res.rows[1].amount_cents, Some(Cents(-389_500)));
    assert_eq!(res.rows[2].description.as_deref(), Some("Patel Cafe \"Lunch\""));
    assert_eq!(res.rows[2].amount_cents, Some(Cents(-500)));
    assert_eq!(
        res.rows[5].description.as_deref(),
        Some("Sam Rivera \"6 hours - studio\"")
    );
    assert_eq!(res.rows[5].amount_cents, Some(Cents(-15_000)));
    assert_eq!(res.rows[6].description.as_deref(), Some("Jordan Reed \"March\""));
    assert_eq!(res.rows[6].amount_cents, Some(Cents(389_500)));
    assert!(res.warnings.is_empty());
}

#[test]
fn fixture_13_chase_business_details_vs_description_and_ach_check_cleanup() {
    let csv = "Details,Posting Date,Description,Amount,Type,Balance,Check or Slip #\n\
               DEBIT,03/27/2025,\"ORIG CO NAME:ACME UTILITY DESC DATE:250327 CO ENTRY DESCR:UTILITY\",-401.92,ACH_DEBIT,65151.71,,\n\
               CREDIT,03/06/2025,\"ORIG CO NAME:PAYROLL CO 02389283 DESC DATE:250306 CO ENTRY DESCR:DEPOSIT\",4741.00,ACH_CREDIT,66558.56,,\n\
               CHECK,03/05/2025,\"CHECK   5729  \",-280.00,CHECK_PAID,61817.56,5729,\n";
    let res = parse_bank_csv(csv).unwrap();
    assert_eq!(res.rows.len(), 3);
    assert_eq!(res.rows[0].description.as_deref(), Some("ACME UTILITY"));
    assert!(!res.rows[0].description.as_deref().unwrap().contains("ORIG ID"));
    assert_eq!(res.rows[1].description.as_deref(), Some("PAYROLL CO 02389283"));
    assert_eq!(res.rows[2].description.as_deref(), Some("CHECK 5729"));
    assert_eq!(res.rows[0].amount_cents, Some(Cents(-40_192)));
    assert_eq!(res.rows[1].amount_cents, Some(Cents(474_100)));
    assert_eq!(res.rows[0].balance_cents, Some(Cents(6_515_171)));
    // Raw uncleaned description is preserved in mapped_values for fingerprinting.
    assert!(
        res.rows[0]
            .mapped_values
            .get("description")
            .unwrap()
            .starts_with("ORIG CO NAME:ACME UTILITY")
    );
}

// ── Counterparty direction cases (ported from bank_csv_parser_counterparty_spec.rb) ──

#[test]
fn counterparty_direction_inflow_vs_outflow_and_raw_payload_stability() {
    let p2p = "Account Statement - (@exampleacct) ,,,,,,,,\n\
               Account Activity,,,,,,,,\n\
               ,ID,Datetime,Type,Status,Note,From,To,Amount (total)\n\
               ,1001,2026-05-12T18:28:39,Payment,Complete,June Rent,Jordan Reed,Alex Taylor,\"+ $1,395.00\"\n\
               ,1002,2026-05-16T18:11:33,Payment,Complete,Fuel,Alex Taylor,Casey Morgan,- $120.00\n\
               ,1003,2026-05-02T14:28:55,Standard Transfer,Issued,,,,\"- $4,500.00\"\n";

    let res = parse_bank_csv(p2p).unwrap();
    let rows: Vec<_> = res.rows.into_iter().filter(|r| r.date.is_some()).collect();

    let inbound = rows.iter().find(|r| r.amount_cents == Some(Cents(139_500))).unwrap();
    assert_eq!(inbound.description.as_deref(), Some("Jordan Reed \"June Rent\""));

    let outbound = rows.iter().find(|r| r.amount_cents == Some(Cents(-12_000))).unwrap();
    assert_eq!(outbound.description.as_deref(), Some("Casey Morgan \"Fuel\""));

    let transfer = rows.iter().find(|r| r.amount_cents == Some(Cents(-450_000))).unwrap();
    assert_eq!(transfer.description, None);

    // Directional columns must NOT leak into mapped_values (preserves row-hash fingerprints).
    assert!(!inbound.mapped_values.contains_key("counterparty_to"));
    assert!(!inbound.mapped_values.contains_key("counterparty_from"));
    // `counterparty` maps to `to` column just like Rails line 209.
    assert_eq!(
        inbound.mapped_values.get("counterparty").map(String::as_str),
        Some("Alex Taylor")
    );
}

#[test]
fn single_counterparty_column_used_for_both_directions() {
    let csv = "Date,Description,Merchant,Amount\n\
               2026-05-12,Coffee,Roaster Co,-8.50\n\
               2026-05-13,Refund,Roaster Co,8.50\n";
    let res = parse_bank_csv(csv).unwrap();
    let descs: Vec<_> = res.rows.iter().map(|r| r.description.as_deref()).collect();
    assert_eq!(
        descs,
        vec![Some("Roaster Co \"Coffee\""), Some("Roaster Co \"Refund\"")]
    );
}

#[test]
fn column_preference_name_beats_memo_and_pipe_delimiter() {
    let psv = "Date|Memo|Name|Amount\n\
               2026-04-01|REF-9912|Corner Bakery|-12.75\n";
    let res = parse_bank_csv(psv).unwrap();
    assert_eq!(res.delimiter, BankCsvDelimiter::Pipe);
    assert_eq!(res.rows[0].description.as_deref(), Some("Corner Bakery"));
}

#[test]
fn bank_description_cleanup_wire_transfer_and_internal_transfer() {
    assert_eq!(
        clean_bank_description(
            "ONLINE DOMESTIC WIRE TRANSFER VIA: FIRST BANK/021000021 A/C: WIDGET SUPPLY LLC PORTLAND OR REF: INV 102 IMAD: 20260115MMQFMP"
        ),
        Some("WIDGET SUPPLY LLC PORTLAND OR".to_owned())
    );
    assert_eq!(
        clean_bank_description("ONLINE INTERNATIONAL WIRE TRANSFER VIA: BANK TRN: 998877"),
        Some("ONLINE INTERNATIONAL WIRE TRANSFER VIA: BANK".to_owned())
    );
    assert_eq!(
        clean_bank_description("Online Transfer to CHK ...7153 transaction#: 123456 01/21"),
        Some("Online Transfer to CHK ...7153".to_owned())
    );
    assert_eq!(
        clean_bank_description("ORIG CO NAME:ACME CORP  ORIG ID:123456 DESC DATE:260115"),
        Some("ACME CORP".to_owned())
    );
}

#[test]
fn amount_with_more_than_two_decimals_is_a_row_error() {
    let csv = "Date,Description,Amount\n\
               2026-01-15,Fractional,-12.345\n";
    let res = parse_bank_csv(csv).unwrap();
    assert_eq!(res.rows[0].amount_cents, None);
    assert!(
        res.rows[0]
            .errors
            .iter()
            .any(|e| e.contains("more than 2 decimal places"))
    );
}

#[test]
fn us_dates_parsed_first_and_invalid_us_date_errors() {
    assert_eq!(parse_bank_date("03/27/2025"), Some(d(2025, 3, 27)));
    assert_eq!(parse_bank_date("3-5-2025"), Some(d(2025, 3, 5)));
    assert_eq!(parse_bank_date("2025-01-09T19:27:02"), Some(d(2025, 1, 9)));
    assert_eq!(parse_bank_date("13/01/2025"), None); // US MM/DD/YYYY first; month 13 is invalid
    assert_eq!(parse_bank_date("Jan 15, 2026"), Some(d(2026, 1, 15)));
}

// ── Byte-identical SHA-256 fingerprint vectors (cross-checked against Ruby) ──

#[test]
fn fingerprints_are_byte_identical_to_rails_reference_vectors() {
    let base = compute_base_fingerprint(d(2026, 1, 15), Cents(-500), Some("  Morning   Coffee "));
    assert_eq!(base, "c05380e1ac0a2e3c6c7beb1c8405fa3af0cb02f879ab07bdc6602dd3b92758fe");

    let mut mapped = BTreeMap::new();
    mapped.insert("description".to_owned(), "Morning Coffee".to_owned());
    mapped.insert("amount".to_owned(), "-5.00".to_owned());
    mapped.insert("date".to_owned(), "2026-01-15".to_owned());

    let row_txn = ParsedBankRow {
        row_number: 2,
        date: Some(d(2026, 1, 15)),
        description: Some("Morning Coffee".to_owned()),
        amount_cents: Some(Cents(-500)),
        txn_id: Some("REF-001".to_owned()),
        balance_cents: Some(Cents(100_000)),
        mapped_values: mapped.clone(),
        errors: vec![],
    };

    // Tier 1: hard (txn_id beats balance beats row_hash)
    let fp_hard = fingerprint_rows(std::slice::from_ref(&row_txn), true, true);
    assert_eq!(fp_hard.rows[0].dedupe_kind, Some(DedupeKind::Hard));
    assert_eq!(
        fp_hard.rows[0].fingerprint.as_deref(),
        Some("90ec58bb7ae3c37123b871f4da14148c74d7ecfe6008207de016296be3243fc7")
    );

    // Tier 2: soft (balance)
    let mut row_bal = row_txn.clone();
    row_bal.txn_id = None;
    let fp_bal = fingerprint_rows(std::slice::from_ref(&row_bal), false, true);
    assert_eq!(fp_bal.rows[0].dedupe_kind, Some(DedupeKind::Soft));
    assert_eq!(
        fp_bal.rows[0].fingerprint.as_deref(),
        Some("4a8899dcff94d785db4d0fc1fbb8af26c1ff790197238d5bf64f98a297904905")
    );

    // Tier 2 with zero balance (0 is truthy in Ruby!)
    let mut row_bal_zero = row_bal.clone();
    row_bal_zero.balance_cents = Some(Cents(0));
    let fp_bal_zero = fingerprint_rows(&[row_bal_zero], false, true);
    assert_eq!(
        fp_bal_zero.rows[0].fingerprint.as_deref(),
        Some("93e8db5373f4331d31371754bc10c3aa21f0c179ec51c87596ccc9d48c4e6dca")
    );

    // Tier 3: soft (row_hash of sorted mapped_values JSON)
    let mut row_plain = row_bal;
    row_plain.balance_cents = None;
    let fp_row = fingerprint_rows(std::slice::from_ref(&row_plain), false, false);
    assert_eq!(fp_row.rows[0].dedupe_kind, Some(DedupeKind::Soft));
    assert_eq!(
        fp_row.rows[0].fingerprint.as_deref(),
        Some("aa0a6efdabb69a0a6d4da01eb20634eb3c9a0d45c69fa0ac951b477f53b07ec7")
    );

    // Intra-batch collision repeats get |seq:0, |seq:1, |seq:2
    let three = vec![row_plain.clone(), row_plain.clone(), row_plain];
    let fp_repeats = fingerprint_rows(&three, false, false);
    assert_eq!(
        fp_repeats.rows[0].fingerprint.as_deref(),
        Some("9ef1d7c0812d368b848dfba840d8f94b6b760aa093c43876bfb4b230553b9c37")
    );
    assert_eq!(
        fp_repeats.rows[1].fingerprint.as_deref(),
        Some("22f8d7af0a89c690c70128eb1ad1fd2f4458d5b459698ff14f7f1f26d7febb5e")
    );
    assert_eq!(
        fp_repeats.rows[2].fingerprint.as_deref(),
        Some("aa2292e14a20cc8f74e7dfabb722244e8e91bb44edc7c37e81218cba409b85bc")
    );
    assert!(fp_repeats.warnings[0].contains("3 rows have identical"));

    // Confirm digest for [2, 0, 1] matches sorted "0,1,2"
    assert_eq!(
        compute_confirm_digest(&[2, 0, 1]),
        "c0be322c1ad6af50f418b96232d98fe25a36d5d0a557291833f8248f2084b8ef"
    );

    // Special chars (quotes, slash, UTF-8) in mapped_values JSON match Ruby JSON.generate
    let mut mv6 = BTreeMap::new();
    mv6.insert("date".to_owned(), "03/27/2025".to_owned());
    mv6.insert("description".to_owned(), "Cafe \"Lumière\" / Bakery".to_owned());
    mv6.insert("amount".to_owned(), "-12.50".to_owned());
    let row6 = ParsedBankRow {
        row_number: 2,
        date: Some(d(2025, 3, 27)),
        description: Some("Cafe \"Lumière\" / Bakery".to_owned()),
        amount_cents: Some(Cents(-1250)),
        txn_id: None,
        balance_cents: None,
        mapped_values: mv6,
        errors: vec![],
    };
    let fp6 = fingerprint_rows(&[row6], false, false);
    assert_eq!(
        fp6.rows[0].fingerprint.as_deref(),
        Some("62c3273a0af3726df984ae74ffa530b1fb1aece5639d1d0998c7e1e17f23ed7b")
    );
}

#[test]
fn cross_source_is_warning_and_selected_by_default() {
    let csv = "Date,Description,Amount\n\
               2026-01-15,Coffee A,-5.00\n\
               2026-01-15,Coffee B,-5.00\n\
               2026-01-16,Rent,-1500.00\n";
    let parsed = parse_bank_csv(csv).unwrap();
    let fps = fingerprint_rows(&parsed.rows, false, false);

    // Coffee A is an exact fingerprint duplicate; Coffee B shares (date, amount) only -> cross_source!
    let mut existing_fps = HashSet::new();
    existing_fps.insert(fps.rows[0].fingerprint.clone().unwrap());
    let mut existing_da = HashSet::new();
    existing_da.insert((d(2026, 1, 15), Cents(-500)));

    let classified = classify_preview_rows(&fps.rows, &existing_fps, &existing_da);
    assert_eq!(classified.duplicate_count, 1);
    assert_eq!(classified.cross_source_count, 1);
    assert_eq!(classified.new_count, 1);
    assert_eq!(classified.error_count, 0);

    assert_eq!(classified.rows[0].status, PreviewRowStatus::Duplicate);
    assert!(!classified.rows[0].selected_by_default);

    assert_eq!(classified.rows[1].status, PreviewRowStatus::CrossSource);
    assert_eq!(classified.rows[1].dedupe_kind, Some(DedupeKind::CrossSource));
    assert!(classified.rows[1].selected_by_default);
    assert!(classified.rows[1].warning.is_some());

    assert_eq!(classified.rows[2].status, PreviewRowStatus::New);
    assert!(classified.rows[2].selected_by_default);
}

#[test]
fn normalized_artifact_contains_sorted_rows_and_tier() {
    let csv = "Date,Description,Amount,Reference_Number\n\
               2026-01-15,First,-10.00,TXN-1\n\
               2026-01-16,Second,-20.00,TXN-2\n";
    let parsed = parse_bank_csv(csv).unwrap();
    let fps = fingerprint_rows(&parsed.rows, true, false);
    let selected = vec![&fps.rows[1], &fps.rows[0]];
    let feed_id = Uuid::now_v7();
    let at = Utc.with_ymd_and_hms(2026, 1, 20, 12, 0, 0).unwrap();
    let (json_str, sha) = build_normalized_artifact(&selected, &json!({"date": 0}), feed_id, at);
    assert_eq!(sha.len(), 64);
    let parsed_json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(parsed_json["fingerprint_tier"], "txn_id");
    assert_eq!(parsed_json["rows"][0]["row_number"], 2);
    assert_eq!(parsed_json["rows"][1]["row_number"], 3);
}

// ── Property tests ───────────────────────────────────────────────────────────

proptest! {
    #[test]
    fn confirm_digest_is_order_independent_and_64_hex(mut indices in prop::collection::vec(0usize..1000, 1..25)) {
        let d1 = compute_confirm_digest(&indices);
        indices.reverse();
        let d2 = compute_confirm_digest(&indices);
        prop_assert_eq!(&d1, &d2);
        prop_assert_eq!(d1.len(), 64);
        prop_assert!(d1.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn identical_rows_always_receive_distinct_fingerprints(count in 2usize..12, cents in -1_000_000i64..1_000_000) {
        let mut mv = BTreeMap::new();
        mv.insert("date".to_owned(), "2026-01-15".to_owned());
        mv.insert("description".to_owned(), "Repeat Txn".to_owned());
        mv.insert("amount".to_owned(), format!("{:.2}", cents as f64 / 100.0));
        let rows: Vec<ParsedBankRow> = (0..count)
            .map(|i| ParsedBankRow {
                row_number: i + 2,
                date: Some(d(2026, 1, 15)),
                description: Some("Repeat Txn".to_owned()),
                amount_cents: Some(Cents(cents)),
                txn_id: None,
                balance_cents: None,
                mapped_values: mv.clone(),
                errors: vec![],
            })
            .collect();
        let res = fingerprint_rows(&rows, false, false);
        let unique: HashSet<_> = res.rows.iter().filter_map(|r| r.fingerprint.as_ref()).collect();
        prop_assert_eq!(unique.len(), count);
    }
}

// Ruby `strip` and `gsub(/\s+/, " ")` only touch ASCII whitespace, so a
// non-breaking space in a bank description survives into the fingerprint.
// Vector computed with Ruby: `"\u00A0Cafe\u00A0 \t Shop\u00A0 ".strip.gsub(/\s+/, " ").downcase`.
#[test]
fn base_fingerprint_keeps_non_breaking_spaces_like_ruby() {
    let fp = compute_base_fingerprint(d(2026, 1, 15), Cents(-500), Some("\u{a0}Cafe\u{a0} \t Shop\u{a0} "));
    assert_eq!(fp, "c22a28d34a85fe639255bcbf865926f5a91649d3cef1b341b5e5d6a157001517");
}

// A multi-byte character where the "Online Transfer" prefix check cuts the
// string used to panic on a byte-boundary slice.
#[test]
fn clean_description_does_not_panic_on_multibyte_prefix() {
    assert_eq!(
        clean_bank_description("Online Transfé x").as_deref(),
        Some("Online Transfé x")
    );
    assert_eq!(clean_bank_description("Café Corner").as_deref(), Some("Café Corner"));
}

// Ruby `present?` treats NBSP as blank, so an ACH name of only NBSP falls
// through to the generic clean-up, as in Rails.
#[test]
fn ach_name_of_only_nbsp_is_blank_like_rails() {
    assert_eq!(
        clean_bank_description("ORIG CO NAME:\u{a0} TRN:").as_deref(),
        Some("ORIG CO NAME:\u{a0} TRN:")
    );
}
