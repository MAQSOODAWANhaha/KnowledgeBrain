//! Wiki ingest / finalize. ScopeID = product_version_id.
//! Two lanes: `wiki:ingest` (ingest/retract) and `wiki:finalize` (slug/change/folder_prune).
//! FinalizeSubtask only on ingest terminal.

mod linkify;
#[path = "sql.rs"]
pub(crate) mod sql;
mod taxonomy;

pub use linkify::{LinkRef, linkify_content};
pub use taxonomy::{
    ALL_PAGE_TYPES, PAGE_COMPARISON, PAGE_CONCEPT, PAGE_ENTITY, PAGE_INDEX, PAGE_LOG, PAGE_SUMMARY,
    PAGE_SYNTHESIS, junk_item_name, page_content_for, parse_extraction, typed_slug,
};

use crate::job::WikiJob;
use crate::{Chunk, WikiFolder, WikiPage, WikiPendingOp};
use chrono::{Duration, Utc};
use platform::{TYPE_WIKI_FINALIZE, TYPE_WIKI_INGEST};
use taxonomy::{
    Candidate, assemble_body, attach_citations, candidate_slug_prompt, category_for, cite_with_llm,
    collect_text_chunks, dedup_candidates, document_language, existing_folder_paths, fallback_path,
    first_lede, has_sufficient_text, parse_taxonomy_assignments, reduce_page,
    select_relevant_folders, split_summary_line, wiki_summary_prompt,
};
use uuid::Uuid;

pub fn summary_slug(document_id: Uuid) -> String {
    format!("{PAGE_SUMMARY}/{document_id}")
}

pub const INGEST_DEBOUNCE_SECS: u64 = 30;
pub const RETRACT_DEBOUNCE_SECS: u64 = 5;
pub const FOLLOW_UP_DEBOUNCE_SECS: u64 = 5;
pub const FINALIZE_DEBOUNCE_SECS: u64 = 20;
pub const BATCH_DOCS: usize = 5;
/// Brain `IngestReduceParallelOrDefault`.
pub const REDUCE_PARALLEL: usize = 10;
pub const ASSEMBLE_RUNE_CAP: usize = 32768;
pub const STALE_CLAIM_MIN: u64 = 90;
pub const LOCK_RETRY_SECS: u64 = 15;
pub const MAX_FAIL_RETRIES: i32 = 5;
pub const SLUG_LOCK_TTL_SECS: i64 = 5 * 60;
pub const TOMBSTONE_TTL_SECS: i64 = 60 * 60;
pub const INFLIGHT_DEFAULT: usize = 4;

pub const OP_INGEST: &str = "ingest";
pub const OP_RETRACT: &str = "retract";
pub const OP_SLUG: &str = "slug";
pub const OP_CHANGE: &str = "change";
pub const OP_FOLDER_PRUNE: &str = "folder_prune";

pub fn slug_lock_key(version_id: Uuid, slug: &str) -> String {
    format!("wiki:slug:{version_id}:{slug}")
}

pub fn inflight_key(version_id: Uuid) -> String {
    format!("wiki:inflight:{version_id}")
}

pub fn tombstone_key(version_id: Uuid, document_id: Uuid) -> String {
    format!("wiki:deleted:{version_id}:{document_id}")
}

pub fn finalize_task_id(version_id: Uuid) -> String {
    format!("wiki-finalize-{version_id}")
}

pub fn ingest_task_id(version_id: Uuid) -> String {
    format!("wiki-ingest-{version_id}")
}

/// Brain `EnqueueWikiIngest`: persist ingest-lane row, debounce trigger 30s.
pub fn enqueue_ingest_on_job(store: &mut WikiJob, version_id: Uuid, document_id: Uuid) {
    if is_tombstoned_on_job(store, version_id, document_id) {
        store.finalize_subtask(document_id);
        return;
    }
    push_op(
        store,
        TYPE_WIKI_INGEST,
        version_id,
        OP_INGEST,
        Some(document_id),
        "",
        "",
    );
    schedule_trigger(
        store,
        TYPE_WIKI_INGEST,
        version_id,
        INGEST_DEBOUNCE_SECS,
        &ingest_task_id(version_id),
    );
}

/// Seed a retry counter in the ephemeral Wiki job working set.
pub fn set_ingest_fail_count_on_job(
    store: &mut WikiJob,
    version_id: Uuid,
    document_id: Uuid,
    fail_count: i32,
) {
    if let Some(op) = store.wiki_ops.iter_mut().rev().find(|o| {
        o.lane == TYPE_WIKI_INGEST
            && o.version_id == version_id
            && o.document_id == Some(document_id)
            && o.op == OP_INGEST
    }) {
        op.fail_count = fail_count;
    }
}

pub fn retryable_ingest_fail_count_on_job(
    store: &WikiJob,
    version_id: Uuid,
    document_id: Uuid,
) -> Option<i32> {
    store.wiki_ops.iter().find_map(|o| {
        if o.lane == TYPE_WIKI_INGEST
            && o.version_id == version_id
            && o.document_id == Some(document_id)
            && o.op == OP_INGEST
            && o.fail_count <= MAX_FAIL_RETRIES
        {
            Some(o.fail_count)
        } else {
            None
        }
    })
}

pub fn enqueue_finalize_op_on_job(
    store: &mut WikiJob,
    version_id: Uuid,
    op: &str,
    slug: &str,
    title: &str,
) {
    push_op(store, TYPE_WIKI_FINALIZE, version_id, op, None, slug, title);
}

/// Brain `EnqueueWikiRetract`: ingest-lane retract, shorter 5s trigger. No FinalizeSubtask.
pub fn enqueue_retract_on_job(
    store: &mut WikiJob,
    version_id: Uuid,
    document_id: Uuid,
    title: &str,
) {
    write_tombstone_on_job(store, version_id, document_id);
    let slug = slug_for(title, document_id);
    push_op(
        store,
        TYPE_WIKI_INGEST,
        version_id,
        OP_RETRACT,
        Some(document_id),
        &slug,
        title,
    );
    schedule_trigger(
        store,
        TYPE_WIKI_INGEST,
        version_id,
        RETRACT_DEBOUNCE_SECS,
        &ingest_task_id(version_id),
    );
}

pub fn write_tombstone_on_job(store: &mut WikiJob, version_id: Uuid, document_id: Uuid) {
    store
        .wiki_tombstones
        .insert((version_id, document_id), Utc::now());
}

pub fn is_tombstoned_on_job(store: &WikiJob, version_id: Uuid, document_id: Uuid) -> bool {
    store
        .wiki_tombstones
        .get(&(version_id, document_id))
        .is_some_and(|at| {
            Utc::now().signed_duration_since(*at) < Duration::seconds(TOMBSTONE_TTL_SECS)
        })
}

/// Compat: enqueue + process in one call (tests that still call `ingest`).
pub fn ingest_on_job(store: &mut WikiJob, product_version_id: Uuid, document_id: Option<Uuid>) {
    if let Some(id) = document_id {
        enqueue_ingest_on_job(store, product_version_id, id);
    }
    let _ = process_ingest_on_job(store, product_version_id);
}

/// Count one map or reduce failure. The op is released for another attempt
/// until it exceeds `MAX_FAIL_RETRIES`, then it is dead-lettered and finished.
fn record_ingest_failure(
    store: &mut WikiJob,
    op_id: i64,
    document_id: Uuid,
    reason: &str,
    done_ids: &mut Vec<i64>,
) {
    let exhausted = if let Some(row) = store.wiki_ops.iter_mut().find(|row| row.id == op_id) {
        row.fail_count += 1;
        row.claimed_at = None;
        row.fail_count > MAX_FAIL_RETRIES
    } else {
        false
    };
    if exhausted {
        store.dead_letter(TYPE_WIKI_INGEST, document_id, reason);
        store.finalize_subtask(document_id);
        done_ids.push(op_id);
    }
}

pub fn process_ingest_on_job(store: &mut WikiJob, version_id: Uuid) -> Result<(), String> {
    let Some(version) = store.versions.get(&version_id).cloned() else {
        clear_lane(store, TYPE_WIKI_INGEST, version_id);
        return Ok(());
    };
    if !version.wiki_enabled {
        clear_lane(store, TYPE_WIKI_INGEST, version_id);
        return Ok(());
    }
    if !reserve_inflight(store, version_id) {
        schedule_trigger(
            store,
            TYPE_WIKI_INGEST,
            version_id,
            LOCK_RETRY_SECS,
            &ingest_task_id(version_id),
        );
        return Ok(());
    }
    let claimed = claim_lane(store, TYPE_WIKI_INGEST, version_id, BATCH_DOCS);
    if claimed.is_empty() {
        release_inflight(store, version_id);
        return Ok(());
    }
    let model = version.wiki_chat_model().to_string();
    let mut batch = collect_claimed_ingest(store, version_id, &claimed)?;
    let (written, failed_docs) = reduce_grouped(store, version_id, &model, batch.grouped);
    finish_mapped_ingest(store, &batch.mapped, &failed_docs, &mut batch.done_ids);
    trim_ops(store, &batch.done_ids);
    enqueue_written_slugs(store, version_id, &written);
    schedule_open_wiki_lanes(store, version_id);
    release_inflight(store, version_id);
    Ok(())
}

/// Updates produced by one claimed ingest batch, plus ops already finished.
struct ClaimedIngest {
    grouped: std::collections::HashMap<String, Vec<SlugUpdate>>,
    done_ids: Vec<i64>,
    mapped: Vec<(i64, Uuid)>,
}

fn collect_claimed_ingest(
    store: &mut WikiJob,
    version_id: Uuid,
    claimed: &[WikiPendingOp],
) -> Result<ClaimedIngest, String> {
    let mut batch = ClaimedIngest {
        grouped: std::collections::HashMap::new(),
        done_ids: Vec::new(),
        mapped: Vec::new(),
    };
    for op in claimed {
        if op.op == OP_RETRACT {
            retract_claimed_op(store, version_id, op, &mut batch)?;
        } else {
            ingest_claimed_op(store, version_id, op, &mut batch);
        }
    }
    Ok(batch)
}

fn group_slug_updates(
    grouped: &mut std::collections::HashMap<String, Vec<SlugUpdate>>,
    updates: Vec<SlugUpdate>,
) {
    for update in updates {
        grouped.entry(update.slug.clone()).or_default().push(update);
    }
}

/// A retract finishes in this batch. Its page updates join the slug groups first.
fn retract_claimed_op(
    store: &mut WikiJob,
    version_id: Uuid,
    op: &WikiPendingOp,
    batch: &mut ClaimedIngest,
) -> Result<(), String> {
    let updates = retract_document_updates(store, version_id, op)?;
    group_slug_updates(&mut batch.grouped, updates);
    batch.done_ids.push(op.id);
    Ok(())
}

/// No document, a tombstone, or an empty map is already finished.
/// Mapped pages wait for reduce. A map error is counted and may finish the op.
fn ingest_claimed_op(
    store: &mut WikiJob,
    version_id: Uuid,
    op: &WikiPendingOp,
    batch: &mut ClaimedIngest,
) {
    let Some(document_id) = op.document_id else {
        batch.done_ids.push(op.id);
        return;
    };
    if is_tombstoned_on_job(store, version_id, document_id) {
        store.finalize_subtask(document_id);
        batch.done_ids.push(op.id);
        return;
    }
    match map_document(store, version_id, document_id) {
        Ok(updates) if updates.is_empty() => {
            store.finalize_subtask(document_id);
            batch.done_ids.push(op.id);
        }
        Ok(updates) => {
            group_slug_updates(&mut batch.grouped, updates);
            batch.mapped.push((op.id, document_id));
        }
        Err(_) => record_ingest_failure(
            store,
            op.id,
            document_id,
            "wiki map failed",
            &mut batch.done_ids,
        ),
    }
}

fn finish_mapped_ingest(
    store: &mut WikiJob,
    mapped: &[(i64, Uuid)],
    failed_docs: &std::collections::HashSet<Uuid>,
    done_ids: &mut Vec<i64>,
) {
    for (op_id, document_id) in mapped {
        if failed_docs.contains(document_id) {
            record_ingest_failure(store, *op_id, *document_id, "wiki reduce failed", done_ids);
            continue;
        }
        store.finalize_subtask(*document_id);
        done_ids.push(*op_id);
    }
}

fn enqueue_written_slugs(store: &mut WikiJob, version_id: Uuid, slugs: &[(String, String)]) {
    if slugs.is_empty() {
        return;
    }
    plan_and_apply_taxonomy(store, version_id, slugs);
    for (slug, title) in slugs {
        push_op(
            store,
            TYPE_WIKI_FINALIZE,
            version_id,
            OP_SLUG,
            None,
            slug,
            title,
        );
        push_op(
            store,
            TYPE_WIKI_FINALIZE,
            version_id,
            OP_CHANGE,
            None,
            "",
            title,
        );
    }
    push_op(
        store,
        TYPE_WIKI_FINALIZE,
        version_id,
        OP_FOLDER_PRUNE,
        None,
        "",
        "",
    );
}

fn schedule_open_wiki_lanes(store: &mut WikiJob, version_id: Uuid) {
    if store
        .wiki_ops
        .iter()
        .any(|op| op.lane == TYPE_WIKI_FINALIZE && op.version_id == version_id)
    {
        schedule_trigger(
            store,
            TYPE_WIKI_FINALIZE,
            version_id,
            FINALIZE_DEBOUNCE_SECS,
            &finalize_task_id(version_id),
        );
    }
    if store
        .wiki_ops
        .iter()
        .any(|op| op.lane == TYPE_WIKI_INGEST && op.version_id == version_id)
    {
        schedule_trigger(
            store,
            TYPE_WIKI_INGEST,
            version_id,
            INGEST_DEBOUNCE_SECS,
            &ingest_task_id(version_id),
        );
    }
}

/// Finished slug and change ids, held folder prunes, and whether pages must be rebuilt.
struct ClaimedFinalize {
    finished_ids: Vec<i64>,
    prune_ids: Vec<i64>,
    rebuild_index: bool,
}

pub fn process_finalize_on_job(store: &mut WikiJob, version_id: Uuid) -> Result<(), String> {
    let rows = claim_lane(store, TYPE_WIKI_FINALIZE, version_id, 5000);
    if rows.is_empty() {
        return Ok(());
    }
    let claimed = apply_claimed_finalize(store, version_id, &rows);
    if claimed.rebuild_index {
        publish_finalize_pages(store, version_id);
    }
    trim_ops(store, &claimed.finished_ids);
    settle_folder_prunes(store, version_id, &claimed.prune_ids);
    Ok(())
}

/// A folder prune stays unfinished. A locked slug is reduced and dirties the index.
/// A change only dirties the index. Both slug and change ids finish in this pass.
fn apply_claimed_finalize(
    store: &mut WikiJob,
    version_id: Uuid,
    rows: &[WikiPendingOp],
) -> ClaimedFinalize {
    let mut finished_ids = Vec::new();
    let mut prune_ids = Vec::new();
    let mut rebuild_index = false;
    for op in rows {
        if op.op == OP_FOLDER_PRUNE {
            prune_ids.push(op.id);
            continue;
        }
        if op.op == OP_SLUG && !op.slug.is_empty() && try_slug_lock(store, version_id, &op.slug) {
            let _ = reduce_slug(store, version_id, op);
            release_slug_lock(store, version_id, &op.slug);
            rebuild_index = true;
        }
        if op.op == OP_CHANGE {
            rebuild_index = true;
        }
        finished_ids.push(op.id);
    }
    ClaimedFinalize {
        finished_ids,
        prune_ids,
        rebuild_index,
    }
}

/// Index, log, then synthesis, then links. Linkify must see the pages just written.
fn publish_finalize_pages(store: &mut WikiJob, version_id: Uuid) {
    write_index_page(store, version_id);
    write_log_page(store, version_id);
    write_synthesis_pages(store, version_id);
    linkify_version(store, version_id);
}

/// Live ingest unclaims the prune and retries later. An idle ingest deletes empty folders.
fn settle_folder_prunes(store: &mut WikiJob, version_id: Uuid, prune_ids: &[i64]) {
    if prune_ids.is_empty() {
        return;
    }
    let ingest_live = store
        .wiki_ops
        .iter()
        .any(|op| op.lane == TYPE_WIKI_INGEST && op.version_id == version_id);
    if ingest_live {
        for op in store.wiki_ops.iter_mut() {
            if prune_ids.contains(&op.id) {
                op.claimed_at = None;
            }
        }
        schedule_trigger(
            store,
            TYPE_WIKI_FINALIZE,
            version_id,
            LOCK_RETRY_SECS,
            &finalize_task_id(version_id),
        );
        return;
    }
    prune_empty_folders(store, version_id);
    trim_ops(store, prune_ids);
}

pub fn finalize_on_job(store: &mut WikiJob, product_version_id: Uuid) {
    let _ = process_finalize_on_job(store, product_version_id);
}

/// Last-attempt fail-open: drain ingest-lane slots so parent is not stuck.
pub fn fail_open_pending_on_job(store: &mut WikiJob, version_id: Uuid) {
    let ids: Vec<Uuid> = store
        .wiki_ops
        .iter()
        .filter(|o| o.lane == TYPE_WIKI_INGEST && o.version_id == version_id && o.op == OP_INGEST)
        .filter_map(|o| o.document_id)
        .collect();
    for did in ids {
        store.finalize_subtask(did);
    }
    store
        .wiki_ops
        .retain(|o| !(o.lane == TYPE_WIKI_INGEST && o.version_id == version_id));
}

#[derive(Debug, Clone)]
struct SlugUpdate {
    slug: String,
    update_type: String,
    document_id: Uuid,
    doc_title: String,
    language: String,
    title: String,
    about: String,
    details: String,
    aliases: Vec<String>,
    chunk_ids: Vec<Uuid>,
    summary_line: String,
    summary_body: String,
    retract_content: String,
    doc_summary: String,
}

/// Document fields copied onto every slug update from one mapping pass.
#[derive(Clone, Copy)]
struct SlugSubject<'a> {
    document_id: Uuid,
    doc_title: &'a str,
    language: &'a str,
    doc_summary: &'a str,
}

impl SlugUpdate {
    fn from_subject(
        subject: SlugSubject<'_>,
        slug: String,
        update_type: &str,
        title: &str,
    ) -> Self {
        Self {
            slug,
            update_type: update_type.into(),
            document_id: subject.document_id,
            doc_title: subject.doc_title.to_string(),
            language: subject.language.to_string(),
            title: title.to_string(),
            about: String::new(),
            details: String::new(),
            aliases: Vec::new(),
            chunk_ids: Vec::new(),
            summary_line: String::new(),
            summary_body: String::new(),
            retract_content: String::new(),
            doc_summary: subject.doc_summary.to_string(),
        }
    }

    fn summary_page(
        subject: SlugSubject<'_>,
        slug: String,
        title: &str,
        lede: String,
        body: String,
    ) -> Self {
        let mut update = Self::from_subject(subject, slug, PAGE_SUMMARY, title);
        update.about = lede.clone();
        update.summary_line = lede;
        update.summary_body = body;
        update
    }

    fn mapped_page(subject: SlugSubject<'_>, candidate: Candidate) -> Self {
        let mut update = Self::from_subject(
            subject,
            candidate.slug,
            &candidate.page_type,
            &candidate.title,
        );
        update.about = candidate.about;
        update.details = candidate.details;
        update.aliases = candidate.aliases;
        update.chunk_ids = candidate.source_refs;
        update
    }

    fn retraction(
        subject: SlugSubject<'_>,
        slug: String,
        update_type: &str,
        title: &str,
        content: String,
    ) -> Self {
        let mut update = Self::from_subject(subject, slug, update_type, title);
        update.retract_content = content;
        update
    }
}

fn slugs_for_document(store: &WikiJob, version_id: Uuid, document_id: Uuid) -> Vec<String> {
    store
        .wiki
        .values()
        .filter(|p| p.product_version_id == version_id && p.source_refs.contains(&document_id))
        .map(|p| p.slug.clone())
        .collect()
}

fn map_document(
    store: &mut WikiJob,
    version_id: Uuid,
    document_id: Uuid,
) -> Result<Vec<SlugUpdate>, String> {
    let Some((document, version)) = enabled_mapping_document(store, version_id, document_id) else {
        return Ok(Vec::new());
    };
    let chunks = collect_text_chunks(store, document_id);
    let body = assemble_body(&chunks);
    if body.is_empty() || !has_sufficient_text(&body) {
        return Ok(Vec::new());
    }
    let title = document.title;
    let language = document_language(&body).to_string();
    let candidates = dedup_candidates(extract_candidates(
        store,
        version_id,
        document_id,
        &title,
        &body,
        &chunks,
        &language,
    ));
    let summary =
        synthesize_mapped_summary(&body, &candidates, &language, version.wiki_chat_model())?;
    let subject = SlugSubject {
        document_id,
        doc_title: &title,
        language: &language,
        doc_summary: &summary.doc_summary,
    };
    let (mut updates, new_slugs) =
        mapped_slug_updates(subject, document_id, &title, &summary, candidates);
    updates.extend(prior_slug_retractions(
        store,
        version_id,
        document_id,
        subject,
        &new_slugs,
        &body,
    ));
    Ok(updates)
}

/// Document and version for one map pass. Missing rows and a disabled wiki both skip.
fn enabled_mapping_document(
    store: &WikiJob,
    version_id: Uuid,
    document_id: Uuid,
) -> Option<(crate::Document, crate::ProductVersion)> {
    let document = store.documents.get(&document_id).cloned()?;
    let version = store.versions.get(&version_id).cloned()?;
    version.wiki_enabled.then_some((document, version))
}

struct MappedSummary {
    lede: String,
    body: String,
    doc_summary: String,
}

fn synthesize_mapped_summary(
    body: &str,
    candidates: &[Candidate],
    language: &str,
    model: &str,
) -> Result<MappedSummary, String> {
    let listing: String = candidates
        .iter()
        .filter(|c| c.page_type != PAGE_SUMMARY)
        .map(|c| format!("- [[{}]] = {}", c.slug, c.title))
        .collect::<Vec<_>>()
        .join("\n");
    let (sum_sys, sum_user) = wiki_summary_prompt(body, &listing, language);
    let synthesized = if crate::enrichment::chat_http_configured() {
        crate::enrichment::chat_complete_wiki(&sum_sys, &sum_user, model)?
    } else {
        String::new()
    };
    let (summary_lede, summary_body) = split_summary_line(&synthesized);
    let summary_body = if summary_body.is_empty() {
        synthesized.clone()
    } else {
        summary_body
    };
    let doc_summary = if !summary_body.is_empty() {
        summary_body.clone()
    } else {
        summary_lede.clone()
    };
    Ok(MappedSummary {
        lede: summary_lede,
        body: summary_body,
        doc_summary,
    })
}

fn mapped_slug_updates(
    subject: SlugSubject<'_>,
    document_id: Uuid,
    title: &str,
    summary: &MappedSummary,
    candidates: Vec<Candidate>,
) -> (Vec<SlugUpdate>, std::collections::HashSet<String>) {
    let sum_slug = summary_slug(document_id);
    let mut updates = vec![SlugUpdate::summary_page(
        subject,
        sum_slug.clone(),
        title,
        summary.lede.clone(),
        summary.body.clone(),
    )];
    let mut new_slugs = std::collections::HashSet::new();
    new_slugs.insert(sum_slug);
    for cand in candidates {
        if cand.page_type == PAGE_SUMMARY {
            continue;
        }
        new_slugs.insert(cand.slug.clone());
        updates.push(SlugUpdate::mapped_page(subject, cand));
    }
    (updates, new_slugs)
}

/// A still-mapped summary slug is left in place. Any other still-mapped slug
/// retracts the stored summary prose, or this pass's summary when no page exists.
/// A slug this pass no longer maps retracts the new source body.
fn prior_slug_retractions(
    store: &WikiJob,
    version_id: Uuid,
    document_id: Uuid,
    subject: SlugSubject<'_>,
    new_slugs: &std::collections::HashSet<String>,
    source_body: &str,
) -> Vec<SlugUpdate> {
    let prior = store
        .wiki
        .get(&(version_id, summary_slug(document_id)))
        .map(|page| page.content.clone())
        .unwrap_or_else(|| subject.doc_summary.to_string());
    let mut updates = Vec::new();
    for old in slugs_for_document(store, version_id, document_id) {
        if new_slugs.contains(&old) {
            if old.starts_with("summary/") {
                continue;
            }
            updates.push(SlugUpdate::retraction(
                subject,
                old,
                "retract",
                "",
                prior.clone(),
            ));
        } else {
            updates.push(SlugUpdate::retraction(
                subject,
                old,
                "retractStale",
                "",
                source_body.to_string(),
            ));
        }
    }
    updates
}

struct ReduceJob {
    slug: String,
    updates: Vec<SlugUpdate>,
    existing: Option<WikiPage>,
    chunks: Vec<Chunk>,
    remaining: String,
    valid_links: String,
}

struct ReducePatch {
    slug: String,
    title: String,
    page_type: String,
    content: String,
    summary: String,
    aliases: Vec<String>,
    source_refs: Vec<Uuid>,
    chunk_refs: Vec<Uuid>,
    owner_doc: Uuid,
}

fn reduce_grouped(
    store: &mut WikiJob,
    version_id: Uuid,
    model: &str,
    grouped: std::collections::HashMap<String, Vec<SlugUpdate>>,
) -> (Vec<(String, String)>, std::collections::HashSet<Uuid>) {
    let mut failed = std::collections::HashSet::new();
    let valid_links: String = grouped
        .keys()
        .map(|slug| format!("- [[{slug}]]"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut jobs = Vec::new();
    for (slug, updates) in grouped {
        if !try_slug_lock(store, version_id, &slug) {
            for update in &updates {
                failed.insert(update.document_id);
            }
            continue;
        }
        jobs.push(reduce_job(store, version_id, slug, updates, &valid_links));
    }
    let written = publish_reduce_patches(store, version_id, run_reduce_jobs(model, &jobs));
    for job in &jobs {
        if written.iter().all(|(slug, _)| slug != &job.slug) {
            release_slug_lock(store, version_id, &job.slug);
            for update in &job.updates {
                failed.insert(update.document_id);
            }
        }
    }
    (written, failed)
}

/// Inputs for one locked slug. A draft was invalidated by a source change, so
/// only a published page supplies old prose and references.
fn reduce_job(
    store: &WikiJob,
    version_id: Uuid,
    slug: String,
    updates: Vec<SlugUpdate>,
    valid_links: &str,
) -> ReduceJob {
    let existing = store
        .wiki
        .get(&(version_id, slug.clone()))
        .filter(|page| page.status == crate::WikiStatus::Published)
        .cloned();
    let mut chunk_ids = Vec::new();
    for update in &updates {
        chunk_ids.extend(update.chunk_ids.iter().copied());
    }
    chunk_ids.sort();
    chunk_ids.dedup();
    let chunks: Vec<Chunk> = chunk_ids
        .iter()
        .filter_map(|id| store.chunks.get(id).cloned())
        .collect();
    let retract_ids: std::collections::HashSet<Uuid> = updates
        .iter()
        .filter(|update| update.update_type == "retract" || update.update_type == "retractStale")
        .map(|update| update.document_id)
        .collect();
    let remaining = surviving_source_summaries(store, version_id, existing.as_ref(), &retract_ids);
    ReduceJob {
        slug,
        updates,
        existing,
        chunks,
        remaining,
        valid_links: valid_links.to_string(),
    }
}

/// Published summary pages of sources this retraction does not drop.
fn surviving_source_summaries(
    store: &WikiJob,
    version_id: Uuid,
    existing: Option<&WikiPage>,
    retract_ids: &std::collections::HashSet<Uuid>,
) -> String {
    if retract_ids.is_empty() {
        return String::new();
    }
    let keep: Vec<Uuid> = existing
        .map(|page| {
            page.source_refs
                .iter()
                .copied()
                .filter(|id| !retract_ids.contains(id))
                .collect()
        })
        .unwrap_or_default();
    keep.iter()
        .filter_map(|document_id| {
            store.wiki.values().find(|page| {
                page.product_version_id == version_id
                    && page.status == crate::WikiStatus::Published
                    && page.page_type == PAGE_SUMMARY
                    && page.source_refs.contains(document_id)
            })
        })
        .map(|page| {
            format!(
                "<document>\n<title>{}</title>\n<content>\n{}\n</content>\n</document>\n",
                page.title, page.content
            )
        })
        .collect()
}

fn run_reduce_jobs(model: &str, jobs: &[ReduceJob]) -> Vec<ReducePatch> {
    let collected = std::sync::Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let workers = REDUCE_PARALLEL.min(jobs.len()).max(1);
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if index >= jobs.len() {
                        break;
                    }
                    let out = run_reduce_job(model, &jobs[index]);
                    collected.lock().expect("reduce mutex").push(out);
                }
            });
        }
    });
    collected
        .into_inner()
        .expect("reduce mutex")
        .into_iter()
        .flatten()
        .collect()
}

fn publish_reduce_patches(
    store: &mut WikiJob,
    version_id: Uuid,
    patches: Vec<ReducePatch>,
) -> Vec<(String, String)> {
    let mut written = Vec::new();
    for patch in patches {
        let slug = patch.slug.clone();
        let title = patch.title.clone();
        if patch.source_refs.is_empty() {
            store.wiki.remove(&(version_id, slug.clone()));
            store.chunks.retain(|_, chunk| {
                !(chunk.product_version_id == version_id
                    && chunk.chunk_type == "wiki_page"
                    && chunk.context_header == slug)
            });
        } else {
            apply_patch(store, version_id, patch);
        }
        written.push((slug.clone(), title));
        release_slug_lock(store, version_id, &slug);
    }
    written
}

fn run_reduce_job(model: &str, job: &ReduceJob) -> Option<ReducePatch> {
    let (summary, additions, retracts) = classify_reduce_updates(&job.updates);
    // A summary update is the whole page; additions and retractions are not merged in.
    if let Some(summary) = summary {
        return Some(reduce_summary_patch(job, summary));
    }
    reduce_merged_page(model, job, &additions, &retracts)
}

/// The last summary update wins when one job carries more than one.
fn classify_reduce_updates(
    updates: &[SlugUpdate],
) -> (Option<&SlugUpdate>, Vec<&SlugUpdate>, Vec<&SlugUpdate>) {
    let mut summary = None;
    let mut additions = Vec::new();
    let mut retracts = Vec::new();
    for update in updates {
        match update.update_type.as_str() {
            kind if kind == PAGE_SUMMARY => summary = Some(update),
            "retract" | "retractStale" => retracts.push(update),
            _ => additions.push(update),
        }
    }
    (summary, additions, retracts)
}

fn reduce_summary_patch(job: &ReduceJob, summary: &SlugUpdate) -> ReducePatch {
    let content = if !summary.summary_body.is_empty() {
        summary.summary_body.clone()
    } else {
        format!("# {}\n", summary.title)
    };
    let lede = if !summary.summary_line.is_empty() {
        summary.summary_line.clone()
    } else {
        first_lede(&content)
    };
    let mut source_refs = job
        .existing
        .as_ref()
        .map(|page| page.source_refs.clone())
        .unwrap_or_default();
    if !source_refs.contains(&summary.document_id) {
        source_refs.push(summary.document_id);
    }
    ReducePatch {
        slug: job.slug.clone(),
        title: summary.title.clone(),
        page_type: PAGE_SUMMARY.into(),
        content,
        summary: lede,
        aliases: Vec::new(),
        source_refs,
        chunk_refs: Vec::new(),
        owner_doc: summary.document_id,
    }
}

fn reduce_merged_page(
    model: &str,
    job: &ReduceJob,
    additions: &[&SlugUpdate],
    retracts: &[&SlugUpdate],
) -> Option<ReducePatch> {
    if additions.is_empty() && retracts.is_empty() {
        return None;
    }
    let first = additions
        .first()
        .copied()
        .or_else(|| retracts.first().copied())?;
    let mut aliases = job
        .existing
        .as_ref()
        .map(|page| page.aliases.clone())
        .unwrap_or_default();
    let mut source_refs = job
        .existing
        .as_ref()
        .map(|page| page.source_refs.clone())
        .unwrap_or_default();
    let mut chunk_refs = job
        .existing
        .as_ref()
        .map(|page| page.chunk_refs.clone())
        .unwrap_or_default();
    if !retracts.is_empty() {
        // Surviving-source additions below rebuild this set without retaining any
        // chunk owned only by the retracted document.
        chunk_refs.clear();
    }
    let retract_ids: std::collections::HashSet<Uuid> =
        retracts.iter().map(|update| update.document_id).collect();
    source_refs.retain(|id| !retract_ids.contains(id));
    let mut about = String::new();
    let mut details = String::new();
    let mut title = job
        .existing
        .as_ref()
        .map(|page| page.title.clone())
        .unwrap_or_default();
    let mut page_type = job
        .existing
        .as_ref()
        .map(|page| page.page_type.clone())
        .unwrap_or_default();
    let mut cited: Vec<&Chunk> = Vec::new();
    let mut deleted = String::new();
    for update in retracts {
        if !update.retract_content.is_empty() {
            deleted.push_str(&format!(
                "<document>\n<title>{}</title>\n<content>\n{}\n</content>\n</document>\n",
                update.doc_title, update.retract_content
            ));
        }
    }
    for update in additions {
        if title.is_empty() {
            title = update.title.clone();
        }
        if page_type.is_empty() {
            page_type = update.update_type.clone();
        }
        if about.len() < update.about.len() {
            about = update.about.clone();
        }
        if details.len() < update.details.len() {
            details = update.details.clone();
        }
        for alias in &update.aliases {
            if !aliases.iter().any(|existing| existing == alias) {
                aliases.push(alias.clone());
            }
        }
        if !source_refs.contains(&update.document_id) {
            source_refs.push(update.document_id);
        }
        for id in &update.chunk_ids {
            if !chunk_refs.contains(id) {
                chunk_refs.push(*id);
            }
            if let Some(chunk) = job.chunks.iter().find(|chunk| chunk.id == *id) {
                cited.push(chunk);
            }
        }
    }
    if title.is_empty() {
        title = job.slug.clone();
    }
    if page_type.is_empty() {
        page_type = PAGE_ENTITY.into();
    }
    let existing = job
        .existing
        .as_ref()
        .map(|page| page.content.as_str())
        .unwrap_or("");
    let (content, lede) = reduce_page(taxonomy::ReduceInput {
        model,
        slug: &job.slug,
        title: &title,
        page_type: &page_type,
        existing,
        about: &about,
        details: &details,
        cited: &cited,
        doc_title: &first.doc_title,
        doc_summary: &first.doc_summary,
        valid_links: &job.valid_links,
        language: &first.language,
        deleted_content: &deleted,
        remaining_sources: &job.remaining,
    });
    Some(ReducePatch {
        slug: job.slug.clone(),
        title,
        page_type,
        content,
        summary: lede,
        aliases,
        source_refs,
        chunk_refs,
        owner_doc: first.document_id,
    })
}

struct KeptPageIdentity {
    id: Uuid,
    category_path: Vec<String>,
    folder_id: Option<Uuid>,
}

/// An existing page keeps its id and folder. An empty category is filled from
/// the reduced page type; a new page starts with that category and no folder.
fn kept_page_identity(existing: Option<&WikiPage>, patch: &ReducePatch) -> KeptPageIdentity {
    let Some(existing) = existing else {
        return KeptPageIdentity {
            id: Uuid::new_v4(),
            category_path: category_for(&patch.page_type, &patch.title),
            folder_id: None,
        };
    };
    let category_path = if existing.category_path.is_empty() {
        category_for(&patch.page_type, &patch.title)
    } else {
        existing.category_path.clone()
    };
    KeptPageIdentity {
        id: existing.id,
        category_path,
        folder_id: existing.folder_id,
    }
}

fn apply_patch(store: &mut WikiJob, version_id: Uuid, patch: ReducePatch) {
    let kept = kept_page_identity(store.wiki.get(&(version_id, patch.slug.clone())), &patch);
    let page = WikiPage {
        id: kept.id,
        product_version_id: version_id,
        slug: patch.slug.clone(),
        title: patch.title.clone(),
        content: patch.content.clone(),
        page_type: patch.page_type,
        status: crate::WikiStatus::Published,
        summary: patch.summary,
        aliases: patch.aliases,
        source_refs: patch.source_refs,
        chunk_refs: patch.chunk_refs,
        category_path: kept.category_path,
        folder_id: kept.folder_id,
    };
    store.wiki.insert((version_id, patch.slug.clone()), page);
    index_wiki_page(
        store,
        version_id,
        patch.owner_doc,
        &patch.slug,
        &patch.title,
        &patch.content,
    );
}

fn extract_candidates(
    store: &WikiJob,
    version_id: Uuid,
    document_id: Uuid,
    title: &str,
    body: &str,
    chunks: &[Chunk],
    language: &str,
) -> Vec<Candidate> {
    let model = version_wiki_model(store, version_id);
    let previous = known_entity_concept_lines(store, version_id);
    let extracted = request_slug_items(&model, body, &previous, title, language);
    let candidates = if extracted.is_empty() {
        graph_entity_candidates(store, version_id, document_id, chunks)
    } else {
        extracted
            .into_iter()
            .map(candidate_from_extracted)
            .collect()
    };
    let (citations, news) = cite_with_llm(&model, &candidates, chunks, language);
    attach_citations(candidates, citations, news, chunks)
}

fn version_wiki_model(store: &WikiJob, version_id: Uuid) -> String {
    store
        .versions
        .get(&version_id)
        .map(|version| version.wiki_chat_model().to_string())
        .unwrap_or_else(|| "stub-chat".into())
}

fn known_entity_concept_lines(store: &WikiJob, version_id: Uuid) -> String {
    store
        .wiki
        .values()
        .filter(|page| {
            page.product_version_id == version_id
                && (page.page_type == PAGE_ENTITY || page.page_type == PAGE_CONCEPT)
        })
        .map(|page| format!("- {} = {}", page.slug, page.title))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Unconfigured chat yields no items, so the caller falls back to graph nodes.
fn request_slug_items(
    model: &str,
    body: &str,
    previous: &str,
    title: &str,
    language: &str,
) -> Vec<taxonomy::ExtractedItem> {
    let (system, user) = candidate_slug_prompt(body, previous, title, language);
    let raw = if crate::enrichment::chat_http_configured() {
        crate::enrichment::chat_complete_wiki(&system, &user, model).unwrap_or_default()
    } else {
        String::new()
    };
    parse_extraction(&raw)
}

fn graph_entity_candidates(
    store: &WikiJob,
    version_id: Uuid,
    document_id: Uuid,
    chunks: &[Chunk],
) -> Vec<Candidate> {
    let nodes: Vec<_> = store
        .graph
        .values()
        .filter(|node| node.version_id == version_id && node.document_id == document_id)
        .collect();
    taxonomy::candidates_from_graph(&nodes, chunks)
}

/// Keep a typed slug. A bare slug is prefixed; an unknown page type becomes entity.
fn candidate_from_extracted(item: taxonomy::ExtractedItem) -> Candidate {
    let page_type = if ALL_PAGE_TYPES.contains(&item.page_type.as_str()) {
        item.page_type
    } else {
        PAGE_ENTITY.into()
    };
    let slug = if item.slug.is_empty() {
        typed_slug(&page_type, &item.name)
    } else if item.slug.contains('/') {
        item.slug
    } else {
        format!("{page_type}/{}", item.slug)
    };
    Candidate {
        title: item.name,
        slug,
        page_type,
        aliases: item.aliases,
        about: item.description,
        details: item.details,
        source_refs: Vec::new(),
    }
}

fn index_wiki_page(
    store: &mut WikiJob,
    version_id: Uuid,
    document_id: Uuid,
    slug: &str,
    title: &str,
    content: &str,
) {
    let (vector_on, keyword_on) = wiki_index_channels(store, version_id);
    let ch = Chunk {
        id: Uuid::new_v4(),
        document_id,
        product_version_id: version_id,
        chunk_type: "wiki_page".into(),
        content: content.to_string(),
        context_header: slug.to_string(),
        start_at: 0,
        end_at: content.chars().count() as i32,
        parent_chunk_id: None,
        generated_questions: Vec::new(),
        source_locator: None,
    };
    let _ = crate::index::index_one_in(&mut store.embeddings, &ch, title, vector_on, keyword_on);
    store.chunks.insert(ch.id, ch);
}

fn linkify_version(store: &mut WikiJob, version_id: Uuid) {
    let refs: Vec<LinkRef> = published_version_pages(store, version_id)
        .flat_map(published_link_refs)
        .collect();
    if refs.is_empty() {
        return;
    }
    let slugs: Vec<String> = store
        .wiki
        .values()
        .filter(|p| p.product_version_id == version_id)
        .map(|p| p.slug.clone())
        .collect();
    for slug in slugs {
        let Some(page) = store.wiki.get(&(version_id, slug.clone())).cloned() else {
            continue;
        };
        let (next, changed) = linkify_content(&page.content, &refs, &page.slug);
        if changed && let Some(p) = store.wiki.get_mut(&(version_id, slug)) {
            p.content = next;
        }
    }
}

/// Published pages of one version, in stored map order.
fn published_version_pages(store: &WikiJob, version_id: Uuid) -> impl Iterator<Item = &WikiPage> {
    store.wiki.values().filter(move |page| {
        page.product_version_id == version_id && page.status == crate::WikiStatus::Published
    })
}

/// A published page is linked by its title, then by each alias, in stored order.
fn published_link_refs(page: &WikiPage) -> impl Iterator<Item = LinkRef> + '_ {
    std::iter::once(LinkRef {
        slug: page.slug.clone(),
        match_text: page.title.clone(),
    })
    .chain(page.aliases.iter().map(|alias| LinkRef {
        slug: page.slug.clone(),
        match_text: alias.clone(),
    }))
}

/// Heading, a blank line, then one line per other published page.
/// The page being written is omitted so the listing does not cite itself.
fn system_listing_markdown(
    store: &WikiJob,
    version_id: Uuid,
    excluded_page_type: &str,
    heading: &str,
    compare: impl Fn(&WikiPage, &WikiPage) -> std::cmp::Ordering,
    line: impl Fn(&WikiPage) -> String,
) -> String {
    let mut pages: Vec<WikiPage> = published_version_pages(store, version_id)
        .filter(|page| page.page_type != excluded_page_type)
        .cloned()
        .collect();
    pages.sort_by(compare);
    let mut lines = vec![heading.to_string(), String::new()];
    lines.extend(pages.iter().map(line));
    lines.join("\n")
}

/// Index lists every other published page by type, then title.
/// The summary is set after the page exists.
fn write_index_page(store: &mut WikiJob, version_id: Uuid) {
    let markdown = system_listing_markdown(
        store,
        version_id,
        PAGE_INDEX,
        "# Wiki index",
        |left, right| {
            left.page_type
                .cmp(&right.page_type)
                .then(left.title.cmp(&right.title))
        },
        |page| format!("- [[{}|{}]] ({})", page.slug, page.title, page.page_type),
    );
    upsert_system_page(store, version_id, PAGE_INDEX, "Index", &markdown);
    if let Some(page) = store.wiki.get_mut(&(version_id, PAGE_INDEX.to_string())) {
        page.summary = "Wiki index".into();
    }
}

/// Entity or concept page that still needs a folder path.
struct TaxonomySubject {
    slug: String,
    title: String,
    page_type: String,
    about: String,
}

fn plan_and_apply_taxonomy(store: &mut WikiJob, version_id: Uuid, slugs: &[(String, String)]) {
    let pool = existing_folder_paths(store, version_id);
    let items = taxonomy_subjects(store, version_id, slugs);
    if items.is_empty() {
        return;
    }
    let item_texts = items
        .iter()
        .map(|item| (item.title.clone(), item.about.clone()))
        .collect::<Vec<_>>();
    let selected = select_relevant_folders(&pool, &item_texts);
    let mut planned = request_taxonomy_paths(store, version_id, &selected, &items);
    for item in items {
        place_taxonomy_item(store, version_id, item, &mut planned, &selected);
    }
}

/// Model folder paths keyed by slug. A missing or empty reply plans nothing.
fn request_taxonomy_paths(
    store: &WikiJob,
    version_id: Uuid,
    selected: &[Vec<String>],
    items: &[TaxonomySubject],
) -> std::collections::HashMap<String, Vec<String>> {
    let model = version_wiki_model(store, version_id);
    let tree = folder_tree_listing(selected);
    let block = taxonomy_subject_block(items);
    let raw = crate::enrichment::chat_complete(
        r#"Assign each wiki item a directory path. JSON only:
{"assignments":[{"slug":"entity/x","path":["Entities","Hardware"]}]}
Reuse existing folders when they fit. Max 3 levels. Do not invent facts."#,
        &format!("Existing folders:\n{tree}\nItems:\n{block}"),
        &model,
    )
    .unwrap_or_default();
    parse_taxonomy_assignments(&raw)
}

/// A non-empty planned path wins. Otherwise the page type and title pick a fallback.
/// A page that already has both a category and a folder is left alone.
fn place_taxonomy_item(
    store: &mut WikiJob,
    version_id: Uuid,
    item: TaxonomySubject,
    planned: &mut std::collections::HashMap<String, Vec<String>>,
    selected: &[Vec<String>],
) {
    let path = planned
        .remove(&item.slug)
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| fallback_path(&item.page_type, &item.title, selected));
    let folder_id = ensure_folder_path(store, version_id, &path);
    if let Some(page) = store.wiki.get_mut(&(version_id, item.slug))
        && (page.category_path.is_empty() || page.folder_id.is_none())
    {
        page.category_path = path;
        page.folder_id = folder_id;
    }
}

fn taxonomy_subjects(
    store: &WikiJob,
    version_id: Uuid,
    slugs: &[(String, String)],
) -> Vec<TaxonomySubject> {
    let mut items = Vec::new();
    for (slug, title) in slugs {
        let Some(page) = store.wiki.get(&(version_id, slug.clone())) else {
            continue;
        };
        if page.page_type != PAGE_ENTITY && page.page_type != PAGE_CONCEPT {
            continue;
        }
        items.push(TaxonomySubject {
            slug: slug.clone(),
            title: title.clone(),
            page_type: page.page_type.clone(),
            about: page.summary.clone(),
        });
    }
    items
}

fn folder_tree_listing(paths: &[Vec<String>]) -> String {
    let mut tree = String::new();
    for path in paths {
        tree.push_str(&format!("- {}\n", path.join(" / ")));
    }
    if tree.is_empty() {
        tree.push_str("(empty — invent a shallow tree)\n");
    }
    tree
}

fn taxonomy_subject_block(items: &[TaxonomySubject]) -> String {
    let mut block = String::new();
    for item in items {
        block.push_str(&format!(
            "- slug: {} | title: {} | type: {} | about: {}\n",
            item.slug, item.title, item.page_type, item.about
        ));
    }
    block
}

fn ensure_folder_path(store: &mut WikiJob, version_id: Uuid, path: &[String]) -> Option<Uuid> {
    if path.is_empty() {
        return None;
    }
    let mut parent = None;
    let mut last = None;
    for (i, name) in path.iter().enumerate() {
        let joined = path[..=i].join("/");
        if let Some(existing) = store
            .wiki_folders
            .values()
            .find(|f| f.product_version_id == version_id && f.path == joined)
        {
            parent = Some(existing.id);
            last = Some(existing.id);
            continue;
        }
        let id = Uuid::new_v4();
        store.wiki_folders.insert(
            id,
            WikiFolder {
                id,
                product_version_id: version_id,
                parent_id: parent,
                name: name.clone(),
                path: joined,
                depth: (i as i32) + 1,
                sort_order: i as i32,
            },
        );
        parent = Some(id);
        last = Some(id);
    }
    last
}

fn prune_empty_folders(store: &mut WikiJob, version_id: Uuid) {
    let used: Vec<String> = store
        .wiki
        .values()
        .filter(|p| p.product_version_id == version_id)
        .flat_map(|p| (1..=p.category_path.len()).map(|n| p.category_path[..n].join("/")))
        .collect();
    store
        .wiki_folders
        .retain(|_, f| f.product_version_id != version_id || used.iter().any(|p| p == &f.path));
}

/// Log lists every other published page by title.
fn write_log_page(store: &mut WikiJob, version_id: Uuid) {
    let markdown = system_listing_markdown(
        store,
        version_id,
        PAGE_LOG,
        "# Wiki log",
        |left, right| left.title.cmp(&right.title),
        |page| {
            format!(
                "- published [[{}|{}]] ({})",
                page.slug, page.title, page.page_type
            )
        },
    );
    upsert_system_page(store, version_id, PAGE_LOG, "Log", &markdown);
}

/// Two or more published entity pages become a synthesis and a comparison.
/// Fewer entities leave both pages unwritten.
fn write_synthesis_pages(store: &mut WikiJob, version_id: Uuid) {
    let entities = published_entity_pages(store, version_id);
    if entities.len() < 2 {
        return;
    }
    upsert_system_page(
        store,
        version_id,
        PAGE_SYNTHESIS,
        "Synthesis",
        &entity_synthesis_markdown(&entities),
    );
    upsert_system_page(
        store,
        version_id,
        PAGE_COMPARISON,
        "Comparison",
        &entity_comparison_markdown(&entities),
    );
}

fn published_entity_pages(store: &WikiJob, version_id: Uuid) -> Vec<WikiPage> {
    store
        .wiki
        .values()
        .filter(|page| {
            page.product_version_id == version_id
                && page.status == crate::WikiStatus::Published
                && page.page_type == PAGE_ENTITY
        })
        .cloned()
        .collect()
}

fn entity_synthesis_markdown(entities: &[WikiPage]) -> String {
    let names = entities
        .iter()
        .map(|entity| entity.title.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let sections = entities
        .iter()
        .map(|entity| format!("## {}\n\n{}", entity.title, entity.summary))
        .collect::<Vec<_>>()
        .join("\n\n");
    format!("# Synthesis\n\nCovers {names}.\n\n{sections}")
}

/// A pipe inside a summary becomes a slash so the row stays one cell.
fn entity_comparison_markdown(entities: &[WikiPage]) -> String {
    let rows = entities
        .iter()
        .map(|entity| {
            format!(
                "| [[{}|{}]] | {} |",
                entity.slug,
                entity.title,
                entity.summary.replace('|', "/")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("# Comparison\n\n| Item | Summary |\n|---|---|\n{rows}")
}

fn upsert_system_page(
    store: &mut WikiJob,
    version_id: Uuid,
    slug: &str,
    title: &str,
    content: &str,
) {
    let id = store
        .wiki
        .get(&(version_id, slug.to_string()))
        .map(|p| p.id)
        .unwrap_or_else(Uuid::new_v4);
    let mut page = WikiPage::published(
        id,
        version_id,
        slug.to_string(),
        title.into(),
        content.to_string(),
        slug.to_string(),
        content.chars().take(240).collect(),
    );
    // System pages also derive from document content. Preserve their source
    // dependencies so tombstone/reparse invalidation covers syntheses and logs.
    for source in published_version_pages(store, version_id).filter(|source| source.slug != slug) {
        page.source_refs.extend(source.source_refs.iter().copied());
        page.chunk_refs.extend(source.chunk_refs.iter().copied());
    }
    page.source_refs.sort_unstable();
    page.source_refs.dedup();
    page.chunk_refs.sort_unstable();
    page.chunk_refs.dedup();
    store.wiki.insert((version_id, slug.to_string()), page);
    store
        .chunks
        .retain(|_, c| !(c.product_version_id == version_id && c.context_header == slug));
    index_wiki_page(store, version_id, Uuid::nil(), slug, title, content);
}

/// Citing pages become stale retractions. Other documents that still cite those
/// pages are mapped again, but only onto slugs this deletion touched. No
/// document id returns no updates.
fn retract_document_updates(
    store: &mut WikiJob,
    version_id: Uuid,
    op: &WikiPendingOp,
) -> Result<Vec<SlugUpdate>, String> {
    let Some(document_id) = op.document_id else {
        return Ok(Vec::new());
    };
    let affected = pages_citing_document(store, version_id, document_id);
    let affected_slugs: std::collections::HashSet<String> =
        affected.iter().map(|page| page.slug.clone()).collect();
    let deleted_title = stored_document_title(store, document_id, &op.title);
    let deleted_summary = first_summary_content(&affected);
    let subject = SlugSubject {
        document_id,
        doc_title: &deleted_title,
        language: "",
        doc_summary: "",
    };
    let mut updates = stale_page_retractions(&affected, subject, &deleted_summary);
    for survivor in other_citing_documents(&affected, document_id) {
        updates.extend(
            map_document(store, version_id, survivor)?
                .into_iter()
                .filter(|update| affected_slugs.contains(&update.slug)),
        );
    }
    Ok(updates)
}

fn pages_citing_document(store: &WikiJob, version_id: Uuid, document_id: Uuid) -> Vec<WikiPage> {
    store
        .wiki
        .values()
        .filter(|page| {
            page.product_version_id == version_id && page.source_refs.contains(&document_id)
        })
        .cloned()
        .collect()
}

/// The stored document title wins. A missing document keeps the operation title.
fn stored_document_title(store: &WikiJob, document_id: Uuid, fallback: &str) -> String {
    store
        .documents
        .get(&document_id)
        .map(|document| document.title.clone())
        .unwrap_or_else(|| fallback.to_string())
}

/// The first summary page body is the shared retraction text.
fn first_summary_content(pages: &[WikiPage]) -> String {
    pages
        .iter()
        .filter(|page| page.page_type == PAGE_SUMMARY)
        .map(|page| page.content.clone())
        .next()
        .unwrap_or_default()
}

fn stale_page_retractions(
    pages: &[WikiPage],
    subject: SlugSubject<'_>,
    summary: &str,
) -> Vec<SlugUpdate> {
    pages
        .iter()
        .map(|page| {
            SlugUpdate::retraction(
                subject,
                page.slug.clone(),
                "retractStale",
                &page.title,
                summary.to_string(),
            )
        })
        .collect()
}

/// Documents that still cite an affected page, excluding the one being retracted.
fn other_citing_documents(
    pages: &[WikiPage],
    document_id: Uuid,
) -> std::collections::HashSet<Uuid> {
    let mut survivors = std::collections::HashSet::new();
    for page in pages {
        survivors.extend(
            page.source_refs
                .iter()
                .copied()
                .filter(|source| *source != document_id),
        );
    }
    survivors
}

fn reduce_slug(store: &mut WikiJob, version_id: Uuid, op: &WikiPendingOp) -> Result<(), String> {
    let Some(page) = store.wiki.get(&(version_id, op.slug.clone())).cloned() else {
        return Ok(());
    };
    if page.status != crate::WikiStatus::Published {
        return Ok(());
    }
    fill_empty_page_type(store, version_id, &op.slug);
    let (vector_on, keyword_on) = wiki_index_channels(store, version_id);
    let chunk = reduced_wiki_chunk(
        version_id,
        &page,
        matching_reduced_chunk(store, version_id, &page),
    );
    crate::index::index_one_in(
        &mut store.embeddings,
        &chunk,
        &page.title,
        vector_on,
        keyword_on,
    )?;
    store.chunks.insert(chunk.id, chunk);
    Ok(())
}

/// An empty type is the legacy summary page. Any other type stays as stored.
fn fill_empty_page_type(store: &mut WikiJob, version_id: Uuid, slug: &str) {
    if let Some(page) = store.wiki.get_mut(&(version_id, slug.to_string()))
        && page.page_type.is_empty()
    {
        page.page_type = "summary".into();
    }
}

/// No stored version still indexes both channels.
fn wiki_index_channels(store: &WikiJob, version_id: Uuid) -> (bool, bool) {
    let version = store.versions.get(&version_id);
    (
        version.is_none_or(|version| version.vector_enabled),
        version.is_none_or(|version| version.keyword_enabled),
    )
}

/// A wiki chunk with this page's body or slug is the same page.
fn matching_reduced_chunk(store: &WikiJob, version_id: Uuid, page: &WikiPage) -> Option<Chunk> {
    store
        .chunks
        .values()
        .find(|chunk| {
            chunk.product_version_id == version_id
                && chunk.chunk_type == "wiki_page"
                && (chunk.content == page.content || chunk.context_header == page.slug)
        })
        .cloned()
}

/// Refresh the matched chunk in place. A new page gets a fresh id and no document.
fn reduced_wiki_chunk(version_id: Uuid, page: &WikiPage, existing: Option<Chunk>) -> Chunk {
    let end_at = page.content.chars().count() as i32;
    if let Some(mut chunk) = existing {
        chunk.content = page.content.clone();
        chunk.end_at = end_at;
        return chunk;
    }
    Chunk {
        id: Uuid::new_v4(),
        document_id: Uuid::nil(),
        product_version_id: version_id,
        chunk_type: "wiki_page".into(),
        content: page.content.clone(),
        context_header: page.slug.clone(),
        start_at: 0,
        end_at,
        parent_chunk_id: None,
        generated_questions: Vec::new(),
        source_locator: None,
    }
}

fn push_op(
    store: &mut WikiJob,
    lane: &str,
    version_id: Uuid,
    op: &str,
    document_id: Option<Uuid>,
    slug: &str,
    title: &str,
) {
    if lane == TYPE_WIKI_INGEST
        && let Some(did) = document_id
    {
        store.wiki_ops.retain(|o| {
            !(o.lane == TYPE_WIKI_INGEST
                && o.version_id == version_id
                && o.document_id == Some(did)
                && o.op == op
                && o.claimed_at.is_none())
        });
    }
    store.wiki_op_seq += 1;
    store.wiki_ops.push(WikiPendingOp {
        id: store.wiki_op_seq,
        lane: lane.into(),
        version_id,
        op: op.into(),
        document_id,
        slug: slug.into(),
        title: title.into(),
        claimed_at: None,
        fail_count: 0,
    });
}

fn claim_lane(
    store: &mut WikiJob,
    lane: &str,
    version_id: Uuid,
    limit: usize,
) -> Vec<WikiPendingOp> {
    let stale_before = Utc::now() - Duration::minutes(STALE_CLAIM_MIN as i64);
    let mut out = Vec::new();
    let now = Utc::now();
    for op in &mut store.wiki_ops {
        if op.lane != lane || op.version_id != version_id {
            continue;
        }
        let reclaimable = op.claimed_at.is_none_or(|at| at <= stale_before);
        if !reclaimable {
            continue;
        }
        op.claimed_at = Some(now);
        out.push(op.clone());
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn trim_ops(store: &mut WikiJob, ids: &[i64]) {
    store.wiki_ops.retain(|o| {
        if !ids.contains(&o.id) {
            return true;
        }
        o.fail_count > 0 && o.fail_count <= MAX_FAIL_RETRIES && o.claimed_at.is_none()
    });
}

fn clear_lane(store: &mut WikiJob, lane: &str, version_id: Uuid) {
    store
        .wiki_ops
        .retain(|o| !(o.lane == lane && o.version_id == version_id));
}

fn schedule_trigger(
    store: &mut WikiJob,
    task_type: &str,
    version_id: Uuid,
    delay_secs: u64,
    task_id: &str,
) {
    let already = store.queue.iter().any(|j| {
        j.task_type == task_type
            && j.payload.get("task_id").and_then(|v| v.as_str()) == Some(task_id)
    });
    if already {
        return;
    }
    store.enqueue(
        task_type,
        platform::QUEUE_WIKI,
        serde_json::json!({
            "product_version_id": version_id,
            "delay_secs": delay_secs,
            "task_id": task_id,
        }),
    );
}

fn try_slug_lock(store: &mut WikiJob, version_id: Uuid, slug: &str) -> bool {
    let key = slug_lock_key(version_id, slug);
    let now = Utc::now();
    if let Some(held) = store.wiki_slug_locks.get(&key)
        && now.signed_duration_since(*held) < Duration::seconds(SLUG_LOCK_TTL_SECS)
    {
        return false;
    }
    store.wiki_slug_locks.insert(key, now);
    true
}

fn release_slug_lock(store: &mut WikiJob, version_id: Uuid, slug: &str) {
    store
        .wiki_slug_locks
        .remove(&slug_lock_key(version_id, slug));
}

fn reserve_inflight(store: &mut WikiJob, version_id: Uuid) -> bool {
    let live = store
        .wiki_inflight
        .get(&version_id)
        .is_some_and(|at| Utc::now().signed_duration_since(*at) < Duration::seconds(90));
    if live {
        return false;
    }
    store.wiki_inflight.insert(version_id, Utc::now());
    true
}

fn release_inflight(store: &mut WikiJob, version_id: Uuid) {
    store.wiki_inflight.remove(&version_id);
}

fn slug_for(title: &str, id: Uuid) -> String {
    let s: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    format!("{s}-{}", &id.to_string()[..8])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Chunk, Document, ProductVersion};

    fn seed() -> (WikiJob, Uuid, Uuid) {
        let mut s = WikiJob::default();
        let v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        let vid = v.id;
        s.version_id = vid;
        s.versions.insert(vid, v);
        let doc = Document::new(
            vid,
            "Alpha".into(),
            "a.txt".into(),
            1,
            "h".into(),
            "h".into(),
        );
        let did = doc.id;
        s.documents.insert(did, doc);
        let c = Chunk {
            id: Uuid::new_v4(),
            document_id: did,
            product_version_id: vid,
            chunk_type: "text".into(),
            content: "body of alpha".into(),
            context_header: String::new(),
            start_at: 0,
            end_at: 13,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        s.chunks.insert(c.id, c);
        (s, vid, did)
    }

    #[test]
    fn constants_match_brain() {
        assert_eq!(INGEST_DEBOUNCE_SECS, 30);
        assert_eq!(RETRACT_DEBOUNCE_SECS, 5);
        assert_eq!(FOLLOW_UP_DEBOUNCE_SECS, 5);
        assert_eq!(FINALIZE_DEBOUNCE_SECS, 20);
        assert_eq!(BATCH_DOCS, 5);
        assert_eq!(REDUCE_PARALLEL, 10);
        assert_eq!(LOCK_RETRY_SECS, 15);
        assert_eq!(STALE_CLAIM_MIN, 90);
        assert_eq!(ASSEMBLE_RUNE_CAP, 32768);
        assert_eq!(INFLIGHT_DEFAULT, 4);
    }

    #[test]
    fn enqueue_coalesces_ingest_trigger_and_keeps_two_ops() {
        let (mut s, vid, did) = seed();
        let doc2 = Document::new(
            vid,
            "Beta".into(),
            "b.txt".into(),
            1,
            "h".into(),
            "h".into(),
        );
        let did2 = doc2.id;
        s.documents.insert(did2, doc2);
        enqueue_ingest_on_job(&mut s, vid, did);
        enqueue_ingest_on_job(&mut s, vid, did2);
        assert_eq!(
            s.wiki_ops
                .iter()
                .filter(|o| o.lane == TYPE_WIKI_INGEST)
                .count(),
            2
        );
        let triggers: Vec<_> = s
            .queue
            .iter()
            .filter(|j| j.task_type == TYPE_WIKI_INGEST)
            .collect();
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0].payload["delay_secs"], 30);
        assert_eq!(
            triggers[0].payload["task_id"].as_str().unwrap(),
            ingest_task_id(vid)
        );
    }

    #[test]
    fn lanes_do_not_mix() {
        let (mut s, vid, did) = seed();
        enqueue_ingest_on_job(&mut s, vid, did);
        process_ingest_on_job(&mut s, vid).unwrap();
        assert!(
            s.wiki_ops.iter().all(|o| o.lane == TYPE_WIKI_FINALIZE),
            "ingest lane drained; leftover is finalize"
        );
        assert!(
            s.queue
                .iter()
                .any(|j| { j.task_type == TYPE_WIKI_FINALIZE && j.payload["delay_secs"] == 20 })
        );
        let finalize_n = s
            .wiki_ops
            .iter()
            .filter(|o| o.lane == TYPE_WIKI_FINALIZE)
            .count();
        process_finalize_on_job(&mut s, vid).unwrap();
        assert!(
            s.wiki_ops
                .iter()
                .filter(|o| o.lane == TYPE_WIKI_FINALIZE)
                .count()
                < finalize_n
                || finalize_n == 0
        );
        assert!(!s.wiki.is_empty());
    }

    #[test]
    fn tombstone_skips_ingest_and_still_finalizes() {
        let (mut s, vid, did) = seed();
        if let Some(d) = s.documents.get_mut(&did) {
            d.parse_status = crate::ParseStatus::Finalizing;
            d.pending_subtasks_count = 1;
        }
        write_tombstone_on_job(&mut s, vid, did);
        enqueue_ingest_on_job(&mut s, vid, did);
        assert_eq!(s.documents[&did].pending_subtasks_count, 0);
        assert!(s.wiki.is_empty());
    }

    #[test]
    fn stale_claim_is_reclaimable() {
        let (mut s, vid, did) = seed();
        enqueue_ingest_on_job(&mut s, vid, did);
        s.wiki_ops[0].claimed_at = Some(Utc::now() - Duration::minutes(91));
        let claimed = claim_lane(&mut s, TYPE_WIKI_INGEST, vid, 5);
        assert_eq!(claimed.len(), 1);
    }

    #[test]
    fn batch_caps_at_five_and_schedules_follow_up() {
        let (mut s, vid, _) = seed();
        for i in 0..6 {
            let doc = Document::new(
                vid,
                format!("D{i}"),
                format!("d{i}.txt"),
                1,
                "h".into(),
                "h".into(),
            );
            let did = doc.id;
            s.documents.insert(did, doc);
            let c = Chunk {
                id: Uuid::new_v4(),
                document_id: did,
                product_version_id: vid,
                chunk_type: "text".into(),
                content: format!("body {i}"),
                context_header: String::new(),
                start_at: 0,
                end_at: 6,
                parent_chunk_id: None,
                generated_questions: Vec::new(),
                source_locator: None,
            };
            s.chunks.insert(c.id, c);
            enqueue_ingest_on_job(&mut s, vid, did);
        }
        s.queue.clear();
        process_ingest_on_job(&mut s, vid).unwrap();
        let remaining = s
            .wiki_ops
            .iter()
            .filter(|o| o.lane == TYPE_WIKI_INGEST)
            .count();
        assert_eq!(remaining, 1);
        assert!(s.queue.iter().any(|j| j.task_type == TYPE_WIKI_INGEST));
    }

    #[test]
    fn wiki_disabled_skips_without_error() {
        let (mut s, vid, did) = seed();
        s.versions.get_mut(&vid).unwrap().wiki_enabled = false;
        enqueue_ingest_on_job(&mut s, vid, did);
        process_ingest_on_job(&mut s, vid).unwrap();
        let remaining = s
            .wiki_ops
            .iter()
            .filter(|o| o.lane == TYPE_WIKI_INGEST)
            .count();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn map_lock_conflict_keeps_op_and_skips_finalize() {
        let (mut s, vid, did) = seed();
        s.documents.get_mut(&did).unwrap().pending_subtasks_count = 1;
        let slug = summary_slug(did);
        s.wiki_slug_locks
            .insert(slug_lock_key(vid, &slug), Utc::now());
        enqueue_ingest_on_job(&mut s, vid, did);
        s.queue.clear();
        process_ingest_on_job(&mut s, vid).unwrap();
        assert_eq!(s.documents[&did].pending_subtasks_count, 1);
        let left = s
            .wiki_ops
            .iter()
            .filter(|o| o.lane == TYPE_WIKI_INGEST && o.document_id == Some(did))
            .count();
        assert_eq!(left, 1);
        assert_eq!(
            s.wiki_ops
                .iter()
                .find(|o| o.document_id == Some(did))
                .unwrap()
                .fail_count,
            1
        );
    }

    #[test]
    fn slug_lock_key_format() {
        let vid = Uuid::nil();
        assert_eq!(
            slug_lock_key(vid, "alpha"),
            format!("wiki:slug:{vid}:alpha")
        );
        assert_eq!(tombstone_key(vid, vid), format!("wiki:deleted:{vid}:{vid}"));
        assert!(finalize_task_id(vid).starts_with("wiki-finalize-"));
    }

    #[test]
    fn map_writes_summary_entity_and_index_and_linkifies() {
        let (mut s, vid, did) = seed();
        s.graph.insert(
            (vid, did, "Alpha".into()),
            crate::GraphNode {
                version_id: vid,
                document_id: did,
                name: "Alpha".into(),
                chunk_ids: vec![],
            },
        );
        s.graph.insert(
            (vid, did, "Beta".into()),
            crate::GraphNode {
                version_id: vid,
                document_id: did,
                name: "Beta".into(),
                chunk_ids: vec![],
            },
        );
        if let Some(c) = s.chunks.values_mut().find(|c| c.document_id == did) {
            c.content = "body of Alpha and Beta".into();
            c.end_at = c.content.chars().count() as i32;
        }
        enqueue_ingest_on_job(&mut s, vid, did);
        process_ingest_on_job(&mut s, vid).unwrap();
        process_finalize_on_job(&mut s, vid).unwrap();
        assert!(
            s.wiki
                .values()
                .any(|p| p.page_type == PAGE_SUMMARY && p.product_version_id == vid)
        );
        assert!(s.wiki.contains_key(&(vid, summary_slug(did))));
        assert!(
            s.wiki
                .values()
                .any(|p| p.page_type == PAGE_ENTITY && p.title == "Alpha")
        );
        let index = s.wiki.get(&(vid, PAGE_INDEX.to_string())).expect("index");
        assert_eq!(index.page_type, PAGE_INDEX);
        assert!(index.content.contains("[["));
        let entity = s
            .wiki
            .values()
            .find(|p| p.page_type == PAGE_ENTITY)
            .unwrap();
        assert!(entity.source_refs.contains(&did));
        assert!(
            s.wiki_folders
                .values()
                .any(|f| f.product_version_id == vid && f.path.starts_with("Entities"))
        );
        assert!(entity.folder_id.is_some());
        assert!(s.wiki.contains_key(&(vid, PAGE_SYNTHESIS.to_string())));
        assert!(s.wiki.contains_key(&(vid, PAGE_COMPARISON.to_string())));
        assert!(s.wiki.contains_key(&(vid, PAGE_LOG.to_string())));
        assert!(
            s.wiki_ops.iter().any(|o| o.op == OP_FOLDER_PRUNE)
                || s.wiki_folders.values().any(|f| f.product_version_id == vid)
        );
    }

    #[test]
    fn wiki_chat_model_prefers_synthesis() {
        let mut v = ProductVersion::new(Uuid::new_v4(), "v1".into());
        assert_eq!(v.wiki_chat_model(), "stub-chat");
        v.wiki_synthesis_model_id = "wiki-chat".into();
        assert_eq!(v.wiki_chat_model(), "wiki-chat");
    }

    #[test]
    fn second_doc_unions_source_refs_on_same_slug() {
        let (mut s, vid, did) = seed();
        s.graph.insert(
            (vid, did, "Alpha".into()),
            crate::GraphNode {
                version_id: vid,
                document_id: did,
                name: "Alpha".into(),
                chunk_ids: vec![],
            },
        );
        enqueue_ingest_on_job(&mut s, vid, did);
        process_ingest_on_job(&mut s, vid).unwrap();
        let first_refs = s
            .wiki
            .values()
            .find(|p| p.page_type == PAGE_ENTITY && p.title == "Alpha")
            .map(|p| p.source_refs.clone())
            .unwrap_or_default();
        let doc2 = Document::new(
            vid,
            "Other".into(),
            "b.txt".into(),
            1,
            "h".into(),
            "h".into(),
        );
        let did2 = doc2.id;
        s.documents.insert(did2, doc2);
        let c2 = Chunk {
            id: Uuid::new_v4(),
            document_id: did2,
            product_version_id: vid,
            chunk_type: "text".into(),
            content: "Alpha also appears here".into(),
            context_header: String::new(),
            start_at: 0,
            end_at: 22,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        s.chunks.insert(c2.id, c2.clone());
        s.graph.insert(
            (vid, did2, "Alpha".into()),
            crate::GraphNode {
                version_id: vid,
                document_id: did2,
                name: "Alpha".into(),
                chunk_ids: vec![c2.id],
            },
        );
        enqueue_ingest_on_job(&mut s, vid, did2);
        process_ingest_on_job(&mut s, vid).unwrap();
        let entity = s
            .wiki
            .values()
            .find(|p| p.page_type == PAGE_ENTITY && p.title == "Alpha")
            .unwrap();
        assert!(entity.source_refs.len() >= first_refs.len());
        assert!(entity.source_refs.contains(&did2) || entity.source_refs.len() > 1);

        enqueue_retract_on_job(&mut s, vid, did, "Alpha");
        process_ingest_on_job(&mut s, vid).unwrap();
        process_finalize_on_job(&mut s, vid).unwrap();
        let surviving = s
            .wiki
            .values()
            .find(|page| page.page_type == PAGE_ENTITY && page.title == "Alpha")
            .expect("shared slug must survive while the second source remains");
        assert!(!surviving.source_refs.contains(&did));
        assert!(surviving.source_refs.contains(&did2));
        assert!(!surviving.content.is_empty());
        enqueue_retract_on_job(&mut s, vid, did2, "Alpha");
        process_ingest_on_job(&mut s, vid).unwrap();
        process_finalize_on_job(&mut s, vid).unwrap();
        assert!(
            !s.wiki
                .values()
                .any(|page| page.page_type == PAGE_ENTITY && page.title == "Alpha")
        );
    }

    #[test]
    fn invalidated_draft_prose_is_not_reused_by_a_new_reducer() {
        let (mut store, version, document) = seed();
        enqueue_ingest_on_job(&mut store, version, document);
        process_ingest_on_job(&mut store, version).unwrap();
        process_finalize_on_job(&mut store, version).unwrap();
        for page in store.wiki.values_mut() {
            page.status = crate::WikiStatus::Draft;
            page.content = "INVALIDATED_SECRET_TEXT".into();
            page.summary = "INVALIDATED_SECRET_TEXT".into();
        }
        enqueue_ingest_on_job(&mut store, version, document);
        process_ingest_on_job(&mut store, version).unwrap();
        process_finalize_on_job(&mut store, version).unwrap();
        let published = store
            .wiki
            .values()
            .filter(|page| page.status == crate::WikiStatus::Published)
            .collect::<Vec<_>>();
        assert!(!published.is_empty());
        assert!(
            published
                .iter()
                .all(|page| !page.content.contains("INVALIDATED_SECRET_TEXT"))
        );
        assert!(
            published
                .iter()
                .filter(|page| matches!(page.page_type.as_str(), PAGE_LOG | PAGE_INDEX))
                .all(|page| page.source_refs.contains(&document))
        );
    }

    #[test]
    fn folder_prune_waits_while_ingest_pending() {
        let (mut s, vid, did) = seed();
        enqueue_ingest_on_job(&mut s, vid, did);
        process_ingest_on_job(&mut s, vid).unwrap();
        let extra = Document::new(
            vid,
            "More".into(),
            "c.txt".into(),
            1,
            "h".into(),
            "h".into(),
        );
        let did2 = extra.id;
        s.documents.insert(did2, extra);
        enqueue_ingest_on_job(&mut s, vid, did2);
        process_finalize_on_job(&mut s, vid).unwrap();
        assert!(
            s.wiki_ops
                .iter()
                .any(|o| o.op == OP_FOLDER_PRUNE && o.claimed_at.is_none()),
            "prune stays until ingest lane drains"
        );
    }
}
