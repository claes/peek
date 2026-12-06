//! The `FileType → types::<x>::compose` dispatch hub.
//!
//! `Registry::compose_modes` is session-orchestration glue: it maps a
//! detected file type onto the per-type mode-stack builders that live in
//! `types::<x>::compose`. The dispatch match is the single-file overview
//! of which file type yields which view stack. It lives in the bin (not
//! the reader/compose layer) because it is the seam where session config
//! meets the parser modules — the per-type `compose` functions stay pure
//! in `peek-types`; only this match knows the full `FileType` set.

use std::rc::Rc;

use anyhow::Result;
use peek_detect::{ComicFormat, Detected, EbookFormat, FileType};
use peek_foundation::viewer::modes::Mode;
use peek_foundation::viewer::{ComposeCtx, ComposeOpts, append_universal_modes};
use peek_io::InputSource;
use peek_theme::{PeekTheme, PeekThemeName, ThemeManager};
use peek_types::types;

/// Select startup behavior without leaking source flags into a generated view.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComposeIntent {
    Ordinary,
    GeneratedNative,
    GeneratedTerminal,
}

/// File-type-aware mode-stack builder. Holds the shared `ThemeManager`
/// plus the CLI-driven options every mode in the stack needs to consume
/// (plain mode, current theme, image config). Used by both the
/// interactive event loop and the print-mode `render_to_pipe` path —
/// `compose_modes` is the single dispatcher across both.
pub struct Registry {
    theme_manager: Rc<ThemeManager>,
    theme_name: PeekThemeName,
    peek_theme: PeekTheme,
    /// CLI-derived compose options, read by `compose_modes` and the
    /// per-type compose fns. Held here so neither the dispatcher nor the
    /// builder closures have to thread `&Args` (clap) through.
    opts: ComposeOpts,
}

impl Registry {
    pub fn new(opts: &ComposeOpts) -> Result<Self> {
        let theme = Rc::new(ThemeManager::new(opts.theme, opts.color));
        let peek_theme = theme.peek_theme().clone();
        Ok(Self {
            theme_manager: theme,
            theme_name: opts.theme,
            peek_theme,
            opts: opts.clone(),
        })
    }

    pub fn theme_name(&self) -> PeekThemeName {
        self.theme_name
    }

    pub fn peek_theme(&self) -> &PeekTheme {
        &self.peek_theme
    }

    /// Compose the view-mode list for a given file type. Always appends
    /// Hex, Info, About, and Help so every file gets those views; other
    /// modes are file-type specific. The interactive event loop and the
    /// print-mode pipe path both consume this stack — pipe mode picks
    /// the first non-aux mode (or the first mode if all are aux, e.g.
    /// binary files).
    ///
    /// Per-type arms below delegate to `types::<x>::compose::compose`
    /// so each type owns its mode-building logic; this match is the
    /// single-file overview of the dispatch table.
    pub fn compose_modes(
        &self,
        source: &InputSource,
        detected: &Detected,
    ) -> Result<Vec<Box<dyn Mode>>> {
        let file_type = &detected.file_type;
        let args = &self.opts;
        let mut modes: Vec<Box<dyn Mode>> = Vec::new();
        let ctx = self.compose_ctx();

        // `--plain` is not a separate dispatch: every type composes its
        // normal mode stack. The flag only suppresses syntax highlight
        // / pretty-print inside `ContentMode` (via `ComposeCtx`), and a
        // couple of dual-view types (HTML, SVG) drop their rendered view
        // in favour of raw source. Non-text views (image, PDF page) keep
        // composing — they degrade through `StyleMode::Plain` on their own.
        if args.sgr {
            modes.push(ctx.text_content_mode(source, file_type, args, None)?);
            append_universal_modes(&mut modes, Some(source))?;
            return Ok(modes);
        }
        match file_type {
            FileType::SourceCode { .. } | FileType::Structured(_) => {
                modes.push(ctx.text_content_mode(
                    source,
                    file_type,
                    args,
                    types::structured::pretty_view_for(file_type, args.plain),
                )?);
            }
            FileType::Html => {
                types::html::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Markdown => {
                types::markdown::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Notebook => {
                types::notebook::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Image => {
                types::image::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Svg => {
                types::svg::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Email(fmt) => {
                types::email::compose::compose(source, detected, args, &ctx, &mut modes, *fmt)?;
            }
            FileType::Ebook(EbookFormat::Epub) => {
                types::ebook::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Document(fmt) => {
                types::document::compose::compose(source, detected, args, &ctx, &mut modes, *fmt)?;
            }
            FileType::Pdf(_) => {
                types::pdf::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::PostScript(_) => {
                types::eps::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Spreadsheet(fmt) => {
                types::spreadsheet::compose::compose(
                    source, detected, args, &ctx, &mut modes, *fmt,
                )?;
            }
            FileType::Presentation(fmt) => {
                types::presentation::compose::compose(
                    source, detected, args, &ctx, &mut modes, *fmt,
                )?;
            }
            FileType::Comic(ComicFormat::Cbz) => {
                types::comic::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Archive(fmt) => {
                types::archive::compose::compose(source, detected, args, &ctx, &mut modes, *fmt)?;
            }
            FileType::DiskImage(fmt) => {
                types::disk_image::compose::compose(
                    source, detected, args, &ctx, &mut modes, *fmt,
                )?;
            }
            FileType::ObjectFile => {
                types::objfile::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Classfile => {
                types::classfile::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Lmdb => {
                types::lmdb::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Manual => peek_manual::compose(&mut modes),
            FileType::DsStore => {
                types::ds_store::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Audio(fmt) => {
                types::audio::compose::compose(source, detected, args, &ctx, &mut modes, *fmt)?;
            }
            FileType::Csv(fmt) => {
                types::csv::compose::compose(source, detected, args, &ctx, &mut modes, *fmt)?;
            }
            FileType::Sqlite(fmt) => {
                types::sqlite::compose::compose(source, detected, args, &ctx, &mut modes, *fmt)?;
            }
            FileType::Cert(fmt) => {
                types::cert::compose::compose(source, detected, args, &ctx, &mut modes, *fmt)?;
            }
            FileType::Font(_) => {
                types::font::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::VObject(fmt) => {
                types::vobject::compose::compose(source, detected, args, &ctx, &mut modes, *fmt)?;
            }
            FileType::Directory => {
                types::directory::compose::compose(source, detected, args, &ctx, &mut modes)?;
            }
            FileType::Compressed(_) => {
                // Bare-codec streams normally resolve to their inner
                // content upstream via `resolve_transparent`, so reaching
                // this arm means decompression either failed or was
                // *deferred* (a big file in a Default session, awaiting
                // the load prompt). Push nothing file-type-specific — the
                // universal Hex + Info tail below renders the raw
                // compressed bytes, and on failure the FileInfo warning
                // row surfaces the error.
            }
            FileType::Binary => {
                // Default view for binary IS hex; HexMode is appended
                // below in the always-present block.
            }
        }

        // Directories opt out of Hex: no byte stream to dump. (The Unix
        // path tolerated `File::open` on a directory as a silent 0-byte
        // file; Windows rejects directory handles outright.)
        let hex_source = (!matches!(file_type, FileType::Directory)).then_some(source);
        append_universal_modes(&mut modes, hex_source)?;
        Ok(modes)
    }

    /// Select startup options for ordinary input or an explicit generated view.
    pub(crate) fn compose_with_intent(
        &self,
        source: &InputSource,
        detected: &Detected,
        intent: ComposeIntent,
    ) -> Result<Vec<Box<dyn Mode>>> {
        if intent == ComposeIntent::Ordinary {
            return self.compose_modes(source, detected);
        }
        let mut opts = self.opts.clone();
        opts.raw = false;
        opts.plain = false;
        opts.sgr = intent == ComposeIntent::GeneratedTerminal;
        if opts.sgr {
            opts.line_numbers = false;
            opts.soft_wrap = false;
        }
        Self {
            theme_manager: Rc::clone(&self.theme_manager),
            theme_name: self.theme_name,
            peek_theme: self.peek_theme.clone(),
            opts,
        }
        .compose_modes(source, detected)
    }

    fn compose_ctx(&self) -> ComposeCtx {
        ComposeCtx {
            theme_manager: Rc::clone(&self.theme_manager),
        }
    }
}

#[cfg(test)]
mod graphics_tests {
    use clap::Parser;
    use peek_foundation::info::{FileInfo, NoExtras, RenderOptions};
    use peek_foundation::viewer::image_render::{GraphicsCapabilities, ImageMode};
    use peek_foundation::viewer::modes::{ModeId, RenderCtx};
    use peek_foundation::viewer::ui::Action;
    use peek_theme::StyleMode;

    use super::*;
    use crate::Args;

    #[test]
    fn static_bitmap_consumers_share_native_output_and_glyph_fallback() {
        for path in [
            "test-images/clover.png",
            "test-images/calendar.svg",
            "test-audio/sample-tagged.mp3",
            "test-books/sample-pages.cbz",
            "test-data/sample.key",
            "test-images/tropical-jungle-rgbpreview.eps",
            "test-data/fonts/sacramento/Sacramento-Regular.ttf",
            "test-books/frankenstein.epub",
        ] {
            let args = Args::parse_from(["peek", "--no-svg-anim", path]);
            let registry = Registry::new(&args.compose_opts()).expect("registry");
            let source =
                InputSource::File(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path));
            let detected = peek_detect::detect::detect(&source).expect("detect fixture");
            let mut modes = registry.compose_modes(&source, &detected).expect("compose");
            let mode = modes
                .iter_mut()
                .find(|m| matches!(m.id(), ModeId::ImageRender | ModeId::Rendered))
                .expect(path);
            let info = FileInfo {
                file_name: path.into(),
                path: path.into(),
                size_bytes: 0,
                mimes: vec![],
                warnings: vec![],
                modified: None,
                created: None,
                permissions: None,
                compression: None,
                extras: Box::new(NoExtras),
            };
            let mut ctx = RenderCtx {
                file_info: &info,
                theme_name: registry.theme_name(),
                peek_theme: registry.peek_theme(),
                render_opts: RenderOptions::default(),
                term_cols: 30,
                term_rows: 12,
                graphics: GraphicsCapabilities {
                    preferred: Some(ImageMode::Kitty),
                    kitty: true,
                    cell_width: 8,
                    cell_height: 16,
                    ..Default::default()
                },
            };
            let window = mode.render_window(&ctx, 0, 12).expect(path);
            let bitmap = window.bitmap.expect(path);
            assert!(bitmap.cols <= 30 && bitmap.rows <= 12, "{path}: viewport");
            assert_eq!(
                bitmap.rgba.len(),
                (bitmap.width * bitmap.height * 4) as usize
            );
            if path == "test-images/clover.png" {
                // Changing font metrics can preserve the cell grid while
                // changing image layout. The prepared cache must reflow.
                ctx.graphics.cell_height = 24;
                let reflowed = mode
                    .render_window(&ctx, 0, 12)
                    .expect("new cell aspect")
                    .bitmap
                    .expect("pixels");
                assert_ne!((bitmap.cols, bitmap.rows), (reflowed.cols, reflowed.rows));
                ctx.graphics.cell_height = 16;
            }
            mode.handle(Action::ZoomIn);
            let zoomed = mode.render_window(&ctx, 0, 12).expect("zoom");
            assert!(zoomed.bitmap.is_some(), "{path}: native zoom");
            ctx.graphics = Default::default();
            let fallback = mode.render_window(&ctx, 0, 12).expect("fallback");
            assert!(
                fallback.bitmap.is_none() && !fallback.lines.is_empty(),
                "{path}: glyph fallback"
            );
        }
    }

    #[test]
    fn animations_use_native_graphics_and_keep_glyph_fallback() {
        for path in [
            "test-images/lightning.gif",
            "test-images/rickroll.webp",
            "test-images/loader-dots.svg",
        ] {
            let render = |request: &str, supported: bool| {
                let args = Args::parse_from(["peek", "--image-mode", request, path]);
                let registry = Registry::new(&args.compose_opts()).expect("registry");
                let source =
                    InputSource::File(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path));
                let detected = peek_detect::detect::detect(&source).expect("detect");
                let mut modes = registry.compose_modes(&source, &detected).expect("compose");
                let mode = modes
                    .iter_mut()
                    .find(|m| m.id() == ModeId::Animation)
                    .expect("animation");
                let info = FileInfo {
                    file_name: path.into(),
                    path: path.into(),
                    size_bytes: 0,
                    mimes: vec![],
                    warnings: vec![],
                    modified: None,
                    created: None,
                    permissions: None,
                    compression: None,
                    extras: Box::new(NoExtras),
                };
                let ctx = RenderCtx {
                    file_info: &info,
                    theme_name: registry.theme_name(),
                    peek_theme: registry.peek_theme(),
                    render_opts: RenderOptions::default(),
                    term_cols: 20,
                    term_rows: 10,
                    graphics: GraphicsCapabilities {
                        preferred: Some(ImageMode::Kitty),
                        kitty: supported,
                        ..Default::default()
                    },
                };
                mode.render_window(&ctx, 0, 10).expect("frame")
            };
            let glyphs = render("full", true);
            let native = render("kitty", true);
            assert!(native.bitmap.is_some(), "{path}: native frame");
            assert!(glyphs.bitmap.is_none());
            let fallback = render("kitty", false);
            assert!(fallback.bitmap.is_none());
            assert_eq!(fallback.lines, glyphs.lines, "{path}: glyph fallback");
        }
    }

    #[test]
    fn explicit_glyph_modes_ignore_native_capabilities() {
        let caps = GraphicsCapabilities {
            preferred: Some(ImageMode::Kitty),
            kitty: true,
            ..Default::default()
        };
        for mode in [
            ImageMode::Full,
            ImageMode::Block,
            ImageMode::Geo,
            ImageMode::Ascii,
            ImageMode::Contour,
        ] {
            assert_eq!(caps.resolve(mode, StyleMode::TrueColor), mode);
        }
    }
}
