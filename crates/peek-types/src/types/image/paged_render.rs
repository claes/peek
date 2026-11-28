//! Shared single-bitmap paged rendering: the prepare → window-crop →
//! render dance every [`PageRenderer`](crate::viewer::paged::PageRenderer)
//! (PDF page, CBZ page, EPS preview / Ghostscript render) defers to.
//!
//! Lives here, beside the rasterization engine it drives, rather than in
//! the foundation `viewer::paged` module — it is only ever called from
//! the type-side page renderers, and it reaches into the `pipeline`
//! engine. Its data types (`PagedRender` / `RenderArgs`) come back from
//! the foundation, the allowed reader → foundation direction.

use std::sync::Arc;

use super::pipeline::render::{self as image_render, GridWindow, prepare_shared};
use crate::viewer::image_render::ImageConfig;
use crate::viewer::paged::{PagedRender, RenderArgs};

/// How the rendered viewport maps back to source-image pixels — the
/// clamped scroll origin plus the effective grid and the post-margin
/// source dimensions. A page-coordinate overlay (PDF text reconstruction)
/// projects through this: page units → source px → effective cells →
/// viewport cells. Mirrors the linear cell↔pixel projection in
/// [`crate::viewer::image_render::ZoomedView::pixel_roi`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct GridMap {
    pub effective_cols: u32,
    pub effective_rows: u32,
    pub viewport_cols: u32,
    pub viewport_rows: u32,
    /// Scroll origin actually rendered (post-clamp), in effective cells.
    pub scroll_x: u32,
    pub scroll_y: u32,
    /// Post-margin source bitmap dimensions in pixels — the pixel space
    /// the effective grid projects onto.
    pub src_w: u32,
    pub src_h: u32,
}

/// Render the visible viewport of an already-decoded bitmap to ASCII
/// lines at the requested zoom / pan. Every single-bitmap `PageRenderer`
/// owns its own decode + cache, then defers this identical prepare →
/// window-crop → render dance here so the logic lives once.
pub(crate) fn render_image_window(
    img: &image::DynamicImage,
    config: ImageConfig,
    args: RenderArgs,
) -> PagedRender {
    render_image_window_mapped(img, config, args).0
}

/// [`render_image_window`] that also reports the viewport↔source
/// projection, for renderers that paint a page-coordinate overlay on
/// top of the rendered cells.
pub(crate) fn render_image_window_mapped(
    img: &image::DynamicImage,
    config: ImageConfig,
    args: RenderArgs,
) -> (PagedRender, GridMap) {
    render_shared_image_window_mapped(Arc::new(img.clone()), config, args)
}

/// Render a shared source without copying its full pixel buffer.
pub(crate) fn render_shared_image_window(
    img: Arc<image::DynamicImage>,
    config: ImageConfig,
    args: RenderArgs,
) -> PagedRender {
    render_shared_image_window_mapped(img, config, args).0
}

/// Shared-source variant for page-coordinate overlays.
pub(crate) fn render_shared_image_window_mapped(
    img: Arc<image::DynamicImage>,
    config: ImageConfig,
    args: RenderArgs,
) -> (PagedRender, GridMap) {
    render_shared_image_window_with_grid(img, config, args, None)
}

/// Keep document geometry independent of the sampled source resolution.
pub(crate) fn render_shared_image_window_with_grid(
    img: Arc<image::DynamicImage>,
    config: ImageConfig,
    args: RenderArgs,
    base_grid: Option<(u32, u32)>,
) -> (PagedRender, GridMap) {
    let mut config = config;
    config.style_mode = args.style_mode;
    let graphics = if args.text_overlay {
        Default::default()
    } else {
        args.graphics
    };
    config.mode = graphics.resolve(config.mode, args.style_mode);
    let mut prep = prepare_shared(img, &config, args.term);
    if let Some((cols, rows)) = base_grid {
        prep.cols = cols;
        prep.rows = rows;
    }
    let (src_w, src_h) = prep
        .rotation
        .dimensions((prep.source.width(), prep.source.height()));
    if let Some(render) = super::native_render::render_bitmap(
        &prep,
        config,
        args.term,
        args.zoom.factor(),
        (args.scroll_x, args.scroll_y),
        graphics,
    ) {
        let map = GridMap {
            effective_cols: render.effective_cols,
            effective_rows: render.effective_rows,
            viewport_cols: render.viewport_cols,
            viewport_rows: render.viewport_rows,
            scroll_x: args
                .scroll_x
                .min(render.effective_cols.saturating_sub(render.viewport_cols)),
            scroll_y: args
                .scroll_y
                .min(render.effective_rows.saturating_sub(render.viewport_rows)),
            src_w,
            src_h,
        };
        return (render, map);
    }

    if args.zoom.is_one() {
        // Fast path: prepare_decoded already sized to the base grid;
        // crop the visible window for the current pan.
        let viewport_cols = prep.cols.min(args.term.cols).max(1);
        let viewport_rows = prep.rows.min(args.term.rows).max(1);
        let max_x = prep.cols.saturating_sub(viewport_cols);
        let max_y = prep.rows.saturating_sub(viewport_rows);
        let sx = args.scroll_x.min(max_x);
        let sy = args.scroll_y.min(max_y);
        let window = GridWindow {
            col_start: sx,
            col_end: sx + viewport_cols,
            row_start: sy,
            row_end: sy + viewport_rows,
        };
        let lines = image_render::render_prepared(&prep, &config, window);
        let render = PagedRender {
            bitmap: None,
            lines,
            effective_cols: prep.cols,
            effective_rows: prep.rows,
            viewport_cols,
            viewport_rows,
        };
        let map = GridMap {
            effective_cols: prep.cols,
            effective_rows: prep.rows,
            viewport_cols,
            viewport_rows,
            scroll_x: sx,
            scroll_y: sy,
            src_w,
            src_h,
        };
        return (render, map);
    }
    let result = image_render::render_prepared_zoomed(
        &prep,
        &config,
        args.term,
        args.zoom.factor(),
        args.scroll_x,
        args.scroll_y,
    );
    let map = GridMap {
        effective_cols: result.effective_cols,
        effective_rows: result.effective_rows,
        viewport_cols: result.viewport_cols,
        viewport_rows: result.viewport_rows,
        scroll_x: result.scroll_x,
        scroll_y: result.scroll_y,
        src_w,
        src_h,
    };
    (
        PagedRender {
            bitmap: None,
            lines: result.lines,
            effective_cols: result.effective_cols,
            effective_rows: result.effective_rows,
            viewport_cols: result.viewport_cols,
            viewport_rows: result.viewport_rows,
        },
        map,
    )
}
