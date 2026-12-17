//! REST pull inventory, immutable file pairs and exact-SHA check evidence.
use crate::transport::{
    GhCliTransport, GhRunner, malformed, nullable, positive, sha, state, text, timestamp,
};
use papertiger_core::{IssueState, PtError, PtResult, RepoRef, RepoSlug, parse_rfc3339};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Ref {
    pub repo: Option<RepoRef>,
    pub name: String,
    pub sha: String,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PullSummary {
    pub number: i64,
    pub id: i64,
    pub url: String,
    pub state: IssueState,
    pub draft: bool,
    pub author: String,
    pub merged_at: Option<String>,
    pub updated_at: String,
    pub base: Ref,
    pub head: Ref,
    #[serde(skip)]
    pub body: String,
    pub title: String,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PullDetail {
    pub pull: PullSummary,
    pub merge_oid: Option<String>,
    pub changed_files: usize,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangedFile {
    pub filename: String,
    pub previous_filename: Option<String>,
    pub status: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct Review {
    pub id: i64,
    pub commit: String,
    pub user: String,
    pub state: String,
}
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Passed,
    Pending,
    Failed,
    Unknown,
}
#[derive(Clone, Debug, Serialize)]
pub struct Run {
    pub id: i64,
    pub context: String,
    pub app_id: Option<i64>,
    pub status_creator: Option<String>,
    pub attempt: Option<i64>,
    pub at: Option<String>,
    pub conclusion: Option<String>,
    pub verdict: Verdict,
    pub url: Option<String>,
}
#[derive(Clone, Debug, Serialize, Default)]
pub struct CheckEvidence {
    pub sha: String,
    pub runs: Vec<Run>,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Requirement {
    pub context: String,
    pub app_id: Option<i64>,
}
impl Requirement {
    pub fn parse(raw: &str) -> PtResult<Self> {
        let bad = || PtError::invalid("required producer must be CONTEXT or CONTEXT@APP_ID");
        let (name, app_id) = if let Some((name, id)) = raw.rsplit_once('@') {
            (
                name,
                Some(id.parse::<i64>().ok().filter(|n| *n > 0).ok_or_else(bad)?),
            )
        } else {
            (raw, None)
        };
        if name.trim().is_empty() || name.trim() != name || name.chars().any(char::is_control) {
            return Err(bad());
        }
        Ok(Self {
            context: name.into(),
            app_id,
        })
    }
}
#[derive(Debug, Default, Clone, Serialize)]
pub struct CheckPolicy {
    pub required: BTreeSet<Requirement>,
}
#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub verdict: Verdict,
    pub evidence: CheckEvidence,
    pub required: BTreeSet<Requirement>,
    pub gaps: Vec<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct QueuedRun {
    pub id: i64,
    pub name: String,
    pub run_number: i64,
    pub branch: Option<String>,
    pub created_at: String,
    pub url: Option<String>,
}

pub trait PullReads {
    fn request_count(&self) -> usize;
    fn list_pulls(&self, repo: &str, state: &str) -> PtResult<Vec<PullSummary>>;
    fn fetch_pull(&self, repo: &str, number: i64) -> PtResult<PullDetail>;
    fn pull_files(&self, repo: &str, number: i64) -> PtResult<Vec<ChangedFile>>;
    fn reviews(&self, repo: &str, number: i64) -> PtResult<Vec<Review>>;
    fn checks(&self, repo: &str, oid: &str) -> PtResult<CheckEvidence>;
    fn requirements(&self, repo: &str, branch: &str) -> PtResult<CheckPolicy>;
    fn queued_runs(&self, _repo: &str) -> PtResult<(usize, Vec<QueuedRun>)> {
        Ok((0, Vec::new()))
    }
}
fn pull_ref(v: &Value) -> PtResult<Ref> {
    let repo = match v.get("repo").ok_or_else(malformed)? {
        Value::Null => None,
        data => {
            let full_name = text(data, "full_name")?;
            RepoSlug::parse(full_name).map_err(|_| malformed())?;
            Some(RepoRef {
                id: positive(data, "id")?,
                full_name: full_name.into(),
            })
        }
    };
    Ok(Ref {
        repo,
        name: text(v, "ref")?.into(),
        sha: sha(v, "sha")?,
    })
}
fn pull(v: &Value, repo: &RepoRef) -> PtResult<PullSummary> {
    let base = pull_ref(&v["base"])?;
    let head = pull_ref(&v["head"])?;
    let number = positive(v, "number")?;
    let url = text(v, "html_url")?;
    if base.repo.as_ref() != Some(repo)
        || url != format!("https://github.com/{}/pull/{number}", repo.full_name)
    {
        return Err(malformed());
    }
    let state = state(v)?;
    let merged_at = nullable(v, "merged_at")?;
    if let Some(t) = &merged_at {
        parse_rfc3339(t).map_err(|_| malformed())?;
        if state == IssueState::Open {
            return Err(malformed());
        }
    }
    Ok(PullSummary {
        number,
        id: positive(v, "id")?,
        url: url.into(),
        state,
        draft: v["draft"].as_bool().ok_or_else(malformed)?,
        author: text(&v["user"], "login")?.into(),
        merged_at,
        updated_at: timestamp(v, "updated_at")?,
        base,
        head,
        body: nullable(v, "body")?.unwrap_or_default(),
        title: text(v, "title")?.into(),
    })
}
fn pull_path(repo: &str, number: i64) -> PtResult<String> {
    RepoSlug::parse(repo)?;
    if number <= 0 {
        return Err(PtError::invalid("positive PR number required"));
    }
    Ok(format!("repos/{repo}/pulls/{number}"))
}
fn encode_branch(branch: &str) -> PtResult<String> {
    if branch.is_empty()
        || branch.starts_with(['-', '/'])
        || branch.contains("..")
        || branch.ends_with('/')
        || branch
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
    {
        return Err(PtError::invalid("invalid branch"));
    }
    Ok(branch
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect())
}
fn required(v: &Value, app: &str) -> PtResult<Requirement> {
    let app_id = match v.get(app) {
        None | Some(Value::Null) => None,
        Some(a) => match a.as_i64() {
            Some(-1) => None,
            Some(n) if n > 0 => Some(n),
            _ => return Err(malformed()),
        },
    };
    Ok(Requirement {
        context: text(v, "context")?.into(),
        app_id,
    })
}
fn collect_named(pages: Vec<Value>, name: &str, oid: &str) -> PtResult<Vec<Value>> {
    let mut total = None;
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    for page in pages {
        if name == "statuses" && sha(&page, "sha")? != oid {
            return Err(PtError::external("wrong combined status SHA"));
        }
        let count = page["total_count"].as_u64().ok_or_else(malformed)?;
        if total.replace(count).is_some_and(|old| old != count) {
            return Err(malformed());
        }
        for row in page[name].as_array().ok_or_else(malformed)? {
            if !seen.insert(positive(row, "id")?)
                || (name == "check_runs" && sha(row, "head_sha")? != oid)
            {
                return Err(PtError::external("duplicate or stale check evidence"));
            }
            rows.push(row.clone());
        }
    }
    if total != Some(rows.len() as u64) {
        return Err(PtError::external("incomplete status or check pages"));
    }
    Ok(rows)
}
impl<R: GhRunner> PullReads for GhCliTransport<R> {
    fn request_count(&self) -> usize {
        self.requests.get()
    }
    fn list_pulls(&self, repo: &str, filter: &str) -> PtResult<Vec<PullSummary>> {
        let key = self.cached(repo)?.key;
        let rows: Vec<Value> = match filter {
            "open" => self.rows(&format!("repos/{repo}/pulls?state=open"))?,
            "closed" => {
                // Single newest page (50 most recently updated closed PRs) so swoop stays O(1)
                // even on repositories with thousands of historical PRs.
                let v: Value = self.get(&format!(
                    "repos/{repo}/pulls?state=closed&sort=updated&direction=desc&per_page=50"
                ))?;
                match v {
                    Value::Array(items) => items,
                    _ => return Err(malformed()),
                }
            }
            _ => return Err(PtError::invalid("invalid PR filter")),
        };
        let mut ids = BTreeSet::new();
        let mut pulls = BTreeMap::new();
        for row in rows {
            let item = pull(&row, &key)?;
            if item.state.as_str() != filter
                || !ids.insert(item.id)
                || pulls.insert(item.number, item).is_some()
            {
                return Err(PtError::external("moving or duplicate PR inventory"));
            }
        }
        Ok(pulls.into_values().collect())
    }
    fn fetch_pull(&self, repo: &str, number: i64) -> PtResult<PullDetail> {
        let path = pull_path(repo, number)?;
        let key = self.cached(repo)?.key;
        let v: Value = self.get(&path)?;
        let pull = pull(&v, &key)?;
        if pull.number != number || v["merged"].as_bool() != Some(pull.merged_at.is_some()) {
            return Err(malformed());
        }
        let merge_oid = if pull.merged_at.is_some() {
            Some(sha(&v, "merge_commit_sha")?)
        } else {
            None
        };
        Ok(PullDetail {
            pull,
            merge_oid,
            changed_files: v["changed_files"].as_u64().ok_or_else(malformed)? as usize,
        })
    }
    fn pull_files(&self, repo: &str, number: i64) -> PtResult<Vec<ChangedFile>> {
        let path = pull_path(repo, number)?;
        let mut files = BTreeMap::new();
        for v in self.rows(&format!("{path}/files"))? {
            let filename = text(&v, "filename")?.to_owned();
            let status = text(&v, "status")?.to_owned();
            let previous_filename = if v.get("previous_filename").is_some() {
                Some(text(&v, "previous_filename")?.into())
            } else {
                None
            };
            if (status == "renamed" && previous_filename.is_none())
                || files
                    .insert(
                        filename.clone(),
                        ChangedFile {
                            filename,
                            status,
                            previous_filename,
                        },
                    )
                    .is_some()
            {
                return Err(malformed());
            }
        }
        Ok(files.into_values().collect())
    }
    fn reviews(&self, repo: &str, number: i64) -> PtResult<Vec<Review>> {
        let path = pull_path(repo, number)?;
        let mut rows = BTreeMap::new();
        for v in self.rows(&format!("{path}/reviews"))? {
            let id = positive(&v, "id")?;
            if rows
                .insert(
                    id,
                    Review {
                        id,
                        commit: sha(&v, "commit_id")?,
                        user: text(&v["user"], "login")?.into(),
                        state: text(&v, "state")?.into(),
                    },
                )
                .is_some()
            {
                return Err(malformed());
            }
        }
        Ok(rows.into_values().collect())
    }
    fn checks(&self, repo: &str, oid: &str) -> PtResult<CheckEvidence> {
        RepoSlug::parse(repo)?;
        if oid.len() != 40 || !oid.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(PtError::invalid("exact commit SHA required"));
        }
        let root = format!("repos/{repo}/commits/{oid}");
        let mut runs = Vec::new();
        for v in collect_named(self.pages(&format!("{root}/status"))?, "statuses", oid)? {
            let result = text(&v, "state")?;
            let verdict = match result {
                "success" => Verdict::Passed,
                "pending" => Verdict::Pending,
                "error" | "failure" => Verdict::Failed,
                _ => Verdict::Unknown,
            };
            runs.push(Run {
                id: positive(&v, "id")?,
                context: text(&v, "context")?.into(),
                app_id: None,
                status_creator: Some(text(&v["creator"], "login")?.into()),
                attempt: None,
                at: Some(timestamp(&v, "updated_at")?),
                conclusion: Some(result.into()),
                verdict,
                url: nullable(&v, "target_url")?,
            });
        }
        for v in collect_named(
            self.pages(&format!("{root}/check-runs?filter=all"))?,
            "check_runs",
            oid,
        )? {
            let conclusion = nullable(&v, "conclusion")?;
            let verdict = match (text(&v, "status")?, conclusion.as_deref()) {
                ("completed", Some("success")) => Verdict::Passed,
                (
                    "completed",
                    Some(
                        "failure" | "cancelled" | "timed_out" | "action_required"
                        | "startup_failure" | "stale",
                    ),
                ) => Verdict::Failed,
                ("in_progress" | "queued" | "pending" | "requested" | "waiting", None) => {
                    Verdict::Pending
                }
                _ => Verdict::Unknown,
            };
            let at = nullable(&v, "started_at")?;
            if let Some(t) = &at {
                parse_rfc3339(t).map_err(|_| malformed())?;
            }
            let attempt = if v.get("run_attempt").is_some() {
                Some(positive(&v, "run_attempt")?)
            } else {
                None
            };
            runs.push(Run {
                id: positive(&v, "id")?,
                context: text(&v, "name")?.into(),
                app_id: Some(positive(&v["app"], "id")?),
                status_creator: None,
                attempt,
                at,
                conclusion,
                verdict,
                url: nullable(&v, "details_url")?,
            });
        }
        Ok(CheckEvidence {
            sha: oid.into(),
            runs,
        })
    }
    fn requirements(&self, repo: &str, branch: &str) -> PtResult<CheckPolicy> {
        RepoSlug::parse(repo)?;
        let branch = encode_branch(branch)?;
        let classic = self.get::<Value>(&format!(
            "repos/{repo}/branches/{branch}/protection/required_status_checks"
        ));
        let rules = self.rows(&format!("repos/{repo}/rules/branches/{branch}"));
        let classic = classic?;
        let mut checks = BTreeSet::new();
        for item in classic["checks"].as_array().ok_or_else(malformed)? {
            checks.insert(required(item, "app_id")?);
        }
        for item in classic["contexts"].as_array().ok_or_else(malformed)? {
            let context = item.as_str().ok_or_else(malformed)?;
            if !checks.iter().any(|r| r.context == context) {
                checks.insert(Requirement {
                    context: context.into(),
                    app_id: None,
                });
            }
        }
        for rule in rules? {
            match text(&rule, "type")? {
                "required_status_checks" => {
                    for item in rule["parameters"]["required_status_checks"]
                        .as_array()
                        .ok_or_else(malformed)?
                    {
                        checks.insert(required(item, "integration_id")?);
                    }
                }
                "pull_request"
                | "deletion"
                | "creation"
                | "update"
                | "non_fast_forward"
                | "required_linear_history"
                | "required_signatures" => {}
                _ => return Err(PtError::external("unsupported effective rule")),
            }
        }
        Ok(CheckPolicy { required: checks })
    }
    fn queued_runs(&self, repo: &str) -> PtResult<(usize, Vec<QueuedRun>)> {
        RepoSlug::parse(repo)?;
        let body = self.get::<Value>(&format!(
            "repos/{repo}/actions/runs?status=queued&per_page=30"
        ))?;
        let total = body["total_count"].as_u64().ok_or_else(malformed)? as usize;
        let mut out = Vec::new();
        for item in body["workflow_runs"].as_array().ok_or_else(malformed)? {
            out.push(QueuedRun {
                id: positive(item, "id")?,
                name: text(item, "name")?.into(),
                run_number: positive(item, "run_number")?,
                branch: nullable(item, "head_branch")?,
                created_at: timestamp(item, "created_at")?,
                url: nullable(item, "html_url")?,
            });
        }
        Ok((total, out))
    }
}

/// A status creator never satisfies an app-qualified requirement. Evaluate the latest attempt
/// independently for every producer, never a combined roll-up or an earlier green rerun.
pub fn evaluate(
    oid: &str,
    evidence: PtResult<CheckEvidence>,
    policy: PtResult<CheckPolicy>,
    extra: &[Requirement],
) -> CheckReport {
    let mut gaps = Vec::new();
    let mut required = match policy {
        Ok(p) => p.required,
        Err(_) => {
            gaps.push("required check policy unavailable or unsupported".into());
            BTreeSet::new()
        }
    };
    required.extend(extra.iter().cloned());
    let evidence = match evidence {
        Ok(e) if e.sha == oid => e,
        _ => {
            gaps.push("incomplete or stale check evidence".into());
            CheckEvidence {
                sha: oid.into(),
                runs: vec![],
            }
        }
    };
    if required.is_empty() {
        gaps.push("no confirmed required contexts".into());
    }
    let mut groups = BTreeMap::<_, Vec<&Run>>::new();
    for run in &evidence.runs {
        groups
            .entry((&run.context, run.app_id, &run.status_creator))
            .or_default()
            .push(run);
    }
    let mut failed = false;
    let mut pending = false;
    for req in &required {
        let matches = groups
            .keys()
            .filter(|(name, app, _)| {
                **name == req.context && (req.app_id.is_none() || *app == req.app_id)
            })
            .count();
        if matches != 1 {
            gaps.push(format!(
                "missing or ambiguous producer {} {:?}",
                req.context, req.app_id
            ));
        }
    }
    for ((name, _, _), mut runs) in groups {
        runs.sort_by_key(|r| (r.attempt, r.id));
        let last = runs[runs.len() - 1];
        if runs.len() > 1
            && (last.attempt.is_none()
                || runs.iter().any(|r| r.attempt.is_none())
                || runs[runs.len() - 2].attempt == last.attempt)
        {
            gaps.push(format!("ambiguous attempts: {name}"));
        }
        match last.verdict {
            Verdict::Passed => {}
            Verdict::Pending => pending = true,
            Verdict::Failed => failed = true,
            Verdict::Unknown => gaps.push(format!("unsettled conclusion: {name}")),
        }
    }
    let verdict = if failed {
        Verdict::Failed
    } else if pending {
        Verdict::Pending
    } else if !gaps.is_empty() {
        Verdict::Unknown
    } else {
        Verdict::Passed
    };
    CheckReport {
        verdict,
        evidence,
        required,
        gaps,
    }
}
