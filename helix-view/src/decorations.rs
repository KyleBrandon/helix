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
use std::ops::{Range, RangeInclusive};

use helix_core::syntax::OverlayHighlights;
use helix_core::text_annotations::{InlineAnnotation, Overlay, TextAnnotations};
use helix_core::RopeSlice;

use crate::graphics::Style;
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
    /// Substitute rendering for the single grapheme at `byte`. Maps to `Overlay`. (STEP 3)
    ///
    /// `replacement` must be a single, **non-empty** grapheme: Helix has no zero-width grapheme
    /// (`grapheme_width` floors width at 1 and panics on `""`), so an empty replacement cannot
    /// conceal and is dropped at resolve time. To hide a marker, substitute a space.
    Overlay {
        byte: usize,
        replacement: String,
        scope: Option<String>,
    },
    /// Fill the **full screen width** of every line spanned by `[start_byte, end_byte]` with the
    /// background of a theme `scope`. Unlike `RangeHighlight` (which only tints the cells holding
    /// text, leaving a ragged right edge), this fills past the text to the right margin — for code
    /// blocks, callouts, etc. Read as a per-line `Decoration` in `EditorView`.
    LineBackground {
        start_byte: usize,
        end_byte: usize,
        scope: String,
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

    /// Resolve `LineBackground` decorations to `(inclusive doc-line range, style)`. Read at render
    /// time by `EditorView` as a full-width per-line decoration. Scopes the theme doesn't define are
    /// skipped. There is deliberately **no** anti-conceal here: a background hides nothing, so it
    /// stays put under the cursor line.
    pub fn line_backgrounds(
        &self,
        text: RopeSlice,
        theme: &Theme,
    ) -> Vec<(RangeInclusive<usize>, Style)> {
        self.line_background_line_ranges(text)
            .into_iter()
            .filter_map(|(lines, scope)| theme.try_get(scope).map(|style| (lines, style)))
            .collect()
    }

    /// Testable core of the line-background read path (theme resolution factored out):
    /// byte->char->line conversion, clamped to the rope.
    fn line_background_line_ranges<'a>(
        &'a self,
        text: RopeSlice,
    ) -> Vec<(RangeInclusive<usize>, &'a str)> {
        let len_bytes = text.len_bytes();
        let mut out = Vec::new();
        for deco in &self.decorations {
            if let PluginDecoration::LineBackground {
                start_byte,
                end_byte,
                scope,
            } = deco
            {
                let start = text.byte_to_char((*start_byte).min(len_bytes));
                let end = text.byte_to_char((*end_byte).min(len_bytes));
                // `end` is exclusive and a block's range usually includes its trailing newline, so
                // `char_to_line(end)` would land on the next line. Cover through the line of the
                // last *included* char instead.
                let last = end.saturating_sub(1).max(start);
                out.push((
                    text.char_to_line(start)..=text.char_to_line(last),
                    scope.as_str(),
                ));
            }
        }
        out
    }
}

/// namespace -> decorations, as stored on a `Document`.
pub type Store = HashMap<String, DecorationSet>;

/// STEP 3: char-resolved inline-text + overlay annotations, materialized from a whole [`Store`]
/// and ready to be handed to a [`TextAnnotations`].
///
/// `TextAnnotations` borrows its annotation slices (`&'a [InlineAnnotation]` / `&'a [Overlay]`),
/// so the data must outlive the render frame — it cannot be built as a temporary in the read path.
/// We therefore resolve byte->char once here (rebuilt only when the store changes) and let the
/// renderer borrow it. Scope resolution and anti-conceal are deferred to read time
/// (see [`ResolvedAnnotations::add_to`]) so cursor moves and theme changes need no rebuild.
///
/// Annotations are grouped by scope so each scope becomes at most a couple of layers (rather than
/// one layer per decoration), keeping `TextAnnotations` lookups cheap on decoration-heavy docs.
#[derive(Debug, Default)]
pub struct ResolvedAnnotations {
    /// (scope, annotations sorted ascending by `char_idx`)
    inline: Vec<(Option<String>, Vec<InlineAnnotation>)>,
    overlays: Vec<(Option<String>, Vec<Overlay>)>,
}

impl ResolvedAnnotations {
    /// STEP 3 read path. Add every inline/overlay layer to `annotations`, resolving each scope
    /// against `theme` (deferred here so a `:theme` change needs no recompute) and dropping any
    /// annotation on `skip_line` (read-time, line-granularity anti-conceal — mirrors the
    /// range-highlight path). Borrowed slices come from `self`, which lives as long as the frame.
    pub fn add_to<'a>(
        &'a self,
        annotations: &mut TextAnnotations<'a>,
        text: RopeSlice,
        theme: Option<&Theme>,
        skip_line: Option<usize>,
    ) {
        for (scope, layer) in &self.inline {
            let highlight = scope
                .as_deref()
                .and_then(|scope| theme.and_then(|t| t.find_highlight(scope)));
            for slice in split_skipping_line(layer, |a| a.char_idx, text, skip_line) {
                annotations.add_inline_annotations(slice, highlight);
            }
        }
        for (scope, layer) in &self.overlays {
            let highlight = scope
                .as_deref()
                .and_then(|scope| theme.and_then(|t| t.find_highlight(scope)));
            for slice in split_skipping_line(layer, |a| a.char_idx, text, skip_line) {
                annotations.add_overlay(slice, highlight);
            }
        }
    }
}

/// Materialize the inline-text + overlay decorations of every namespace in `store` into
/// char-resolved, scope-grouped layers. `RangeHighlight`s are ignored here — they take the
/// STEP 1 read path in `EditorView`. Namespaces are visited in sorted order for determinism.
pub fn resolve_annotations(store: &Store, text: RopeSlice) -> ResolvedAnnotations {
    let len_bytes = text.len_bytes();
    let mut inline: Vec<(Option<String>, Vec<InlineAnnotation>)> = Vec::new();
    let mut overlays: Vec<(Option<String>, Vec<Overlay>)> = Vec::new();

    let mut namespaces: Vec<&String> = store.keys().collect();
    namespaces.sort();
    for namespace in namespaces {
        for deco in &store[namespace].decorations {
            match deco {
                PluginDecoration::InlineText { byte, text: t, scope } => {
                    let char_idx = text.byte_to_char((*byte).min(len_bytes));
                    push_grouped(&mut inline, scope, InlineAnnotation::new(char_idx, t.as_str()));
                }
                PluginDecoration::Overlay { byte, replacement, scope } => {
                    // Empty replacements would panic `grapheme_width`; drop them (see `Overlay`).
                    if replacement.is_empty() {
                        continue;
                    }
                    let char_idx = text.byte_to_char((*byte).min(len_bytes));
                    push_grouped(&mut overlays, scope, Overlay::new(char_idx, replacement.as_str()));
                }
                // Not inline/overlay annotations — read via other paths in EditorView.
                PluginDecoration::RangeHighlight { .. } | PluginDecoration::LineBackground { .. } => {}
            }
        }
    }

    for (_, layer) in inline.iter_mut() {
        layer.sort_by_key(|a| a.char_idx);
    }
    for (_, layer) in overlays.iter_mut() {
        layer.sort_by_key(|a| a.char_idx);
    }
    ResolvedAnnotations { inline, overlays }
}

/// Append `item` to the layer for `scope`, creating that layer if it is the first of its scope.
fn push_grouped<T>(groups: &mut Vec<(Option<String>, Vec<T>)>, scope: &Option<String>, item: T) {
    match groups.iter_mut().find(|(s, _)| s == scope) {
        Some((_, layer)) => layer.push(item),
        None => groups.push((scope.clone(), vec![item])),
    }
}

/// Split a `char_idx`-sorted layer into the (at most) two contiguous runs that do **not** fall on
/// `skip_line`, for read-time anti-conceal. Because the layer is sorted and `char_to_line` is
/// monotonic, the skip-line entries form one contiguous middle run, found by two binary searches.
/// Empty slices are returned as-is; the `TextAnnotations` adders ignore them.
fn split_skipping_line<'a, T>(
    layer: &'a [T],
    char_idx_of: impl Fn(&T) -> usize,
    text: RopeSlice,
    skip_line: Option<usize>,
) -> [&'a [T]; 2] {
    match skip_line {
        None => [layer, &[]],
        Some(line) => {
            let lo = layer.partition_point(|a| text.char_to_line(char_idx_of(a)) < line);
            let hi = layer.partition_point(|a| text.char_to_line(char_idx_of(a)) <= line);
            [&layer[..lo], &layer[hi..]]
        }
    }
}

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
    fn line_backgrounds_cover_the_spanned_doc_lines() {
        // line 0: "# h", line 1: "```", line 2: "code", line 3: "```", line 4: "after"
        let rope = Rope::from_str("# h\n```\ncode\n```\nafter\n");
        let text = rope.slice(..);
        // byte 4 = start of line 1 ('`'); byte 17 = start of line 4 ("after"), i.e. one past the
        // block's trailing newline (the exclusive end tree-sitter reports). The background must
        // still stop at line 3, not spill onto line 4.
        let set = DecorationSet::new(vec![PluginDecoration::LineBackground {
            start_byte: 4,
            end_byte: 17,
            scope: "ui.background".to_string(),
        }]);
        assert_eq!(
            set.line_background_line_ranges(text),
            vec![(1..=3, "ui.background")]
        );
    }

    #[test]
    fn resolve_groups_by_scope_and_converts_bytes() {
        // "café" = 5 bytes / 4 chars, so byte 6 (line 2) resolves to char 5.
        let rope = Rope::from_str("café\n# x");
        let text = rope.slice(..);
        let mut store = Store::default();
        store.insert(
            "ns".into(),
            DecorationSet::new(vec![
                PluginDecoration::Overlay {
                    byte: 6,
                    replacement: "H".into(),
                    scope: Some("markup.heading.1".into()),
                },
                PluginDecoration::InlineText {
                    byte: 6,
                    text: "»".into(),
                    scope: Some("markup.heading.1".into()),
                },
                // RangeHighlight is ignored by resolve (STEP 1 path).
                rh(0, 4, "ignored"),
            ]),
        );
        let resolved = resolve_annotations(&store, text);
        assert_eq!(resolved.overlays.len(), 1);
        assert_eq!(resolved.overlays[0].0.as_deref(), Some("markup.heading.1"));
        assert_eq!(resolved.overlays[0].1[0].char_idx, 5);
        assert_eq!(resolved.inline.len(), 1);
        assert_eq!(resolved.inline[0].1[0].char_idx, 5);
    }

    #[test]
    fn empty_overlay_replacement_is_dropped() {
        // A zero-width overlay would panic `grapheme_width` at render — resolve must drop it.
        let rope = Rope::from_str("## x");
        let text = rope.slice(..);
        let mut store = Store::default();
        store.insert(
            "ns".into(),
            DecorationSet::new(vec![
                PluginDecoration::Overlay {
                    byte: 0,
                    replacement: "H".into(),
                    scope: None,
                },
                PluginDecoration::Overlay {
                    byte: 1,
                    replacement: "".into(), // dropped
                    scope: None,
                },
            ]),
        );
        let resolved = resolve_annotations(&store, text);
        assert_eq!(resolved.overlays.len(), 1);
        let chars: Vec<usize> = resolved.overlays[0].1.iter().map(|o| o.char_idx).collect();
        assert_eq!(chars, vec![0], "the empty-replacement overlay is not materialized");
    }

    #[test]
    fn split_skipping_line_excludes_cursor_line_run() {
        let rope = Rope::from_str("aaa\nbbb\nccc\n");
        let text = rope.slice(..);
        // one overlay per line: char 0 (line 0), char 4 (line 1), char 8 (line 2).
        let ovs = vec![Overlay::new(0, "x"), Overlay::new(4, "y"), Overlay::new(8, "z")];

        let kept: Vec<usize> = split_skipping_line(&ovs, |o| o.char_idx, text, Some(1))
            .iter()
            .flat_map(|s| s.iter())
            .map(|o| o.char_idx)
            .collect();
        assert_eq!(kept, vec![0, 8], "the cursor line's overlay is dropped");

        let kept: Vec<usize> = split_skipping_line(&ovs, |o| o.char_idx, text, None)
            .iter()
            .flat_map(|s| s.iter())
            .map(|o| o.char_idx)
            .collect();
        assert_eq!(kept, vec![0, 4, 8], "no skip line keeps everything");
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
