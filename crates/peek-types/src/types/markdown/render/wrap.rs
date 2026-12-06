//! Markdown inline layout. Code spans carry byte ranges so their spaces
//! survive prose reflow in both plain and styled output. Hard breaks
//! delimit rows; generated SGR styles survive hard breaks and wrapping.

use std::ops::Range;

use peek_theme::{ActiveStyle, RESET_ALL, Sgr, display_width, scan};
use unicode_width::UnicodeWidthChar;

/// Styled inline text with literal code spans. Ranges include their paint
/// sequences, so no marker characters enter displayed or searchable text.
#[derive(Default)]
pub(super) struct InlineText {
    pub(super) text: String,
    literal: Vec<Range<usize>>,
    active: ActiveStyle,
}

impl InlineText {
    pub(super) fn push_str(&mut self, text: &str) {
        for token in scan(text) {
            if let Sgr::Esc(escape) = token {
                self.active.observe(escape);
            }
        }
        self.text.push_str(text);
    }

    pub(super) fn push(&mut self, c: char) {
        self.text.push(c);
    }

    pub(super) fn push_literal(&mut self, text: &str) {
        self.push_scoped(text, true);
    }

    pub(super) fn push_painted(&mut self, text: &str) {
        self.push_scoped(text, false);
    }

    /// Paint helpers may reset colors or all attributes. Restore the
    /// enclosing style without adding a universal reset around inline code.
    fn push_scoped(&mut self, text: &str, literal: bool) {
        let mut restore = String::new();
        self.active.write(&mut restore);
        let start = self.text.len();
        self.push_str(text);
        if literal {
            self.literal.push(start..self.text.len());
        }
        self.push_str(&restore);
    }

    pub(super) fn clear(&mut self) {
        self.text.clear();
        self.literal.clear();
        self.active = ActiveStyle::default();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

enum Token {
    Word { text: String, width: usize },
    Style(String),
    Break,
}

/// Split prose at spaces while keeping code spaces in their original word.
/// Code next to prose without a separator remains part of that same word.
fn tokens(body: &InlineText) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut text = String::new();
    let mut width = 0;
    let mut has_text = false;
    let mut offset = 0;
    let mut literal = body.literal.iter().peekable();
    for token in scan(&body.text) {
        match token {
            Sgr::Esc(escape) => {
                text.push_str(escape);
                offset += escape.len();
            }
            Sgr::Text(part) => {
                for c in part.chars() {
                    while literal.peek().is_some_and(|range| range.end <= offset) {
                        literal.next();
                    }
                    let in_code = literal.peek().is_some_and(|range| range.contains(&offset));
                    if c == '\n' {
                        if has_text {
                            tokens.push(Token::Word {
                                text: std::mem::take(&mut text),
                                width,
                            });
                        } else if !text.is_empty() {
                            tokens.push(Token::Style(std::mem::take(&mut text)));
                        }
                        width = 0;
                        has_text = false;
                        tokens.push(Token::Break);
                    } else if matches!(c, ' ' | '\t') && !in_code {
                        if has_text {
                            tokens.push(Token::Word {
                                text: std::mem::take(&mut text),
                                width,
                            });
                            width = 0;
                            has_text = false;
                        }
                    } else {
                        text.push(c);
                        width += UnicodeWidthChar::width(c).unwrap_or(0);
                        has_text = true;
                    }
                    offset += c.len_utf8();
                }
            }
        }
    }
    if has_text {
        tokens.push(Token::Word { text, width });
    } else if !text.is_empty() {
        tokens.push(Token::Style(text));
    }
    tokens
}

/// Wrap at prose word boundaries, splitting oversized words without losing
/// code whitespace. Each emitted row starts its body after the container prefix.
pub(super) fn wrap_with_prefixes(
    first: &str,
    cont: &str,
    body: &InlineText,
    width: usize,
) -> Vec<String> {
    let mut budget = width.saturating_sub(display_width(first)).max(1);
    let continuation_budget = width.saturating_sub(display_width(cont)).max(1);
    let mut out = Vec::new();
    let mut line = String::new();
    let mut col = 0;
    let mut has_text = false;
    let mut active = ActiveStyle::default();
    for token in tokens(body) {
        match token {
            Token::Break => {
                finish_row(&mut out, &mut line, &active, first, cont);
                budget = continuation_budget;
                col = 0;
                has_text = false;
            }
            Token::Style(text) => append_style(&mut line, &mut active, &text),
            Token::Word { text, width } => {
                if has_text && col + 1 + width > budget {
                    finish_row(&mut out, &mut line, &active, first, cont);
                    budget = continuation_budget;
                    col = 0;
                    has_text = false;
                }
                if has_text {
                    line.push(' ');
                    col += 1;
                }
                for part in scan(&text) {
                    match part {
                        Sgr::Esc(escape) => append_style(&mut line, &mut active, escape),
                        Sgr::Text(text) => {
                            for c in text.chars() {
                                let cw = UnicodeWidthChar::width(c).unwrap_or(0);
                                if cw > 0 && col > 0 && col + cw > budget {
                                    finish_row(&mut out, &mut line, &active, first, cont);
                                    budget = continuation_budget;
                                    col = 0;
                                }
                                line.push(c);
                                col += cw;
                            }
                        }
                    }
                }
                has_text = true;
            }
        }
    }
    finish_row(&mut out, &mut line, &active, first, cont);
    out
}

fn append_style(line: &mut String, active: &mut ActiveStyle, text: &str) {
    for token in scan(text) {
        if let Sgr::Esc(escape) = token {
            active.observe(escape);
        }
    }
    line.push_str(text);
}

fn finish_row(
    out: &mut Vec<String>,
    line: &mut String,
    active: &ActiveStyle,
    first: &str,
    cont: &str,
) {
    if !active.is_empty() {
        line.push_str(RESET_ALL);
    }
    let prefix = if out.is_empty() { first } else { cont };
    out.push(format!("{prefix}{line}"));
    line.clear();
    active.write(line);
}
