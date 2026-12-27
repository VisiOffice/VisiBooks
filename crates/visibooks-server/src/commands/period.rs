use std::borrow::Cow;
use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::close_readiness::{
    self, CODE_DRAFT_ENTRIES, CODE_INVALIDATED_RECONCILIATIONS, CODE_INVARIANT_ERRORED, CODE_LEDGER_INVARIANT_FAILED,
    CODE_OVERDUE_SCHEDULED_ENTRIES, CODE_PENDING_TRANSACTIONS, CODE_UNRECONCILED_ACCOUNTS, CloseFinding,
    CloseReadinessPeriod, CloseReadinessReport, FindingSeverity,
};
use visibooks_domain::invariants::InvariantReport;
use visibooks_domain::period::{self, PeriodStatus};
use visibooks_store::Tx;
use visibooks_store::periods::{self, Period, PeriodError};
use visibooks_store::{access, bank_transactions, journal, reconciliations, recurring};

use super::{CommandError, Cx, parse};
use crate::invariants::{CrossCompanyReader, RegisteredCheck};

const EVIDENCE_SAMPLE_LIMIT: i64 = 5;

/// Output returned by a [`CloseCheck`].
#[derive(Debug, Clone, Default)]
pub struct CloseCheckOutput {
    /// Findings emitted by this check (blockers and/or warnings).
    pub findings: Vec<CloseFinding>,
    /// Populated by [`LedgerInvariantsCheck`] so [`CloseReadinessReport`] can
    /// expose `books_ok` and invariant summary counts separately from chores.
    pub invariant_report: Option<InvariantReport>,
}

/// A check evaluated by both `report.close_readiness` and `period.close`.
///
/// Future areas that depend on features not built yet (invalidated
/// reconciliations, unreconciled accounts, pending bank transactions,
/// out-of-sync fixed assets, unposted loan payments, overdue scheduled
/// invoices, overdue bills) implement this trait with their severity and
/// register themselves in [`close_checks`].
pub trait CloseCheck: Send + Sync {
    fn name(&self) -> &'static str;

    /// Primary severity of this check (`Blocking` prevents `period.close`;
    /// `Warning` reduces `readiness_score` without blocking close).
    fn severity(&self) -> FindingSeverity;

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        company_id: Uuid,
        period: &'a Period,
        now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<CloseCheckOutput, anyhow::Error>> + Send + 'a>>;
}

/// Evaluates ledger invariants: critical failures become blockers, warning
/// failures become warnings, and errored checks surface as `invariant_errored`
/// warnings while marking `books_ok = false` (blocking close).
pub struct LedgerInvariantsCheck {
    checks: &'static [RegisteredCheck],
    cross_company: Option<CrossCompanyReader>,
}

impl Default for LedgerInvariantsCheck {
    fn default() -> Self {
        Self {
            checks: crate::invariants::DEFAULT_CHECKS,
            cross_company: None,
        }
    }
}

impl LedgerInvariantsCheck {
    pub const fn with_checks(checks: &'static [RegisteredCheck]) -> Self {
        Self {
            checks,
            cross_company: None,
        }
    }

    pub fn with_reader(reader: CrossCompanyReader) -> Self {
        Self {
            checks: crate::invariants::DEFAULT_CHECKS,
            cross_company: Some(reader),
        }
    }
}

impl CloseCheck for LedgerInvariantsCheck {
    fn name(&self) -> &'static str {
        "ledger_invariants"
    }

    fn severity(&self) -> FindingSeverity {
        FindingSeverity::Blocking
    }

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        company_id: Uuid,
        _period: &'a Period,
        now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<CloseCheckOutput, anyhow::Error>> + Send + 'a>> {
        let checks = self.checks;
        let cross_company = self.cross_company.clone();
        Box::pin(async move {
            let entity_name = access::get_company(tx, company_id)
                .await?
                .map(|c| c.name)
                .unwrap_or_default();
            let report = crate::invariants::run_checks_with_reader(
                tx,
                company_id,
                entity_name,
                now,
                checks,
                cross_company.as_ref(),
            )
            .await?;
            let findings = close_readiness::findings_from_invariants(&report);
            Ok(CloseCheckOutput {
                findings,
                invariant_report: Some(report),
            })
        })
    }
}

/// Blocks period close while pending imported bank/card transactions are dated
/// inside the period (`posted_on BETWEEN period.start_date AND period.end_date`).
pub struct PendingTransactionsCheck;

impl CloseCheck for PendingTransactionsCheck {
    fn name(&self) -> &'static str {
        "pending_transactions"
    }

    fn severity(&self) -> FindingSeverity {
        FindingSeverity::Blocking
    }

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        _company_id: Uuid,
        period: &'a Period,
        _now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<CloseCheckOutput, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let count = bank_transactions::count_pending_in_date_range(tx, period.start_date, period.end_date).await?;
            if count == 0 {
                return Ok(CloseCheckOutput::default());
            }
            let sample = bank_transactions::list_pending_in_date_range(
                tx,
                period.start_date,
                period.end_date,
                EVIDENCE_SAMPLE_LIMIT,
            )
            .await?;
            let suffix = if count == 1 { "" } else { "s" };
            Ok(CloseCheckOutput {
                findings: vec![CloseFinding {
                    code: Cow::Borrowed(CODE_PENDING_TRANSACTIONS),
                    category: CODE_PENDING_TRANSACTIONS.to_owned(),
                    severity: FindingSeverity::Blocking,
                    title: format!("{count} pending transaction{suffix} in period"),
                    count: usize::try_from(count).unwrap_or(usize::MAX),
                    evidence: json!({
                        "period_id": period.id,
                        "count": count,
                        "transactions": sample,
                    }),
                    fix_hint: "Categorize or match all pending transactions before closing.".to_owned(),
                    resolve_path: Some("/accounts".to_owned()),
                    fix_action: None,
                }],
                invariant_report: None,
            })
        })
    }
}

/// Blocks period close while draft journal entries remain in the period.
pub struct DraftEntriesCheck;

impl CloseCheck for DraftEntriesCheck {
    fn name(&self) -> &'static str {
        "draft_entries"
    }

    fn severity(&self) -> FindingSeverity {
        FindingSeverity::Blocking
    }

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        _company_id: Uuid,
        period: &'a Period,
        _now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<CloseCheckOutput, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let count = journal::count_drafts_in_period(tx, period.id, period.start_date, period.end_date).await?;
            if count == 0 {
                return Ok(CloseCheckOutput::default());
            }
            let sample = journal::list_drafts_in_period(
                tx,
                period.id,
                period.start_date,
                period.end_date,
                EVIDENCE_SAMPLE_LIMIT,
            )
            .await?;
            let noun = if count == 1 { "entry" } else { "entries" };
            Ok(CloseCheckOutput {
                findings: vec![CloseFinding {
                    code: Cow::Borrowed(CODE_DRAFT_ENTRIES),
                    category: CODE_DRAFT_ENTRIES.to_owned(),
                    severity: FindingSeverity::Blocking,
                    title: format!("{count} draft journal {noun} in period"),
                    count: usize::try_from(count).unwrap_or(usize::MAX),
                    evidence: json!({
                        "period_id": period.id,
                        "count": count,
                        "entries": sample,
                    }),
                    fix_hint: "Post or delete draft entries before closing.".to_owned(),
                    resolve_path: Some("/journal?status=draft".to_owned()),
                    fix_action: None,
                }],
                invariant_report: None,
            })
        })
    }
}

/// Warns when active recurring journal templates have pending scheduled
/// entries due on or before the period's end date.
pub struct OverdueScheduledEntriesCheck;

impl CloseCheck for OverdueScheduledEntriesCheck {
    fn name(&self) -> &'static str {
        "overdue_scheduled_entries"
    }

    fn severity(&self) -> FindingSeverity {
        FindingSeverity::Warning
    }

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        _company_id: Uuid,
        period: &'a Period,
        _now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<CloseCheckOutput, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let (count, sample) =
                recurring::overdue_scheduled_as_of(tx, period.end_date, EVIDENCE_SAMPLE_LIMIT).await?;
            if count == 0 {
                return Ok(CloseCheckOutput::default());
            }
            let noun = if count == 1 { "entry" } else { "entries" };
            Ok(CloseCheckOutput {
                findings: vec![CloseFinding {
                    code: Cow::Borrowed(CODE_OVERDUE_SCHEDULED_ENTRIES),
                    category: CODE_OVERDUE_SCHEDULED_ENTRIES.to_owned(),
                    severity: FindingSeverity::Warning,
                    title: format!("{count} overdue scheduled {noun}"),
                    count: usize::try_from(count).unwrap_or(usize::MAX),
                    evidence: json!({
                        "as_of": period.end_date,
                        "count": count,
                        "entries": sample,
                    }),
                    fix_hint: "Post or skip overdue scheduled entries.".to_owned(),
                    resolve_path: Some("/recurring-entries".to_owned()),
                    fix_action: Some("recurring.post_due".to_owned()),
                }],
                invariant_report: None,
            })
        })
    }
}

/// Blocks period close while any reconciliation for the period is `invalidated`.
pub struct InvalidatedReconciliationsCheck;

impl CloseCheck for InvalidatedReconciliationsCheck {
    fn name(&self) -> &'static str {
        "invalidated_reconciliations"
    }

    fn severity(&self) -> FindingSeverity {
        FindingSeverity::Blocking
    }

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        _company_id: Uuid,
        period: &'a Period,
        _now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<CloseCheckOutput, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let (count, sample) =
                reconciliations::count_and_sample_invalidated_in_period(tx, period.id, EVIDENCE_SAMPLE_LIMIT).await?;
            if count == 0 {
                return Ok(CloseCheckOutput::default());
            }
            let suffix = if count == 1 { "" } else { "s" };
            Ok(CloseCheckOutput {
                findings: vec![CloseFinding {
                    code: Cow::Borrowed(CODE_INVALIDATED_RECONCILIATIONS),
                    category: CODE_INVALIDATED_RECONCILIATIONS.to_owned(),
                    severity: FindingSeverity::Blocking,
                    title: format!("{count} invalidated reconciliation{suffix}"),
                    count: usize::try_from(count).unwrap_or(usize::MAX),
                    evidence: json!({
                        "period_id": period.id,
                        "count": count,
                        "reconciliations": sample,
                    }),
                    fix_hint: "Re-complete each invalidated reconciliation.".to_owned(),
                    resolve_path: Some("/reconciliation".to_owned()),
                    fix_action: None,
                }],
                invariant_report: None,
            })
        })
    }
}

/// Blocks period close while any feed-backed asset/liability account has posted,
/// non-reversing journal lines in the period not cleared by a completed
/// reconciliation.
pub struct UnreconciledAccountsCheck;

impl CloseCheck for UnreconciledAccountsCheck {
    fn name(&self) -> &'static str {
        "unreconciled_accounts"
    }

    fn severity(&self) -> FindingSeverity {
        FindingSeverity::Blocking
    }

    fn check<'a>(
        &'a self,
        tx: &'a mut Tx,
        _company_id: Uuid,
        period: &'a Period,
        _now: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<CloseCheckOutput, anyhow::Error>> + Send + 'a>> {
        Box::pin(async move {
            let accounts =
                reconciliations::list_unreconciled_feed_accounts_in_period(tx, period.start_date, period.end_date)
                    .await?;
            if accounts.is_empty() {
                return Ok(CloseCheckOutput::default());
            }
            let count = accounts.len();
            let sample: Vec<_> = accounts.into_iter().take(EVIDENCE_SAMPLE_LIMIT as usize).collect();
            let suffix = if count == 1 { "" } else { "s" };
            Ok(CloseCheckOutput {
                findings: vec![CloseFinding {
                    code: Cow::Borrowed(CODE_UNRECONCILED_ACCOUNTS),
                    category: CODE_UNRECONCILED_ACCOUNTS.to_owned(),
                    severity: FindingSeverity::Blocking,
                    title: format!("{count} account{suffix} with uncleared lines"),
                    count,
                    evidence: json!({
                        "period_id": period.id,
                        "count": count,
                        "accounts": sample,
                    }),
                    fix_hint: "Complete reconciliation for each account.".to_owned(),
                    resolve_path: Some("/reconciliation".to_owned()),
                    fix_action: None,
                }],
                invariant_report: None,
            })
        })
    }
}

/// Ordered list of close checks evaluated by both `report.close_readiness`
/// and `period.close`.
///
/// Ledger invariants always run first (books correctness before chores),
/// followed by blocking period checks in Rails close order (invalidated
/// reconciliations, unreconciled accounts, pending bank transactions, draft
/// journal entries), then warning checks (overdue scheduled recurring entries).
/// Future phase checks (out-of-sync fixed assets, unposted loan payments,
/// overdue scheduled invoices, overdue bills) register here as their areas land.
pub fn close_checks() -> Vec<Box<dyn CloseCheck>> {
    vec![
        Box::new(LedgerInvariantsCheck::default()),
        Box::new(InvalidatedReconciliationsCheck),
        Box::new(UnreconciledAccountsCheck),
        Box::new(PendingTransactionsCheck),
        Box::new(DraftEntriesCheck),
        Box::new(OverdueScheduledEntriesCheck),
    ]
}

/// Ordered list of close checks wired with a [`CrossCompanyReader`] so
/// `intercompany_balances_agree` can verify readable counterparties inside
/// their own RLS-scoped transactions.
pub fn close_checks_with_reader(reader: CrossCompanyReader) -> Vec<Box<dyn CloseCheck>> {
    vec![
        Box::new(LedgerInvariantsCheck::with_reader(reader)),
        Box::new(InvalidatedReconciliationsCheck),
        Box::new(UnreconciledAccountsCheck),
        Box::new(PendingTransactionsCheck),
        Box::new(DraftEntriesCheck),
        Box::new(OverdueScheduledEntriesCheck),
    ]
}

/// Evaluates `checks` in order and produces the canonical [`CloseReadinessReport`].
///
/// Both `report.close_readiness` and `period.close` call this function so they
/// can never disagree on whether an open period is ready to close.
pub async fn evaluate_close_readiness(
    checks: &[Box<dyn CloseCheck>],
    tx: &mut Tx,
    company_id: Uuid,
    period: &Period,
    now: DateTime<Utc>,
) -> Result<CloseReadinessReport, anyhow::Error> {
    let mut findings = Vec::new();
    let mut invariant_report: Option<InvariantReport> = None;

    for check in checks {
        let mut out = check.check(tx, company_id, period, now).await?;
        findings.append(&mut out.findings);
        if let Some(inv) = out.invariant_report {
            invariant_report = Some(inv);
        }
    }

    let period_info = CloseReadinessPeriod {
        id: period.id,
        name: period.name.clone(),
        start_date: period.start_date,
        end_date: period.end_date,
        status: period.status,
    };

    Ok(CloseReadinessReport::build(
        period_info,
        invariant_report.as_ref(),
        findings,
        now,
    ))
}

/// Evaluates `checks` via [`evaluate_close_readiness`] and refuses whenever the
/// report says `ready: false`, naming every blocker (and any errored invariant)
/// in the refusal detail.
pub async fn run_close_checks(
    checks: &[Box<dyn CloseCheck>],
    tx: &mut Tx,
    company_id: Uuid,
    period: &Period,
    now: DateTime<Utc>,
) -> Result<(), CommandError> {
    let report = evaluate_close_readiness(checks, tx, company_id, period, now).await?;
    if report.ready {
        return Ok(());
    }
    if report.already_closed {
        return Err(CommandError::Conflict("period is already closed".into()));
    }

    let errored: Vec<String> = report
        .warnings
        .iter()
        .filter(|w| w.code == CODE_INVARIANT_ERRORED)
        .map(|w| format!("{} [{}]", w.title, w.category))
        .collect();

    if let Some(first) = report.blockers.first() {
        let mut reasons: Vec<String> = report
            .blockers
            .iter()
            .map(|b| format!("{} [{}]", b.title, b.category))
            .collect();
        reasons.extend(errored);
        return Err(CommandError::refused(
            first.static_code(),
            format!("cannot close period '{}': {}", period.name, reasons.join("; ")),
        ));
    }

    Err(CommandError::refused(
        CODE_LEDGER_INVARIANT_FAILED,
        format!(
            "cannot close period '{}': ledger invariant check(s) could not run: {}",
            period.name,
            errored.join("; ")
        ),
    ))
}

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "period.list" => list(cx, parse(input)?).await,
        "period.get" => get(cx, parse(input)?).await,
        "period.create" => create(cx, parse(input)?).await,
        "period.update" => update(cx, parse(input)?).await,
        "period.delete" => delete(cx, parse(input)?).await,
        "period.close" => close(cx, parse(input)?).await,
        "period.reopen_impact" => reopen_impact(cx, parse(input)?).await,
        "period.reopen" => reopen(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    status: Option<PeriodStatus>,
}

async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let rows = periods::list(&mut cx.tx, input.status).await?;
    Ok(json!({ "periods": rows }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ById {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let period = periods::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;
    Ok(json!({ "period": period }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: String,
    start_date: NaiveDate,
    end_date: NaiveDate,
}

async fn create(cx: &mut Cx<'_>, input: Create) -> Result<Value, CommandError> {
    let name = period::validate_name(&input.name).map_err(|e| CommandError::Invalid(e.to_string()))?;
    period::validate_dates(input.start_date, input.end_date).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let created = periods::create(
        &mut cx.tx,
        cx.company_id,
        name,
        input.start_date,
        input.end_date,
        cx.now,
    )
    .await
    .map_err(map_period_error)?;

    cx.emit(
        "period.created",
        Some(created.id),
        json!({
            "name": created.name,
            "start_date": created.start_date,
            "end_date": created.end_date,
        }),
    )
    .await?;

    Ok(json!({ "period": created }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    id: Uuid,
    name: Option<String>,
    start_date: Option<NaiveDate>,
    end_date: Option<NaiveDate>,
}

async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    let before = periods::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    let name = match &input.name {
        Some(raw) => period::validate_name(raw).map_err(|e| CommandError::Invalid(e.to_string()))?,
        None => before.name.as_str(),
    };
    let start_date = input.start_date.unwrap_or(before.start_date);
    let end_date = input.end_date.unwrap_or(before.end_date);

    period::validate_dates(start_date, end_date).map_err(|e| CommandError::Invalid(e.to_string()))?;

    let dates_changed = start_date != before.start_date || end_date != before.end_date;
    if dates_changed {
        period::can_update_dates(before.status).map_err(|e| CommandError::refused("period_closed", e.to_string()))?;
        let outside = journal::count_entries_outside_range(&mut cx.tx, before.id, start_date, end_date).await?;
        if outside > 0 {
            let noun = if outside == 1 { "entry" } else { "entries" };
            return Err(CommandError::refused(
                "period_entries_outside_range",
                format!(
                    "cannot resize period '{}' to {}..={}: {outside} journal {noun} would fall outside the new range",
                    before.name, start_date, end_date
                ),
            ));
        }
    }

    if name == before.name && !dates_changed {
        return Err(CommandError::NoChange("period.update"));
    }

    let updated = periods::update(&mut cx.tx, before.id, name, start_date, end_date, cx.now)
        .await
        .map_err(map_period_error)?
        .ok_or(CommandError::NotFound("period"))?;

    cx.emit(
        "period.updated",
        Some(updated.id),
        json!({
            "from": {
                "name": before.name,
                "start_date": before.start_date,
                "end_date": before.end_date,
            },
            "to": {
                "name": updated.name,
                "start_date": updated.start_date,
                "end_date": updated.end_date,
            },
        }),
    )
    .await?;

    Ok(json!({ "period": updated }))
}

async fn delete(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let before = periods::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    period::can_delete(before.status).map_err(|e| CommandError::refused("period_closed", e.to_string()))?;

    let deleted = periods::delete(&mut cx.tx, before.id).await.map_err(map_period_error)?;
    if !deleted {
        return Err(CommandError::NotFound("period"));
    }

    cx.emit(
        "period.deleted",
        Some(before.id),
        json!({
            "name": before.name,
            "start_date": before.start_date,
            "end_date": before.end_date,
        }),
    )
    .await?;

    Ok(json!({ "period": before, "deleted": true }))
}

async fn close(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let reader = CrossCompanyReader::from_cx(cx);
    close_with_checks(cx, input.id, &close_checks_with_reader(reader)).await
}

async fn close_with_checks(cx: &mut Cx<'_>, id: Uuid, checks: &[Box<dyn CloseCheck>]) -> Result<Value, CommandError> {
    let before = periods::get_for_update(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    period::can_close(before.status).map_err(|e| CommandError::Conflict(e.to_string()))?;

    run_close_checks(checks, &mut cx.tx, cx.company_id, &before, cx.now).await?;

    let closed = periods::set_status(&mut cx.tx, before.id, PeriodStatus::Closed, cx.now)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    cx.emit(
        "period.closed",
        Some(closed.id),
        json!({
            "name": closed.name,
            "start_date": closed.start_date,
            "end_date": closed.end_date,
        }),
    )
    .await?;

    crate::notifications::enqueue_period_closed_in_tx(cx, closed.id, &closed.name, closed.start_date, closed.end_date)
        .await?;

    Ok(json!({ "period": closed }))
}

async fn reopen_impact(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let period = periods::get(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    period::can_reopen(period.status).map_err(|e| CommandError::Conflict(e.to_string()))?;

    let downstream_periods = periods::list_downstream_closed(&mut cx.tx, period.end_date).await?;
    let affected_reconciliations = super::reconciliation::list_affected_by_period_reopen(&mut cx.tx, &period).await?;

    Ok(json!({
        "period": period,
        "affected_reconciliations": affected_reconciliations,
        "downstream_periods": downstream_periods,
    }))
}

async fn reopen(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let before = periods::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    period::can_reopen(before.status).map_err(|e| CommandError::Conflict(e.to_string()))?;

    let downstream_periods = periods::list_downstream_closed(&mut cx.tx, before.end_date).await?;
    let affected_reconciliations = super::reconciliation::invalidate_on_period_reopen(cx, &before).await?;
    let invalidated_reconciliation_count = affected_reconciliations.len();

    let reopened = periods::set_status(&mut cx.tx, before.id, PeriodStatus::Open, cx.now)
        .await?
        .ok_or(CommandError::NotFound("period"))?;

    cx.emit(
        "period.reopened",
        Some(reopened.id),
        json!({
            "name": reopened.name,
            "start_date": reopened.start_date,
            "end_date": reopened.end_date,
            "invalidated_reconciliation_count": invalidated_reconciliation_count,
            "downstream_closed_period_count": downstream_periods.len(),
        }),
    )
    .await?;

    crate::notifications::enqueue_period_reopened_in_tx(
        cx,
        reopened.id,
        &reopened.name,
        reopened.start_date,
        reopened.end_date,
    )
    .await?;

    Ok(json!({
        "period": reopened,
        "affected_reconciliations": affected_reconciliations,
        "downstream_periods": downstream_periods,
    }))
}

fn map_period_error(err: PeriodError) -> CommandError {
    match err {
        PeriodError::Overlap => CommandError::refused("period_overlap", "period overlaps an existing period"),
        PeriodError::Referenced => CommandError::refused(
            "period_has_entries",
            "cannot delete a period that is referenced by ledger records",
        ),
        PeriodError::Closed(p) => CommandError::refused(
            "period_closed",
            format!("period '{}' ({} to {}) is closed", p.name, p.start_date, p.end_date),
        ),
        PeriodError::Db(e) => CommandError::from(e),
    }
}

/// Finds the open period covering `date`, or race-safely creates the calendar-
/// month open period (emitting `period.created` with `auto_created: true`) and
/// returns it locked `FOR UPDATE`.
///
/// Refuses with `period_locked` if a closed period covers `date` and with
/// `period_overlap` if a partial-month period overlaps the calendar month
/// without covering `date`.
pub(crate) async fn find_or_create_open_period_for_date(
    cx: &mut Cx<'_>,
    date: NaiveDate,
) -> Result<Period, CommandError> {
    let ensured = periods::ensure_open_period_for(&mut cx.tx, cx.company_id, date, cx.now)
        .await
        .map_err(|err| match err {
            PeriodError::Closed(p) => CommandError::refused(
                "period_locked",
                format!("period '{}' ({} to {}) is closed", p.name, p.start_date, p.end_date),
            ),
            PeriodError::Overlap => CommandError::refused(
                "period_overlap",
                "cannot auto-create calendar-month period because a partial period overlaps it",
            ),
            PeriodError::Referenced => {
                CommandError::refused("period_has_entries", "period is referenced by existing ledger records")
            }
            PeriodError::Db(e) => CommandError::from(e),
        })?;

    if ensured.created {
        cx.emit(
            "period.created",
            Some(ensured.period.id),
            json!({
                "name": ensured.period.name,
                "start_date": ensured.period.start_date,
                "end_date": ensured.period.end_date,
                "auto_created": true,
            }),
        )
        .await?;
    }

    let locked = periods::get_for_update(&mut cx.tx, ensured.period.id)
        .await?
        .ok_or_else(|| CommandError::refused("period_not_found", "period not found"))?;

    if !locked.status.accepts_edits() {
        return Err(CommandError::refused(
            "period_locked",
            format!(
                "period '{}' ({} to {}) is closed",
                locked.name, locked.start_date, locked.end_date
            ),
        ));
    }

    Ok(locked)
}

/// Refuses with `period_locked` if `date` falls inside a closed period.
/// Unlike [`find_or_create_open_period_for_date`], this does not auto-create a
/// period when none covers `date` (used by application unapply/void paths that
/// do not post a journal entry).
pub(crate) async fn ensure_date_not_in_closed_period(cx: &mut Cx<'_>, date: NaiveDate) -> Result<(), CommandError> {
    if let Some(p) = periods::find_covering_date(&mut cx.tx, date).await?
        && !p.status.accepts_edits()
    {
        return Err(CommandError::refused(
            "period_locked",
            format!("period '{}' ({} to {}) is closed", p.name, p.start_date, p.end_date),
        ));
    }
    Ok(())
}
