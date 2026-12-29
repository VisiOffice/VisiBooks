use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::ap_ownership::{
    self as domain_ap, ApOwner, ApOwnershipError, GuardAction, RecordingContext, SwitchPreconditions,
};
use visibooks_domain::contact::{
    self, ContactJournalLineInput, ContactType, ContactValidationError, DuplicateCandidate, MAX_EMAIL_CHARS,
    MAX_EXTERNAL_CHARS, MAX_PHONE_CHARS, MAX_TAX_ID_CHARS, MergeProfile,
};
use visibooks_domain::permissions::Role;
use visibooks_domain::sender_resolution::{SenderResolution, normalize_sender_address};
use visibooks_domain::vendor_credit;
use visibooks_store::contacts::{
    self, Contact, ContactFilter, ContactMatch, DeleteError, NewContact, UpdateContact, WriteError,
};
use visibooks_store::{access, accounts, bills, sender_resolution, settings, vendor_credits, vendor_payments};

use super::ap_ownership::{self, GuardTarget};
use super::{CommandError, Cx, parse};
use crate::Actor;

const MAX_RECENT_LINES: usize = 50;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "contact.list" => list(cx, parse(input)?).await,
        "contact.get" => get(cx, parse(input)?).await,
        "contact.create" => create(cx, parse(input)?).await,
        "contact.update" => update(cx, parse(input)?).await,
        "contact.archive" => archive(cx, parse(input)?).await,
        "contact.unarchive" => unarchive(cx, parse(input)?).await,
        "contact.delete" => delete(cx, parse(input)?).await,
        "contact.duplicates" => duplicates(cx, parse(input)?).await,
        "contact.merge" => merge(cx, parse(input)?).await,
        "contact.get_by_external_id" => get_by_external_id(cx, parse(input)?).await,
        "contact.upsert_by_external" => upsert_by_external(cx, parse(input)?).await,
        "contact.set_ap_ownership" => set_ap_ownership(cx, parse(input)?).await,
        "contact.learn_sender_address" => learn_sender_address(cx, parse(input)?).await,
        "contact.list_sender_addresses" => list_sender_addresses(cx, parse(input)?).await,
        "contact.remove_sender_address" => remove_sender_address(cx, parse(input)?).await,
        "contact.resolve_sender" => resolve_sender(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

/// Verifies that every referenced contact exists in the current company and is
/// not archived. Used by journal and recurring entry commands before writing
/// `contact_id` values.
pub(crate) async fn ensure_active_contacts(
    cx: &mut Cx<'_>,
    contact_ids: impl IntoIterator<Item = Uuid>,
) -> Result<(), CommandError> {
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for id in contact_ids {
        if seen.insert(id) {
            unique.push(id);
        }
    }
    if unique.is_empty() {
        return Ok(());
    }

    let found = contacts::get_many_by_ids(&mut cx.tx, &unique).await?;
    let by_id: HashMap<Uuid, Contact> = found.into_iter().map(|c| (c.id, c)).collect();

    for id in unique {
        let Some(c) = by_id.get(&id) else {
            return Err(CommandError::refused(
                "contact_not_found",
                format!("contact {id} not found"),
            ));
        };
        if c.archived_at.is_some() {
            return Err(CommandError::refused(
                "contact_archived",
                format!("contact '{}' is archived and cannot be assigned", c.name),
            ));
        }
    }
    Ok(())
}

fn validation_err(e: ContactValidationError) -> CommandError {
    CommandError::Invalid(e.to_string())
}

fn write_err(e: WriteError) -> CommandError {
    match e {
        WriteError::DuplicateExternalId => CommandError::refused(
            "duplicate_external_id",
            "a contact with this source and external_id already exists in this company",
        ),
        WriteError::Db(err) => CommandError::Internal(err),
    }
}

fn contact_in_use_err() -> CommandError {
    CommandError::refused(
        "contact_in_use",
        "contact is referenced by existing records and cannot be deleted; archive it instead",
    )
}

/// List representation: never includes `tax_id`.
#[derive(Serialize)]
struct ContactListItem {
    id: Uuid,
    name: String,
    contact_type: ContactType,
    email: Option<String>,
    email_recipients: Vec<String>,
    phone: Option<String>,
    billing_address: Value,
    is_1099_eligible: bool,
    default_expense_account_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
    archived_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    ap_owner: ApOwner,
}

impl From<Contact> for ContactListItem {
    fn from(c: Contact) -> Self {
        Self {
            id: c.id,
            name: c.name,
            contact_type: c.contact_type,
            email: c.email,
            email_recipients: c.email_recipients,
            phone: c.phone,
            billing_address: c.billing_address,
            is_1099_eligible: c.is_1099_eligible,
            default_expense_account_id: c.default_expense_account_id,
            source: c.source,
            external_id: c.external_id,
            archived_at: c.archived_at,
            created_at: c.created_at,
            updated_at: c.updated_at,
            ap_owner: c.ap_owner,
        }
    }
}

/// Detail / mutation representation: exposes `tax_id` only masked (last 4).
#[derive(Serialize)]
struct ContactView {
    id: Uuid,
    name: String,
    contact_type: ContactType,
    email: Option<String>,
    email_recipients: Vec<String>,
    phone: Option<String>,
    billing_address: Value,
    tax_id: Option<String>,
    is_1099_eligible: bool,
    default_expense_account_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
    archived_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    ap_owner: ApOwner,
}

impl From<&Contact> for ContactView {
    fn from(c: &Contact) -> Self {
        Self {
            id: c.id,
            name: c.name.clone(),
            contact_type: c.contact_type,
            email: c.email.clone(),
            email_recipients: c.email_recipients.clone(),
            phone: c.phone.clone(),
            billing_address: c.billing_address.clone(),
            tax_id: contact::mask_optional_tax_id(c.tax_id.as_deref()),
            is_1099_eligible: c.is_1099_eligible,
            default_expense_account_id: c.default_expense_account_id,
            source: c.source.clone(),
            external_id: c.external_id.clone(),
            archived_at: c.archived_at,
            created_at: c.created_at,
            updated_at: c.updated_at,
            ap_owner: c.ap_owner,
        }
    }
}

/// Distinguishes an omitted JSON field (`None`) from an explicit `null`
/// (`Some(None)`) or value (`Some(Some(v))`).
fn deserialize_patch<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    #[serde(rename = "type")]
    contact_type: Option<ContactType>,
    #[serde(default)]
    include_archived: bool,
    query: Option<String>,
}

async fn list(cx: &mut Cx<'_>, input: ListInput) -> Result<Value, CommandError> {
    let filter = ContactFilter {
        contact_type: input.contact_type,
        include_archived: input.include_archived,
        query: input.query.as_deref(),
    };
    let rows: Vec<Contact> = if input.query.as_deref().map(str::trim).is_some_and(|s| !s.is_empty()) {
        contacts::search(&mut cx.tx, filter)
            .await?
            .into_iter()
            .map(|(c, _)| c)
            .collect()
    } else {
        contacts::list(&mut cx.tx, filter).await?
    };
    let contacts: Vec<ContactListItem> = rows.into_iter().map(ContactListItem::from).collect();
    Ok(json!({ "contacts": contacts }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdInput {
    id: Uuid,
}

async fn get(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let c = contacts::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    let mut posted_lines = contacts::posted_lines_for_contact(&mut cx.tx, c.id).await?;
    let summary_inputs: Vec<ContactJournalLineInput> = posted_lines
        .iter()
        .map(|l| ContactJournalLineInput {
            journal_entry_id: l.journal_entry_id,
            side: l.side,
            amount: l.amount,
        })
        .collect();
    let summary = contact::summarize_lines(&summary_inputs);
    posted_lines.truncate(MAX_RECENT_LINES);

    // Keep vendor credit fields on `contact.get` for existing callers; full
    // vendor payables detail (name resolution, open bills, net_due_cents,
    // recent payments) lives in `vendor.get` (MCP `get_vendor`).
    let credit_inputs = vendor_credits::load_credit_inputs(&mut cx.tx, Some(c.id)).await?;
    let credits = vendor_credit::available_credits(&credit_inputs);
    let credit_on_account_cents: visibooks_domain::Cents = credits.iter().map(|p| p.unapplied_cents).sum();

    Ok(json!({
        "contact": ContactView::from(&c),
        "summary": summary,
        "recent_lines": posted_lines,
        "credit_on_account_cents": credit_on_account_cents,
        "vendor_credits": credits,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    name: String,
    contact_type: ContactType,
    email: Option<String>,
    #[serde(default)]
    email_recipients: Vec<String>,
    phone: Option<String>,
    billing_address: Option<Value>,
    tax_id: Option<String>,
    #[serde(default)]
    is_1099_eligible: bool,
    default_expense_account_id: Option<Uuid>,
    source: Option<String>,
    external_id: Option<String>,
}

async fn create(cx: &mut Cx<'_>, input: CreateInput) -> Result<Value, CommandError> {
    let name = contact::normalize_name(&input.name).map_err(validation_err)?;
    let email =
        contact::normalize_optional_text(input.email.as_deref(), "email", MAX_EMAIL_CHARS).map_err(validation_err)?;
    let email_recipients = contact::normalize_email_recipients(&input.email_recipients).map_err(validation_err)?;
    let phone =
        contact::normalize_optional_text(input.phone.as_deref(), "phone", MAX_PHONE_CHARS).map_err(validation_err)?;
    let billing_address = contact::normalize_billing_address(input.billing_address).map_err(validation_err)?;
    let tax_id = contact::normalize_optional_text(input.tax_id.as_deref(), "tax_id", MAX_TAX_ID_CHARS)
        .map_err(validation_err)?;
    let source = contact::normalize_optional_text(input.source.as_deref(), "source", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;
    let external_id = contact::normalize_optional_text(input.external_id.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?;

    if let Some(acct_id) = input.default_expense_account_id
        && accounts::get_by_id(&mut cx.tx, acct_id).await?.is_none()
    {
        return Err(CommandError::refused(
            "account_not_found",
            "default expense account not found",
        ));
    }

    let created = contacts::create(
        &mut cx.tx,
        cx.company_id,
        NewContact {
            name,
            contact_type: input.contact_type,
            email: email.as_deref(),
            email_recipients: &email_recipients,
            phone: phone.as_deref(),
            billing_address: &billing_address,
            tax_id: tax_id.as_deref(),
            is_1099_eligible: input.is_1099_eligible,
            default_expense_account_id: input.default_expense_account_id,
            source: source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?;

    let view = ContactView::from(&created);
    // Outbound `books.contact.created` webhooks are dispatched post-commit from
    // this committed `contact.created` event row (`webhook_worker`).
    cx.emit(
        "contact.created",
        Some(created.id),
        json!({
            "contact": &view,
            "contact_id": created.id,
            "external_source": created.source,
            "external_id": created.external_id,
        }),
    )
    .await?;
    Ok(json!({ "contact": view }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    id: Uuid,
    name: Option<String>,
    contact_type: Option<ContactType>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    email: Option<Option<String>>,
    email_recipients: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    phone: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    billing_address: Option<Option<Value>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    tax_id: Option<Option<String>>,
    is_1099_eligible: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_expense_account_id: Option<Option<Uuid>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    source: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    external_id: Option<Option<String>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let before = contacts::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    let name = match input.name {
        Some(ref raw) => contact::normalize_name(raw).map_err(validation_err)?,
        None => before.name.as_str(),
    };
    let contact_type = input.contact_type.unwrap_or(before.contact_type);
    if !contact_type.is_vendor() && contact_type != before.contact_type {
        ap_ownership::guard(
            cx,
            GuardTarget::Contacts(&[before.id]),
            GuardAction::ContactDestructive,
            RecordingContext::for_command(cx.spec.name),
        )
        .await?;
    }
    let email = match input.email {
        Some(raw) => {
            contact::normalize_optional_text(raw.as_deref(), "email", MAX_EMAIL_CHARS).map_err(validation_err)?
        }
        None => before.email.clone(),
    };
    let email_recipients = match input.email_recipients {
        Some(ref raw) => contact::normalize_email_recipients(raw).map_err(validation_err)?,
        None => before.email_recipients.clone(),
    };
    let phone = match input.phone {
        Some(raw) => {
            contact::normalize_optional_text(raw.as_deref(), "phone", MAX_PHONE_CHARS).map_err(validation_err)?
        }
        None => before.phone.clone(),
    };
    let billing_address = match input.billing_address {
        Some(raw) => contact::normalize_billing_address(raw).map_err(validation_err)?,
        None => before.billing_address.clone(),
    };
    let tax_id = match input.tax_id {
        Some(raw) => {
            contact::normalize_optional_text(raw.as_deref(), "tax_id", MAX_TAX_ID_CHARS).map_err(validation_err)?
        }
        None => before.tax_id.clone(),
    };
    let is_1099_eligible = input.is_1099_eligible.unwrap_or(before.is_1099_eligible);
    let default_expense_account_id = input
        .default_expense_account_id
        .unwrap_or(before.default_expense_account_id);
    let source = match input.source {
        Some(raw) => {
            contact::normalize_optional_text(raw.as_deref(), "source", MAX_EXTERNAL_CHARS).map_err(validation_err)?
        }
        None => before.source.clone(),
    };
    let external_id = match input.external_id {
        Some(raw) => contact::normalize_optional_text(raw.as_deref(), "external_id", MAX_EXTERNAL_CHARS)
            .map_err(validation_err)?,
        None => before.external_id.clone(),
    };

    if default_expense_account_id != before.default_expense_account_id
        && let Some(acct_id) = default_expense_account_id
        && accounts::get_by_id(&mut cx.tx, acct_id).await?.is_none()
    {
        return Err(CommandError::refused(
            "account_not_found",
            "default expense account not found",
        ));
    }

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name.to_owned());
    record_change(&mut changes, "contact_type", &before.contact_type, &contact_type);
    record_change(&mut changes, "email", &before.email, &email);
    record_change(
        &mut changes,
        "email_recipients",
        &before.email_recipients,
        &email_recipients,
    );
    record_change(&mut changes, "phone", &before.phone, &phone);
    record_change(
        &mut changes,
        "billing_address",
        &before.billing_address,
        &billing_address,
    );
    // Never write raw tax_id into the event log; record masked before/after.
    if before.tax_id != tax_id {
        changes.insert(
            "tax_id".into(),
            json!({
                "from": contact::mask_optional_tax_id(before.tax_id.as_deref()),
                "to": contact::mask_optional_tax_id(tax_id.as_deref()),
            }),
        );
    }
    record_change(
        &mut changes,
        "is_1099_eligible",
        &before.is_1099_eligible,
        &is_1099_eligible,
    );
    record_change(
        &mut changes,
        "default_expense_account_id",
        &before.default_expense_account_id,
        &default_expense_account_id,
    );
    record_change(&mut changes, "source", &before.source, &source);
    record_change(&mut changes, "external_id", &before.external_id, &external_id);

    if changes.is_empty() {
        return Err(CommandError::NoChange("contact.update"));
    }

    let updated = contacts::update(
        &mut cx.tx,
        before.id,
        UpdateContact {
            name,
            contact_type,
            email: email.as_deref(),
            email_recipients: &email_recipients,
            phone: phone.as_deref(),
            billing_address: &billing_address,
            tax_id: tax_id.as_deref(),
            is_1099_eligible,
            default_expense_account_id,
            source: source.as_deref(),
            external_id: external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("contact"))?;

    let view = ContactView::from(&updated);
    cx.emit(
        "contact.updated",
        Some(updated.id),
        json!({ "contact_id": updated.id, "changes": changes }),
    )
    .await?;
    Ok(json!({ "contact": view }))
}

async fn archive(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = contacts::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;
    if before.archived_at.is_some() {
        return Err(CommandError::NoChange("contact.archive"));
    }

    let updated = contacts::set_archived(&mut cx.tx, before.id, Some(cx.now), cx.now)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    let view = ContactView::from(&updated);
    cx.emit(
        "contact.archived",
        Some(updated.id),
        json!({ "contact_id": updated.id, "archived_at": updated.archived_at }),
    )
    .await?;
    Ok(json!({ "contact": view }))
}

async fn unarchive(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = contacts::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;
    if before.archived_at.is_none() {
        return Err(CommandError::NoChange("contact.unarchive"));
    }

    let updated = contacts::set_archived(&mut cx.tx, before.id, None, cx.now)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    let view = ContactView::from(&updated);
    cx.emit(
        "contact.unarchived",
        Some(updated.id),
        json!({ "contact_id": updated.id }),
    )
    .await?;
    Ok(json!({ "contact": view }))
}

async fn delete(cx: &mut Cx<'_>, input: IdInput) -> Result<Value, CommandError> {
    let before = contacts::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    ap_ownership::guard(
        cx,
        GuardTarget::Contacts(&[before.id]),
        GuardAction::ContactDestructive,
        RecordingContext::for_command(cx.spec.name),
    )
    .await?;

    if contacts::is_in_use(&mut cx.tx, before.id).await? {
        return Err(contact_in_use_err());
    }

    let deleted = contacts::delete(&mut cx.tx, before.id).await.map_err(|e| match e {
        DeleteError::InUse => contact_in_use_err(),
        DeleteError::Db(err) => CommandError::Internal(err),
    })?;
    if !deleted {
        return Err(CommandError::NotFound("contact"));
    }

    cx.emit(
        "contact.deleted",
        Some(before.id),
        json!({
            "contact_id": before.id,
            "name": before.name,
            "contact_type": before.contact_type,
        }),
    )
    .await?;
    Ok(json!({ "deleted": true, "id": before.id }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DuplicatesInput {
    query: Option<String>,
    #[serde(rename = "type")]
    contact_type: Option<ContactType>,
    #[serde(default)]
    include_archived: bool,
    limit: Option<i64>,
}

/// Contact projection returned by `contact.duplicates` (and MCP `find_contacts`).
/// Intentionally omits `tax_id`.
#[derive(Serialize)]
struct DuplicateContactRow {
    id: Uuid,
    name: String,
    contact_type: ContactType,
    email: Option<String>,
    phone: Option<String>,
    source: Option<String>,
    external_id: Option<String>,
    archived: bool,
    ap_owner: ApOwner,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "match")]
    match_kind: Option<ContactMatch>,
    counts: BTreeMap<&'static str, u64>,
}

fn to_duplicate_row(
    c: &Contact,
    match_kind: Option<ContactMatch>,
    counts: BTreeMap<&'static str, u64>,
) -> DuplicateContactRow {
    DuplicateContactRow {
        id: c.id,
        name: c.name.clone(),
        contact_type: c.contact_type,
        email: c.email.clone(),
        phone: c.phone.clone(),
        source: c.source.clone(),
        external_id: c.external_id.clone(),
        archived: c.archived_at.is_some(),
        ap_owner: c.ap_owner,
        match_kind,
        counts,
    }
}

async fn duplicates(cx: &mut Cx<'_>, input: DuplicatesInput) -> Result<Value, CommandError> {
    let limit = match input.limit {
        None => contact::DUPLICATES_DEFAULT_LIMIT,
        Some(n) if (1..=contact::DUPLICATES_MAX_LIMIT as i64).contains(&n) => n as usize,
        Some(_) => {
            return Err(CommandError::Invalid(format!(
                "limit must be between 1 and {}",
                contact::DUPLICATES_MAX_LIMIT
            )));
        }
    };

    let trimmed_query = input.query.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(q) = trimmed_query {
        let mut found = contacts::search(
            &mut cx.tx,
            ContactFilter {
                contact_type: input.contact_type,
                include_archived: input.include_archived,
                query: Some(q),
            },
        )
        .await?;
        found.truncate(limit);

        let ids: Vec<Uuid> = found.iter().map(|(c, _)| c.id).collect();
        let mut counts_by_id = contacts::reference_counts_for_contacts(&mut cx.tx, &ids).await?;
        let rows: Vec<DuplicateContactRow> = found
            .iter()
            .map(|(c, match_kind)| {
                let counts = counts_by_id.remove(&c.id).unwrap_or_default();
                to_duplicate_row(c, Some(*match_kind), counts)
            })
            .collect();

        return Ok(json!({
            "query": q,
            "count": rows.len(),
            "contacts": rows,
        }));
    }

    let all = contacts::list(
        &mut cx.tx,
        ContactFilter {
            contact_type: input.contact_type,
            include_archived: input.include_archived,
            query: None,
        },
    )
    .await?;

    let candidates: Vec<DuplicateCandidate<'_>> = all
        .iter()
        .map(|c| DuplicateCandidate {
            id: c.id,
            name: c.name.as_str(),
        })
        .collect();
    let mut group_ids = contact::find_duplicate_groups(&candidates);
    group_ids.truncate(limit);

    let mut unique_ids = Vec::new();
    let mut seen = HashSet::new();
    for group in &group_ids {
        for &id in group {
            if seen.insert(id) {
                unique_ids.push(id);
            }
        }
    }

    let counts_by_id = contacts::reference_counts_for_contacts(&mut cx.tx, &unique_ids).await?;
    let by_id: HashMap<Uuid, &Contact> = all.iter().map(|c| (c.id, c)).collect();

    let groups: Vec<Vec<DuplicateContactRow>> = group_ids
        .into_iter()
        .map(|group| {
            group
                .into_iter()
                .filter_map(|id| {
                    let c = by_id.get(&id)?;
                    let counts = counts_by_id.get(&id).cloned().unwrap_or_default();
                    Some(to_duplicate_row(c, None, counts))
                })
                .collect()
        })
        .collect();

    Ok(json!({
        "count": groups.len(),
        "duplicate_groups": groups,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeInput {
    survivor_contact_id: Uuid,
    merged_contact_id: Uuid,
}

fn format_external_label(source: Option<&str>, external_id: Option<&str>) -> String {
    match (
        source.map(str::trim).filter(|s| !s.is_empty()),
        external_id.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(s), Some(ext)) => format!("{s}: {ext}"),
        (Some(s), None) => s.to_owned(),
        (None, Some(ext)) => ext.to_owned(),
        (None, None) => "external".to_owned(),
    }
}

async fn merge(cx: &mut Cx<'_>, input: MergeInput) -> Result<Value, CommandError> {
    let ids = if input.survivor_contact_id == input.merged_contact_id {
        vec![input.survivor_contact_id]
    } else {
        vec![input.survivor_contact_id, input.merged_contact_id]
    };

    let locked = contacts::get_many_for_update(&mut cx.tx, &ids).await?;
    let by_id: HashMap<Uuid, Contact> = locked.into_iter().map(|c| (c.id, c)).collect();

    let survivor = by_id
        .get(&input.survivor_contact_id)
        .cloned()
        .ok_or(CommandError::NotFound("contact"))?;
    let merged = by_id
        .get(&input.merged_contact_id)
        .cloned()
        .ok_or(CommandError::NotFound("contact"))?;

    if survivor.id == merged.id {
        return Err(CommandError::refused(
            "same_contact",
            "cannot merge a contact into itself",
        ));
    }

    ap_ownership::guard(
        cx,
        GuardTarget::Contacts(&[survivor.id, merged.id]),
        GuardAction::ContactDestructive,
        RecordingContext::for_command(cx.spec.name),
    )
    .await?;

    if contact::is_externally_sourced(merged.source.as_deref(), merged.external_id.as_deref()) {
        let ext_label = format_external_label(merged.source.as_deref(), merged.external_id.as_deref());
        let hint = if contact::is_externally_sourced(survivor.source.as_deref(), survivor.external_id.as_deref()) {
            "both contacts are externally sourced — they are two upstream records, not one; fix it upstream".to_owned()
        } else {
            format!(
                "swap the direction: keep {} and merge {} into it",
                merged.id, survivor.id
            )
        };
        return Err(CommandError::refused(
            "external_contact_would_be_destroyed",
            format!(
                "{} ({}) is an externally-sourced record ({}); the sync would recreate it and the books would split again. Hint: {}",
                merged.name, merged.id, ext_label, hint
            ),
        ));
    }

    let move_summary = contacts::move_references(&mut cx.tx, survivor.id, merged.id, cx.now).await?;

    let survivor_profile = MergeProfile {
        email: survivor.email.clone(),
        phone: survivor.phone.clone(),
        tax_id: survivor.tax_id.clone(),
        default_expense_account_id: survivor.default_expense_account_id,
        billing_address: survivor.billing_address.clone(),
        is_1099_eligible: survivor.is_1099_eligible,
    };
    let merged_profile = MergeProfile {
        email: merged.email.clone(),
        phone: merged.phone.clone(),
        tax_id: merged.tax_id.clone(),
        default_expense_account_id: merged.default_expense_account_id,
        billing_address: merged.billing_address.clone(),
        is_1099_eligible: merged.is_1099_eligible,
    };
    let fill_plan = contact::plan_merge_fills(&survivor_profile, &merged_profile);

    let survivor_after = if fill_plan.fills.is_empty() {
        survivor
    } else {
        contacts::apply_merge_fields(&mut cx.tx, survivor.id, &fill_plan.merged_profile, cx.now)
            .await?
            .ok_or(CommandError::NotFound("contact"))?
    };

    let deleted = contacts::delete(&mut cx.tx, merged.id).await.map_err(|e| match e {
        DeleteError::InUse => CommandError::Internal(anyhow::anyhow!(
            "merged contact {} still referenced after moving all CONTACT_REFERENCES tables",
            merged.id
        )),
        DeleteError::Db(err) => CommandError::Internal(err),
    })?;
    if !deleted {
        return Err(CommandError::NotFound("contact"));
    }

    // ContactView always masks tax_id (last 4 only), keeping raw tax_id out of
    // both the command response and the append-only event log.
    let survivor_view = ContactView::from(&survivor_after);
    let merged_view = ContactView::from(&merged);
    cx.emit(
        "contact.merged",
        Some(survivor_after.id),
        json!({
            "survivor_contact_id": survivor_after.id,
            "merged_contact_id": merged.id,
            "survivor": &survivor_view,
            "merged": &merged_view,
            "moves": &move_summary.moves,
            "dropped_as_duplicate": &move_summary.dropped_as_duplicate,
            "closed_period_moves": &move_summary.closed_period_moves,
            "fills": &fill_plan.fills,
        }),
    )
    .await?;

    Ok(json!({
        "survivor": survivor_view,
        "merged": merged_view,
        "moves": move_summary.moves,
        "dropped_as_duplicate": move_summary.dropped_as_duplicate,
        "closed_period_moves": move_summary.closed_period_moves,
        "fills": fill_plan.fills,
    }))
}

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}

// ── Public v1 API external lookup & upsert (#84) ──────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetByExternalIdInput {
    external_id: String,
}

async fn get_by_external_id(cx: &mut Cx<'_>, input: GetByExternalIdInput) -> Result<Value, CommandError> {
    let ext = contact::normalize_optional_text(Some(&input.external_id), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?
        .ok_or_else(|| CommandError::Invalid("external_id must not be blank".into()))?;
    let c = contacts::get_by_external_id(&mut cx.tx, &ext)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;
    Ok(json!({ "contact": ContactView::from(&c) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpsertByExternalInput {
    external_source: String,
    external_id: String,
    name: Option<String>,
    contact_type: Option<ContactType>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    email: Option<Option<String>>,
    email_recipients: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    phone: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    billing_address: Option<Option<Value>>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    tax_id: Option<Option<String>>,
    is_1099_eligible: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_patch")]
    default_expense_account_id: Option<Option<Uuid>>,
}

async fn apply_upsert_update(
    cx: &mut Cx<'_>,
    before: Contact,
    input: &UpsertByExternalInput,
) -> Result<Value, CommandError> {
    let name = match input.name {
        Some(ref raw) => contact::normalize_name(raw).map_err(validation_err)?,
        None => before.name.as_str(),
    };
    // Never change contact_type on an existing synced contact.
    let contact_type = before.contact_type;
    let email = match input.email {
        Some(ref raw) => {
            contact::normalize_optional_text(raw.as_deref(), "email", MAX_EMAIL_CHARS).map_err(validation_err)?
        }
        None => before.email.clone(),
    };
    let email_recipients = match input.email_recipients {
        Some(ref raw) => contact::normalize_email_recipients(raw).map_err(validation_err)?,
        None => before.email_recipients.clone(),
    };
    let phone = match input.phone {
        Some(ref raw) => {
            contact::normalize_optional_text(raw.as_deref(), "phone", MAX_PHONE_CHARS).map_err(validation_err)?
        }
        None => before.phone.clone(),
    };
    let billing_address = match input.billing_address {
        Some(ref raw) => contact::normalize_billing_address(raw.clone()).map_err(validation_err)?,
        None => before.billing_address.clone(),
    };
    let tax_id = match input.tax_id {
        Some(ref raw) => {
            contact::normalize_optional_text(raw.as_deref(), "tax_id", MAX_TAX_ID_CHARS).map_err(validation_err)?
        }
        None => before.tax_id.clone(),
    };
    let is_1099_eligible = input.is_1099_eligible.unwrap_or(before.is_1099_eligible);
    let default_expense_account_id = input
        .default_expense_account_id
        .unwrap_or(before.default_expense_account_id);

    if default_expense_account_id != before.default_expense_account_id
        && let Some(acct_id) = default_expense_account_id
        && accounts::get_by_id(&mut cx.tx, acct_id).await?.is_none()
    {
        return Err(CommandError::refused(
            "account_not_found",
            "default expense account not found",
        ));
    }

    let mut changes = Map::new();
    record_change(&mut changes, "name", &before.name, &name.to_owned());
    record_change(&mut changes, "email", &before.email, &email);
    record_change(
        &mut changes,
        "email_recipients",
        &before.email_recipients,
        &email_recipients,
    );
    record_change(&mut changes, "phone", &before.phone, &phone);
    record_change(
        &mut changes,
        "billing_address",
        &before.billing_address,
        &billing_address,
    );
    if before.tax_id != tax_id {
        changes.insert(
            "tax_id".into(),
            json!({
                "from": contact::mask_optional_tax_id(before.tax_id.as_deref()),
                "to": contact::mask_optional_tax_id(tax_id.as_deref()),
            }),
        );
    }
    record_change(
        &mut changes,
        "is_1099_eligible",
        &before.is_1099_eligible,
        &is_1099_eligible,
    );
    record_change(
        &mut changes,
        "default_expense_account_id",
        &before.default_expense_account_id,
        &default_expense_account_id,
    );

    if changes.is_empty() {
        let view = ContactView::from(&before);
        cx.emit(
            "contact.upsert_unchanged",
            Some(before.id),
            json!({
                "contact_id": before.id,
                "external_source": before.source,
                "external_id": before.external_id,
            }),
        )
        .await?;
        return Ok(json!({ "contact": view, "created": false }));
    }

    let updated = contacts::update(
        &mut cx.tx,
        before.id,
        UpdateContact {
            name,
            contact_type,
            email: email.as_deref(),
            email_recipients: &email_recipients,
            phone: phone.as_deref(),
            billing_address: &billing_address,
            tax_id: tax_id.as_deref(),
            is_1099_eligible,
            default_expense_account_id,
            source: before.source.as_deref(),
            external_id: before.external_id.as_deref(),
        },
        cx.now,
    )
    .await
    .map_err(write_err)?
    .ok_or(CommandError::NotFound("contact"))?;

    let view = ContactView::from(&updated);
    cx.emit(
        "contact.updated",
        Some(updated.id),
        json!({ "contact_id": updated.id, "changes": changes }),
    )
    .await?;
    Ok(json!({ "contact": view, "created": false }))
}

async fn upsert_by_external(cx: &mut Cx<'_>, input: UpsertByExternalInput) -> Result<Value, CommandError> {
    let source = contact::normalize_optional_text(Some(&input.external_source), "external_source", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?
        .ok_or_else(|| CommandError::Invalid("external_source must not be blank".into()))?;
    let external_id = contact::normalize_optional_text(Some(&input.external_id), "external_id", MAX_EXTERNAL_CHARS)
        .map_err(validation_err)?
        .ok_or_else(|| CommandError::Invalid("external_id must not be blank".into()))?;

    if let Some(existing) =
        contacts::get_by_source_and_external_id_for_update(&mut cx.tx, &source, &external_id).await?
    {
        return apply_upsert_update(cx, existing, &input).await;
    }

    // Creating requires explicit contact_type (never default silently).
    let Some(contact_type) = input.contact_type else {
        return Err(CommandError::refused(
            "CONTACT_TYPE_REQUIRED",
            "contact_type is required when creating a contact (vendor, customer, or both)",
        ));
    };

    let raw_name = input
        .name
        .as_deref()
        .ok_or_else(|| CommandError::Invalid("name is required when creating a contact".into()))?;
    let name = contact::normalize_name(raw_name).map_err(validation_err)?;
    let email = match input.email {
        Some(ref raw) => {
            contact::normalize_optional_text(raw.as_deref(), "email", MAX_EMAIL_CHARS).map_err(validation_err)?
        }
        None => None,
    };
    let email_recipients = match input.email_recipients {
        Some(ref raw) => contact::normalize_email_recipients(raw).map_err(validation_err)?,
        None => Vec::new(),
    };
    let phone = match input.phone {
        Some(ref raw) => {
            contact::normalize_optional_text(raw.as_deref(), "phone", MAX_PHONE_CHARS).map_err(validation_err)?
        }
        None => None,
    };
    let billing_address = match input.billing_address {
        Some(ref raw) => contact::normalize_billing_address(raw.clone()).map_err(validation_err)?,
        None => json!({}),
    };
    let tax_id = match input.tax_id {
        Some(ref raw) => {
            contact::normalize_optional_text(raw.as_deref(), "tax_id", MAX_TAX_ID_CHARS).map_err(validation_err)?
        }
        None => None,
    };
    let is_1099_eligible = input.is_1099_eligible.unwrap_or(false);
    let default_expense_account_id = input.default_expense_account_id.flatten();

    if let Some(acct_id) = default_expense_account_id
        && accounts::get_by_id(&mut cx.tx, acct_id).await?.is_none()
    {
        return Err(CommandError::refused(
            "account_not_found",
            "default expense account not found",
        ));
    }

    match contacts::create_in_savepoint(
        &mut cx.tx,
        cx.company_id,
        NewContact {
            name,
            contact_type,
            email: email.as_deref(),
            email_recipients: &email_recipients,
            phone: phone.as_deref(),
            billing_address: &billing_address,
            tax_id: tax_id.as_deref(),
            is_1099_eligible,
            default_expense_account_id,
            source: Some(&source),
            external_id: Some(&external_id),
        },
        cx.now,
    )
    .await
    {
        Ok(created) => {
            let view = ContactView::from(&created);
            // Outbound `books.contact.created` webhooks are dispatched post-commit from
            // this committed `contact.created` event row (`webhook_worker`).
            cx.emit(
                "contact.created",
                Some(created.id),
                json!({
                    "contact": &view,
                    "contact_id": created.id,
                    "external_source": created.source,
                    "external_id": created.external_id,
                }),
            )
            .await?;
            Ok(json!({ "contact": view, "created": true }))
        }
        Err(WriteError::DuplicateExternalId) => {
            // Concurrent insert of the same (source, external_id): re-lock and update.
            if let Some(existing) =
                contacts::get_by_source_and_external_id_for_update(&mut cx.tx, &source, &external_id).await?
            {
                return apply_upsert_update(cx, existing, &input).await;
            }
            Err(CommandError::conflict_with(
                "EXTERNAL_ID_TAKEN",
                format!("external_id {external_id} already belongs to a different source in this entity"),
                Map::new(),
            ))
        }
        Err(e) => Err(write_err(e)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetApOwnershipInput {
    id: Uuid,
    ap_owner: ApOwner,
    payvy_inbound_address: Option<String>,
}

async fn ensure_ap_ownership_admin(cx: &mut Cx<'_>) -> Result<Uuid, CommandError> {
    let Actor::Person { person_id } = *cx.actor else {
        return Err(CommandError::PersonOnly("contact.set_ap_ownership"));
    };
    if !matches!(cx.role, Some(Role::Owner | Role::Admin)) {
        return Err(ap_ownership::map_err(ApOwnershipError::AdminRequired));
    }
    if cx.hosted
        && let Some(company) = access::get_company(&mut cx.tx, cx.company_id).await?
        && let Some(org_id) = company.organisation_id
    {
        let person = access::get_person(&mut cx.tx, person_id)
            .await?
            .ok_or_else(|| ap_ownership::map_err(ApOwnershipError::AdminRequired))?;
        let org_client = cx
            .organisations
            .as_ref()
            .ok_or(CommandError::OrganisationsUnavailable)?;
        let membership = org_client
            .membership(&person.subject, org_id, cx.now)
            .await
            .map_err(|err| {
                tracing::error!(
                    error = %err,
                    organisation_id = %org_id,
                    "organisations membership check failed during ap ownership switch"
                );
                CommandError::OrganisationsUnavailable
            })?;
        let is_direct_workspace_admin = membership
            .filter(|m| m.app_enabled)
            .is_some_and(|m| m.role.can_manage_companies());
        if !is_direct_workspace_admin {
            return Err(ap_ownership::map_err(ApOwnershipError::AdminRequired));
        }
    }
    Ok(person_id)
}

async fn set_ap_ownership(cx: &mut Cx<'_>, input: SetApOwnershipInput) -> Result<Value, CommandError> {
    let actor_person_id = ensure_ap_ownership_admin(cx).await?;

    // Lock the contact row first, then company_settings, matching the shared
    // boundary lock order used by guarded AP mutations.
    let contact = contacts::get_for_update(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    if !contact.contact_type.is_vendor() {
        return Err(ap_ownership::map_err(ApOwnershipError::VendorRequired));
    }

    let current_settings = settings::lock_or_create_for_update(&mut cx.tx, cx.company_id, cx.now).await?;

    let has_pending_vendor_payments = if input.ap_owner == ApOwner::Payvy {
        vendor_payments::has_pending_for_contact(&mut cx.tx, contact.id).await?
    } else {
        false
    };

    let (has_open_payvy_bills, has_uncleared_payvy_payments) =
        if contact.ap_owner == ApOwner::Payvy && input.ap_owner == ApOwner::Visibooks {
            let open_bills = bills::has_open_payvy_bills_for_contact(&mut cx.tx, contact.id).await?;
            let uncleared_payments =
                vendor_payments::has_uncleared_payvy_payments_for_contact(&mut cx.tx, contact.id).await?;
            (open_bills, uncleared_payments)
        } else {
            (false, false)
        };

    let decision = domain_ap::evaluate_switch(&SwitchPreconditions {
        contact_type: contact.contact_type,
        current_owner: contact.ap_owner,
        target_owner: input.ap_owner,
        configured_inbound_domain: cx.payvy_inbound_domain,
        existing_inbound_address: current_settings.payvy_inbound_address.as_deref(),
        requested_inbound_address: input.payvy_inbound_address.as_deref(),
        has_pending_vendor_payments,
        has_open_payvy_bills,
        has_uncleared_payvy_payments,
    })
    .map_err(ap_ownership::map_err)?;

    if !decision.owner_changed && !decision.inbound_address_changed {
        return Err(CommandError::NoChange("contact.set_ap_ownership"));
    }

    let before_owner = contact.ap_owner;

    if decision.inbound_address_changed {
        settings::set_payvy_inbound_address(
            &mut cx.tx,
            cx.company_id,
            decision.effective_inbound_address.as_deref(),
            cx.now,
        )
        .await?;
    }

    let updated = if decision.owner_changed {
        contacts::set_ap_owner(&mut cx.tx, contact.id, input.ap_owner, cx.now)
            .await?
            .ok_or(CommandError::NotFound("contact"))?
    } else {
        contact
    };

    let view = ContactView::from(&updated);
    cx.emit(
        "vendor_ap_owner_changed",
        Some(updated.id),
        json!({
            "contact_id": updated.id,
            "actor_id": actor_person_id,
            "previous": before_owner.as_str(),
            "ap_owner": updated.ap_owner.as_str(),
            "payvy_inbound_address": decision.effective_inbound_address,
        }),
    )
    .await?;

    Ok(json!({
        "contact": view,
        "payvy_inbound_address": decision.effective_inbound_address,
    }))
}

// ── Learned sender addresses & sender resolution (#101) ───────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LearnSenderAddressInput {
    contact_id: Uuid,
    address: String,
}

async fn learn_sender_address(cx: &mut Cx<'_>, input: LearnSenderAddressInput) -> Result<Value, CommandError> {
    let address = normalize_sender_address(&input.address)
        .ok_or_else(|| CommandError::Invalid("address must contain a valid email address".into()))?;

    // Taken before any read so the forwarder check and the multi-vendor count
    // below see every learner of this address that committed before us.
    sender_resolution::lock_address_for_learning(&mut cx.tx, cx.company_id, &address).await?;

    let contact = contacts::get_by_id(&mut cx.tx, input.contact_id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

    if !contact.contact_type.is_vendor() {
        return Err(CommandError::refused(
            "not_a_vendor",
            "sender addresses can only be learned for vendor or dual-sided contacts",
        ));
    }

    if contact.archived_at.is_some() {
        return Err(CommandError::refused(
            "contact_archived",
            format!(
                "contact '{}' is archived and cannot learn sender addresses",
                contact.name
            ),
        ));
    }

    if sender_resolution::is_company_member_email(&mut cx.tx, cx.company_id, &address).await? {
        return Err(CommandError::refused(
            "own_user_address",
            "cannot learn a company member's email address as a vendor sender",
        ));
    }

    if sender_resolution::is_forwarder(&mut cx.tx, &address).await? {
        return Err(CommandError::refused(
            "sender_is_forwarder",
            "this address is marked as a forwarder and cannot be learned for a single vendor",
        ));
    }

    if contact.email.as_deref().and_then(normalize_sender_address).as_deref() == Some(address.as_str()) {
        return Err(CommandError::NoChange("contact.learn_sender_address"));
    }

    let learned = sender_resolution::insert_learned_address(&mut cx.tx, cx.company_id, contact.id, &address, cx.now)
        .await?
        .ok_or(CommandError::NoChange("contact.learn_sender_address"))?;

    let distinct_vendors =
        sender_resolution::count_distinct_contacts_with_learned_address(&mut cx.tx, &address).await?;
    let mut marked_as_forwarder = false;
    if distinct_vendors >= 2 {
        marked_as_forwarder = true;
        if let Some(fwd) = sender_resolution::auto_mark_forwarder(&mut cx.tx, cx.company_id, &address, cx.now).await? {
            cx.emit(
                "sender_forwarder.auto_marked",
                Some(fwd.id),
                json!({
                    "forwarder_id": fwd.id,
                    "address": fwd.address,
                    "source": fwd.source,
                    "triggering_contact_id": contact.id,
                }),
            )
            .await?;
        }
    }

    cx.emit(
        "contact.sender_address_learned",
        Some(contact.id),
        json!({
            "sender_address_id": learned.id,
            "contact_id": contact.id,
            "contact_name": contact.name,
            "address": learned.address,
            "marked_as_forwarder": marked_as_forwarder,
        }),
    )
    .await?;

    Ok(json!({
        "sender_address": learned,
        "marked_as_forwarder": marked_as_forwarder,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListSenderAddressesInput {
    contact_id: Option<Uuid>,
}

async fn list_sender_addresses(cx: &mut Cx<'_>, input: ListSenderAddressesInput) -> Result<Value, CommandError> {
    if let Some(cid) = input.contact_id
        && contacts::get_by_id(&mut cx.tx, cid).await?.is_none()
    {
        return Err(CommandError::NotFound("contact"));
    }

    let rows = sender_resolution::list_learned_addresses(&mut cx.tx, input.contact_id).await?;
    Ok(json!({ "sender_addresses": rows }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveSenderAddressInput {
    contact_id: Uuid,
    address: String,
}

async fn remove_sender_address(cx: &mut Cx<'_>, input: RemoveSenderAddressInput) -> Result<Value, CommandError> {
    let address = normalize_sender_address(&input.address)
        .ok_or_else(|| CommandError::Invalid("address must contain a valid email address".into()))?;

    if contacts::get_by_id(&mut cx.tx, input.contact_id).await?.is_none() {
        return Err(CommandError::NotFound("contact"));
    }

    let removed = sender_resolution::remove_learned_address(&mut cx.tx, input.contact_id, &address).await?;
    if !removed {
        return Err(CommandError::NotFound("sender_address"));
    }

    cx.emit(
        "contact.sender_address_removed",
        Some(input.contact_id),
        json!({
            "contact_id": input.contact_id,
            "address": address,
        }),
    )
    .await?;

    Ok(json!({
        "removed": true,
        "contact_id": input.contact_id,
        "address": address,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveSenderInput {
    from: String,
}

async fn resolve_sender(cx: &mut Cx<'_>, input: ResolveSenderInput) -> Result<Value, CommandError> {
    let normalized_address = normalize_sender_address(&input.from);
    let resolution = sender_resolution::resolve(&mut cx.tx, &input.from).await?;

    let resolved_contact = match resolution {
        SenderResolution::Resolved(cid) => contacts::get_by_id(&mut cx.tx, cid).await?,
        SenderResolution::Shared | SenderResolution::Forwarder | SenderResolution::Unknown => None,
    };

    Ok(json!({
        "normalized_address": normalized_address,
        "outcome": resolution.outcome_str(),
        "contact_id": resolution.contact_id(),
        "contact_name": resolved_contact.as_ref().map(|c| c.name.as_str()),
        "ap_owner": resolved_contact.as_ref().map(|c| c.ap_owner),
    }))
}
