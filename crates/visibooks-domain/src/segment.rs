//! Segments (reporting dimensions): segment type rules, segment lifecycle
//! statuses, hierarchy rules, and pure posting-time validation for journal
//! lines. Pure domain logic with no I/O or clock.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Maximum number of segment types allowed per company.
pub const MAX_SEGMENT_TYPES_PER_COMPANY: usize = 5;

/// Maximum character length for a segment type or segment code.
pub const MAX_CODE_LEN: usize = 100;

/// Lifecycle status of a segment. Only [`SegmentStatus::Closed`] refuses new
/// postings; all other statuses accept them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentStatus {
    #[default]
    Open,
    Active,
    Complete,
    Closed,
}

impl SegmentStatus {
    pub const ALL: [SegmentStatus; 4] = [
        SegmentStatus::Open,
        SegmentStatus::Active,
        SegmentStatus::Complete,
        SegmentStatus::Closed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            SegmentStatus::Open => "open",
            SegmentStatus::Active => "active",
            SegmentStatus::Complete => "complete",
            SegmentStatus::Closed => "closed",
        }
    }

    pub fn parse(s: &str) -> Option<SegmentStatus> {
        Some(match s {
            "open" => SegmentStatus::Open,
            "active" => SegmentStatus::Active,
            "complete" => SegmentStatus::Complete,
            "closed" => SegmentStatus::Closed,
            _ => return None,
        })
    }

    /// Maps the legacy Rails `books_segments.status` integer enum
    /// (`open: 0, active: 1, complete: 2, closed: 3`).
    pub fn from_rails_enum(v: i32) -> Option<SegmentStatus> {
        Some(match v {
            0 => SegmentStatus::Open,
            1 => SegmentStatus::Active,
            2 => SegmentStatus::Complete,
            3 => SegmentStatus::Closed,
            _ => return None,
        })
    }

    /// Whether new journal entries may post to a segment in this status.
    pub fn accepts_postings(self) -> bool {
        !matches!(self, SegmentStatus::Closed)
    }
}

impl fmt::Display for SegmentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown segment status: {value:?}")]
pub struct ParseSegmentStatusError {
    pub value: String,
}

impl FromStr for SegmentStatus {
    type Err = ParseSegmentStatusError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| ParseSegmentStatusError { value: s.to_owned() })
    }
}

/// One segment assignment attached to a journal line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSegmentAssignment {
    pub segment_type_id: Uuid,
    pub segment_id: Uuid,
}

/// Minimal view of a journal line needed to check segment posting rules.
///
/// Seam for issue #16 (journal entries & lines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentCheckLine {
    pub account_id: Uuid,
    /// Optional human-readable label (e.g. account name) for error messages.
    pub account_name: Option<String>,
    pub segments: Vec<LineSegmentAssignment>,
}

/// Segment metadata needed to validate line assignments at post time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentInfo {
    pub segment_type_id: Uuid,
    pub segment_type_name: Option<String>,
    pub status: SegmentStatus,
    pub name: Option<String>,
}

/// A segment type required on an account when posting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequiredSegmentType {
    pub segment_type_id: Uuid,
    pub segment_type_name: Option<String>,
}

fn label_or_id(label: Option<&str>, id: &Uuid) -> String {
    match label.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => name.to_owned(),
        None => id.to_string(),
    }
}

/// Domain rule violations for segment types, segments, and line segment
/// posting checks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SegmentError {
    #[error(
        "segment type code must start with a lowercase letter and contain only lowercase letters, numbers, and underscores (1-{MAX_CODE_LEN} characters)"
    )]
    InvalidTypeCode,

    #[error("maximum of {max} segment types per company")]
    MaxSegmentTypesReached { max: usize },

    #[error("parent segment must belong to the same segment type")]
    ParentWrongType,

    #[error(
        "line {} ({}) has multiple segments for segment type {}",
        .line + 1,
        label_or_id(.account_name.as_deref(), .account_id),
        label_or_id(.segment_type_name.as_deref(), .segment_type_id)
    )]
    DuplicateSegmentType {
        line: usize,
        account_id: Uuid,
        account_name: Option<Box<str>>,
        segment_type_id: Uuid,
        segment_type_name: Option<Box<str>>,
    },

    #[error(
        "line {} ({}) references unknown segment {segment_id}",
        .line + 1,
        label_or_id(.account_name.as_deref(), .account_id)
    )]
    UnknownSegment {
        line: usize,
        account_id: Uuid,
        account_name: Option<Box<str>>,
        segment_type_id: Uuid,
        segment_id: Uuid,
    },

    #[error(
        "line {} ({}) assigns segment {} to the wrong segment type (declared {}, actual {})",
        .line + 1,
        label_or_id(.account_name.as_deref(), .account_id),
        label_or_id(.segment_name.as_deref(), .segment_id),
        .declared_segment_type_id,
        .actual_segment_type_id
    )]
    SegmentWrongType {
        line: usize,
        account_id: Uuid,
        account_name: Option<Box<str>>,
        segment_id: Uuid,
        segment_name: Option<Box<str>>,
        declared_segment_type_id: Uuid,
        actual_segment_type_id: Uuid,
    },

    #[error(
        "line {} ({}) uses closed {}: {}",
        .line + 1,
        label_or_id(.account_name.as_deref(), .account_id),
        label_or_id(.segment_type_name.as_deref(), .segment_type_id),
        label_or_id(.segment_name.as_deref(), .segment_id)
    )]
    ClosedSegment {
        line: usize,
        account_id: Uuid,
        account_name: Option<Box<str>>,
        segment_type_id: Uuid,
        segment_type_name: Option<Box<str>>,
        segment_id: Uuid,
        segment_name: Option<Box<str>>,
    },

    #[error(
        "line {} ({}) is missing required segment: {}",
        .line + 1,
        label_or_id(.account_name.as_deref(), .account_id),
        label_or_id(.segment_type_name.as_deref(), .segment_type_id)
    )]
    MissingRequiredSegment {
        line: usize,
        account_id: Uuid,
        account_name: Option<Box<str>>,
        segment_type_id: Uuid,
        segment_type_name: Option<Box<str>>,
    },
}

impl SegmentError {
    /// Stable machine-readable error code for command refusals.
    pub fn code(&self) -> &'static str {
        match self {
            SegmentError::InvalidTypeCode => "invalid_segment_type_code",
            SegmentError::MaxSegmentTypesReached { .. } => "max_segment_types_reached",
            SegmentError::ParentWrongType => "parent_wrong_segment_type",
            SegmentError::DuplicateSegmentType { .. } => "duplicate_line_segment_type",
            SegmentError::UnknownSegment { .. } => "unknown_segment",
            SegmentError::SegmentWrongType { .. } => "segment_wrong_type",
            SegmentError::ClosedSegment { .. } => "closed_segment",
            SegmentError::MissingRequiredSegment { .. } => "missing_required_segment",
        }
    }
}

/// Validates a segment type code: starts with an ASCII lowercase letter and
/// contains only ASCII lowercase letters, digits, and underscores
/// (`^[a-z][a-z0-9_]*$`, 1..=100 characters).
pub fn validate_segment_type_code(code: &str) -> Result<(), SegmentError> {
    let bytes = code.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_CODE_LEN {
        return Err(SegmentError::InvalidTypeCode);
    }
    if !bytes[0].is_ascii_lowercase() {
        return Err(SegmentError::InvalidTypeCode);
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
    {
        return Err(SegmentError::InvalidTypeCode);
    }
    Ok(())
}

/// Enforces the per-company cap of [`MAX_SEGMENT_TYPES_PER_COMPANY`] segment types.
pub fn validate_segment_type_limit(existing_count: usize) -> Result<(), SegmentError> {
    if existing_count >= MAX_SEGMENT_TYPES_PER_COMPANY {
        return Err(SegmentError::MaxSegmentTypesReached {
            max: MAX_SEGMENT_TYPES_PER_COMPANY,
        });
    }
    Ok(())
}

/// Checks that a parent segment belongs to the same segment type as its child.
pub fn validate_parent_same_type(segment_type_id: Uuid, parent_segment_type_id: Uuid) -> Result<(), SegmentError> {
    if segment_type_id != parent_segment_type_id {
        return Err(SegmentError::ParentWrongType);
    }
    Ok(())
}

/// Validates segment assignments across all journal lines at post time.
///
/// Enforces:
/// - Every assigned segment exists in `segment_statuses` (`UnknownSegment`).
/// - Every assigned segment belongs to its declared `segment_type_id`
///   (`SegmentWrongType`).
/// - At most one segment per `segment_type_id` appears on a single line
///   (`DuplicateSegmentType`).
/// - No assigned segment has status [`SegmentStatus::Closed`] (`ClosedSegment`).
/// - Every segment type required on the line's account is present
///   (`MissingRequiredSegment`).
///
/// Designed as a pure seam for issue #16 (journal entries & lines) to invoke
/// when posting an entry (when `segmentation_enabled` is on in issue #25).
pub fn check_line_segments(
    lines: &[SegmentCheckLine],
    requirements: &BTreeMap<Uuid, Vec<RequiredSegmentType>>,
    segment_statuses: &BTreeMap<Uuid, SegmentInfo>,
) -> Result<(), SegmentError> {
    for (line_idx, line) in lines.iter().enumerate() {
        let mut seen_types = BTreeSet::new();

        for assignment in &line.segments {
            let Some(info) = segment_statuses.get(&assignment.segment_id) else {
                return Err(SegmentError::UnknownSegment {
                    line: line_idx,
                    account_id: line.account_id,
                    account_name: line.account_name.as_deref().map(Box::from),
                    segment_type_id: assignment.segment_type_id,
                    segment_id: assignment.segment_id,
                });
            };

            if info.segment_type_id != assignment.segment_type_id {
                return Err(SegmentError::SegmentWrongType {
                    line: line_idx,
                    account_id: line.account_id,
                    account_name: line.account_name.as_deref().map(Box::from),
                    segment_id: assignment.segment_id,
                    segment_name: info.name.as_deref().map(Box::from),
                    declared_segment_type_id: assignment.segment_type_id,
                    actual_segment_type_id: info.segment_type_id,
                });
            }

            if !seen_types.insert(assignment.segment_type_id) {
                return Err(SegmentError::DuplicateSegmentType {
                    line: line_idx,
                    account_id: line.account_id,
                    account_name: line.account_name.as_deref().map(Box::from),
                    segment_type_id: assignment.segment_type_id,
                    segment_type_name: info.segment_type_name.as_deref().map(Box::from),
                });
            }

            if !info.status.accepts_postings() {
                return Err(SegmentError::ClosedSegment {
                    line: line_idx,
                    account_id: line.account_id,
                    account_name: line.account_name.as_deref().map(Box::from),
                    segment_type_id: assignment.segment_type_id,
                    segment_type_name: info.segment_type_name.as_deref().map(Box::from),
                    segment_id: assignment.segment_id,
                    segment_name: info.name.as_deref().map(Box::from),
                });
            }
        }

        if let Some(reqs) = requirements.get(&line.account_id) {
            for req in reqs {
                if !seen_types.contains(&req.segment_type_id) {
                    return Err(SegmentError::MissingRequiredSegment {
                        line: line_idx,
                        account_id: line.account_id,
                        account_name: line.account_name.as_deref().map(Box::from),
                        segment_type_id: req.segment_type_id,
                        segment_type_name: req.segment_type_name.as_deref().map(Box::from),
                    });
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    #[test]
    fn segment_type_code_validation_matches_rails_regex() {
        for valid in ["a", "property", "dept_1", "job_2026_q1", "x0"] {
            assert!(validate_segment_type_code(valid).is_ok(), "expected valid: {valid}");
        }
        for invalid in [
            "",
            "123bad",
            "Bad",
            "PROPERTY",
            "_leading",
            "with-dash",
            "with space",
            "café",
            &"a".repeat(MAX_CODE_LEN + 1),
        ] {
            let err = validate_segment_type_code(invalid).unwrap_err();
            assert_eq!(err, SegmentError::InvalidTypeCode, "expected invalid: {invalid}");
            assert_eq!(err.code(), "invalid_segment_type_code");
        }
    }

    #[test]
    fn segment_status_parsing_and_posting_acceptance() {
        assert_eq!(SegmentStatus::default(), SegmentStatus::Open);
        assert!(SegmentStatus::Open.accepts_postings());
        assert!(SegmentStatus::Active.accepts_postings());
        assert!(SegmentStatus::Complete.accepts_postings());
        assert!(!SegmentStatus::Closed.accepts_postings());

        for (i, st) in SegmentStatus::ALL.iter().enumerate() {
            assert_eq!(SegmentStatus::parse(st.as_str()), Some(*st));
            assert_eq!(st.as_str().parse::<SegmentStatus>().unwrap(), *st);
            assert_eq!(SegmentStatus::from_rails_enum(i as i32), Some(*st));
        }
        assert_eq!(SegmentStatus::parse("archived"), None);
        assert_eq!(SegmentStatus::from_rails_enum(-1), None);
        assert_eq!(SegmentStatus::from_rails_enum(4), None);
    }

    #[test]
    fn segment_type_limit_caps_at_five() {
        for count in 0..MAX_SEGMENT_TYPES_PER_COMPANY {
            assert!(validate_segment_type_limit(count).is_ok());
        }
        let err = validate_segment_type_limit(MAX_SEGMENT_TYPES_PER_COMPANY).unwrap_err();
        assert_eq!(err, SegmentError::MaxSegmentTypesReached { max: 5 });
        assert_eq!(err.code(), "max_segment_types_reached");
    }

    #[test]
    fn parent_must_belong_to_same_type() {
        assert!(validate_parent_same_type(id(1), id(1)).is_ok());
        let err = validate_parent_same_type(id(1), id(2)).unwrap_err();
        assert_eq!(err, SegmentError::ParentWrongType);
        assert_eq!(err.code(), "parent_wrong_segment_type");
    }

    #[test]
    fn check_line_segments_accepts_open_active_complete_and_multiple_types() {
        let type_prop = id(10);
        let type_dept = id(20);
        let seg_open = id(101);
        let seg_active = id(102);
        let seg_complete = id(103);
        let seg_dept = id(201);
        let acct = id(5000);

        let statuses = BTreeMap::from([
            (
                seg_open,
                SegmentInfo {
                    segment_type_id: type_prop,
                    segment_type_name: Some("Property".into()),
                    status: SegmentStatus::Open,
                    name: Some("Oak St".into()),
                },
            ),
            (
                seg_active,
                SegmentInfo {
                    segment_type_id: type_prop,
                    segment_type_name: Some("Property".into()),
                    status: SegmentStatus::Active,
                    name: Some("Elm Ave".into()),
                },
            ),
            (
                seg_complete,
                SegmentInfo {
                    segment_type_id: type_prop,
                    segment_type_name: Some("Property".into()),
                    status: SegmentStatus::Complete,
                    name: Some("Pine Rd".into()),
                },
            ),
            (
                seg_dept,
                SegmentInfo {
                    segment_type_id: type_dept,
                    segment_type_name: Some("Department".into()),
                    status: SegmentStatus::Active,
                    name: Some("Ops".into()),
                },
            ),
        ]);

        let reqs = BTreeMap::from([(
            acct,
            vec![
                RequiredSegmentType {
                    segment_type_id: type_prop,
                    segment_type_name: Some("Property".into()),
                },
                RequiredSegmentType {
                    segment_type_id: type_dept,
                    segment_type_name: Some("Department".into()),
                },
            ],
        )]);

        for prop_seg in [seg_open, seg_active, seg_complete] {
            let lines = vec![SegmentCheckLine {
                account_id: acct,
                account_name: Some("Repairs".into()),
                segments: vec![
                    LineSegmentAssignment {
                        segment_type_id: type_prop,
                        segment_id: prop_seg,
                    },
                    LineSegmentAssignment {
                        segment_type_id: type_dept,
                        segment_id: seg_dept,
                    },
                ],
            }];
            assert!(check_line_segments(&lines, &reqs, &statuses).is_ok());
        }
    }

    #[test]
    fn check_line_segments_refuses_missing_required_type_with_line_account_and_type_in_message() {
        let type_prop = id(10);
        let seg_prop = id(101);
        let acct_cash = id(1000);
        let acct_repairs = id(5100);

        let statuses = BTreeMap::from([(
            seg_prop,
            SegmentInfo {
                segment_type_id: type_prop,
                segment_type_name: Some("Property".into()),
                status: SegmentStatus::Open,
                name: Some("Oak St".into()),
            },
        )]);
        let reqs = BTreeMap::from([(
            acct_repairs,
            vec![RequiredSegmentType {
                segment_type_id: type_prop,
                segment_type_name: Some("Property".into()),
            }],
        )]);

        let lines = vec![
            SegmentCheckLine {
                account_id: acct_cash,
                account_name: Some("Cash".into()),
                segments: vec![],
            },
            SegmentCheckLine {
                account_id: acct_repairs,
                account_name: Some("Repairs".into()),
                segments: vec![],
            },
        ];

        let err = check_line_segments(&lines, &reqs, &statuses).unwrap_err();
        assert_eq!(err.code(), "missing_required_segment");
        assert!(matches!(
            err,
            SegmentError::MissingRequiredSegment {
                line: 1,
                account_id,
                segment_type_id,
                ..
            } if account_id == acct_repairs && segment_type_id == type_prop
        ));
        let msg = err.to_string();
        assert!(msg.contains("line 2"), "{msg}");
        assert!(msg.contains("Repairs"), "{msg}");
        assert!(msg.contains("Property"), "{msg}");
    }

    #[test]
    fn check_line_segments_refuses_closed_segment_even_without_account_requirement() {
        let type_job = id(10);
        let seg_closed = id(101);
        let acct = id(5200);

        let statuses = BTreeMap::from([(
            seg_closed,
            SegmentInfo {
                segment_type_id: type_job,
                segment_type_name: Some("Job".into()),
                status: SegmentStatus::Closed,
                name: Some("Job 42".into()),
            },
        )]);

        let lines = vec![SegmentCheckLine {
            account_id: acct,
            account_name: Some("Materials".into()),
            segments: vec![LineSegmentAssignment {
                segment_type_id: type_job,
                segment_id: seg_closed,
            }],
        }];

        let err = check_line_segments(&lines, &BTreeMap::new(), &statuses).unwrap_err();
        assert_eq!(err.code(), "closed_segment");
        let msg = err.to_string();
        assert!(msg.contains("line 1"), "{msg}");
        assert!(msg.contains("Materials"), "{msg}");
        assert!(msg.contains("Job"), "{msg}");
        assert!(msg.contains("Job 42"), "{msg}");
    }

    #[test]
    fn check_line_segments_refuses_wrong_type_duplicate_type_and_unknown_segment() {
        let type_a = id(10);
        let type_b = id(20);
        let seg_a1 = id(101);
        let seg_a2 = id(102);
        let seg_missing = id(999);
        let acct = id(5000);

        let statuses = BTreeMap::from([
            (
                seg_a1,
                SegmentInfo {
                    segment_type_id: type_a,
                    segment_type_name: Some("Property".into()),
                    status: SegmentStatus::Open,
                    name: Some("Oak St".into()),
                },
            ),
            (
                seg_a2,
                SegmentInfo {
                    segment_type_id: type_a,
                    segment_type_name: Some("Property".into()),
                    status: SegmentStatus::Active,
                    name: Some("Elm Ave".into()),
                },
            ),
        ]);

        // Segment belongs to type_a, declared as type_b.
        let wrong_type = vec![SegmentCheckLine {
            account_id: acct,
            account_name: Some("Rent".into()),
            segments: vec![LineSegmentAssignment {
                segment_type_id: type_b,
                segment_id: seg_a1,
            }],
        }];
        let err = check_line_segments(&wrong_type, &BTreeMap::new(), &statuses).unwrap_err();
        assert_eq!(err.code(), "segment_wrong_type");
        assert!(matches!(
            err,
            SegmentError::SegmentWrongType {
                declared_segment_type_id,
                actual_segment_type_id,
                ..
            } if declared_segment_type_id == type_b && actual_segment_type_id == type_a
        ));

        // Two segments of the same type on one line.
        let dup_type = vec![SegmentCheckLine {
            account_id: acct,
            account_name: Some("Rent".into()),
            segments: vec![
                LineSegmentAssignment {
                    segment_type_id: type_a,
                    segment_id: seg_a1,
                },
                LineSegmentAssignment {
                    segment_type_id: type_a,
                    segment_id: seg_a2,
                },
            ],
        }];
        let err = check_line_segments(&dup_type, &BTreeMap::new(), &statuses).unwrap_err();
        assert_eq!(err.code(), "duplicate_line_segment_type");
        assert!(matches!(
            err,
            SegmentError::DuplicateSegmentType {
                line: 0,
                segment_type_id,
                ..
            } if segment_type_id == type_a
        ));

        // Unknown segment id.
        let unknown = vec![SegmentCheckLine {
            account_id: acct,
            account_name: Some("Rent".into()),
            segments: vec![LineSegmentAssignment {
                segment_type_id: type_a,
                segment_id: seg_missing,
            }],
        }];
        let err = check_line_segments(&unknown, &BTreeMap::new(), &statuses).unwrap_err();
        assert_eq!(err.code(), "unknown_segment");
    }

    fn arb_open_status() -> impl Strategy<Value = SegmentStatus> {
        prop_oneof![
            Just(SegmentStatus::Open),
            Just(SegmentStatus::Active),
            Just(SegmentStatus::Complete),
        ]
    }

    proptest! {
        #[test]
        fn valid_regex_codes_always_pass(code in "[a-z][a-z0-9_]{0,40}") {
            prop_assert!(validate_segment_type_code(&code).is_ok());
        }

        #[test]
        fn invalid_prefix_codes_always_fail(code in "[A-Z0-9_-][a-z0-9_]{0,20}") {
            prop_assert_eq!(validate_segment_type_code(&code), Err(SegmentError::InvalidTypeCode));
        }

        #[test]
        fn lines_with_all_required_non_closed_segments_pass(
            statuses_vec in prop::collection::vec(arb_open_status(), 1..=5),
            req_count in 0usize..=5,
        ) {
            let n = statuses_vec.len();
            let req_n = req_count.min(n);
            let acct = id(9000);
            let mut seg_map = BTreeMap::new();
            let mut assignments = Vec::new();
            let mut reqs = Vec::new();

            for (i, st) in statuses_vec.into_iter().enumerate() {
                let tid = id((i + 1) as u128);
                let sid = id((i + 100) as u128);
                seg_map.insert(
                    sid,
                    SegmentInfo {
                        segment_type_id: tid,
                        segment_type_name: None,
                        status: st,
                        name: None,
                    },
                );
                assignments.push(LineSegmentAssignment {
                    segment_type_id: tid,
                    segment_id: sid,
                });
                if i < req_n {
                    reqs.push(RequiredSegmentType {
                        segment_type_id: tid,
                        segment_type_name: None,
                    });
                }
            }

            let req_map = BTreeMap::from([(acct, reqs)]);
            let lines = vec![SegmentCheckLine {
                account_id: acct,
                account_name: None,
                segments: assignments,
            }];
            prop_assert!(check_line_segments(&lines, &req_map, &seg_map).is_ok());
        }
    }
}
