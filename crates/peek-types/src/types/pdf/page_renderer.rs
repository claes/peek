//! PDF page rasterization with byte-bounded source and native viewport
//! caches. Native views render directly into the visible bitmap; logical
//! geometry remains based on the historical 4096-pixel width.
//! Glyph output and reconstructed-text overlays keep that source width.

use std::cell::{OnceCell, RefCell};
use std::sync::Arc;

use anyhow::Result;
use image::DynamicImage;

use super::band::Band;
use super::cache::ByteCache;
use super::package::Doc;
use super::text_overlay::{self, PageWords};
use super::viewport::{ContentBounds, PdfViewport, REFERENCE_WIDTH, reference_size};
use crate::types::image::native_render::{bounded_pixels, finish_bitmap};
use crate::types::image::paged_render::{
    render_shared_image_window, render_shared_image_window_mapped,
    render_shared_image_window_with_grid,
};
use crate::types::image::pipeline::ImageConfig;
use crate::types::image::pipeline::render::compute_grid;
use crate::viewer::image_render::zoom::ZoomedView;
use crate::viewer::paged::{PageRenderer, PagedRender, RenderArgs, image_placeholder};

/// Reference width for geometry and the highest sampling bucket.
const PDF_SOURCE_WIDTH_PX: u32 = REFERENCE_WIDTH;
const SOURCE_CACHE_BYTES: usize = 128 * 1024 * 1024;
const VIEWPORT_CACHE_BYTES: usize = 32 * 1024 * 1024;

pub(crate) struct PdfPageRenderer {
    doc: Doc,
    dimensions: RefCell<ByteCache<usize, (f64, f64)>>,
    /// Recent source rasters, bounded by pixel bytes rather than page count.
    cached: RefCell<ByteCache<(usize, bool), CachedPage>>,
    content_bounds: RefCell<ByteCache<usize, ContentBounds>>,
    viewports: RefCell<ByteCache<ViewportKey, PagedRender>>,
    /// Single-slot positioned-words cache for the current text overlay page. Extraction walks every char's bounds via
    /// FFI — too costly per redraw, cheap once per page.
    cached_words: RefCell<Option<(usize, Arc<PageWords>)>>,
    /// Lazily probed "document has a text layer" flag gating the
    /// overlay toggle. Probes a few leading pages once on first ask.
    has_text: OnceCell<bool>,
}

#[derive(Clone)]
struct CachedPage {
    bitmap: Arc<DynamicImage>,
    width: u32,
}

impl PdfPageRenderer {
    pub(crate) fn new(doc: Doc) -> Self {
        Self {
            doc,
            dimensions: RefCell::new(ByteCache::new(1024)),
            cached: RefCell::new(ByteCache::new(SOURCE_CACHE_BYTES)),
            content_bounds: RefCell::new(ByteCache::new(4096)),
            viewports: RefCell::new(ByteCache::new(VIEWPORT_CACHE_BYTES)),
            cached_words: RefCell::new(None),
            has_text: OnceCell::new(),
        }
    }

    fn page_dimensions(&self, idx: usize) -> Result<(f64, f64)> {
        if let Some(dimensions) = self.dimensions.borrow_mut().get(&idx) {
            return Ok(dimensions);
        }
        let dimensions = self.doc.page_dimensions(idx)?;
        self.dimensions
            .borrow_mut()
            .insert(idx, dimensions, std::mem::size_of_val(&dimensions));
        Ok(dimensions)
    }

    /// Reuse sufficient source detail, upgrading only when needed.
    fn page_bitmap(&self, idx: usize, width: u32) -> Result<Arc<DynamicImage>> {
        cached_bitmap(&self.cached, (idx, false), width, || {
            self.doc.render_page(idx, width)
        })
    }

    fn content_bounds(&self, idx: usize, config: ImageConfig) -> Result<ContentBounds> {
        if !config.fit.is_smart() {
            return Ok(ContentBounds::PAGE);
        }
        if let Some(bounds) = self.content_bounds.borrow_mut().get(&idx) {
            return Ok(bounds);
        }
        let _timing = crate::viewer::profile::PdfTimer::start("content_bounds");
        let dimensions = self.page_dimensions(idx)?;
        // At most about one megapixel, including tall pages. The preview is
        // discarded immediately; only four coordinates survive in the cache.
        let ratio = dimensions.0 / dimensions.1;
        let size = (
            (1024.0 * ratio.min(1.0)).floor().max(1.0) as u32,
            (1024.0 / ratio.max(1.0)).floor().max(1.0) as u32,
        );
        let preview = PdfViewport {
            size,
            scale: (
                (f64::from(size.0) / dimensions.0) as f32,
                (f64::from(size.1) / dimensions.1) as f32,
            ),
            offset: (0.0, 0.0),
            page_size: (size.0 as f32, size.1 as f32),
            content_bounds: ContentBounds::PAGE,
            rotation: Default::default(),
        };
        let bounds = self
            .doc
            .render_viewport(idx, preview)
            .map(|preview| ContentBounds::detect(&preview.pixels, dimensions))
            .unwrap_or(ContentBounds::PAGE);
        self.content_bounds
            .borrow_mut()
            .insert(idx, bounds, std::mem::size_of_val(&bounds));
        Ok(bounds)
    }

    fn fitted_bitmap(
        &self,
        idx: usize,
        width: u32,
        config: ImageConfig,
    ) -> Result<Arc<DynamicImage>> {
        let bounds = self.content_bounds(idx, config)?;
        if bounds == ContentBounds::PAGE {
            return self.page_bitmap(idx, width);
        }
        cached_bitmap(&self.cached, (idx, true), width, || {
            self.page_bitmap(idx, width)
                .map(|image| bounds.crop(&image))
        })
    }

    fn direct_viewport(
        &self,
        idx: usize,
        grid: (u32, u32),
        config: ImageConfig,
        args: RenderArgs,
        band_rows: Option<u16>,
    ) -> Result<PagedRender> {
        let _timing = crate::viewer::profile::PdfTimer::start("viewport_prepare");
        let view = native_view(grid, args);
        let (cols, rows) = view.viewport();
        let (cw, ch) = args.graphics.cell_pixels(args.term.cell_h_over_w);
        let mut request = PdfViewport::fit_content(
            config.rotation.dimensions(self.page_dimensions(idx)?),
            self.content_bounds(idx, config)?.rotated(config.rotation),
            config.margin,
            view,
            (args.scroll_x, args.scroll_y),
            bounded_pixels(cols, rows, cw, ch),
        )?;
        request.rotation = config.rotation;
        if let Some(band_rows) = band_rows {
            anyhow::ensure!(
                request.size.1.is_multiple_of(rows),
                "fractional band row height"
            );
            request.size.1 = request.size.1 / rows * u32::from(band_rows);
        }
        let pixels = self.doc.render_viewport(idx, request)?;
        let config = ImageConfig {
            style_mode: args.style_mode,
            ..config
        };
        let mut render = finish_bitmap(
            pixels.pixels,
            config,
            view,
            args.graphics.resolve(config.mode, args.style_mode),
            pixels.opacity,
        );
        if let Some(band_rows) = band_rows
            && let Some(bitmap) = &mut render.bitmap
        {
            bitmap.source_rows = band_rows;
        }
        Ok(render)
    }

    fn band_viewport(
        &self,
        idx: usize,
        grid: (u32, u32),
        config: ImageConfig,
        args: RenderArgs,
    ) -> Option<PagedRender> {
        let view = native_view(grid, args);
        let (cols, rows) = view.viewport();
        let (cw, ch) = args.graphics.cell_pixels(args.term.cell_h_over_w);
        let band = Band::new(
            view,
            args.scroll_y,
            bounded_pixels(cols, rows, cw, ch),
            config,
            args.graphics.resolve(config.mode, args.style_mode),
        )?;
        let args = RenderArgs {
            scroll_y: band.start,
            ..args
        };
        let mut key = ViewportKey::new(idx, config, args);
        key.source_rows = band.rows;
        if let Some(render) = self.viewports.borrow_mut().get(&key) {
            return Some(band.place(render));
        }
        // A failed overscan allocation or render falls through to the normal
        // viewport and whole-page fallback paths, with independent cache keys.
        let render = self
            .direct_viewport(idx, grid, config, args, Some(band.rows))
            .ok()?;
        let bitmap = render.bitmap.as_ref()?;
        self.viewports
            .borrow_mut()
            .insert(key, render.clone(), bitmap.rgba.len());
        Some(band.place(render))
    }

    fn sampled_viewport(
        &self,
        idx: usize,
        width: u32,
        grid: (u32, u32),
        config: ImageConfig,
        args: RenderArgs,
    ) -> Result<PagedRender> {
        let img = self.fitted_bitmap(idx, width, config)?;
        let sampled_margin = (f64::from(config.margin)
            * f64::from(config.rotation.dimensions((img.width(), img.height())).0)
            / f64::from(PDF_SOURCE_WIDTH_PX))
        .round() as u32;
        Ok(render_shared_image_window_with_grid(
            img,
            ImageConfig {
                margin: sampled_margin,
                ..config
            },
            args,
            Some(grid),
        )
        .0)
    }

    /// Get page `idx`'s positioned words, extracting on a single-slot
    /// cache miss.
    fn page_words(&self, idx: usize) -> Result<Arc<PageWords>> {
        if let Some((i, w)) = self.cached_words.borrow().as_ref()
            && *i == idx
        {
            return Ok(Arc::clone(w));
        }
        let words = Arc::new(self.doc.page_words(idx)?);
        *self.cached_words.borrow_mut() = Some((idx, Arc::clone(&words)));
        Ok(words)
    }
}

impl PageRenderer for PdfPageRenderer {
    fn page_count(&self) -> usize {
        self.doc.page_count()
    }

    fn supports_smart_fit(&self) -> bool {
        true
    }

    fn supports_text_overlay(&self) -> bool {
        *self
            .has_text
            .get_or_init(|| self.doc.has_extractable_text())
    }

    fn render_page(
        &self,
        idx: usize,
        config: ImageConfig,
        args: RenderArgs,
        warnings: &mut Vec<String>,
    ) -> Result<PagedRender> {
        let args = RenderArgs {
            text_overlay: args.text_overlay && config.rotation.degrees() == 0,
            ..args
        };
        let native = args.term.cols > 0
            && args.term.rows > 0
            && !args.text_overlay
            && args
                .graphics
                .resolve(config.mode, args.style_mode)
                .is_native();
        let layout = if native {
            self.page_dimensions(idx).and_then(|dimensions| {
                self.content_bounds(idx, config).map(|bounds| {
                    native_layout(
                        config.rotation.dimensions(bounds.dimensions(dimensions)),
                        config,
                        args,
                    )
                })
            })
        } else {
            Ok((PDF_SOURCE_WIDTH_PX, (0, 0)))
        };
        let (width, grid) = match layout {
            Ok(layout) => layout,
            Err(e) => {
                warnings.push(format!("page {}: render failed: {e:#}", idx + 1));
                return Ok(image_placeholder(
                    &format!("[page {} render failed]", idx + 1),
                    args.term,
                ));
            }
        };
        if native && let Some(render) = self.band_viewport(idx, grid, config, args) {
            return Ok(render);
        }
        let key = ViewportKey::new(idx, config, args);
        if native && let Some(render) = self.viewports.borrow_mut().get(&key) {
            return Ok(render);
        }
        if native {
            let render = with_fallback(
                || self.direct_viewport(idx, grid, config, args, None),
                || self.sampled_viewport(idx, width, grid, config, args),
            );
            let render = match render {
                Ok(render) => render,
                Err(e) => {
                    warnings.push(format!("page {}: render failed: {e:#}", idx + 1));
                    return Ok(image_placeholder(
                        &format!("[page {} render failed]", idx + 1),
                        args.term,
                    ));
                }
            };
            if let Some(bitmap) = &render.bitmap {
                self.viewports
                    .borrow_mut()
                    .insert(key, render.clone(), bitmap.rgba.len());
            }
            return Ok(render);
        }
        let img = match self.fitted_bitmap(idx, width, config) {
            Ok(img) => img,
            Err(e) => {
                warnings.push(format!("page {}: render failed: {e:#}", idx + 1));
                return Ok(image_placeholder(
                    &format!("[page {} render failed]", idx + 1),
                    args.term,
                ));
            }
        };
        let config = if config.fit.is_smart() || config.rotation.degrees() != 0 {
            ImageConfig {
                margin: (f64::from(config.margin)
                    * f64::from(config.rotation.dimensions((img.width(), img.height())).0)
                    / f64::from(PDF_SOURCE_WIDTH_PX))
                .round() as u32,
                ..config
            }
        } else {
            config
        };
        if !args.text_overlay {
            return Ok(render_shared_image_window(img, config, args));
        }
        let (mut render, map) = render_shared_image_window_mapped(img, config, args);
        match self.page_words(idx) {
            Ok(words) => {
                let bounds = self.content_bounds(idx, config)?;
                let cells = if bounds == ContentBounds::PAGE {
                    text_overlay::layout(&words, &map, config.margin)
                } else {
                    text_overlay::layout_fitted(&words, &map, config.margin, bounds)
                };
                for (row, line) in render.lines.iter_mut().enumerate() {
                    if let Some(row_cells) = cells.get(&(row as u32)) {
                        *line = text_overlay::splice(line, row_cells);
                    }
                }
            }
            Err(e) => {
                warnings.push(format!("page {}: text overlay failed: {e:#}", idx + 1));
            }
        }
        Ok(render)
    }
}

fn native_view(grid: (u32, u32), args: RenderArgs) -> ZoomedView {
    ZoomedView {
        base_cols: grid.0,
        base_rows: grid.1,
        term_cols: args.term.cols,
        term_rows: args.term.rows,
        zoom: args.zoom.factor(),
    }
}

fn with_fallback<T>(
    direct: impl FnOnce() -> Result<T>,
    fallback: impl FnOnce() -> Result<T>,
) -> Result<T> {
    direct().or_else(|direct_error| {
        fallback().map_err(|error| {
            error.context(format!(
                "direct viewport failed: {direct_error:#}; fallback failed"
            ))
        })
    })
}

fn cached_bitmap<K: PartialEq>(
    cache: &RefCell<ByteCache<K, CachedPage>>,
    idx: K,
    width: u32,
    render: impl FnOnce() -> Result<DynamicImage>,
) -> Result<Arc<DynamicImage>> {
    if let Some(page) = cache.borrow_mut().get(&idx)
        && page.width >= width
    {
        return Ok(page.bitmap);
    }
    let bitmap = Arc::new(render()?);
    cache.borrow_mut().insert(
        idx,
        CachedPage {
            width,
            bitmap: Arc::clone(&bitmap),
        },
        bitmap.as_bytes().len(),
    );
    Ok(bitmap)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ViewportKey {
    rotation: crate::viewer::image_render::Rotation,
    page: usize,
    source_rows: u16,
    cols: u32,
    rows: u32,
    aspect: u64,
    cell_pixels: (u32, u32),
    zoom: u32,
    pan: (u32, u32),
    width: u32,
    margin: u32,
    background: crate::viewer::image_render::Background,
    fit: crate::viewer::image_render::FitMode,
    style: peek_theme::StyleMode,
    protocol: crate::viewer::image_render::ImageMode,
}

impl ViewportKey {
    fn new(page: usize, config: ImageConfig, args: RenderArgs) -> Self {
        Self {
            rotation: config.rotation,
            page,
            source_rows: 0,
            cols: args.term.cols,
            rows: args.term.rows,
            aspect: args.term.cell_h_over_w.to_bits(),
            cell_pixels: args.graphics.cell_pixels(args.term.cell_h_over_w),
            zoom: args.zoom.factor().to_bits(),
            pan: (args.scroll_x, args.scroll_y),
            width: config.width,
            margin: config.margin,
            background: config.background,
            fit: config.fit,
            style: args.style_mode,
            protocol: args.graphics.resolve(config.mode, args.style_mode),
        }
    }
}

/// Use the historical source dimensions only for geometry, so changing
/// sample density cannot move the page or alter pan bounds.
fn native_layout(
    dimensions: (f64, f64),
    config: ImageConfig,
    args: RenderArgs,
) -> (u32, (u32, u32)) {
    let (_, reference_height) = reference_size(dimensions);
    let padding = config.margin.saturating_mul(2);
    let grid = compute_grid(
        PDF_SOURCE_WIDTH_PX.saturating_add(padding),
        reference_height.saturating_add(padding),
        args.term,
        config.width,
        config.fit,
    );
    let (cw, ch) = args.graphics.cell_pixels(args.term.cell_h_over_w);
    let required = (f64::from(grid.0) * f64::from(cw))
        .max(f64::from(grid.1) * f64::from(ch) * dimensions.0 / dimensions.1)
        * f64::from(args.zoom.factor())
        * 1.25;
    let bucket = [512, 1024, 2048, 4096]
        .into_iter()
        .find(|&width| f64::from(width) >= required)
        .unwrap_or(4096);
    (bucket, grid)
}

#[cfg(test)]
mod tests {
    use peek_io::InputSource;
    use peek_theme::StyleMode;

    use super::*;
    use crate::types::pdf::package;
    use crate::viewer::image_render::{Background, FitMode, ImageMode, TermSize, ZoomLevel};

    /// Open the text-heavy fixture, or `None` when Pdfium isn't
    /// available in this environment (CI runs without the dylib) —
    /// callers skip in that case rather than fail.
    fn fixture_doc() -> Option<Doc> {
        let path = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .join("test-books/frankenstein.pdf");
        match package::open_doc(&InputSource::File(path)) {
            Ok(doc) => Some(doc),
            Err(e) => {
                eprintln!("skipping: pdfium unavailable ({e:#})");
                None
            }
        }
    }

    fn config() -> ImageConfig {
        ImageConfig {
            rotation: Default::default(),
            mode: ImageMode::from_str("block"),
            width: 0,
            background: Background::from_str("auto"),
            margin: 0,
            style_mode: StyleMode::Plain,
            edge_density: 0.1,
            fit: FitMode::FitWidth,
        }
    }

    fn args(zoom: f32, text_overlay: bool) -> RenderArgs {
        RenderArgs {
            graphics: Default::default(),
            term: TermSize {
                cols: 100,
                rows: 50,
                cell_h_over_w: 2.0,
            },
            zoom: ZoomLevel::new(zoom),
            scroll_x: 0,
            scroll_y: 0,
            style_mode: StyleMode::Plain,
            text_overlay,
        }
    }

    fn assert_smart_fits() {
        let Some(doc) = fixture_doc() else {
            return;
        };
        let renderer = PdfPageRenderer::new(doc);
        let ordinary = config();
        let smart = ImageConfig {
            fit: FitMode::FitWidthSmart,
            ..ordinary
        };
        assert_eq!(
            renderer.content_bounds(1, ordinary).expect("ordinary"),
            ContentBounds::PAGE
        );
        assert!(renderer.content_bounds.borrow_mut().get(&1).is_none());
        let bounds = renderer.content_bounds(1, smart).expect("bounds");
        assert!(bounds.left > 0.05 && bounds.right < 0.95, "{bounds:?}");
        assert_eq!(renderer.content_bounds.borrow_mut().get(&1), Some(bounds));
        let source = renderer.fitted_bitmap(1, 512, ordinary).expect("source");
        let crop = renderer.fitted_bitmap(1, 512, smart).expect("crop");
        assert!(crop.width() < source.width());
        assert!(crop.height() <= source.height());
        assert!(Arc::ptr_eq(
            &crop,
            &renderer.fitted_bitmap(1, 512, smart).expect("cached crop")
        ));
        let mut a = args(1.0, false);
        a.style_mode = StyleMode::TrueColor;
        a.graphics = crate::viewer::image_render::GraphicsCapabilities {
            kitty: true,
            cell_width: 8,
            cell_height: 16,
            ..Default::default()
        };
        let mut warnings = Vec::new();
        for fit in [
            FitMode::ContainSmart,
            FitMode::FitWidthSmart,
            FitMode::FitHeightSmart,
        ] {
            let c = ImageConfig {
                fit,
                mode: ImageMode::Kitty,
                ..smart
            };
            let render = renderer
                .render_page(1, c, a, &mut warnings)
                .expect("smart native view");
            assert!(render.bitmap.is_some());
            if fit == FitMode::ContainSmart {
                assert!(
                    render.effective_cols <= a.term.cols && render.effective_rows <= a.term.rows
                );
            }
            let cached = renderer
                .render_page(1, c, a, &mut warnings)
                .expect("cached view");
            assert!(
                render
                    .bitmap
                    .unwrap()
                    .same_content(cached.bitmap.as_ref().unwrap())
            );
        }
        assert!(warnings.is_empty(), "{warnings:?}");
        let padded = renderer
            .render_page(
                1,
                ImageConfig {
                    fit: FitMode::FitWidthSmart,
                    mode: ImageMode::Kitty,
                    margin: 100,
                    background: Background::Black,
                    ..smart
                },
                a,
                &mut warnings,
            )
            .expect("smart margins with background");
        let bitmap = padded.bitmap.expect("padded native image");
        assert_eq!(
            &bitmap.rgba[..4],
            &[0, 0, 0, 255],
            "custom padding must stay outside paper"
        );
        assert!(
            bitmap
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[..3] == [255, 255, 255]),
            "paper must remain white inside padding"
        );
        let with_overlay = RenderArgs {
            text_overlay: true,
            ..a
        };
        let turned = renderer
            .render_page(
                1,
                ImageConfig {
                    rotation: crate::viewer::image_render::Rotation::Deg90,
                    mode: ImageMode::Kitty,
                    ..smart
                },
                with_overlay,
                &mut warnings,
            )
            .expect("rotated overlay preference");
        assert!(
            turned.bitmap.is_some(),
            "rotation temporarily uses the actual PDF image"
        );
        let upright = renderer
            .render_page(
                1,
                ImageConfig {
                    mode: ImageMode::Kitty,
                    ..smart
                },
                with_overlay,
                &mut warnings,
            )
            .expect("upright overlay restored");
        assert!(
            upright.bitmap.is_none(),
            "upright views restore the enabled text overlay"
        );
        // Glyph rendering and the positioned text overlay use the same crop.
        for overlay in [false, true] {
            let render = renderer
                .render_page(1, smart, args(1.0, overlay), &mut warnings)
                .expect("glyph view");
            assert!(!render.lines.is_empty());
        }
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn source_revisits_and_upgrades_only_render_when_needed() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let cache = RefCell::new(ByteCache::new(1024));
        let load = |page, width| {
            cached_bitmap(&cache, page, width, || {
                calls.set(calls.get() + 1);
                Ok(DynamicImage::new_rgba8(width, 4))
            })
            .expect("bitmap")
        };
        let first = load(0, 4);
        load(1, 4);
        let revisited = load(0, 4);
        assert!(Arc::ptr_eq(&first, &revisited));
        assert_eq!(calls.get(), 2);
        let upgraded = load(0, 8);
        assert!(!Arc::ptr_eq(&first, &upgraded));
        assert!(Arc::ptr_eq(&upgraded, &load(0, 4)));
        assert_eq!(calls.get(), 3);
        assert!(cached_bitmap(&cache, 2, 4, || anyhow::bail!("failed raster")).is_err());
        load(2, 4);
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn viewport_key_tracks_every_native_render_input() {
        let c = config();
        let a = args(1.0, false);
        let key = ViewportKey::new(0, c, a);
        let different = |c, a| assert!(key != ViewportKey::new(0, c, a));
        different(ImageConfig { margin: 2, ..c }, a);
        different(ImageConfig { width: 40, ..c }, a);
        different(
            ImageConfig {
                fit: FitMode::Contain,
                ..c
            },
            a,
        );
        different(
            ImageConfig {
                background: Background::White,
                ..c
            },
            a,
        );
        different(
            c,
            RenderArgs {
                style_mode: StyleMode::Grayscale,
                ..a
            },
        );
        different(
            c,
            RenderArgs {
                zoom: ZoomLevel::new(2.0),
                ..a
            },
        );
        different(c, RenderArgs { scroll_x: 1, ..a });
        different(c, RenderArgs { scroll_y: 1, ..a });
        different(
            c,
            RenderArgs {
                term: TermSize {
                    cols: 101,
                    ..a.term
                },
                ..a
            },
        );
        different(
            c,
            RenderArgs {
                term: TermSize { rows: 51, ..a.term },
                ..a
            },
        );
        different(
            c,
            RenderArgs {
                term: TermSize {
                    cell_h_over_w: 1.5,
                    ..a.term
                },
                ..a
            },
        );
        different(
            c,
            RenderArgs {
                graphics: crate::viewer::image_render::GraphicsCapabilities {
                    cell_width: 20,
                    ..a.graphics
                },
                ..a
            },
        );
        assert!(key != ViewportKey::new(1, c, a));
        let native_args = RenderArgs {
            style_mode: StyleMode::TrueColor,
            graphics: crate::viewer::image_render::GraphicsCapabilities {
                kitty: true,
                sixel: true,
                ..a.graphics
            },
            ..a
        };
        assert!(
            ViewportKey::new(
                0,
                ImageConfig {
                    mode: ImageMode::Kitty,
                    ..c
                },
                native_args
            ) != ViewportKey::new(
                0,
                ImageConfig {
                    mode: ImageMode::Sixel,
                    ..c
                },
                native_args
            )
        );
    }

    #[test]
    fn sampling_buckets_preserve_geometry() {
        let dimensions = (595.0, 842.0);
        let mut a = args(1.0, false);
        a.graphics = crate::viewer::image_render::GraphicsCapabilities {
            kitty: true,
            cell_width: 10,
            cell_height: 20,
            ..Default::default()
        };
        let mut c = config();
        c.mode = ImageMode::Kitty;
        let (low, grid) = native_layout(dimensions, c, a);
        assert_eq!(low, 2048);
        a.zoom = ZoomLevel::new(4.0);
        let (high, same_grid) = native_layout(dimensions, c, a);
        assert_eq!(high, 4096);
        assert_eq!(grid, same_grid);
        for fit in [FitMode::Contain, FitMode::FitWidth, FitMode::FitHeight] {
            c.fit = fit;
            c.margin = 12;
            for dimensions in [(595.0, 842.0), (842.0, 595.0), (1.0, 1_000_000.0)] {
                let (bucket, grid) = native_layout(dimensions, c, a);
                assert!([512, 1024, 2048, 4096].contains(&bucket));
                assert!(grid.0 > 0 && grid.1 > 0);
            }
        }
    }

    #[test]
    fn raster_allocations_are_bounded_before_rendering() {
        for (w, h) in [(595.0, 842.0), (842.0, 595.0), (1.0, 1e20), (1e20, 1.0)] {
            for bucket in [512, 1024, 2048, 4096] {
                let (rw, rh) = package::raster_dimensions(w, h, bucket).expect("dimensions");
                assert!(rw > 0 && rh > 0);
                assert!(u64::from(rw) * u64::from(rh) <= 32_000_000);
            }
        }
        assert!(package::raster_dimensions(0.0, 10.0, 4096).is_err());
        assert!(package::raster_dimensions(f64::NAN, 10.0, 4096).is_err());
    }

    fn assert_viewport_content_scale(doc: Doc) {
        use crate::types::image::pipeline::render::compute_grid;
        use crate::viewer::image_render::zoom::ZoomedView;
        let renderer = PdfPageRenderer::new(doc);
        let mut c = config();
        c.mode = ImageMode::Kitty;
        c.style_mode = StyleMode::TrueColor;
        let mut a = args(1.0, false);
        a.style_mode = StyleMode::TrueColor;
        a.term = TermSize {
            cols: 40,
            rows: 24,
            cell_h_over_w: 2.0,
        };
        a.graphics = crate::viewer::image_render::GraphicsCapabilities {
            kitty: true,
            cell_width: 8,
            cell_height: 16,
            ..Default::default()
        };
        let mut warnings = Vec::new();
        for page in 0..2 {
            let (pw, ph) = renderer.doc.page_dimensions(page).expect("page dimensions");
            let reference_height = (4096.0 * ph / pw).round() as u32;
            for fit in [FitMode::Contain, FitMode::FitWidth, FitMode::FitHeight] {
                c.fit = fit;
                for margin in [0, 16] {
                    c.margin = margin;
                    for zoom in [1.0, 2.0] {
                        a.zoom = ZoomLevel::new(zoom);
                        a.scroll_x = 3;
                        a.scroll_y = 5;
                        let (cols, rows) = compute_grid(
                            4096 + 2 * margin,
                            reference_height + 2 * margin,
                            a.term,
                            0,
                            fit,
                        );
                        let view = ZoomedView {
                            base_cols: cols,
                            base_rows: rows,
                            term_cols: a.term.cols,
                            term_rows: a.term.rows,
                            zoom,
                        };
                        let (ec, er) = view.effective();
                        let (vc, vr) = view.viewport();
                        let (mut sx, mut sy) = (a.scroll_x, a.scroll_y);
                        view.clamp_scroll(&mut sx, &mut sy);
                        let render = renderer
                            .render_page(page, c, a, &mut warnings)
                            .expect("viewport");
                        assert_eq!((render.effective_cols, render.effective_rows), (ec, er));
                        let bitmap = render.bitmap.expect("native pixels");
                        let visible_height =
                            bitmap.height * u32::from(bitmap.rows) / u32::from(bitmap.source_rows);
                        let pixel_offset = bitmap.height * u32::from(bitmap.row_offset)
                            / u32::from(bitmap.source_rows);
                        let mut checked = 0;
                        for y in 0..16 {
                            for x in 0..16 {
                                let px = (2 * x + 1) * bitmap.width / 32;
                                let py = (2 * y + 1) * visible_height / 32;
                                let rx = (f64::from(sx)
                                    + (f64::from(px) + 0.5) * f64::from(vc)
                                        / f64::from(bitmap.width))
                                    / f64::from(ec)
                                    * f64::from(4096 + 2 * margin);
                                let ry = (f64::from(sy)
                                    + (f64::from(py) + 0.5) * f64::from(vr)
                                        / f64::from(visible_height))
                                    / f64::from(er)
                                    * f64::from(reference_height + 2 * margin);
                                let nx = (rx - f64::from(margin)) / 4096.0;
                                let ny = (ry - f64::from(margin)) / f64::from(reference_height);
                                // Ignore filter fringes while checking the rectangle's interior and exterior.
                                if [0.15, 0.85]
                                    .into_iter()
                                    .any(|edge| (nx - edge).abs() < 0.02)
                                    || [0.2, 0.8].into_iter().any(|edge| (ny - edge).abs() < 0.02)
                                {
                                    continue;
                                }
                                let expected_red =
                                    (0.15..0.85).contains(&nx) && (0.2..0.8).contains(&ny);
                                let offset =
                                    (((py + pixel_offset) * bitmap.width + px) * 4) as usize;
                                let rgb = &bitmap.rgba[offset..offset + 3];
                                let actual_red = rgb[0] > 220 && rgb[1] < 40 && rgb[2] < 40;
                                assert_eq!(
                                    actual_red, expected_red,
                                    "page={page}, fit={fit:?}, margin={margin}, zoom={zoom}, position=({nx:.3},{ny:.3})"
                                );
                                checked += 1;
                            }
                        }
                        assert!(checked > 128);
                        let cached = renderer
                            .render_page(page, c, a, &mut warnings)
                            .expect("cached viewport");
                        assert!(
                            bitmap.same_content(cached.bitmap.as_ref().expect("cached pixels"))
                        );
                    }
                }
            }
        }
        assert!(warnings.is_empty(), "{warnings:?}");
        for page in 0..2 {
            assert!(
                renderer.cached.borrow_mut().get(&(page, false)).is_none(),
                "direct views must not retain source rasters"
            );
        }
    }

    fn assert_band_scrolling(doc: Doc, rotation: crate::viewer::image_render::Rotation) {
        use image::GenericImageView;
        let renderer = PdfPageRenderer::new(doc);
        let mut c = config();
        c.mode = ImageMode::Kitty;
        c.rotation = rotation;
        let mut a = args(4.0, false);
        a.style_mode = StyleMode::TrueColor;
        a.term = TermSize {
            cols: 40,
            rows: 24,
            cell_h_over_w: 2.0,
        };
        a.graphics = crate::viewer::image_render::GraphicsCapabilities {
            kitty: true,
            cell_width: 8,
            cell_height: 16,
            ..Default::default()
        };
        let mut warnings = Vec::new();
        let first = renderer.render_page(0, c, a, &mut warnings).expect("first");
        let bitmap = first.bitmap.expect("pixels");
        assert!(bitmap.source_rows > bitmap.rows);
        let max_y = first.effective_rows - first.viewport_rows;
        for y in [1, 2, 23, 24, 25, max_y, 0] {
            a.scroll_y = y;
            let render = renderer
                .render_page(0, c, a, &mut warnings)
                .expect("scroll");
            let b = render.bitmap.expect("band");
            if y <= 24 {
                assert!(
                    bitmap.same_image(&b),
                    "scroll must reuse pixels within the band"
                );
            }
            assert!(u32::from(b.row_offset) + u32::from(b.rows) <= u32::from(b.source_rows));
            let (_, grid) = native_layout(
                rotation.dimensions(renderer.doc.page_dimensions(0).expect("size")),
                c,
                a,
            );
            let direct = renderer
                .direct_viewport(0, grid, c, a, None)
                .expect("direct reference")
                .bitmap
                .expect("reference pixels");
            let visible =
                image::RgbaImage::from_raw(b.width, b.height, b.rgba.to_vec()).expect("image");
            let top = u32::from(b.row_offset) * b.height / u32::from(b.source_rows);
            let height = u32::from(b.rows) * b.height / u32::from(b.source_rows);
            let cropped = visible.view(0, top, b.width, height).to_image();
            assert!(
                cropped.as_raw() == direct.rgba.as_ref(),
                "band geometry changed at row {y}"
            );
        }
        for background in [Background::Black, Background::White] {
            c.margin = 16;
            c.background = background;
            a.scroll_y = 0;
            let first = renderer
                .render_page(0, c, a, &mut warnings)
                .expect("margin band")
                .bitmap
                .expect("pixels");
            a.scroll_y = 1;
            let moved = renderer
                .render_page(0, c, a, &mut warnings)
                .expect("margin scroll")
                .bitmap
                .expect("pixels");
            assert!(first.same_image(&moved));
            let (_, grid) = native_layout(
                rotation.dimensions(renderer.doc.page_dimensions(0).expect("size")),
                c,
                a,
            );
            let direct = renderer
                .direct_viewport(0, grid, c, a, None)
                .expect("margin reference")
                .bitmap
                .expect("pixels");
            let image = image::RgbaImage::from_raw(moved.width, moved.height, moved.rgba.to_vec())
                .expect("image");
            let top = moved.height / u32::from(moved.source_rows);
            let height = top * u32::from(moved.rows);
            assert!(
                image.view(0, top, moved.width, height).to_image().as_raw() == direct.rgba.as_ref(),
                "margin background={background:?}"
            );
        }
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    fn assert_backgrounds_and_colors(doc: Doc) {
        let renderer = PdfPageRenderer::new(doc);
        let mut c = config();
        c.mode = ImageMode::Kitty;
        c.fit = FitMode::Contain;
        c.margin = 256;
        let mut a = args(1.0, false);
        a.term = TermSize {
            cols: 40,
            rows: 24,
            cell_h_over_w: 2.0,
        };
        a.graphics = crate::viewer::image_render::GraphicsCapabilities {
            kitty: true,
            cell_width: 8,
            cell_height: 16,
            ..Default::default()
        };
        let mut warnings = Vec::new();
        for (background, expected) in [
            (Background::Auto, [0, 0, 0]),
            (Background::Black, [0, 0, 0]),
            (Background::White, [255, 255, 255]),
            (Background::Checkerboard, [204, 204, 204]),
        ] {
            c.background = background;
            for style in [
                StyleMode::TrueColor,
                StyleMode::Grayscale,
                StyleMode::Ansi16,
                StyleMode::Ansi256,
            ] {
                a.style_mode = style;
                let bitmap = renderer
                    .render_page(0, c, a, &mut warnings)
                    .expect("background")
                    .bitmap
                    .expect("native");
                assert_eq!(
                    &bitmap.rgba[..3],
                    &style.pixel_rgb(expected),
                    "margin background"
                );
                let center = ((bitmap.height / 2 * bitmap.width + bitmap.width / 2) * 4) as usize;
                assert_eq!(
                    &bitmap.rgba[center..center + 3],
                    &style.pixel_rgb([255, 0, 0]),
                    "page color"
                );
                assert!(bitmap.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            }
        }
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn direct_failure_uses_fallback_and_retains_both_errors_on_failure() {
        let unused = || -> Result<u32> { panic!("fallback called after direct success") };
        assert_eq!(with_fallback(|| Ok(7), unused).expect("direct"), 7);
        assert_eq!(
            with_fallback(|| anyhow::bail!("direct error"), || Ok(9)).expect("fallback"),
            9
        );
        let error = with_fallback::<u32>(
            || anyhow::bail!("direct error"),
            || anyhow::bail!("source error"),
        )
        .expect_err("both failed");
        let message = format!("{error:#}");
        assert!(message.contains("direct error") && message.contains("source error"));
    }

    /// Keep all Pdfium rendering checks in one test because its process-wide
    /// state cannot be exercised concurrently by independent test threads.
    #[test]
    fn text_overlay_end_to_end() {
        let Some(doc) = fixture_doc() else { return };
        assert_smart_fits();
        let scale_fixture = package::render_tests::assert_source_scale();
        package::render_tests::assert_direct_regions();
        package::render_tests::assert_opacity_contract();
        for rotation in [
            crate::viewer::image_render::Rotation::Deg0,
            crate::viewer::image_render::Rotation::Deg90,
            crate::viewer::image_render::Rotation::Deg180,
            crate::viewer::image_render::Rotation::Deg270,
        ] {
            assert_band_scrolling(scale_fixture.clone(), rotation);
        }
        assert_backgrounds_and_colors(scale_fixture.clone());
        assert_viewport_content_scale(scale_fixture);

        // Page 1 (the first text page — page 0 is a cover image):
        // extraction yields words with sane in-page geometry.
        let words = doc.page_words(1).expect("page words");
        assert!(words.page_w > 0.0 && words.page_h > 0.0);
        assert!(
            words.words.len() >= 5,
            "expected a handful of words on the first text page, got {}",
            words.words.len()
        );
        for w in &words.words {
            assert!(!w.text.is_empty());
            assert!(w.width > 0.0 && w.height > 0.0, "{}: empty box", w.text);
            assert!(
                w.left >= -1.0 && w.left + w.width <= words.page_w + 1.0,
                "{}: x range outside page",
                w.text
            );
            assert!(
                w.top >= -1.0 && w.top + w.height <= words.page_h + 1.0,
                "{}: y range outside page",
                w.text
            );
        }

        // At a zoom where a text line spans ≳1 cell row, the overlay
        // must put real words from the text layer into the rendered
        // lines.
        let renderer = PdfPageRenderer::new(doc);
        assert!(renderer.supports_text_overlay());
        let mut warnings = Vec::new();
        let render = renderer
            .render_page(1, config(), args(4.0, true), &mut warnings)
            .expect("render");
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        let joined = render.lines.join("\n");
        let hit = words
            .words
            .iter()
            .filter(|w| w.text.len() >= 4)
            .any(|w| joined.contains(&w.text));
        assert!(hit, "no extracted word found in overlaid render:\n{joined}");

        // Overlay off → no recognizable words (the toggle actually
        // gates the splice).
        let render = renderer
            .render_page(1, config(), args(4.0, false), &mut warnings)
            .expect("render");
        let joined = render.lines.join("\n");
        let hit = words
            .words
            .iter()
            .filter(|w| w.text.len() >= 6)
            .any(|w| joined.contains(&w.text));
        assert!(!hit, "plain render unexpectedly contains text-layer words");

        // Keep native and glyph coverage in the same test because Pdfium
        // uses process-wide state that cannot be exercised concurrently.
        let mut native_config = config();
        native_config.mode = ImageMode::Auto;
        native_config.style_mode = StyleMode::TrueColor;
        let mut native_args = args(2.0, false);
        native_args.style_mode = StyleMode::TrueColor;
        native_args.graphics = crate::viewer::image_render::GraphicsCapabilities {
            preferred: Some(ImageMode::Kitty),
            kitty: true,
            cell_width: 10,
            cell_height: 20,
            ..Default::default()
        };
        let native = renderer
            .render_page(1, native_config, native_args, &mut warnings)
            .expect("native PDF");
        let bitmap = native.bitmap.expect("PDF pixels");
        assert!(bitmap.width <= 4096 && bitmap.height <= 4096);
        assert!(bitmap.cols <= 100 && bitmap.rows <= 50);
        let again = renderer
            .render_page(1, native_config, native_args, &mut warnings)
            .expect("cached native");
        assert!(bitmap.same_content(again.bitmap.as_ref().expect("cached pixels")));
        let other = renderer
            .render_page(2, native_config, native_args, &mut warnings)
            .expect("other page");
        assert!(other.bitmap.is_some());
        let revisited = renderer
            .render_page(1, native_config, native_args, &mut warnings)
            .expect("revisited page");
        assert!(bitmap.same_content(revisited.bitmap.as_ref().expect("revisited pixels")));
        let first = renderer
            .page_bitmap(1, PDF_SOURCE_WIDTH_PX)
            .expect("source");
        let cached = renderer
            .page_bitmap(1, PDF_SOURCE_WIDTH_PX)
            .expect("cached source");
        assert!(Arc::ptr_eq(&first, &cached));
        assert_eq!(first.width(), PDF_SOURCE_WIDTH_PX);
        assert!(
            first.height() > first.width(),
            "portrait height is not capped to the target width"
        );
        drop((first, cached));
        native_args.text_overlay = true;
        let overlay = renderer
            .render_page(1, native_config, native_args, &mut warnings)
            .expect("overlay");
        assert!(overlay.bitmap.is_none() && !overlay.lines.is_empty());
        native_args.text_overlay = false;
        native_args.scroll_y = 10;
        let panned = renderer
            .render_page(1, native_config, native_args, &mut warnings)
            .expect("pan");
        assert!(panned.bitmap.is_some());
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        let failed = renderer
            .render_page(
                renderer.page_count() + 1,
                native_config,
                native_args,
                &mut warnings,
            )
            .expect("placeholder");
        assert!(failed.bitmap.is_none());
        assert!(!warnings.is_empty());
    }
}
