//! Byte-range edits collected against one version of a text and applied together.

use std::ops::Range;

use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Edit {
    range: Range<usize>,
    text: String,
}

/// A set of replacements that all refer to the same original text.
#[derive(Debug, Clone, Default)]
pub struct Edits(Vec<Edit>);

impl Edits {
    pub fn replace(&mut self, range: Range<usize>, text: impl Into<String>) {
        let edit = Edit {
            range,
            text: text.into(),
        };
        // A file shared by several crates (`tests/common/mod.rs`) is visited once per crate.
        if !self.0.contains(&edit) {
            self.0.push(edit);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Splits off the edits that lie inside `range`, shifted to be relative to its start.
    pub fn extract(&mut self, range: &Range<usize>) -> Edits {
        let (inside, outside) = std::mem::take(&mut self.0)
            .into_iter()
            .partition(|e| range.start <= e.range.start && e.range.end <= range.end);
        self.0 = outside;
        let shift = |e: Edit| Edit {
            range: e.range.start - range.start..e.range.end - range.start,
            text: e.text,
        };
        Edits(Vec::into_iter(inside).map(shift).collect())
    }

    /// Applies every edit to `source`.
    ///
    /// # Errors
    ///
    /// Fails when two edits overlap, because either order would corrupt the text.
    pub fn apply(mut self, source: &str) -> Result<String> {
        self.0.sort_by_key(|e| (e.range.start, e.range.end));
        let mut out = String::with_capacity(source.len());
        let mut at = 0;
        for edit in &self.0 {
            if edit.range.start < at {
                bail!(
                    "internal error: overlapping edits at byte {}",
                    edit.range.start
                );
            }
            out.push_str(&source[at..edit.range.start]);
            out.push_str(&edit.text);
            at = edit.range.end;
        }
        out.push_str(&source[at..]);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_edits_in_position_order() {
        let mut edits = Edits::default();
        edits.replace(6..11, "there");
        edits.replace(0..5, "hi");
        assert_eq!(edits.apply("hello world").unwrap(), "hi there");
    }

    #[test]
    fn rejects_overlap() {
        let mut edits = Edits::default();
        edits.replace(0..5, "a");
        edits.replace(3..8, "b");
        assert!(edits.apply("hello world").is_err());
    }

    #[test]
    fn extracts_edits_relative_to_a_range() {
        let mut edits = Edits::default();
        edits.replace(0..1, "J");
        edits.replace(7..8, "W");
        let inner = edits.extract(&(6..11));
        assert_eq!(inner.apply("xworld".get(1..).unwrap()).unwrap(), "wWrld");
        assert_eq!(edits.apply("hello").unwrap(), "Jello");
    }
}
