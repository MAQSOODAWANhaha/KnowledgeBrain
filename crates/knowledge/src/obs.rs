//! Processing spans. Brain-aligned five-stage DAG. No Langfuse / Prometheus.

use crate::{ParseStatus, Span, SpanStatus};
use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

pub const KIND_ROOT: &str = "root";
pub const KIND_STAGE: &str = "stage";
pub const KIND_SUBSPAN: &str = "subspan";

pub const STATUS_PENDING: SpanStatus = SpanStatus::Pending;
pub const STATUS_RUNNING: SpanStatus = SpanStatus::Running;
pub const STATUS_DONE: SpanStatus = SpanStatus::Done;
pub const STATUS_FAILED: SpanStatus = SpanStatus::Failed;
pub const STATUS_SKIPPED: SpanStatus = SpanStatus::Skipped;
pub const STATUS_CANCELLED: SpanStatus = SpanStatus::Cancelled;

pub const ROOT_NAME: &str = "document_processing";
pub const SPAN_DOCREADER: &str = "docreader";
pub const SPAN_CHUNKING: &str = "chunking";
pub const SPAN_EMBEDDING: &str = "embedding";
pub const SPAN_MULTIMODAL: &str = "multimodal";
pub const SPAN_POSTPROCESS: &str = "postprocess";

pub const ALL_STAGES: [&str; 5] = [
    SPAN_DOCREADER,
    SPAN_CHUNKING,
    SPAN_EMBEDDING,
    SPAN_MULTIMODAL,
    SPAN_POSTPROCESS,
];

pub fn kind_of(name: &str) -> &'static str {
    if name == ROOT_NAME {
        KIND_ROOT
    } else if ALL_STAGES.contains(&name) {
        KIND_STAGE
    } else {
        KIND_SUBSPAN
    }
}

pub fn normalize_status(status: &str) -> Result<SpanStatus, serde_json::Error> {
    serde_json::from_value(serde_json::Value::String(status.to_owned()))
}

pub fn stage_satisfied(rows: &[Span], name: &str) -> bool {
    rows.iter()
        .any(|s| s.name == name && (s.status == STATUS_DONE || s.status == STATUS_SKIPPED))
}

/// Whether `stage` may start given already-recorded rows. Embedding and
/// multimodal only need chunking; postprocess joins both siblings.
/// True when this document has no stage tracking yet (legacy / unit tests)
/// or when the DAG join for `stage` is satisfied.
pub fn can_start_stage_or_legacy(stage: &str, rows: &[Span]) -> bool {
    let tracked = rows.iter().any(|s| {
        s.kind == KIND_ROOT || s.kind == KIND_STAGE || ALL_STAGES.contains(&s.name.as_str())
    });
    if !tracked {
        return true;
    }
    can_start_stage(stage, rows)
}

pub fn can_start_stage(stage: &str, rows: &[Span]) -> bool {
    match stage {
        SPAN_DOCREADER => true,
        SPAN_CHUNKING => stage_satisfied(rows, SPAN_DOCREADER),
        SPAN_EMBEDDING | SPAN_MULTIMODAL => stage_satisfied(rows, SPAN_CHUNKING),
        SPAN_POSTPROCESS => {
            stage_satisfied(rows, SPAN_EMBEDDING) && stage_satisfied(rows, SPAN_MULTIMODAL)
        }
        _ => true,
    }
}

/// Stages that cannot run after `stage` fails (siblings, not tree children).
pub fn dependents_of(stage: &str) -> &'static [&'static str] {
    match stage {
        SPAN_DOCREADER => &[
            SPAN_CHUNKING,
            SPAN_EMBEDDING,
            SPAN_MULTIMODAL,
            SPAN_POSTPROCESS,
        ],
        SPAN_CHUNKING => &[SPAN_EMBEDDING, SPAN_MULTIMODAL, SPAN_POSTPROCESS],
        SPAN_EMBEDDING | SPAN_MULTIMODAL => &[SPAN_POSTPROCESS],
        _ => &[],
    }
}

pub fn current_step(spans: &[Span]) -> Option<&Span> {
    spans
        .iter()
        .find(|s| s.kind == KIND_STAGE && s.status == STATUS_RUNNING)
        .or_else(|| spans.iter().rev().find(|s| s.kind == KIND_STAGE))
}

#[derive(Debug, Clone, Serialize)]
pub struct TraceNode {
    pub span_id: Option<Uuid>,
    pub parent_span_id: Option<Uuid>,
    pub name: String,
    pub kind: String,
    pub status: SpanStatus,
    pub attempt: i32,
    pub output: Option<serde_json::Value>,
    pub error_message: String,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub duration_ms: Option<i64>,
    pub children: Vec<TraceNode>,
}

pub fn build_trace(
    attempt: i32,
    parse_status: ParseStatus,
    rows: &[Span],
) -> (TraceNode, String, Option<Span>) {
    let status = unrecorded_span_status(parse_status);
    let recorded = scan_trace_rows(rows);
    let mut root = match &recorded.root {
        Some(span) => node_from(span),
        None => unrecorded_trace_node(ROOT_NAME, KIND_ROOT, status, attempt, None),
    };
    let root_id = root.span_id;
    let mut seen_stages = std::collections::HashSet::new();
    for row in rows {
        if root_id.is_some_and(|id| row.span_id == id) {
            continue;
        }
        if row.kind == KIND_STAGE {
            seen_stages.insert(row.name.clone());
        }
        place_trace_span(&mut root, root_id, row);
    }
    fill_unrecorded_stages(&mut root, &seen_stages, status, attempt, root_id);
    (root, recorded.current_stage, recorded.last_fail)
}

struct RecordedTrace {
    root: Option<Span>,
    current_stage: String,
    last_fail: Option<Span>,
}

fn unrecorded_span_status(parse_status: ParseStatus) -> SpanStatus {
    match parse_status {
        ParseStatus::Completed => STATUS_DONE,
        ParseStatus::Failed => STATUS_FAILED,
        ParseStatus::Cancelled | ParseStatus::Deleting | ParseStatus::Deleted => STATUS_CANCELLED,
        _ => STATUS_PENDING,
    }
}

/// First root, first running stage, and the latest failure, in row order.
fn scan_trace_rows(rows: &[Span]) -> RecordedTrace {
    let mut recorded = RecordedTrace {
        root: None,
        current_stage: String::new(),
        last_fail: None,
    };
    for row in rows {
        if row.kind == KIND_ROOT && recorded.root.is_none() {
            recorded.root = Some(row.clone());
        }
        if row.kind == KIND_STAGE
            && row.status == STATUS_RUNNING
            && recorded.current_stage.is_empty()
        {
            recorded.current_stage = row.name.clone();
        }
        if row.status == STATUS_FAILED {
            recorded.last_fail = Some(row.clone());
        }
    }
    recorded
}

fn unrecorded_trace_node(
    name: &str,
    kind: &str,
    status: SpanStatus,
    attempt: i32,
    parent_span_id: Option<Uuid>,
) -> TraceNode {
    TraceNode {
        span_id: None,
        parent_span_id,
        name: name.into(),
        kind: kind.into(),
        status,
        attempt,
        output: None,
        error_message: String::new(),
        started_at: None,
        finished_at: None,
        duration_ms: None,
        children: Vec::new(),
    }
}

fn place_trace_span(root: &mut TraceNode, root_id: Option<Uuid>, row: &Span) {
    let child = node_from(row);
    if row.parent_span_id.is_some() && row.parent_span_id == root_id {
        root.children.push(child);
    } else if let Some(parent_id) = row.parent_span_id {
        if !attach_child(root, parent_id, child) {
            root.children.push(node_from(row));
        }
    } else if row.kind != KIND_ROOT {
        root.children.push(child);
    }
}

fn fill_unrecorded_stages(
    root: &mut TraceNode,
    seen_stages: &std::collections::HashSet<String>,
    status: SpanStatus,
    attempt: i32,
    root_id: Option<Uuid>,
) {
    for name in ALL_STAGES {
        if seen_stages.contains(name) {
            continue;
        }
        root.children.push(unrecorded_trace_node(
            name, KIND_STAGE, status, attempt, root_id,
        ));
    }
}

fn node_from(r: &Span) -> TraceNode {
    TraceNode {
        span_id: Some(r.span_id),
        parent_span_id: r.parent_span_id,
        name: r.name.clone(),
        kind: r.kind.clone(),
        status: r.status,
        attempt: r.attempt,
        output: r.output.clone(),
        error_message: r.error_message.clone(),
        started_at: Some(r.started_at),
        finished_at: r.finished_at,
        duration_ms: r.duration_ms,
        children: Vec::new(),
    }
}

fn attach_child(node: &mut TraceNode, parent_id: Uuid, child: TraceNode) -> bool {
    if node.span_id == Some(parent_id) {
        node.children.push(child);
        return true;
    }
    for c in &mut node.children {
        if attach_child(c, parent_id, child.clone()) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_span_status_is_not_success() {
        assert!(normalize_status("unexpected-state").is_err());
        assert_eq!(normalize_status("ok").unwrap(), STATUS_DONE);
        assert_eq!(normalize_status("error").unwrap(), STATUS_FAILED);
    }

    fn span(did: Uuid, name: &str, status: SpanStatus) -> Span {
        let kind = if name == ROOT_NAME {
            KIND_ROOT
        } else {
            KIND_STAGE
        };
        Span {
            span_id: Uuid::new_v4(),
            document_id: did,
            attempt: 1,
            name: name.to_string(),
            parent_span_id: None,
            kind: kind.to_string(),
            status,
            output: None,
            error_message: String::new(),
            started_at: Utc::now(),
            finished_at: if status == STATUS_RUNNING {
                None
            } else {
                Some(Utc::now())
            },
            duration_ms: None,
        }
    }

    #[test]
    fn current_step_prefers_running() {
        let did = Uuid::new_v4();
        let steps = vec![
            span(did, ROOT_NAME, STATUS_RUNNING),
            span(did, SPAN_DOCREADER, STATUS_DONE),
            span(did, SPAN_CHUNKING, STATUS_RUNNING),
        ];
        let cur = current_step(&steps).unwrap();
        assert_eq!(cur.name, SPAN_CHUNKING);
        assert_eq!(cur.status, STATUS_RUNNING);
    }

    #[test]
    fn build_trace_always_has_five_stages() {
        let (tree, current, fail) = build_trace(1, ParseStatus::Processing, &[]);
        assert_eq!(tree.name, ROOT_NAME);
        assert_eq!(tree.children.len(), 5);
        assert!(current.is_empty());
        assert!(fail.is_none());
        assert!(tree.children.iter().all(|c| c.status == STATUS_PENDING));
    }

    #[test]
    fn build_trace_completed_without_rows_is_done() {
        let (tree, _, _) = build_trace(1, ParseStatus::Completed, &[]);
        assert_eq!(tree.status, STATUS_DONE);
        assert!(tree.children.iter().all(|c| c.status == STATUS_DONE));
    }

    #[test]
    fn dependents_match_brain_dag() {
        assert!(dependents_of(SPAN_CHUNKING).contains(&SPAN_EMBEDDING));
        assert!(dependents_of(SPAN_CHUNKING).contains(&SPAN_MULTIMODAL));
        assert!(!dependents_of(SPAN_EMBEDDING).contains(&SPAN_MULTIMODAL));
        assert!(dependents_of(SPAN_EMBEDDING).contains(&SPAN_POSTPROCESS));
    }

    #[test]
    fn postprocess_waits_for_both_siblings() {
        let did = Uuid::new_v4();
        let mut rows = vec![
            span(did, ROOT_NAME, STATUS_RUNNING),
            span(did, SPAN_DOCREADER, STATUS_DONE),
            span(did, SPAN_CHUNKING, STATUS_DONE),
            span(did, SPAN_EMBEDDING, STATUS_DONE),
            span(did, SPAN_MULTIMODAL, STATUS_RUNNING),
        ];
        assert!(!can_start_stage(SPAN_POSTPROCESS, &rows));
        rows[4].status = STATUS_DONE;
        assert!(can_start_stage(SPAN_POSTPROCESS, &rows));
    }

    #[test]
    fn skipped_multimodal_unblocks_postprocess() {
        let did = Uuid::new_v4();
        let rows = vec![
            span(did, ROOT_NAME, STATUS_RUNNING),
            span(did, SPAN_DOCREADER, STATUS_DONE),
            span(did, SPAN_CHUNKING, STATUS_DONE),
            span(did, SPAN_EMBEDDING, STATUS_DONE),
            span(did, SPAN_MULTIMODAL, STATUS_SKIPPED),
        ];
        assert!(can_start_stage(SPAN_POSTPROCESS, &rows));
    }
}
