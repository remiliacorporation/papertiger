//! Pure-Rust deterministic folds for Redtape GitHub multiplayer comments
//! (`btl-claim v1`, `btl-pin v1` with `replaces` chains, CI / `Task-Digest` receipts)
//! plus tolerant `RESULT ... END RESULT` and `Task-Digest:` trailer extraction.
//!
//! Mirrors `stack/redtape/scripts/claim-fold.ts`, `issue-pin.mjs`, and
//! `task-issue-settle.mjs` without spawning Node/Bun or mutating GitHub.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const TRUSTED_ASSOCIATIONS: &[&str] = &["OWNER", "MEMBER", "COLLABORATOR"];
const CLAIM_PREFIX: &str = "<!-- btl-claim v1 ";
const PIN_PREFIX: &str = "<!-- btl-pin v1 ";
const RECEIPT_PREFIX: &str = "<!-- task-receipt v1 ";
const RECEIPT_FAIL_PREFIX: &str = "<!-- task-receipt-fail v1 ";
const MARK_SUFFIX: &str = " -->";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueCommentRecord {
    pub id: i64,
    pub author: String,
    #[serde(default)]
    pub author_type: Option<String>,
    #[serde(default)]
    pub association: String,
    pub created_at: String,
    pub updated_at: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimHolder {
    pub claimer: String,
    pub author: String,
    pub comment_id: i64,
    pub last_activity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimProgress {
    pub id: i64,
    pub claimer: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimFold {
    pub holder: Option<ClaimHolder>,
    pub progress: Vec<ClaimProgress>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedtapePin {
    pub comment_id: i64,
    pub task: String,
    pub claim: i64,
    pub claimer: String,
    pub digest: String,
    pub base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedtapeReceipt {
    pub comment_id: i64,
    pub author: String,
    pub issue: i64,
    pub sha: String,
    pub digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_digest: Option<String>,
    pub passed: bool,
}

impl RedtapeReceipt {
    /// Returns true if the receipt's digest (or explicit `Task-Digest`) matches `expected`.
    pub fn matches_digest(&self, expected: &str) -> bool {
        self.digest.eq_ignore_ascii_case(expected)
            || self
                .task_digest
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(expected))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDigestTrailer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_ref: Option<String>,
    pub digest: String,
    pub valid: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultBlock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gaps: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
}

pub fn trusted_commenter(comment: &IssueCommentRecord, trusted_apps: &[String]) -> bool {
    if comment.author.is_empty() {
        return false;
    }
    if comment.author.ends_with("[bot]") {
        let is_bot_type = matches!(comment.author_type.as_deref(), None | Some("Bot"));
        return is_bot_type
            && trusted_apps
                .iter()
                .any(|slug| comment.author == format!("{slug}[bot]"));
    }
    if let Some(kind) = comment.author_type.as_deref()
        && kind != "User"
    {
        return false;
    }
    TRUSTED_ASSOCIATIONS.contains(&comment.association.as_str())
}

fn extract_unique_marker_json<'a>(body: &'a str, prefix: &str) -> Option<&'a str> {
    let start = body.find(prefix)?;
    if body[start + prefix.len()..].contains(prefix) {
        return None;
    }
    let rest = &body[start + prefix.len()..];
    let end = rest.find(MARK_SUFFIX)?;
    let inner = &rest[..end];
    if inner.contains('\n') || !inner.starts_with('{') || !inner.ends_with('}') {
        return None;
    }
    Some(inner)
}

fn is_unedited(c: &IssueCommentRecord) -> bool {
    !c.created_at.is_empty() && c.updated_at == c.created_at
}

pub fn fold_redtape_claims(
    task_number: i64,
    comments: &[IssueCommentRecord],
    trusted_apps: &[String],
) -> ClaimFold {
    let task_str = task_number.to_string();
    let mut ordered: Vec<&IssueCommentRecord> = comments.iter().collect();
    ordered.sort_by_key(|c| c.id);

    let mut holder: Option<ClaimHolder> = None;
    let mut progress = Vec::new();

    for comment in ordered {
        if !trusted_commenter(comment, trusted_apps) {
            continue;
        }
        let Some(raw_json) = extract_unique_marker_json(&comment.body, CLAIM_PREFIX) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
            continue;
        };
        if val.get("task").and_then(Value::as_str) != Some(task_str.as_str()) {
            continue;
        }
        let Some(op) = val.get("op").and_then(Value::as_str) else {
            continue;
        };
        let claimer = val.get("claimer").and_then(Value::as_str).unwrap_or("");
        let of_id = val.get("of").and_then(Value::as_i64);

        match op {
            "claim" if !claimer.is_empty() && holder.is_none() && is_unedited(comment) => {
                holder = Some(ClaimHolder {
                    claimer: claimer.to_string(),
                    author: comment.author.clone(),
                    comment_id: comment.id,
                    last_activity: comment.created_at.clone(),
                });
            }
            "release" => {
                if let Some(ref current) = holder
                    && current.claimer == claimer
                    && current.author == comment.author
                    && (of_id.is_none() || of_id == Some(current.comment_id))
                {
                    holder = None;
                }
            }
            "refuse" | "lapse" => {
                if let Some(ref current) = holder
                    && of_id == Some(current.comment_id)
                {
                    holder = None;
                }
            }
            "progress" => {
                if let Some(ref mut current) = holder
                    && current.claimer == claimer
                    && current.author == comment.author
                    && (of_id.is_none() || of_id == Some(current.comment_id))
                {
                    current.last_activity = comment.created_at.clone();
                    let text = comment
                        .body
                        .replace(&format!("{CLAIM_PREFIX}{raw_json}{MARK_SUFFIX}"), "")
                        .trim()
                        .to_string();
                    progress.push(ClaimProgress {
                        id: comment.id,
                        claimer: current.claimer.clone(),
                        text,
                    });
                }
            }
            _ => {}
        }
    }

    ClaimFold { holder, progress }
}

fn is_hex_len(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_replaces(val: &Value) -> Option<Option<i64>> {
    match val.get("replaces") {
        None | Some(Value::Null) => Some(None),
        Some(v) => v.as_i64().filter(|&id| id > 0).map(Some),
    }
}

pub fn fold_redtape_pin(
    task_ref: &str,
    expected_digest: &str,
    holder: &ClaimHolder,
    comments: &[IssueCommentRecord],
    trusted_apps: &[String],
) -> Option<RedtapePin> {
    let mut matches: Vec<&IssueCommentRecord> = comments
        .iter()
        .filter(|comment| {
            comment.id > holder.comment_id
                && comment.author == holder.author
                && trusted_commenter(comment, trusted_apps)
                && comment.body.contains(PIN_PREFIX)
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    matches.sort_by_key(|c| c.id);

    // Every pin in the chain must be unedited, strictly increasing in comment id, and form a
    // single linear `replaces` chain with no forks or unchained replacements.
    let mut head: Option<RedtapePin> = None;
    for comment in matches {
        if !is_unedited(comment) {
            return None;
        }
        let raw_json = extract_unique_marker_json(&comment.body, PIN_PREFIX)?;
        let val = serde_json::from_str::<Value>(raw_json).ok()?;
        let task = val.get("task").and_then(Value::as_str)?;
        let claim = val.get("claim").and_then(Value::as_i64)?;
        let claimer = val.get("claimer").and_then(Value::as_str)?;
        let digest = val.get("digest").and_then(Value::as_str)?;
        let base = val.get("base").and_then(Value::as_str)?;
        let replaces = parse_replaces(&val)?;
        if task != task_ref
            || claim != holder.comment_id
            || claimer != holder.claimer
            || !is_hex_len(digest, 64)
            || !is_hex_len(base, 40)
        {
            return None;
        }
        match &head {
            None => {
                if replaces.is_some() {
                    return None;
                }
            }
            Some(prev) => {
                if comment.id <= prev.comment_id || replaces != Some(prev.comment_id) {
                    return None;
                }
            }
        }
        head = Some(RedtapePin {
            comment_id: comment.id,
            task: task.to_string(),
            claim,
            claimer: claimer.to_string(),
            digest: digest.to_ascii_lowercase(),
            base: base.to_ascii_lowercase(),
            replaces,
        });
    }

    head.filter(|pin| pin.digest.eq_ignore_ascii_case(expected_digest))
}

fn parse_receipt_json(
    comment: &IssueCommentRecord,
    task_number: i64,
    val: &Value,
    default_passed: Option<bool>,
) -> Option<RedtapeReceipt> {
    let issue = val.get("issue").and_then(Value::as_i64)?;
    if issue != task_number {
        return None;
    }
    let sha = val
        .get("sha")
        .or_else(|| val.get("commit"))
        .or_else(|| val.get("pushed_sha"))
        .and_then(Value::as_str)?;
    if !is_hex_len(sha, 40) {
        return None;
    }
    let explicit_task_digest = val
        .get("task_digest")
        .or_else(|| val.get("taskDigest"))
        .and_then(Value::as_str)
        .filter(|d| is_hex_len(d, 64))
        .map(str::to_ascii_lowercase);
    let primary_digest = val
        .get("digest")
        .or_else(|| val.get("done_digest"))
        .or_else(|| val.get("doneDigest"))
        .and_then(Value::as_str)
        .filter(|d| is_hex_len(d, 64))
        .map(str::to_ascii_lowercase);
    let digest = primary_digest.or_else(|| explicit_task_digest.clone())?;
    let passed = val
        .get("passed")
        .and_then(Value::as_bool)
        .or(default_passed)?;
    Some(RedtapeReceipt {
        comment_id: comment.id,
        author: comment.author.clone(),
        issue,
        sha: sha.to_ascii_lowercase(),
        digest,
        task_digest: explicit_task_digest,
        passed,
    })
}

fn parse_issue_number_token(raw: &str) -> Option<i64> {
    let token = raw.trim().trim_matches('`').split_whitespace().next()?;
    let digits = token
        .rsplit_once('#')
        .map(|(_, n)| n)
        .unwrap_or(token)
        .trim_start_matches("issue-");
    digits.parse::<i64>().ok().filter(|&n| n > 0)
}

fn parse_trailer_receipt(
    comment: &IssueCommentRecord,
    task_number: i64,
    body: &str,
) -> Option<RedtapeReceipt> {
    let mut issue: Option<i64> = None;
    let mut sha: Option<String> = None;
    let mut digest: Option<String> = None;
    let mut passed: Option<bool> = None;

    for raw_line in body.lines() {
        let Some((key, value)) = split_kv_line(raw_line) else {
            continue;
        };
        let clean = strip_inline_wrappers(value);
        match key.as_str() {
            "task" | "issue" => {
                if let Some(n) = parse_issue_number_token(clean) {
                    issue = Some(n);
                }
            }
            "task-digest" | "digest" | "done-check-digest" => {
                let candidate = clean
                    .split_whitespace()
                    .last()
                    .map(strip_inline_wrappers)
                    .unwrap_or("");
                if is_hex_len(candidate, 64) {
                    digest = Some(candidate.to_ascii_lowercase());
                }
            }
            "sha" | "commit" | "head" | "pushed-sha" => {
                let candidate = clean.split_whitespace().next().unwrap_or("");
                if is_hex_len(candidate, 40) {
                    sha = Some(candidate.to_ascii_lowercase());
                }
            }
            "passed" => match clean.to_ascii_lowercase().as_str() {
                "true" | "yes" => passed = Some(true),
                "false" | "no" => passed = Some(false),
                _ => {}
            },
            "status" | "verdict" => match clean.to_ascii_lowercase().as_str() {
                "pass" | "passed" | "ok" | "success" => passed = Some(true),
                "fail" | "failed" | "error" => passed = Some(false),
                _ => {}
            },
            _ => {}
        }
    }

    let issue = issue?;
    if issue != task_number {
        return None;
    }
    let sha = sha?;
    let digest = digest?;
    let passed = passed?;
    Some(RedtapeReceipt {
        comment_id: comment.id,
        author: comment.author.clone(),
        issue,
        sha,
        task_digest: Some(digest.clone()),
        digest,
        passed,
    })
}

pub fn fold_redtape_receipt(
    task_number: i64,
    comments: &[IssueCommentRecord],
    trusted_apps: &[String],
) -> Option<RedtapeReceipt> {
    let mut ordered: Vec<&IssueCommentRecord> = comments.iter().collect();
    ordered.sort_by_key(|c| c.id);
    let mut found = None;
    for comment in ordered {
        let is_bot = comment.author.ends_with("[bot]")
            && matches!(comment.author_type.as_deref(), None | Some("Bot"));
        let allowed_bot = is_bot
            && (comment.author == "github-actions[bot]"
                || trusted_apps
                    .iter()
                    .any(|slug| comment.author == format!("{slug}[bot]")));
        if !allowed_bot {
            continue;
        }
        let body = comment.body.replace("\r\n", "\n");

        // 1. Canonical fenced JSON receipt (`task-issue-settle.mjs`)
        let parsed = body
            .find("```json\n")
            .and_then(|start| {
                let rest = &body[start + "```json\n".len()..];
                let end = rest.find("\n```")?;
                let val = serde_json::from_str::<Value>(&rest[..end]).ok()?;
                parse_receipt_json(comment, task_number, &val, None)
            })
            // 2. HTML receipt marker (`<!-- task-receipt v1 ... -->` / `task-receipt-fail v1`)
            .or_else(|| {
                extract_unique_marker_json(&body, RECEIPT_PREFIX)
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|val| parse_receipt_json(comment, task_number, &val, None))
            })
            .or_else(|| {
                extract_unique_marker_json(&body, RECEIPT_FAIL_PREFIX)
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|val| parse_receipt_json(comment, task_number, &val, Some(false)))
            })
            // 3. Trailer-based `Task-Digest:` CI receipt comment
            .or_else(|| parse_trailer_receipt(comment, task_number, &body));

        if let Some(rec) = parsed {
            found = Some(rec);
        }
    }
    found
}

fn strip_html_comments_for_parse(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        if let Some(end) = after.find("-->") {
            rest = &after[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn strip_inline_wrappers(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        if let Some(inner) = s.strip_prefix('`').and_then(|v| v.strip_suffix('`')) {
            s = inner.trim();
        } else if let Some(inner) = s.strip_prefix("**").and_then(|v| v.strip_suffix("**")) {
            s = inner.trim();
        } else if let Some(inner) = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            s = inner.trim();
        } else {
            break;
        }
    }
    s
}

fn normalize_block_sentinel(line: &str) -> String {
    let mut s = line.trim();
    while let Some(rest) = s
        .strip_prefix('>')
        .or_else(|| s.strip_prefix('#'))
        .or_else(|| s.strip_prefix("- "))
        .or_else(|| s.strip_prefix("* "))
    {
        s = rest.trim();
    }
    s = s.trim_end_matches(':').trim();
    s = strip_inline_wrappers(s);
    s = s.trim_end_matches(':').trim();
    let mut normalized = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() || ch == '_' || ch == '-' {
            if !prev_space && !normalized.is_empty() {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            normalized.push(ch.to_ascii_uppercase());
            prev_space = false;
        }
    }
    normalized.trim().to_owned()
}

fn normalize_kv_key(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '*' | '_' | '`' | '"'));
    let mut out = String::with_capacity(cleaned.len());
    let mut prev_dash = false;
    for ch in cleaned.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_owned()
}

fn split_kv_line(raw_line: &str) -> Option<(String, &str)> {
    let mut line = raw_line.trim();
    if line.is_empty() || line.starts_with("```") || line.starts_with("~~~") {
        return None;
    }
    while let Some(rest) = line
        .strip_prefix('>')
        .or_else(|| line.strip_prefix("- "))
        .or_else(|| line.strip_prefix("* "))
    {
        line = rest.trim_start();
    }
    let sep = line.find(':').or_else(|| line.find('='))?;
    let key = normalize_kv_key(&line[..sep]);
    if key.is_empty() {
        return None;
    }
    let val = line[sep + 1..].trim_start_matches(['*', '_']).trim();
    Some((key, val))
}

/// Extract all tolerant `RESULT ... END RESULT` blocks from free-form text (PR bodies or logs).
///
/// Tolerates CRLF/LF, surrounding Markdown code fences, headings/bold wrappers (`**RESULT**`,
/// `## RESULT`), case variations, bulleted/quoted key-value lines, and underscore/hyphen aliases.
pub fn parse_result_blocks(text: &str) -> Vec<ResultBlock> {
    let cleaned = strip_html_comments_for_parse(&text.replace("\r\n", "\n"));
    let mut blocks = Vec::new();
    let mut current: Option<ResultBlock> = None;

    for raw_line in cleaned.lines() {
        let sentinel = normalize_block_sentinel(raw_line);
        if sentinel == "RESULT" {
            current = Some(ResultBlock::default());
            continue;
        }
        if sentinel == "END RESULT" {
            if let Some(block) = current.take()
                && !block.fields.is_empty()
            {
                blocks.push(block);
            }
            continue;
        }
        let Some(block) = current.as_mut() else {
            continue;
        };
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("```")
            || trimmed.starts_with("~~~")
            || trimmed.chars().all(|c| c == '-')
        {
            continue;
        }
        let Some((key, val_raw)) = split_kv_line(raw_line) else {
            continue;
        };
        let val = strip_inline_wrappers(val_raw);
        if val.is_empty() {
            continue;
        }
        block.fields.insert(key.clone(), val.to_owned());
        match key.as_str() {
            "status" | "outcome" | "verdict" => block.status = Some(val.to_ascii_lowercase()),
            "base" | "base-sha" => block.base = Some(val.to_owned()),
            "head" | "head-sha" | "commit" => block.head = Some(val.to_owned()),
            "task" | "issue" => block.task = Some(val.to_owned()),
            "task-digest" | "digest" | "done-check-digest" => {
                let normalized = if is_hex_len(val, 64) {
                    val.to_ascii_lowercase()
                } else {
                    val.to_owned()
                };
                block.task_digest = Some(normalized);
            }
            "pr" | "pull-request" | "url" => block.pr = Some(val.to_owned()),
            "check" | "checks" | "verification" => block.checks.push(val.to_owned()),
            "gap" | "gaps" | "limits" | "unverified" => block.gaps = Some(val.to_owned()),
            _ => {}
        }
    }

    blocks
}

/// Parse the last valid `RESULT ... END RESULT` block from text (prefers final agent summary
/// when an earlier example block appeared in a prompt or quoted description).
pub fn parse_result_block(text: &str) -> Option<ResultBlock> {
    parse_result_blocks(text).pop()
}

/// Extract `Task-Digest:` trailers from a PR body or commit message (outside HTML comments).
///
/// Accepts both bare `Task-Digest: <64-hex>` and task-scoped `Task-Digest: #<n> <64-hex>` /
/// `Task-Digest: owner/repo#<n> <64-hex>` lines (with optional Markdown quoting/bold/backticks).
pub fn extract_task_digests(body: &str) -> Vec<TaskDigestTrailer> {
    let cleaned = strip_html_comments_for_parse(&body.replace("\r\n", "\n"));
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut in_result = false;
    for raw_line in cleaned.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let sentinel = normalize_block_sentinel(raw_line);
        if sentinel == "RESULT" {
            in_result = true;
            continue;
        }
        if sentinel == "END RESULT" {
            in_result = false;
            continue;
        }
        if in_result {
            continue;
        }
        let Some((key, val_raw)) = split_kv_line(raw_line) else {
            continue;
        };
        if key != "task-digest" {
            continue;
        }
        let val = strip_inline_wrappers(val_raw);
        if val.is_empty() {
            continue;
        }
        let parts: Vec<&str> = val.split_whitespace().collect();
        let (task_ref, raw_digest) = match parts.as_slice() {
            [only] => (None, strip_inline_wrappers(only)),
            [first, second, ..] => (
                Some(strip_inline_wrappers(first).to_owned()),
                strip_inline_wrappers(second),
            ),
            [] => continue,
        };
        let valid = is_hex_len(raw_digest, 64);
        out.push(TaskDigestTrailer {
            task_ref,
            digest: if valid {
                raw_digest.to_ascii_lowercase()
            } else {
                raw_digest.to_owned()
            },
            valid,
        });
    }
    out
}
