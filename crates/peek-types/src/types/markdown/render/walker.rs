//! Event walker. Tracks open lists, blockquotes, and footnote definitions
//! plus the current leaf block (paragraph, heading) and emits each
//! block through the wrap helper with the right prefix chain.
//!
//! The split is: containers add prefixes (list marker / indent,
//! blockquote rail) to every line a leaf inside them emits; the leaf
//! produces the body text. A list item's first emitted line consumes
//! the bullet / number; continuation lines fall back to whitespace of
//! matching width so wrapped text and nested blocks line up.

use std::rc::Rc;

use peek_theme::{Attr, PeekTheme, PeekThemeName, StyleMode, ThemeManager, display_width};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, LinkType, Tag, TagEnd};

use super::table;
use super::wrap::{InlineText, wrap_with_prefixes};
use crate::viewer::highlight_lines;
use crate::viewer::ui::expand_tabs;

const FOOTNOTE_INDENT: &str = "    ";

pub(super) struct Walker<'a> {
    out: Vec<String>,
    pending: InlineText,
    width: usize,
    theme: &'a PeekTheme,
    style_mode: StyleMode,
    theme_manager: &'a Rc<ThemeManager>,
    theme_name: PeekThemeName,
    leaf: Option<Leaf>,
    /// Inline-span stack: each entry is the URL destination of an open
    /// link or image. End(Link/Image) pops the entry and appends a
    /// ` (url)` suffix in muted style when the URL is informative.
    inline_targets: Vec<InlineTarget>,
    /// Nesting depth of each active attribute. A terminal's SGR state is
    /// flat, so only the outermost close may disable an attribute.
    inline_attrs: Vec<(Attr, usize)>,
    /// `true` when the current leaf was opened implicitly (a tight
    /// list item's bare Text triggered it), `false` for an explicit
    /// Paragraph / Heading event. Used to decide whether a nested
    /// container should get a blank separator after the parent flush —
    /// tight items flow into their child list with no gap; loose items
    /// (real Paragraph wrappers) keep the gap.
    leaf_implicit: bool,
    containers: Vec<Container>,
    /// Skip the next block's automatic separator when a container has
    /// already handled spacing. Lists keep candidate separators until
    /// their paragraph events reveal whether they are loose or tight.
    suppress_next_blank: bool,
    /// Some while a Table is open. Cells route inline events into the
    /// builder's current_cell buffer; End(Table) renders the result.
    table: Option<TableBuilder>,
    /// Nesting depth of open `Blockquote` containers. The container
    /// stack already tracks this; we mirror it here so the
    /// outermost-close finalizer can paint the highlight without
    /// re-scanning the stack.
    bq_depth: usize,
    /// Index into `out` at which the outermost open blockquote
    /// started. Valid only while `bq_depth > 0`.
    bq_outer_start: usize,
}

/// Accumulator for a table's parsed structure: rows of styled cell
/// strings. Cells preserve inline SGR (bold, italic, links, etc.) so
/// the rendered table cells match the surrounding prose styling.
struct TableBuilder {
    alignments: Vec<Alignment>,
    head: Vec<Vec<String>>,
    body: Vec<Vec<String>>,
    current_row: Vec<String>,
    in_head: bool,
    in_cell: bool,
}

/// Currently-open leaf block. Only one leaf is open at a time.
enum Leaf {
    Paragraph,
    Heading(HeadingLevel),
    /// Fenced or indented code block. `lang` is the declared info
    /// string token (empty for indented blocks); body buffers the raw
    /// source verbatim — no inline events fire inside a code block.
    CodeBlock {
        lang: String,
    },
}

/// Active link / image — the URL string is held so we can append it
/// after the inline text closes. Autolinks (`<http://x>`) and
/// reference-style links share the same shape.
enum InlineTarget {
    Link { url: String },
    Image { url: String },
}

/// An open block container. Stacked so
/// nesting is just push/pop and the prefix chain is the concatenation.
enum Container {
    /// Active list. Owns numbering and spacing without adding a prefix.
    List {
        ordered: Option<u64>,
        loose: bool,
        has_item: bool,
        /// Candidate separator rows remain until the parser reveals
        /// whether this list wraps its direct paragraphs explicitly.
        separators: Vec<usize>,
    },
    /// List item. `marker` is the first-line bullet / number, padded
    /// to its display width on continuation rows.
    Item {
        marker: String,
        marker_consumed: bool,
    },
    Blockquote,
    /// Keep every block in a definition indented after its first label.
    Footnote {
        marker: String,
        marker_consumed: bool,
    },
}

impl<'a> Walker<'a> {
    pub(super) fn new(
        width: usize,
        theme: &'a PeekTheme,
        style_mode: StyleMode,
        theme_manager: &'a Rc<ThemeManager>,
        theme_name: PeekThemeName,
    ) -> Self {
        Self {
            out: Vec::new(),
            pending: InlineText::default(),
            width,
            theme,
            style_mode,
            theme_manager,
            theme_name,
            leaf: None,
            inline_targets: Vec::new(),
            inline_attrs: Vec::new(),
            leaf_implicit: false,
            containers: Vec::new(),
            suppress_next_blank: false,
            table: None,
            bq_depth: 0,
            bq_outer_start: 0,
        }
    }

    pub(super) fn event(&mut self, ev: Event<'_>) {
        match ev {
            Event::Start(Tag::Paragraph) => {
                if matches!(self.containers.last(), Some(Container::Item { .. }))
                    && let Some(Container::List { loose, .. }) = self
                        .containers
                        .iter_mut()
                        .rev()
                        .find(|c| matches!(c, Container::List { .. }))
                {
                    *loose = true;
                }
                self.open_leaf(Leaf::Paragraph);
            }
            Event::End(TagEnd::Paragraph) => self.close_leaf(),

            Event::Start(Tag::Heading { level, .. }) => self.open_leaf(Leaf::Heading(level)),
            Event::End(TagEnd::Heading(_)) => self.close_leaf(),

            Event::Start(Tag::List(start)) => {
                self.flush_open_leaf();
                self.emit_unused_footnote_label();
                if self.emit_unused_item_marker() {
                    // Give a parent with no paragraph its own marker row.
                    self.suppress_next_blank = true;
                }
                self.push_list(start);
            }
            Event::End(TagEnd::List(_)) => self.pop_list(),

            Event::Start(Tag::Item) => {
                self.flush_open_leaf();
                self.open_item();
            }
            Event::End(TagEnd::Item) => self.close_item(),

            Event::Start(Tag::BlockQuote(_)) => {
                self.flush_open_leaf();
                self.emit_unused_footnote_label();
                // Insert the inter-block blank with the pre-push prefix
                // (rail-free), then push the BQ container and suppress
                // the first inner leaf's blank — otherwise the BQ would
                // open with a lone rail row, then another rail row of
                // content, doubling the visual gap.
                self.maybe_blank_separator();
                if self.bq_depth == 0 {
                    self.bq_outer_start = self.out.len();
                }
                self.bq_depth += 1;
                self.containers.push(Container::Blockquote);
                self.suppress_next_blank = true;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                self.flush_open_leaf();
                self.containers.pop();
                self.bq_depth = self.bq_depth.saturating_sub(1);
                if self.bq_depth == 0 {
                    self.paint_blockquote_highlight();
                }
                self.suppress_next_blank = false;
            }

            Event::Start(Tag::Table(alignments)) => {
                self.flush_open_leaf();
                self.emit_unused_footnote_label();
                self.maybe_blank_separator();
                self.table = Some(TableBuilder {
                    alignments,
                    head: Vec::new(),
                    body: Vec::new(),
                    current_row: Vec::new(),
                    in_head: false,
                    in_cell: false,
                });
            }
            Event::End(TagEnd::Table) => self.finish_table(),
            Event::Start(Tag::TableHead) => {
                if let Some(t) = &mut self.table {
                    t.in_head = true;
                    t.current_row.clear();
                }
            }
            Event::End(TagEnd::TableHead) => {
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.current_row);
                    if !row.is_empty() {
                        t.head.push(row);
                    }
                    t.in_head = false;
                }
            }
            Event::Start(Tag::TableRow) => {
                if let Some(t) = &mut self.table {
                    t.current_row.clear();
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.current_row);
                    t.body.push(row);
                }
            }
            Event::Start(Tag::TableCell) => {
                // Reuse the existing inline accumulator (`pending`) by
                // opening a transient leaf; End(TableCell) drains it
                // into the row instead of out.
                if let Some(t) = &mut self.table {
                    self.leaf = Some(Leaf::Paragraph);
                    self.leaf_implicit = false;
                    self.pending.clear();
                    t.in_cell = true;
                }
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(t) = &mut self.table {
                    let cell = std::mem::take(&mut self.pending);
                    t.current_row.push(cell.text);
                    t.in_cell = false;
                    self.leaf = None;
                }
            }

            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.into_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.flush_open_leaf();
                self.emit_unused_footnote_label();
                self.maybe_blank_separator();
                self.leaf = Some(Leaf::CodeBlock { lang });
                self.leaf_implicit = false;
                self.pending.clear();
            }
            Event::End(TagEnd::CodeBlock) => self.close_leaf(),

            Event::Rule => self.emit_rule(),

            Event::TaskListMarker(checked) => self.apply_task_marker(checked),

            Event::FootnoteReference(label) => {
                self.ensure_leaf_for_inline();
                if self.leaf.is_some() {
                    let txt = format!("[^{label}]");
                    self.pending.push_painted(&self.theme.paint_accent(&txt));
                }
            }

            Event::Start(Tag::FootnoteDefinition(label)) => {
                self.flush_open_leaf();
                self.emit_unused_footnote_label();
                self.maybe_blank_separator();
                self.containers.push(Container::Footnote {
                    marker: format!("[^{label}]: "),
                    marker_consumed: false,
                });
                self.suppress_next_blank = true;
            }
            Event::End(TagEnd::FootnoteDefinition) => {
                self.flush_open_leaf();
                self.emit_unused_footnote_label();
                if matches!(self.containers.last(), Some(Container::Footnote { .. })) {
                    self.containers.pop();
                }
                self.suppress_next_blank = false;
            }

            Event::Start(Tag::Emphasis) => self.push_inline_attr(Attr::Italic),
            Event::End(TagEnd::Emphasis) => self.pop_inline_attr(Attr::Italic),
            Event::Start(Tag::Strong) => self.push_inline_attr(Attr::Bold),
            Event::End(TagEnd::Strong) => self.pop_inline_attr(Attr::Bold),
            Event::Start(Tag::Strikethrough) => self.push_inline_attr(Attr::Strikeout),
            Event::End(TagEnd::Strikethrough) => self.pop_inline_attr(Attr::Strikeout),

            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => self.start_link(link_type, dest_url.into_string()),
            Event::End(TagEnd::Link) => self.end_link(),

            Event::Start(Tag::Image { dest_url, .. }) => {
                self.start_image(dest_url.into_string());
            }
            Event::End(TagEnd::Image) => self.end_image(),

            Event::Text(text) => {
                self.ensure_leaf_for_inline();
                if self.leaf.is_some() {
                    if matches!(self.leaf, Some(Leaf::CodeBlock { .. })) || !text.contains('\n') {
                        self.pending.push_str(&text);
                    } else {
                        // Decoded entity newlines are prose whitespace, not hard breaks.
                        self.pending.push_str(&text.replace('\n', " "));
                    }
                }
            }
            Event::Code(code) => {
                // Inline code only — code-block bodies arrive as Text
                // events, not Code.
                self.ensure_leaf_for_inline();
                if self.leaf.is_some() {
                    let code = expand_tabs(&code);
                    self.pending
                        .push_literal(&self.theme.paint_code_inline(&code));
                }
            }
            Event::SoftBreak if self.leaf.is_some() => {
                self.pending.push(' ');
            }
            Event::HardBreak if self.leaf.is_some() => self.pending.push('\n'),
            _ => {}
        }
    }

    pub(super) fn finish(mut self) -> Vec<String> {
        if self.leaf.is_some() {
            self.close_leaf();
        }
        if self.out.is_empty() {
            self.out.push(String::new());
        }
        self.out
    }

    fn open_leaf(&mut self, leaf: Leaf) {
        self.maybe_blank_separator();
        self.leaf = Some(leaf);
        self.leaf_implicit = false;
        self.pending.clear();
        if matches!(self.leaf, Some(Leaf::Heading(_))) {
            // Track the heading foreground as the parent style of inline spans.
            self.pending
                .push_str(&self.style_mode.fg_seq(self.theme.heading));
        }
    }

    fn close_leaf(&mut self) {
        let Some(leaf) = self.leaf.take() else {
            return;
        };
        let mut body = std::mem::take(&mut self.pending);
        match &leaf {
            Leaf::Paragraph => self.emit_lines(&body),
            Leaf::Heading(level) => {
                body.push_str(self.style_mode.reset_fg());
                self.emit_lines(&body);
                if matches!(level, HeadingLevel::H1 | HeadingLevel::H2) {
                    self.emit_heading_underline(*level);
                }
            }
            Leaf::CodeBlock { lang } => self.emit_code_block(&body.text, lang),
        }
    }

    fn push_list(&mut self, start: Option<u64>) {
        self.containers.push(Container::List {
            ordered: start,
            loose: false,
            has_item: false,
            separators: Vec::new(),
        });
    }

    fn pop_list(&mut self) {
        // Should always pop a List; ignore mismatch defensively.
        if matches!(self.containers.last(), Some(Container::List { .. }))
            && let Some(Container::List {
                loose: false,
                separators,
                ..
            }) = self.containers.pop()
        {
            self.remove_list_separators(&separators);
        }
        // Once we exit the list, the next block (paragraph, second
        // list, blockquote) wants the normal blank-line separator —
        // the suppress flag belongs to between-item spacing only.
        self.suppress_next_blank = false;
    }

    fn open_item(&mut self) {
        let (marker, separate) = match self.containers.last_mut() {
            Some(Container::List {
                ordered, has_item, ..
            }) => {
                let separate = *has_item;
                *has_item = true;
                let marker = match ordered {
                    Some(n) => {
                        let marker = format!("{n}. ");
                        *n += 1;
                        marker
                    }
                    None => "• ".to_string(),
                };
                (marker, separate)
            }
            _ => ("• ".to_string(), false),
        };
        if separate {
            let prefix = self.continuation_prefix();
            let index = self.out.len();
            self.out.push(prefix.trim_end().to_string());
            if let Some(Container::List { separators, .. }) = self.containers.last_mut() {
                separators.push(index);
            }
            self.suppress_next_blank = true;
        }
        self.containers.push(Container::Item {
            marker,
            marker_consumed: false,
        });
    }

    fn close_item(&mut self) {
        // Tight items carry inline Text without a Paragraph wrapper.
        // If we implicitly opened one in `ensure_leaf_for_inline`, flush
        // it now so the item's content lands before the marker pops.
        if self.leaf.is_some() {
            self.close_leaf();
        }
        self.emit_unused_item_marker();
        if let Some(Container::Item { .. }) = self.containers.last() {
            self.containers.pop();
        }
        self.suppress_next_blank = true;
    }

    /// An empty item still owns a visible marker. Use the normal prefix
    /// path so nested indentation and blockquote rails remain intact.
    fn emit_unused_item_marker(&mut self) -> bool {
        if matches!(
            self.containers.last(),
            Some(Container::Item {
                marker_consumed: false,
                ..
            })
        ) {
            self.emit_lines(&InlineText::default());
            true
        } else {
            false
        }
    }

    /// A block-first or empty definition needs a label row before its
    /// contents. Paragraph-first definitions keep the label inline.
    fn emit_unused_footnote_label(&mut self) {
        if matches!(
            self.containers.last(),
            Some(Container::Footnote {
                marker_consumed: false,
                ..
            })
        ) {
            self.emit_lines(&InlineText::default());
            self.suppress_next_blank = true;
        }
    }

    /// Compact only this list's output, once. Repeated Vec::remove calls
    /// would shift the remaining rows for every item in a large tight list.
    fn remove_list_separators(&mut self, separators: &[usize]) {
        let Some(&first) = separators.first() else {
            return;
        };
        let mut next = separators.iter().peekable();
        let mut removed = 0;
        for read in first..self.out.len() {
            if next.peek().is_some_and(|&&index| index == read) {
                next.next();
                removed += 1;
            } else if removed > 0 {
                self.out.swap(read, read - removed);
            }
        }
        self.out.truncate(self.out.len() - removed);
    }

    fn push_inline_attr(&mut self, attr: Attr) {
        self.ensure_leaf_for_inline();
        if self.leaf.is_some() {
            if let Some((_, depth)) = self.inline_attrs.iter_mut().find(|(open, _)| *open == attr) {
                *depth += 1;
            } else {
                self.pending.push_str(self.style_mode.attr_open(attr));
                self.inline_attrs.push((attr, 1));
            }
        }
    }

    fn pop_inline_attr(&mut self, attr: Attr) {
        if self.leaf.is_some()
            && let Some(index) = self.inline_attrs.iter().position(|(open, _)| *open == attr)
        {
            let depth = &mut self.inline_attrs[index].1;
            *depth -= 1;
            if *depth == 0 {
                self.inline_attrs.remove(index);
                self.pending.push_str(self.style_mode.attr_close(attr));
            }
        }
    }

    fn start_link(&mut self, link_type: LinkType, url: String) {
        self.ensure_leaf_for_inline();
        if self.leaf.is_none() {
            return;
        }
        // Autolinks (`<http://x>`) print the URL twice if we underline
        // the text *and* append it after — collapse to underline only.
        let suppress_suffix =
            matches!(link_type, LinkType::Autolink | LinkType::Email) || url.is_empty();
        let url = if suppress_suffix { String::new() } else { url };
        self.push_inline_attr(Attr::Underline);
        self.inline_targets.push(InlineTarget::Link { url });
    }

    fn end_link(&mut self) {
        self.pop_inline_attr(Attr::Underline);
        if let Some(InlineTarget::Link { url }) = self.inline_targets.pop()
            && !url.is_empty()
            && self.leaf.is_some()
        {
            self.append_target_suffix(&url);
        }
    }

    fn start_image(&mut self, url: String) {
        self.ensure_leaf_for_inline();
        if self.leaf.is_none() {
            return;
        }
        // The alt-text events flow inside Start/End image as Text.
        // Mark the alt with `[image: ` … `]` so it's recognisable in a
        // terminal-only render.
        self.pending
            .push_painted(&self.theme.paint_muted("[image: "));
        self.inline_targets.push(InlineTarget::Image { url });
    }

    fn end_image(&mut self) {
        if self.leaf.is_some() {
            self.pending.push_painted(&self.theme.paint_muted("]"));
        }
        if let Some(InlineTarget::Image { url }) = self.inline_targets.pop()
            && !url.is_empty()
            && self.leaf.is_some()
        {
            self.append_target_suffix(&url);
        }
    }

    fn append_target_suffix(&mut self, url: &str) {
        let suffix = format!(" ({url})");
        self.pending.push_painted(&self.theme.paint_muted(&suffix));
    }

    /// Flush an open leaf — emits its accumulated body so a new
    /// container (nested list, blockquote) opens cleanly without
    /// stealing text from the current item's body. An implicit-leaf
    /// flush also suppresses the next blank: tight items flow into
    /// their nested container with no gap.
    fn flush_open_leaf(&mut self) {
        if self.leaf.is_some() {
            let was_implicit = self.leaf_implicit;
            self.close_leaf();
            if was_implicit {
                self.suppress_next_blank = true;
            }
        }
    }

    /// Tight list items emit inline events directly at the Item level
    /// (no Paragraph wrapper). Open an implicit Paragraph so the text
    /// has somewhere to land.
    fn ensure_leaf_for_inline(&mut self) {
        if self.leaf.is_some() {
            return;
        }
        if matches!(
            self.containers.last(),
            Some(Container::Item { .. } | Container::Footnote { .. })
        ) {
            self.open_leaf(Leaf::Paragraph);
            self.leaf_implicit = true;
        }
    }

    /// Add a checkbox to an ordered marker, or replace an unordered
    /// bullet. pulldown emits the TaskListMarker event right
    /// after Start(Item) and before any inline content, so the marker
    /// hasn't been consumed yet.
    fn apply_task_marker(&mut self, checked: bool) {
        let ordered = self
            .containers
            .iter()
            .rev()
            .find_map(|container| match container {
                Container::List { ordered, .. } => Some(ordered.is_some()),
                _ => None,
            })
            .unwrap_or(false);
        if let Some(Container::Item {
            marker,
            marker_consumed,
        }) = self.containers.last_mut()
            && !*marker_consumed
        {
            let checkbox = if checked { "✓ " } else { "☐ " };
            if ordered {
                marker.push_str(checkbox);
            } else {
                *marker = checkbox.to_string();
            }
        }
    }

    /// Emit the verbatim frontmatter block at the top of the document
    /// as a dim wrapped paragraph. Each source line becomes one output
    /// line — preserves YAML / TOML indentation. The next block's
    /// `open_leaf` handles the inter-block blank, so no separator row
    /// is pushed here.
    pub(super) fn emit_frontmatter(&mut self, fm: &str) {
        for line in fm.lines() {
            let dim = format!(
                "{}{}{}",
                self.style_mode.attr_open(Attr::Dim),
                line,
                self.style_mode.attr_close(Attr::Dim)
            );
            self.out.push(dim);
        }
    }

    /// Render the accumulated table into box-drawing rows and emit
    /// each with the current container prefix.
    fn finish_table(&mut self) {
        let Some(t) = self.table.take() else {
            return;
        };
        let first = self.first_line_prefix();
        let cont = self.continuation_prefix();
        let prefix_width = display_width(&first).max(display_width(&cont));
        let available = self.width.saturating_sub(prefix_width).max(8);
        let rows = table::render(&t.head, &t.body, &t.alignments, available, self.theme);
        for (index, row) in rows.into_iter().enumerate() {
            let prefix = if index == 0 { &first } else { &cont };
            self.out.push(format!("{prefix}{row}"));
        }
    }

    /// Render a fenced or indented code block. Tries to highlight via
    /// syntect when `lang` resolves; falls back to dim-styled plain
    /// lines on miss / failure. Each row gets the container chain
    /// prefix plus an `  ` indent so code stands apart from prose, and
    /// the indent + body region gets the shared surface-tint
    /// background so the block reads as a card. When the code block
    /// is inside a blockquote the outer BQ paint covers the same
    /// lines with the same tint — skip the per-row paint here so
    /// double-painting doesn't show seams.
    fn emit_code_block(&mut self, body: &str, lang: &str) {
        let indent = "  ";
        let highlighted: Option<Vec<String>> = (!lang.is_empty()
            && self.style_mode != StyleMode::Plain)
            .then(|| {
                highlight_lines(
                    body,
                    lang,
                    self.theme_manager,
                    self.theme_name,
                    self.style_mode,
                )
                .ok()
            })
            .flatten();

        let mut rows: Vec<String> = match highlighted {
            Some(lines) => lines,
            None => body
                .lines()
                .map(|l| self.theme.paint(l, self.theme.foreground))
                .collect(),
        };

        if rows.is_empty() {
            rows.push(String::new());
        }
        let first = self.first_line_prefix();
        let cont = self.continuation_prefix();
        let inside_bq = self.bq_depth > 0;
        for (index, row) in rows.into_iter().enumerate() {
            let prefix = if index == 0 { &first } else { &cont };
            let avail = self.width.saturating_sub(display_width(prefix)).max(1);
            let body = format!("{indent}{row}");
            let painted = if inside_bq {
                body
            } else {
                self.theme.paint_bg_filled(&body, self.theme.surface, avail)
            };
            self.out.push(format!("{prefix}{painted}"));
        }
    }

    fn emit_rule(&mut self) {
        self.emit_unused_footnote_label();
        self.maybe_blank_separator();
        let prefix = self.first_line_prefix();
        let avail = self.width.saturating_sub(display_width(&prefix)).max(1);
        let rule = self.theme.paint_muted(&"─".repeat(avail));
        self.out.push(format!("{prefix}{rule}"));
    }

    fn emit_heading_underline(&mut self, level: HeadingLevel) {
        let prefix = self.continuation_prefix();
        let avail = self.width.saturating_sub(display_width(&prefix)).max(1);
        let ch = if matches!(level, HeadingLevel::H1) {
            "═"
        } else {
            "─"
        };
        let underline = self.theme.paint(&ch.repeat(avail), self.theme.heading);
        self.out.push(format!("{prefix}{underline}"));
    }

    /// Push a blank line between adjacent blocks. The blank still
    /// carries the container-chain prefix (e.g. blockquote rail) so
    /// nested structure stays visible across the gap. Suppressed once
    /// after each item close — tight list items render contiguously.
    fn maybe_blank_separator(&mut self) {
        if self.out.is_empty() {
            return;
        }
        if std::mem::take(&mut self.suppress_next_blank) {
            return;
        }
        let prefix = self.continuation_prefix();
        self.out.push(prefix.trim_end().to_string());
    }

    /// Repaint every line emitted while the outermost blockquote was
    /// open with a subtle background highlight. Called exactly once
    /// when the outermost `Blockquote` container closes — nested
    /// quotes are already inside the outer range and don't need a
    /// second pass.
    fn paint_blockquote_highlight(&mut self) {
        let range = self.bq_outer_start..self.out.len();
        for i in range {
            self.out[i] = self
                .theme
                .paint_bg_filled(&self.out[i], self.theme.surface, self.width);
        }
    }

    fn emit_lines(&mut self, body: &InlineText) {
        if body.is_empty() && self.containers.is_empty() {
            return;
        }
        let first_prefix = self.first_line_prefix();
        let cont_prefix = self.continuation_prefix();
        let lines = wrap_with_prefixes(&first_prefix, &cont_prefix, body, self.width);
        for line in lines {
            self.out.push(line);
        }
    }

    /// Prefix for the next block's first row. Consume pending item and
    /// footnote markers; subsequent rows use continuation indentation.
    fn first_line_prefix(&mut self) -> String {
        let mut out = String::new();
        for c in &mut self.containers {
            match c {
                Container::List { .. } => {}
                Container::Blockquote => out.push_str(&blockquote_rail(self.theme)),
                Container::Item {
                    marker,
                    marker_consumed,
                } => {
                    if *marker_consumed {
                        out.push_str(&" ".repeat(display_width(marker)));
                    } else {
                        out.push_str(&self.theme.paint_accent(marker));
                        *marker_consumed = true;
                    }
                }
                Container::Footnote {
                    marker,
                    marker_consumed,
                } => {
                    if *marker_consumed {
                        out.push_str(FOOTNOTE_INDENT);
                    } else {
                        out.push_str(&self.theme.paint_accent(marker));
                        *marker_consumed = true;
                    }
                }
            }
        }
        out
    }

    /// Prefix for continuation rows and blank separators. Item padding
    /// matches the complete marker; footnotes use a fixed indent.
    fn continuation_prefix(&self) -> String {
        let mut out = String::new();
        for c in &self.containers {
            match c {
                Container::List { .. } => {}
                Container::Blockquote => out.push_str(&blockquote_rail(self.theme)),
                Container::Item { marker, .. } => {
                    out.push_str(&" ".repeat(display_width(marker)));
                }
                Container::Footnote { .. } => out.push_str(FOOTNOTE_INDENT),
            }
        }
        out
    }
}

fn blockquote_rail(theme: &PeekTheme) -> String {
    theme.paint_muted("▍ ")
}
