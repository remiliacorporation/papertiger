//! Canonical Papertiger 2.0 domain types and compact wire representations.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{PtError, PtResult};

pub const AUTHORITY_IDENTITY_KEY: &str = "authority";
pub const AUTHORITY_IDENTITY: &str = "papertiger.planner";
pub const SCHEMA_VERSION: i64 = 16;
pub const MAX_TAG_LEN: usize = 64;
pub const MAX_TITLE_LEN: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Goal,
    Feature,
    Change,
    Bug,
    Probe,
    Decision,
    Release,
    /// Legacy pre-1.0 kind kept read-only for historical rows.
    Work,
}

impl TaskKind {
    pub const ASSIGNABLE: &'static [Self] = &[
        Self::Goal,
        Self::Feature,
        Self::Change,
        Self::Bug,
        Self::Probe,
        Self::Decision,
        Self::Release,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Goal => "goal",
            Self::Feature => "feature",
            Self::Change => "change",
            Self::Bug => "bug",
            Self::Probe => "probe",
            Self::Decision => "decision",
            Self::Release => "release",
            Self::Work => "work",
        }
    }

    pub const fn handle_prefix(self) -> char {
        match self {
            Self::Goal => 'G',
            Self::Feature => 'F',
            Self::Change => 'C',
            Self::Bug => 'B',
            Self::Probe => 'P',
            Self::Decision => 'D',
            Self::Release => 'R',
            Self::Work => 'W',
        }
    }

    pub fn parse_assignable(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "goal" | "g" => Ok(Self::Goal),
            "feature" | "f" => Ok(Self::Feature),
            "change" | "c" => Ok(Self::Change),
            "bug" | "b" => Ok(Self::Bug),
            "probe" | "p" => Ok(Self::Probe),
            "decision" | "d" => Ok(Self::Decision),
            "release" | "r" => Ok(Self::Release),
            "work" | "w" => Err(PtError::invalid(
                "legacy kind 'work' cannot be assigned to new tasks; choose goal, feature, change, bug, probe, decision, or release",
            )),
            other => Err(PtError::invalid(format!(
                "unknown task kind '{other}'; choose goal, feature, change, bug, probe, decision, or release"
            ))),
        }
    }

    pub fn parse_any(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "work" | "w" => Ok(Self::Work),
            _ => Self::parse_assignable(s),
        }
    }

    pub fn format_handle(self, seq: i64) -> String {
        format!("{}-{seq}", self.handle_prefix())
    }
}

/// Parse a local task selector (`F-441`, `f-441`, `#441`, `441`) to its sequence number.
pub fn parse_task_selector(raw: &str) -> PtResult<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PtError::invalid("task selector must not be empty"));
    }
    let digits = if let Some(rest) = trimmed.strip_prefix('#') {
        rest
    } else if let Some((prefix, rest)) = trimmed.split_once('-') {
        if prefix.len() == 1
            && "GFCBPDRWgfcbpdrw".contains(prefix)
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            rest
        } else {
            return Err(PtError::invalid(format!(
                "'{raw}' is not a valid task handle or sequence number"
            )));
        }
    } else {
        trimmed
    };
    let seq = digits.parse::<i64>().map_err(|_| {
        PtError::invalid(format!(
            "'{raw}' is not a valid task handle (e.g. F-441) or sequence number"
        ))
    })?;
    if seq <= 0 {
        return Err(PtError::invalid(format!(
            "task sequence must be positive, got '{raw}'"
        )));
    }
    Ok(seq)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Proposed,
    InProgress,
    Done,
    Retired,
    Rejected,
}

impl TaskStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Retired => "retired",
            Self::Rejected => "rejected",
        }
    }

    pub const fn is_open(self) -> bool {
        matches!(self, Self::Proposed | Self::InProgress)
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_open()
    }

    pub const fn glyph(self) -> char {
        match self {
            Self::Proposed => '·',
            Self::InProgress => '>',
            Self::Done => '✓',
            Self::Retired => '−',
            Self::Rejected => '×',
        }
    }

    pub fn parse(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "proposed" | "open" => Ok(Self::Proposed),
            "in_progress" | "active" | "started" => Ok(Self::InProgress),
            "done" | "completed" => Ok(Self::Done),
            "retired" => Ok(Self::Retired),
            "rejected" => Ok(Self::Rejected),
            other => Err(PtError::invalid(format!(
                "unknown task status '{other}'; choose proposed, in_progress, done, retired, or rejected"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Now,
    Next,
    Later,
}

impl Priority {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::Next => "next",
            Self::Later => "later",
        }
    }

    pub const fn rank(self) -> i64 {
        match self {
            Self::Now => 0,
            Self::Next => 1,
            Self::Later => 2,
        }
    }

    pub fn parse(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "now" | "high" | "urgent" => Ok(Self::Now),
            "next" | "normal" | "default" => Ok(Self::Next),
            "later" | "low" => Ok(Self::Later),
            other => Err(PtError::invalid(format!(
                "unknown priority '{other}'; choose now, next, or later"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Active,
    Paused,
    Done,
    Retired,
}

impl PlanStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Retired => "retired",
        }
    }

    pub fn parse(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "paused" => Ok(Self::Paused),
            "done" => Ok(Self::Done),
            "retired" => Ok(Self::Retired),
            other => Err(PtError::invalid(format!(
                "unknown plan status '{other}'; choose active, paused, done, or retired"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    Test,
    Benchmark,
    Review,
    Capture,
    Fixture,
    Build,
    Doc,
    External,
    Other,
}

impl GateKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Benchmark => "benchmark",
            Self::Review => "review",
            Self::Capture => "capture",
            Self::Fixture => "fixture",
            Self::Build => "build",
            Self::Doc => "doc",
            Self::External => "external",
            Self::Other => "other",
        }
    }

    pub fn parse(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "test" => Ok(Self::Test),
            "benchmark" => Ok(Self::Benchmark),
            "review" => Ok(Self::Review),
            "capture" => Ok(Self::Capture),
            "fixture" => Ok(Self::Fixture),
            "build" => Ok(Self::Build),
            "doc" => Ok(Self::Doc),
            "external" => Ok(Self::External),
            "other" => Ok(Self::Other),
            other => Err(PtError::invalid(format!(
                "unknown gate kind '{other}'; choose test, benchmark, review, capture, fixture, build, doc, external, or other"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateStatus {
    Open,
    Resolved,
    Waived,
}

impl GateStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
            Self::Waived => "waived",
        }
    }

    pub fn parse(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(Self::Open),
            "resolved" => Ok(Self::Resolved),
            "waived" => Ok(Self::Waived),
            other => Err(PtError::invalid(format!("unknown gate status '{other}'"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    PullRequest,
    Issue,
    Review,
    Adr,
    Input,
    Other,
}

impl ReferenceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PullRequest => "pull_request",
            Self::Issue => "issue",
            Self::Review => "review",
            Self::Adr => "adr",
            Self::Input => "input",
            Self::Other => "other",
        }
    }

    pub fn parse(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pull_request" | "pr" => Ok(Self::PullRequest),
            "issue" => Ok(Self::Issue),
            "review" => Ok(Self::Review),
            "adr" => Ok(Self::Adr),
            "input" => Ok(Self::Input),
            "other" => Ok(Self::Other),
            other => Err(PtError::invalid(format!(
                "unknown reference kind '{other}'; choose pull_request, issue, review, adr, input, or other"
            ))),
        }
    }
}

/// Optional provenance stored once per session rather than duplicated on every event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_key: String,
    pub actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub source: ProvenanceSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceSource {
    Harness,
    Environment,
    Flag,
    Human,
    Unobserved,
}

impl ProvenanceSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Harness => "harness",
            Self::Environment => "environment",
            Self::Flag => "flag",
            Self::Human => "human",
            Self::Unobserved => "unobserved",
        }
    }
}

/// Four independent evidence judgments: integrity, applicability, outcome, and authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceIntegrity {
    Verified,
    Mismatch,
    Missing,
    Unhashed,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceApplicability {
    Current,
    Stale,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceOutcome {
    Pass,
    Fail,
    Recorded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceAuthority {
    TrustedCi,
    HumanAttestation,
    AgentReport,
    ExternalObservation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceJudgment {
    pub task_handle: String,
    pub gate_name: String,
    pub locator: String,
    pub scheme: String,
    pub integrity: EvidenceIntegrity,
    pub applicability: EvidenceApplicability,
    pub outcome: EvidenceOutcome,
    pub authority: EvidenceAuthority,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_commit: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub changed_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub plan_id: i64,
    pub slug: String,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub intent: String,
    pub status: PlanStatus,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanSummary {
    pub slug: String,
    pub title: String,
    pub status: PlanStatus,
    pub proposed: usize,
    pub in_progress: usize,
    pub done: usize,
    pub retired: usize,
    pub rejected: usize,
    pub ready: usize,
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub open_by_kind: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub task_id: i64,
    pub seq: i64,
    pub handle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    pub plan: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub intent: String,
    pub kind: TaskKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    pub status: TaskStatus,
    pub priority: Priority,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_epoch: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactTask {
    pub seq: i64,
    pub handle: String,
    pub plan: String,
    pub title: String,
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub priority: Priority,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(skip_serializing_if = "is_zero", default)]
    pub unlocks: usize,
    #[serde(skip_serializing_if = "is_zero", default)]
    pub open_gates: usize,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub blockers: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_state: Option<String>,
}

fn is_zero(v: &usize) -> bool {
    *v == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gate {
    pub name: String,
    pub kind: GateKind,
    pub requirement: String,
    pub status: GateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_locator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitAssociation {
    pub repository: String,
    pub commit_oid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub recorded_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalReference {
    pub kind: ReferenceKind,
    pub locator: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub recorded_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    pub event_id: i64,
    pub at: String,
    pub actor: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub entity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_name: Option<String>,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub handle: String,
    pub plan: String,
    pub status: TaskStatus,
    pub title: String,
    pub match_source: String,
    pub excerpt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub query: String,
    pub total: usize,
    pub total_is_lower_bound: bool,
    pub hits: Vec<SearchHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Attention-routed triage buckets computed locally in SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionGroup {
    NeedsYou,
    Conflicts,
    ReadyToReview,
    Running,
    Ready,
    Waiting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxItem {
    pub handle: String,
    pub plan: String,
    pub title: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxSnapshot {
    pub head_event_id: i64,
    pub needs_you: Vec<InboxItem>,
    pub conflicts: Vec<InboxItem>,
    pub ready_to_review: Vec<InboxItem>,
    pub running: Vec<InboxItem>,
    pub ready_count: usize,
    pub ready_sample: Vec<InboxItem>,
    pub waiting_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrientSnapshot {
    pub authority: String,
    pub head_event_id: i64,
    pub head_digest: String,
    pub plans: Vec<PlanSummary>,
    pub mine: Vec<CompactTask>,
    pub ready: Vec<CompactTask>,
    pub conflicts: usize,
    pub stale_evidence: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRef {
    pub seq: i64,
    pub handle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<TaskStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDetail {
    pub task: Task,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_ref: Option<TaskRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement_ref: Option<TaskRef>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub ancestry: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub ancestry_refs: Vec<TaskRef>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub deps: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub dep_refs: Vec<TaskRef>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub dependents: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub children: Vec<CompactTask>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub gates: Vec<Gate>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub commits: Vec<CommitAssociation>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub references: Vec<ExternalReference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pickup_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_note: Option<EventRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub recent_events: Vec<EventRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work_urls: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub open_conflicts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtreeBrief {
    pub root: CompactTask,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub intent: String,
    pub total_descendants: usize,
    pub done_descendants: usize,
    pub open_descendants: usize,
    pub ready: Vec<CompactTask>,
    pub open_gates: Vec<(String, String, String)>,
    pub recent_results: Vec<(String, String)>,
    pub recent_notes: Vec<(String, i64, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Human,
    Agent,
    Json,
}

impl OutputFormat {
    pub fn parse(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "human" | "text" => Ok(Self::Human),
            "agent" | "compact" => Ok(Self::Agent),
            "json" => Ok(Self::Json),
            other => Err(PtError::invalid(format!(
                "unknown output format '{other}'; choose human, agent, or json"
            ))),
        }
    }
}
