//! Markdown heading stack (brain `heading_hierarchy.go`).

use crate::chunker::patterns::MARKDOWN_HEADING;

#[derive(Debug, Clone, Default)]
pub struct HeadingHierarchy {
    stack: [String; 6],
    depth: usize,
}

impl HeadingHierarchy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&mut self, line: &str) -> (usize, String) {
        let Some((level, heading)) = atx_heading(line) else {
            return (0, String::new());
        };
        self.stack[level - 1] = heading.clone();
        self.clear_deeper_headings(level);
        self.depth = self.depth_after_heading(level);
        (level, heading)
    }

    fn clear_deeper_headings(&mut self, level: usize) {
        for title in &mut self.stack[level..] {
            title.clear();
        }
    }

    /// A deeper heading extends the recorded depth even when its title is blank.
    /// A same-or-shallower heading uses the deepest slot that still has a title.
    fn depth_after_heading(&self, level: usize) -> usize {
        if level > self.depth {
            return level;
        }
        self.stack
            .iter()
            .rposition(|title| !title.is_empty())
            .map(|index| index + 1)
            .unwrap_or(0)
    }

    pub fn breadcrumb_with_hashes(&self) -> String {
        if self.depth == 0 {
            return String::new();
        }
        let mut parts = Vec::new();
        for i in 0..self.depth {
            if self.stack[i].is_empty() {
                continue;
            }
            parts.push(format!("{} {}", "#".repeat(i + 1), self.stack[i]));
        }
        parts.join("\n")
    }
}

/// ATX level and trimmed title. A non-heading, or a level outside 1–6, is absent.
fn atx_heading(line: &str) -> Option<(usize, String)> {
    let caps = MARKDOWN_HEADING.captures(line)?;
    let level = caps.get(1).map(|m| m.as_str().len()).unwrap_or(0);
    if !(1..=6).contains(&level) {
        return None;
    }
    let heading = caps
        .get(2)
        .map(|matched| matched.as_str().trim().to_string())
        .unwrap_or_default();
    Some((level, heading))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_nesting_and_pop() {
        let mut h = HeadingHierarchy::new();
        h.observe("# Top");
        h.observe("## Section");
        h.observe("### Sub");
        assert_eq!(h.breadcrumb_with_hashes(), "# Top\n## Section\n### Sub");
        h.observe("## Sibling");
        assert_eq!(h.breadcrumb_with_hashes(), "# Top\n## Sibling");
        h.observe("# Other");
        assert_eq!(h.breadcrumb_with_hashes(), "# Other");
        assert_eq!(h.observe("plain"), (0, String::new()));
    }
}
