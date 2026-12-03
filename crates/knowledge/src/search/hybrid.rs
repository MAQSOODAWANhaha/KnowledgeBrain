//! SQL persistence split from persist.rs (behavior unchanged).
use crate::{version_indexing_flags, workspace_top_k_for_version};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct PgSearchHit {
    pub chunk_id: Uuid,
    pub content: String,
    pub chunk_type: String,
    pub document_id: Uuid,
    pub document_title: String,
    pub product_id: Uuid,
    pub product_kind: String,
    pub version_id: Uuid,
    pub version_label: String,
    pub is_current: bool,
    pub start_at: i32,
    pub end_at: i32,
    pub vec_score: f64,
    pub kw_score: f64,
    pub tag_ids: Vec<Uuid>,
    pub tag_slugs: Vec<String>,
    pub context_header: String,
    pub document_object_ref: String,
    pub evidence: super::SearchEvidence,
}

/// Byte index of the span inside stored content.
/// Only a text chunk with locations has a quote. The span is the character
/// suffix `end_at - start_at`; a longer string keeps that prefix out of the quote.
fn text_quote_start_byte(
    content: &str,
    chunk_type: &str,
    start_at: i32,
    end_at: i32,
    has_locations: bool,
) -> Option<usize> {
    if !has_locations || !matches!(chunk_type, "text" | "parent_text") {
        return None;
    }
    let span = usize::try_from(end_at.checked_sub(start_at)?).ok()?;
    let skip = content.chars().count().checked_sub(span)?;
    content.char_indices().nth(skip).map(|(index, _)| index)
}

/// Text is usable as written. OCR is usable only when an image link is bound.
fn evidence_is_usable(chunk_type: &str, bound_image: bool) -> bool {
    matches!(chunk_type, "text" | "parent_text") || (chunk_type == "image_ocr" && bound_image)
}

pub(crate) fn pg_hit_from_row(r: &sqlx::postgres::PgRow) -> Result<PgSearchHit, sqlx::Error> {
    let content: String = r.try_get("content")?;
    let chunk_type: String = r.try_get("chunk_type")?;
    let start_at: i32 = r.try_get("start_at")?;
    let end_at: i32 = r.try_get("end_at")?;
    let locations = r
        .try_get::<Option<sqlx::types::Json<Vec<serde_json::Value>>>, _>("evidence_locations")?
        .map(|v| v.0)
        .unwrap_or_default();
    let quote_start_byte = text_quote_start_byte(
        &content,
        &chunk_type,
        start_at,
        end_at,
        !locations.is_empty(),
    );
    let bound_image = chunk_type == "image_ocr" && r.try_get::<bool, _>("bound_image")?;
    let usable = evidence_is_usable(&chunk_type, bound_image);
    Ok(PgSearchHit {
        chunk_id: r.try_get("chunk_id")?,
        content,
        chunk_type,
        document_id: r.try_get("document_id")?,
        document_title: r.try_get("title")?,
        product_id: r.try_get("product_id")?,
        product_kind: r.try_get("product_kind")?,
        version_id: r.try_get("version_id")?,
        version_label: r.try_get("version_label")?,
        is_current: r.try_get("is_current")?,
        start_at,
        end_at,
        evidence: super::SearchEvidence {
            generation: r.try_get("generation")?,
            source_sha256: r.try_get("source_sha256")?,
            usable,
            locations,
            quote_start_byte,
        },
        vec_score: r.try_get::<f64, _>("vec_score").unwrap_or(0.0),
        kw_score: r.try_get::<f64, _>("kw_score").unwrap_or(0.0),
        tag_ids: r.try_get("tag_ids")?,
        tag_slugs: r.try_get("tag_slugs").unwrap_or_default(),
        context_header: r.try_get("context_header").unwrap_or_default(),
        document_object_ref: r.try_get("document_object_ref").unwrap_or_default(),
    })
}

/// E3: feature flag for the v1 `index_ready` visibility gate (aligns v1 with v2:
/// documents that have not finished indexing are not searchable).
/// Enabled by default; set `KNOWLEDGEBRAIN_V1_INDEX_READY_GATE=0` to restore the
/// legacy behavior for gray-scale observation.
fn v1_index_ready_gate_on() -> bool {
    match std::env::var("KNOWLEDGEBRAIN_V1_INDEX_READY_GATE") {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !(v == "0" || v == "false" || v == "off" || v == "no")
        }
        Err(_) => true,
    }
}

/// Calibrates PostgreSQL `ts_rank_cd` (default D-weight = 0.1) onto `[0.0, 1.0)`
/// so single/separated exact matches (`0.05 -> 0.333`, `0.10 -> 0.50`, `0.20 -> 0.667`)
/// align with the persisted `[0, 1]` workspace `keyword_threshold` (default `0.3`)
/// while preserving `0.0` non-matches and strict monotonicity.
pub(crate) fn normalize_pg_keyword_rank(raw: f64) -> f64 {
    if !raw.is_finite() || raw <= 0.0 {
        return 0.0;
    }
    raw / (raw + 0.1)
}

pub(crate) fn hybrid_pre_sort_score(vec_score: f64, kw_score: f64) -> f64 {
    let v = if vec_score.is_finite() {
        vec_score.max(0.0)
    } else {
        0.0
    };
    let k = if kw_score.is_finite() {
        kw_score.max(0.0)
    } else {
        0.0
    };
    if v > 0.0 && k > 0.0 {
        1.0 - (1.0 - v.min(1.0)) * (1.0 - k.min(1.0))
    } else {
        v.max(k)
    }
}

/// Shared hybrid candidate projection. Placeholders stay aligned across lanes:
/// `$1` version, `$2` vector, `$3` query text, `$4` include wiki pages,
/// `$5` tag ids, `$6` row limit, `$7` index-ready bypass.
macro_rules! hybrid_lane_sql {
    ($tail:literal) => {
        concat!("SELECT c.id AS chunk_id, c.content, c.chunk_type, c.document_id,
                c.start_offset AS start_at, c.end_offset AS end_at, COALESCE(c.context_header, '') AS context_header,
                COALESCE(d.object_ref, '') AS document_object_ref, d.title, c.generation, d.content_sha256 AS source_sha256,
                CASE WHEN jsonb_typeof(c.source_locator)='array'
                     THEN jsonb_path_query_array(c.source_locator,'$[*].evidence_locations[*]')
                     ELSE c.source_locator->'evidence_locations' END AS evidence_locations,
                (c.chunk_type='image_ocr' AND EXISTS(SELECT 1 FROM knowledge_image_chunk_links l WHERE l.chunk_id=c.id AND l.object_ref=c.context_header)) AS bound_image,
                p.id AS product_id, p.kind AS product_kind,
                pv.id AS version_id, pv.label AS version_label,
                COALESCE(p.current_version_id = pv.id, false) AS is_current,
                COALESCE(1.0 - (e.embedding <=> CAST($2 AS vector)), 0.0) AS vec_score,
                COALESCE(ts_rank_cd(e.tsv, plainto_tsquery('simple', $3)), 0.0)::double precision AS kw_score,
                COALESCE(
                    (SELECT array_agg(dt.tag_id) FROM knowledge_document_tags dt WHERE dt.document_id = d.id),
                    '{}'::uuid[]
                ) AS tag_ids,
                COALESCE(
                    (SELECT array_agg(t.slug) FROM knowledge_document_tags dt
                     JOIN knowledge_tags t ON t.id = dt.tag_id WHERE dt.document_id = d.id),
                    '{}'::text[]
                ) AS tag_slugs
         FROM knowledge_chunk_embeddings e
         JOIN knowledge_chunks c ON c.id = e.chunk_id
         JOIN knowledge_documents d ON d.id = e.document_id
         JOIN knowledge_product_versions pv ON pv.id = e.product_version_id
         JOIN knowledge_products p ON p.id = pv.product_id
         WHERE e.product_version_id = $1
           AND d.enable_status = 'enabled'
           AND d.deleted_at IS NULL
           AND c.generation=d.active_generation
           AND d.parse_status NOT IN ('deleting', 'deleted', 'cancelled')
           AND ($7 OR d.index_ready)
           AND c.chunk_type <> 'image_ocr_partial'
           AND ($4 OR c.chunk_type <> 'wiki_page')
           AND (
                cardinality($5::uuid[]) = 0
                OR EXISTS (
                    SELECT 1 FROM knowledge_document_tags dt
                    WHERE dt.document_id = d.id AND dt.tag_id = ANY($5)
                )
           )", $tail)
    };
}

/// Nearest embeddings. Callers bind the workspace top-k as `$6`.
const VECTOR_LANE_SQL: &str =
    hybrid_lane_sql!("\n         ORDER BY e.embedding <=> CAST($2 AS vector)\n         LIMIT $6");

/// Lexical matches only. Callers bind the request limit as `$6`.
const KEYWORD_LANE_SQL: &str = hybrid_lane_sql!(
    "\n           AND e.tsv @@ plainto_tsquery('simple', $3)\n         ORDER BY ts_rank_cd(e.tsv, plainto_tsquery('simple', $3)) DESC\n         LIMIT $6"
);

/// Shared `$1`–`$5` and `$7` binds. `$6` is the lane limit, which differs.
struct HybridLane<'a> {
    version_id: Uuid,
    query: &'a str,
    query_vec: &'a str,
    tag_ids: &'a [Uuid],
    expand_wiki: bool,
    index_ready_bypass: bool,
}

pub async fn hybrid_search_pg(
    pool: &PgPool,
    version_id: Uuid,
    query: &str,
    query_vec: &str,
    tag_ids: &[Uuid],
    expand_wiki: bool,
    limit: i64,
) -> Result<Vec<PgSearchHit>, sqlx::Error> {
    let (vector_on, keyword_on) = version_indexing_flags(pool, version_id).await?;
    if !vector_on && !keyword_on {
        return Ok(Vec::new());
    }
    let top_k = workspace_top_k_for_version(pool, version_id)
        .await
        .unwrap_or(50) as i64;
    // $7 = bypass: when the gate is on, only index_ready documents are visible.
    let lane = HybridLane {
        version_id,
        query,
        query_vec,
        tag_ids,
        expand_wiki,
        index_ready_bypass: !v1_index_ready_gate_on(),
    };
    let vec_rows = if vector_on {
        fetch_hybrid_lane(pool, VECTOR_LANE_SQL, &lane, top_k).await?
    } else {
        Vec::new()
    };
    let kw_rows = if keyword_on {
        fetch_hybrid_lane(pool, KEYWORD_LANE_SQL, &lane, limit).await?
    } else {
        Vec::new()
    };
    let mut hits = merge_hybrid_lanes(vec_rows.into_iter().chain(kw_rows), vector_on, keyword_on)?;
    hits.sort_by(compare_hybrid_hits);
    hits.truncate(limit.max(1) as usize);
    Ok(hits)
}

async fn fetch_hybrid_lane(
    pool: &PgPool,
    sql: &'static str,
    lane: &HybridLane<'_>,
    limit: i64,
) -> Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> {
    sqlx::query(sql)
        .bind(lane.version_id)
        .bind(lane.query_vec)
        .bind(lane.query)
        .bind(lane.expand_wiki)
        .bind(lane.tag_ids)
        .bind(limit.max(1))
        .bind(lane.index_ready_bypass)
        .fetch_all(pool)
        .await
}

fn merge_hybrid_lanes(
    rows: impl IntoIterator<Item = sqlx::postgres::PgRow>,
    vector_on: bool,
    keyword_on: bool,
) -> Result<Vec<PgSearchHit>, sqlx::Error> {
    let mut by_id = std::collections::HashMap::new();
    for row in rows {
        let mut hit = pg_hit_from_row(&row)?;
        if !vector_on {
            hit.vec_score = 0.0;
        }
        hit.kw_score = if keyword_on {
            normalize_pg_keyword_rank(hit.kw_score)
        } else {
            0.0
        };
        keep_stronger_channel_scores(&mut by_id, hit);
    }
    Ok(by_id.into_values().collect())
}

fn keep_stronger_channel_scores(
    by_id: &mut std::collections::HashMap<Uuid, PgSearchHit>,
    hit: PgSearchHit,
) {
    match by_id.get_mut(&hit.chunk_id) {
        Some(old) => {
            if hit.vec_score > old.vec_score {
                old.vec_score = hit.vec_score;
            }
            if hit.kw_score > old.kw_score {
                old.kw_score = hit.kw_score;
            }
        }
        None => {
            by_id.insert(hit.chunk_id, hit);
        }
    }
}

fn compare_hybrid_hits(left: &PgSearchHit, right: &PgSearchHit) -> std::cmp::Ordering {
    hybrid_pre_sort_score(left.vec_score, left.kw_score)
        .partial_cmp(&hybrid_pre_sort_score(right.vec_score, right.kw_score))
        .unwrap_or(std::cmp::Ordering::Equal)
        .reverse()
}

pub async fn resolve_pg_assembly_targets(
    pool: &PgPool,
    product_id: Uuid,
    version_id: Option<&str>,
    include_library: bool,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut targets = match version_id {
        Some(label) => match requested_assembly_versions(pool, product_id, label).await? {
            RequestedAssemblyVersions::MissingCurrent => return Ok(Vec::new()),
            RequestedAssemblyVersions::Selected(versions) => versions,
        },
        None => active_assembly_versions(pool, product_id).await?,
    };
    if include_library {
        targets.extend(library_assembly_versions(pool, product_id).await?);
    }
    targets.sort();
    targets.dedup();
    Ok(targets)
}

/// A missing `current` pointer stops the lookup before library versions are added.
enum RequestedAssemblyVersions {
    MissingCurrent,
    Selected(Vec<Uuid>),
}

async fn requested_assembly_versions(
    pool: &PgPool,
    product_id: Uuid,
    label: &str,
) -> Result<RequestedAssemblyVersions, sqlx::Error> {
    if label == "current" {
        let id = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT current_version_id FROM knowledge_products WHERE id = $1",
        )
        .bind(product_id)
        .fetch_optional(pool)
        .await?
        .flatten();
        return Ok(match id {
            Some(id) => RequestedAssemblyVersions::Selected(vec![id]),
            None => RequestedAssemblyVersions::MissingCurrent,
        });
    }
    let mut versions = Vec::new();
    if let Ok(id) = Uuid::parse_str(label) {
        let belongs: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM knowledge_product_versions WHERE id = $1 AND product_id = $2)",
        )
        .bind(id)
        .bind(product_id)
        .fetch_one(pool)
        .await?;
        if belongs {
            versions.push(id);
        }
    }
    Ok(RequestedAssemblyVersions::Selected(versions))
}

async fn active_assembly_versions(
    pool: &PgPool,
    product_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM knowledge_product_versions
         WHERE product_id = $1 AND status = 'active' AND deleted_at IS NULL",
    )
    .bind(product_id)
    .fetch_all(pool)
    .await
}

/// Current versions of library products in the same workspace. A library adds none.
async fn library_assembly_versions(
    pool: &PgPool,
    product_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM knowledge_products WHERE id = $1")
            .bind(product_id)
            .fetch_optional(pool)
            .await?;
    if kind.as_deref() == Some("library") {
        return Ok(Vec::new());
    }
    let workspace_id: Option<Uuid> =
        sqlx::query_scalar("SELECT workspace_id FROM knowledge_products WHERE id = $1")
            .bind(product_id)
            .fetch_optional(pool)
            .await?;
    let Some(workspace_id) = workspace_id else {
        return Ok(Vec::new());
    };
    sqlx::query_scalar(
        "SELECT p.current_version_id FROM knowledge_products p
         JOIN knowledge_product_versions pv ON pv.id = p.current_version_id
         WHERE p.workspace_id = $1 AND p.kind = 'library'
           AND pv.status = 'active' AND pv.deleted_at IS NULL",
    )
    .bind(workspace_id)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::{KEYWORD_LANE_SQL, VECTOR_LANE_SQL};

    #[test]
    fn hybrid_lanes_share_filters_and_keep_their_order() {
        let vector_filters = VECTOR_LANE_SQL
            .strip_suffix(
                "\n         ORDER BY e.embedding <=> CAST($2 AS vector)\n         LIMIT $6",
            )
            .expect("vector lane order");
        let keyword_filters = KEYWORD_LANE_SQL
            .strip_suffix("\n           AND e.tsv @@ plainto_tsquery('simple', $3)\n         ORDER BY ts_rank_cd(e.tsv, plainto_tsquery('simple', $3)) DESC\n         LIMIT $6")
            .expect("keyword lane order");
        assert_eq!(vector_filters, keyword_filters);
        assert!(!VECTOR_LANE_SQL.contains("e.tsv @@"));
        for marker in [
            "($7 OR d.index_ready)",
            "c.chunk_type <> 'image_ocr_partial'",
            "($4 OR c.chunk_type <> 'wiki_page')",
            "cardinality($5::uuid[]) = 0",
        ] {
            assert!(vector_filters.contains(marker), "{marker}");
        }
    }
}
