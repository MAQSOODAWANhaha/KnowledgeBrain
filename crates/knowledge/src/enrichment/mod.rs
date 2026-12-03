//! summary / question / multimodal. Never fail parent parse_status.

mod chat;
mod language;
mod ocr;
mod oriented_image;
mod pending;
mod prompts;
mod regions;
mod summary;

pub use chat::{
    ChatMessage, WIKI_LLM_MAX_ATTEMPTS, WIKI_LLM_MAX_TOKENS, attempt_superseded, chat_complete,
    chat_complete_limited, chat_complete_turn, chat_complete_turn_with_format,
    chat_complete_turn_with_format_once, chat_complete_turn_with_format_once_async,
    chat_complete_wiki, chat_http_configured, chat_messages, chat_messages_limited,
    chat_tools_turn, chat_tools_turn_with_format, chat_tools_turn_with_format_once,
    sample_long_content,
};
pub use language::{infer_output_language, language_for_document_parts, normalize_language_tag};
pub use ocr::sanitize_ocr_text;
pub use pending::{
    decr_pending, decr_pending_count, pending_count, pending_key, set_pending, set_pending_count,
};
pub use prompts::{OCR_PROMPT, OCR_SCANNED_PDF_PROMPT, caption_prompt, ocr_prompt};
pub use summary::{
    COLUMN_DESCRIPTIONS_PROMPT, IMAGE_DOMINATED_RUNES, MIN_SUMMARY_RUNES, SUMMARY_PROMPT,
    TABLE_DESCRIPTION_PROMPT, append_custom_instructions, real_text_rune_count,
    render_questions_prompt, render_summary_prompt, render_table_prompt, surrounding_context,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionOutcome {
    Done,
    Superseded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryOutcome {
    Done,
    Superseded,
}

use crate::job::DocJob;
use crate::{Chunk, SummaryStatus};
use uuid::Uuid;

pub const SUMMARY_MAX_INPUT: usize = 24 * 1024;

pub fn generate_summary_on_job(
    job: &mut DocJob,
    job_attempt: i32,
    fallback: bool,
) -> Result<SummaryOutcome, String> {
    let doc = job.document.clone();
    if attempt_superseded(doc.attempt, job_attempt) {
        return Ok(SummaryOutcome::Superseded);
    }
    if doc.parse_status.is_aborted() {
        job.finalize_subtask();
        return Ok(SummaryOutcome::Done);
    }
    let version = job.version.clone();
    job.document.summary_status = SummaryStatus::Processing;
    let source = summary_source(job);
    if real_text_rune_count(&source.body) < MIN_SUMMARY_RUNES {
        return Ok(reject_short_summary(job));
    }
    let SummaryText::Ready(summary) = summary_text(job, &source, &version, fallback)? else {
        return Ok(SummaryOutcome::Done);
    };
    write_summary_chunk(job, &doc, &version, summary, source.parent_id)?;
    Ok(SummaryOutcome::Done)
}

struct SummarySource {
    parent_id: Option<Uuid>,
    texts: Vec<Chunk>,
    body: String,
}

enum SummaryText {
    Ready(String),
    Finished,
}

fn summary_source(job: &DocJob) -> SummarySource {
    let mut texts: Vec<_> = job
        .chunks
        .values()
        .filter(|c| c.chunk_type == "text")
        .cloned()
        .collect();
    texts.sort_by_key(|c| c.start_at);
    let body = summary_body(job, &texts);
    SummarySource {
        parent_id: texts.first().map(|c| c.id),
        texts,
        body,
    }
}

/// Sampled text in start order. Image OCR and captions are appended only when
/// that sample is shorter than an image-dominated document.
fn summary_body(job: &DocJob, texts: &[Chunk]) -> String {
    let mut body = sample_long_content(&assemble_by_start_at(texts), SUMMARY_MAX_INPUT);
    if real_text_rune_count(&body) < IMAGE_DOMINATED_RUNES {
        body.push_str(&image_summary_lines(job));
        body = sample_long_content(&body, SUMMARY_MAX_INPUT);
    }
    body
}

fn image_summary_lines(job: &DocJob) -> String {
    job.chunks
        .values()
        .filter(|c| matches!(c.chunk_type.as_str(), "image_ocr" | "image_caption"))
        .map(|c| {
            if c.chunk_type == "image_ocr" {
                format!("<image_ocr>{}</image_ocr>", c.content)
            } else {
                format!("<image_caption>{}</image_caption>", c.content)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn summary_text(
    job: &mut DocJob,
    source: &SummarySource,
    version: &crate::ProductVersion,
    fallback: bool,
) -> Result<SummaryText, String> {
    let document_id = job.document.id;
    let language = language_for_job(job);
    tracing::info!(%document_id, language = %language, "summary language");
    let system = render_summary_prompt(&language);
    let user = format!("Output language: {language}\n\n{}", source.body);
    match chat::chat_complete(&system, &user, &version.summary_model_id) {
        Ok(summary) if !summary.trim().is_empty() => Ok(SummaryText::Ready(summary)),
        other => summary_text_fallback(job, source, version, fallback, other),
    }
}

fn summary_text_fallback(
    job: &mut DocJob,
    source: &SummarySource,
    version: &crate::ProductVersion,
    fallback: bool,
    other: Result<String, String>,
) -> Result<SummaryText, String> {
    if fallback {
        let stem: String = source
            .texts
            .first()
            .map(|c| c.content.chars().take(500).collect())
            .unwrap_or_default();
        if real_text_rune_count(&stem) < MIN_SUMMARY_RUNES {
            reject_short_summary(job);
            return Ok(SummaryText::Finished);
        }
        return Ok(SummaryText::Ready(stem));
    }
    if chat_http_configured() && version.summary_model_id != "stub-chat" {
        return Err(other.err().unwrap_or_else(|| "chat empty".into()));
    }
    finish_unconfigured_summary(job);
    Ok(SummaryText::Finished)
}

/// Text was too short to summarize, so any previous description is cleared.
fn reject_short_summary(job: &mut DocJob) -> SummaryOutcome {
    job.document.description.clear();
    job.document.summary_status = SummaryStatus::Failed;
    job.finalize_subtask();
    SummaryOutcome::Done
}

/// Chat is not configured. Stop without replacing the existing description.
fn finish_unconfigured_summary(job: &mut DocJob) {
    job.document.summary_status = SummaryStatus::Failed;
    job.finalize_subtask();
}

fn write_summary_chunk(
    job: &mut DocJob,
    doc: &crate::Document,
    version: &crate::ProductVersion,
    summary: String,
    parent_id: Option<Uuid>,
) -> Result<(), String> {
    drop_prior_summary_chunks_job(job);
    job.document.description = summary.clone();
    job.document.summary_status = SummaryStatus::Completed;
    let chunk = Chunk {
        id: Uuid::new_v4(),
        document_id: doc.id,
        product_version_id: doc.product_version_id,
        chunk_type: "summary".into(),
        content: summary.clone(),
        context_header: String::new(),
        start_at: 0,
        end_at: summary.chars().count() as i32,
        parent_chunk_id: parent_id,
        generated_questions: Vec::new(),
        source_locator: None,
    };
    crate::index::index_one_in(
        &mut job.embeddings,
        &chunk,
        &doc.title,
        version.vector_enabled,
        version.keyword_enabled,
    )?;
    job.chunks.insert(chunk.id, chunk);
    job.finalize_subtask();
    Ok(())
}

fn language_for_job(job: &DocJob) -> String {
    language_for_document_parts(
        &job.document.title,
        &job.version.chunk_languages,
        &job.chunks,
    )
}

fn drop_prior_summary_chunks_job(job: &mut DocJob) {
    drop_job_chunks(job, |chunk| chunk.chunk_type == "summary");
}

/// Ids are collected before mutation. The embedding map uses the same ids.
fn drop_job_chunks(job: &mut DocJob, drop: impl Fn(&Chunk) -> bool) {
    let ids: Vec<Uuid> = job
        .chunks
        .values()
        .filter(|chunk| drop(chunk))
        .map(|chunk| chunk.id)
        .collect();
    for id in ids {
        job.chunks.remove(&id);
        job.embeddings.remove(&id);
    }
}

fn assemble_by_start_at(chunks: &[Chunk]) -> String {
    let mut out = String::new();
    for c in chunks {
        let start = (c.start_at.max(0) as usize).min(out.chars().count());
        let prefix: String = out.chars().take(start).collect();
        out = format!("{}{}", prefix, c.content);
    }
    out
}

pub fn generate_questions_on_job(
    job: &mut DocJob,
    chunk_ids: &[Uuid],
    prev_ids: &[Option<Uuid>],
    next_ids: &[Option<Uuid>],
    job_attempt: i32,
) -> Result<QuestionOutcome, String> {
    let doc = job.document.clone();
    if attempt_superseded(doc.attempt, job_attempt) {
        return Ok(QuestionOutcome::Superseded);
    }
    if doc.parse_status.is_aborted() {
        job.finalize_subtask();
        return Ok(QuestionOutcome::Done);
    }
    let version = job.version.clone();
    drop_prior_question_chunks_job(job, chunk_ids);
    let want = version.question_count();
    let language = language_for_job(job);
    tracing::info!(document_id = %doc.id, language = %language, "question language");
    for (index, chunk_id) in chunk_ids.iter().enumerate() {
        let Some(mut chunk) = text_chunk_for_questions(&job.chunks, *chunk_id) else {
            continue;
        };
        let context = question_neighbor_context(
            &job.chunks,
            &chunk,
            prev_ids.get(index).and_then(|id| *id),
            next_ids.get(index).and_then(|id| *id),
        );
        let Some(questions) =
            question_lines(&chunk, &doc.title, &version, &language, &context, want)
        else {
            continue;
        };
        write_question_chunks(job, &doc, &version, &mut chunk, &questions)?;
        job.chunks.insert(*chunk_id, chunk);
    }
    job.finalize_subtask();
    Ok(QuestionOutcome::Done)
}

fn text_chunk_for_questions(
    chunks: &std::collections::HashMap<Uuid, Chunk>,
    chunk_id: Uuid,
) -> Option<Chunk> {
    let chunk = chunks.get(&chunk_id).cloned()?;
    (chunk.chunk_type == "text" && !chunk.content.trim().is_empty()).then_some(chunk)
}

fn question_neighbor_context(
    chunks: &std::collections::HashMap<Uuid, Chunk>,
    chunk: &Chunk,
    prev_id: Option<Uuid>,
    next_id: Option<Uuid>,
) -> String {
    let prev = neighbor_content_in(chunks, prev_id, chunk, NeighborSide::Previous);
    let next = neighbor_content_in(chunks, next_id, chunk, NeighborSide::Next);
    surrounding_context(&prev, &next)
}

/// `None` leaves the chunk unchanged. A configured chat model that fails or
/// returns no lines must not be replaced by the local question templates.
fn question_lines(
    chunk: &Chunk,
    title: &str,
    version: &crate::ProductVersion,
    language: &str,
    context: &str,
    want: usize,
) -> Option<Vec<String>> {
    let prompt = append_custom_instructions(
        &render_questions_prompt(title, &chunk.content, want, language, context),
        &version.question_custom_instructions,
        "question_generation",
    );
    let raw = match chat::chat_complete(
        &prompt,
        &format!("Output language: {language}\n\n{}", chunk.content),
        &version.summary_model_id,
    ) {
        Ok(text) => text,
        Err(_) if question_model_is_live(version) => return None,
        Err(_) => String::new(),
    };
    let parsed = summary::parse_question_lines(&raw, want);
    if !parsed.is_empty() {
        return Some(parsed);
    }
    if question_model_is_live(version) {
        return None;
    }
    let stem: String = chunk.content.chars().take(40).collect();
    Some(fallback_questions(&stem, want))
}

fn question_model_is_live(version: &crate::ProductVersion) -> bool {
    chat_http_configured() && version.summary_model_id != "stub-chat"
}

fn write_question_chunks(
    job: &mut DocJob,
    doc: &crate::Document,
    version: &crate::ProductVersion,
    parent: &mut Chunk,
    questions: &[String],
) -> Result<(), String> {
    parent.generated_questions = questions.to_vec();
    for question in questions {
        let chunk = Chunk {
            id: Uuid::new_v4(),
            document_id: doc.id,
            product_version_id: doc.product_version_id,
            chunk_type: "question".into(),
            content: question.clone(),
            context_header: String::new(),
            start_at: 0,
            end_at: question.chars().count() as i32,
            parent_chunk_id: Some(parent.id),
            generated_questions: Vec::new(),
            source_locator: None,
        };
        crate::index::index_one_in(
            &mut job.embeddings,
            &chunk,
            &doc.title,
            version.vector_enabled,
            version.keyword_enabled,
        )?;
        job.chunks.insert(chunk.id, chunk);
    }
    Ok(())
}

/// Which side of a text chunk supplies question context.
enum NeighborSide {
    /// Latest root text that ends at or before this chunk.
    Previous,
    /// Earliest root text that starts at or after this chunk.
    Next,
}

/// Hinted text wins, whatever its chunk type. Without a hint, only another root
/// text chunk on this side is used. A missing side is an empty string.
fn neighbor_content_in(
    chunks: &std::collections::HashMap<Uuid, Chunk>,
    hinted: Option<Uuid>,
    chunk: &Chunk,
    side: NeighborSide,
) -> String {
    if let Some(id) = hinted
        && let Some(neighbor) = chunks.get(&id)
    {
        return neighbor.content.clone();
    }
    let candidates = chunks.values().filter(|other| {
        other.document_id == chunk.document_id
            && other.chunk_type == "text"
            && other.parent_chunk_id.is_none()
            && other.id != chunk.id
    });
    let chosen = match side {
        NeighborSide::Previous => candidates
            .filter(|other| other.end_at <= chunk.start_at)
            .max_by_key(|other| other.end_at),
        NeighborSide::Next => candidates
            .filter(|other| other.start_at >= chunk.end_at)
            .min_by_key(|other| other.start_at),
    };
    chosen
        .map(|other| other.content.clone())
        .unwrap_or_default()
}

fn drop_prior_question_chunks_job(job: &mut DocJob, parent_ids: &[Uuid]) {
    drop_job_chunks(job, |chunk| {
        (chunk.chunk_type == "question"
            || (chunk.chunk_type == "text" && chunk.generated_questions.is_empty()))
            && chunk
                .parent_chunk_id
                .is_some_and(|parent| parent_ids.contains(&parent))
    });
}

fn fallback_questions(stem: &str, want: usize) -> Vec<String> {
    const TEMPLATES: [&str; 3] = ["How to {s}?", "What is {s}?", "Why does {s}?"];
    (0..want)
        .map(|i| TEMPLATES[i % TEMPLATES.len()].replace("{s}", stem))
        .collect()
}

/// OCR/caption + index. DECR `multimodal:pending` after the caller persists.
pub fn process_image_on_job(
    job: &mut DocJob,
    image_key: &str,
    image_source_type: &str,
    enable_ocr: bool,
    enable_caption: bool,
) -> Result<(), String> {
    let doc = job.document.clone();
    if doc.parse_status.is_aborted() {
        return Ok(());
    }
    let version = job.version.clone();
    let parent = parent_text_chunk_job(job, image_key);
    let locations = image_evidence_locations(job, image_key);
    // Read cached lanes before replacing them. A serde failure writes nothing.
    let lanes = image_lane_outputs(
        job,
        image_key,
        image_source_type,
        enable_ocr,
        enable_caption,
    )?;
    drop_prior_image_chunks_job(job, image_key);
    write_image_lane_chunks(
        job,
        ImageLaneChunks {
            document_id: doc.id,
            product_version_id: doc.product_version_id,
            title: &doc.title,
            vector_enabled: version.vector_enabled,
            keyword_enabled: version.keyword_enabled,
            image_key,
            parent,
            locations,
            ocr_provenance: lanes.ocr_provenance,
            parts: lanes.parts,
        },
    )?;
    if lanes.errors.is_empty() {
        Ok(())
    } else {
        Err(lanes.errors.join("; "))
    }
}

/// Distinct physical occurrences of one image, ordered by page then byte offset.
fn image_evidence_locations(job: &DocJob, image_key: &str) -> Vec<serde_json::Value> {
    let mut locations: Vec<_> = job
        .chunks
        .values()
        .filter(|c| c.chunk_type == "text")
        .flat_map(|c| crate::chunker::evidence_locations(c.source_locator.as_ref()))
        .filter(|location| location["image_object_ref"].as_str() == Some(image_key))
        .cloned()
        .collect();
    // A table-sized window may intersect the same image occurrence as its neighbor.
    locations.sort_by_key(|loc| {
        (
            loc["physical"]["page_ordinal"].as_u64(),
            loc["start_byte"].as_u64(),
        )
    });
    locations.dedup_by(|a, b| a["unit_id"] == b["unit_id"] && a["start_byte"] == b["start_byte"]);
    locations
}

struct ImageLaneOutput {
    parts: Vec<(&'static str, String)>,
    errors: Vec<String>,
    ocr_provenance: Option<serde_json::Value>,
}

/// OCR, then caption. A cached lane is reused; only missing OCR subdivides the image.
/// Caption failure stays on that lane and is never stored as OCR evidence.
fn image_lane_outputs(
    job: &DocJob,
    image_key: &str,
    image_source_type: &str,
    enable_ocr: bool,
    enable_caption: bool,
) -> Result<ImageLaneOutput, String> {
    let language = language_for_job(job);
    let base = vlm_base_url();
    let mut parts = Vec::new();
    let mut errors = Vec::new();
    let mut ocr_provenance = job
        .chunks
        .values()
        .find(|c| c.context_header == image_key && c.chunk_type == "image_ocr")
        .and_then(|c| c.source_locator.as_ref())
        .and_then(|v| v.get("ocr_provenance"))
        .cloned();
    for (enabled, kind, prompt) in [
        (
            enable_ocr,
            "image_ocr",
            ocr_prompt(image_source_type).to_owned(),
        ),
        (enable_caption, "image_caption", caption_prompt(&language)),
    ] {
        if !enabled {
            continue;
        }
        let cached = job
            .chunks
            .values()
            .find(|c| c.context_header == image_key && c.chunk_type == kind)
            .map(|c| c.content.clone());
        let result = if kind == "image_ocr" && cached.is_none() {
            match recognize_image_regions(image_key, &prompt) {
                Ok(result) => {
                    ocr_provenance =
                        Some(serde_json::to_value(&result).map_err(|e| e.to_string())?);
                    if result.complete {
                        Ok(result.text)
                    } else {
                        if !result.text.is_empty() {
                            parts.push(("image_ocr_partial", result.text));
                        }
                        Err("incomplete required OCR after bounded subdivision".into())
                    }
                }
                Err(error) => Err(error),
            }
        } else {
            cached
                .map(Ok)
                .unwrap_or_else(|| vlm_complete(&base, &prompt, image_key))
        };
        match result {
            Ok(text) => {
                if !text.trim().is_empty() {
                    parts.push((kind, text));
                } else if kind == "image_ocr" {
                    errors.push("ocr_error: complete OCR returned no literal text".to_string());
                }
            }
            Err(error) => errors.push(format!("{kind}_error: {error}")),
        }
    }
    Ok(ImageLaneOutput {
        parts,
        errors,
        ocr_provenance,
    })
}

struct ImageLaneChunks<'a> {
    document_id: Uuid,
    product_version_id: Uuid,
    title: &'a str,
    vector_enabled: bool,
    keyword_enabled: bool,
    image_key: &'a str,
    parent: Option<Uuid>,
    locations: Vec<serde_json::Value>,
    ocr_provenance: Option<serde_json::Value>,
    parts: Vec<(&'static str, String)>,
}

/// Partial OCR is stored but not embedded. The image key is applied after indexing
/// so the embedding sees an empty context header.
fn write_image_lane_chunks(job: &mut DocJob, written: ImageLaneChunks<'_>) -> Result<(), String> {
    let ImageLaneChunks {
        document_id,
        product_version_id,
        title,
        vector_enabled,
        keyword_enabled,
        image_key,
        parent,
        locations,
        ocr_provenance,
        parts,
    } = written;
    for (ctype, content) in parts {
        let mut ch = Chunk {
            id: Uuid::new_v4(),
            document_id,
            product_version_id,
            chunk_type: ctype.into(),
            content: content.clone(),
            context_header: String::new(),
            start_at: 0,
            end_at: content.chars().count() as i32,
            parent_chunk_id: parent,
            generated_questions: Vec::new(),
            source_locator: (ctype == "image_ocr" || ctype == "image_ocr_partial").then(|| serde_json::json!({"evidence_locations":locations,"ocr_provenance":ocr_provenance,"completeness":if ctype=="image_ocr" {"complete"} else {"partial"}})),
        };
        if ctype != "image_ocr_partial" {
            crate::index::index_one_in(
                &mut job.embeddings,
                &ch,
                title,
                vector_enabled,
                keyword_enabled,
            )?;
        }
        ch.context_header = image_key.to_string();
        job.chunks.insert(ch.id, ch);
    }
    Ok(())
}

fn parent_text_chunk_job(job: &DocJob, image_key: &str) -> Option<uuid::Uuid> {
    let texts: Vec<_> = job
        .chunks
        .values()
        .filter(|c| c.chunk_type == "text")
        .collect();
    texts
        .iter()
        .find(|c| c.content.contains(image_key))
        .or(texts.first())
        .map(|c| c.id)
}

fn drop_prior_image_chunks_job(job: &mut DocJob, image_key: &str) {
    drop_job_chunks(job, |chunk| {
        matches!(
            chunk.chunk_type.as_str(),
            "image_ocr" | "image_caption" | "image_ocr_partial"
        ) && chunk.context_header == image_key
    });
}

/// `scanned_pdf` only when the file is a PDF whose real text is image-dominated.
pub fn image_source_type(file_name: &str, markdown: &str) -> &'static str {
    if file_name.to_ascii_lowercase().ends_with(".pdf")
        && real_text_rune_count(markdown) < IMAGE_DOMINATED_RUNES
    {
        "scanned_pdf"
    } else {
        ""
    }
}

fn truncate_key(key: &str) -> &str {
    let t = key.trim_start_matches("objects/").trim_start_matches('/');
    match t.char_indices().nth(16) {
        Some((i, _)) => &t[..i],
        None => t,
    }
}

/// JPEG, PNG, GIF, and WebP are the only images a VLM call accepts.
fn closed_vlm_media(media_type: &str) -> bool {
    matches!(
        media_type,
        "image/jpeg" | "image/png" | "image/gif" | "image/webp"
    )
}

/// `data:` URL for bytes the caller already classified.
fn inline_image_data_url(media_type: &str, image_bytes: &[u8]) -> String {
    format!(
        "data:{media_type};base64,{}",
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, image_bytes)
    )
}

struct OcrRegionBudget {
    depth: u32,
    calls: usize,
}

/// Depth defaults to 2 and never exceeds 6. Calls default to 8 and stay in 1..=64.
fn ocr_region_budget() -> OcrRegionBudget {
    let depth = std::env::var("KNOWLEDGEBRAIN_OCR_MAX_REGION_DEPTH")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2)
        .min(6);
    let calls = std::env::var("KNOWLEDGEBRAIN_OCR_MAX_REGION_CALLS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8)
        .clamp(1, 64);
    OcrRegionBudget { depth, calls }
}

/// One cancellation-safe OCR + caption operation for a caller-owned image.
/// Each prompt performs exactly one physical HTTP attempt with no hidden retry.
pub async fn describe_image_bytes_once_async(
    image_bytes: &[u8],
    media_type: &str,
    image_source_type: &str,
    language: &str,
) -> Result<(String, String), crate::models::ChatTransportError> {
    use crate::models::ChatTransportError;
    if image_bytes.is_empty() {
        return Err(ChatTransportError::Response("image bytes are empty".into()));
    }
    if !closed_vlm_media(media_type) {
        return Err(ChatTransportError::Response(
            "image media type is outside the closed VLM allowlist".into(),
        ));
    }
    let config = platform::vlm_config().map_err(ChatTransportError::Response)?;
    let image_url = inline_image_data_url(media_type, image_bytes);
    let ocr = stopped_vlm_lane(&config, &image_url, ocr_prompt(image_source_type), "OCR").await?;
    let caption =
        stopped_vlm_lane(&config, &image_url, &caption_prompt(language), "caption").await?;
    if ocr.content.trim().is_empty() {
        return Err(ChatTransportError::Response(
            "VLM OCR output is empty".into(),
        ));
    }
    Ok((ocr.content, caption.content))
}

/// One physical VLM turn for a lane. Anything other than `stop` is incomplete.
async fn stopped_vlm_lane(
    config: &platform::VisionModelConfig,
    image_url: &str,
    prompt: &str,
    lane: &str,
) -> Result<crate::models::ChatTurn, crate::models::ChatTransportError> {
    use crate::models::ChatTransportError;
    let body = vlm_request_body(config, prompt, image_url, ocr_output_token_budget())
        .map_err(ChatTransportError::Response)?;
    let turn = crate::models::chat_sse_turn_once_async(
        &chat::completions_url_for_vlm(&config.base_url),
        &config.api_key,
        body,
        std::time::Duration::from_secs(180),
    )
    .await?;
    if turn.finish_reason != "stop" {
        return Err(ChatTransportError::Response(format!(
            "incomplete {lane}: finish_reason={}",
            turn.finish_reason
        )));
    }
    Ok(turn)
}

/// OCR + caption. Unconfigured or stub VLM is an error, never fake text.
pub fn describe_image(
    image_key: &str,
    image_source_type: &str,
    language: &str,
) -> Result<(String, String), String> {
    if !vlm_configured() {
        tracing::warn!(image_key = truncate_key(image_key), "vlm not configured");
        return Err("vlm not configured".into());
    }
    let ocr_p = ocr_prompt(image_source_type);
    let cap_p = caption_prompt(language);
    vlm_describe(image_key, ocr_p, &cap_p)
}

pub fn vlm_configured() -> bool {
    platform::vlm_configured()
}

fn vlm_base_url() -> String {
    platform::vlm_base_url()
}

fn vlm_describe(
    image_key: &str,
    ocr_prompt: &str,
    cap_prompt: &str,
) -> Result<(String, String), String> {
    let base = vlm_base_url();
    if base.is_empty() {
        return Err("vlm not configured".into());
    }
    let ocr = logged_vlm_text(&base, ocr_prompt, image_key)?;
    let caption = logged_vlm_text(&base, cap_prompt, image_key)?;
    if ocr.is_empty() && caption.is_empty() {
        tracing::warn!(image_key = truncate_key(image_key), "describe_image failed");
        return Err("vlm empty".into());
    }
    Ok((ocr, caption))
}

/// A failed OCR or caption lane is logged and returned. Empty text is still
/// success; the caller rejects that only when both lanes are empty.
fn logged_vlm_text(base: &str, prompt: &str, image_key: &str) -> Result<String, String> {
    match vlm_complete(base, prompt, image_key) {
        Ok(text) => Ok(text),
        Err(error) => {
            tracing::warn!(
                image_key = truncate_key(image_key),
                error = %error,
                "describe_image failed"
            );
            Err(error)
        }
    }
}

fn image_data_url(image_key: &str) -> Result<String, String> {
    let key = image_key.trim();
    if key.starts_with("http://") || key.starts_with("https://") || key.starts_with("data:") {
        return Ok(key.to_string());
    }
    let hash = key.trim_start_matches("objects/").trim_start_matches('/');
    let bytes = platform::read_blob(hash).map_err(|e| format!("read image {hash}: {e}"))?;
    let mime = match bytes.first() {
        Some(0x89) => "image/png",
        Some(0x47) => "image/gif",
        Some(0x52) => "image/webp",
        _ => "image/jpeg",
    };
    Ok(inline_image_data_url(mime, &bytes))
}

fn vlm_complete(base: &str, prompt: &str, image_key: &str) -> Result<String, String> {
    tokio::task::block_in_place(|| vlm_complete_inner(base, prompt, image_key))
}

fn vlm_complete_inner(base: &str, prompt: &str, image_key: &str) -> Result<String, String> {
    let config = platform::vlm_config()?;
    if base.trim_end_matches('/') != config.base_url.trim_end_matches('/') {
        return Err("VLM endpoint changed before OCR request".into());
    }
    let image_url = image_data_url(image_key)?;
    let body = vlm_request_body(&config, prompt, &image_url, ocr_output_token_budget())?;
    crate::models::chat_sse(
        &chat::completions_url_for_vlm(&config.base_url),
        &config.api_key,
        body,
    )
}

pub fn markdown_image_keys(md: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = md;
    while let Some(i) = rest.find("](") {
        let after = &rest[i + 2..];
        if let Some(end) = after.find(')') {
            let url = &after[..end];
            if url.contains("images/") || url.starts_with("http") || url.starts_with("objects/") {
                keys.push(url.to_string());
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    keys
}

fn ocr_output_token_budget() -> u32 {
    std::env::var("KNOWLEDGEBRAIN_OCR_MAX_TOKENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(8192)
}

// Match the tender runtime's conservative per-image reserve. This is an
// admission estimate, not a promise about an unknown provider's image tokenizer.
const OCR_IMAGE_TOKEN_RESERVE: usize = 16_384;

/// Requested output, or at most a quarter of a known chat context.
/// A known context never yields zero tokens.
fn capped_ocr_output_tokens(context: Option<usize>, requested_output: u32) -> usize {
    let requested = requested_output as usize;
    context.map_or(requested, |context| requested.min((context / 4).max(1)))
}

/// Text-envelope bytes, a fixed margin, the image reserve, output, and a
/// safety slice must fit. The image URL is still empty, so its base64 is not
/// charged as text.
fn ocr_admission_fits(
    context: usize,
    text_envelope_bytes: usize,
    output_tokens: usize,
) -> Result<(), String> {
    let safety = (context / 16).clamp(1, 4096);
    let required = text_envelope_bytes
        .checked_add(40)
        .and_then(|tokens| tokens.checked_add(OCR_IMAGE_TOKEN_RESERVE))
        .and_then(|tokens| tokens.checked_add(output_tokens))
        .and_then(|tokens| tokens.checked_add(safety))
        .ok_or("OCR request budget overflow")?;
    if required > context {
        return Err(format!(
            "OCR request exceeds Chat context budget: conservative input/image/output/safety estimate {required} > {context}; use a larger Chat context supported by the provider or an independent OCR model"
        ));
    }
    Ok(())
}

fn vlm_request_body(
    config: &platform::VisionModelConfig,
    prompt: &str,
    image_url: &str,
    requested_output: u32,
) -> Result<serde_json::Value, String> {
    let output = capped_ocr_output_tokens(config.chat_context_tokens, requested_output);
    let mut body = serde_json::json!({
        "model": config.model, "stream": true, "max_tokens": output,
        "messages": [{"role":"user", "content":[
            {"type":"text", "text":prompt},
            {"type":"image_url", "image_url":{"url":""}}
        ]}]
    });
    if let Some(context) = config.chat_context_tokens {
        let text_envelope_bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?.len();
        ocr_admission_fits(context, text_envelope_bytes, output)?;
    }
    body["messages"][0]["content"][1]["image_url"]["url"] = image_url.into();
    Ok(body)
}

/// One physical, cancellation-safe literal OCR call. Empty text is valid only
/// after a complete `stop` response and a complete SSE terminal event.
pub async fn literal_ocr_bytes_once_async(
    image_bytes: &[u8],
    media_type: &str,
    image_source_type: &str,
) -> Result<crate::models::ChatTurn, crate::models::ChatTransportError> {
    use crate::models::ChatTransportError;
    if image_bytes.is_empty() || !closed_vlm_media(media_type) {
        return Err(ChatTransportError::Response(
            "invalid OCR image media".into(),
        ));
    }
    let config = platform::vlm_config().map_err(ChatTransportError::Response)?;
    let image_url = inline_image_data_url(media_type, image_bytes);
    literal_ocr_with_config(
        &config,
        ocr_prompt(image_source_type),
        &image_url,
        ocr_output_token_budget(),
    )
    .await
}

async fn literal_ocr_with_config(
    config: &platform::VisionModelConfig,
    prompt: &str,
    image_url: &str,
    requested_output: u32,
) -> Result<crate::models::ChatTurn, crate::models::ChatTransportError> {
    let body = vlm_request_body(config, prompt, image_url, requested_output)
        .map_err(crate::models::ChatTransportError::Response)?;
    crate::models::chat_complete_text_once_async(
        &chat::completions_url_for_vlm(&config.base_url),
        &config.api_key,
        body,
        std::time::Duration::from_secs(180),
    )
    .await
}

/// Subdivide one persisted object. Each crop is one stopped PNG OCR call.
fn recognize_image_regions(image_key: &str, prompt: &str) -> Result<regions::Recognition, String> {
    let image = decoded_object_image(image_key)?;
    let budget = ocr_region_budget();
    Ok(tokio::task::block_in_place(|| {
        regions::recognize(&image, budget.depth, budget.calls, |png| {
            stopped_png_ocr(prompt, png)
        })
    }))
}

/// `objects/{sha256}` pixels in display orientation. A missing prefix is not a blob key.
fn decoded_object_image(image_key: &str) -> Result<image::DynamicImage, String> {
    let hash = image_key
        .strip_prefix("objects/")
        .ok_or("required OCR image is not a persisted object")?;
    let bytes = platform::read_blob(hash).map_err(|e| e.to_string())?;
    oriented_image::decode(&bytes, image::Limits::default())
        .map_err(|e| format!("decode OCR image: {e}"))
}

/// One blocking PNG crop. A non-stop finish or any tool call is incomplete.
fn stopped_png_ocr(prompt: &str, png: &[u8]) -> Result<String, String> {
    let config = platform::vlm_config()?;
    let url = inline_image_data_url("image/png", png);
    let body = vlm_request_body(&config, prompt, &url, ocr_output_token_budget())?;
    let turn = crate::models::chat_complete_text_once(
        &chat::completions_url_for_vlm(&config.base_url),
        &config.api_key,
        body,
        std::time::Duration::from_secs(180),
    )?;
    if turn.finish_reason != "stop" || !turn.tool_calls.is_empty() {
        return Err(format!("incomplete OCR: {}", turn.finish_reason));
    }
    Ok(turn.content)
}

pub use regions::{Fragment as OcrFragment, Recognition as OcrRecognition};

/// Spatial retry is bounded separately from transport. Each crop uses the
/// one-physical-call primitive; incomplete or ambiguous evidence is explicit.
pub async fn literal_ocr_regions_async(
    image_bytes: &[u8],
    media_type: &str,
    image_source_type: &str,
) -> Result<OcrRecognition, crate::models::ChatTransportError> {
    use crate::models::ChatTransportError;
    if !closed_vlm_media(media_type) {
        return Err(ChatTransportError::Response(
            "invalid OCR image media".into(),
        ));
    }
    let image = oriented_image::decode(image_bytes, image::Limits::default())
        .map_err(|e| ChatTransportError::Response(format!("decode OCR image: {e}")))?;
    let budget = ocr_region_budget();
    Ok(
        regions::recognize_async(&image, budget.depth, budget.calls, |bytes| async move {
            literal_ocr_bytes_once_async(&bytes, "image/png", image_source_type)
                .await
                .map(|turn| turn.content)
                .map_err(|e| e.to_string())
        })
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Chunk, DocJob, Document, ProductVersion, SummaryStatus};
    use uuid::Uuid;

    fn chat_ocr_config(context: Option<usize>) -> platform::VisionModelConfig {
        platform::VisionModelConfig {
            base_url: "http://unused.invalid/v1".into(),
            api_key: "synthetic-test-key".into(),
            model: "synthetic-vision-model".into(),
            chat_context_tokens: context,
        }
    }

    #[tokio::test]
    async fn inherited_ocr_http_admission_and_wire_budget() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = chat_ocr_config(Some(8192));
        config.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        for context in [4096, 8192] {
            config.chat_context_tokens = Some(context);
            let error =
                literal_ocr_with_config(&config, "OCR", "data:image/png;base64,fixture", 8192)
                    .await
                    .unwrap_err();
            assert!(error.to_string().contains("exceeds Chat context budget"));
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut wire = Vec::new();
            let body;
            loop {
                let mut bytes = [0; 4096];
                let n = socket.read(&mut bytes).await.unwrap();
                assert!(n > 0);
                wire.extend_from_slice(&bytes[..n]);
                if let Some(end) = wire.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&wire[..end]).unwrap();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    if wire.len() >= end + 4 + length {
                        body = serde_json::from_slice::<serde_json::Value>(
                            &wire[end + 4..end + 4 + length],
                        )
                        .unwrap();
                        break;
                    }
                }
            }
            let response = "data: {\"choices\":[{\"delta\":{\"content\":\"text\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(response.as_bytes()).await.unwrap();
            body
        });
        config.chat_context_tokens = Some(24_576);
        let turn = literal_ocr_with_config(&config, "OCR", "data:image/png;base64,fixture", 8192)
            .await
            .unwrap();
        assert_eq!(turn.content, "text");
        let body = server.await.unwrap();
        assert_eq!(body["max_tokens"], 6144);
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,fixture"
        );
    }

    #[test]
    fn inherited_ocr_rejects_small_context_before_transport() {
        for context in [4096, 8192] {
            let error = vlm_request_body(
                &chat_ocr_config(Some(context)),
                "OCR",
                "data:image/png;base64,fixture",
                8192,
            )
            .unwrap_err();
            assert!(error.contains("exceeds Chat context budget"));
            assert!(!error.contains("fixture"));
            assert!(!error.contains("synthetic-test-key"));
        }
    }

    #[test]
    fn inherited_ocr_accounts_for_complete_envelope_image_output_and_safety() {
        let config = chat_ocr_config(Some(24_576));
        let body = vlm_request_body(&config, "OCR", "data:image/png;base64,fixture", 8192).unwrap();
        assert_eq!(body["max_tokens"], 6144);
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,fixture"
        );
        // Same context and image: increasing only prompt text must fail admission.
        assert!(
            vlm_request_body(
                &config,
                &"x".repeat(4096),
                "data:image/png;base64,fixture",
                8192
            )
            .is_err()
        );
        // The complete model/envelope bytes are charged too.
        let mut long_model = config.clone();
        long_model.model = "x".repeat(4096);
        assert!(
            vlm_request_body(&long_model, "OCR", "data:image/png;base64,fixture", 8192).is_err()
        );
    }

    #[test]
    fn ocr_image_accounting_does_not_count_base64_as_text() {
        let config = chat_ocr_config(Some(24_576));
        let small = vlm_request_body(&config, "OCR", "data:image/png;base64,small", 8192).unwrap();
        let large = vlm_request_body(
            &config,
            "OCR",
            &format!("data:image/png;base64,{}", "x".repeat(100_000)),
            8192,
        )
        .unwrap();
        assert_eq!(small["max_tokens"], large["max_tokens"]);
    }

    #[test]
    fn independent_ocr_keeps_its_own_output_budget() {
        let body = vlm_request_body(
            &chat_ocr_config(None),
            "OCR",
            "data:image/png;base64,fixture",
            8192,
        )
        .unwrap();
        assert_eq!(body["max_tokens"], 8192);
    }

    #[test]
    fn image_source_type_only_for_image_dominated_pdf() {
        assert_eq!(
            image_source_type("scan.pdf", "![p](images/p.jpg)"),
            "scanned_pdf"
        );
        let long: String = "word ".repeat(80);
        assert_eq!(image_source_type("scan.pdf", &long), "");
        assert_eq!(image_source_type("photo.png", "![p](images/p.jpg)"), "");
    }

    #[test]
    fn scanned_pdf_ocr_uses_dedicated_prompt() {
        assert!(ocr_prompt("scanned_pdf").contains("scanned PDF"));
        assert!(!ocr_prompt("").contains("scanned PDF"));
    }

    #[test]
    fn describe_image_without_vlm_is_error() {
        assert!(describe_image("images/x.png", "", "Chinese").is_err());
        let mut v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        v.enable_multimodel = true;
        let mut doc = Document::new(
            v.id,
            "T".into(),
            "scan.pdf".into(),
            1,
            "h".into(),
            "k".into(),
        );
        doc.parse_status = crate::ParseStatus::Processing;
        let mut job = DocJob::for_test(doc, v);
        assert!(
            process_image_on_job(&mut job, "images/p1.jpg", "scanned_pdf", true, true).is_err()
        );
        assert!(!job.chunks.values().any(|c| c.chunk_type == "image_ocr"));
    }

    #[test]
    fn image_parent_is_text_chunk_that_contains_the_key() {
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = v.id;
        let mut doc = Document::new(vid, "T".into(), "g.md".into(), 1, "h".into(), "k".into());
        doc.parse_status = crate::ParseStatus::Processing;
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        job.chunks.insert(
            first,
            Chunk {
                id: first,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "intro without image".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 19,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            },
        );
        job.chunks.insert(
            second,
            Chunk {
                id: second,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "See ![p](images/p1.jpg) here".into(),
                context_header: String::new(),
                start_at: 20,
                end_at: 48,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            },
        );
        assert_eq!(parent_text_chunk_job(&job, "images/p1.jpg"), Some(second));
    }

    #[test]
    fn superseded_summary_does_not_finalize() {
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let mut doc = Document::new(v.id, "T".into(), "a.txt".into(), 1, "h".into(), "k".into());
        doc.attempt = 2;
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        let mut job = DocJob::for_test(doc, v);
        generate_summary_on_job(&mut job, 1, false).unwrap();
        assert_eq!(job.document.pending_subtasks_count, 1);
        assert!(job.document.description.is_empty());
    }

    #[test]
    fn insufficient_image_only_body_fails_without_llm() {
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = v.id;
        let mut doc = Document::new(vid, "T".into(), "a.txt".into(), 1, "h".into(), "k".into());
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        job.chunks.insert(
            did,
            Chunk {
                id: did,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "![p](images/x.png)".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 18,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            },
        );
        generate_summary_on_job(&mut job, 0, false).unwrap();
        assert_eq!(job.document.summary_status, SummaryStatus::Failed);
        assert!(job.document.description.is_empty());
        assert_eq!(job.document.pending_subtasks_count, 0);
    }

    #[test]
    fn markdown_image_keys_include_objects() {
        let keys =
            markdown_image_keys("![a](images/a.png) ![b](objects/abc) ![c](https://x/c.png)");
        assert_eq!(keys, vec!["images/a.png", "objects/abc", "https://x/c.png"]);
    }

    #[test]
    fn generate_questions_uses_version_count() {
        let _guard = crate::TEST_ENV_LOCK.lock().unwrap();
        let mut v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        v.question_count = 5;
        let vid = v.id;
        let mut doc = Document::new(vid, "T".into(), "a.txt".into(), 1, "h".into(), "k".into());
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let cid = Uuid::new_v4();
        job.chunks.insert(
            cid,
            Chunk {
                id: cid,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "line one\nline two\nline three\nline four\nline five\nline six".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 20,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            },
        );
        generate_questions_on_job(&mut job, &[cid], &[], &[], 0).unwrap();
        let qs = &job.chunks[&cid].generated_questions;
        assert_eq!(qs.len(), 5, "{qs:?}");
        assert_eq!(job.document.pending_subtasks_count, 0);
    }

    #[test]
    fn superseded_question_does_not_finalize() {
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = v.id;
        let mut doc = Document::new(vid, "T".into(), "a.txt".into(), 1, "h".into(), "k".into());
        doc.attempt = 2;
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let cid = Uuid::new_v4();
        job.chunks.insert(
            cid,
            Chunk {
                id: cid,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "enough text for a question prompt".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 33,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            },
        );
        let out = generate_questions_on_job(&mut job, &[cid], &[], &[], 1).unwrap();
        assert_eq!(out, QuestionOutcome::Superseded);
        assert_eq!(job.document.pending_subtasks_count, 1);
        assert!(job.chunks[&cid].generated_questions.is_empty());
    }

    #[test]
    fn cached_ocr_keeps_distinct_physical_occurrences_across_overlapping_chunks() {
        let mut version = ProductVersion::new(Uuid::new_v4(), "v1".into());
        version.vector_enabled = false;
        let doc = Document::new(
            version.id,
            "Scans".into(),
            "sample.pdf".into(),
            1,
            "h".into(),
            "k".into(),
        );
        let mut job = DocJob::for_test(doc, version);
        let key = "objects/scan";
        let chunk = Chunk {
            id: Uuid::new_v4(),
            document_id: job.document.id,
            product_version_id: job.version.id,
            chunk_type: "image_ocr".into(),
            content: "sample certificate".into(),
            context_header: key.into(),
            start_at: 0,
            end_at: 18,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        job.chunks.insert(chunk.id, chunk.clone());
        for (page, image) in [(2, key), (0, key), (2, key), (1, "objects/other")] {
            let location = serde_json::json!({
                "unit_id":format!("page:{page}:image:0"), "image_object_ref":image,
                "start_byte":page * 100, "physical":{"page_ordinal":page},
            });
            let text = Chunk {
                id: Uuid::new_v4(),
                chunk_type: "text".into(),
                context_header: String::new(),
                source_locator: Some(serde_json::json!([{"evidence_locations":[location]}])),
                ..chunk.clone()
            };
            job.chunks.insert(text.id, text);
        }
        process_image_on_job(&mut job, key, "scanned_pdf", true, false).unwrap();
        let ocr = job
            .chunks
            .values()
            .find(|c| c.chunk_type == "image_ocr")
            .unwrap();
        let pages: Vec<_> = crate::chunker::evidence_locations(ocr.source_locator.as_ref())
            .map(|loc| loc["physical"]["page_ordinal"].as_u64().unwrap())
            .collect();
        assert_eq!(pages, [0, 2]);
    }

    #[test]
    fn question_skips_empty_and_non_text() {
        let _guard = crate::TEST_ENV_LOCK.lock().unwrap();
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = v.id;
        let mut doc = Document::new(vid, "T".into(), "a.txt".into(), 1, "h".into(), "k".into());
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let empty = Uuid::new_v4();
        let ocr = Uuid::new_v4();
        let text = Uuid::new_v4();
        job.chunks.insert(
            empty,
            Chunk {
                id: empty,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "   ".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 0,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            },
        );
        job.chunks.insert(
            ocr,
            Chunk {
                id: ocr,
                document_id: did,
                product_version_id: vid,
                chunk_type: "image_ocr".into(),
                content: "scanned words from a figure".into(),
                context_header: String::new(),
                start_at: 0,
                end_at: 26,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            },
        );
        job.chunks.insert(
            text,
            Chunk {
                id: text,
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: "install the switch in the rack before power on".into(),
                context_header: String::new(),
                start_at: 10,
                end_at: 56,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            },
        );
        generate_questions_on_job(&mut job, &[empty, ocr, text], &[], &[], 0).unwrap();
        assert!(job.chunks[&empty].generated_questions.is_empty());
        assert!(job.chunks[&ocr].generated_questions.is_empty());
        assert!(!job.chunks[&text].generated_questions.is_empty());
        assert_eq!(job.document.pending_subtasks_count, 0);
    }

    #[test]
    fn question_uses_payload_neighbors() {
        let _guard = crate::TEST_ENV_LOCK.lock().unwrap();
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = v.id;
        let mut doc = Document::new(vid, "T".into(), "a.txt".into(), 1, "h".into(), "k".into());
        doc.parse_status = crate::ParseStatus::Finalizing;
        doc.pending_subtasks_count = 1;
        let did = doc.id;
        let mut job = DocJob::for_test(doc, v);
        let prev = Uuid::new_v4();
        let mid = Uuid::new_v4();
        let next = Uuid::new_v4();
        for (id, body, start) in [
            (prev, "preceding chapter about fabric topology", 0),
            (mid, "main content about installing the line card", 40),
            (next, "following chapter about power verification", 90),
        ] {
            job.chunks.insert(
                id,
                Chunk {
                    id,
                    document_id: did,
                    product_version_id: vid,
                    chunk_type: "text".into(),
                    content: body.into(),
                    context_header: String::new(),
                    start_at: start,
                    end_at: start + body.chars().count() as i32,
                    parent_chunk_id: None,
                    generated_questions: Vec::new(),
                    source_locator: None,
                },
            );
        }
        let hinted_prev = neighbor_content_in(
            &job.chunks,
            Some(prev),
            &job.chunks[&mid],
            NeighborSide::Previous,
        );
        let hinted_next = neighbor_content_in(
            &job.chunks,
            Some(next),
            &job.chunks[&mid],
            NeighborSide::Next,
        );
        assert!(hinted_prev.contains("fabric topology"));
        assert!(hinted_next.contains("power verification"));
        generate_questions_on_job(&mut job, &[mid], &[Some(prev)], &[Some(next)], 0).unwrap();
        assert!(!job.chunks[&mid].generated_questions.is_empty());
        let kids: Vec<_> = job
            .chunks
            .values()
            .filter(|c| c.parent_chunk_id == Some(mid))
            .collect();
        assert_eq!(kids.len(), job.chunks[&mid].generated_questions.len());
        assert!(kids.iter().all(|c| c.chunk_type == "question"));
        assert_eq!(job.document.pending_subtasks_count, 0);
    }
}
