//! Portable multiplayer work algebra (`work.contract.v1`, `work.conflict.v2`),
//! zero-lock-in GitHub Markdown rendering/parsing, and honest 3-way reconciliation.

use serde::{Deserialize, Serialize};

use crate::digest::sha256_hex;
use crate::error::PtResult;
use crate::model::TaskKind;
use crate::privacy::require_leak_free;

pub const WORK_CONTRACT_SCHEMA: &str = "work.contract.v1";
pub const WORK_CONFLICT_SCHEMA: &str = "work.conflict.v2";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceCriterion {
    pub text: String,
    #[serde(default)]
    pub checked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationSpec {
    pub check: String,
}

/// Explicitly authored public work contract compiled to GitHub Issues, cloud briefs,
/// or external execution adapters. Never contains private notes, handles, or sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkContract {
    pub schema: String,
    pub uid: String,
    pub title: String,
    pub kind: TaskKind,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance: Vec<AcceptanceCriterion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification: Vec<VerificationSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proof: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs_uids: Vec<String>,
}

impl WorkContract {
    pub fn validate_public(&self) -> PtResult<()> {
        require_leak_free("public title", &self.title)?;
        require_leak_free("public outcome", &self.outcome)?;
        if self.title.trim().is_empty()
            || self.title.trim() != self.title
            || self.title.chars().any(char::is_control)
            || self.outcome.trim().is_empty()
            || self.outcome.trim() != self.outcome
            || self.outcome.chars().any(|c| c.is_control() && c != '\n')
            || self
                .acceptance
                .iter()
                .map(|a| &a.text)
                .chain(self.proof.iter())
                .chain(self.verification.iter().map(|v| &v.check))
                .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
        {
            return Err(crate::PtError::invalid(
                "nonblank plain public fields required",
            ));
        }
        for a in &self.acceptance {
            require_leak_free("acceptance criterion", &a.text)?;
        }
        for s in &self.scope {
            crate::privacy::validate_scope(s)?;
        }
        for v in &self.verification {
            require_leak_free("verification check", &v.check)?;
        }
        for p in &self.proof {
            require_leak_free("proof requirement", p)?;
        }
        Ok(())
    }

    /// Semantic digest of definition (title + outcome + scope), independent of transport URLs.
    pub fn definition_digest(&self) -> String {
        let canonical = serde_json::json!({
            "title": self.title.trim(),
            "kind": self.kind.as_str(),
            "outcome": self.outcome.trim(),
            "scope": self.scope,
        });
        sha256_hex(canonical.to_string().as_bytes())
    }

    /// Separate semantic digest of acceptance & proof obligations so priority changes never invalidate proofs.
    pub fn acceptance_digest(&self) -> String {
        let canonical = serde_json::json!({
            "acceptance": self.acceptance,
            "verification": self.verification,
            "proof": self.proof,
        });
        sha256_hex(canonical.to_string().as_bytes())
    }

    /// Combined canonical revision digest of the whole contract.
    pub fn revision_digest(&self) -> String {
        let canonical = serde_json::json!({
            "def": self.definition_digest(),
            "acc": self.acceptance_digest(),
            "parent": self.parent_uid,
            "needs": self.needs_uids,
        });
        sha256_hex(canonical.to_string().as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityState {
    Pending,
    Legacy,
    Confirmed,
    Ambiguous,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyMode {
    Observe,
    OwnedPlain,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkBinding {
    pub binding_id: i64,
    pub repository_id: Option<i64>,
    pub remote_issue_id: Option<i64>,
    pub identity_state: IdentityState,
    pub body_mode: BodyMode,
    pub generation: i64,
    pub work_uid: String,
    pub backend: String,
    pub repository: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
    pub base_revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRevision {
    pub revision_digest: String,
    pub work_uid: String,
    pub contract: WorkContract,
    pub source: String,
    pub observed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkObservation {
    pub binding_id: i64,
    pub state_reason: Option<String>,
    pub raw_title: String,
    pub raw_body: Option<String>,
    pub updated_remote_at: Option<String>,
    pub remote_digest: String,
    pub dialect: String,
    pub coverage: serde_json::Value,
    pub relations: serde_json::Value,
    pub blocking_count: usize,
    pub source: String,
    pub remote_state: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignees: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_prs: Vec<ObservedPr>,
    pub observed_at: String,
    pub body_digest: String,
    pub structured_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedPr {
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub base_oid: Option<String>,
    #[serde(default)]
    pub merge_oid: Option<String>,
    #[serde(default)]
    pub review_state: Option<String>,
    #[serde(default)]
    pub coverage: Option<String>,
    #[serde(default)]
    pub detail_confirmed: bool,
    #[serde(default)]
    pub merged_at: Option<String>,
    pub number: i64,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkField {
    Title,
    Kind,
    Outcome,
    Acceptance,
    Scope,
    Verification,
    Proof,
    Parent,
    Needs,
}
impl WorkField {
    pub const ALL: [Self; 9] = [
        Self::Title,
        Self::Kind,
        Self::Outcome,
        Self::Acceptance,
        Self::Scope,
        Self::Verification,
        Self::Proof,
        Self::Parent,
        Self::Needs,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Kind => "kind",
            Self::Outcome => "outcome",
            Self::Acceptance => "acceptance",
            Self::Scope => "scope",
            Self::Verification => "verification",
            Self::Proof => "proof",
            Self::Parent => "parent",
            Self::Needs => "needs",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "field",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum FieldValue {
    Title(String),
    Kind(TaskKind),
    Outcome(String),
    Acceptance(Vec<AcceptanceCriterion>),
    Scope(Vec<String>),
    Verification(Vec<VerificationSpec>),
    Proof(Vec<String>),
    Parent(Option<String>),
    Needs(Vec<String>),
}
impl FieldValue {
    pub fn field(&self) -> WorkField {
        match self {
            Self::Title(_) => WorkField::Title,
            Self::Kind(_) => WorkField::Kind,
            Self::Outcome(_) => WorkField::Outcome,
            Self::Acceptance(_) => WorkField::Acceptance,
            Self::Scope(_) => WorkField::Scope,
            Self::Verification(_) => WorkField::Verification,
            Self::Proof(_) => WorkField::Proof,
            Self::Parent(_) => WorkField::Parent,
            Self::Needs(_) => WorkField::Needs,
        }
    }
}
impl WorkContract {
    pub fn value(&self, f: WorkField) -> FieldValue {
        match f {
            WorkField::Title => FieldValue::Title(self.title.clone()),
            WorkField::Kind => FieldValue::Kind(self.kind),
            WorkField::Outcome => FieldValue::Outcome(self.outcome.clone()),
            WorkField::Acceptance => FieldValue::Acceptance(self.acceptance.clone()),
            WorkField::Scope => FieldValue::Scope(self.scope.clone()),
            WorkField::Verification => FieldValue::Verification(self.verification.clone()),
            WorkField::Proof => FieldValue::Proof(self.proof.clone()),
            WorkField::Parent => FieldValue::Parent(self.parent_uid.clone()),
            WorkField::Needs => FieldValue::Needs(self.needs_uids.clone()),
        }
    }
    pub fn set_value(&mut self, v: FieldValue) -> PtResult<()> {
        match v {
            FieldValue::Title(v) => self.title = v,
            FieldValue::Kind(v) => self.kind = v,
            FieldValue::Outcome(v) => self.outcome = v,
            FieldValue::Acceptance(v) => self.acceptance = v,
            FieldValue::Scope(v) => self.scope = v,
            FieldValue::Verification(v) => self.verification = v,
            FieldValue::Proof(v) => self.proof = v,
            FieldValue::Parent(v) => self.parent_uid = v,
            FieldValue::Needs(v) => self.needs_uids = v,
        }
        self.needs_uids.sort();
        self.needs_uids.dedup();
        Ok(())
    }
    pub fn obligation_digest(&self) -> String {
        let mut needs = self.needs_uids.clone();
        needs.sort();
        needs.dedup();
        sha256_hex(
            serde_json::json!([
                self.kind,
                self.outcome,
                self.scope,
                self.acceptance.iter().map(|a| &a.text).collect::<Vec<_>>(),
                self.verification,
                self.proof,
                self.parent_uid,
                needs
            ])
            .to_string()
            .as_bytes(),
        )
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldConflict {
    pub field: WorkField,
    pub base: FieldValue,
    pub local: FieldValue,
    pub remote: FieldValue,
    pub invalidates_proofs: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    Field(Box<FieldConflict>),
    Structural(String),
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkConflict {
    pub schema: String,
    pub binding_id: Option<i64>,
    pub conflict_id: String,
    pub work_uid: String,
    pub field: String,
    pub kind: ConflictKind,
    pub invalidates_proofs: bool,
    pub resolution: Option<String>,
    pub status: String,
    pub token: Option<String>,
    pub detected_at: String,
}
#[derive(Debug, Clone)]
pub enum Resolution {
    KeepLocal,
    TakeRemote,
    Merged(FieldValue),
}
#[derive(Debug, Clone)]
pub struct ResolveRequest {
    pub id: String,
    pub token: String,
    pub choice: Resolution,
}
impl ResolveRequest {
    pub fn parse(
        id: String,
        token: String,
        choice: &str,
        value: Option<serde_json::Value>,
    ) -> PtResult<Self> {
        crate::validate_sha256(&token)?;
        let choice = match (choice, value) {
            ("keep_local", None) => Resolution::KeepLocal,
            ("take_remote", None) => Resolution::TakeRemote,
            ("merged", Some(v)) => Resolution::Merged(serde_json::from_value(v)?),
            _ => {
                return Err(crate::PtError::invalid(
                    "merged alone requires a typed value",
                ));
            }
        };
        Ok(Self { id, token, choice })
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub merged: WorkContract,
    pub conflicts: Vec<FieldConflict>,
    pub changed_remotely: bool,
    pub changed_locally: bool,
    pub acceptance_changed: bool,
    pub needs_confirmation: Vec<WorkField>,
}
pub fn reconcile_three_way(
    base: &WorkContract,
    local: &WorkContract,
    remote: &WorkContract,
    _now_iso: &str,
) -> ReconcileOutcome {
    let mut merged = local.clone();
    let mut conflicts = vec![];
    let mut changed_remotely = false;
    let mut changed_locally = false;
    let mut needs_confirmation = vec![];
    for field in WorkField::ALL {
        let b = base.value(field);
        let l = local.value(field);
        let r = remote.value(field);
        changed_remotely |= r != b;
        changed_locally |= l != b;
        if l == r {
            continue;
        }
        if l == b {
            merged
                .set_value(r)
                .expect("typed field assignment is infallible");
        } else {
            needs_confirmation.push(field);
            if r != b {
                conflicts.push(FieldConflict {
                    field,
                    base: b,
                    local: l,
                    remote: r,
                    invalidates_proofs: field != WorkField::Title,
                });
            }
        }
    }
    ReconcileOutcome {
        acceptance_changed: merged.obligation_digest() != local.obligation_digest(),
        merged,
        conflicts,
        changed_remotely,
        changed_locally,
        needs_confirmation,
    }
}
pub use crate::issue_body::{
    BodyAnalysis, BodyDialect, DoneCheck, ParsedGitHubIssue, parse_github_markdown,
    parse_issue_body, render_github_markdown,
};

/// Render a self-contained public brief (400-1200 tokens) for a local or cloud worker
/// with nothing installed. Checked by `validate_public()` before leaving.
pub fn render_public_brief(
    contract: &WorkContract,
    repository: &str,
    base_commit: Option<&str>,
    issue_url: Option<&str>,
    dependency_outcomes: &[(String, String)],
) -> PtResult<String> {
    contract.validate_public()?;
    require_leak_free("repository", repository)?;
    if let Some(url) = issue_url {
        require_leak_free("issue URL", url)?;
    }
    for (title, outcome) in dependency_outcomes {
        require_leak_free("dependency title", title)?;
        require_leak_free("dependency outcome", outcome)?;
    }

    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", contract.title.trim()));
    out.push_str(&format!("- Repository: `{repository}`\n"));
    if let Some(base) = base_commit {
        out.push_str(&format!("- Base commit: `{base}`\n"));
    }
    if let Some(url) = issue_url {
        out.push_str(&format!("- Reference: {url}\n"));
    }
    out.push_str(&format!(
        "- Contract digest: `{}`\n\n",
        &contract.revision_digest()[..16]
    ));

    out.push_str(&render_github_markdown(contract)?);

    if !dependency_outcomes.is_empty() {
        out.push_str("\n## Completed Prerequisites\n\n");
        for (title, outcome) in dependency_outcomes {
            out.push_str(&format!("- **{title}**: {outcome}\n"));
        }
    }

    out.push_str("\n## Return Contract\n\n");
    out.push_str("- Open or update a pull request against the repository's default branch.\n");
    out.push_str("- Follow the repository's pull request template and required checks.\n");
    out.push_str("- State what changed, which checks ran, and any unverified limitations.\n");
    Ok(out)
}

impl ObservedPr {
    pub fn is_reviewable(&self) -> bool {
        self.detail_confirmed
            && self.coverage.as_deref() == Some("complete")
            && self.id.is_some_and(|id| id > 0)
            && self.repository.is_some()
            && self.head_oid.is_some()
            && self.base_oid.is_some()
            && self.state.eq_ignore_ascii_case("open")
            && self.merged_at.is_none()
            && !self.is_draft
    }
}
