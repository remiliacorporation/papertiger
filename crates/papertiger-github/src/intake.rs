//! Read-only graph traversal. Only an explicit, matching admission can mutate the planner.
use crate::transport::{GitHubTransport, RemoteIssueSnapshot};
use papertiger_core::{
    AdmissionReceipt, AdmissionTarget, BodyDialect, Coverage, IssueAdmission, IssueEdge, IssueKey,
    IssueState, PtError, PtResult, RepoSlug, SessionInfo, TaskKind, WorkObservation, now_rfc3339,
    parse_issue_body, sha256_hex,
};
use papertiger_store::Store;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy)]
pub struct ScanBudget {
    pub nodes: usize,
}
impl Default for ScanBudget {
    fn default() -> Self {
        Self { nodes: 128 }
    }
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Settlement {
    Open,
    ClosedUnverified,
    Unknown,
    Cycle,
    Verified,
}
#[derive(Debug, Clone, Serialize)]
pub struct GraphNode {
    pub key: IssueKey,
    pub state: IssueState,
    pub state_reason: Option<String>,
    pub updated_at: String,
    pub settlement: Settlement,
    pub blockers: Vec<IssueEdge>,
    pub children: Vec<IssueEdge>,
    pub parent: Option<IssueEdge>,
    pub gaps: Vec<String>,
}
#[derive(Default, Debug, Clone, Serialize)]
pub struct IssueGraph {
    pub nodes: BTreeMap<i64, GraphNode>,
    pub frontier: BTreeMap<i64, IssueKey>,
    pub dependency_cycles: Vec<Vec<i64>>,
    pub hierarchy_cycles: Vec<Vec<i64>>,
}

fn edges(data: &Coverage<Vec<IssueEdge>>) -> Vec<IssueEdge> {
    let mut out = data.data().cloned().unwrap_or_default();
    out.sort_by_key(|e| e.issue.id);
    out
}
fn node(s: &RemoteIssueSnapshot) -> GraphNode {
    let mut gaps = Vec::new();
    for reason in [
        s.parent.gap(),
        s.blocked_by.gap(),
        s.sub_issues.gap(),
        s.labels.gap(),
        s.assignees.gap(),
        s.linked_prs.gap(),
    ]
    .into_iter()
    .flatten()
    {
        gaps.push(reason.into());
    }
    let settlement =
        if s.parent.gap().is_some() || s.blocked_by.gap().is_some() || s.sub_issues.gap().is_some()
        {
            Settlement::Unknown
        } else if s.state == IssueState::Closed {
            Settlement::ClosedUnverified
        } else {
            Settlement::Open
        };
    GraphNode {
        key: s.key.clone(),
        state: s.state,
        state_reason: s.state_reason.clone(),
        updated_at: s.updated_at.clone(),
        settlement,
        blockers: edges(&s.blocked_by),
        children: edges(&s.sub_issues),
        parent: s.parent.data().cloned().flatten(),
        gaps,
    }
}

// Iterative Kosaraju on separate directed graphs: parent -> child, issue -> prerequisite.
fn cycles(adj: &BTreeMap<i64, BTreeSet<i64>>) -> Vec<Vec<i64>> {
    let mut rev = BTreeMap::<i64, Vec<i64>>::new();
    for (&id, targets) in adj {
        for &to in targets {
            rev.entry(to).or_default().push(id);
        }
    }
    let mut seen = BTreeSet::new();
    let mut order = Vec::new();
    for &id in adj.keys() {
        let mut stack = vec![(id, false)];
        while let Some((v, done)) = stack.pop() {
            if done {
                order.push(v);
            } else if seen.insert(v) {
                stack.push((v, true));
                if let Some(arcs) = adj.get(&v) {
                    stack.extend(arcs.iter().map(|&to| (to, false)));
                }
            }
        }
    }
    seen.clear();
    let mut out = Vec::new();
    for id in order.into_iter().rev() {
        let mut stack = vec![id];
        let mut component = Vec::new();
        while let Some(v) = stack.pop() {
            if seen.insert(v) {
                component.push(v);
                if let Some(arcs) = rev.get(&v) {
                    stack.extend(arcs);
                }
            }
        }
        if component.len() > 1
            || (component.len() == 1 && adj.get(&id).is_some_and(|targets| targets.contains(&id)))
        {
            component.sort();
            out.push(component);
        }
    }
    out.sort();
    out
}

pub fn observe_graph(
    gh: &dyn GitHubTransport,
    roots: &[IssueKey],
    budget: ScanBudget,
) -> PtResult<IssueGraph> {
    traverse(gh, roots, budget, &mut BTreeMap::new())
}
pub(crate) fn traverse(
    gh: &dyn GitHubTransport,
    roots: &[IssueKey],
    budget: ScanBudget,
    cache: &mut BTreeMap<i64, RemoteIssueSnapshot>,
) -> PtResult<IssueGraph> {
    let mut graph = IssueGraph::default();
    let mut queue = VecDeque::from(roots.to_vec());
    let mut locators = BTreeMap::new();
    let mut identities = BTreeMap::new();
    let mut node_ids = BTreeMap::new();
    let mut deps = BTreeMap::<i64, BTreeSet<i64>>::new();
    let mut tree = BTreeMap::<i64, BTreeSet<i64>>::new();
    while let Some(key) = queue.pop_front() {
        key.validate()?;
        let id = key.id;
        if locators
            .insert((key.repository.id, key.number), id)
            .is_some_and(|old| old != id)
            || node_ids
                .insert(key.node_id.clone(), id)
                .is_some_and(|old| old != id)
        {
            return Err(PtError::conflict("ambiguous issue locator"));
        }
        if let Some(old) = identities.insert(id, key.clone()) {
            if old != key {
                return Err(PtError::conflict("issue moved during scan"));
            }
            continue;
        }
        if identities.len() > budget.nodes {
            graph.frontier.insert(id, key);
            continue;
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = cache.entry(id) {
            match gh.fetch_issue(&key.repository.full_name, key.number) {
                Ok(snapshot) => {
                    entry.insert(snapshot);
                }
                Err(err) if roots.contains(&key) => return Err(err),
                Err(_) => {
                    graph.frontier.insert(id, key);
                    continue;
                }
            }
        }
        let snap = &cache[&id];
        if snap.key != key {
            return Err(PtError::conflict(
                "remote identity mismatch during traversal",
            ));
        }
        let n = node(snap);
        for e in &n.blockers {
            deps.entry(id).or_default().insert(e.issue.id);
            queue.push_back(e.issue.clone());
        }
        for e in &n.children {
            tree.entry(id).or_default().insert(e.issue.id);
            queue.push_back(e.issue.clone());
        }
        if let Some(e) = &n.parent {
            tree.entry(e.issue.id).or_default().insert(id);
        }
        graph.nodes.insert(id, n);
    }
    graph.dependency_cycles = cycles(&deps);
    graph.hierarchy_cycles = cycles(&tree);
    for &id in graph
        .dependency_cycles
        .iter()
        .chain(&graph.hierarchy_cycles)
        .flatten()
    {
        if let Some(n) = graph.nodes.get_mut(&id) {
            n.settlement = Settlement::Cycle;
        }
    }
    Ok(graph)
}

pub(crate) fn projection(
    s: &RemoteIssueSnapshot,
    graph: &IssueGraph,
    binding_id: i64,
) -> PtResult<(WorkObservation, Vec<String>)> {
    let root = graph
        .nodes
        .get(&s.key.id)
        .ok_or_else(|| PtError::external("root not observed"))?;
    let mut holds = Vec::new();
    if !graph.dependency_cycles.is_empty() {
        holds.push("dependencies".into());
    }
    if !graph.hierarchy_cycles.is_empty() {
        holds.push("hierarchy".into());
    }
    if !graph.frontier.is_empty()
        || graph
            .nodes
            .values()
            .any(|n| n.settlement == Settlement::Unknown)
    {
        holds.push("incomplete_graph".into());
    }
    let labels = s.labels.data().cloned().unwrap_or_default();
    let assignees = s.assignees.data().cloned().unwrap_or_default();
    let parsed = parse_issue_body(s.body.as_deref().unwrap_or(""), &labels);
    let body_digest = match &s.body {
        Some(raw) => sha256_hex(raw.as_bytes()),
        None => sha256_hex(&[0xff]),
    };
    let coverage = serde_json::json!({"gaps":root.gaps,"frontier":graph.frontier});
    let relations = serde_json::to_value(graph)?;
    let remote_digest = sha256_hex(&serde_json::to_vec(
        &serde_json::json!({"key":s.key,"title":s.title,"body":s.body,"labels":labels,"assignees":assignees,"coverage":coverage,"relations":relations}),
    )?);
    let blocking_count = holds.len()
        + root.blockers.len()
        + root.children.len()
        + usize::from(s.state == IssueState::Closed);
    Ok((
        WorkObservation {
            binding_id,
            source: "github".into(),
            remote_digest,
            body_digest,
            state_reason: s.state_reason.clone(),
            raw_title: s.title.clone(),
            raw_body: s.body.clone(),
            updated_remote_at: Some(s.updated_at.clone()),
            dialect: parsed.analysis.dialect.as_str().into(),
            coverage,
            relations,
            blocking_count,
            remote_state: s.state.as_str().into(),
            assignees,
            labels,
            linked_prs: s.linked_prs.data().cloned().unwrap_or_default(),
            observed_at: now_rfc3339(),
            structured_complete: parsed.structured_complete,
        },
        holds,
    ))
}

#[derive(Default, Debug, Clone)]
pub struct IntakeRequest {
    pub issue: Option<String>,
    pub repo: Option<String>,
    pub scan: bool,
    pub state: Option<String>,
    pub attach: Option<i64>,
    pub operation: Option<String>,
    pub create: bool,
    pub plan: Option<String>,
    pub kind: Option<TaskKind>,
    pub parent: Option<i64>,
    pub confirm: Option<String>,
    pub adopt_plain: bool,
}
#[derive(Default, Debug, Serialize)]
pub struct IntakeReport {
    pub issues: Vec<IssueKey>,
    pub title: Option<String>,
    pub graph: Option<IssueGraph>,
    pub raw_digest: Option<String>,
    pub snapshot_digest: Option<String>,
    pub dialect: Option<BodyDialect>,
    pub target: Option<AdmissionTarget>,
    pub adopt_plain: bool,
    pub admission: Option<AdmissionReceipt>,
    pub operation: Option<String>,
}
impl IntakeRequest {
    pub fn validate(&self) -> PtResult<Option<AdmissionTarget>> {
        let bad = || {
            PtError::invalid(
                "use one issue or --repo OWNER/REPO --scan; attach or create only with a single issue",
            )
        };
        if let Some(op) = &self.operation
            && (self.attach.is_none()
                || self.adopt_plain
                || self.scan
                || self.create
                || papertiger_core::validate_uuid_v7(op).is_err())
        {
            return Err(bad());
        }
        if self.scan {
            RepoSlug::parse(self.repo.as_deref().ok_or_else(bad)?)?;
            if self.issue.is_some()
                || !matches!(
                    self.state.as_deref(),
                    None | Some("open" | "closed" | "all")
                )
                || self.create
                || self.attach.is_some()
            {
                return Err(bad());
            }
        } else {
            RepoSlug::issue(self.issue.as_deref().ok_or_else(bad)?)?;
            if self.repo.is_some() || self.state.is_some() {
                return Err(bad());
            }
        }
        if let Some(confirm) = &self.confirm
            && (confirm.len() != 64 || !confirm.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(PtError::invalid("confirm requires snapshot SHA-256"));
        }
        if self.create {
            if self.attach.is_some() || self.adopt_plain {
                return Err(bad());
            }
            let plan = self
                .plan
                .clone()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(bad)?;
            return Ok(Some(AdmissionTarget::Create {
                plan,
                kind: self.kind.filter(|k| *k != TaskKind::Work).ok_or_else(bad)?,
                parent: self.parent,
            }));
        }
        if self.plan.is_some()
            || self.kind.is_some()
            || self.parent.is_some()
            || (self.attach.is_none() && (self.adopt_plain || self.confirm.is_some()))
        {
            return Err(bad());
        }
        Ok(self.attach.map(AdmissionTarget::Attach))
    }
}

pub fn intake(
    gh: &dyn GitHubTransport,
    session: &SessionInfo,
    db: &std::path::Path,
    req: &IntakeRequest,
) -> PtResult<IntakeReport> {
    let target = req.validate()?;
    if req.scan {
        let issues = gh.list_issues(
            req.repo
                .as_deref()
                .ok_or_else(|| PtError::invalid("missing repository"))?,
            req.state.as_deref().unwrap_or("open"),
        )?;
        return Ok(IntakeReport {
            issues,
            ..Default::default()
        });
    }
    let (repo, number) = RepoSlug::issue(
        req.issue
            .as_deref()
            .ok_or_else(|| PtError::invalid("missing issue"))?,
    )?;
    let snap = gh.fetch_issue(repo.as_str(), number)?;
    snap.key.validate()?;
    if snap.key.number != number
        || !snap
            .key
            .repository
            .full_name
            .eq_ignore_ascii_case(repo.as_str())
    {
        return Err(PtError::conflict("issue moved; review target"));
    }
    let mut cache = BTreeMap::from([(snap.key.id, snap.clone())]);
    let graph = traverse(
        gh,
        std::slice::from_ref(&snap.key),
        ScanBudget::default(),
        &mut cache,
    )?;
    let (obs, holds) = projection(&snap, &graph, 0)?;
    let mut report = IntakeReport {
        issues: vec![snap.key.clone()],
        title: Some(snap.title),
        graph: Some(graph),
        raw_digest: Some(obs.body_digest.clone()),
        snapshot_digest: Some(obs.remote_digest.clone()),
        dialect: Some(
            parse_issue_body(snap.body.as_deref().unwrap_or(""), &obs.labels)
                .analysis
                .dialect,
        ),
        target: target.clone(),
        adopt_plain: req.adopt_plain,
        admission: None,
        operation: req.operation.clone(),
    };
    if let Some(target) = target {
        let input = IssueAdmission {
            key: snap.key,
            target,
            observation: obs,
            holds,
            adopt_plain: req.adopt_plain,
            expected: req.confirm.clone().unwrap_or_default(),
        };
        let preview = Store::open_read_only(db)?;
        let digest = if let Some(op) = &req.operation {
            if gh.repository(repo.as_str())?.key != input.key.repository {
                return Err(PtError::conflict("recovery repository changed"));
            }
            preview.operation_admission_digest(op, &input)?
        } else {
            preview.admission_digest(&input)?
        };
        if req.confirm.is_some() {
            if input.expected != digest {
                return Err(PtError::stale("intake preview changed; preview again"));
            }
            let mut store = Store::open_read_write(db)?;
            report.admission = Some(if let Some(op) = &req.operation {
                store.admit_operation(session, op, &input)?
            } else {
                store.admit_issue(session, &input)?
            });
        }
        report.snapshot_digest = Some(digest);
    }
    Ok(report)
}
