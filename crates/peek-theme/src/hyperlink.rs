//! Validated OSC 8 targets. Only canonical encoders may introduce terminal links.
//! Immutable shared targets keep streaming decoder checkpoints small.

use std::fmt::Write;
use std::sync::Arc;

pub const CLOSE_LINK: &str = "\x1b]8;;\x1b\\";
pub const MAX_OSC_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hyperlink {
    uri: Arc<str>,
    id: Arc<str>,
}

impl Hyperlink {
    pub fn new(uri: &str, id: &str) -> Option<Self> {
        let (scheme, _) = uri.split_once(':')?;
        if scheme.is_empty()
            || !scheme.as_bytes()[0].is_ascii_alphabetic()
            || !scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c))
            || uri.chars().any(|c| {
                c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
            || !valid_id(id)
        {
            return None;
        }
        let mut canonical = String::new();
        for b in uri.bytes() {
            if b == b' ' || !b.is_ascii() {
                let _ = write!(canonical, "%{b:02X}");
            } else {
                canonical.push(b as char);
            }
            if canonical.len() > 8192 {
                return None;
            }
        }
        Some(Self {
            uri: canonical.into(),
            id: id.into(),
        })
    }

    pub fn write_open(&self, out: &mut String) {
        out.push_str("\x1b]8;id=");
        out.push_str(&self.id);
        out.push(';');
        out.push_str(&self.uri);
        out.push_str("\x1b\\");
    }

    pub fn retained_bytes(&self) -> usize {
        // Include both Arc allocation headers and conservative alignment slack.
        self.uri.len() + self.id.len() + 64
    }
    pub fn encoded_len(&self) -> usize {
        self.uri.len() + self.id.len() + 10
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b":;=".contains(&b))
}

/// The payload has already been separated from its bounded control string.
/// The result distinguishes non-link OSC commands from link open/close commands.
pub fn payload(body: &str) -> Option<(&str, &str)> {
    let body = body.strip_prefix("8;")?;
    let (params, uri) = body.split_once(';')?;
    (params.len() <= 1024).then_some((params, uri))
}

/// Read an internal canonical token. Input decoders assign their own namespaced IDs.
pub fn canonical(escape: &str) -> Option<Option<Hyperlink>> {
    let body = escape.strip_prefix("\x1b]")?.strip_suffix("\x1b\\")?;
    let (params, uri) = payload(body)?;
    if uri.is_empty() {
        return Some(None);
    }
    let id = params.strip_prefix("id=")?;
    Some(Some(Hyperlink::new(uri, id)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_canonicalizes_targets() {
        for uri in [
            "https://example.test/a;b",
            "file:///tmp/x",
            "mailto:a@b",
            "custom:thing",
        ] {
            let link = Hyperlink::new(uri, "peek-1").unwrap();
            let mut out = String::new();
            link.write_open(&mut out);
            assert_eq!(canonical(&out), Some(Some(link)));
        }
        let mut out = String::new();
        Hyperlink::new("https://x/å b%20", "id")
            .unwrap()
            .write_open(&mut out);
        assert!(out.contains("/%C3%A5%20b%20"));
        for uri in [
            "relative",
            "1bad:x",
            "https://x/\x1b",
            "https://x/\u{9d}",
            "x:\u{202e}",
        ] {
            assert!(Hyperlink::new(uri, "id").is_none());
        }
        assert!(Hyperlink::new(&format!("x:{}", "a".repeat(8191)), "id").is_none());
        assert!(Hyperlink::new("x:y", "bad;id").is_none());
    }
    #[test]
    fn bounds_apply_after_percent_encoding_and_ids_are_safe() {
        assert!(Hyperlink::new(&format!("x:{}", "a".repeat(8190)), "id").is_some());
        assert!(Hyperlink::new(&format!("x:{}", " ".repeat(2731)), "id").is_none());
        assert!(valid_id(&"a".repeat(128)));
        assert!(!valid_id(&"a".repeat(129)));
        assert!(payload(&format!("8;{};x:y", "a".repeat(1024))).is_some());
        assert!(payload(&format!("8;{};x:y", "a".repeat(1025))).is_none());
    }
}
