//! Animated SVG view: CSS `@keyframes` driven playback. Mirrors
//! [`crate::types::image::animation_mode::AnimationMode`] (GIF / WebP)
//! for keybindings, scroll, and status, but rasterizes each frame on
//! demand from a parsed [`AnimatedSvg`] model rather than holding
//! pre-decoded pixel buffers. The bounded cache retains finished native
//! viewports as compressed RGBA or shared raw pixels, plus glyph intermediates.
//! Native output keeps one source raster
//! for the current view. All retained pixels share a 128 MiB budget and a
//! 64-entry limit. Safe translation animations retain their shaped tree. The
//! screen layer owns protocol encoding and uploads.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use peek_theme::PeekTheme;
use syntect::highlighting::Color;

use super::compressed_frame::CompressedFrame;
use crate::types::image::anim_frame::AnimFrameState;
use crate::types::image::pipeline::render::{self, PreparedImage, TermSize};
use crate::types::image::pipeline::svg_anim::{self, AnimatedSvg};
use crate::types::image::pipeline::{FitMode, ImageConfig};
use crate::types::image::scroll::ScrollBounds;
use crate::types::image::view::ImageView;
use crate::types::image::zoom::{ZoomedView, integer_bucket};
use crate::types::image::zoom_pan::ViewBounds;
use crate::viewer::image_render::ZOOM_PRESET_HELP;
use crate::viewer::modes::{ExtractTarget, Handled, Mode, ModeId, RenderCtx, Window};
use crate::viewer::paged::{CYCLE_BACKGROUND_HELP, CYCLE_FIT_HELP, CYCLE_IMAGE_MODE_HELP};
use crate::viewer::ui::{Action, HelpEntry};

/// Cached-frame limit. The active native source also shares the byte budget.
const FRAME_CACHE: usize = 64;
const CACHE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Copy, Clone, PartialEq, Eq)]
struct CacheKey {
    rotation: crate::viewer::image_render::Rotation,
    frame_idx: u32,
    cols: u32,
    rows: u32,
    margin: u32,
    ascii: bool,
    native: bool,
    cell_aspect: u64,
    native_cells: Option<(u32, u32)>,
    fit: FitMode,
    /// Zoom bucket the frame's source bitmap was rasterised for. A
    /// zoom-up crossing into the next integer bucket invalidates the
    /// entry (cache miss → re-rasterise at higher detail); zoom-down
    /// leaves the higher-bucket entry intact so a subsequent
    /// zoom-back-up is a cache hit.
    zoom_bucket: u32,
}

#[derive(Copy, Clone, PartialEq, Eq)]
struct NativeKey {
    frame: usize,
    cols: u32,
    rows: u32,
    cells: (u32, u32),
    aspect: u64,
    width: u32,
    margin: u32,
    rotation: crate::viewer::image_render::Rotation,
    fit: FitMode,
    background: crate::viewer::image_render::Background,
    style: peek_theme::StyleMode,
    protocol: crate::viewer::image_render::ImageMode,
    zoom: u32,
    scroll: (u32, u32),
}

struct NativeFrame {
    key: NativeKey,
    bitmap: CompressedFrame,
    total: usize,
    bounds: ViewBounds,
}

pub(crate) struct SvgAnimationMode {
    model: Arc<AnimatedSvg>,
    anim: AnimFrameState,
    view: ImageView,
    /// Bounded LRU of prepared frames. Fresh entries push to the back;
    /// the front evicts when full.
    cache: VecDeque<(CacheKey, PreparedImage)>,
    /// Last terminal size seen by `render_window`. Used by `scroll` to
    /// clamp authoritatively against the live grid + viewport.
    last_bounds: Option<ViewBounds>,
    native_cache: VecDeque<NativeFrame>,
    first_tree: Option<Box<resvg::usvg::Tree>>,
    translation: Option<svg_anim::TranslationRenderer>,
}

const SVG_ANIM_ACTIONS: &[HelpEntry] = &[
    (&[Action::PlayPause], "Play / pause"),
    (&[Action::Next, Action::Prev], "Next / previous frame"),
    (&[Action::Extract], "Extract current frame as PNG"),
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

impl SvgAnimationMode {
    pub(crate) fn new(mut model: AnimatedSvg, config: ImageConfig) -> Self {
        assert!(
            !model.frames.is_empty(),
            "SvgAnimationMode requires \u{2265}1 frame"
        );
        let (translation, first_tree) = match model.first_tree.take() {
            Some(tree) => {
                match svg_anim::TranslationRenderer::try_new(model.translation.as_ref(), tree) {
                    Ok(renderer) => (Some(renderer), None),
                    Err(tree) => (None, Some(tree)),
                }
            }
            None => (None, None),
        };
        Self {
            model: Arc::new(model),
            anim: AnimFrameState::new(),
            view: ImageView::new(config),
            cache: VecDeque::with_capacity(FRAME_CACHE),
            last_bounds: None,
            native_cache: VecDeque::new(),
            first_tree,
            translation,
        }
    }

    fn prepare_current(&mut self, term: TermSize) -> Result<&PreparedImage> {
        let (probe_cols, probe_rows) = self.grid(term);
        let zoom_bucket = integer_bucket(self.view.zoom().factor());
        let config = self.view.render_config();
        let key = CacheKey {
            rotation: self.view.config.rotation,
            frame_idx: self.anim.current as u32,
            cols: probe_cols,
            rows: probe_rows,
            margin: self.view.config.margin,
            ascii: matches!(
                self.view.config.mode,
                crate::types::image::pipeline::ImageMode::Ascii
            ),
            native: config.mode.is_native(),
            cell_aspect: term.cell_h_over_w.to_bits(),
            native_cells: config
                .mode
                .is_native()
                .then(|| self.view.graphics.cell_pixels(term.cell_h_over_w)),
            fit: self.view.config.fit,
            zoom_bucket,
        };

        if let Some(pos) = self.cache.iter().position(|(k, _)| *k == key) {
            let _timing = crate::viewer::profile::PdfTimer::start("svg_source_hit");
            // Move to back (mark MRU) by removing + re-inserting.
            if let Some(entry) = self.cache.remove(pos) {
                self.cache.push_back(entry);
            }
        } else {
            let _timing = crate::viewer::profile::PdfTimer::start("svg_prepare");
            let tree = if self.anim.current == 0 {
                self.first_tree.take()
            } else {
                None
            };
            let prep = if let Some(renderer) = &self.translation {
                render::prepare_svg_inner(
                    |w, h| renderer.rasterize(self.anim.current, w, h),
                    self.model.width_px,
                    self.model.height_px,
                    &config,
                    term,
                    zoom_bucket,
                    key.native_cells,
                )?
            } else if let Some(tree) = tree {
                render::prepare_svg_tree(
                    &tree,
                    self.model.width_px,
                    self.model.height_px,
                    &config,
                    term,
                    zoom_bucket,
                    key.native_cells,
                )?
            } else {
                let svg_text = svg_anim::render_frame(&self.model, self.anim.current);
                render::prepare_svg_bytes(
                    svg_text.as_bytes(),
                    self.model.width_px,
                    self.model.height_px,
                    &config,
                    term,
                    zoom_bucket,
                    key.native_cells,
                )?
            };

            self.cache.push_back((key, prep));
        }
        if key.native {
            // Finished frames replace source rasters in the native LRU. Keep
            // only the current source for repeated pan and zoom operations.
            let current = self.cache.pop_back().expect("current source");
            self.cache.clear();
            self.cache.push_back(current);
        }
        self.trim_cache(true, CACHE_BYTES);
        let (_, prep) = self.cache.back().expect("just pushed or promoted");
        Ok(prep)
    }

    /// Drop cached frames whose grid no longer matches the current
    /// terminal / config. Called on toggles that change the rendered
    /// grid.
    fn invalidate_cache(&mut self) {
        self.cache.clear();
        self.native_cache.clear();
        self.last_bounds = None;
    }

    fn grid(&self, term: TermSize) -> (u32, u32) {
        let (w, h) = self.view.config.rotation.dimensions((
            self.model.width_px + self.view.config.margin * 2,
            self.model.height_px + self.view.config.margin * 2,
        ));
        render::compute_grid(w, h, term, self.view.config.width, self.view.config.fit)
    }

    fn native_key(&mut self, term: TermSize) -> Option<NativeKey> {
        let config = self.view.render_config();
        if !config.mode.is_native() {
            return None;
        }
        let (cols, rows) = self.grid(term);
        let layout = ZoomedView {
            base_cols: cols,
            base_rows: rows,
            term_cols: term.cols,
            term_rows: term.rows,
            zoom: self.view.zoom().factor(),
        };
        layout.clamp_scroll(&mut self.view.pan.scroll_x, &mut self.view.pan.scroll_y);
        Some(NativeKey {
            frame: self.anim.current,
            cols: term.cols,
            rows: term.rows,
            cells: self.view.graphics.cell_pixels(term.cell_h_over_w),
            aspect: term.cell_h_over_w.to_bits(),
            width: config.width,
            margin: config.margin,
            rotation: config.rotation,
            fit: config.fit,
            background: config.background,
            style: config.style_mode,
            protocol: config.mode,
            zoom: self.view.zoom().factor().to_bits(),
            scroll: (self.view.pan.scroll_x, self.view.pan.scroll_y),
        })
    }

    fn cached_native(&mut self, key: NativeKey) -> Option<Window> {
        let idx = self
            .native_cache
            .iter()
            .position(|entry| entry.key == key)?;
        let _timing = crate::viewer::profile::PdfTimer::start("svg_native_frame_hit");
        let entry = self.native_cache.remove(idx)?;
        self.last_bounds = Some(entry.bounds);
        let window = Window {
            bitmap: Some(entry.bitmap.decode().ok()?),
            lines: Vec::new(),
            total: entry.total,
        };
        self.native_cache.push_back(entry);
        Some(window)
    }

    fn cache_bytes(&self) -> usize {
        let sources: usize = self
            .cache
            .iter()
            .map(|(_, prep)| {
                prep.source.as_bytes().len()
                    + prep
                        .composited
                        .as_ref()
                        .map_or(0, |image| image.as_bytes().len())
            })
            .sum();
        sources
            + self
                .native_cache
                .iter()
                .map(|entry| entry.bitmap.bytes())
                .sum::<usize>()
    }

    fn trim_cache(&mut self, keep_current: bool, budget: usize) {
        while self.native_cache.len() + self.cache.iter().filter(|(key, _)| !key.native).count()
            > FRAME_CACHE
            || self.cache_bytes() > budget
        {
            if self.native_cache.pop_front().is_none() {
                if self.cache.len() <= usize::from(keep_current) {
                    break;
                }
                self.cache.pop_front();
            }
        }
    }
}

impl Mode for SvgAnimationMode {
    fn id(&self) -> ModeId {
        ModeId::Animation
    }

    fn label(&self) -> &str {
        "Animation"
    }

    fn render_window(&mut self, ctx: &RenderCtx, _scroll: usize, _rows: usize) -> Result<Window> {
        let term = self.view.prepare_term(ctx);
        let native_key = self.native_key(term);
        if let Some(key) = native_key
            && let Some(window) = self.cached_native(key)
        {
            return Ok(window);
        }
        let _miss =
            native_key.map(|_| crate::viewer::profile::PdfTimer::start("svg_native_frame_miss"));
        self.prepare_current(term)?;
        let (_, prep) = self.cache.back().expect("prepare_current pushed");
        let bounds = self.view.view_bounds(prep, term);
        self.last_bounds = Some(bounds);
        let window = self.view.render_prepared(prep, term);
        if let (Some(key), Some(bitmap)) = (native_key, &window.bitmap)
            && let Ok(bitmap) = CompressedFrame::new(bitmap.clone())
        {
            self.native_cache.push_back(NativeFrame {
                key,
                bitmap,
                total: window.total,
                bounds,
            });
        }
        self.trim_cache(false, CACHE_BYTES);
        Ok(window)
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
        self.invalidate_cache();
        let capped = ctx.capped_for_image_pipe();
        let window = self.render_window(&capped, 0, capped.term_rows)?;
        ImageView::write_lines(out, window)?;
        self.view.restore(snap);
        Ok(())
    }

    fn owns_scroll(&self) -> bool {
        true
    }

    fn scroll(&mut self, action: Action) -> bool {
        let bounds = self.last_bounds.map_or_else(ScrollBounds::unbounded, |b| {
            ScrollBounds::clamped(b.max_x, b.max_y, b.viewport_rows.saturating_sub(1))
        });
        self.view.scroll(action, bounds)
    }

    fn extra_actions(&self) -> &'static [HelpEntry] {
        SVG_ANIM_ACTIONS
    }

    fn handle(&mut self, action: Action) -> Handled {
        if let Some(h) = self.view.handle_config_cycle(action) {
            // Any image-config change invalidates the rasterized-frame
            // cache — the new grid won't match the cached entries.
            self.invalidate_cache();
            return h;
        }
        if let Some(bounds) = self.last_bounds
            && let Some(h) = self.view.handle_zoom(action, bounds)
        {
            return h;
        }
        match action {
            Action::PlayPause => self.anim.play_pause(),
            Action::Next => self.anim.step(self.model.frames.len(), true),
            Action::Prev => self.anim.step(self.model.frames.len(), false),
            _ => Handled::No,
        }
    }

    fn next_tick(&self) -> Option<Duration> {
        self.anim
            .next_tick(self.model.frames[self.anim.current].delay)
    }

    fn tick(&mut self) -> bool {
        self.anim.tick(self.model.frames.len())
    }

    fn status_segments(&self, theme: &PeekTheme) -> Vec<(String, Color)> {
        let mut segs = self.view.status_segments(theme);
        segs.push((
            self.anim.status_segment(self.model.frames.len()),
            theme.label,
        ));
        segs
    }

    fn extract_target(&self) -> Option<ExtractTarget> {
        Some(self.anim.extract_target())
    }
}

#[cfg(test)]
mod tests {
    use peek_theme::{PeekThemeName, StyleMode, ThemeManager};

    use super::*;
    use crate::info::{FileInfo, NoExtras, RenderOptions};
    use crate::viewer::image_render::{Background, GraphicsCapabilities, ImageMode, Rotation};

    fn mode() -> SvgAnimationMode {
        let model = svg_anim::try_parse_bytes(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-images/loader-dots.svg"
        )))
        .unwrap();
        SvgAnimationMode::new(
            model,
            ImageConfig {
                rotation: Rotation::Deg0,
                mode: ImageMode::Auto,
                width: 0,
                background: Background::Auto,
                margin: 0,
                style_mode: StyleMode::TrueColor,
                edge_density: 0.1,
                fit: FitMode::Contain,
            },
        )
    }

    #[test]
    fn native_revisits_restore_finished_pixels_and_respect_budget() {
        let info = FileInfo {
            file_name: String::new(),
            path: String::new(),
            size_bytes: 0,
            mimes: Vec::new(),
            warnings: Vec::new(),
            modified: None,
            created: None,
            permissions: None,
            compression: None,
            extras: Box::new(NoExtras),
        };
        let theme = ThemeManager::new(PeekThemeName::IdeaDark, StyleMode::TrueColor);
        let mut ctx = RenderCtx {
            graphics: GraphicsCapabilities {
                preferred: Some(ImageMode::Kitty),
                kitty: true,
                cell_width: 10,
                cell_height: 20,
                ..Default::default()
            },
            file_info: &info,
            theme_name: PeekThemeName::IdeaDark,
            peek_theme: theme.peek_theme(),
            render_opts: RenderOptions::default(),
            term_cols: 40,
            term_rows: 20,
        };
        let mut mode = mode();
        let first = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        assert!(mode.first_tree.is_none());
        mode.handle(Action::Next);
        mode.render_window(&ctx, 0, 20).unwrap();
        assert_eq!(mode.cache.len(), 1);
        mode.handle(Action::Prev);
        let revisited = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        assert_eq!(first.rgba, revisited.rgba);
        assert_eq!(mode.cache.back().unwrap().0.frame_idx, 1);
        let source_bytes = mode.cache.back().unwrap().1.source.as_bytes().len();
        let stored_bytes = mode.native_cache.back().unwrap().bitmap.bytes();
        mode.trim_cache(true, source_bytes + stored_bytes);
        assert_eq!(mode.native_cache.len(), 1);
        assert_eq!(mode.native_cache[0].key.frame, 0);
        assert!(mode.cache_bytes() <= source_bytes + stored_bytes);
        mode.trim_cache(false, 0);
        assert_eq!(mode.cache_bytes(), 0);
        let uncached = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        assert!(!Arc::ptr_eq(&first.rgba, &uncached.rgba));
        ctx.graphics.cell_width = 12;
        ctx.graphics.cell_height = 24;
        let larger = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        assert_ne!((larger.width, larger.height), (first.width, first.height));
        ctx.term_cols = 30;
        let narrower = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        assert!(narrower.width < larger.width);
        let gray = ThemeManager::new(PeekThemeName::IdeaDark, StyleMode::Grayscale);
        ctx.peek_theme = gray.peek_theme();
        let converted = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        assert!(!Arc::ptr_eq(&converted.rgba, &narrower.rgba));
        mode.handle(Action::CycleBackground);
        assert!(mode.last_bounds.is_none());
        let background = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        assert_ne!(background.rgba, converted.rgba);
        mode.handle(Action::ZoomPreset(2));
        let zoomed = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        mode.scroll(Action::ScrollDown);
        let panned = mode.render_window(&ctx, 0, 20).unwrap().bitmap.unwrap();
        assert!(!Arc::ptr_eq(&zoomed.rgba, &panned.rgba));
        mode.handle(Action::RotateClockwise);
        assert!(mode.render_window(&ctx, 0, 20).unwrap().bitmap.is_some());
        let pipe = ctx.capped_for_image_pipe();
        assert!(mode.render_window(&pipe, 0, 20).unwrap().bitmap.is_none());
        assert!(mode.render_window(&ctx, 0, 20).unwrap().bitmap.is_some());
        mode.invalidate_cache();
        mode.render_window(&ctx, 0, 20).unwrap();
        let frame = mode.native_cache.pop_back().unwrap();
        let pixels = frame.bitmap.decode().unwrap();
        for idx in 0..=FRAME_CACHE {
            mode.native_cache.push_back(NativeFrame {
                key: NativeKey {
                    frame: idx,
                    ..frame.key
                },
                bitmap: CompressedFrame::new(pixels.clone()).unwrap(),
                total: frame.total,
                bounds: frame.bounds,
            });
        }
        mode.trim_cache(true, CACHE_BYTES);
        assert_eq!(mode.native_cache.len(), FRAME_CACHE);
        assert_eq!(mode.native_cache[0].key.frame, 1);
    }
}
