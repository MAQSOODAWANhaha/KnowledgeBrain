//! Optional Neo4j projection. Extract always writes Postgres; this is extra.

use crate::{DocJob, GraphNode, GraphRelation};
use serde_json::{Value, json};
use uuid::Uuid;

pub fn configured() -> bool {
    !http_url().is_empty()
}

pub fn sync_document_job(job: &DocJob) -> Result<(), String> {
    if !configured() {
        return Ok(());
    }
    sync_parts(
        &job.document,
        job.graph.values().filter(|n| {
            n.document_id == job.document.id && n.version_id == job.document.product_version_id
        }),
        job.relations.values().filter(|r| {
            r.document_id == job.document.id && r.version_id == job.document.product_version_id
        }),
    )
}

fn sync_parts<'a>(
    doc: &crate::Document,
    nodes: impl Iterator<Item = &'a GraphNode>,
    relations: impl Iterator<Item = &'a GraphRelation>,
) -> Result<(), String> {
    delete_document(doc.product_version_id, doc.id)?;
    let mut statements = Vec::new();
    statements.extend(nodes.map(entity_merge_statement));
    statements.extend(relations.map(relation_merge_statement));
    if statements.is_empty() {
        return Ok(());
    }
    cypher(&statements)?;
    Ok(())
}

/// One entity, keyed by version, document, and name. Chunk ids replace the stored list.
fn entity_merge_statement(node: &GraphNode) -> Value {
    let chunk_ids: Vec<String> = node.chunk_ids.iter().map(ToString::to_string).collect();
    json!({
        "statement":
            "MERGE (e:KbEntity {key: $key}) \
             SET e.name = $name, e.version_id = $vid, e.document_id = $did, \
                 e.chunk_ids = $ids",
        "parameters": {
            "key": entity_key(node.version_id, node.document_id, &node.name),
            "name": node.name,
            "vid": node.version_id.to_string(),
            "did": node.document_id.to_string(),
            "ids": chunk_ids,
        }
    })
}

/// A relation is written only when both entity keys already exist in this batch.
fn relation_merge_statement(relation: &GraphRelation) -> Value {
    json!({
        "statement":
            "MATCH (a:KbEntity {key: $a}), \
                   (b:KbEntity {key: $b}) \
             MERGE (a)-[rel:KB_REL {rel_type: $rel}]->(b) \
             SET rel.version_id = $vid, rel.document_id = $did",
        "parameters": {
            "a": entity_key(relation.version_id, relation.document_id, &relation.node1),
            "b": entity_key(relation.version_id, relation.document_id, &relation.node2),
            "rel": relation.rel_type,
            "vid": relation.version_id.to_string(),
            "did": relation.document_id.to_string(),
        }
    })
}

pub fn delete_document(version_id: Uuid, document_id: Uuid) -> Result<(), String> {
    if !configured() {
        return Ok(());
    }
    cypher(&[json!({
        "statement":
            "MATCH (e:KbEntity {version_id: $vid, document_id: $did}) DETACH DELETE e",
        "parameters": {
            "vid": version_id.to_string(),
            "did": document_id.to_string(),
        }
    })])?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct NeoNode {
    pub name: String,
    pub document_id: Uuid,
    pub chunk_ids: Vec<Uuid>,
}

pub fn search_names(version_id: Uuid, query: &str) -> Result<Vec<NeoNode>, String> {
    if !configured() {
        return Ok(Vec::new());
    }
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let body = cypher(&[name_search_statement(version_id, query)])?;
    Ok(nodes_from_name_search(&body))
}

/// Case-insensitive name containment, capped at 50 entities in one version.
fn name_search_statement(version_id: Uuid, query: &str) -> Value {
    json!({
        "statement":
            "MATCH (e:KbEntity {version_id: $vid}) \
             WHERE toLower(e.name) CONTAINS toLower($q) \
                OR toLower($q) CONTAINS toLower(e.name) \
             RETURN e.name AS name, e.document_id AS document_id, e.chunk_ids AS chunk_ids \
             LIMIT 50",
        "parameters": {
            "vid": version_id.to_string(),
            "q": query,
        }
    })
}

/// The first result's `data` rows. A missing result is no nodes.
fn nodes_from_name_search(body: &Value) -> Vec<NeoNode> {
    body["results"][0]["data"]
        .as_array()
        .map(|rows| rows.iter().filter_map(node_from_name_search_row).collect())
        .unwrap_or_default()
}

/// Columns are name, document id, then chunk ids.
/// A shorter row or a blank name is not a node.
/// An unreadable document id is nil. Unreadable chunk ids are dropped.
fn node_from_name_search_row(row: &Value) -> Option<NeoNode> {
    let columns = row["row"].as_array()?;
    if columns.len() < 3 {
        return None;
    }
    let name = columns[0].as_str().unwrap_or("").to_string();
    if name.is_empty() {
        return None;
    }
    Some(NeoNode {
        name,
        document_id: uuid_text(&columns[1]),
        chunk_ids: uuid_list(&columns[2]),
    })
}

fn uuid_text(value: &Value) -> Uuid {
    value
        .as_str()
        .and_then(|text| Uuid::parse_str(text).ok())
        .unwrap_or(Uuid::nil())
}

fn uuid_list(value: &Value) -> Vec<Uuid> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().and_then(|text| Uuid::parse_str(text).ok()))
                .collect()
        })
        .unwrap_or_default()
}

fn entity_key(version_id: Uuid, document_id: Uuid, name: &str) -> String {
    format!("{version_id}:{document_id}:{name}")
}

fn http_url() -> String {
    let v = std::env::var("KNOWLEDGEBRAIN_NEO4J_HTTP_URL").unwrap_or_default();
    if !v.is_empty() {
        return v;
    }
    std::env::var("NEO4J_HTTP_URL").unwrap_or_default()
}

fn username() -> String {
    std::env::var("KNOWLEDGEBRAIN_NEO4J_USERNAME")
        .or_else(|_| std::env::var("NEO4J_USERNAME"))
        .unwrap_or_else(|_| "neo4j".into())
}

fn password() -> String {
    std::env::var("KNOWLEDGEBRAIN_NEO4J_PASSWORD")
        .or_else(|_| std::env::var("NEO4J_PASSWORD"))
        .unwrap_or_default()
}

fn cypher(statements: &[Value]) -> Result<Value, String> {
    let base = http_url().trim_end_matches('/').to_string();
    let url = if base.ends_with("/db/neo4j/tx/commit") {
        base
    } else {
        format!("{base}/db/neo4j/tx/commit")
    };
    let user = username();
    let pass = password();
    let body = json!({ "statements": statements });
    let resp = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?
        .post(url)
        .basic_auth(user, Some(pass))
        .json(&body)
        .send()
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("neo4j http {}", resp.status()));
    }
    let v: Value = resp.json().map_err(|e| e.to_string())?;
    if let Some(errs) = v["errors"].as_array()
        && let Some(first) = errs.first()
    {
        let msg = first["message"].as_str().unwrap_or("neo4j error");
        return Err(msg.to_string());
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DocJob, Document, ProductVersion};

    fn job_with_graph() -> (DocJob, Uuid, Uuid) {
        let version = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = version.id;
        let doc = Document::new(vid, "t".into(), "t.txt".into(), 1, "h".into(), "k".into());
        let did = doc.id;
        let mut job = DocJob::for_test(doc, version);
        job.upsert_node(vid, did, "Widget", Uuid::new_v4());
        job.upsert_rel(vid, did, "Widget", "Spec", "mentions");
        (job, vid, did)
    }

    #[test]
    fn unconfigured_is_noop() {
        if configured() {
            return;
        }
        let (job, vid, did) = job_with_graph();
        assert!(sync_document_job(&job).is_ok());
        assert!(delete_document(vid, did).is_ok());
        assert!(search_names(vid, "Widget").unwrap().is_empty());
    }

    #[test]
    fn live_upsert_and_search() {
        if !configured() {
            if std::env::var("KNOWLEDGEBRAIN_REQUIRE_NEO4J_TESTS").as_deref() == Ok("1") {
                panic!("KNOWLEDGEBRAIN_REQUIRE_NEO4J_TESTS=1 requires Neo4j configuration");
            }
            eprintln!("skip: neo4j not configured");
            return;
        }
        let (job, vid, did) = job_with_graph();
        sync_document_job(&job).expect("neo4j sync");
        let found = search_names(vid, "widget").expect("neo4j search");
        assert!(
            found
                .iter()
                .any(|n| n.name == "Widget" && n.document_id == did),
            "{found:?}"
        );
        delete_document(vid, did).expect("neo4j delete");
        let gone = search_names(vid, "widget").expect("neo4j search after delete");
        assert!(gone.iter().all(|n| n.document_id != did), "{gone:?}");
    }

    #[test]
    fn name_search_rows_keep_named_entities_and_drop_unreadable_ids() {
        let document = Uuid::new_v4();
        let chunk = Uuid::new_v4();
        let body = json!({
            "results": [{
                "data": [
                    {"row": ["Widget", document.to_string(), [chunk.to_string(), "nope"]]},
                    {"row": ["", document.to_string(), []]},
                    {"row": ["OnlyName", document.to_string()]},
                    {"row": [1, document.to_string(), []]},
                    {"row": ["Orphan", "not-a-uuid", "not-a-list"]}
                ]
            }]
        });
        let nodes = nodes_from_name_search(&body);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].name, "Widget");
        assert_eq!(nodes[0].document_id, document);
        assert_eq!(nodes[0].chunk_ids, vec![chunk]);
        assert_eq!(nodes[1].name, "Orphan");
        assert_eq!(nodes[1].document_id, Uuid::nil());
        assert!(nodes[1].chunk_ids.is_empty());
        assert!(nodes_from_name_search(&json!({})).is_empty());
    }

    #[test]
    fn entity_keys_isolate_document_and_version_without_deployment_configuration() {
        let version = Uuid::new_v4();
        let document = Uuid::new_v4();
        let key = entity_key(version, document, "Common");
        assert_eq!(key, format!("{version}:{document}:Common"));
        assert_ne!(key, entity_key(Uuid::new_v4(), document, "Common"));
        assert_ne!(key, entity_key(version, Uuid::new_v4(), "Common"));
        assert_ne!(key, entity_key(version, document, "Other"));
    }
}
