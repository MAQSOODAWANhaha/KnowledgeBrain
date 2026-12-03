//! chunk:extract — no NEO4J_ENABLE gate. Namespace is (version, document).
//! Runtime follows brain `extract.go` + Formater, not token-split.

mod neo4j;
mod parse;
mod prompt;
#[path = "sql.rs"]
pub(crate) mod sql;

pub use neo4j::{
    NeoNode, configured as neo4j_configured, delete_document, search_names, sync_document_job,
};

pub use parse::{parse_graph, stub_extract_json};
pub use prompt::{
    DEFAULT_RELATION_TAGS, ENTITY_PROMPT, EXTRACT_GRAPH_PROMPT, RELATION_PROMPT,
    render_extract_messages, render_system_prompt,
};

use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractOutcome {
    Done,
    Superseded,
}

pub fn extract_chunk_on_job(
    job: &mut crate::DocJob,
    chunk_id: Uuid,
    job_attempt: i32,
) -> Result<ExtractOutcome, String> {
    let doc = job.document.clone();
    if crate::enrichment::attempt_superseded(doc.attempt, job_attempt) {
        return Ok(ExtractOutcome::Superseded);
    }
    if doc.parse_status.is_aborted() {
        return Ok(close_extract(job));
    }
    if !job.version.extract_enabled {
        return Ok(close_extract(job));
    }
    let Some(chunk) = job.chunks.get(&chunk_id).cloned() else {
        return Ok(close_extract(job));
    };
    let graph = extracted_graph(&chunk.content, &job.version)?;
    if !job.chunks.contains_key(&chunk_id) {
        return Ok(close_extract(job));
    }
    remember_extracted_graph(job, &chunk, &graph);
    Ok(close_extract(job))
}

/// Close this extract subtask. A superseded attempt must not call this.
fn close_extract(job: &mut crate::DocJob) -> ExtractOutcome {
    job.finalize_subtask();
    ExtractOutcome::Done
}

/// Model graph for one chunk. An unconfigured stub model falls back to local names.
fn extracted_graph(
    content: &str,
    version: &crate::ProductVersion,
) -> Result<parse::GraphData, String> {
    let (system, user) = prompt::render_extract_messages(
        content,
        prompt::DEFAULT_RELATION_TAGS,
        &version.extract_custom_instructions,
        prompt::DEFAULT_EXAMPLE_TEXT,
        &prompt::default_example_nodes(),
        &prompt::default_example_rels(),
    );
    let raw = crate::enrichment::chat_complete(&system, &user, &version.summary_model_id)?;
    match parse::parse_graph(&raw) {
        Ok(graph) => Ok(graph),
        Err(_) if is_stub_chat(&version.summary_model_id) => {
            Ok(parse::parse_graph(&parse::stub_extract_json(content)).unwrap_or_default())
        }
        Err(error) => Err(error),
    }
}

/// Blank entity names and blank relation endpoints are not stored.
fn remember_extracted_graph(
    job: &mut crate::DocJob,
    chunk: &crate::Chunk,
    graph: &parse::GraphData,
) {
    for node in &graph.nodes {
        if node.name.trim().is_empty() {
            continue;
        }
        job.upsert_node(
            chunk.product_version_id,
            chunk.document_id,
            &node.name,
            chunk.id,
        );
    }
    for relation in &graph.relations {
        if relation.node1.trim().is_empty() || relation.node2.trim().is_empty() {
            continue;
        }
        job.upsert_rel(
            chunk.product_version_id,
            chunk.document_id,
            &relation.node1,
            &relation.node2,
            &relation.rel_type,
        );
    }
}

fn is_stub_chat(model_id: &str) -> bool {
    platform::chat_base_url().is_empty() && (model_id == "stub-chat" || model_id.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Chunk, DocJob, Document, ProductVersion};

    fn text_chunk(did: Uuid, vid: Uuid, content: &str) -> Chunk {
        Chunk {
            id: Uuid::new_v4(),
            document_id: did,
            product_version_id: vid,
            chunk_type: "text".into(),
            content: content.into(),
            context_header: String::new(),
            start_at: 0,
            end_at: content.chars().count() as i32,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        }
    }

    #[test]
    fn upsert_unions_chunk_ids() {
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = v.id;
        let doc = Document::new(vid, "t".into(), "a.txt".into(), 1, "h".into(), "h".into());
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let c1 = text_chunk(did, vid, "Alpha device throughput");
        let c2 = text_chunk(did, vid, "Alpha switch fabric");
        job.chunks.insert(c1.id, c1.clone());
        job.chunks.insert(c2.id, c2.clone());
        extract_chunk_on_job(&mut job, c1.id, 0).unwrap();
        extract_chunk_on_job(&mut job, c2.id, 0).unwrap();
        let node = job
            .graph
            .values()
            .find(|n| n.name == "Alpha")
            .expect("Alpha node");
        assert!(node.chunk_ids.len() >= 2);
        assert!(
            job.relations.values().any(|r| r.rel_type == "RELATES_TO"),
            "stub path should emit a relation"
        );
    }

    #[test]
    fn superseded_extract_does_not_finalize() {
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = v.id;
        let mut doc = Document::new(vid, "t".into(), "a.txt".into(), 1, "h".into(), "h".into());
        doc.attempt = 2;
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let c = text_chunk(did, vid, "Alpha device throughput");
        job.chunks.insert(c.id, c.clone());
        let out = extract_chunk_on_job(&mut job, c.id, 1).unwrap();
        assert_eq!(out, ExtractOutcome::Superseded);
        assert_eq!(job.document.pending_subtasks_count, 1);
        assert!(job.graph.is_empty());
    }

    #[test]
    fn extract_disabled_finalizes_without_nodes() {
        let mut v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        v.extract_enabled = false;
        let vid = v.id;
        let mut doc = Document::new(vid, "t".into(), "a.txt".into(), 1, "h".into(), "h".into());
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let c = text_chunk(did, vid, "Alpha device throughput");
        job.chunks.insert(c.id, c.clone());
        extract_chunk_on_job(&mut job, c.id, 0).unwrap();
        assert_eq!(job.document.pending_subtasks_count, 0);
        assert!(job.graph.is_empty());
    }

    #[test]
    fn extract_uses_effective_version_overrides() {
        let mut v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        v.extract_enabled = true;
        let vid = v.id;
        let mut doc = Document::new(vid, "t".into(), "a.txt".into(), 1, "h".into(), "h".into());
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        doc.process_overrides = Some(crate::ProcessOverrides {
            extract_config: Some(crate::ExtractOverride {
                enabled: false,
                text: String::new(),
            }),
            ..Default::default()
        });
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let c = text_chunk(did, vid, "Alpha device throughput");
        job.chunks.insert(c.id, c.clone());
        extract_chunk_on_job(&mut job, c.id, 0).unwrap();
        assert_eq!(job.document.pending_subtasks_count, 0);
        assert!(job.graph.is_empty());
    }

    #[test]
    fn extract_prompt_is_brain_extract_graph() {
        let (system, user) = render_extract_messages(
            "chunk body",
            DEFAULT_RELATION_TAGS,
            "",
            prompt::DEFAULT_EXAMPLE_TEXT,
            &prompt::default_example_nodes(),
            &prompt::default_example_rels(),
        );
        assert!(system.contains("Allowed relationship types are:"));
        assert!(system.contains("Author"));
        assert!(system.contains("William Shakespeare"));
        assert!(system.contains("# Examples"));
        assert!(!system.contains("graph_extraction_business_instructions"));
        assert!(user.contains("# Question"));
        assert!(user.contains("chunk body"));
        assert!(ENTITY_PROMPT.contains("EntityTypes"));
        assert!(RELATION_PROMPT.contains("relationship network"));
        let (with_rules, _) = render_extract_messages(
            "chunk body",
            DEFAULT_RELATION_TAGS,
            "  keep product names  ",
            "",
            &[],
            &[],
        );
        assert!(with_rules.contains("<graph_extraction_business_instructions>"));
        assert!(with_rules.contains("keep product names"));
        assert!(with_rules.contains(
            "do not conflict with the system-owned output format, citation, safety, or factuality rules."
        ));
    }
}
