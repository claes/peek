//! Bound vertical overscan without reducing the viewport's sampling density.
//! Adjacent windows share one encoded band and retain the same PDF scale.

use crate::viewer::image_render::zoom::ZoomedView;
use crate::viewer::image_render::{Background, ImageConfig, ImageMode};
use crate::viewer::paged::PagedRender;

const MAX_BAND_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub(super) struct Band {
    pub start: u32,
    pub rows: u16,
    pub offset: u16,
}

impl Band {
    pub fn new(
        view: ZoomedView,
        scroll_y: u32,
        pixels: (u32, u32),
        config: ImageConfig,
        protocol: ImageMode,
    ) -> Option<Self> {
        let (_, rows) = view.viewport();
        let (_, effective) = view.effective();
        // Auto background depends on visible content. Checkerboard phase is
        // viewport-relative. Keep that policy when margins expose either one.
        if protocol != ImageMode::Kitty
            || effective <= rows
            || (config.margin > 0
                && matches!(
                    config.background,
                    Background::Auto | Background::Checkerboard
                ))
            || pixels.0 == 0
            || pixels.1 == 0
            || !pixels.1.is_multiple_of(rows)
        {
            return None;
        }
        let row_pixels = pixels.1 / rows;
        let row_bytes = u64::from(pixels.0) * u64::from(row_pixels) * 4;
        let max_rows = rows
            .saturating_mul(2)
            .min(effective)
            .min(297)
            .min(4096 / row_pixels)
            .min((MAX_BAND_BYTES / row_bytes) as u32);
        if max_rows <= rows {
            return None;
        }
        let scroll_y = scroll_y.min(effective - rows);
        // Overlap windows so every origin in a block fits in its band.
        let stride = max_rows - rows + 1;
        let start = scroll_y / stride * stride;
        Some(Self {
            start,
            rows: max_rows.min(effective - start) as u16,
            offset: (scroll_y - start) as u16,
        })
    }

    pub fn place(self, mut render: PagedRender) -> PagedRender {
        if let Some(bitmap) = &mut render.bitmap {
            bitmap.row_offset = self.offset;
        }
        render
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ImageConfig {
        ImageConfig {
            rotation: Default::default(),
            mode: ImageMode::Kitty,
            margin: 0,
            width: 0,
            background: Background::Auto,
            style_mode: peek_theme::StyleMode::TrueColor,
            edge_density: 0.1,
            fit: crate::viewer::image_render::FitMode::FitWidth,
        }
    }

    #[test]
    fn bands_cover_every_origin_without_exceeding_pixel_or_placeholder_limits() {
        for visible in [1, 24, 40, 200, 297, 400] {
            let view = ZoomedView {
                base_cols: 100,
                base_rows: 1000,
                term_cols: 100,
                term_rows: visible,
                zoom: 1.0,
            };
            for y in 0..=1000 - visible {
                if let Some(band) =
                    Band::new(view, y, (1000, visible * 20), config(), ImageMode::Kitty)
                {
                    assert!(u32::from(band.offset) + visible <= u32::from(band.rows));
                    assert_eq!(band.start + u32::from(band.offset), y);
                    assert!(u32::from(band.rows) * 20 <= 4096);
                    assert!(u64::from(band.rows) * 20 * 1000 * 4 <= MAX_BAND_BYTES);
                    assert!(band.rows <= 297);
                }
            }
        }
        let view = ZoomedView {
            base_cols: 100,
            base_rows: 200,
            term_cols: 100,
            term_rows: 40,
            zoom: 1.0,
        };
        let first = Band::new(view, 0, (1000, 800), config(), ImageMode::Kitty).expect("band");
        let next = Band::new(view, 1, (1000, 800), config(), ImageMode::Kitty).expect("band");
        assert_eq!(first.start, next.start);
        assert_eq!(first.rows, next.rows);
        assert_eq!(next.offset, 1);
        assert!(Band::new(view, 0, (4096, 4096), config(), ImageMode::Kitty).is_none());
        assert!(Band::new(view, 0, (1000, 799), config(), ImageMode::Kitty).is_none());
        assert!(Band::new(view, 0, (1000, 800), config(), ImageMode::Sixel).is_none());
        for background in [Background::Auto, Background::Checkerboard] {
            let c = ImageConfig {
                margin: 16,
                background,
                ..config()
            };
            assert!(Band::new(view, 0, (1000, 800), c, ImageMode::Kitty).is_none());
        }
    }
}
