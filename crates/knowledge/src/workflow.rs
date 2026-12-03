//! Durable document-generation jobs. Domain writes and consumer receipts share
//! one transaction; Redis delivery is an at-least-once notification only.
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

mod lifecycle;
pub(crate) use lifecycle::{capture_document_state, record_document_change};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Work {
    Convert {
        passages: Vec<String>,
        manual: bool,
    },
    Postprocess {
        clone_keep: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        render_source: Option<crate::clone::RenderSource>,
    },
    Summary,
    Datatable,
    Questions {
        chunk_ids: Vec<Uuid>,
        prev_ids: Vec<Option<Uuid>>,
        next_ids: Vec<Option<Uuid>>,
        batch: u32,
    },
    Extract {
        chunk_id: Uuid,
    },
    Image {
        image_key: String,
        image_source_type: String,
    },
    Wiki,
    Reconcile,
}
impl Work {
    pub fn key(&self) -> String {
        match self {
            Self::Convert { .. } => "convert".into(),
            Self::Postprocess { .. } => "postprocess".into(),
            Self::Summary => "summary".into(),
            Self::Datatable => "datatable".into(),
            Self::Questions { batch, .. } => format!("questions:{batch}"),
            Self::Extract { chunk_id } => format!("extract:{chunk_id}"),
            Self::Image { image_key, .. } => format!("image:{image_key}"),
            Self::Wiki => "wiki".into(),
            Self::Reconcile => "reconcile".into(),
        }
    }
    pub fn derived(&self) -> bool {
        matches!(
            self,
            Self::Summary
                | Self::Datatable
                | Self::Questions { .. }
                | Self::Extract { .. }
                | Self::Wiki
        )
    }
}

/// This attempt still owns the document. A deleted, settled, or superseded
/// generation is not live, so jobs neither observe it nor lock it.
macro_rules! live_generation_sql {
    ($head:literal, $tail:literal) => {
        concat!(
            $head,
            "id = $1 AND attempt = $2 AND deleted_at IS NULL ",
            "AND parse_status IN ('pending', 'processing', 'finalizing')",
            $tail
        )
    };
}

pub async fn current(pool: &PgPool, document_id: Uuid, attempt: i32) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(live_generation_sql!(
        "SELECT EXISTS(SELECT 1 FROM knowledge_documents WHERE ",
        ")"
    ))
    .bind(document_id)
    .bind(attempt)
    .fetch_one(pool)
    .await
}

pub(crate) async fn lock_current(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<bool, sqlx::Error> {
    let locked: Option<Uuid> = sqlx::query_scalar(live_generation_sql!(
        "SELECT id FROM knowledge_documents WHERE ",
        " FOR UPDATE"
    ))
    .bind(document_id)
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(locked.is_some())
}

pub(crate) async fn put_tx(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    version_id: Uuid,
    attempt: i32,
    work: &Work,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO knowledge_job_outbox(document_id,product_version_id,attempt,job_key,payload,is_derived) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(document_id,attempt,job_key) DO NOTHING")
        .bind(document_id).bind(version_id).bind(attempt).bind(work.key()).bind(serde_json::to_value(work).map_err(|e| sqlx::Error::Protocol(e.to_string()))?).bind(work.derived()).execute(&mut **tx).await?;
    Ok(())
}

pub async fn put(
    pool: &PgPool,
    document_id: Uuid,
    version_id: Uuid,
    attempt: i32,
    work: Work,
) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    if lock_current(&mut tx, document_id, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        put_tx(&mut tx, document_id, version_id, attempt, &work)
            .await
            .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())
}

/// Return false for duplicate deliveries before any provider calls.
pub async fn pending(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    key: &str,
) -> Result<bool, String> {
    if !current(pool, document_id, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM knowledge_job_outbox WHERE document_id=$1 AND attempt=$2 AND job_key=$3 AND state IN ('pending','published')) AND NOT EXISTS(SELECT 1 FROM knowledge_job_receipts WHERE document_id=$1 AND attempt=$2 AND job_key=$3)")
        .bind(document_id).bind(attempt).bind(key).fetch_one(pool).await.map_err(|e|e.to_string())
}

/// Record one job receipt, then settle the generation that receipt finishes.
/// A duplicate receipt changes nothing. The last image receipt closes the
/// multimodal span and queues postprocess.
pub(crate) async fn complete_tx(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
    key: &str,
) -> Result<bool, sqlx::Error> {
    let before = capture_document_state(tx, document_id).await?;
    if !insert_job_receipt(tx, document_id, attempt, key).await? {
        return Ok(false);
    }
    mark_outbox_complete(tx, document_id, attempt, key).await?;
    if key.starts_with("image:") {
        settle_finished_image_lane(tx, document_id, attempt).await?;
    }
    // Derive the counter from durable obligations, never blind DECR on delivery.
    recount_derived_obligations(tx, document_id, attempt).await?;
    publish_idle_finalizing_document(tx, document_id, attempt).await?;
    record_document_change(tx, document_id, before).await?;
    Ok(true)
}

async fn insert_job_receipt(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
    key: &str,
) -> Result<bool, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO knowledge_job_receipts (document_id, attempt, job_key)
         VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(document_id)
    .bind(attempt)
    .bind(key)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1;
    Ok(inserted)
}

async fn mark_outbox_complete(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE knowledge_job_outbox
            SET state = 'complete', last_error = NULL
          WHERE document_id = $1 AND attempt = $2 AND job_key = $3",
    )
    .bind(document_id)
    .bind(attempt)
    .bind(key)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The last unfinished image job closes multimodal and queues postprocess.
async fn settle_finished_image_lane(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE knowledge_document_processing_spans
            SET status = 'done',
                finished_at = now(),
                duration_ms = (EXTRACT(EPOCH FROM (now() - COALESCE(started_at, now()))) * 1000)::bigint
          WHERE document_id = $1
            AND attempt = $2
            AND name = 'multimodal'
            AND NOT EXISTS (
                SELECT 1 FROM knowledge_job_outbox
                 WHERE document_id = $1
                   AND attempt = $2
                   AND payload->>'kind' = 'image'
                   AND state <> 'complete'
            )",
    )
    .bind(document_id)
    .bind(attempt)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO knowledge_job_outbox (
             document_id, product_version_id, attempt, job_key, payload
         )
         SELECT id, product_version_id, attempt, 'postprocess',
                '{\"kind\":\"postprocess\",\"clone_keep\":false}'::jsonb
           FROM knowledge_documents
          WHERE id = $1
            AND attempt = $2
            AND NOT EXISTS (
                SELECT 1 FROM knowledge_job_outbox
                 WHERE document_id = $1
                   AND attempt = $2
                   AND payload->>'kind' = 'image'
                   AND state <> 'complete'
            )
         ON CONFLICT DO NOTHING",
    )
    .bind(document_id)
    .bind(attempt)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn recount_derived_obligations(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE knowledge_documents
            SET pending_subtasks_count = (
                    SELECT count(*)
                      FROM knowledge_job_outbox
                     WHERE document_id = $1
                       AND attempt = $2
                       AND is_derived
                       AND state <> 'complete'
                ),
                updated_at = now()
          WHERE id = $1 AND attempt = $2",
    )
    .bind(document_id)
    .bind(attempt)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn publish_idle_finalizing_document(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE knowledge_documents
            SET parse_status = 'completed',
                active_generation = $2,
                index_ready = true,
                enable_status = 'enabled',
                updated_at = now()
          WHERE id = $1
            AND attempt = $2
            AND parse_status = 'finalizing'
            AND pending_subtasks_count = 0
            AND summary_status NOT IN ('pending', 'processing', 'failed')
            AND COALESCE(error_message, '') = ''",
    )
    .bind(document_id)
    .bind(attempt)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn begin_postprocess(
    pool: &PgPool,
    document_id: Uuid,
    version_id: Uuid,
    attempt: i32,
    work: &[Work],
) -> Result<bool, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let before = capture_document_state(&mut tx, document_id)
        .await
        .map_err(|e| e.to_string())?;
    if !locked_processing_generation(&mut tx, document_id, attempt).await? {
        return Ok(false);
    }
    if !crate::clone::materialize_rendering(&mut tx, document_id, attempt).await? {
        reopen_attempt_without_rendering(&mut tx, document_id, attempt).await?;
        record_document_change(&mut tx, document_id, before)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(false);
    }
    for item in work {
        put_tx(&mut tx, document_id, version_id, attempt, item)
            .await
            .map_err(|e| e.to_string())?;
    }
    mark_document_finalizing(&mut tx, document_id, attempt, work).await?;
    complete_tx(&mut tx, document_id, attempt, "postprocess")
        .await
        .map_err(|e| e.to_string())?;
    record_document_change(&mut tx, document_id, before)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(true)
}

/// False when this attempt is not the locked live generation, or it is no longer
/// processing. The row lock stays inside the caller's transaction.
async fn locked_processing_generation(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<bool, String> {
    if !lock_current(tx, document_id, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    let status: crate::ParseStatus =
        sqlx::query_scalar("SELECT parse_status FROM knowledge_documents WHERE id=$1")
            .bind(document_id)
            .fetch_one(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
    Ok(status == crate::ParseStatus::Processing)
}

/// Missing legacy blobs cannot be paired with this copied index. A fresh
/// attempt reuses the target's registered original and durable Convert job.
async fn reopen_attempt_without_rendering(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE knowledge_documents
            SET attempt = attempt + 1,
                parse_status = 'pending',
                enable_status = 'disabled',
                index_ready = false,
                summary_status = 'none',
                pending_subtasks_count = 0,
                error_message = '',
                updated_at = now()
          WHERE id = $1 AND attempt = $2",
    )
    .bind(document_id)
    .bind(attempt)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Derived jobs are the pending count. Summary stays `none` unless that job was planned.
async fn mark_document_finalizing(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
    work: &[Work],
) -> Result<(), String> {
    let derived = work.iter().filter(|item| item.derived()).count() as i32;
    let summary = work.iter().any(|item| matches!(item, Work::Summary));
    sqlx::query(
        "UPDATE knowledge_documents
            SET parse_status = 'finalizing',
                pending_subtasks_count = $3,
                summary_status = CASE WHEN $4 THEN 'pending' ELSE 'none' END,
                updated_at = now()
          WHERE id = $1 AND attempt = $2",
    )
    .bind(document_id)
    .bind(attempt)
    .bind(derived)
    .bind(summary)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Selectors for one generated-chunk commit. Empty `parent_ids` matches every
/// parent; `image_key` is set only for a single image lane.
#[derive(Clone, Copy)]
pub struct ChunkCommit<'a> {
    pub attempt: i32,
    pub key: &'a str,
    pub types: &'a [&'a str],
    pub image_key: Option<&'a str>,
    pub parent_ids: &'a [Uuid],
    pub complete: bool,
}

struct ChunkCommitRows {
    chunks: Vec<crate::Chunk>,
    embeddings: Vec<crate::ChunkEmbedding>,
    images: Vec<crate::catalog::chunks::PreparedImage>,
}

fn chunk_in_commit(chunk: &crate::Chunk, document_id: Uuid, commit: ChunkCommit<'_>) -> bool {
    chunk.document_id == document_id
        && commit.types.contains(&chunk.chunk_type.as_str())
        && commit
            .image_key
            .is_none_or(|key| chunk.context_header == key)
        && (commit.parent_ids.is_empty()
            || chunk
                .parent_chunk_id
                .is_some_and(|parent| commit.parent_ids.contains(&parent)))
}

/// Rows for this commit. Image bytes are read before a transaction is opened.
async fn chunk_commit_rows(
    job: &crate::DocJob,
    commit: ChunkCommit<'_>,
) -> Result<ChunkCommitRows, String> {
    let document_id = job.document.id;
    let chunks: Vec<_> = job
        .chunks
        .values()
        .filter(|chunk| chunk_in_commit(chunk, document_id, commit))
        .cloned()
        .collect();
    let ids: std::collections::HashSet<_> = chunks.iter().map(|chunk| chunk.id).collect();
    let embeddings: Vec<_> = job
        .embeddings
        .values()
        .filter(|embedding| ids.contains(&embedding.chunk_id))
        .cloned()
        .collect();
    let images = crate::catalog::chunks::prepare_image_artifacts(
        &chunks,
        crate::catalog::chunks::ArtifactMode::Strict,
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(ChunkCommitRows {
        chunks,
        embeddings,
        images,
    })
}

/// `false` writes nothing: the generation is stale, or this receipt exists.
async fn generation_accepts_chunks(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    commit: ChunkCommit<'_>,
) -> Result<bool, String> {
    if !lock_current(tx, document_id, commit.attempt)
        .await
        .map_err(|error| error.to_string())?
    {
        return Ok(false);
    }
    let receipt_exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM knowledge_job_receipts WHERE document_id=$1 AND attempt=$2 AND job_key=$3)",
    )
    .bind(document_id)
    .bind(commit.attempt)
    .bind(commit.key)
    .fetch_one(&mut **tx)
    .await
    .map_err(|error| error.to_string())?;
    Ok(!receipt_exists)
}

async fn replace_generated_chunks(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    commit: ChunkCommit<'_>,
    rows: &ChunkCommitRows,
) -> Result<(), String> {
    sqlx::query(
        "DELETE FROM knowledge_chunks WHERE document_id=$1 AND generation=$2 AND chunk_type=ANY($3) AND ($4::text IS NULL OR context_header=$4) AND (cardinality($5::uuid[])=0 OR parent_chunk_id=ANY($5))",
    )
    .bind(document_id)
    .bind(commit.attempt)
    .bind(commit.types)
    .bind(commit.image_key)
    .bind(commit.parent_ids)
    .execute(&mut **tx)
    .await
    .map_err(|error| error.to_string())?;
    crate::catalog::chunks::append_document_chunks_tx(
        tx,
        &rows.chunks,
        &rows.embeddings,
        &rows.images,
    )
    .await
    .map_err(|error| error.to_string())
}

async fn write_summary_fields(
    tx: &mut Transaction<'_, Postgres>,
    job: &crate::DocJob,
    commit: ChunkCommit<'_>,
) -> Result<(), String> {
    if commit.key != "summary" {
        return Ok(());
    }
    let status = match job.document.summary_status {
        crate::SummaryStatus::Completed => "completed",
        crate::SummaryStatus::Failed => "failed",
        _ => return Err("summary did not reach a terminal state".into()),
    };
    sqlx::query(
        "UPDATE knowledge_documents SET description=$3,summary_status=$4 WHERE id=$1 AND attempt=$2",
    )
    .bind(job.document.id)
    .bind(commit.attempt)
    .bind(&job.document.description)
    .bind(status)
    .execute(&mut **tx)
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

async fn write_parent_questions(
    tx: &mut Transaction<'_, Postgres>,
    job: &crate::DocJob,
    commit: ChunkCommit<'_>,
) -> Result<(), String> {
    for parent in commit.parent_ids {
        let Some(chunk) = job.chunks.get(parent) else {
            continue;
        };
        sqlx::query(
            "UPDATE knowledge_chunks SET generated_questions=$3 WHERE id=$1 AND generation=$2",
        )
        .bind(parent)
        .bind(commit.attempt)
        .bind(serde_json::json!(chunk.generated_questions))
        .execute(&mut **tx)
        .await
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// A failed summary stays finalizing through the receipt, then closes the document.
async fn mark_failed_summary(
    tx: &mut Transaction<'_, Postgres>,
    job: &crate::DocJob,
    commit: ChunkCommit<'_>,
) -> Result<(), String> {
    if commit.key != "summary" || job.document.summary_status != crate::SummaryStatus::Failed {
        return Ok(());
    }
    sqlx::query(
        "UPDATE knowledge_documents SET parse_status='failed',error_message='summary generation failed; retry required' WHERE id=$1 AND attempt=$2",
    )
    .bind(job.document.id)
    .bind(commit.attempt)
    .execute(&mut **tx)
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// A single commit boundary for generated chunks, metadata and the receipt.
/// Work is computed in memory first; a stale generation performs zero writes.
pub async fn commit_chunks(
    pool: &PgPool,
    job: &crate::DocJob,
    commit: ChunkCommit<'_>,
) -> Result<bool, String> {
    let rows = chunk_commit_rows(job, commit).await?;
    let document_id = job.document.id;
    let mut tx = pool.begin().await.map_err(|error| error.to_string())?;
    let before = capture_document_state(&mut tx, document_id)
        .await
        .map_err(|error| error.to_string())?;
    if !generation_accepts_chunks(&mut tx, document_id, commit).await? {
        return Ok(false);
    }
    replace_generated_chunks(&mut tx, document_id, commit, &rows).await?;
    write_summary_fields(&mut tx, job, commit).await?;
    write_parent_questions(&mut tx, job, commit).await?;
    if commit.complete {
        complete_tx(&mut tx, document_id, commit.attempt, commit.key)
            .await
            .map_err(|error| error.to_string())?;
    }
    mark_failed_summary(&mut tx, job, commit).await?;
    record_document_change(&mut tx, document_id, before)
        .await
        .map_err(|error| error.to_string())?;
    tx.commit().await.map_err(|error| error.to_string())?;
    Ok(true)
}

pub async fn complete(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    key: &str,
) -> Result<bool, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    if !lock_current(&mut tx, document_id, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    let changed = complete_tx(&mut tx, document_id, attempt, key)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(changed)
}

/// At-least-once publication. Published messages are periodically offered again
/// until their consumer commits a receipt, including after Redis data loss.
pub async fn dispatch(pool: &PgPool) -> Result<(), String> {
    // Recovery is independent of optional housekeeping and creates a fresh
    // generation barrier. A timed-out worker cannot later publish into it.
    recover_stale_converts(pool).await?;
    let max_deliveries = outbox_max_deliveries();
    for job in due_outbox_jobs(pool).await? {
        deliver_outbox_job(pool, job, max_deliveries).await?;
    }
    Ok(())
}

fn outbox_max_deliveries() -> i32 {
    std::env::var("KNOWLEDGEBRAIN_OUTBOX_MAX_DELIVERIES")
        .ok()
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|count| *count > 0)
        .unwrap_or(20)
}

async fn recover_stale_converts(pool: &PgPool) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    for id in stale_convert_ids(&mut tx).await? {
        reopen_stale_convert(&mut tx, id).await?;
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

/// Processing converts whose outbox row is still due, but whose document has
/// not moved within the housekeeping window. Locked in id order.
async fn stale_convert_ids(tx: &mut Transaction<'_, Postgres>) -> Result<Vec<Uuid>, String> {
    sqlx::query_scalar(
        "SELECT d.id FROM knowledge_documents d
          WHERE d.parse_status = 'processing'
            AND d.deleted_at IS NULL
            AND d.updated_at < now() - make_interval(secs => $1::double precision)
            AND EXISTS (
                SELECT 1 FROM knowledge_job_outbox o
                 WHERE o.document_id = d.id
                   AND o.attempt = d.attempt
                   AND o.job_key = 'convert'
                   AND o.state IN ('pending', 'published')
            )
          ORDER BY d.id
          FOR UPDATE",
    )
    .bind(platform::HOUSEKEEP_STALE_SECS)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())
}

/// The timed-out worker must not publish into this generation. The next
/// attempt starts pending, disabled, and not index-ready.
async fn reopen_stale_convert(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
) -> Result<(), String> {
    let before = capture_document_state(&mut *tx, document_id)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE knowledge_documents
            SET attempt = attempt + 1,
                parse_status = 'pending',
                enable_status = 'disabled',
                index_ready = false,
                pending_subtasks_count = 0,
                summary_status = 'none',
                error_message = '',
                updated_at = now()
          WHERE id = $1",
    )
    .bind(document_id)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    record_document_change(&mut *tx, document_id, before)
        .await
        .map_err(|e| e.to_string())
}

struct DueOutboxJob {
    document_id: Uuid,
    product_version_id: Uuid,
    attempt: i32,
    job_key: String,
    payload: serde_json::Value,
    deliveries: i32,
    revision: i64,
}

type DueOutboxRow = (Uuid, Uuid, i32, String, serde_json::Value, i32, i64);

/// Due outbox rows, oldest first, at most 100. Reconcile is always eligible.
/// Any other key must be the document's current attempt: still pending,
/// processing, or finalizing, or a failed convert that still owes a retry.
/// A deleted document is not eligible.
const DUE_OUTBOX_JOBS_SQL: &str = "\
SELECT document_id, product_version_id, attempt, job_key, payload, deliveries, revision
  FROM knowledge_job_outbox o
 WHERE state IN ('pending', 'published')
   AND next_delivery_at <= now()
   AND (
        job_key = 'reconcile'
        OR EXISTS (
            SELECT 1
              FROM knowledge_documents d
             WHERE d.id = o.document_id
               AND d.attempt = o.attempt
               AND d.deleted_at IS NULL
               AND (
                    d.parse_status IN ('pending', 'processing', 'finalizing')
                    OR (d.parse_status = 'failed' AND o.job_key = 'convert')
               )
        )
   )
 ORDER BY next_delivery_at
 LIMIT 100";

async fn due_outbox_jobs(pool: &PgPool) -> Result<Vec<DueOutboxJob>, String> {
    let rows: Vec<DueOutboxRow> = sqlx::query_as(DUE_OUTBOX_JOBS_SQL)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(due_outbox_job).collect())
}

fn due_outbox_job(
    (document_id, product_version_id, attempt, job_key, payload, deliveries, revision): DueOutboxRow,
) -> DueOutboxJob {
    DueOutboxJob {
        document_id,
        product_version_id,
        attempt,
        job_key,
        payload,
        deliveries,
        revision,
    }
}

/// `Settled` already wrote the outbox row. `Queued` still needs a delivery attempt.
enum OutboxDelivery {
    Settled,
    Queued(Result<Option<String>, String>),
}

async fn deliver_outbox_job(
    pool: &PgPool,
    job: DueOutboxJob,
    max_deliveries: i32,
) -> Result<(), String> {
    let work: Work = serde_json::from_value(job.payload.clone()).map_err(|e| e.to_string())?;
    if !matches!(work, Work::Reconcile) && job.deliveries >= max_deliveries {
        fail_job(
            pool,
            job.document_id,
            job.attempt,
            &job.job_key,
            "outbox delivery retries exhausted; retry the document generation",
        )
        .await?;
        return Ok(());
    }
    let delivery = match work {
        Work::Convert { passages, manual } => OutboxDelivery::Queued(if manual {
            platform::enqueue_manual_process(job.document_id, job.product_version_id, job.attempt)
                .await
        } else {
            platform::enqueue_document_process_with(
                job.document_id,
                job.product_version_id,
                job.attempt,
                passages,
            )
            .await
        }),
        Work::Postprocess { clone_keep, .. } => OutboxDelivery::Queued(
            platform::enqueue_post_process(
                job.document_id,
                job.product_version_id,
                clone_keep,
                job.attempt,
            )
            .await,
        ),
        Work::Summary => {
            OutboxDelivery::Queued(platform::enqueue_summary(job.document_id, job.attempt).await)
        }
        Work::Datatable => {
            OutboxDelivery::Queued(platform::enqueue_datatable(job.document_id, job.attempt).await)
        }
        Work::Questions {
            chunk_ids,
            prev_ids,
            next_ids,
            batch,
        } => OutboxDelivery::Queued(
            platform::enqueue_question_neighbors(
                job.document_id,
                chunk_ids,
                prev_ids,
                next_ids,
                job.attempt,
                batch,
            )
            .await,
        ),
        Work::Extract { chunk_id } => OutboxDelivery::Queued(
            platform::enqueue_extract(chunk_id, job.document_id, job.attempt).await,
        ),
        Work::Image {
            image_key,
            image_source_type,
        } => OutboxDelivery::Queued(
            platform::enqueue_image_multimodal(
                job.document_id,
                &image_key,
                &image_source_type,
                true,
                true,
                job.attempt,
            )
            .await,
        ),
        Work::Wiki => OutboxDelivery::Queued(
            platform::enqueue_wiki_ingest(
                job.product_version_id,
                job.document_id,
                crate::wiki::OP_INGEST,
                job.attempt,
            )
            .await,
        ),
        Work::Reconcile => publish_reconcile(pool, &job, max_deliveries).await?,
    };
    let OutboxDelivery::Queued(result) = delivery else {
        return Ok(());
    };
    record_queue_attempt(pool, &job, result).await
}

async fn publish_reconcile(
    pool: &PgPool,
    job: &DueOutboxJob,
    max_deliveries: i32,
) -> Result<OutboxDelivery, String> {
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM knowledge_product_versions WHERE id=$1 AND deleted_at IS NULL AND status='active')",
    )
    .bind(job.product_version_id)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if !live {
        mark_reconcile_outbox(
            pool,
            job,
            "UPDATE knowledge_job_outbox SET state='complete' WHERE document_id=$1 AND attempt=$2 AND job_key=$3 AND revision=$4",
        )
        .await?;
        return Ok(OutboxDelivery::Settled);
    }
    use crate::knowledge_index_v2::SemanticIndexPreparationV2 as Preparation;
    match crate::knowledge_index_v2::prepare_semantic_index_intent_v2(pool, job.product_version_id)
        .await
        .map_err(|e| e.to_string())?
    {
        Preparation::Enqueue(intent) => {
            if job.deliveries >= max_deliveries {
                mark_reconcile_outbox(
                    pool,
                    job,
                    "UPDATE knowledge_job_outbox SET state='failed',last_error='semantic delivery retries exhausted' WHERE document_id=$1 AND attempt=$2 AND job_key=$3 AND revision=$4",
                )
                .await?;
                return Ok(OutboxDelivery::Settled);
            }
            Ok(OutboxDelivery::Queued(
                platform::enqueue_semantic_index_v2(intent.id, intent.target_revision).await,
            ))
        }
        Preparation::PendingDerived => {
            mark_reconcile_outbox(
                pool,
                job,
                "UPDATE knowledge_job_outbox SET last_error='waiting for derived work',next_delivery_at=now()+interval '1 minute' WHERE document_id=$1 AND attempt=$2 AND job_key=$3 AND revision=$4 AND state IN ('pending','published')",
            )
            .await?;
            Ok(OutboxDelivery::Settled)
        }
        Preparation::Ready(_) | Preparation::Unbound | Preparation::Superseded(_) => {
            mark_reconcile_outbox(
                pool,
                job,
                "UPDATE knowledge_job_outbox SET state='complete' WHERE document_id=$1 AND attempt=$2 AND job_key=$3 AND revision=$4",
            )
            .await?;
            Ok(OutboxDelivery::Settled)
        }
        Preparation::Terminal(_) => {
            mark_reconcile_outbox(
                pool,
                job,
                "UPDATE knowledge_job_outbox SET state='failed',last_error='semantic index needs attention' WHERE document_id=$1 AND attempt=$2 AND job_key=$3 AND revision=$4",
            )
            .await?;
            Ok(OutboxDelivery::Settled)
        }
    }
}

async fn mark_reconcile_outbox(
    pool: &PgPool,
    job: &DueOutboxJob,
    sql: &'static str,
) -> Result<(), String> {
    sqlx::query(sql)
        .bind(job.document_id)
        .bind(job.attempt)
        .bind(&job.job_key)
        .bind(job.revision)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn record_queue_attempt(
    pool: &PgPool,
    job: &DueOutboxJob,
    result: Result<Option<String>, String>,
) -> Result<(), String> {
    let error = match result {
        Ok(Some(_)) => None,
        Ok(None) => Some("queue unavailable".to_owned()),
        Err(error) => Some(error),
    };
    sqlx::query("UPDATE knowledge_job_outbox SET state=$6, deliveries=deliveries+1,last_error=$4,next_delivery_at=now()+CASE WHEN $4::text IS NULL THEN interval '15 minutes' ELSE interval '1 minute' END WHERE document_id=$1 AND attempt=$2 AND job_key=$3 AND revision=$5 AND state IN ('pending','published')")
        .bind(job.document_id)
        .bind(job.attempt)
        .bind(&job.job_key)
        .bind(&error)
        .bind(job.revision)
        .bind(if error.is_none() {
            crate::OutboxState::Published
        } else {
            crate::OutboxState::Pending
        })
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn commit_graph(
    pool: &PgPool,
    job: &crate::DocJob,
    attempt: i32,
    key: &str,
) -> Result<bool, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let did = job.document.id;
    if !lock_current(&mut tx, did, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    if !complete_tx(&mut tx, did, attempt, key)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    crate::graph::sql::persist_graph_maps_tx(&mut tx, &job.graph, &job.relations, did)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(true)
}

/// What this generation replaces before the new index rows are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedIndex {
    /// Delete non-wiki chunks, then write the given chunks and embeddings.
    Chunks,
    /// Keep the chunks. Delete embeddings and write only the given vectors.
    Embeddings,
}

/// A generation that is no longer current writes nothing and returns false.
pub async fn stage_index(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    chunks: &[crate::Chunk],
    embeddings: &[crate::ChunkEmbedding],
    stage: StagedIndex,
) -> Result<bool, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    if !lock_current(&mut tx, document_id, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    let staged_chunks = match stage {
        StagedIndex::Chunks => {
            delete_replaced_chunks(&mut tx, document_id, attempt).await?;
            chunks
        }
        StagedIndex::Embeddings => {
            delete_replaced_embeddings(&mut tx, document_id, attempt).await?;
            &[]
        }
    };
    crate::catalog::chunks::append_document_chunks_tx(&mut tx, staged_chunks, embeddings, &[])
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(true)
}

/// This attempt's chunks leave before the replacement is written. Wiki pages stay.
async fn delete_replaced_chunks(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    sqlx::query(
        "DELETE FROM knowledge_chunks WHERE document_id=$1 AND generation=$2 AND chunk_type<>'wiki_page'",
    )
    .bind(document_id)
    .bind(attempt)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// This attempt's embeddings leave. The chunks themselves stay for the new vectors.
async fn delete_replaced_embeddings(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    sqlx::query(
        "DELETE FROM knowledge_chunk_embeddings WHERE chunk_id IN (SELECT id FROM knowledge_chunks WHERE document_id=$1 AND generation=$2)",
    )
    .bind(document_id)
    .bind(attempt)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Capture the document, run one status statement, record that change, and commit.
/// A failed statement rolls the record back with the statement.
async fn commit_recorded_document_status<T>(
    pool: &PgPool,
    document_id: Uuid,
    update: impl AsyncFnOnce(&mut Transaction<'_, Postgres>) -> Result<T, String>,
) -> Result<T, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let before = capture_document_state(&mut tx, document_id)
        .await
        .map_err(|e| e.to_string())?;
    let result = update(&mut tx).await?;
    record_document_change(&mut tx, document_id, before)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(result)
}

pub async fn update_status(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    status: crate::ParseStatus,
    error: &str,
) -> Result<(), String> {
    commit_recorded_document_status(pool, document_id, async move |tx| {
        sqlx::query("UPDATE knowledge_documents SET parse_status=$3,error_message=$4,updated_at=now() WHERE id=$1 AND attempt=$2 AND deleted_at IS NULL AND parse_status IN ('pending','processing','finalizing','failed')")
            .bind(document_id)
            .bind(attempt)
            .bind(status)
            .bind(error)
            .execute(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
}

pub async fn publish_empty(pool: &PgPool, document_id: Uuid, attempt: i32) -> Result<(), String> {
    commit_recorded_document_status(pool, document_id, async move |tx| {
        sqlx::query("UPDATE knowledge_documents SET parse_status='completed',active_generation=$2,index_ready=true,enable_status='enabled',updated_at=now() WHERE id=$1 AND attempt=$2 AND parse_status='processing' AND deleted_at IS NULL")
            .bind(document_id)
            .bind(attempt)
            .execute(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
}

/// A published generation stays until a newer one replaces it.
/// The current attempt is removed only after the document is deleting or deleted.
fn generation_may_be_purged(
    generation: i32,
    current_attempt: i32,
    active_generation: i32,
    status: crate::ParseStatus,
) -> bool {
    let stale_unpublished = generation < current_attempt && generation != active_generation;
    let current_tombstone = generation == current_attempt
        && matches!(
            status,
            crate::ParseStatus::Deleting | crate::ParseStatus::Deleted
        );
    stale_unpublished || current_tombstone
}

/// Old document-wide delete envelopes can never purge a live generation.
pub async fn delete_generation(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let row: Option<(i32, i32, crate::ParseStatus)> = sqlx::query_as(
        "SELECT attempt,active_generation,parse_status FROM knowledge_documents WHERE id=$1 FOR UPDATE",
    )
    .bind(document_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if let Some((current_attempt, active_generation, status)) = row
        && generation_may_be_purged(attempt, current_attempt, active_generation, status)
    {
        sqlx::query(
            "DELETE FROM knowledge_chunks WHERE document_id=$1 AND generation=$2 AND chunk_type<>'wiki_page'",
        )
        .bind(document_id)
        .bind(attempt)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())
}

/// A live generation can still fail. A missing, deleted, or already settled row is left alone.
async fn locked_failing_document(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
) -> Result<bool, String> {
    let current: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM knowledge_documents
          WHERE id=$1 AND attempt=$2 AND deleted_at IS NULL
            AND parse_status IN ('pending','processing','finalizing','failed')
          FOR UPDATE",
    )
    .bind(document_id)
    .bind(attempt)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(current.is_some())
}

/// Pending or published work for this key becomes failed.
/// Zero rows means the document status stays as it was.
async fn fail_matching_outbox(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
    key: &str,
    error: &str,
) -> Result<u64, String> {
    let changed = sqlx::query(
        "UPDATE knowledge_job_outbox
            SET state='failed', last_error=$4
          WHERE document_id=$1 AND attempt=$2 AND job_key=$3
            AND state IN ('pending','published')",
    )
    .bind(document_id)
    .bind(attempt)
    .bind(key)
    .bind(error)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    Ok(changed)
}

/// Failed parse, a still-open summary, and an index that is no longer ready.
async fn mark_document_failed(
    tx: &mut Transaction<'_, Postgres>,
    document_id: Uuid,
    attempt: i32,
    error: &str,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE knowledge_documents
            SET parse_status='failed',
                error_message=$3,
                summary_status=CASE
                    WHEN summary_status IN ('pending','processing') THEN 'failed'
                    ELSE summary_status
                END,
                index_ready=false,
                updated_at=now()
          WHERE id=$1 AND attempt=$2",
    )
    .bind(document_id)
    .bind(attempt)
    .bind(error)
    .execute(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn fail_job(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    key: &str,
    error: &str,
) -> Result<(), String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let before = capture_document_state(&mut tx, document_id)
        .await
        .map_err(|e| e.to_string())?;
    if !locked_failing_document(&mut tx, document_id, attempt).await? {
        return Ok(());
    }
    if fail_matching_outbox(&mut tx, document_id, attempt, key, error).await? > 0 {
        mark_document_failed(&mut tx, document_id, attempt, error).await?;
    }
    record_document_change(&mut tx, document_id, before)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())
}

/// Retry creates a new generation and fresh durable conversion obligation. Old
/// receipts, queue envelopes and staging chunks cannot mutate this generation.
pub async fn retry_document(pool: &PgPool, document_id: Uuid) -> Result<i32, String> {
    crate::bump_document_attempt(pool, document_id)
        .await
        .map_err(|e| e.to_string())
}
