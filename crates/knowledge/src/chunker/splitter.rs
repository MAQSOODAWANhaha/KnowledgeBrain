//! Legacy SplitText: protected units + recursive separators + merge (brain `splitter.go`).

use regex::Regex;
use std::sync::LazyLock;

use crate::chunker::TextChunk;
use crate::chunker::header_tracker::{
    HeaderTracker, header_already_present, header_column_mismatch,
};

pub const HARD_CAP: usize = 7500;
pub const DEFAULT_CHUNK_SIZE: usize = 512;
pub const DEFAULT_CHUNK_OVERLAP: usize = 80;

static PROTECTED_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?s)\$\$.*?\$\$").expect("latex"),
        Regex::new(r"!\[[^\]]*\]\([^)]+\)").expect("image"),
        Regex::new(r"\[[^\]]*\]\([^)]+\)").expect("link"),
        Regex::new(r"(?m)[ ]*(?:\|[^|\n]*)+\|[\r\n]+\s*(?:\|\s*:?-{3,}:?\s*)+\|[\r\n]+")
            .expect("table-header"),
        Regex::new(r"(?m)[ ]*(?:\|[^|\n]*)+\|[\r\n]+").expect("table-row"),
        Regex::new(r"(?s)```(?:\w+)?[\r\n].*?```").expect("fence"),
    ]
});

#[derive(Debug, Clone, Copy)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone)]
struct SplitUnit {
    text: String,
    start: usize,
    end: usize,
}

impl SplitUnit {
    /// A table header copied onto the next chunk. The empty span keeps the
    /// overlapped source offsets unchanged.
    fn copied_header(text: String, at: usize) -> Self {
        Self {
            text,
            start: at,
            end: at,
        }
    }

    fn is_copied_header(&self) -> bool {
        self.start == self.end
    }
}

pub fn rune_len(s: &str) -> usize {
    s.chars().count()
}

pub fn split_text(
    text: &str,
    chunk_size: usize,
    chunk_overlap: usize,
    separators: &[&str],
) -> Vec<TextChunk> {
    if text.is_empty() {
        return Vec::new();
    }
    let chunk_size = if chunk_size == 0 {
        DEFAULT_CHUNK_SIZE
    } else {
        chunk_size
    };
    let protected = protected_spans(text);
    let units = build_units_with_protection(text, &protected, separators, chunk_size);
    merge_units(&units, chunk_size, chunk_overlap)
}

pub fn protected_spans(text: &str) -> Vec<Span> {
    let mut all: Vec<(usize, usize)> = Vec::new();
    for pat in PROTECTED_PATTERNS.iter() {
        for m in pat.find_iter(text) {
            if m.end() > m.start() {
                all.push((m.start(), m.end()));
            }
        }
    }
    keep_outer_protected_spans(all)
}

/// Earliest start wins. The same start keeps the longer match, so a table
/// header is not also kept as a row. A match that begins inside a kept span
/// is dropped.
fn keep_outer_protected_spans(mut matches: Vec<(usize, usize)>) -> Vec<Span> {
    if matches.is_empty() {
        return Vec::new();
    }
    matches.sort_by(|left, right| {
        let left_len = left.1 - left.0;
        let right_len = right.1 - right.0;
        left.0.cmp(&right.0).then(right_len.cmp(&left_len))
    });
    let mut kept = Vec::new();
    let mut last_end = 0usize;
    for (start, end) in matches {
        if start >= last_end {
            kept.push(Span { start, end });
            last_end = end;
        }
    }
    kept
}

pub fn protected_spans_rune(text: &str, byte_spans: &[Span]) -> Vec<Span> {
    if byte_spans.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(byte_spans.len());
    let mut rune_idx = 0usize;
    let mut byte_idx = 0usize;
    for s in byte_spans {
        while byte_idx < s.start && byte_idx < text.len() {
            let ch = text[byte_idx..].chars().next().unwrap();
            byte_idx += ch.len_utf8();
            rune_idx += 1;
        }
        let start_rune = rune_idx;
        while byte_idx < s.end && byte_idx < text.len() {
            let ch = text[byte_idx..].chars().next().unwrap();
            byte_idx += ch.len_utf8();
            rune_idx += 1;
        }
        out.push(Span {
            start: start_rune,
            end: rune_idx,
        });
    }
    out
}

pub fn split_by_separators(text: &str, separators: &[&str], chunk_size: usize) -> Vec<String> {
    if text.is_empty() || separators.is_empty() {
        return vec![text.to_string()];
    }
    if chunk_size > 0 && rune_len(text) <= chunk_size {
        return vec![text.to_string()];
    }
    for (index, separator) in separators.iter().enumerate() {
        let Some(pieces) = pieces_keeping_separator(text, separator) else {
            continue;
        };
        return resplit_oversized_pieces(pieces, &separators[index + 1..], chunk_size);
    }
    vec![text.to_string()]
}

/// Pieces split on `separator`, with the separator kept as its own piece.
/// Empty separators and separators that do not divide the text are skipped.
fn pieces_keeping_separator(text: &str, separator: &str) -> Option<Vec<String>> {
    if separator.is_empty() {
        return None;
    }
    let pattern = Regex::new(&format!("({})", regex::escape(separator))).expect("sep");
    // No occurrence means this separator does not divide the text.
    pattern.find(text)?;
    let mut pieces = Vec::new();
    let mut last = 0usize;
    for found in pattern.find_iter(text) {
        if found.start() > last {
            pieces.push(text[last..found.start()].to_string());
        }
        if !found.as_str().is_empty() {
            pieces.push(found.as_str().to_string());
        }
        last = found.end();
    }
    if last < text.len() {
        pieces.push(text[last..].to_string());
    }
    (pieces.len() > 1).then_some(pieces)
}

/// A piece still over `chunk_size` is split again with the separators that follow.
fn resplit_oversized_pieces(
    pieces: Vec<String>,
    remaining: &[&str],
    chunk_size: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    for piece in pieces {
        if chunk_size > 0 && rune_len(&piece) > chunk_size && !remaining.is_empty() {
            out.extend(split_by_separators(&piece, remaining, chunk_size));
        } else {
            out.push(piece);
        }
    }
    out
}

fn build_units_with_protection(
    text: &str,
    protected: &[Span],
    separators: &[&str],
    chunk_size: usize,
) -> Vec<SplitUnit> {
    let mut units = Vec::new();
    let mut byte_pos = 0usize;
    let mut rune_pos = 0usize;

    for span in protected {
        if span.start > byte_pos {
            let gap = &text[byte_pos..span.start];
            append_separator_units(&mut units, gap, separators, chunk_size, rune_pos);
            rune_pos += rune_len(gap);
        }

        let protected_text = &text[span.start..span.end];
        let protected_len = rune_len(protected_text);
        if protected_len > HARD_CAP {
            units.extend(force_split_runes(protected_text, rune_pos));
        } else {
            units.push(SplitUnit {
                text: protected_text.to_string(),
                start: rune_pos,
                end: rune_pos + protected_len,
            });
        }
        rune_pos += protected_len;
        byte_pos = span.end;
    }

    if byte_pos < text.len() {
        append_separator_units(
            &mut units,
            &text[byte_pos..],
            separators,
            chunk_size,
            rune_pos,
        );
    }
    units
}

/// Separator pieces of one unprotected gap. Rune offsets continue from `rune_pos`.
fn append_separator_units(
    units: &mut Vec<SplitUnit>,
    text: &str,
    separators: &[&str],
    chunk_size: usize,
    rune_pos: usize,
) {
    let mut rune_offset = rune_pos;
    for part in split_by_separators(text, separators, chunk_size) {
        let len = rune_len(&part);
        units.push(SplitUnit {
            text: part,
            start: rune_offset,
            end: rune_offset + len,
        });
        rune_offset += len;
    }
}

fn force_split_runes(text: &str, base: usize) -> Vec<SplitUnit> {
    let runes: Vec<char> = text.chars().collect();
    let mut units = Vec::new();
    let mut offset = 0usize;
    while offset < runes.len() {
        let mut chunk_end = (offset + HARD_CAP).min(runes.len());
        if chunk_end < runes.len() {
            let snap = chunk_end.saturating_sub(200).max(offset);
            if let Some(i) = (snap..chunk_end)
                .rev()
                .find(|&i| runes[i] == '\n' || runes[i] == ' ')
            {
                chunk_end = i + 1;
            }
        }
        let chunk_text: String = runes[offset..chunk_end].iter().collect();
        units.push(SplitUnit {
            text: chunk_text,
            start: base + offset,
            end: base + chunk_end,
        });
        offset = chunk_end;
    }
    units
}

fn merge_units(units: &[SplitUnit], chunk_size: usize, chunk_overlap: usize) -> Vec<TextChunk> {
    if units.is_empty() {
        return Vec::new();
    }
    let mut tracker = HeaderTracker::new();
    let mut merge = UnitMerge::default();
    for unit in units {
        let unit_len = rune_len(&unit.text);
        if unit_len > HARD_CAP {
            merge.split_oversized(&mut tracker, unit);
            continue;
        }
        tracker.update(&unit.text);
        if tracker.header_ended_this_unit {
            merge.close_open();
        }
        let (headers, headers_len) = headers_within_budget(&tracker, chunk_size);
        merge.roll_when_full(OverlapBudget {
            chunk_size,
            chunk_overlap,
            headers: &headers,
            headers_len,
            next: unit,
            next_len: unit_len,
        });
        if merge.open_len + unit_len > HARD_CAP {
            merge.close_open();
        }
        merge.push_unit(unit, unit_len);
    }
    merge.close_open();
    merge.chunks
}

/// Open units plus the chunks already closed from them.
#[derive(Default)]
struct UnitMerge {
    chunks: Vec<TextChunk>,
    open: Vec<SplitUnit>,
    open_len: usize,
}

/// Sizes used when the next unit no longer fits in the open chunk.
struct OverlapBudget<'a> {
    chunk_size: usize,
    chunk_overlap: usize,
    headers: &'a str,
    headers_len: usize,
    next: &'a SplitUnit,
    next_len: usize,
}

impl UnitMerge {
    fn close_open(&mut self) {
        if self.open.is_empty() {
            return;
        }
        let seq = self.chunks.len();
        self.chunks.push(build_chunk(&self.open, seq));
        self.open.clear();
        self.open_len = 0;
    }

    fn push_unit(&mut self, unit: &SplitUnit, unit_len: usize) {
        self.open.push(unit.clone());
        self.open_len += unit_len;
    }

    /// A unit past the hard cap is force-split on its own. The tracker still
    /// sees the original text so a later row can inherit its table header.
    fn split_oversized(&mut self, tracker: &mut HeaderTracker, unit: &SplitUnit) {
        self.close_open();
        tracker.update(&unit.text);
        for piece in force_split_runes(&unit.text, unit.start) {
            self.chunks.push(TextChunk {
                content: piece.text,
                context_header: String::new(),
                seq: self.chunks.len(),
                start: piece.start,
                end: piece.end,
            });
        }
    }

    fn roll_when_full(&mut self, budget: OverlapBudget<'_>) {
        if self.open_len + budget.next_len + budget.headers_len <= budget.chunk_size
            || self.open.is_empty()
        {
            return;
        }
        let seq = self.chunks.len();
        self.chunks.push(build_chunk(&self.open, seq));
        let (overlap, overlap_len) = compute_overlap(
            &self.open,
            budget.chunk_overlap,
            budget.chunk_size,
            budget.next_len,
        );
        self.open = overlap;
        self.open_len = overlap_len;
        self.prepend_header(&budget);
    }

    /// Keep the active table header on the overlap when the next row still fits
    /// and that header is not already present or column-incompatible.
    fn prepend_header(&mut self, budget: &OverlapBudget<'_>) {
        if budget.headers.is_empty() || budget.headers_len + budget.next_len > budget.chunk_size {
            return;
        }
        while !self.open.is_empty()
            && self.open_len + budget.next_len + budget.headers_len > budget.chunk_size
        {
            self.open_len -= rune_len(&self.open[0].text);
            self.open.remove(0);
        }
        let overlap_text = units_text(&self.open);
        if header_already_present(budget.headers, &overlap_text, &budget.next.text)
            || header_column_mismatch(budget.headers, &budget.next.text)
        {
            return;
        }
        let start = self
            .open
            .first()
            .map(|unit| unit.start)
            .unwrap_or(budget.next.start);
        self.open.insert(
            0,
            SplitUnit::copied_header(budget.headers.to_string(), start),
        );
        self.open_len += budget.headers_len;
    }
}

fn headers_within_budget(tracker: &HeaderTracker, chunk_size: usize) -> (String, usize) {
    let mut headers = tracker.get_headers();
    let mut headers_len = rune_len(&headers);
    if headers_len > chunk_size {
        headers.clear();
        headers_len = 0;
    }
    (headers, headers_len)
}

fn units_text(units: &[SplitUnit]) -> String {
    units.iter().map(|u| u.text.as_str()).collect()
}

fn build_chunk(units: &[SplitUnit], seq: usize) -> TextChunk {
    TextChunk {
        content: units_text(units),
        context_header: String::new(),
        seq,
        start: units[0].start,
        end: units[units.len() - 1].end,
    }
}

fn compute_overlap(
    current: &[SplitUnit],
    chunk_overlap: usize,
    chunk_size: usize,
    next_len: usize,
) -> (Vec<SplitUnit>, usize) {
    if chunk_overlap == 0 {
        return (Vec::new(), 0);
    }
    let mut overlap_len = 0usize;
    let mut start_idx = current.len();
    for i in (0..current.len()).rev() {
        let unit_len = rune_len(&current[i].text);
        if overlap_len + unit_len > chunk_overlap || overlap_len + unit_len + next_len > chunk_size
        {
            break;
        }
        overlap_len += unit_len;
        start_idx = i;
    }
    let (start_idx, overlap_len) = drop_noncontent_overlap_prefix(current, start_idx, overlap_len);
    if start_idx >= current.len() {
        return (Vec::new(), 0);
    }
    (current[start_idx..].to_vec(), overlap_len)
}

/// Copied headers, blanks, and separator-only units are not source text to repeat.
fn drop_noncontent_overlap_prefix(
    current: &[SplitUnit],
    mut start_idx: usize,
    mut overlap_len: usize,
) -> (usize, usize) {
    while start_idx < current.len() && !overlap_unit_is_content(&current[start_idx]) {
        overlap_len = overlap_len.saturating_sub(rune_len(&current[start_idx].text));
        start_idx += 1;
    }
    (start_idx, overlap_len)
}

fn overlap_unit_is_content(unit: &SplitUnit) -> bool {
    !unit.is_copied_header() && !unit.text.trim().is_empty() && !is_separator_only(&unit.text)
}

fn is_separator_only(s: &str) -> bool {
    s.chars()
        .all(|r| r == '\n' || r == '\r' || r == ' ' || r == '\t' || r == '。')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_empty() {
        assert!(split_text("", 100, 10, &["\n\n"]).is_empty());
    }

    #[test]
    fn separators_are_kept_and_oversized_pieces_use_the_next_one() {
        assert_eq!(
            split_by_separators("ab。cd", &["。"], 0),
            ["ab", "。", "cd"]
        );
        assert_eq!(
            split_by_separators("ab\ncd ef", &["\n", " "], 3),
            ["ab", "\n", "cd", " ", "ef"]
        );
        assert_eq!(split_by_separators("short", &["\n"], 10), ["short"]);
        assert_eq!(split_by_separators("ab", &[""], 0), ["ab"]);
    }

    #[test]
    fn chinese_start_end_are_rune_offsets() {
        let text = "你好世界。这是一段中文。";
        let chunks = split_text(text, 6, 0, &["。"]);
        assert!(!chunks.is_empty());
        let runes: Vec<char> = text.chars().collect();
        for c in &chunks {
            assert_eq!(c.end - c.start, c.content.chars().count());
            let sliced: String = runes[c.start..c.end].iter().collect();
            assert_eq!(sliced, c.content);
        }
    }

    #[test]
    fn protected_code_and_latex_stay_intact() {
        let text = "前文\n\n```\ncode line\n```\n\n中间 $$E=mc^2$$ 后文";
        let chunks = split_text(text, 80, 0, &["\n\n", "\n"]);
        let joined: String = chunks.iter().map(|c| c.content.as_str()).collect();
        assert!(joined.contains("```\ncode line\n```"));
        assert!(joined.contains("$$E=mc^2$$"));
    }

    #[test]
    fn hard_cap_force_splits() {
        let md: String = std::iter::repeat_n('字', 8000).collect();
        let chunks = split_text(&md, 512, 80, &["\n\n", "\n", "。"]);
        assert!(chunks.len() >= 2);
        for c in &chunks {
            assert!(c.content.chars().count() <= HARD_CAP);
            assert_eq!(c.end - c.start, c.content.chars().count());
        }
    }

    #[test]
    fn recursive_separators_keep_budget() {
        let text = (0..40)
            .map(|i| format!("paragraph {i} with some words"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let chunks = split_text(&text, 80, 10, &["\n\n", "\n"]);
        assert!(chunks.len() > 1);
        for c in &chunks {
            assert!(
                c.content.chars().count() <= 80 + 20,
                "{}",
                c.content.chars().count()
            );
        }
    }

    #[test]
    fn table_header_prepended_to_later_rows() {
        let text = "前面的文字\n\n\
| 姓名 | 年龄 | 城市 |\n\
| --- | --- | --- |\n\
| 张三 | 25 | 北京 |\n\
| 李四 | 30 | 上海 |\n\
| 王五 | 28 | 广州 |\n\
| 赵六 | 35 | 深圳 |\n\
| 孙七 | 22 | 杭州 |\n\
| 周八 | 40 | 成都 |\n\
\n后面的文字";
        let table_header = "| 姓名 | 年龄 | 城市 |\n| --- | --- | --- |\n";
        let chunks = split_text(text, 60, 5, &["\n\n", "\n"]);
        assert!(chunks.len() >= 3, "got {}", chunks.len());
        let mut prepend = 0;
        for c in &chunks {
            let has_later = c.content.contains("| 李四")
                || c.content.contains("| 王五")
                || c.content.contains("| 赵六")
                || c.content.contains("| 孙七")
                || c.content.contains("| 周八");
            if has_later && !c.content.contains("| 张三") && c.content.starts_with(table_header) {
                prepend += 1;
            }
        }
        assert!(
            prepend > 0,
            "chunks: {:?}",
            chunks.iter().map(|c| &c.content).collect::<Vec<_>>()
        );
    }

    #[test]
    fn no_header_on_plain_prose() {
        let text = "这是一段普通的中文文本，不包含任何表格。\n\n".repeat(10);
        let chunks = split_text(&text, 30, 5, &["\n\n", "\n"]);
        let runes: Vec<char> = text.chars().collect();
        for c in &chunks {
            assert_eq!(c.end - c.start, c.content.chars().count());
            let sliced: String = runes[c.start..c.end].iter().collect();
            assert_eq!(sliced, c.content);
        }
    }
}
