//! Production knowledge jobs. Callers pass PgPool; jobs load SQL into DocJob/WikiJob.

use crate::workflow::{self, ChunkCommit, Work};
use sqlx::PgPool;
use uuid::Uuid;

pub async fn maybe_start_postprocess(
    pool: &PgPool,
    document_id: Uuid,
    version_id: Uuid,
    attempt: i32,
) {
    let rows = crate::list_spans_attempt(pool, document_id, attempt)
        .await
        .unwrap_or_default();
    let spans: Vec<_> = rows.into_iter().map(|r| r.into_span()).collect();
    if !crate::obs::can_start_stage_or_legacy(crate::obs::SPAN_POSTPROCESS, &spans) {
        return;
    }
    let _ = crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_POSTPROCESS,
        Some(crate::obs::ROOT_NAME),
        None,
    )
    .await;
    if let Err(error) = workflow::put(
        pool,
        document_id,
        version_id,
        attempt,
        Work::Postprocess {
            clone_keep: false,
            render_source: None,
        },
    )
    .await
    {
        tracing::error!(%document_id,%error,"persist postprocess obligation failed");
    }
    let _ = workflow::dispatch(pool).await;
}

pub async fn schedule_semantic_index_v2_if_ready(
    pool: &PgPool,
    product_version_id: Uuid,
) -> Result<(), String> {
    schedule_semantic_index_v2_if_ready_with(pool, product_version_id, |target_id, revision| {
        platform::enqueue_semantic_index_v2(target_id, revision)
    })
    .await
}

pub async fn schedule_semantic_index_v2_if_ready_with<F, Fut>(
    pool: &PgPool,
    product_version_id: Uuid,
    enqueue: F,
) -> Result<(), String>
where
    F: FnOnce(Uuid, i64) -> Fut,
    Fut: std::future::Future<Output = Result<Option<String>, String>>,
{
    use crate::knowledge_index_v2::SemanticIndexPreparationV2;
    match crate::knowledge_index_v2::prepare_semantic_index_intent_v2(pool, product_version_id)
        .await
        .map_err(|error| error.to_string())?
    {
        SemanticIndexPreparationV2::Enqueue(intent) => {
            match enqueue(intent.id, intent.target_revision).await {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err("semantic index v2 queue unavailable".into()),
                Err(error) => Err(error),
            }
        }
        SemanticIndexPreparationV2::Unbound
        | SemanticIndexPreparationV2::PendingDerived
        | SemanticIndexPreparationV2::Ready(_)
        | SemanticIndexPreparationV2::Terminal(_)
        | SemanticIndexPreparationV2::Superseded(_) => Ok(()),
    }
}

#[tracing::instrument(
    name = "parse.postprocess",
    skip_all,
    fields(document_id = %document_id, clone_keep)
)]

pub async fn run_post_process(
    pool: &PgPool,
    document_id: Uuid,
    product_version_id: Uuid,
    clone_keep: bool,
    attempt: i32,
) -> Result<(), String> {
    if !workflow::pending(pool, document_id, attempt, "postprocess").await? {
        return Ok(());
    }
    tracing::info!(
        document_id = %document_id,
        clone_keep,
        "parse postprocess start"
    );
    let rows = crate::list_spans_attempt(pool, document_id, attempt)
        .await
        .unwrap_or_default();
    let spans: Vec<_> = rows.into_iter().map(|r| r.into_span()).collect();
    if !crate::obs::can_start_stage_or_legacy(crate::obs::SPAN_POSTPROCESS, &spans) {
        return Err("postprocess waiting for embedding and multimodal".into());
    }
    let _ = crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_POSTPROCESS,
        Some(crate::obs::ROOT_NAME),
        None,
    )
    .await;
    let Some(job) = crate::DocJob::from_pool(pool, document_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if job.document.parse_status.is_aborted() {
        let _ = crate::skip_span(
            pool,
            document_id,
            attempt,
            crate::obs::SPAN_POSTPROCESS,
            "aborted",
        )
        .await;
        return Ok(());
    }
    if job.document.parse_status != crate::ParseStatus::Processing {
        return close_settled_postprocess(
            pool,
            document_id,
            product_version_id,
            attempt,
            job.document.parse_status,
        )
        .await;
    }
    let work = plan_derived_work(&job, clone_keep);
    workflow::begin_postprocess(pool, document_id, product_version_id, attempt, &work).await?;
    finish_postprocess_spans(pool, document_id, attempt).await;
    workflow::dispatch(pool).await?;
    schedule_semantic_index_v2_if_ready(pool, product_version_id).await
}

/// A document that is no longer processing does not plan derived work.
/// Only a completed document still schedules the semantic index.
async fn close_settled_postprocess(
    pool: &PgPool,
    document_id: Uuid,
    product_version_id: Uuid,
    attempt: i32,
    status: crate::ParseStatus,
) -> Result<(), String> {
    finish_postprocess_spans(pool, document_id, attempt).await;
    if status == crate::ParseStatus::Completed {
        schedule_semantic_index_v2_if_ready(pool, product_version_id).await
    } else {
        Ok(())
    }
}

/// Derived jobs for one processing document.
/// A clone that keeps the source index skips summary and questions.
fn plan_derived_work(job: &crate::DocJob, clone_keep: bool) -> Vec<Work> {
    let version = &job.version;
    let mut text_chunks: Vec<_> = job
        .chunks
        .values()
        .filter(|chunk| chunk.chunk_type == "text")
        .collect();
    let source_count = job
        .chunks
        .values()
        .filter(|chunk| is_text_like(&chunk.chunk_type))
        .count();
    let mut work = Vec::new();
    if source_count > 0 && !clone_keep {
        work.push(Work::Summary);
    }
    if is_table_file(&job.document.file_name) {
        work.push(Work::Datatable);
    }
    if !clone_keep
        && version.question_enabled
        && version.needs_embedding()
        && !text_chunks.is_empty()
        && task_enabled(platform::TYPE_QUESTION)
    {
        text_chunks.sort_by_key(|chunk| chunk.start_at);
        work.extend(question_neighbor_batches(&text_chunks));
    }
    if version.graph_enabled && task_enabled(platform::TYPE_CHUNK_EXTRACT) {
        work.extend(
            job.chunks
                .values()
                .filter(|chunk| is_text_like(&chunk.chunk_type))
                .map(|chunk| Work::Extract { chunk_id: chunk.id }),
        );
    }
    if version.wiki_enabled && source_count > 0 {
        work.push(Work::Wiki);
    }
    work
}

fn is_text_like(chunk_type: &str) -> bool {
    matches!(chunk_type, "text" | "image_ocr" | "image_caption")
}

fn question_neighbor_batches(chunks: &[&crate::Chunk]) -> Vec<Work> {
    chunks
        .chunks(20)
        .enumerate()
        .map(|(batch, items)| {
            let base = batch * 20;
            Work::Questions {
                chunk_ids: items.iter().map(|chunk| chunk.id).collect(),
                prev_ids: (0..items.len())
                    .map(|index| (base + index).checked_sub(1).map(|n| chunks[n].id))
                    .collect(),
                next_ids: (0..items.len())
                    .map(|index| chunks.get(base + index + 1).map(|chunk| chunk.id))
                    .collect(),
                batch: batch as u32,
            }
        })
        .collect()
}

async fn finish_postprocess_spans(pool: &PgPool, document_id: Uuid, attempt: i32) {
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_POSTPROCESS,
        crate::obs::STATUS_DONE,
        None,
    )
    .await;
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::ROOT_NAME,
        crate::obs::STATUS_DONE,
        None,
    )
    .await;
}

pub async fn run_image(
    pool: &PgPool,
    document_id: Uuid,
    image_key: &str,
    image_source_type: &str,
    enable_ocr: bool,
    enable_caption: bool,
    attempt: i32,
) -> Result<(), String> {
    let key = format!("image:{image_key}");
    if !workflow::pending(pool, document_id, attempt, &key).await? {
        return Ok(());
    }
    let Some(mut job) = image_job(pool, document_id).await? else {
        return Ok(());
    };
    let outcome = crate::enrichment::process_image_on_job(
        &mut job,
        image_key,
        image_source_type,
        enable_ocr,
        enable_caption,
    );
    workflow::commit_chunks(
        pool,
        &job,
        ChunkCommit {
            attempt,
            key: &key,
            types: &["image_ocr", "image_caption", "image_ocr_partial"],
            image_key: Some(image_key),
            parent_ids: &[],
            complete: outcome.is_ok(),
        },
    )
    .await?;
    outcome?;
    if !image_outbox_open(pool, document_id, attempt).await? {
        finish_multimodal_span(pool, document_id, attempt).await?;
        maybe_start_postprocess(pool, document_id, job.document.product_version_id, attempt).await;
    }
    Ok(())
}

/// In-memory job for one image. A document with no workspace is skipped.
/// The embedding model is frozen before OCR. Pending becomes processing only
/// on this job; the document row is not updated here.
async fn image_job(pool: &PgPool, document_id: Uuid) -> Result<Option<crate::DocJob>, String> {
    let workspace = crate::document_workspace_id(pool, document_id)
        .await
        .map_err(|error| error.to_string())?;
    if workspace.is_none() {
        return Ok(None);
    }
    let Some(mut job) = crate::DocJob::from_pool(pool, document_id)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    job.version.embedding_model_id =
        crate::freeze_version_embedding_model(pool, job.version.id).await?;
    if job.document.parse_status == crate::ParseStatus::Pending {
        job.document.parse_status = crate::ParseStatus::Processing;
    }
    Ok(Some(job))
}

/// This attempt still has an image outbox row that is not complete.
async fn image_outbox_open(pool: &PgPool, document_id: Uuid, attempt: i32) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM knowledge_job_outbox
             WHERE document_id = $1
               AND attempt = $2
               AND payload->>'kind' = 'image'
               AND state <> 'complete'
         )",
    )
    .bind(document_id)
    .bind(attempt)
    .fetch_one(pool)
    .await
    .map_err(|error| error.to_string())
}

async fn finish_multimodal_span(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_MULTIMODAL,
        crate::obs::STATUS_DONE,
        None,
    )
    .await
    .map_err(|error| error.to_string())
}

/// Last-retry DECR so a dead image cannot pin `multimodal:pending`.
pub async fn finalize_multimodal(pool: &PgPool, document_id: Uuid, attempt: i32) {
    let _ = workflow::update_status(
        pool,
        document_id,
        attempt,
        crate::ParseStatus::Failed,
        "required image processing exhausted retries; incomplete evidence",
    )
    .await;
}

/// Hold the version Wiki advisory lock for `work`. A business error is returned
/// as-is; the session lock is still released, and an unlock failure is reported
/// only when the work itself succeeded.
async fn with_wiki_version_lock<F, Fut>(
    pool: &PgPool,
    version_id: Uuid,
    work: F,
) -> Result<(), String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut lock = pool.acquire().await.map_err(|error| error.to_string())?;
    let key = format!("knowledge-wiki:{version_id}");
    sqlx::query("SELECT pg_catalog.pg_advisory_lock(pg_catalog.hashtextextended($1,0))")
        .bind(&key)
        .execute(&mut *lock)
        .await
        .map_err(|error| error.to_string())?;
    let result = work().await;
    let unlock =
        sqlx::query("SELECT pg_catalog.pg_advisory_unlock(pg_catalog.hashtextextended($1,0))")
            .bind(&key)
            .execute(&mut *lock)
            .await
            .map_err(|error| error.to_string());
    match (result, unlock) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(_)) => Ok(()),
    }
}

/// Execute one closed Wiki ingest/retract job. Oxana owns retries and dead jobs;
/// PostgreSQL stores only the resulting Wiki business artifacts.
pub async fn run_wiki_ingest(
    pool: &PgPool,
    version_id: Uuid,
    document_id: Uuid,
    operation: &str,
    attempt: i32,
) -> Result<(), String> {
    if operation == crate::wiki::OP_INGEST
        && !workflow::pending(pool, document_id, attempt, "wiki").await?
    {
        return Ok(());
    }
    with_wiki_version_lock(pool, version_id, || {
        run_wiki_ingest_locked(pool, version_id, document_id, operation, attempt)
    })
    .await
}

/// Load the version working set and pin its embedding model. A missing version
/// row is a placeholder so reducers still see wiki as enabled for this job.
async fn load_wiki_job(pool: &PgPool, version_id: Uuid) -> Result<crate::WikiJob, String> {
    let frozen = crate::freeze_version_embedding_model(pool, version_id).await?;
    let mut job = crate::WikiJob::from_pool(pool, version_id)
        .await
        .map_err(|error| error.to_string())?;
    job.versions.entry(version_id).or_insert_with(|| {
        let mut version = crate::ProductVersion::new(Uuid::nil(), "v".into());
        version.id = version_id;
        version.wiki_enabled = true;
        version
    });
    if let Some(version) = job.versions.get_mut(&version_id) {
        version.embedding_model_id = frozen;
    }
    Ok(job)
}

/// Mapping skips a document id that is not in the working set. A missing row is
/// a placeholder whose id is the requested document, not a freshly generated one.
fn ensure_wiki_document(job: &mut crate::WikiJob, version_id: Uuid, document_id: Uuid) {
    job.documents.entry(document_id).or_insert_with(|| {
        let mut document = crate::Document::new(
            version_id,
            document_id.to_string(),
            "doc.txt".into(),
            0,
            String::new(),
            String::new(),
        );
        document.id = document_id;
        document
    });
}

/// A retried ingest retracts the previous pages first. That retract writes a
/// tombstone which would skip the new ingest, so the tombstone is removed
/// before the caller enqueues it.
fn retract_prior_ingest(
    job: &mut crate::WikiJob,
    version_id: Uuid,
    document_id: Uuid,
) -> Result<(), String> {
    crate::wiki::enqueue_retract_on_job(job, version_id, document_id, "");
    crate::wiki::process_ingest_on_job(job, version_id)?;
    crate::wiki::process_finalize_on_job(job, version_id)?;
    job.wiki_tombstones.remove(&(version_id, document_id));
    Ok(())
}

async fn run_wiki_ingest_locked(
    pool: &PgPool,
    version_id: Uuid,
    document_id: Uuid,
    operation: &str,
    attempt: i32,
) -> Result<(), String> {
    if !crate::version_wiki_enabled(pool, version_id)
        .await
        .map_err(|error| error.to_string())?
    {
        tracing::info!(%version_id, %document_id, "wiki ingest skipped: not enabled");
        if operation == crate::wiki::OP_INGEST {
            workflow::complete(pool, document_id, attempt, "wiki").await?;
        }
        return schedule_semantic_index_v2_if_ready(pool, version_id).await;
    }
    if !matches!(operation, crate::wiki::OP_INGEST | crate::wiki::OP_RETRACT) {
        return Err("invalid closed Wiki ingest operation".into());
    }
    let mut job = load_wiki_job(pool, version_id).await?;
    ensure_wiki_document(&mut job, version_id, document_id);
    let receipt = if operation == crate::wiki::OP_INGEST {
        "wiki"
    } else {
        "wiki-retract"
    };
    reduce_and_publish_wiki(
        pool,
        &mut job,
        WikiCommitVersion { version_id },
        WikiGenerationReceipt {
            document_id,
            attempt,
            receipt,
        },
        |job| {
            if operation == crate::wiki::OP_INGEST && attempt > 1 {
                retract_prior_ingest(job, version_id, document_id)?;
            }
            if operation == crate::wiki::OP_RETRACT {
                crate::wiki::enqueue_retract_on_job(job, version_id, document_id, "");
            } else {
                crate::wiki::enqueue_ingest_on_job(job, version_id, document_id);
            }
            crate::wiki::process_ingest_on_job(job, version_id)?;
            crate::wiki::process_finalize_on_job(job, version_id)?;
            if !job.wiki_ops.is_empty() {
                return Err("Wiki reducer has unfinished work; retry required".into());
            }
            Ok(())
        },
    )
    .await
}

/// Execute one idempotent Wiki finalize job derived from its immutable document identity.
pub async fn run_wiki_finalize(
    pool: &PgPool,
    version_id: Uuid,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    with_wiki_version_lock(pool, version_id, || {
        run_wiki_finalize_locked(pool, version_id, document_id, attempt)
    })
    .await
}

async fn run_wiki_finalize_locked(
    pool: &PgPool,
    version_id: Uuid,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    let mut job = load_wiki_job(pool, version_id).await?;
    reduce_and_publish_wiki(
        pool,
        &mut job,
        WikiCommitVersion { version_id },
        WikiGenerationReceipt {
            document_id,
            attempt,
            receipt: "wiki-finalize",
        },
        |job| {
            crate::wiki::enqueue_finalize_op_on_job(
                job,
                version_id,
                crate::wiki::OP_SLUG,
                &document_id.to_string(),
                "",
            );
            crate::wiki::enqueue_finalize_op_on_job(
                job,
                version_id,
                crate::wiki::OP_CHANGE,
                "",
                "",
            );
            crate::wiki::enqueue_finalize_op_on_job(
                job,
                version_id,
                crate::wiki::OP_FOLDER_PRUNE,
                "",
                "",
            );
            crate::wiki::process_finalize_on_job(job, version_id)?;
            if job.wiki_ops.iter().any(|operation| {
                operation.lane == platform::TYPE_WIKI_FINALIZE && operation.version_id == version_id
            }) {
                return Err("Wiki finalize business lock is busy".into());
            }
            Ok(())
        },
    )
    .await
}

/// Snapshot pages and folders, run the reducer, then publish that delta.
/// A reducer error publishes nothing. The semantic index is scheduled only
/// after the publication commit.
async fn reduce_and_publish_wiki(
    pool: &PgPool,
    job: &mut crate::WikiJob,
    version: WikiCommitVersion,
    receipt: WikiGenerationReceipt<'_>,
    reduce: impl FnOnce(&mut crate::WikiJob) -> Result<(), String>,
) -> Result<(), String> {
    let before_pages = job.wiki.clone();
    let before_folders = job.wiki_folders.clone();
    reduce(job)?;
    let version_id = version.version_id;
    persist_wiki_job(
        pool,
        version,
        receipt,
        WikiPublicationSnapshots {
            before_pages: &before_pages,
            before_folders: &before_folders,
            after_job: job,
        },
    )
    .await?;
    schedule_semantic_index_v2_if_ready(pool, version_id).await
}

struct WikiPublicationDelta {
    changed_pages: Vec<crate::WikiPage>,
    removed_page_ids: Vec<Uuid>,
    changed_folders: Vec<crate::WikiFolder>,
    removed_folder_ids: Vec<Uuid>,
    changed_slugs: std::collections::HashSet<String>,
}

/// Version whose reducer output is published in this commit.
#[derive(Clone, Copy)]
struct WikiCommitVersion {
    version_id: Uuid,
}

/// Document generation completed in the same transaction as the publication.
#[derive(Clone, Copy)]
struct WikiGenerationReceipt<'a> {
    document_id: Uuid,
    attempt: i32,
    receipt: &'a str,
}

/// Pages and folders cloned before the reducer, plus the job after it.
#[derive(Clone, Copy)]
struct WikiPublicationSnapshots<'a> {
    before_pages: &'a std::collections::HashMap<(Uuid, String), crate::WikiPage>,
    before_folders: &'a std::collections::HashMap<Uuid, crate::WikiFolder>,
    after_job: &'a crate::WikiJob,
}

/// Pages and folders for one version whose JSON form differs from the snapshot
/// taken before the reducer ran. A failed serialization compares as unchanged.
/// Removed page slugs are included so their hosted chunks are deleted with the page.
fn wiki_publication_delta(
    version: WikiCommitVersion,
    snapshots: WikiPublicationSnapshots<'_>,
) -> WikiPublicationDelta {
    let version_id = version.version_id;
    let job = snapshots.after_job;
    let before_pages = snapshots.before_pages;
    let before_folders = snapshots.before_folders;
    let changed_pages = job
        .wiki
        .iter()
        .filter(|(key, page)| {
            key.0 == version_id
                && before_pages.get(*key).is_none_or(|before| {
                    serde_json::to_value(before).ok() != serde_json::to_value(page).ok()
                })
        })
        .map(|(_, page)| page.clone())
        .collect::<Vec<_>>();
    let removed_page_ids = before_pages
        .iter()
        .filter(|((candidate_version, slug), _)| {
            *candidate_version == version_id
                && !job.wiki.contains_key(&(*candidate_version, slug.clone()))
        })
        .map(|(_, page)| page.id)
        .collect::<Vec<_>>();
    let changed_folders = job
        .wiki_folders
        .iter()
        .filter(|(id, folder)| {
            folder.product_version_id == version_id
                && before_folders.get(id).is_none_or(|before| {
                    serde_json::to_value(before).ok() != serde_json::to_value(folder).ok()
                })
        })
        .map(|(_, folder)| folder.clone())
        .collect::<Vec<_>>();
    let removed_folder_ids = before_folders
        .iter()
        .filter(|(id, folder)| {
            folder.product_version_id == version_id && !job.wiki_folders.contains_key(id)
        })
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    let mut changed_slugs = changed_pages
        .iter()
        .map(|page| page.slug.clone())
        .collect::<std::collections::HashSet<_>>();
    changed_slugs.extend(
        before_pages
            .values()
            .filter(|page| removed_page_ids.contains(&page.id))
            .map(|page| page.slug.clone()),
    );
    WikiPublicationDelta {
        changed_pages,
        removed_page_ids,
        changed_folders,
        removed_folder_ids,
        changed_slugs,
    }
}

async fn persist_wiki_job(
    pool: &PgPool,
    version: WikiCommitVersion,
    receipt: WikiGenerationReceipt<'_>,
    snapshots: WikiPublicationSnapshots<'_>,
) -> Result<(), String> {
    let version_id = version.version_id;
    let document_id = receipt.document_id;
    let attempt = receipt.attempt;
    let receipt = receipt.receipt;
    let job = snapshots.after_job;
    let WikiPublicationDelta {
        changed_pages,
        removed_page_ids,
        changed_folders,
        removed_folder_ids,
        changed_slugs,
    } = wiki_publication_delta(version, snapshots);
    let WikiPublicationRows {
        chunks: wiki_chunks,
        embeddings: wiki_embeddings,
    } = wiki_publication_rows(job, version_id, &changed_slugs, document_id);
    let changed_slugs = changed_slugs.into_iter().collect::<Vec<_>>();
    let source_generations = job
        .documents
        .values()
        .map(|document| (document.id, document.attempt))
        .collect::<Vec<_>>();
    crate::persist_wiki_changes_atomic(
        pool,
        crate::WikiAtomicChanges {
            version_id,
            pages: &changed_pages,
            removed_page_ids: &removed_page_ids,
            folders: &changed_folders,
            removed_folder_ids: &removed_folder_ids,
            changed_slugs: &changed_slugs,
            chunks: &wiki_chunks,
            embeddings: &wiki_embeddings,
            source_generations: &source_generations,
            guard: Some((document_id, attempt, receipt)),
        },
    )
    .await
    .map_err(|error| error.to_string())
}

struct WikiPublicationRows {
    chunks: Vec<crate::Chunk>,
    embeddings: Vec<crate::ChunkEmbedding>,
}

/// Changed `wiki_page` chunks for this version, plus embeddings stored on those
/// chunks. A nil document id is only a storage host for the NOT NULL foreign
/// key: version-level pages have no owning document. Retract removes those
/// pages from the job, their slugs stay in `changed_slugs`, and publication
/// deletes the matching chunks. `purge_document_index` spares `wiki_page`.
fn wiki_publication_rows(
    job: &crate::WikiJob,
    version_id: Uuid,
    changed_slugs: &std::collections::HashSet<String>,
    host_document_id: Uuid,
) -> WikiPublicationRows {
    let mut chunks = job
        .chunks
        .values()
        .filter(|chunk| {
            chunk.product_version_id == version_id
                && chunk.chunk_type == "wiki_page"
                && changed_slugs.contains(&chunk.context_header)
        })
        .cloned()
        .collect::<Vec<_>>();
    for chunk in &mut chunks {
        if chunk.document_id.is_nil() {
            chunk.document_id = host_document_id;
        }
    }
    let embeddings = chunks
        .iter()
        .filter_map(|chunk| {
            let mut embedding = job.embeddings.get(&chunk.id).cloned()?;
            if embedding.document_id.is_nil() {
                embedding.document_id = chunk.document_id;
            }
            Some(embedding)
        })
        .collect();
    WikiPublicationRows { chunks, embeddings }
}

async fn schedule_semantic_index_for_document_v2(
    pool: &PgPool,
    document_id: Uuid,
) -> Result<(), String> {
    let product_version_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT product_version_id FROM knowledge_documents WHERE id=$1 AND deleted_at IS NULL",
    )
    .bind(document_id)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?;
    if let Some(product_version_id) = product_version_id {
        schedule_semantic_index_v2_if_ready(pool, product_version_id).await?;
    }
    Ok(())
}

/// Load a still-pending derived stage. `None` means the caller should return:
/// the outbox item is no longer pending, the document row is gone, or parsing
/// already completed. A completed document only schedules the semantic index.
async fn load_pending_stage_job(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    stage_key: &str,
) -> Result<Option<crate::DocJob>, String> {
    if !workflow::pending(pool, document_id, attempt, stage_key).await? {
        return Ok(None);
    }
    if crate::document_parse_status(pool, document_id)
        .await
        .map_err(|error| error.to_string())?
        == Some(crate::ParseStatus::Completed)
    {
        schedule_semantic_index_for_document_v2(pool, document_id).await?;
        return Ok(None);
    }
    crate::DocJob::from_pool(pool, document_id)
        .await
        .map_err(|e| e.to_string())
}

pub async fn run_summary(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    fallback: bool,
) -> Result<(), String> {
    let Some(mut job) = load_pending_stage_job(pool, document_id, attempt, "summary").await? else {
        return Ok(());
    };
    job.version.embedding_model_id =
        crate::freeze_version_embedding_model(pool, job.version.id).await?;
    let outcome = crate::enrichment::generate_summary_on_job(&mut job, attempt, fallback)?;
    if matches!(outcome, crate::enrichment::SummaryOutcome::Superseded) {
        return Ok(());
    }
    workflow::commit_chunks(
        pool,
        &job,
        ChunkCommit {
            attempt,
            key: "summary",
            types: &["summary"],
            image_key: None,
            parent_ids: &[],
            complete: true,
        },
    )
    .await?;
    schedule_semantic_index_for_document_v2(pool, document_id).await
}

pub async fn run_questions(
    pool: &PgPool,
    document_id: Uuid,
    chunk_ids: &[Uuid],
    prev_ids: &[Option<Uuid>],
    next_ids: &[Option<Uuid>],
    attempt: i32,
) -> Result<(), String> {
    let Some(mut job) = load_pending_stage_job(
        pool,
        document_id,
        attempt,
        &question_job_key(pool, document_id, attempt, chunk_ids).await?,
    )
    .await?
    else {
        return Ok(());
    };
    job.version.embedding_model_id =
        crate::freeze_version_embedding_model(pool, job.version.id).await?;
    let outcome = crate::enrichment::generate_questions_on_job(
        &mut job, chunk_ids, prev_ids, next_ids, attempt,
    )?;
    if matches!(outcome, crate::enrichment::QuestionOutcome::Superseded) {
        return Ok(());
    }
    let key = question_job_key(pool, document_id, attempt, chunk_ids).await?;
    workflow::commit_chunks(
        pool,
        &job,
        ChunkCommit {
            attempt,
            key: &key,
            types: &["question"],
            image_key: None,
            parent_ids: chunk_ids,
            complete: true,
        },
    )
    .await?;
    schedule_semantic_index_for_document_v2(pool, document_id).await
}

pub async fn run_extract(
    pool: &PgPool,
    chunk_id: Uuid,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    let stage_key = format!("extract:{chunk_id}");
    let Some(mut job) = load_pending_stage_job(pool, document_id, attempt, &stage_key).await?
    else {
        return Ok(());
    };
    let outcome = crate::graph::extract_chunk_on_job(&mut job, chunk_id, attempt)?;
    if matches!(outcome, crate::graph::ExtractOutcome::Superseded) {
        return Ok(());
    }
    workflow::commit_graph(pool, &job, attempt, &stage_key).await?;
    schedule_semantic_index_for_document_v2(pool, document_id).await
}

pub async fn run_list_delete(pool: &PgPool, document_id: Uuid) -> Result<(), String> {
    let Some(attempt) = deleting_attempt(pool, document_id).await? else {
        return Ok(());
    };
    // A broken workspace join aborts deletion. The id is not used after that.
    let _workspace = crate::document_workspace_id(pool, document_id)
        .await
        .map_err(|e| e.to_string())?;
    retract_deleted_document(pool, document_id, attempt).await?;
    crate::purge_document_index(pool, document_id)
        .await
        .map_err(|error| error.to_string())?;
    let deletion = mark_document_deleted(pool, document_id).await?;
    if let Some(deletion) = deletion {
        platform::dispatch_object_deletion(pool, deletion).await?;
    }
    workflow::dispatch(pool).await?;
    Ok(())
}

/// Attempt of a document already in `deleting`. A missing row is attempt 0 and
/// is not deleting, so the caller stops before any index or object write.
async fn deleting_attempt(pool: &PgPool, document_id: Uuid) -> Result<Option<i32>, String> {
    let attempt: i32 = sqlx::query_scalar("SELECT attempt FROM knowledge_documents WHERE id=$1")
        .bind(document_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or(0);
    let status = crate::document_parse_status(pool, document_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok((status == Some(crate::ParseStatus::Deleting)).then_some(attempt))
}

/// Wiki pages and the optional graph projection leave before the SQL index.
/// A document row without a version has nothing to retract.
async fn retract_deleted_document(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
) -> Result<(), String> {
    let version_id: Option<Uuid> =
        sqlx::query_scalar("SELECT product_version_id FROM knowledge_documents WHERE id = $1")
            .bind(document_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(version_id) = version_id else {
        return Ok(());
    };
    run_wiki_ingest(
        pool,
        version_id,
        document_id,
        crate::wiki::OP_RETRACT,
        attempt,
    )
    .await?;
    crate::graph::delete_document(version_id, document_id)?;
    Ok(())
}

/// Release the object in the same transaction that marks the row deleted.
/// Retention is dispatched by the caller only after this commit.
async fn mark_document_deleted(
    pool: &PgPool,
    document_id: Uuid,
) -> Result<Option<platform::ObjectDeletionIdentity>, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let before = workflow::capture_document_state(&mut tx, document_id)
        .await
        .map_err(|e| e.to_string())?;
    let deletion = platform::release_knowledge_document_object_in_tx(
        &mut tx,
        document_id,
        &format!("knowledge-document-delete:{document_id}"),
    )
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query("UPDATE knowledge_documents SET deleted_at=COALESCE(deleted_at,now()),parse_status='deleted',updated_at=now() WHERE id=$1 AND parse_status='deleting'")
        .bind(document_id).execute(&mut *tx).await.map_err(|e|e.to_string())?;
    workflow::record_document_change(&mut tx, document_id, before)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(deletion)
}

pub async fn run_datatable(pool: &PgPool, document_id: Uuid, attempt: i32) -> Result<(), String> {
    if !workflow::current(pool, document_id, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(());
    }
    let Some(doc) = crate::load_document(pool, document_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let Some(mut version) = crate::load_version(pool, doc.product_version_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    crate::resolve_process_config(&version, doc.process_overrides.as_ref()).apply_to(&mut version);
    version.embedding_model_id = crate::freeze_version_embedding_model(pool, version.id).await?;
    let (table, embeds) = datatable_chunks(&doc, &version)?;
    let Some(mut job) = crate::DocJob::from_pool(pool, document_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    job.chunks = table.into_iter().map(|c| (c.id, c)).collect();
    job.embeddings = embeds.into_iter().map(|e| (e.chunk_id, e)).collect();
    workflow::commit_chunks(
        pool,
        &job,
        ChunkCommit {
            attempt,
            key: "datatable",
            types: &["table_summary", "table_column"],
            image_key: None,
            parent_ids: &[],
            complete: true,
        },
    )
    .await?;
    Ok(())
}

fn table_file_extension(name: &str) -> Option<String> {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "csv" | "xlsx" | "xls").then_some(ext)
}

fn is_table_file(name: &str) -> bool {
    table_file_extension(name).is_some()
}

struct TableSample {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

/// CSV is sampled from the blob. Spreadsheets use converted markdown.
/// Empty spreadsheet markdown is still waiting on DocReader, not an empty table.
fn table_sample(ext: &str, bytes: &[u8], markdown: &str) -> Result<Option<TableSample>, String> {
    let (headers, rows) = if ext == "csv" {
        parse_csv_sample(bytes)
    } else {
        sample_from_converted_markdown(markdown)
    };
    if !headers.is_empty() {
        return Ok(Some(TableSample { headers, rows }));
    }
    if matches!(ext, "xlsx" | "xls") && markdown.trim().is_empty() {
        return Err("datatable waiting for docreader convert markdown".into());
    }
    Ok(None)
}

fn datatable_chunks(
    doc: &crate::Document,
    version: &crate::ProductVersion,
) -> Result<(Vec<crate::Chunk>, Vec<crate::ChunkEmbedding>), String> {
    let Some(ext) = table_file_extension(&doc.file_name) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let bytes = platform::read_blob(&doc.file_hash).unwrap_or_default();
    let markdown = converted_markdown(doc);
    let Some(sample) = table_sample(&ext, &bytes, &markdown)? else {
        return Ok((Vec::new(), Vec::new()));
    };
    let (summary, column) = table_summary_and_columns(doc, version, &sample)?;
    let mut embeddings = std::collections::HashMap::new();
    for chunk in [&summary, &column] {
        crate::index::index_one_in(
            &mut embeddings,
            chunk,
            &doc.title,
            version.vector_enabled,
            version.keyword_enabled,
        )?;
    }
    Ok((vec![summary, column], embeddings.into_values().collect()))
}

/// The column chunk's parent is the summary. Both share one spreadsheet locator.
fn table_summary_and_columns(
    doc: &crate::Document,
    version: &crate::ProductVersion,
    sample: &TableSample,
) -> Result<(crate::Chunk, crate::Chunk), String> {
    let TableSample { headers, rows } = sample;
    let schema = column_schema(headers);
    let rows_json = sample_rows_json(headers, rows);
    let table_name = doc
        .file_name
        .rsplit('/')
        .next()
        .unwrap_or(doc.file_name.as_str());
    let table_raw = describe_table(
        crate::enrichment::TABLE_DESCRIPTION_PROMPT,
        table_name,
        &schema,
        &rows_json,
        &version.table_metadata_instructions,
        &version.summary_model_id,
        || {
            format!(
                "tabular file {table_name} with columns: {}",
                headers.join(", ")
            )
        },
    )?;
    let column_raw = describe_table(
        crate::enrichment::COLUMN_DESCRIPTIONS_PROMPT,
        table_name,
        &schema,
        &rows_json,
        &version.table_metadata_instructions,
        &version.summary_model_id,
        || headers.join(", "),
    )?;
    let summary_content = format!("# Table Summary\n\nTable name: {table_name}\n\n{table_raw}");
    let column_content =
        format!("# Table Column Information\n\nTable name: {table_name}\n\n{column_raw}");
    // D3: table knowledge_chunks carry a Spreadsheet source locator (sheet = this file).
    let locator = spreadsheet_locator(table_name, headers.len(), rows.len());
    let summary = derived_table_chunk(doc, "table_summary", summary_content, None, locator.clone());
    let column = derived_table_chunk(
        doc,
        "table_column",
        column_content,
        Some(summary.id),
        locator,
    );
    Ok((summary, column))
}

fn column_schema(headers: &[String]) -> String {
    headers
        .iter()
        .enumerate()
        .map(|(index, header)| format!("- col{index}: {header}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn describe_table(
    template: &str,
    table_name: &str,
    schema: &str,
    sample: &str,
    instructions: &str,
    model_id: &str,
    fallback: impl FnOnce() -> String,
) -> Result<String, String> {
    let prompt = crate::enrichment::append_custom_instructions(
        &crate::enrichment::render_table_prompt(template, table_name, schema, sample),
        instructions,
        "table_metadata",
    );
    chat_table(&prompt, sample, model_id, fallback)
}

fn spreadsheet_locator(
    table_name: &str,
    column_count: usize,
    row_count: usize,
) -> serde_json::Value {
    serde_json::json!([{
        "key": format!("datatable:{table_name}"),
        "ordinal": 0u32,
        "kind": "spreadsheet",
        "locator": {
            "locator_kind": "spreadsheet",
            "sheet_ordinal": 0u32,
            "sheet_name": table_name,
            "region": {
                "a1_range": "",
                "start_row": 0u32,
                "start_column": 0u32,
                "end_row": row_count as u32,
                "end_column": column_count as u32
            },
            "cells": [],
            "merged_ranges": [],
            "defined_tables": []
        },
        "grid": null
    }])
}

fn derived_table_chunk(
    doc: &crate::Document,
    chunk_type: &str,
    content: String,
    parent_chunk_id: Option<Uuid>,
    source_locator: serde_json::Value,
) -> crate::Chunk {
    let end_at = content.chars().count() as i32;
    crate::Chunk {
        id: Uuid::new_v4(),
        document_id: doc.id,
        product_version_id: doc.product_version_id,
        chunk_type: chunk_type.into(),
        content,
        context_header: String::new(),
        start_at: 0,
        end_at,
        parent_chunk_id,
        generated_questions: Vec::new(),
        source_locator: Some(source_locator),
    }
}

fn chat_table(
    prompt: &str,
    user: &str,
    model_id: &str,
    fallback: impl FnOnce() -> String,
) -> Result<String, String> {
    match crate::enrichment::chat_complete(prompt, user, model_id) {
        Ok(s) if !s.trim().is_empty() => Ok(s),
        other => {
            if crate::enrichment::chat_http_configured() && model_id != "stub-chat" {
                return Err(other.err().unwrap_or_else(|| "chat empty".into()));
            }
            Ok(fallback())
        }
    }
}

fn sample_rows_json(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut out = format!("Sample data (first {} rows):\n", rows.len().min(10));
    for row in rows.iter().take(10) {
        let mut obj = serde_json::Map::new();
        for (i, h) in headers.iter().enumerate() {
            obj.insert(
                h.clone(),
                serde_json::Value::String(row.get(i).cloned().unwrap_or_default()),
            );
        }
        if let Ok(s) = serde_json::to_string(&obj) {
            out.push_str(&s);
            out.push('\n');
        }
    }
    out
}

fn converted_markdown(doc: &crate::Document) -> String {
    // E1: Document.markdown was write-never (always empty); the converted
    // markdown now always comes from the {file_hash}.md blob.
    platform::read_blob(&format!("{}.{}.{}.md", doc.file_hash, doc.id, doc.attempt))
        .ok()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

fn sample_from_converted_markdown(markdown: &str) -> (Vec<String>, Vec<Vec<String>>) {
    if let Some(t) = parse_markdown_table(markdown) {
        return t;
    }
    parse_excel_kv_rows(markdown)
}

/// DocReader `ExcelParser` emits `col: val,col: val` rows, not a Markdown table.
fn parse_excel_kv_rows(text: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(first) = lines.next() else {
        return (Vec::new(), Vec::new());
    };
    let headers = kv_keys(first);
    if headers.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut rows = vec![kv_values(first, &headers)];
    for line in lines.take(9) {
        rows.push(kv_values(line, &headers));
    }
    (headers, rows)
}

fn kv_keys(line: &str) -> Vec<String> {
    line.split(',')
        .filter_map(|part| part.split_once(':').map(|(k, _)| k.trim().to_string()))
        .filter(|k| !k.is_empty())
        .collect()
}

fn kv_values(line: &str, headers: &[String]) -> Vec<String> {
    let mut map = std::collections::HashMap::new();
    for part in line.split(',') {
        if let Some((k, v)) = part.split_once(':') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    headers
        .iter()
        .map(|h| map.get(h).cloned().unwrap_or_default())
        .collect()
}

fn parse_csv_sample(bytes: &[u8]) -> (Vec<String>, Vec<Vec<String>>) {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let Some(header) = lines.next() else {
        return (Vec::new(), Vec::new());
    };
    let headers = split_csv_line(header);
    if headers.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let rows: Vec<Vec<String>> = lines.take(10).map(split_csv_line).collect();
    (headers, rows)
}

fn split_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if quoted && chars.peek() == Some(&'"') {
                cur.push('"');
                chars.next();
            } else {
                quoted = !quoted;
            }
        } else if c == ',' && !quoted {
            out.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    out.push(cur.trim().to_string());
    out
}

fn parse_markdown_table(md: &str) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    let mut lines = md.lines().filter(|l| l.trim().starts_with('|'));
    let header = lines.next()?;
    let _sep = lines.next();
    let headers: Vec<String> = header
        .trim()
        .trim_matches('|')
        .split('|')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if headers.is_empty() {
        return None;
    }
    let rows: Vec<Vec<String>> = lines
        .take(10)
        .map(|l| {
            l.trim()
                .trim_matches('|')
                .split('|')
                .map(|s| s.trim().to_string())
                .collect()
        })
        .collect();
    Some((headers, rows))
}

async fn question_job_key(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    chunk_ids: &[Uuid],
) -> Result<String, String> {
    let key:Option<String>=sqlx::query_scalar("SELECT job_key FROM knowledge_job_outbox WHERE document_id=$1 AND attempt=$2 AND payload->'chunk_ids'=$3")
        .bind(document_id).bind(attempt).bind(serde_json::json!(chunk_ids)).fetch_optional(pool).await.map_err(|e|e.to_string())?;
    Ok(key.unwrap_or_else(|| {
        format!(
            "questions:{}",
            chunk_ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",")
        )
    }))
}

fn task_enabled(task_type: &str) -> bool {
    !matches!(
        platform::launch_mode(task_type),
        Ok(Some(platform::LaunchMode::DeclaredDisabled))
    )
}
