//! Shared AP ownership and Payvy-posted bill guard.
//!
//! Every guarded VisiBooks command path calls [`guard`] with an explicit
//! [`RecordingContext`] derived from the command being run (never ambient or
//! thread-local state). Checks ALWAYS lock and read authoritative rows from
//! Postgres (`FOR UPDATE`) inside the active transaction — never a cached
//! struct or caller-supplied flag.

use uuid::Uuid;
use visibooks_domain::ap_ownership::{self, ApOwnershipError, GuardAction, RecordingContext};
use visibooks_store::{bills, contacts};

use super::{CommandError, Cx};

/// Authoritative database rows locked and checked by [`guard`].
pub(crate) enum GuardTarget<'a> {
    /// Lock and check these contact IDs (`FOR UPDATE` in ascending UUID order).
    /// Used for [`GuardAction::BillWrite`] and [`GuardAction::ContactDestructive`].
    Contacts(&'a [Uuid]),
    /// Lock and check these bill IDs (`FOR UPDATE` in ascending UUID order).
    /// Used for [`GuardAction::BillSettle`]: refuses any bill whose locked
    /// `external_source == 'payvy'` outside [`RecordingContext::PayvyLedger`].
    Bills(&'a [Uuid]),
}

/// Maps a domain [`ApOwnershipError`] to a [`CommandError::Refused`] carrying
/// its stable code and human-readable message.
pub(crate) fn map_err(err: ApOwnershipError) -> CommandError {
    CommandError::refused(err.code(), err.to_string())
}

/// Single shared AP ownership / Payvy-posted bill guard invoked by every
/// guarded write path:
/// - `bill.create` (`Contacts`, `BillWrite`)
/// - `bill.update` when changing vendor (`Contacts` [old, new], `BillWrite`)
/// - `bill::post_bill_in_tx` (`bill.post`, `bill.bulk_post`, `payvy.post_bill`) (`Contacts`, `BillWrite`)
/// - `vendor_payment::load_payable_bill_targets` (`vendor_payment.apply`,
///   `debit_note.apply`, `payvy.post_vendor_payment`) (`Bills`, `BillSettle`)
/// - `vendor_payment::record_apply_and_post_in_tx` (`Bills`, `BillSettle`)
/// - `vendor_credit.draw_down` (`Bills`, `BillSettle`)
/// - `contact.merge` (`Contacts` [survivor, merged], `ContactDestructive`)
/// - `contact.delete` (`Contacts`, `ContactDestructive`)
/// - `contact.update` when changing a Payvy-owned vendor to `customer` (`Contacts`, `ContactDestructive`)
///
/// Always re-reads and locks (`FOR UPDATE`) the rows in deterministic
/// ascending UUID order inside `cx.tx`.
pub(crate) async fn guard(
    cx: &mut Cx<'_>,
    target: GuardTarget<'_>,
    action: GuardAction,
    recording: RecordingContext,
) -> Result<(), CommandError> {
    match target {
        GuardTarget::Contacts(ids) => {
            let mut sorted: Vec<Uuid> = ids.to_vec();
            sorted.sort();
            sorted.dedup();
            if sorted.is_empty() {
                return Ok(());
            }
            let locked = contacts::get_many_for_update(&mut cx.tx, &sorted).await?;
            for contact in &locked {
                ap_ownership::check_vendor_owned_for_action(contact.ap_owner, action, recording).map_err(map_err)?;
            }
            Ok(())
        }
        GuardTarget::Bills(ids) => {
            let mut sorted: Vec<Uuid> = ids.to_vec();
            sorted.sort();
            sorted.dedup();
            if sorted.is_empty() {
                return Ok(());
            }
            let locked = bills::get_many_for_update(&mut cx.tx, &sorted).await?;
            for bill in &locked {
                ap_ownership::check_bill_settlement(bill.external_source.as_deref(), recording).map_err(map_err)?;
            }
            Ok(())
        }
    }
}
