//! Map the logical PDF page into a bounded native viewport. Pdfium uses
//! device-space transforms, including the page's intrinsic rotation and CropBox.

use anyhow::{Context, Result, ensure};
use image::{DynamicImage, RgbaImage};
use pdfium_render::prelude::*;

use crate::types::image::native_render::Opacity;
use crate::viewer::image_render::zoom::ZoomedView;

pub(super) const REFERENCE_WIDTH: u32 = 4096;

pub(super) fn reference_size(dimensions: (f64, f64)) -> (u32, u32) {
    (
        REFERENCE_WIDTH,
        (f64::from(REFERENCE_WIDTH) * dimensions.1 / dimensions.0)
            .round()
            .max(1.0) as u32,
    )
}

/// Normalized top-left display coordinates, independent of preview density.
/// Detection only removes near-white outer paper; colored backgrounds remain.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ContentBounds {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

impl ContentBounds {
    pub const PAGE: Self = Self {
        left: 0.0,
        top: 0.0,
        right: 1.0,
        bottom: 1.0,
    };

    pub fn dimensions(self, page: (f64, f64)) -> (f64, f64) {
        (
            page.0 * (self.right - self.left),
            page.1 * (self.bottom - self.top),
        )
    }

    pub fn detect(preview: &DynamicImage, page: (f64, f64)) -> Self {
        let pixels = preview.to_rgb8();
        let (w, h) = pixels.dimensions();
        if w == 0 || h == 0 {
            return Self::PAGE;
        }
        let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
        for (x, y, pixel) in pixels.enumerate_pixels() {
            if pixel.0.into_iter().any(|v| v < 250) {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
        if left >= right || top >= bottom {
            return Self::PAGE;
        }
        // Six PDF points, or two preview pixels, protect faint edges and
        // punctuation lost to preview antialiasing. No outlier rejection:
        // isolated notes and page numbers count as content too.
        let px = (6.0 / page.0).max(2.0 / f64::from(w));
        let py = (6.0 / page.1).max(2.0 / f64::from(h));
        Self {
            left: (f64::from(left) / f64::from(w) - px).max(0.0),
            top: (f64::from(top) / f64::from(h) - py).max(0.0),
            right: (f64::from(right) / f64::from(w) + px).min(1.0),
            bottom: (f64::from(bottom) / f64::from(h) + py).min(1.0),
        }
    }

    pub fn rotated(self, rotation: crate::viewer::image_render::Rotation) -> Self {
        let (left, top, right, bottom) =
            rotation.bounds((self.left, self.top, self.right, self.bottom));
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn crop(self, image: &DynamicImage) -> DynamicImage {
        let w = image.width();
        let h = image.height();
        let left = (self.left * f64::from(w)).floor() as u32;
        let top = (self.top * f64::from(h)).floor() as u32;
        let right = (self.right * f64::from(w)).ceil().min(f64::from(w)) as u32;
        let bottom = (self.bottom * f64::from(h)).ceil().min(f64::from(h)) as u32;
        image.crop_imm(left, top, right - left, bottom - top)
    }
}

pub(super) struct PdfRaster {
    pub pixels: DynamicImage,
    pub opacity: Opacity,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PdfViewport {
    pub size: (u32, u32),
    pub scale: (f32, f32),
    pub offset: (f32, f32),
    pub page_size: (f32, f32),
    /// Restrict visible paper so custom padding stays outside the content.
    pub content_bounds: ContentBounds,
    pub rotation: crate::viewer::image_render::Rotation,
}

impl PdfViewport {
    pub fn new(
        dimensions: (f64, f64),
        margin: u32,
        view: ZoomedView,
        scroll: (u32, u32),
        size: (u32, u32),
    ) -> Result<Self> {
        ensure!(
            [dimensions.0, dimensions.1]
                .into_iter()
                .all(|v| v.is_finite() && v > 0.0),
            "invalid PDF page dimensions"
        );
        let reference = reference_size(dimensions);
        let padding = margin.saturating_mul(2);
        let (ec, er) = view.effective();
        let (vc, vr) = view.viewport();
        let (mut sx, mut sy) = scroll;
        view.clamp_scroll(&mut sx, &mut sy);
        // Preserve the cell grid's rounding, but avoid quantizing pan to a
        // sampled source bitmap. Zoom never enlarges the allocation.
        let x = f64::from(size.0) * f64::from(ec)
            / (f64::from(vc) * f64::from(reference.0.saturating_add(padding)));
        let y = f64::from(size.1) * f64::from(er)
            / (f64::from(vr) * f64::from(reference.1.saturating_add(padding)));
        let page_size = (f64::from(reference.0) * x, f64::from(reference.1) * y);
        let viewport = Self {
            size,
            scale: (
                (page_size.0 / dimensions.0) as f32,
                (page_size.1 / dimensions.1) as f32,
            ),
            offset: (
                (f64::from(margin) * x - f64::from(sx) * f64::from(size.0) / f64::from(vc)) as f32,
                (f64::from(margin) * y - f64::from(sy) * f64::from(size.1) / f64::from(vr)) as f32,
            ),
            page_size: (page_size.0 as f32, page_size.1 as f32),
            content_bounds: ContentBounds::PAGE,
            rotation: Default::default(),
        };
        viewport.validate()?;
        Ok(viewport)
    }

    /// Fit the content rectangle, while keeping the full paper transform for
    /// clipping, annotations, and the opacity proof.
    pub fn fit_content(
        dimensions: (f64, f64),
        bounds: ContentBounds,
        margin: u32,
        view: ZoomedView,
        scroll: (u32, u32),
        size: (u32, u32),
    ) -> Result<Self> {
        if bounds == ContentBounds::PAGE {
            return Self::new(dimensions, margin, view, scroll, size);
        }
        let mut viewport = Self::new(bounds.dimensions(dimensions), margin, view, scroll, size)?;
        viewport.offset.0 -= (bounds.left * dimensions.0) as f32 * viewport.scale.0;
        viewport.offset.1 -= (bounds.top * dimensions.1) as f32 * viewport.scale.1;
        viewport.page_size = (
            dimensions.0 as f32 * viewport.scale.0,
            dimensions.1 as f32 * viewport.scale.1,
        );
        viewport.content_bounds = bounds;
        viewport.validate()?;
        Ok(viewport)
    }

    fn validate(self) -> Result<()> {
        ensure!(
            (1..=4096).contains(&self.size.0) && (1..=4096).contains(&self.size.1),
            "PDF viewport dimensions exceed the output limit"
        );
        ensure!(
            [
                self.scale.0,
                self.scale.1,
                self.page_size.0,
                self.page_size.1
            ]
            .into_iter()
            .all(|v| v.is_finite() && v > 0.0)
                && self.offset.0.is_finite()
                && self.offset.1.is_finite(),
            "invalid PDF viewport transform"
        );
        Ok(())
    }

    /// Pdfium already applies intrinsic page rotation. Compose the user turn
    /// in displayed page coordinates; clipping stays in destination coordinates.
    fn matrix(self) -> PdfMatrix {
        use crate::viewer::image_render::Rotation;
        let (sx, sy) = self.scale;
        let (x, y) = self.offset;
        let (w, h) = self.page_size;
        match self.rotation {
            Rotation::Deg0 => PdfMatrix::new(sx, 0.0, 0.0, sy, x, y),
            Rotation::Deg90 => PdfMatrix::new(0.0, sy, -sx, 0.0, x + w, y),
            Rotation::Deg180 => PdfMatrix::new(-sx, 0.0, 0.0, -sy, x + w, y + h),
            Rotation::Deg270 => PdfMatrix::new(0.0, -sy, sx, 0.0, x, y + h),
        }
    }

    fn paper_bounds(self) -> (u32, u32, u32, u32) {
        // Pixel centers decide paper coverage at fractional page edges.
        let edge = |v: f32, max: u32| (v - 0.5).ceil().clamp(0.0, max as f32) as u32;
        let bounds = self.content_bounds;
        (
            edge(
                self.offset.0 + self.page_size.0 * bounds.left as f32,
                self.size.0,
            ),
            edge(
                self.offset.1 + self.page_size.1 * bounds.top as f32,
                self.size.1,
            ),
            edge(
                self.offset.0 + self.page_size.0 * bounds.right as f32,
                self.size.0,
            ),
            edge(
                self.offset.1 + self.page_size.1 * bounds.bottom as f32,
                self.size.1,
            ),
        )
    }

    pub fn render(self, page: &PdfPage<'_>) -> Result<PdfRaster> {
        self.validate()?;
        let (w, h) = self.size;
        let bytes = (w as usize)
            .checked_mul(h as usize)
            .and_then(|v| v.checked_mul(4))
            .context("PDF viewport buffer size overflow")?;
        let mut pixels = vec![0; bytes];
        let (left, top, right, bottom) = self.paper_bounds();
        for y in top..bottom {
            pixels[((y * w + left) * 4) as usize..((y * w + right) * 4) as usize].fill(255);
        }
        {
            let mut bitmap =
                PdfBitmap::from_bytes(w as i32, h as i32, PdfBitmapFormat::BGRA, &mut pixels)?;
            let config = PdfRenderConfig::new()
                // Fixed size is safe here because the matrix supplies all scaling.
                .set_fixed_size(w as i32, h as i32)
                .clear_before_rendering(false)
                .render_form_data(false)
                .render_annotations(true)
                .set_reverse_byte_order(true)
                .clip(left as i32, top as i32, right as i32, bottom as i32)
                .reset_matrix(self.matrix())?;
            page.render_into_bitmap_with_config(&mut bitmap, &config)
                .context("Pdfium viewport render failed")?;
        }
        // Pdfium writes RGBA through its reverse-byte-order flag. Dropping
        // the borrowing bitmap lets the image reuse that buffer without a copy.
        let image = RgbaImage::from_raw(w, h, pixels).context("invalid PDF viewport buffer")?;
        // BGRA compositing uses dest + src - dest*src/255, which preserves
        // an alpha of 255. Group and mask intermediates composite back onto
        // this paper. Clearing stays off; pixels outside paper stay unknown.
        // See Pdfium's core/fxge/dib/cfx_scanlinecompositor.cpp, AlphaUnion().
        let opacity = if (left, top, right, bottom) == (0, 0, w, h) {
            Opacity::KnownOpaque
        } else {
            Opacity::Unknown
        };
        Ok(PdfRaster {
            pixels: DynamicImage::ImageRgba8(image),
            opacity,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_detection_keeps_outliers_and_padding_and_falls_back_for_blank_pages() {
        use image::{Rgb, RgbImage};
        let mut image = RgbImage::from_pixel(600, 800, Rgb([255; 3]));
        assert_eq!(
            ContentBounds::detect(&DynamicImage::ImageRgb8(image.clone()), (600.0, 800.0)),
            ContentBounds::PAGE
        );
        for y in 100..700 {
            for x in 120..480 {
                image.put_pixel(x, y, Rgb([0; 3]));
            }
        }
        // A colored marginal annotation and a faint isolated footnote must
        // survive, even though the main text occupies a narrower rectangle.
        image.put_pixel(50, 400, Rgb([255, 80, 80]));
        image.put_pixel(300, 750, Rgb([249; 3]));
        let bounds = ContentBounds::detect(&DynamicImage::ImageRgb8(image), (600.0, 800.0));
        assert!((bounds.left - 44.0 / 600.0).abs() < 1e-6);
        assert!((bounds.top - 94.0 / 800.0).abs() < 1e-6);
        assert!((bounds.right - 486.0 / 600.0).abs() < 1e-6);
        assert!((bounds.bottom - 757.0 / 800.0).abs() < 1e-6);
        let colored = DynamicImage::ImageRgb8(RgbImage::from_pixel(600, 800, Rgb([230, 240, 250])));
        assert_eq!(
            ContentBounds::detect(&colored, (600.0, 800.0)),
            ContentBounds::PAGE
        );
    }

    #[test]
    fn content_projection_fills_the_view_but_preserves_the_full_paper_extent() {
        let view = ZoomedView {
            base_cols: 100,
            base_rows: 75,
            term_cols: 100,
            term_rows: 75,
            zoom: 1.0,
        };
        let bounds = ContentBounds {
            left: 0.2,
            top: 0.1,
            right: 0.8,
            bottom: 0.85,
        };
        let page = (600.0, 720.0);
        let v = PdfViewport::fit_content(page, bounds, 0, view, (0, 0), (1000, 1500))
            .expect("content viewport");
        assert!((v.offset.0 + 120.0 * v.scale.0).abs() < 0.001);
        assert!((v.offset.1 + 72.0 * v.scale.1).abs() < 0.001);
        assert!((360.0 * v.scale.0 - 1000.0).abs() < 0.001);
        assert!((540.0 * v.scale.1 - 1500.0).abs() < 0.001);
        assert_eq!(v.paper_bounds(), (0, 0, 1000, 1500));
        let padded = PdfViewport::fit_content(page, bounds, 100, view, (0, 0), (1000, 1500))
            .expect("padded content");
        let (left, top, right, bottom) = padded.paper_bounds();
        assert!(left > 0 && top > 0 && right < 1000 && bottom < 1500);
        assert!((left + right).abs_diff(1000) <= 1);
        assert!((top + bottom).abs_diff(1500) <= 1);
    }

    #[test]
    fn projection_preserves_margins_and_clamps_pan_without_raster_rounding() {
        let view = ZoomedView {
            base_cols: 104,
            base_rows: 154,
            term_cols: 40,
            term_rows: 30,
            zoom: 2.0,
        };
        // A 4096 by 6144 reference page plus 100 units on each side.
        let dimensions = (600.0, 900.0);
        let v = PdfViewport::new(dimensions, 100, view, (0, 0), (400, 600)).expect("viewport");
        assert!((v.offset.0 - 100.0 * 2080.0 / 4296.0).abs() < 0.001);
        assert!((v.offset.1 - 100.0 * 6160.0 / 6344.0).abs() < 0.001);
        let panned =
            PdfViewport::new(dimensions, 100, view, (u32::MAX, u32::MAX), v.size).expect("pan");
        assert_eq!(panned.size, v.size);
        assert_eq!(panned.scale, v.scale);
        assert!((panned.offset.0 - (v.offset.0 - 1680.0)).abs() < 0.001);
        assert!((panned.offset.1 - (v.offset.1 - 5560.0)).abs() < 0.001);
        let (l, t, r, b) = panned.paper_bounds();
        assert!(l <= r && r <= 400 && t <= b && b <= 600);
    }

    #[test]
    fn rejects_invalid_dimensions_and_transforms_before_allocation() {
        let view = ZoomedView {
            base_cols: 100,
            base_rows: 70,
            term_cols: 100,
            term_rows: 40,
            zoom: 16.0,
        };
        for size in [(0, 10), (10, 0), (4097, 10), (10, u32::MAX)] {
            assert!(PdfViewport::new((600.0, 900.0), 0, view, (0, 0), size).is_err());
        }
        for dimensions in [
            (0.0, 900.0),
            (f64::NAN, 900.0),
            (600.0, f64::INFINITY),
            (1e-300, 1e300),
        ] {
            assert!(PdfViewport::new(dimensions, 0, view, (0, 0), (1000, 800)).is_err());
        }
        for dimensions in [(600.0, 900.0), (900.0, 600.0), (1.0, 1e20)] {
            let v = PdfViewport::new(
                dimensions,
                u32::MAX,
                view,
                (u32::MAX, u32::MAX),
                (4096, 4096),
            )
            .expect("bounded");
            assert_eq!(v.size, (4096, 4096));
        }
    }
}
