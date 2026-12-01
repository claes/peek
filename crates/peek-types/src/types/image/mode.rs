use anyhow::Result;
use peek_io::InputSource;
use peek_theme::PeekTheme;
use syntect::highlighting::Color;

use super::pipeline::render::{self, TermSize};
use super::pipeline::{ImageConfig, ImageMode};
use super::scroll::ScrollBounds;
use super::view::ImageView;
use super::zoom::integer_bucket;
use crate::viewer::cell_size;
use crate::viewer::image_render::ZOOM_PRESET_HELP;
use crate::viewer::modes::{Handled, Mode, ModeId, RenderCtx, Window};
use crate::viewer::paged::{CYCLE_BACKGROUND_HELP, CYCLE_FIT_HELP, CYCLE_IMAGE_MODE_HELP};
use crate::viewer::ui::{Action, HelpEntry};

#[derive(Copy, Clone)]
pub(crate) enum ImageKind {
    Raster,
    Svg,
}

/// Cache key for the post-decode/resize/composite intermediate. Mode
/// cycling between Ascii and the cell-grid modes changes target pixel
/// resolution, so the `ascii` flag is part of the key. The `fit` field
/// keeps the cache valid across `Contain` ↔ `FitWidth` ↔ `FitHeight`
/// toggles. Cell aspect joins the key because a font change can alter
/// layout even when the terminal keeps the same row and column counts.
#[derive(Copy, Clone, PartialEq, Eq)]
struct CacheKey {
    rotation: crate::viewer::image_render::Rotation,
    term_cols: u32,
    term_rows: u32,
    cell_aspect: u64,
    margin: u32,
    bg: super::pipeline::Background,
    ascii: bool,
    native: bool,
    fit: super::pipeline::FitMode,
    /// Zoom bucket the prep was built for. Only consulted by the SVG
    /// kind — raster sources are already native-resolution. The key
    /// stays uniform across kinds so all the cache-miss / fast-path
    /// logic stays single-shape.
    zoom_bucket: u32,
    native_cells: Option<(u32, u32)>,
}

impl CacheKey {
    fn build(
        config: &ImageConfig,
        term: TermSize,
        zoom_bucket: u32,
        native_cells: Option<(u32, u32)>,
    ) -> Self {
        Self {
            rotation: config.rotation,
            term_cols: term.cols,
            term_rows: term.rows,
            cell_aspect: term.cell_h_over_w.to_bits(),
            margin: config.margin,
            bg: config.background,
            ascii: matches!(config.mode, ImageMode::Ascii),
            native: config.mode.is_native(),
            fit: config.fit,
            zoom_bucket,
            native_cells,
        }
    }
}

struct CachedFrame {
    key: CacheKey,
    prep: render::PreparedImage,
}

/// Image content view: ASCII glyph rendering of a raster or rasterized
/// SVG. Image-grid scroll + cycleable config live on the embedded
/// [`ImageView`]; this Mode owns the source plus a single-slot cache of
/// the decoded → resized → composited intermediate. Mode/color-mode
/// cycling reuses the slot; terminal resize / margin / background /
/// fit-mode or cell-aspect change miss and recompute, dropping the old slot. Memory is
/// bounded to one image at the current console setup.
pub(crate) struct ImageRenderMode {
    source: InputSource,
    kind: ImageKind,
    label: &'static str,
    view: ImageView,
    cache: Option<CachedFrame>,
}

const IMAGE_ACTIONS: &[HelpEntry] = &[
    CYCLE_BACKGROUND_HELP,
    CYCLE_IMAGE_MODE_HELP,
    CYCLE_FIT_HELP,
    crate::viewer::paged::ROTATION_HELP,
    (
        &[Action::ScrollLeft, Action::ScrollRight],
        "Scroll left / right (FitHeight)",
    ),
    (&[Action::ZoomIn, Action::ZoomOut], "Zoom in / out"),
    (&[Action::ZoomReset], "Reset zoom to 1×"),
    ZOOM_PRESET_HELP,
];

impl ImageRenderMode {
    pub(crate) fn new(source: InputSource, config: ImageConfig, kind: ImageKind) -> Self {
        let label = match kind {
            ImageKind::Raster => "Image",
            ImageKind::Svg => "Render",
        };
        Self::with_label(source, config, kind, label)
    }

    /// Like [`Self::new`] but with a caller-supplied label — used when
    /// the same render machinery drives a more specific view (e.g.
    /// the audio "Cover" tab).
    pub(crate) fn with_label(
        source: InputSource,
        config: ImageConfig,
        kind: ImageKind,
        label: &'static str,
    ) -> Self {
        Self {
            source,
            kind,
            label,
            view: ImageView::new(config),
            cache: None,
        }
    }

    /// Repopulate `cache` if stale for the given key. After this the
    /// cached `prep` is always live for `key`.
    fn ensure_prepared(&mut self, key: CacheKey, term: TermSize) -> Result<()> {
        let stale = self.cache.as_ref().map(|c| c.key != key).unwrap_or(true);
        if stale {
            let config = self.view.render_config();
            let prep = match self.kind {
                ImageKind::Raster => {
                    if let Some(cached) = &self.cache
                        && cached.key.margin == key.margin
                    {
                        // Prepared sources retain original pixels and padding, so a
                        // view change does not decode or copy the full image again.
                        render::prepare_shared(
                            std::sync::Arc::clone(&cached.prep.source),
                            &ImageConfig {
                                margin: 0,
                                ..config
                            },
                            term,
                        )
                    } else {
                        render::prepare_raster(&self.source, &config, term)?
                    }
                }
                ImageKind::Svg => render::prepare_svg(
                    &self.source,
                    &config,
                    term,
                    key.zoom_bucket,
                    key.native_cells,
                )?,
            };
            self.cache = Some(CachedFrame { key, prep });
        }
        Ok(())
    }
}

impl Mode for ImageRenderMode {
    fn id(&self) -> ModeId {
        ModeId::ImageRender
    }

    fn label(&self) -> &str {
        self.label
    }

    fn render_window(&mut self, ctx: &RenderCtx, _scroll: usize, _rows: usize) -> Result<Window> {
        let term = self.view.prepare_term(ctx);
        // SVG rebuilds the source bitmap when zoom crosses an integer
        // bucket so the ROI crop has native detail; raster sources are
        // already native, so the bucket is pinned at 1 for them.
        let zoom_bucket = match self.kind {
            ImageKind::Raster => 1,
            ImageKind::Svg => integer_bucket(self.view.zoom().factor()),
        };
        let config = self.view.render_config();
        let native_cells = (config.mode.is_native() && matches!(self.kind, ImageKind::Svg))
            .then(|| self.view.graphics.cell_pixels(term.cell_h_over_w));
        let key = CacheKey::build(&config, term, zoom_bucket, native_cells);
        self.ensure_prepared(key, term)?;
        let prep = &self.cache.as_ref().expect("populated above").prep;
        Ok(self.view.render_prepared(prep, term))
    }

    fn take_warnings(&mut self) -> Vec<String> {
        self.view.take_warnings()
    }

    fn rerender_on_resize(&self) -> bool {
        true
    }

    fn render_to_pipe(
        &mut self,
        ctx: &RenderCtx,
        out: &mut crate::output::PrintOutput,
    ) -> Result<()> {
        let snap = self.view.pipe_snapshot();
        // Drop the cached intermediate — the forced Contain + scroll=0
        // produces a different grid than the interactive cache slot.
        self.cache = None;
        let ctx = ctx.capped_for_image_pipe();
        let window = self.render_window(&ctx, 0, ctx.term_rows)?;
        ImageView::write_lines(out, window)?;
        self.view.restore(snap);
        Ok(())
    }

    fn owns_scroll(&self) -> bool {
        true
    }

    fn scroll(&mut self, action: Action) -> bool {
        // Without a cache the user hasn't seen anything yet — ignore scroll.
        let Some(cache) = &self.cache else {
            return false;
        };
        let term = cell_size::term_size(cache.key.term_cols, cache.key.term_rows);
        let bounds_v = self.view.view_bounds(&cache.prep, term);
        let page_y = bounds_v.viewport_rows.saturating_sub(1);
        self.view.scroll(
            action,
            ScrollBounds::clamped(bounds_v.max_x, bounds_v.max_y, page_y),
        )
    }

    fn extra_actions(&self) -> &'static [HelpEntry] {
        IMAGE_ACTIONS
    }

    fn handle(&mut self, action: Action) -> Handled {
        if let Some(h) = self.view.handle_config_cycle(action) {
            return h;
        }
        if let Some(cache) = &self.cache {
            let term = cell_size::term_size(cache.key.term_cols, cache.key.term_rows);
            let bounds = self.view.view_bounds(&cache.prep, term);
            if let Some(h) = self.view.handle_zoom(action, bounds) {
                return h;
            }
        }
        Handled::No
    }

    fn status_segments(&self, theme: &PeekTheme) -> Vec<(String, Color)> {
        self.view.status_segments(theme)
    }
}

#[cfg(test)]
mod rotation_tests {
    use std::sync::Arc;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::viewer::image_render::{Background, FitMode, Rotation, TermSize, ZoomLevel};
    use crate::viewer::ui::keys;

    #[test]
    fn rotation_keys_refit_and_reuse_pixels_without_reading_the_source() {
        let config = ImageConfig {
            rotation: Rotation::Deg0,
            mode: ImageMode::Kitty,
            width: 0,
            background: Background::White,
            margin: 0,
            style_mode: peek_theme::StyleMode::TrueColor,
            edge_density: 0.1,
            fit: FitMode::Contain,
        };
        let source = Arc::new(image::DynamicImage::new_rgb8(80, 40));
        let term = TermSize {
            cols: 80,
            rows: 40,
            cell_h_over_w: 2.0,
        };
        let mut mode = ImageRenderMode::new(
            InputSource::File("/missing/rotation-test.png".into()),
            config,
            ImageKind::Raster,
        );
        mode.view.graphics.kitty = true;
        mode.cache = Some(CachedFrame {
            key: CacheKey::build(&config, term, 1, None),
            prep: render::prepare_shared(Arc::clone(&source), &config, term),
        });
        mode.view.pan.zoom = ZoomLevel::new(3.0);
        mode.view.pan.scroll_x = 7;
        mode.view.pan.scroll_y = 9;
        for (key, expected) in [
            ('r', Rotation::Deg90),
            ('r', Rotation::Deg180),
            ('R', Rotation::Deg90),
            ('R', Rotation::Deg0),
        ] {
            let action = keys::dispatch(
                KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
                mode.extra_actions(),
            )
            .expect("rotation key");
            assert!(matches!(mode.handle(action), Handled::Yes));
            assert_eq!(mode.view.config.rotation, expected);
            assert_eq!(mode.view.config.fit, FitMode::Contain);
            assert!(mode.view.pan.zoom.is_one());
            assert_eq!((mode.view.pan.scroll_x, mode.view.pan.scroll_y), (0, 0));
            let key = CacheKey::build(&mode.view.render_config(), term, 1, None);
            mode.ensure_prepared(key, term)
                .expect("rotation must not reopen the missing source file");
            assert!(Arc::ptr_eq(
                &source,
                &mode.cache.as_ref().unwrap().prep.source
            ));
        }
        let raw = [(&[Action::ToggleRawSource][..], "raw")];
        let table = [(&[Action::ReflowWidths][..], "reflow")];
        assert_eq!(
            keys::dispatch(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), &raw),
            Some(Action::ToggleRawSource)
        );
        assert_eq!(
            keys::dispatch(
                KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE),
                &table
            ),
            Some(Action::ReflowWidths)
        );
    }
}
