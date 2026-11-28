//! PDF support: paged-image render, text extraction, and embedded-files
//! listing. Built on Pdfium (Google's PDF library, dynamically loaded
//! from a `libpdfium.*` shipped alongside the peek binary).
//!
//! The three modes mirror existing patterns:
//!   * [`PdfPageRenderer`] — paged rasterizer, one page at a time,
//!     wrapped in the generic [`crate::viewer::paged::PagedImageMode`]
//!     ([`crate::types::comic::cbz::CbzPageRenderer`] analog)
//!   * [`PdfTextRenderer`] — width-cached text render, wrapped in the
//!     generic [`crate::viewer::modes::RenderedTextMode`]
//!   * [`crate::viewer::listing::ListingMode`] of `/EmbeddedFiles`
//!     attachments — extract path lives in [`extract`]

mod band;
mod cache;
pub mod compose;
pub mod extract;
pub mod info;
pub mod info_gather;
pub mod info_render;
#[cfg(test)]
mod opacity_tests;
pub mod package;
pub mod page_renderer;
pub mod text_overlay;
pub mod text_renderer;
mod viewport;

pub use info::PdfStats;
pub(crate) use page_renderer::PdfPageRenderer;
/// Format enum, re-exported from `peek_detect` at the module root so
/// reader code keeps a local `crate::types::pdf::PdfFlavor` path.
pub use peek_detect::types::pdf::PdfFlavor;
pub(crate) use text_renderer::PdfTextRenderer;
