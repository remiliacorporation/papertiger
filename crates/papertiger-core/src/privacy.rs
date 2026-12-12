//! Publication privacy boundary: refuse private handles, local paths, and session UUIDs
//! from ever leaving the local authority into shared GitHub issues, briefs, or projections.

use std::fmt;

use crate::error::{PtError, PtResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeakClass {
    Handle,
    LocalPath,
    Uuid,
}

impl LeakClass {
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Handle => "a private Papertiger task handle",
            Self::LocalPath => "an absolute local filesystem path",
            Self::Uuid => "a UUID-shaped token (session identifiers have that shape)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    pub class: LeakClass,
    pub span: String,
}

impl fmt::Display for Leak {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} '{}'", self.class.describe(), self.span)
    }
}

/// Scan `text` for private Papertiger handles (`F-924`), local paths (`C:/`, `/home/`, `~/`),
/// or UUID-shaped tokens that must not escape into public prose.
pub fn find_leak(text: &str) -> Option<Leak> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let at = |index: usize| chars.get(index).map(|(_, c)| *c);
    let before = |index: usize| index.checked_sub(1).and_then(at);
    let byte = |index: usize| chars.get(index).map_or(text.len(), |(offset, _)| *offset);
    let span = |start: usize, end: usize| text[byte(start)..byte(end)].to_owned();

    for index in 0..chars.len() {
        let c = chars[index].1;

        // Handle: letter in GFCBPDRW, '-', digits, as a whole word.
        if "GFCBPDRWgfcbpdrw".contains(c)
            && !before(index).is_some_and(|p| p.is_alphanumeric() || p == '_')
            && at(index + 1) == Some('-')
            && at(index + 2).is_some_and(|d| d.is_ascii_digit())
        {
            let mut end = index + 2;
            while at(end).is_some_and(|d| d.is_ascii_digit()) {
                end += 1;
            }
            if !at(end).is_some_and(|n| n.is_alphanumeric() || n == '_') {
                return Some(Leak {
                    class: LeakClass::Handle,
                    span: span(index, end),
                });
            }
        }

        // Local filesystem path prefix.
        let path_boundary = !before(index)
            .is_some_and(|p| p.is_alphanumeric() || matches!(p, '.' | '_' | '-' | '~'));
        if path_boundary {
            let windows_drive = c.is_ascii_alphabetic()
                && at(index + 1) == Some(':')
                && matches!(at(index + 2), Some('/' | '\\'));
            let rest = &text[byte(index)..];
            let unix_root = ["/home/", "/mnt/", "/Users/", "/root/", "~/"]
                .iter()
                .any(|prefix| rest.starts_with(prefix));
            if windows_drive || unix_root {
                let mut end = index;
                while at(end).is_some_and(|n| !n.is_whitespace() && !"\"'`<>()[]{}".contains(n)) {
                    end += 1;
                }
                return Some(Leak {
                    class: LeakClass::LocalPath,
                    span: span(index, end),
                });
            }
        }

        // UUID-shaped token (8-4-4-4-12 hex).
        if !before(index).is_some_and(|p| p.is_ascii_hexdigit()) {
            let shape = [8, 4, 4, 4, 12];
            let mut cursor = index;
            let mut matched = true;
            for (group, length) in shape.iter().enumerate() {
                if group > 0 {
                    if at(cursor) != Some('-') {
                        matched = false;
                        break;
                    }
                    cursor += 1;
                }
                for _ in 0..*length {
                    if !at(cursor).is_some_and(|h| h.is_ascii_hexdigit()) {
                        matched = false;
                        break;
                    }
                    cursor += 1;
                }
                if !matched {
                    break;
                }
            }
            if matched && !at(cursor).is_some_and(|n| n.is_ascii_hexdigit()) {
                return Some(Leak {
                    class: LeakClass::Uuid,
                    span: span(index, cursor),
                });
            }
        }
    }
    None
}

pub fn require_leak_free(field_name: &str, text: &str) -> PtResult<()> {
    if let Some(leak) = find_leak(text) {
        return Err(PtError::leak(format!(
            "{field_name} contains {leak}, which must not leave the local authority"
        ))
        .with_hint(format!(
            "rewrite {field_name} without private handles, local paths, or session UUIDs"
        )));
    }
    Ok(())
}
