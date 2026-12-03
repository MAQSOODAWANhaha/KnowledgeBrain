//! Knowledge ingest: convert, fanout, kb delete, reparse.
//!
//! Read: documents ⇔ product_versions, parse_status, attempt, source_passages,
//! file_name, spans.
//! Write: try_set_processing / open_attempt / set_parse_status / set_index_ready /
//! span start-finish-skip / persist_passage_index / deleting / archived /
//! current_version_id.
//! Enqueue: enqueue_image_multimodal, enqueue_post_process, enqueue_semantic_index_v2,
//! reparse process/manual/index_delete/datatable, wiki retract.

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ParseManifest {
    source_units: Vec<docparser::StructuredSourceUnit>,
    source_contract: Option<docparser::SourceContract>,
}

impl ParseManifest {
    pub(crate) fn verify(
        &self,
        markdown: &str,
        digest: &str,
        check_original: bool,
    ) -> Result<(), String> {
        if let Some(contract) = &self.source_contract {
            if check_original && contract.document_revision != digest {
                return Err("source digest differs from original document".into());
            }
            let parsed = docparser::ReadResult {
                markdown: markdown.to_owned(),
                structured_source_units: self.source_units.clone(),
                ..Default::default()
            };
            contract.validate(&parsed).map_err(|e| e.0)?;
        }
        Ok(())
    }
}

enum ConvertClaim {
    /// This delivery must stop. The result is the caller's return value.
    Settled(Result<(), String>),
    Ready(Box<ClaimedConvert>),
}

struct ClaimedConvert {
    file_name: String,
    file_hash: String,
    ext: String,
    asr_enabled: bool,
    asr_model_id: String,
    parser_engine: String,
    overrides: Option<crate::ProcessOverrides>,
    version_id: Uuid,
    title: String,
    is_url_document: bool,
}

/// Own the convert generation, or settle a delivery that must not parse.
///
/// A duplicate worker leaves the running generation alone. A completed document
/// only schedules its semantic index. Aborted and non-current deliveries stop.
async fn claim_convert_document(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
) -> Result<ConvertClaim, String> {
    let current:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM knowledge_documents WHERE id=$1 AND attempt=$2 AND deleted_at IS NULL AND parse_status IN ('pending','processing','finalizing','failed')) AND EXISTS(SELECT 1 FROM knowledge_job_outbox WHERE document_id=$1 AND attempt=$2 AND job_key='convert' AND state IN ('pending','published')) AND NOT EXISTS(SELECT 1 FROM knowledge_job_receipts WHERE document_id=$1 AND attempt=$2 AND job_key='convert')").bind(document_id).bind(attempt).fetch_one(pool).await.map_err(|e|e.to_string())?;
    if !current {
        return Ok(ConvertClaim::Settled(Ok(())));
    }
    let row = sqlx::query_as::<
        _,
        (
            String,
            String,
            crate::ParseStatus,
            bool,
            String,
            serde_json::Value,
            Option<serde_json::Value>,
            Uuid,
            String,
            bool,
        ),
    >(
        "SELECT d.file_name, d.content_sha256 AS file_hash, d.parse_status,
                COALESCE((v.asr_config->>'enabled')::boolean, false),
                COALESCE(v.asr_model_id, ''),
                COALESCE(v.chunking_config, '{}'::jsonb),
                d.process_overrides,
                d.product_version_id, d.title, d.document_kind='url'
         FROM knowledge_documents d
         JOIN knowledge_product_versions v ON v.id = d.product_version_id
         WHERE d.id = $1",
    )
    .bind(document_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((
        file_name,
        file_hash,
        parse_status,
        mut asr_enabled,
        asr_model_id,
        chunking_cfg,
        overrides_raw,
        version_id,
        title,
        is_url_document,
    )) = row
    else {
        return Err("document missing".into());
    };
    let overrides: Option<crate::ProcessOverrides> = overrides_raw
        .and_then(|v| serde_json::from_value(v).ok())
        .filter(|o: &crate::ProcessOverrides| !o.is_empty());
    if let Some(o) = &overrides
        && let Some(v) = o.asr_config.as_ref().and_then(|a| a.enabled)
    {
        asr_enabled = v;
    }
    let ext = file_name.rsplit('.').next().unwrap_or("txt").to_string();
    let parser_engine = crate::parser_engine_for(&chunking_cfg, overrides.as_ref(), &ext);
    if parse_status == crate::ParseStatus::Completed {
        return Ok(ConvertClaim::Settled(
            crate::pipeline::schedule_semantic_index_v2_if_ready(pool, version_id).await,
        ));
    }
    if parse_status.is_aborted() {
        return Ok(ConvertClaim::Settled(Ok(())));
    }
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let before = crate::workflow::capture_document_state(&mut tx, document_id)
        .await
        .map_err(|e| e.to_string())?;
    let flipped = sqlx::query("UPDATE knowledge_documents SET parse_status='processing',error_message='',updated_at=now() WHERE id=$1 AND attempt=$2 AND deleted_at IS NULL AND parse_status IN ('pending','failed')")
        .bind(document_id).bind(attempt).execute(&mut *tx).await.map_err(|e|e.to_string())?.rows_affected()==1;
    crate::workflow::record_document_change(&mut tx, document_id, before)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    if !flipped {
        return Ok(ConvertClaim::Settled(
            match crate::document_parse_status(pool, document_id)
                .await
                .map_err(|error| error.to_string())?
            {
                Some(crate::ParseStatus::Completed) => {
                    crate::pipeline::schedule_semantic_index_v2_if_ready(pool, version_id).await
                }
                // A duplicate delivery does not own the running generation.
                // Durable conversion obligations are reclaimed with a new attempt
                // after the bounded processing lease, never by failing this worker.
                Some(crate::ParseStatus::Processing) => Ok(()),
                _ => Ok(()),
            },
        ));
    }
    let _ = crate::open_attempt(pool, document_id, attempt).await;
    Ok(ConvertClaim::Ready(Box::new(ClaimedConvert {
        file_name,
        file_hash,
        ext,
        asr_enabled,
        asr_model_id,
        parser_engine,
        overrides,
        version_id,
        title,
        is_url_document,
    })))
}

pub async fn run_convert(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    passages: &[String],
    manual: bool,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let ClaimedConvert {
        file_name,
        file_hash,
        ext,
        asr_enabled,
        asr_model_id,
        parser_engine,
        overrides,
        version_id,
        title,
        is_url_document,
    } = match claim_convert_document(pool, document_id, attempt).await? {
        ConvertClaim::Settled(result) => return result,
        ConvertClaim::Ready(claimed) => *claimed,
    };
    tracing::info!(
        document_id = %document_id,
        file = %file_name,
        engine = %parser_engine,
        attempt,
        "parse convert start"
    );
    let mut opts = version_index_opts(pool, version_id).await;
    apply_chunking_overrides(&mut opts, overrides.as_ref());
    let cfg = crate::chunker::SplitterConfig {
        chunk_size: opts.size,
        chunk_overlap: opts.overlap,
        strategy: opts.strategy.clone(),
        separators: opts.separators.clone(),
        token_limit: opts.token_limit,
        languages: opts.languages.clone(),
    };
    let title = title.trim();
    let (title, room) = retrieval_title_room(title, cfg.character_budget());
    if !passages.is_empty() {
        return index_supplied_passages(
            pool,
            SuppliedPassages {
                document_id,
                attempt,
                passages,
                version_id,
                file_hash: &file_hash,
                room,
                opts: &opts,
                title,
            },
        )
        .await;
    }
    let Some(resolved) = resolve_convert_markdown(
        pool,
        ConvertMarkdown {
            document_id,
            attempt,
            file_hash: &file_hash,
            file_name: &file_name,
            ext: &ext,
            parser_engine: &parser_engine,
            asr_enabled,
            asr_model_id: &asr_model_id,
            overrides: overrides.as_ref(),
            cancel,
            manual,
            is_url_document,
        },
    )
    .await?
    else {
        return Ok(());
    };
    let ConvertedDocument {
        markdown,
        source_units,
        source_contract,
        image_source: convert_image_source,
    } = resolved;
    if convert_lacks_readable_content(manual, &markdown, &source_contract) {
        return fail_stage_retryable(
            pool,
            document_id,
            attempt,
            crate::obs::SPAN_DOCREADER,
            "parser returned no readable content or images",
        )
        .await;
    }
    let Some(chunks) = resolve_convert_chunks(
        pool,
        ConvertChunks {
            document_id,
            attempt,
            version_id,
            markdown: &markdown,
            source_units: &source_units,
            source_contract: &source_contract,
            cfg,
            parent_child: opts.parent_child,
            parent_size: opts.parent_size,
            child_size: opts.child_size,
            room,
            title,
        },
    )
    .await?
    else {
        return Ok(());
    };
    index_converted_chunks(
        pool,
        ConvertedIndex {
            document_id,
            attempt,
            version_id,
            chunks: &chunks,
            vector: opts.vector,
            keyword: opts.keyword,
            title,
            file_name: &file_name,
            markdown: &markdown,
            image_source: &convert_image_source,
            overrides: overrides.as_ref(),
        },
    )
    .await
}

struct ConvertedIndex<'a> {
    document_id: Uuid,
    attempt: i32,
    version_id: Uuid,
    chunks: &'a [crate::Chunk],
    vector: bool,
    keyword: bool,
    title: &'a str,
    file_name: &'a str,
    markdown: &'a str,
    image_source: &'a str,
    overrides: Option<&'a crate::ProcessOverrides>,
}

/// Persist embeddings under the embedding span, then fan out images.
/// The span is marked done even when this generation was aborted. Image keys
/// are still resolved in that case, but only a written index enqueues them.
/// An empty parser image source falls back to the file name and markdown.
async fn index_converted_chunks(pool: &PgPool, index: ConvertedIndex<'_>) -> Result<(), String> {
    let ConvertedIndex {
        document_id,
        attempt,
        version_id,
        chunks,
        vector,
        keyword,
        title,
        file_name,
        markdown,
        image_source,
        overrides,
    } = index;
    let _ = crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_EMBEDDING,
        Some(crate::obs::ROOT_NAME),
        None,
    )
    .await;
    let indexed = match persist_document_embeddings(
        pool,
        document_id,
        attempt,
        chunks,
        vector,
        keyword,
        title,
    )
    .await
    {
        Ok(indexed) => indexed,
        Err(error) => {
            return fail_stage_retryable(
                pool,
                document_id,
                attempt,
                crate::obs::SPAN_EMBEDDING,
                &error,
            )
            .await;
        }
    };
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_EMBEDDING,
        crate::obs::STATUS_DONE,
        None,
    )
    .await;
    tracing::info!(
        document_id = %document_id,
        chunks = chunks.len(),
        "parse embedding done"
    );
    let images = multimodal_convert_images(pool, version_id, overrides, markdown).await;
    match indexed {
        PersistIndexResult::Aborted => {}
        PersistIndexResult::Written { text_count } => {
            let fanout_source = if image_source.is_empty() {
                crate::enrichment::image_source_type(file_name, markdown)
            } else {
                image_source
            };
            after_index_fanout(
                pool,
                document_id,
                version_id,
                attempt,
                text_count,
                &images,
                fanout_source,
            )
            .await?;
        }
    }
    Ok(())
}

/// The title is optional retrieval context. Always leave room for source text.
fn retrieval_title_room(title: &str, budget: usize) -> (&str, usize) {
    let title_len = title.chars().count();
    if budget > 0 && title_len + 1 >= budget {
        return ("", budget);
    }
    let room = if budget > 0 && !title.is_empty() {
        budget - title_len - 1
    } else {
        budget
    };
    (title, room)
}

/// Manual converts may be empty. An all-blank page manifest is enough to
/// continue; any other empty markdown is a retryable parser miss.
fn convert_lacks_readable_content(
    manual: bool,
    markdown: &str,
    source_contract: &Option<docparser::SourceContract>,
) -> bool {
    !manual
        && markdown.trim().is_empty()
        && source_contract.as_ref().is_none_or(|contract| {
            contract.page_manifest.is_empty()
                || contract
                    .page_manifest
                    .iter()
                    .any(|page| page.classification != "blank")
        })
}

/// A process override replaces the version flag. A failed version read stays off,
/// and that lookup still runs before the override is applied.
async fn multimodal_convert_images(
    pool: &PgPool,
    version_id: Uuid,
    overrides: Option<&crate::ProcessOverrides>,
    markdown: &str,
) -> Vec<String> {
    let images = crate::enrichment::markdown_image_keys(markdown);
    let mut enabled = crate::version_multimodal_enabled(pool, version_id)
        .await
        .unwrap_or(false);
    if let Some(enabled_override) = overrides.and_then(|item| item.enable_multimodel) {
        enabled = enabled_override;
    }
    if enabled { images } else { Vec::new() }
}

pub enum PersistIndexResult {
    Aborted,
    Written { text_count: usize },
}

/// Fan out after embeddings are stored.
///
/// Image keys become multimodal jobs, and convert completes in that transaction.
/// With no images, nonempty text queues postprocess and an empty document is
/// published now. Only that imageless path schedules the semantic index.
pub async fn after_index_fanout(
    pool: &PgPool,
    document_id: Uuid,
    version_id: Uuid,
    attempt: i32,
    text_count: usize,
    images: &[String],
    image_source_type: &str,
) -> Result<(), String> {
    if !crate::workflow::current(pool, document_id, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(());
    }
    if !images.is_empty() {
        return enqueue_image_convert(
            pool,
            document_id,
            version_id,
            attempt,
            images,
            image_source_type,
        )
        .await;
    }
    finish_imageless_convert(pool, document_id, version_id, attempt, text_count).await
}

/// Lock the live convert generation. `None` means this attempt no longer owns it.
async fn begin_current_convert(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
) -> Result<Option<sqlx::Transaction<'_, sqlx::Postgres>>, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    if !crate::workflow::lock_current(&mut tx, document_id, attempt)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(None);
    }
    Ok(Some(tx))
}

/// Queue one image job per key and finish convert in the same transaction.
async fn enqueue_image_convert(
    pool: &PgPool,
    document_id: Uuid,
    version_id: Uuid,
    attempt: i32,
    images: &[String],
    image_source_type: &str,
) -> Result<(), String> {
    crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_MULTIMODAL,
        Some(crate::obs::ROOT_NAME),
        Some(serde_json::json!({"images":images.len()})),
    )
    .await
    .map_err(|e| e.to_string())?;
    let Some(mut tx) = begin_current_convert(pool, document_id, attempt).await? else {
        return Ok(());
    };
    for key in images {
        crate::workflow::put_tx(
            &mut tx,
            document_id,
            version_id,
            attempt,
            &crate::workflow::Work::Image {
                image_key: key.clone(),
                image_source_type: image_source_type.to_owned(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    }
    crate::workflow::complete_tx(&mut tx, document_id, attempt, "convert")
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    crate::workflow::dispatch(pool).await
}

/// No images to read. Text queues postprocess; an empty document is published now.
async fn finish_imageless_convert(
    pool: &PgPool,
    document_id: Uuid,
    version_id: Uuid,
    attempt: i32,
    text_count: usize,
) -> Result<(), String> {
    crate::skip_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_MULTIMODAL,
        "no images",
    )
    .await
    .map_err(|e| e.to_string())?;
    let Some(mut tx) = begin_current_convert(pool, document_id, attempt).await? else {
        return Ok(());
    };
    if text_count > 0 {
        crate::workflow::put_tx(
            &mut tx,
            document_id,
            version_id,
            attempt,
            &crate::workflow::Work::Postprocess {
                clone_keep: false,
                render_source: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    }
    let before = crate::workflow::capture_document_state(&mut tx, document_id)
        .await
        .map_err(|e| e.to_string())?;
    if text_count == 0 {
        sqlx::query("UPDATE knowledge_documents SET parse_status='completed',active_generation=$2,index_ready=true,enable_status='enabled',updated_at=now() WHERE id=$1 AND attempt=$2")
            .bind(document_id).bind(attempt).execute(&mut *tx).await.map_err(|e|e.to_string())?;
    }
    crate::workflow::record_document_change(&mut tx, document_id, before)
        .await
        .map_err(|e| e.to_string())?;
    crate::workflow::complete_tx(&mut tx, document_id, attempt, "convert")
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    crate::workflow::dispatch(pool).await?;
    crate::pipeline::schedule_semantic_index_v2_if_ready(pool, version_id).await
}

struct VersionIndexOpts {
    size: usize,
    overlap: usize,
    strategy: String,
    parent_child: bool,
    parent_size: usize,
    child_size: usize,
    separators: Vec<String>,
    token_limit: usize,
    languages: Vec<String>,
    vector: bool,
    keyword: bool,
}

fn apply_chunking_overrides(
    opts: &mut VersionIndexOpts,
    overrides: Option<&crate::ProcessOverrides>,
) {
    let Some(o) = overrides else {
        return;
    };
    let Some(c) = &o.chunking_config else {
        return;
    };
    if let Some(n) = c.chunk_size.filter(|n| *n > 0) {
        opts.size = n;
    }
    if let Some(n) = c.chunk_overlap.filter(|n| *n > 0) {
        opts.overlap = n;
    }
    if let Some(s) = c.strategy.as_ref().filter(|s| !s.is_empty()) {
        opts.strategy = s.clone();
    }
    opts.parent_child = c.enable_parent_child;
    if let Some(n) = c.parent_chunk_size.filter(|n| *n > 0) {
        opts.parent_size = n;
    }
    if let Some(n) = c.child_chunk_size.filter(|n| *n > 0) {
        opts.child_size = n;
    }
    if !c.separators.is_empty() {
        opts.separators = c.separators.clone();
    }
    if let Some(n) = c.token_limit.filter(|n| *n > 0) {
        opts.token_limit = n;
    }
    if !c.languages.is_empty() {
        opts.languages = c.languages.clone();
    }
}

fn json_usize(value: &serde_json::Value, key: &str, default: u64) -> usize {
    value.get(key).and_then(|v| v.as_u64()).unwrap_or(default) as usize
}

fn json_bool(value: &serde_json::Value, key: &str, default: bool) -> bool {
    value.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn json_string(value: &serde_json::Value, key: &str, default: &str) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or(default)
        .to_string()
}

fn json_strings(value: &serde_json::Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn version_index_opts_from(
    chunking: &serde_json::Value,
    indexing: &serde_json::Value,
) -> VersionIndexOpts {
    VersionIndexOpts {
        size: json_usize(chunking, "chunk_size", 512),
        overlap: json_usize(chunking, "chunk_overlap", 80),
        strategy: json_string(chunking, "strategy", "auto"),
        parent_child: json_bool(chunking, "enable_parent_child", false),
        parent_size: json_usize(chunking, "parent_chunk_size", 0),
        child_size: json_usize(chunking, "child_chunk_size", 0),
        separators: json_strings(chunking, "separators"),
        token_limit: json_usize(chunking, "token_limit", 0),
        languages: json_strings(chunking, "languages"),
        vector: json_bool(indexing, "vector", true),
        keyword: json_bool(indexing, "keyword", true),
    }
}

async fn version_index_opts(pool: &PgPool, version_id: Uuid) -> VersionIndexOpts {
    let row: Option<(serde_json::Value, serde_json::Value)> = sqlx::query_as(
        "SELECT COALESCE(chunking_config, '{}'::jsonb), COALESCE(indexing_strategy, '{}'::jsonb)
         FROM knowledge_product_versions WHERE id = $1",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (chunking, indexing) = row.unwrap_or((serde_json::json!({}), serde_json::json!({})));
    version_index_opts_from(&chunking, &indexing)
}

pub async fn persist_indexed_chunks(
    pool: &PgPool,
    document_id: Uuid,
    _version_id: Uuid,
    attempt: i32,
    chunks: &[crate::Chunk],
    vector_on: bool,
    keyword_on: bool,
) -> Result<PersistIndexResult, String> {
    let title: String = sqlx::query_scalar("SELECT title FROM knowledge_documents WHERE id=$1")
        .bind(document_id)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    stage_and_embed(
        pool,
        document_id,
        attempt,
        chunks,
        vector_on,
        keyword_on,
        &title,
    )
    .await
}

struct SuppliedPassages<'a> {
    document_id: Uuid,
    attempt: i32,
    passages: &'a [String],
    version_id: Uuid,
    file_hash: &'a str,
    room: usize,
    opts: &'a VersionIndexOpts,
    title: &'a str,
}

/// Caller-supplied passages skip docreader. Chunk, embed, and fan out with no images.
async fn index_supplied_passages(pool: &PgPool, job: SuppliedPassages<'_>) -> Result<(), String> {
    let SuppliedPassages {
        document_id,
        attempt,
        passages,
        version_id,
        file_hash,
        room,
        opts,
        title,
    } = job;
    let _ = crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_DOCREADER,
        Some(crate::obs::ROOT_NAME),
        Some(serde_json::json!({"engine": "passages"})),
    )
    .await;
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_DOCREADER,
        crate::obs::STATUS_DONE,
        Some(serde_json::json!({"engine": "passages"})),
    )
    .await;
    let _ = crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_CHUNKING,
        Some(crate::obs::ROOT_NAME),
        None,
    )
    .await;
    let chunks = crate::chunker::split_passages(passages, version_id, document_id, room);
    platform::write_blob_async(
        &format!("{file_hash}.{document_id}.{attempt}.md"),
        passages.join("\n\n").as_bytes(),
    )
    .await
    .map_err(|e| format!("persist passage rendering: {e}"))?;
    let indexed = stage_and_embed(
        pool,
        document_id,
        attempt,
        &chunks,
        opts.vector,
        opts.keyword,
        title,
    )
    .await?;
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_CHUNKING,
        crate::obs::STATUS_DONE,
        Some(serde_json::json!({"passages": passages.len()})),
    )
    .await;
    let _ = crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_EMBEDDING,
        Some(crate::obs::ROOT_NAME),
        None,
    )
    .await;
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_EMBEDDING,
        crate::obs::STATUS_DONE,
        None,
    )
    .await;
    match indexed {
        PersistIndexResult::Aborted => {}
        PersistIndexResult::Written { text_count } => {
            after_index_fanout(pool, document_id, version_id, attempt, text_count, &[], "").await?;
        }
    }
    Ok(())
}

struct ConvertChunks<'a> {
    document_id: Uuid,
    attempt: i32,
    version_id: Uuid,
    markdown: &'a str,
    source_units: &'a [docparser::StructuredSourceUnit],
    source_contract: &'a Option<docparser::SourceContract>,
    cfg: crate::chunker::SplitterConfig,
    parent_child: bool,
    parent_size: usize,
    child_size: usize,
    room: usize,
    title: &'a str,
}

/// Reuse chunks when the chunking span already recorded this source hash.
/// Otherwise split, attach source locators, and stage the chunk rows.
///
/// `Ok(None)` means this generation is no longer current.
async fn resolve_convert_chunks(
    pool: &PgPool,
    job: ConvertChunks<'_>,
) -> Result<Option<Vec<crate::Chunk>>, String> {
    let ConvertChunks {
        document_id,
        attempt,
        version_id,
        markdown,
        source_units,
        source_contract,
        cfg,
        parent_child,
        parent_size,
        child_size,
        room,
        title,
    } = job;
    let input_key = platform::sha256_hex(
        &serde_json::to_vec(&(
            "source-coordinates-v2",
            platform::sha256_hex(markdown.as_bytes()),
            source_contract,
            &cfg,
            parent_child,
            parent_size,
            child_size,
            title,
        ))
        .map_err(|e| e.to_string())?,
    );
    let prior_spans = document_stage_spans(pool, document_id, attempt).await;
    let existing_chunks = crate::load_document_chunks(pool, document_id)
        .await
        .unwrap_or_default();
    if crate::obs::stage_satisfied(&prior_spans, crate::obs::SPAN_CHUNKING)
        && prior_spans.iter().any(|span| {
            span.name == crate::obs::SPAN_CHUNKING
                && span
                    .output
                    .as_ref()
                    .is_some_and(|out| out["input_sha256"].as_str() == Some(input_key.as_str()))
        })
        && !existing_chunks.is_empty()
    {
        tracing::info!(
            document_id = %document_id,
            chunks = existing_chunks.len(),
            "parse chunking reuse"
        );
        return Ok(Some(existing_chunks));
    }
    let _ = crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_CHUNKING,
        Some(crate::obs::ROOT_NAME),
        None,
    )
    .await;
    let mut split = crate::chunker::split_for_index(
        markdown,
        version_id,
        document_id,
        cfg,
        parent_child.then_some((parent_size, child_size)),
        room,
    );
    // D3: attach structured source locators (page/bbox/table grid) to chunks.
    crate::chunker::annotate_source_locators(
        &mut split,
        markdown,
        source_units,
        source_contract.as_ref(),
    );
    let kept = crate::index::keep_nonempty_chunks(split);
    if !crate::workflow::stage_index(
        pool,
        document_id,
        attempt,
        &kept,
        &[],
        crate::workflow::StagedIndex::Chunks,
    )
    .await?
    {
        return Ok(None);
    }
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_CHUNKING,
        crate::obs::STATUS_DONE,
        Some(serde_json::json!({"chunks": kept.len(),"input_sha256": input_key})),
    )
    .await;
    tracing::info!(
        document_id = %document_id,
        chunks = kept.len(),
        "parse chunking done"
    );
    Ok(Some(kept))
}

struct ConvertMarkdown<'a> {
    document_id: Uuid,
    attempt: i32,
    file_hash: &'a str,
    file_name: &'a str,
    ext: &'a str,
    parser_engine: &'a str,
    asr_enabled: bool,
    asr_model_id: &'a str,
    overrides: Option<&'a crate::ProcessOverrides>,
    cancel: &'a CancellationToken,
    manual: bool,
    is_url_document: bool,
}

/// Manual text, a verified prior conversion, or a fresh docreader pass.
///
/// `Ok(None)` means docreader recorded a terminal configuration failure.
/// Manual and reused markdown always return `Some`.
async fn resolve_convert_markdown(
    pool: &PgPool,
    job: ConvertMarkdown<'_>,
) -> Result<Option<ConvertedDocument>, String> {
    let ConvertMarkdown {
        document_id,
        attempt,
        file_hash,
        file_name,
        ext,
        parser_engine,
        asr_enabled,
        asr_model_id,
        overrides,
        cancel,
        manual,
        is_url_document,
    } = job;
    if manual {
        let bytes = platform::read_blob(file_hash).map_err(|e| e.to_string())?;
        let markdown = String::from_utf8_lossy(&bytes).into_owned();
        let _ = crate::start_span(
            pool,
            document_id,
            attempt,
            crate::obs::SPAN_DOCREADER,
            Some(crate::obs::ROOT_NAME),
            Some(serde_json::json!({"engine": "manual", "file": file_name})),
        )
        .await;
        platform::write_blob_async(
            &format!("{file_hash}.{document_id}.{attempt}.md"),
            markdown.as_bytes(),
        )
        .await
        .map_err(|e| format!("persist manual markdown: {e}"))?;
        let _ = crate::finish_span(
            pool,
            document_id,
            attempt,
            crate::obs::SPAN_DOCREADER,
            crate::obs::STATUS_DONE,
            Some(serde_json::json!({"engine": "manual", "markdown_bytes": markdown.len()})),
        )
        .await;
        return Ok(Some(ConvertedDocument {
            markdown,
            source_units: Vec::new(),
            source_contract: None,
            image_source: String::new(),
        }));
    }
    let prior_spans = document_stage_spans(pool, document_id, attempt).await;
    if let Some(markdown) = reused_markdown(&prior_spans, file_hash, document_id, attempt) {
        let manifest = platform::read_blob(&format!(
            "{file_hash}.{document_id}.{attempt}.manifest.json"
        ))
        .map_err(|e| format!("read persisted parse manifest: {e}"))?;
        let parsed: ParseManifest = serde_json::from_slice(&manifest).map_err(|e| e.to_string())?;
        parsed.verify(&markdown, file_hash, !is_url_document)?;
        tracing::info!(
            document_id = %document_id,
            md_bytes = markdown.len(),
            "parse convert reuse"
        );
        return Ok(Some(ConvertedDocument {
            markdown,
            source_units: parsed.source_units,
            source_contract: parsed.source_contract,
            image_source: reused_image_source(&prior_spans),
        }));
    }
    convert_stored_document(
        pool,
        StoredDocument {
            document_id,
            attempt,
            file_hash,
            file_name,
            ext,
            parser_engine,
            asr_enabled,
            asr_model_id,
            overrides,
            cancel,
        },
    )
    .await
}

struct StoredDocument<'a> {
    document_id: Uuid,
    attempt: i32,
    file_hash: &'a str,
    file_name: &'a str,
    ext: &'a str,
    parser_engine: &'a str,
    asr_enabled: bool,
    asr_model_id: &'a str,
    overrides: Option<&'a crate::ProcessOverrides>,
    cancel: &'a CancellationToken,
}

struct ConvertedDocument {
    markdown: String,
    source_units: Vec<docparser::StructuredSourceUnit>,
    source_contract: Option<docparser::SourceContract>,
    image_source: String,
}

/// Missing parser or ASR configuration is recorded and not retried. Any other
/// docreader error stays retryable.
async fn finish_docreader_error(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    error: &str,
) -> Result<Option<ConvertedDocument>, String> {
    if error == docparser::ASR_NOT_CONFIGURED || error == docparser::NOT_CONFIGURED {
        fail_pipeline(
            pool,
            document_id,
            attempt,
            crate::obs::SPAN_DOCREADER,
            error,
        )
        .await?;
        return Ok(None);
    }
    fail_stage_retryable(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_DOCREADER,
        error,
    )
    .await
    .map(|()| None)
}

/// Parse stored bytes through docreader. Manual and reused markdown never reach here.
///
/// `Ok(None)` means a terminal configuration failure was recorded and the worker
/// must not retry. Retryable failures stay `Err`.
async fn convert_stored_document(
    pool: &PgPool,
    job: StoredDocument<'_>,
) -> Result<Option<ConvertedDocument>, String> {
    let StoredDocument {
        document_id,
        attempt,
        file_hash,
        file_name,
        ext,
        parser_engine,
        asr_enabled,
        asr_model_id,
        overrides,
        cancel,
    } = job;
    let bytes = platform::read_blob(file_hash).map_err(|e| e.to_string())?;
    let (is_url, url) = parse_stored_url(&bytes);
    let engine = docparser::resolve_engine(parser_engine, ext, is_url);
    let _ = crate::start_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_DOCREADER,
        Some(crate::obs::ROOT_NAME),
        Some(serde_json::json!({"engine": engine, "file": file_name})),
    )
    .await;
    if engine == "docreader" && docparser::reader_addr().is_none() {
        fail_pipeline(
            pool,
            document_id,
            attempt,
            crate::obs::SPAN_DOCREADER,
            docparser::NOT_CONFIGURED,
        )
        .await?;
        return Ok(None);
    }
    let result = match read_stored_content(
        pool,
        StoredRead {
            document_id,
            attempt,
            file_name,
            ext,
            parser_engine,
            asr_enabled,
            asr_model_id,
            overrides,
            cancel,
            is_url,
            url: &url,
            bytes,
        },
    )
    .await?
    {
        StoredContent::Recorded(stopped) => return Ok(stopped),
        StoredContent::Parsed(result) => result,
    };
    publish_converted_read(
        pool,
        PublishedRead {
            document_id,
            attempt,
            file_hash,
            engine,
            is_url,
            result,
        },
    )
    .await
}

struct StoredRead<'a> {
    document_id: Uuid,
    attempt: i32,
    file_name: &'a str,
    ext: &'a str,
    parser_engine: &'a str,
    asr_enabled: bool,
    asr_model_id: &'a str,
    overrides: Option<&'a crate::ProcessOverrides>,
    cancel: &'a CancellationToken,
    is_url: bool,
    url: &'a str,
    bytes: Vec<u8>,
}

/// A finished read, or a stop already written on the docreader span.
enum StoredContent {
    Parsed(docparser::ReadResult),
    Recorded(Option<ConvertedDocument>),
}

/// Docreader, then ASR when the file is audio.
/// Configuration stops are recorded. Every other docreader or ASR failure stays retryable.
async fn read_stored_content(pool: &PgPool, read: StoredRead<'_>) -> Result<StoredContent, String> {
    let StoredRead {
        document_id,
        attempt,
        file_name,
        ext,
        parser_engine,
        asr_enabled,
        asr_model_id,
        overrides,
        cancel,
        is_url,
        url,
        bytes,
    } = read;
    let engine_overrides = overrides
        .map(|o| o.parser_engine_overrides.clone())
        .unwrap_or_default();
    let mut result = match docparser::convert_with_cancel(
        docparser::ConvertInput {
            engine: parser_engine,
            file_name,
            file_type: ext,
            is_url,
            bytes: if is_url { Vec::new() } else { bytes },
            url,
            title: file_name,
            overrides: &engine_overrides,
        },
        cancel,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            return fail_stage_retryable(
                pool,
                document_id,
                attempt,
                crate::obs::SPAN_DOCREADER,
                &error.0,
            )
            .await
            .map(|()| StoredContent::Recorded(None));
        }
    };
    if !result.error.is_empty() {
        return finish_docreader_error(pool, document_id, attempt, &result.error)
            .await
            .map(StoredContent::Recorded);
    }
    if !result.is_audio {
        return Ok(StoredContent::Parsed(result));
    }
    let settings = docparser::AsrSettings::from_version(asr_enabled, asr_model_id);
    result = match docparser::apply_asr(result, file_name, &settings).await {
        Ok(result) => result,
        Err(error) => {
            return fail_stage_retryable(
                pool,
                document_id,
                attempt,
                crate::obs::SPAN_DOCREADER,
                &error,
            )
            .await
            .map(|()| StoredContent::Recorded(None));
        }
    };
    if !result.error.is_empty() {
        return finish_docreader_error(pool, document_id, attempt, &result.error)
            .await
            .map(StoredContent::Recorded);
    }
    Ok(StoredContent::Parsed(result))
}

struct PublishedRead<'a> {
    document_id: Uuid,
    attempt: i32,
    file_hash: &'a str,
    engine: &'a str,
    is_url: bool,
    result: docparser::ReadResult,
}

/// Rewrite images, reject a changed source digest, then store the manifest and markdown.
/// The docreader span closes only after both blobs are written.
async fn publish_converted_read(
    pool: &PgPool,
    published: PublishedRead<'_>,
) -> Result<Option<ConvertedDocument>, String> {
    let PublishedRead {
        document_id,
        attempt,
        file_hash,
        engine,
        is_url,
        mut result,
    } = published;
    tracing::info!(
        document_id = %document_id,
        parser = result.metadata.get("parser").map(String::as_str).unwrap_or(engine),
        md_bytes = result.markdown.len(),
        images = result.images.len(),
        anydoc_fallback = result.metadata.get("anydoc_fallback").map(String::as_str).unwrap_or("-"),
        "parse convert done"
    );
    // D3: keep structured units before markdown is rewritten/consumed.
    let (rewritten, contract) = match persist_and_rewrite_images(&result).await {
        Ok(output) => output,
        Err(error) => {
            return fail_stage_retryable(
                pool,
                document_id,
                attempt,
                crate::obs::SPAN_DOCREADER,
                &error,
            )
            .await
            .map(|()| None);
        }
    };
    if !is_url
        && contract
            .as_ref()
            .is_some_and(|c| c.document_revision != file_hash)
    {
        return fail_stage_retryable(
            pool,
            document_id,
            attempt,
            crate::obs::SPAN_DOCREADER,
            "source digest differs from original document",
        )
        .await
        .map(|()| None);
    }
    let persisted = ParseManifest {
        source_units: std::mem::take(&mut result.structured_source_units),
        source_contract: contract,
    };
    let manifest = serde_json::to_vec(&persisted).map_err(|e| e.to_string())?;
    let ParseManifest {
        source_units,
        source_contract,
    } = persisted;
    result.markdown = rewritten;
    platform::write_blob_async(
        &format!("{file_hash}.{document_id}.{attempt}.manifest.json"),
        &manifest,
    )
    .await
    .map_err(|e| format!("persist parse manifest: {e}"))?;
    platform::write_blob_async(
        &format!("{file_hash}.{document_id}.{attempt}.md"),
        result.markdown.as_bytes(),
    )
    .await
    .map_err(|e| format!("persist converted markdown: {e}"))?;
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::SPAN_DOCREADER,
        crate::obs::STATUS_DONE,
        Some(serde_json::json!({
            "engine": engine,
            "markdown_bytes": result.markdown.len(),
            "parser": result.metadata.get("parser"),
            "anydoc_version": result.metadata.get("anydoc_version"),
            "source_format": result.metadata.get("source_format"),
            "anydoc_fallback": result.metadata.get("anydoc_fallback"),
            "image_source_type": result.metadata.get("image_source_type"),
        })),
    )
    .await;
    let image_source = result
        .metadata
        .get("image_source_type")
        .cloned()
        .unwrap_or_default();
    Ok(Some(ConvertedDocument {
        markdown: result.markdown,
        source_units,
        source_contract,
        image_source,
    }))
}

/// A missing document is not aborted. A status read error stays an error.
async fn document_was_aborted(pool: &PgPool, document_id: Uuid) -> Result<bool, String> {
    Ok(crate::document_parse_status(pool, document_id)
        .await
        .map_err(|error| error.to_string())?
        .is_some_and(crate::ParseStatus::is_aborted))
}

async fn stage_and_embed(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    chunks: &[crate::Chunk],
    vector_on: bool,
    keyword_on: bool,
    title: &str,
) -> Result<PersistIndexResult, String> {
    if document_was_aborted(pool, document_id).await? {
        return Ok(PersistIndexResult::Aborted);
    }
    let kept = crate::index::keep_nonempty_chunks(chunks.to_vec());
    if !crate::workflow::stage_index(
        pool,
        document_id,
        attempt,
        &kept,
        &[],
        crate::workflow::StagedIndex::Chunks,
    )
    .await?
    {
        return Ok(PersistIndexResult::Aborted);
    }
    persist_document_embeddings(
        pool,
        document_id,
        attempt,
        &kept,
        vector_on,
        keyword_on,
        title,
    )
    .await
}

async fn persist_document_embeddings(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    chunks: &[crate::Chunk],
    vector_on: bool,
    keyword_on: bool,
    title: &str,
) -> Result<PersistIndexResult, String> {
    if document_was_aborted(pool, document_id).await? {
        return Ok(PersistIndexResult::Aborted);
    }
    if vector_on {
        let version_id: Uuid =
            sqlx::query_scalar("SELECT product_version_id FROM knowledge_documents WHERE id = $1")
                .bind(document_id)
                .fetch_one(pool)
                .await
                .map_err(|e| e.to_string())?;
        crate::freeze_version_embedding_model(pool, version_id).await?;
    }
    let embeddings = crate::index::index_chunks(chunks, title, vector_on, keyword_on)?;
    if document_was_aborted(pool, document_id).await? {
        return Ok(PersistIndexResult::Aborted);
    }
    if !crate::workflow::stage_index(
        pool,
        document_id,
        attempt,
        chunks,
        &embeddings,
        crate::workflow::StagedIndex::Embeddings,
    )
    .await?
    {
        return Ok(PersistIndexResult::Aborted);
    }
    sqlx::query("UPDATE knowledge_documents SET processed_at=now(),updated_at=now() WHERE id=$1 AND attempt=$2 AND parse_status='processing'")
        .bind(document_id).bind(attempt).execute(pool).await.map_err(|e|e.to_string())?;
    let text_count = chunks.iter().filter(|c| c.chunk_type == "text").count();
    Ok(PersistIndexResult::Written { text_count })
}

async fn document_stage_spans(pool: &PgPool, document_id: Uuid, attempt: i32) -> Vec<crate::Span> {
    crate::list_spans_attempt(pool, document_id, attempt)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| r.into_span())
        .collect()
}

fn reused_image_source(spans: &[crate::Span]) -> String {
    let Some(span) = spans.iter().find(|s| s.name == crate::obs::SPAN_DOCREADER) else {
        return String::new();
    };
    image_source_from_docreader_output(span.output.as_ref())
}

pub fn image_source_from_docreader_output(output: Option<&serde_json::Value>) -> String {
    let Some(v) = output else {
        return String::new();
    };
    if let Some(t) = v
        .get("image_source_type")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
    {
        return t.to_string();
    }
    if v.get("anydoc_fallback").and_then(|x| x.as_str()) == Some("scanned_pdf") {
        return "scanned_pdf".into();
    }
    String::new()
}

fn reused_markdown(
    spans: &[crate::Span],
    file_hash: &str,
    document_id: Uuid,
    attempt: i32,
) -> Option<String> {
    if !crate::obs::stage_satisfied(spans, crate::obs::SPAN_DOCREADER) {
        return None;
    }
    let bytes = platform::read_blob(&format!("{file_hash}.{document_id}.{attempt}.md")).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn parse_stored_url(bytes: &[u8]) -> (bool, String) {
    let text = String::from_utf8_lossy(bytes);
    let t = text.trim();
    let Some(rest) = t.strip_prefix("url:") else {
        return (false, String::new());
    };
    if rest.starts_with("http://") || rest.starts_with("https://") {
        (true, rest.to_string())
    } else {
        (false, String::new())
    }
}

async fn persist_and_rewrite_images(
    result: &docparser::ReadResult,
) -> Result<(String, Option<docparser::SourceContract>), String> {
    let (markdown, blobs, contract) = docparser::rewrite_images_with_contract(result)
        .await
        .map_err(|e| e.0)?;
    let rewritten = markdown.clone();
    persist_image_work(move || store_rewritten_images(markdown, blobs)).await?;
    Ok((rewritten, contract))
}

/// Write owned image blobs, then verify every `objects/` Markdown target.
/// A parser reference that is already an object key is checked the same way,
/// before the caller publishes the Markdown.
fn store_rewritten_images(markdown: String, blobs: Vec<(String, Vec<u8>)>) -> Result<(), String> {
    for (hash, data) in blobs {
        platform::write_blob(&hash, &data)
            .map_err(|e| format!("persist required image {hash}: {e}"))?;
    }
    verify_owned_markdown_images(&markdown)
}

fn verify_owned_markdown_images(markdown: &str) -> Result<(), String> {
    for key in crate::enrichment::markdown_image_keys(markdown) {
        let Some(hash) = key.strip_prefix("objects/") else {
            continue;
        };
        let bytes = platform::read_blob(hash)
            .map_err(|e| format!("required image {hash} unavailable: {e}"))?;
        if platform::sha256_hex(&bytes) != hash {
            return Err(format!("required image {hash} digest mismatch"));
        }
    }
    Ok(())
}

async fn persist_image_work(
    work: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("join required image persistence: {e}"))?
}

/// Close the failed stage span and cancel stages waiting on it.
/// The caller still records the document attempt: a retryable failure returns
/// the error, and a terminal failure also closes the root span without returning it.
async fn close_failed_stage(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    stage: &str,
    message: &str,
) {
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        stage,
        crate::obs::STATUS_FAILED,
        Some(serde_json::json!({"error": message})),
    )
    .await;
    let _ = crate::cancel_dependent_stages(pool, document_id, attempt, stage).await;
}

async fn fail_stage_retryable(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    stage: &str,
    message: &str,
) -> Result<(), String> {
    close_failed_stage(pool, document_id, attempt, stage, message).await;
    crate::workflow::update_status(
        pool,
        document_id,
        attempt,
        crate::ParseStatus::Failed,
        message,
    )
    .await?;
    tracing::error!(document_id = %document_id, stage, error = %message, "parse stage fail");
    Err(message.into())
}

async fn fail_pipeline(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    stage: &str,
    message: &str,
) -> Result<(), String> {
    close_failed_stage(pool, document_id, attempt, stage, message).await;
    let _ = crate::finish_span(
        pool,
        document_id,
        attempt,
        crate::obs::ROOT_NAME,
        crate::obs::STATUS_FAILED,
        Some(serde_json::json!({"error": message})),
    )
    .await;
    tracing::error!(document_id = %document_id, stage, error = %message, "parse stage fail");
    fail_now(pool, document_id, attempt, message).await
}

pub async fn fail_now(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
    message: &str,
) -> Result<(), String> {
    crate::workflow::update_status(
        pool,
        document_id,
        attempt,
        crate::ParseStatus::Failed,
        message,
    )
    .await?;
    Ok(())
}

pub async fn run_kb_delete(pool: &PgPool, product_version_id: Uuid) -> Result<(), String> {
    let _ = crate::cancel_active_docs_for_versions(pool, &[product_version_id]).await;
    for document_id in live_version_documents(pool, product_version_id).await? {
        crate::set_parse_status(pool, document_id, crate::ParseStatus::Deleting, "")
            .await
            .map_err(|e| e.to_string())?;
        crate::pipeline::run_list_delete(pool, document_id).await?;
    }
    archive_deleted_version(pool, product_version_id).await?;
    if let Some(product_id) = version_product_id(pool, product_version_id).await? {
        let _ = crate::delete_empty_product(pool, product_id).await;
    }
    Ok(())
}

/// Documents still attached to the version, including ones not yet marked deleting.
async fn live_version_documents(
    pool: &PgPool,
    product_version_id: Uuid,
) -> Result<Vec<Uuid>, String> {
    sqlx::query_scalar(
        "SELECT id FROM knowledge_documents WHERE product_version_id = $1 AND deleted_at IS NULL",
    )
    .bind(product_version_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())
}

/// Archive the version and stop it being any product's current version.
async fn archive_deleted_version(pool: &PgPool, product_version_id: Uuid) -> Result<(), String> {
    sqlx::query(
        "UPDATE knowledge_product_versions SET status = 'archived', deleted_at = now(), updated_at = now()
         WHERE id = $1",
    )
    .bind(product_version_id)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "UPDATE knowledge_products SET current_version_id = NULL WHERE current_version_id = $1",
    )
    .bind(product_version_id)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

async fn version_product_id(
    pool: &PgPool,
    product_version_id: Uuid,
) -> Result<Option<Uuid>, String> {
    sqlx::query_scalar("SELECT product_id FROM knowledge_product_versions WHERE id = $1")
        .bind(product_version_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())
}

struct PendingReparse {
    version_id: Uuid,
    manual: bool,
    passages: Vec<String>,
}

/// A still-pending live row. Completed, failed, or removed attempts are ignored
/// so a delayed envelope cannot retract a generation that already published.
async fn pending_reparse(
    pool: &PgPool,
    document_id: Uuid,
    attempt: i32,
) -> Result<Option<PendingReparse>, String> {
    let row: Option<(Uuid, String, Option<serde_json::Value>)> = sqlx::query_as(
        "SELECT product_version_id, document_kind AS type, source_passages
           FROM knowledge_documents
          WHERE id = $1
            AND attempt = $2
            AND parse_status = 'pending'
            AND deleted_at IS NULL",
    )
    .bind(document_id)
    .bind(attempt)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?;
    let Some((version_id, kind, source)) = row else {
        return Ok(None);
    };
    Ok(Some(PendingReparse {
        version_id,
        manual: kind == "manual",
        passages: stored_reparse_passages(source)?,
    }))
}

/// JSON null and SQL NULL are no supplied passages. Any other non-array is an error.
fn stored_reparse_passages(source: Option<serde_json::Value>) -> Result<Vec<String>, String> {
    Ok(source
        .filter(|value| !value.is_null())
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| error.to_string())?
        .unwrap_or_default())
}

/// Reparse publication is owned by the fresh attempt's durable conversion
/// obligation. A delayed reparse envelope must never retract newly built data.
pub async fn run_reparse(pool: &PgPool, document_id: Uuid, attempt: i32) -> Result<(), String> {
    let Some(pending) = pending_reparse(pool, document_id, attempt).await? else {
        return Ok(());
    };
    crate::workflow::put(
        pool,
        document_id,
        pending.version_id,
        attempt,
        crate::workflow::Work::Convert {
            passages: pending.passages,
            manual: pending.manual,
        },
    )
    .await?;
    crate::workflow::dispatch(pool).await?;
    Ok(())
}

#[cfg(test)]
mod version_index_opts_tests {
    use super::version_index_opts_from;

    #[test]
    fn missing_and_mistyped_fields_keep_defaults() {
        let opts = version_index_opts_from(&serde_json::json!({}), &serde_json::json!({}));
        assert_eq!(opts.size, 512);
        assert_eq!(opts.overlap, 80);
        assert_eq!(opts.strategy, "auto");
        assert!(!opts.parent_child);
        assert_eq!(opts.parent_size, 0);
        assert_eq!(opts.child_size, 0);
        assert!(opts.separators.is_empty());
        assert_eq!(opts.token_limit, 0);
        assert!(opts.languages.is_empty());
        assert!(opts.vector);
        assert!(opts.keyword);

        let mistyped = version_index_opts_from(
            &serde_json::json!({
                "chunk_size": "big",
                "strategy": 3,
                "separators": "\n",
                "languages": ["zh", 1, "en"]
            }),
            &serde_json::json!({"vector": "yes", "keyword": null}),
        );
        assert_eq!(mistyped.size, 512);
        assert_eq!(mistyped.strategy, "auto");
        assert!(mistyped.separators.is_empty());
        assert_eq!(mistyped.languages, ["zh", "en"]);
        assert!(mistyped.vector);
        assert!(mistyped.keyword);
    }

    #[test]
    fn present_fields_override_defaults_including_empty_strategy() {
        let opts = version_index_opts_from(
            &serde_json::json!({
                "chunk_size": 100,
                "chunk_overlap": 10,
                "strategy": "",
                "enable_parent_child": true,
                "parent_chunk_size": 2000,
                "child_chunk_size": 200,
                "separators": ["\n\n"],
                "token_limit": 30,
                "languages": []
            }),
            &serde_json::json!({"vector": false, "keyword": false}),
        );
        assert_eq!(opts.size, 100);
        assert_eq!(opts.overlap, 10);
        assert_eq!(opts.strategy, "");
        assert!(opts.parent_child);
        assert_eq!(opts.parent_size, 2000);
        assert_eq!(opts.child_size, 200);
        assert_eq!(opts.separators, ["\n\n"]);
        assert_eq!(opts.token_limit, 30);
        assert!(opts.languages.is_empty());
        assert!(!opts.vector);
        assert!(!opts.keyword);
    }
}

#[cfg(test)]
mod persistence_fault_tests {
    #[tokio::test]
    async fn required_image_write_and_join_failures_are_not_acknowledged() {
        let write = super::persist_image_work(|| Err("injected object write failure".into())).await;
        assert_eq!(write.unwrap_err(), "injected object write failure");
        let join = super::persist_image_work(|| panic!("injected object worker panic")).await;
        assert!(
            join.unwrap_err()
                .contains("join required image persistence")
        );
    }
}
