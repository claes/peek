//! Explicit, bounded document conversion. No detection or open path calls this module.
//! The pure Weavon host denies external files, networking, and processes.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use peek_detect::{Detected, DocumentFormat, FileType};
use peek_io::InputSource;
use peek_io::limits::Budget;
pub use weavon::CancelToken;
use weavon::{
    CompatMode, Context, FormatSpec, Reader, ReaderOptions, Source, Sources, WrapOption,
    WriterOptions,
};

pub const MAX_BYTES: u64 = peek_io::limits::WHOLE_DOC_BYTES;

/// Deliberate allowlist; a newly registered upstream reader is not automatically exposed.
pub const SOURCE_FORMATS: &[&str] = &[
    "markdown",
    "html",
    "docx",
    "odt",
    "rtf",
    "epub",
    "ipynb",
    "asciidoc",
    "rst",
    "org",
    "djot",
    "mediawiki",
    "dokuwiki",
    "creole",
    "jira",
    "textile",
    "muse",
    "t2t",
    "man",
    "mdoc",
    "pod",
    "latex",
    "typst",
    "docbook",
    "jats",
    "bits",
    "fb2",
    "fodt",
    "opml",
    "bibtex",
    "biblatex",
    "ris",
    "endnotexml",
    "csljson",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Markdown,
    Html,
    Text,
    Terminal,
    Pdf,
}

impl Target {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "markdown" | "md" => Some(Self::Markdown),
            "html" => Some(Self::Html),
            "text" | "txt" | "plain" => Some(Self::Text),
            "terminal" | "ansi" | "sgr" => Some(Self::Terminal),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Markdown => "Markdown",
            Self::Html => "HTML",
            Self::Text => "Text",
            Self::Terminal => "Terminal",
            Self::Pdf => "PDF",
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Html => "html",
            Self::Text => "txt",
            Self::Terminal => "ansi",
            Self::Pdf => "pdf",
        }
    }
    fn writer(self) -> &'static str {
        match self {
            Self::Markdown => "gfm",
            Self::Html => "html5",
            Self::Text => "plain",
            Self::Terminal => "ansi",
            Self::Pdf => "",
        }
    }
}

pub struct Converted {
    pub bytes: Vec<u8>,
    pub name: String,
    pub warnings: Vec<String>,
    pub columns: Option<usize>,
}

/// Suggest a reader without treating unknown XML/JSON as a document dialect.
pub fn suggest(source: &InputSource, detected: &Detected) -> Option<&'static str> {
    match detected.file_type {
        FileType::Markdown => return Some("markdown"),
        FileType::Html => return Some("html"),
        FileType::Notebook => return Some("ipynb"),
        FileType::Document(DocumentFormat::Docx) => return Some("docx"),
        FileType::Document(DocumentFormat::Odt) => return Some("odt"),
        FileType::Document(DocumentFormat::Rtf) => return Some("rtf"),
        FileType::Ebook(peek_detect::EbookFormat::Epub) => return Some("epub"),
        _ => {}
    }
    let name = source.name();
    let ext = Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "adoc" | "asciidoc" | "asc" => "asciidoc",
        "rst" | "rest" => "rst",
        "org" => "org",
        "dj" | "djot" => "djot",
        "wiki" | "mediawiki" => "mediawiki",
        "textile" => "textile",
        "muse" => "muse",
        "t2t" => "t2t",
        "man" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => "man",
        "mdoc" => "mdoc",
        "pod" => "pod",
        "tex" | "latex" => "latex",
        "typ" => "typst",
        "dbk" | "docbook" => "docbook",
        "jats" => "jats",
        "fb2" => "fb2",
        "fodt" => "fodt",
        "opml" => "opml",
        "bib" => "bibtex",
        "ris" => "ris",
        _ => return None,
    })
}

/// Parse once and write the requested format without enabling native workflow steps.
pub fn convert(
    source: &InputSource,
    from: &str,
    target: Target,
    cancel: CancelToken,
    columns: usize,
) -> Result<Converted> {
    ensure!(
        SOURCE_FORMATS.contains(&from),
        "unsupported source format: {from}"
    );
    let mut context = Context::pure();
    context.set_cancel_token(Some(cancel));
    context.set_deadline(Some(Instant::now() + Duration::from_secs(30)));
    context.limits.max_input_size = MAX_BYTES;
    context.limits.max_output_size = MAX_BYTES;
    context.limits.max_archive_size = MAX_BYTES;
    context.limits.max_archive_entries = 10_000;
    context.limits.max_resource_size = MAX_BYTES;
    context.limits.max_embedded_size = MAX_BYTES;
    context.limits.max_table_cells = 20_000;
    context.limits.max_macro_expansions = 100_000;
    context.limits.max_filter_steps = 0;
    context.check_deadline()?;
    let bytes = source.read_bytes(Budget::WholeDoc("interactive document transformation"))?;
    let mut options = ReaderOptions::default();
    options.extensions = FormatSpec::parse(from).extensions_with_mode(CompatMode::Pandoc3_13)?;
    let reader = weavon::formats::reader(from).context("source reader unavailable")?;
    let mut doc = match reader {
        Reader::Text(reader) => reader.read(
            &Sources(vec![Source {
                name: source.name().into(),
                text: std::str::from_utf8(&bytes)
                    .context("source must be UTF-8")?
                    .into(),
            }]),
            &options,
            &mut context,
        )?,
        Reader::Binary(reader) => reader.read(&bytes, &options, &mut context)?,
    };
    context.check_deadline()?;
    // Bibliography readers return references in metadata, not visible blocks.
    if matches!(
        from,
        "bibtex" | "biblatex" | "ris" | "endnotexml" | "csljson"
    ) {
        weavon::citeproc::filter::process_citations(
            &mut context,
            &mut doc,
            weavon::citeproc::filter::Hooks {
                find_resource: &mut |_, _| None,
                yaml_references: &mut |_, _, _| {
                    Err(weavon::Error::App(
                        "external bibliographies are disabled".into(),
                    ))
                },
                bib_references: None,
            },
        )?;
    }
    let output = if target == Target::Pdf {
        weavon_pdf::write_embedded_pdf(&doc, &Default::default(), &mut context)?
    } else {
        let mut options = WriterOptions::default();
        options.extensions =
            FormatSpec::parse(target.writer()).extensions_with_mode(CompatMode::Pandoc3_13)?;
        options.wrap_text = if target == Target::Terminal {
            options.columns = i64::try_from(columns.max(1)).unwrap_or(i64::MAX);
            WrapOption::WrapAuto
        } else {
            WrapOption::WrapNone
        };
        options.highlight_style = None;
        let out = weavon::formats::writer(target.writer())
            .context("destination writer unavailable")?
            .write(&doc, &options, &mut context)?
            .into_bytes();
        if target == Target::Html {
            let mut html =
                b"<!doctype html><html><head><meta charset=\"utf-8\"></head><body>".to_vec();
            html.extend_from_slice(&out);
            html.extend_from_slice(b"</body></html>");
            html
        } else {
            out
        }
    };
    context.check_deadline()?;
    if output.len() as u64 > MAX_BYTES {
        bail!("converted output exceeds 32 MiB");
    }
    let mut warnings: Vec<String> = context
        .log()
        .iter()
        .take(128)
        .map(|message| message.text().chars().take(2048).collect())
        .collect();
    warnings.extend(context.diagnostics().iter().take(128).map(|diagnostic| {
        format!(
            "{}: {}",
            diagnostic.code,
            diagnostic.message.chars().take(2048).collect::<String>()
        )
    }));
    if context.log().len() > 128 || context.diagnostics().len() > 128 {
        warnings.push("Additional conversion warnings omitted".into());
    }
    let original = source.name();
    let stem = Path::new(original)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    Ok(Converted {
        bytes: output,
        name: format!("{stem}.transformed.{}", target.extension()),
        warnings,
        columns: (target == Target::Terminal).then_some(columns.max(1)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_readers_exist() {
        for from in SOURCE_FORMATS {
            assert!(weavon::formats::reader(from).is_some(), "{from}");
        }
    }

    #[test]
    fn rst_converts_to_all_targets_and_cancellation_stops_work() {
        let source = InputSource::memory(
            b"Title\n=====\n\nSome **bold** text.\n".to_vec(),
            "test.rst",
        );
        for target in [Target::Markdown, Target::Html, Target::Text, Target::Pdf] {
            let result = convert(&source, "rst", target, CancelToken::new(), 80).unwrap();
            assert!(!result.bytes.is_empty());
            if target == Target::Pdf {
                assert!(result.bytes.starts_with(b"%PDF-"));
            } else {
                assert!(String::from_utf8(result.bytes).unwrap().contains("Title"));
            }
        }
        let token = CancelToken::new();
        token.cancel();
        assert!(convert(&source, "rst", Target::Markdown, token, 80).is_err());
    }

    #[test]
    fn unknown_json_is_not_a_document_tree() {
        let source = InputSource::memory(b"{}".to_vec(), "unknown.json");
        assert!(suggest(&source, &peek_detect::detect(&source).unwrap()).is_none());
        assert!(convert(&source, "json", Target::Text, CancelToken::new(), 80).is_err());
    }

    #[test]
    fn bibliography_has_visible_entries() {
        let source = InputSource::memory(
            b"@book{sample, title={A Visible Book}, author={Doe, Jane}, year={2026}}".to_vec(),
            "test.bib",
        );
        let result = convert(&source, "bibtex", Target::Text, CancelToken::new(), 80).unwrap();
        assert!(
            String::from_utf8(result.bytes)
                .unwrap()
                .contains("Visible Book")
        );
    }

    #[test]
    fn original_file_is_unchanged_and_external_includes_cannot_read_files() {
        use std::io::Write;
        let mut secret = tempfile::NamedTempFile::new().unwrap();
        secret.write_all(b"PRIVATE_INCLUDE_CONTENT_9037").unwrap();
        let mut input = tempfile::NamedTempFile::new().unwrap();
        let text = format!(
            "Heading\n=======\n\n.. include:: {}\n",
            secret.path().display()
        );
        input.write_all(text.as_bytes()).unwrap();
        let modified = input.as_file().metadata().unwrap().modified().unwrap();
        let source = InputSource::File(input.path().to_owned());
        if let Ok(result) = convert(&source, "rst", Target::Text, CancelToken::new(), 80) {
            assert!(
                !String::from_utf8(result.bytes)
                    .unwrap()
                    .contains("PRIVATE_INCLUDE_CONTENT_9037")
            );
        }
        assert_eq!(std::fs::read(input.path()).unwrap(), text.as_bytes());
        assert_eq!(
            input.as_file().metadata().unwrap().modified().unwrap(),
            modified
        );
    }

    #[test]
    fn oversized_input_is_rejected_before_parsing() {
        let source = InputSource::memory(vec![b'x'; MAX_BYTES as usize + 1], "large.md");
        assert!(convert(&source, "markdown", Target::Text, CancelToken::new(), 80).is_err());
    }

    #[test]
    fn terminal_aliases_width_and_links() {
        for alias in ["Terminal", "ansi", "sgr"] {
            assert_eq!(Target::parse(alias), Some(Target::Terminal));
        }
        let markdown = "# Heading\n\n[linked label](https://example.test/) with **bold** words and a paragraph that is long enough to wrap across several lines in narrow windows.\n\n| First | Second |\n|---|---|\n| Longer table contents | Another table cell |\n";
        let source = InputSource::memory(markdown.as_bytes().to_vec(), "test.md");
        let render = |width| {
            convert(
                &source,
                "markdown",
                Target::Terminal,
                CancelToken::new(),
                width,
            )
            .unwrap()
        };
        let narrow = render(32);
        let wide = render(80);
        assert_eq!(narrow.columns, Some(32));
        assert!(narrow.name.ends_with(".ansi"));
        let a = String::from_utf8(narrow.bytes).unwrap();
        let b = String::from_utf8(wide.bytes).unwrap();
        assert!(a.contains("\x1b]8;"));
        assert!(a.contains("https://example.test/"));
        assert!(a.lines().count() > b.lines().count());
        let widths = |s: &str| s.lines().map(peek_theme::display_width).max().unwrap();
        assert!(widths(&a) <= 32, "{a:?}");
        assert!(widths(&b) > widths(&a));
        for (from, text) in [
            (
                "html",
                "<p><a href='https://example.test/'>HTML link</a></p>",
            ),
            ("rst", "Title\n=====\n\nSome **bold** text.\n"),
        ] {
            let input = InputSource::memory(text.as_bytes().to_vec(), "input");
            let result = convert(&input, from, Target::Terminal, CancelToken::new(), 40).unwrap();
            assert!(!result.bytes.is_empty());
        }
    }
}
