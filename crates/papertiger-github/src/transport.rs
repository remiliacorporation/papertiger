//! GitHub.com REST reads and single-use admitted additive writes. No shell or prompts.
use papertiger_core::{
    Coverage, IssueCommentRecord, IssueEdge, IssueKey, IssueState, PtError, PtResult, RepoRef,
    RepoSlug, parse_rfc3339, work::ObservedPr,
};
use papertiger_store::work_store::delivery::AuthorizedPost;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    process::Command,
};

pub const GITHUB_BACKEND: &str = "github";
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoInfo {
    pub key: RepoRef,
    pub default_branch: String,
    pub visibility: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteIssueSnapshot {
    pub key: IssueKey,
    pub state: IssueState,
    pub state_reason: Option<String>,
    pub title: String,
    pub body: Option<String>,
    pub updated_at: String,
    pub labels: Coverage<Vec<String>>,
    pub assignees: Coverage<Vec<String>>,
    pub linked_prs: Coverage<Vec<ObservedPr>>,
    pub parent: Coverage<Option<IssueEdge>>,
    pub sub_issues: Coverage<Vec<IssueEdge>>,
    pub blocked_by: Coverage<Vec<IssueEdge>>,
}
pub trait GitHubTransport {
    fn post(&self, request: AuthorizedPost) -> PtResult<IssueKey>;
    fn branch_tip(&self, repo: &str, branch: &str) -> PtResult<String>;
    fn pull_reads(&self) -> PtResult<&dyn crate::pulls::PullReads>;
    fn repository(&self, repo: &str) -> PtResult<RepoInfo>;
    fn list_issues(&self, repo: &str, state: &str) -> PtResult<Vec<IssueKey>>;
    fn fetch_issue(&self, repo: &str, number: i64) -> PtResult<RemoteIssueSnapshot>;
    fn issue_comments(&self, _repo: &str, _number: i64) -> PtResult<Vec<IssueCommentRecord>> {
        Ok(Vec::new())
    }
}
pub trait GhRunner {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> PtResult<Vec<u8>>;
}
#[derive(Default)]
pub struct ProcessGh;
impl GhRunner for ProcessGh {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> PtResult<Vec<u8>> {
        use std::{io::Write, process::Stdio};
        let mut child = Command::new("gh")
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| PtError::external(format!("failed to run gh api: {e}")))?;
        let input = if let Some(bytes) = stdin {
            child
                .stdin
                .take()
                .ok_or_else(|| PtError::external("missing gh input pipe"))
                .and_then(|mut pipe| {
                    pipe.write_all(bytes)
                        .map_err(|_| PtError::external("gh input failed; outcome uncertain"))
                })
        } else {
            Ok(())
        };
        let out = child
            .wait_with_output()
            .map_err(|e| PtError::external(format!("gh api wait failed: {e}")))?;
        input?;
        if !out.status.success() {
            return Err(PtError::external(format!("gh api failed: {}", out.status)));
        }
        Ok(out.stdout)
    }
}
#[derive(Default)]
pub struct GhCliTransport<R = ProcessGh> {
    pub(crate) runner: R,
    pub(crate) requests: Cell<usize>,
    cache: RefCell<BTreeMap<String, RepoInfo>>,
}
pub(crate) fn malformed() -> PtError {
    PtError::external("missing or malformed GitHub response field")
}
pub(crate) fn text<'a>(v: &'a Value, k: &str) -> PtResult<&'a str> {
    v[k].as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(malformed)
}
pub(crate) fn positive(v: &Value, k: &str) -> PtResult<i64> {
    v[k].as_i64().filter(|n| *n > 0).ok_or_else(malformed)
}
pub(crate) fn nullable(v: &Value, k: &str) -> PtResult<Option<String>> {
    match v.get(k) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(malformed()),
    }
}
pub(crate) fn decode_body(v: &Value) -> PtResult<Option<String>> {
    nullable(v, "body")
}
pub(crate) fn timestamp(v: &Value, k: &str) -> PtResult<String> {
    let s = text(v, k)?;
    parse_rfc3339(s).map_err(|_| malformed())?;
    Ok(s.into())
}
pub(crate) fn sha(v: &Value, k: &str) -> PtResult<String> {
    let s = text(v, k)?;
    if s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(malformed());
    }
    Ok(s.into())
}
pub(crate) fn state(v: &Value) -> PtResult<IssueState> {
    match text(v, "state")? {
        "open" => Ok(IssueState::Open),
        "closed" => Ok(IssueState::Closed),
        _ => Err(malformed()),
    }
}
fn optional<T>(source: &str, result: PtResult<T>) -> Coverage<T> {
    match result {
        Ok(data) => Coverage::Complete(data),
        Err(e) => Coverage::Unknown {
            reason: format!("{source}: {}", e.code.as_str()),
        },
    }
}
fn names(v: &Value, key: &str, field: &str) -> Coverage<Vec<String>> {
    optional(
        key,
        (|| {
            let mut items = v[key]
                .as_array()
                .ok_or_else(malformed)?
                .iter()
                .map(|x| text(x, field).map(str::to_owned))
                .collect::<PtResult<Vec<_>>>()?;
            items.sort();
            Ok(items)
        })(),
    )
}
fn repo_from(v: &Value) -> PtResult<&str> {
    let slug = text(v, "repository_url")?
        .strip_prefix("https://api.github.com/repos/")
        .ok_or_else(malformed)?;
    RepoSlug::parse(slug).map_err(|_| malformed())?;
    Ok(slug)
}
fn issue_key(v: &Value, repo: &RepoRef) -> PtResult<IssueKey> {
    if v.get("pull_request").is_some() || repo_from(v)? != repo.full_name {
        return Err(PtError::external(
            "not an issue in the requested repository",
        ));
    }
    let key = IssueKey {
        repository: repo.clone(),
        number: positive(v, "number")?,
        id: positive(v, "id")?,
        node_id: text(v, "node_id")?.into(),
        url: text(v, "html_url")?.into(),
    };
    key.validate()?;
    Ok(key)
}
impl<R: GhRunner> GhCliTransport<R> {
    pub fn new(runner: R) -> Self {
        Self {
            runner,
            requests: Cell::new(0),
            cache: RefCell::default(),
        }
    }
    fn request<T: DeserializeOwned>(&self, path: &str, paged: bool) -> PtResult<T> {
        let mut args = vec![
            "api",
            "--hostname",
            "github.com",
            "--method",
            "GET",
            path,
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "X-GitHub-Api-Version: 2022-11-28",
        ];
        if paged {
            args.extend(["--paginate", "--slurp"]);
        }
        self.requests.set(self.requests.get() + 1);
        let bytes = self
            .runner
            .run(&args, None)
            .map_err(|e| PtError::external(format!("GET {path}: {}", e.message)))?;
        serde_json::from_slice(&bytes)
            .map_err(|_| PtError::external(format!("invalid JSON from GET {path}")))
    }
    pub(crate) fn get<T: DeserializeOwned>(&self, path: &str) -> PtResult<T> {
        self.request(path, false)
    }
    pub(crate) fn pages<T: DeserializeOwned>(&self, path: &str) -> PtResult<Vec<T>> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let pages: Vec<T> = self.request(&format!("{path}{sep}per_page=100"), true)?;
        if pages.is_empty() {
            return Err(PtError::external(format!("missing pages at {path}")));
        }
        Ok(pages)
    }
    pub(crate) fn rows(&self, path: &str) -> PtResult<Vec<Value>> {
        let pages = self.pages::<Vec<Value>>(path)?;
        if pages
            .iter()
            .any(|page| page.len() > 100 || (pages.len() > 1 && page.is_empty()))
        {
            return Err(PtError::external(format!("invalid page at {path}")));
        }
        Ok(pages.into_iter().flatten().collect())
    }
    pub(crate) fn cached(&self, slug: &str) -> PtResult<RepoInfo> {
        if let Some(info) = self.cache.borrow().get(&slug.to_ascii_lowercase()) {
            return Ok(info.clone());
        }
        self.repository(slug)
    }
    fn edge(&self, v: &Value) -> PtResult<IssueEdge> {
        let repo = self.cached(repo_from(v)?)?;
        Ok(IssueEdge {
            issue: issue_key(v, &repo.key)?,
            state: state(v)?,
            state_reason: nullable(v, "state_reason")?,
            created_at: timestamp(v, "created_at")?,
        })
    }
    fn edges(&self, path: &str, expected: Option<usize>) -> PtResult<Vec<IssueEdge>> {
        let mut edges = BTreeMap::new();
        for v in self.rows(path)? {
            let e = self.edge(&v)?;
            if edges.insert(e.issue.id, e).is_some() {
                return Err(malformed());
            }
        }
        if expected.is_some_and(|n| n != edges.len()) {
            return Err(PtError::external("edge count mismatch"));
        }
        Ok(edges.into_values().collect())
    }
    fn linked_pr(&self, v: &Value) -> PtResult<ObservedPr> {
        let slug = repo_from(v)?;
        let repo = self.cached(slug)?;
        let number = positive(v, "number")?;
        let detail: Value = self.get(&format!("repos/{slug}/pulls/{number}"))?;
        let base = &detail["base"]["repo"];
        if positive(&detail, "number")? != number
            || positive(base, "id")? != repo.key.id
            || text(base, "full_name")? != slug
            || text(&detail, "html_url")? != format!("https://github.com/{slug}/pull/{number}")
        {
            return Err(malformed());
        }
        positive(&detail, "id")?;
        let merged_at = nullable(&detail, "merged_at")?;
        if let Some(t) = &merged_at {
            parse_rfc3339(t).map_err(|_| malformed())?;
        }
        Ok(ObservedPr {
            repository: Some(slug.into()),
            id: Some(positive(&detail, "id")?),
            base_ref: Some(text(&detail["base"], "ref")?.into()),
            base_oid: Some(sha(&detail["base"], "sha")?),
            merge_oid: if merged_at.is_some() {
                Some(sha(&detail, "merge_commit_sha")?)
            } else {
                None
            },
            review_state: None,
            coverage: Some("complete".into()),
            detail_confirmed: true,
            merged_at,
            number,
            url: text(&detail, "html_url")?.into(),
            state: state(&detail)?.as_str().into(),
            is_draft: detail["draft"].as_bool().ok_or_else(malformed)?,
            head_oid: Some(sha(&detail["head"], "sha")?),
            checks_state: None,
            author: Some(text(&detail["user"], "login")?.into()),
        })
    }
    fn timeline(&self, path: &str) -> Coverage<Vec<ObservedPr>> {
        let rows = match self.rows(path) {
            Ok(rows) => rows,
            Err(e) => return optional(path, Err(e)),
        };
        let mut prs = BTreeMap::new();
        let mut partial = false;
        for v in rows {
            let Some(event) = v["event"].as_str() else {
                partial = true;
                continue;
            };
            if !matches!(event, "cross-referenced" | "connected" | "disconnected") {
                continue;
            }
            let source = &v["source"]["issue"];
            if !source["pull_request"].is_object() {
                if event != "cross-referenced" || !source.is_object() {
                    partial = true;
                }
                continue;
            }
            match self.linked_pr(source) {
                Ok(pr) => {
                    if event == "disconnected" {
                        prs.remove(&pr.url);
                    } else {
                        prs.insert(pr.url.clone(), pr);
                    }
                }
                Err(_) => partial = true,
            }
        }
        let data = prs.into_values().collect();
        if partial {
            Coverage::Partial {
                data,
                reason: format!("{path}: unresolved PR links"),
            }
        } else {
            Coverage::Complete(data)
        }
    }
}
impl<R: GhRunner> GitHubTransport for GhCliTransport<R> {
    fn post(&self, request: AuthorizedPost) -> PtResult<IssueKey> {
        let payload = request.payload();
        let (path, bytes) = payload.request()?;
        let args = [
            "api",
            "--hostname",
            "github.com",
            "--method",
            "POST",
            &path,
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "X-GitHub-Api-Version: 2022-11-28",
            "--input",
            "-",
        ];
        self.requests.set(self.requests.get() + 1);
        let out = self.runner.run(&args, Some(&bytes))?;
        if let Some((source, _)) = payload.endpoints() {
            // Some additive endpoints have no response body. This acknowledges only
            // transport success; both endpoints must still be verified through GET.
            if !out.is_empty()
                && !serde_json::from_slice::<Value>(&out).is_ok_and(|v| v.is_object())
            {
                return Err(malformed());
            }
            return Ok(source.clone());
        }
        let v: Value = serde_json::from_slice(&out).map_err(|_| malformed())?;
        issue_key(&v, payload.repo())
    }

    fn pull_reads(&self) -> PtResult<&dyn crate::pulls::PullReads> {
        Ok(self)
    }
    fn branch_tip(&self, repo: &str, branch: &str) -> PtResult<String> {
        RepoSlug::parse(repo)?;
        papertiger_core::validate_branch(branch)?;
        let encoded = branch.replace('/', "%2F");
        let v: Value = self.get(&format!("repos/{repo}/branches/{encoded}"))?;
        if text(&v, "name")? != branch {
            return Err(PtError::conflict("target branch changed"));
        }
        sha(&v["commit"], "sha")
    }
    fn repository(&self, repo: &str) -> PtResult<RepoInfo> {
        RepoSlug::parse(repo)?;
        let v: Value = self.get(&format!("repos/{repo}"))?;
        let name = text(&v, "full_name")?;
        RepoSlug::parse(name).map_err(|_| malformed())?;
        let visibility = text(&v, "visibility")?;
        if !repo.eq_ignore_ascii_case(name)
            || !matches!(visibility, "private" | "public" | "internal")
        {
            return Err(PtError::conflict(
                "repository renamed or invalid visibility; review target",
            ));
        }
        let key = RepoRef {
            id: positive(&v, "id")?,
            full_name: name.into(),
        };
        let info = RepoInfo {
            key,
            default_branch: text(&v, "default_branch")?.into(),
            visibility: visibility.into(),
        };
        let mut cache = self.cache.borrow_mut();
        if cache
            .values()
            .any(|old| (old.key.id == info.key.id) != old.key.full_name.eq_ignore_ascii_case(name))
        {
            return Err(PtError::conflict("repository identity changed"));
        }
        cache.insert(name.to_ascii_lowercase(), info.clone());
        Ok(info)
    }
    fn list_issues(&self, repo: &str, state: &str) -> PtResult<Vec<IssueKey>> {
        if !matches!(state, "open" | "closed" | "all") {
            return Err(PtError::invalid("invalid issue state"));
        }
        let key = self.cached(repo)?.key;
        let mut issues = BTreeMap::new();
        let mut numbers = BTreeMap::new();
        for v in self.rows(&format!("repos/{repo}/issues?state={state}"))? {
            if v["pull_request"].is_object() {
                continue;
            }
            let issue = issue_key(&v, &key)?;
            if numbers.insert(issue.number, issue.id).is_some()
                || issues.insert(issue.id, issue).is_some()
            {
                return Err(PtError::external("duplicate issue in scan"));
            }
        }
        Ok(issues.into_values().collect())
    }
    fn fetch_issue(&self, repo: &str, number: i64) -> PtResult<RemoteIssueSnapshot> {
        if number <= 0 {
            return Err(PtError::invalid("positive issue number required"));
        }
        let key = self.cached(repo)?.key;
        let path = format!("repos/{repo}/issues/{number}");
        let v: Value = self.get(&path)?;
        let issue = issue_key(&v, &key)?;
        if issue.number != number {
            return Err(PtError::conflict("issue locator changed"));
        }
        let title = text(&v, "title")?.to_owned();
        let body = decode_body(&v)?;
        let state = state(&v)?;
        let state_reason = nullable(&v, "state_reason")?;
        let updated_at = timestamp(&v, "updated_at")?;
        let parent_path = format!("{path}/parent");
        let parent = match v.get("parent_issue_url") {
            Some(Value::Null) => Coverage::Complete(None),
            _ => optional(
                &parent_path,
                self.get::<Value>(&parent_path)
                    .and_then(|v| self.edge(&v))
                    .map(Some),
            ),
        };
        let sub = format!("{path}/sub_issues");
        let blocked = format!("{path}/dependencies/blocked_by");
        let count = v["sub_issues_summary"]["total"]
            .as_u64()
            .map(|n| n as usize);
        let blockers = v["issue_dependencies_summary"]["blocked_by"]
            .as_u64()
            .map(|n| n as usize);
        Ok(RemoteIssueSnapshot {
            key: issue,
            state,
            state_reason,
            title,
            body,
            updated_at,
            labels: names(&v, "labels", "name"),
            assignees: names(&v, "assignees", "login"),
            parent,
            sub_issues: optional(&sub, self.edges(&sub, count)),
            blocked_by: optional(&blocked, self.edges(&blocked, blockers)),
            linked_prs: self.timeline(&format!("{path}/timeline")),
        })
    }
    fn issue_comments(&self, repo: &str, number: i64) -> PtResult<Vec<IssueCommentRecord>> {
        if number <= 0 {
            return Err(PtError::invalid("positive issue number required"));
        }
        let mut out = Vec::new();
        for v in self.rows(&format!("repos/{repo}/issues/{number}/comments"))? {
            let id = positive(&v, "id")?;
            let author = v["user"]["login"].as_str().unwrap_or("").to_owned();
            let author_type = v["user"]["type"].as_str().map(str::to_owned);
            let association = v["author_association"].as_str().unwrap_or("").to_owned();
            let created_at = timestamp(&v, "created_at")?;
            let updated_at = timestamp(&v, "updated_at")?;
            let body = v["body"].as_str().unwrap_or("").to_owned();
            out.push(IssueCommentRecord {
                id,
                author,
                author_type,
                association,
                created_at,
                updated_at,
                body,
            });
        }
        Ok(out)
    }
}
