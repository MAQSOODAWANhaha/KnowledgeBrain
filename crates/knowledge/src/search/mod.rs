//! Assembly and matching retrieval. Product Q&A reads Postgres.

mod answer;
pub(crate) mod hybrid;

pub use answer::{
    ANSWER_SYSTEM_PROMPT, AnswerRequest, AnswerResponse, Citation, answer_from_hits,
    render_answer_system,
};

use crate::index::{embed_index, keyword_score};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Requirement {
    pub id: String,
    pub text: String,
    #[serde(default = "one")]
    pub weight: f64,
    #[serde(default)]
    pub must: bool,
    #[serde(default)]
    pub tag_ids: Vec<Uuid>,
    #[serde(default)]
    pub use_library: bool,
}

fn one() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    #[serde(default = "assembly_mode")]
    pub mode: String,
    pub query: Option<String>,
    pub product_id: Option<Uuid>,
    pub version_id: Option<String>,
    #[serde(default)]
    pub include_library: bool,
    #[serde(default)]
    pub tag_ids: Vec<Uuid>,
    #[serde(default = "ten")]
    pub match_count: usize,
    #[serde(default = "yes")]
    pub expand_wiki: bool,
    #[serde(default = "yes")]
    pub expand_graph: bool,
    #[serde(default)]
    pub requirements: Vec<Requirement>,
    #[serde(default = "current_scope")]
    pub version_scope: String,
    #[serde(default)]
    pub product_ids: Vec<Uuid>,
    pub workspace_id: Option<Uuid>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default = "none_group")]
    pub group_by: String,
    #[serde(default)]
    pub tender_text: Option<String>,
}

fn none_group() -> String {
    "none".into()
}

pub fn over_fetch(match_count: usize, num_targets: usize) -> usize {
    let raw = match_count.max(1) * 5 * num_targets.max(1);
    raw.clamp(50, 500)
}

pub fn per_target_limit(match_count: usize, num_targets: usize) -> usize {
    let total = over_fetch(match_count, num_targets);
    (total / num_targets.max(1)).max(match_count.max(1))
}

/// Highest score first. `version` and `product` take turns so one group cannot
/// fill the cap. Any other grouping keeps only the top `match_count`.
fn apply_group_by(mut hits: Vec<Hit>, group_by: &str, match_count: usize) -> Vec<Hit> {
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let cap = match_count.max(1);
    if group_by != "version" && group_by != "product" {
        hits.truncate(cap);
        return hits;
    }
    round_robin_grouped_hits(hits, group_by, cap)
}

/// Rank 0 is each group's best hit. Groups are visited in id order, then the
/// next rank, until `cap` hits are chosen or every group is exhausted.
fn round_robin_grouped_hits(hits: Vec<Hit>, group_by: &str, cap: usize) -> Vec<Hit> {
    let mut groups: std::collections::BTreeMap<Uuid, Vec<Hit>> = std::collections::BTreeMap::new();
    for hit in hits {
        let key = if group_by == "version" {
            hit.version_id
        } else {
            hit.product_id
        };
        groups.entry(key).or_default().push(hit);
    }
    let mut chosen = Vec::new();
    let mut rank = 0usize;
    loop {
        let mut added = false;
        for group in groups.values() {
            if let Some(hit) = group.get(rank) {
                chosen.push(hit.clone());
                added = true;
                if chosen.len() >= cap {
                    return chosen;
                }
            }
        }
        if !added {
            break;
        }
        rank += 1;
    }
    chosen
}

fn split_tender_lines(raw: &str) -> Vec<String> {
    raw.lines()
        .map(|l| {
            l.trim()
                .trim_start_matches(|c: char| {
                    c.is_ascii_digit() || matches!(c, '.' | ')' | '-' | '、' | ' ')
                })
                .trim()
                .to_string()
        })
        .filter(|l| l.chars().count() >= 4)
        .take(30)
        .collect()
}

fn requirements_from_tender(tender: &str, model_id: &str, tag_ids: &[Uuid]) -> Vec<Requirement> {
    let prompt = "Split the following tender into discrete requirements. \
                  Output one requirement per line. No preamble.";
    let raw = crate::enrichment::chat_complete(prompt, tender, model_id).unwrap_or_default();
    let mut lines = split_tender_lines(&raw);
    if lines.is_empty() {
        lines = split_tender_lines(tender);
    }
    lines
        .into_iter()
        .enumerate()
        .map(|(i, text)| Requirement {
            id: format!("t{i}"),
            text,
            weight: 1.0,
            must: false,
            tag_ids: tag_ids.to_vec(),
            use_library: false,
        })
        .collect()
}

fn assembly_mode() -> String {
    "assembly".into()
}
fn ten() -> usize {
    10
}
fn yes() -> bool {
    true
}
fn current_scope() -> String {
    "current".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchEvidence {
    pub generation: i32,
    pub source_sha256: String,
    pub usable: bool,
    pub locations: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_start_byte: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub id: Uuid,
    pub content: String,
    pub score: f64,
    pub match_type: String,
    pub chunk_type: String,
    pub document_id: Uuid,
    pub document_title: String,
    pub product_id: Uuid,
    pub product_kind: String,
    pub version_id: Uuid,
    pub version_label: String,
    pub is_current: bool,
    pub tag_ids: Vec<Uuid>,
    pub tag_slugs: Vec<String>,
    pub start_at: i32,
    pub end_at: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_object_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<SearchEvidence>,
}

pub fn image_key_for_hit(
    chunk_type: &str,
    context_header: &str,
    doc_object_ref: &str,
) -> Option<String> {
    if !matches!(chunk_type, "image_ocr" | "image_caption") {
        return None;
    }
    if !context_header.is_empty() {
        Some(context_header.to_string())
    } else if !doc_object_ref.is_empty() {
        Some(doc_object_ref.to_string())
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssemblyResponse {
    pub hits: Vec<Hit>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReqResult {
    pub id: String,
    pub hit: bool,
    pub score: f64,
    pub hits: Vec<Hit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub product_id: Uuid,
    pub product_title: String,
    pub matched_version_id: Uuid,
    pub matched_version_label: String,
    pub score: f64,
    pub coverage: f64,
    pub unmet_must: Vec<String>,
    pub requirements: Vec<ReqResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClauseHit {
    pub id: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hits: Vec<Hit>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alts: Vec<ClauseAlt>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClauseAlt {
    pub document_id: Uuid,
    pub file_name: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchingResponse {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<Candidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clauses: Vec<ClauseHit>,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub struct SearchError {
    pub code: &'static str,
    pub message: String,
}

fn fuse_by_chunk_id(hits: Vec<Hit>) -> Vec<Hit> {
    let mut best: std::collections::HashMap<Uuid, Hit> = std::collections::HashMap::new();
    for h in hits {
        match best.get(&h.id) {
            Some(old) if old.score >= h.score => {}
            _ => {
                best.insert(h.id, h);
            }
        }
    }
    best.into_values().collect()
}

/// Assembly over 0004 `chunk_embeddings` when the memory store has no hits.
pub async fn assembly_pg(
    pool: &sqlx::PgPool,
    req: &SearchRequest,
    owner_user_id: Uuid,
) -> Result<AssemblyResponse, SearchError> {
    let product_id = owned_assembly_product(pool, req, owner_user_id).await?;
    let query = assembly_query(req)?;
    let targets = assembly_targets(pool, product_id, req).await?;
    let query_vector = assembly_query_vector(pool, &targets, &query).await?;
    let (hits, warnings) = collect_assembly_hits(
        pool,
        AssemblySearch {
            product_id,
            req,
            targets: &targets,
            query: &query,
            query_vector: &query_vector,
        },
    )
    .await?;
    Ok(AssemblyResponse { hits, warnings })
}

async fn owned_assembly_product(
    pool: &sqlx::PgPool,
    req: &SearchRequest,
    owner_user_id: Uuid,
) -> Result<Uuid, SearchError> {
    let product_id = req.product_id.ok_or(SearchError {
        code: "VALIDATION",
        message: "product_id required for assembly".into(),
    })?;
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_products p JOIN knowledge_workspaces w ON w.id=p.workspace_id
         WHERE p.id=$1 AND w.owner_user_id=$2 AND w.deleted_at IS NULL)",
    )
    .bind(product_id)
    .bind(owner_user_id)
    .fetch_one(pool)
    .await
    .map_err(|error| SearchError {
        code: "INTERNAL",
        message: error.to_string(),
    })?;
    if !owned {
        return Err(SearchError {
            code: "NOT_FOUND",
            message: "product not found".into(),
        });
    }
    Ok(product_id)
}

fn assembly_query(req: &SearchRequest) -> Result<String, SearchError> {
    let query = req.query.clone().unwrap_or_default();
    if query.trim().is_empty() {
        return Err(SearchError {
            code: "VALIDATION",
            message: "query required".into(),
        });
    }
    Ok(query)
}

async fn assembly_targets(
    pool: &sqlx::PgPool,
    product_id: Uuid,
    req: &SearchRequest,
) -> Result<Vec<Uuid>, SearchError> {
    let targets = crate::resolve_pg_assembly_targets(
        pool,
        product_id,
        req.version_id.as_deref(),
        req.include_library,
    )
    .await
    .map_err(|error| SearchError {
        code: "INTERNAL",
        message: error.to_string(),
    })?;
    if targets.is_empty() {
        let code = if req.version_id.as_deref() == Some("current") {
            "VALIDATION"
        } else {
            "NOT_FOUND"
        };
        return Err(SearchError {
            code,
            message: if code == "VALIDATION" {
                "no current version".into()
            } else {
                "version not found".into()
            },
        });
    }
    if targets.len() > 20 {
        return Err(SearchError {
            code: "TOO_MANY_TARGETS",
            message: "more than 20 target versions".into(),
        });
    }
    Ok(targets)
}

/// Resolve vector targets before touching the embedding provider. A keyword-only
/// version remains usable when no embedding service is configured.
async fn assembly_query_vector(
    pool: &sqlx::PgPool,
    targets: &[Uuid],
    query: &str,
) -> Result<String, SearchError> {
    let mut vector_targets = Vec::new();
    for version_id in targets {
        let (vector_on, _) = crate::version_indexing_flags(pool, *version_id)
            .await
            .map_err(|error| SearchError {
                code: "INTERNAL",
                message: error.to_string(),
            })?;
        if vector_on {
            vector_targets.push(*version_id);
        }
    }
    let models = crate::embedding_models_for_versions(pool, &vector_targets)
        .await
        .map_err(|error| SearchError {
            code: "INTERNAL",
            message: error.to_string(),
        })?;
    let mut seen: Option<String> = None;
    for (_, model_id) in &models {
        require_same_embedding_model(&mut seen, model_id)?;
    }
    query_vector_if_enabled(
        !vector_targets.is_empty(),
        seen.as_deref().unwrap_or(""),
        query,
    )
}

struct AssemblySearch<'a> {
    product_id: Uuid,
    req: &'a SearchRequest,
    targets: &'a [Uuid],
    query: &'a str,
    query_vector: &'a str,
}

/// Search four versions at a time. One failed version is a warning; every
/// version failing is an upstream error. Hits are fused and grouped after.
async fn collect_assembly_hits(
    pool: &sqlx::PgPool,
    search: AssemblySearch<'_>,
) -> Result<(Vec<Hit>, Vec<String>), SearchError> {
    let AssemblySearch {
        product_id,
        req,
        targets,
        query,
        query_vector,
    } = search;
    let limit = per_target_limit(req.match_count, targets.len()) as i64;
    let (vector_threshold, keyword_threshold) =
        crate::workspace_thresholds_for_product(pool, product_id)
            .await
            .unwrap_or((0.15, 0.3));
    let mut hits = Vec::new();
    let mut warnings = Vec::new();
    let mut failed = 0usize;
    for chunk in targets.chunks(4) {
        let mut handles = Vec::new();
        for version_id in chunk {
            let pool = pool.clone();
            let query = query.to_string();
            let query_vector = query_vector.to_string();
            let tags = req.tag_ids.clone();
            let wiki = req.expand_wiki;
            let graph = req.expand_graph;
            let version_id = *version_id;
            handles.push(tokio::spawn(async move {
                let rows = crate::hybrid_search_pg(
                    &pool,
                    version_id,
                    &query,
                    &query_vector,
                    &tags,
                    wiki,
                    limit,
                )
                .await;
                match rows {
                    Ok(rows) => {
                        let mut found =
                            hits_from_pg_rows(rows, vector_threshold, keyword_threshold);
                        if graph {
                            found.extend(
                                graph_hits_for_version(
                                    &pool,
                                    version_id,
                                    &query,
                                    limit as usize,
                                    keyword_threshold,
                                    &tags,
                                )
                                .await?,
                            );
                        }
                        Ok::<_, SearchError>(found)
                    }
                    Err(error) => Err(SearchError {
                        code: "INTERNAL",
                        message: error.to_string(),
                    }),
                }
            }));
        }
        for handle in handles {
            match handle.await {
                Ok(Ok(mut got)) => hits.append(&mut got),
                Ok(Err(error)) => {
                    failed += 1;
                    warnings.push(error.message);
                }
                Err(error) => {
                    failed += 1;
                    warnings.push(error.to_string());
                }
            }
        }
    }
    if failed == targets.len() && !targets.is_empty() {
        return Err(SearchError {
            code: "UPSTREAM",
            message: warnings.join("; "),
        });
    }
    let hits = apply_group_by(fuse_by_chunk_id(hits), &req.group_by, req.match_count);
    Ok((hits, warnings))
}

fn hits_from_pg_rows(
    rows: Vec<crate::PgSearchHit>,
    vector_threshold: f64,
    keyword_threshold: f64,
) -> Vec<Hit> {
    let mut hits = Vec::new();
    for row in rows {
        let Some((score, match_type)) =
            fused_channel_score(&row, vector_threshold, keyword_threshold)
        else {
            continue;
        };
        let score = boosted_search_score(score, &row);
        hits.push(Hit {
            id: row.chunk_id,
            content: row.content,
            score,
            match_type: match_type.into(),
            chunk_type: row.chunk_type.clone(),
            document_id: row.document_id,
            document_title: row.document_title,
            product_id: row.product_id,
            product_kind: row.product_kind,
            version_id: row.version_id,
            version_label: row.version_label,
            is_current: row.is_current,
            tag_ids: row.tag_ids,
            tag_slugs: row.tag_slugs,
            start_at: row.start_at,
            end_at: row.end_at,
            evidence: Some(row.evidence),
            image_object_ref: image_key_for_hit(
                &row.chunk_type,
                &row.context_header,
                &row.document_object_ref,
            ),
        });
    }
    hits
}

/// Drop a row that clears neither threshold. When both channels clear, fuse
/// them as `1-(1-v)*(1-k)`. A strictly higher keyword score names the match
/// keyword; otherwise it is vector.
fn fused_channel_score(
    row: &crate::PgSearchHit,
    vector_threshold: f64,
    keyword_threshold: f64,
) -> Option<(f64, &'static str)> {
    let vector_ok = row.vec_score >= vector_threshold && row.vec_score > 0.0;
    let keyword_ok = row.kw_score >= keyword_threshold && row.kw_score > 0.0;
    match (vector_ok, keyword_ok) {
        (true, true) => {
            let vector = row.vec_score.clamp(0.0, 1.0);
            let keyword = row.kw_score.clamp(0.0, 1.0);
            let kind = if row.kw_score > row.vec_score {
                "keyword"
            } else {
                "vector"
            };
            Some((1.0 - (1.0 - vector) * (1.0 - keyword), kind))
        }
        (true, false) => Some((row.vec_score, "vector")),
        (false, true) => Some((row.kw_score, "keyword")),
        (false, false) => None,
    }
}

/// Current product rows are 1.15× and wiki pages are 1.3×, in that order.
fn boosted_search_score(mut score: f64, row: &crate::PgSearchHit) -> f64 {
    if row.is_current && row.product_kind == "product" {
        score *= 1.15;
    }
    if row.chunk_type == "wiki_page" {
        score *= 1.3;
    }
    score
}

async fn graph_hits_for_version(
    pool: &sqlx::PgPool,
    version_id: Uuid,
    query: &str,
    match_count: usize,
    kth: f64,
    tag_ids: &[Uuid],
) -> Result<Vec<Hit>, SearchError> {
    let rows = crate::graph_hits_pg(pool, version_id, query, match_count.max(1) as i64, tag_ids)
        .await
        .map_err(|e| SearchError {
            code: "INTERNAL",
            message: e.to_string(),
        })?;
    Ok(rows
        .into_iter()
        .filter_map(|row| graph_search_hit(row, query, kth))
        .collect())
}

/// A keyword score at or above the threshold keeps that score.
/// A lower score still matches when the query contains the entity name, and
/// then the score is the threshold. Anything else is not a hit.
/// The hit text is `name: content`, with match type `graph` and chunk type `entity`.
fn graph_search_hit(row: crate::PgGraphHit, query: &str, keyword_threshold: f64) -> Option<Hit> {
    let keyword = keyword_score(query, &row.name);
    let name_in_query = query.to_lowercase().contains(&row.name.to_lowercase());
    if keyword < keyword_threshold && !name_in_query {
        return None;
    }
    let score = if keyword >= keyword_threshold {
        keyword
    } else {
        keyword_threshold
    };
    Some(Hit {
        id: row.chunk_id,
        content: format!("{}: {}", row.name, row.content),
        score,
        match_type: "graph".into(),
        chunk_type: "entity".into(),
        document_id: row.document_id,
        document_title: row.document_title,
        product_id: row.product_id,
        product_kind: row.product_kind,
        version_id: row.version_id,
        version_label: row.version_label,
        is_current: row.is_current,
        tag_ids: row.tag_ids,
        tag_slugs: row.tag_slugs,
        start_at: row.start_at,
        end_at: row.end_at,
        image_object_ref: None,
        evidence: None,
    })
}

/// Matching when the workspace index lives in Postgres, not the in-memory store.
pub async fn matching_pg(
    pool: &sqlx::PgPool,
    req: &SearchRequest,
    owner_user_id: Uuid,
) -> Result<MatchingResponse, SearchError> {
    if req.product_id.is_some() {
        return Err(SearchError {
            code: "VALIDATION",
            message: "product_id is forbidden for matching".into(),
        });
    }
    if req.scope.as_deref() == Some("company") {
        return matching_company_pg(pool, req, owner_user_id).await;
    }
    let target = matching_target(req)?;
    if let MatchingTarget::Workspace(workspace_id) = target {
        require_owned_workspace(pool, workspace_id, owner_user_id).await?;
    }
    let requirements = resolve_matching_requirements(pool, req, target).await?;
    let all_active = req.version_scope == "all_active";
    if matches!(target, MatchingTarget::ProductLines) {
        check_product_line_thresholds_pg(pool, owner_user_id).await?;
    }
    let versions = load_matching_product_versions(
        pool,
        matching_version_scope(target, owner_user_id, all_active),
        &req.product_ids,
    )
    .await?;
    let mut seen_embedding = None;
    for version in &versions {
        require_same_embedding_model(&mut seen_embedding, &version.embedding_model_id)?;
    }
    let library_ids =
        matching_library_versions(pool, req, target, &requirements, &mut seen_embedding).await?;
    let (candidates, warnings) =
        best_candidates_by_product(pool, req, target, &requirements, versions, &library_ids).await;
    finish_matching(candidates, warnings)
}

/// Product-line matching has no workspace. Every other non-company scope names one.
#[derive(Clone, Copy)]
enum MatchingTarget {
    ProductLines,
    Workspace(Uuid),
}

fn matching_target(req: &SearchRequest) -> Result<MatchingTarget, SearchError> {
    if req.scope.as_deref() == Some("product_lines") {
        return Ok(MatchingTarget::ProductLines);
    }
    req.workspace_id
        .map(MatchingTarget::Workspace)
        .ok_or(SearchError {
            code: "VALIDATION",
            message: "workspace required".into(),
        })
}

fn matching_version_scope(
    target: MatchingTarget,
    owner_user_id: Uuid,
    all_active: bool,
) -> MatchingVersionScope {
    match target {
        MatchingTarget::ProductLines => MatchingVersionScope::ProductLines {
            owner_user_id,
            all_active,
        },
        MatchingTarget::Workspace(workspace_id) => MatchingVersionScope::Workspace {
            workspace_id,
            all_active,
        },
    }
}

async fn require_owned_workspace(
    pool: &sqlx::PgPool,
    workspace_id: Uuid,
    owner_user_id: Uuid,
) -> Result<(), SearchError> {
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_workspaces WHERE id=$1 AND owner_user_id=$2 AND deleted_at IS NULL)",
    )
    .bind(workspace_id)
    .bind(owner_user_id)
    .fetch_one(pool)
    .await
    .map_err(|e| SearchError {
        code: "INTERNAL",
        message: e.to_string(),
    })?;
    if !owned {
        return Err(SearchError {
            code: "NOT_FOUND",
            message: "workspace not found".into(),
        });
    }
    Ok(())
}

/// Explicit requirements, else a tender split, else one requirement from `query`.
async fn resolve_matching_requirements(
    pool: &sqlx::PgPool,
    req: &SearchRequest,
    target: MatchingTarget,
) -> Result<Vec<Requirement>, SearchError> {
    let mut requirements = req.requirements.clone();
    if let MatchingTarget::Workspace(workspace_id) = target
        && requirements.is_empty()
        && let Some(tender) = &req.tender_text
        && !tender.trim().is_empty()
    {
        let model: String = sqlx::query_scalar(
            "SELECT COALESCE(pv.summary_model_id, 'stub-chat')
             FROM knowledge_products p
             JOIN knowledge_product_versions pv ON pv.id = p.current_version_id
             WHERE p.workspace_id = $1 AND p.kind = 'product' AND pv.status = 'active'
             LIMIT 1",
        )
        .bind(workspace_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "stub-chat".into());
        requirements = requirements_from_tender(tender, &model, &req.tag_ids);
    }
    if requirements.is_empty()
        && let Some(query) = &req.query
        && !query.trim().is_empty()
    {
        requirements.push(Requirement {
            id: "q0".into(),
            text: query.clone(),
            weight: 1.0,
            must: false,
            tag_ids: req.tag_ids.clone(),
            use_library: req.include_library,
        });
    }
    if requirements.is_empty() || requirements.len() > 30 {
        return Err(SearchError {
            code: "VALIDATION",
            message: "requirements must have 1–30 items".into(),
        });
    }
    for requirement in &requirements {
        if requirement.text.trim().is_empty() {
            return Err(SearchError {
                code: "VALIDATION",
                message: "requirement text empty".into(),
            });
        }
    }
    Ok(requirements)
}

/// Active library versions for a workspace match that asked for them.
/// A failed library read is an empty set, not an error.
async fn matching_library_versions(
    pool: &sqlx::PgPool,
    req: &SearchRequest,
    target: MatchingTarget,
    requirements: &[Requirement],
    seen_embedding: &mut Option<String>,
) -> Result<Vec<Uuid>, SearchError> {
    let MatchingTarget::Workspace(workspace_id) = target else {
        return Ok(Vec::new());
    };
    if !(req.include_library
        || requirements
            .iter()
            .any(|requirement| requirement.use_library))
    {
        return Ok(Vec::new());
    }
    let library_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT p.current_version_id FROM knowledge_products p
             JOIN knowledge_product_versions pv ON pv.id = p.current_version_id
             WHERE p.workspace_id = $1 AND p.kind = 'library'
               AND pv.status = 'active' AND pv.deleted_at IS NULL",
    )
    .bind(workspace_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    if !library_ids.is_empty() {
        let libraries = crate::embedding_models_for_versions(pool, &library_ids)
            .await
            .map_err(|e| SearchError {
                code: "INTERNAL",
                message: e.to_string(),
            })?;
        for (_, model_id) in libraries {
            require_same_embedding_model(seen_embedding, &model_id)?;
        }
    }
    Ok(library_ids)
}

/// One candidate per product: the highest-scoring version. A workspace match
/// keeps the first 50 product ids in sorted order.
async fn best_candidates_by_product(
    pool: &sqlx::PgPool,
    req: &SearchRequest,
    target: MatchingTarget,
    requirements: &[Requirement],
    versions: Vec<MatchingProductVersion>,
    library_ids: &[Uuid],
) -> (Vec<Candidate>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut by_product: std::collections::HashMap<Uuid, Vec<MatchingProductVersion>> =
        std::collections::HashMap::new();
    for version in versions {
        by_product
            .entry(version.product_id)
            .or_default()
            .push(version);
    }
    if matches!(target, MatchingTarget::Workspace(_)) && by_product.len() > 50 {
        let mut keys: Vec<Uuid> = by_product.keys().copied().collect();
        keys.sort();
        keys.truncate(50);
        by_product.retain(|product_id, _| keys.contains(product_id));
    }
    let mut candidates = Vec::new();
    for (product_id, versions) in by_product {
        let mut best: Option<Candidate> = None;
        let product_title = versions
            .first()
            .map(|version| version.product_name.clone())
            .unwrap_or_default();
        for version in &versions {
            let (candidate, version_warnings) = candidate_for_version(
                pool,
                MatchingVersion {
                    product_id,
                    product_title: &product_title,
                    version_id: version.version_id,
                    version_label: &version.version_label,
                    embedding_model_id: &version.embedding_model_id,
                },
                requirements,
                req,
                library_ids,
            )
            .await;
            warnings.extend(version_warnings);
            let replace = match &best {
                None => true,
                Some(current) => candidate.score > current.score,
            };
            if replace {
                best = Some(candidate);
            }
        }
        if let Some(candidate) = best {
            candidates.push(candidate);
        }
    }
    (candidates, warnings)
}

/// Met must-requirements rank first, then score. Warnings with no candidate
/// are an upstream failure.
fn finish_matching(
    mut candidates: Vec<Candidate>,
    warnings: Vec<String>,
) -> Result<MatchingResponse, SearchError> {
    candidates.sort_by(|left, right| {
        let left_met = left.unmet_must.is_empty();
        let right_met = right.unmet_must.is_empty();
        right_met.cmp(&left_met).then(
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    if candidates.is_empty() && !warnings.is_empty() {
        return Err(SearchError {
            code: "UPSTREAM",
            message: warnings.join("; "),
        });
    }
    Ok(MatchingResponse {
        candidates,
        clauses: Vec::new(),
        warnings,
    })
}

struct MatchingProductVersion {
    product_id: Uuid,
    product_name: String,
    version_id: Uuid,
    version_label: String,
    embedding_model_id: String,
}

/// Where `matching_pg` looks for active product versions.
enum MatchingVersionScope {
    ProductLines {
        owner_user_id: Uuid,
        all_active: bool,
    },
    Workspace {
        workspace_id: Uuid,
        all_active: bool,
    },
}

async fn load_matching_product_versions(
    pool: &sqlx::PgPool,
    scope: MatchingVersionScope,
    product_ids: &[Uuid],
) -> Result<Vec<MatchingProductVersion>, SearchError> {
    use sqlx::Row;
    fn internal(error: sqlx::Error) -> SearchError {
        SearchError {
            code: "INTERNAL",
            message: error.to_string(),
        }
    }
    let rows = match scope {
        MatchingVersionScope::ProductLines {
            owner_user_id,
            all_active,
        } => {
            sqlx::query(
                "SELECT p.id AS product_id, p.name AS product_name, pv.id AS version_id,
                        pv.label AS version_label, COALESCE(pv.embedding_model_id, '') AS emb
                 FROM knowledge_products p
                 JOIN knowledge_workspaces w ON w.id = p.workspace_id
                 JOIN knowledge_product_versions pv ON pv.product_id = p.id
                 WHERE COALESCE(w.kind, 'product_line') = 'product_line'
                   AND p.kind = 'product'
                   AND pv.deleted_at IS NULL
                   AND pv.status = 'active'
                   AND ($1 OR pv.id = p.current_version_id)
                   AND w.owner_user_id=$2 AND w.deleted_at IS NULL",
            )
            .bind(all_active)
            .bind(owner_user_id)
            .fetch_all(pool)
            .await
        }
        MatchingVersionScope::Workspace {
            workspace_id,
            all_active,
        } => {
            sqlx::query(
                "SELECT p.id AS product_id, p.name AS product_name, pv.id AS version_id,
                        pv.label AS version_label, COALESCE(pv.embedding_model_id, '') AS emb
                 FROM knowledge_products p
                 JOIN knowledge_product_versions pv ON pv.product_id = p.id
                 WHERE p.workspace_id = $1
                   AND p.kind = 'product'
                   AND pv.deleted_at IS NULL
                   AND pv.status = 'active'
                   AND ($2 OR pv.id = p.current_version_id)",
            )
            .bind(workspace_id)
            .bind(all_active)
            .fetch_all(pool)
            .await
        }
    }
    .map_err(internal)?;
    let mut versions = Vec::new();
    for row in rows {
        let product_id: Uuid = row.try_get("product_id").map_err(internal)?;
        if !product_ids.is_empty() && !product_ids.contains(&product_id) {
            continue;
        }
        versions.push(MatchingProductVersion {
            product_id,
            product_name: row.try_get("product_name").unwrap_or_default(),
            version_id: row.try_get("version_id").map_err(internal)?,
            version_label: row.try_get("version_label").unwrap_or_default(),
            embedding_model_id: row.try_get("emb").unwrap_or_default(),
        });
    }
    Ok(versions)
}

struct MatchingVersion<'a> {
    product_id: Uuid,
    product_title: &'a str,
    version_id: Uuid,
    version_label: &'a str,
    embedding_model_id: &'a str,
}

async fn candidate_for_version(
    pool: &sqlx::PgPool,
    version: MatchingVersion<'_>,
    requirements: &[Requirement],
    req: &SearchRequest,
    library_version_ids: &[Uuid],
) -> (Candidate, Vec<String>) {
    let mut warnings = Vec::new();
    let mut requirement_results = Vec::new();
    let mut weighted = 0.0;
    let mut weight_sum = 0.0;
    let mut hit_weight = 0.0;
    let mut unmet_must = Vec::new();
    for requirement in requirements {
        let mut hits = match pg_version_hits(
            pool,
            version.version_id,
            version.embedding_model_id,
            &requirement.text,
            req,
            &requirement.tag_ids,
        )
        .await
        {
            Ok(hits) => hits,
            Err(error) => {
                warnings.push(error.message);
                Vec::new()
            }
        };
        if req.include_library || requirement.use_library {
            for library_version_id in library_version_ids {
                match pg_version_hits(
                    pool,
                    *library_version_id,
                    version.embedding_model_id,
                    &requirement.text,
                    req,
                    &requirement.tag_ids,
                )
                .await
                {
                    Ok(mut extra) => hits.append(&mut extra),
                    Err(error) => warnings.push(error.message),
                }
            }
        }
        hits.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(req.match_count.max(1));
        let score = hits.first().map(|hit| hit.score).unwrap_or(0.0);
        let hit = score > 0.0;
        if requirement.must && !hit {
            unmet_must.push(requirement.id.clone());
        }
        weighted += requirement.weight * score;
        weight_sum += requirement.weight;
        if hit {
            hit_weight += requirement.weight;
        }
        requirement_results.push(ReqResult {
            id: requirement.id.clone(),
            hit,
            score,
            hits,
        });
    }
    let score = if weight_sum == 0.0 {
        0.0
    } else {
        weighted / weight_sum
    };
    let coverage = if weight_sum == 0.0 {
        0.0
    } else {
        hit_weight / weight_sum
    };
    (
        Candidate {
            product_id: version.product_id,
            product_title: version.product_title.to_string(),
            matched_version_id: version.version_id,
            matched_version_label: version.version_label.to_string(),
            score,
            coverage,
            unmet_must,
            requirements: requirement_results,
        },
        warnings,
    )
}

async fn check_product_line_thresholds_pg(
    pool: &sqlx::PgPool,
    owner_user_id: Uuid,
) -> Result<(), SearchError> {
    let rows = sqlx::query(
        "SELECT DISTINCT w.retrieval_config
         FROM knowledge_workspaces w WHERE w.kind = 'product_line' AND w.owner_user_id=$1 AND w.deleted_at IS NULL",
    )
    .bind(owner_user_id)
    .fetch_all(pool)
    .await
    .map_err(|e| SearchError {
        code: "INTERNAL",
        message: e.to_string(),
    })?;
    let mut seen: Option<(f64, f64)> = None;
    for r in rows {
        use sqlx::Row;
        let cfg: serde_json::Value = r.try_get("retrieval_config").unwrap_or_default();
        let v = cfg
            .get("vector_threshold")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.15);
        let k = cfg
            .get("keyword_threshold")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.3);
        match seen {
            None => seen = Some((v, k)),
            Some(prev) if prev != (v, k) => {
                return Err(SearchError {
                    code: "EMBEDDING_MISMATCH",
                    message: "product_line retrieval thresholds differ".into(),
                });
            }
            _ => {}
        }
    }
    Ok(())
}

/// Company scope searches the caller's active library versions.
/// The response has clauses and no product candidates.
async fn matching_company_pg(
    pool: &sqlx::PgPool,
    req: &SearchRequest,
    owner_user_id: Uuid,
) -> Result<MatchingResponse, SearchError> {
    let requirements = company_matching_requirements(req)?;
    let versions = company_library_versions(pool, owner_user_id).await?;
    let mut clauses = Vec::new();
    for requirement in &requirements {
        clauses.push(company_requirement_clause(pool, req, requirement, &versions).await?);
    }
    Ok(MatchingResponse {
        candidates: Vec::new(),
        clauses,
        warnings: Vec::new(),
    })
}

/// Explicit requirements, or one `q0` requirement from a non-empty query.
/// The count must be 1–30. Blank requirement text is not rejected here.
fn company_matching_requirements(req: &SearchRequest) -> Result<Vec<Requirement>, SearchError> {
    let mut requirements = req.requirements.clone();
    if requirements.is_empty()
        && let Some(query) = &req.query
        && !query.trim().is_empty()
    {
        requirements.push(Requirement {
            id: "q0".into(),
            text: query.clone(),
            weight: 1.0,
            must: false,
            tag_ids: req.tag_ids.clone(),
            use_library: false,
        });
    }
    if requirements.is_empty() || requirements.len() > 30 {
        return Err(SearchError {
            code: "VALIDATION",
            message: "requirements must have 1–30 items".into(),
        });
    }
    Ok(requirements)
}

struct CompanyLibraryVersion {
    version_id: Uuid,
    embedding_model_id: String,
}

/// Active library versions in company workspaces owned by this user.
/// `product_id` is read so a malformed row still fails before search.
async fn company_library_versions(
    pool: &sqlx::PgPool,
    owner_user_id: Uuid,
) -> Result<Vec<CompanyLibraryVersion>, SearchError> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT p.id AS product_id, pv.id AS version_id,
                COALESCE(pv.embedding_model_id, '') AS emb
         FROM knowledge_products p
         JOIN knowledge_workspaces w ON w.id = p.workspace_id
         JOIN knowledge_product_versions pv ON pv.id = p.current_version_id
         WHERE w.kind = 'company' AND p.kind = 'library'
           AND w.owner_user_id=$1 AND w.deleted_at IS NULL
           AND pv.status = 'active' AND pv.deleted_at IS NULL",
    )
    .bind(owner_user_id)
    .fetch_all(pool)
    .await
    .map_err(|error| SearchError {
        code: "INTERNAL",
        message: error.to_string(),
    })?;
    let mut versions = Vec::new();
    for row in rows {
        let _: Uuid = row.get("product_id");
        versions.push(CompanyLibraryVersion {
            version_id: row.get("version_id"),
            embedding_model_id: row.get("emb"),
        });
    }
    Ok(versions)
}

/// Best non-wiki, non-graph hit across the company libraries.
/// A non-positive score is a miss. Every later hit stays in `alts`.
async fn company_requirement_clause(
    pool: &sqlx::PgPool,
    req: &SearchRequest,
    requirement: &Requirement,
    versions: &[CompanyLibraryVersion],
) -> Result<ClauseHit, SearchError> {
    let mut hits = Vec::new();
    for version in versions {
        let mut version_hits = pg_version_hits(
            pool,
            version.version_id,
            &version.embedding_model_id,
            &requirement.text,
            req,
            &requirement.tag_ids,
        )
        .await?;
        version_hits.retain(|hit| hit.chunk_type != "wiki_page" && hit.match_type != "graph");
        hits.append(&mut version_hits);
    }
    hits.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let matched = hits.first().cloned().filter(|hit| hit.score > 0.0);
    let alts = hits
        .iter()
        .skip(1)
        .map(|hit| ClauseAlt {
            document_id: hit.document_id,
            file_name: hit.document_title.clone(),
            score: hit.score,
        })
        .collect();
    Ok(ClauseHit {
        id: requirement.id.clone(),
        outcome: if matched.is_some() {
            "hit".into()
        } else {
            "miss".into()
        },
        document_id: matched.as_ref().map(|hit| hit.document_id),
        version_id: matched.as_ref().map(|hit| hit.version_id),
        file_name: matched.as_ref().map(|hit| hit.document_title.clone()),
        score: matched.as_ref().map(|hit| hit.score),
        product_id: matched.as_ref().map(|hit| hit.product_id),
        hits: matched.into_iter().collect(),
        alts,
    })
}

fn require_same_embedding_model(
    seen: &mut Option<String>,
    model_id: &str,
) -> Result<(), SearchError> {
    if let Some(current) = seen.as_deref()
        && current != model_id
    {
        return Err(SearchError {
            code: "EMBEDDING_MISMATCH",
            message: "target versions use different embedding models".into(),
        });
    }
    if seen.is_none() {
        *seen = Some(model_id.to_string());
    }
    Ok(())
}

fn query_vector_if_enabled(
    vector_on: bool,
    model_id: &str,
    query: &str,
) -> Result<String, SearchError> {
    query_vector_with(vector_on, || {
        crate::index::query_embedding_model_id(model_id).map_err(|e| SearchError {
            code: "EMBEDDING_MISMATCH",
            message: e,
        })?;
        embed_index(query).map_err(|e| SearchError {
            code: "UPSTREAM",
            message: e,
        })
    })
}
fn query_vector_with(
    vector_on: bool,
    build: impl FnOnce() -> Result<Vec<f32>, SearchError>,
) -> Result<String, SearchError> {
    if vector_on {
        build().map(|vector| crate::vector_literal(&vector))
    } else {
        Ok(crate::vector_literal(&[]))
    }
}

async fn pg_version_hits(
    pool: &sqlx::PgPool,
    version_id: Uuid,
    model_id: &str,
    query: &str,
    req: &SearchRequest,
    tag_ids: &[Uuid],
) -> Result<Vec<Hit>, SearchError> {
    let (vector_on, _) = crate::version_indexing_flags(pool, version_id)
        .await
        .map_err(|e| SearchError {
            code: "INTERNAL",
            message: e.to_string(),
        })?;
    let qv = query_vector_if_enabled(vector_on, model_id, query)?;
    let rows = crate::hybrid_search_pg(
        pool,
        version_id,
        query,
        &qv,
        tag_ids,
        req.expand_wiki,
        per_target_limit(req.match_count, 1) as i64,
    )
    .await
    .map_err(|e| SearchError {
        code: "INTERNAL",
        message: e.to_string(),
    })?;
    let (vth, kth) = crate::workspace_thresholds_for_version(pool, version_id)
        .await
        .unwrap_or((0.15, 0.3));
    let mut hits = hits_from_pg_rows(rows, vth, kth);
    if req.expand_graph {
        hits.extend(
            graph_hits_for_version(pool, version_id, query, req.match_count, kth, tag_ids).await?,
        );
    }
    Ok(fuse_by_chunk_id(hits))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_only_query_never_validates_or_embeds() {
        assert!(
            query_vector_with(false, || panic!(
                "keyword search must not validate a model or call its provider"
            ))
            .is_ok()
        );
    }

    async fn connect_test_pool() -> Result<sqlx::PgPool, sqlx::Error> {
        let database_url = std::env::var("KNOWLEDGEBRAIN_TEST_DATABASE_URL").map_err(|_| {
            sqlx::Error::Configuration(
                "KNOWLEDGEBRAIN_TEST_DATABASE_URL is required for isolated PostgreSQL tests".into(),
            )
        })?;
        let options: sqlx::postgres::PgConnectOptions = database_url.parse()?;
        if options.get_host() != "127.0.0.1"
            || !options
                .get_database()
                .is_some_and(|name| name.starts_with("knowledgebrain_test_"))
        {
            return Err(sqlx::Error::Configuration(
                "PostgreSQL tests require a loopback knowledgebrain_test_* database".into(),
            ));
        }
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(16)
            .connect_with(options)
            .await
    }

    #[test]
    fn graph_search_hit_keeps_keyword_score_or_contained_name() {
        let document_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();
        let product_id = Uuid::new_v4();
        let version_id = Uuid::new_v4();
        let tag_id = Uuid::new_v4();
        let row = |name: &str| crate::PgGraphHit {
            name: name.into(),
            document_id,
            document_title: "Doc".into(),
            chunk_id,
            content: "body".into(),
            start_at: 3,
            end_at: 9,
            product_id,
            product_kind: "product".into(),
            version_id,
            version_label: "v1".into(),
            is_current: true,
            tag_ids: vec![tag_id],
            tag_slugs: vec!["ops".into()],
        };

        let keyword = graph_search_hit(row("Alpha"), "alpha beta", 0.5).expect("keyword score");
        assert_eq!(keyword.score, 0.5);
        assert_eq!(keyword.content, "Alpha: body");
        assert_eq!(keyword.match_type, "graph");
        assert_eq!(keyword.chunk_type, "entity");
        assert_eq!(keyword.id, chunk_id);
        assert_eq!(keyword.document_id, document_id);
        assert_eq!(keyword.document_title, "Doc");
        assert_eq!(keyword.product_id, product_id);
        assert_eq!(keyword.product_kind, "product");
        assert_eq!(keyword.version_id, version_id);
        assert_eq!(keyword.version_label, "v1");
        assert!(keyword.is_current);
        assert_eq!(keyword.tag_ids, vec![tag_id]);
        assert_eq!(keyword.tag_slugs, vec!["ops".to_string()]);
        assert_eq!(keyword.start_at, 3);
        assert_eq!(keyword.end_at, 9);
        assert!(keyword.image_object_ref.is_none());
        assert!(keyword.evidence.is_none());

        let contained = graph_search_hit(row("Widget"), "preWidget", 1.0).expect("name contained");
        assert_eq!(contained.score, 1.0);
        assert_eq!(contained.content, "Widget: body");
        assert!(graph_search_hit(row("Other"), "alpha", 0.5).is_none());
    }

    #[test]
    fn over_fetch_caps_and_floor() {
        assert_eq!(over_fetch(10, 1), 50);
        assert_eq!(over_fetch(10, 2), 100);
        assert_eq!(over_fetch(10, 20), 500);
        assert!(per_target_limit(10, 2) >= 10);
    }

    #[test]
    fn group_by_version_round_robins() {
        let mk = |id, vid, score| Hit {
            id,
            content: String::new(),
            score,
            match_type: "vector".into(),
            chunk_type: "text".into(),
            document_id: id,
            document_title: String::new(),
            product_id: Uuid::nil(),
            product_kind: "product".into(),
            version_id: vid,
            version_label: "v".into(),
            is_current: true,
            tag_ids: vec![],
            tag_slugs: vec![],
            start_at: 0,
            end_at: 0,
            image_object_ref: None,
            evidence: None,
        };
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let hits = vec![
            mk(Uuid::new_v4(), a, 0.9),
            mk(Uuid::new_v4(), a, 0.8),
            mk(Uuid::new_v4(), b, 0.7),
        ];
        let out = apply_group_by(hits, "version", 2);
        assert_eq!(out.len(), 2);
        assert_ne!(out[0].version_id, out[1].version_id);
    }

    #[test]
    fn fuse_keeps_higher_score_per_chunk() {
        let id = Uuid::new_v4();
        let mk = |score, kind: &str| Hit {
            id,
            content: kind.into(),
            score,
            match_type: kind.into(),
            chunk_type: "text".into(),
            document_id: id,
            document_title: String::new(),
            product_id: Uuid::nil(),
            product_kind: "product".into(),
            version_id: id,
            version_label: "v".into(),
            is_current: true,
            tag_ids: vec![],
            tag_slugs: vec![],
            start_at: 0,
            end_at: 0,
            image_object_ref: None,
            evidence: None,
        };
        let fused = fuse_by_chunk_id(vec![mk(0.2, "graph"), mk(0.8, "vector")]);
        assert_eq!(fused.len(), 1);
        assert!((fused[0].score - 0.8).abs() < 1e-9);
        assert_eq!(fused[0].match_type, "vector");
    }

    #[tokio::test]
    async fn matching_pg_returns_candidates_without_best_product() {
        let _permit = crate::TEST_PG_SERIAL
            .acquire()
            .await
            .expect("test semaphore closed");
        let Ok(pool) = connect_test_pool().await else {
            eprintln!("skip: isolated postgres test database not configured");
            return;
        };
        let owner = Uuid::new_v4();
        crate::insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
            .await
            .unwrap();
        let seeded = crate::create_workspace_with_library(&pool, owner, "Mt", "mt")
            .await
            .unwrap();
        let pid = Uuid::new_v4();
        let vid = Uuid::new_v4();
        crate::insert_product(
            &pool,
            pid,
            seeded.workspace_id,
            "product",
            "Switch",
            "switch",
            None,
        )
        .await
        .unwrap();
        crate::insert_version(&pool, vid, pid, "v1", crate::VersionStatus::Active, None)
            .await
            .unwrap();
        crate::set_product_current(&pool, pid, vid).await.unwrap();
        let did = Uuid::new_v4();
        crate::insert_document(
            &pool,
            crate::NewDocument {
                id: did,
                product_version_id: vid,
                title: "ds",
                file_name: "ds.txt",
                file_size: 20,
                file_hash: "121458e7133ee31878b0530193f304c0bf600aeff873aa89fd37250d8fa5d1ae",
                object_ref: "objects/121458e7133ee31878b0530193f304c0bf600aeff873aa89fd37250d8fa5d1ae",
            },
        )
        .await
        .unwrap();
        let cid = Uuid::new_v4();
        let text = "40Gbps throughput line card";
        crate::replace_document_chunks(
            &pool,
            did,
            &[crate::Chunk {
                id: cid,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: text.into(),
                context_header: String::new(),
                start_at: 0,
                end_at: text.len() as i32,
                parent_chunk_id: None,
                generated_questions: vec![],
                source_locator: None,
            }],
            &[crate::ChunkEmbedding {
                chunk_id: cid,
                product_version_id: vid,
                document_id: did,
                content: text.into(),
                vector: crate::index::stub_embed(text),
                tsv: String::new(),
            }],
        )
        .await
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        let before = crate::workflow::capture_document_state(&mut tx, did)
            .await
            .unwrap();
        sqlx::query("UPDATE knowledge_documents SET enable_status='enabled',index_ready=true,parse_status='completed' WHERE id=$1")
            .bind(did).execute(&mut *tx).await.unwrap();
        crate::workflow::record_document_change(&mut tx, did, before)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let req = SearchRequest {
            mode: "matching".into(),
            query: None,
            product_id: None,
            version_id: None,
            include_library: false,
            tag_ids: vec![],
            match_count: 5,
            expand_wiki: true,
            expand_graph: true,
            requirements: vec![Requirement {
                id: "r1".into(),
                text: "throughput".into(),
                weight: 1.0,
                must: true,
                tag_ids: vec![],
                use_library: false,
            }],
            version_scope: "current".into(),
            product_ids: vec![],
            workspace_id: Some(seeded.workspace_id),
            scope: None,
            group_by: "none".into(),
            tender_text: None,
        };
        let pg = matching_pg(&pool, &req, owner).await.unwrap();
        assert_eq!(pg.candidates.len(), 1);
        assert_eq!(pg.candidates[0].product_id, pid);
        assert!(pg.candidates[0].requirements[0].hit);
        assert!(!pg.candidates[0].requirements[0].hits.is_empty());
        let v = serde_json::to_value(&pg).unwrap();
        assert!(v.get("best_product_id").is_none());
    }

    #[test]
    fn bug367_keyword_rank_calibration_and_dual_channel_fusion() {
        use super::hybrid::{hybrid_pre_sort_score, normalize_pg_keyword_rank};

        assert_eq!(normalize_pg_keyword_rank(0.0), 0.0);
        assert_eq!(normalize_pg_keyword_rank(-0.5), 0.0);
        assert_eq!(normalize_pg_keyword_rank(f64::NAN), 0.0);
        let separated = normalize_pg_keyword_rank(0.05);
        let single = normalize_pg_keyword_rank(0.10);
        let double = normalize_pg_keyword_rank(0.20);
        assert!(separated > 0.33 && separated < 0.34);
        assert!((single - 0.5).abs() < 1e-12);
        assert!(double > 0.66 && double < 0.67);
        assert!(separated < single && single < double);

        let mk = |id, vec_score, kw_score| crate::PgSearchHit {
            chunk_id: id,
            content: String::new(),
            chunk_type: "text".into(),
            document_id: id,
            document_title: String::new(),
            product_id: Uuid::nil(),
            product_kind: "library".into(),
            version_id: Uuid::nil(),
            version_label: "v1".into(),
            is_current: false,
            start_at: 0,
            end_at: 10,
            vec_score,
            kw_score,
            tag_ids: vec![],
            tag_slugs: vec![],
            context_header: String::new(),
            document_object_ref: String::new(),
            evidence: SearchEvidence {
                generation: 1,
                source_sha256: String::new(),
                usable: true,
                locations: vec![],
                quote_start_byte: None,
            },
        };

        let distractor = Uuid::new_v4();
        let dual = Uuid::new_v4();
        let kw_only = Uuid::new_v4();
        let zero = Uuid::new_v4();

        // Dual-channel agreement (vec=0.55, kw=0.333 -> 0.70) lifts above vector-only distractor (0.62)
        // in both pre-sort and final scoring; single-channel vector score stays bit-for-bit 0.62.
        assert!(hybrid_pre_sort_score(0.55, separated) > hybrid_pre_sort_score(0.62, 0.0));
        let hits = hits_from_pg_rows(
            vec![
                mk(distractor, 0.62, 0.0),
                mk(dual, 0.55, separated),
                mk(kw_only, 0.0, single),
                mk(zero, 0.0, 0.0),
            ],
            0.15,
            0.3,
        );
        let fused = apply_group_by(fuse_by_chunk_id(hits), "none", 10);
        assert_eq!(fused.len(), 3);
        assert_eq!(fused[0].id, dual);
        assert!((fused[0].score - (1.0 - 0.45 * (1.0 - separated))).abs() < 1e-12);
        assert_eq!(fused[0].match_type, "vector");
        assert_eq!(fused[1].id, distractor);
        assert!((fused[1].score - 0.62).abs() < 1e-12);
        assert_eq!(fused[2].id, kw_only);
        assert!((fused[2].score - 0.5).abs() < 1e-12);
        assert_eq!(fused[2].match_type, "keyword");
    }

    #[tokio::test]
    async fn bug367_keyword_only_default_threshold_pg() {
        let _permit = crate::TEST_PG_SERIAL
            .acquire()
            .await
            .expect("test semaphore closed");
        let Ok(pool) = connect_test_pool().await else {
            eprintln!("skip: isolated postgres test database not configured");
            return;
        };
        let owner = Uuid::new_v4();
        crate::insert_user(&pool, owner, &format!("{owner}@ex.com"), None)
            .await
            .unwrap();
        let seeded = crate::create_workspace_with_library(&pool, owner, "Kw", "kw")
            .await
            .unwrap();
        let pid = Uuid::new_v4();
        let vid = Uuid::new_v4();
        crate::insert_product(
            &pool,
            pid,
            seeded.workspace_id,
            "product",
            "KB-X200A",
            "kb-x200a",
            None,
        )
        .await
        .unwrap();
        crate::insert_version(&pool, vid, pid, "v1", crate::VersionStatus::Active, None)
            .await
            .unwrap();
        // Keyword-only version with untouched default workspace retrieval_config (keyword_threshold=0.3).
        sqlx::query(
            "UPDATE knowledge_product_versions SET indexing_strategy='{\"vector\":false,\"keyword\":true}'::jsonb WHERE id=$1",
        )
        .bind(vid)
        .execute(&pool)
        .await
        .unwrap();
        let did = Uuid::new_v4();
        crate::insert_document(
            &pool,
            crate::NewDocument {
                id: did,
                product_version_id: vid,
                title: "manual",
                file_name: "manual.pdf",
                file_size: 40,
                file_hash: "221458e7133ee31878b0530193f304c0bf600aeff873aa89fd37250d8fa5d1ae",
                object_ref: "objects/221458e7133ee31878b0530193f304c0bf600aeff873aa89fd37250d8fa5d1ae",
            },
        )
        .await
        .unwrap();
        let c1 = Uuid::new_v4();
        let c2 = Uuid::new_v4();
        let chunks = vec![
            crate::Chunk {
                id: c1,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "| Noise | 58 | dB |".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 19,
                parent_chunk_id: None,
                generated_questions: vec![],
                source_locator: None,
            },
            crate::Chunk {
                id: c2,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "| 供气压力 | 120 | 千帕 |".into(),
                context_header: String::new(),
                start_at: 20,
                end_at: 44,
                parent_chunk_id: None,
                generated_questions: vec![],
                source_locator: None,
            },
        ];
        let embeddings = crate::index::index_chunks(&chunks, "", false, true).unwrap();
        crate::replace_document_chunks(&pool, did, &chunks, &embeddings)
            .await
            .unwrap();
        sqlx::query("UPDATE knowledge_documents SET enable_status='enabled',index_ready=true,parse_status='completed' WHERE id=$1")
            .bind(did)
            .execute(&pool)
            .await
            .unwrap();

        let mk_req = |q: &str| SearchRequest {
            mode: "assembly".into(),
            query: Some(q.into()),
            product_id: Some(pid),
            version_id: Some(vid.to_string()),
            include_library: false,
            tag_ids: vec![],
            match_count: 8,
            expand_wiki: false,
            expand_graph: false,
            requirements: vec![],
            version_scope: "current".into(),
            product_ids: vec![],
            workspace_id: None,
            scope: None,
            group_by: "none".into(),
            tender_text: None,
        };

        let noise = assembly_pg(&pool, &mk_req("Noise"), owner).await.unwrap();
        assert_eq!(noise.hits.len(), 1);
        assert_eq!(noise.hits[0].id, c1);
        assert_eq!(noise.hits[0].match_type, "keyword");
        assert!(noise.hits[0].score >= 0.49);

        let zh = assembly_pg(&pool, &mk_req("供气压力 千帕"), owner)
            .await
            .unwrap();
        assert_eq!(zh.hits.len(), 1);
        assert_eq!(zh.hits[0].id, c2);
        assert!(zh.hits[0].score >= 0.33);

        let miss = assembly_pg(&pool, &mk_req("ZXQ-UNLISTED-39172 radar warranty"), owner)
            .await
            .unwrap();
        assert!(miss.hits.is_empty());
    }
}
