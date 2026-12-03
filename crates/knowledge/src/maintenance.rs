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
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct VersionScope {
    pub owner_user_id: Uuid,
    pub product_id: Uuid,
    pub version_id: Uuid,
}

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

pub async fn revise_chunk_content(
    pool: &PgPool,
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
    revised_content: &str,
    reason: &str,
) -> Result<ReviseChunkResult, MaintenanceError> {
    let prepared = prepare_chunk_revision(
        pool,
        owner_user_id,
        document_id,
        chunk_id,
        revised_content,
        None,
    )
    .await?;
    let mut tx = pool.begin().await?;
    let result = write_chunk_revision(&mut tx, prepared, reason).await?;
    tx.commit().await?;
    Ok(result)
}

struct PreparedChunkRevision {
    editor: Uuid,
    chunk: Chunk,
    previous_content: String,
    index_text: String,
    vector: Result<Vec<f32>, String>,
    indexed: bool,
}

struct RevisionSource {
    chunk: Chunk,
    previous_content: String,
    title: String,
}

/// Owner's live generation of this chunk. Cancelled, deleting, and deleted
/// documents are not revisable, and are reported as not found.
async fn owned_live_chunk_row(
    pool: &PgPool,
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
) -> Result<PgRow, MaintenanceError> {
    sqlx::query(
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
    .ok_or_else(|| MaintenanceError::not_found("chunk not found"))
}

/// Editable chunk whose trimmed content actually changes.
/// An FAQ update titles the document from the new question and stores that
/// question as the only generated question. Other edits keep the stored title
/// and questions. A missing questions value is an empty list, not an error.
fn revision_source(
    row: &PgRow,
    chunk_id: Uuid,
    document_id: Uuid,
    revised: &str,
    faq_question: Option<&str>,
) -> Result<RevisionSource, MaintenanceError> {
    let chunk_type: String = row.try_get("chunk_type")?;
    if !EDITABLE_CHUNK_TYPES.contains(&chunk_type.as_str()) {
        return Err(MaintenanceError::validation(format!(
            "chunk_type '{chunk_type}' cannot be manually revised"
        )));
    }
    let product_version_id: Uuid = row.try_get("product_version_id")?;
    let previous_content: String = row.try_get("content")?;
    let context_header: String = row.try_get("context_header")?;
    let title: String = match faq_question {
        Some(question) => faq_document_title(question),
        None => row.try_get("title")?,
    };
    if revised == previous_content.trim() {
        return Err(MaintenanceError::validation(
            "revised content matches current chunk content",
        ));
    }
    Ok(RevisionSource {
        chunk: Chunk {
            id: chunk_id,
            document_id,
            product_version_id,
            chunk_type,
            content: revised.to_string(),
            context_header,
            start_at: row.try_get("start_offset")?,
            end_at: row.try_get("end_offset")?,
            parent_chunk_id: row.try_get("parent_chunk_id")?,
            generated_questions: match faq_question {
                Some(question) => vec![question.to_string()],
                None => row
                    .try_get::<serde_json::Value, _>("generated_questions")
                    .ok()
                    .and_then(|value| serde_json::from_value(value).ok())
                    .unwrap_or_default(),
            },
            source_locator: row.try_get("source_locator")?,
        },
        previous_content,
        title,
    })
}

async fn prepare_chunk_revision(
    pool: &PgPool,
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
    revised_content: &str,
    faq_question: Option<&str>,
) -> Result<PreparedChunkRevision, MaintenanceError> {
    let revised = revised_content.trim();
    if revised.is_empty() {
        return Err(MaintenanceError::validation(
            "revised chunk content cannot be empty",
        ));
    }
    let row = owned_live_chunk_row(pool, owner_user_id, document_id, chunk_id).await?;
    let RevisionSource {
        chunk,
        previous_content,
        title,
    } = revision_source(&row, chunk_id, document_id, revised, faq_question)?;
    let (vector_on, keyword_on) = version_indexing_flags(pool, chunk.product_version_id).await?;
    let index_text = chunk.index_content(&title);
    // Freeze failure rejects the edit. An embedding failure is stored on the
    // revision and leaves the live chunk unchanged.
    let vector = if vector_on {
        if index::embedding_http_configured() {
            crate::freeze_version_embedding_model(pool, chunk.product_version_id)
                .await
                .map_err(MaintenanceError::conflict)?;
        }
        index::embed_index(&index_text)
    } else {
        Ok(Vec::new())
    };
    Ok(PreparedChunkRevision {
        editor: owner_user_id,
        chunk,
        previous_content,
        index_text,
        vector,
        indexed: vector_on || keyword_on,
    })
}

async fn write_chunk_revision(
    tx: &mut Transaction<'_, Postgres>,
    prepared: PreparedChunkRevision,
    reason: &str,
) -> Result<ReviseChunkResult, MaintenanceError> {
    let PreparedChunkRevision {
        editor,
        chunk,
        previous_content,
        index_text,
        vector,
        indexed,
    } = prepared;
    require_unchanged_chunk(tx, chunk.id, chunk.document_id, &previous_content).await?;
    let (revision_no, original_content) =
        next_chunk_revision(tx, chunk.id, &previous_content).await?;
    let refreshed = refresh_revised_chunk(
        tx,
        ChunkRefresh {
            chunk: &chunk,
            index_text: &index_text,
            indexed,
            vector,
            previous_content: &previous_content,
        },
    )
    .await?;
    let revision = insert_chunk_revision(
        tx,
        ChunkRevisionInsert {
            id: Uuid::new_v4(),
            chunk: &chunk,
            revision_no,
            original_content: &original_content,
            previous_content: &previous_content,
            reason: reason.trim(),
            editor,
            refresh_status: &refreshed.status,
            refresh_error: refreshed.error.as_deref(),
        },
    )
    .await?;
    Ok(ReviseChunkResult {
        chunk_id: chunk.id,
        document_id: chunk.document_id,
        current_content: refreshed.current_content,
        revision,
    })
}

/// The prepared content must still be the locked live generation. A concurrent
/// edit is a conflict, not a silent overwrite.
async fn require_unchanged_chunk(
    tx: &mut Transaction<'_, Postgres>,
    chunk_id: Uuid,
    document_id: Uuid,
    previous_content: &str,
) -> Result<(), MaintenanceError> {
    let current: Option<String> = sqlx::query_scalar(
        "SELECT c.content FROM knowledge_chunks c JOIN knowledge_documents d ON d.id=c.document_id
         WHERE c.id=$1 AND d.id=$2 AND c.generation=d.active_generation AND d.deleted_at IS NULL
           AND d.parse_status NOT IN ('deleting','deleted','cancelled') FOR UPDATE OF c,d",
    )
    .bind(chunk_id)
    .bind(document_id)
    .fetch_optional(&mut **tx)
    .await?;
    if current.as_deref() != Some(previous_content) {
        return Err(MaintenanceError::conflict(
            "chunk changed during index preparation",
        ));
    }
    Ok(())
}

/// Revision 1 records this content as the original. Later revisions keep the
/// original already stored on the latest row.
async fn next_chunk_revision(
    tx: &mut Transaction<'_, Postgres>,
    chunk_id: Uuid,
    previous_content: &str,
) -> Result<(i32, String), MaintenanceError> {
    let prev_rev = sqlx::query(
        "SELECT revision_no, original_content
         FROM knowledge_chunk_revisions
         WHERE chunk_id = $1
         ORDER BY revision_no DESC
         LIMIT 1",
    )
    .bind(chunk_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(match prev_rev {
        Some(row) => (
            row.try_get::<i32, _>("revision_no")? + 1,
            row.try_get::<String, _>("original_content")?,
        ),
        None => (1, previous_content.to_string()),
    })
}

struct ChunkRefresh<'a> {
    chunk: &'a Chunk,
    index_text: &'a str,
    indexed: bool,
    vector: Result<Vec<f32>, String>,
    previous_content: &'a str,
}

struct RefreshedChunk {
    status: String,
    error: Option<String>,
    current_content: String,
}

/// Embedding failure leaves the stored chunk unchanged. Success replaces the
/// content and upserts the embedding when this version indexes the chunk.
async fn refresh_revised_chunk(
    tx: &mut Transaction<'_, Postgres>,
    refresh: ChunkRefresh<'_>,
) -> Result<RefreshedChunk, MaintenanceError> {
    let ChunkRefresh {
        chunk,
        index_text,
        indexed,
        vector,
        previous_content,
    } = refresh;
    Ok(match vector {
        Ok(vec_data) => {
            sqlx::query(
                "UPDATE knowledge_chunks SET content = $2, generated_questions = $3 WHERE id = $1",
            )
            .bind(chunk.id)
            .bind(&chunk.content)
            .bind(serde_json::json!(chunk.generated_questions))
            .execute(&mut **tx)
            .await?;
            if indexed {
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
                .bind(chunk.id)
                .bind(chunk.product_version_id)
                .bind(chunk.document_id)
                .bind(&lit)
                .bind(index_text)
                .execute(&mut **tx)
                .await?;
            }
            RefreshedChunk {
                status: "refreshed".to_string(),
                error: None,
                current_content: chunk.content.clone(),
            }
        }
        Err(err_msg) => RefreshedChunk {
            status: "failed".to_string(),
            error: Some(err_msg),
            current_content: previous_content.to_string(),
        },
    })
}

struct ChunkRevisionInsert<'a> {
    id: Uuid,
    chunk: &'a Chunk,
    revision_no: i32,
    original_content: &'a str,
    previous_content: &'a str,
    reason: &'a str,
    editor: Uuid,
    refresh_status: &'a str,
    refresh_error: Option<&'a str>,
}

async fn insert_chunk_revision(
    tx: &mut Transaction<'_, Postgres>,
    revision: ChunkRevisionInsert<'_>,
) -> Result<ChunkRevisionRecord, MaintenanceError> {
    let created_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO knowledge_chunk_revisions (
            id, chunk_id, product_version_id, document_id, revision_no,
            original_content, previous_content, revised_content, reason,
            editor_user_id, index_refresh_status, refresh_error
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
         RETURNING created_at",
    )
    .bind(revision.id)
    .bind(revision.chunk.id)
    .bind(revision.chunk.product_version_id)
    .bind(revision.chunk.document_id)
    .bind(revision.revision_no)
    .bind(revision.original_content)
    .bind(revision.previous_content)
    .bind(&revision.chunk.content)
    .bind(revision.reason)
    .bind(revision.editor)
    .bind(revision.refresh_status)
    .bind(revision.refresh_error)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ChunkRevisionRecord {
        id: revision.id,
        chunk_id: revision.chunk.id,
        document_id: revision.chunk.document_id,
        product_version_id: revision.chunk.product_version_id,
        revision_no: revision.revision_no,
        original_content: revision.original_content.to_string(),
        previous_content: revision.previous_content.to_string(),
        revised_content: revision.chunk.content.clone(),
        reason: revision.reason.to_string(),
        editor_user_id: revision.editor,
        index_refresh_status: revision.refresh_status.to_string(),
        refresh_error: revision.refresh_error.map(str::to_string),
        created_at,
    })
}

/// Oldest revision first. With no stored revision, the live content is the original.
pub async fn list_chunk_revisions(
    pool: &PgPool,
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
) -> Result<ChunkRevisionHistory, MaintenanceError> {
    let OwnedChunkHistory {
        content: current_content,
        chunk_type,
    } = owned_chunk_history(pool, owner_user_id, document_id, chunk_id).await?;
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
    for row in rows {
        revisions.push(chunk_revision_from_row(row)?);
    }
    let original_content = revisions
        .first()
        .map(|revision| revision.original_content.clone())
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

/// Content and type of an owned chunk. A missing owner match is not found.
/// Unlike `owned_live_chunk_row`, history stays readable after the document
/// leaves the editable set: generation and parse status are not filtered.
struct OwnedChunkHistory {
    content: String,
    chunk_type: String,
}

async fn owned_chunk_history(
    pool: &PgPool,
    owner_user_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
) -> Result<OwnedChunkHistory, MaintenanceError> {
    let row = sqlx::query(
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
    Ok(OwnedChunkHistory {
        content: row.try_get("content")?,
        chunk_type: row.try_get("chunk_type")?,
    })
}

fn chunk_revision_from_row(row: PgRow) -> Result<ChunkRevisionRecord, sqlx::Error> {
    Ok(ChunkRevisionRecord {
        id: row.try_get("id")?,
        chunk_id: row.try_get("chunk_id")?,
        document_id: row.try_get("document_id")?,
        product_version_id: row.try_get("product_version_id")?,
        revision_no: row.try_get("revision_no")?,
        original_content: row.try_get("original_content")?,
        previous_content: row.try_get("previous_content")?,
        revised_content: row.try_get("revised_content")?,
        reason: row.try_get("reason")?,
        editor_user_id: row.try_get("editor_user_id")?,
        index_refresh_status: row.try_get("index_refresh_status")?,
        refresh_error: row.try_get("refresh_error")?,
        created_at: row.try_get("created_at")?,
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

/// Insert the embedding for a chunk that has no row yet.
/// Revision refresh updates an existing row and must not use this statement.
async fn insert_new_chunk_embedding(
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

/// One finished text document and its only chunk.
/// `Faq` stores manual kind and the question list. `SyncPassage` stores
/// passage kind and leaves generated questions at the column default `[]`.
/// Object registration stays between those two inserts.
struct CompletedTextDocument<'a> {
    document_id: Uuid,
    version_id: Uuid,
    title: &'a str,
    file_name: &'a str,
    content: &'a str,
    content_sha256: &'a str,
    object_ref: &'a str,
    chunk_id: Uuid,
    end_at: i32,
    index_text: &'a str,
    vector: &'a [f32],
    indexed: bool,
    kind: CompletedTextKind<'a>,
}

enum CompletedTextKind<'a> {
    Faq { questions: &'a serde_json::Value },
    SyncPassage,
}

async fn insert_completed_text_document(
    tx: &mut Transaction<'_, Postgres>,
    doc: CompletedTextDocument<'_>,
) -> Result<(), MaintenanceError> {
    let CompletedTextDocument {
        document_id,
        version_id,
        title,
        file_name,
        content,
        content_sha256,
        object_ref,
        chunk_id,
        end_at,
        index_text,
        vector,
        indexed,
        kind,
    } = doc;
    let (document_sql, chunk_sql) = match kind {
        CompletedTextKind::Faq { .. } => (
            "INSERT INTO knowledge_documents (
                id, product_version_id, title, parse_status, enable_status, index_ready,
                file_name, byte_length, content_sha256, object_ref, document_kind
             ) VALUES ($1,$2,$3,'completed','enabled',true,$4,$5,$6,$7,'manual')",
            "INSERT INTO knowledge_chunks (
                id, product_version_id, document_id, generation, chunk_type, content,
                context_header, start_offset, end_offset, generated_questions
             ) VALUES ($1,$2,$3,1,'faq',$4,'',0,$5,$6)",
        ),
        CompletedTextKind::SyncPassage => (
            "INSERT INTO knowledge_documents (
                id, product_version_id, title, parse_status, enable_status, index_ready,
                file_name, byte_length, content_sha256, object_ref, document_kind
             ) VALUES ($1,$2,$3,'completed','enabled',true,$4,$5,$6,$7,'passage')",
            "INSERT INTO knowledge_chunks (
                id, product_version_id, document_id, generation, chunk_type, content,
                context_header, start_offset, end_offset
             ) VALUES ($1,$2,$3,1,'text',$4,'',0,$5)",
        ),
    };
    sqlx::query(document_sql)
        .bind(document_id)
        .bind(version_id)
        .bind(title)
        .bind(file_name)
        .bind(content.len() as i64)
        .bind(content_sha256)
        .bind(object_ref)
        .execute(&mut **tx)
        .await?;
    platform::register_knowledge_document_object_in_tx(
        tx,
        document_id,
        "text/plain",
        &format!("knowledge-document:{document_id}"),
    )
    .await?;
    let mut chunk_insert = sqlx::query(chunk_sql)
        .bind(chunk_id)
        .bind(version_id)
        .bind(document_id)
        .bind(content)
        .bind(end_at);
    if let CompletedTextKind::Faq { questions } = kind {
        chunk_insert = chunk_insert.bind(questions);
    }
    chunk_insert.execute(&mut **tx).await?;
    if indexed {
        insert_new_chunk_embedding(tx, chunk_id, version_id, document_id, vector, index_text)
            .await?;
    }
    Ok(())
}

async fn require_owned_version(pool: &PgPool, scope: VersionScope) -> Result<(), MaintenanceError> {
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
    .bind(scope.version_id)
    .bind(scope.product_id)
    .bind(scope.owner_user_id)
    .fetch_one(pool)
    .await?;
    if !ok {
        return Err(MaintenanceError::not_found(
            "active product version not found",
        ));
    }
    Ok(())
}

/// Trimmed question and answer for a new FAQ.
/// Empty text is rejected before any document or index row is created.
struct NewFaqText {
    question: String,
    answer: String,
}

fn new_faq_text(question: &str, answer: &str) -> Result<NewFaqText, MaintenanceError> {
    let question = question.trim().to_string();
    let answer = answer.trim().to_string();
    if question.is_empty() || answer.is_empty() {
        return Err(MaintenanceError::validation(
            "FAQ question and answer must be non-empty",
        ));
    }
    Ok(NewFaqText { question, answer })
}

/// One FAQ document that does not exist yet.
/// The embedding is computed before the transaction, so a model failure
/// leaves the database unchanged.
struct PreparedFaqDocument {
    faq_id: Uuid,
    document_id: Uuid,
    chunk_id: Uuid,
    content: String,
    content_sha256: String,
    object_ref: String,
    title: String,
    file_name: String,
    end_at: i32,
    index_text: String,
    vector: Vec<f32>,
    indexed: bool,
    questions: serde_json::Value,
}

async fn prepare_faq_document(
    pool: &PgPool,
    version_id: Uuid,
    text: &NewFaqText,
) -> Result<PreparedFaqDocument, MaintenanceError> {
    let faq_id = Uuid::new_v4();
    let document_id = Uuid::new_v4();
    let chunk_id = Uuid::new_v4();
    let content = format_faq_content(&text.question, &text.answer);
    let content_sha256 = platform::sha256_hex(content.as_bytes());
    let object_ref = platform::object_ref(&content_sha256);
    let title = faq_document_title(&text.question);
    let file_name = format!("faq-{faq_id}.txt");
    let (vector_on, keyword_on) = version_indexing_flags(pool, version_id).await?;
    let chunk = Chunk {
        id: chunk_id,
        document_id,
        product_version_id: version_id,
        chunk_type: "faq".into(),
        content: content.clone(),
        context_header: String::new(),
        start_at: 0,
        end_at: content.chars().count() as i32,
        parent_chunk_id: None,
        generated_questions: vec![text.question.clone()],
        source_locator: None,
    };
    let index_text = chunk.index_content(&title);
    let vector = embed_new_faq(pool, version_id, vector_on, &index_text).await?;
    Ok(PreparedFaqDocument {
        faq_id,
        document_id,
        chunk_id,
        content,
        content_sha256,
        object_ref,
        title,
        file_name,
        end_at: chunk.end_at,
        index_text,
        vector,
        indexed: vector_on || keyword_on,
        questions: serde_json::json!([text.question]),
    })
}

/// Freeze the version model only when a live embedding server is configured.
/// A keyword-only version keeps an empty vector and still stores the index text.
async fn embed_new_faq(
    pool: &PgPool,
    version_id: Uuid,
    vector_on: bool,
    index_text: &str,
) -> Result<Vec<f32>, MaintenanceError> {
    if !vector_on {
        return Ok(Vec::new());
    }
    if index::embedding_http_configured() {
        crate::freeze_version_embedding_model(pool, version_id)
            .await
            .map_err(MaintenanceError::conflict)?;
    }
    index::embed_index(index_text).map_err(MaintenanceError::internal)
}

impl PreparedFaqDocument {
    fn completed_text(&self, version_id: Uuid) -> CompletedTextDocument<'_> {
        CompletedTextDocument {
            document_id: self.document_id,
            version_id,
            title: &self.title,
            file_name: &self.file_name,
            content: &self.content,
            content_sha256: &self.content_sha256,
            object_ref: &self.object_ref,
            chunk_id: self.chunk_id,
            end_at: self.end_at,
            index_text: &self.index_text,
            vector: &self.vector,
            indexed: self.indexed,
            kind: CompletedTextKind::Faq {
                questions: &self.questions,
            },
        }
    }
}

/// The FAQ row is written only after its document, chunk, and embedding exist.
async fn insert_faq_entry_row(
    tx: &mut Transaction<'_, Postgres>,
    scope: VersionScope,
    text: &NewFaqText,
    prepared: &PreparedFaqDocument,
    citations: &[String],
) -> Result<FaqEntry, MaintenanceError> {
    let citations_json = serde_json::json!(citations);
    let row = sqlx::query(
        "INSERT INTO knowledge_faq_entries (
            id, product_version_id, document_id, chunk_id, question, answer,
            standard_citations, enabled, created_by
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,true,$8)
         RETURNING created_at, updated_at",
    )
    .bind(prepared.faq_id)
    .bind(scope.version_id)
    .bind(prepared.document_id)
    .bind(prepared.chunk_id)
    .bind(&text.question)
    .bind(&text.answer)
    .bind(&citations_json)
    .bind(scope.owner_user_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(FaqEntry {
        id: prepared.faq_id,
        product_version_id: scope.version_id,
        document_id: prepared.document_id,
        chunk_id: prepared.chunk_id,
        question: text.question.clone(),
        answer: text.answer.clone(),
        standard_citations: citations.to_vec(),
        enabled: true,
        created_by: scope.owner_user_id,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub async fn create_faq_entry(
    pool: &PgPool,
    scope: VersionScope,
    question: &str,
    answer: &str,
    standard_citations: &[String],
) -> Result<FaqEntry, MaintenanceError> {
    require_owned_version(pool, scope).await?;
    let text = new_faq_text(question, answer)?;
    let prepared = prepare_faq_document(pool, scope.version_id, &text).await?;
    let mut tx = pool.begin().await?;
    insert_completed_text_document(&mut tx, prepared.completed_text(scope.version_id)).await?;
    let entry = insert_faq_entry_row(&mut tx, scope, &text, &prepared, standard_citations).await?;
    tx.commit().await?;
    Ok(entry)
}

/// Columns decoded by `faq_entry_from_row`. List and update share this
/// projection so a field cannot be added to only one of them.
macro_rules! faq_entry_sql {
    ($tail:literal) => {
        concat!(
            "SELECT id, product_version_id, document_id, chunk_id, question, answer,
                    standard_citations, enabled, created_by, created_at, updated_at
             FROM knowledge_faq_entries ",
            $tail
        )
    };
}

fn faq_entry_from_row(row: PgRow) -> Result<FaqEntry, sqlx::Error> {
    Ok(FaqEntry {
        id: row.try_get("id")?,
        product_version_id: row.try_get("product_version_id")?,
        document_id: row.try_get("document_id")?,
        chunk_id: row.try_get("chunk_id")?,
        question: row.try_get("question")?,
        answer: row.try_get("answer")?,
        standard_citations: serde_json::from_value(row.try_get("standard_citations")?)
            .unwrap_or_default(),
        enabled: row.try_get("enabled")?,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub async fn list_faq_entries(
    pool: &PgPool,
    scope: VersionScope,
) -> Result<Vec<FaqEntry>, MaintenanceError> {
    require_owned_version(pool, scope).await?;
    let rows = sqlx::query(faq_entry_sql!(
        "WHERE product_version_id = $1
         ORDER BY created_at ASC"
    ))
    .bind(scope.version_id)
    .fetch_all(pool)
    .await?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        entries.push(faq_entry_from_row(row)?);
    }
    Ok(entries)
}

/// Fields an update may change. Omitted inputs keep the stored value.
/// A supplied question or answer is trimmed, and an empty value is rejected.
struct FaqEdit {
    question: String,
    answer: String,
    citations: Vec<String>,
    enabled: bool,
}

fn faq_edit(
    stored: &FaqEntry,
    question: Option<&str>,
    answer: Option<&str>,
    citations: Option<&[String]>,
    enabled: Option<bool>,
) -> Result<FaqEdit, MaintenanceError> {
    let question = question
        .map(str::trim)
        .unwrap_or(stored.question.as_str())
        .to_string();
    let answer = answer
        .map(str::trim)
        .unwrap_or(stored.answer.as_str())
        .to_string();
    if question.is_empty() || answer.is_empty() {
        return Err(MaintenanceError::validation(
            "FAQ question and answer must be non-empty",
        ));
    }
    Ok(FaqEdit {
        question,
        answer,
        citations: citations
            .map(|items| items.to_vec())
            .unwrap_or_else(|| stored.standard_citations.clone()),
        enabled: enabled.unwrap_or(stored.enabled),
    })
}

/// Document title shown for an FAQ. Only the first 80 characters of the question are kept.
fn faq_document_title(question: &str) -> String {
    format!("FAQ: {}", question.chars().take(80).collect::<String>())
}

/// Index a question or answer change before the FAQ row is updated.
/// Unchanged text returns `None`. A failed embedding is stored as a revision
/// and returned here, so the FAQ row stays as it was.
async fn prepare_faq_text_change(
    pool: &PgPool,
    owner_user_id: Uuid,
    stored: &FaqEntry,
    edit: &FaqEdit,
) -> Result<Option<PreparedChunkRevision>, MaintenanceError> {
    if edit.question == stored.question && edit.answer == stored.answer {
        return Ok(None);
    }
    let content = format_faq_content(&edit.question, &edit.answer);
    let prepared = prepare_chunk_revision(
        pool,
        owner_user_id,
        stored.document_id,
        stored.chunk_id,
        &content,
        Some(&edit.question),
    )
    .await?;
    if prepared.vector.is_err() {
        return Err(MaintenanceError::internal(
            record_failed_faq_revision(pool, prepared).await?,
        ));
    }
    Ok(Some(prepared))
}

/// Commit the failed refresh, then return the message the caller surfaces.
async fn record_failed_faq_revision(
    pool: &PgPool,
    prepared: PreparedChunkRevision,
) -> Result<String, MaintenanceError> {
    let mut tx = pool.begin().await?;
    let failed = write_chunk_revision(&mut tx, prepared, "FAQ update").await?;
    tx.commit().await?;
    Ok(failed
        .revision
        .refresh_error
        .unwrap_or_else(|| "FAQ index refresh failed".into()))
}

async fn update_faq_row(
    tx: &mut Transaction<'_, Postgres>,
    faq_id: Uuid,
    edit: &FaqEdit,
    previous_update: DateTime<Utc>,
) -> Result<DateTime<Utc>, MaintenanceError> {
    sqlx::query_scalar(
        "UPDATE knowledge_faq_entries
         SET question = $2, answer = $3, standard_citations = $4, enabled = $5, updated_at = clock_timestamp()
         WHERE id = $1 AND updated_at = $6
         RETURNING updated_at",
    )
    .bind(faq_id)
    .bind(&edit.question)
    .bind(&edit.answer)
    .bind(serde_json::json!(&edit.citations))
    .bind(edit.enabled)
    .bind(previous_update)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| MaintenanceError::conflict("FAQ changed during index preparation"))
}

async fn apply_faq_document_state(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    question: &str,
    enabled: bool,
) -> Result<(), MaintenanceError> {
    let enable_status = if enabled { "enabled" } else { "disabled" };
    sqlx::query(
        "UPDATE knowledge_documents
         SET enable_status = $2, index_ready = $3, title = $4, updated_at = now()
         WHERE id = $1",
    )
    .bind(document_id)
    .bind(enable_status)
    .bind(enabled)
    .bind(faq_document_title(question))
    .execute(&mut **tx)
    .await?;
    Ok(())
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
    require_owned_version(pool, scope).await?;
    let stored = sqlx::query(faq_entry_sql!("WHERE id = $1 AND product_version_id = $2"))
        .bind(faq_id)
        .bind(scope.version_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| MaintenanceError::not_found("FAQ entry not found"))?;
    let stored = faq_entry_from_row(stored)?;
    let edit = faq_edit(&stored, question, answer, standard_citations, enabled)?;
    let prepared = prepare_faq_text_change(pool, scope.owner_user_id, &stored, &edit).await?;

    let mut tx = pool.begin().await?;
    let updated_at = update_faq_row(&mut tx, faq_id, &edit, stored.updated_at).await?;
    if let Some(prepared) = prepared {
        write_chunk_revision(&mut tx, prepared, "FAQ update").await?;
    }
    apply_faq_document_state(&mut tx, stored.document_id, &edit.question, edit.enabled).await?;
    tx.commit().await?;

    Ok(FaqEntry {
        id: faq_id,
        product_version_id: scope.version_id,
        document_id: stored.document_id,
        chunk_id: stored.chunk_id,
        question: edit.question,
        answer: edit.answer,
        standard_citations: edit.citations,
        enabled: edit.enabled,
        created_by: stored.created_by,
        created_at: stored.created_at,
        updated_at,
    })
}

pub async fn delete_faq_entry(
    pool: &PgPool,
    scope: VersionScope,
    faq_id: Uuid,
) -> Result<(), MaintenanceError> {
    require_owned_version(pool, scope).await?;
    let mut tx = pool.begin().await?;
    let document_id = delete_faq_row(&mut tx, faq_id, scope.version_id).await?;
    retire_faq_document(&mut tx, document_id).await?;
    tx.commit().await?;
    Ok(())
}

/// The FAQ must belong to this version. A missing row is not found, and its
/// document is left unchanged.
async fn delete_faq_row(
    tx: &mut Transaction<'_, Postgres>,
    faq_id: Uuid,
    version_id: Uuid,
) -> Result<Uuid, MaintenanceError> {
    sqlx::query_scalar(
        "DELETE FROM knowledge_faq_entries WHERE id = $1 AND product_version_id = $2 RETURNING document_id",
    )
    .bind(faq_id)
    .bind(version_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| MaintenanceError::not_found("FAQ entry not found"))
}

/// The backing document leaves search: deleted, disabled, and not index-ready.
async fn retire_faq_document(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
) -> Result<(), MaintenanceError> {
    sqlx::query(
        "UPDATE knowledge_documents
         SET deleted_at = now(), parse_status = 'deleted', enable_status = 'disabled',
             index_ready = false, updated_at = now()
         WHERE id = $1",
    )
    .bind(document_id)
    .execute(&mut **tx)
    .await?;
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

/// Columns decoded by `sync_source_from_row`. Register's `RETURNING` list and
/// the source list share this projection so a field cannot be added to only one.
macro_rules! sync_source_columns {
    () => {
        "id, product_version_id, source_key, display_name, delete_policy, cursor, last_synced_at, created_at, updated_at"
    };
}

fn sync_source_from_row(row: PgRow) -> Result<SyncSource, MaintenanceError> {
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

pub async fn register_sync_source(
    pool: &PgPool,
    scope: VersionScope,
    source_key: &str,
    display_name: &str,
    delete_policy: &str,
) -> Result<SyncSource, MaintenanceError> {
    require_owned_version(pool, scope).await?;
    let key = source_key.trim();
    let name = display_name.trim();
    if key.is_empty() || name.is_empty() {
        return Err(MaintenanceError::validation(
            "source_key and display_name must be non-empty",
        ));
    }
    let policy = validate_delete_policy(delete_policy)?;
    let id = Uuid::new_v4();
    let row = sqlx::query(concat!(
        "INSERT INTO knowledge_sync_sources (id, product_version_id, source_key, display_name, delete_policy)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (product_version_id, source_key) DO UPDATE SET
            display_name = EXCLUDED.display_name,
            delete_policy = EXCLUDED.delete_policy,
            updated_at = now()
         RETURNING ",
        sync_source_columns!()
    ))
    .bind(id)
    .bind(scope.version_id)
    .bind(key)
    .bind(name)
    .bind(policy)
    .fetch_one(pool)
    .await?;

    sync_source_from_row(row)
}

pub async fn list_sync_sources(
    pool: &PgPool,
    scope: VersionScope,
) -> Result<Vec<SyncSource>, MaintenanceError> {
    require_owned_version(pool, scope).await?;
    let rows = sqlx::query(concat!(
        "SELECT ",
        sync_source_columns!(),
        " FROM knowledge_sync_sources
         WHERE product_version_id = $1
         ORDER BY created_at ASC"
    ))
    .bind(scope.version_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(sync_source_from_row).collect()
}

struct SyncBasis {
    source_id: Uuid,
    updated_at: DateTime<Utc>,
}

impl SyncBasis {
    async fn lock(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), MaintenanceError> {
        let current: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT updated_at FROM knowledge_sync_sources WHERE id=$1 FOR UPDATE",
        )
        .bind(self.source_id)
        .fetch_optional(&mut **tx)
        .await?;
        if current != Some(self.updated_at) {
            return Err(MaintenanceError::conflict(
                "sync source changed during the batch; refresh and retry",
            ));
        }
        Ok(())
    }

    /// Cursor moves only after the item writes. A changed `updated_at` conflicts
    /// instead of publishing a cursor for a source this batch did not see.
    async fn record_cursor(&self, pool: &PgPool, cursor: &str) -> Result<(), MaintenanceError> {
        let mut tx = pool.begin().await?;
        self.lock(&mut tx).await?;
        sqlx::query(
            "UPDATE knowledge_sync_sources
             SET cursor = $2, last_synced_at = clock_timestamp(), updated_at = clock_timestamp()
             WHERE id = $1",
        )
        .bind(self.source_id)
        .bind(cursor)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

type SyncItemSnapshot = (Uuid, String, Option<Uuid>, String);

async fn sync_item(
    conn: &mut sqlx::PgConnection,
    source_id: Uuid,
    external_id: &str,
) -> Result<Option<SyncItemSnapshot>, MaintenanceError> {
    Ok(sqlx::query_as(
        "SELECT id, content_sha256::text, document_id, status FROM knowledge_sync_items
         WHERE sync_source_id=$1 AND external_id=$2",
    )
    .bind(source_id)
    .bind(external_id)
    .fetch_optional(conn)
    .await?)
}

pub async fn apply_sync_batch(
    pool: &PgPool,
    scope: VersionScope,
    source_id: Uuid,
    cursor: &str,
    upserts: &[SyncUpsertItem],
    deletes: &[String],
) -> Result<SyncBatchReceipt, MaintenanceError> {
    require_owned_version(pool, scope).await?;
    let version_id = scope.version_id;
    let source = load_sync_source(pool, version_id, source_id).await?;
    let (vector_on, keyword_on) = version_indexing_flags(pool, version_id).await?;

    if vector_on && !upserts.is_empty() && index::embedding_http_configured() {
        crate::freeze_version_embedding_model(pool, version_id)
            .await
            .map_err(MaintenanceError::conflict)?;
    }

    let mut receipt = SyncBatchReceipt {
        source_id,
        source_key: source.source_key,
        cursor: cursor.to_string(),
        delete_policy: source.delete_policy,
        created: 0,
        unchanged: 0,
        replaced: 0,
        deleted: 0,
        items: Vec::with_capacity(upserts.len() + deletes.len()),
    };
    apply_sync_upserts(
        pool,
        version_id,
        upserts,
        vector_on,
        keyword_on,
        &source.basis,
        &mut receipt,
    )
    .await?;
    apply_sync_deletions(pool, deletes, &source.basis, &mut receipt).await?;
    source.basis.record_cursor(pool, cursor).await?;
    Ok(receipt)
}

/// Source identity captured before any item in this batch is written.
struct LoadedSyncSource {
    source_key: String,
    delete_policy: String,
    basis: SyncBasis,
}

/// A source that is not on this version is not found. `updated_at` is the basis
/// rechecked before the cursor moves.
async fn load_sync_source(
    pool: &PgPool,
    version_id: Uuid,
    source_id: Uuid,
) -> Result<LoadedSyncSource, MaintenanceError> {
    let row = sqlx::query(
        "SELECT source_key, delete_policy, updated_at
         FROM knowledge_sync_sources
         WHERE id = $1 AND product_version_id = $2",
    )
    .bind(source_id)
    .bind(version_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| MaintenanceError::not_found("sync source not found"))?;
    Ok(LoadedSyncSource {
        source_key: row.try_get("source_key")?,
        delete_policy: row.try_get("delete_policy")?,
        basis: SyncBasis {
            source_id,
            updated_at: row.try_get("updated_at")?,
        },
    })
}

/// Indexing flags and cursor captured before any item in this batch is written.
struct SyncUpsert<'a> {
    pool: &'a PgPool,
    version_id: Uuid,
    vector_on: bool,
    keyword_on: bool,
    basis: &'a SyncBasis,
    source_id: Uuid,
    cursor: String,
}

/// Text of one external item after trimming. Empty fields are rejected here,
/// before a hash or a database read.
fn sync_upsert_text(item: &SyncUpsertItem) -> Result<(&str, &str, &str), MaintenanceError> {
    let external_id = item.external_id.trim();
    let title = item.title.trim();
    let content = item.content.trim();
    if external_id.is_empty() || title.is_empty() || content.is_empty() {
        return Err(MaintenanceError::validation(
            "sync upsert item requires non-empty external_id, title, and content",
        ));
    }
    Ok((external_id, title, content))
}

/// The snapshot read before embedding must still be the locked row.
/// A concurrent batch is a conflict, not a second passage.
async fn lock_seen_sync_item(
    tx: &mut Transaction<'_, Postgres>,
    basis: &SyncBasis,
    source_id: Uuid,
    external_id: &str,
    seen: &Option<SyncItemSnapshot>,
) -> Result<(), MaintenanceError> {
    basis.lock(tx).await?;
    if sync_item(&mut *tx, source_id, external_id).await? != *seen {
        return Err(MaintenanceError::conflict(
            "sync item changed during the batch; refresh and retry",
        ));
    }
    Ok(())
}

async fn apply_sync_upserts(
    pool: &PgPool,
    version_id: Uuid,
    upserts: &[SyncUpsertItem],
    vector_on: bool,
    keyword_on: bool,
    basis: &SyncBasis,
    receipt: &mut SyncBatchReceipt,
) -> Result<(), MaintenanceError> {
    let upsert = SyncUpsert {
        pool,
        version_id,
        vector_on,
        keyword_on,
        basis,
        source_id: receipt.source_id,
        cursor: receipt.cursor.clone(),
    };
    for item in upserts {
        apply_one_sync_upsert(&upsert, receipt, item).await?;
    }
    Ok(())
}

/// Identical active content only advances the cursor. Anything else writes a
/// new passage and retires the previous document when one exists.
async fn apply_one_sync_upsert(
    upsert: &SyncUpsert<'_>,
    receipt: &mut SyncBatchReceipt,
    item: &SyncUpsertItem,
) -> Result<(), MaintenanceError> {
    let (external_id, title, content) = sync_upsert_text(item)?;
    let content_sha256 = platform::sha256_hex(content.as_bytes());
    let mut conn = upsert.pool.acquire().await?;
    let existing = sync_item(&mut conn, upsert.source_id, external_id).await?;
    drop(conn);
    if let Some((item_id, existing_sha, Some(document_id), status)) = &existing
        && existing_sha == &content_sha256
        && status == "active"
    {
        return record_unchanged_sync_item(
            upsert,
            receipt,
            &existing,
            *item_id,
            *document_id,
            external_id,
        )
        .await;
    }
    write_sync_passage(
        upsert,
        receipt,
        SyncPassage {
            external_id,
            title,
            content,
            content_sha256: &content_sha256,
            seen: &existing,
        },
    )
    .await
}

async fn record_unchanged_sync_item(
    upsert: &SyncUpsert<'_>,
    receipt: &mut SyncBatchReceipt,
    seen: &Option<SyncItemSnapshot>,
    item_id: Uuid,
    document_id: Uuid,
    external_id: &str,
) -> Result<(), MaintenanceError> {
    let mut tx = upsert.pool.begin().await?;
    lock_seen_sync_item(&mut tx, upsert.basis, upsert.source_id, external_id, seen).await?;
    sqlx::query(
        "UPDATE knowledge_sync_items SET last_cursor = $2, updated_at = now() WHERE id = $1",
    )
    .bind(item_id)
    .bind(&upsert.cursor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    receipt.unchanged += 1;
    receipt.items.push(SyncItemOutcome {
        external_id: external_id.to_string(),
        action: "unchanged".into(),
        document_id: Some(document_id),
        previous_document_id: None,
        status: "active".into(),
        visibility_reason: "idempotent_replay_unchanged".into(),
    });
    Ok(())
}

struct SyncPassage<'a> {
    external_id: &'a str,
    title: &'a str,
    content: &'a str,
    content_sha256: &'a str,
    seen: &'a Option<SyncItemSnapshot>,
}

async fn write_sync_passage(
    upsert: &SyncUpsert<'_>,
    receipt: &mut SyncBatchReceipt,
    passage: SyncPassage<'_>,
) -> Result<(), MaintenanceError> {
    let previous_document_id = passage.seen.as_ref().and_then(|item| item.2);
    let doc_id = Uuid::new_v4();
    let chunk_id = Uuid::new_v4();
    let object_ref = platform::object_ref(passage.content_sha256);
    let file_name = format!("sync-{}-{doc_id}.txt", upsert.source_id);
    let chunk = Chunk {
        id: chunk_id,
        document_id: doc_id,
        product_version_id: upsert.version_id,
        chunk_type: "text".into(),
        content: passage.content.to_string(),
        context_header: String::new(),
        start_at: 0,
        end_at: passage.content.chars().count() as i32,
        parent_chunk_id: None,
        generated_questions: vec![],
        source_locator: None,
    };
    let index_text = chunk.index_content(passage.title);
    let vector = if upsert.vector_on {
        index::embed_index(&index_text).map_err(MaintenanceError::internal)?
    } else {
        Vec::new()
    };

    let mut tx = upsert.pool.begin().await?;
    lock_seen_sync_item(
        &mut tx,
        upsert.basis,
        upsert.source_id,
        passage.external_id,
        passage.seen,
    )
    .await?;
    if let Some(old_doc) = previous_document_id {
        sqlx::query(
            "UPDATE knowledge_documents
             SET enable_status = 'disabled', index_ready = false, updated_at = now()
             WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(old_doc)
        .execute(&mut *tx)
        .await?;
    }

    insert_completed_text_document(
        &mut tx,
        CompletedTextDocument {
            document_id: doc_id,
            version_id: upsert.version_id,
            title: passage.title,
            file_name: &file_name,
            content: passage.content,
            content_sha256: passage.content_sha256,
            object_ref: &object_ref,
            chunk_id,
            end_at: chunk.end_at,
            index_text: &index_text,
            vector: &vector,
            indexed: upsert.vector_on || upsert.keyword_on,
            kind: CompletedTextKind::SyncPassage,
        },
    )
    .await?;

    let is_replace = previous_document_id.is_some();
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
    .bind(upsert.source_id)
    .bind(upsert.version_id)
    .bind(passage.external_id)
    .bind(passage.content_sha256)
    .bind(doc_id)
    .bind(visibility_reason)
    .bind(&upsert.cursor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    if is_replace {
        receipt.replaced += 1;
    } else {
        receipt.created += 1;
    }
    receipt.items.push(SyncItemOutcome {
        external_id: passage.external_id.to_string(),
        action: if is_replace { "replaced" } else { "created" }.into(),
        document_id: Some(doc_id),
        previous_document_id,
        status: "active".into(),
        visibility_reason: visibility_reason.into(),
    });
    Ok(())
}

/// How a tracked external id leaves search.
/// `soft_delete` tombstones the document. `retain` leaves it searchable.
/// `disable` drops it from live search. Any other policy only records the
/// item as disabled and does not change the document.
struct SyncDeletion {
    status: &'static str,
    visibility_reason: &'static str,
    document_update: Option<&'static str>,
}

impl SyncDeletion {
    fn for_policy(policy: &str) -> Self {
        match policy {
            "soft_delete" => Self {
                status: "deleted_soft",
                visibility_reason: "source_deleted_soft_deleted",
                document_update: Some(
                    "UPDATE knowledge_documents
                         SET deleted_at = now(), parse_status = 'deleted', enable_status = 'disabled',
                             index_ready = false, updated_at = now()
                         WHERE id = $1",
                ),
            },
            "retain" => Self {
                status: "deleted_retained",
                visibility_reason: "source_deleted_retained_by_policy",
                document_update: None,
            },
            policy => Self {
                status: "deleted_disabled",
                visibility_reason: "source_deleted_disabled_from_live_search",
                document_update: (policy == "disable").then_some(
                    "UPDATE knowledge_documents
                         SET enable_status = 'disabled', index_ready = false, updated_at = now()
                         WHERE id = $1",
                ),
            },
        }
    }
}

async fn apply_sync_deletions(
    pool: &PgPool,
    deletes: &[String],
    basis: &SyncBasis,
    receipt: &mut SyncBatchReceipt,
) -> Result<(), MaintenanceError> {
    for raw_external_id in deletes {
        let external_id = raw_external_id.trim();
        if external_id.is_empty() {
            continue;
        }
        apply_one_sync_deletion(pool, basis, receipt, external_id).await?;
    }
    Ok(())
}

/// A missing external id is recorded and its lock is released without a write.
/// A tracked id always advances the cursor, then applies the source policy.
async fn apply_one_sync_deletion(
    pool: &PgPool,
    basis: &SyncBasis,
    receipt: &mut SyncBatchReceipt,
    external_id: &str,
) -> Result<(), MaintenanceError> {
    let mut tx = pool.begin().await?;
    basis.lock(&mut tx).await?;
    let existing = sqlx::query(
        "SELECT id, document_id FROM knowledge_sync_items
         WHERE sync_source_id = $1 AND external_id = $2",
    )
    .bind(receipt.source_id)
    .bind(external_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = existing else {
        receipt.items.push(SyncItemOutcome {
            external_id: external_id.to_string(),
            action: "not_found".into(),
            document_id: None,
            previous_document_id: None,
            status: "missing".into(),
            visibility_reason: "external_id_not_tracked".into(),
        });
        return Ok(());
    };
    let item_id: Uuid = row.try_get("id")?;
    let document_id: Option<Uuid> = row.try_get("document_id")?;
    let deletion = SyncDeletion::for_policy(&receipt.delete_policy);
    if let (Some(document_id), Some(update)) = (document_id, deletion.document_update) {
        sqlx::query(update)
            .bind(document_id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "UPDATE knowledge_sync_items
         SET status = $2, visibility_reason = $3, last_cursor = $4, updated_at = now()
         WHERE id = $1",
    )
    .bind(item_id)
    .bind(deletion.status)
    .bind(deletion.visibility_reason)
    .bind(&receipt.cursor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    receipt.deleted += 1;
    receipt.items.push(SyncItemOutcome {
        external_id: external_id.to_string(),
        action: "deleted".into(),
        document_id,
        previous_document_id: None,
        status: deletion.status.into(),
        visibility_reason: deletion.visibility_reason.into(),
    });
    Ok(())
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
        assert_eq!(
            validate_delete_policy("soft_delete").unwrap(),
            "soft_delete"
        );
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
        let scope = VersionScope {
            owner_user_id: owner,
            product_id: pid,
            version_id: vid,
        };
        let faq = create_faq_entry(
            &pool,
            scope,
            "应急响应现场到场SLA多久",
            "北京市内现场到场不超过2小时，远程响应不超过15分钟。",
            &["manual#p1".into()],
        )
        .await
        .unwrap();
        let listed_faqs = list_faq_entries(&pool, scope).await.unwrap();
        assert_eq!(listed_faqs.len(), 1);
        assert_eq!(listed_faqs[0].id, faq.id);
        let faq_hit =
            crate::search::assembly_pg(&pool, &mk_search("应急响应现场到场SLA多久"), owner)
                .await
                .unwrap();
        assert_eq!(faq_hit.hits.len(), 1);
        assert_eq!(faq_hit.hits[0].chunk_type, "faq");
        // FAQ is a retrieval clue, not a direct tender primary evidence replacement.
        assert!(!faq_hit.hits[0].evidence.as_ref().unwrap().usable);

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

        sqlx::query("ALTER TABLE knowledge_faq_entries ADD CONSTRAINT test_atomic_faq CHECK (answer <> 'AtomicFailureFAQ883')")
            .execute(&pool).await.unwrap();
        let failure = update_faq_entry(
            &pool,
            scope,
            faq.id,
            None,
            Some("AtomicFailureFAQ883"),
            None,
            None,
        )
        .await;
        sqlx::query("ALTER TABLE knowledge_faq_entries DROP CONSTRAINT test_atomic_faq")
            .execute(&pool)
            .await
            .unwrap();
        assert!(failure.is_err());
        let after_failure = list_chunk_revisions(&pool, owner, faq.document_id, faq.chunk_id)
            .await
            .unwrap();

        delete_faq_entry(&pool, scope, faq.id).await.unwrap();
        let faq_after_del =
            crate::search::assembly_pg(&pool, &mk_search("UpdatedFAQToken777"), owner)
                .await
                .unwrap();
        assert!(faq_after_del.hits.is_empty());

        // --- Pillar 3: External incremental sync (idempotent replay, replace, delete policies) ---
        let src = register_sync_source(
            &pool,
            scope,
            "confluence-secops",
            "Confluence 安全运维库",
            "disable",
        )
        .await
        .unwrap();
        let listed_sources = list_sync_sources(&pool, scope).await.unwrap();
        assert_eq!(
            serde_json::to_value(listed_sources).unwrap(),
            serde_json::json!([src]),
        );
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
        let src_retain = register_sync_source(&pool, scope, "archive-kb", "保留策略库", "retain")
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

        let soft_source = register_sync_source(
            &pool,
            scope,
            &src_retain.source_key,
            &src_retain.display_name,
            "soft_delete",
        )
        .await
        .unwrap();
        let soft_delete = apply_sync_batch(
            &pool,
            scope,
            soft_source.id,
            "r-3",
            &[],
            &["doc-keep".into()],
        )
        .await
        .unwrap();
        assert_eq!(soft_delete.deleted, 1);
        let item = &soft_delete.items[0];
        assert_eq!(item.status, "deleted_soft");
        assert_eq!(item.visibility_reason, "source_deleted_soft_deleted");
        let state: (String, String, bool, bool) = sqlx::query_as(
            "SELECT parse_status, enable_status, index_ready, deleted_at IS NOT NULL
             FROM knowledge_documents WHERE id = $1",
        )
        .bind(item.document_id.unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(state, ("deleted".into(), "disabled".into(), false, true));

        let valid = SyncUpsertItem {
            external_id: "page-partial-batch".into(),
            title: "Partial batch document".into(),
            content: "Persisted before a later item fails".into(),
        };
        let invalid = SyncUpsertItem {
            external_id: " ".into(),
            ..valid.clone()
        };
        let deletes = [valid.external_id.clone()];
        let failure = apply_sync_batch(
            &pool,
            scope,
            src.id,
            "partial-cursor",
            &[valid.clone(), invalid],
            &deletes,
        )
        .await
        .unwrap_err();
        assert_eq!(failure.code, "VALIDATION");
        let cursors_and_status: (String, String, String) = sqlx::query_as(
            "SELECT item.last_cursor, source.cursor, item.status
             FROM knowledge_sync_items item
             JOIN knowledge_sync_sources source ON source.id = item.sync_source_id
             WHERE source.id = $1 AND item.external_id = $2",
        )
        .bind(src.id)
        .bind(&valid.external_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            cursors_and_status,
            (
                "partial-cursor".into(),
                "cursor-003".into(),
                "active".into()
            )
        );

        let retry = apply_sync_batch(&pool, scope, src.id, "retry-cursor", &[valid], &deletes)
            .await
            .unwrap();
        assert_eq!(
            (
                retry.created,
                retry.unchanged,
                retry.replaced,
                retry.deleted
            ),
            (0, 1, 0, 1)
        );
        assert_eq!(retry.items[0].action, "unchanged");
        assert_eq!(retry.items[1].action, "deleted");
        let cursor: String =
            sqlx::query_scalar("SELECT cursor FROM knowledge_sync_sources WHERE id = $1")
                .bind(src.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(cursor, "retry-cursor");

        let current: Uuid = sqlx::query_scalar(
            "SELECT document_id FROM knowledge_sync_items WHERE sync_source_id=$1 AND external_id='page-100'",
        ).bind(src.id).fetch_one(&pool).await.unwrap();
        let mut blocker = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM knowledge_documents WHERE id=$1 FOR UPDATE")
            .bind(current)
            .execute(&mut *blocker)
            .await
            .unwrap();
        let replace = |cursor: &'static str| {
            let pool = pool.clone();
            let source = src.id;
            tokio::spawn(async move {
                apply_sync_batch(
                    &pool,
                    scope,
                    source,
                    cursor,
                    &[SyncUpsertItem {
                        external_id: "page-100".into(),
                        title: "Concurrent replacement".into(),
                        content: cursor.into(),
                    }],
                    &[],
                )
                .await
            })
        };
        let first = replace("concurrent alpha");
        let second = replace("concurrent beta");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let blocked: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock'
                     AND (query LIKE 'UPDATE knowledge_documents%' OR query LIKE 'SELECT updated_at FROM knowledge_sync_sources%')",
                ).fetch_one(&pool).await.unwrap();
                if blocked >= 2 || blocked == 1 && (first.is_finished() || second.is_finished()) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        blocker.commit().await.unwrap();
        let outcomes = [first.await.unwrap(), second.await.unwrap()];
        assert_eq!(
            outcomes
                .iter()
                .find_map(|outcome| outcome.as_ref().err())
                .map(|error| error.code),
            Some("CONFLICT")
        );
        let visible: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM knowledge_documents WHERE product_version_id=$1
             AND title='Concurrent replacement' AND enable_status='enabled' AND index_ready",
        )
        .bind(vid)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (
                after_failure.current_content.contains("UpdatedFAQToken777"),
                after_failure.revisions.len(),
                outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
                visible
            ),
            (true, 1, 1, 1),
            "FAQ content preserved, committed FAQ revisions, successful concurrent batches, visible replacements"
        );
    }
}
