//! Pdfium-backed PDF reader.
//!
//! Owns the lazy `Pdfium` global (one per process — the underlying C++
//! library has process-wide state) and exposes high-level primitives
//! the read-modes / extract / info-gather paths consume:
//!
//! * `open_doc` parses a PDF from any [`InputSource`] into a `Doc` that
//!   can be cheaply cloned across the page mode, text mode, and the
//!   embed listing — `Doc` is `Arc`-backed.
//! * `list_pages`, `page_text`, `render_page` cover the read-mode work.
//! * `list_embeds`, `read_embed` cover the `/EmbeddedFiles` listing
//!   and per-attachment extract.
//!
//! The Pdfium dynamic library is located in this priority order:
//!   1. The directory of the running executable (release-tarball layout).
//!   2. The compile-time `.pdfium/{lib,bin}` under the project root (dev
//!      fallback — Unix builds drop the dylib under `lib/`, Windows
//!      builds drop `pdfium.dll` under `bin/`).
//!   3. System library paths (`Pdfium::bind_to_system_library`).
//!
//! All three are tried before surfacing a missing-library error.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use image::DynamicImage;
use pdfium_render::prelude::*;
use peek_io::InputSource;

use crate::viewer::listing::FlatEntry;

/// Process-wide Pdfium handle. Holds the C++ library bindings; a
/// `PdfDocument` borrows from it for as long as the doc lives.
static PDFIUM: OnceLock<Result<Pdfium, String>> = OnceLock::new();

/// Whether native PDF previews can be opened in this process.
pub fn available() -> bool {
    pdfium().is_ok()
}

fn pdfium() -> Result<&'static Pdfium> {
    let result = PDFIUM.get_or_init(init_pdfium);
    result
        .as_ref()
        .map_err(|e| anyhow!("pdfium init failed: {e}"))
}

fn init_pdfium() -> Result<Pdfium, String> {
    let bindings = locate_bindings().map_err(|e| e.to_string())?;
    Ok(Pdfium::new(bindings))
}

fn locate_bindings() -> Result<Box<dyn PdfiumLibraryBindings>> {
    let mut errors: Vec<String> = Vec::new();

    // 1. Next to the running executable (release tarball ships the
    //    dylib alongside `peek`).
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let path = Pdfium::pdfium_platform_library_name_at_path(dir);
        match Pdfium::bind_to_library(&path) {
            Ok(b) => return Ok(b),
            Err(e) => errors.push(format!("exe-dir bind ({}): {e}", dir.display())),
        }
    }

    // 2. Project-local `.pdfium/{lib,bin}` (dev workflow). `CARGO_MANIFEST_DIR`
    //    is baked in at compile time — only useful when running from
    //    the dev's own machine. Released binaries land elsewhere and
    //    fall through to system search.
    //
    //    The pdfium-binaries release layout varies by platform: macOS
    //    and Linux drop `libpdfium.{dylib,so}` under `lib/`; Windows
    //    drops `pdfium.dll` under `bin/`. Probe both so the dev path
    //    works regardless of host.
    let dev_root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).join(".pdfium");
    for subdir in ["lib", "bin"] {
        let dev_dir = dev_root.join(subdir);
        if !dev_dir.exists() {
            continue;
        }
        let path = Pdfium::pdfium_platform_library_name_at_path(&dev_dir);
        match Pdfium::bind_to_library(&path) {
            Ok(b) => return Ok(b),
            Err(e) => errors.push(format!(".pdfium/{subdir} bind: {e}")),
        }
    }

    // 3. System library path.
    match Pdfium::bind_to_system_library() {
        Ok(b) => Ok(b),
        Err(e) => Err(anyhow!(
            "no Pdfium library found. Tried: {}; system: {e}",
            errors.join("; ")
        )),
    }
}

/// Cheaply-cloneable parsed PDF document. The underlying Pdfium handle
/// holds onto the original bytes (via `load_pdf_from_byte_vec`) for the
/// lifetime of the document, so callers don't have to keep the source.
#[derive(Clone)]
pub struct Doc {
    inner: Arc<DocInner>,
}

struct DocInner {
    document: PdfDocument<'static>,
    /// PDF version string read off the header (e.g. "1.7"). Empty on
    /// failure or when Pdfium can't decode it.
    pdf_version: String,
}

impl Doc {
    /// Number of pages in the document.
    pub fn page_count(&self) -> usize {
        self.inner.document.pages().len() as usize
    }

    /// Page dimensions in PDF points, without rasterizing it.
    pub fn page_dimensions(&self, idx: usize) -> Result<(f64, f64)> {
        let pages = self.inner.document.pages();
        let page = pages
            .get(idx as i32)
            .with_context(|| format!("page {idx} not found"))?;
        let dimensions = (
            f64::from(page.width().value),
            f64::from(page.height().value),
        );
        anyhow::ensure!(
            dimensions.0.is_finite()
                && dimensions.1.is_finite()
                && dimensions.0 > 0.0
                && dimensions.1 > 0.0,
            "invalid PDF page dimensions"
        );
        Ok(dimensions)
    }

    /// Scale page content to the target width while preserving its aspect
    /// ratio within integer pixel rounding. The source pixel limit can
    /// reduce both dimensions before Pdfium allocates the bitmap.
    pub fn render_page(&self, idx: usize, width_px: u32) -> Result<DynamicImage> {
        let _timing = crate::viewer::profile::PdfTimer::start("rasterize");
        let pages = self.inner.document.pages();
        let page = pages
            .get(idx as i32)
            .with_context(|| format!("page {idx} not found"))?;
        let (width, height) = raster_dimensions(
            f64::from(page.width().value),
            f64::from(page.height().value),
            width_px,
        )?;
        let config = PdfRenderConfig::new()
            // Fixed sizes only change the canvas and leave content at 1:1.
            // Target sizes scale the content into the bounded canvas.
            .set_target_size(width as i32, height as i32)
            .render_form_data(false)
            .render_annotations(true);
        let bitmap = page
            .render_with_config(&config)
            .context("pdfium render failed")?;
        bitmap.as_image().context("pdfium bitmap → image failed")
    }

    /// Rasterize only the visible native viewport, without a whole-page bitmap.
    pub(super) fn render_viewport(
        &self,
        idx: usize,
        viewport: super::viewport::PdfViewport,
    ) -> Result<super::viewport::PdfRaster> {
        let _timing = crate::viewer::profile::PdfTimer::start("rasterize_viewport");
        let pages = self.inner.document.pages();
        let page = pages
            .get(idx as i32)
            .with_context(|| format!("page {idx} not found"))?;
        viewport.render(&page)
    }

    /// Whether the document has any extractable text in its first few
    /// pages. Image-only PDFs (scans) and outlined-vector artwork
    /// (Illustrator `.ai`) carry no text layer, so the text view would
    /// be a dead, empty tab — compose skips it when this returns false.
    /// Probes only the leading pages so the check stays cheap on
    /// thousand-page documents; a cover image on page 1 is covered by
    /// the small window.
    pub fn has_extractable_text(&self) -> bool {
        const PROBE_PAGES: usize = 8;
        let limit = self.page_count().min(PROBE_PAGES);
        (0..limit).any(|i| {
            self.page_text(i)
                .map(|t| !t.trim().is_empty())
                .unwrap_or(false)
        })
    }

    /// Extract page `idx`'s text content. Layout heuristics use Pdfium's
    /// own text iterator (whitespace + character ordering reflect
    /// in-document order, not visual layout).
    pub fn page_text(&self, idx: usize) -> Result<String> {
        let pages = self.inner.document.pages();
        let page = pages
            .get(idx as i32)
            .with_context(|| format!("page {idx} not found"))?;
        let text = page.text().context("pdfium page text failed")?;
        Ok(text.all())
    }

    /// Extract page `idx`'s text layer as positioned words for the
    /// reconstructed-text overlay. A thin FFI walk: per character it
    /// pulls the Unicode char, the loose bounds, and (lazily, once per
    /// word) the fill color — stroke color for outline-rendered text,
    /// black when the document declares neither — and feeds them to
    /// the pure [`super::text_overlay::WordAccumulator`], which owns
    /// every split / union / y-flip rule.
    pub fn page_words(&self, idx: usize) -> Result<super::text_overlay::PageWords> {
        use super::text_overlay::{CharBounds, PageWords, WordAccumulator};

        let pages = self.inner.document.pages();
        let page = pages
            .get(idx as i32)
            .with_context(|| format!("page {idx} not found"))?;
        let page_w = page.width().value;
        let page_h = page.height().value;
        let text = page.text().context("pdfium page text failed")?;

        let mut acc = WordAccumulator::new(page_h);
        for ch in text.chars().iter() {
            let bounds = ch.loose_bounds().ok().map(|b| CharBounds {
                left: b.left().value,
                right: b.right().value,
                bottom: b.bottom().value,
                top: b.top().value,
            });
            acc.push(ch.unicode_char(), bounds, || {
                ch.fill_color()
                    .or_else(|_| ch.stroke_color())
                    .map(|c| (c.red(), c.green(), c.blue()))
                    .unwrap_or((0, 0, 0))
            });
        }

        Ok(PageWords {
            page_w,
            page_h,
            words: acc.finish(),
        })
    }

    /// Document metadata (title / author / subject / keywords / dates).
    /// Empty fields drop to `None` so the renderer can skip them.
    pub fn metadata(&self) -> crate::types::document::DocumentMetadata {
        let mut meta = crate::types::document::DocumentMetadata::default();
        let tags = self.inner.document.metadata();
        for tag in tags.iter() {
            let value = tag.value().to_string();
            if value.trim().is_empty() {
                continue;
            }
            match tag.tag_type() {
                PdfDocumentMetadataTagType::Title => meta.title = Some(value),
                PdfDocumentMetadataTagType::Author => meta.creator = Some(value),
                PdfDocumentMetadataTagType::Subject => meta.subject = Some(value),
                PdfDocumentMetadataTagType::Keywords => meta.keywords = Some(value),
                PdfDocumentMetadataTagType::CreationDate => meta.created = parse_pdf_date(&value),
                PdfDocumentMetadataTagType::ModificationDate => {
                    meta.modified = parse_pdf_date(&value)
                }
                _ => {}
            }
        }
        meta
    }

    pub fn pdf_version(&self) -> &str {
        &self.inner.pdf_version
    }

    pub fn is_encrypted(&self) -> bool {
        // Pdfium only loads unprotected (or already-unlocked) PDFs via
        // `load_pdf_from_byte_vec(_, None)`, so a successfully opened
        // doc was either unencrypted or the password was empty. We
        // don't have a reliable signal for "carries an /Encrypt dict"
        // from this entry point, so leave the flag off until there's
        // a real use for it.
        false
    }

    /// List embedded resources for the listing view: `/EmbeddedFiles`
    /// attachments under `attachments/`, plus inline page-image
    /// XObjects under `pages/page{N}/image{M}.{ext}`. Both sets share
    /// one tree so the user gets one TOC for everything they could
    /// pull out of the PDF.
    ///
    /// Image format extension is inferred from raw embedded bytes
    /// when those carry a recognisable codec (JPEG / PNG); other
    /// codecs (JBIG2, FlateDecode'd raw RGB) fall back to `.png` and
    /// the extract path re-encodes via `image::DynamicImage`.
    pub fn list_embeds(&self) -> Vec<FlatEntry> {
        let mut out = Vec::new();

        // 1. /EmbeddedFiles attachments
        let attachments = self.inner.document.attachments();
        let mut seen_attach = std::collections::HashSet::new();
        for (i, att) in attachments.iter().enumerate() {
            let name = unique_name(&mut seen_attach, &att.name(), i, "attachment");
            out.push(FlatEntry {
                path: format!("attachments/{name}"),
                size: att.len() as u64,
                mtime: None,
                mode: None,
                is_dir: false,
            });
        }

        // 2. Inline page-image XObjects. Walk every page's object list
        //    and surface anything the page-content stream paints as a
        //    raster. Vector / shading / form XObjects are skipped.
        let pages = self.inner.document.pages();
        for page_idx in 0..pages.len() {
            let Ok(page) = pages.get(page_idx) else {
                continue;
            };
            let mut img_idx = 0usize;
            for obj in page.objects().iter() {
                let Some(img) = obj.as_image_object() else {
                    continue;
                };
                img_idx += 1;
                // Use the raw embedded codec extension when it's a
                // recognisable file format; otherwise mark `.png`
                // because the extract path re-encodes the decoded
                // pixmap as PNG. List label has to match what the
                // user actually gets on extract — a `.bin` listed
                // here would route through detect.rs's `.bin` →
                // "Raw disk image" arm on recursive peek even
                // though the bytes are a valid PNG.
                let (ext, size) = match img.get_raw_image_data() {
                    Ok(bytes) => (
                        image_ext_from_bytes(&bytes).unwrap_or("png"),
                        bytes.len() as u64,
                    ),
                    Err(_) => ("png", 0),
                };
                out.push(FlatEntry {
                    path: format!("pages/page{}/image{}.{}", page_idx + 1, img_idx, ext),
                    size,
                    mtime: None,
                    mode: None,
                    is_dir: false,
                });
            }
        }

        out
    }

    /// Read a listed embedded resource by its `list_embeds` path.
    ///
    /// * `attachments/<name>` — looks up the matching `/EmbeddedFiles`
    ///   entry and saves its bytes.
    /// * `pages/page{N}/image{M}.{ext}` — walks page N's objects to
    ///   the Mth image object. Tries `get_raw_image_data` first
    ///   (preserves the original JPEG / PNG bytes); on failure or
    ///   when the codec isn't a usable file format, falls back to
    ///   `get_raw_image` → re-encode as PNG.
    pub fn read_embed(&self, key: &str) -> Result<Bytes> {
        if let Some(name) = key.strip_prefix("attachments/") {
            return self.read_attachment(name);
        }
        if key.starts_with("pages/page") {
            return self.read_page_image(key);
        }
        Err(anyhow!("unknown embed key {key}"))
    }

    fn read_attachment(&self, name: &str) -> Result<Bytes> {
        let attachments = self.inner.document.attachments();
        let mut seen = std::collections::HashSet::new();
        for (i, att) in attachments.iter().enumerate() {
            let candidate = unique_name(&mut seen, &att.name(), i, "attachment");
            if candidate == name {
                let bytes = att
                    .save_to_bytes()
                    .with_context(|| format!("failed to extract attachment {name}"))?;
                return Ok(Bytes::from(bytes));
            }
        }
        Err(anyhow!("attachment {name} not found"))
    }

    /// Parse `pages/page{N}/image{M}.<ext>` and return the matching
    /// raw image bytes. N and M are 1-based.
    fn read_page_image(&self, key: &str) -> Result<Bytes> {
        let (page_n, img_n) =
            parse_page_image_key(key).ok_or_else(|| anyhow!("malformed page-image key {key}"))?;
        let pages = self.inner.document.pages();
        let page = pages
            .get((page_n - 1) as i32)
            .with_context(|| format!("page {page_n} not found"))?;
        let mut count = 0usize;
        for obj in page.objects().iter() {
            let Some(img) = obj.as_image_object() else {
                continue;
            };
            count += 1;
            if count != img_n {
                continue;
            }
            // Prefer raw embedded bytes — preserves original JPEG /
            // PNG fidelity. Fall back to re-encoding the decoded
            // pixmap as PNG for codecs we can't surface directly
            // (JBIG2, raw FlateDecode'd RGB, …).
            if let Ok(raw) = img.get_raw_image_data()
                && image_ext_from_bytes(&raw).is_some()
            {
                return Ok(Bytes::from(raw));
            }
            let pixmap = img.get_raw_image().context("decode embedded image")?;
            let mut buf = Vec::new();
            pixmap
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .context("re-encode embedded image as PNG")?;
            return Ok(Bytes::from(buf));
        }
        Err(anyhow!("image {img_n} on page {page_n} not found"))
    }
}

/// Return a unique, filesystem-safe variant of `raw` for the
/// listing's TOC. Strips slashes from inner names and adds `_2`,
/// `_3`, … on collision.
fn unique_name(
    seen: &mut std::collections::HashSet<String>,
    raw: &str,
    idx: usize,
    fallback: &str,
) -> String {
    let base = if raw.trim().is_empty() {
        format!("{fallback}{}", idx + 1)
    } else {
        raw.replace('/', "_")
    };
    if seen.insert(base.clone()) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}_{n}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

/// Detect a useful file extension from an embedded image's raw
/// bytes. PDFs commonly carry JPEG-DCT and PNG-style streams that
/// `get_raw_image_data` returns verbatim.
fn image_ext_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG") {
        Some("png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.starts_with(b"RIFF") {
        Some("webp")
    } else if bytes.starts_with(b"II*\x00") || bytes.starts_with(b"MM\x00*") {
        Some("tiff")
    } else {
        None
    }
}

/// Parse `pages/page{N}/image{M}.<ext>` → `(N, M)`. Returns `None`
/// if the layout doesn't match (unsanitised / unrelated keys).
fn parse_page_image_key(key: &str) -> Option<(usize, usize)> {
    let rest = key.strip_prefix("pages/page")?;
    let (page_str, after_page) = split_digits(rest)?;
    let after_slash = after_page.strip_prefix("/image")?;
    let (img_str, _) = split_digits(after_slash)?;
    Some((page_str.parse().ok()?, img_str.parse().ok()?))
}

fn split_digits(s: &str) -> Option<(&str, &str)> {
    let end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if end == 0 {
        return None;
    }
    Some((&s[..end], &s[end..]))
}

/// Bound source pixels before Pdfium allocates its bitmap. Encoder and
/// viewport buffers have separate limits.
pub(crate) fn raster_dimensions(
    page_width: f64,
    page_height: f64,
    width: u32,
) -> Result<(u32, u32)> {
    const MAX_PIXELS: u64 = 32_000_000;
    anyhow::ensure!(
        page_width.is_finite() && page_height.is_finite() && page_width > 0.0 && page_height > 0.0,
        "invalid PDF page dimensions"
    );
    let width = width.clamp(1, 4096) as f64;
    let height = (width * page_height / page_width).round().max(1.0);
    let scale = ((MAX_PIXELS as f64 / (width * height)).sqrt())
        .min((i32::MAX as f64 - 1.0) / height)
        .min(1.0);
    let mut w = (width * scale).floor().max(1.0) as u32;
    let mut h = (height * scale).floor().max(1.0) as u32;
    // A one-pixel minimum on an extreme axis can exceed the area estimate.
    if u64::from(w) * u64::from(h) > MAX_PIXELS {
        h = h.min((MAX_PIXELS / u64::from(w)) as u32);
        w = w.min((MAX_PIXELS / u64::from(h.max(1))) as u32);
    }
    Ok((w, h))
}

/// Open a PDF from any [`InputSource`]. Bytes are pulled into memory
/// and handed to Pdfium via `load_pdf_from_byte_vec` so the document
/// owns the underlying buffer.
pub fn open_doc(source: &InputSource) -> Result<Doc> {
    let _timing = crate::viewer::profile::PdfTimer::start("document_open");
    let pdfium = pdfium()?;
    let bytes = source
        .read_bytes(peek_io::limits::Budget::BulkWalk("PDF"))
        .context("failed to read PDF source")?;
    let pdf_version = read_pdf_version(&bytes);
    let document = pdfium
        .load_pdf_from_byte_vec(bytes.into(), None)
        .context("pdfium failed to parse PDF")?;
    Ok(Doc {
        inner: Arc::new(DocInner {
            document,
            pdf_version,
        }),
    })
}

/// Parse a PDF date string (`D:YYYYMMDDHHmmSS±HH'mm'`) into a wall-clock
/// instant. Only the year is required; absent lower fields default (month/day
/// → 1, time → 0). Returns `None` when the prefix or layout doesn't match, so
/// the caller drops the field rather than record a wrong date.
fn parse_pdf_date(raw: &str) -> Option<SystemTime> {
    let body = raw.strip_prefix("D:").unwrap_or(raw);
    let field = |start: usize, len: usize, default: u32| -> Option<u32> {
        match body.get(start..start + len) {
            None => Some(default),
            Some(s) if s.bytes().all(|b| b.is_ascii_digit()) => s.parse().ok(),
            Some(_) => None,
        }
    };
    // Year is mandatory and must be four digits; everything below it defaults.
    let year: i64 = body
        .get(0..4)
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))?
        .parse()
        .ok()?;
    let month = field(4, 2, 1)?;
    let day = field(6, 2, 1)?;
    let hour = field(8, 2, 0)?;
    let minute = field(10, 2, 0)?;
    let second = field(12, 2, 0)?;
    // Trailing offset: empty / `Z` → UTC; `±HH'mm'` → the local−UTC offset.
    let offset = crate::info::parse_utc_offset(body.get(14..).unwrap_or(""))?;
    crate::info::timestamp_from_civil(year, month, day, hour, minute, second, offset)
}

/// Read the PDF version string from the file header (`%PDF-1.7\n…`).
/// Returns an empty string if the header isn't recognisable. Works on
/// raw bytes (avoids `from_utf8` since the binary blob immediately
/// after the version often isn't valid UTF-8).
fn read_pdf_version(bytes: &[u8]) -> String {
    const MAGIC: &[u8] = b"%PDF-";
    if !bytes.starts_with(MAGIC) {
        return String::new();
    }
    let rest = &bytes[MAGIC.len()..];
    let end = rest
        .iter()
        .take(8)
        .take_while(|b| b.is_ascii_digit() || **b == b'.')
        .count();
    String::from_utf8_lossy(&rest[..end]).into_owned()
}

#[cfg(test)]
pub(super) mod render_tests {
    use image::GenericImageView;

    use super::*;

    /// Known content makes an oversized blank canvas distinguishable from
    /// a correctly scaled page. Called from the single Pdfium integration test.
    pub fn assert_source_scale() -> Doc {
        let mut document = pdfium()
            .expect("Pdfium")
            .create_new_pdf()
            .expect("document");
        let font = document.fonts_mut().helvetica();
        for (width, height) in [(600.0, 900.0), (900.0, 600.0)] {
            let mut page = document
                .pages_mut()
                .create_page_at_end(PdfPagePaperSize::new_custom(
                    PdfPoints::new(width),
                    PdfPoints::new(height),
                ))
                .expect("page");
            page.objects_mut()
                .create_path_object_rect(
                    PdfRect::new(
                        PdfPoints::new(height * 0.2),
                        PdfPoints::new(width * 0.15),
                        PdfPoints::new(height * 0.8),
                        PdfPoints::new(width * 0.85),
                    ),
                    None,
                    None,
                    Some(PdfColor::RED),
                )
                .expect("rectangle");
            page.objects_mut()
                .create_text_object(
                    PdfPoints::new(width * 0.1),
                    PdfPoints::new(height * 0.9),
                    "PDF scaling regression",
                    font,
                    PdfPoints::new(18.0),
                )
                .expect("text");
        }
        let doc = Doc {
            inner: Arc::new(DocInner {
                document,
                pdf_version: "1.7".into(),
            }),
        };
        for idx in 0..2 {
            for width in [512, 2048, 4096] {
                let actual = doc.render_page(idx, width).expect("source raster");
                let page = doc.inner.document.pages().get(idx as i32).expect("page");
                let reference = page
                    .render_with_config(
                        &PdfRenderConfig::new()
                            .set_target_width(width as i32)
                            .render_form_data(false)
                            .render_annotations(true),
                    )
                    .expect("reference raster")
                    .as_image()
                    .expect("reference image");
                assert_eq!(actual.dimensions(), reference.dimensions());
                let (count, bounds) = content_extent(&actual);
                let (reference_count, reference_bounds) = content_extent(&reference);
                let coverage = count as f64 / (128.0 * 128.0);
                assert!(
                    (0.40..0.45).contains(&coverage),
                    "page {idx}, width {width}: content covers {coverage:.3} of the page"
                );
                assert!(
                    count.abs_diff(reference_count) <= 128,
                    "ink coverage changed"
                );
                for (actual, reference) in bounds.into_iter().zip(reference_bounds) {
                    assert!(
                        actual.abs_diff(reference) <= 1,
                        "content position or scale changed"
                    );
                }
            }
        }
        doc
    }

    pub fn assert_opacity_contract() {
        super::super::opacity_tests::assert_rendering(pdfium().expect("Pdfium"));
    }

    /// Compare the matrix viewport against Pdfium's independent full-page
    /// renderer, including intrinsic rotation, CropBoxes, and annotations.
    pub fn assert_direct_regions() {
        use super::super::viewport::PdfViewport;
        for rotation in [
            PdfPageRenderRotation::None,
            PdfPageRenderRotation::Degrees90,
            PdfPageRenderRotation::Degrees180,
            PdfPageRenderRotation::Degrees270,
        ] {
            for cropped in [false, true] {
                let mut document = pdfium()
                    .expect("Pdfium")
                    .create_new_pdf()
                    .expect("document");
                let mut page = document
                    .pages_mut()
                    .create_page_at_end(PdfPagePaperSize::new_custom(
                        PdfPoints::new(200.0),
                        PdfPoints::new(300.0),
                    ))
                    .expect("page");
                page.objects_mut()
                    .create_path_object_rect(
                        PdfRect::new(
                            PdfPoints::new(45.0),
                            PdfPoints::new(30.0),
                            PdfPoints::new(240.0),
                            PdfPoints::new(160.0),
                        ),
                        None,
                        None,
                        Some(PdfColor::RED),
                    )
                    .expect("rectangle");
                {
                    let annotations = page.annotations_mut();
                    let mut annotation =
                        annotations.create_square_annotation().expect("annotation");
                    annotation
                        .set_bounds(PdfRect::new(
                            PdfPoints::new(120.0),
                            PdfPoints::new(60.0),
                            PdfPoints::new(190.0),
                            PdfPoints::new(120.0),
                        ))
                        .expect("annotation bounds");
                    annotation
                        .set_fill_color(PdfColor::BLUE)
                        .expect("annotation fill");
                    annotation
                        .set_stroke_color(PdfColor::BLUE)
                        .expect("annotation stroke");
                }
                if cropped {
                    page.boundaries_mut()
                        .set_crop(PdfRect::new(
                            PdfPoints::new(30.0),
                            PdfPoints::new(20.0),
                            PdfPoints::new(250.0),
                            PdfPoints::new(180.0),
                        ))
                        .expect("CropBox");
                }
                page.set_rotation(rotation);
                let fw = (page.width().value * 2.0).round() as u32;
                let fh = (page.height().value * 2.0).round() as u32;
                let full = page
                    .render_with_config(
                        &PdfRenderConfig::new().set_target_size(fw as i32, fh as i32),
                    )
                    .expect("full reference")
                    .as_image()
                    .expect("reference image")
                    .into_rgba8();
                assert!(
                    full.pixels().any(|p| p[2] > 200 && p[0] < 40),
                    "annotation must appear"
                );
                assert_user_rotations(&page, &DynamicImage::ImageRgba8(full.clone()));
                // Smart bounds are in displayed coordinates, including page
                // rotation and CropBox translation. Compare their direct fit
                // with a crop of the full reference, preserving annotations.
                let dimensions = (
                    f64::from(page.width().value),
                    f64::from(page.height().value),
                );
                let full_image = DynamicImage::ImageRgba8(full.clone());
                let bounds = super::super::viewport::ContentBounds::detect(&full_image, dimensions);
                let expected = bounds.crop(&full_image).into_rgba8();
                assert!(expected.width() < fw || expected.height() < fh);
                let (w, h) = expected.dimensions();
                let fitted = PdfViewport::fit_content(
                    dimensions,
                    bounds,
                    0,
                    crate::viewer::image_render::zoom::ZoomedView {
                        base_cols: w,
                        base_rows: h,
                        term_cols: w,
                        term_rows: h,
                        zoom: 1.0,
                    },
                    (0, 0),
                    (w, h),
                )
                .expect("smart projection")
                .render(&page)
                .expect("smart render")
                .pixels
                .into_rgba8();
                assert!(
                    fitted.pixels().any(|p| p[2] > 200 && p[0] < 40),
                    "smart fit must retain annotations"
                );
                let (count, extent) = content_extent(&DynamicImage::ImageRgba8(fitted));
                let (reference_count, reference_extent) =
                    content_extent(&DynamicImage::ImageRgba8(expected));
                assert!(
                    count.abs_diff(reference_count) < reference_count / 20 + 16,
                    "smart fit ink coverage: rotation={rotation:?}, cropped={cropped}"
                );
                for (actual, reference) in extent.into_iter().zip(reference_extent) {
                    assert!(
                        actual.abs_diff(reference) <= 2,
                        "smart fit position: rotation={rotation:?}, cropped={cropped}"
                    );
                }
                for (x, y, w, h) in [
                    (0, 0, fw, fh),
                    (37, 53, fw - 70, fh - 90),
                    (fw - 1, fh - 1, 1, 1),
                ] {
                    let viewport = PdfViewport {
                        size: (w, h),
                        scale: (2.0, 2.0),
                        offset: (-(x as f32), -(y as f32)),
                        page_size: (fw as f32, fh as f32),
                        content_bounds: super::super::viewport::ContentBounds::PAGE,
                        rotation: Default::default(),
                    };
                    let direct = viewport.render(&page).expect("direct").pixels.into_rgba8();
                    let expected = image::imageops::crop_imm(&full, x, y, w, h).to_image();
                    assert!(
                        direct.as_raw() == expected.as_raw(),
                        "rotation={rotation:?}, cropped={cropped}, roi=({x},{y},{w},{h})"
                    );
                }
                let padded = PdfViewport {
                    size: (fw + 26, fh + 34),
                    scale: (2.0, 2.0),
                    offset: (13.0, 17.0),
                    page_size: (fw as f32, fh as f32),
                    content_bounds: super::super::viewport::ContentBounds::PAGE,
                    rotation: Default::default(),
                }
                .render(&page)
                .expect("padded")
                .pixels
                .into_rgba8();
                assert_eq!(padded.get_pixel(0, 0).0, [0, 0, 0, 0]);
                assert_eq!(padded.get_pixel(fw + 25, fh + 33).0, [0, 0, 0, 0]);
                assert_eq!(
                    image::imageops::crop_imm(&padded, 13, 17, fw, fh)
                        .to_image()
                        .as_raw(),
                    full.as_raw()
                );
            }
        }
    }

    // Sampling normalized coordinates avoids scanning millions of source
    // pixels while still detecting content that shrinks inside its canvas.
    fn assert_user_rotations(page: &PdfPage<'_>, reference: &DynamicImage) {
        use super::super::viewport::{ContentBounds, PdfViewport};
        use crate::viewer::image_render::Rotation;
        let dimensions = (
            f64::from(page.width().value),
            f64::from(page.height().value),
        );
        for rotation in [
            Rotation::Deg0,
            Rotation::Deg90,
            Rotation::Deg180,
            Rotation::Deg270,
        ] {
            for bounds in [
                ContentBounds::PAGE,
                ContentBounds::detect(reference, dimensions),
            ] {
                let expected = crate::types::image::pipeline::render::rotate_pixels(
                    bounds.crop(reference),
                    rotation,
                )
                .into_rgba8();
                let (w, h) = expected.dimensions();
                let mut viewport = PdfViewport::fit_content(
                    rotation.dimensions(dimensions),
                    bounds.rotated(rotation),
                    0,
                    crate::viewer::image_render::zoom::ZoomedView {
                        base_cols: w,
                        base_rows: h,
                        term_cols: w,
                        term_rows: h,
                        zoom: 1.0,
                    },
                    (0, 0),
                    (w, h),
                )
                .expect("rotated viewport");
                viewport.rotation = rotation;
                let actual = viewport
                    .render(page)
                    .expect("rotated render")
                    .pixels
                    .into_rgba8();
                let wrong = actual
                    .pixels()
                    .zip(expected.pixels())
                    .filter(|(a, b)| a.0.iter().zip(b.0).any(|(a, b)| a.abs_diff(b) > 16))
                    .count();
                assert!(
                    wrong < (w as usize * h as usize / 100) + 16,
                    "rotation={rotation:?}, bounds={bounds:?}, different pixels={wrong}"
                );
            }
        }
    }

    fn content_extent(image: &DynamicImage) -> (u32, [u32; 4]) {
        let mut count = 0;
        let mut bounds = [128, 128, 0, 0];
        for y in 0..128 {
            for x in 0..128 {
                let pixel = image.get_pixel(
                    (2 * x + 1) * image.width() / 256,
                    (2 * y + 1) * image.height() / 256,
                );
                if pixel.0[..3].iter().any(|&value| value < 200) {
                    count += 1;
                    bounds[0] = bounds[0].min(x);
                    bounds[1] = bounds[1].min(y);
                    bounds[2] = bounds[2].max(x);
                    bounds[3] = bounds[3].max(y);
                }
            }
        }
        (count, bounds)
    }
}
