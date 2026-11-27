//! Rasterize PDF pages for native graphics or glyph output through the
//! shared paged-image renderer. A single source bitmap and positioned-word
//! cache keep retention independent of document length.
//!
//! Pdfium renders at a fixed 4096-pixel target width. Portrait pages can
//! be taller. Zoom crops this source rather than allocating an enlarged
//! page, so detail beyond the source resolution uses interpolation.
//! The reconstructed-text overlay uses glyph output and its cached words.

use std::cell::{OnceCell, RefCell};
use std::sync::Arc;

use anyhow::Result;
use image::DynamicImage;

use super::package::Doc;
use super::text_overlay::{self, PageWords};
use crate::types::image::paged_render::{render_image_window, render_image_window_mapped};
use crate::types::image::pipeline::ImageConfig;
use crate::viewer::paged::{PageRenderer, PagedRender, RenderArgs, image_placeholder};

/// Source raster target width. Portrait pages can be taller than this;
/// the single-page cache bounds retention, not both source dimensions.
const PDF_SOURCE_WIDTH_PX: u32 = 4096;

pub(crate) struct PdfPageRenderer {
    doc: Doc,
    /// Single-slot cache: the most recently rendered page's bitmap at
    /// the fixed source DPI. Stepping pages evicts the prior slot.
    /// Holding only one bitmap keeps memory bounded regardless of
    /// document length — a 1000-page PDF doesn't accumulate per-page
    /// rasterisations.
    cached: RefCell<Option<CachedPage>>,
    /// Single-slot positioned-words cache for the text overlay, keyed
    /// like the bitmap slot. Extraction walks every char's bounds via
    /// FFI — too costly per redraw, cheap once per page.
    cached_words: RefCell<Option<(usize, Arc<PageWords>)>>,
    /// Lazily probed "document has a text layer" flag gating the
    /// overlay toggle. Probes a few leading pages once on first ask.
    has_text: OnceCell<bool>,
}

struct CachedPage {
    idx: usize,
    bitmap: Arc<DynamicImage>,
}

impl PdfPageRenderer {
    pub(crate) fn new(doc: Doc) -> Self {
        Self {
            doc,
            cached: RefCell::new(None),
            cached_words: RefCell::new(None),
            has_text: OnceCell::new(),
        }
    }

    /// Get the rasterised bitmap for page `idx`, calling Pdfium on a
    /// single-slot cache miss. The bitmap is rendered at the fixed
    /// source DPI cap so subsequent ROI crops at any zoom share the
    /// same source.
    fn page_bitmap(&self, idx: usize) -> Result<Arc<DynamicImage>> {
        if let Some(c) = self.cached.borrow().as_ref()
            && c.idx == idx
        {
            return Ok(Arc::clone(&c.bitmap));
        }
        let img = self.doc.render_page(idx, PDF_SOURCE_WIDTH_PX)?;
        let img = Arc::new(img);
        *self.cached.borrow_mut() = Some(CachedPage {
            idx,
            bitmap: Arc::clone(&img),
        });
        Ok(img)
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
        let img = match self.page_bitmap(idx) {
            Ok(i) => i,
            Err(e) => {
                warnings.push(format!("page {}: render failed: {e:#}", idx + 1));
                return Ok(image_placeholder(
                    &format!("[page {} render failed]", idx + 1),
                    args.term,
                ));
            }
        };
        if !args.text_overlay {
            return Ok(render_image_window(&img, config, args));
        }
        let (mut render, map) = render_image_window_mapped(&img, config, args);
        match self.page_words(idx) {
            Ok(words) => {
                let cells = text_overlay::layout(&words, &map, config.margin);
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

    /// One test, three phases: word extraction geometry, the overlay
    /// splicing real words into the render, and the toggle gating it.
    /// Single `#[test]` on purpose — Pdfium has process-wide C++ state
    /// and is not thread-safe, so concurrent test threads touching the
    /// same library segfault.
    #[test]
    fn text_overlay_end_to_end() {
        let Some(doc) = fixture_doc() else { return };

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
        let first = renderer.page_bitmap(1).expect("source");
        let cached = renderer.page_bitmap(1).expect("cached source");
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
