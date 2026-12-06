//! Markdown → width-wrapped, ANSI-styled lines.
//!
//! Drives `pulldown-cmark`'s event stream, accumulates inline content
//! per block, then emits styled output through `wrap`. Each block type
//! (paragraph, heading, list, blockquote, code, table) lives in its own
//! handler so the dispatch stays flat.
//!
//! Inline styles ride along as SGR open/close pairs inside the
//! accumulated text; `wrap` re-applies the active style after each cut
//! so styled spans survive a line break.
//! Code spans retain literal whitespace separately from reflowable prose.
//!
//! Normalize Markdown input before parsing. Sanitize decoded event content
//! before styling; finished output retains the renderer's own SGR sequences.

mod table;
mod walker;
mod wrap;

use std::borrow::Cow;
use std::rc::Rc;

use anyhow::Result;
use peek_io::sanitize_terminal_controls;
use peek_theme::{PeekTheme, PeekThemeName, StyleMode, ThemeManager};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};

/// Render `text` as styled markdown wrapped to `width` columns.
///
/// `width` is the terminal column count from `RenderedTextMode`. The
/// shared cache key handles invalidation so we don't need to track
/// width changes here. `theme_manager` + `theme_name` feed fenced
/// code blocks through syntect using the active syntax theme.
///
/// The notebook renderer also uses this entry point. Both paths sanitize
/// decoded content before adding styles, rather than sanitizing styled output.
pub fn render(
    text: &str,
    width: usize,
    theme: &PeekTheme,
    style_mode: StyleMode,
    theme_manager: &Rc<ThemeManager>,
    theme_name: PeekThemeName,
) -> Result<Vec<String>> {
    let text = normalize_input(text);
    let (frontmatter, body) = split_frontmatter(&text);
    let parser = Parser::new_ext(body, gfm_options());
    let mut w = walker::Walker::new(width.max(20), theme, style_mode, theme_manager, theme_name);
    if let Some(fm) = frontmatter {
        // Frontmatter bypasses the parser, so sanitize it before the walker dims it.
        w.emit_frontmatter(&sanitize_terminal_controls(fm));
    }
    for ev in parser {
        w.event(sanitize_event(ev));
    }
    Ok(w.finish())
}

/// Normalize Markdown line endings and NUL before frontmatter detection and parsing.
/// Borrow the common LF-only input to avoid copying whole documents.
fn normalize_input(text: &str) -> Cow<'_, str> {
    if !text.contains(['\r', '\0']) {
        return Cow::Borrowed(text);
    }
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else if c == '\0' {
            normalized.push('\u{fffd}');
        } else {
            normalized.push(c);
        }
    }
    Cow::Owned(normalized)
}

/// Sanitize event content after entity decoding and before the walker adds SGR.
/// Keep clean parser strings borrowed or owned as supplied by the parser.
fn sanitize_event(mut event: Event<'_>) -> Event<'_> {
    let text = match &mut event {
        Event::Text(text)
        | Event::Code(text)
        | Event::Html(text)
        | Event::InlineHtml(text)
        | Event::InlineMath(text)
        | Event::DisplayMath(text)
        | Event::FootnoteReference(text)
        | Event::Start(Tag::FootnoteDefinition(text))
        | Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(text)))
        | Event::Start(Tag::Link { dest_url: text, .. })
        | Event::Start(Tag::Image { dest_url: text, .. }) => Some(text),
        // Other metadata (titles, identifiers, and heading attributes) is not displayed.
        _ => None,
    };
    if let Some(text) = text
        && let Cow::Owned(clean) = sanitize_terminal_controls(text)
    {
        *text = clean.into();
    }
    event
}

/// Recognise a YAML (`---`) or TOML (`+++`) frontmatter block at the
/// top of the file. Returns the block (without its fence lines) plus
/// the body text the parser should see. CommonMark would otherwise
/// render the opening `---` as a horizontal rule and the key/value
/// lines as a setext heading + paragraph — useless and noisy.
fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let fence = if trimmed.starts_with("---\n") || trimmed.starts_with("---\r\n") {
        "---"
    } else if trimmed.starts_with("+++\n") || trimmed.starts_with("+++\r\n") {
        "+++"
    } else {
        return (None, text);
    };
    let after_open = &trimmed[fence.len()..].trim_start_matches(['\r', '\n']);
    // Find the closing fence on its own line.
    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == fence {
            let block = &after_open[..offset];
            let rest_start = offset + line.len();
            let rest = &after_open[rest_start..];
            return (Some(block), rest);
        }
        offset += line.len();
    }
    // Unclosed fence — leave the text alone.
    (None, text)
}

/// CommonMark + GFM. Same flag set mdbook uses; gives tables /
/// strikethrough / task lists / footnotes without pulling extra crates.
fn gfm_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use peek_theme::{ActiveStyle, Attr, PeekThemeName, Sgr, ThemeManager, scan, strip_ansi};

    use super::*;

    fn render_plain(md: &str) -> Vec<String> {
        let tm = Rc::new(ThemeManager::new(
            PeekThemeName::default(),
            StyleMode::Plain,
        ));
        let theme = tm.peek_theme().clone();
        render(
            md,
            80,
            &theme,
            StyleMode::Plain,
            &tm,
            PeekThemeName::default(),
        )
        .unwrap()
    }

    #[test]
    fn paragraph_text_emitted() {
        let lines = render_plain("hello world\n");
        assert!(
            lines.iter().any(|l| l.contains("hello world")),
            "expected paragraph text in output, got {lines:?}"
        );
    }

    #[test]
    fn loose_lists_preserve_item_and_paragraph_spacing() {
        // Fixture sections 7, 18, and 28.
        assert_eq!(render_plain("- first\n- second\n"), ["• first", "• second"]);
        assert_eq!(
            render_plain("- first\n\n- second\n"),
            ["• first", "", "• second"]
        );
        assert_eq!(
            render_plain("3. first\n\n4. second\n"),
            ["3. first", "", "4. second"]
        );
        assert_eq!(
            render_plain("- first\n\n  another paragraph\n\n- second\n"),
            ["• first", "", "  another paragraph", "", "• second"]
        );
    }

    #[test]
    fn nested_lists_determine_spacing_independently() {
        let out = render_plain("- outer\n  - inner one\n\n  - inner two\n- next\n");
        assert_eq!(
            out,
            ["• outer", "  • inner one", "", "  • inner two", "• next"]
        );
        let out = render_plain("- outer\n\n  - inner one\n  - inner two\n\n- next\n");
        assert_eq!(
            out,
            [
                "• outer",
                "",
                "  • inner one",
                "  • inner two",
                "",
                "• next"
            ]
        );
    }

    #[test]
    fn loose_list_spacing_can_be_revealed_by_a_later_item() {
        let out = render_plain("- ```text\n  code\n  ```\n\n- later\n");
        let code = out.iter().position(|row| row.contains("code")).unwrap();
        let later = out.iter().position(|row| row.contains("later")).unwrap();
        assert!(later > code, "{out:?}");
        assert!(out[later - 1].trim().is_empty(), "{out:?}");
        assert!(!out[later - 2].trim().is_empty(), "{out:?}");
    }

    #[test]
    fn empty_list_items_keep_their_markers() {
        // New empty-item cases for fixture section 18.
        let cases = [
            ("-\n-\n- last\n", vec!["•", "•", "• last"]),
            ("3.\n4. next\n5.\n", vec!["3.", "4. next", "5."]),
            (
                "- outer\n  - child\n  -\n- last\n",
                vec!["• outer", "  • child", "  •", "• last"],
            ),
            ("> -\n> - next\n", vec!["▍ •", "▍ • next"]),
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for (input, expected) in &cases {
                let rows = render(
                    input,
                    80,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap();
                let text: Vec<_> = rows
                    .iter()
                    .map(|row| strip_ansi(row).trim_end().to_string())
                    .collect();
                assert_eq!(&text, expected, "{input:?}, {mode:?}");
            }
        }
    }

    #[test]
    fn empty_items_in_loose_lists_are_not_dropped() {
        let rows = render_plain("-\n\n- next\n\n-\n");
        let markers: Vec<_> = rows
            .iter()
            .filter(|row| row.contains('•'))
            .map(|row| row.trim_end())
            .collect();
        assert_eq!(markers, ["•", "• next", "•"]);
    }

    #[test]
    fn block_first_items_keep_markers_on_the_first_block_row() {
        // New block-first cases for fixture sections 18 and 28.
        let cases = [
            ("- ```text\n  hello\n  world\n  ```\n", "•", "hello"),
            ("- > quote\n", "•", "▍ quote"),
            ("- > ```text\n  > hello\n  > ```\n", "•", "hello"),
            ("- | head |\n  | --- |\n  | cell |\n", "•", "┌"),
            ("- # heading\n", "•", "heading"),
            ("3. ---\n", "3.", "─"),
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for width in [20, 80] {
                for (input, marker, content) in cases {
                    let rows = render(
                        input,
                        width,
                        tm.peek_theme(),
                        mode,
                        &tm,
                        PeekThemeName::default(),
                    )
                    .unwrap();
                    let text: Vec<_> = rows.iter().map(|row| strip_ansi(row)).collect();
                    let first = text.iter().find(|row| !row.trim().is_empty()).unwrap();
                    assert!(
                        first.starts_with(marker) && first.contains(content),
                        "{input:?}: {text:?}"
                    );
                    assert_eq!(text.join("\n").matches(marker).count(), 1, "{text:?}");
                    assert!(
                        rows.iter()
                            .all(|row| peek_theme::display_width(row) <= width),
                        "{rows:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn list_first_items_show_the_parent_marker_separately() {
        for (input, expected) in [
            ("- - child\n", vec!["•", "  • child"]),
            ("- - - last\n", vec!["•", "  •", "    • last"]),
            ("3. - child\n", vec!["3.", "   • child"]),
        ] {
            let rows = render_plain(input);
            let text: Vec<_> = rows.iter().map(|row| row.trim_end()).collect();
            assert_eq!(text, expected, "{input:?}");
        }
    }

    #[test]
    fn code_blocks_do_not_duplicate_or_drop_item_markers() {
        let rows = render_plain("- parent\n  - ```text\n    code\n    ```\n");
        assert_eq!(rows.join("\n").matches('•').count(), 2);
        assert!(
            rows.iter()
                .any(|row| row.starts_with("  • ") && row.contains("code")),
            "{rows:?}"
        );
        let rows = render_plain("- first\n\n  ```text\n  code\n  ```\n");
        assert_eq!(rows.join("\n").matches('•').count(), 1, "{rows:?}");
        let rows = render_plain("- ```\n  ```\n");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].trim_end(), "•");
    }

    #[test]
    fn ordered_tasks_keep_numbers_and_checkboxes() {
        // Fixture section 18, including empty tasks.
        assert_eq!(
            render_plain("3. [x] done\n4. [ ] next\n5. plain\n"),
            ["3. ✓ done", "4. ☐ next", "5. plain"]
        );
        let rows = render_plain("3. [ ] \n4. [x] \n");
        let text: Vec<_> = rows.iter().map(|row| row.trim_end()).collect();
        assert_eq!(text, ["3. ☐", "4. ✓"]);
    }

    #[test]
    fn nested_and_wrapped_tasks_align_after_the_complete_marker() {
        let input = "9. [x] alpha beta gamma delta epsilon\n\n   3. [ ] nested child\n10. [ ] zeta eta theta iota kappa lambda\n";
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            let rows = render(
                input,
                20,
                tm.peek_theme(),
                mode,
                &tm,
                PeekThemeName::default(),
            )
            .unwrap();
            let text: Vec<_> = rows.iter().map(|row| strip_ansi(row)).collect();
            let joined = text.join("\n");
            for marker in ["9. ✓", "3. ☐", "10. ☐"] {
                assert_eq!(joined.matches(marker).count(), 1, "{joined:?}");
            }
            assert!(
                text.iter().any(|row| row.starts_with("     3. ☐ nested")),
                "{text:?}"
            );
            let second = text
                .iter()
                .position(|row| row.starts_with("10. ☐"))
                .unwrap();
            assert!(
                text.iter()
                    .skip(second + 1)
                    .all(|row| row.starts_with("      ")),
                "{text:?}"
            );
            assert!(
                rows.iter().all(|row| peek_theme::display_width(row) <= 20),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn footnote_paragraphs_and_wrapped_lines_remain_in_the_definition() {
        // Fixture section 22, at narrow and wide reading widths.
        let input = "Body[^note].\n\n[^note]: first paragraph with enough words to wrap across rows\n\n    second paragraph with more words\n\noutside\n";
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for width in [20, 80] {
                let rows = render(
                    input,
                    width,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap();
                let text: Vec<_> = rows.iter().map(|row| strip_ansi(row)).collect();
                let first = text
                    .iter()
                    .position(|row| row.contains("[^note]:"))
                    .unwrap();
                let last = text.iter().position(|row| row == "outside").unwrap();
                assert!(
                    text[first + 1..last]
                        .iter()
                        .all(|row| row.trim().is_empty() || row.starts_with("    ")),
                    "{text:?}"
                );
                assert!(
                    text.iter().any(|row| row.starts_with("    second")),
                    "{text:?}"
                );
                assert_eq!(text.join("\n").matches("[^note]:").count(), 1);
                assert!(
                    rows.iter()
                        .all(|row| peek_theme::display_width(row) <= width),
                    "{rows:?}"
                );
            }
        }
    }

    #[test]
    fn footnote_nested_blocks_share_a_continuation_indent() {
        let input = "[^a]: intro\n\n    - child\n      - nested\n\n    > quote\n\n    ```text\n    code\n    ```\n\n    | head |\n    | --- |\n    | cell |\n\n    final paragraph\n\noutside\n";
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for width in [20, 80] {
                let rows = render(
                    input,
                    width,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap();
                let text: Vec<_> = rows.iter().map(|row| strip_ansi(row)).collect();
                for prefix in [
                    "    • child",
                    "      • nested",
                    "    ▍ quote",
                    "      code",
                    "    ┌",
                    "    final",
                ] {
                    assert!(
                        text.iter().any(|row| row.starts_with(prefix)),
                        "{prefix:?}: {text:?}"
                    );
                }
                assert_eq!(text.last().unwrap(), "outside");
                assert!(
                    rows.iter()
                        .all(|row| peek_theme::display_width(row) <= width),
                    "{rows:?}"
                );
            }
        }
    }

    #[test]
    fn block_first_footnotes_put_the_label_before_the_block() {
        let cases = [
            ("[^a]:\n    - child\n", "• child"),
            ("[^a]: > quote\n", "▍ quote"),
            ("[^a]:\n    ```text\n    code\n    ```\n", "code"),
            ("[^a]:\n        code\n", "code"),
            ("[^a]:\n    | head |\n    | --- |\n    | cell |\n", "┌"),
            ("[^a]:\n    ---\n", "─"),
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for (input, content) in cases {
                let rows = render(
                    input,
                    20,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap();
                let text: Vec<_> = rows.iter().map(|row| strip_ansi(row)).collect();
                assert_eq!(text[0].trim_end(), "[^a]:", "{text:?}");
                assert!(
                    text.iter()
                        .skip(1)
                        .all(|row| row.trim().is_empty() || row.starts_with("    ")),
                    "{text:?}"
                );
                assert!(
                    text.iter().skip(1).any(|row| row.contains(content)),
                    "{text:?}"
                );
                assert_eq!(text.join("\n").matches("[^a]:").count(), 1);
                assert!(
                    rows.iter().all(|row| peek_theme::display_width(row) <= 20),
                    "{rows:?}"
                );
            }
        }
    }

    #[test]
    fn quoted_and_following_footnotes_keep_separate_scopes() {
        let input = "> Body[^a].\n>\n> [^a]: first\n>\n>     second\n\noutside\n\n[^b]: another\n";
        let text = render_plain(input);
        assert!(
            text.iter().any(|row| row.starts_with("▍ [^a]: first")),
            "{text:?}"
        );
        assert!(
            text.iter().any(|row| row.starts_with("▍     second")),
            "{text:?}"
        );
        assert!(text.iter().any(|row| row == "outside"), "{text:?}");
        assert!(text.iter().any(|row| row == "[^b]: another"), "{text:?}");
    }

    #[test]
    fn empty_footnote_definitions_keep_their_label() {
        let text = render_plain("[^empty]:\n\noutside\n");
        assert_eq!(text[0].trim_end(), "[^empty]:", "{text:?}");
        assert_eq!(text.last().unwrap(), "outside");
    }

    #[test]
    fn hard_breaks_start_new_rows_and_soft_breaks_reflow() {
        // Fixture sections 6 and 15; CommonMark 0.31.2 hard/soft line breaks.
        for separator in ["  \n", "\\\n"] {
            for (input, expected) in [
                (format!("first{separator}second\n"), vec!["first", "second"]),
                (
                    format!("*first{separator}second*\n"),
                    vec!["first", "second"],
                ),
                (
                    format!("[first{separator}second](url)\n"),
                    vec!["first", "second (url)"],
                ),
                (
                    format!("- first{separator}  second\n"),
                    vec!["• first", "  second"],
                ),
                (
                    format!("> first{separator}> second\n"),
                    vec!["▍ first", "▍ second"],
                ),
            ] {
                assert_eq!(render_plain(&input), expected, "{input:?}");
            }
        }
        assert_eq!(render_plain("first\nsecond\n"), vec!["first second"]);
        assert_eq!(render_plain("first&#10;second\n"), vec!["first second"]);
    }

    #[test]
    fn hard_breaks_preserve_inline_styles_on_both_rows() {
        for separator in ["  \n", "\\\n"] {
            for (input, attr) in [
                (format!("*first{separator}second*\n"), Attr::Italic),
                (format!("**first{separator}second**\n"), Attr::Bold),
                (format!("[first{separator}second](url)\n"), Attr::Underline),
            ] {
                let out = render_styled(&input);
                let rows: Vec<_> = out.lines().collect();
                assert_eq!(rows.len(), 2, "{out:?}");
                for (row, word) in rows.iter().zip(["first", "second"]) {
                    let mut style = String::new();
                    style_at(row, word).write(&mut style);
                    assert!(style.contains(attr.open()), "{out:?}");
                }
            }
        }
    }

    #[test]
    fn inline_code_preserves_parser_normalized_whitespace() {
        // Fixture sections 5, 11, 14, and 28; CommonMark 0.31.2 code spans.
        let cases = [
            ("`a  b`", "a  b"),
            ("`   `", "   "),
            ("` a  b `", "a  b"),
            ("`  a  `", " a "),
            ("`a\nb`", "a b"),
            ("`a\tb`", "a   b"),
            ("`*a* [b] &amp;`", "*a* [b] &amp;"),
            ("before `a  b` after", "before a  b after"),
            ("before `   ` after", "before     after"),
            ("pre`a  b`post", "prea  bpost"),
            ("` a ` ` b `", "a b"),
            ("ordinary  prose", "ordinary prose"),
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for (input, expected) in cases {
                let out = render(
                    input,
                    80,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap()
                .join("\n");
                assert_eq!(strip_ansi(&out), expected, "{input:?}, {mode:?}");
            }
        }
    }

    #[test]
    fn inline_code_whitespace_survives_headers_tables_and_wrapping() {
        // Fixture sections 13, 14, 20, and 28.
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for width in [20, 80] {
                let render_case = |md: &str| {
                    render(
                        md,
                        width,
                        tm.peek_theme(),
                        mode,
                        &tm,
                        PeekThemeName::default(),
                    )
                    .unwrap()
                };
                assert_eq!(strip_ansi(&render_case("# `a  b`\n")[0]), "a  b");
                let table = render_case("| code |\n| --- |\n| `a  b` |\n").join("\n");
                assert!(strip_ansi(&table).contains("a  b"), "{table:?}");
                for code in [
                    "alpha  beta    gamma delta epsilon  zeta".to_string(),
                    " ".repeat(65),
                    "你好  café e\u{301}  κόσμε words repeated  tail".to_string(),
                ] {
                    let rows = render_case(&format!("`{code}`\n"));
                    let text: String = rows.iter().map(|row| strip_ansi(row)).collect();
                    assert_eq!(text, code, "{rows:?}");
                    assert!(
                        rows.iter()
                            .all(|row| peek_theme::display_width(row) <= width),
                        "{rows:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn nested_same_attributes_remain_active_until_the_outer_close() {
        // Fixture sections 14 and 28; CommonMark nested emphasis and strong emphasis.
        for (input, attr) in [
            ("*outer *inner* tail* outside\n", Attr::Italic),
            ("**outer **inner** tail** outside\n", Attr::Bold),
        ] {
            let out = render_styled(input);
            assert_eq!(strip_ansi(&out), "outer inner tail outside");
            for word in ["outer", "inner", "tail"] {
                let mut style = String::new();
                style_at(&out, word).write(&mut style);
                assert!(style.contains(attr.open()), "{word}: {out:?}");
            }
            let mut outside = String::new();
            style_at(&out, "outside").write(&mut outside);
            assert!(!outside.contains(attr.open()), "{out:?}");
        }
    }

    #[test]
    fn closing_a_different_attribute_preserves_the_outer_one() {
        let out = render_styled("*outer **inner** tail* outside\n");
        assert_eq!(strip_ansi(&out), "outer inner tail outside");
        let mut inner = String::new();
        style_at(&out, "inner").write(&mut inner);
        assert!(
            inner.contains(Attr::Italic.open()) && inner.contains(Attr::Bold.open()),
            "{out:?}"
        );
        let mut tail = String::new();
        style_at(&out, "tail").write(&mut tail);
        assert!(tail.contains(Attr::Italic.open()), "{out:?}");
        assert!(!tail.contains(Attr::Bold.open()), "{out:?}");
        assert!(style_at(&out, "outside").is_empty(), "{out:?}");
    }

    #[test]
    fn temporary_inline_paint_restores_enclosing_attributes() {
        // Fixture sections 5, 14, 16, 17, and 28.
        let mode = StyleMode::TrueColor;
        let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
        for (fence, attrs) in [
            ("*", vec![Attr::Italic]),
            ("**", vec![Attr::Bold]),
            ("***", vec![Attr::Italic, Attr::Bold]),
        ] {
            for span in ["[label](url)", "![alt](pic.png)", "`code`", "[^a]"] {
                let input =
                    format!("{fence}before {span} afterspan{fence} outside\n\n[^a]: note\n");
                let out = render(
                    &input,
                    80,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap()
                .join("\n");
                let mut after = String::new();
                style_at(&out, "afterspan").write(&mut after);
                let mut outside = String::new();
                style_at(&out, "outside").write(&mut outside);
                for attr in &attrs {
                    assert!(after.contains(attr.open()), "{input:?}: {out:?}");
                    assert!(!outside.contains(attr.open()), "{input:?}: {out:?}");
                }
            }
        }
        let out = render_styled("**[![alt](pic.png)](url) afterspan** outside\n");
        let mut alt = String::new();
        style_at(&out, "alt").write(&mut alt);
        assert!(
            alt.contains(Attr::Bold.open()) && alt.contains(Attr::Underline.open()),
            "{out:?}"
        );
        let mut after = String::new();
        style_at(&out, "afterspan").write(&mut after);
        assert!(
            after.contains(Attr::Bold.open()) && !after.contains(Attr::Underline.open()),
            "{out:?}"
        );
    }

    #[test]
    fn temporary_inline_paint_restores_heading_colors() {
        let mode = StyleMode::TrueColor;
        let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
        for span in ["[label](url)", "![alt](pic.png)", "`code`"] {
            let input = format!("# before {span} afterspan\n\noutside\n");
            let out = render(
                &input,
                80,
                tm.peek_theme(),
                mode,
                &tm,
                PeekThemeName::default(),
            )
            .unwrap()
            .join("\n");
            assert_eq!(
                style_at(&out, "afterspan").fg(),
                mode.fg_seq(tm.peek_theme().heading),
                "{out:?}"
            );
            assert!(style_at(&out, "outside").is_empty(), "{out:?}");
            if span == "`code`" {
                let code = style_at(&out, "code");
                assert_eq!(
                    code.fg(),
                    mode.fg_seq(tm.peek_theme().foreground),
                    "{out:?}"
                );
                assert_eq!(code.bg(), mode.bg_seq(tm.peek_theme().surface), "{out:?}");
                assert!(style_at(&out, "afterspan").bg().is_empty(), "{out:?}");
            }
        }
    }

    #[test]
    fn container_prefixes_survive_forced_and_automatic_breaks() {
        // Fixture sections 6, 7, 8, 15, 18, 19, and 28.
        let cases = [
            (
                "> 9. **alpha beta gamma delta epsilon  \n>    zeta eta theta iota kappa**\n",
                "9.",
                "▍    ",
                1,
            ),
            (
                "> - outer\n>   - **alpha beta gamma delta epsilon  \n>     zeta eta theta iota kappa**\n",
                "•",
                "▍     ",
                2,
            ),
            (
                "- outer\n  > *alpha beta gamma delta epsilon  \n  > zeta eta theta iota kappa*\n",
                "•",
                "  ▍ ",
                1,
            ),
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for width in [20, 37, 80] {
                for (input, marker, continuation, count) in cases {
                    let rows = render(
                        input,
                        width,
                        tm.peek_theme(),
                        mode,
                        &tm,
                        PeekThemeName::default(),
                    )
                    .unwrap();
                    let text: Vec<_> = rows.iter().map(|row| strip_ansi(row)).collect();
                    let joined = text.join("\n");
                    assert_eq!(joined.matches(marker).count(), count, "{joined:?}");
                    assert!(
                        rows.iter()
                            .all(|row| peek_theme::display_width(row) <= width),
                        "{rows:?}"
                    );
                    let zeta = text.iter().find(|row| row.contains("zeta")).unwrap();
                    assert!(zeta.starts_with(continuation), "{joined:?}");
                    for word in [
                        "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
                        "iota", "kappa",
                    ] {
                        assert_eq!(
                            joined
                                .split_whitespace()
                                .filter(|part| *part == word)
                                .count(),
                            1,
                            "{joined:?}"
                        );
                    }
                    if mode == StyleMode::Plain {
                        assert!(!rows.join("\n").contains('\x1b'));
                    }
                }
            }
        }
    }

    #[test]
    fn continuation_rows_keep_inline_styles_without_styling_gutters() {
        let input = "> - **before [link](url) `code  span` alpha beta gamma  \n>   afterspan delta epsilon**\n";
        for mode in [
            StyleMode::TrueColor,
            StyleMode::Ansi256,
            StyleMode::Ansi16,
            StyleMode::Grayscale,
        ] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for width in [20, 80] {
                let rows = render(
                    input,
                    width,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap();
                let out = rows.join("\n");
                assert_eq!(strip_ansi(&out).matches('•').count(), 1, "{out:?}");
                assert!(
                    rows.iter()
                        .skip(1)
                        .all(|row| strip_ansi(row).starts_with("▍   ")),
                    "{out:?}"
                );
                assert!(
                    rows.iter()
                        .all(|row| peek_theme::display_width(row) <= width),
                    "{out:?}"
                );
                assert!(strip_ansi(&out).contains("code  span"), "{out:?}");
                let mut after = String::new();
                style_at(&out, "afterspan").write(&mut after);
                assert!(after.contains(Attr::Bold.open()), "{out:?}");
                let mut active = ActiveStyle::default();
                for token in scan(&out) {
                    match token {
                        Sgr::Esc(escape) => active.observe(escape),
                        Sgr::Text(text) if text.contains('▍') => {
                            let mut style = String::new();
                            active.write(&mut style);
                            assert!(!style.contains(Attr::Bold.open()), "{out:?}");
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    #[test]
    fn first_line_prefix_is_included_in_the_width_budget() {
        let input =
            "Paragraph[^long-label].\n\n[^long-label]: alpha beta gamma delta epsilon zeta\n";
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            let rows = render(
                input,
                20,
                tm.peek_theme(),
                mode,
                &tm,
                PeekThemeName::default(),
            )
            .unwrap();
            assert!(
                rows.iter().all(|row| peek_theme::display_width(row) <= 20),
                "{rows:?}"
            );
            let text: Vec<_> = rows.iter().map(|row| strip_ansi(row)).collect();
            let definition = text
                .iter()
                .find(|row| row.contains("[^long-label]:"))
                .unwrap();
            assert!(definition.ends_with("alpha"), "{text:?}");
            assert_eq!(text.join("\n").matches("[^long-label]:").count(), 1);
        }
    }

    #[test]
    fn line_endings_render_equivalently() {
        // Fixture sections 6, 7, 15, and 21, plus both frontmatter formats.
        let cases = [
            "first  \nsecond\nthird\\\nfourth\n",
            "- first\n- second\n\n1. numbered\n2. next\n",
            "before\n\n---\n\nafter\n",
            "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n",
            "---\ntitle: example\n---\n# Heading\n\nbody\n",
            "+++\ntitle = \"example\"\n+++\n# Heading\n\nbody\n",
            "\u{feff}---\ntitle: example\n---\nbody\n",
            "---\nunclosed frontmatter\n",
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            let render_case = |md: &str| {
                render(md, 80, tm.peek_theme(), mode, &tm, PeekThemeName::default()).unwrap()
            };
            for lf in cases {
                let expected = render_case(lf);
                for ending in ["\r\n", "\r"] {
                    let alternate = lf.replace('\n', ending);
                    assert_eq!(render_case(&alternate), expected, "{alternate:?}");
                }
            }
        }
        assert_eq!(normalize_input("a\r\nb\rc\n"), "a\nb\nc\n");
        assert!(matches!(normalize_input("plain\ntext"), Cow::Borrowed(_)));
    }

    #[test]
    fn nul_is_replaced_before_parsing() {
        // CommonMark 0.31.2 preprocessing; fixture section 26 uses readable input.
        let cases = [
            "before\0after\n",
            "# before\0after\n",
            "`before\0after`\n",
            "```text\nbefore\0after\n```\n",
            "[before\0after](https://example.com/a\0b)\n",
            "![before\0after](a\0b.png)\n",
            "---\ntitle: before\0after\n---\nbody\n",
            "+++\ntitle = \"before\0after\"\n+++\nbody\n",
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            let render_case = |md: &str| {
                render(md, 80, tm.peek_theme(), mode, &tm, PeekThemeName::default()).unwrap()
            };
            for input in cases {
                let expected = input.replace('\0', "\u{fffd}");
                let actual = render_case(input);
                assert_eq!(actual, render_case(&expected), "{input:?}");
                let text = actual.join("\n");
                assert!(text.contains("before\u{fffd}after"), "{text:?}");
                assert!(!text.contains(['\0', '\u{2400}']), "{text:?}");
            }
        }
        assert_eq!(normalize_input("a\0\r\nb\0\rc"), "a\u{fffd}\nb\u{fffd}\nc");
    }

    #[test]
    fn entity_decoded_controls_are_sanitized_before_rendering() {
        // Fixture sections 14, 16, 17, and 26, with table and reference-link paths.
        let payload = "left&#27;&#91;31mright&#x202e;end";
        let cases = [
            format!("{payload}\n"),
            format!("# {payload}\n"),
            format!("**{payload}**\n"),
            format!("[{payload}](https://example.com)\n"),
            format!("[label](https://example.com/{payload})\n"),
            format!("![{payload}](image.png)\n"),
            format!("![alt]({payload}.png)\n"),
            format!("| text |\n| --- |\n| {payload} |\n"),
            format!("before <span>{payload}</span> after\n"),
            format!("[label][ref]\n\n[ref]: https://example.com/{payload}\n"),
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            let render_case = |md: &str| {
                render(
                    md,
                    200,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap()
            };
            for input in &cases {
                let expected = input
                    .replace("&#27;", "\u{241b}")
                    .replace("&#x202e;", "\u{fffd}");
                let actual = render_case(input);
                assert_eq!(actual, render_case(&expected), "{input:?}");
                let out = actual.join("\n");
                assert!(!out.contains(['\u{202e}', '\u{2066}']), "{out:?}");
                assert!(!out.contains("\x1b[31m"), "{out:?}");
                assert!(strip_ansi(&out).contains("left␛[31mright�end"), "{out:?}");
            }
        }
    }

    #[test]
    fn decoded_entities_cannot_emit_terminal_commands() {
        let input = "&#27;]52;c;payload&#7; &#27;[2J &#x202a; &#x2066; &#x2069;\n";
        let out = render_plain(input).join("\n");
        assert!(out.contains("␛]52;c;payload␇"), "{out:?}");
        assert!(out.contains("␛[2J"), "{out:?}");
        assert!(
            !out.chars()
                .any(|c| peek_io::sanitize::control_replacement(c).is_some()),
            "{out:?}"
        );
    }

    #[test]
    fn ordinary_entities_and_unicode_remain_readable() {
        let out = render_plain("&amp; &copy; &#x1f642; café 日本語\n").join("\n");
        assert_eq!(out, "& © 🙂 café 日本語");
        let code = render_plain("`&amp; &#27;`\n").join("\n");
        assert_eq!(code, "&amp; &#27;");
    }

    #[test]
    fn html_events_are_sanitized_without_changing_their_structure() {
        // HTML rendering remains deferred; guard the event boundary used by future handlers.
        for event in [
            Event::Html("<p>\x1b[31mtext\u{202e}</p>\n".into()),
            Event::InlineHtml("<span title=\"\x1b[31m\u{202e}\">".into()),
        ] {
            match sanitize_event(event) {
                Event::Html(text) | Event::InlineHtml(text) => {
                    assert!(!text.contains(['\x1b', '\u{202e}']));
                    assert!(text.contains("␛[31m�") || text.contains("␛[31mtext�"));
                    assert!(text.starts_with('<'));
                }
                other => panic!("expected an HTML event, got {other:?}"),
            }
        }
    }

    #[test]
    fn raw_controls_in_parser_events_are_sanitized() {
        let payload = "left\x1b]0;title\x07\u{202e}end";
        let cases = [
            format!("{payload}\n"),
            format!("`{payload}`\n"),
            format!("```text\n{payload}\n```\n"),
            "body[^left\u{202e}end]\n\n[^left\u{202e}end]: definition\n".to_string(),
        ];
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for input in &cases {
                let out = render(
                    input,
                    80,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap()
                .join("\n");
                let text = strip_ansi(&out);
                assert!(
                    !text
                        .chars()
                        .any(|c| peek_io::sanitize::control_replacement(c).is_some()),
                    "{out:?}"
                );
                assert!(!out.contains("\x1b]"), "{out:?}");
                assert!(
                    text.contains("left␛]0;title␇�end") || text.contains("[^left�end]"),
                    "{out:?}"
                );
                if mode == StyleMode::Plain {
                    assert!(!out.contains('\x1b'), "{out:?}");
                }
            }
        }
    }

    fn style_at(out: &str, word: &str) -> ActiveStyle {
        let mut active = ActiveStyle::default();
        for token in scan(out) {
            match token {
                Sgr::Esc(escape) => active.observe(escape),
                Sgr::Text(text) if text.contains(word) => return active,
                _ => {}
            }
        }
        panic!("expected {word:?} in {out:?}");
    }

    #[test]
    fn frontmatter_controls_are_sanitized_before_dimming() {
        for mode in [StyleMode::Plain, StyleMode::TrueColor] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for fence in ["---", "+++"] {
                let input = format!(
                    "{fence}\ntitle: left\x1b[0m\u{202e}end\nentity: &#27;\n{fence}\nbody\n"
                );
                let out = render(
                    &input,
                    80,
                    tm.peek_theme(),
                    mode,
                    &tm,
                    PeekThemeName::default(),
                )
                .unwrap()
                .join("\n");
                let text = strip_ansi(&out);
                assert!(text.contains("title: left␛[0m�end"), "{out:?}");
                assert!(
                    text.contains("entity: &#27;"),
                    "frontmatter is verbatim: {out:?}"
                );
                assert!(!text.contains(['\x1b', '\u{202e}']), "{out:?}");
                if mode == StyleMode::TrueColor {
                    let mut style = String::new();
                    style_at(&out, "end").write(&mut style);
                    assert!(style.contains(mode.attr_open(Attr::Dim)), "{out:?}");
                } else {
                    assert!(!out.contains('\x1b'), "{out:?}");
                }
            }
        }
    }

    #[test]
    fn generated_styles_survive_input_sanitization() {
        // Fixture sections 5, 14, 16, 20, and 28, at narrow and wide widths.
        for mode in [
            StyleMode::TrueColor,
            StyleMode::Ansi256,
            StyleMode::Ansi16,
            StyleMode::Grayscale,
        ] {
            let tm = Rc::new(ThemeManager::new(PeekThemeName::default(), mode));
            for width in [20, 80] {
                let render_case = |md: &str| {
                    render(
                        md,
                        width,
                        tm.peek_theme(),
                        mode,
                        &tm,
                        PeekThemeName::default(),
                    )
                    .unwrap()
                    .join("\n")
                };
                for (input, attr) in [
                    ("**bold &#27;&#91;0m stays**\n", Attr::Bold),
                    ("*italic &#27;&#91;0m stays*\n", Attr::Italic),
                    ("[linked &#27;&#91;0m stays](url)\n", Attr::Underline),
                    (
                        "| text |\n| --- |\n| **bold &#27;&#91;0m stays** |\n",
                        Attr::Bold,
                    ),
                ] {
                    let out = render_case(input);
                    let mut style = String::new();
                    style_at(&out, "stays").write(&mut style);
                    assert!(
                        style.contains(mode.attr_open(attr)),
                        "{mode:?}, width {width}: {out:?}"
                    );
                    assert!(strip_ansi(&out).contains("␛[0m"), "{out:?}");
                }
                for (input, word) in [
                    ("# Heading\n", "Heading"),
                    ("`code`\n", "code"),
                    ("```rust\nfn main() {}\n```\n", "fn"),
                ] {
                    let out = render_case(input);
                    assert!(!style_at(&out, word).fg().is_empty(), "{mode:?}: {out:?}");
                    if word == "code" {
                        assert!(!style_at(&out, word).bg().is_empty(), "{out:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn blank_line_separates_paragraphs() {
        let lines = render_plain("first\n\nsecond\n");
        let first = lines.iter().position(|l| l.contains("first")).unwrap();
        let second = lines.iter().position(|l| l.contains("second")).unwrap();
        assert!(second > first + 1, "expected blank line between paragraphs");
    }

    #[test]
    fn bullet_list_emits_marker_per_item() {
        let lines = render_plain("- one\n- two\n- three\n");
        let items: Vec<&String> = lines.iter().filter(|l| l.contains("•")).collect();
        assert_eq!(items.len(), 3, "expected three bullet rows, got {lines:?}");
    }

    #[test]
    fn ordered_list_numbers_from_start() {
        let lines = render_plain("3. third\n4. fourth\n");
        assert!(lines.iter().any(|l| l.contains("3. third")));
        assert!(lines.iter().any(|l| l.contains("4. fourth")));
    }

    #[test]
    fn blockquote_renders_with_rail() {
        let lines = render_plain("> quoted\n");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("▍") && l.contains("quoted")),
            "expected rail + content, got {lines:?}"
        );
    }

    #[test]
    fn horizontal_rule_emits_dashes() {
        let lines = render_plain("text\n\n---\n\nmore\n");
        assert!(
            lines.iter().any(|l| l.contains("─")),
            "expected horizontal rule glyph, got {lines:?}"
        );
    }

    #[test]
    fn nested_list_indents_under_parent() {
        let lines = render_plain("- outer\n  - inner\n");
        let inner = lines.iter().find(|l| l.contains("inner")).unwrap();
        assert!(
            inner.starts_with("  "),
            "expected nested item indent, got {inner:?}"
        );
    }

    fn render_styled(md: &str) -> String {
        let tm = Rc::new(ThemeManager::new(
            PeekThemeName::default(),
            StyleMode::TrueColor,
        ));
        let theme = tm.peek_theme().clone();
        render(
            md,
            200,
            &theme,
            StyleMode::TrueColor,
            &tm,
            PeekThemeName::default(),
        )
        .unwrap()
        .join("\n")
    }

    #[test]
    fn link_url_appended_in_dim() {
        let out = render_styled("[label](https://example.com)\n");
        assert!(out.contains("label"));
        assert!(
            out.contains("(https://example.com)"),
            "expected URL suffix, got {out:?}"
        );
    }

    #[test]
    fn autolink_collapses_to_underlined_url_only() {
        let out = render_styled("<https://example.com>\n");
        // Underline open should appear; suffix should NOT duplicate the URL.
        let count = out.matches("https://example.com").count();
        assert_eq!(
            count, 1,
            "expected URL exactly once for autolink, got {out:?}"
        );
    }

    #[test]
    fn image_marked_with_alt_and_url() {
        let out = render_styled("![alt text](pic.png)\n");
        assert!(out.contains("[image:"));
        assert!(out.contains("alt text"));
        assert!(out.contains("(pic.png)"));
    }

    #[test]
    fn task_list_marker_replaces_bullet() {
        let lines = render_plain("- [x] done\n- [ ] todo\n- plain\n");
        let joined = lines.join("\n");
        assert!(
            joined.contains("✓ done"),
            "expected check + text in {joined:?}"
        );
        assert!(
            joined.contains("☐ todo"),
            "expected box + text in {joined:?}"
        );
        assert!(
            joined.contains("• plain"),
            "expected bullet for non-task in {joined:?}"
        );
    }

    #[test]
    fn inline_code_in_emphasis_keeps_outer_attr() {
        // A code span nested inside bold must not emit a universal reset
        // (`[0m`), which would clear the surrounding Bold state and leave
        // the trailing text unstyled.
        let out = render_styled("**bold `code` tail**\n");
        let bold_open = out.find("\x1b[1m").expect("expected bold open");
        let bold_close = out.find("\x1b[22m").expect("expected bold close");
        assert!(bold_close > bold_open, "bold close should follow open");
        let run = &out[bold_open..bold_close];
        assert!(
            !run.contains("\x1b[0m"),
            "inline code must not blow away outer bold via [0m, got {run:?}"
        );
        assert!(run.contains("tail"), "trailing text inside the bold run");
    }

    #[test]
    fn frontmatter_yaml_stripped_and_dimmed() {
        let out = render_styled("---\ntitle: x\n---\n# Heading\n\nbody\n");
        // YAML key should appear (dimmed) and `# Heading` should not
        // appear as plain text — it should be styled as a heading.
        assert!(out.contains("title: x"));
        // The `---` should NOT render as a horizontal rule, because we
        // stripped it before parsing.
        let stripped = strip_ansi(&out);
        assert!(
            !stripped.contains("──────────────"),
            "expected no HR row, got {stripped:?}"
        );
    }

    #[test]
    fn frontmatter_toml_stripped() {
        let lines = render_plain("+++\ntitle = \"x\"\n+++\n# Heading\n");
        let joined = lines.join("\n");
        assert!(joined.contains("title = \"x\""));
        assert!(joined.contains("Heading"));
    }

    #[test]
    fn footnote_reference_and_definition_render() {
        let lines = render_plain("Body[^a].\n\n[^a]: definition text\n");
        let joined = lines.join("\n");
        assert!(joined.contains("[^a]"), "expected ref marker in {joined:?}");
        assert!(
            joined.contains("[^a]:") && joined.contains("definition text"),
            "expected def header + body in {joined:?}"
        );
    }

    #[test]
    fn table_renders_box_drawing_with_header_separator() {
        let out = render_styled("| a | b |\n|---|---|\n| 1 | 2 |\n");
        // Top + head-sep + bottom borders use these corner glyphs.
        assert!(out.contains("┌"), "expected top border in {out:?}");
        assert!(out.contains("├"), "expected head separator in {out:?}");
        assert!(out.contains("└"), "expected bottom border in {out:?}");
        assert!(out.contains("│"), "expected vertical bars in {out:?}");
    }

    #[test]
    fn fenced_code_block_with_lang_emits_syntect_colors() {
        let out = render_styled("```rust\nfn main() {}\n```\n");
        // syntect emits truecolor escapes — a 38;2 fg sequence implies
        // the highlighter ran rather than the plain dim fallback.
        assert!(out.contains("38;2"), "expected syntect colors in {out:?}");
    }

    #[test]
    fn fenced_code_block_no_lang_paints_foreground_on_surface() {
        let out = render_styled("```\nbare text\n```\n");
        // No syntect highlighter, so the body is painted at full
        // foreground (38;2 truecolor) on the surface-tint fill — readable
        // light text, not the old dim ([2m) treatment.
        assert!(out.contains("38;2"), "expected foreground paint in {out:?}");
        assert!(!out.contains("\x1b[2m"), "should not be dim in {out:?}");
    }

    #[test]
    fn inline_code_in_blockquote_restores_surface_bg() {
        // Inline code closes with a bare bg reset (`[49m`). Inside a
        // blockquote the surface-fill post-pass must re-arm the surface bg
        // right after it, or the card drops to the terminal default for the
        // rest of the line. Assert every `[49m` is immediately followed by a
        // bg-open (`[48;2;`) so the fill never goes bare mid-line.
        let out = render_styled("> Lead `code` trail\n");
        for (i, _) in out.match_indices("\x1b[49m") {
            let after = &out[i + "\x1b[49m".len()..];
            assert!(
                after.starts_with("\x1b[48;2;"),
                "bg reset not re-armed with surface fill in {out:?}"
            );
        }
        // Sanity: the line really did contain a code span bg reset.
        assert!(out.contains("\x1b[49m"), "expected a bg reset in {out:?}");
    }

    #[test]
    fn emphasis_and_strong_emit_sgr() {
        let out = render_styled("Plain *em* **st** done.\n");
        // Italic = SGR 3; Bold = SGR 1.
        assert!(out.contains("\x1b[3m"), "expected italic open in {out:?}");
        assert!(out.contains("\x1b[1m"), "expected bold open in {out:?}");
    }
}
