//! Pure-Rust deterministic folds for Redtape GitHub multiplayer comments
//! (`btl-claim v1`, `btl-pin v1`, and merged CI task receipts).
//!
//! Mirrors `stack/redtape/scripts/claim-fold.ts`, `issue-pin.mjs`, and
//! `task-issue-settle.mjs` without spawning Node/Bun or mutating GitHub.

use serde::{Deserialize, Serialize};
use serde_json::Value;

const TRUSTED_ASSOCIATIONS: &[&str] = &["OWNER", "MEMBER", "COLLABORATOR"];
const CLAIM_PREFIX: &str = "<!-- btl-claim v1 ";
const PIN_PREFIX: &str = "<!-- btl-pin v1 ";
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedtapeReceipt {
    pub comment_id: i64,
    pub author: String,
    pub issue: i64,
    pub sha: String,
    pub digest: String,
    pub passed: bool,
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

pub fn fold_redtape_pin(
    task_ref: &str,
    expected_digest: &str,
    holder: &ClaimHolder,
    comments: &[IssueCommentRecord],
    trusted_apps: &[String],
) -> Option<RedtapePin> {
    let mut matches = Vec::new();
    for comment in comments {
        if comment.id <= holder.comment_id
            || comment.author != holder.author
            || !trusted_commenter(comment, trusted_apps)
            || !comment.body.contains(PIN_PREFIX)
        {
            continue;
        }
        matches.push(comment);
    }
    if matches.len() != 1 {
        return None;
    }
    let comment = matches[0];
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
    if task != task_ref
        || claim != holder.comment_id
        || claimer != holder.claimer
        || digest != expected_digest
        || base.len() != 40
        || !base.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(RedtapePin {
        comment_id: comment.id,
        task: task.to_string(),
        claim,
        claimer: claimer.to_string(),
        digest: digest.to_string(),
        base: base.to_string(),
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
        let Some(start) = body.find("```json\n") else {
            continue;
        };
        let rest = &body[start + "```json\n".len()..];
        let Some(end) = rest.find("\n```") else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&rest[..end]) else {
            continue;
        };
        let issue = val.get("issue").and_then(Value::as_i64);
        let sha = val.get("sha").and_then(Value::as_str);
        let digest = val.get("digest").and_then(Value::as_str);
        let passed = val.get("passed").and_then(Value::as_bool);
        if let (Some(issue), Some(sha), Some(digest), Some(passed)) = (issue, sha, digest, passed)
            && issue == task_number
            && sha.len() == 40
            && sha.bytes().all(|b| b.is_ascii_hexdigit())
        {
            found = Some(RedtapeReceipt {
                comment_id: comment.id,
                author: comment.author.clone(),
                issue,
                sha: sha.to_string(),
                digest: digest.to_string(),
                passed,
            });
        }
    }
    found
}
