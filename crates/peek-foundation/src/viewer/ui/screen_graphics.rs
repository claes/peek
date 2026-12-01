//! Native protocol selection, retained image slices, and deferred upload cleanup. Only this
//! layer knows terminal protocol IDs; readers supply immutable pixels.

use std::io::{self, IsTerminal, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use image::{DynamicImage, RgbaImage};
use peek_theme::StyleMode;
use ratatui::layout::{Rect, Size};
use ratatui::style::Color;
use ratatui_image::Image;
use ratatui_image::picker::ProtocolType;
use ratatui_image::picker::cap_parser::{Parser, QueryStdioOptions, Response};
use ratatui_image::protocol::Protocol;
use ratatui_image::protocol::iterm2::Iterm2;
use ratatui_image::protocol::kitty::Kitty;
use ratatui_image::protocol::sixel::Sixel;
use ratatui_image::sliced::{SignedPosition, SlicedImage, SlicedProtocol};

use crate::viewer::image_render::{BitmapFrame, GraphicsCapabilities, ImageMode};

#[derive(Default)]
pub(super) struct Graphics {
    pub capabilities: GraphicsCapabilities,
    pub encoded: Option<Encoded>,
    retired: Vec<u32>,
    kitty_compression: bool,
}

pub(super) struct Encoded {
    pub frame: BitmapFrame,
    protocol: NativeProtocol,
    kitty_id: Option<u32>,
}

enum NativeProtocol {
    Kitty(SlicedProtocol),
    Other(Protocol),
}

impl Encoded {
    pub fn render(&self, frame: &mut ratatui::Frame, area: Rect) {
        match &self.protocol {
            NativeProtocol::Kitty(protocol) => frame.render_widget(
                SlicedImage::new(
                    protocol,
                    SignedPosition::from((0, -(self.frame.row_offset as i16))),
                ),
                area,
            ),
            NativeProtocol::Other(protocol) => frame.render_widget(Image::new(protocol), area),
        }
        if let Some(id) = self.kitty_id {
            // Underline color encodes the virtual placement ID, not a
            // visible text color. Every placeholder must select our slot.
            for y in area.top()..area.bottom() {
                for x in area.left()..area.right() {
                    if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                        cell.underline_color = Color::Rgb(0, 0, 1);
                    }
                }
            }
            if let Some(cell) = frame.buffer_mut().cell_mut((area.x, area.y)) {
                // Explicit p=1 replaces the same placement on redraw;
                // omitting it would accumulate virtual prototypes.
                let symbol = format!(
                    "{}\x1b_Ga=p,U=1,i={id},p=1,c={},r={},q=2\x1b\\",
                    cell.symbol(),
                    self.frame.cols,
                    self.frame.source_rows
                );
                cell.set_symbol(&symbol);
            }
        }
    }
}

impl Graphics {
    pub fn initialize(&mut self, style: StyleMode) {
        if style == StyleMode::Plain
            || !io::stdout().is_terminal()
            || std::env::var_os("TMUX").is_some()
            || std::env::var_os("STY").is_some()
        {
            return;
        }
        // The library's stdio helper can leave a reader thread behind on
        // timeout. Reuse its wire parser with our synchronous tty deadline.
        let blacklist = std::env::var_os("WEZTERM_EXECUTABLE").is_some()
            || std::env::var_os("KONSOLE_VERSION").is_some();
        let options = QueryStdioOptions {
            kitty_compression: true,
            timeout: Duration::from_millis(120),
            blacklist_protocols: if blacklist {
                vec![ProtocolType::Kitty, ProtocolType::Sixel]
            } else {
                vec![]
            },
            ..Default::default()
        };
        let query = Parser::query(false, options);
        let reply = peek_io::term_query::query_control(query.as_bytes(), |bytes| {
            parse_responses(bytes).contains(&Response::Status)
        })
        .unwrap_or_default();
        self.apply_capabilities(&parse_responses(&reply), blacklist);
    }

    fn apply_capabilities(&mut self, responses: &[Response], blacklist: bool) {
        self.capabilities = capabilities(responses, blacklist);
        self.kitty_compression =
            self.capabilities.kitty && responses.contains(&Response::KittyCompression);
    }

    pub fn prepare(&mut self, bitmap: Option<&BitmapFrame>) -> Result<()> {
        if let Some(frame) = bitmap {
            validate_slice(frame)?;
        }
        if let Some((old, new)) = self.encoded.as_mut().zip(bitmap)
            && old.frame.same_image(new)
        {
            old.frame = new.clone();
            return Ok(());
        }
        // Encoding errors leave the visible upload and its ownership intact.
        let compress = self.capabilities.kitty && self.kitty_compression;
        let next = bitmap.map(|frame| encode(frame, compress)).transpose()?;
        if let Some(old) = self.encoded.take()
            && let Some(id) = old.kitty_id
        {
            self.retired.push(id);
        }
        self.encoded = next;
        Ok(())
    }

    pub fn needs_synchronized_update(&self) -> bool {
        self.encoded.as_ref().is_some_and(|e| e.kitty_id.is_some()) || !self.retired.is_empty()
    }

    /// Retire uploads only after the replacement image or text has been drawn.
    pub fn finish_frame(&mut self, out: &mut impl Write) -> io::Result<()> {
        while let Some(&id) = self.retired.last() {
            delete_kitty(out, id)?;
            self.retired.pop();
        }
        Ok(())
    }

    pub fn clear(&mut self) {
        if let Some(encoded) = self.encoded.take()
            && let Some(id) = encoded.kitty_id
        {
            self.retired.push(id);
        }
        let mut out = io::stdout();
        let _ = self.finish_frame(&mut out);
        let _ = out.flush();
    }
}

impl Drop for Graphics {
    fn drop(&mut self) {
        self.clear();
    }
}

fn parse_responses(bytes: &[u8]) -> Vec<Response> {
    let mut parser = Parser::new();
    bytes
        .iter()
        .flat_map(|b| parser.push(char::from(*b)))
        .collect()
}

fn capabilities(responses: &[Response], blacklist: bool) -> GraphicsCapabilities {
    let mut caps = GraphicsCapabilities {
        kitty: !blacklist && responses.contains(&Response::Kitty),
        sixel: !blacklist && responses.contains(&Response::Sixel),
        // iTerm2 has no interoperable query response; use the same common
        // environment hints as the library's picker fallback.
        iterm2: std::env::var("TERM_PROGRAM").is_ok_and(|s| {
            [
                "iTerm",
                "WezTerm",
                "mintty",
                "vscode",
                "Tabby",
                "Hyper",
                "rio",
                "Bobcat",
                "WarpTerminal",
            ]
            .iter()
            .any(|hint| s.contains(hint))
        }) || std::env::var("LC_TERMINAL").is_ok_and(|s| s.contains("iTerm")),
        ..Default::default()
    };
    if let Some((w, h)) = responses.iter().find_map(|r| match r {
        Response::CellSize(size) => *size,
        _ => None,
    }) {
        caps.cell_width = w;
        caps.cell_height = h;
    } else if let Ok(ws) = crossterm::terminal::window_size()
        && ws.columns > 0
        && ws.rows > 0
    {
        caps.cell_width = ws.width / ws.columns;
        caps.cell_height = ws.height / ws.rows;
    }
    caps.preferred = if caps.kitty {
        Some(ImageMode::Kitty)
    } else if caps.sixel {
        Some(ImageMode::Sixel)
    } else if caps.iterm2 {
        Some(ImageMode::Iterm2)
    } else {
        None
    };
    caps
}

fn validate_slice(frame: &BitmapFrame) -> Result<()> {
    anyhow::ensure!(
        frame.cols > 0
            && frame.rows > 0
            && frame.source_rows > 0
            && u32::from(frame.row_offset) + u32::from(frame.rows) <= u32::from(frame.source_rows),
        "empty native image viewport"
    );
    anyhow::ensure!(
        frame.protocol == ImageMode::Kitty
            || (frame.row_offset == 0 && frame.source_rows == frame.rows),
        "sliced image requires Kitty graphics"
    );
    Ok(())
}

fn encode(frame: &BitmapFrame, kitty_compression: bool) -> Result<Encoded> {
    let _timing = crate::viewer::profile::PdfTimer::start("protocol_encode");
    anyhow::ensure!(
        frame.width > 0 && frame.height > 0 && frame.width <= 4096 && frame.height <= 4096,
        "native image exceeds the viewport pixel budget"
    );
    let pixels = RgbaImage::from_raw(frame.width, frame.height, frame.rgba.to_vec())
        .context("invalid native image pixel buffer")?;
    let image = DynamicImage::ImageRgba8(pixels);
    let size = Size::new(frame.cols, frame.source_rows);
    let mut kitty_id = None;
    let protocol = match frame.protocol {
        ImageMode::Kitty => {
            // ratatui-image 11 uses a 297-entry placeholder coordinate
            // table. Reject larger grids instead of silently clipping them.
            anyhow::ensure!(
                frame.cols <= 297 && frame.source_rows <= 297,
                "Kitty placeholder viewport exceeds 297 cells on an axis"
            );
            let id = next_kitty_id();
            kitty_id = Some(id);
            NativeProtocol::Kitty(SlicedProtocol::Kitty(Kitty::new(
                image,
                size,
                id,
                false,
                kitty_compression,
            )?))
        }
        ImageMode::Sixel => NativeProtocol::Other(Protocol::Sixel(Sixel::new(image, size, false)?)),
        ImageMode::Iterm2 => {
            NativeProtocol::Other(Protocol::ITerm2(Iterm2::new(image, size, false)?))
        }
        _ => anyhow::bail!("expected a native image protocol"),
    };
    Ok(Encoded {
        frame: frame.clone(),
        protocol,
        kitty_id,
    })
}

fn next_kitty_id() -> u32 {
    static NEXT_ID: OnceLock<AtomicU32> = OnceLock::new();
    let ids = NEXT_ID.get_or_init(|| {
        // Avoid starting at the same small IDs commonly used by shell
        // image tools. IDs share a terminal-wide namespace across screens.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u32;
        AtomicU32::new((nanos ^ std::process::id().rotate_left(16)).max(1))
    });
    ids.fetch_add(1, Ordering::Relaxed).max(1)
}

fn delete_kitty(out: &mut impl Write, id: u32) -> io::Result<()> {
    // Upper-case I frees both the owned image data and its placements.
    write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn fragmented_and_malformed_query_replies_are_bounded_by_the_transport() {
        let bytes = b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[6;20;10t\x1b[0n";
        let responses = parse_responses(bytes);
        assert!(responses.contains(&Response::Kitty));
        assert!(responses.contains(&Response::Status));
        assert!(responses.contains(&Response::KittyCompression));
        let mut parser = Parser::new();
        let mut fragmented = Vec::new();
        for chunk in bytes.chunks(3) {
            for b in chunk {
                fragmented.extend(parser.push(char::from(*b)));
            }
        }
        assert_eq!(responses, fragmented);
        assert!(!parse_responses(b"garbage\x1b_Gi=31;ERROR\x1b\\").contains(&Response::Kitty));
    }

    #[test]
    fn compression_requires_both_positive_replies_and_no_blacklist() {
        for (reply, enabled) in [
            (b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\".as_slice(), true),
            (b"\x1b_Gi=31;OK\x1b\\".as_slice(), false),
            (
                b"\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;ERROR\x1b\\".as_slice(),
                false,
            ),
            (b"\x1b_Gi=32;OK\x1b\\".as_slice(), false),
            (b"garbage".as_slice(), false),
        ] {
            let responses = parse_responses(reply);
            let mut graphics = Graphics::default();
            graphics.apply_capabilities(&responses, false);
            assert_eq!(graphics.kitty_compression, enabled);
            graphics.apply_capabilities(&responses, true);
            assert!(!graphics.kitty_compression);
        }
        let query = Parser::query(
            false,
            QueryStdioOptions {
                kitty_compression: true,
                ..Default::default()
            },
        );
        assert!(query.contains("i=31") && query.contains("i=32") && query.contains("o=z"));
    }

    #[test]
    fn negotiated_compression_changes_wire_encoding_and_preserves_slice_reuse() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        for compressed in [false, true] {
            let mut graphics = Graphics::default();
            let mut replies = vec![Response::Kitty];
            if compressed {
                replies.push(Response::KittyCompression);
            }
            graphics.apply_capabilities(&replies, false);
            let bitmap = BitmapFrame {
                rgba: Arc::from([255u8; 400]),
                width: 10,
                height: 10,
                cols: 2,
                rows: 2,
                source_rows: 4,
                row_offset: 0,
                protocol: ImageMode::Kitty,
            };
            graphics.prepare(Some(&bitmap)).expect("encode");
            let id = graphics
                .encoded
                .as_ref()
                .and_then(|e| e.kitty_id)
                .expect("ID");
            let mut terminal = Terminal::new(TestBackend::new(2, 2)).expect("terminal");
            terminal
                .draw(|f| {
                    let area = f.area();
                    graphics.encoded.as_ref().expect("encoded").render(f, area);
                })
                .expect("draw");
            let symbol = terminal.backend().buffer()[(0, 0)].symbol();
            assert!(symbol.contains("a=T,U=1,f=32,"));
            assert_eq!(symbol.contains("o=z,"), compressed);
            assert!(symbol.contains("s=10,v=10,"));
            graphics
                .prepare(Some(&BitmapFrame {
                    row_offset: 1,
                    ..bitmap
                }))
                .expect("pan");
            assert_eq!(graphics.encoded.as_ref().and_then(|e| e.kitty_id), Some(id));
            terminal
                .draw(|f| {
                    let area = f.area();
                    graphics.encoded.as_ref().expect("encoded").render(f, area);
                })
                .expect("pan draw");
            assert!(!terminal.backend().buffer()[(0, 0)].symbol().contains("a=T"));
            graphics.encoded = None;
        }
    }

    #[test]
    fn slice_moves_reuse_upload_and_replacements_retire_only_after_draw() {
        let bitmap = BitmapFrame {
            rgba: Arc::from([255, 0, 0, 255, 0, 0, 255, 255, 0, 255, 0, 255]),
            width: 1,
            height: 3,
            cols: 1,
            rows: 2,
            source_rows: 3,
            row_offset: 0,
            protocol: ImageMode::Kitty,
        };
        let mut graphics = Graphics::default();
        graphics.prepare(Some(&bitmap)).expect("first upload");
        let id = graphics
            .encoded
            .as_ref()
            .and_then(|e| e.kitty_id)
            .expect("ID");
        let moved = BitmapFrame {
            row_offset: 1,
            ..bitmap.clone()
        };
        assert!(bitmap.same_image(&moved));
        assert!(!bitmap.same_content(&moved));
        graphics.prepare(Some(&moved)).expect("pan");
        assert_eq!(graphics.encoded.as_ref().and_then(|e| e.kitty_id), Some(id));
        assert_eq!(
            graphics.encoded.as_ref().expect("encoded").frame.row_offset,
            1
        );
        assert!(graphics.retired.is_empty());
        let invalid = BitmapFrame {
            row_offset: 2,
            ..bitmap.clone()
        };
        assert!(graphics.prepare(Some(&invalid)).is_err());
        assert_eq!(graphics.encoded.as_ref().and_then(|e| e.kitty_id), Some(id));
        let next = BitmapFrame {
            rgba: Arc::from([200u8; 12]),
            ..bitmap
        };
        graphics.prepare(Some(&next)).expect("replace");
        let next_id = graphics
            .encoded
            .as_ref()
            .and_then(|e| e.kitty_id)
            .expect("next ID");
        assert_ne!(id, next_id);
        assert_eq!(graphics.retired, vec![id]);
        let mut bytes = b"new-image-placed".to_vec();
        graphics.finish_frame(&mut bytes).expect("retire");
        assert_eq!(
            bytes,
            format!("new-image-placed\x1b_Ga=d,d=I,i={id},q=2\x1b\\").as_bytes()
        );
        graphics.prepare(None).expect("text view");
        assert!(graphics.needs_synchronized_update());
        assert_eq!(graphics.retired, vec![next_id]);
        graphics
            .finish_frame(&mut bytes)
            .expect("delete active upload");
        assert!(!graphics.needs_synchronized_update());
    }

    #[test]
    fn unchanged_pixels_reuse_encoding_and_cleanup_targets_only_owned_id() {
        let bitmap = BitmapFrame {
            rgba: Arc::from([255, 0, 0, 255]),
            width: 1,
            height: 1,
            cols: 1,
            rows: 1,
            source_rows: 1,
            row_offset: 0,
            protocol: ImageMode::Kitty,
        };
        let mut graphics = Graphics::default();
        graphics.prepare(Some(&bitmap)).expect("encode");
        let id = graphics
            .encoded
            .as_ref()
            .and_then(|e| e.kitty_id)
            .expect("owned ID");
        graphics.prepare(Some(&bitmap)).expect("reuse");
        assert_eq!(graphics.encoded.as_ref().and_then(|e| e.kitty_id), Some(id));
        let mut bytes = Vec::new();
        delete_kitty(&mut bytes, id).expect("delete");
        assert_eq!(
            String::from_utf8(bytes).expect("utf8"),
            format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
        );
        // Do not write terminal cleanup bytes from a unit test.
        graphics.encoded = None;
    }
}
