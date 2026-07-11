//! Generic, plugin-facing decoration channel.
//!
//! This module is deliberately **Steel-agnostic** and always compiled — it is the general
//! "a plugin may contribute decorations to a document" capability, not a markdown feature.
//! The Steel setters that fill the store live behind the `steel` feature in
//! `helix-term/.../engine/steel/mod.rs`.
//!
//! Boundary convention: decorations carry **byte** offsets (what tree-sitter natively emits).
//! Byte->char conversion happens here, at read time, against the live rope — so no rope
//! conversion primitive is needed on the plugin side, and offsets are always interpreted
//! against current text (the store is recomputed on every content change).

use std::collections::HashMap;
use std::ops::Range;

use helix_core::syntax::OverlayHighlights;
use helix_core::RopeSlice;

use crate::theme::Theme;

/// One decoration a plugin asks for. Byte offsets, resolved to char/highlight at read time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginDecoration {
    /// Restyle a byte range using a theme scope. Maps to `OverlayHighlights`. (STEP 1)
    RangeHighlight {
        start_byte: usize,
        end_byte: usize,
        scope: String,
    },
    /// Virtual text inserted before `byte`. Maps to `InlineAnnotation`. (STEP 3)
    InlineText {
        byte: usize,
        text: String,
        scope: Option<String>,
    },
    /// Substitute rendering for the single grapheme at `byte`; `replacement == ""` conceals.
    /// Maps to `Overlay`. (STEP 3)
    Overlay {
        byte: usize,
        replacement: String,
        scope: Option<String>,
    },
}

/// One namespace's worth of decorations for a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecorationSet {
    pub decorations: Vec<PluginDecoration>,
}

impl DecorationSet {
    pub fn new(decorations: Vec<PluginDecoration>) -> Self {
        Self { decorations }
    }

    /// STEP 1 read path. Build the per-range restyle overlay for this set:
    /// resolve each `RangeHighlight`'s scope against the theme, clamp/convert byte->char,
    /// and drop any range on `skip_line` (read-time, line-granularity anti-conceal).
    ///
    /// Returns an empty overlay if nothing resolves — `OverlayHighlighter` treats that as a no-op.
    pub fn overlay_highlights(
        &self,
        text: RopeSlice,
        theme: &Theme,
        skip_line: Option<usize>,
    ) -> OverlayHighlights {
        let highlights = self
            .range_highlight_char_ranges(text, skip_line)
            .into_iter()
            .filter_map(|(scope, range)| theme.find_highlight(scope).map(|hl| (hl, range)))
            .collect();
        OverlayHighlights::Heterogenous { highlights }
    }

    /// Testable core of the STEP 1 read path, with theme resolution factored out:
    /// byte->char conversion, empty-range and out-of-bounds handling, anti-conceal line skip,
    /// and the sort `OverlayHighlighter` expects (ranges ascending, non-overlapping).
    fn range_highlight_char_ranges<'a>(
        &'a self,
        text: RopeSlice,
        skip_line: Option<usize>,
    ) -> Vec<(&'a str, Range<usize>)> {
        let len_bytes = text.len_bytes();
        let mut out = Vec::new();
        for deco in &self.decorations {
            if let PluginDecoration::RangeHighlight {
                start_byte,
                end_byte,
                scope,
            } = deco
            {
                let start = text.byte_to_char((*start_byte).min(len_bytes));
                let end = text.byte_to_char((*end_byte).min(len_bytes));
                if start >= end {
                    continue;
                }
                if let Some(line) = skip_line {
                    if text.char_to_line(start) == line {
                        continue;
                    }
                }
                out.push((scope.as_str(), start..end));
            }
        }
        out.sort_by_key(|(_, range)| range.start);
        out
    }

    // STEP 3 read path (wired from `View::text_annotations`):
    //   pub fn add_annotations(&self, annotations: &mut TextAnnotations, text: RopeSlice,
    //                          theme: &Theme, skip_line: Option<usize>) { ... }
    // - InlineText  -> annotations.add_inline_annotations(&[InlineAnnotation::new(char, text)], scope)
    // - Overlay     -> annotations.add_overlay(&[Overlay { char_idx, grapheme }], scope)
    // Same byte->char + skip_line filtering as above.
}

/// namespace -> decorations, as stored on a `Document`.
pub type Store = HashMap<String, DecorationSet>;

#[cfg(test)]
mod tests {
    use super::*;
    use helix_core::Rope;

    fn rh(start_byte: usize, end_byte: usize, scope: &str) -> PluginDecoration {
        PluginDecoration::RangeHighlight {
            start_byte,
            end_byte,
            scope: scope.to_string(),
        }
    }

    #[test]
    fn byte_offsets_convert_to_char_indices() {
        // "café" is 5 bytes / 4 chars, so byte 6 (start of line 2) is char 5.
        let rope = Rope::from_str("café\n# x");
        let text = rope.slice(..);
        // Highlight "# x" which starts at byte 6 (`#`) .. byte 9 (EOF).
        let set = DecorationSet::new(vec![rh(6, 9, "markup.heading.1")]);
        let ranges = set.range_highlight_char_ranges(text, None);
        assert_eq!(ranges, vec![("markup.heading.1", 5..8)]);
    }

    #[test]
    fn anti_conceal_drops_ranges_on_cursor_line() {
        let rope = Rope::from_str("# one\n# two\n");
        let text = rope.slice(..);
        let set = DecorationSet::new(vec![
            rh(0, 5, "markup.heading.1"),
            rh(6, 11, "markup.heading.1"),
        ]);
        // Cursor on line 0 -> first heading is revealed raw, second still rendered.
        let ranges = set.range_highlight_char_ranges(text, Some(0));
        assert_eq!(ranges, vec![("markup.heading.1", 6..11)]);
    }

    #[test]
    fn out_of_bounds_is_clamped_and_empty_ranges_dropped() {
        let rope = Rope::from_str("# x");
        let text = rope.slice(..);
        let set = DecorationSet::new(vec![
            rh(0, 9999, "markup.heading.1"), // clamped to end
            rh(3, 3, "markup.heading.1"),    // empty -> dropped
            rh(2, 1, "markup.heading.1"),    // inverted -> dropped
        ]);
        let ranges = set.range_highlight_char_ranges(text, None);
        assert_eq!(ranges, vec![("markup.heading.1", 0..3)]);
    }

    #[test]
    fn ranges_are_sorted_ascending() {
        let rope = Rope::from_str("aaaa\nbbbb\ncccc\n");
        let text = rope.slice(..);
        let set = DecorationSet::new(vec![rh(10, 14, "c"), rh(0, 4, "a"), rh(5, 9, "b")]);
        let ranges = set.range_highlight_char_ranges(text, None);
        assert_eq!(ranges, vec![("a", 0..4), ("b", 5..9), ("c", 10..14)]);
    }

    #[test]
    fn store_set_replace_clear_is_namespaced() {
        let mut store: Store = Store::default();
        store.insert("markdown-render".into(), DecorationSet::new(vec![rh(0, 1, "a")]));
        store.insert("other-plugin".into(), DecorationSet::new(vec![rh(2, 3, "b")]));
        assert_eq!(store.len(), 2);

        // replace only our namespace
        store.insert("markdown-render".into(), DecorationSet::new(vec![rh(4, 5, "c")]));
        assert_eq!(store["markdown-render"].decorations, vec![rh(4, 5, "c")]);
        assert_eq!(store["other-plugin"].decorations, vec![rh(2, 3, "b")]);

        // clear only our namespace
        store.remove("markdown-render");
        assert!(!store.contains_key("markdown-render"));
        assert!(store.contains_key("other-plugin"));
    }
}
