//! Visible-pixel preparation shared by static image and paged views.
//! Encoding and terminal state stay in the screen layer.

use std::sync::Arc;

use image::{DynamicImage, GenericImageView};

use super::pipeline::render::{PreparedImage, composite_with_bg};
use crate::viewer::image_render::zoom::ZoomedView;
use crate::viewer::image_render::{BitmapFrame, GraphicsCapabilities, ImageConfig, TermSize};
use crate::viewer::paged::PagedRender;

pub(crate) fn render_bitmap(
    prep: &PreparedImage,
    config: ImageConfig,
    term: TermSize,
    zoom: f32,
    scroll: (u32, u32),
    graphics: GraphicsCapabilities,
) -> Option<PagedRender> {
    let protocol = graphics.resolve(config.mode, config.style_mode);
    if !protocol.is_native() || term.cols == 0 || term.rows == 0 {
        return None;
    }
    let _timing = crate::viewer::profile::PdfTimer::start("viewport_prepare");
    let view = ZoomedView {
        base_cols: prep.cols,
        base_rows: prep.rows,
        term_cols: term.cols,
        term_rows: term.rows,
        zoom,
    };
    let (effective_cols, effective_rows) = view.effective();
    let (viewport_cols, viewport_rows) = view.viewport();
    let (mut sx, mut sy) = scroll;
    view.clamp_scroll(&mut sx, &mut sy);
    let roi = view.pixel_roi(prep.source.width(), prep.source.height(), sx, sy);
    let crop = prep.source.view(roi.x, roi.y, roi.w, roi.h);
    let (cw, ch) = graphics.cell_pixels(term.cell_h_over_w);
    let (w, h) = bounded_pixels(viewport_cols, viewport_rows, cw, ch);
    let resized = DynamicImage::ImageRgba8(image::imageops::resize(
        &*crop,
        w,
        h,
        image::imageops::FilterType::Lanczos3,
    ));
    let mut rgba = composite_with_bg(resized, config.background).to_rgba8();
    for pixel in rgba.pixels_mut() {
        let [r, g, b] = config.style_mode.pixel_rgb([pixel[0], pixel[1], pixel[2]]);
        *pixel = image::Rgba([r, g, b, 255]);
    }
    Some(PagedRender {
        lines: Vec::new(),
        bitmap: Some(BitmapFrame {
            rgba: Arc::from(rgba.into_raw()),
            width: w,
            height: h,
            cols: viewport_cols.min(u16::MAX as u32) as u16,
            rows: viewport_rows.min(u16::MAX as u32) as u16,
            protocol,
        }),
        effective_cols,
        effective_rows,
        viewport_cols,
        viewport_rows,
    })
}

fn bounded_pixels(cols: u32, rows: u32, cw: u32, ch: u32) -> (u32, u32) {
    let width = u64::from(cols) * u64::from(cw);
    let height = u64::from(rows) * u64::from(ch);
    let scale = (4096.0 / width.max(height).max(1) as f64).min(1.0);
    (
        (width as f64 * scale).round().max(1.0) as u32,
        (height as f64 * scale).round().max(1.0) as u32,
    )
}

#[cfg(test)]
mod tests {
    use peek_theme::StyleMode;

    use super::*;
    use crate::viewer::image_render::{Background, FitMode, ImageMode};

    #[test]
    fn viewport_pixels_are_bounded_even_at_extreme_sizes() {
        assert_eq!(bounded_pixels(100, 30, 10, 20), (1000, 600));
        let (w, h) = bounded_pixels(u32::MAX, u32::MAX, 256, 256);
        assert_eq!((w, h), (4096, 4096));
    }

    #[test]
    fn pan_crops_source_and_applies_color_policy() {
        let source = DynamicImage::ImageRgb8(image::RgbImage::from_fn(100, 100, |x, _| {
            if x < 50 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        }));
        let prep = PreparedImage {
            source: Arc::new(source),
            composited: None,
            cols: 10,
            rows: 10,
        };
        let config = ImageConfig {
            mode: ImageMode::Auto,
            width: 0,
            background: Background::Black,
            margin: 0,
            style_mode: StyleMode::Grayscale,
            edge_density: 0.1,
            fit: FitMode::Contain,
        };
        let graphics = GraphicsCapabilities {
            preferred: Some(ImageMode::Kitty),
            kitty: true,
            ..Default::default()
        };
        let result = render_bitmap(
            &prep,
            config,
            TermSize {
                cols: 5,
                rows: 5,
                cell_h_over_w: 2.0,
            },
            2.0,
            (15, 15),
            graphics,
        )
        .expect("native");
        let bitmap = result.bitmap.expect("pixels");
        assert_eq!((result.effective_cols, result.effective_rows), (20, 20));
        assert!(
            bitmap
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[0] == p[1] && p[1] == p[2])
        );
        assert!(bitmap.rgba[0] < 50, "right crop samples blue, not red");
    }
}
