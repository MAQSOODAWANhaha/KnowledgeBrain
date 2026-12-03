//! Brain-faithful adaptive chunker: auto → heading / heuristic → legacy.

mod header_tracker;
mod heading;
mod heading_hierarchy;
mod heuristic;
mod patterns;
mod profiler;
mod splitter;
mod strategy;
mod tokens;
mod validator;

pub use splitter::{DEFAULT_CHUNK_OVERLAP, DEFAULT_CHUNK_SIZE, HARD_CAP};
pub use strategy::{ParentChildResult, resolve_chain, split as split_raw, split_parent_child};

/// Brain `buildParentChildConfigs` defaults.
pub const PARENT_CHUNK_SIZE: usize = 4096;
pub const CHILD_CHUNK_SIZE: usize = 384;

use crate::Chunk;
use uuid::Uuid;

/// One `\n`-separated source line. Fence markers toggle the region; the marker
/// line itself is not inside it. `rune_start` counts the preceding newline.
pub(crate) struct MarkdownLine<'a> {
    pub line: &'a str,
    pub rune_start: usize,
    pub is_fence: bool,
    pub inside_fence: bool,
}

pub(crate) fn markdown_lines(text: &str) -> Vec<MarkdownLine<'_>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut rune_start = 0usize;
    let mut in_fence = false;
    let mut out = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        let is_fence = line.trim().starts_with("```");
        if is_fence {
            in_fence = !in_fence;
        }
        out.push(MarkdownLine {
            line,
            rune_start,
            is_fence,
            inside_fence: in_fence && !is_fence,
        });
        rune_start += line.chars().count();
        if index + 1 < lines.len() {
            rune_start += 1;
        }
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextChunk {
    pub content: String,
    pub context_header: String,
    pub seq: usize,
    pub start: usize,
    pub end: usize,
}

impl TextChunk {
    pub fn embedding_content(&self) -> String {
        crate::store::context_embedding_text(&self.context_header, &self.content)
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SplitterConfig {
    pub chunk_size: usize,
    pub chunk_overlap: usize,
    pub separators: Vec<String>,
    pub strategy: String,
    pub token_limit: usize,
    pub languages: Vec<String>,
}

impl SplitterConfig {
    pub(crate) fn character_budget(&self) -> usize {
        tokens::chars_for_token_limit(
            self.token_limit,
            self.languages
                .first()
                .map(String::as_str)
                .unwrap_or(tokens::LANG_MIXED),
        )
    }

    pub(crate) fn seps(&self) -> Vec<&str> {
        self.separators.iter().map(|s| s.as_str()).collect()
    }
}

/// New ProductVersion default: `strategy=auto`.
pub fn split(
    markdown: &str,
    version_id: Uuid,
    document_id: Uuid,
    size: usize,
    overlap: usize,
) -> Vec<Chunk> {
    split_with(markdown, version_id, document_id, size, overlap, "auto")
}

pub fn split_with(
    markdown: &str,
    version_id: Uuid,
    document_id: Uuid,
    size: usize,
    overlap: usize,
    strategy: &str,
) -> Vec<Chunk> {
    let cfg = SplitterConfig {
        chunk_size: size,
        chunk_overlap: overlap,
        strategy: strategy.to_string(),
        ..SplitterConfig::default()
    };
    let raw = strategy::split(markdown, cfg);
    to_domain(raw, version_id, document_id)
}

/// Brain `buildParentChildConfigs`. A zero size uses the built-in default.
/// The parent keeps the base overlap and does not tokenize. The child overlap
/// is one fifth of the child size and keeps the base token limit.
pub fn parent_child_configs(
    base: &SplitterConfig,
    parent_size: usize,
    child_size: usize,
) -> (SplitterConfig, SplitterConfig) {
    let parent_size = if parent_size == 0 {
        PARENT_CHUNK_SIZE
    } else {
        parent_size
    };
    let child_size = if child_size == 0 {
        CHILD_CHUNK_SIZE
    } else {
        child_size
    };
    (
        config_with_limits(base, parent_size, base.chunk_overlap, 0),
        config_with_limits(base, child_size, child_size / 5, base.token_limit),
    )
}

/// Same separators, strategy, and languages. Size, overlap, and token limit change.
fn config_with_limits(
    base: &SplitterConfig,
    chunk_size: usize,
    chunk_overlap: usize,
    token_limit: usize,
) -> SplitterConfig {
    SplitterConfig {
        chunk_size,
        chunk_overlap,
        token_limit,
        ..base.clone()
    }
}

/// Parent 4096 / overlap=base overlap; child 384 / overlap=child_size/5 when `parent_child`.
pub fn split_configured(
    markdown: &str,
    version_id: Uuid,
    document_id: Uuid,
    size: usize,
    overlap: usize,
    strategy: &str,
    parent_child: bool,
) -> Vec<Chunk> {
    split_from_config(
        markdown,
        version_id,
        document_id,
        SplitterConfig {
            chunk_size: size,
            chunk_overlap: overlap,
            strategy: strategy.to_string(),
            ..SplitterConfig::default()
        },
        parent_child,
        0,
        0,
    )
}

pub fn split_from_config(
    markdown: &str,
    version_id: Uuid,
    document_id: Uuid,
    cfg: SplitterConfig,
    parent_child: bool,
    parent_size: usize,
    child_size: usize,
) -> Vec<Chunk> {
    let budget = cfg.character_budget();
    split_for_index(
        markdown,
        version_id,
        document_id,
        cfg,
        parent_child.then_some((parent_size, child_size)),
        budget,
    )
}

pub(crate) fn split_for_index(
    markdown: &str,
    version_id: Uuid,
    document_id: Uuid,
    cfg: SplitterConfig,
    parent_child: Option<(usize, usize)>,
    budget: usize,
) -> Vec<Chunk> {
    let Some((parent_size, child_size)) = parent_child else {
        return to_domain(
            strategy::split_with_budget(markdown, cfg, budget),
            version_id,
            document_id,
        );
    };
    let (parent_cfg, child_cfg) = parent_child_configs(&cfg, parent_size, child_size);
    let result = strategy::split_parent_child_with_budget(markdown, parent_cfg, child_cfg, budget);
    let mut parent_ids = Vec::new();
    let mut out = Vec::new();
    for piece in result.parents {
        let parent = chunk_from_piece(version_id, document_id, "parent_text", piece, None);
        parent_ids.push(parent.id);
        out.push(parent);
    }
    for child in result.children {
        let parent_chunk_id = child
            .parent_index
            .and_then(|index| parent_ids.get(index).copied());
        out.push(chunk_from_piece(
            version_id,
            document_id,
            "text",
            child.chunk,
            parent_chunk_id,
        ));
    }
    out
}

/// Attach authoritative rendered-span intersections. Missing mappings retain
/// native units as explicitly unresolved metadata instead of guessed offsets.
pub fn annotate_source_locators(
    chunks: &mut [Chunk],
    markdown: &str,
    units: &[docparser::StructuredSourceUnit],
    contract: Option<&docparser::SourceContract>,
) {
    let mut char_bytes: Vec<_> = markdown.char_indices().map(|(index, _)| index).collect();
    char_bytes.push(markdown.len());
    for (chunk_index, chunk) in chunks.iter_mut().enumerate() {
        let window = ChunkSourceWindow {
            markdown,
            chunk_index,
            start: char_offset_byte(&char_bytes, markdown.len(), chunk.start_at),
            end: char_offset_byte(&char_bytes, markdown.len(), chunk.end_at),
        };
        let hits: Vec<_> = units
            .iter()
            .filter_map(|unit| kept_source_unit(&window, unit, contract))
            .collect();
        if !hits.is_empty() {
            chunk.source_locator = Some(serde_json::Value::Array(hits));
        }
    }
}

/// Byte window of one chunk. Source units are tested against this span.
struct ChunkSourceWindow<'a> {
    markdown: &'a str,
    chunk_index: usize,
    start: usize,
    end: usize,
}

/// The record for a unit this chunk keeps, in source order.
/// An overlap is resolved evidence. An unmapped unit stays only on the first chunk.
fn kept_source_unit(
    window: &ChunkSourceWindow<'_>,
    unit: &docparser::StructuredSourceUnit,
    contract: Option<&docparser::SourceContract>,
) -> Option<serde_json::Value> {
    let identity = matching_unit_identity(contract, unit);
    let mapped = identity.is_some_and(|identity| !identity.rendered_spans.is_empty());
    let intersects =
        identity.is_some_and(|identity| spans_overlap_window(identity, window.start, window.end));
    if !chunk_keeps_source_unit(window.chunk_index, mapped, intersects) {
        return None;
    }
    let locations = match (contract, identity) {
        (Some(contract), Some(identity)) => physical_evidence_locations(
            window.markdown,
            window.start..window.end,
            unit,
            identity,
            contract,
        ),
        _ => Vec::new(),
    };
    Some(source_unit_record(unit, identity, locations, intersects))
}

/// `start_at` / `end_at` count chars. The table is one byte index per char, plus the end.
fn char_offset_byte(char_bytes: &[usize], markdown_len: usize, char_offset: i32) -> usize {
    char_bytes
        .get(char_offset.max(0) as usize)
        .copied()
        .unwrap_or(markdown_len)
}

fn matching_unit_identity<'a>(
    contract: Option<&'a docparser::SourceContract>,
    unit: &docparser::StructuredSourceUnit,
) -> Option<&'a docparser::SourceUnitIdentity> {
    contract
        .and_then(|contract| contract.units.get(unit.ordinal as usize))
        .filter(|identity| identity.unit_id == unit.key)
}

fn spans_overlap_window(
    identity: &docparser::SourceUnitIdentity,
    start: usize,
    end: usize,
) -> bool {
    identity
        .rendered_spans
        .iter()
        .any(|span| span.start_byte < end && start < span.end_byte)
}

/// A rendered-span overlap is resolved evidence. An unmapped unit stays only on
/// the first chunk, as unresolved metadata rather than a guessed offset.
fn chunk_keeps_source_unit(chunk_index: usize, mapped: bool, intersects: bool) -> bool {
    intersects || (!mapped && chunk_index == 0)
}

fn source_unit_record(
    unit: &docparser::StructuredSourceUnit,
    identity: Option<&docparser::SourceUnitIdentity>,
    locations: Vec<serde_json::Value>,
    intersects: bool,
) -> serde_json::Value {
    serde_json::json!({
        "key": unit.key,
        "unit_id": unit.key,
        "ordinal": unit.ordinal,
        "kind": unit.kind,
        "locator": unit.locator,
        "grid": unit.grid,
        "identity": identity,
        "evidence_locations": locations,
        "resolution": if intersects { "resolved" } else { "unresolved" }
    })
}

/// Facts shared by every rendered span of one source unit.
struct UnitEvidence<'a> {
    markdown: &'a str,
    window: std::ops::Range<usize>,
    unit_key: &'a str,
    physical: &'a docparser::StructuredSourceLocator,
    public_locator: &'a serde_json::Value,
    parser_version: &'a str,
    markdown_sha256: &'a str,
    table_rows: bool,
    page_region: Option<docparser::PageRegion>,
    continuations: &'a [&'a docparser::TableContinuation],
}

fn physical_evidence_locations(
    markdown: &str,
    window: std::ops::Range<usize>,
    unit: &docparser::StructuredSourceUnit,
    identity: &docparser::SourceUnitIdentity,
    contract: &docparser::SourceContract,
) -> Vec<serde_json::Value> {
    let Some(physical) = &identity.physical_locator else {
        return Vec::new();
    };
    let public_locator = public_physical_locator(physical);
    let table_rows = one_span_per_table_row(physical, unit, identity);
    let continuations = unit_continuations(contract, &unit.key);
    let evidence = UnitEvidence {
        markdown,
        window,
        unit_key: &unit.key,
        physical,
        public_locator: &public_locator,
        parser_version: &contract.parser_version,
        markdown_sha256: &contract.markdown_sha256,
        table_rows,
        page_region: identity.page_region,
        continuations: &continuations,
    };
    let mut locations = Vec::new();
    for (ordinal, span) in identity.rendered_spans.iter().enumerate() {
        if let Some(location) = location_for_span(&evidence, ordinal, span) {
            locations.push(location);
        }
    }
    locations
}

/// Spreadsheet cell grids and the raw image ref stay off the public locator.
fn public_physical_locator(physical: &docparser::StructuredSourceLocator) -> serde_json::Value {
    let mut public_locator = serde_json::to_value(physical).expect("serializable native locator");
    if let Some(fields) = public_locator.as_object_mut() {
        for key in ["cells", "merged_ranges", "defined_tables", "original_ref"] {
            fields.remove(key);
        }
    }
    public_locator
}

fn one_span_per_table_row(
    physical: &docparser::StructuredSourceLocator,
    unit: &docparser::StructuredSourceUnit,
    identity: &docparser::SourceUnitIdentity,
) -> bool {
    matches!(
        physical,
        docparser::StructuredSourceLocator::PageTable { .. }
    ) && unit
        .grid
        .as_ref()
        .is_some_and(|grid| grid.row_count as usize == identity.rendered_spans.len())
}

fn unit_continuations<'a>(
    contract: &'a docparser::SourceContract,
    unit_key: &str,
) -> Vec<&'a docparser::TableContinuation> {
    contract
        .table_continuations
        .iter()
        .filter(|link| link.before_table_id == unit_key || link.after_table_id == unit_key)
        .collect()
}

/// A span that misses the chunk window is omitted. A quote is stored only for a
/// single table row or a span that already has a page region.
fn location_for_span(
    evidence: &UnitEvidence<'_>,
    ordinal: usize,
    span: &docparser::RenderedSpan,
) -> Option<serde_json::Value> {
    let quote = evidence.window.start.max(span.start_byte)..evidence.window.end.min(span.end_byte);
    if quote.is_empty() {
        return None;
    }
    let mut location = serde_json::json!({
        "unit_id": evidence.unit_key,
        "physical": evidence.public_locator,
        "parser_version": evidence.parser_version,
        "markdown_sha256": evidence.markdown_sha256,
        "start_byte": span.start_byte,
        "end_byte": span.end_byte,
        "quote_start_byte": quote.start,
        "quote_end_byte": quote.end,
    });
    let source = &evidence.markdown[span.start_byte..span.end_byte];
    let row = evidence.table_rows && !source.contains('\n');
    if row {
        location["row_ordinal"] = serde_json::json!(ordinal);
    }
    if let Some(region) = evidence.page_region {
        location["page_region"] = serde_json::json!(region);
    }
    if row || evidence.page_region.is_some() {
        location["quote"] = serde_json::json!(&evidence.markdown[quote]);
    }
    if !evidence.continuations.is_empty() {
        location["continuations"] = serde_json::json!(evidence.continuations);
    }
    if let Some(key) = image_object_key(evidence.physical, source) {
        location["image_object_ref"] = serde_json::json!(key);
    }
    Some(location)
}

/// Plain `objects/` text is the key. Any other image span uses its first markdown image.
fn image_object_key(physical: &docparser::StructuredSourceLocator, source: &str) -> Option<String> {
    if !matches!(physical, docparser::StructuredSourceLocator::Image { .. }) {
        return None;
    }
    if source.starts_with("objects/") {
        Some(source.to_owned())
    } else {
        crate::enrichment::markdown_image_keys(source)
            .into_iter()
            .next()
    }
}

/// Text carries a list of source units; OCR carries the verified image occurrences.
pub(crate) fn evidence_locations(
    locator: Option<&serde_json::Value>,
) -> impl Iterator<Item = &serde_json::Value> {
    locator
        .into_iter()
        .flat_map(|value| {
            value
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(std::slice::from_ref(value))
        })
        .filter_map(|unit| unit.get("evidence_locations")?.as_array())
        .flatten()
}

/// User-supplied passages retain their boundaries and offsets in the joined Markdown.
pub(crate) fn split_passages(
    passages: &[String],
    version_id: Uuid,
    document_id: Uuid,
    budget: usize,
) -> Vec<Chunk> {
    let mut offset = 0;
    let chunks = passages
        .iter()
        .enumerate()
        .map(|(seq, text)| {
            let start = offset;
            let end = start + text.chars().count();
            offset = end + 2;
            TextChunk {
                content: text.clone(),
                start,
                end,
                seq,
                ..Default::default()
            }
        })
        .collect();
    to_domain(
        strategy::fit_budget(chunks, budget),
        version_id,
        document_id,
    )
}

fn to_domain(raw: Vec<TextChunk>, version_id: Uuid, document_id: Uuid) -> Vec<Chunk> {
    raw.into_iter()
        .map(|piece| chunk_from_piece(version_id, document_id, "text", piece, None))
        .collect()
}

/// Stored chunk for one splitter piece. A child names its parent; other pieces do not.
fn chunk_from_piece(
    version_id: Uuid,
    document_id: Uuid,
    chunk_type: &str,
    piece: TextChunk,
    parent_chunk_id: Option<Uuid>,
) -> Chunk {
    Chunk {
        id: Uuid::new_v4(),
        document_id,
        product_version_id: version_id,
        chunk_type: chunk_type.into(),
        content: piece.content,
        context_header: piece.context_header,
        start_at: piece.start as i32,
        end_at: piece.end as i32,
        parent_chunk_id,
        generated_questions: Vec::new(),
        source_locator: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_strategy_is_legacy_only() {
        assert_eq!(resolve_chain("", "x"), vec!["legacy"]);
        assert_eq!(resolve_chain("legacy", "x"), vec!["legacy"]);
        assert_eq!(resolve_chain("recursive", "x"), vec!["legacy"]);
        assert_eq!(resolve_chain("heading", "x")[0], "heading");
    }

    #[test]
    fn auto_with_headings_includes_heading_tier() {
        let md = "# A\n\nbody\n\n# B\n\nmore\n\n# C\n\nstill more text here\n";
        let chain = resolve_chain("auto", md);
        assert_eq!(chain[0], "heading");
        assert_eq!(*chain.last().unwrap(), "legacy");
    }

    #[test]
    fn rune_invariant_and_splits() {
        let md = "hello\n\nworld。again";
        let chunks = split(md, Uuid::new_v4(), Uuid::new_v4(), 8, 1);
        assert!(!chunks.is_empty());
        for c in &chunks {
            assert_eq!(c.end_at - c.start_at, c.content.chars().count() as i32);
            assert_eq!(c.chunk_type, "text");
        }
    }

    #[test]
    fn hard_cap_slices_oversized_piece() {
        let md: String = std::iter::repeat_n('字', 8000).collect();
        let chunks = split_with(&md, Uuid::new_v4(), Uuid::new_v4(), 512, 80, "legacy");
        assert!(chunks.len() >= 2);
        for c in &chunks {
            assert!(c.content.chars().count() <= HARD_CAP);
            assert_eq!(c.end_at - c.start_at, c.content.chars().count() as i32);
        }
    }

    #[test]
    fn parent_child_emits_parent_text_and_links() {
        let body = "Lorem ipsum dolor sit amet consectetur adipiscing elit. ".repeat(80);
        let chunks = split_configured(
            &body,
            Uuid::new_v4(),
            Uuid::new_v4(),
            512,
            80,
            "legacy",
            true,
        );
        let parents: Vec<_> = chunks
            .iter()
            .filter(|c| c.chunk_type == "parent_text")
            .collect();
        let children: Vec<_> = chunks.iter().filter(|c| c.chunk_type == "text").collect();
        assert!(!children.is_empty());
        if !parents.is_empty() {
            assert!(children.iter().any(|c| c.parent_chunk_id.is_some()));
        }
        for c in &chunks {
            assert_eq!(c.end_at - c.start_at, c.content.chars().count() as i32);
        }
    }

    #[test]
    fn parent_child_configs_match_brain() {
        let base = SplitterConfig {
            chunk_size: 512,
            chunk_overlap: 80,
            strategy: "auto".into(),
            separators: vec!["\n\n".into(), "\n".into(), "。".into()],
            ..SplitterConfig::default()
        };
        let (p, c) = parent_child_configs(&base, 0, 0);
        assert_eq!(p.chunk_size, 4096);
        assert_eq!(p.chunk_overlap, 80);
        assert_eq!(p.strategy, "auto");
        assert_eq!(p.separators, base.separators);
        assert_eq!(c.chunk_size, 384);
        assert_eq!(c.chunk_overlap, 384 / 5);
        assert_eq!(c.strategy, "auto");
        let (p2, c2) = parent_child_configs(&base, 2000, 200);
        assert_eq!(p2.chunk_size, 2000);
        assert_eq!(p2.chunk_overlap, 80);
        assert_eq!(c2.chunk_size, 200);
        assert_eq!(c2.chunk_overlap, 40);
    }

    #[test]
    fn heading_breadcrumb_in_header_heading_line_in_content() {
        let body = "Lorem ipsum dolor sit amet consectetur adipiscing elit. ".repeat(4);
        let md = format!(
            "# Top\n{body}\n\n## Section A\n{body}\n\n## Section B\nBravo body plus {body}"
        );
        let chunks = split_with(&md, Uuid::new_v4(), Uuid::new_v4(), 300, 0, "heading");
        assert!(!chunks.is_empty());
        let b = chunks
            .iter()
            .find(|c| c.content.contains("Bravo"))
            .expect("section B");
        assert!(b.context_header.contains("# Top"), "{}", b.context_header);
        assert!(
            b.context_header.contains("## Section B"),
            "{}",
            b.context_header
        );
        assert!(!b.context_header.contains("## Section A"));
        assert!(!b.content.contains("# Top"));
        assert!(b.content.contains("## Section B"));
        assert!(!b.content.contains(&b.context_header));
    }
    #[test]
    fn annotate_source_locators_attaches_table_grid_and_page() {
        use docparser::{
            StructuredSourceLocator, StructuredSourceUnit, StructuredSourceUnitKind, TableGrid,
        };
        let md = "# Report\n\nIntro text here.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
        let units = vec![
            StructuredSourceUnit {
                key: "u0".into(),
                ordinal: 0,
                kind: StructuredSourceUnitKind::Section,
                text: "Intro text here.".into(),
                locator: StructuredSourceLocator::Page {
                    page_ordinal: 1,
                    left: None,
                    top: None,
                    right: None,
                    bottom: None,
                },
                grid: None,
            },
            StructuredSourceUnit {
                key: "u1".into(),
                ordinal: 1,
                kind: StructuredSourceUnitKind::TableRegion,
                text: String::new(),
                locator: StructuredSourceLocator::PageTable {
                    page_ordinal: 1,
                    table_ordinal: 0,
                    left: 10.0,
                    top: 20.0,
                    right: 100.0,
                    bottom: 60.0,
                },
                grid: Some(TableGrid {
                    row_count: 2,
                    column_count: 2,
                    cells: vec![],
                    widths_mm: None,
                }),
            },
        ];
        let mut chunks = split(md, Uuid::new_v4(), Uuid::new_v4(), 512, 0);
        assert!(!chunks.is_empty());
        annotate_source_locators(&mut chunks, md, &units, None);
        // section chunk carries the Page locator
        let sec = chunks
            .iter()
            .find(|c| c.content.contains("Intro text here."))
            .expect("section chunk");
        let loc = sec.source_locator.as_ref().expect("section locator");
        assert_eq!(loc[0]["locator"]["locator_kind"], "page");
        assert_eq!(loc[0]["locator"]["page_ordinal"], 1);
        // table chunk carries the grid with row_count (find the table hit by kind)
        let tbl = chunks
            .iter()
            .find(|c| c.content.contains("| a | b |"))
            .expect("table chunk");
        let tloc = tbl.source_locator.as_ref().expect("table locator");
        let thit = tloc
            .as_array()
            .expect("locator array")
            .iter()
            .find(|h| h["kind"] == "table_region")
            .expect("table_region hit");
        assert_eq!(thit["grid"]["row_count"], 2);
        assert_eq!(thit["resolution"], "unresolved");
        assert_eq!(thit["locator"]["locator_kind"], "page_table");
        let contract = docparser::SourceContract {
            schema_version: 2,
            document_revision: "a".repeat(64),
            parser_version: "fixture".into(),
            markdown_sha256: platform::sha256_hex(md.as_bytes()),
            page_manifest: vec![],
            glyph_normalizations: vec![],
            table_continuations: vec![],
            units: units
                .iter()
                .map(|unit| docparser::SourceUnitIdentity {
                    unit_id: unit.key.clone(),
                    ordinal: unit.ordinal,
                    kind: unit.kind.clone(),
                    text_sha256: platform::sha256_hex(unit.text.as_bytes()),
                    grid_sha256: unit.grid.as_ref().map(docparser::table_grid_digest),
                    section_id: None,
                    parent_section_id: None,
                    heading_level: None,
                    heading_path: String::new(),
                    physical_locator: Some(unit.locator.clone()),
                    physical_path: None,
                    page_region: None,
                    physical_locator_unavailable_reason: None,
                    rendered_spans: vec![docparser::RenderedSpan {
                        start_byte: if unit.ordinal == 0 { 10 } else { 27 },
                        end_byte: if unit.ordinal == 0 { 26 } else { md.len() },
                    }],
                    completeness: docparser::SourceCompleteness::Complete,
                    reasons: vec![],
                    table_id: unit.grid.as_ref().map(|_| "table-1".into()),
                    header_cells: vec![],
                })
                .collect(),
        };
        let mut mapped = split(md, Uuid::new_v4(), Uuid::new_v4(), 512, 0);
        annotate_source_locators(&mut mapped, md, &units, Some(&contract));
        let native_grid = mapped
            .iter()
            .flat_map(|c| {
                c.source_locator
                    .as_ref()
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
            })
            .find(|u| u["unit_id"] == "u1")
            .unwrap();
        assert_eq!(native_grid["resolution"], "resolved");
        assert_eq!(native_grid["grid"]["row_count"], 2);
        // unknown units leave chunks untouched
        let mut chunks2 = split(md, Uuid::new_v4(), Uuid::new_v4(), 512, 0);
        annotate_source_locators(&mut chunks2, md, &[], None);
        assert!(chunks2.iter().all(|c| c.source_locator.is_none()));
    }
}
