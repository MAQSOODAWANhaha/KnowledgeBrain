//! Tier 2: form-feed / chapter / numbered / all-caps / footer boundaries (brain `heuristic_splitter.go`).

use crate::chunker::patterns::{
    ALL_CAPS_HEADING, EXCESSIVE_BLANKS, NUMBERED_SECTION, PAGE_FOOTER, PRIO_ALL_CAPS_HEADING,
    PRIO_BLANK_BLOCK, PRIO_CHAPTER_MARKER, PRIO_FORM_FEED, PRIO_NUMBERED_HEAD, PRIO_PAGE_FOOTER,
    PRIO_VISUAL_SEP, VISUAL_SEPARATOR, chapter_patterns_for_langs,
};
use crate::chunker::splitter::{Span, protected_spans, protected_spans_rune, split_text};
use crate::chunker::{SplitterConfig, TextChunk, markdown_lines};

#[derive(Debug, Clone, Copy)]
pub struct Boundary {
    pub rune_start: usize,
    pub priority: i32,
}

pub fn split_by_heuristics(
    text: &str,
    cfg: &SplitterConfig,
    _profile: Option<&crate::chunker::profiler::DocProfile>,
) -> Vec<TextChunk> {
    if text.is_empty() {
        return Vec::new();
    }
    let runes: Vec<char> = text.chars().collect();
    if runes.len() <= cfg.chunk_size {
        return split_text(text, cfg.chunk_size, cfg.chunk_overlap, &cfg.seps());
    }
    let Some(bounds) = closed_heuristic_bounds(text, &cfg.languages, runes.len()) else {
        return split_text(text, cfg.chunk_size, cfg.chunk_overlap, &cfg.seps());
    };
    pack_heuristic_chunks(&runes, &bounds, cfg)
}

/// Real boundaries with protected spans removed, then closed by sentinels at 0 and `total`.
/// None means there is no structural break left, so the caller splits on separators.
fn closed_heuristic_bounds(text: &str, langs: &[String], total: usize) -> Option<Vec<Boundary>> {
    let mut bounds = find_heuristic_boundaries(text, langs);
    let protected = protected_spans_rune(text, &protected_spans(text));
    if !protected.is_empty() {
        bounds = drop_bounds_inside_spans(&bounds, &protected);
    }
    if bounds.is_empty() {
        return None;
    }
    bounds.push(Boundary {
        rune_start: total,
        priority: 0,
    });
    if bounds[0].rune_start != 0 {
        bounds.insert(
            0,
            Boundary {
                rune_start: 0,
                priority: 0,
            },
        );
    }
    Some(bounds)
}

/// Walk closed boundaries. An oversized block is flushed, then separator-split on its own.
/// A block that would pass `chunk_size` closes once the open run is at least a quarter of
/// the budget (never under 50 runes); overlap then snaps backward inside that window.
fn pack_heuristic_chunks(
    runes: &[char],
    bounds: &[Boundary],
    cfg: &SplitterConfig,
) -> Vec<TextChunk> {
    let mut out = Vec::new();
    let mut seq = 0usize;
    let mut chunk_start = bounds[0].rune_start;
    let mut cur_end = chunk_start;
    let min_chunk_size = (cfg.chunk_size / 4).max(50);

    for boundary in bounds.iter().skip(1) {
        let next_end = boundary.rune_start;
        let block_len = next_end.saturating_sub(cur_end);
        if block_len > cfg.chunk_size {
            if cur_end > chunk_start {
                append_chunk(&mut out, runes, chunk_start, cur_end, &mut seq);
            }
            append_oversize(&mut out, runes, cur_end, next_end, cfg, &mut seq);
            cur_end = next_end;
            chunk_start = next_end;
            continue;
        }
        let accumulated = next_end.saturating_sub(chunk_start);
        if accumulated > cfg.chunk_size && cur_end.saturating_sub(chunk_start) >= min_chunk_size {
            append_chunk(&mut out, runes, chunk_start, cur_end, &mut seq);
            chunk_start = apply_overlap_aligned(runes, cur_end, cfg.chunk_overlap, bounds);
        }
        cur_end = next_end;
    }
    if cur_end > chunk_start {
        append_chunk(&mut out, runes, chunk_start, cur_end, &mut seq);
    }
    out
}

/// Form feeds, then line markers, then blank blocks. One rune keeps one boundary.
pub fn find_heuristic_boundaries(text: &str, langs: &[String]) -> Vec<Boundary> {
    let mut bounds = form_feed_boundaries(text);
    bounds.extend(line_marker_boundaries(text, langs));
    bounds.extend(blank_block_boundaries(text));
    prefer_higher_priority(bounds)
}

fn form_feed_boundaries(text: &str) -> Vec<Boundary> {
    text.chars()
        .enumerate()
        .filter(|(_, rune)| *rune == '\u{000C}')
        .map(|(idx, _)| Boundary {
            rune_start: idx,
            priority: PRIO_FORM_FEED,
        })
        .collect()
}

fn line_marker_boundaries(text: &str, langs: &[String]) -> Vec<Boundary> {
    let chapter_pats = chapter_patterns_for_langs(langs);
    markdown_lines(text)
        .into_iter()
        .filter(|line| !line.is_fence && !line.inside_fence)
        .filter_map(|line| {
            line_boundary_priority(line.line, &chapter_pats).map(|priority| Boundary {
                rune_start: line.rune_start,
                priority,
            })
        })
        .collect()
}

/// The rune is the end of the blank run, matching the regex match end.
fn blank_block_boundaries(text: &str) -> Vec<Boundary> {
    EXCESSIVE_BLANKS
        .find_iter(text)
        .map(|matched| Boundary {
            rune_start: text[..matched.end()].chars().count(),
            priority: PRIO_BLANK_BLOCK,
        })
        .collect()
}

/// Higher priority wins at one rune. Equal priority keeps the earlier source.
fn prefer_higher_priority(mut bounds: Vec<Boundary>) -> Vec<Boundary> {
    if bounds.is_empty() {
        return Vec::new();
    }
    bounds.sort_by(|left, right| {
        left.rune_start
            .cmp(&right.rune_start)
            .then_with(|| right.priority.cmp(&left.priority))
    });
    let mut kept = Vec::new();
    let mut previous = usize::MAX;
    for bound in bounds {
        if bound.rune_start != previous {
            previous = bound.rune_start;
            kept.push(bound);
        }
    }
    kept
}

/// Chapter markers outrank the fixed markers. The first hit is the line's only boundary.
fn line_boundary_priority(line: &str, chapter_pats: &[&regex::Regex]) -> Option<i32> {
    if chapter_pats.iter().any(|pattern| pattern.is_match(line)) {
        return Some(PRIO_CHAPTER_MARKER);
    }
    [
        (&*NUMBERED_SECTION, PRIO_NUMBERED_HEAD),
        (&*ALL_CAPS_HEADING, PRIO_ALL_CAPS_HEADING),
        (&*VISUAL_SEPARATOR, PRIO_VISUAL_SEP),
        (&*PAGE_FOOTER, PRIO_PAGE_FOOTER),
    ]
    .into_iter()
    .find(|(pattern, _)| pattern.is_match(line))
    .map(|(_, priority)| priority)
}

pub fn drop_bounds_inside_spans(bounds: &[Boundary], spans: &[Span]) -> Vec<Boundary> {
    if spans.is_empty() {
        return bounds.to_vec();
    }
    let mut out = Vec::new();
    'bound: for b in bounds {
        for s in spans {
            if s.start >= b.rune_start {
                break;
            }
            if b.rune_start < s.end {
                continue 'bound;
            }
        }
        out.push(*b);
    }
    out
}

fn append_chunk(
    out: &mut Vec<TextChunk>,
    runes: &[char],
    start: usize,
    end: usize,
    seq: &mut usize,
) {
    if end <= start {
        return;
    }
    let raw: String = runes[start..end].iter().collect();
    if raw.trim().is_empty() {
        return;
    }
    out.push(TextChunk {
        content: raw,
        context_header: String::new(),
        seq: *seq,
        start,
        end,
    });
    *seq += 1;
}

fn append_oversize(
    out: &mut Vec<TextChunk>,
    runes: &[char],
    start: usize,
    end: usize,
    cfg: &SplitterConfig,
    seq: &mut usize,
) {
    if end <= start {
        return;
    }
    let sub: String = runes[start..end].iter().collect();
    for s in split_text(&sub, cfg.chunk_size, cfg.chunk_overlap, &cfg.seps()) {
        out.push(TextChunk {
            content: s.content,
            context_header: String::new(),
            seq: *seq,
            start: start + s.start,
            end: start + s.end,
        });
        *seq += 1;
    }
}

/// Where the next chunk resumes after a full block closes.
/// A structural boundary inside the two-overlap window wins. Otherwise the
/// character after the nearest newline walking back from the raw overlap,
/// still inside that window. No snap keeps the raw overlap offset.
fn apply_overlap_aligned(
    runes: &[char],
    cur_end: usize,
    overlap: usize,
    bounds: &[Boundary],
) -> usize {
    if overlap == 0 {
        return cur_end;
    }
    let target = cur_end.saturating_sub(overlap);
    let window_start = cur_end.saturating_sub(2 * overlap);
    latest_boundary_in_window(bounds, window_start, cur_end)
        .or_else(|| newline_after_lookback(runes, target, window_start))
        .unwrap_or(target)
}

/// Latest structural boundary in `[window_start, end)`.
fn latest_boundary_in_window(
    bounds: &[Boundary],
    window_start: usize,
    end: usize,
) -> Option<usize> {
    bounds
        .iter()
        .map(|bound| bound.rune_start)
        .filter(|start| *start >= window_start && *start < end)
        .max()
}

/// Index just after the nearest newline at or before `target`, strictly after `window_start`.
fn newline_after_lookback(runes: &[char], target: usize, window_start: usize) -> Option<usize> {
    let mut index = target;
    while index > window_start && index < runes.len() {
        if runes[index] == '\n' {
            return Some(index + 1);
        }
        index -= 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunker::tokens::LANG_CHINESE;

    fn cfg(size: usize, overlap: usize) -> SplitterConfig {
        SplitterConfig {
            chunk_size: size,
            chunk_overlap: overlap,
            separators: vec![". ".into()],
            ..SplitterConfig::default()
        }
    }

    #[test]
    fn form_feed_boundary() {
        let doc = format!(
            "{}{}{}",
            "page one body text. ".repeat(30),
            '\u{000C}',
            "page two body. ".repeat(30)
        );
        let chunks = split_by_heuristics(&doc, &cfg(400, 20), None);
        assert!(chunks.len() >= 2, "got {}", chunks.len());
    }

    #[test]
    fn numbered_sections() {
        let body = "body sentence. ".repeat(8);
        let doc = format!("1. Introduction\n{body}\n\n2. Methods\n{body}\n\n3. Results\n{body}");
        let chunks = split_by_heuristics(&doc, &cfg(200, 20), None);
        assert!(chunks.len() >= 2, "got {}", chunks.len());
    }

    #[test]
    fn german_chapters() {
        let body = "Beispieltext. ".repeat(10);
        let doc = format!("Kapitel 1: Einführung\n{body}\n\nKapitel 2: Hauptteil\n{body}");
        let chunks = split_by_heuristics(&doc, &cfg(200, 20), None);
        assert!(chunks.len() >= 2, "got {}", chunks.len());
    }

    #[test]
    fn chinese_chapters() {
        let body = "内容内容内容。".repeat(60);
        let doc = format!("第一章 引言\n{body}\n\n第二章 方法\n{body}");
        let mut c = cfg(200, 20);
        c.separators = vec!["。".into()];
        c.languages = vec![LANG_CHINESE.into()];
        let chunks = split_by_heuristics(&doc, &c, None);
        assert!(chunks.len() >= 2, "got {}", chunks.len());
    }

    #[test]
    fn unstructured_short_is_one_chunk() {
        let doc = "plain prose without structure. ".repeat(5);
        let mut c = cfg(1000, 20);
        c.separators = vec!["\n\n".into(), "\n".into(), "。".into()];
        let chunks = split_by_heuristics(&doc, &c, None);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn oversize_block_recurses() {
        let huge = "This is a long sentence. ".repeat(200);
        let doc = format!("1. Intro\n{huge}");
        let chunks = split_by_heuristics(&doc, &cfg(500, 50), None);
        assert!(chunks.len() >= 5, "got {}", chunks.len());
        for c in &chunks {
            assert!(c.content.chars().count() <= 2 * 500);
        }
    }

    #[test]
    fn bounds_are_ordered() {
        let doc =
            "Kapitel 1: A\nbody\n\n---\n\n2. Section B\nbody\n\nPage 3 of 10\n\n第三章 C\nbody";
        let bounds = find_heuristic_boundaries(doc, &[]);
        assert!(bounds.len() >= 2);
        for w in bounds.windows(2) {
            assert!(w[1].rune_start >= w[0].rune_start);
        }
    }

    #[test]
    fn empty_text() {
        assert!(split_by_heuristics("", &SplitterConfig::default(), None).is_empty());
    }

    #[test]
    fn overlap_actually_overlaps() {
        let mut sb = String::new();
        for i in 1..=12 {
            sb.push_str("\n\n");
            sb.push(char::from(b'0' + (i % 10) as u8));
            sb.push_str(". ");
            sb.push_str(&"alpha beta gamma. ".repeat(4));
        }
        let chunks = split_by_heuristics(&sb, &cfg(200, 80), None);
        assert!(chunks.len() >= 2, "got {}", chunks.len());
        let mut saw = false;
        for w in chunks.windows(2) {
            let prev = w[0].content.trim();
            let cur = w[1].content.trim();
            let max = prev.len().min(cur.len());
            let mut match_n = 0;
            for n in 1..=max {
                if cur.starts_with(&prev[prev.len() - n..]) {
                    match_n = n;
                }
            }
            if match_n >= 20 {
                saw = true;
                break;
            }
        }
        assert!(
            saw,
            "no overlapping pair; sizes {:?}",
            chunks
                .iter()
                .map(|c| c.content.chars().count())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn drops_bounds_inside_protected() {
        let body = "filler. ".repeat(30);
        let doc = format!("{body}\n\n$$\nx = 1\n1. equation step one\ny = 2\n$$\n\n{body}");
        let bounds = find_heuristic_boundaries(&doc, &[]);
        let prot = protected_spans_rune(&doc, &protected_spans(&doc));
        assert!(!prot.is_empty());
        let filtered = drop_bounds_inside_spans(&bounds, &prot);
        for b in &filtered {
            for s in &prot {
                assert!(
                    !(b.rune_start > s.start && b.rune_start < s.end),
                    "bound {} inside [{}, {})",
                    b.rune_start,
                    s.start,
                    s.end
                );
            }
        }
        assert!(
            filtered.len() < bounds.len(),
            "before={} after={}",
            bounds.len(),
            filtered.len()
        );
    }
}
