//! Visible-pixel preparation shared by static image and paged views.
//! Encoding and terminal state stay in the screen layer.

use std::sync::Arc;

use image::{DynamicImage, GenericImageView, RgbaImage};
use peek_theme::StyleMode;

use super::pipeline::render::PreparedImage;
use crate::viewer::image_render::zoom::{PixelRoi, ZoomedView};
use crate::viewer::image_render::{BitmapFrame, GraphicsCapabilities, ImageConfig, TermSize};
use crate::viewer::paged::PagedRender;
use crate::viewer::profile::PdfTimer;

/// A renderer may skip inspection only when its output contract guarantees
/// every stored alpha byte is 255. RGBA storage alone provides no guarantee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Opacity {
    Unknown,
    KnownOpaque,
}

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
    let (viewport_cols, viewport_rows) = view.viewport();
    let (mut sx, mut sy) = scroll;
    view.clamp_scroll(&mut sx, &mut sy);
    let (source_w, source_h) = prep
        .rotation
        .dimensions((prep.source.width(), prep.source.height()));
    let roi = view.pixel_roi(source_w, source_h, sx, sy);
    let (cw, ch) = graphics.cell_pixels(term.cell_h_over_w);
    let (w, h) = bounded_pixels(viewport_cols, viewport_rows, cw, ch);
    let resized = resize_oriented_viewport(&prep.source, prep.rotation, roi, (w, h));
    Some(finish_bitmap(
        resized,
        config,
        view,
        protocol,
        if prep.source.color().has_alpha() {
            Opacity::Unknown
        } else {
            // Resizing and quarter-turn rotation introduce no transparency.
            Opacity::KnownOpaque
        },
    ))
}

/// Finish already-sized pixels without cropping or resizing them again.
pub(crate) fn finish_bitmap(
    pixels: DynamicImage,
    config: ImageConfig,
    view: ZoomedView,
    protocol: crate::viewer::image_render::ImageMode,
    opacity: Opacity,
) -> PagedRender {
    let (effective_cols, effective_rows) = view.effective();
    let (viewport_cols, viewport_rows) = view.viewport();
    let (w, h) = pixels.dimensions();
    let rgba = match opacity {
        Opacity::KnownOpaque => finish_pixels(pixels, config, true),
        Opacity::Unknown => finish_viewport(pixels, config),
    };
    PagedRender {
        lines: Vec::new(),
        bitmap: Some(BitmapFrame {
            rgba: Arc::from(rgba.into_raw()),
            width: w,
            height: h,
            cols: viewport_cols.min(u16::MAX as u32) as u16,
            rows: viewport_rows.min(u16::MAX as u32) as u16,
            source_rows: viewport_rows.min(u16::MAX as u32) as u16,
            row_offset: 0,
            protocol,
        }),
        effective_cols,
        effective_rows,
        viewport_cols,
        viewport_rows,
    }
}

// A contiguous crop lets image's concrete-buffer resizer avoid dynamic
// pixel dispatch. Bound its temporary storage independently of source size.
const MAX_CONTIGUOUS_ROI_BYTES: u64 = 64 * 1024 * 1024;

fn contiguous_roi_fits(roi: PixelRoi) -> bool {
    u64::from(roi.w)
        .saturating_mul(u64::from(roi.h))
        .saturating_mul(4)
        <= MAX_CONTIGUOUS_ROI_BYTES
}

/// Resize the original source region before rotating the bounded output.
pub(crate) fn resize_oriented_viewport(
    source: &DynamicImage,
    rotation: crate::viewer::image_render::Rotation,
    roi: PixelRoi,
    size: (u32, u32),
) -> DynamicImage {
    let roi = rotation.inverse_roi((source.width(), source.height()), roi);
    let resized = resize_viewport(source, roi, rotation.dimensions(size));
    super::pipeline::render::rotate_pixels(resized, rotation)
}

fn resize_viewport(source: &DynamicImage, roi: PixelRoi, size: (u32, u32)) -> DynamicImage {
    let (w, h) = size;
    let filter = image::imageops::FilterType::Lanczos3;
    if contiguous_roi_fits(roi) {
        let crop = match source {
            DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_) => {
                let _timing = PdfTimer::start("viewport_copy");
                source.crop_imm(roi.x, roi.y, roi.w, roi.h)
            }
            _ => {
                let _timing = PdfTimer::start("viewport_convert");
                // DynamicImage's view yields RGBA8, as in the generic path
                // below. Convert each visible pixel once rather than again
                // for every filter sample. Retain the original source depth.
                DynamicImage::ImageRgba8(source.view(roi.x, roi.y, roi.w, roi.h).to_image())
            }
        };
        let _timing = PdfTimer::start("viewport_resize");
        return crop.resize_exact(w, h, filter);
    }
    // Avoid a contiguous copy when the region exceeds the temporary budget.
    let _timing = PdfTimer::start("viewport_resize");
    let crop = source.view(roi.x, roi.y, roi.w, roi.h);
    DynamicImage::ImageRgba8(image::imageops::resize(&*crop, w, h, filter))
}

fn finish_viewport(resized: DynamicImage, config: ImageConfig) -> RgbaImage {
    let opaque = match &resized {
        DynamicImage::ImageRgb8(_) => true,
        DynamicImage::ImageRgba8(image) => {
            // RGBA storage does not imply transparency. Inspect only the
            // resized viewport, so invisible source pixels add no work.
            let _timing = PdfTimer::start("viewport_opacity");
            image.pixels().all(|pixel| pixel[3] == 255)
        }
        _ => false,
    };
    finish_pixels(resized, config, opaque)
}

fn finish_pixels(resized: DynamicImage, config: ImageConfig, opaque: bool) -> RgbaImage {
    let mut rgba = if opaque {
        // Backgrounds cannot affect opaque pixels. Consume the RGBA
        // buffer directly, or expand RGB once to the protocol format.
        let _timing = PdfTimer::start("viewport_rgba");
        resized.into_rgba8()
    } else {
        let mut rgba = resized.into_rgba8();
        let _timing = PdfTimer::start("viewport_composite");
        composite_rgba(&mut rgba, config.background);
        rgba
    };
    if config.style_mode != StyleMode::TrueColor {
        let _timing = PdfTimer::start("viewport_color");
        for pixel in rgba.pixels_mut() {
            let [r, g, b] = config.style_mode.pixel_rgb([pixel[0], pixel[1], pixel[2]]);
            *pixel = image::Rgba([r, g, b, 255]);
        }
    }
    rgba
}

/// Keep straight-alpha blending byte-compatible with the glyph pipeline while
/// avoiding its RGBA → RGB → RGBA conversions and dynamic pixel access.
fn composite_rgba(rgba: &mut RgbaImage, background: crate::viewer::image_render::Background) {
    use crate::viewer::image_render::Background;
    let solid = match background {
        Background::Auto => {
            let (mut luma, mut count) = (0.0, 0u64);
            for &[r, g, b, a] in rgba.as_raw().as_chunks::<4>().0 {
                if a >= 10 {
                    luma += 0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64;
                    count += 1;
                }
            }
            Some(if count == 0 || luma / (count as f64) < 128.0 {
                [255; 3]
            } else {
                [0; 3]
            })
        }
        Background::Black => Some([0; 3]),
        Background::White => Some([255; 3]),
        Background::Checkerboard => None,
    };
    let width = rgba.width() as usize;
    for (i, pixel) in rgba.as_mut().as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let [r, g, b, a] = *pixel;
        if a == 255 {
            continue;
        }
        let bg = solid.unwrap_or_else(|| {
            let shade = if ((i % width) / 8 + (i / width) / 8).is_multiple_of(2) {
                204
            } else {
                102
            };
            [shade; 3]
        });
        if a == 0 {
            *pixel = [bg[0], bg[1], bg[2], 255];
        } else {
            let alpha = a as f32 / 255.0;
            let inv = 1.0 - alpha;
            *pixel = [
                (r as f32 * alpha + bg[0] as f32 * inv) as u8,
                (g as f32 * alpha + bg[1] as f32 * inv) as u8,
                (b as f32 * alpha + bg[2] as f32 * inv) as u8,
                255,
            ];
        }
    }
}

pub(crate) fn bounded_pixels(cols: u32, rows: u32, cw: u32, ch: u32) -> (u32, u32) {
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
    use crate::types::image::pipeline::render::composite_with_bg;
    use crate::viewer::image_render::{Background, FitMode, ImageMode};

    fn config(background: Background, style_mode: StyleMode) -> ImageConfig {
        ImageConfig {
            rotation: Default::default(),
            mode: ImageMode::Kitty,
            width: 0,
            background,
            margin: 0,
            style_mode,
            edge_density: 0.1,
            fit: FitMode::Contain,
        }
    }

    fn reference_resize(source: &DynamicImage, roi: PixelRoi, size: (u32, u32)) -> DynamicImage {
        let crop = source.view(roi.x, roi.y, roi.w, roi.h);
        DynamicImage::ImageRgba8(image::imageops::resize(
            &*crop,
            size.0,
            size.1,
            image::imageops::FilterType::Lanczos3,
        ))
    }

    // Freeze the previous pixel path as a reference. Comparing only dimensions
    // would miss changes to alpha blending, sampling, or color conversion.
    fn reference_finish(resized: DynamicImage, config: ImageConfig) -> RgbaImage {
        let mut rgba = composite_with_bg(resized, config.background).to_rgba8();
        for pixel in rgba.pixels_mut() {
            let [r, g, b] = config.style_mode.pixel_rgb([pixel[0], pixel[1], pixel[2]]);
            *pixel = image::Rgba([r, g, b, 255]);
        }
        rgba
    }

    fn pattern(width: u32, height: u32, transparent: bool) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([
                ((x * 13 + y * 7) % 256) as u8,
                ((x * 5 + y * 17) % 256) as u8,
                ((x * 19 + y * 3) % 256) as u8,
                if transparent {
                    ((x * 11 + y * 23) % 256) as u8
                } else {
                    255
                },
            ])
        })
    }

    #[test]
    fn contiguous_crop_budget_is_bounded_without_integer_overflow() {
        let roi = PixelRoi {
            x: 0,
            y: 0,
            w: 4096,
            h: 4096,
        };
        assert!(contiguous_roi_fits(roi));
        assert!(!contiguous_roi_fits(PixelRoi { h: 4097, ..roi }));
        assert!(!contiguous_roi_fits(PixelRoi {
            w: u32::MAX,
            h: u32::MAX,
            ..roi
        }));
    }

    #[test]
    fn opaque_finishing_reuses_rgba_storage_and_preserves_color_policy() {
        for background in [
            Background::Auto,
            Background::Black,
            Background::White,
            Background::Checkerboard,
        ] {
            for style in [
                StyleMode::TrueColor,
                StyleMode::Grayscale,
                StyleMode::Ansi16,
                StyleMode::Ansi256,
            ] {
                let mut raw = pattern(11, 9, false).into_raw();
                // Spare capacity makes an accidental copy observable even
                // if the allocator recycles the original buffer's address.
                raw.reserve(4096);
                let capacity = raw.capacity();
                let pointer = raw.as_ptr();
                let image = RgbaImage::from_raw(11, 9, raw).expect("RGBA");
                let config = config(background, style);
                let expected = reference_finish(DynamicImage::ImageRgba8(image.clone()), config);
                let actual = finish_viewport(DynamicImage::ImageRgba8(image), config);
                assert_eq!(actual.as_raw(), expected.as_raw());
                assert_eq!(actual.as_raw().as_ptr(), pointer);
                assert_eq!(actual.as_raw().capacity(), capacity);
            }
        }
    }

    #[test]
    fn transparency_outside_the_viewport_does_not_require_compositing() {
        let source = DynamicImage::ImageRgba8(RgbaImage::from_fn(40, 30, |x, y| {
            image::Rgba([
                230,
                70,
                20,
                if (10..30).contains(&x) && (8..22).contains(&y) {
                    255
                } else {
                    0
                },
            ])
        }));
        let roi = PixelRoi {
            x: 12,
            y: 10,
            w: 15,
            h: 10,
        };
        let resized = resize_viewport(&source, roi, (30, 20));
        let expected = reference_finish(
            reference_resize(&source, roi, (30, 20)),
            config(Background::White, StyleMode::TrueColor),
        );
        let pointer = resized.as_rgba8().expect("RGBA").as_raw().as_ptr();
        let actual = finish_viewport(resized, config(Background::White, StyleMode::TrueColor));
        assert_eq!(actual.as_raw(), expected.as_raw());
        assert_eq!(actual.as_raw().as_ptr(), pointer);
        assert!(actual.pixels().all(|pixel| pixel.0 == [230, 70, 20, 255]));
    }

    #[test]
    fn typed_preparation_matches_reference_bytes() {
        let rgba = DynamicImage::ImageRgba8(pattern(29, 23, false));
        let transparent = DynamicImage::ImageRgba8(pattern(29, 23, true));
        let sources = [
            DynamicImage::ImageRgb8(rgba.to_rgb8()),
            rgba.clone(),
            transparent.clone(),
            DynamicImage::ImageRgba8(RgbaImage::new(29, 23)),
            DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(29, 23, |x, y| {
                image::Rgb([
                    (x * 1327 + y * 531) as u16,
                    (x * 611 + y * 1701) as u16,
                    (x * 911 + y * 101) as u16,
                ])
            })),
            DynamicImage::ImageRgba16(image::ImageBuffer::from_fn(29, 23, |x, y| {
                image::Rgba([
                    ((x * 797 + y * 1393) % 65536) as u16,
                    ((x * 1753 + y * 911) % 65536) as u16,
                    ((x * 997 + y * 1777) % 65536) as u16,
                    ((x * 1777 + y * 911) % 65536) as u16,
                ])
            })),
            DynamicImage::ImageRgb32F(rgba.to_rgb32f()),
            DynamicImage::ImageRgba32F(transparent.to_rgba32f()),
            DynamicImage::ImageLuma8(rgba.to_luma8()),
            DynamicImage::ImageLuma16(rgba.to_luma16()),
            DynamicImage::ImageLumaA8(transparent.to_luma_alpha8()),
            DynamicImage::ImageLumaA16(transparent.to_luma_alpha16()),
        ];
        let rois = [
            PixelRoi {
                x: 3,
                y: 4,
                w: 17,
                h: 11,
            },
            PixelRoi {
                x: 0,
                y: 0,
                w: 29,
                h: 23,
            },
            PixelRoi {
                x: 28,
                y: 22,
                w: 1,
                h: 1,
            },
        ];
        for source in sources {
            let original = source.as_bytes().to_vec();
            for roi in rois {
                for size in [(9, 7), (31, 25), (roi.w, roi.h)] {
                    let reference = reference_resize(&source, roi, size);
                    let resized = resize_viewport(&source, roi, size);
                    for background in [
                        Background::Auto,
                        Background::Black,
                        Background::White,
                        Background::Checkerboard,
                    ] {
                        for style in [
                            StyleMode::TrueColor,
                            StyleMode::Grayscale,
                            StyleMode::Ansi16,
                            StyleMode::Ansi256,
                            StyleMode::Plain,
                        ] {
                            let config = config(background, style);
                            let actual = if source.color().has_alpha() {
                                finish_viewport(resized.clone(), config)
                            } else {
                                assert!(resized.to_rgba8().pixels().all(|pixel| pixel[3] == 255));
                                finish_pixels(resized.clone(), config, true)
                            };
                            let expected = reference_finish(reference.clone(), config);
                            assert_eq!(actual.dimensions(), expected.dimensions());
                            if let Some(index) = actual
                                .as_raw()
                                .iter()
                                .zip(expected.as_raw())
                                .position(|(a, b)| a != b)
                            {
                                panic!(
                                    "pixel byte {index}: actual={} expected={}, format={:?}, roi={roi:?}, size={size:?}, background={background:?}, style={style:?}",
                                    actual.as_raw()[index],
                                    expected.as_raw()[index],
                                    source.color()
                                );
                            }
                        }
                    }
                }
            }
            assert_eq!(
                source.as_bytes(),
                original,
                "source precision must be retained"
            );
        }
    }

    #[test]
    #[ignore = "development benchmark; run explicitly without competing workloads"]
    fn benchmark_native_preparation() {
        use std::hint::black_box;
        use std::time::Instant;
        let opaque = DynamicImage::ImageRgba8(pattern(640, 480, false));
        let translucent = DynamicImage::ImageRgba8(pattern(640, 480, true));
        let mut sparse_alpha = pattern(640, 480, false);
        sparse_alpha.get_pixel_mut(532, 406)[3] = 0;
        let sources = [
            ("rgb", DynamicImage::ImageRgb8(opaque.to_rgb8())),
            ("rgba_opaque", opaque),
            ("rgba_transparent", translucent),
            ("rgba_sparse_alpha", DynamicImage::ImageRgba8(sparse_alpha)),
        ];
        let roi = PixelRoi {
            x: 53,
            y: 47,
            w: 480,
            h: 360,
        };
        let size = (320, 240);
        for (label, source) in sources {
            let config = config(Background::Auto, StyleMode::TrueColor);
            let run = |strategy| match strategy {
                0 => reference_finish(reference_resize(&source, roi, size), config),
                1 => reference_finish(resize_viewport(&source, roi, size), config),
                _ => finish_viewport(resize_viewport(&source, roi, size), config),
            };
            let expected = run(0);
            for strategy in 0..3 {
                assert!(
                    run(strategy).as_raw() == expected.as_raw(),
                    "pixel mismatch: {label}, strategy {strategy}"
                );
            }
            let mut samples: [Vec<f64>; 3] = std::array::from_fn(|_| Vec::new());
            for iteration in 0..5 {
                let order = if iteration % 2 == 0 {
                    [0, 1, 2]
                } else {
                    [2, 1, 0]
                };
                for strategy in order {
                    let start = Instant::now();
                    black_box(run(strategy));
                    samples[strategy].push(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
            for (strategy, values) in samples.iter().enumerate() {
                let mut sorted = values.clone();
                sorted.sort_by(f64::total_cmp);
                let strategy = ["reference", "contiguous", "combined"][strategy];
                eprintln!(
                    "NATIVE_BENCH format={label} strategy={strategy} median_ms={:.3} samples_ms={values:?}",
                    sorted[2]
                );
            }
        }
    }

    #[test]
    fn viewport_pixels_are_bounded_even_at_extreme_sizes() {
        assert_eq!(bounded_pixels(100, 30, 10, 20), (1000, 600));
        let (w, h) = bounded_pixels(u32::MAX, u32::MAX, 256, 256);
        assert_eq!((w, h), (4096, 4096));
    }

    #[test]
    fn oriented_windows_match_rotated_source_and_keep_output_bounded() {
        use crate::viewer::image_render::Rotation;
        let source = DynamicImage::ImageRgb8(image::RgbImage::from_fn(70, 50, |x, y| {
            image::Rgb([x as u8 * 3, y as u8 * 5, 77])
        }));
        for source in [
            source.clone(),
            DynamicImage::ImageRgb16(source.to_rgb16()),
            DynamicImage::ImageRgba16(source.to_rgba16()),
        ] {
            for rotation in [
                Rotation::Deg0,
                Rotation::Deg90,
                Rotation::Deg180,
                Rotation::Deg270,
            ] {
                let full = super::super::pipeline::render::rotate_pixels(source.clone(), rotation);
                for roi in [
                    PixelRoi {
                        x: 0,
                        y: 0,
                        w: 7,
                        h: 9,
                    },
                    PixelRoi {
                        x: 10,
                        y: 17,
                        w: 23,
                        h: 19,
                    },
                ] {
                    let expected = full.crop_imm(roi.x, roi.y, roi.w, roi.h);
                    let actual = resize_oriented_viewport(&source, rotation, roi, (roi.w, roi.h));
                    assert_eq!(actual.to_rgba8(), expected.to_rgba8(), "{rotation:?}");
                    let resized = resize_oriented_viewport(&source, rotation, roi, (12, 16));
                    assert_eq!((resized.width(), resized.height()), (12, 16));
                }
            }
        }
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
            rotation: Default::default(),
            source: Arc::new(source),
            composited: None,
            cols: 10,
            rows: 10,
        };
        let config = ImageConfig {
            rotation: Default::default(),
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
