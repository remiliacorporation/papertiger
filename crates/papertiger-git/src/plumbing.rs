//! Local Git plumbing invoked directly via `std::process::Command::new("git")`
//! with zero shell interpolation and zero native libgit2 dependency.

use std::path::Path;
use std::process::Command;

use papertiger_core::{PtError, PtResult};

fn run_git(repo_dir: &Path, args: &[&str]) -> PtResult<String> {
    let output = Command::new("git")
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("-C")
        .arg(repo_dir)
        .args(args)
        .output()
        .map_err(|e| PtError::external(format!("failed to execute git: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(PtError::external(format!(
            "git {} failed: {}",
            args.join(" "),
            if stderr.is_empty() {
                "non-zero exit".to_owned()
            } else {
                stderr
            }
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Return the current 40-char lowercase HEAD commit OID if inside a Git repo with commits.
pub fn current_head(repo_dir: &Path) -> Option<String> {
    let out = run_git(repo_dir, &["rev-parse", "--verify", "HEAD"]).ok()?;
    let lower = out.to_ascii_lowercase();
    (lower.len() == 40 && lower.bytes().all(|b| b.is_ascii_hexdigit())).then_some(lower)
}

/// Resolve a Git revision (e.g. `HEAD`, `main`, short SHA) to an immutable 40-char commit OID.
pub fn resolve_rev(repo_dir: &Path, rev: &str) -> PtResult<String> {
    let trimmed = rev.trim();
    if trimmed.is_empty() {
        return Err(PtError::invalid("Git revision must not be empty"));
    }
    let target = format!("{trimmed}^{{commit}}");
    let out = run_git(repo_dir, &["rev-parse", "--verify", &target])?;
    let lower = out.to_ascii_lowercase();
    if lower.len() != 40 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PtError::external(format!(
            "git rev-parse returned unexpected commit OID '{out}'"
        )));
    }
    Ok(lower)
}

/// Resolve either a single revision (`HEAD`, short hash) or a range (`HEAD~3..HEAD`)
/// into a non-empty list of immutable 40-char commit OIDs.
pub fn resolve_commit_spec(repo_dir: &Path, spec: &str) -> PtResult<Vec<String>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(PtError::invalid("commit specification must not be empty"));
    }
    if trimmed.contains("..") {
        let out = run_git(repo_dir, &["rev-list", "--reverse", trimmed])?;
        let commits: Vec<String> = out
            .lines()
            .map(str::trim)
            .filter(|l| l.len() == 40 && l.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|l| l.to_ascii_lowercase())
            .collect();
        if commits.is_empty() {
            return Err(PtError::not_found(format!(
                "commit range '{trimmed}' resolved to zero commits"
            )));
        }
        return Ok(commits);
    }
    // If already a 40-char hex hash and outside Git, allow returning as-is if git fails?
    // Fail closed inside a Git repo: verify it resolves via git rev-parse.
    Ok(vec![resolve_rev(repo_dir, trimmed)?])
}

/// Check whether a commit object exists in the repository.
pub fn commit_exists(repo_dir: &Path, oid: &str) -> Option<bool> {
    let clean = oid.trim();
    if clean.is_empty() {
        return Some(false);
    }
    let output = Command::new("git")
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("-C")
        .arg(repo_dir)
        .args(["cat-file", "-e", &format!("{clean}^{{commit}}")])
        .output()
        .ok()?;
    Some(output.status.success())
}

/// List repository-relative paths changed between `base_commit` and `HEAD`.
pub fn diff_changed_paths(repo_dir: &Path, base_commit: &str) -> Option<Vec<String>> {
    let range = format!("{}..HEAD", base_commit.trim());
    let out = run_git(repo_dir, &["diff", "--name-only", &range]).ok()?;
    Some(
        out.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| l.replace('\\', "/"))
            .collect(),
    )
}

/// Parse `origin` remote URL into a canonical GitHub `owner/repo` slug if hosted on GitHub.
pub fn detect_github_repo(repo_dir: &Path) -> Option<String> {
    let url = run_git(repo_dir, &["remote", "get-url", "origin"]).ok()?;
    parse_github_slug(&url)
}

pub fn parse_github_slug(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let rest = if let Some(r) = trimmed.strip_prefix("https://github.com/") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://github.com/") {
        r
    } else if let Some(r) = trimmed.strip_prefix("git@github.com:") {
        r
    } else {
        trimmed.strip_prefix("ssh://git@github.com/")?
    };
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// Best-effort canonical repository name for `commit_associations.repository`.
pub fn repository_name(repo_dir: &Path) -> String {
    if let Some(slug) = detect_github_repo(repo_dir)
        && let Some((_, repo)) = slug.split_once('/')
    {
        return repo.to_owned();
    }
    repo_dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("repo")
        .to_owned()
}
