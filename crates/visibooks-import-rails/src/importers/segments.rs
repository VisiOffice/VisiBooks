//! Imports Rails `books_segment_types`, `books_segments`,
//! `books_account_segment_requirements`, and `books_line_segments` into
//! VisiBooks.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use visibooks_domain::segment::{
    MAX_CODE_LEN, MAX_SEGMENT_TYPES_PER_COMPANY, SegmentStatus, validate_segment_type_code,
};
use visibooks_store::segments;

use crate::ImportContext;
use crate::importers::journal_entries::{RAILS_TABLE_JOURNAL_ENTRIES, RAILS_TABLE_JOURNAL_LINES};
use crate::importers::{BoxFuture, TableImporter};
use crate::report::TableOutcome;

pub use crate::importers::accounts::RAILS_TABLE_ACCOUNTS;
pub const RAILS_TABLE_SEGMENT_TYPES: &str = "books_segment_types";
pub const RAILS_TABLE_SEGMENTS: &str = "books_segments";
pub const RAILS_TABLE_ACCOUNT_SEGMENT_REQUIREMENTS: &str = "books_account_segment_requirements";
pub const RAILS_TABLE_LINE_SEGMENTS: &str = "books_line_segments";

pub struct SegmentTypesImporter;

impl TableImporter for SegmentTypesImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_SEGMENT_TYPES
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_SEGMENT_TYPES);
            if !cx.rails_table_exists(RAILS_TABLE_SEGMENT_TYPES).await? {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT id, name, code, position, active,
                        created_at::timestamptz AS created_at,
                        updated_at::timestamptz AS updated_at
                 FROM books_segment_types
                 WHERE owner_type = $1 AND owner_id = $2
                 ORDER BY position, id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let raw_name: String = row.get("name");
                let raw_code: String = row.get("code");
                let position: i32 = row.get("position");
                let active: bool = row.get("active");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let name = raw_name.trim();
                if name.is_empty() || name.chars().count() > 200 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!("Rails segment type {rails_id} has invalid name {raw_name:?}; skipped"),
                    );
                    continue;
                }

                let code = raw_code.trim();
                if validate_segment_type_code(code).is_err() {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_code",
                        format!("Rails segment type {rails_id} has invalid code {raw_code:?}; skipped"),
                    );
                    continue;
                }

                let existing_id = cx.lookup_id(RAILS_TABLE_SEGMENT_TYPES, rails_id).await?;
                if existing_id.is_none()
                    && segments::count_types(&mut cx.target_tx).await? as usize >= MAX_SEGMENT_TYPES_PER_COMPANY
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "max_segment_types_exceeded",
                        format!(
                            "Rails segment type {rails_id} ('{code}') exceeds the {MAX_SEGMENT_TYPES_PER_COMPANY}-type limit; skipped"
                        ),
                    );
                    continue;
                }

                if let Some(other) = segments::get_type_by_code(&mut cx.target_tx, code).await?
                    && Some(other.id) != existing_id
                {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "duplicate_code",
                        format!("Rails segment type {rails_id} duplicates existing code '{code}'; skipped"),
                    );
                    continue;
                }

                let (st, upsert) = segments::upsert_type_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    name,
                    code,
                    position,
                    active,
                    created_at,
                    updated_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_SEGMENT_TYPES, rails_id, st.id).await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}

struct PendingSegment {
    rails_id: i64,
    segment_type_id: Uuid,
    rails_parent_id: Option<i64>,
    name: String,
    code: String,
    active: bool,
    status: SegmentStatus,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

pub struct SegmentsImporter;

impl TableImporter for SegmentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_SEGMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_SEGMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_SEGMENTS).await?
                || !cx.rails_table_exists(RAILS_TABLE_SEGMENT_TYPES).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT s.id, s.segment_type_id, s.parent_id, s.name, s.code, s.active, s.status,
                        s.created_at::timestamptz AS created_at,
                        s.updated_at::timestamptz AS updated_at
                 FROM books_segments s
                 JOIN books_segment_types st ON st.id = s.segment_type_id
                 WHERE st.owner_type = $1 AND st.owner_id = $2
                 ORDER BY s.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            let type_map = cx.load_id_map(RAILS_TABLE_SEGMENT_TYPES).await?;

            // Stage 1: validate individual rows before resolving parent hierarchy.
            let mut valid: BTreeMap<i64, PendingSegment> = BTreeMap::new();
            let mut seen_codes: HashSet<(Uuid, String)> = HashSet::new();

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_type_id: i64 = row.get("segment_type_id");
                let rails_parent_id: Option<i64> = row.get("parent_id");
                let raw_name: String = row.get("name");
                let raw_code: String = row.get("code");
                let active: bool = row.get("active");
                let raw_status: i32 = row.get("status");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&segment_type_id) = type_map.get(&rails_type_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_segment_type",
                        format!(
                            "Rails segment {rails_id} references segment type {rails_type_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let name = raw_name.trim();
                if name.is_empty() || name.chars().count() > 200 {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_name",
                        format!("Rails segment {rails_id} has invalid name {raw_name:?}; skipped"),
                    );
                    continue;
                }

                let code = raw_code.trim();
                if code.is_empty() || code.chars().count() > MAX_CODE_LEN {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "invalid_code",
                        format!("Rails segment {rails_id} has invalid code {raw_code:?}; skipped"),
                    );
                    continue;
                }

                let Some(status) = SegmentStatus::from_rails_enum(raw_status) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "unknown_status",
                        format!("Rails segment {rails_id} has unknown status value {raw_status}; skipped"),
                    );
                    continue;
                };

                if !seen_codes.insert((segment_type_id, code.to_owned())) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "duplicate_code",
                        format!("Rails segment {rails_id} duplicates code '{code}' within segment type; skipped"),
                    );
                    continue;
                }

                valid.insert(
                    rails_id,
                    PendingSegment {
                        rails_id,
                        segment_type_id,
                        rails_parent_id,
                        name: name.to_owned(),
                        code: code.to_owned(),
                        active,
                        status,
                        created_at,
                        updated_at,
                    },
                );
            }

            // Stage 2: validate parent links and order parents before children.
            let parent_types: BTreeMap<i64, Uuid> = valid.iter().map(|(&id, s)| (id, s.segment_type_id)).collect();
            for seg in valid.values_mut() {
                if let Some(pid) = seg.rails_parent_id {
                    if pid == seg.rails_id {
                        seg.rails_parent_id = None;
                        outcome.flag(
                            seg.rails_id,
                            "self_parent",
                            format!("Rails segment {} had itself as parent; parent cleared", seg.rails_id),
                        );
                    } else if let Some(&parent_type) = parent_types.get(&pid) {
                        if parent_type != seg.segment_type_id {
                            seg.rails_parent_id = None;
                            outcome.flag(
                                seg.rails_id,
                                "parent_wrong_segment_type",
                                format!(
                                    "Rails segment {} parent {pid} belongs to a different segment type; parent cleared",
                                    seg.rails_id
                                ),
                            );
                        }
                    } else {
                        seg.rails_parent_id = None;
                        outcome.flag(
                            seg.rails_id,
                            "missing_parent",
                            format!(
                                "Rails segment {} references parent {pid} which was not imported; parent cleared",
                                seg.rails_id
                            ),
                        );
                    }
                }
            }

            let mut ordered: Vec<PendingSegment> = Vec::with_capacity(valid.len());
            let mut placed: HashSet<i64> = HashSet::with_capacity(valid.len());

            loop {
                let ready: Vec<i64> = valid
                    .iter()
                    .filter(|(_, s)| s.rails_parent_id.is_none_or(|pid| placed.contains(&pid)))
                    .map(|(&id, _)| id)
                    .collect();
                if ready.is_empty() {
                    break;
                }
                for id in ready {
                    if let Some(seg) = valid.remove(&id) {
                        placed.insert(id);
                        ordered.push(seg);
                    }
                }
            }

            // Anything left participates in a parent cycle; clear parent_id and flag.
            for (_, mut seg) in valid {
                seg.rails_parent_id = None;
                outcome.flag(
                    seg.rails_id,
                    "parent_cycle",
                    format!(
                        "Rails segment {} participates in a parent cycle; parent cleared",
                        seg.rails_id
                    ),
                );
                ordered.push(seg);
            }

            // Stage 3: upsert in topological order so every parent exists first.
            for seg in ordered {
                let existing_id = cx.lookup_id(RAILS_TABLE_SEGMENTS, seg.rails_id).await?;
                if let Some(other) =
                    segments::get_segment_by_code(&mut cx.target_tx, seg.segment_type_id, &seg.code).await?
                    && Some(other.id) != existing_id
                {
                    outcome.record_skipped();
                    outcome.flag(
                        seg.rails_id,
                        "duplicate_code",
                        format!(
                            "Rails segment {} duplicates existing code '{}' within segment type; skipped",
                            seg.rails_id, seg.code
                        ),
                    );
                    continue;
                }

                let parent_id = match seg.rails_parent_id {
                    Some(pid) => match cx.lookup_id(RAILS_TABLE_SEGMENTS, pid).await? {
                        Some(uuid) => Some(uuid),
                        None => {
                            outcome.flag(
                                seg.rails_id,
                                "missing_parent",
                                format!(
                                    "Rails segment {} parent {pid} could not be resolved; parent cleared",
                                    seg.rails_id
                                ),
                            );
                            None
                        }
                    },
                    None => None,
                };

                let (saved, upsert) = segments::upsert_segment_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    seg.segment_type_id,
                    parent_id,
                    &seg.name,
                    &seg.code,
                    seg.active,
                    seg.status,
                    seg.created_at,
                    seg.updated_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_SEGMENTS, seg.rails_id, saved.id).await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}

pub struct AccountSegmentRequirementsImporter;

impl TableImporter for AccountSegmentRequirementsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_ACCOUNT_SEGMENT_REQUIREMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_ACCOUNT_SEGMENT_REQUIREMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_ACCOUNT_SEGMENT_REQUIREMENTS).await?
                || !cx.rails_table_exists(RAILS_TABLE_SEGMENT_TYPES).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT r.id, r.account_id, r.segment_type_id, r.created_at::timestamptz AS created_at
                 FROM books_account_segment_requirements r
                 JOIN books_segment_types st ON st.id = r.segment_type_id
                 WHERE st.owner_type = $1 AND st.owner_id = $2
                 ORDER BY r.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_account_id: i64 = row.get("account_id");
                let rails_type_id: i64 = row.get("segment_type_id");
                let created_at: DateTime<Utc> = row.get("created_at");

                let Some(account_id) = cx.lookup_id(RAILS_TABLE_ACCOUNTS, rails_account_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_account",
                        format!(
                            "Rails account segment requirement {rails_id} references account {rails_account_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Some(segment_type_id) = cx.lookup_id(RAILS_TABLE_SEGMENT_TYPES, rails_type_id).await? else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_segment_type",
                        format!(
                            "Rails account segment requirement {rails_id} references segment type {rails_type_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let (req, upsert) = segments::upsert_requirement_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    account_id,
                    segment_type_id,
                    created_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_ACCOUNT_SEGMENT_REQUIREMENTS, rails_id, req.id)
                    .await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}

pub struct LineSegmentsImporter;

impl TableImporter for LineSegmentsImporter {
    fn table_name(&self) -> &'static str {
        RAILS_TABLE_LINE_SEGMENTS
    }

    fn import<'a>(&'a self, cx: &'a mut ImportContext) -> BoxFuture<'a, anyhow::Result<TableOutcome>> {
        Box::pin(async move {
            let mut outcome = TableOutcome::new(RAILS_TABLE_LINE_SEGMENTS);
            if !cx.rails_table_exists(RAILS_TABLE_LINE_SEGMENTS).await?
                || !cx.rails_table_exists(RAILS_TABLE_JOURNAL_LINES).await?
                || !cx.rails_table_exists(RAILS_TABLE_JOURNAL_ENTRIES).await?
            {
                return Ok(outcome);
            }

            let rows = sqlx::query(
                "SELECT ls.id, ls.journal_line_id, ls.segment_type_id, ls.segment_id,
                        ls.created_at::timestamptz AS created_at,
                        ls.updated_at::timestamptz AS updated_at
                 FROM books_line_segments ls
                 JOIN books_journal_lines jl ON jl.id = ls.journal_line_id
                 JOIN books_journal_entries je ON je.id = jl.journal_entry_id
                 WHERE je.owner_type = $1 AND je.owner_id = $2
                 ORDER BY ls.id",
            )
            .bind(cx.rails_owner_type)
            .bind(cx.rails_company_id)
            .fetch_all(&mut *cx.rails_tx)
            .await?;

            if rows.is_empty() {
                return Ok(outcome);
            }

            let line_map = cx.load_id_map(RAILS_TABLE_JOURNAL_LINES).await?;
            let type_map = cx.load_id_map(RAILS_TABLE_SEGMENT_TYPES).await?;
            let seg_map = cx.load_id_map(RAILS_TABLE_SEGMENTS).await?;
            let seg_types_by_seg = segments::list_segment_types_by_segment_id(&mut cx.target_tx).await?;

            let mut seen_line_types: HashSet<(Uuid, Uuid)> = HashSet::new();

            for row in rows {
                let rails_id: i64 = row.get("id");
                let rails_line_id: i64 = row.get("journal_line_id");
                let rails_type_id: i64 = row.get("segment_type_id");
                let rails_seg_id: i64 = row.get("segment_id");
                let created_at: DateTime<Utc> = row.get("created_at");
                let updated_at: DateTime<Utc> = row.get("updated_at");

                let Some(&journal_line_id) = line_map.get(&rails_line_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_journal_line",
                        format!(
                            "Rails line segment {rails_id} references journal line {rails_line_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Some(&segment_type_id) = type_map.get(&rails_type_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_segment_type",
                        format!(
                            "Rails line segment {rails_id} references segment type {rails_type_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                let Some(&segment_id) = seg_map.get(&rails_seg_id) else {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "missing_segment",
                        format!(
                            "Rails line segment {rails_id} references segment {rails_seg_id} which was not imported; skipped"
                        ),
                    );
                    continue;
                };

                if seg_types_by_seg.get(&segment_id).copied() != Some(segment_type_id) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "segment_wrong_type",
                        format!(
                            "Rails line segment {rails_id} assigns segment {rails_seg_id} to wrong segment type {rails_type_id}; skipped"
                        ),
                    );
                    continue;
                }

                if !seen_line_types.insert((journal_line_id, segment_type_id)) {
                    outcome.record_skipped();
                    outcome.flag(
                        rails_id,
                        "duplicate_line_segment_type",
                        format!(
                            "Rails line segment {rails_id} duplicates segment type {rails_type_id} on journal line {rails_line_id}; skipped"
                        ),
                    );
                    continue;
                }

                let existing_id = cx.lookup_id(RAILS_TABLE_LINE_SEGMENTS, rails_id).await?;
                let (ls_id, upsert) = segments::upsert_line_segment_for_import(
                    &mut cx.target_tx,
                    cx.company_id,
                    existing_id,
                    journal_line_id,
                    segment_type_id,
                    segment_id,
                    created_at,
                    updated_at,
                )
                .await?;

                cx.record_id(RAILS_TABLE_LINE_SEGMENTS, rails_id, ls_id).await?;
                outcome.record_upsert(upsert);
            }

            Ok(outcome)
        })
    }
}
