use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;
use visibooks_domain::contact::{
    self, ContactJournalLineInput, ContactType, ContactValidationError, MAX_EMAIL_CHARS, MAX_EXTERNAL_CHARS,
    MAX_PHONE_CHARS, MAX_TAX_ID_CHARS,
};
use visibooks_store::accounts;
use visibooks_store::contacts::{self, Contact, ContactFilter, DeleteError, NewContact, UpdateContact, WriteError};

use super::{CommandError, Cx, parse};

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
    let rows = contacts::list(
        &mut cx.tx,
        ContactFilter {
            contact_type: input.contact_type,
            include_archived: input.include_archived,
            query: input.query.as_deref(),
        },
    )
    .await?;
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

    Ok(json!({
        "contact": ContactView::from(&c),
        "summary": summary,
        "recent_lines": posted_lines,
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
    cx.emit("contact.created", Some(created.id), json!({ "contact": &view }))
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
    let before = contacts::get_by_id(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;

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

fn record_change<T: PartialEq + Serialize>(changes: &mut Map<String, Value>, field: &str, before: &T, after: &T) {
    if before != after {
        changes.insert(field.to_owned(), json!({ "from": before, "to": after }));
    }
}
