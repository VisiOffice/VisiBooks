//! Pure bank-transaction categorization rules: single-account and split-line
//! journal entry construction, AR/AP control-account refusal, memo resolution,
//! and batch-size invariants.
//!
//! No I/O, no clock, and no database.

use thiserror::Error;
use uuid::Uuid;

use crate::Cents;
use crate::account::AccountSubType;
use crate::bank_transaction::{MAX_MEMO_CHARS, TransactionStatus};
use crate::ledger::Side;
use crate::segment::LineSegmentAssignment;

/// Minimum number of counter lines required for split categorization.
pub const MIN_SPLIT_LINES: usize = 2;

/// Maximum number of items accepted in a single agent `categorization` proposal.
pub const MAX_PROPOSAL_BATCH: usize = 200;

/// Minimal account facts required to validate categorization targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CategorizationAccount {
    pub id: Uuid,
    pub active: bool,
    pub sub_type: Option<AccountSubType>,
}

/// Minimal imported bank-transaction facts required to build journal lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BankRowInput<'a> {
    pub status: TransactionStatus,
    pub amount: Cents,
    pub feed_gl_account: Option<CategorizationAccount>,
    pub description: Option<&'a str>,
}

/// One line in a split categorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitLineSpec<'a> {
    pub account: CategorizationAccount,
    /// Signed amount in cents. Positive posts to the opposite side of the bank
    /// line; negative flips to the same side as the bank line (e.g. a returned
    /// payment or fee waiver inside a deposit batch).
    pub amount: Cents,
    pub memo: Option<&'a str>,
    pub segments: Vec<LineSegmentAssignment>,
}

/// Single-account or split categorization target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CategorizationSpec<'a> {
    Single {
        account: CategorizationAccount,
        segments: Vec<LineSegmentAssignment>,
    },
    Splits {
        lines: Vec<SplitLineSpec<'a>>,
        /// Entry-level segments inherited by split lines that do not specify
        /// their own segments.
        default_segments: Vec<LineSegmentAssignment>,
    },
}

/// One constructed journal line ready for ledger validation and persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltLine {
    pub position: i32,
    pub account_id: Uuid,
    pub side: Side,
    pub amount: Cents,
    pub memo: Option<String>,
    pub segments: Vec<LineSegmentAssignment>,
}

/// Balanced journal-entry lines and resolved memo produced from a bank row and
/// a categorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltCategorization {
    pub memo: Option<String>,
    pub lines: Vec<BuiltLine>,
    pub total_debits: Cents,
    pub total_credits: Cents,
}

/// Domain refusal errors for bank-transaction categorization.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CategorizationError {
    #[error("transaction is not pending (current status: {0})")]
    NotPending(TransactionStatus),
    #[error("feed account has no GL account mapped")]
    FeedAccountUnmapped,
    #[error("feed GL account is inactive and cannot receive postings")]
    FeedAccountInactive,
    #[error("cannot categorize a zero-amount transaction")]
    ZeroAmount,
    #[error("transaction or split amount overflows supported range")]
    AmountOverflow,
    #[error("category account is inactive and cannot receive postings")]
    AccountInactive,
    #[error("category account cannot be the same as the feed account's GL account")]
    SameAsFeedAccount,
    #[error("cannot categorize directly to {sub_type} control account; use invoice or bill payment matching instead")]
    ControlAccountNotAllowed { sub_type: AccountSubType },
    #[error("split categorization requires at least {MIN_SPLIT_LINES} lines (got {count})")]
    InsufficientSplits { count: usize },
    #[error("split line {line} amount cannot be zero")]
    ZeroSplitAmount { line: usize },
    #[error("split amounts sum ({actual}) must equal transaction amount ({expected})")]
    SplitTotalMismatch { actual: i128, expected: i128 },
    #[error("memo exceeds maximum length of {MAX_MEMO_CHARS} characters")]
    MemoTooLong,
}

impl CategorizationError {
    /// Stable error code for callers.
    pub const fn code(&self) -> &'static str {
        match self {
            CategorizationError::NotPending(_) => "transaction_not_pending",
            CategorizationError::FeedAccountUnmapped => "feed_account_unmapped",
            CategorizationError::FeedAccountInactive => "account_inactive",
            CategorizationError::ZeroAmount => "zero_amount_transaction",
            CategorizationError::AmountOverflow => "amount_overflow",
            CategorizationError::AccountInactive => "account_inactive",
            CategorizationError::SameAsFeedAccount => "same_as_feed_account",
            CategorizationError::ControlAccountNotAllowed { .. } => "control_account_not_allowed",
            CategorizationError::InsufficientSplits { .. } => "insufficient_splits",
            CategorizationError::ZeroSplitAmount { .. } => "zero_split_amount",
            CategorizationError::SplitTotalMismatch { .. } => "split_total_mismatch",
            CategorizationError::MemoTooLong => "invalid_memo",
        }
    }
}

/// True when `sub_type` is an Accounts Receivable or Accounts Payable control
/// account. Direct bank categorization to AR/AP is refused because it moves
/// the control account without any invoice/bill payment application.
pub const fn is_ar_or_ap_sub_type(sub_type: Option<AccountSubType>) -> bool {
    matches!(
        sub_type,
        Some(AccountSubType::AccountsReceivable | AccountSubType::AccountsPayable)
    )
}

/// Policy governing whether AR/AP control accounts may appear as categorization
/// targets.
///
/// Direct bank categorization (`bank_transaction.categorize`, rules, proposals,
/// bulk categorize) ALWAYS uses [`ControlAccountPolicy::Refused`] so control
/// accounts never move without subledger payment applications.
/// [`ControlAccountPolicy::AllowAccountsReceivable`] is reserved strictly for
/// invoice-payment and payment-return matchers (`bank_transaction.apply_invoice_payment`,
/// `bank_transaction.apply_payment_return`) that record payment applications in
/// the same transaction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ControlAccountPolicy {
    #[default]
    Refused,
    AllowAccountsReceivable,
}

/// Validates a target category account against activity, self-posting, and
/// AR/AP control-account rules.
pub fn validate_target_account(
    account: CategorizationAccount,
    feed_gl_account_id: Uuid,
) -> Result<(), CategorizationError> {
    validate_target_account_with_policy(account, feed_gl_account_id, ControlAccountPolicy::Refused)
}

/// Validates a target category account under an explicit [`ControlAccountPolicy`].
pub fn validate_target_account_with_policy(
    account: CategorizationAccount,
    feed_gl_account_id: Uuid,
    policy: ControlAccountPolicy,
) -> Result<(), CategorizationError> {
    if !account.active {
        return Err(CategorizationError::AccountInactive);
    }
    if account.id == feed_gl_account_id {
        return Err(CategorizationError::SameAsFeedAccount);
    }
    if let Some(sub_type) = account.sub_type {
        let refused = match policy {
            ControlAccountPolicy::Refused => is_ar_or_ap_sub_type(Some(sub_type)),
            ControlAccountPolicy::AllowAccountsReceivable => sub_type == AccountSubType::AccountsPayable,
        };
        if refused {
            return Err(CategorizationError::ControlAccountNotAllowed { sub_type });
        }
    }
    Ok(())
}

/// Resolves the journal entry memo: explicit trimmed memo wins when non-empty;
/// otherwise falls back to the trimmed bank row description.
pub fn resolve_entry_memo(
    explicit_memo: Option<&str>,
    description: Option<&str>,
) -> Result<Option<String>, CategorizationError> {
    if let Some(raw) = explicit_memo {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if trimmed.chars().count() > MAX_MEMO_CHARS {
                return Err(CategorizationError::MemoTooLong);
            }
            return Ok(Some(trimmed.to_owned()));
        }
    }
    Ok(description.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
}

fn normalize_split_memo(raw: Option<&str>) -> Result<Option<String>, CategorizationError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_MEMO_CHARS {
        return Err(CategorizationError::MemoTooLong);
    }
    Ok(Some(trimmed.to_owned()))
}

/// Validates a pending imported bank transaction and categorization target,
/// returning the balanced journal lines with the bank/card GL line first
/// (`position = 1`, debit for money in / credit for money out).
pub fn build_categorization(
    row: &BankRowInput<'_>,
    spec: &CategorizationSpec<'_>,
    explicit_memo: Option<&str>,
) -> Result<BuiltCategorization, CategorizationError> {
    build_categorization_with_policy(row, spec, explicit_memo, ControlAccountPolicy::Refused)
}

/// Same as [`build_categorization`] with an explicit [`ControlAccountPolicy`].
pub fn build_categorization_with_policy(
    row: &BankRowInput<'_>,
    spec: &CategorizationSpec<'_>,
    explicit_memo: Option<&str>,
    policy: ControlAccountPolicy,
) -> Result<BuiltCategorization, CategorizationError> {
    if row.status != TransactionStatus::Pending {
        return Err(CategorizationError::NotPending(row.status));
    }

    let feed_gl = row.feed_gl_account.ok_or(CategorizationError::FeedAccountUnmapped)?;
    if !feed_gl.active {
        return Err(CategorizationError::FeedAccountInactive);
    }

    if row.amount == Cents::ZERO {
        return Err(CategorizationError::ZeroAmount);
    }
    let abs_amount = row.amount.0.checked_abs().ok_or(CategorizationError::AmountOverflow)?;
    let bank_side = if row.amount.0 > 0 { Side::Debit } else { Side::Credit };
    let memo = resolve_entry_memo(explicit_memo, row.description)?;

    let mut lines = Vec::new();
    lines.push(BuiltLine {
        position: 1,
        account_id: feed_gl.id,
        side: bank_side,
        amount: Cents(abs_amount),
        memo: None,
        segments: Vec::new(),
    });

    match spec {
        CategorizationSpec::Single { account, segments } => {
            validate_target_account_with_policy(*account, feed_gl.id, policy)?;
            lines.push(BuiltLine {
                position: 2,
                account_id: account.id,
                side: bank_side.flip(),
                amount: Cents(abs_amount),
                memo: None,
                segments: segments.clone(),
            });
        }
        CategorizationSpec::Splits {
            lines: splits,
            default_segments,
        } => {
            if splits.len() < MIN_SPLIT_LINES {
                return Err(CategorizationError::InsufficientSplits { count: splits.len() });
            }

            let mut signed_sum: i128 = 0;
            for (idx, split) in splits.iter().enumerate() {
                validate_target_account_with_policy(split.account, feed_gl.id, policy)?;
                if split.amount == Cents::ZERO {
                    return Err(CategorizationError::ZeroSplitAmount { line: idx + 1 });
                }
                let split_abs = split
                    .amount
                    .0
                    .checked_abs()
                    .ok_or(CategorizationError::AmountOverflow)?;
                signed_sum = signed_sum
                    .checked_add(i128::from(split.amount.0))
                    .ok_or(CategorizationError::AmountOverflow)?;

                // Each split line is on the opposite side of the bank line; a
                // negative split amount flips to the same side as the bank line.
                let split_side = if split.amount.0 > 0 {
                    bank_side.flip()
                } else {
                    bank_side
                };
                let split_memo = normalize_split_memo(split.memo)?;
                let split_segments = if split.segments.is_empty() {
                    default_segments.clone()
                } else {
                    split.segments.clone()
                };
                let position = i32::try_from(idx + 2).map_err(|_| CategorizationError::AmountOverflow)?;

                lines.push(BuiltLine {
                    position,
                    account_id: split.account.id,
                    side: split_side,
                    amount: Cents(split_abs),
                    memo: split_memo,
                    segments: split_segments,
                });
            }

            let expected = i128::from(abs_amount);
            if signed_sum != expected {
                return Err(CategorizationError::SplitTotalMismatch {
                    actual: signed_sum,
                    expected,
                });
            }
        }
    }

    let mut total_debits: i64 = 0;
    let mut total_credits: i64 = 0;
    for line in &lines {
        match line.side {
            Side::Debit => {
                total_debits = total_debits
                    .checked_add(line.amount.0)
                    .ok_or(CategorizationError::AmountOverflow)?;
            }
            Side::Credit => {
                total_credits = total_credits
                    .checked_add(line.amount.0)
                    .ok_or(CategorizationError::AmountOverflow)?;
            }
        }
    }
    debug_assert_eq!(total_debits, total_credits);

    Ok(BuiltCategorization {
        memo,
        lines,
        total_debits: Cents(total_debits),
        total_credits: Cents(total_credits),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn acct(sub_type: Option<AccountSubType>) -> CategorizationAccount {
        CategorizationAccount {
            id: Uuid::now_v7(),
            active: true,
            sub_type,
        }
    }

    fn pending_row<'a>(amount: i64, bank: CategorizationAccount, description: Option<&'a str>) -> BankRowInput<'a> {
        BankRowInput {
            status: TransactionStatus::Pending,
            amount: Cents(amount),
            feed_gl_account: Some(bank),
            description,
        }
    }

    #[test]
    fn single_outflow_credits_bank_and_debits_category() {
        let bank = acct(Some(AccountSubType::Bank));
        let expense = acct(Some(AccountSubType::OtherExpense));
        let seg = LineSegmentAssignment {
            segment_type_id: Uuid::now_v7(),
            segment_id: Uuid::now_v7(),
        };

        let built = build_categorization(
            &pending_row(-5_000, bank, Some("Office supplies")),
            &CategorizationSpec::Single {
                account: expense,
                segments: vec![seg],
            },
            None,
        )
        .unwrap();

        assert_eq!(built.memo.as_deref(), Some("Office supplies"));
        assert_eq!(built.total_debits, Cents(5_000));
        assert_eq!(built.total_credits, Cents(5_000));
        assert_eq!(built.lines.len(), 2);

        assert_eq!(built.lines[0].position, 1);
        assert_eq!(built.lines[0].account_id, bank.id);
        assert_eq!(built.lines[0].side, Side::Credit);
        assert_eq!(built.lines[0].amount, Cents(5_000));
        assert!(built.lines[0].segments.is_empty());

        assert_eq!(built.lines[1].position, 2);
        assert_eq!(built.lines[1].account_id, expense.id);
        assert_eq!(built.lines[1].side, Side::Debit);
        assert_eq!(built.lines[1].amount, Cents(5_000));
        assert_eq!(built.lines[1].segments, vec![seg]);
    }

    #[test]
    fn single_inflow_debits_bank_and_credits_category_with_custom_memo() {
        let bank = acct(Some(AccountSubType::Bank));
        let revenue = acct(Some(AccountSubType::Income));

        let built = build_categorization(
            &pending_row(10_000, bank, Some("RAW DESC")),
            &CategorizationSpec::Single {
                account: revenue,
                segments: Vec::new(),
            },
            Some("  Custom memo  "),
        )
        .unwrap();

        assert_eq!(built.memo.as_deref(), Some("Custom memo"));
        assert_eq!(built.lines[0].account_id, bank.id);
        assert_eq!(built.lines[0].side, Side::Debit);
        assert_eq!(built.lines[0].amount, Cents(10_000));
        assert_eq!(built.lines[1].account_id, revenue.id);
        assert_eq!(built.lines[1].side, Side::Credit);
        assert_eq!(built.lines[1].amount, Cents(10_000));
    }

    #[test]
    fn splits_with_negative_line_flips_side_and_balances() {
        let bank = acct(Some(AccountSubType::Bank));
        let revenue = acct(Some(AccountSubType::Income));
        let fee = acct(Some(AccountSubType::OtherExpense));
        let default_seg = LineSegmentAssignment {
            segment_type_id: Uuid::now_v7(),
            segment_id: Uuid::now_v7(),
        };
        let override_seg = LineSegmentAssignment {
            segment_type_id: default_seg.segment_type_id,
            segment_id: Uuid::now_v7(),
        };

        // Inflow $100.00 = $120.00 customer revenue - $20.00 fee/return.
        let built = build_categorization(
            &pending_row(10_000, bank, Some("Deposit batch")),
            &CategorizationSpec::Splits {
                lines: vec![
                    SplitLineSpec {
                        account: revenue,
                        amount: Cents(12_000),
                        memo: Some("Gross sales"),
                        segments: vec![override_seg],
                    },
                    SplitLineSpec {
                        account: fee,
                        amount: Cents(-2_000),
                        memo: Some("Processing fee"),
                        segments: Vec::new(),
                    },
                ],
                default_segments: vec![default_seg],
            },
            None,
        )
        .unwrap();

        assert_eq!(built.total_debits, Cents(12_000));
        assert_eq!(built.total_credits, Cents(12_000));
        assert_eq!(built.lines.len(), 3);

        // Line 1: Debit bank $100.
        assert_eq!(built.lines[0].position, 1);
        assert_eq!(built.lines[0].side, Side::Debit);
        assert_eq!(built.lines[0].amount, Cents(10_000));

        // Line 2: Credit revenue $120 (opposite of bank).
        assert_eq!(built.lines[1].position, 2);
        assert_eq!(built.lines[1].side, Side::Credit);
        assert_eq!(built.lines[1].amount, Cents(12_000));
        assert_eq!(built.lines[1].memo.as_deref(), Some("Gross sales"));
        assert_eq!(built.lines[1].segments, vec![override_seg]);

        // Line 3: Debit fee $20 (negative split flipped to same side as bank).
        assert_eq!(built.lines[2].position, 3);
        assert_eq!(built.lines[2].side, Side::Debit);
        assert_eq!(built.lines[2].amount, Cents(2_000));
        assert_eq!(built.lines[2].memo.as_deref(), Some("Processing fee"));
        assert_eq!(built.lines[2].segments, vec![default_seg]);
    }

    #[test]
    fn refuses_validation_failures_with_stable_codes() {
        let bank = acct(Some(AccountSubType::Bank));
        let expense = acct(Some(AccountSubType::OtherExpense));
        let expense2 = acct(Some(AccountSubType::Software));
        let inactive = CategorizationAccount {
            active: false,
            ..expense
        };
        let ar = acct(Some(AccountSubType::AccountsReceivable));
        let ap = acct(Some(AccountSubType::AccountsPayable));

        // Non-pending row.
        for status in [
            TransactionStatus::Categorized,
            TransactionStatus::Matched,
            TransactionStatus::Ignored,
            TransactionStatus::Resolved,
        ] {
            let row = BankRowInput {
                status,
                amount: Cents(-5_000),
                feed_gl_account: Some(bank),
                description: None,
            };
            let err = build_categorization(
                &row,
                &CategorizationSpec::Single {
                    account: expense,
                    segments: Vec::new(),
                },
                None,
            )
            .unwrap_err();
            assert_eq!(err.code(), "transaction_not_pending");
        }

        // Unmapped feed account.
        let unmapped = BankRowInput {
            status: TransactionStatus::Pending,
            amount: Cents(-5_000),
            feed_gl_account: None,
            description: None,
        };
        assert_eq!(
            build_categorization(
                &unmapped,
                &CategorizationSpec::Single {
                    account: expense,
                    segments: Vec::new(),
                },
                None,
            )
            .unwrap_err()
            .code(),
            "feed_account_unmapped"
        );

        // Zero-amount row.
        assert_eq!(
            build_categorization(
                &pending_row(0, bank, None),
                &CategorizationSpec::Single {
                    account: expense,
                    segments: Vec::new(),
                },
                None,
            )
            .unwrap_err()
            .code(),
            "zero_amount_transaction"
        );

        // Same as feed GL account (single and split).
        assert_eq!(
            build_categorization(
                &pending_row(-5_000, bank, None),
                &CategorizationSpec::Single {
                    account: bank,
                    segments: Vec::new(),
                },
                None,
            )
            .unwrap_err()
            .code(),
            "same_as_feed_account"
        );
        assert_eq!(
            build_categorization(
                &pending_row(-5_000, bank, None),
                &CategorizationSpec::Splits {
                    lines: vec![
                        SplitLineSpec {
                            account: expense,
                            amount: Cents(3_000),
                            memo: None,
                            segments: Vec::new(),
                        },
                        SplitLineSpec {
                            account: bank,
                            amount: Cents(2_000),
                            memo: None,
                            segments: Vec::new(),
                        },
                    ],
                    default_segments: Vec::new(),
                },
                None,
            )
            .unwrap_err()
            .code(),
            "same_as_feed_account"
        );

        // Inactive target account.
        assert_eq!(
            build_categorization(
                &pending_row(-5_000, bank, None),
                &CategorizationSpec::Single {
                    account: inactive,
                    segments: Vec::new(),
                },
                None,
            )
            .unwrap_err()
            .code(),
            "account_inactive"
        );

        // AR and AP control accounts refused in both single and split modes.
        for control in [ar, ap] {
            assert_eq!(
                build_categorization(
                    &pending_row(-5_000, bank, None),
                    &CategorizationSpec::Single {
                        account: control,
                        segments: Vec::new(),
                    },
                    None,
                )
                .unwrap_err()
                .code(),
                "control_account_not_allowed"
            );
            assert_eq!(
                build_categorization(
                    &pending_row(-5_000, bank, None),
                    &CategorizationSpec::Splits {
                        lines: vec![
                            SplitLineSpec {
                                account: expense,
                                amount: Cents(3_000),
                                memo: None,
                                segments: Vec::new(),
                            },
                            SplitLineSpec {
                                account: control,
                                amount: Cents(2_000),
                                memo: None,
                                segments: Vec::new(),
                            },
                        ],
                        default_segments: Vec::new(),
                    },
                    None,
                )
                .unwrap_err()
                .code(),
                "control_account_not_allowed"
            );
        }

        // Split requires >= 2 lines.
        assert_eq!(
            build_categorization(
                &pending_row(-5_000, bank, None),
                &CategorizationSpec::Splits {
                    lines: vec![SplitLineSpec {
                        account: expense,
                        amount: Cents(5_000),
                        memo: None,
                        segments: Vec::new(),
                    }],
                    default_segments: Vec::new(),
                },
                None,
            )
            .unwrap_err()
            .code(),
            "insufficient_splits"
        );

        // Zero split amount.
        assert_eq!(
            build_categorization(
                &pending_row(-5_000, bank, None),
                &CategorizationSpec::Splits {
                    lines: vec![
                        SplitLineSpec {
                            account: expense,
                            amount: Cents(5_000),
                            memo: None,
                            segments: Vec::new(),
                        },
                        SplitLineSpec {
                            account: expense2,
                            amount: Cents(0),
                            memo: None,
                            segments: Vec::new(),
                        },
                    ],
                    default_segments: Vec::new(),
                },
                None,
            )
            .unwrap_err()
            .code(),
            "zero_split_amount"
        );

        // Split total mismatch.
        assert_eq!(
            build_categorization(
                &pending_row(-5_000, bank, None),
                &CategorizationSpec::Splits {
                    lines: vec![
                        SplitLineSpec {
                            account: expense,
                            amount: Cents(3_000),
                            memo: None,
                            segments: Vec::new(),
                        },
                        SplitLineSpec {
                            account: expense2,
                            amount: Cents(1_500),
                            memo: None,
                            segments: Vec::new(),
                        },
                    ],
                    default_segments: Vec::new(),
                },
                None,
            )
            .unwrap_err()
            .code(),
            "split_total_mismatch"
        );
    }

    proptest! {
        #[test]
        fn single_categorization_always_balances_with_bank_line_first(
            signed_amount in -1_000_000_000i64..=1_000_000_000i64,
        ) {
            prop_assume!(signed_amount != 0);
            let bank = acct(Some(AccountSubType::Bank));
            let cat = acct(Some(AccountSubType::OtherExpense));
            let built = build_categorization(
                &pending_row(signed_amount, bank, Some("Vendor")),
                &CategorizationSpec::Single {
                    account: cat,
                    segments: Vec::new(),
                },
                None,
            )
            .unwrap();

            prop_assert_eq!(built.total_debits, built.total_credits);
            prop_assert_eq!(built.total_debits, Cents(signed_amount.abs()));
            prop_assert_eq!(built.lines.len(), 2);
            prop_assert_eq!(built.lines[0].position, 1);
            prop_assert_eq!(built.lines[0].account_id, bank.id);
            prop_assert_eq!(
                built.lines[0].side,
                if signed_amount > 0 { Side::Debit } else { Side::Credit }
            );
            prop_assert_eq!(built.lines[1].position, 2);
            prop_assert_eq!(built.lines[1].account_id, cat.id);
            prop_assert_eq!(built.lines[1].side, built.lines[0].side.flip());
        }

        #[test]
        fn split_categorization_always_balances_including_negative_splits(
            inflow in any::<bool>(),
            prefix in prop::collection::vec(-50_000_000i64..=50_000_000i64, 1..8),
            last_delta in 1i64..=50_000_000i64,
        ) {
            prop_assume!(prefix.iter().all(|&v| v != 0));
            let prefix_sum: i64 = prefix.iter().sum();
            // Pick a positive transaction magnitude and derive the final split
            // so the signed sum equals |row amount| and the final split is non-zero.
            let target_abs = prefix_sum.abs().saturating_add(last_delta);
            let final_split = target_abs - prefix_sum;
            prop_assume!(final_split != 0);

            let signed_amount = if inflow { target_abs } else { -target_abs };
            let bank = acct(Some(AccountSubType::Bank));
            let mut split_specs: Vec<SplitLineSpec<'_>> = prefix
                .into_iter()
                .chain(std::iter::once(final_split))
                .map(|amt| SplitLineSpec {
                    account: acct(Some(AccountSubType::OtherExpense)),
                    amount: Cents(amt),
                    memo: None,
                    segments: Vec::new(),
                })
                .collect();

            let built = build_categorization(
                &pending_row(signed_amount, bank, Some("Split batch")),
                &CategorizationSpec::Splits {
                    lines: split_specs.clone(),
                    default_segments: Vec::new(),
                },
                None,
            )
            .unwrap();

            prop_assert_eq!(built.total_debits, built.total_credits);
            prop_assert_eq!(built.lines.len(), split_specs.len() + 1);
            prop_assert_eq!(built.lines[0].position, 1);
            prop_assert_eq!(built.lines[0].account_id, bank.id);
            prop_assert_eq!(built.lines[0].amount, Cents(target_abs));
            prop_assert_eq!(
                built.lines[0].side,
                if inflow { Side::Debit } else { Side::Credit }
            );

            let mut debit_sum = 0i64;
            let mut credit_sum = 0i64;
            for (i, line) in built.lines.iter().enumerate() {
                prop_assert_eq!(line.position, (i as i32) + 1);
                prop_assert!(line.amount.0 > 0);
                match line.side {
                    Side::Debit => debit_sum += line.amount.0,
                    Side::Credit => credit_sum += line.amount.0,
                }
            }
            prop_assert_eq!(debit_sum, credit_sum);
            prop_assert_eq!(Cents(debit_sum), built.total_debits);

            // Perturbing any split by 1 cent must fail with split_total_mismatch
            // (unless the perturbation zeroes the split, in which case zero_split_amount).
            split_specs[0].amount = Cents(split_specs[0].amount.0 + 1);
            let err = build_categorization(
                &pending_row(signed_amount, bank, None),
                &CategorizationSpec::Splits {
                    lines: split_specs,
                    default_segments: Vec::new(),
                },
                None,
            )
            .unwrap_err();
            prop_assert!(
                matches!(
                    err,
                    CategorizationError::SplitTotalMismatch { .. } | CategorizationError::ZeroSplitAmount { .. }
                ),
                "unexpected error: {err:?}"
            );
        }
    }

    #[test]
    fn allow_ar_policy_permits_ar_but_still_refuses_ap_and_self_posting() {
        let bank = acct(Some(AccountSubType::Bank));
        let ar = acct(Some(AccountSubType::AccountsReceivable));
        let ap = acct(Some(AccountSubType::AccountsPayable));
        let fee = acct(Some(AccountSubType::OtherExpense));

        // AR allowed in single mode under AllowAccountsReceivable.
        let built = build_categorization_with_policy(
            &pending_row(10_000, bank, Some("Customer ACH")),
            &CategorizationSpec::Single {
                account: ar,
                segments: Vec::new(),
            },
            Some("Payment for Invoice INV-0001"),
            ControlAccountPolicy::AllowAccountsReceivable,
        )
        .unwrap();
        assert_eq!(built.lines[0].side, Side::Debit);
        assert_eq!(built.lines[1].account_id, ar.id);
        assert_eq!(built.lines[1].side, Side::Credit);

        // AR + negative fee split (short payment write-off) balances cleanly.
        let short_built = build_categorization_with_policy(
            &pending_row(9_500, bank, Some("Wire net of fee")),
            &CategorizationSpec::Splits {
                lines: vec![
                    SplitLineSpec {
                        account: ar,
                        amount: Cents(10_000),
                        memo: Some("Applied to INV-0001"),
                        segments: Vec::new(),
                    },
                    SplitLineSpec {
                        account: fee,
                        amount: Cents(-500),
                        memo: Some("Wire fee write-off"),
                        segments: Vec::new(),
                    },
                ],
                default_segments: Vec::new(),
            },
            None,
            ControlAccountPolicy::AllowAccountsReceivable,
        )
        .unwrap();
        assert_eq!(short_built.total_debits, Cents(10_000));
        assert_eq!(short_built.total_credits, Cents(10_000));
        assert_eq!(short_built.lines[1].side, Side::Credit);
        assert_eq!(short_built.lines[2].side, Side::Debit);

        // AP is STILL refused even under AllowAccountsReceivable.
        let ap_err = build_categorization_with_policy(
            &pending_row(-5_000, bank, None),
            &CategorizationSpec::Single {
                account: ap,
                segments: Vec::new(),
            },
            None,
            ControlAccountPolicy::AllowAccountsReceivable,
        )
        .unwrap_err();
        assert_eq!(ap_err.code(), "control_account_not_allowed");
    }
}
