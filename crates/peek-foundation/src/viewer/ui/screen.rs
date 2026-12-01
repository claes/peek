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
}

impl CachedRow {
    fn update(&mut self, source: &str, cols: usize) {
        if self.source != source || self.cols != cols {
            self.line = screen_text::line(&super::truncate_ansi(source, cols));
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
                terminal
                    .draw(|frame| render_frame(frame, &self.lines, &self.status.line, encoded))?;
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
}
