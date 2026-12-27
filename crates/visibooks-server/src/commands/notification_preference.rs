//! Per-user notification preference commands (`notification_preference.get`,
//! `notification_preference.update`) for the signed-in person only (issue #111).
//!
//! Agent keys and system actors are refused; callers can never read or modify
//! another person's preferences.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;
use visibooks_domain::notification::{CATALOGUE, DigestFrequency, NotificationChannel, NotificationType};
use visibooks_store::notifications as store_notif;

use super::{CommandError, Cx, parse};
use crate::Actor;

pub async fn run(cx: &mut Cx<'_>, name: &str, input: Value) -> Result<Value, CommandError> {
    match name {
        "notification_preference.get" => get(cx, parse(input)?).await,
        "notification_preference.update" => update(cx, parse(input)?).await,
        _ => Err(CommandError::Unknown(name.to_owned())),
    }
}

fn require_person(actor: &Actor, command: &'static str) -> Result<Uuid, CommandError> {
    match *actor {
        Actor::Person { person_id } => Ok(person_id),
        Actor::Agent { .. } | Actor::System => Err(CommandError::PersonOnly(command)),
    }
}

#[derive(Debug, Clone, Serialize)]
struct PreferenceEntryView {
    notification_type: NotificationType,
    channel: NotificationChannel,
    enabled: bool,
    default_enabled: bool,
    overridden: bool,
}

async fn load_effective_view(cx: &mut Cx<'_>, person_id: Uuid) -> Result<Value, CommandError> {
    let settings = store_notif::get_settings(&mut cx.tx, person_id).await?;
    let email_enabled = settings.as_ref().map(|s| s.email_enabled).unwrap_or(true);
    let digest_frequency = settings
        .as_ref()
        .map(|s| s.digest_frequency)
        .unwrap_or(DigestFrequency::Off);
    let overrides = store_notif::list_preferences_for_person(&mut cx.tx, person_id).await?;

    let preferences: Vec<PreferenceEntryView> = CATALOGUE
        .iter()
        .map(|entry| {
            let override_val = overrides.get(&(entry.notification_type, entry.channel)).copied();
            PreferenceEntryView {
                notification_type: entry.notification_type,
                channel: entry.channel,
                enabled: override_val.unwrap_or(entry.default_enabled),
                default_enabled: entry.default_enabled,
                overridden: override_val.is_some(),
            }
        })
        .collect();

    Ok(json!({
        "person_id": person_id,
        "company_id": cx.company_id,
        "email_enabled": email_enabled,
        "digest_frequency": digest_frequency,
        "preferences": preferences,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

async fn get(cx: &mut Cx<'_>, _input: EmptyInput) -> Result<Value, CommandError> {
    let person_id = require_person(cx.actor, "notification_preference.get")?;
    load_effective_view(cx, person_id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreferencePatch {
    notification_type: NotificationType,
    channel: NotificationChannel,
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    email_enabled: Option<bool>,
    digest_frequency: Option<DigestFrequency>,
    preferences: Option<Vec<PreferencePatch>>,
}

async fn update(cx: &mut Cx<'_>, input: UpdateInput) -> Result<Value, CommandError> {
    let person_id = require_person(cx.actor, "notification_preference.update")?;

    // Validate all requested (notification_type, channel) pairs against the
    // fixed domain catalogue before making any database write.
    let mut deduped_patches: HashMap<(NotificationType, NotificationChannel), bool> = HashMap::new();
    if let Some(ref items) = input.preferences {
        for item in items {
            if !item.notification_type.supports_channel(item.channel) {
                return Err(CommandError::refused(
                    "unsupported_notification_channel",
                    format!(
                        "notification type '{}' does not support channel '{}'",
                        item.notification_type, item.channel
                    ),
                ));
            }
            deduped_patches.insert((item.notification_type, item.channel), item.enabled);
        }
    }

    let current_settings = store_notif::get_settings(&mut cx.tx, person_id).await?;
    let prev_email_enabled = current_settings.as_ref().map(|s| s.email_enabled).unwrap_or(true);
    let prev_digest_frequency = current_settings
        .as_ref()
        .map(|s| s.digest_frequency)
        .unwrap_or(DigestFrequency::Off);
    let current_overrides = store_notif::list_preferences_for_person(&mut cx.tx, person_id).await?;

    let next_email_enabled = input.email_enabled.unwrap_or(prev_email_enabled);
    let next_digest_frequency = input.digest_frequency.unwrap_or(prev_digest_frequency);
    let settings_changed = next_email_enabled != prev_email_enabled || next_digest_frequency != prev_digest_frequency;

    let mut changed_prefs = Vec::new();
    for entry in CATALOGUE {
        let key = (entry.notification_type, entry.channel);
        if let Some(&desired) = deduped_patches.get(&key) {
            let current_effective = current_overrides.get(&key).copied().unwrap_or(entry.default_enabled);
            if desired != current_effective {
                changed_prefs.push((entry.notification_type, entry.channel, current_effective, desired));
            }
        }
    }

    if !settings_changed && changed_prefs.is_empty() {
        return Err(CommandError::NoChange("notification_preference.update"));
    }

    if settings_changed {
        store_notif::upsert_settings(
            &mut cx.tx,
            cx.company_id,
            person_id,
            next_email_enabled,
            next_digest_frequency,
            cx.now,
        )
        .await?;
    }

    for &(nt, ch, _, enabled) in &changed_prefs {
        store_notif::upsert_preference(&mut cx.tx, cx.company_id, person_id, nt, ch, enabled, cx.now).await?;
    }

    let changed_json: Vec<Value> = changed_prefs
        .iter()
        .map(|(nt, ch, from, to)| {
            json!({
                "notification_type": nt,
                "channel": ch,
                "from": from,
                "to": to,
            })
        })
        .collect();

    cx.emit(
        "notification_preference.updated",
        Some(person_id),
        json!({
            "person_id": person_id,
            "email_enabled": { "from": prev_email_enabled, "to": next_email_enabled },
            "digest_frequency": { "from": prev_digest_frequency, "to": next_digest_frequency },
            "preferences": changed_json,
        }),
    )
    .await?;

    load_effective_view(cx, person_id).await
}
