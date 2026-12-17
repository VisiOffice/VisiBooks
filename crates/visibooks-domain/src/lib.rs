//! VisiBooks domain: pure rules with no I/O and no clock. Everything here is
//! deterministic and tested without a database.

pub mod account;
pub mod attachment;
pub mod automation;
pub mod bank_transaction;
pub mod cash_flow;
pub mod categorization;
pub mod chart;
pub mod close_readiness;
pub mod closing_entry;
pub mod commands;
pub mod connection;
pub mod contact;
pub mod csv_import;
pub mod existing_entry_match;
pub mod feed_csv;
pub mod fixed_asset;
pub mod general_ledger;
pub mod invariants;
pub mod inventory;
pub mod invoice;
pub mod ledger;
pub mod ledger_export;
pub mod lineage;
pub mod loan;
pub mod loan_payment;
pub mod merchant_mapping;
pub mod money;
pub mod mutation_policy;
pub mod opening_balance;
pub mod period;
pub mod permissions;
pub mod profit_loss;
pub mod proposal;
pub mod reconciliation;
pub mod recurring;
pub mod rule;
pub mod search;
pub mod segment;
pub mod service;
pub mod settings;
pub mod tax_rate;
pub mod transfer;
pub mod verb_map;

pub use money::Cents;
