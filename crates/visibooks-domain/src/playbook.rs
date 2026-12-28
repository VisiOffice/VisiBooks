//! Per-company playbook: pure view assembly over owner rulings
//! (`business_contexts`), active categorization rules (`categorization_rules` +
//! `rule_versions`), and automation policies (`company_settings` +
//! `mutation_policy`), plus validation for proposed one-line playbook rulings
//! (issue #277).
//!
//! No I/O, no clock, no database. The playbook has no store of its own; it is a
//! deterministic, versioned read view over existing records.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::Cents;
use crate::business_context::AnswerSource;
use crate::mutation_policy::{
    AGENT_APPROVAL_POLICY_NAME, AGENT_APPROVAL_POLICY_VERSION, AGENT_APPROVAL_V1, AGENT_CAT_POLICY_NAME,
    AGENT_CAT_POLICY_VERSION, AGENT_CAT_V1, AUTO_CAT_MIN_PRIOR_BOOKINGS, AUTO_CAT_POLICY_NAME, AUTO_CAT_POLICY_VERSION,
    AUTO_CAT_V1,
};
use crate::rule::{AmountMatch, RuleAction, canonical_json_sha256};

/// Minimum length (after trimming) of a proposed one-line playbook ruling.
pub const RULING_MIN_LEN: usize = 5;

/// Maximum length (after trimming) of a proposed one-line playbook ruling.
pub const RULING_MAX_LEN: usize = 500;

/// Default number of history entries returned by `business_context.playbook`.
pub const DEFAULT_HISTORY_LIMIT: usize = 50;

/// Maximum number of history entries returned by `business_context.playbook`.
pub const MAX_HISTORY_LIMIT: usize = 200;

/// Company settings keys that represent automation policies in the playbook.
pub const AUTOMATION_POLICY_SETTING_KEYS: &[&str] = &[
    "autopilot_enabled",
    "ai_enabled",
    "ai_categorization_enabled",
    "ai_narratives_enabled",
    "recurring_auto_post_enabled",
    "transfer_match_window_days",
    "auto_send_on_post",
    "segmentation_enabled",
    "require_full_classification",
];

/// Domain errors for proposed playbook rulings.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlaybookError {
    #[error("playbook ruling must be a single line (no line breaks)")]
    MustBeOneLine,

    #[error("playbook ruling must be between {RULING_MIN_LEN} and {RULING_MAX_LEN} characters (got {actual})")]
    InvalidLength { actual: usize },
}

impl PlaybookError {
    pub const fn code(&self) -> &'static str {
        match self {
            PlaybookError::MustBeOneLine => "ruling_must_be_one_line",
            PlaybookError::InvalidLength { .. } => "invalid_ruling",
        }
    }
}

/// Validates and trims a proposed one-line playbook ruling:
/// - rejects embedded `\n` or `\r`
/// - trims outer whitespace
/// - enforces `5..=500` Unicode scalar values
pub fn validate_playbook_ruling(raw: &str) -> Result<String, PlaybookError> {
    if raw.contains('\n') || raw.contains('\r') {
        return Err(PlaybookError::MustBeOneLine);
    }
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if !(RULING_MIN_LEN..=RULING_MAX_LEN).contains(&len) {
        return Err(PlaybookError::InvalidLength { actual: len });
    }
    Ok(trimmed.to_owned())
}

/// Formats a non-negative `Cents` value as `$dollars.cc` using integer math only
/// (never floats).
pub fn format_cents_dollars(amount: Cents) -> String {
    let abs = amount.0.unsigned_abs();
    let dollars = abs / 100;
    let cents = abs % 100;
    if amount.0 < 0 {
        format!("-${dollars}.{cents:02}")
    } else {
        format!("${dollars}.{cents:02}")
    }
}

/// Maps a `business_contexts.context_key` to a `(topic_slug, topic_title)` pair.
pub fn topic_for_context_key(context_key: &str) -> (String, String) {
    let key = context_key.trim().to_ascii_lowercase();
    let Some((prefix, _rest)) = key.split_once(':') else {
        return ("general".to_owned(), "General Rulings".to_owned());
    };
    match prefix {
        "categorization" | "category" | "rule" => ("categorization".to_owned(), "Categorization".to_owned()),
        "automation" | "policy" | "policies" => ("automation_policies".to_owned(), "Automation Policies".to_owned()),
        "merchant" | "merchants" | "vendor" | "vendors" => ("merchants".to_owned(), "Merchants & Vendors".to_owned()),
        "tax" | "taxes" => ("tax".to_owned(), "Tax".to_owned()),
        "payroll" => ("payroll".to_owned(), "Payroll".to_owned()),
        "inventory" => ("inventory".to_owned(), "Inventory".to_owned()),
        "billing" | "invoice" | "invoices" | "ar" => ("billing".to_owned(), "Billing & Receivables".to_owned()),
        "ap" | "bill" | "bills" => ("payables".to_owned(), "Bills & Payables".to_owned()),
        other => {
            let mut chars = other.chars();
            let title = match chars.next() {
                Some(first) => {
                    let rest: String = chars.map(|c| if c == '_' || c == '-' { ' ' } else { c }).collect();
                    format!("{}{rest}", first.to_ascii_uppercase())
                }
                None => "General Rulings".to_owned(),
            };
            (other.to_owned(), title)
        }
    }
}

fn topic_sort_rank(slug: &str) -> (u8, &str) {
    match slug {
        "automation_policies" => (0, slug),
        "categorization" => (1, slug),
        "merchants" => (2, slug),
        "general" => (250, slug),
        _ => (10, slug),
    }
}

fn ensure_sentence_period(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.ends_with('.') || trimmed.ends_with('!') || trimmed.ends_with('?') {
        trimmed.to_owned()
    } else {
        format!("{trimmed}.")
    }
}

/// Segment label for rendering a categorization rule in plain sentences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlaybookSegmentLabel {
    pub segment_type_id: Uuid,
    pub segment_type_name: String,
    pub segment_id: Uuid,
    pub segment_name: String,
}

/// Active categorization rule input for playbook assembly.
#[derive(Debug, Clone)]
pub struct PlaybookRuleInput {
    pub id: Uuid,
    pub name: String,
    pub description_pattern: String,
    pub rule_action: RuleAction,
    pub amount_match: AmountMatch,
    pub amount_value_cents: Option<Cents>,
    pub amount_max_cents: Option<Cents>,
    pub category_account_number: Option<String>,
    pub category_account_name: Option<String>,
    pub feed_account_name: Option<String>,
    pub contact_name: Option<String>,
    pub segments: Vec<PlaybookSegmentLabel>,
    pub auto_apply: bool,
    pub version_number: i32,
    pub version_id: Option<Uuid>,
    pub definition_sha256: Option<String>,
    pub rule_source: Option<String>,
    pub origin_proposal_id: Option<Uuid>,
    pub origin_business_context_id: Option<Uuid>,
    pub created_by: Option<Uuid>,
    pub created_by_name: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Active owner ruling input for playbook assembly (an `answered`, `entity`-scope
/// `business_contexts` row with its computed 1-based per-key version).
#[derive(Debug, Clone)]
pub struct PlaybookRulingInput {
    pub id: Uuid,
    pub context_key: String,
    pub title: Option<String>,
    pub question: String,
    pub answer: String,
    pub version: u64,
    pub answer_source: Option<AnswerSource>,
    pub source_note: Option<String>,
    pub decided_by: Option<Uuid>,
    pub decided_by_name: Option<String>,
    pub origin_proposal_id: Option<Uuid>,
    pub origin_business_context_id: Option<Uuid>,
    pub updated_at: DateTime<Utc>,
}

/// Company automation policy snapshot input for playbook assembly.
#[derive(Debug, Clone)]
pub struct PlaybookAutomationPolicyInput {
    pub company_id: Uuid,
    pub settings_version: u64,
    pub latest_policy_event_id: Option<i64>,
    pub latest_policy_updated_at: Option<DateTime<Utc>>,
    pub autopilot_enabled: bool,
    pub agents_paused: bool,
    pub agents_paused_by_name: Option<String>,
    pub ai_enabled: bool,
    pub ai_categorization_enabled: bool,
    pub recurring_auto_post_enabled: bool,
    pub transfer_match_window_days: i32,
    pub auto_send_on_post: bool,
    pub segmentation_enabled: bool,
    pub require_full_classification: bool,
}

/// A pending `playbook_ruling` proposal awaiting person acceptance.
#[derive(Debug, Clone, Serialize)]
pub struct PendingProposedRuling {
    pub proposal_id: Uuid,
    pub context_key: String,
    pub topic: String,
    pub title: Option<String>,
    pub ruling: String,
    pub source_business_context_id: Option<Uuid>,
    pub proposed_by: Option<Uuid>,
    pub proposed_by_name: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Source link attached to every playbook line and history revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlaybookSourceRef {
    /// `"business_context"`, `"categorization_rule"`, `"company_settings"`, or `"mutation_policy"`.
    pub kind: String,
    /// Stable record identifier (UUID string, company UUID string, or policy ID).
    pub id: String,
    /// Monotonic version of the source record.
    pub version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer_source: Option<AnswerSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_proposal_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_business_context_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decided_by_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

/// One plain-sentence entry in the playbook with its source link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlaybookLine {
    pub topic: String,
    pub sentence: String,
    pub source: PlaybookSourceRef,
}

/// One topic section of the playbook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlaybookSection {
    pub topic: String,
    pub title: String,
    pub lines: Vec<PlaybookLine>,
}

/// One raw revision event from any underlying playbook source (before assigning
/// sequential playbook revision numbers).
#[derive(Debug, Clone)]
pub struct PlaybookHistoryEventInput {
    pub at: DateTime<Utc>,
    pub sort_key: String,
    pub summary: String,
    pub actor_id: Option<Uuid>,
    pub actor_name: Option<String>,
    pub source: PlaybookSourceRef,
}

/// One numbered chronological revision entry in the playbook history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlaybookHistoryEntry {
    pub playbook_version: u64,
    pub at: DateTime<Utc>,
    pub summary: String,
    pub actor_id: Option<Uuid>,
    pub actor_name: Option<String>,
    pub source: PlaybookSourceRef,
}

/// Full assembled playbook view returned by `business_context.playbook`.
#[derive(Debug, Clone, Serialize)]
pub struct PlaybookDocument {
    pub version: u64,
    pub version_sha256: String,
    pub line_count: usize,
    pub document: String,
    pub sections: Vec<PlaybookSection>,
    pub pending_proposed_rulings: Vec<PendingProposedRuling>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<PlaybookHistoryEntry>>,
}

/// Renders one active categorization rule as a plain English sentence.
pub fn render_rule_sentence(rule: &PlaybookRuleInput) -> String {
    let prefix = if rule.auto_apply {
        match rule.rule_action {
            RuleAction::Categorize => "Automatically categorize",
            RuleAction::Ignore => "Automatically ignore",
        }
    } else {
        match rule.rule_action {
            RuleAction::Categorize => "Categorize",
            RuleAction::Ignore => "Ignore",
        }
    };

    let mut sentence = format!("{prefix} transactions matching \"{}\"", rule.description_pattern);

    match rule.amount_match {
        AmountMatch::Any => {}
        AmountMatch::Equals => {
            if let Some(v) = rule.amount_value_cents {
                sentence.push_str(&format!(" of exactly {}", format_cents_dollars(v)));
            }
        }
        AmountMatch::Between => match (rule.amount_value_cents, rule.amount_max_cents) {
            (Some(lo), Some(hi)) => {
                sentence.push_str(&format!(
                    " between {} and {}",
                    format_cents_dollars(lo),
                    format_cents_dollars(hi)
                ));
            }
            (Some(lo), None) => {
                sentence.push_str(&format!(" of at least {}", format_cents_dollars(lo)));
            }
            (None, Some(hi)) => {
                sentence.push_str(&format!(" of at most {}", format_cents_dollars(hi)));
            }
            (None, None) => {}
        },
    }

    if let Some(ref feed) = rule.feed_account_name {
        sentence.push_str(&format!(" on {feed}"));
    }

    if rule.rule_action == RuleAction::Categorize {
        match (&rule.category_account_number, &rule.category_account_name) {
            (Some(num), Some(name)) => sentence.push_str(&format!(" to {num} {name}")),
            (None, Some(name)) => sentence.push_str(&format!(" to {name}")),
            _ => {}
        }
    }

    let mut qualifiers: Vec<String> = Vec::new();
    if let Some(ref contact) = rule.contact_name {
        qualifiers.push(format!("contact: {contact}"));
    }
    if !rule.segments.is_empty() {
        let mut sorted = rule.segments.clone();
        sorted.sort_by(|a, b| {
            a.segment_type_name
                .cmp(&b.segment_type_name)
                .then(a.segment_name.cmp(&b.segment_name))
        });
        let seg_str = sorted
            .iter()
            .map(|s| format!("{}: {}", s.segment_type_name, s.segment_name))
            .collect::<Vec<_>>()
            .join(", ");
        qualifiers.push(format!("segments: {seg_str}"));
    }
    if !qualifiers.is_empty() {
        sentence.push_str(&format!(" ({})", qualifiers.join("; ")));
    }

    sentence.push('.');
    sentence
}

/// Renders one active owner ruling as a plain English sentence.
pub fn render_ruling_sentence(ruling: &PlaybookRulingInput) -> String {
    let body = match ruling.title.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(title) if !ruling.answer.to_lowercase().starts_with(&title.to_lowercase()) => {
            format!("{title}: {}", ruling.answer.trim())
        }
        _ => ruling.answer.trim().to_owned(),
    };
    ensure_sentence_period(&body)
}

/// Renders the company's active automation policies (company settings + built-in
/// mutation authorization policies) as plain English lines with source links.
pub fn render_automation_policy_lines(p: &PlaybookAutomationPolicyInput) -> Vec<PlaybookLine> {
    let settings_ref = |setting: &str| PlaybookSourceRef {
        kind: "company_settings".to_owned(),
        id: p.company_id.to_string(),
        version: p.settings_version,
        version_id: None,
        definition_sha256: None,
        context_key: None,
        setting: Some(setting.to_owned()),
        event_id: p.latest_policy_event_id,
        rule_source: None,
        answer_source: None,
        origin_proposal_id: None,
        origin_business_context_id: None,
        decided_by: None,
        decided_by_name: None,
        updated_at: p.latest_policy_updated_at,
    };

    let mut lines = Vec::new();

    let agent_sentence = if p.agents_paused {
        match p.agents_paused_by_name.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(name) => format!("All agents are currently paused by {name}."),
            None => "All agents are currently paused.".to_owned(),
        }
    } else {
        "Agents are active and may prepare work within their granted scopes.".to_owned()
    };
    lines.push(PlaybookLine {
        topic: "automation_policies".to_owned(),
        sentence: agent_sentence,
        source: settings_ref("agents_paused"),
    });

    let autopilot_sentence = if p.autopilot_enabled {
        "Nightly autopilot is enabled to confirm unambiguous transfers, settle clearing, and run post-import automation."
            .to_owned()
    } else {
        "Nightly autopilot is disabled.".to_owned()
    };
    lines.push(PlaybookLine {
        topic: "automation_policies".to_owned(),
        sentence: autopilot_sentence,
        source: settings_ref("autopilot_enabled"),
    });

    let ai_sentence = if p.ai_enabled && p.ai_categorization_enabled {
        format!(
            "AI categorization is enabled; automatic execution requires confidence >= 80%, at least {AUTO_CAT_MIN_PRIOR_BOOKINGS} prior confirmed bookings, and >= 80% merchant history share under policy {AUTO_CAT_V1}."
        )
    } else {
        "AI categorization is disabled.".to_owned()
    };
    lines.push(PlaybookLine {
        topic: "automation_policies".to_owned(),
        sentence: ai_sentence,
        source: settings_ref("ai_categorization_enabled"),
    });

    let recurring_sentence = if p.recurring_auto_post_enabled {
        "Recurring entries marked auto-post will post automatically when due.".to_owned()
    } else {
        "Automatic posting of recurring entries is disabled.".to_owned()
    };
    lines.push(PlaybookLine {
        topic: "automation_policies".to_owned(),
        sentence: recurring_sentence,
        source: settings_ref("recurring_auto_post_enabled"),
    });

    lines.push(PlaybookLine {
        topic: "automation_policies".to_owned(),
        sentence: format!(
            "Transfer matching pairs opposite bank transactions within {} days.",
            p.transfer_match_window_days
        ),
        source: settings_ref("transfer_match_window_days"),
    });

    if p.auto_send_on_post {
        lines.push(PlaybookLine {
            topic: "automation_policies".to_owned(),
            sentence: "Posted customer invoices are automatically emailed to recipients.".to_owned(),
            source: settings_ref("auto_send_on_post"),
        });
    }

    if p.segmentation_enabled {
        let seg_sentence = if p.require_full_classification {
            "Line segmentation is enabled and full classification is required.".to_owned()
        } else {
            "Line segmentation is enabled.".to_owned()
        };
        lines.push(PlaybookLine {
            topic: "automation_policies".to_owned(),
            sentence: seg_sentence,
            source: settings_ref("segmentation_enabled"),
        });
    }

    // Built-in versioned mutation policies.
    lines.push(PlaybookLine {
        topic: "automation_policies".to_owned(),
        sentence: format!(
            "Agent-proposed ledger postings and categorizations require person sign-off (policies {AGENT_APPROVAL_V1} and {AGENT_CAT_V1})."
        ),
        source: PlaybookSourceRef {
            kind: "mutation_policy".to_owned(),
            id: AGENT_APPROVAL_V1.to_owned(),
            version: AGENT_APPROVAL_POLICY_VERSION as u64,
            version_id: None,
            definition_sha256: None,
            context_key: None,
            setting: Some(format!("{AGENT_APPROVAL_POLICY_NAME},{AGENT_CAT_POLICY_NAME}")),
            event_id: None,
            rule_source: None,
            answer_source: None,
            origin_proposal_id: None,
            origin_business_context_id: None,
            decided_by: None,
            decided_by_name: None,
            updated_at: None,
        },
    });

    lines.push(PlaybookLine {
        topic: "automation_policies".to_owned(),
        sentence: format!(
            "AI auto-categorization requires corroborated merchant history (>= {AUTO_CAT_MIN_PRIOR_BOOKINGS} bookings, >= 80% share) and never auto-posts to the same GL account or a counterpart feed (policy {AUTO_CAT_V1})."
        ),
        source: PlaybookSourceRef {
            kind: "mutation_policy".to_owned(),
            id: AUTO_CAT_V1.to_owned(),
            version: AUTO_CAT_POLICY_VERSION as u64,
            version_id: None,
            definition_sha256: None,
            context_key: None,
            setting: Some(AUTO_CAT_POLICY_NAME.to_owned()),
            event_id: None,
            rule_source: None,
            answer_source: None,
            origin_proposal_id: None,
            origin_business_context_id: None,
            decided_by: None,
            decided_by_name: None,
            updated_at: None,
        },
    });

    let _ = AGENT_CAT_POLICY_VERSION;
    lines
}

/// Query options controlling playbook rendering and history truncation.
#[derive(Debug, Clone, Copy)]
pub struct PlaybookOptions<'a> {
    pub topic_filter: Option<&'a str>,
    pub include_history: bool,
    pub history_limit: usize,
}

/// Assembles the complete, versioned per-company playbook from the three
/// underlying source views (owner rulings, active categorization rules,
/// automation policies) and their chronological history.
pub fn assemble_playbook(
    rules: &[PlaybookRuleInput],
    rulings: &[PlaybookRulingInput],
    automation_policy: &PlaybookAutomationPolicyInput,
    mut history_events: Vec<PlaybookHistoryEventInput>,
    pending_proposed_rulings: Vec<PendingProposedRuling>,
    options: PlaybookOptions<'_>,
) -> PlaybookDocument {
    let mut section_titles: BTreeMap<String, String> = BTreeMap::new();
    let mut grouped: BTreeMap<String, Vec<PlaybookLine>> = BTreeMap::new();

    // 1. Automation policies
    section_titles.insert("automation_policies".to_owned(), "Automation Policies".to_owned());
    for line in render_automation_policy_lines(automation_policy) {
        grouped.entry(line.topic.clone()).or_default().push(line);
    }

    // 2. Active categorization rules
    if !rules.is_empty() {
        section_titles.insert("categorization".to_owned(), "Categorization".to_owned());
    }
    for r in rules {
        let sentence = render_rule_sentence(r);
        let line = PlaybookLine {
            topic: "categorization".to_owned(),
            sentence,
            source: PlaybookSourceRef {
                kind: "categorization_rule".to_owned(),
                id: r.id.to_string(),
                version: r.version_number.max(0) as u64,
                version_id: r.version_id,
                definition_sha256: r.definition_sha256.clone(),
                context_key: None,
                setting: None,
                event_id: None,
                rule_source: r.rule_source.clone(),
                answer_source: None,
                origin_proposal_id: r.origin_proposal_id,
                origin_business_context_id: r.origin_business_context_id,
                decided_by: r.created_by,
                decided_by_name: r.created_by_name.clone(),
                updated_at: Some(r.updated_at),
            },
        };
        grouped.entry("categorization".to_owned()).or_default().push(line);
    }

    // 3. Active owner rulings
    for ruling in rulings {
        let (slug, title) = topic_for_context_key(&ruling.context_key);
        section_titles.entry(slug.clone()).or_insert(title);
        let sentence = render_ruling_sentence(ruling);
        let line = PlaybookLine {
            topic: slug.clone(),
            sentence,
            source: PlaybookSourceRef {
                kind: "business_context".to_owned(),
                id: ruling.id.to_string(),
                version: ruling.version,
                version_id: None,
                definition_sha256: None,
                context_key: Some(ruling.context_key.clone()),
                setting: None,
                event_id: None,
                rule_source: None,
                answer_source: ruling.answer_source,
                origin_proposal_id: ruling.origin_proposal_id,
                origin_business_context_id: ruling.origin_business_context_id,
                decided_by: ruling.decided_by,
                decided_by_name: ruling.decided_by_name.clone(),
                updated_at: Some(ruling.updated_at),
            },
        };
        grouped.entry(slug).or_default().push(line);
    }

    // Sort sections deterministically.
    let mut all_sections: Vec<PlaybookSection> = grouped
        .into_iter()
        .map(|(topic, lines)| {
            let title = section_titles.get(&topic).cloned().unwrap_or_else(|| topic.clone());
            PlaybookSection { topic, title, lines }
        })
        .collect();
    all_sections.sort_by(|a, b| topic_sort_rank(&a.topic).cmp(&topic_sort_rank(&b.topic)));

    // Compute canonical content-addressed digest over ALL active sections
    // (before any topic filter, so the playbook version reflects the whole company).
    let digest_payload: Value = Value::Array(
        all_sections
            .iter()
            .flat_map(|s| {
                s.lines.iter().map(|l| {
                    json!({
                        "topic": l.topic,
                        "sentence": l.sentence,
                        "source_kind": l.source.kind,
                        "source_id": l.source.id,
                        "source_version": l.source.version,
                        "definition_sha256": l.source.definition_sha256,
                        "setting": l.source.setting,
                    })
                })
            })
            .collect(),
    );
    let version_sha256 = canonical_json_sha256(&digest_payload);

    // Build chronological numbered history across all sources.
    history_events.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.sort_key.cmp(&b.sort_key)));
    let version = history_events.len() as u64;

    let history = if options.include_history {
        let mut numbered: Vec<PlaybookHistoryEntry> = history_events
            .into_iter()
            .enumerate()
            .map(|(idx, ev)| PlaybookHistoryEntry {
                playbook_version: (idx as u64) + 1,
                at: ev.at,
                summary: ev.summary,
                actor_id: ev.actor_id,
                actor_name: ev.actor_name,
                source: ev.source,
            })
            .collect();
        numbered.reverse();
        numbered.truncate(options.history_limit.clamp(1, MAX_HISTORY_LIMIT));
        Some(numbered)
    } else {
        None
    };

    // Apply optional topic filter to the returned sections and rendered document.
    let normalized_filter = options
        .topic_filter
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty());
    let sections: Vec<PlaybookSection> = match normalized_filter.as_deref() {
        Some(t) => all_sections.into_iter().filter(|s| s.topic == t).collect(),
        None => all_sections,
    };

    let line_count: usize = sections.iter().map(|s| s.lines.len()).sum();
    let document = render_playbook_document(&sections);

    PlaybookDocument {
        version,
        version_sha256,
        line_count,
        document,
        sections,
        pending_proposed_rulings,
        history,
    }
}

/// Renders grouped playbook sections into one readable plain-text Markdown document.
pub fn render_playbook_document(sections: &[PlaybookSection]) -> String {
    let mut out = String::new();
    for (idx, section) in sections.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("## ");
        out.push_str(&section.title);
        out.push('\n');
        for line in &section.lines {
            out.push_str("- ");
            out.push_str(&line.sentence);
            out.push('\n');
        }
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::prelude::*;

    #[test]
    fn validates_single_line_rulings_and_rejects_multiline() {
        assert_eq!(
            validate_playbook_ruling("  Always code Northwind Cloud to Software.  ").unwrap(),
            "Always code Northwind Cloud to Software."
        );
        assert_eq!(
            validate_playbook_ruling("Line one\nLine two").unwrap_err().code(),
            "ruling_must_be_one_line"
        );
        assert_eq!(
            validate_playbook_ruling("Line one\rLine two").unwrap_err().code(),
            "ruling_must_be_one_line"
        );
        assert_eq!(validate_playbook_ruling("1234").unwrap_err().code(), "invalid_ruling");
        assert_eq!(
            validate_playbook_ruling(&"x".repeat(RULING_MAX_LEN + 1))
                .unwrap_err()
                .code(),
            "invalid_ruling"
        );
    }

    #[test]
    fn formats_cents_without_floats() {
        assert_eq!(format_cents_dollars(Cents(0)), "$0.00");
        assert_eq!(format_cents_dollars(Cents(5)), "$0.05");
        assert_eq!(format_cents_dollars(Cents(4900)), "$49.00");
        assert_eq!(format_cents_dollars(Cents(12345)), "$123.45");
        assert_eq!(format_cents_dollars(Cents(-250)), "-$2.50");
    }

    #[test]
    fn renders_rule_sentences_with_amount_feed_contact_and_segments() {
        let t = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let rule = PlaybookRuleInput {
            id: Uuid::from_u128(1),
            name: "Northwind Hardware".into(),
            description_pattern: "NORTHWIND HARDWARE".into(),
            rule_action: RuleAction::Categorize,
            amount_match: AmountMatch::Between,
            amount_value_cents: Some(Cents(2500)),
            amount_max_cents: Some(Cents(25000)),
            category_account_number: Some("5200".into()),
            category_account_name: Some("Repairs".into()),
            feed_account_name: Some("Operating Checking".into()),
            contact_name: Some("Northwind Hardware".into()),
            segments: vec![PlaybookSegmentLabel {
                segment_type_id: Uuid::from_u128(10),
                segment_type_name: "Property".into(),
                segment_id: Uuid::from_u128(11),
                segment_name: "Oak St".into(),
            }],
            auto_apply: true,
            version_number: 2,
            version_id: Some(Uuid::from_u128(2)),
            definition_sha256: Some("a".repeat(64)),
            rule_source: Some("approval_always".into()),
            origin_proposal_id: Some(Uuid::from_u128(3)),
            origin_business_context_id: None,
            created_by: Some(Uuid::from_u128(4)),
            created_by_name: Some("Alice Owner".into()),
            updated_at: t,
        };
        assert_eq!(
            render_rule_sentence(&rule),
            "Automatically categorize transactions matching \"NORTHWIND HARDWARE\" between $25.00 and $250.00 on Operating Checking to 5200 Repairs (contact: Northwind Hardware; segments: Property: Oak St)."
        );

        let ignore_rule = PlaybookRuleInput {
            rule_action: RuleAction::Ignore,
            amount_match: AmountMatch::Any,
            amount_value_cents: None,
            amount_max_cents: None,
            category_account_number: None,
            category_account_name: None,
            feed_account_name: None,
            contact_name: None,
            segments: Vec::new(),
            auto_apply: true,
            ..rule
        };
        assert_eq!(
            render_rule_sentence(&ignore_rule),
            "Automatically ignore transactions matching \"NORTHWIND HARDWARE\"."
        );
    }

    #[test]
    fn assemble_playbook_changes_digest_when_any_source_changes_and_orders_history() {
        let company_id = Uuid::from_u128(99);
        let t1 = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 6, 2, 10, 0, 0).unwrap();

        let policy = PlaybookAutomationPolicyInput {
            company_id,
            settings_version: 0,
            latest_policy_event_id: None,
            latest_policy_updated_at: None,
            autopilot_enabled: true,
            agents_paused: false,
            agents_paused_by_name: None,
            ai_enabled: false,
            ai_categorization_enabled: false,
            recurring_auto_post_enabled: true,
            transfer_match_window_days: 5,
            auto_send_on_post: false,
            segmentation_enabled: false,
            require_full_classification: false,
        };

        let pb0 = assemble_playbook(
            &[],
            &[],
            &policy,
            vec![],
            vec![],
            PlaybookOptions {
                topic_filter: None,
                include_history: true,
                history_limit: 50,
            },
        );
        assert_eq!(pb0.version, 0);
        assert_eq!(pb0.version_sha256.len(), 64);

        let ruling = PlaybookRulingInput {
            id: Uuid::from_u128(50),
            context_key: "merchant:northwind:purpose".into(),
            title: Some("Northwind purchases".into()),
            question: "How should Northwind purchases be booked?".into(),
            answer: "Code to Repairs for Oak St.".into(),
            version: 1,
            answer_source: Some(AnswerSource::OwnerReview),
            source_note: None,
            decided_by: Some(Uuid::from_u128(1)),
            decided_by_name: Some("Alice Owner".into()),
            origin_proposal_id: None,
            origin_business_context_id: None,
            updated_at: t1,
        };

        let hist = vec![
            PlaybookHistoryEventInput {
                at: t1,
                sort_key: "a".into(),
                summary: "Owner ruling recorded".into(),
                actor_id: Some(Uuid::from_u128(1)),
                actor_name: Some("Alice Owner".into()),
                source: PlaybookSourceRef {
                    kind: "business_context".into(),
                    id: ruling.id.to_string(),
                    version: 1,
                    version_id: None,
                    definition_sha256: None,
                    context_key: Some(ruling.context_key.clone()),
                    setting: None,
                    event_id: None,
                    rule_source: None,
                    answer_source: Some(AnswerSource::OwnerReview),
                    origin_proposal_id: None,
                    origin_business_context_id: None,
                    decided_by: Some(Uuid::from_u128(1)),
                    decided_by_name: Some("Alice Owner".into()),
                    updated_at: Some(t1),
                },
            },
            PlaybookHistoryEventInput {
                at: t2,
                sort_key: "b".into(),
                summary: "Policy updated".into(),
                actor_id: Some(Uuid::from_u128(1)),
                actor_name: Some("Alice Owner".into()),
                source: PlaybookSourceRef {
                    kind: "company_settings".into(),
                    id: company_id.to_string(),
                    version: 1,
                    version_id: None,
                    definition_sha256: None,
                    context_key: None,
                    setting: Some("autopilot_enabled".into()),
                    event_id: Some(7),
                    rule_source: None,
                    answer_source: None,
                    origin_proposal_id: None,
                    origin_business_context_id: None,
                    decided_by: None,
                    decided_by_name: None,
                    updated_at: Some(t2),
                },
            },
        ];

        let pb1 = assemble_playbook(
            &[],
            &[ruling],
            &policy,
            hist,
            vec![],
            PlaybookOptions {
                topic_filter: None,
                include_history: true,
                history_limit: 50,
            },
        );
        assert_eq!(pb1.version, 2);
        assert_ne!(pb1.version_sha256, pb0.version_sha256);
        let history = pb1.history.unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].playbook_version, 2);
        assert_eq!(history[1].playbook_version, 1);
        assert!(pb1.document.contains("## Automation Policies"));
        assert!(pb1.document.contains("## Merchants & Vendors"));
    }

    proptest! {
        #[test]
        fn single_line_rulings_never_contain_newlines(raw in "[^\r\n]{5,200}") {
            let trimmed = raw.trim();
            if trimmed.chars().count() >= RULING_MIN_LEN {
                let ok = validate_playbook_ruling(&raw).unwrap();
                prop_assert!(!ok.contains('\n'));
                prop_assert!(!ok.contains('\r'));
            }
        }
    }
}
