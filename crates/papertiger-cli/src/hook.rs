//! Native Rust SessionStart hook (`papertiger hook session-start`).
//!
//! Zero Node.js dependency, proper UTF-8 percent-decoding of Windows/POSIX `file://` URIs,
//! zero-subprocess authority discovery, and strictly bounded <=120-token delimited output.

use std::fmt::Write as _;
use std::io::Read;
use std::path::PathBuf;

use papertiger_core::PtResult;
use papertiger_git::resolve_authority;
use papertiger_ops::{AppContext, Command, Outcome, SessionOverrides, execute, resolve_session};
use serde_json::{Value, json};

pub fn run_session_start(mut stdin: impl Read, target: &str) -> PtResult<String> {
    let mut raw = String::new();
    let _ = stdin.read_to_string(&mut raw);
    let input: Value = serde_json::from_str(raw.trim()).unwrap_or_else(|_| json!({}));

    // Ignore non-SessionStart events cleanly for both Antigravity (`hookEventName`)
    // and Claude Code (`hook_event_name`).
    let event_name = input
        .get("hookEventName")
        .or_else(|| input.get("hook_event_name"))
        .and_then(Value::as_str);
    if let Some(ev) = event_name
        && ev != "SessionStart"
    {
        return Ok(empty_output(target));
    }

    let raw_cwd = input
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            input
                .get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
        })
        .or_else(|| {
            input
                .get("workspace_roots")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
        });

    let cwd = match raw_cwd {
        Some(s) => decode_workspace_path(s),
        None => match std::env::current_dir() {
            Ok(d) => d,
            Err(_) => return Ok(empty_output(target)),
        },
    };

    if !cwd.exists() {
        return Ok(empty_output(target));
    }

    let auth = resolve_authority(&cwd, None, None);
    if !auth.exists {
        return Ok(empty_output(target));
    }

    let ctx = AppContext {
        cwd,
        explicit_db: Some(auth.db_path.clone()),
        explicit_project_root: Some(auth.project_root.clone()),
        session: resolve_session(&SessionOverrides::default()),
    };

    let Ok(Outcome::Orient(snap)) = execute(
        &ctx,
        Command::Orient {
            plan: None,
            limit: 4,
        },
    ) else {
        return Ok(empty_output(target));
    };

    let mut body = String::new();
    let _ = writeln!(body, "<papertiger-state>");
    let _ = writeln!(
        body,
        "authority: {} | head: @{} | conflicts: {}",
        auth.db_path.display(),
        snap.head_event_id,
        snap.conflicts
    );
    if !snap.mine.is_empty() {
        let active: Vec<String> = snap
            .mine
            .iter()
            .take(3)
            .map(|t| format!("{} {}", t.handle, truncate(&t.title, 48)))
            .collect();
        let _ = writeln!(body, "active: {}", active.join(" ; "));
    }
    if !snap.ready.is_empty() {
        let ready: Vec<String> = snap
            .ready
            .iter()
            .take(4)
            .map(|t| {
                let u = if t.unlocks > 0 {
                    format!("(+{})", t.unlocks)
                } else {
                    String::new()
                };
                format!("{}{u} {}", t.handle, truncate(&t.title, 44))
            })
            .collect();
        let _ = writeln!(body, "ready: {}", ready.join(" ; "));
    }
    let _ = write!(body, "</papertiger-state>");

    match target {
        "plain" => Ok(body),
        "claude" => Ok(json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": body
            }
        })
        .to_string()),
        _ => Ok(json!({
            "injectSteps": [{
                "systemMessage": {
                    "systemMessage": body
                }
            }]
        })
        .to_string()),
    }
}

/// Properly percent-decode `file://` URIs (including Windows drive letters and spaces `%20`).
pub(crate) fn decode_workspace_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("file://") else {
        return PathBuf::from(trimmed);
    };
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    let decoded = percent_decode_utf8(path_part);
    // On Windows, `file:///C:/Users/My%20Repo` decodes to `/C:/Users/My Repo` -> strip leading `/`
    let clean = if cfg!(windows)
        && decoded.starts_with('/')
        && decoded.as_bytes().get(2) == Some(&b':')
        && decoded
            .as_bytes()
            .get(1)
            .is_some_and(u8::is_ascii_alphabetic)
    {
        &decoded[1..]
    } else {
        decoded.as_str()
    };
    PathBuf::from(clean)
}

fn percent_decode_utf8(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn truncate(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

fn empty_output(target: &str) -> String {
    if target == "plain" {
        String::new()
    } else {
        "{}".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_encoded_file_uri() {
        let p = decode_workspace_path("file:///C:/Users/My%20Name/papertiger%20v2");
        let s = p.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            assert_eq!(s, "C:/Users/My Name/papertiger v2");
        } else {
            assert_eq!(s, "/C:/Users/My Name/papertiger v2");
        }
    }

    #[test]
    fn ignores_non_session_start_for_antigravity_and_claude() {
        let agy = run_session_start(
            br#"{"hookEventName":"PreToolUse","cwd":"."}"#.as_slice(),
            "antigravity",
        )
        .unwrap();
        assert_eq!(agy, "{}");

        let claude = run_session_start(
            br#"{"hook_event_name":"PreToolUse","cwd":"."}"#.as_slice(),
            "claude",
        )
        .unwrap();
        assert_eq!(claude, "{}");

        let plain = run_session_start(
            br#"{"hook_event_name":"PreToolUse","cwd":"."}"#.as_slice(),
            "plain",
        )
        .unwrap();
        assert_eq!(plain, "");
    }

    #[test]
    fn returns_empty_outside_papertiger_authority() {
        let tmp = std::env::temp_dir().join(format!("pt-hook-noauth-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let payload = json!({"hook_event_name": "SessionStart", "cwd": tmp}).to_string();

        assert_eq!(
            run_session_start(payload.as_bytes(), "claude").unwrap(),
            "{}"
        );
        assert_eq!(run_session_start(payload.as_bytes(), "plain").unwrap(), "");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
