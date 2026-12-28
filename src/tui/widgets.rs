//! Reusable TUI widgets.
//!
//! The [`PluginBlock`] widget renders a single plugin's data block (a TITLE
//! line followed by formatted rows of [`Line`]s), matching glances'
//! `display_plugin` behavior: a bold title, then the plugin's `msg_curse`
//! lines laid out below it with `space_between_line` gaps to the next plugin.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Widget;

/// A widget that renders a titled block of lines — glances' `display_plugin`.
///
/// Unlike ratatui's `Block` (which draws borders), this renders inline: a
/// title [`Line`] followed by `lines`, exactly as glances composes its curses
/// output. This is the unit of composition for the left sidebar and the
/// per-plugin columns in the top bar.
pub struct PluginBlock<'a> {
    /// The title line (rendered with [`theme::title_style`]).
    title: Line<'a>,
    /// The data lines (rendered with default styling).
    lines: Vec<Line<'a>>,
}

impl<'a> PluginBlock<'a> {
    /// Create a new block from a title string and data lines.
    pub fn new<T: Into<Line<'a>>>(title: T, lines: Vec<Line<'a>>) -> Self {
        Self {
            title: title.into(),
            lines,
        }
    }

    /// Create a new block from a title string (rendered bold via the theme)
    /// and data lines. The title is styled with [`theme::title_style`].
    pub fn with_styled_title(title: &str, lines: Vec<Line<'a>>) -> Self {
        use ratatui::text::Span;

        let title = Line::from(vec![Span::styled(
            title.to_string(),
            crate::tui::theme::title_style(),
        )]);
        Self { title, lines }
    }

    /// Borrow the title line.
    pub fn title(&self) -> &Line<'a> {
        &self.title
    }

    /// Borrow the data lines.
    pub fn lines(&self) -> &[Line<'a>] {
        &self.lines
    }

    /// The number of lines this block will render (title + data lines).
    pub fn line_count(&self) -> usize {
        1 + self.lines.len()
    }
}

impl Widget for PluginBlock<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        // Title on the first line.
        let title_area = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: 1,
        };
        self.title.render(title_area, buf);

        // Data lines below the title.
        for (i, line) in self.lines.into_iter().enumerate() {
            let y = area.y.saturating_add(1 + i as u16);
            if y >= area.bottom() {
                break;
            }
            let line_area = Rect {
                x: area.x,
                y,
                width: area.width,
                height: 1,
            };
            line.render(line_area, buf);
        }
    }
}

/// Render a list of [`PluginBlock`]s vertically, stacked top-to-bottom with a
/// 1-line gap between each (matching glances' `space_between_line = 2`).
///
/// Returns the Y coordinate just below the last rendered block (useful for
/// chaining further renders).
pub fn render_stacked<'a, I>(blocks: I, area: Rect, buf: &mut Buffer) -> u16
where
    I: IntoIterator<Item = PluginBlock<'a>>,
{
    let mut y = area.y;
    for block in blocks {
        if y >= area.bottom() {
            break;
        }
        let block_area = Rect {
            x: area.x,
            y,
            width: area.width,
            height: area.bottom().saturating_sub(y),
        };
        let used = block.line_count() as u16;
        block.render(block_area, buf);
        // Glances uses space_between_line = 2 (one blank line between blocks).
        y = y.saturating_add(used).saturating_add(1);
    }
    y
}

/// Render a list of [`PluginBlock`]s horizontally, left-to-right with a 3-char
/// gap between each (matching glances' `space_between_column = 3`).
///
/// Each block gets an equal share of the available width minus the gaps.
pub fn render_columns<'a, I>(blocks: I, area: Rect, buf: &mut Buffer)
where
    I: IntoIterator<Item = PluginBlock<'a>>,
{
    use ratatui::layout::{Constraint, Layout};

    let blocks: Vec<PluginBlock<'a>> = blocks.into_iter().collect();
    if blocks.is_empty() {
        return;
    }
    let n = blocks.len();
    let gap = 3u16;
    let total_gap = gap.saturating_mul((n - 1) as u16);
    let avail = area.width.saturating_sub(total_gap);
    let each = avail / n as u16;

    let constraints: Vec<Constraint> = (0..n)
        .map(|i| {
            if i == n - 1 {
                Constraint::Min(1)
            } else {
                Constraint::Length(each)
            }
        })
        .collect();

    let chunks = Layout::horizontal(constraints).split(area);

    for (block, chunk) in blocks.into_iter().zip(chunks.iter()) {
        if chunk.width == 0 {
            continue;
        }
        block.render(*chunk, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::text::Line;
    use ratatui::widgets::Widget;

    fn render_to_string(width: u16, height: u16, widget: impl Widget) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        widget.render(area, &mut buf);
        buffer_to_string(&buf, area)
    }

    fn buffer_to_string(buf: &Buffer, area: Rect) -> String {
        let mut s = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                let cell = &buf[(x, y)];
                s.push_str(cell.symbol());
            }
            if y < area.height - 1 {
                s.push('\n');
            }
        }
        s
    }

    #[test]
    fn plugin_block_renders_title_then_lines() {
        let block = PluginBlock::new(
            Line::from("CPU"),
            vec![Line::from("  12.3%  idle 87.7%"), Line::from("  user 5.2%")],
        );
        let s = render_to_string(30, 4, block);
        assert!(s.contains("CPU"));
        assert!(s.contains("12.3%"));
        assert!(s.contains("user 5.2%"));
    }

    #[test]
    fn plugin_block_line_count() {
        let block = PluginBlock::new(
            Line::from("MEM"),
            vec![Line::from("a"), Line::from("b"), Line::from("c")],
        );
        assert_eq!(block.line_count(), 4); // title + 3 lines
    }

    #[test]
    fn plugin_block_styled_title() {
        let block = PluginBlock::with_styled_title("SWAP", vec![Line::from("  0.0%")]);
        assert_eq!(block.line_count(), 2);
        let s = render_to_string(20, 3, block);
        assert!(s.contains("SWAP"));
        assert!(s.contains("0.0%"));
    }

    #[test]
    fn render_stacked_adds_gap() {
        let blocks = vec![
            PluginBlock::new(Line::from("A"), vec![Line::from("a1")]),
            PluginBlock::new(Line::from("B"), vec![Line::from("b1")]),
        ];
        let area = Rect::new(0, 0, 20, 10);
        let mut buf = Buffer::empty(area);
        let end_y = render_stacked(blocks, area, &mut buf);
        // Block A: title + 1 line = 2, +1 gap → y=3
        // Block B: title + 1 line = 2 → y=5
        assert_eq!(end_y, 6);
        // Title "A" at y=0
        assert_eq!(buf[(0, 0)].symbol(), "A");
        // Data line "a1" at y=1 — check both chars
        assert_eq!(buf[(0, 1)].symbol(), "a");
        assert_eq!(buf[(1, 1)].symbol(), "1");
        // Gap at y=2 (blank)
        assert_eq!(buf[(0, 2)].symbol(), " ");
        // Title "B" at y=3
        assert_eq!(buf[(0, 3)].symbol(), "B");
        // Data "b1" at y=4
        assert_eq!(buf[(0, 4)].symbol(), "b");
        assert_eq!(buf[(1, 4)].symbol(), "1");
    }
}
