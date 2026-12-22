//! Read-only PR triage. A good check is not a trusted settlement receipt.
use crate::{
    GitHubTransport, RepoInfo,
    intake::{IssueGraph, ScanBudget, traverse},
    pulls::{ChangedFile, CheckReport, PullDetail, QueuedRun, Requirement, Review, evaluate},
};
use papertiger_core::{
    IssueState, PtError, PtResult, RepoSlug, done_check_digest, format_rfc3339_utc_millis,
    now_rfc3339, now_unix_millis, parse_issue_body, parse_rfc3339, sha256_hex,
};
pub use papertiger_core::{
    ResultBlock, TaskDigestTrailer, extract_task_digests, parse_result_block, parse_result_blocks,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Debug, Clone)]
pub struct SwoopRequest {
    pub repo: String,
    pub since: Option<String>,
    pub required: Vec<String>,
    pub snapshot: Option<serde_json::Value>,
}
impl SwoopRequest {
    pub fn validate(&self) -> PtResult<()> {
        RepoSlug::parse(&self.repo)?;
        if let Some(s) = &self.since {
            parse_rfc3339(s)?;
        }
        for r in &self.required {
            Requirement::parse(r)?;
        }
        if let Some(snapshot) = &self.snapshot {
            cache(snapshot)?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PullSnapshot {
    pub repo_id: i64,
    pub number: i64,
    pub base_sha: String,
    pub head_sha: String,
    pub files: Vec<ChangedFile>,
    pub observed_at: String,
    pub complete: bool,
    pub advisory: bool,
    pub digest: String,
}
impl PullSnapshot {
    fn digest(&self) -> PtResult<String> {
        Ok(sha256_hex(&serde_json::to_vec(&(
            "swoop.files.v1",
            self.repo_id,
            self.number,
            &self.base_sha,
            &self.head_sha,
            &self.files,
            &self.observed_at,
        ))?))
    }
    fn matches(&self, id: i64, p: &PullDetail) -> bool {
        self.complete
            && self.repo_id == id
            && self.number == p.pull.number
            && self.base_sha == p.pull.base.sha
            && self.head_sha == p.pull.head.sha
            && self.files.len() == p.changed_files
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct CandidateOwner {
    pub login: String,
    pub source: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleTaskDigest {
    pub issue: String,
    pub pr_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_digest: Option<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Member {
    pub detail: PullDetail,
    pub owners: Vec<CandidateOwner>,
    pub state: String,
    pub links: BTreeMap<String, String>,
    pub blockers: BTreeSet<String>,
    pub declared_scope: BTreeSet<String>,
    pub outcomes: BTreeSet<String>,
    pub checks: CheckReport,
    pub reviews: Vec<Review>,
    pub gaps: Vec<String>,
    pub overlap_unknown: bool,
    pub next_action: String,
    pub oldest_dependency: Option<String>,
    pub receipt: String,
    pub run_age_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_digests: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_task_digests: Vec<StaleTaskDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ResultBlock>,
}
#[derive(Debug, Clone, Serialize)]
pub struct Cluster {
    pub members: Vec<i64>,
    pub why: BTreeSet<String>,
    pub paths: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub noise_paths: BTreeSet<String>,
    pub candidate_supersession: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct SwoopReport {
    pub schema: String,
    pub repository: RepoInfo,
    pub started_at: String,
    pub ended_at: String,
    pub since: String,
    pub requests: usize,
    pub members: Vec<Member>,
    pub clusters: Vec<Cluster>,
    pub snapshots: Vec<PullSnapshot>,
    pub gaps: Vec<String>,
    pub graph: IssueGraph,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_runs_total: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_runs: Vec<QueuedRun>,
}

pub fn is_noise_path(path: &str) -> bool {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    matches!(
        leaf,
        "bun.lock"
            | "bun.lockb"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "Cargo.lock"
            | "go.sum"
    ) || path.starts_with("vendor/")
        || path.contains("/vendor/")
        || path.starts_with(".moonveil/ledger/")
        || leaf.ends_with(".gen.ts")
        || leaf.ends_with(".gen.json")
        || leaf.ends_with(".snap")
}
fn cache(snapshot: &serde_json::Value) -> PtResult<BTreeMap<i64, PullSnapshot>> {
    let bad = || PtError::invalid("expected an intact swoop.v1 JSON report");
    let data = if snapshot["kind"] == "swoop" {
        &snapshot["data"]
    } else {
        snapshot
    };
    if data["schema"] != "swoop.v1" {
        return Err(bad());
    }
    let id = data["repository"]["key"]["id"].as_i64().ok_or_else(bad)?;
    let mut found = BTreeMap::new();
    for value in data["snapshots"].as_array().ok_or_else(bad)? {
        let entry: PullSnapshot = serde_json::from_value(value.clone()).map_err(|_| bad())?;
        if !entry.complete {
            continue;
        }
        parse_rfc3339(&entry.observed_at)?;
        if id != entry.repo_id
            || entry.digest != entry.digest()?
            || found.insert(entry.number, entry).is_some()
        {
            return Err(bad());
        }
    }
    Ok(found)
}
fn resolve_issue_locator(repo: &str, reference: &str) -> Option<String> {
    let cleaned = reference
        .trim()
        .trim_matches('`')
        .split_whitespace()
        .next()?;
    let locator = if cleaned.starts_with('#') {
        format!("{repo}{cleaned}")
    } else if let Some((slug, n)) = cleaned
        .strip_prefix("https://github.com/")
        .and_then(|s| s.split_once("/issues/"))
    {
        format!("{slug}#{n}")
    } else {
        cleaned.into()
    };
    let (slug, n) = RepoSlug::issue(&locator).ok()?;
    Some(format!("{}#{n}", slug.as_str().to_ascii_lowercase()))
}

fn links(repo: &str, body: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for raw_line in body.lines() {
        let mut line = raw_line.trim();
        while let Some(rest) = line
            .strip_prefix('>')
            .or_else(|| line.strip_prefix("- "))
            .or_else(|| line.strip_prefix("* "))
        {
            line = rest.trim_start();
        }
        let Some(reference) = line
            .strip_prefix("Task: ")
            .or_else(|| line.strip_prefix("task: "))
            .or_else(|| line.strip_prefix("Refs "))
            .or_else(|| line.strip_prefix("Refs: "))
        else {
            continue;
        };
        if let Some(locator) = resolve_issue_locator(repo, reference) {
            found.insert(locator);
        }
    }
    if let Some(result) = parse_result_block(body)
        && let Some(task) = result.task.as_deref()
        && let Some(locator) = resolve_issue_locator(repo, task)
    {
        found.insert(locator);
    }
    found
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
fn normalized(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
/// Group by shared paths, issue identity, outcome, stacks and known dependencies. Clusters are
/// evidence for comparison, never a choice of implementation or permission to close a head.
fn clusters(members: &[Member], snapshots: &[PullSnapshot]) -> Vec<Cluster> {
    let mut index = BTreeMap::<(String, String), BTreeSet<i64>>::new();
    let mut paths = BTreeMap::<String, BTreeSet<i64>>::new();
    let mut prefixes = Vec::new();
    let mut heads = BTreeMap::<(i64, String), Vec<i64>>::new();
    for m in members {
        let p = &m.detail.pull;
        if let Some(repo) = &p.head.repo {
            heads
                .entry((repo.id, p.head.name.clone()))
                .or_default()
                .push(p.number);
        }
    }
    for snap in snapshots {
        for file in &snap.files {
            for path in std::iter::once(&file.filename).chain(file.previous_filename.iter()) {
                paths.entry(path.clone()).or_default().insert(snap.number);
            }
        }
    }
    for m in members {
        let p = &m.detail.pull;
        let n = p.number;
        for path in &m.declared_scope {
            if path.ends_with('/') {
                prefixes.push((path, n));
            }
            paths.entry(path.clone()).or_default().insert(n);
        }
        for issue in m.links.keys() {
            index
                .entry(("issue".into(), issue.clone()))
                .or_default()
                .insert(n);
        }
        for outcome in &m.outcomes {
            index
                .entry(("outcome".into(), outcome.clone()))
                .or_default()
                .insert(n);
        }
        if let Some(repo) = &p.base.repo
            && let Some(upstream) = heads.get(&(repo.id, p.base.name.clone()))
        {
            let set = index
                .entry(("stack".into(), p.base.name.clone()))
                .or_default();
            set.insert(n);
            set.extend(upstream);
        }
    }
    for (prefix, n) in prefixes {
        for (path, ids) in paths.range_mut(prefix.clone()..) {
            if !path.starts_with(prefix) {
                break;
            }
            ids.insert(n);
        }
    }
    for (path, ids) in paths {
        let leaf = path.rsplit('/').next().unwrap_or(&path);
        let kind = if is_noise_path(&path) {
            "noise"
        } else if matches!(
            leaf,
            "Cargo.toml" | "package.json" | "go.mod" | "pyproject.toml" | "lib.rs" | "index.ts"
        ) || leaf.ends_with(".proto")
        {
            "shared interface"
        } else {
            "path"
        };
        index.insert((kind.into(), path), ids);
    }
    for m in members {
        for dependency in &m.blockers {
            if let Some(mut linked) = index.get(&("issue".into(), dependency.clone())).cloned() {
                linked.insert(m.detail.pull.number);
                index
                    .entry(("dependency".into(), dependency.clone()))
                    .or_default()
                    .extend(linked);
            }
        }
    }
    let mut groups = BTreeMap::<Vec<i64>, Cluster>::new();
    for ((kind, value), ids) in index {
        if ids.len() < 2 {
            continue;
        }
        let key: Vec<i64> = ids.into_iter().collect();
        let cluster = groups.entry(key.clone()).or_insert_with(|| Cluster {
            members: key,
            why: BTreeSet::new(),
            paths: BTreeSet::new(),
            noise_paths: BTreeSet::new(),
            candidate_supersession: false,
        });
        if kind == "path" || kind == "shared interface" {
            cluster.paths.insert(value);
            cluster.why.insert(kind);
        } else if kind == "noise" {
            cluster.noise_paths.insert(value);
            cluster.why.insert(kind);
        } else {
            cluster.candidate_supersession |= kind == "issue" || kind == "outcome";
            cluster.why.insert(format!("{kind}: {value}"));
        }
    }
    groups.into_values().collect()
}

pub fn swoop(gh: &dyn GitHubTransport, req: &SwoopRequest) -> PtResult<SwoopReport> {
    req.validate()?;
    let started_at = now_rfc3339();
    let since = req
        .since
        .clone()
        .unwrap_or_else(|| format_rfc3339_utc_millis(now_unix_millis() - 7 * 86400000));
    let cutoff = parse_rfc3339(&since)?;
    let extra = req
        .required
        .iter()
        .map(|s| Requirement::parse(s))
        .collect::<PtResult<Vec<_>>>()?;
    let prior = req
        .snapshot
        .as_ref()
        .map(cache)
        .transpose()?
        .unwrap_or_default();
    let reads = gh.pull_reads()?;
    let start_count = reads.request_count();
    let repository = gh.repository(&req.repo)?;
    let repo = &repository.key.full_name;
    let open = reads.list_pulls(repo, "open")?;
    let mut gaps = Vec::new();
    let closed = match reads.list_pulls(repo, "closed") {
        Ok(v) => v,
        Err(_) => {
            gaps.push("closed PR inventory incomplete".into());
            Vec::new()
        }
    };
    let open_issues = match gh.list_issues(repo, "open") {
        Ok(v) => v,
        Err(_) => {
            gaps.push("open issue inventory unavailable".into());
            Vec::new()
        }
    };
    let open_locators: BTreeSet<String> = open_issues
        .iter()
        .map(|k| {
            format!(
                "{}#{}",
                k.repository.full_name.to_ascii_lowercase(),
                k.number
            )
        })
        .collect();
    // Keep only closed PRs that actually merged within the cutoff window OR still reference
    // an open issue awaiting settlement (avoiding crawling hundreds of already-settled PRs).
    let closed: Vec<_> = closed
        .into_iter()
        .filter(|p| {
            let Some(ref merged_at) = p.merged_at else {
                return false;
            };
            let within_window = parse_rfc3339(merged_at).is_ok_and(|at| at >= cutoff);
            let links_open = links(repo, &p.body)
                .iter()
                .any(|l| open_locators.contains(l));
            within_window || links_open
        })
        .collect();

    let mut roots = Vec::new();
    let mut issue_cache = BTreeMap::new();
    let mut known = BTreeSet::new();
    for p in open.iter().chain(&closed) {
        if p.state == IssueState::Closed && p.merged_at.is_none() {
            continue;
        }
        for link in links(repo, &p.body) {
            if !known.insert(link.clone()) {
                continue;
            }
            let (slug, n) = RepoSlug::issue(&link)?;
            match gh.fetch_issue(slug.as_str(), n) {
                Ok(issue) => {
                    roots.push(issue.key.clone());
                    issue_cache.insert(issue.key.id, issue);
                }
                Err(_) => gaps.push(format!("candidate link inaccessible: {link}")),
            }
        }
    }
    let mut graph = IssueGraph::default();
    let mut seen = BTreeSet::new();
    for key in roots {
        if !seen.insert(key.id) {
            continue;
        }
        if seen.len() > 128 {
            graph.frontier.insert(key.id, key);
            continue;
        }
        match traverse(
            gh,
            std::slice::from_ref(&key),
            ScanBudget::default(),
            &mut issue_cache,
        ) {
            Ok(part) => {
                graph.nodes.extend(part.nodes);
                graph.frontier.extend(part.frontier);
                graph.dependency_cycles.extend(part.dependency_cycles);
                graph.hierarchy_cycles.extend(part.hierarchy_cycles);
            }
            Err(_) => {
                graph.frontier.insert(key.id, key);
            }
        }
    }
    if !graph.frontier.is_empty() {
        gaps.push("issue traversal incomplete; inspect frontier".into());
    }
    let mut confirmed = BTreeMap::<i64, BTreeSet<String>>::new();
    let mut observations = BTreeMap::new();
    for issue in issue_cache.values() {
        let locator = format!(
            "{}#{}",
            issue.key.repository.full_name.to_ascii_lowercase(),
            issue.key.number
        );
        if let Some(prs) = issue.linked_prs.data() {
            for pr in prs {
                if pr.url == format!("https://github.com/{repo}/pull/{}", pr.number) {
                    confirmed
                        .entry(pr.number)
                        .or_default()
                        .insert(locator.clone());
                }
            }
        }
        observations.insert(locator, issue);
    }
    let mut members = Vec::new();
    let mut snapshots = Vec::new();
    let mut visited = BTreeSet::new();
    for summary in open.iter().chain(&closed) {
        let n = summary.number;
        let candidates = links(repo, &summary.body);
        if summary.state == IssueState::Closed
            && (summary.merged_at.is_none()
                || (summary
                    .merged_at
                    .as_ref()
                    .is_some_and(|t| parse_rfc3339(t).is_ok_and(|at| at < cutoff))
                    && candidates.is_empty()
                    && !confirmed.contains_key(&n)))
        {
            continue;
        }
        if !visited.insert(n) {
            gaps.push(format!("PR #{n} moved between inventories"));
            continue;
        }
        let detail = match reads.fetch_pull(repo, n) {
            Ok(d) => d,
            Err(_) => {
                gaps.push(format!("PR #{n} detail unavailable; overlap unknown"));
                continue;
            }
        };
        let p = &detail.pull;
        let mut local = Vec::new();
        let mut linked: BTreeMap<_, _> = links(repo, &p.body)
            .into_iter()
            .map(|s| (s, "candidate".to_owned()))
            .collect();
        if let Some(set) = confirmed.get(&n) {
            for locator in set {
                linked.insert(locator.clone(), "timeline".into());
            }
        }
        let mut owners = vec![CandidateOwner {
            login: p.author.clone(),
            source: "PR author".into(),
        }];
        let mut blockers = BTreeSet::new();
        let mut scope = BTreeSet::new();
        let mut outcomes = BTreeSet::new();
        let mut oldest = None;
        let mut linked_open = false;
        let result = parse_result_block(&p.body);
        let digest_trailers = extract_task_digests(&p.body);
        let mut task_digests = Vec::new();
        let mut scoped_digests = BTreeMap::<String, String>::new();
        let mut unscoped_digest: Option<String> = None;
        for trailer in &digest_trailers {
            if !trailer.valid {
                local.push(format!("invalid Task-Digest trailer: {}", trailer.digest));
                continue;
            }
            if !task_digests.contains(&trailer.digest) {
                task_digests.push(trailer.digest.clone());
            }
            if let Some(ref task_ref) = trailer.task_ref {
                if let Some(loc) = resolve_issue_locator(repo, task_ref) {
                    scoped_digests.insert(loc, trailer.digest.clone());
                }
            } else {
                unscoped_digest = Some(trailer.digest.clone());
            }
        }
        if let Some(ref res_digest) = result.as_ref().and_then(|r| r.task_digest.clone()) {
            let trimmed = res_digest.trim();
            if is_hex64(trimmed) {
                let lower = trimmed.to_ascii_lowercase();
                if !task_digests.contains(&lower) {
                    task_digests.push(lower.clone());
                }
                if unscoped_digest.is_none() {
                    unscoped_digest = Some(lower);
                }
            } else if !trimmed.eq_ignore_ascii_case("none")
                && !(trimmed.starts_with('<') && trimmed.ends_with('>'))
            {
                local.push(format!("invalid task-digest in RESULT block: {trimmed}"));
            }
        }

        let mut stale_task_digests = Vec::new();
        for locator in linked.keys() {
            let Some(s) = observations.get(locator) else {
                local.push(format!("unresolved link {locator}"));
                continue;
            };
            linked_open |= s.state == IssueState::Open;
            if p.merged_at.is_none()
                && p.state == IssueState::Open
                && let Some(pr_digest) = scoped_digests.get(locator).or(unscoped_digest.as_ref())
            {
                let issue_digest = s.body.as_deref().and_then(done_check_digest);
                match issue_digest {
                    Some(current) if current.eq_ignore_ascii_case(pr_digest) => {}
                    Some(current) => {
                        local.push(format!(
                            "stale Task-Digest for {locator}: PR has {} but issue Done-check is {}",
                            &pr_digest[..12],
                            &current[..12]
                        ));
                        stale_task_digests.push(StaleTaskDigest {
                            issue: locator.clone(),
                            pr_digest: pr_digest.clone(),
                            issue_digest: Some(current),
                        });
                    }
                    None => {
                        local.push(format!(
                            "stale Task-Digest for {locator}: issue has no valid Done-check"
                        ));
                        stale_task_digests.push(StaleTaskDigest {
                            issue: locator.clone(),
                            pr_digest: pr_digest.clone(),
                            issue_digest: None,
                        });
                    }
                }
            }
            if let Some(people) = s.assignees.data() {
                owners.extend(people.iter().map(|user| CandidateOwner {
                    login: user.clone(),
                    source: format!("assignee {locator}"),
                }));
            }
            if let Some(node) = graph.nodes.get(&s.key.id) {
                local.extend(node.gaps.clone());
                for e in node.blockers.iter().chain(&node.children) {
                    blockers.insert(format!(
                        "{}#{}",
                        e.issue.repository.full_name.to_ascii_lowercase(),
                        e.issue.number
                    ));
                    let age = parse_rfc3339(&e.created_at)?;
                    oldest = Some(oldest.map_or(age, |t| std::cmp::min(t, age)));
                }
            } else {
                local.push("issue graph incomplete".into());
            }
            let parsed = parse_issue_body(
                s.body.as_deref().unwrap_or(""),
                s.labels.data().map(Vec::as_slice).unwrap_or_default(),
            );
            if parsed.structured_complete
                || matches!(
                    parsed.analysis.dialect,
                    papertiger_core::BodyDialect::RedtapeForm
                        | papertiger_core::BodyDialect::RedtapeHand
                )
            {
                scope.extend(parsed.scope);
                scope.extend(parsed.analysis.creates);
                if !parsed.outcome.trim().is_empty() {
                    outcomes.insert(normalized(&parsed.outcome));
                }
            } else {
                local.push("declared issue scope unknown".into());
            }
        }
        if !p.title.trim().is_empty() {
            outcomes.insert(normalized(&p.title));
        }
        let mut unknown = p.head.repo.is_none() || p != summary;
        if unknown {
            local.push("head unavailable or moved since inventory".into());
        }
        let mut pair = if let Some(cached) = prior
            .get(&n)
            .filter(|s| s.matches(repository.key.id, &detail))
        {
            let mut cached = cached.clone();
            cached.advisory = true;
            local.push("externally supplied file pair is advisory".into());
            cached
        } else {
            let files = match reads.pull_files(repo, n) {
                Ok(files) => files,
                Err(_) => {
                    unknown = true;
                    local.push("files unavailable or incomplete".into());
                    vec![]
                }
            };
            PullSnapshot {
                repo_id: repository.key.id,
                number: n,
                base_sha: p.base.sha.clone(),
                head_sha: p.head.sha.clone(),
                files,
                observed_at: now_rfc3339(),
                complete: false,
                advisory: false,
                digest: String::new(),
            }
        };
        if pair.files.len() != detail.changed_files || detail.changed_files > 3000 {
            unknown = true;
            local.push("changed file count mismatch or limit".into());
        }
        let reviews = match reads.reviews(repo, n) {
            Ok(items) => items
                .into_iter()
                .filter(|r| r.commit == p.head.sha)
                .collect(),
            Err(_) => {
                local.push("reviews unavailable".into());
                vec![]
            }
        };
        let mut checks = evaluate(
            &p.head.sha,
            reads.checks(repo, &p.head.sha),
            reads.requirements(repo, &p.base.name),
            &extra,
        );
        if p != summary || !reads.fetch_pull(repo, n).is_ok_and(|after| after == detail) {
            unknown = true;
            local.push("refresh moved head or base".into());
            checks.verdict = crate::pulls::Verdict::Unknown;
        }
        pair.complete = !unknown;
        pair.digest = pair.digest()?;
        unknown |= pair.advisory
            || local.iter().any(|g| {
                g.contains("scope unknown")
                    || g.contains("unresolved link")
                    || g.contains("graph incomplete")
            });
        snapshots.push(pair);
        let run_age_seconds = checks
            .evidence
            .runs
            .iter()
            .filter_map(|r| r.at.as_deref())
            .map(parse_rfc3339)
            .collect::<PtResult<Vec<_>>>()?
            .into_iter()
            .max()
            .map(|t| (now_unix_millis() - t.unix_millis) / 1000);
        local.extend(checks.gaps.clone());
        let state = if p.merged_at.is_some() && linked_open {
            "landed_awaiting_receipt"
        } else if p.merged_at.is_some() {
            "merged"
        } else if p.state == IssueState::Closed {
            "closed"
        } else if p.draft {
            "draft"
        } else {
            "open"
        };
        let receipt = if p.merged_at.is_some() {
            let mut saw_comments = false;
            let mut saw_passed = false;
            let mut saw_failed = false;
            let expected_sha = detail.merge_oid.as_deref().unwrap_or(&p.head.sha);
            for locator in linked.keys() {
                if let Some((_, num_str)) = locator.rsplit_once('#')
                    && let Ok(issue_num) = num_str.parse::<i64>()
                    && let Ok(comments) = gh.issue_comments(repo, issue_num)
                {
                    if !comments.is_empty() {
                        saw_comments = true;
                    }
                    if let Some(rec) =
                        papertiger_core::fold_redtape_receipt(issue_num, &comments, &[])
                    {
                        if rec.passed && (rec.sha == expected_sha || rec.sha == p.head.sha) {
                            saw_passed = true;
                        } else if !rec.passed {
                            saw_failed = true;
                        }
                    }
                }
            }
            if saw_failed {
                local.push("merged task receipt failed".into());
                "failed".to_string()
            } else if saw_passed {
                "passed".to_string()
            } else {
                local.push("no trusted exact pushed-SHA receipt".into());
                if saw_comments {
                    "pending".to_string()
                } else {
                    "unknown".to_string()
                }
            }
        } else {
            "unknown".to_string()
        };
        members.push(Member {
            detail,
            owners,
            state: state.into(),
            links: linked,
            blockers,
            declared_scope: scope,
            outcomes,
            checks,
            reviews,
            gaps: local,
            overlap_unknown: unknown,
            next_action: String::new(),
            oldest_dependency: oldest.map(|t| t.to_canonical_utc_millis()),
            receipt,
            run_age_seconds,
            task_digests,
            stale_task_digests,
            result,
        });
    }
    let moved = !reads
        .list_pulls(repo, "open")
        .is_ok_and(|after| open == after);
    if moved {
        gaps.push("open inventory moved or could not be rechecked".into());
        for s in &mut snapshots {
            s.complete = false;
        }
    }
    let (queued_runs_total, queued_runs) = match reads.queued_runs(repo) {
        Ok((total, runs)) => (Some(total), runs),
        Err(_) => (None, Vec::new()),
    };
    let clusters = clusters(&members, &snapshots);
    let collisions: BTreeSet<_> = clusters
        .iter()
        .filter(|c| {
            !c.paths.is_empty() || c.candidate_supersession || c.why.iter().any(|w| w != "noise")
        })
        .flat_map(|c| c.members.iter().copied())
        .collect();
    for m in &mut members {
        m.overlap_unknown |= moved || !gaps.is_empty();
        if moved {
            m.checks.verdict = crate::pulls::Verdict::Unknown;
        }

        m.next_action = if m.state == "landed_awaiting_receipt" {
            "verify exact pushed-SHA receipt"
        } else if moved || m.gaps.iter().any(|g| g.contains("moved")) {
            "refresh moved head"
        } else if !m.stale_task_digests.is_empty() {
            "re-verify against updated Done-check (stale Task-Digest)"
        } else if m.overlap_unknown {
            "investigate missing access or scope"
        } else if collisions.contains(&m.detail.pull.number) {
            "compare implementations and credit contributors"
        } else if !m.blockers.is_empty() {
            "verify prerequisites"
        } else if m.checks.verdict != crate::pulls::Verdict::Passed {
            "investigate checks"
        } else if !m.gaps.is_empty() {
            "investigate evidence gaps"
        } else {
            "review changes"
        }
        .into();
    }
    members.sort_by_key(|m| {
        let n = m.detail.pull.number;
        let rank = if m.state == "landed_awaiting_receipt" {
            0
        } else if m.overlap_unknown
            || !m.blockers.is_empty()
            || m.checks.verdict != crate::pulls::Verdict::Passed
            || !m.gaps.is_empty()
            || collisions.contains(&n)
        {
            1
        } else {
            2
        };
        (
            rank,
            m.oldest_dependency.clone().unwrap_or_else(|| "~".into()),
            n,
        )
    });
    Ok(SwoopReport {
        schema: "swoop.v1".into(),
        repository,
        started_at,
        ended_at: now_rfc3339(),
        since,
        requests: reads.request_count() - start_count,
        members,
        clusters,
        snapshots,
        gaps,
        graph,
        queued_runs_total,
        queued_runs,
    })
}
