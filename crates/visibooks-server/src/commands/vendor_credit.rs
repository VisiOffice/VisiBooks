use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::Cents;
use visibooks_domain::ap_ownership::{GuardAction, RecordingContext};
use visibooks_domain::bill::BillStatus;
use visibooks_domain::vendor_credit;
use visibooks_store::{bills, vendor_credits};

use super::ap_ownership::{self, GuardTarget};
use super::{CommandError, Cx, parse};

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "vendor_credit.list" => list(cx, parse(input)?).await,
        "vendor_credit.draw_down" => draw_down(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    contact_id: Option<Uuid>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let inputs = vendor_credits::load_credit_inputs(&mut cx.tx, input.contact_id).await?;
    let credits = vendor_credit::available_credits(&inputs);
    let summary = vendor_credit::summarize_by_vendor(&inputs, cx.now.date_naive());

    Ok(json!({
        "contact_id": input.contact_id,
        "total_cents": summary.total_cents,
        "vendor_count": summary.vendors.len(),
        "vendors": summary.vendors,
        "credits": credits,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DrawDownInput {
    bill_id: Uuid,
    limit_cents: Option<Cents>,
}

async fn draw_down(cx: &mut Cx<'_>, input: DrawDownInput) -> Result<Value, CommandError> {
    if let Some(limit) = input.limit_cents
        && limit <= Cents::ZERO
    {
        return Err(CommandError::Invalid("limit_cents must be greater than zero".into()));
    }

    let found = bills::get_by_id(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let contact_name = found.contact_name;
    let bill = found.bill;

    match bill.status {
        BillStatus::Void => {
            return Err(CommandError::refused(
                "bill_void",
                format!("bill {} is voided", bill.id),
            ));
        }
        BillStatus::Draft => {
            return Err(CommandError::refused(
                "bill_not_payable",
                format!("bill {} is not in a payable state (status: draft)", bill.id),
            ));
        }
        BillStatus::Posted => {}
    }

    if bill.balance_due_cents <= Cents::ZERO {
        return Err(CommandError::NoChange("vendor_credit.draw_down"));
    }

    // Canonical lock order: lock candidate vendor_payments in ascending ID
    // order FIRST, before locking the bill via the shared AP ownership guard
    // and `vendor_payment.apply`.
    let raw_credits = vendor_credits::lock_drawable_credits_for_bill(
        &mut cx.tx,
        bill.contact_id,
        &contact_name,
        bill.id,
        &bill.currency,
    )
    .await?;

    // Check Payvy-posted bill guard on the locked bill row even if no credit
    // is available, so Payvy-posted bills always refuse clearly.
    ap_ownership::guard(
        cx,
        GuardTarget::Bills(&[bill.id]),
        GuardAction::BillSettle,
        RecordingContext::for_command(cx.spec.name),
    )
    .await?;

    let available = vendor_credit::available_credits(&raw_credits);
    let plan = vendor_credit::plan_draw_down(bill.balance_due_cents, input.limit_cents, &available);

    if plan.allocations.is_empty() || plan.applied_cents <= Cents::ZERO {
        return Err(CommandError::NoChange("vendor_credit.draw_down"));
    }

    let balance_before = bill.balance_due_cents;
    let mut last_bill_view = Value::Null;
    let mut used = Vec::with_capacity(plan.allocations.len());

    // Apply each payment's remainder through the EXISTING bill application
    // path (`vendor_payment.apply`), oldest first. Never posts to the ledger
    // (`post_gl: false`) and never emails the vendor.
    for alloc in &plan.allocations {
        let applied_res = cx
            .run_subcommand(
                "vendor_payment.apply",
                json!({
                    "vendor_payment_id": alloc.vendor_payment_id,
                    "applications": [
                        { "bill_id": bill.id, "amount_cents": alloc.amount_cents }
                    ],
                    "post_gl": false,
                    "evidence": { "source": "vendor_credit.draw_down" },
                }),
            )
            .await?;

        if let Some(first_bill) = applied_res["bills"].as_array().and_then(|arr| arr.first()) {
            last_bill_view = first_bill.clone();
        }
        used.push(json!({
            "vendor_payment_id": alloc.vendor_payment_id,
            "amount_cents": alloc.amount_cents,
            "unapplied_before_cents": alloc.unapplied_before_cents,
            "unapplied_after_cents": alloc.unapplied_after_cents,
        }));
    }

    let updated_bill = bills::get_by_id(&mut cx.tx, bill.id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let balance_after = updated_bill.bill.balance_due_cents;

    let remaining_inputs = vendor_credits::load_credit_inputs(&mut cx.tx, Some(bill.contact_id)).await?;
    let remaining_credit_cents = vendor_credit::total_available(&remaining_inputs);

    cx.emit(
        "vendor_credit.drawn_down",
        Some(bill.id),
        json!({
            "bill_id": bill.id,
            "contact_id": bill.contact_id,
            "applied_cents": plan.applied_cents,
            "balance_before_cents": balance_before,
            "balance_after_cents": balance_after,
            "payments": used,
        }),
    )
    .await?;

    Ok(json!({
        "bill_id": bill.id,
        "contact_id": bill.contact_id,
        "applied_cents": plan.applied_cents,
        "balance_before_cents": balance_before,
        "balance_after_cents": balance_after,
        "remaining_credit_cents": remaining_credit_cents,
        "posts_to_ledger": false,
        "notify_vendor": false,
        "payments": used,
        "bill": last_bill_view,
    }))
}
