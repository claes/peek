//! Convert peek-generated SGR rows at the terminal boundary. Producers
//! still sanitize file text and choose semantic theme colors.

use peek_theme::{
    ActiveStyle, ColorEncoding, Sgr, SgrKind, classify, color_encoding, escape_to_rgb, scan,
};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

pub(super) fn line(input: &str) -> Line<'static> {
    let expanded = super::expand_tabs(input);
    let mut spans = Vec::new();
    let mut active = ActiveStyle::default();
    let mut style = Style::default();
    for token in scan(&expanded) {
        match token {
            Sgr::Text(text) => spans.push(Span::styled(text.to_owned(), style)),
            Sgr::Esc(escape) => {
                active.observe(escape);
                match classify(escape) {
                    SgrKind::Fg => style.fg = color(active.fg()),
                    SgrKind::Bg => style.bg = color(active.bg()),
                    SgrKind::ResetFg => style.fg = None,
                    SgrKind::ResetBg => style.bg = None,
                    SgrKind::ResetAll => style = Style::default(),
                    SgrKind::Other => {}
                }
                // Compound SGRs are used by syntax highlighters. Keep the
                // adapter limited to the colors and attributes peek emits.
                apply_sgr(&mut style, escape);
            }
        }
    }
    Line::from(spans)
}

fn color(escape: &str) -> Option<Color> {
    let (r, g, b) = escape_to_rgb(escape)?;
    match color_encoding(escape) {
        ColorEncoding::TrueColor => Some(Color::Rgb(r, g, b)),
        ColorEncoding::Ansi256 => escape
            .strip_suffix('m')?
            .rsplit(';')
            .next()?
            .parse()
            .ok()
            .map(Color::Indexed),
        ColorEncoding::Ansi16 => {
            let n: u8 = escape
                .strip_prefix("\x1b[")?
                .strip_suffix('m')?
                .parse()
                .ok()?;
            Some(ansi_color(match n {
                30..=37 => n - 30,
                40..=47 => n - 40,
                90..=97 => n - 90 + 8,
                100..=107 => n - 100 + 8,
                _ => return None,
            }))
        }
    }
}

fn ansi_color(index: u8) -> Color {
    // Named colors keep 16-color text on the basic SGR wire format.
    match index {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        7 => Color::Gray,
        8 => Color::DarkGray,
        9 => Color::LightRed,
        10 => Color::LightGreen,
        11 => Color::LightYellow,
        12 => Color::LightBlue,
        13 => Color::LightMagenta,
        14 => Color::LightCyan,
        _ => Color::White,
    }
}

fn apply_sgr(style: &mut Style, escape: &str) {
    let Some(body) = escape
        .strip_prefix("\x1b[")
        .and_then(|s| s.strip_suffix('m'))
    else {
        return;
    };
    let mut codes = body.split(';');
    while let Some(code) = codes.next() {
        let Ok(code) = code
            .parse::<u16>()
            .or(if code.is_empty() { Ok(0) } else { Err(()) })
        else {
            continue;
        };
        match code {
            0 => *style = Style::default(),
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            39 => style.fg = None,
            49 => style.bg = None,
            30..=37 => style.fg = Some(ansi_color((code - 30) as u8)),
            90..=97 => style.fg = Some(ansi_color((code - 90 + 8) as u8)),
            40..=47 => style.bg = Some(ansi_color((code - 40) as u8)),
            100..=107 => style.bg = Some(ansi_color((code - 100 + 8) as u8)),
            38 | 48 => {
                let color = match codes.next() {
                    Some("5") => codes
                        .next()
                        .and_then(|n| n.parse().ok())
                        .map(Color::Indexed),
                    Some("2") => {
                        let mut channel = || codes.next().and_then(|n| n.parse::<u8>().ok());
                        match (channel(), channel(), channel()) {
                            (Some(r), Some(g), Some(b)) => Some(Color::Rgb(r, g, b)),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(color) = color {
                    if code == 38 {
                        style.fg = Some(color)
                    } else {
                        style.bg = Some(color)
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_palette_preserves_the_sixteen_color_wire_budget() {
        let text = line("\x1b[31mred\x1b[104mblue background\x1b[0mnormal");
        assert_eq!(text.spans[0].style.fg, Some(Color::Red));
        assert_eq!(text.spans[1].style.bg, Some(Color::LightBlue));
        assert_eq!(text.spans[2].style, Style::default());
    }

    #[test]
    fn compound_styles_resets_and_tabs_survive_conversion() {
        let text = line("\x1b[1;38;2;12;34;56mA\x1b[48;5;23m界\x1b[22;39mB\x1b[0m\tZ");
        assert_eq!(text.spans[0].style.fg, Some(Color::Rgb(12, 34, 56)));
        assert!(text.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(text.spans[1].style.bg, Some(Color::Indexed(23)));
        assert_eq!(text.spans[2].style.fg, None);
        assert!(text.spans[2].style.sub_modifier.contains(Modifier::BOLD));
        assert_eq!(text.spans.last().expect("text").content, "    Z");
    }
}
