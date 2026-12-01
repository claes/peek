//! Protocol-neutral bitmap output and terminal capabilities. File readers
//! supply pixels; the screen layer owns terminal interaction and uploads.

use std::sync::Arc;

use peek_theme::StyleMode;

use super::ImageMode;

/// Native graphics choices reported by the terminal, plus cell pixel size.
#[derive(Clone, Copy, Debug, Default)]
pub struct GraphicsCapabilities {
    pub preferred: Option<ImageMode>,
    pub kitty: bool,
    pub sixel: bool,
    pub iterm2: bool,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl GraphicsCapabilities {
    pub fn resolve(self, mode: ImageMode, style: StyleMode) -> ImageMode {
        if style == StyleMode::Plain {
            return mode.glyph_fallback();
        }
        match mode {
            ImageMode::Auto => self.preferred.unwrap_or(ImageMode::Full),
            ImageMode::Kitty if !self.kitty => ImageMode::Full,
            ImageMode::Sixel if !self.sixel => ImageMode::Full,
            ImageMode::Iterm2 if !self.iterm2 => ImageMode::Full,
            _ => mode,
        }
    }

    pub fn fallback_warning(self, mode: ImageMode, style: StyleMode) -> Option<String> {
        (mode.is_native() && self.resolve(mode, style) != mode).then(|| {
            format!(
                "{} graphics unavailable; using full glyph rendering",
                mode.label()
            )
        })
    }

    pub fn cycle(self, mode: ImageMode, backwards: bool, style: StyleMode) -> ImageMode {
        let mut modes = vec![
            ImageMode::Full,
            ImageMode::Block,
            ImageMode::Geo,
            ImageMode::Ascii,
            ImageMode::Contour,
        ];
        if style != StyleMode::Plain {
            if self.kitty {
                modes.push(ImageMode::Kitty);
            }
            if self.sixel {
                modes.push(ImageMode::Sixel);
            }
            if self.iterm2 {
                modes.push(ImageMode::Iterm2);
            }
        }
        let current = self.resolve(mode, style);
        let index = modes.iter().position(|m| *m == current).unwrap_or(0);
        modes[(index + if backwards { modes.len() - 1 } else { 1 }) % modes.len()]
    }

    /// Pixel sampling follows the layout aspect, including an explicit override.
    pub fn layout_term(self, mut term: super::TermSize) -> super::TermSize {
        if !crate::viewer::cell_size::has_override() && self.cell_width > 0 && self.cell_height > 0
        {
            let aspect = self.cell_height as f64 / self.cell_width as f64;
            if (1.0..=4.0).contains(&aspect) {
                term.cell_h_over_w = aspect;
            }
        }
        term
    }

    pub fn cell_pixels(self, aspect: f64) -> (u32, u32) {
        let width = if self.cell_width == 0 {
            8
        } else {
            u32::from(self.cell_width)
        };
        let height = (width as f64 * aspect).round().clamp(1.0, 256.0) as u32;
        (width, height)
    }
}

/// An immutable bitmap and its visible vertical slice. Arc identity is the screen's cache key;
/// status updates reuse it without hashing or copying pixel buffers.
#[derive(Clone)]
pub struct BitmapFrame {
    pub rgba: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    pub cols: u16,
    pub rows: u16,
    /// Total encoded rows, including any off-screen band.
    pub source_rows: u16,
    /// First visible row within the encoded image.
    pub row_offset: u16,
    pub protocol: ImageMode,
}

impl BitmapFrame {
    pub fn same_content(&self, other: &Self) -> bool {
        self.same_image(other) && self.rows == other.rows && self.row_offset == other.row_offset
    }

    /// Placement changes reuse the encoded pixels and the terminal upload.
    pub fn same_image(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.rgba, &other.rgba)
            && self.width == other.width
            && self.height == other.height
            && self.cols == other.cols
            && self.source_rows == other.source_rows
            && self.protocol == other.protocol
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_and_plain_choices_fall_back() {
        let caps = GraphicsCapabilities {
            preferred: Some(ImageMode::Kitty),
            kitty: true,
            ..Default::default()
        };
        assert_eq!(
            caps.resolve(ImageMode::Auto, StyleMode::TrueColor),
            ImageMode::Kitty
        );
        assert_eq!(
            caps.resolve(ImageMode::Sixel, StyleMode::TrueColor),
            ImageMode::Full
        );
        assert_eq!(
            caps.resolve(ImageMode::Kitty, StyleMode::Plain),
            ImageMode::Full
        );
        assert_eq!(
            caps.resolve(ImageMode::Block, StyleMode::TrueColor),
            ImageMode::Block
        );
        assert_eq!(GraphicsCapabilities::default().cell_pixels(2.0), (8, 16));
    }
}
