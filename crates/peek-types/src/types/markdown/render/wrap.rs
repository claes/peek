//! Wrap helper: prepend a static prefix (list indent / blockquote rail
//! / etc.) to every wrapped row, and route the body through the shared
//! word-aware wrapper so inline SGR survives line breaks and rows cut
//! at word boundaries rather than mid-word.

use peek_theme::{ActiveStyle, RESET_ALL, Sgr, display_width, scan};

use crate::viewer::ui::wrap_styled_words;

/// Wrap an SGR-styled `body` at `width` columns, prepending `prefix` to
/// each row. The prefix counts toward the width budget. Cuts at space
/// boundaries; a single word wider than the budget falls back to a hard
/// char-count split.
pub fn wrap_with_prefix(prefix: &str, body: &str, width: usize) -> Vec<String> {
    let prefix_width = display_width(prefix);
    let body_budget = width.saturating_sub(prefix_width).max(1);
    let mut active = ActiveStyle::default();
    let mut rows = Vec::new();
    for logical_line in body.split('\n') {
        let mut line = String::new();
        active.write(&mut line);
        line.push_str(logical_line);
        for token in scan(logical_line) {
            if let Sgr::Esc(escape) = token {
                active.observe(escape);
            }
        }
        // Reset before the next row's container prefix, then restore its body style.
        if !active.is_empty() {
            line.push_str(RESET_ALL);
        }
        rows.extend(
            wrap_styled_words(&line, body_budget)
                .into_iter()
                .map(|chunk| format!("{prefix}{chunk}")),
        );
    }
    rows
}
