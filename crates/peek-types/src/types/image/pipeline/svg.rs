//! SVG rasterization helpers used by the image rendering pipeline. The
//! interactive view of an SVG flows through `ImageRenderMode` (which
//! calls `render::prepare_svg`); these helpers are the resvg-backed
//! primitives behind that pipeline.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use image::DynamicImage;
use peek_io::InputSource;
use resvg::usvg::fontdb;

/// Lazily-initialized font database shared across all SVG parses. Loading
/// system fonts is slow (~100 ms — 1 s on macOS); we do it once. Without
/// it, SVGs containing `<text>` elements (notably termsvg / asciinema-svg
/// recordings) drop their glyphs entirely.
fn font_db() -> Arc<fontdb::Database> {
    static FONTDB: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    FONTDB
        .get_or_init(|| {
            let _timing = crate::viewer::profile::PdfTimer::start("svg_font_database");
            let mut db = fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone()
}

type FallbackEntry = ((char, Vec<fontdb::ID>), Option<fontdb::ID>);

#[derive(Default)]
struct FallbackCache {
    entries: VecDeque<FallbackEntry>,
}

impl FallbackCache {
    fn resolve(
        &mut self,
        c: char,
        excluded: &[fontdb::ID],
        resolve: impl FnOnce() -> Option<fontdb::ID>,
    ) -> Option<fontdb::ID> {
        if excluded.len() > 32 {
            return resolve();
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|((ch, fonts), _)| *ch == c && fonts == excluded)
        {
            let entry = self.entries.remove(pos).expect("matching font request");
            let result = entry.1;
            self.entries.push_back(entry);
            return result;
        }
        let _timing = crate::viewer::profile::PdfTimer::start("svg_font_fallback");
        let result = resolve();
        if self.entries.len() == 256 {
            self.entries.pop_front();
        }
        self.entries.push_back(((c, excluded.to_vec()), result));
        result
    }
}

fn usvg_options() -> resvg::usvg::Options<'static> {
    static FALLBACK: OnceLock<Mutex<FallbackCache>> = OnceLock::new();
    let fonts = font_db();
    let shared_fonts = Arc::clone(&fonts);
    let delegate = resvg::usvg::FontResolver::default_fallback_selector();
    let resolver = resvg::usvg::FontResolver {
        select_fallback: Box::new(move |c, excluded, db| {
            // IDs are stable only within this immutable, process-wide database.
            // Preserve the default resolver for any parser-owned database.
            if !Arc::ptr_eq(db, &shared_fonts) {
                return delegate(c, excluded, db);
            }
            FALLBACK
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .resolve(c, excluded, || delegate(c, excluded, db))
        }),
        ..Default::default()
    };
    resvg::usvg::Options {
        fontdb: fonts,
        font_resolver: resolver,
        ..Default::default()
    }
}

/// Rasterize an in-memory SVG document to a bitmap. Used by the animation
/// path, which generates a fresh SVG per frame and feeds it directly.
pub fn rasterize_svg_bytes(bytes: &[u8], width: u32, height: u32) -> Result<DynamicImage> {
    let tree = parse_svg_bytes(bytes)?;
    rasterize_tree(&tree, width, height)
}

pub(crate) fn rasterize_tree(
    tree: &resvg::usvg::Tree,
    width: u32,
    height: u32,
) -> Result<DynamicImage> {
    let _timing = crate::viewer::profile::PdfTimer::start("svg_rasterize");
    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(width, height).context("failed to create pixmap")?;

    let transform = resvg::tiny_skia::Transform::from_scale(
        width as f32 / tree.size().width(),
        height as f32 / tree.size().height(),
    );

    resvg::render(tree, transform, &mut pixmap.as_mut());

    straight_rgba(pixmap)
}

pub(crate) fn straight_rgba(pixmap: resvg::tiny_skia::Pixmap) -> Result<DynamicImage> {
    let (width, height) = (pixmap.width(), pixmap.height());
    // Convert premultiplied RGBA (tiny-skia) to straight RGBA (image crate)
    let mut rgba_buf = pixmap.take();
    for pixel in rgba_buf.as_chunks_mut::<4>().0 {
        let [pr, pg, pb, a] = *pixel;
        if a == 0 {
            *pixel = [0; 4];
        } else if a != 255 {
            let af = a as f32 / 255.0;
            *pixel = [
                (pr as f32 / af).min(255.0) as u8,
                (pg as f32 / af).min(255.0) as u8,
                (pb as f32 / af).min(255.0) as u8,
                a,
            ];
        }
    }

    let img = image::RgbaImage::from_raw(width, height, rgba_buf)
        .context("failed to create image from pixmap")?;
    Ok(DynamicImage::ImageRgba8(img))
}

pub(crate) fn load_svg(source: &InputSource) -> Result<resvg::usvg::Tree> {
    // usvg materializes the whole document into a parse tree — gate the
    // read like the other whole-document renders. The XML source view
    // still streams the full file.
    crate::viewer::modes::ensure_under_render_cap(source.byte_len()?, "SVG")?;
    let svg_data = source
        .read_bytes(peek_io::limits::Budget::Unbounded(
            "gated by render cap above",
        ))
        .context("failed to read SVG")?;
    parse_svg_bytes(&svg_data)
}

pub(crate) fn parse_svg_bytes(bytes: &[u8]) -> Result<resvg::usvg::Tree> {
    let _timing = crate::viewer::profile::PdfTimer::start("svg_parse");
    resvg::usvg::Tree::from_data(bytes, &usvg_options()).context("failed to parse SVG")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewer::modes::RENDER_MAX_BYTES;

    #[test]
    fn fallback_cache_preserves_negative_results_and_exclusions() {
        let mut cache = FallbackCache::default();
        let id = fontdb::ID::dummy();
        let calls = std::cell::Cell::new(0);
        for _ in 0..2 {
            assert_eq!(
                cache.resolve('x', &[id], || {
                    calls.set(calls.get() + 1);
                    None
                }),
                None
            );
            assert_eq!(
                cache.resolve('x', &[], || {
                    calls.set(calls.get() + 1);
                    Some(id)
                }),
                Some(id)
            );
        }
        assert_eq!(calls.get(), 2);
        for _ in 0..2 {
            cache.resolve('x', &[id; 33], || {
                calls.set(calls.get() + 1);
                None
            });
        }
        assert_eq!(calls.get(), 4);
        for c in 0x1000..0x1200 {
            cache.resolve(char::from_u32(c).unwrap(), &[], || None);
        }
        assert_eq!(cache.entries.len(), 256);
    }

    #[test]
    fn over_cap_svg_refuses_before_reading() {
        let big = vec![b' '; (RENDER_MAX_BYTES + 1) as usize];
        let src = InputSource::memory(big, "huge.svg");
        let err = load_svg(&src).unwrap_err();
        assert!(err.to_string().contains("render cap"), "got: {err}");
    }
}
