//! Final interactive output through Ratatui. Text conversion and native
//! encoding are cached separately; modes never own protocol state.

use std::io;

use anyhow::Result;
use peek_theme::StyleMode;
use ratatui::Terminal;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui_crossterm::CrosstermBackend;

use super::screen_graphics::Graphics;
use super::screen_text;
use crate::viewer::image_render::{BitmapFrame, GraphicsCapabilities};

#[derive(Default)]
pub struct ScreenBuffer {
    terminal: Option<Terminal<CrosstermBackend<io::Stdout>>>,
    lines: Vec<CachedRow>,
    status: CachedRow,
    graphics: Graphics,
    force_redraw: bool,
    encoding_failed: bool,
}

#[derive(Default)]
struct CachedRow {
    source: String,
    line: Line<'static>,
    cols: usize,
    links: Vec<screen_text::LinkRange>,
}

impl CachedRow {
    fn update(&mut self, source: &str, cols: usize) {
        if self.source != source || self.cols != cols {
            (self.line, self.links) = screen_text::linked_line(&super::truncate_ansi(source, cols));
            self.cols = cols;
            self.source.clear();
            self.source.push_str(source);
        }
    }
}

impl ScreenBuffer {
    pub fn new() -> Self {
        Self {
            force_redraw: true,
            ..Default::default()
        }
    }

    pub fn initialize_graphics(&mut self, style: StyleMode) {
        self.graphics.initialize(style);
    }

    pub fn capabilities(&self) -> GraphicsCapabilities {
        self.graphics.capabilities
    }

    pub fn recover_encoding_failure(&mut self) -> bool {
        if !std::mem::take(&mut self.encoding_failed) {
            return false;
        }
        self.graphics.clear();
        self.graphics.capabilities = Default::default();
        self.invalidate();
        true
    }

    pub fn invalidate(&mut self) {
        self.force_redraw = true;
        if let Ok(size) = crossterm::terminal::window_size()
            && size.columns > 0
            && size.rows > 0
            && size.width > 0
            && size.height > 0
        {
            self.graphics.capabilities.cell_width = size.width / size.columns;
            self.graphics.capabilities.cell_height = size.height / size.rows;
        }
    }

    pub fn draw(
        &mut self,
        lines: &[String],
        bitmap: Option<&BitmapFrame>,
        status: &str,
    ) -> Result<()> {
        if self.terminal.is_none() {
            self.terminal = Some(Terminal::new(CrosstermBackend::new(io::stdout()))?);
        }
        if let Err(error) = self.graphics.prepare(bitmap) {
            self.encoding_failed = true;
            return Err(error);
        }
        let cols = super::terminal_cols();
        self.lines.resize_with(lines.len(), CachedRow::default);
        for (cache, source) in self.lines.iter_mut().zip(lines) {
            cache.update(source, cols);
        }
        self.status.update(status, cols);
        if let Some(terminal) = &mut self.terminal {
            let synchronized = self.graphics.needs_synchronized_update();
            let _timing = crate::viewer::profile::PdfTimer::start("terminal_write");
            super::screen_sync::draw(&mut io::stdout(), synchronized, |out| {
                if std::mem::take(&mut self.force_redraw) {
                    terminal.clear()?;
                }
                let encoded = self.graphics.encoded.as_ref();
                let result = terminal
                    .draw(|frame| render_frame(frame, &self.lines, &self.status.line, encoded));
                let cleanup = if self.lines.iter().any(|row| !row.links.is_empty()) {
                    std::io::Write::write_all(out, peek_theme::hyperlink::CLOSE_LINK.as_bytes())
                } else {
                    Ok(())
                };
                result?;
                cleanup?;
                self.graphics.finish_frame(out)?;
                Ok(())
            })?;
        }
        Ok(())
    }
}

fn render_frame(
    frame: &mut ratatui::Frame,
    lines: &[CachedRow],
    status: &Line<'_>,
    encoded: Option<&super::screen_graphics::Encoded>,
) {
    let area = frame.area();
    let rows = area.height.saturating_sub(1);
    for (row, cached) in lines.iter().take(rows as usize).enumerate() {
        frame.render_widget(
            &cached.line,
            Rect::new(area.x, area.y + row as u16, area.width, 1),
        );
    }
    if let Some(encoded) = encoded {
        let rect = Rect::new(
            area.x,
            area.y,
            encoded.frame.cols.min(area.width),
            encoded.frame.rows.min(rows),
        );
        if !rect.is_empty() {
            encoded.render(frame, rect);
        }
    }
    if area.height > 0 {
        frame.render_widget(status, Rect::new(area.x, area.bottom() - 1, area.width, 1));
    }
    let graphics_rect = encoded.map(|encoded| {
        Rect::new(
            area.x,
            area.y,
            encoded.frame.cols.min(area.width),
            encoded.frame.rows.min(rows),
        )
    });
    decorate_links(
        frame.buffer_mut(),
        lines,
        area,
        graphics_rect,
        8 * 1024 * 1024,
    );
}

/// Encode only leading grapheme cells. ForcedWidth keeps control bytes out of
/// Ratatui's diff geometry; each cell closes its link before the backend moves.
fn decorate_links(
    buffer: &mut ratatui::buffer::Buffer,
    lines: &[CachedRow],
    area: Rect,
    graphics: Option<Rect>,
    mut budget: usize,
) {
    use std::num::NonZeroU16;

    use peek_theme::hyperlink::CLOSE_LINK;
    use ratatui::buffer::CellDiffOption;

    for (row, cached) in lines
        .iter()
        .take(area.height.saturating_sub(1) as usize)
        .enumerate()
    {
        if cached.links.is_empty() {
            continue;
        }
        let y = area.y + row as u16;
        let mut ranges = cached.links.iter().peekable();
        let mut x = 0usize;
        while x < area.width as usize {
            let pos = (area.x + x as u16, y);
            if let Some(rect) = graphics
                && rect.contains(pos.into())
            {
                x = (rect.right() - area.x) as usize;
                continue;
            }
            while ranges.peek().is_some_and(|r| r.end <= x) {
                ranges.next();
            }
            let Some(range) = ranges.peek() else {
                break;
            };
            let cell = &mut buffer[pos];
            let width = unicode_width::UnicodeWidthStr::width(cell.symbol()).max(1);
            if range.start <= x
                && x < range.end
                && x + width <= range.end
                && x + width <= area.width as usize
            {
                let cost = range.link.encoded_len() + cell.symbol().len() + CLOSE_LINK.len();
                if cost > budget {
                    return;
                }
                budget -= cost;
                let mut symbol = String::with_capacity(cost);
                range.link.write_open(&mut symbol);
                symbol.push_str(cell.symbol());
                symbol.push_str(CLOSE_LINK);
                cell.set_symbol(&symbol);
                if let Some(width) = NonZeroU16::new(width as u16) {
                    cell.set_diff_option(CellDiffOption::ForcedWidth(width));
                }
            }
            x += width;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ratatui::backend::TestBackend;

    use super::*;
    use crate::viewer::image_render::ImageMode;

    #[test]
    fn text_cache_clips_before_conversion_and_rebuilds_on_resize() {
        let mut row = CachedRow::default();
        row.update("\x1b[31m界long", 3);
        assert_eq!(row.line.width(), 3);
        row.update("\x1b[31m界long", 6);
        assert_eq!(row.line.width(), 6);
        assert_eq!(row.line.spans[0].style.fg, Some(ratatui::style::Color::Red));
    }

    #[test]
    fn kitty_slice_changes_rows_without_transmitting_pixels_or_overwriting_status() {
        let bitmap = BitmapFrame {
            rgba: Arc::from([255u8; 12]),
            width: 1,
            height: 3,
            cols: 2,
            rows: 2,
            source_rows: 3,
            row_offset: 0,
            protocol: ImageMode::Kitty,
        };
        let mut graphics = Graphics::default();
        graphics.prepare(Some(&bitmap)).expect("encode");
        let mut terminal = Terminal::new(TestBackend::new(5, 3)).expect("terminal");
        terminal
            .draw(|f| render_frame(f, &[], &Line::from("status"), graphics.encoded.as_ref()))
            .expect("first draw");
        assert!(terminal.backend().buffer()[(0, 0)].symbol().contains("a=T"));
        let first = terminal.backend().buffer()[(0, 0)].symbol().to_owned();
        graphics
            .prepare(Some(&BitmapFrame {
                row_offset: 1,
                ..bitmap
            }))
            .expect("pan");
        terminal
            .draw(|f| render_frame(f, &[], &Line::from("status"), graphics.encoded.as_ref()))
            .expect("pan draw");
        let buffer = terminal.backend().buffer();
        assert!(!buffer[(0, 0)].symbol().contains("a=T"));
        assert!(buffer[(0, 0)].symbol().contains("p=1,c=2,r=3"));
        assert_ne!(buffer[(0, 0)].symbol(), first);
        assert_eq!(buffer[(0, 2)].symbol(), "s");
        assert_eq!(
            buffer[(0, 0)].underline_color,
            ratatui::style::Color::Rgb(0, 0, 1)
        );
        graphics.encoded = None;
    }

    #[test]
    fn status_redraw_does_not_retransmit_and_text_replaces_graphics() {
        for mode in [ImageMode::Kitty, ImageMode::Sixel, ImageMode::Iterm2] {
            let bitmap = BitmapFrame {
                rgba: Arc::from([255, 0, 0, 255]),
                width: 1,
                height: 1,
                cols: 2,
                rows: 2,
                source_rows: 2,
                row_offset: 0,
                protocol: mode,
            };
            let mut graphics = Graphics::default();
            graphics.prepare(Some(&bitmap)).expect("encode");
            let mut terminal = Terminal::new(TestBackend::new(5, 3)).expect("terminal");
            terminal
                .draw(|f| render_frame(f, &[], &Line::from("first"), graphics.encoded.as_ref()))
                .expect("draw");
            // The first Kitty draw also transmits its pixels. Let the
            // second frame replace that cell with its reusable placeholder.
            terminal
                .draw(|f| render_frame(f, &[], &Line::from("first"), graphics.encoded.as_ref()))
                .expect("reuse");
            let before = terminal.backend().buffer().clone();
            if mode == ImageMode::Kitty {
                assert!(before[(0, 0)].symbol().contains("p=1,c=2,r=2"));
                for y in 0..2 {
                    for x in 0..2 {
                        assert_eq!(
                            before[(x, y)].underline_color,
                            ratatui::style::Color::Rgb(0, 0, 1)
                        );
                    }
                }
            }
            terminal
                .draw(|f| render_frame(f, &[], &Line::from("next"), graphics.encoded.as_ref()))
                .expect("status");
            let after = terminal.backend().buffer();
            assert!(
                before.diff(after).iter().all(|(_, y, _)| *y == 2),
                "{mode:?}: changed image on status update"
            );
            let mut row = CachedRow::default();
            row.update("text", 5);
            terminal
                .draw(|f| render_frame(f, &[row], &Line::from("done"), None))
                .expect("text");
            assert_eq!(terminal.backend().buffer()[(0, 0)].symbol(), "t");
            assert_eq!(terminal.backend().buffer()[(0, 1)].symbol(), " ");
            // Unit tests must not send deletion commands to their stdout.
            graphics.encoded = None;
        }
    }

    fn linked_row(uri: &str, label: &str) -> CachedRow {
        let mut text = String::new();
        peek_theme::hyperlink::Hyperlink::new(uri, "same-id")
            .unwrap()
            .write_open(&mut text);
        text.push_str(label);
        text.push_str(peek_theme::hyperlink::CLOSE_LINK);
        let mut row = CachedRow::default();
        row.update(&text, 20);
        row
    }

    #[test]
    fn hyperlink_cells_diff_on_uri_change_and_clear_on_removal() {
        let mut terminal = Terminal::new(TestBackend::new(12, 3)).unwrap();
        let row = linked_row("https://first", "界e\u{301}👩‍💻 ");
        assert_eq!(row.line.width(), 6);
        terminal
            .draw(|f| render_frame(f, &[row], &Line::from("status"), None))
            .unwrap();
        let first = terminal.backend().buffer().clone();
        assert!(first[(0, 0)].symbol().contains("https://first"));
        assert_eq!(
            first[(0, 0)].diff_option,
            ratatui::buffer::CellDiffOption::ForcedWidth(std::num::NonZeroU16::new(2).unwrap())
        );
        assert_eq!(first[(1, 0)].symbol(), " ");
        assert!(first[(2, 0)].symbol().contains("e\u{301}"));
        assert!(first[(3, 0)].symbol().contains("👩‍💻"));
        assert!(first[(5, 0)].symbol().contains("https://first"));
        assert_eq!(first[(6, 0)].symbol(), " ");
        assert_eq!(first[(0, 2)].symbol(), "s");
        let row = linked_row("https://second", "界e\u{301}👩‍💻 ");
        terminal
            .draw(|f| render_frame(f, &[row], &Line::from("status"), None))
            .unwrap();
        let changed = terminal.backend().buffer().clone();
        assert!(!first.diff(&changed).is_empty());
        assert!(changed[(0, 0)].symbol().contains("https://second"));
        let mut plain = CachedRow::default();
        plain.update("x", 12);
        terminal
            .draw(|f| render_frame(f, &[plain], &Line::from("status"), None))
            .unwrap();
        let clear = terminal.backend().buffer();
        assert_eq!(clear[(0, 0)].symbol(), "x");
        assert_eq!(clear[(1, 0)].symbol(), " ");
        assert!(
            clear
                .content
                .iter()
                .all(|c| !c.symbol().contains("\x1b]8;"))
        );
    }

    #[test]
    fn hyperlink_budget_and_graphics_rectangle_exclude_other_cells() {
        let area = Rect::new(0, 0, 6, 3);
        let rows = [
            linked_row("file:///tmp/x", "abcdef"),
            linked_row("https://x", "abcdef"),
        ];
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        for (y, row) in rows.iter().enumerate() {
            buffer.set_line(0, y as u16, &row.line, 6);
        }
        buffer[(0, 0)].set_symbol(&"image-protocol".repeat(100));
        let normal = buffer.clone();
        decorate_links(&mut buffer, &rows, area, Some(Rect::new(0, 0, 2, 1)), 1024);
        assert_eq!(buffer[(0, 0)].symbol(), normal[(0, 0)].symbol());
        assert_eq!(buffer[(1, 0)].symbol(), "b");
        assert!(buffer[(2, 0)].symbol().contains("file:///tmp/x"));
        assert!(buffer[(0, 1)].symbol().contains("https://x"));
        let mut normal = normal;
        normal[(0, 0)].set_symbol("a");
        let mut limited = normal.clone();
        let one = rows[0].links[0].link.encoded_len() + 1 + peek_theme::hyperlink::CLOSE_LINK.len();
        decorate_links(&mut limited, &rows, area, None, one);
        assert!(limited[(0, 0)].symbol().contains("\x1b]8;"));
        assert_eq!(limited[(1, 0)].symbol(), "b");
        let mut none = normal.clone();
        decorate_links(&mut none, &rows, area, None, 0);
        assert_eq!(normal, none);
        assert!(!limited.diff(&none).is_empty());
    }

    #[test]
    fn captured_crossterm_output_closes_each_link_and_keeps_native_cursor_geometry() {
        use ratatui::{TerminalOptions, Viewport};
        #[derive(Clone, Default)]
        struct Capture(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let captured = Capture::default();
        let backend = CrosstermBackend::new(captured.clone());
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 10, 2)),
            },
        )
        .unwrap();
        terminal
            .draw(|f| {
                render_frame(
                    f,
                    &[linked_row("https://example.test/", "界ab")],
                    &Line::from("status"),
                    None,
                )
            })
            .unwrap();
        let bytes = captured.0.borrow();
        let output = String::from_utf8_lossy(&bytes);
        assert!(
            output.contains("https://example.test/\x1b\\界\x1b]8;;\x1b\\"),
            "{output:?}"
        );
        assert_eq!(output.matches("\x1b]8;id=").count(), 3);
        assert_eq!(output.matches(peek_theme::hyperlink::CLOSE_LINK).count(), 3);
    }
}
