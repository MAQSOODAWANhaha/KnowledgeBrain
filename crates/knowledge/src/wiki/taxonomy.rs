//! Candidate slugs + source citations. LLM JSON when available, else graph/heuristic.

use std::collections::{HashMap, HashSet};

use crate::{Chunk, GraphNode};
use serde::Deserialize;
use uuid::Uuid;

pub const PAGE_SUMMARY: &str = "summary";
pub const PAGE_ENTITY: &str = "entity";
pub const PAGE_CONCEPT: &str = "concept";
pub const PAGE_INDEX: &str = "index";
pub const PAGE_LOG: &str = "log";
pub const PAGE_SYNTHESIS: &str = "synthesis";
pub const PAGE_COMPARISON: &str = "comparison";

pub const ALL_PAGE_TYPES: [&str; 7] = [
    PAGE_SUMMARY,
    PAGE_ENTITY,
    PAGE_CONCEPT,
    PAGE_INDEX,
    PAGE_LOG,
    PAGE_SYNTHESIS,
    PAGE_COMPARISON,
];

#[derive(Debug, Clone, Deserialize)]
pub struct ExtractedItem {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub details: String,
    #[serde(default, rename = "type")]
    pub page_type: String,
}

#[derive(Debug, Default, Deserialize)]
struct CombinedExtraction {
    #[serde(default)]
    entities: Vec<ExtractedItem>,
    #[serde(default)]
    concepts: Vec<ExtractedItem>,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub title: String,
    pub slug: String,
    pub page_type: String,
    pub aliases: Vec<String>,
    pub about: String,
    pub details: String,
    pub source_refs: Vec<Uuid>,
}

pub fn typed_slug(page_type: &str, title: &str) -> String {
    let base: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = base.trim_matches('-');
    let base = if base.is_empty() { "page" } else { base };
    format!("{page_type}/{base}")
}

pub fn parse_extraction(raw: &str) -> Vec<ExtractedItem> {
    let trimmed = raw.trim();
    let json = extract_json_object(trimmed).unwrap_or(trimmed);
    let parsed: CombinedExtraction = serde_json::from_str(json).unwrap_or_default();
    let mut out = Vec::new();
    accept_extracted(&mut out, parsed.entities, PAGE_ENTITY);
    accept_extracted(&mut out, parsed.concepts, PAGE_CONCEPT);
    out
}

/// Entities and concepts use one rule. A missing type takes `default_page_type`;
/// a missing slug is derived from that type and the name. Blank and junk names
/// are dropped after the type is filled, so a present type still names the slug.
fn accept_extracted(
    out: &mut Vec<ExtractedItem>,
    items: Vec<ExtractedItem>,
    default_page_type: &str,
) {
    for mut item in items {
        if item.name.is_empty() {
            continue;
        }
        if item.page_type.is_empty() {
            item.page_type = default_page_type.into();
        }
        if item.slug.is_empty() {
            item.slug = typed_slug(&item.page_type, &item.name);
        }
        if !junk_item_name(&item.name) {
            out.push(item);
        }
    }
}

/// Figure IDs, hashes, lone numbers — not wiki items.
pub fn junk_item_name(name: &str) -> bool {
    let t = name.trim();
    if t.is_empty() {
        return true;
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if t.len() >= 16 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("图") && t.chars().any(|c| c.is_ascii_digit()) && t.chars().count() <= 8 {
        return true;
    }
    matches!(
        lower.as_str(),
        "tcp" | "udp" | "http" | "https" | "ipv4" | "ipv6"
    )
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end <= start {
        return None;
    }
    Some(&raw[start..=end])
}

pub fn candidates_from_graph(nodes: &[&GraphNode], _chunks: &[Chunk]) -> Vec<Candidate> {
    nodes
        .iter()
        .filter(|n| !n.name.trim().is_empty())
        .map(|n| {
            let slug = typed_slug(PAGE_ENTITY, &n.name);
            Candidate {
                title: n.name.clone(),
                slug,
                page_type: PAGE_ENTITY.into(),
                aliases: Vec::new(),
                about: n.name.clone(),
                details: String::new(),
                source_refs: Vec::new(),
            }
        })
        .collect()
}

pub fn cover_like_text(s: &str) -> bool {
    let head: String = s.chars().take(480).collect();
    (head.contains("版权声明") || head.contains("Copyright"))
        && (head.contains("完全公开") || head.contains("邮编") || head.contains("地址"))
}

pub fn cite_chunks(chunks: &[Chunk], name: &str, aliases: &[String]) -> Vec<Uuid> {
    let needles = citation_needles(name, aliases);
    if needles.is_empty() {
        return Vec::new();
    }
    let mut scored = text_citation_scores(chunks, &needles);
    // More mentions first. A cover page loses a tie so body text is preferred.
    scored.sort_by(|left, right| {
        right
            .hits
            .cmp(&left.hits)
            .then_with(|| left.cover.cmp(&right.cover))
    });
    preferred_citation_ids(&scored)
}

fn citation_needles(name: &str, aliases: &[String]) -> Vec<String> {
    let mut needles = vec![name.to_string()];
    needles.extend(aliases.iter().cloned());
    needles.retain(|needle| !needle.trim().is_empty());
    needles
}

struct CitationScore {
    hits: i32,
    cover: bool,
    chunk_id: Uuid,
}

fn text_citation_scores(chunks: &[Chunk], needles: &[String]) -> Vec<CitationScore> {
    let mut scored = Vec::new();
    for chunk in chunks {
        if chunk.chunk_type != "text" {
            continue;
        }
        let hits = needle_occurrences(&chunk.content, needles);
        if hits == 0 {
            continue;
        }
        scored.push(CitationScore {
            hits,
            cover: cover_like_text(&chunk.content),
            chunk_id: chunk.id,
        });
    }
    scored
}

/// Non-overlapping, ASCII-case-insensitive matches of every needle.
fn needle_occurrences(content: &str, needles: &[String]) -> i32 {
    let lower = content.to_ascii_lowercase();
    let mut hits = 0i32;
    for needle in needles {
        let needle = needle.to_ascii_lowercase();
        let mut from = 0;
        while let Some(at) = lower[from..].find(&needle) {
            hits += 1;
            from += at + needle.len();
            if from >= lower.len() {
                break;
            }
        }
    }
    hits
}

/// Body citations win. Cover pages are used only when nothing else matched.
fn preferred_citation_ids(scored: &[CitationScore]) -> Vec<Uuid> {
    let preferred: Vec<Uuid> = scored
        .iter()
        .filter(|score| !score.cover)
        .take(CITE_SNIPPETS_MAX)
        .map(|score| score.chunk_id)
        .collect();
    if !preferred.is_empty() {
        return preferred;
    }
    scored
        .iter()
        .take(CITE_SNIPPETS_MAX)
        .map(|score| score.chunk_id)
        .collect()
}

/// Brain `maxRunesPerCitationBatch`.
pub const MAX_RUNES_PER_CITATION_BATCH: usize = 12000;
/// Brain `maxCitationBatchConcurrency`.
pub const MAX_CITATION_BATCH_CONCURRENCY: usize = 4;

#[derive(Debug, Default, Deserialize)]
struct CitationFile {
    #[serde(default)]
    citations: HashMap<String, Vec<String>>,
    #[serde(default)]
    new_slugs: Vec<NewSlugItem>,
}

#[derive(Debug, Default, Deserialize)]
struct NewSlugItem {
    #[serde(default, rename = "type")]
    page_type: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    description: String,
    #[serde(default)]
    details: String,
    #[serde(default)]
    source_chunks: Vec<String>,
}

pub fn split_citation_batches(chunks: &[Chunk]) -> Vec<Vec<&Chunk>> {
    let mut batches: Vec<Vec<&Chunk>> = Vec::new();
    let mut current: Vec<&Chunk> = Vec::new();
    let mut runes = 0usize;
    for c in chunks {
        if c.chunk_type != "text" || c.content.trim().is_empty() {
            continue;
        }
        let n = c.content.chars().count();
        if !current.is_empty() && runes + n > MAX_RUNES_PER_CITATION_BATCH {
            batches.push(std::mem::take(&mut current));
            runes = 0;
        }
        current.push(c);
        runes += n;
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

pub fn render_candidate_slugs(items: &[Candidate]) -> String {
    items
        .iter()
        .filter(|c| c.page_type == PAGE_ENTITY || c.page_type == PAGE_CONCEPT)
        .map(|c| {
            let aliases = if c.aliases.is_empty() {
                String::new()
            } else {
                format!(" aliases=\"{}\"", c.aliases.join(", "))
            };
            format!(
                "- slug: {}, type: {}, name: {:?}{aliases}, description: {}",
                c.slug, c.page_type, c.title, c.about
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn render_chunks_xml(batch: &[&Chunk]) -> (String, Vec<(String, Uuid)>) {
    let mut xml = String::new();
    let mut map = Vec::new();
    for (i, c) in batch.iter().enumerate() {
        let alias = format!("c{i:03}");
        map.push((alias.clone(), c.id));
        xml.push_str(&format!(
            "<c id=\"{alias}\" index=\"{i}\">\n{}\n</c>\n",
            c.content
        ));
    }
    (xml, map)
}

pub struct CitationParse {
    pub citations: HashMap<String, Vec<String>>,
    pub new_slugs: Vec<(ExtractedItem, Vec<String>)>,
}

pub fn parse_citation_json(raw: &str) -> CitationParse {
    let trimmed = raw.trim();
    let json = extract_json_object(trimmed).unwrap_or(trimmed);
    let parsed: CitationFile = serde_json::from_str(json).unwrap_or_default();
    CitationParse {
        citations: parsed.citations,
        new_slugs: parsed
            .new_slugs
            .into_iter()
            .filter_map(accepted_new_slug)
            .collect(),
    }
}

/// A blank name is not a page. An empty type is `concept` only when the slug
/// already starts with `concept/`; otherwise it is `entity`. A slug containing
/// `/` is kept. An empty slug is derived from the type and name. Any other
/// slug is prefixed with that type.
fn accepted_new_slug(item: NewSlugItem) -> Option<(ExtractedItem, Vec<String>)> {
    if item.name.trim().is_empty() {
        return None;
    }
    let page_type = citation_page_type(&item.page_type, &item.slug);
    let slug = citation_slug(&page_type, &item.name, &item.slug);
    Some((
        ExtractedItem {
            name: item.name,
            slug,
            aliases: item.aliases,
            description: item.description,
            details: item.details,
            page_type,
        },
        item.source_chunks,
    ))
}

fn citation_page_type(page_type: &str, slug: &str) -> String {
    if !page_type.is_empty() {
        return page_type.to_string();
    }
    if slug.starts_with("concept/") {
        PAGE_CONCEPT.into()
    } else {
        PAGE_ENTITY.into()
    }
}

fn citation_slug(page_type: &str, name: &str, slug: &str) -> String {
    if slug.contains('/') {
        slug.to_string()
    } else if slug.is_empty() {
        typed_slug(page_type, name)
    } else {
        format!("{page_type}/{slug}")
    }
}

fn resolve_aliases(aliases: &[String], alias_to_id: &[(String, Uuid)]) -> Vec<Uuid> {
    aliases
        .iter()
        .filter_map(|a| alias_to_id.iter().find(|(k, _)| k == a).map(|(_, id)| *id))
        .collect()
}

fn drop_cover_refs(refs: &mut Vec<Uuid>, chunks: &[Chunk]) {
    let kept: Vec<Uuid> = refs
        .iter()
        .copied()
        .filter(|id| {
            chunks
                .iter()
                .find(|c| c.id == *id)
                .is_none_or(|c| !cover_like_text(&c.content))
        })
        .collect();
    if !kept.is_empty() {
        *refs = kept;
    }
}

fn classify_one_batch(
    model: &str,
    slugs_xml: &str,
    batch: &[&Chunk],
    language: &str,
) -> (HashMap<String, Vec<Uuid>>, Vec<Candidate>) {
    let (chunks_xml, alias_map) = render_chunks_xml(batch);
    // A chat failure is no citations for this batch, not a failed map.
    let raw = crate::enrichment::chat_complete_wiki(
        &citation_system_prompt(language),
        &citation_user_prompt(language, slugs_xml, &chunks_xml),
        model,
    )
    .unwrap_or_default();
    let parsed = parse_citation_json(&raw);
    let mut citations = HashMap::new();
    let mut news = Vec::new();
    for (slug, aliases) in parsed.citations {
        citations.insert(slug, resolve_aliases(&aliases, &alias_map));
    }
    for (item, aliases) in parsed.new_slugs {
        if let Some(candidate) = candidate_from_new_slug(item, &aliases, &alias_map) {
            news.push(candidate);
        }
    }
    (citations, news)
}

fn citation_system_prompt(language: &str) -> String {
    format!(
        "You are a precise citation system. Output JSON only. Never invent chunk ids. Write new_slugs text in {language}."
    )
}

fn citation_user_prompt(language: &str, slugs_xml: &str, chunks_xml: &str) -> String {
    format!(
        "<instructions>\nWrite any new_slugs names/descriptions/details in {language}. For each candidate slug, list chunk ids from <chunks> that substantively discuss it (a concrete fact, not a passing mention). Use the id attribute verbatim (c000). Omit candidates with no hits. A chunk may be cited by several slugs. If a significant item is missing from <candidate_slugs>, add it under new_slugs.\nOutput ONLY JSON: {{\"citations\":{{\"entity/x\":[\"c000\"]}},\"new_slugs\":[{{\"type\":\"entity\",\"name\":\"\",\"slug\":\"\",\"aliases\":[],\"description\":\"\",\"details\":\"\",\"source_chunks\":[\"c000\"]}}]}}\n</instructions>\n\n<candidate_slugs>\n{slugs_xml}\n</candidate_slugs>\n\n<chunks>\n{chunks_xml}\n</chunks>"
    )
}

/// A junk name is not a page. A type outside the wiki set becomes `entity`.
fn candidate_from_new_slug(
    item: ExtractedItem,
    chunk_aliases: &[String],
    alias_map: &[(String, Uuid)],
) -> Option<Candidate> {
    if junk_item_name(&item.name) {
        return None;
    }
    let page_type = if ALL_PAGE_TYPES.contains(&item.page_type.as_str()) {
        item.page_type
    } else {
        PAGE_ENTITY.into()
    };
    Some(Candidate {
        title: item.name,
        slug: item.slug,
        page_type,
        aliases: item.aliases,
        about: item.description,
        details: item.details,
        source_refs: resolve_aliases(chunk_aliases, alias_map),
    })
}

/// Brain Pass 1..N: `classifyChunkCitations`. No HTTP → empty (caller uses substring).
pub fn cite_with_llm(
    model: &str,
    candidates: &[Candidate],
    chunks: &[Chunk],
    language: &str,
) -> (HashMap<String, Vec<Uuid>>, Vec<Candidate>) {
    if !crate::enrichment::chat_http_configured() {
        return (HashMap::new(), Vec::new());
    }
    let slugs_xml = render_candidate_slugs(candidates);
    if slugs_xml.trim().is_empty() {
        return (HashMap::new(), Vec::new());
    }
    let batches = split_citation_batches(chunks);
    if batches.is_empty() {
        return (HashMap::new(), Vec::new());
    }
    merge_citation_batches(classify_citation_batches(
        model, &slugs_xml, &batches, language,
    ))
}

type CitationBatch = (HashMap<String, Vec<Uuid>>, Vec<Candidate>);

/// Workers take the next batch index until none remain. Merge order is finish order.
fn classify_citation_batches(
    model: &str,
    slugs_xml: &str,
    batches: &[Vec<&Chunk>],
    language: &str,
) -> Vec<CitationBatch> {
    let collected = std::sync::Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let workers = MAX_CITATION_BATCH_CONCURRENCY.min(batches.len()).max(1);
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if index >= batches.len() {
                        break;
                    }
                    let one = classify_one_batch(model, slugs_xml, &batches[index], language);
                    collected.lock().expect("cite batch mutex").push(one);
                }
            });
        }
    });
    collected.into_inner().expect("cite batch mutex")
}

/// Union chunk ids for each slug, then sort and drop duplicates. New pages stay in finish order.
fn merge_citation_batches(
    batches: Vec<CitationBatch>,
) -> (HashMap<String, Vec<Uuid>>, Vec<Candidate>) {
    let mut citations: HashMap<String, Vec<Uuid>> = HashMap::new();
    let mut news = Vec::new();
    for (part, extra) in batches {
        for (slug, ids) in part {
            citations.entry(slug).or_default().extend(ids);
        }
        news.extend(extra);
    }
    for ids in citations.values_mut() {
        ids.sort();
        ids.dedup();
    }
    (citations, news)
}

/// Brain `mergeCitationsIntoItems` + substring fallback for uncited slugs.
pub fn attach_citations(
    mut items: Vec<Candidate>,
    citations: HashMap<String, Vec<Uuid>>,
    news: Vec<Candidate>,
    chunks: &[Chunk],
) -> Vec<Candidate> {
    for item in &mut items {
        if let Some(ids) = citations.get(&item.slug) {
            item.source_refs = ids.clone();
        }
        fill_uncited_refs(item, chunks);
    }
    merge_new_slug_citations(&mut items, news, chunks);
    items
}

/// An empty ref list uses title and alias mentions.
/// Cover pages leave unless they are the only refs left.
fn fill_uncited_refs(item: &mut Candidate, chunks: &[Chunk]) {
    if item.source_refs.is_empty() {
        item.source_refs = cite_chunks(chunks, &item.title, &item.aliases);
    }
    drop_cover_refs(&mut item.source_refs, chunks);
}

/// A slug this pass already mapped absorbs the new page's chunk ids.
/// The mapped set is fixed first, so two new pages that share a slug both stay.
fn merge_new_slug_citations(items: &mut Vec<Candidate>, news: Vec<Candidate>, chunks: &[Chunk]) {
    let already_mapped: HashSet<String> = items.iter().map(|item| item.slug.clone()).collect();
    for mut candidate in news {
        if already_mapped.contains(&candidate.slug) {
            append_missing_chunk_ids(items, &candidate.slug, candidate.source_refs);
            continue;
        }
        fill_uncited_refs(&mut candidate, chunks);
        items.push(candidate);
    }
}

fn append_missing_chunk_ids(items: &mut [Candidate], slug: &str, refs: Vec<Uuid>) {
    let Some(item) = items.iter_mut().find(|item| item.slug == slug) else {
        return;
    };
    for id in refs {
        if !item.source_refs.contains(&id) {
            item.source_refs.push(id);
        }
    }
}

/// Brain `collectCitedChunkContent`: verbatim cited text, cover blocks dropped.
pub fn cited_verbatim(cited: &[&Chunk]) -> String {
    cited
        .iter()
        .filter(|c| !cover_like_text(&c.content))
        .map(|c| c.content.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn document_language(s: &str) -> &'static str {
    let total = s.chars().filter(|c| !c.is_whitespace()).count();
    if total == 0 {
        return "Chinese";
    }
    let cjk = s
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .count();
    if cjk * 5 >= total {
        "Chinese"
    } else {
        "English"
    }
}

pub fn candidate_slug_prompt(
    body: &str,
    previous: &str,
    title: &str,
    language: &str,
) -> (String, String) {
    let prev = if previous.trim().is_empty() {
        "(none — this is a new document)"
    } else {
        previous
    };
    let system = format!(
        "You are a knowledge extraction system. Return JSON only. This pass lists a lightweight candidate set; another pass attaches supporting chunks, so details are a short fallback only. Write ALL names, descriptions, and details in {language}."
    );
    let user = format!(
        "<document>\n<content>\n{body}\n</content>\n</document>\n\n<previous_slugs>\n{prev}\n</previous_slugs>\n\n# {title}\n\nReturn {{\"entities\":[],\"concepts\":[]}}. Each item: name, slug (entity/... or concept/...), aliases (same-thing only), description (one sentence, 15-40 words, WHAT this item is), details (1-3 sentences, under 300 characters, fallback only).\nReuse exact slugs from <previous_slugs> for the same item. Skip figure IDs, hashes, lone numbers, bare protocol names, and names only mentioned in passing. Write ALL names/descriptions/details in {language}. If there is no real text, return empty arrays."
    );
    (system, user)
}

pub fn wiki_summary_prompt(body: &str, listing: &str, language: &str) -> (String, String) {
    let system = format!(
        "You are a wiki editor. FIRST line MUST be: SUMMARY: {{one sentence, 15-40 words}}. Then structured Markdown. No preamble. Write the SUMMARY line and all Markdown in {language}."
    );
    let user = format!(
        "<document>\n<content>\n{body}\n</content>\n</document>\n\n<available_wiki_pages>\n{listing}\n</available_wiki_pages>\n\n<instructions>\n1. FIRST line: SUMMARY: {{one sentence, 15-40 words}}.\n2. Then a comprehensive Markdown summary of THIS document (key facts, arguments, conclusions).\n3. Use ## / ### only when the source has sections. End with ## Key Takeaways.\n4. Wiki-link only slugs listed above as [[slug|name]]. Do not invent slugs.\n5. Do not copy cover, address, copyright, or postal blocks.\n6. Write ALL output in {language}.\n7. If content has no real text: SUMMARY: No textual content was extractable from this document.\n</instructions>"
    );
    (system, user)
}

pub fn has_sufficient_text(body: &str) -> bool {
    let stripped = regex_lite_images(body);
    stripped.chars().filter(|c| !c.is_whitespace()).count() >= 10
}

fn regex_lite_images(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !s.is_char_boundary(i) {
            i += 1;
            continue;
        }
        if s[i..].starts_with("![")
            && let Some(end) = s[i..].find(')')
        {
            i += end + 1;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn split_summary_line(raw: &str) -> (String, String) {
    let t = raw.trim();
    for prefix in ["SUMMARY:", "Summary:", "summary:"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if let Some((line, body)) = rest.split_once('\n') {
                return (line.trim().to_string(), body.trim().to_string());
            }
            return (rest.trim().to_string(), String::new());
        }
    }
    (String::new(), t.to_string())
}

pub fn first_lede(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    let body = if t.starts_with('#') {
        t.split_once('\n')
            .map(|(_, rest)| rest.trim())
            .unwrap_or("")
    } else {
        t
    };
    let para = body
        .split("\n\n")
        .find(|p| !p.trim().is_empty())
        .unwrap_or(body);
    clip_runes(para.trim(), 240)
}

pub fn norm_item_name(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != '（' && *c != '）' && *c != '(' && *c != ')')
        .collect::<String>()
        .to_lowercase()
}

pub fn dedup_candidates(items: Vec<Candidate>) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    for incoming in items {
        if let Some(existing) = out
            .iter_mut()
            .find(|candidate| norm_item_name(&candidate.title) == norm_item_name(&incoming.title))
        {
            merge_same_title(existing, incoming);
        } else {
            out.push(incoming);
        }
    }
    out
}

/// The first title, slug, and page type stay. Aliases and source refs are
/// appended once. A longer about or details replaces the shorter text.
fn merge_same_title(existing: &mut Candidate, incoming: Candidate) {
    for alias in incoming.aliases {
        if !existing.aliases.iter().any(|kept| kept == &alias) {
            existing.aliases.push(alias);
        }
    }
    for source in incoming.source_refs {
        if !existing.source_refs.contains(&source) {
            existing.source_refs.push(source);
        }
    }
    if existing.about.len() < incoming.about.len() {
        existing.about = incoming.about;
    }
    if existing.details.len() < incoming.details.len() {
        existing.details = incoming.details;
    }
}

pub fn collect_text_chunks(store: &crate::WikiJob, document_id: Uuid) -> Vec<Chunk> {
    let mut chunks: Vec<_> = store
        .chunks
        .values()
        .filter(|c| c.document_id == document_id && c.chunk_type == "text")
        .cloned()
        .collect();
    chunks.sort_by_key(|c| c.start_at);
    chunks
}

/// Per-item page cap. Never dump the 32k assemble_body into a slug.
pub const ITEM_PAGE_RUNE_CAP: usize = 4000;
pub const SUMMARY_FALLBACK_RUNES: usize = 800;
const CITE_SNIPPETS_MAX: usize = 3;

fn clip_runes(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

/// Template fallback when Reduce LLM is off or failed. Never dump assemble_body.
pub fn page_content_for(
    page_type: &str,
    title: &str,
    about: &str,
    _cited: &[&Chunk],
    summary_llm: &str,
    full_body: &str,
) -> String {
    if page_type == PAGE_SUMMARY {
        let s = summary_llm.trim();
        if !s.is_empty() {
            return clip_runes(s, crate::wiki::ASSEMBLE_RUNE_CAP);
        }
        let lead = if !about.trim().is_empty() {
            about
        } else {
            full_body
        };
        return format!(
            "# {title}\n\n{}",
            clip_runes(lead.trim(), SUMMARY_FALLBACK_RUNES)
        );
    }
    let desc = about.trim();
    if desc.is_empty() {
        return format!("# {title}\n");
    }
    format!("# {title}\n\n{}", clip_runes(desc, ITEM_PAGE_RUNE_CAP))
}

pub struct ReduceInput<'a> {
    pub model: &'a str,
    pub slug: &'a str,
    pub title: &'a str,
    pub page_type: &'a str,
    pub existing: &'a str,
    pub about: &'a str,
    pub details: &'a str,
    pub cited: &'a [&'a Chunk],
    pub doc_title: &'a str,
    pub doc_summary: &'a str,
    pub valid_links: &'a str,
    pub language: &'a str,
    pub deleted_content: &'a str,
    pub remaining_sources: &'a str,
}

/// Brain `reduceSlugUpdates` / WikiPageModify: compile verbatim cited chunks into the page.
/// Summary pages are written from WikiSummaryPrompt in map, not here.
pub fn reduce_page(input: ReduceInput<'_>) -> (String, String) {
    let ReduceInput {
        model,
        slug,
        title,
        page_type,
        existing,
        about,
        details,
        cited,
        doc_title,
        doc_summary,
        valid_links,
        language,
        deleted_content,
        remaining_sources,
    } = input;
    let facts = blank_fallback(details, about);
    let draft = page_content_for(page_type, title, facts, cited, "", "");
    if page_type == PAGE_SUMMARY || !crate::enrichment::chat_http_configured() {
        let lede = if !about.trim().is_empty() {
            first_lede(about)
        } else {
            first_lede(&draft)
        };
        return (draft, lede);
    }
    let user = reduce_user_prompt(&ReducePrompt {
        slug,
        title,
        page_type,
        existing,
        about,
        facts,
        cited,
        doc_title,
        doc_summary,
        valid_links,
        language,
        deleted_content,
        remaining_sources,
    });
    match crate::enrichment::chat_complete_wiki(&reduce_system_prompt(language), &user, model) {
        Ok(raw) if !raw.trim().is_empty() => page_from_reduce_reply(raw),
        _ => {
            let lede = first_lede(&draft);
            (draft, lede)
        }
    }
}

/// Trim-empty text is absent. `fallback` is returned unchanged.
fn blank_fallback<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.trim().is_empty() {
        fallback
    } else {
        value
    }
}

struct ReducePrompt<'a> {
    slug: &'a str,
    title: &'a str,
    page_type: &'a str,
    existing: &'a str,
    about: &'a str,
    facts: &'a str,
    cited: &'a [&'a Chunk],
    doc_title: &'a str,
    doc_summary: &'a str,
    valid_links: &'a str,
    language: &'a str,
    deleted_content: &'a str,
    remaining_sources: &'a str,
}

fn reduce_system_prompt(language: &str) -> String {
    format!(
        "You are a wiki editor updating one page. You are a COMPILER, not a creative writer. Output SUMMARY: line then Markdown. No preamble. Ground every new claim in <new_information>. Never output inline chunk ids. Do not invent slugs. Write in {language}."
    )
}

/// One page compile: existing body, new citations, and any retraction.
fn reduce_user_prompt(prompt: &ReducePrompt<'_>) -> String {
    let evidence = cited_verbatim(prompt.cited);
    let new_body = if evidence.is_empty() {
        prompt.facts
    } else {
        evidence.as_str()
    };
    let shared = shared_source_context(prompt.doc_title, prompt.doc_summary);
    let new_block = new_information_block(prompt.title, prompt.about, prompt.doc_title, new_body);
    let retract_block = retraction_block(prompt.deleted_content, prompt.remaining_sources);
    format!(
        "{shared}<page_metadata>\n  <slug>{slug}</slug>\n  <title>{title}</title>\n  <type>{page_type}</type>\n</page_metadata>\n\nThis wiki page is specifically about **{title}** (a {page_type}). Every statement MUST be about this exact {page_type}.\n\n<existing_page_content>\n{existing}\n</existing_page_content>\n\n{new_block}{retract_block}\n<valid_wiki_links>\n{links}\n</valid_wiki_links>\n\n<instructions>\n1. FIRST line MUST be: SUMMARY: {{one sentence, 15-40 words}}\n2. MERGE facts from <new_information> about {title} only when that block is present. Compiler, not creative writer. Stay close to verbatim wording; do not invent transitions or filler.\n3. If new info is clearly about a different thing, reject it.\n4. REMOVE facts that were ONLY sourced from <deleted_documents> and are NOT in remaining sources or new information.\n5. Preserve still-valid existing facts about {title}. Do not copy cover/copyright/address blocks.\n6. Use \"# {title}\" as the top heading. Do not invent extra heading hierarchy. Do not output ## Sources.\n7. Keep [[slug|name]] only when the slug is in <valid_wiki_links>. Never link the page to itself. Never invent slugs.\n8. Write ALL output in {language}.\n</instructions>",
        slug = prompt.slug,
        title = prompt.title,
        page_type = prompt.page_type,
        existing = blank_fallback(prompt.existing, "(New page)"),
        links = blank_fallback(prompt.valid_links, "(none)"),
        language = prompt.language,
    )
}

/// Framing only. Empty when the document has no summary.
fn shared_source_context(doc_title: &str, doc_summary: &str) -> String {
    if doc_summary.trim().is_empty() {
        String::new()
    } else {
        format!(
            "<shared_source_contexts>\n<document>\n<title>{doc_title}</title>\n<context>\n{doc_summary}\n</context>\n</document>\n</shared_source_contexts>\n\n"
        )
    }
}

/// Verbatim cited facts. Empty when this page has nothing new to add.
fn new_information_block(title: &str, about: &str, doc_title: &str, new_body: &str) -> String {
    if new_body.trim().is_empty() && about.trim().is_empty() {
        return String::new();
    }
    format!(
        "<new_information>\n<document>\n<title>{doc_title}</title>\n<content>\n**{title}**: {about}\n\n{new_body}\n</content>\n</document>\n</new_information>\n\nThe <new_information> block is assembled from VERBATIM source chunks already cited as supporting this page. <shared_source_contexts> is framing only, not evidence.\n"
    )
}

/// Removed sources, plus what still remains. Empty when nothing was deleted.
fn retraction_block(deleted_content: &str, remaining_sources: &str) -> String {
    if deleted_content.trim().is_empty() {
        return String::new();
    }
    let remain = blank_fallback(remaining_sources, "(no remaining sources)");
    format!(
        "<deleted_documents>\n{deleted_content}\n</deleted_documents>\n\n<remaining_source_documents>\n{remain}\n</remaining_source_documents>\n"
    )
}

/// `SUMMARY:` becomes the lede. A missing body keeps the raw reply.
fn page_from_reduce_reply(raw: String) -> (String, String) {
    let (lede, body) = split_summary_line(&raw);
    let content = if body.is_empty() { raw } else { body };
    let lede = if lede.is_empty() {
        first_lede(&content)
    } else {
        lede
    };
    (content, lede)
}

pub fn assemble_body(chunks: &[Chunk]) -> String {
    let mut body: String = chunks
        .iter()
        .map(|c| c.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if body.chars().count() > crate::wiki::ASSEMBLE_RUNE_CAP {
        body = body.chars().take(crate::wiki::ASSEMBLE_RUNE_CAP).collect();
    }
    body
}

pub const CATEGORY_MAX_DEPTH: usize = 3;

pub fn clean_category_path(parts: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for part in parts {
        for label in part.split(['/', '|']) {
            let label = label.trim();
            if label.is_empty() {
                continue;
            }
            if out.iter().any(|x: &String| x.eq_ignore_ascii_case(label)) {
                continue;
            }
            out.push(label.to_string());
            if out.len() >= CATEGORY_MAX_DEPTH {
                return out;
            }
        }
    }
    out
}

#[derive(Debug, Default, Deserialize)]
struct AssignmentFile {
    #[serde(default)]
    assignments: Vec<Assignment>,
}

#[derive(Debug, Deserialize)]
struct Assignment {
    #[serde(default)]
    slug: String,
    #[serde(default)]
    path: Vec<String>,
}

pub fn parse_taxonomy_assignments(raw: &str) -> std::collections::HashMap<String, Vec<String>> {
    let json = extract_json_object(raw.trim()).unwrap_or(raw.trim());
    let parsed: AssignmentFile = serde_json::from_str(json).unwrap_or_default();
    let mut out = std::collections::HashMap::new();
    for a in parsed.assignments {
        let slug = a.slug.trim().to_string();
        if slug.is_empty() {
            continue;
        }
        out.insert(slug, clean_category_path(&a.path));
    }
    out
}

/// Brain `wikiTaxonomyFeedAllMaxFolders`.
pub const TAXONOMY_FEED_ALL: usize = 60;
/// Brain `wikiTaxonomyPromptMaxPaths`.
pub const TAXONOMY_PROMPT_MAX: usize = 150;
/// Brain `wikiTaxonomyRelevantTopK`.
pub const TAXONOMY_TOP_K: usize = 3;

pub fn existing_folder_paths(store: &crate::WikiJob, version_id: Uuid) -> Vec<Vec<String>> {
    store
        .wiki_folders
        .values()
        .filter(|f| f.product_version_id == version_id && !f.path.is_empty())
        .map(|f| {
            f.path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        })
        .collect()
}

pub fn cap_folders(paths: &[Vec<String>], max: usize) -> Vec<Vec<String>> {
    if max > 0 && paths.len() > max {
        paths[..max].to_vec()
    } else {
        paths.to_vec()
    }
}

/// Brain `selectRelevantFolders`. A pool of at most `TAXONOMY_FEED_ALL` paths,
/// or a pool with no item to compare, is capped and fed whole. A larger pool
/// keeps every first-seen level-1 name plus the deeper folders nearest each
/// item. No path of two or more segments is also fed whole.
pub fn select_relevant_folders(
    pool: &[Vec<String>],
    items: &[(String, String)],
) -> Vec<Vec<String>> {
    if pool.len() <= TAXONOMY_FEED_ALL || items.is_empty() {
        return cap_folders(pool, TAXONOMY_PROMPT_MAX);
    }
    let (anchors, deeper) = level_one_and_deeper(pool);
    if deeper.is_empty() {
        return cap_folders(pool, TAXONOMY_PROMPT_MAX);
    }
    let mut selected = anchors;
    selected.extend(nearest_deeper_folders(&deeper, items, TAXONOMY_TOP_K));
    cap_folders(&selected, TAXONOMY_PROMPT_MAX)
}

/// Unique first segments, in first-seen order, and every path of length two or
/// more. An empty path is ignored.
fn level_one_and_deeper(pool: &[Vec<String>]) -> (Vec<Vec<String>>, Vec<Vec<String>>) {
    let mut seen = std::collections::BTreeSet::new();
    let mut anchors = Vec::new();
    let mut deeper = Vec::new();
    for path in pool {
        let Some(root) = path.first() else {
            continue;
        };
        if seen.insert(root.clone()) {
            anchors.push(vec![root.clone()]);
        }
        if path.len() >= 2 {
            deeper.push(path.clone());
        }
    }
    (anchors, deeper)
}

/// Up to `top_k` deeper folders per item, kept in pool order. Closeness is the
/// cosine of the path joined by ` / ` and the item text.
fn nearest_deeper_folders(
    deeper: &[Vec<String>],
    items: &[(String, String)],
    top_k: usize,
) -> Vec<Vec<String>> {
    let folder_vecs: Vec<Vec<f32>> = deeper.iter().map(|path| folder_embed(path)).collect();
    let item_vecs: Vec<Vec<f32>> = items
        .iter()
        .map(|(title, about)| crate::index::embed(&taxonomy_item_text(title, about)))
        .collect();
    select_folders_by_vectors(deeper, &folder_vecs, &item_vecs, top_k)
}

fn folder_embed(path: &[String]) -> Vec<f32> {
    crate::index::embed(&path.join(" / "))
}

/// Title, a space, then at most 120 characters of about.
fn taxonomy_item_text(title: &str, about: &str) -> String {
    let about: String = about.chars().take(120).collect();
    format!("{title} {about}")
}

fn select_folders_by_vectors(
    deeper: &[Vec<String>],
    folder_vecs: &[Vec<f32>],
    item_vecs: &[Vec<f32>],
    top_k: usize,
) -> Vec<Vec<String>> {
    if deeper.len() != folder_vecs.len() || item_vecs.is_empty() || top_k == 0 {
        return Vec::new();
    }
    let mut chosen = vec![false; deeper.len()];
    for iv in item_vecs {
        let mut ranking: Vec<(usize, f64)> = folder_vecs
            .iter()
            .enumerate()
            .map(|(i, fv)| (i, crate::index::cosine(iv, fv)))
            .collect();
        ranking.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        for (i, _) in ranking.into_iter().take(top_k) {
            chosen[i] = true;
        }
    }
    deeper
        .iter()
        .enumerate()
        .filter(|(i, _)| chosen[*i])
        .map(|(_, p)| p.clone())
        .collect()
}

pub fn nearest_folder(title: &str, about: &str, candidates: &[Vec<String>]) -> Option<Vec<String>> {
    let deeper: Vec<Vec<String>> = candidates
        .iter()
        .filter(|p| p.len() >= 2)
        .cloned()
        .collect();
    if deeper.is_empty() {
        return None;
    }
    let iv = crate::index::embed(&taxonomy_item_text(title, about));
    deeper.into_iter().max_by(|a, b| {
        let sa = crate::index::cosine(&iv, &folder_embed(a));
        let sb = crate::index::cosine(&iv, &folder_embed(b));
        sa.partial_cmp(&sb).unwrap_or(std::cmp::Ordering::Equal)
    })
}

/// Default folder root for a page type. Index and log pages have none.
fn default_category_root(page_type: &str) -> Option<&'static str> {
    match page_type {
        PAGE_ENTITY => Some("Entities"),
        PAGE_CONCEPT => Some("Concepts"),
        PAGE_SUMMARY => Some("Summaries"),
        PAGE_SYNTHESIS => Some("Synthesis"),
        PAGE_COMPARISON => Some("Comparisons"),
        _ => None,
    }
}

pub fn fallback_path(page_type: &str, title: &str, existing: &[Vec<String>]) -> Vec<String> {
    if let Some(near) = nearest_folder(title, title, existing) {
        return near;
    }
    if let Some(root) = default_category_root(page_type)
        && let Some(hit) = existing.iter().find(|path| {
            path.first()
                .is_some_and(|name| name.eq_ignore_ascii_case(root))
        })
    {
        return hit.clone();
    }
    category_for(page_type, title)
}

pub fn category_for(page_type: &str, title: &str) -> Vec<String> {
    let Some(root) = default_category_root(page_type) else {
        return Vec::new();
    };
    if page_type == PAGE_ENTITY {
        vec![root.into(), title.chars().take(1).collect()]
    } else {
        vec![root.into()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_language_detects_cjk() {
        assert_eq!(document_language("云安全管理平台产品白皮书"), "Chinese");
        assert_eq!(
            document_language("Cloud Security Management Platform"),
            "English"
        );
    }

    #[test]
    fn page_types_match_spec() {
        assert!(ALL_PAGE_TYPES.contains(&"summary"));
        assert!(ALL_PAGE_TYPES.contains(&"entity"));
        assert!(ALL_PAGE_TYPES.contains(&"concept"));
        assert!(ALL_PAGE_TYPES.contains(&"index"));
        assert!(ALL_PAGE_TYPES.contains(&"log"));
        assert!(ALL_PAGE_TYPES.contains(&"synthesis"));
        assert!(ALL_PAGE_TYPES.contains(&"comparison"));
    }

    #[test]
    fn parse_entities_and_concepts() {
        let raw = r#"{"entities":[{"name":"Alpha Switch","slug":"entity/alpha-switch","description":"A campus switch."}],"concepts":[{"name":"Throughput"}]}"#;
        let items = parse_extraction(raw);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].page_type, "entity");
        assert_eq!(items[0].description, "A campus switch.");
        assert_eq!(items[1].page_type, "concept");
        assert_eq!(items[1].slug, "concept/throughput");
        let junk = parse_extraction(
            r#"{"entities":[{"name":"65535"},{"name":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},{"name":"图193"},{"name":"TCP"}]}"#,
        );
        assert!(junk.is_empty(), "{junk:?}");
    }

    #[test]
    fn page_content_never_dumps_full_body() {
        let body = "封面 完全公开\n".repeat(800);
        let ch = Chunk {
            id: Uuid::new_v4(),
            document_id: Uuid::new_v4(),
            product_version_id: Uuid::new_v4(),
            chunk_type: "text".into(),
            content: "态势感知汇聚告警并展示风险。".into(),
            context_header: String::new(),
            start_at: 0,
            end_at: 14,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        let page = page_content_for(
            PAGE_CONCEPT,
            "态势感知",
            "汇聚多源日志做风险可视化。",
            &[&ch],
            "",
            &body,
        );
        assert!(page.starts_with("# 态势感知"));
        assert!(page.contains("风险可视化"));
        assert!(!page.contains("## Sources"));
        assert!(page.chars().count() < 2000);
        assert!(!page.contains("完全公开"));
        let empty = page_content_for(PAGE_ENTITY, "Alpha", "", &[], "", &body);
        assert_eq!(empty, "# Alpha\n");
        assert!(empty.chars().count() < body.chars().count() / 10);
    }

    #[test]
    fn parse_citation_aliases_and_new_slugs() {
        let raw = r#"```json
{"citations":{"entity/qianxin":["c000","c002"]},"new_slugs":[{"type":"concept","name":"态势感知","slug":"concept/situational-awareness","aliases":["SOC"],"description":"汇聚告警。","details":"多源日志。","source_chunks":["c001"]}]}
```"#;
        let parsed = parse_citation_json(raw);
        assert_eq!(parsed.citations["entity/qianxin"], vec!["c000", "c002"]);
        assert_eq!(parsed.new_slugs.len(), 1);
        assert_eq!(parsed.new_slugs[0].0.slug, "concept/situational-awareness");
        assert_eq!(parsed.new_slugs[0].1, vec!["c001"]);
    }

    #[test]
    fn citation_batches_split_on_rune_budget() {
        let vid = Uuid::new_v4();
        let did = Uuid::new_v4();
        let big = "字".repeat(MAX_RUNES_PER_CITATION_BATCH / 2 + 10);
        let mk = |i: i32, text: &str| Chunk {
            id: Uuid::new_v4(),
            document_id: did,
            product_version_id: vid,
            chunk_type: "text".into(),
            content: text.into(),
            context_header: String::new(),
            start_at: i,
            end_at: i + 1,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        let chunks = vec![mk(0, &big), mk(1, &big), mk(2, "short")];
        let batches = split_citation_batches(&chunks);
        assert!(batches.len() >= 2, "{batches:?}");
        assert_eq!(batches.iter().map(|b| b.len()).sum::<usize>(), 3);
    }

    #[test]
    fn attach_falls_back_to_substring_and_skips_cover() {
        let cover = Chunk {
            id: Uuid::new_v4(),
            document_id: Uuid::new_v4(),
            product_version_id: Uuid::new_v4(),
            chunk_type: "text".into(),
            content: "完全公开\n版权声明\nCopyright 2020\n地址：北京\n邮编：100044\n合成示例集团"
                .into(),
            context_header: String::new(),
            start_at: 0,
            end_at: 40,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        let body = Chunk {
            id: Uuid::new_v4(),
            document_id: cover.document_id,
            product_version_id: cover.product_version_id,
            chunk_type: "text".into(),
            content: "合成示例集团提供云安全管理平台与安全资源池。".into(),
            context_header: String::new(),
            start_at: 40,
            end_at: 60,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        let items = vec![Candidate {
            title: "合成示例集团".into(),
            slug: "entity/qianxin".into(),
            page_type: PAGE_ENTITY.into(),
            aliases: Vec::new(),
            about: "安全厂商".into(),
            details: String::new(),
            source_refs: Vec::new(),
        }];
        let out = attach_citations(items, HashMap::new(), Vec::new(), &[cover, body.clone()]);
        assert_eq!(out[0].source_refs, vec![body.id]);
        assert_eq!(cited_verbatim(&[&body]), body.content);
    }

    #[test]
    fn cite_skips_cover_block() {
        let cover = Chunk {
            id: Uuid::new_v4(),
            document_id: Uuid::new_v4(),
            product_version_id: Uuid::new_v4(),
            chunk_type: "text".into(),
            content: "完全公开\n版权声明\nCopyright 2020\n地址：北京\n邮编：100044\n合成示例集团"
                .into(),
            context_header: String::new(),
            start_at: 0,
            end_at: 40,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        let body = Chunk {
            id: Uuid::new_v4(),
            document_id: cover.document_id,
            product_version_id: cover.product_version_id,
            chunk_type: "text".into(),
            content: "合成示例集团提供云安全管理平台与安全资源池。".into(),
            context_header: String::new(),
            start_at: 40,
            end_at: 60,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        let ids = cite_chunks(&[cover.clone(), body.clone()], "合成示例集团", &[]);
        assert_eq!(ids, vec![body.id]);
    }

    #[test]
    fn split_summary_and_lede() {
        let (line, body) = split_summary_line("SUMMARY: 云安全平台产品白皮书\n# 标题\n\n正文");
        assert_eq!(line, "云安全平台产品白皮书");
        assert!(body.starts_with("# 标题"));
        assert_eq!(
            first_lede("# 态势感知\n\n用于展示风险。\n\n更多"),
            "用于展示风险。"
        );
        assert_eq!(
            first_lede("用于展示整体网络安全态势。\n\n后段"),
            "用于展示整体网络安全态势。"
        );
    }

    #[test]
    fn cite_matches_alias() {
        let ch = Chunk {
            id: Uuid::new_v4(),
            document_id: Uuid::new_v4(),
            product_version_id: Uuid::new_v4(),
            chunk_type: "text".into(),
            content: "ISO9001 factory audit".into(),
            context_header: String::new(),
            start_at: 0,
            end_at: 20,
            parent_chunk_id: None,
            generated_questions: Vec::new(),
            source_locator: None,
        };
        let ids = cite_chunks(std::slice::from_ref(&ch), "ISO 9001", &["ISO9001".into()]);
        assert_eq!(ids, vec![ch.id]);
    }

    #[test]
    fn parse_assignments_and_clean_path() {
        let raw = r#"{"assignments":[{"slug":"entity/alpha","path":["Entities","Hardware","Entities"]}]}"#;
        let map = parse_taxonomy_assignments(raw);
        assert_eq!(
            map.get("entity/alpha").unwrap(),
            &vec!["Entities".to_string(), "Hardware".to_string()]
        );
        assert_eq!(
            clean_category_path(&["Entities/Switches".into(), "".into()]),
            vec!["Entities".to_string(), "Switches".to_string()]
        );
    }

    #[test]
    fn fallback_reuses_existing_bucket() {
        let existing = vec![vec!["Entities".into(), "Network".into()]];
        assert_eq!(
            fallback_path(PAGE_ENTITY, "Alpha", &existing),
            vec!["Entities".to_string(), "Network".to_string()]
        );
    }

    #[test]
    fn small_folder_pool_is_fed_whole() {
        let pool = vec![
            vec!["Entities".into()],
            vec!["Entities".into(), "Network".into()],
        ];
        let selected = select_relevant_folders(&pool, &[("Switch".into(), String::new())]);
        assert_eq!(selected.len(), 2);
    }

    #[test]
    fn large_pool_keeps_l1_and_nearest_deeper() {
        let mut pool = vec![vec!["Entities".into()], vec!["Concepts".into()]];
        for i in 0..TAXONOMY_FEED_ALL {
            pool.push(vec!["Entities".into(), format!("Folder{i}")]);
        }
        pool.push(vec!["Entities".into(), "Network Switch".into()]);
        let selected = select_relevant_folders(
            &pool,
            &[("Alpha Switch".into(), "campus switch throughput".into())],
        );
        assert!(selected.iter().any(|p| p == &vec!["Entities".to_string()]));
        assert!(
            selected
                .iter()
                .any(|p| p.last().is_some_and(|s| s.contains("Switch"))),
            "{selected:?}"
        );
        assert!(selected.len() <= TAXONOMY_PROMPT_MAX);
        assert!(selected.len() < pool.len());
    }
}
