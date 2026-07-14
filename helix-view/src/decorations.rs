//! Generic, plugin-facing decoration channel.
//!
//! This module is deliberately **Steel-agnostic** and always compiled — it is the general
//! "a plugin may contribute decorations to a document" capability, not a markdown feature.
//! The Steel setters that fill the store live behind the `steel` feature in
//! `helix-term/.../engine/steel/mod.rs`.
//!
//! Boundary convention: decorations carry **byte** offsets (what tree-sitter natively emits).
//! Byte->char conversion happens here, against the rope as it is when the store is set — so no
//! rope conversion primitive is needed on the plugin side.
//!
//! That resolution is a *cache*, and a plugin's recompute is asynchronous (the Steel hook for
//! `DocumentDidChange` is a dispatched job), so the rope can move ahead of it: renders do land
//! between an edit and the store that answers it. The cache is therefore remapped through each
//! transaction — see [`ResolvedAnnotations::update_positions`] — exactly as `Document::apply_impl`
//! already does for diagnostics, inlay hints, and document highlights.

use std::collections::HashMap;
use std::ops::{Range, RangeInclusive};

use helix_core::doc_formatter::FormattedGrapheme;
use helix_core::line_ending::line_end_char_index;
use helix_core::syntax::OverlayHighlights;
use helix_core::text_annotations::{InlineAnnotation, LineAnnotation, Overlay, TextAnnotations};
use helix_core::{Assoc, ChangeSet, Position, RopeSlice};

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
    /// `replacement` is a single grapheme, or the empty string to **conceal**: the document
    /// formatter removes the covered grapheme from the visual output entirely (zero width),
    /// shifting the rest of the line left. Line endings cannot be concealed. The cursor line's
    /// read-time anti-conceal keeps concealed text editable in place.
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
    /// A whole **virtual line** rendered above or below the document line containing `byte` —
    /// for horizontal rules, table top/bottom borders, block over/underlines, etc. The line shows
    /// `text` (styled with `scope`) starting at the left edge of the text area; `fill`, when
    /// given, is a single grapheme repeated from the end of `text` to the right edge.
    ///
    /// Reserved through the [`LineAnnotation`] machinery (the same one inline diagnostics use),
    /// so vertical motions and screen-coordinate lookups account for it automatically. An `above`
    /// line on document line 0 has no line to hang below and is dropped; a `below` line on a
    /// final line without a trailing line break is likewise not rendered (the formatter only
    /// reserves virtual lines at line-ending graphemes).
    ///
    /// There is deliberately **no** cursor-line anti-conceal: virtual lines hide nothing, and
    /// dropping them on cursor moves would make the document jump vertically.
    VirtualLine {
        byte: usize,
        text: String,
        scope: Option<String>,
        fill: Option<String>,
        above: bool,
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

    /// Remap every resolved char index through `changes`, so the cache keeps pointing at the text
    /// it was resolved against once that text moves. Called for every transaction; the plugin's
    /// own recompute replaces these wholesale a moment later (see the module docs).
    ///
    /// `Assoc::After` keeps an annotation with the grapheme it decorates when text is inserted at
    /// its index, matching the inlay-hint remap.
    pub fn update_positions(&mut self, changes: &ChangeSet) {
        for (_, layer) in self.inline.iter_mut() {
            changes.update_positions(layer.iter_mut().map(|a| (&mut a.char_idx, Assoc::After)));
        }
        for (_, layer) in self.overlays.iter_mut() {
            changes.update_positions(layer.iter_mut().map(|o| (&mut o.char_idx, Assoc::After)));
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
                    // An empty replacement conceals its grapheme (zero width; see `Overlay`).
                    let char_idx = text.byte_to_char((*byte).min(len_bytes));
                    push_grouped(&mut overlays, scope, Overlay::new(char_idx, replacement.as_str()));
                }
                // Not inline/overlay annotations — read via other paths in EditorView.
                PluginDecoration::RangeHighlight { .. }
                | PluginDecoration::LineBackground { .. }
                | PluginDecoration::VirtualLine { .. } => {}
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

/// The renderable content of one virtual line (see [`PluginDecoration::VirtualLine`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualLineEntry {
    pub text: String,
    pub scope: Option<String>,
    /// Single grapheme repeated from the end of `text` to the right edge of the text area.
    pub fill: Option<String>,
}

/// Virtual lines materialized from a whole [`Store`], grouped under the document line whose
/// trailing space hosts them: an `above` line of line `L` renders in the space *below* line
/// `L - 1` (the formatter can only reserve lines at a line ending), after any `below` lines of
/// `L - 1` — so the visual order is: line, its belows, the next line's aboves, next line.
///
/// Each host is keyed by the **char index of its line-ending grapheme** — the anchor at which
/// both the space reservation ([`VirtualLinesAnnotation`]) and the renderer's decoration hook
/// fire, which is what keeps them in lockstep: soft-wrapped visual lines pass neither.
#[derive(Debug, Default)]
pub struct VirtualLines {
    /// (line-ending-grapheme char idx, entries), sorted ascending, one per host line.
    hosts: Vec<(usize, Vec<VirtualLineEntry>)>,
}

impl VirtualLines {
    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    /// The reservation half: a [`LineAnnotation`] for [`TextAnnotations`], owning just the
    /// per-anchor line counts. Rebuilt per traversal (it is stateful).
    pub fn annotation(&self) -> Box<dyn LineAnnotation> {
        Box::new(VirtualLinesAnnotation {
            counts: self
                .hosts
                .iter()
                .map(|(anchor, entries)| (*anchor, entries.len()))
                .collect(),
            idx: 0,
            pending: 0,
        })
    }

    /// The drawing half's data: `(anchor char idx, entries)` per host line, sorted ascending.
    pub fn hosts(&self) -> &[(usize, Vec<VirtualLineEntry>)] {
        &self.hosts
    }

    /// Remap every host anchor onto `text` (already advanced by `changes`), the virtual-line half
    /// of [`ResolvedAnnotations::update_positions`] — keeping reservation and drawing (which both
    /// read these anchors) on the same text as each other and as the rope.
    ///
    /// Mapping a position through the changeset is not enough on its own: an anchor whose line
    /// ending was itself deleted maps to the deletion point, mid-line, and a host is by definition
    /// keyed by *its line's* ending grapheme. So each mapped anchor is re-snapped to the line
    /// ending it now falls on, which restores the invariant and collapses hosts whose lines have
    /// merged.
    pub fn update_positions(&mut self, changes: &ChangeSet, text: RopeSlice) {
        changes.update_positions(
            self.hosts
                .iter_mut()
                .map(|(anchor, _)| (&mut *anchor, Assoc::After)),
        );
        for (anchor, _) in self.hosts.iter_mut() {
            *anchor = line_end_char_index(&text, text.char_to_line(*anchor));
        }
        // Snapping is monotonic, so the list stays sorted — but hosts whose lines merged now share
        // an anchor. `VirtualLinesAnnotation` fires once per anchor, so merge them to preserve its
        // one-entry-per-anchor invariant.
        self.hosts.dedup_by(|(anchor, entries), (kept, kept_entries)| {
            if anchor == kept {
                kept_entries.append(entries);
                true
            } else {
                false
            }
        });
    }
}

/// Materialize every namespace's `VirtualLine` decorations. Group order under one host:
/// `below` lines of the host, then `above` lines of the next line; namespaces in sorted order
/// within each group (matching [`resolve_annotations`]'s determinism).
pub fn resolve_virtual_lines(store: &Store, text: RopeSlice) -> VirtualLines {
    let len_bytes = text.len_bytes();
    // (host line, group) -> entries; group 0 = belows of host, 1 = aboves of host + 1.
    let mut grouped: Vec<((usize, u8), Vec<VirtualLineEntry>)> = Vec::new();

    let mut namespaces: Vec<&String> = store.keys().collect();
    namespaces.sort();
    for namespace in namespaces {
        for deco in &store[namespace].decorations {
            if let PluginDecoration::VirtualLine {
                byte,
                text: t,
                scope,
                fill,
                above,
            } = deco
            {
                let line = text.char_to_line(text.byte_to_char((*byte).min(len_bytes)));
                let key = match (above, line) {
                    // An `above` on line 0 has no previous line to hang below.
                    (true, 0) => continue,
                    (true, _) => (line - 1, 1),
                    (false, _) => (line, 0),
                };
                let entry = VirtualLineEntry {
                    text: t.clone(),
                    scope: scope.clone(),
                    fill: fill.clone(),
                };
                match grouped.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, entries)) => entries.push(entry),
                    None => grouped.push((key, vec![entry])),
                }
            }
        }
    }

    grouped.sort_by_key(|((line, group), _)| (*line, *group));
    let mut hosts: Vec<(usize, Vec<VirtualLineEntry>)> = Vec::new();
    for ((line, _), entries) in grouped {
        let anchor = line_end_char_index(&text, line);
        match hosts.last_mut() {
            Some((last_anchor, last_entries)) if *last_anchor == anchor => {
                last_entries.extend(entries)
            }
            _ => hosts.push((anchor, entries)),
        }
    }
    VirtualLines { hosts }
}

/// Reserves the vertical space for [`VirtualLines`] during document formatting. Space is
/// requested only at a host's line-ending grapheme (`process_anchor` arms it, the next
/// `insert_virtual_lines` — the end of that same visual line — consumes it), so soft-wrapped
/// visual lines and a final line without a trailing line break reserve nothing.
struct VirtualLinesAnnotation {
    /// (line-ending-grapheme char idx, line count), sorted ascending.
    counts: Vec<(usize, usize)>,
    idx: usize,
    pending: usize,
}

impl LineAnnotation for VirtualLinesAnnotation {
    fn reset_pos(&mut self, char_idx: usize) -> usize {
        self.idx = self.counts.partition_point(|(anchor, _)| *anchor < char_idx);
        self.pending = 0;
        self.counts
            .get(self.idx)
            .map_or(usize::MAX, |(anchor, _)| *anchor)
    }

    fn process_anchor(&mut self, _grapheme: &FormattedGrapheme) -> usize {
        self.pending = self.counts[self.idx].1;
        self.idx += 1;
        self.counts
            .get(self.idx)
            .map_or(usize::MAX, |(anchor, _)| *anchor)
    }

    fn insert_virtual_lines(
        &mut self,
        _line_end_char_idx: usize,
        _line_end_visual_pos: Position,
        _doc_line: usize,
    ) -> Position {
        Position::new(std::mem::take(&mut self.pending), 0)
    }
}

/// Split a `char_idx`-sorted layer into the (at most) two contiguous runs that do **not** fall on
/// `skip_line`, for read-time anti-conceal. Because the layer is sorted and `char_to_line` is
/// monotonic, the skip-line entries form one contiguous middle run, found by two binary searches.
/// Empty slices are returned as-is; the `TextAnnotations` adders ignore them.
///
/// Indices are clamped to the rope: `update_positions` should already keep them in bounds, but
/// this runs on every frame of every render, and `char_to_line` *panics* out of bounds — a
/// belt-and-braces clamp costs one comparison and downgrades any future desync (a store resolved
/// against a rope that has since moved) from a crash mid-edit to a stale decoration. An index past
/// the end simply never matches a grapheme during formatting, so it renders nothing.
fn split_skipping_line<'a, T>(
    layer: &'a [T],
    char_idx_of: impl Fn(&T) -> usize,
    text: RopeSlice,
    skip_line: Option<usize>,
) -> [&'a [T]; 2] {
    match skip_line {
        None => [layer, &[]],
        Some(line) => {
            let len_chars = text.len_chars();
            let line_of = |a: &T| text.char_to_line(char_idx_of(a).min(len_chars));
            let lo = layer.partition_point(|a| line_of(a) < line);
            let hi = layer.partition_point(|a| line_of(a) <= line);
            [&layer[..lo], &layer[hi..]]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helix_core::{Rope, Transaction};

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
    fn empty_overlay_replacement_conceals() {
        // An empty replacement is kept: the document formatter treats it as zero-width conceal.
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
                    replacement: "".into(), // conceals the second `#`
                    scope: None,
                },
            ]),
        );
        let resolved = resolve_annotations(&store, text);
        assert_eq!(resolved.overlays.len(), 1);
        let entries: Vec<(usize, &str)> = resolved.overlays[0]
            .1
            .iter()
            .map(|o| (o.char_idx, o.grapheme.as_ref()))
            .collect();
        assert_eq!(entries, vec![(0, "H"), (1, "")]);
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

    fn ov(byte: usize) -> PluginDecoration {
        PluginDecoration::Overlay {
            byte,
            replacement: "•".to_string(),
            scope: None,
        }
    }

    fn overlay_indices(anns: &ResolvedAnnotations) -> Vec<usize> {
        anns.overlays
            .iter()
            .flat_map(|(_, layer)| layer.iter().map(|o| o.char_idx))
            .collect()
    }

    /// The resolved cache is read by renders that land before the plugin's (async) recompute, so
    /// it has to ride each transaction the way inlay hints do.
    #[test]
    fn update_positions_tracks_edits_before_the_annotation() {
        let rope = Rope::from_str("aaaa\nbbbb\ncccc\n");
        let mut store = Store::default();
        store.insert("ns".into(), DecorationSet::new(vec![ov(0), ov(5), ov(10)]));
        let mut anns = resolve_annotations(&store, rope.slice(..));
        assert_eq!(overlay_indices(&anns), vec![0, 5, 10]);

        // Insert 2 chars at the start of line 1: annotations at/after it shift right, the one
        // before it stays put.
        let t = Transaction::change(&rope, vec![(5, 5, Some("xy".into()))].into_iter());
        anns.update_positions(t.changes());
        assert_eq!(overlay_indices(&anns), vec![0, 7, 12]);
    }

    #[test]
    fn update_positions_collapses_annotations_in_deleted_text() {
        let rope = Rope::from_str("aaaa\nbbbb\ncccc\n");
        let mut store = Store::default();
        store.insert("ns".into(), DecorationSet::new(vec![ov(0), ov(7), ov(10)]));
        let mut anns = resolve_annotations(&store, rope.slice(..));

        // Delete chars 5..10 (line 1 + its newline). The annotation inside the deletion collapses
        // onto the deletion point; the later one is pulled back by the 5 removed chars.
        let t = Transaction::change(&rope, vec![(5, 10, None)].into_iter());
        anns.update_positions(t.changes());
        assert_eq!(overlay_indices(&anns), vec![0, 5, 5]);
        // Every index is now in bounds of the shortened rope — the panic this guards against.
        assert!(overlay_indices(&anns).iter().all(|i| *i <= 10));
    }

    /// Belt-and-braces: even a cache that never saw the transaction must not take the editor down.
    #[test]
    fn read_path_does_not_panic_on_indices_past_the_end() {
        let rope = Rope::from_str("aaaa\nbbbb\ncccc\n");
        let mut store = Store::default();
        store.insert("ns".into(), DecorationSet::new(vec![ov(0), ov(10)]));
        let anns = resolve_annotations(&store, rope.slice(..));

        let shrunk = Rope::from_str("aa\n");
        let mut annotations = TextAnnotations::default();
        anns.add_to(&mut annotations, shrunk.slice(..), None, Some(0));
    }

    #[test]
    fn virtual_line_anchors_merge_when_their_line_break_is_deleted() {
        let rope = Rope::from_str("aa\nbb\ncc\n");
        let mut store = Store::default();
        store.insert(
            "ns".into(),
            DecorationSet::new(vec![vline(0, "below-a", false), vline(3, "below-b", false)]),
        );
        let mut vl = resolve_virtual_lines(&store, rope.slice(..));
        assert_eq!(
            vline_texts(&vl),
            vec![(2, vec!["below-a"]), (5, vec!["below-b"])]
        );

        // Delete the newline at char 2, joining lines 0 and 1 into "aabb\n" (ending at char 4).
        // Line 0's anchor was that newline: it must re-snap to the merged line's ending rather
        // than sit mid-line, and both hosts must merge — the reservation fires once per anchor.
        let rope = Rope::from_str("aabb\ncc\n");
        let t = Transaction::change(&Rope::from_str("aa\nbb\ncc\n"), vec![(2, 3, None)].into_iter());
        vl.update_positions(t.changes(), rope.slice(..));
        assert_eq!(vline_texts(&vl), vec![(4, vec!["below-a", "below-b"])]);
    }

    fn vline(byte: usize, text: &str, above: bool) -> PluginDecoration {
        PluginDecoration::VirtualLine {
            byte,
            text: text.to_string(),
            scope: None,
            fill: None,
            above,
        }
    }

    fn vline_texts(vl: &VirtualLines) -> Vec<(usize, Vec<&str>)> {
        vl.hosts()
            .iter()
            .map(|(anchor, entries)| {
                (*anchor, entries.iter().map(|e| e.text.as_str()).collect())
            })
            .collect()
    }

    #[test]
    fn virtual_lines_group_below_then_above_under_one_host() {
        // line 0: "aa\n" (newline at char 2), line 1: "bb\n" (newline at char 5).
        let rope = Rope::from_str("aa\nbb\ncc\n");
        let text = rope.slice(..);
        let mut store = Store::default();
        store.insert(
            "ns".into(),
            DecorationSet::new(vec![
                vline(3, "above-b", true),  // above line 1 -> hosted below line 0
                vline(0, "below-a", false), // below line 0 -> same host
                vline(3, "below-b", false), // below line 1
            ]),
        );
        let vl = resolve_virtual_lines(&store, text);
        // Host line 0 (anchor char 2): its own `below` first, then line 1's `above`.
        assert_eq!(
            vline_texts(&vl),
            vec![(2, vec!["below-a", "above-b"]), (5, vec!["below-b"])]
        );
    }

    #[test]
    fn virtual_line_above_line_zero_is_dropped() {
        let rope = Rope::from_str("aa\nbb\n");
        let text = rope.slice(..);
        let mut store = Store::default();
        store.insert(
            "ns".into(),
            DecorationSet::new(vec![vline(0, "impossible", true)]),
        );
        assert!(resolve_virtual_lines(&store, text).is_empty());
    }

    #[test]
    fn virtual_line_anchor_is_the_line_ending_grapheme() {
        // CRLF: the anchor must be the start of the `\r\n` grapheme (char 2, not 3).
        let rope = Rope::from_str("aa\r\nbb\r\n");
        let text = rope.slice(..);
        let mut store = Store::default();
        store.insert(
            "ns".into(),
            DecorationSet::new(vec![vline(0, "x", false)]),
        );
        assert_eq!(vline_texts(&resolve_virtual_lines(&store, text)), vec![(2, vec!["x"])]);
    }

    #[test]
    fn virtual_line_annotation_reserves_only_at_its_anchor() {
        use helix_core::doc_formatter::{FormattedGrapheme, GraphemeSource};
        use helix_core::graphemes::Grapheme;

        let rope = Rope::from_str("aa\nbb\n");
        let text = rope.slice(..);
        let mut store = Store::default();
        store.insert(
            "ns".into(),
            DecorationSet::new(vec![vline(0, "one", false), vline(0, "two", false)]),
        );
        let vl = resolve_virtual_lines(&store, text);
        let mut annotation = vl.annotation();

        // Traversal from the top: the next anchor is line 0's newline (char 2).
        assert_eq!(annotation.reset_pos(0), 2);
        // A visual line ending before the anchor fires (e.g. soft-wrap) reserves nothing.
        assert_eq!(
            annotation
                .insert_virtual_lines(1, Position::new(0, 0), 0)
                .row,
            0
        );
        // The anchor grapheme arms the reservation; the end of that visual line consumes it.
        let newline = FormattedGrapheme {
            raw: Grapheme::Newline,
            source: GraphemeSource::Document { codepoints: 1 },
            visual_pos: Position::new(0, 2),
            line_idx: 0,
            char_idx: 2,
        };
        assert_eq!(annotation.process_anchor(&newline), usize::MAX);
        assert_eq!(
            annotation
                .insert_virtual_lines(3, Position::new(0, 3), 0)
                .row,
            2
        );
        // Consumed: later visual lines reserve nothing more.
        assert_eq!(
            annotation
                .insert_virtual_lines(6, Position::new(1, 3), 1)
                .row,
            0
        );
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
