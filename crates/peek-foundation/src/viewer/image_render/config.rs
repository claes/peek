//! Image-render configuration + terminal-dimension vocabulary.
//!
//! Pure value types shared by the foundation-level paged image mode and
//! the `types/image` rasterization engine — the config the engine reads
//! and the terminal size it's fed. No rendering logic lives here.

use peek_theme::StyleMode;

use super::image_mode::ImageMode;

/// Background mode for transparency compositing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Background {
    /// Auto-detect: dark content → white bg, light content → black bg
    Auto,
    /// Solid black
    Black,
    /// Solid white
    White,
    /// Checkerboard pattern
    Checkerboard,
}

impl Background {
    // Infallible parse with a default fallback — not the fallible
    // `FromStr` contract, so the inherent name is deliberate.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "black" => Self::Black,
            "white" => Self::White,
            "checkerboard" | "checker" => Self::Checkerboard,
            _ => Self::Auto,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Black,
            Self::Black => Self::White,
            Self::White => Self::Checkerboard,
            Self::Checkerboard => Self::Auto,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Auto => Self::Checkerboard,
            Self::Black => Self::Auto,
            Self::White => Self::Black,
            Self::Checkerboard => Self::White,
        }
    }
}

/// Smart variants fit detected PDF content instead of the whole paper.
/// Other image sources use ordinary variants.
///
/// Which axis constrains the rendered image grid relative to the terminal
/// viewport. The image is never rotated; only the fitting/scrolling
/// behavior changes.
///
/// - `Contain`: scale to fit both terminal width and height (current
///   default). Neither axis overflows; the viewer never scrolls the
///   image.
/// - `FitWidth`: scale to fill terminal width. Height grows to preserve
///   aspect ratio and may exceed the terminal — the viewer scrolls the
///   image vertically.
/// - `FitHeight`: scale to fill terminal height. Width grows similarly
///   and may exceed the terminal — the viewer scrolls the image
///   horizontally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitMode {
    Contain,
    ContainSmart,
    FitWidth,
    FitWidthSmart,
    FitHeight,
    FitHeightSmart,
}

impl FitMode {
    pub fn next(self) -> Self {
        match self {
            Self::Contain | Self::ContainSmart => Self::FitWidth,
            Self::FitWidth | Self::FitWidthSmart => Self::FitHeight,
            Self::FitHeight | Self::FitHeightSmart => Self::Contain,
        }
    }

    /// PDF fit cycle includes content-bound variants between ordinary modes.
    pub fn next_smart(self) -> Self {
        match self {
            Self::Contain => Self::ContainSmart,
            Self::ContainSmart => Self::FitWidth,
            Self::FitWidth => Self::FitWidthSmart,
            Self::FitWidthSmart => Self::FitHeight,
            Self::FitHeight => Self::FitHeightSmart,
            Self::FitHeightSmart => Self::Contain,
        }
    }

    pub fn is_smart(self) -> bool {
        matches!(
            self,
            Self::ContainSmart | Self::FitWidthSmart | Self::FitHeightSmart
        )
    }

    /// Parse the CLI spelling without coupling readers to clap.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "contain" => Some(Self::Contain),
            "contain-smart" => Some(Self::ContainSmart),
            "width" => Some(Self::FitWidth),
            "width-smart" => Some(Self::FitWidthSmart),
            "height" => Some(Self::FitHeight),
            "height-smart" => Some(Self::FitHeightSmart),
            _ => None,
        }
    }

    pub fn ordinary(self) -> Self {
        match self {
            Self::ContainSmart => Self::Contain,
            Self::FitWidthSmart => Self::FitWidth,
            Self::FitHeightSmart => Self::FitHeight,
            other => other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Contain => "Contain",
            Self::ContainSmart => "ContainSmart",
            Self::FitWidth => "FitWidth",
            Self::FitWidthSmart => "FitWidthSmart",
            Self::FitHeight => "FitHeight",
            Self::FitHeightSmart => "FitHeightSmart",
        }
    }
}

/// Clockwise quarter-turns relative to the decoded image or displayed PDF page.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotation {
    pub fn degrees(self) -> u16 {
        match self {
            Self::Deg0 => 0,
            Self::Deg90 => 90,
            Self::Deg180 => 180,
            Self::Deg270 => 270,
        }
    }

    pub fn clockwise(self) -> Self {
        match self {
            Self::Deg0 => Self::Deg90,
            Self::Deg90 => Self::Deg180,
            Self::Deg180 => Self::Deg270,
            Self::Deg270 => Self::Deg0,
        }
    }

    pub fn counterclockwise(self) -> Self {
        self.clockwise().clockwise().clockwise()
    }

    pub fn dimensions<T: Copy>(self, size: (T, T)) -> (T, T) {
        if matches!(self, Self::Deg90 | Self::Deg270) {
            (size.1, size.0)
        } else {
            size
        }
    }

    /// Map an oriented source rectangle back to the original pixel storage.
    pub fn inverse_roi(
        self,
        size: (u32, u32),
        roi: super::zoom::PixelRoi,
    ) -> super::zoom::PixelRoi {
        let (w, h) = size;
        let super::zoom::PixelRoi { x, y, w: rw, h: rh } = roi;
        let (x, y, w, h) = match self {
            Self::Deg0 => (x, y, rw, rh),
            Self::Deg90 => (y, h - x - rw, rh, rw),
            Self::Deg180 => (w - x - rw, h - y - rh, rw, rh),
            Self::Deg270 => (w - y - rh, x, rh, rw),
        };
        super::zoom::PixelRoi { x, y, w, h }
    }

    pub fn bounds(self, rect: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
        let (l, t, r, b) = rect;
        match self {
            Self::Deg0 => rect,
            Self::Deg90 => (1.0 - b, l, 1.0 - t, r),
            Self::Deg180 => (1.0 - r, 1.0 - b, 1.0 - l, 1.0 - t),
            Self::Deg270 => (t, 1.0 - r, b, 1.0 - l),
        }
    }
}

impl std::str::FromStr for Rotation {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let degrees: i32 = value
            .parse()
            .map_err(|_| "rotation must be an integer multiple of 90")?;
        if degrees % 90 != 0 {
            return Err("rotation must be an integer multiple of 90");
        }
        Ok(match (degrees / 90).rem_euclid(4) {
            0 => Self::Deg0,
            1 => Self::Deg90,
            2 => Self::Deg180,
            _ => Self::Deg270,
        })
    }
}

/// Shared configuration for image rendering (mode, size, background, margin).
#[derive(Debug, Clone, Copy)]
pub struct ImageConfig {
    pub rotation: Rotation,
    pub mode: ImageMode,
    pub width: u32,
    pub background: Background,
    pub margin: u32,
    pub style_mode: StyleMode,
    /// Target fraction of pixels marked as edges in `ImageMode::Contour`.
    /// Range 0.0..1.0. Higher = denser line-art. Stable across animation
    /// frames because it's a percentile of the gradient histogram.
    pub edge_density: f32,
    /// Which terminal axis constrains the rendered image grid. Toggled
    /// interactively with `f`; PDF defaults to `FitWidth`, other images
    /// to `Contain`. Smart variants also trim PDF paper. Axis fitting is ignored by the
    /// pipe / `--print` path, which always uses `Contain` (rows are
    /// unbounded there, so `FitHeight` is meaningless and `FitWidth`
    /// reduces to `Contain` anyway).
    pub fit: FitMode,
}

/// Terminal dimensions in characters. The image renderer is fed sizes
/// from `RenderCtx` rather than querying the terminal itself, so the
/// same code path serves both interactive (live terminal size) and
/// pipe (`$COLUMNS or 80`, unbounded rows) rendering.
#[derive(Debug, Clone, Copy)]
pub struct TermSize {
    pub cols: u32,
    pub rows: u32,
    /// Terminal cell aspect (height ÷ width). Conventional fonts hit
    /// ~2.0; tighter programming fonts run ~1.6–2.4. Auto-detected
    /// from the running terminal at startup, with a `--cell-aspect`
    /// CLI override.
    pub cell_h_over_w: f64,
}

#[cfg(test)]
mod rotation_tests {
    use super::*;

    #[test]
    fn signed_quarter_turns_normalize_without_overflow() {
        for (angle, rotation) in [
            ("0", Rotation::Deg0),
            ("90", Rotation::Deg90),
            ("-90", Rotation::Deg270),
            ("-180", Rotation::Deg180),
            ("450", Rotation::Deg90),
            ("-450", Rotation::Deg270),
            ("360", Rotation::Deg0),
        ] {
            assert_eq!(angle.parse::<Rotation>(), Ok(rotation));
        }
        for invalid in ["45", "-1", "nan", "90.0", "2147483648"] {
            assert!(invalid.parse::<Rotation>().is_err());
        }
        let mut rotation = Rotation::Deg0;
        for _ in 0..4 {
            rotation = rotation.clockwise();
        }
        assert_eq!(rotation, Rotation::Deg0);
        assert_eq!(Rotation::Deg0.counterclockwise(), Rotation::Deg270);
    }

    #[test]
    fn oriented_rectangles_map_to_the_original_source() {
        use super::super::zoom::PixelRoi;
        let original = (70, 50);
        for rotation in [
            Rotation::Deg0,
            Rotation::Deg90,
            Rotation::Deg180,
            Rotation::Deg270,
        ] {
            let (w, h) = rotation.dimensions(original);
            let roi = rotation.inverse_roi(original, PixelRoi { x: 0, y: 0, w, h });
            assert_eq!((roi.x, roi.y, roi.w, roi.h), (0, 0, 70, 50));
            let roi = rotation.inverse_roi(
                original,
                PixelRoi {
                    x: 5,
                    y: 7,
                    w: 13,
                    h: 11,
                },
            );
            assert!(roi.x + roi.w <= 70 && roi.y + roi.h <= 50);
        }
        let roi = Rotation::Deg90.inverse_roi(
            original,
            PixelRoi {
                x: 5,
                y: 7,
                w: 13,
                h: 11,
            },
        );
        assert_eq!((roi.x, roi.y, roi.w, roi.h), (7, 32, 11, 13));
    }
}
