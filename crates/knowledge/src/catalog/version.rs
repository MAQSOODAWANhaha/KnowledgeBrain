//! SQL persistence split from persist.rs (behavior unchanged).
use crate::load_product;
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Columns decoded by `product_version_from_row`. List and single-version loads
/// share this projection so a stored config field cannot be added to only one of them.
macro_rules! version_row_sql {
    ($where:literal) => {
        concat!(
            "SELECT id, product_id, label, status, cloned_from_version_id, indexing_strategy,
                image_processing_config, chunking_config,
                embedding_model_id, summary_model_id, vlm_model_id, asr_model_id,
                vlm_config, asr_config, extract_config, wiki_config, question_generation_config
         FROM knowledge_product_versions
         ",
            $where
        )
    };
}

pub async fn list_versions_for_product(
    pool: &PgPool,
    product_id: Uuid,
) -> Result<Vec<crate::ProductVersion>, sqlx::Error> {
    let rows = sqlx::query(version_row_sql!(
        "WHERE product_id = $1 AND deleted_at IS NULL"
    ))
    .bind(product_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(product_version_from_row).collect()
}

pub async fn load_version(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<Option<crate::ProductVersion>, sqlx::Error> {
    let row = sqlx::query(version_row_sql!("WHERE id = $1 AND deleted_at IS NULL"))
        .bind(version_id)
        .fetch_optional(pool)
        .await?;
    row.map(product_version_from_row).transpose()
}

pub async fn resolve_product_version_id(
    pool: &PgPool,
    product_id: Uuid,
    version_id: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    if version_id == "current" {
        let product = load_product(pool, product_id).await?;
        return Ok(product.and_then(|p| p.current_version_id));
    }
    let Ok(vid) = Uuid::parse_str(version_id) else {
        return Ok(None);
    };
    let version = load_version(pool, vid).await?;
    Ok(version.filter(|v| v.product_id == product_id).map(|v| v.id))
}

pub async fn version_label_taken(
    pool: &PgPool,
    product_id: Uuid,
    label: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM knowledge_product_versions
            WHERE product_id = $1 AND label = $2 AND status <> 'archived' AND deleted_at IS NULL
         )",
    )
    .bind(product_id)
    .bind(label)
    .fetch_one(pool)
    .await
}

pub async fn insert_version(
    pool: &PgPool,
    id: Uuid,
    product_id: Uuid,
    label: &str,
    status: crate::VersionStatus,
    cloned_from: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let embedding_model_id = platform::embedding_model();
    sqlx::query(
        "INSERT INTO knowledge_product_versions (
            id, product_id, label, status, cloned_from_version_id,
            embedding_model_id, summary_model_id
         ) VALUES ($1, $2, $3, $4, $5, $6, 'stub-chat')
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id)
    .bind(product_id)
    .bind(label)
    .bind(status)
    .bind(cloned_from)
    .bind(embedding_model_id.trim())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn version_has_chunk_embeddings(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM knowledge_chunk_embeddings
            WHERE product_version_id = $1 AND embedding IS NOT NULL
         )",
    )
    .bind(version_id)
    .fetch_one(pool)
    .await
}

/// Stamp `embedding_model_id` to the live env model before writing vectors.
pub async fn freeze_version_embedding_model(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<String, String> {
    let stored = stored_embedding_model_id(pool, version_id).await?;
    if !crate::index::embedding_http_configured() {
        return Ok(stored);
    }
    let has_embeddings = version_has_chunk_embeddings(pool, version_id)
        .await
        .map_err(|e| e.to_string())?;
    let bound = bound_provider_model_identifier(pool, version_id).await?;
    match crate::index::embedding_identity_plan(&stored, has_embeddings, bound.as_deref())? {
        crate::index::EmbeddingIdentity::Use(id) => Ok(id),
        crate::index::EmbeddingIdentity::Bind(id) => {
            bind_unfrozen_embedding_model(pool, version_id, &id).await
        }
    }
}

async fn stored_embedding_model_id(pool: &PgPool, version_id: Uuid) -> Result<String, String> {
    sqlx::query_scalar(
        "SELECT COALESCE(embedding_model_id, '') FROM knowledge_product_versions WHERE id = $1",
    )
    .bind(version_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

async fn bound_provider_model_identifier(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<Option<String>, String> {
    sqlx::query_scalar(
        "SELECT revision.provider_model_identifier
         FROM knowledge_product_version_embedding_bindings binding
         JOIN knowledge_embedding_revisions revision
           ON revision.revision_sha256 = binding.embedding_revision_sha256
         WHERE binding.product_version_id = $1",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())
}

/// Writes only while the row is still empty or `stub-emb`. A concurrent freeze
/// that already stored this same id is success; any other id is a conflict.
async fn bind_unfrozen_embedding_model(
    pool: &PgPool,
    version_id: Uuid,
    id: &str,
) -> Result<String, String> {
    let wrote = sqlx::query(
        "UPDATE knowledge_product_versions
         SET embedding_model_id = $2, updated_at = now()
         WHERE id = $1
           AND (COALESCE(embedding_model_id, '') = ''
                OR embedding_model_id = 'stub-emb')",
    )
    .bind(version_id)
    .bind(id)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    if wrote != 0 {
        return Ok(id.to_string());
    }
    let again = stored_embedding_model_id(pool, version_id).await?;
    if again == id {
        Ok(id.to_string())
    } else {
        Err(format!(
            "embedding model conflict: version frozen as {again}, environment is {id}"
        ))
    }
}

pub(crate) fn parse_kind(s: &str) -> crate::ProductKind {
    if s == "library" {
        crate::ProductKind::Library
    } else {
        crate::ProductKind::Product
    }
}

pub(crate) fn product_version_from_row(
    row: sqlx::postgres::PgRow,
) -> Result<crate::ProductVersion, sqlx::Error> {
    let product_id = row.try_get("product_id")?;
    let id = row.try_get("id")?;
    let mut version = crate::ProductVersion::new(product_id, row.try_get("label")?);
    version.id = id;
    version.status = row.try_get("status")?;
    version.cloned_from = row.try_get("cloned_from_version_id")?;
    apply_stored_version_config(&mut version, &StoredVersionConfig::from_row(&row));
    Ok(version)
}

struct StoredVersionConfig {
    indexing: serde_json::Value,
    image: serde_json::Value,
    asr: serde_json::Value,
    extract: serde_json::Value,
    vlm: serde_json::Value,
    wiki: serde_json::Value,
    question: serde_json::Value,
    chunking: serde_json::Value,
    embedding_model_id: Option<String>,
    summary_model_id: Option<String>,
    asr_model_id: Option<String>,
    vlm_model_id: Option<String>,
}

impl StoredVersionConfig {
    fn from_row(row: &sqlx::postgres::PgRow) -> Self {
        Self {
            indexing: json_object(row, "indexing_strategy"),
            image: json_object(row, "image_processing_config"),
            asr: json_object(row, "asr_config"),
            extract: json_object(row, "extract_config"),
            vlm: json_object(row, "vlm_config"),
            wiki: json_object(row, "wiki_config"),
            question: json_object(row, "question_generation_config"),
            chunking: json_object(row, "chunking_config"),
            embedding_model_id: present_model_id(row, "embedding_model_id"),
            summary_model_id: present_model_id(row, "summary_model_id"),
            asr_model_id: present_model_id(row, "asr_model_id"),
            vlm_model_id: present_model_id(row, "vlm_model_id"),
        }
    }

    #[cfg(test)]
    fn blank() -> Self {
        Self {
            indexing: serde_json::json!({}),
            image: serde_json::json!({}),
            asr: serde_json::json!({}),
            extract: serde_json::json!({}),
            vlm: serde_json::json!({}),
            wiki: serde_json::json!({}),
            question: serde_json::json!({}),
            chunking: serde_json::json!({}),
            embedding_model_id: None,
            summary_model_id: None,
            asr_model_id: None,
            vlm_model_id: None,
        }
    }
}

fn json_object(row: &sqlx::postgres::PgRow, column: &str) -> serde_json::Value {
    row.try_get(column)
        .unwrap_or_else(|_| serde_json::json!({}))
}

fn present_model_id(row: &sqlx::postgres::PgRow, column: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(column).ok().flatten()
}

fn json_flag(value: &serde_json::Value, key: &str, default: bool) -> bool {
    value
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(default)
}

fn json_strings(value: &serde_json::Value, key: &str) -> Option<Vec<String>> {
    value
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
}

/// Only a JSON integer is copied. A missing or non-numeric value stays unset.
fn json_usize(value: &serde_json::Value, key: &str) -> Option<usize> {
    value
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .map(|number| number as usize)
}

/// A JSON string is copied, including empty. Any other type stays unset.
fn json_text(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// A non-array leaves the field alone. Rules that do not deserialize are skipped.
fn stored_parser_engine_rules(
    chunking: &serde_json::Value,
) -> Option<Vec<crate::ParserEngineRule>> {
    chunking
        .get("parser_engine_rules")
        .and_then(serde_json::Value::as_array)
        .map(|rules| {
            rules
                .iter()
                .filter_map(|rule| serde_json::from_value(rule.clone()).ok())
                .collect()
        })
}

fn apply_stored_version_config(version: &mut crate::ProductVersion, stored: &StoredVersionConfig) {
    apply_index_flags(version, stored);
    apply_model_ids(version, stored);
    apply_question_config(version, &stored.question);
    apply_chunking_config(version, &stored.chunking);
}

fn apply_index_flags(version: &mut crate::ProductVersion, stored: &StoredVersionConfig) {
    version.vector_enabled = json_flag(&stored.indexing, "vector", true);
    version.keyword_enabled = json_flag(&stored.indexing, "keyword", true);
    version.wiki_enabled = json_flag(&stored.indexing, "wiki", true);
    version.graph_enabled = json_flag(&stored.indexing, "graph", true);
    version.enable_multimodel = stored
        .image
        .get("enable_multimodel")
        .and_then(serde_json::Value::as_bool)
        .or_else(|| {
            stored
                .indexing
                .get("multimodal")
                .and_then(serde_json::Value::as_bool)
        })
        .unwrap_or(true);
    version.extract_enabled = json_flag(&stored.extract, "enabled", true);
    version.asr_enabled = json_flag(&stored.asr, "enabled", false);
}

fn apply_model_ids(version: &mut crate::ProductVersion, stored: &StoredVersionConfig) {
    if let Some(model_id) = &stored.embedding_model_id {
        version.embedding_model_id.clone_from(model_id);
    }
    if let Some(model_id) = &stored.summary_model_id {
        version.summary_model_id.clone_from(model_id);
    }
    if let Some(model_id) = &stored.asr_model_id {
        version.asr_model_id.clone_from(model_id);
    }
    if let Some(model_id) = &stored.vlm_model_id {
        version.vlm_model_id.clone_from(model_id);
    }
    version.vlm_config.clone_from(&stored.vlm);
    if let Some(model_id) = stored
        .wiki
        .get("synthesis_model_id")
        .and_then(serde_json::Value::as_str)
        .filter(|model_id| !model_id.is_empty())
    {
        version.wiki_synthesis_model_id = model_id.to_string();
    }
}

fn apply_question_config(version: &mut crate::ProductVersion, question: &serde_json::Value) {
    if let Some(enabled) = question.get("enabled").and_then(serde_json::Value::as_bool) {
        version.question_enabled = enabled;
    }
    if let Some(count) = json_usize(question, "question_count") {
        version.question_count = count;
    }
    if let Some(instructions) = json_text(question, "custom_instructions") {
        version.question_custom_instructions = instructions;
    }
}

fn apply_chunking_config(version: &mut crate::ProductVersion, chunking: &serde_json::Value) {
    if let Some(size) = json_usize(chunking, "chunk_size") {
        version.chunk_size = size;
    }
    if let Some(overlap) = json_usize(chunking, "chunk_overlap") {
        version.chunk_overlap = overlap;
    }
    if let Some(strategy) = json_text(chunking, "strategy") {
        version.chunk_strategy = strategy;
    }
    version.enable_parent_child = json_flag(chunking, "enable_parent_child", false);
    if let Some(size) = json_usize(chunking, "parent_chunk_size") {
        version.parent_chunk_size = size;
    }
    if let Some(size) = json_usize(chunking, "child_chunk_size") {
        version.child_chunk_size = size;
    }
    if let Some(separators) = json_strings(chunking, "separators") {
        version.chunk_separators = separators;
    }
    if let Some(limit) = json_usize(chunking, "token_limit") {
        version.chunk_token_limit = limit;
    }
    if let Some(languages) = json_strings(chunking, "languages") {
        version.chunk_languages = languages;
    }
    if let Some(rules) = stored_parser_engine_rules(chunking) {
        version.parser_engine_rules = rules;
    }
    if let Some(instructions) = json_text(chunking, "table_metadata_instructions") {
        version.table_metadata_instructions = instructions;
    }
}

pub async fn version_workspace_id(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT p.workspace_id FROM knowledge_product_versions pv
         JOIN knowledge_products p ON p.id = pv.product_id
         WHERE pv.id = $1",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await
}

pub async fn insert_version_cloning(
    pool: &PgPool,
    target_id: Uuid,
    product_id: Uuid,
    label: &str,
    source_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO knowledge_product_versions (
            id, product_id, label, status, cloned_from_version_id,
            chunking_config, indexing_strategy, image_processing_config,
            embedding_model_id, summary_model_id, vlm_model_id, asr_model_id,
            vlm_config, asr_config, extract_config, wiki_config, question_generation_config
         )
         SELECT $1, $2, $3, 'cloning', $4,
            chunking_config, indexing_strategy, image_processing_config,
            embedding_model_id, summary_model_id, vlm_model_id, asr_model_id,
            vlm_config, asr_config, extract_config, wiki_config, question_generation_config
         FROM knowledge_product_versions WHERE id = $4",
    )
    .bind(target_id)
    .bind(product_id)
    .bind(label)
    .bind(source_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn version_exists(pool: &PgPool, version_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_product_versions WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(version_id)
    .fetch_one(pool)
    .await
}

pub async fn set_version_status(
    pool: &PgPool,
    version_id: Uuid,
    status: crate::VersionStatus,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE knowledge_product_versions SET status = $2, updated_at = now() WHERE id = $1",
    )
    .bind(version_id)
    .bind(status)
    .execute(pool)
    .await?;
    Ok(())
}

pub struct VersionConfig {
    pub status: Option<crate::VersionStatus>,
    pub chunking: Option<serde_json::Value>,
    pub indexing: Option<serde_json::Value>,
    pub image_processing: Option<serde_json::Value>,
    pub embedding_model_id: Option<String>,
    pub summary_model_id: Option<String>,
    pub asr_model_id: Option<String>,
    pub asr_config: Option<serde_json::Value>,
    pub extract_config: Option<serde_json::Value>,
    pub wiki_config: Option<serde_json::Value>,
    pub question_generation_config: Option<serde_json::Value>,
    pub vlm_model_id: Option<String>,
    pub vlm_config: Option<serde_json::Value>,
}

pub async fn update_version_config(
    pool: &PgPool,
    version_id: Uuid,
    cfg: VersionConfig,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE knowledge_product_versions SET
            status = COALESCE($2, status),
            chunking_config = COALESCE($3, chunking_config),
            indexing_strategy = COALESCE($4, indexing_strategy),
            image_processing_config = COALESCE($5, image_processing_config),
            embedding_model_id = COALESCE($6, embedding_model_id),
            summary_model_id = COALESCE($7, summary_model_id),
            asr_model_id = COALESCE($8, asr_model_id),
            asr_config = COALESCE($9, asr_config),
            extract_config = COALESCE($10, extract_config),
            wiki_config = COALESCE($11, wiki_config),
            question_generation_config = COALESCE($12, question_generation_config),
            vlm_model_id = COALESCE($13, vlm_model_id),
            vlm_config = COALESCE($14, vlm_config),
            updated_at = now()
         WHERE id = $1",
    )
    .bind(version_id)
    .bind(cfg.status)
    .bind(cfg.chunking)
    .bind(cfg.indexing)
    .bind(cfg.image_processing)
    .bind(cfg.embedding_model_id)
    .bind(cfg.summary_model_id)
    .bind(cfg.asr_model_id)
    .bind(cfg.asr_config)
    .bind(cfg.extract_config)
    .bind(cfg.wiki_config)
    .bind(cfg.question_generation_config)
    .bind(cfg.vlm_model_id)
    .bind(cfg.vlm_config)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn version_ids_for_workspace(
    pool: &PgPool,
    workspace_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT v.id FROM knowledge_product_versions v
         JOIN knowledge_products p ON p.id = v.product_id
         WHERE p.workspace_id = $1 AND v.deleted_at IS NULL",
    )
    .bind(workspace_id)
    .fetch_all(pool)
    .await
}

pub async fn version_ids_for_product(
    pool: &PgPool,
    product_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM knowledge_product_versions WHERE product_id = $1 AND deleted_at IS NULL",
    )
    .bind(product_id)
    .fetch_all(pool)
    .await
}

pub async fn version_multimodal_enabled(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let row: Option<bool> = sqlx::query_scalar(
        "SELECT COALESCE(
            (image_processing_config->>'enable_multimodel')::boolean,
            (indexing_strategy->>'multimodal')::boolean,
            false
         )
         FROM knowledge_product_versions WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or(false))
}

pub async fn current_summary_model(
    pool: &PgPool,
    product_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COALESCE(pv.summary_model_id, 'stub-chat')
         FROM knowledge_products p
         JOIN knowledge_product_versions pv ON pv.id = p.current_version_id
         WHERE p.id = $1",
    )
    .bind(product_id)
    .fetch_optional(pool)
    .await
}

pub async fn version_references_object(
    pool: &PgPool,
    version_id: Uuid,
    key: &str,
    hash: &str,
) -> Result<bool, sqlx::Error> {
    let object_ref = if key.starts_with("objects/") {
        key.to_string()
    } else {
        format!("objects/{hash}")
    };
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM knowledge_documents
            WHERE product_version_id = $1
              AND deleted_at IS NULL
              AND object_ref = $2
         ) OR EXISTS (
            SELECT 1 FROM knowledge_image_artifact_revisions i
            JOIN knowledge_documents d
              ON d.id = i.document_id AND d.product_version_id = i.product_version_id
            WHERE i.product_version_id = $1 AND i.object_ref = $2
              AND d.deleted_at IS NULL
         )",
    )
    .bind(version_id)
    .bind(&object_ref)
    .fetch_one(pool)
    .await
}

pub async fn version_wiki_enabled(pool: &PgPool, version_id: Uuid) -> Result<bool, sqlx::Error> {
    let row: Option<bool> = sqlx::query_scalar(
        "SELECT COALESCE((indexing_strategy->>'wiki')::boolean, true)
         FROM knowledge_product_versions WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or(false))
}

pub async fn version_indexing_flags(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<(bool, bool), sqlx::Error> {
    let idx: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT COALESCE(indexing_strategy, '{}'::jsonb) FROM knowledge_product_versions WHERE id = $1",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await?;
    let idx = idx.unwrap_or_else(|| serde_json::json!({}));
    Ok((
        json_flag(&idx, "vector", true),
        json_flag(&idx, "keyword", true),
    ))
}

#[cfg(test)]
mod stored_version_config_tests {
    use super::{StoredVersionConfig, apply_stored_version_config};
    use crate::default_parser_engine_rules;
    use uuid::Uuid;

    fn applied(stored: StoredVersionConfig) -> crate::ProductVersion {
        let mut version = crate::ProductVersion::new(Uuid::nil(), "v1".into());
        version.vector_enabled = false;
        version.keyword_enabled = false;
        version.wiki_enabled = false;
        version.graph_enabled = false;
        version.enable_multimodel = false;
        version.extract_enabled = false;
        version.asr_enabled = true;
        version.enable_parent_child = true;
        version.question_enabled = false;
        version.question_count = 9;
        version.question_custom_instructions = "keep-question".into();
        version.chunk_size = 77;
        version.chunk_overlap = 7;
        version.chunk_strategy = "keep-strategy".into();
        version.chunk_separators = vec!["old".into()];
        version.chunk_languages = vec!["old".into()];
        version.embedding_model_id = "keep-embedding".into();
        version.summary_model_id = "keep-summary".into();
        version.asr_model_id = "keep-asr".into();
        version.vlm_model_id = "keep-vlm".into();
        version.wiki_synthesis_model_id = "keep-wiki".into();
        version.vlm_config = serde_json::json!({"keep": true});
        version.table_metadata_instructions = "keep-table".into();
        apply_stored_version_config(&mut version, &stored);
        version
    }

    #[test]
    fn missing_keys_keep_optional_fields_and_reset_flags() {
        let version = applied(StoredVersionConfig::blank());
        assert!(version.vector_enabled);
        assert!(version.keyword_enabled);
        assert!(version.wiki_enabled);
        assert!(version.graph_enabled);
        assert!(version.enable_multimodel);
        assert!(version.extract_enabled);
        assert!(!version.asr_enabled);
        assert!(!version.enable_parent_child);
        assert!(!version.question_enabled);
        assert_eq!(version.question_count, 9);
        assert_eq!(version.question_custom_instructions, "keep-question");
        assert_eq!(version.chunk_size, 77);
        assert_eq!(version.chunk_overlap, 7);
        assert_eq!(version.chunk_strategy, "keep-strategy");
        assert_eq!(version.chunk_separators, ["old"]);
        assert_eq!(version.chunk_languages, ["old"]);
        assert_eq!(version.embedding_model_id, "keep-embedding");
        assert_eq!(version.summary_model_id, "keep-summary");
        assert_eq!(version.asr_model_id, "keep-asr");
        assert_eq!(version.vlm_model_id, "keep-vlm");
        assert_eq!(version.wiki_synthesis_model_id, "keep-wiki");
        assert_eq!(version.vlm_config, serde_json::json!({}));
        assert_eq!(version.table_metadata_instructions, "keep-table");
        assert_eq!(version.parser_engine_rules, default_parser_engine_rules());
    }

    #[test]
    fn present_and_mistyped_fields_follow_the_column_rules() {
        let mut stored = StoredVersionConfig::blank();
        stored.indexing = serde_json::json!({
            "vector": false,
            "keyword": "yes",
            "wiki": false,
            "graph": false,
            "multimodal": false
        });
        stored.image = serde_json::json!({"enable_multimodel": "no"});
        stored.extract = serde_json::json!({"enabled": false});
        stored.asr = serde_json::json!({"enabled": true});
        stored.vlm = serde_json::json!({"temperature": 0});
        stored.wiki = serde_json::json!({"synthesis_model_id": ""});
        stored.embedding_model_id = Some(String::new());
        stored.summary_model_id = Some("chat-a".into());
        stored.question = serde_json::json!({
            "enabled": "false",
            "question_count": "4",
            "custom_instructions": 1
        });
        stored.chunking = serde_json::json!({
            "chunk_size": "big",
            "strategy": "",
            "separators": "\n",
            "languages": ["zh", 1, "en"],
            "parser_engine_rules": [{"engine": "builtin", "file_types": ["pdf"]}, 3]
        });
        let version = applied(stored);
        assert!(!version.vector_enabled);
        assert!(version.keyword_enabled);
        assert!(!version.wiki_enabled);
        assert!(!version.graph_enabled);
        assert!(!version.enable_multimodel);
        assert!(!version.extract_enabled);
        assert!(version.asr_enabled);
        assert_eq!(version.embedding_model_id, "");
        assert_eq!(version.summary_model_id, "chat-a");
        assert_eq!(version.asr_model_id, "keep-asr");
        assert_eq!(version.vlm_model_id, "keep-vlm");
        assert_eq!(version.wiki_synthesis_model_id, "keep-wiki");
        assert_eq!(version.vlm_config, serde_json::json!({"temperature": 0}));
        assert!(!version.question_enabled);
        assert_eq!(version.question_count, 9);
        assert_eq!(version.question_custom_instructions, "keep-question");
        assert_eq!(version.chunk_size, 77);
        assert_eq!(version.chunk_strategy, "");
        assert_eq!(version.chunk_separators, ["old"]);
        assert_eq!(version.chunk_languages, ["zh", "en"]);
        assert_eq!(
            version.parser_engine_rules,
            vec![crate::ParserEngineRule {
                file_types: vec!["pdf".into()],
                engine: "builtin".into(),
            }]
        );

        let mut overrides = StoredVersionConfig::blank();
        overrides.image = serde_json::json!({"enable_multimodel": false});
        overrides.indexing = serde_json::json!({"multimodal": true});
        overrides.wiki = serde_json::json!({"synthesis_model_id": "wiki-chat"});
        overrides.question = serde_json::json!({
            "enabled": false,
            "question_count": 4,
            "custom_instructions": ""
        });
        overrides.chunking = serde_json::json!({
            "chunk_size": 100,
            "chunk_overlap": 10,
            "strategy": "heading",
            "enable_parent_child": true,
            "parent_chunk_size": 2000,
            "child_chunk_size": 200,
            "separators": ["\n\n"],
            "token_limit": 30,
            "languages": [],
            "parser_engine_rules": [],
            "table_metadata_instructions": "describe columns"
        });
        let version = applied(overrides);
        assert!(!version.enable_multimodel);
        assert_eq!(version.wiki_synthesis_model_id, "wiki-chat");
        assert!(!version.question_enabled);
        assert_eq!(version.question_count, 4);
        assert_eq!(version.question_custom_instructions, "");
        assert_eq!(version.chunk_size, 100);
        assert_eq!(version.chunk_overlap, 10);
        assert_eq!(version.chunk_strategy, "heading");
        assert!(version.enable_parent_child);
        assert_eq!(version.parent_chunk_size, 2000);
        assert_eq!(version.child_chunk_size, 200);
        assert_eq!(version.chunk_separators, ["\n\n"]);
        assert_eq!(version.chunk_token_limit, 30);
        assert!(version.chunk_languages.is_empty());
        assert!(version.parser_engine_rules.is_empty());
        assert_eq!(version.table_metadata_instructions, "describe columns");
    }
}
