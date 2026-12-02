//! Document structure profile + strategy selection (brain `profiler.go`).

use crate::chunker::patterns::{
    ALL_CAPS_HEADING, CHINESE_CHAPTER, ENGLISH_CHAPTER, GERMAN_CHAPTER, MARKDOWN_HEADING,
    NUMBERED_SECTION, PAGE_FOOTER, VISUAL_SEPARATOR,
};
use crate::chunker::tokens::{
    LANG_CHINESE, LANG_ENGLISH, LANG_GERMAN, LANG_MIXED, byte_prefix, detect_language,
};

#[derive(Debug, Clone, Default)]
pub struct DocProfile {
    pub total_chars: usize,
    pub total_lines: usize,
    pub avg_line_len: f64,
    pub std_line_len: f64,
    pub md_heading_counts: [usize; 7],
    pub md_heading_total: usize,
    pub numbered_section_count: usize,
    pub all_caps_short_line_count: usize,
    pub blank_paragraph_breaks: usize,
    pub form_feed_count: usize,
    pub visual_sep_count: usize,
    pub german_chapter_count: usize,
    pub english_chapter_count: usize,
    pub chinese_chapter_count: usize,
    pub repeated_footer_count: usize,
    pub has_tables: bool,
    pub has_code: bool,
    pub code_ratio: f64,
    pub detected_langs: Vec<String>,
}

impl DocProfile {
    pub fn heading_density(&self) -> f64 {
        if self.total_lines == 0 {
            0.0
        } else {
            self.md_heading_total as f64 / self.total_lines as f64
        }
    }

    /// Lowest level with ≥3 hits, else deepest level present. 0 if none.
    pub fn dominant_heading_level(&self) -> usize {
        if self.md_heading_total == 0 {
            return 0;
        }
        for level in 1..=6 {
            if self.md_heading_counts[level] >= 3 {
                return level;
            }
        }
        for level in (1..=6).rev() {
            if self.md_heading_counts[level] > 0 {
                return level;
            }
        }
        0
    }

    pub fn heuristic_marker_total(&self) -> usize {
        self.numbered_section_count
            + self.german_chapter_count
            + self.english_chapter_count
            + self.chinese_chapter_count
            + self.all_caps_short_line_count
            + self.visual_sep_count
            + self.form_feed_count
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrategyTier {
    Heading,
    Heuristic,
    Legacy,
}

impl StrategyTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Heading => "heading",
            Self::Heuristic => "heuristic",
            Self::Legacy => "legacy",
        }
    }
}

pub fn profile_document(text: &str) -> DocProfile {
    if text.is_empty() {
        return DocProfile::default();
    }
    let mut profile = DocProfile {
        total_chars: text.chars().count(),
        form_feed_count: text.matches('\u{000C}').count(),
        ..DocProfile::default()
    };
    profile.blank_paragraph_breaks = text.matches("\n\n\n").count();
    profile.detected_langs = detected_profile_langs(text);
    let lines = super::markdown_lines(text);
    profile.total_lines = lines.len();
    let (lengths, code_chars) = count_profile_lines(&lines, &mut profile);
    apply_line_length_stats(&mut profile, &lengths, code_chars);
    profile
}

/// Marker counts for lines outside a fence.
/// A fence line only sets `has_code`. A line inside a fence only adds code characters.
/// A markdown heading is not also counted as a section, chapter, footer, separator, or table.
fn count_profile_lines(
    lines: &[super::MarkdownLine<'_>],
    profile: &mut DocProfile,
) -> (Vec<f64>, usize) {
    let mut lengths = Vec::new();
    let mut code_chars = 0usize;
    for line in lines {
        if line.is_fence {
            profile.has_code = true;
            continue;
        }
        if line.inside_fence {
            code_chars += line.line.chars().count();
            continue;
        }
        let source = line.line;
        lengths.push(source.chars().count() as f64);
        if match_heading(source, &mut profile.md_heading_counts) {
            profile.md_heading_total += 1;
            continue;
        }
        if NUMBERED_SECTION.is_match(source) {
            profile.numbered_section_count += 1;
        }
        if GERMAN_CHAPTER.is_match(source) {
            profile.german_chapter_count += 1;
        }
        if ENGLISH_CHAPTER.is_match(source) {
            profile.english_chapter_count += 1;
        }
        if CHINESE_CHAPTER.is_match(source) {
            profile.chinese_chapter_count += 1;
        }
        if ALL_CAPS_HEADING.is_match(source) {
            profile.all_caps_short_line_count += 1;
        }
        if VISUAL_SEPARATOR.is_match(source) {
            profile.visual_sep_count += 1;
        }
        if PAGE_FOOTER.is_match(source) {
            profile.repeated_footer_count += 1;
        }
        let trimmed = source.trim();
        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            profile.has_tables = true;
        }
    }
    (lengths, code_chars)
}

/// Population mean and standard deviation of open-line lengths, and code characters over `total_chars`.
fn apply_line_length_stats(profile: &mut DocProfile, lengths: &[f64], code_chars: usize) {
    if !lengths.is_empty() {
        let sum: f64 = lengths.iter().sum();
        profile.avg_line_len = sum / lengths.len() as f64;
        let variance: f64 = lengths
            .iter()
            .map(|length| {
                let delta = length - profile.avg_line_len;
                delta * delta
            })
            .sum::<f64>()
            / lengths.len() as f64;
        profile.std_line_len = variance.sqrt();
    }
    if profile.total_chars > 0 {
        profile.code_ratio = code_chars as f64 / profile.total_chars as f64;
    }
}

/// Language of the first 4096 bytes. Mixed text still reports English, German, and Chinese together.
fn detected_profile_langs(text: &str) -> Vec<String> {
    let lang = detect_language(byte_prefix(text, 4096));
    if lang == LANG_MIXED {
        vec![LANG_ENGLISH.into(), LANG_GERMAN.into(), LANG_CHINESE.into()]
    } else {
        vec![lang.into()]
    }
}

fn match_heading(line: &str, counts: &mut [usize; 7]) -> bool {
    let Some(caps) = MARKDOWN_HEADING.captures(line) else {
        return false;
    };
    let level = caps.get(1).map(|m| m.as_str().len()).unwrap_or(0);
    if !(1..=6).contains(&level) {
        return false;
    }
    counts[level] += 1;
    true
}

/// heading if ≥3 ATX headings, density > 0.005, and a dominant level;
/// heuristic if ≥5 markers / form-feed / any chapter marker; legacy always last.
pub fn select_strategy(p: &DocProfile) -> Vec<StrategyTier> {
    let mut chain = Vec::new();
    if p.md_heading_total >= 3 && p.heading_density() > 0.005 && p.dominant_heading_level() > 0 {
        chain.push(StrategyTier::Heading);
    }
    if p.heuristic_marker_total() >= 5
        || p.form_feed_count > 0
        || p.german_chapter_count + p.english_chapter_count + p.chinese_chapter_count > 0
    {
        chain.push(StrategyTier::Heuristic);
    }
    chain.push(StrategyTier::Legacy);
    chain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_profile() {
        let p = profile_document("");
        assert_eq!(p.total_chars, 0);
        assert_eq!(select_strategy(&p), vec![StrategyTier::Legacy]);
    }

    #[test]
    fn heading_doc_selects_heading_tier() {
        let doc = "# A\nbody\n## B\nbody\n## C\nbody\n## D\nbody\n";
        let p = profile_document(doc);
        assert!(p.md_heading_total >= 3);
        let chain = select_strategy(&p);
        assert_eq!(chain[0], StrategyTier::Heading);
        assert_eq!(*chain.last().unwrap(), StrategyTier::Legacy);
    }

    #[test]
    fn heuristic_doc_selects_heuristic_tier() {
        let doc = "Kapitel 1: A\nbody\n\nKapitel 2: B\nbody\n";
        let p = profile_document(doc);
        assert!(p.german_chapter_count > 0);
        let chain = select_strategy(&p);
        assert_eq!(chain[0], StrategyTier::Heuristic);
    }

    #[test]
    fn plain_doc_is_legacy_only() {
        let p = profile_document("just a paragraph of prose without markers.");
        assert_eq!(select_strategy(&p), vec![StrategyTier::Legacy]);
    }

    #[test]
    fn dominant_level_prefers_backbone() {
        let doc = "# T\n## A\n## B\n## C\n### x\n";
        let p = profile_document(doc);
        assert_eq!(p.dominant_heading_level(), 2);
    }
}
