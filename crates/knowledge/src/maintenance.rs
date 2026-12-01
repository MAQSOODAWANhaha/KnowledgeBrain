//! P2 knowledge maintenance:
//! 1. Manual chunk / OCR revisions preserving original content, revision history,
//!    and targeted single-chunk index refresh (`knowledge_chunk_revisions`).
//! 2. Version-scoped FAQ entries (`knowledge_faq_entries`, `chunk_type = "faq"`).
//! 3. External source incremental sync with idempotent replay, cursor progression,
//!    and explainable delete/replace visibility policies (`knowledge_sync_sources`,
//!    `knowledge_sync_items`).

use crate::catalog::vector_literal;
use crate::{Chunk, index, version_indexing_flags};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceError {
    pub code: &'static str,
    pub message: String,
}

impl MaintenanceError {
    pub fn validation(msg: impl Into<String>) -> Self {
        Self {
            code: "VALIDATION",
            message: msg.into(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            code: "NOT_FOUND",
            message: msg.into(),
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            code: "CONFLICT",
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: "INTERNAL",
            message: msg.into(),
        }
    }
}

impl From<sqlx::Error> for MaintenanceError {
    fn from(err: sqlx::Error) -> Self {
        Self::internal(err.to_string())
    }
}

// ============================================================================
// 1. Manual chunk revision & targeted single-chunk index refresh
// ============================================================================

const EDITABLE_CHUNK_TYPES: &[&str] = &["text", "image_ocr", "faq", "summary"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkRevisionRecord {
    pub id: Uuid,
    pub chunk_id: Uuid,
    pub document_id: Uuid,
    pub product_version_id: Uuid,
    pub revision_no: i32,
    pub original_content: String,
    pub previous_content: String,
    pub revised_content: String,
    pub reason: String,
    pub editor_user_id: Uuid,
    pub index_refresh_status: String,
    pub refresh_error: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkRevisionHistory {
    pub chunk_id: Uuid,
    pub document_id: Uuid,
    pub chunk_type: String,
    pub original_content: String,
    pub current_content: String,
    pub revisions: Vec<ChunkRevisionRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviseChunkResult {
    pub chunk_id: Uuid,
    pub document_id: Uuid,
    pub current_content: String,
    pub revision: ChunkRevisionRecord,
}

struct PreparedChunkRevision {
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
    product_version_id: Uuid,
    previous_content: String,
    revised: String,
    index_text: String,
    vector_on: bool,
    keyword_on: bool,
    /// `Err` is recorded on the revision. The live chunk content stays unchanged.
    embedded_vector: Result<Vec<f32>, String>,
}

/// Authorize one editable chunk and embed its revised index text.
/// A model-freeze conflict fails this step. An embedding failure stays inside
/// the prepared value so the revision row can still record it.
async fn prepare_chunk_revision(
    pool: &PgPool,
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
    revised_content: &str,
) -> Result<PreparedChunkRevision, MaintenanceError> {
    let revised = revised_content.trim();
    if revised.is_empty() {
        return Err(MaintenanceError::validation(
            "revised chunk content cannot be empty",
        ));
    }

    let row = sqlx::query(
        "SELECT c.id, c.product_version_id, c.document_id, c.chunk_type, c.content,
                c.context_header, c.start_offset, c.end_offset, c.parent_chunk_id,
                c.generated_questions, c.source_locator, d.title
         FROM knowledge_chunks c
         JOIN knowledge_documents d ON d.id = c.document_id AND d.product_version_id = c.product_version_id
         JOIN knowledge_product_versions pv ON pv.id = c.product_version_id
         JOIN knowledge_products p ON p.id = pv.product_id
         JOIN knowledge_workspaces w ON w.id = p.workspace_id
         WHERE c.id = $1
           AND c.document_id = $2
           AND c.generation = d.active_generation
           AND d.deleted_at IS NULL
           AND d.parse_status NOT IN ('deleting', 'deleted', 'cancelled')
           AND w.owner_user_id = $3
           AND w.deleted_at IS NULL",
    )
    .bind(chunk_id)
    .bind(document_id)
    .bind(owner_user_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| MaintenanceError::not_found("chunk not found"))?;

    let chunk_type: String = row.try_get("chunk_type")?;
    if !EDITABLE_CHUNK_TYPES.contains(&chunk_type.as_str()) {
        return Err(MaintenanceError::validation(format!(
            "chunk_type '{chunk_type}' cannot be manually revised"
        )));
    }
    let product_version_id: Uuid = row.try_get("product_version_id")?;
    let previous_content: String = row.try_get("content")?;
    let context_header: String = row.try_get("context_header")?;
    let title: String = row.try_get("title")?;
    if revised == previous_content.trim() {
        return Err(MaintenanceError::validation(
            "revised content matches current chunk content",
        ));
    }

    let (vector_on, keyword_on) = version_indexing_flags(pool, product_version_id).await?;
    let updated_chunk = Chunk {
        id: chunk_id,
        document_id,
        product_version_id,
        chunk_type,
        content: revised.to_string(),
        context_header,
        start_at: row.try_get("start_offset")?,
        end_at: row.try_get("end_offset")?,
        parent_chunk_id: row.try_get("parent_chunk_id")?,
        generated_questions: row
            .try_get::<serde_json::Value, _>("generated_questions")
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default(),
        source_locator: row.try_get("source_locator")?,
    };
    let index_text = updated_chunk.index_content(&title);

    let embedded_vector: Result<Vec<f32>, String> = if vector_on {
        if index::embedding_http_configured() {
            crate::freeze_version_embedding_model(pool, product_version_id)
                .await
                .map_err(MaintenanceError::conflict)?;
        }
        index::embed_index(&index_text)
    } else {
        Ok(Vec::new())
    };

    Ok(PreparedChunkRevision {
        owner_user_id,
        document_id,
        chunk_id,
        product_version_id,
        previous_content,
        revised: revised.to_string(),
        index_text,
        vector_on,
        keyword_on,
        embedded_vector,
    })
}

/// Write one revision. A successful embedding also updates that chunk and its
/// index row; a failed embedding leaves the live chunk content as it was.
async fn write_chunk_revision(
    pool: &PgPool,
    prepared: PreparedChunkRevision,
    reason: &str,
) -> Result<ReviseChunkResult, MaintenanceError> {
    let PreparedChunkRevision {
        owner_user_id,
        document_id,
        chunk_id,
        product_version_id,
        previous_content,
        revised,
        index_text,
        vector_on,
        keyword_on,
        embedded_vector,
    } = prepared;
    let reason = reason.trim();

    let mut tx = pool.begin().await?;
    let prev_rev = sqlx::query(
        "SELECT revision_no, original_content
         FROM knowledge_chunk_revisions
         WHERE chunk_id = $1
         ORDER BY revision_no DESC
         LIMIT 1",
    )
    .bind(chunk_id)
    .fetch_optional(&mut *tx)
    .await?;

    let (revision_no, original_content) = match prev_rev {
        Some(r) => (
            r.try_get::<i32, _>("revision_no")? + 1,
            r.try_get::<String, _>("original_content")?,
        ),
        None => (1, previous_content.clone()),
    };

    let rev_id = Uuid::new_v4();
    let (refresh_status, refresh_error, current_content) = match embedded_vector {
        Ok(vec_data) => {
            sqlx::query("UPDATE knowledge_chunks SET content = $2 WHERE id = $1")
                .bind(chunk_id)
                .bind(&revised)
                .execute(&mut *tx)
                .await?;
            if vector_on || keyword_on {
                let lit = vector_literal(&vec_data);
                sqlx::query(
                    "INSERT INTO knowledge_chunk_embeddings
                        (chunk_id, product_version_id, document_id, embedding, tsv, content)
                     VALUES ($1, $2, $3, CAST($4 AS vector), to_tsvector('simple', $5), $5)
                     ON CONFLICT (chunk_id) DO UPDATE SET
                        embedding = EXCLUDED.embedding,
                        tsv = EXCLUDED.tsv,
                        content = EXCLUDED.content",
                )
                .bind(chunk_id)
                .bind(product_version_id)
                .bind(document_id)
                .bind(&lit)
                .bind(&index_text)
                .execute(&mut *tx)
                .await?;
            }
            ("refreshed".to_string(), None, revised.clone())
        }
        Err(err_msg) => (
            "failed".to_string(),
            Some(err_msg),
            previous_content.clone(),
        ),
    };

    let created_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO knowledge_chunk_revisions (
            id, chunk_id, product_version_id, document_id, revision_no,
            original_content, previous_content, revised_content, reason,
            editor_user_id, index_refresh_status, refresh_error
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
         RETURNING created_at",
    )
    .bind(rev_id)
    .bind(chunk_id)
    .bind(product_version_id)
    .bind(document_id)
    .bind(revision_no)
    .bind(&original_content)
    .bind(&previous_content)
    .bind(&revised)
    .bind(reason)
    .bind(owner_user_id)
    .bind(&refresh_status)
    .bind(&refresh_error)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(ReviseChunkResult {
        chunk_id,
        document_id,
        current_content,
        revision: ChunkRevisionRecord {
            id: rev_id,
            chunk_id,
            document_id,
            product_version_id,
            revision_no,
            original_content,
            previous_content,
            revised_content: revised,
            reason: reason.to_string(),
            editor_user_id: owner_user_id,
            index_refresh_status: refresh_status,
            refresh_error,
            created_at,
        },
    })
}

pub async fn revise_chunk_content(
    pool: &PgPool,
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
    revised_content: &str,
    reason: &str,
) -> Result<ReviseChunkResult, MaintenanceError> {
    let prepared =
        prepare_chunk_revision(pool, owner_user_id, document_id, chunk_id, revised_content).await?;
    write_chunk_revision(pool, prepared, reason).await
}

pub async fn list_chunk_revisions(
    pool: &PgPool,
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
) -> Result<ChunkRevisionHistory, MaintenanceError> {
    let chunk_row = sqlx::query(
        "SELECT c.content, c.chunk_type
         FROM knowledge_chunks c
         JOIN knowledge_documents d ON d.id = c.document_id AND d.product_version_id = c.product_version_id
         JOIN knowledge_product_versions pv ON pv.id = c.product_version_id
         JOIN knowledge_products p ON p.id = pv.product_id
         JOIN knowledge_workspaces w ON w.id = p.workspace_id
         WHERE c.id = $1 AND c.document_id = $2
           AND w.owner_user_id = $3 AND w.deleted_at IS NULL",
    )
    .bind(chunk_id)
    .bind(document_id)
    .bind(owner_user_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| MaintenanceError::not_found("chunk not found"))?;

    let current_content: String = chunk_row.try_get("content")?;
    let chunk_type: String = chunk_row.try_get("chunk_type")?;
    let rows = sqlx::query(
        "SELECT id, chunk_id, document_id, product_version_id, revision_no,
                original_content, previous_content, revised_content, reason,
                editor_user_id, index_refresh_status, refresh_error, created_at
         FROM knowledge_chunk_revisions
         WHERE chunk_id = $1
         ORDER BY revision_no ASC",
    )
    .bind(chunk_id)
    .fetch_all(pool)
    .await?;

    let mut revisions = Vec::with_capacity(rows.len());
    for r in rows {
        revisions.push(ChunkRevisionRecord {
            id: r.try_get("id")?,
            chunk_id: r.try_get("chunk_id")?,
            document_id: r.try_get("document_id")?,
            product_version_id: r.try_get("product_version_id")?,
            revision_no: r.try_get("revision_no")?,
            original_content: r.try_get("original_content")?,
            previous_content: r.try_get("previous_content")?,
            revised_content: r.try_get("revised_content")?,
            reason: r.try_get("reason")?,
            editor_user_id: r.try_get("editor_user_id")?,
            index_refresh_status: r.try_get("index_refresh_status")?,
            refresh_error: r.try_get("refresh_error")?,
            created_at: r.try_get("created_at")?,
        });
    }
    let original_content = revisions
        .first()
        .map(|r| r.original_content.clone())
        .unwrap_or_else(|| current_content.clone());

    Ok(ChunkRevisionHistory {
        chunk_id,
        document_id,
        chunk_type,
        original_content,
        current_content,
        revisions,
    })
}

// ============================================================================
// 2. Version-scoped FAQ entries
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaqEntry {
    pub id: Uuid,
    pub product_version_id: Uuid,
    pub document_id: Uuid,
    pub chunk_id: Uuid,
    pub question: String,
    pub answer: String,
    pub standard_citations: Vec<String>,
    pub enabled: bool,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn format_faq_content(question: &str, answer: &str) -> String {
    format!("Q: {}\nA: {}", question.trim(), answer.trim())
}

async fn require_owned_version(
    pool: &PgPool,
    owner_user_id: Uuid,
    product_id: Uuid,
    version_id: Uuid,
) -> Result<(), MaintenanceError> {
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1
            FROM knowledge_product_versions pv
            JOIN knowledge_products p ON p.id = pv.product_id
            JOIN knowledge_workspaces w ON w.id = p.workspace_id
            WHERE pv.id = $1 AND p.id = $2
              AND pv.deleted_at IS NULL AND pv.status = 'active'
              AND w.owner_user_id = $3 AND w.deleted_at IS NULL
         )",
    )
    .bind(version_id)
    .bind(product_id)
    .bind(owner_user_id)
    .fetch_one(pool)
    .await?;
    if !ok {
        return Err(MaintenanceError::not_found("active product version not found"));
    }
    Ok(())
}

/// Insert the embedding for a chunk that has no row yet.
/// Revision refresh updates an existing row and must not use this statement.
async fn insert_chunk_embedding(
    conn: &mut sqlx::PgConnection,
    chunk_id: Uuid,
    version_id: Uuid,
    document_id: Uuid,
    vector: &[f32],
    index_text: &str,
) -> Result<(), MaintenanceError> {
    let lit = vector_literal(vector);
    sqlx::query(
        "INSERT INTO knowledge_chunk_embeddings
            (chunk_id, product_version_id, document_id, embedding, tsv, content)
         VALUES ($1,$2,$3,CAST($4 AS vector),to_tsvector('simple',$5),$5)",
    )
    .bind(chunk_id)
    .bind(version_id)
    .bind(document_id)
    .bind(&lit)
    .bind(index_text)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

struct NewFaqDraft {
    owner_user_id: Uuid,
    version_id: Uuid,
    faq_id: Uuid,
    doc_id: Uuid,
    chunk_id: Uuid,
    question: String,
    answer: String,
    content: String,
    sha: String,
    object_ref: String,
    title: String,
    file_name: String,
    end_at: i32,
    index_text: String,
    vector: Vec<f32>,
    vector_on: bool,
    keyword_on: bool,
    standard_citations: Vec<String>,
}

/// Validate one FAQ and embed its index text before any row is written.
/// An embedding or model-freeze failure aborts here. Chunk revision is different:
/// it still records a failed refresh and leaves the live chunk unchanged.
async fn prepare_new_faq(
    pool: &PgPool,
    owner_user_id: Uuid,
    product_id: Uuid,
    version_id: Uuid,
    question: &str,
    answer: &str,
    standard_citations: &[String],
) -> Result<NewFaqDraft, MaintenanceError> {
    require_owned_version(pool, owner_user_id, product_id, version_id).await?;
    let q = question.trim();
    let a = answer.trim();
    if q.is_empty() || a.is_empty() {
        return Err(MaintenanceError::validation(
            "FAQ question and answer must be non-empty",
        ));
    }

    let faq_id = Uuid::new_v4();
    let doc_id = Uuid::new_v4();
    let chunk_id = Uuid::new_v4();
    let content = format_faq_content(q, a);
    let sha = platform::sha256_hex(content.as_bytes());
    let object_ref = platform::object_ref(&sha);
    let title = format!("FAQ: {}", q.chars().take(80).collect::<String>());
    let file_name = format!("faq-{faq_id}.txt");
    let (vector_on, keyword_on) = version_indexing_flags(pool, version_id).await?;
    let chunk = Chunk {
        id: chunk_id,
        document_id: doc_id,
        product_version_id: version_id,
        chunk_type: "faq".into(),
        content: content.clone(),
        context_header: String::new(),
        start_at: 0,
        end_at: content.chars().count() as i32,
        parent_chunk_id: None,
        generated_questions: vec![q.to_string()],
        source_locator: None,
    };
    let index_text = chunk.index_content(&title);
    let vector = if vector_on {
        if index::embedding_http_configured() {
            crate::freeze_version_embedding_model(pool, version_id)
                .await
                .map_err(MaintenanceError::conflict)?;
        }
        index::embed_index(&index_text).map_err(MaintenanceError::internal)?
    } else {
        Vec::new()
    };

    Ok(NewFaqDraft {
        owner_user_id,
        version_id,
        faq_id,
        doc_id,
        chunk_id,
        question: q.to_string(),
        answer: a.to_string(),
        content,
        sha,
        object_ref,
        title,
        file_name,
        end_at: chunk.end_at,
        index_text,
        vector,
        vector_on,
        keyword_on,
        standard_citations: standard_citations.to_vec(),
    })
}

/// Insert the manual FAQ document, its single chunk, and the FAQ row.
async fn insert_new_faq(pool: &PgPool, draft: NewFaqDraft) -> Result<FaqEntry, MaintenanceError> {
    let NewFaqDraft {
        owner_user_id,
        version_id,
        faq_id,
        doc_id,
        chunk_id,
        question,
        answer,
        content,
        sha,
        object_ref,
        title,
        file_name,
        end_at,
        index_text,
        vector,
        vector_on,
        keyword_on,
        standard_citations,
    } = draft;

    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO knowledge_documents (
            id, product_version_id, title, parse_status, enable_status, index_ready,
            file_name, byte_length, content_sha256, object_ref, document_kind
         ) VALUES ($1,$2,$3,'completed','enabled',true,$4,$5,$6,$7,'manual')",
    )
    .bind(doc_id)
    .bind(version_id)
    .bind(&title)
    .bind(&file_name)
    .bind(content.len() as i64)
    .bind(&sha)
    .bind(&object_ref)
    .execute(&mut *tx)
    .await?;

    platform::register_knowledge_document_object_in_tx(
        &mut tx,
        doc_id,
        "text/plain",
        &format!("knowledge-document:{doc_id}"),
    )
    .await?;

    sqlx::query(
        "INSERT INTO knowledge_chunks (
            id, product_version_id, document_id, generation, chunk_type, content,
            context_header, start_offset, end_offset, generated_questions
         ) VALUES ($1,$2,$3,1,'faq',$4,'',0,$5,$6)",
    )
    .bind(chunk_id)
    .bind(version_id)
    .bind(doc_id)
    .bind(&content)
    .bind(end_at)
    .bind(serde_json::json!([question.as_str()]))
    .execute(&mut *tx)
    .await?;

    if vector_on || keyword_on {
        insert_chunk_embedding(&mut tx, chunk_id, version_id, doc_id, &vector, &index_text).await?;
    }

    let citations_json = serde_json::json!(standard_citations.as_slice());
    let ts = sqlx::query(
        "INSERT INTO knowledge_faq_entries (
            id, product_version_id, document_id, chunk_id, question, answer,
            standard_citations, enabled, created_by
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,true,$8)
         RETURNING created_at, updated_at",
    )
    .bind(faq_id)
    .bind(version_id)
    .bind(doc_id)
    .bind(chunk_id)
    .bind(&question)
    .bind(&answer)
    .bind(&citations_json)
    .bind(owner_user_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(FaqEntry {
        id: faq_id,
        product_version_id: version_id,
        document_id: doc_id,
        chunk_id,
        question,
        answer,
        standard_citations,
        enabled: true,
        created_by: owner_user_id,
        created_at: ts.try_get("created_at")?,
        updated_at: ts.try_get("updated_at")?,
    })
}

pub async fn create_faq_entry(
    pool: &PgPool,
    owner_user_id: Uuid,
    product_id: Uuid,
    version_id: Uuid,
    question: &str,
    answer: &str,
    standard_citations: &[String],
) -> Result<FaqEntry, MaintenanceError> {
    let draft = prepare_new_faq(
        pool,
        owner_user_id,
        product_id,
        version_id,
        question,
        answer,
        standard_citations,
    )
    .await?;
    insert_new_faq(pool, draft).await
}

pub async fn list_faq_entries(
    pool: &PgPool,
    owner_user_id: Uuid,
    product_id: Uuid,
    version_id: Uuid,
) -> Result<Vec<FaqEntry>, MaintenanceError> {
    require_owned_version(pool, owner_user_id, product_id, version_id).await?;
    let rows = sqlx::query(
        "SELECT id, product_version_id, document_id, chunk_id, question, answer,
                standard_citations, enabled, created_by, created_at, updated_at
         FROM knowledge_faq_entries
         WHERE product_version_id = $1
         ORDER BY created_at ASC",
    )
    .bind(version_id)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(FaqEntry {
            id: r.try_get("id")?,
            product_version_id: r.try_get("product_version_id")?,
            document_id: r.try_get("document_id")?,
            chunk_id: r.try_get("chunk_id")?,
            question: r.try_get("question")?,
            answer: r.try_get("answer")?,
            standard_citations: serde_json::from_value(r.try_get("standard_citations")?)
                .unwrap_or_default(),
            enabled: r.try_get("enabled")?,
            created_by: r.try_get("created_by")?,
            created_at: r.try_get("created_at")?,
            updated_at: r.try_get("updated_at")?,
        });
    }
    Ok(out)
}

#[derive(Clone, Copy)]
pub struct VersionScope {
    pub owner_user_id: Uuid,
    pub product_id: Uuid,
    pub version_id: Uuid,
}

struct FaqUpdate {
    owner_user_id: Uuid,
    version_id: Uuid,
    faq_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
    question: String,
    answer: String,
    standard_citations: Vec<String>,
    enabled: bool,
    created_by: Uuid,
    created_at: DateTime<Utc>,
    refresh_chunk: bool,
}

/// Load the current FAQ and apply the optional edits. No rows are written here.
async fn load_faq_update(
    pool: &PgPool,
    scope: VersionScope,
    faq_id: Uuid,
    question: Option<&str>,
    answer: Option<&str>,
    standard_citations: Option<&[String]>,
    enabled: Option<bool>,
) -> Result<FaqUpdate, MaintenanceError> {
    let VersionScope {
        owner_user_id,
        product_id,
        version_id,
    } = scope;
    require_owned_version(pool, owner_user_id, product_id, version_id).await?;
    let row = sqlx::query(
        "SELECT id, product_version_id, document_id, chunk_id, question, answer,
                standard_citations, enabled, created_by, created_at
         FROM knowledge_faq_entries
         WHERE id = $1 AND product_version_id = $2",
    )
    .bind(faq_id)
    .bind(version_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| MaintenanceError::not_found("FAQ entry not found"))?;

    let document_id: Uuid = row.try_get("document_id")?;
    let chunk_id: Uuid = row.try_get("chunk_id")?;
    let old_q: String = row.try_get("question")?;
    let old_a: String = row.try_get("answer")?;
    let old_citations: Vec<String> =
        serde_json::from_value(row.try_get("standard_citations")?).unwrap_or_default();
    let old_enabled: bool = row.try_get("enabled")?;
    let created_by: Uuid = row.try_get("created_by")?;
    let created_at: DateTime<Utc> = row.try_get("created_at")?;

    let new_q = question.map(str::trim).unwrap_or(old_q.as_str());
    let new_a = answer.map(str::trim).unwrap_or(old_a.as_str());
    if new_q.is_empty() || new_a.is_empty() {
        return Err(MaintenanceError::validation(
            "FAQ question and answer must be non-empty",
        ));
    }
    let refresh_chunk = new_q != old_q || new_a != old_a;
    let standard_citations = standard_citations
        .map(|s| s.to_vec())
        .unwrap_or(old_citations);

    Ok(FaqUpdate {
        owner_user_id,
        version_id,
        faq_id,
        document_id,
        chunk_id,
        question: new_q.to_string(),
        answer: new_a.to_string(),
        standard_citations,
        enabled: enabled.unwrap_or(old_enabled),
        created_by,
        created_at,
        refresh_chunk,
    })
}

/// Refresh the FAQ chunk when its question or answer changed.
/// That revision commits on its own. A failed refresh returns here, before the
/// FAQ row is updated.
async fn refresh_faq_chunk(pool: &PgPool, update: &FaqUpdate) -> Result<(), MaintenanceError> {
    if !update.refresh_chunk {
        return Ok(());
    }
    let new_content = format_faq_content(&update.question, &update.answer);
    let rev = revise_chunk_content(
        pool,
        update.owner_user_id,
        update.document_id,
        update.chunk_id,
        &new_content,
        "FAQ update",
    )
    .await?;
    if rev.revision.index_refresh_status != "refreshed" {
        return Err(MaintenanceError::internal(
            rev.revision
                .refresh_error
                .unwrap_or_else(|| "FAQ index refresh failed".into()),
        ));
    }
    Ok(())
}

async fn store_faq_update(pool: &PgPool, update: FaqUpdate) -> Result<FaqEntry, MaintenanceError> {
    let FaqUpdate {
        version_id,
        faq_id,
        document_id,
        chunk_id,
        question,
        answer,
        standard_citations,
        enabled,
        created_by,
        created_at,
        ..
    } = update;

    let mut tx = pool.begin().await?;
    let enable_str = if enabled { "enabled" } else { "disabled" };
    sqlx::query(
        "UPDATE knowledge_documents
         SET enable_status = $2, index_ready = $3, title = $4, updated_at = now()
         WHERE id = $1",
    )
    .bind(document_id)
    .bind(enable_str)
    .bind(enabled)
    .bind(format!(
        "FAQ: {}",
        question.chars().take(80).collect::<String>()
    ))
    .execute(&mut *tx)
    .await?;

    let updated_at: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE knowledge_faq_entries
         SET question = $2, answer = $3, standard_citations = $4, enabled = $5, updated_at = now()
         WHERE id = $1
         RETURNING updated_at",
    )
    .bind(faq_id)
    .bind(&question)
    .bind(&answer)
    .bind(serde_json::json!(&standard_citations))
    .bind(enabled)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(FaqEntry {
        id: faq_id,
        product_version_id: version_id,
        document_id,
        chunk_id,
        question,
        answer,
        standard_citations,
        enabled,
        created_by,
        created_at,
        updated_at,
    })
}

pub async fn update_faq_entry(
    pool: &PgPool,
    scope: VersionScope,
    faq_id: Uuid,
    question: Option<&str>,
    answer: Option<&str>,
    standard_citations: Option<&[String]>,
    enabled: Option<bool>,
) -> Result<FaqEntry, MaintenanceError> {
    let update = load_faq_update(
        pool,
        scope,
        faq_id,
        question,
        answer,
        standard_citations,
        enabled,
    )
    .await?;
    refresh_faq_chunk(pool, &update).await?;
    store_faq_update(pool, update).await
}

pub async fn delete_faq_entry(
    pool: &PgPool,
    owner_user_id: Uuid,
    product_id: Uuid,
    version_id: Uuid,
    faq_id: Uuid,
) -> Result<(), MaintenanceError> {
    require_owned_version(pool, owner_user_id, product_id, version_id).await?;
    let mut tx = pool.begin().await?;
    let doc_id: Option<Uuid> = sqlx::query_scalar(
        "DELETE FROM knowledge_faq_entries WHERE id = $1 AND product_version_id = $2 RETURNING document_id",
    )
    .bind(faq_id)
    .bind(version_id)
    .fetch_optional(&mut *tx)
    .await?;
    let doc_id = doc_id.ok_or_else(|| MaintenanceError::not_found("FAQ entry not found"))?;
    sqlx::query(
        "UPDATE knowledge_documents
         SET deleted_at = now(), parse_status = 'deleted', enable_status = 'disabled',
             index_ready = false, updated_at = now()
         WHERE id = $1",
    )
    .bind(doc_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ============================================================================
// 3. External source incremental sync (source_key, cursor, delete_policy)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSource {
    pub id: Uuid,
    pub product_version_id: Uuid,
    pub source_key: String,
    pub display_name: String,
    pub delete_policy: String,
    pub cursor: String,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncUpsertItem {
    pub external_id: String,
    pub title: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncItemOutcome {
    pub external_id: String,
    pub action: String,
    pub document_id: Option<Uuid>,
    pub previous_document_id: Option<Uuid>,
    pub status: String,
    pub visibility_reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncBatchReceipt {
    pub source_id: Uuid,
    pub source_key: String,
    pub cursor: String,
    pub delete_policy: String,
    pub created: usize,
    pub unchanged: usize,
    pub replaced: usize,
    pub deleted: usize,
    pub items: Vec<SyncItemOutcome>,
}

fn validate_delete_policy(policy: &str) -> Result<&'static str, MaintenanceError> {
    match policy.trim() {
        "" | "disable" => Ok("disable"),
        "soft_delete" => Ok("soft_delete"),
        "retain" => Ok("retain"),
        other => Err(MaintenanceError::validation(format!(
            "unsupported delete_policy '{other}'; expected disable, soft_delete, or retain"
        ))),
    }
}

struct SourceDeleteEffect {
    status: &'static str,
    visibility_reason: &'static str,
    /// `None` leaves the live document row unchanged.
    document_sql: Option<&'static str>,
}

/// Sync-item status and optional document update for one stored delete policy.
/// Registration and the column check only store `disable`, `soft_delete`, and
/// `retain`. Any other value still marks the sync item disabled, but does not
/// rewrite the document; only the explicit `disable` policy does that.
fn source_delete_effect(policy: &str) -> SourceDeleteEffect {
    match policy {
        "soft_delete" => SourceDeleteEffect {
            status: "deleted_soft",
            visibility_reason: "source_deleted_soft_deleted",
            document_sql: Some(
                "UPDATE knowledge_documents
                 SET deleted_at = now(), parse_status = 'deleted', enable_status = 'disabled',
                     index_ready = false, updated_at = now()
                 WHERE id = $1",
            ),
        },
        "retain" => SourceDeleteEffect {
            status: "deleted_retained",
            visibility_reason: "source_deleted_retained_by_policy",
            document_sql: None,
        },
        "disable" => SourceDeleteEffect {
            status: "deleted_disabled",
            visibility_reason: "source_deleted_disabled_from_live_search",
            document_sql: Some(
                "UPDATE knowledge_documents
                 SET enable_status = 'disabled', index_ready = false, updated_at = now()
                 WHERE id = $1",
            ),
        },
        _ => SourceDeleteEffect {
            status: "deleted_disabled",
            visibility_reason: "source_deleted_disabled_from_live_search",
            document_sql: None,
        },
    }
}

fn sync_source_from_row(row: &sqlx::postgres::PgRow) -> Result<SyncSource, MaintenanceError> {
    Ok(SyncSource {
        id: row.try_get("id")?,
        product_version_id: row.try_get("product_version_id")?,
        source_key: row.try_get("source_key")?,
        display_name: row.try_get("display_name")?,
        delete_policy: row.try_get("delete_policy")?,
        cursor: row.try_get("cursor")?,
        last_synced_at: row.try_get("last_synced_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub async fn register_sync_source(
    pool: &PgPool,
    owner_user_id: Uuid,
    product_id: Uuid,
    version_id: Uuid,
    source_key: &str,
    display_name: &str,
    delete_policy: &str,
) -> Result<SyncSource, MaintenanceError> {
    require_owned_version(pool, owner_user_id, product_id, version_id).await?;
    let key = source_key.trim();
    let name = display_name.trim();
    if key.is_empty() || name.is_empty() {
        return Err(MaintenanceError::validation(
            "source_key and display_name must be non-empty",
        ));
    }
    let policy = validate_delete_policy(delete_policy)?;
    let id = Uuid::new_v4();
    let row = sqlx::query(
        "INSERT INTO knowledge_sync_sources (id, product_version_id, source_key, display_name, delete_policy)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (product_version_id, source_key) DO UPDATE SET
            display_name = EXCLUDED.display_name,
            delete_policy = EXCLUDED.delete_policy,
            updated_at = now()
         RETURNING id, product_version_id, source_key, display_name, delete_policy,
                   cursor, last_synced_at, created_at, updated_at",
    )
    .bind(id)
    .bind(version_id)
    .bind(key)
    .bind(name)
    .bind(policy)
    .fetch_one(pool)
    .await?;

    sync_source_from_row(&row)
}

pub async fn list_sync_sources(
    pool: &PgPool,
    owner_user_id: Uuid,
    product_id: Uuid,
    version_id: Uuid,
) -> Result<Vec<SyncSource>, MaintenanceError> {
    require_owned_version(pool, owner_user_id, product_id, version_id).await?;
    let rows = sqlx::query(
        "SELECT id, product_version_id, source_key, display_name, delete_policy,
                cursor, last_synced_at, created_at, updated_at
         FROM knowledge_sync_sources
         WHERE product_version_id = $1
         ORDER BY created_at ASC",
    )
    .bind(version_id)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(sync_source_from_row(&row)?);
    }
    Ok(out)
}

async fn upsert_sync_item(
    pool: &PgPool,
    version_id: Uuid,
    source_id: Uuid,
    cursor: &str,
    vector_on: bool,
    keyword_on: bool,
    item: &SyncUpsertItem,
) -> Result<SyncItemOutcome, MaintenanceError> {
    let ext_id = item.external_id.trim();
    let title = item.title.trim();
    let content = item.content.trim();
    if ext_id.is_empty() || title.is_empty() || content.is_empty() {
        return Err(MaintenanceError::validation(
            "sync upsert item requires non-empty external_id, title, and content",
        ));
    }
    let sha = platform::sha256_hex(content.as_bytes());
    let existing = sqlx::query(
        "SELECT id, content_sha256, document_id, status
         FROM knowledge_sync_items
         WHERE sync_source_id = $1 AND external_id = $2",
    )
    .bind(source_id)
    .bind(ext_id)
    .fetch_optional(pool)
    .await?;

    if let Some(ex) = &existing {
        let ex_sha: String = ex.try_get("content_sha256")?;
        let ex_status: String = ex.try_get("status")?;
        let ex_doc: Option<Uuid> = ex.try_get("document_id")?;
        if ex_sha == sha && ex_status == "active" && ex_doc.is_some() {
            sqlx::query(
                "UPDATE knowledge_sync_items SET last_cursor = $2, updated_at = now() WHERE id = $1",
            )
            .bind(ex.try_get::<Uuid, _>("id")?)
            .bind(cursor)
            .execute(pool)
            .await?;
            return Ok(SyncItemOutcome {
                external_id: ext_id.to_string(),
                action: "unchanged".into(),
                document_id: ex_doc,
                previous_document_id: None,
                status: "active".into(),
                visibility_reason: "idempotent_replay_unchanged".into(),
            });
        }
    }

    // A decode failure is not fatal: treat it as "no previous document", same as
    // a NULL document_id. Do not turn this read into `?`.
    let prev_doc_id: Option<Uuid> = existing
        .as_ref()
        .and_then(|ex| ex.try_get::<Option<Uuid>, _>("document_id").ok().flatten());
    let doc_id = Uuid::new_v4();
    let chunk_id = Uuid::new_v4();
    let object_ref = platform::object_ref(&sha);
    let file_name = format!("sync-{source_id}-{doc_id}.txt");
    let chunk = Chunk {
        id: chunk_id,
        document_id: doc_id,
        product_version_id: version_id,
        chunk_type: "text".into(),
        content: content.to_string(),
        context_header: String::new(),
        start_at: 0,
        end_at: content.chars().count() as i32,
        parent_chunk_id: None,
        generated_questions: vec![],
        source_locator: None,
    };
    let index_text = chunk.index_content(title);
    let vector = if vector_on {
        index::embed_index(&index_text).map_err(MaintenanceError::internal)?
    } else {
        Vec::new()
    };

    let mut tx = pool.begin().await?;
    if let Some(old_doc) = prev_doc_id {
        sqlx::query(
            "UPDATE knowledge_documents
             SET enable_status = 'disabled', index_ready = false, updated_at = now()
             WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(old_doc)
        .execute(&mut *tx)
        .await?;
    }

    sqlx::query(
        "INSERT INTO knowledge_documents (
            id, product_version_id, title, parse_status, enable_status, index_ready,
            file_name, byte_length, content_sha256, object_ref, document_kind
         ) VALUES ($1,$2,$3,'completed','enabled',true,$4,$5,$6,$7,'passage')",
    )
    .bind(doc_id)
    .bind(version_id)
    .bind(title)
    .bind(&file_name)
    .bind(content.len() as i64)
    .bind(&sha)
    .bind(&object_ref)
    .execute(&mut *tx)
    .await?;

    platform::register_knowledge_document_object_in_tx(
        &mut tx,
        doc_id,
        "text/plain",
        &format!("knowledge-document:{doc_id}"),
    )
    .await?;

    sqlx::query(
        "INSERT INTO knowledge_chunks (
            id, product_version_id, document_id, generation, chunk_type, content,
            context_header, start_offset, end_offset
         ) VALUES ($1,$2,$3,1,'text',$4,'',0,$5)",
    )
    .bind(chunk_id)
    .bind(version_id)
    .bind(doc_id)
    .bind(content)
    .bind(chunk.end_at)
    .execute(&mut *tx)
    .await?;

    if vector_on || keyword_on {
        insert_chunk_embedding(&mut tx, chunk_id, version_id, doc_id, &vector, &index_text).await?;
    }

    let is_replace = prev_doc_id.is_some();
    let visibility_reason = if is_replace {
        "replaced_previous_revision"
    } else {
        "active_source_item"
    };
    sqlx::query(
        "INSERT INTO knowledge_sync_items (
            id, sync_source_id, product_version_id, external_id, content_sha256,
            document_id, status, visibility_reason, last_cursor
         ) VALUES ($1,$2,$3,$4,$5,$6,'active',$7,$8)
         ON CONFLICT (sync_source_id, external_id) DO UPDATE SET
            content_sha256 = EXCLUDED.content_sha256,
            document_id = EXCLUDED.document_id,
            status = 'active',
            visibility_reason = EXCLUDED.visibility_reason,
            last_cursor = EXCLUDED.last_cursor,
            updated_at = now()",
    )
    .bind(Uuid::new_v4())
    .bind(source_id)
    .bind(version_id)
    .bind(ext_id)
    .bind(&sha)
    .bind(doc_id)
    .bind(visibility_reason)
    .bind(cursor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(SyncItemOutcome {
        external_id: ext_id.to_string(),
        action: if is_replace { "replaced" } else { "created" }.into(),
        document_id: Some(doc_id),
        previous_document_id: prev_doc_id,
        status: "active".into(),
        visibility_reason: visibility_reason.into(),
    })
}

/// One delete from a sync batch. Blank external ids are ignored (`Ok(None)`).
/// A missing item is an outcome and is not counted as deleted.
async fn delete_sync_item(
    pool: &PgPool,
    source_id: Uuid,
    delete_policy: &str,
    cursor: &str,
    raw_ext_id: &str,
) -> Result<Option<SyncItemOutcome>, MaintenanceError> {
    let ext_id = raw_ext_id.trim();
    if ext_id.is_empty() {
        return Ok(None);
    }
    let existing = sqlx::query(
        "SELECT id, document_id FROM knowledge_sync_items
         WHERE sync_source_id = $1 AND external_id = $2",
    )
    .bind(source_id)
    .bind(ext_id)
    .fetch_optional(pool)
    .await?;
    let Some(ex) = existing else {
        return Ok(Some(SyncItemOutcome {
            external_id: ext_id.to_string(),
            action: "not_found".into(),
            document_id: None,
            previous_document_id: None,
            status: "missing".into(),
            visibility_reason: "external_id_not_tracked".into(),
        }));
    };
    let item_id: Uuid = ex.try_get("id")?;
    let doc_id: Option<Uuid> = ex.try_get("document_id")?;
    let effect = source_delete_effect(delete_policy);
    let mut tx = pool.begin().await?;
    if let (Some(did), Some(sql)) = (doc_id, effect.document_sql) {
        sqlx::query(sql).bind(did).execute(&mut *tx).await?;
    }
    sqlx::query(
        "UPDATE knowledge_sync_items
         SET status = $2, visibility_reason = $3, last_cursor = $4, updated_at = now()
         WHERE id = $1",
    )
    .bind(item_id)
    .bind(effect.status)
    .bind(effect.visibility_reason)
    .bind(cursor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(Some(SyncItemOutcome {
        external_id: ext_id.to_string(),
        action: "deleted".into(),
        document_id: doc_id,
        previous_document_id: None,
        status: effect.status.into(),
        visibility_reason: effect.visibility_reason.into(),
    }))
}

pub async fn apply_sync_batch(
    pool: &PgPool,
    scope: VersionScope,
    source_id: Uuid,
    cursor: &str,
    upserts: &[SyncUpsertItem],
    deletes: &[String],
) -> Result<SyncBatchReceipt, MaintenanceError> {
    let VersionScope {
        owner_user_id,
        product_id,
        version_id,
    } = scope;
    require_owned_version(pool, owner_user_id, product_id, version_id).await?;
    let src_row = sqlx::query(
        "SELECT id, source_key, delete_policy
         FROM knowledge_sync_sources
         WHERE id = $1 AND product_version_id = $2",
    )
    .bind(source_id)
    .bind(version_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| MaintenanceError::not_found("sync source not found"))?;
    let source_key: String = src_row.try_get("source_key")?;
    let delete_policy: String = src_row.try_get("delete_policy")?;
    let (vector_on, keyword_on) = version_indexing_flags(pool, version_id).await?;

    if vector_on && !upserts.is_empty() && index::embedding_http_configured() {
        crate::freeze_version_embedding_model(pool, version_id)
            .await
            .map_err(MaintenanceError::conflict)?;
    }

    let mut created = 0usize;
    let mut unchanged = 0usize;
    let mut replaced = 0usize;
    let mut deleted = 0usize;
    let mut outcomes = Vec::with_capacity(upserts.len() + deletes.len());

    for item in upserts {
        let outcome = upsert_sync_item(
            pool, version_id, source_id, cursor, vector_on, keyword_on, item,
        )
        .await?;
        match outcome.action.as_str() {
            "unchanged" => unchanged += 1,
            "replaced" => replaced += 1,
            _ => created += 1,
        }
        outcomes.push(outcome);
    }

    for raw_ext_id in deletes {
        let Some(outcome) =
            delete_sync_item(pool, source_id, delete_policy.as_str(), cursor, raw_ext_id).await?
        else {
            continue;
        };
        if outcome.action == "deleted" {
            deleted += 1;
        }
        outcomes.push(outcome);
    }

    sqlx::query(
        "UPDATE knowledge_sync_sources
         SET cursor = $2, last_synced_at = now(), updated_at = now()
         WHERE id = $1",
    )
    .bind(source_id)
    .bind(cursor)
    .execute(pool)
    .await?;

    Ok(SyncBatchReceipt {
        source_id,
        source_key,
        cursor: cursor.to_string(),
        delete_policy,
        created,
        unchanged,
        replaced,
        deleted,
        items: outcomes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            .max_connections(8)
            .connect_with(options)
            .await
    }

    #[test]
    fn delete_policy_validation_and_faq_formatting() {
        assert_eq!(validate_delete_policy("").unwrap(), "disable");
        assert_eq!(validate_delete_policy("disable").unwrap(), "disable");
        assert_eq!(validate_delete_policy("soft_delete").unwrap(), "soft_delete");
        assert_eq!(validate_delete_policy("retain").unwrap(), "retain");
        assert!(validate_delete_policy("purge").is_err());
        assert_eq!(
            format_faq_content(" 响应时间是多少？ ", " <= 15 分钟 "),
            "Q: 响应时间是多少？\nA: <= 15 分钟"
        );
    }

    #[tokio::test]
    async fn p2_chunk_revision_faq_and_incremental_sync_pg() {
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
        let seeded = crate::create_workspace_with_library(&pool, owner, "P2", "p2")
            .await
            .unwrap();
        let pid = Uuid::new_v4();
        let vid = Uuid::new_v4();
        crate::insert_product(
            &pool,
            pid,
            seeded.workspace_id,
            "product",
            "KB-P2",
            "kb-p2",
            None,
        )
        .await
        .unwrap();
        crate::insert_version(&pool, vid, pid, "v1", crate::VersionStatus::Active, None)
            .await
            .unwrap();
        // Keyword-only indexing so isolated PG test needs no external embedding server.
        sqlx::query(
            "UPDATE knowledge_product_versions SET indexing_strategy='{\"vector\":false,\"keyword\":true}'::jsonb WHERE id=$1",
        )
        .bind(vid)
        .execute(&pool)
        .await
        .unwrap();

        let mk_search = |q: &str| crate::search::SearchRequest {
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

        // --- Pillar 1: Manual chunk revision & targeted local refresh ---
        let did = Uuid::new_v4();
        crate::insert_document(
            &pool,
            crate::NewDocument {
                id: did,
                product_version_id: vid,
                title: "manual",
                file_name: "manual.pdf",
                file_size: 40,
                file_hash: "331458e7133ee31878b0530193f304c0bf600aeff873aa89fd37250d8fa5d1ae",
                object_ref: "objects/331458e7133ee31878b0530193f304c0bf600aeff873aa89fd37250d8fa5d1ae",
            },
        )
        .await
        .unwrap();
        let c1 = Uuid::new_v4();
        let c2 = Uuid::new_v4();
        let chunks = vec![
            Chunk {
                id: c1,
                document_id: did,
                product_version_id: vid,
                chunk_type: "image_ocr".into(),
                content: "CertNo: SIM-OCR-TYPO-001".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 24,
                parent_chunk_id: None,
                generated_questions: vec![],
                source_locator: None,
            },
            Chunk {
                id: c2,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "Untouched sibling chunk Alpha99".into(),
                context_header: String::new(),
                start_at: 25,
                end_at: 56,
                parent_chunk_id: None,
                generated_questions: vec![],
                source_locator: None,
            },
        ];
        let embs = index::index_chunks(&chunks, "manual", false, true).unwrap();
        crate::replace_document_chunks(&pool, did, &chunks, &embs)
            .await
            .unwrap();
        sqlx::query("UPDATE knowledge_documents SET enable_status='enabled',index_ready=true,parse_status='completed' WHERE id=$1")
            .bind(did)
            .execute(&pool)
            .await
            .unwrap();

        let rev1 = revise_chunk_content(
            &pool,
            owner,
            did,
            c1,
            "CertNo: SIM-OCR-FIXED-888",
            "OCR typo correction",
        )
        .await
        .unwrap();
        assert_eq!(rev1.revision.revision_no, 1);
        assert_eq!(rev1.revision.index_refresh_status, "refreshed");
        assert_eq!(rev1.revision.original_content, "CertNo: SIM-OCR-TYPO-001");

        let rev2 = revise_chunk_content(
            &pool,
            owner,
            did,
            c1,
            "CertNo: SIM-OCR-FINAL-999",
            "Second verification",
        )
        .await
        .unwrap();
        assert_eq!(rev2.revision.revision_no, 2);
        assert_eq!(rev2.revision.original_content, "CertNo: SIM-OCR-TYPO-001");
        assert_eq!(rev2.revision.previous_content, "CertNo: SIM-OCR-FIXED-888");

        let history = list_chunk_revisions(&pool, owner, did, c1).await.unwrap();
        assert_eq!(history.original_content, "CertNo: SIM-OCR-TYPO-001");
        assert_eq!(history.current_content, "CertNo: SIM-OCR-FINAL-999");
        assert_eq!(history.revisions.len(), 2);

        // Search now finds the revised OCR text and no longer matches the typo,
        // while untouched sibling c2 remains intact.
        let hit_new = crate::search::assembly_pg(&pool, &mk_search("SIM-OCR-FINAL-999"), owner)
            .await
            .unwrap();
        assert_eq!(hit_new.hits.len(), 1);
        assert_eq!(hit_new.hits[0].id, c1);
        let hit_old = crate::search::assembly_pg(&pool, &mk_search("SIM-OCR-TYPO-001"), owner)
            .await
            .unwrap();
        assert!(hit_old.hits.is_empty());
        let hit_sib = crate::search::assembly_pg(&pool, &mk_search("Alpha99"), owner)
            .await
            .unwrap();
        assert_eq!(hit_sib.hits.len(), 1);
        assert_eq!(hit_sib.hits[0].id, c2);

        // --- Pillar 2: FAQ entry create, search, update, disable, delete ---
        let faq = create_faq_entry(
            &pool,
            owner,
            pid,
            vid,
            "应急响应现场到场SLA多久",
            "北京市内现场到场不超过2小时，远程响应不超过15分钟。",
            &["manual#p1".into()],
        )
        .await
        .unwrap();
        let faq_hit = crate::search::assembly_pg(&pool, &mk_search("应急响应现场到场SLA多久"), owner)
            .await
            .unwrap();
        assert_eq!(faq_hit.hits.len(), 1);
        assert_eq!(faq_hit.hits[0].chunk_type, "faq");
        // FAQ is a retrieval clue, not a direct tender primary evidence replacement.
        assert!(!faq_hit.hits[0].evidence.as_ref().unwrap().usable);

        let scope = VersionScope {
            owner_user_id: owner,
            product_id: pid,
            version_id: vid,
        };
        let updated_faq = update_faq_entry(
            &pool,
            scope,
            faq.id,
            None,
            Some("UpdatedFAQToken777 现场到场不超过90分钟"),
            None,
            Some(true),
        )
        .await
        .unwrap();
        assert!(updated_faq.answer.contains("UpdatedFAQToken777"));
        let faq_hit2 = crate::search::assembly_pg(&pool, &mk_search("UpdatedFAQToken777"), owner)
            .await
            .unwrap();
        assert_eq!(faq_hit2.hits.len(), 1);

        delete_faq_entry(&pool, owner, pid, vid, faq.id)
            .await
            .unwrap();
        let faq_after_del =
            crate::search::assembly_pg(&pool, &mk_search("UpdatedFAQToken777"), owner)
                .await
                .unwrap();
        assert!(faq_after_del.hits.is_empty());

        // --- Pillar 3: External incremental sync (idempotent replay, replace, delete policies) ---
        let src = register_sync_source(
            &pool,
            owner,
            pid,
            vid,
            "confluence-secops",
            "Confluence 安全运维库",
            "disable",
        )
        .await
        .unwrap();
        let batch1 = apply_sync_batch(
            &pool,
            scope,
            src.id,
            "cursor-001",
            &[SyncUpsertItem {
                external_id: "page-100".into(),
                title: "SLA Policy".into(),
                content: "SyncItemOldToken111 SLA response 15min".into(),
            }],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(batch1.created, 1);
        assert_eq!(batch1.unchanged, 0);
        let doc_v1 = batch1.items[0].document_id.unwrap();

        // Replay identical batch -> strictly idempotent, 0 duplicates!
        let replay = apply_sync_batch(
            &pool,
            scope,
            src.id,
            "cursor-001",
            &[SyncUpsertItem {
                external_id: "page-100".into(),
                title: "SLA Policy".into(),
                content: "SyncItemOldToken111 SLA response 15min".into(),
            }],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(replay.created, 0);
        assert_eq!(replay.unchanged, 1);
        assert_eq!(replay.items[0].document_id, Some(doc_v1));

        // Replace content -> old doc disabled, new doc searchable, previous_document_id recorded!
        let batch2 = apply_sync_batch(
            &pool,
            scope,
            src.id,
            "cursor-002",
            &[SyncUpsertItem {
                external_id: "page-100".into(),
                title: "SLA Policy v2".into(),
                content: "SyncItemNewToken222 SLA response 10min".into(),
            }],
            &[],
        )
        .await
        .unwrap();
        assert_eq!(batch2.replaced, 1);
        assert_eq!(batch2.items[0].previous_document_id, Some(doc_v1));
        assert!(
            crate::search::assembly_pg(&pool, &mk_search("SyncItemOldToken111"), owner)
                .await
                .unwrap()
                .hits
                .is_empty()
        );
        assert_eq!(
            crate::search::assembly_pg(&pool, &mk_search("SyncItemNewToken222"), owner)
                .await
                .unwrap()
                .hits
                .len(),
            1
        );

        // Delete item under policy='disable' -> excluded from live search with explainable reason!
        let batch3 = apply_sync_batch(
            &pool,
            scope,
            src.id,
            "cursor-003",
            &[],
            &["page-100".into()],
        )
        .await
        .unwrap();
        assert_eq!(batch3.deleted, 1);
        assert_eq!(batch3.items[0].status, "deleted_disabled");
        assert_eq!(
            batch3.items[0].visibility_reason,
            "source_deleted_disabled_from_live_search"
        );
        assert!(
            crate::search::assembly_pg(&pool, &mk_search("SyncItemNewToken222"), owner)
                .await
                .unwrap()
                .hits
                .is_empty()
        );

        // Retain policy keeps item searchable with explicit visibility_reason!
        let src_retain = register_sync_source(
            &pool,
            owner,
            pid,
            vid,
            "archive-kb",
            "保留策略库",
            "retain",
        )
        .await
        .unwrap();
        apply_sync_batch(
            &pool,
            scope,
            src_retain.id,
            "r-1",
            &[SyncUpsertItem {
                external_id: "doc-keep".into(),
                title: "Retained".into(),
                content: "RetainedPolicyToken333".into(),
            }],
            &[],
        )
        .await
        .unwrap();
        let del_retain = apply_sync_batch(
            &pool,
            scope,
            src_retain.id,
            "r-2",
            &[],
            &["doc-keep".into()],
        )
        .await
        .unwrap();
        assert_eq!(del_retain.items[0].status, "deleted_retained");
        assert_eq!(
            del_retain.items[0].visibility_reason,
            "source_deleted_retained_by_policy"
        );
        assert_eq!(
            crate::search::assembly_pg(&pool, &mk_search("RetainedPolicyToken333"), owner)
                .await
                .unwrap()
                .hits
                .len(),
            1
        );
    }
}
