//! Adaptive entry: resolve chain, validate, fall through (brain `strategy.go`).

use crate::chunker::heading::split_by_headings;
use crate::chunker::heuristic::split_by_heuristics;
use crate::chunker::profiler::{DocProfile, StrategyTier, profile_document, select_strategy};
use crate::chunker::splitter::{DEFAULT_CHUNK_OVERLAP, DEFAULT_CHUNK_SIZE, split_text};
use crate::chunker::validator::validate_chunks;
use crate::chunker::{SplitterConfig, TextChunk};

pub const STRATEGY_HEADING: &str = "heading";
pub const STRATEGY_HEURISTIC: &str = "heuristic";
pub const STRATEGY_RECURSIVE: &str = "recursive";
pub const STRATEGY_LEGACY: &str = "legacy";

pub fn split(text: &str, cfg: SplitterConfig) -> Vec<TextChunk> {
    let budget = cfg.character_budget();
    split_with_budget(text, cfg, budget)
}

pub(super) fn split_with_budget(text: &str, cfg: SplitterConfig, budget: usize) -> Vec<TextChunk> {
    if text.is_empty() {
        return Vec::new();
    }
    let cfg = ensure_defaults(cfg);
    let (chain, profile) = resolve_chain_with_profile(text, &cfg);
    let total = text.chars().count();
    let mut last_legacy = Vec::new();
    for (i, tier) in chain.iter().enumerate() {
        let out = run_tier(*tier, text, &cfg, profile.as_ref());
        if validate_chunks(&out, total, cfg.chunk_size) {
            return fit_budget(out, budget);
        }
        if *tier == StrategyTier::Legacy && i + 1 == chain.len() {
            last_legacy = out;
        }
    }
    if !last_legacy.is_empty() {
        return fit_budget(last_legacy, budget);
    }
    fit_budget(
        split_text(text, cfg.chunk_size, cfg.chunk_overlap, &cfg.seps()),
        budget,
    )
}

/// The source occupies the suffix of the display text after any repeated header.
pub(super) fn fit_budget(chunks: Vec<TextChunk>, budget: usize) -> Vec<TextChunk> {
    if budget == 0 {
        return chunks;
    }
    let mut fitted = Vec::new();
    for mut chunk in chunks {
        if embedding_fits(&chunk, budget) {
            chunk.seq = fitted.len();
            fitted.push(chunk);
        } else {
            slice_over_budget(&mut fitted, chunk, budget);
        }
    }
    fitted
}

fn embedding_fits(chunk: &TextChunk, budget: usize) -> bool {
    chunk.embedding_content().chars().count() <= budget
}

fn slice_over_budget(out: &mut Vec<TextChunk>, mut chunk: TextChunk, budget: usize) {
    let chars: Vec<char> = chunk.content.chars().collect();
    let prefix_len = source_prefix_len(&chunk);
    let (prefix, source) = chars.split_at(prefix_len);
    let overhead = header_overhead(&mut chunk, prefix_len, budget);
    let prefix = prefix_within_budget(prefix, budget, overhead);
    let room = budget - overhead - prefix.chars().count();
    let mut start = chunk.start;
    for part in source.chunks(room) {
        let mut content = prefix.clone();
        content.extend(part);
        out.push(TextChunk {
            content,
            context_header: chunk.context_header.clone(),
            seq: out.len(),
            start,
            end: start + part.len(),
        });
        start += part.len();
    }
}

/// Characters of display text before the source span. That prefix is a repeated header.
fn source_prefix_len(chunk: &TextChunk) -> usize {
    chunk
        .content
        .chars()
        .count()
        .saturating_sub(chunk.end - chunk.start)
}

/// Embedding text joins a non-empty context header with `\n\n`.
/// A header that leaves no room for the repeated source prefix is dropped.
fn header_overhead(chunk: &mut TextChunk, prefix_len: usize, budget: usize) -> usize {
    let overhead = if chunk.context_header.is_empty() {
        0
    } else {
        chunk.context_header.chars().count() + 2
    };
    if overhead + prefix_len >= budget {
        chunk.context_header.clear();
        0
    } else {
        overhead
    }
}

fn prefix_within_budget(prefix: &[char], budget: usize, overhead: usize) -> String {
    if prefix.len() < budget - overhead {
        prefix.iter().collect()
    } else {
        String::new()
    }
}

pub fn resolve_chain(strategy: &str, text: &str) -> Vec<&'static str> {
    let cfg = SplitterConfig {
        strategy: strategy.to_string(),
        ..SplitterConfig::default()
    };
    let (chain, _) = resolve_chain_with_profile(text, &cfg);
    chain.into_iter().map(StrategyTier::as_str).collect()
}

pub fn resolve_chain_with_profile(
    text: &str,
    cfg: &SplitterConfig,
) -> (Vec<StrategyTier>, Option<DocProfile>) {
    match cfg.strategy.as_str() {
        STRATEGY_HEADING => (vec![StrategyTier::Heading, StrategyTier::Legacy], None),
        STRATEGY_HEURISTIC => (vec![StrategyTier::Heuristic, StrategyTier::Legacy], None),
        STRATEGY_RECURSIVE | STRATEGY_LEGACY | "" => (vec![StrategyTier::Legacy], None),
        _ => {
            let profile = profile_document(text);
            let chain = select_strategy(&profile);
            (chain, Some(profile))
        }
    }
}

fn run_tier(
    tier: StrategyTier,
    text: &str,
    cfg: &SplitterConfig,
    profile: Option<&DocProfile>,
) -> Vec<TextChunk> {
    match tier {
        StrategyTier::Heading => split_by_headings(text, cfg, profile),
        StrategyTier::Heuristic => split_by_heuristics(text, cfg, profile),
        StrategyTier::Legacy => split_text(text, cfg.chunk_size, cfg.chunk_overlap, &cfg.seps()),
    }
}

pub fn ensure_defaults(mut cfg: SplitterConfig) -> SplitterConfig {
    if cfg.chunk_size == 0 {
        cfg.chunk_size = DEFAULT_CHUNK_SIZE;
    }
    if cfg.chunk_overlap == 0 {
        cfg.chunk_overlap = DEFAULT_CHUNK_OVERLAP;
    }
    if cfg.separators.is_empty() {
        cfg.separators = vec!["\n\n".into(), "\n".into(), "。".into()];
    }
    if cfg.token_limit > 0 {
        let budget = cfg.character_budget();
        if budget > 0 && (cfg.chunk_size == 0 || budget < cfg.chunk_size) {
            cfg.chunk_size = budget;
        }
    }
    if cfg.chunk_size > 0 && cfg.chunk_overlap > cfg.chunk_size / 2 {
        cfg.chunk_overlap = cfg.chunk_size / 2;
    }
    cfg
}

pub fn merge_breadcrumbs(parent: &str, child: &str) -> String {
    if parent.is_empty() {
        return child.to_string();
    }
    if child.is_empty() {
        return parent.to_string();
    }
    let parent_lines: Vec<&str> = parent.split('\n').collect();
    let mut child_lines: Vec<&str> = child.split('\n').collect();
    if let (Some(pl), Some(cl)) = (parent_lines.last(), child_lines.first())
        && pl.trim() == cl.trim()
    {
        child_lines.remove(0);
    }
    if child_lines.is_empty() {
        return parent.to_string();
    }
    format!("{parent}\n{}", child_lines.join("\n"))
}

pub struct ChildChunk {
    pub chunk: TextChunk,
    pub parent_index: Option<usize>,
}

pub struct ParentChildResult {
    pub parents: Vec<TextChunk>,
    pub children: Vec<ChildChunk>,
}

pub fn split_parent_child(
    text: &str,
    parent_cfg: SplitterConfig,
    child_cfg: SplitterConfig,
) -> ParentChildResult {
    let budget = child_cfg.character_budget();
    split_parent_child_with_budget(text, parent_cfg, child_cfg, budget)
}

pub(super) fn split_parent_child_with_budget(
    text: &str,
    parent_cfg: SplitterConfig,
    child_cfg: SplitterConfig,
    budget: usize,
) -> ParentChildResult {
    if text.is_empty() {
        return ParentChildResult {
            parents: Vec::new(),
            children: Vec::new(),
        };
    }
    let parents = split(text, parent_cfg);
    if parents.is_empty() {
        return ParentChildResult {
            parents: Vec::new(),
            children: Vec::new(),
        };
    }
    let mut new_parents = Vec::new();
    let mut children = Vec::new();
    let mut child_seq = 0usize;
    for parent in parents {
        let subs = child_slices(&parent, &child_cfg, budget);
        let parent_index = if child_split_keeps_parent(&parent, &subs) {
            let index = new_parents.len();
            new_parents.push(parent);
            Some(index)
        } else {
            None
        };
        for mut sub in subs {
            sub.seq = child_seq;
            children.push(ChildChunk {
                chunk: sub,
                parent_index,
            });
            child_seq += 1;
        }
    }
    ParentChildResult {
        parents: new_parents,
        children,
    }
}

/// Split the parent display text, then keep the children that still cover source text.
fn child_slices(parent: &TextChunk, child_cfg: &SplitterConfig, budget: usize) -> Vec<TextChunk> {
    let mut subs = split_with_budget(&parent.content, child_cfg.clone(), 0);
    subs.retain_mut(|sub| place_child_on_parent(parent, sub));
    fit_budget(subs, budget)
}

/// Child offsets start on display text. Shift them onto the parent's source span
/// and drop a slice that no longer covers any source character.
fn place_child_on_parent(parent: &TextChunk, sub: &mut TextChunk) -> bool {
    let prefix = source_prefix_len(parent);
    sub.start = parent.start + sub.start.saturating_sub(prefix);
    sub.end = parent.start + sub.end.saturating_sub(prefix);
    sub.context_header = merge_breadcrumbs(&parent.context_header, &sub.context_header);
    sub.end > sub.start
}

/// Store the parent only when the child split is not the parent text itself.
fn child_split_keeps_parent(parent: &TextChunk, subs: &[TextChunk]) -> bool {
    subs.len() > 1
        || subs
            .first()
            .is_some_and(|sub| sub.content != parent.content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_child_source_slice_is_the_original_suffix() {
        for newline in ["\n", "\r\n"] {
            let mut rows = vec![
                "| 型号 | 值 | 单位 |".to_owned(),
                "| --- | --- | --- |".to_owned(),
            ];
            rows.extend((0..180).map(|i| format!("| 噪声🍎-{i:03} | 55 | dB |")));
            let text = rows.join(newline);
            let chars: Vec<_> = text.chars().collect();
            let cfg = SplitterConfig {
                chunk_overlap: 24,
                strategy: "legacy".into(),
                ..Default::default()
            };
            let (p, c) = crate::chunker::parent_child_configs(&cfg, 200, 92);
            let chunks = split_parent_child(&text, p, c);
            let mut covered = vec![false; chars.len()];
            for child in chunks.children {
                let ch = child.chunk;
                assert!(ch.start < ch.end && ch.end <= chars.len(), "{ch:?}");
                let actual: String = chars[ch.start..ch.end].iter().collect();
                assert!(ch.content.ends_with(&actual), "{ch:?} versus {actual}");
                covered[ch.start..ch.end].fill(true);
            }
            assert!(covered.iter().all(|seen| *seen));
        }
    }

    #[test]
    fn explicit_budget_bounds_child_inputs_even_without_separators() {
        let cfg = SplitterConfig {
            token_limit: 10,
            languages: vec!["zh".into()],
            strategy: "auto".into(),
            ..Default::default()
        };
        let body = "甲乙丙丁戊己庚辛壬癸".repeat(24);
        let (parent, child) = crate::chunker::parent_child_configs(&cfg, 4096, 384);
        assert_eq!(parent.token_limit, 0);
        assert_eq!(child.token_limit, 10);
        for chunks in [
            split(&body, cfg),
            split_parent_child(&body, parent, child)
                .children
                .into_iter()
                .map(|c| c.chunk)
                .collect(),
        ] {
            let mut covered = vec![false; body.chars().count()];
            for ch in chunks {
                assert!(ch.embedding_content().chars().count() <= 15, "{ch:?}");
                covered[ch.start..ch.end].fill(true);
            }
            assert!(covered.iter().all(|seen| *seen));
        }
    }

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
    fn merge_breadcrumb_cases() {
        assert_eq!(merge_breadcrumbs("", "## Sub"), "## Sub");
        assert_eq!(merge_breadcrumbs("# Top", ""), "# Top");
        assert_eq!(merge_breadcrumbs("# Top", "## Other"), "# Top\n## Other");
        assert_eq!(
            merge_breadcrumbs("# Top\n## A", "## A\n### A1"),
            "# Top\n## A\n### A1"
        );
        assert_eq!(merge_breadcrumbs("# Top", "# Top"), "# Top");
    }

    #[test]
    fn ensure_defaults_fill_and_cap_overlap() {
        let cfg = ensure_defaults(SplitterConfig::default());
        assert_eq!(cfg.chunk_size, DEFAULT_CHUNK_SIZE);
        assert_eq!(cfg.chunk_overlap, DEFAULT_CHUNK_OVERLAP);
        assert!(!cfg.separators.is_empty());
        let capped = ensure_defaults(SplitterConfig {
            chunk_size: 100,
            chunk_overlap: 90,
            ..SplitterConfig::default()
        });
        assert_eq!(capped.chunk_overlap, 50);
    }

    #[test]
    fn heading_strategy_keeps_top_level() {
        let doc = "# Intro\nshort intro.\n\n# Usage\nshort usage.\n\n# FAQ\nshort faq.";
        let chunks = split(
            doc,
            SplitterConfig {
                chunk_size: 500,
                chunk_overlap: 0,
                strategy: STRATEGY_HEADING.into(),
                ..SplitterConfig::default()
            },
        );
        assert_eq!(chunks.len(), 3);
        for (i, h) in ["# Intro", "# Usage", "# FAQ"].iter().enumerate() {
            assert!(chunks[i].content.contains(h), "{}", chunks[i].content);
        }
    }

    #[test]
    fn position_invariant_across_tiers() {
        let cases = [
            (
                "heading",
                "# Top\nintro paragraph here.\n\n## Section A\nbody A here.\n\n## Section B\nbody B here.\n\n## Section C\nbody C.",
            ),
            (
                "heuristic",
                &format!(
                    "Kapitel 1: Einleitung\n{} \n\nKapitel 2: Hauptteil\n{}",
                    "Beispieltext. ".repeat(50),
                    "Mehr Text. ".repeat(50)
                ),
            ),
            ("legacy", &"plain prose without structure. ".repeat(100)),
        ];
        for (name, doc) in cases {
            let chunks = split(
                doc,
                SplitterConfig {
                    chunk_size: 300,
                    chunk_overlap: 30,
                    separators: vec!["\n\n".into(), "\n".into(), "。".into(), ". ".into()],
                    strategy: "auto".into(),
                    ..SplitterConfig::default()
                },
            );
            assert!(!chunks.is_empty(), "{name}");
            let runes: Vec<char> = doc.chars().collect();
            for (i, c) in chunks.iter().enumerate() {
                assert_eq!(
                    c.end - c.start,
                    c.content.chars().count(),
                    "{name} chunk {i}"
                );
                let sliced: String = runes[c.start..c.end].iter().collect();
                assert_eq!(sliced, c.content, "{name} chunk {i}");
            }
        }
    }
}
