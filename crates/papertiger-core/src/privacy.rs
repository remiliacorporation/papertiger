//! Publication privacy boundary: refuse private handles, local paths, and session UUIDs
//! from ever leaving the local authority into shared GitHub issues, briefs, or projections.

use std::fmt;

use crate::error::{PtError, PtResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeakClass {
    Handle,
    LocalPath,
    Uuid,
    SessionId,
}

impl LeakClass {
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Handle => "a private Papertiger task handle",
            Self::LocalPath => "an absolute local filesystem path",
            Self::SessionId => "a session identifier",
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
        f.write_str(self.class.describe())
    }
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

pub fn decoded(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && hex.bytes().all(|c| c.is_ascii_hexdigit())
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
pub fn validate_scope(path: &str) -> PtResult<()> {
    if path.trim() != path
        || path.contains(['\\', ':', '%', '*', '?', '[', ']', '{', '}', '`'])
        || path.chars().any(char::is_control)
        || path
            .strip_suffix('/')
            .unwrap_or(path)
            .split('/')
            .any(|p| matches!(p, "" | "." | ".."))
    {
        return Err(PtError::invalid(
            "scope must be a normalized repository-relative path",
        ));
    }
    require_leak_free("scope", path)
}
pub fn find_leak(text: &str) -> Option<Leak> {
    scan(text)
        .or_else(|| {
            if text.contains('%') {
                scan(&decoded(text))
            } else {
                None
            }
        })
        .map(|class| Leak {
            class,
            span: "[redacted]".into(),
        })
}
fn scan(input: &str) -> Option<LeakClass> {
    let text = input.to_ascii_lowercase();
    let mut url = false;
    let mut prev = None::<char>;
    for (i, c) in text.char_indices() {
        let s = &text[i..];
        let b = s.as_bytes();
        let boundary = !prev.is_some_and(char::is_alphanumeric);
        prev = Some(c);
        if c.is_whitespace() || "\"'`<>()[]{}".contains(c) {
            url = false;
        }
        if s.starts_with("https://") && boundary && b.get(8).is_some_and(u8::is_ascii_alphanumeric)
        {
            url = true;
        }
        if s.starts_with("papertiger://") {
            return Some(LeakClass::Handle);
        }
        if boundary
            && "gfcbpdrw".contains(c)
            && b.get(1) == Some(&b'-')
            && b.get(2).is_some_and(u8::is_ascii_digit)
            && !s[2..]
                .trim_start_matches(|d: char| d.is_ascii_digit())
                .starts_with(char::is_alphanumeric)
        {
            return Some(LeakClass::Handle);
        }
        if c.is_ascii_hexdigit()
            && ((b.len() >= 36
                && b[..36].iter().enumerate().all(|(n, x)| {
                    if matches!(n, 8 | 13 | 18 | 23) {
                        *x == b'-'
                    } else {
                        x.is_ascii_hexdigit()
                    }
                }))
                || (boundary
                    && b.len() >= 32
                    && b[..32].iter().all(u8::is_ascii_hexdigit)
                    && !s[32..].starts_with(char::is_alphanumeric)))
        {
            return Some(LeakClass::Uuid);
        }
        if !boundary {
            continue;
        }
        if s.starts_with("file:")
            || s.starts_with("\\\\")
            || s.starts_with("~/")
            || s.starts_with("~\\")
            || (c.is_ascii_alphabetic()
                && b.get(1) == Some(&b':')
                && matches!(b.get(2), Some(b'/' | b'\\')))
            || (c == '/'
                && !url
                && (s.starts_with("//")
                    || (b.get(1).is_some_and(u8::is_ascii_alphabetic) && b.get(2) == Some(&b'/'))
                    || [
                        "/home",
                        "/users",
                        "/root",
                        "/tmp",
                        "/private/tmp",
                        "/var/tmp",
                        "/mnt",
                        "/volumes",
                        "/media",
                        "/workspace",
                        "/workspaces",
                        "/opt",
                        "/var/folders",
                        "/cygdrive",
                    ]
                    .iter()
                    .any(|root| {
                        s.strip_prefix(root).is_some_and(|tail| {
                            !tail.starts_with(|x: char| x.is_alphanumeric() || x == '-' || x == '_')
                        })
                    })))
        {
            return Some(LeakClass::LocalPath);
        }
        if [
            "session_id",
            "session-id",
            "session_key",
            "session-key",
            "thread_id",
            "thread-id",
            "conversation_id",
            "conversation-id",
            "--session",
            "papertiger_session",
            "antigravity_session_id",
            "agy_conversation_id",
            "claude_session_id",
            "codex_thread_id",
            "codex_session_id",
            "pi_session_id",
            "opencode_session_id",
            "cursor_session_id",
            "gemini_session_id",
        ]
        .iter()
        .any(|key| {
            s.strip_prefix(key).is_some_and(|t| {
                t.starts_with(|x: char| x.is_whitespace() || "=:".contains(x))
                    && !t
                        .trim_start_matches(|x: char| x.is_whitespace() || "=:".contains(x))
                        .is_empty()
            })
        }) || [
            "cli:",
            "claude-code:",
            "codex:",
            "pi:",
            "opencode:",
            "cursor:",
            "gemini-cli:",
            "antigravity:",
        ]
        .iter()
        .any(|key| {
            s.strip_prefix(key)
                .is_some_and(|t| t.starts_with(|x: char| !x.is_whitespace()))
        }) {
            return Some(LeakClass::SessionId);
        }
    }
    None
}
