use helix_core::doc_formatter::FormattedGrapheme;
use helix_core::graphemes::grapheme_width;
use helix_core::unicode::segmentation::UnicodeSegmentation;
use helix_core::Position;
use helix_view::decorations::VirtualLines;
use helix_view::graphics::Style;
use helix_view::Theme;

use crate::ui::document::{LinePos, TextRenderer};
use crate::ui::text_decorations::Decoration;

/// Draws plugin-contributed virtual lines (`helix_view::decorations::VirtualLines`) into the
/// space reserved by their `LineAnnotation` counterpart.
///
/// Both halves arm on the same anchor — the host line's line-ending grapheme — which keeps the
/// drawing in lockstep with the reservation: `render_virt_lines` is called at the end of every
/// visual line, but only the one whose grapheme stream contained the anchor has reserved rows
/// (soft-wrapped rows have neither reservation nor pending content).
pub struct PluginVirtualLines {
    /// (line-ending-grapheme char idx, resolved entries), sorted ascending.
    hosts: Vec<(usize, Vec<ResolvedVirtualLine>)>,
    idx: usize,
    /// Host index armed by `decorate_grapheme`, drawn by the next `render_virt_lines`.
    pending: Option<usize>,
}

struct ResolvedVirtualLine {
    text: String,
    /// Single grapheme repeated from the end of `text` to the right edge of the text area.
    fill: Option<String>,
    style: Style,
}

impl PluginVirtualLines {
    pub fn new(virtual_lines: &VirtualLines, text_style: Style, theme: &Theme) -> Self {
        let hosts = virtual_lines
            .hosts()
            .iter()
            .map(|(anchor, entries)| {
                let resolved = entries
                    .iter()
                    .map(|entry| ResolvedVirtualLine {
                        text: entry.text.clone(),
                        fill: entry.fill.clone(),
                        // Mirror how the formatter styles virtual-text graphemes: the base text
                        // style patched with the scope's style (unknown scopes degrade to plain).
                        style: match &entry.scope {
                            Some(scope) => match theme.find_highlight(scope) {
                                Some(highlight) => text_style.patch(theme.highlight(highlight)),
                                None => text_style,
                            },
                            None => text_style,
                        },
                    })
                    .collect();
                (*anchor, resolved)
            })
            .collect();
        PluginVirtualLines {
            hosts,
            idx: 0,
            pending: None,
        }
    }

    fn next_anchor(&self) -> usize {
        self.hosts
            .get(self.idx)
            .map_or(usize::MAX, |(anchor, _)| *anchor)
    }
}

impl Decoration for PluginVirtualLines {
    fn reset_pos(&mut self, pos: usize) -> usize {
        self.idx = self.hosts.partition_point(|(anchor, _)| *anchor < pos);
        self.pending = None;
        self.next_anchor()
    }

    fn decorate_grapheme(
        &mut self,
        _renderer: &mut TextRenderer,
        _grapheme: &FormattedGrapheme,
    ) -> usize {
        // The anchor (the host's line-ending grapheme) ends its visual line, so the very next
        // `render_virt_lines` call is the one with our reserved rows.
        self.pending = Some(self.idx);
        self.idx += 1;
        self.next_anchor()
    }

    fn render_virt_lines(
        &mut self,
        renderer: &mut TextRenderer,
        pos: LinePos,
        virt_off: Position,
    ) -> Position {
        let Some(host) = self.pending.take() else {
            return Position::new(0, 0);
        };
        let entries = &self.hosts[host].1;
        let viewport = renderer.viewport;
        let width = viewport.width as usize;

        for (row_off, entry) in entries.iter().enumerate() {
            let row = pos.visual_line as usize + virt_off.row + row_off;
            // The last reserved rows of the last visible line can extend past the viewport.
            if row >= viewport.height as usize {
                break;
            }
            let row = row as u16;
            renderer.set_stringn(viewport.x, row, &entry.text, width, entry.style);
            if let Some(fill) = &entry.fill {
                let fill_width = grapheme_width(fill);
                let text_width: usize = entry.text.graphemes(true).map(grapheme_width).sum();
                if fill_width > 0 && text_width < width {
                    let remaining = width - text_width;
                    let repeated = fill.repeat(remaining.div_ceil(fill_width));
                    renderer.set_stringn(
                        viewport.x + text_width as u16,
                        row,
                        &repeated,
                        remaining,
                        entry.style,
                    );
                }
            }
        }
        // Report the full reserved height (even when clipped by the viewport bottom) so later
        // decorations' offsets keep matching the reservation.
        Position::new(entries.len(), 0)
    }
}
