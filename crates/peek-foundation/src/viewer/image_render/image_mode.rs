//! Image rendering selection: native protocols or a glyph palette.
//! Capabilities resolve automatic and unsupported requests before the
//! image pipeline prepares its output.

/// Image rendering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageMode {
    /// Select a native protocol, falling back to full glyph rendering.
    Auto,
    /// Kitty graphics.
    Kitty,
    /// Sixel graphics.
    Sixel,
    /// iTerm2 inline images.
    Iterm2,
    /// All glyphs: ASCII + block elements
    Full,
    /// Unicode block/quadrant elements + curated ASCII subset
    Block,
    /// Unicode block/quadrant elements + line segments (/\|-_) only
    Geo,
    /// Legacy density-ramp renderer (brightness-based, foreground only)
    Ascii,
    /// Sobel edge detection: render image as line-art contours
    Contour,
}

impl ImageMode {
    // Infallible parse with a default fallback — not the fallible
    // `FromStr` contract, so the inherent name is deliberate.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s {
            "auto" => Self::Auto,
            "kitty" => Self::Kitty,
            "sixel" => Self::Sixel,
            "iterm2" => Self::Iterm2,
            "block" => Self::Block,
            "geo" => Self::Geo,
            "ascii" => Self::Ascii,
            "contour" => Self::Contour,
            _ => Self::Full,
        }
    }

    pub fn is_native(self) -> bool {
        matches!(self, Self::Kitty | Self::Sixel | Self::Iterm2)
    }

    /// Glyph-only consumers never pass protocol choices to the atlas.
    pub fn glyph_fallback(self) -> Self {
        if self == Self::Auto || self.is_native() {
            Self::Full
        } else {
            self
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto | Self::Kitty | Self::Sixel | Self::Iterm2 => Self::Full,
            Self::Full => Self::Block,
            Self::Block => Self::Geo,
            Self::Geo => Self::Ascii,
            Self::Ascii => Self::Contour,
            Self::Contour => Self::Auto,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Auto | Self::Kitty | Self::Sixel | Self::Iterm2 => Self::Contour,
            Self::Full => Self::Auto,
            Self::Block => Self::Full,
            Self::Geo => Self::Block,
            Self::Ascii => Self::Geo,
            Self::Contour => Self::Ascii,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Kitty => "kitty",
            Self::Sixel => "sixel",
            Self::Iterm2 => "iterm2",
            Self::Full => "full",
            Self::Block => "block",
            Self::Geo => "geo",
            Self::Ascii => "ascii",
            Self::Contour => "contour",
        }
    }
}
