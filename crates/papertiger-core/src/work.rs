//! Portable multiplayer work algebra (`work.contract.v1`, `work.conflict.v1`),
//! zero-lock-in GitHub Markdown rendering/parsing, and honest 3-way reconciliation.

use serde::{Deserialize, Serialize};

use crate::digest::sha256_hex;
use crate::error::PtResult;
use crate::model::TaskKind;
use crate::privacy::require_leak_free;

pub const WORK_CONTRACT_SCHEMA: &str = "work.contract.v1";
pub const WORK_CONFLICT_SCHEMA: &str = "work.conflict.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCriterion {
    pub text: String,
    #[serde(default)]
    pub checked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        for a in &self.acceptance {
            require_leak_free("acceptance criterion", &a.text)?;
        }
        for s in &self.scope {
            require_leak_free("scope path", s)?;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkConflict {
    /// None only for legacy holds or pure merge results not yet bound by the store.
    pub binding_id: Option<i64>,
    pub conflict_id: String,
    pub work_uid: String,
    pub field: String,
    pub base_value: String,
    pub local_value: String,
    pub remote_value: String,
    pub invalidates_proofs: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    pub detected_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub merged: WorkContract,
    pub conflicts: Vec<WorkConflict>,
    pub changed_remotely: bool,
    pub changed_locally: bool,
    pub acceptance_changed: bool,
}

/// Honest 3-way reconciliation across (Base, Local, Remote).
///
/// Disjoint edits converge cleanly; concurrent edits to the same semantic field never silently
/// overwrite either side — they materialize explicit `WorkConflict` objects.
pub fn reconcile_three_way(
    base: &WorkContract,
    local: &WorkContract,
    remote: &WorkContract,
    now_iso: &str,
) -> ReconcileOutcome {
    let mut merged = base.clone();
    let mut conflicts = Vec::new();
    let mut changed_remotely = false;
    let mut changed_locally = false;
    let mut acceptance_changed = false;

    // 1. Title
    match (local.title != base.title, remote.title != base.title) {
        (false, false) => {}
        (true, false) => {
            merged.title = local.title.clone();
            changed_locally = true;
        }
        (false, true) => {
            merged.title = remote.title.clone();
            changed_remotely = true;
        }
        (true, true) if local.title == remote.title => {
            merged.title = local.title.clone();
        }
        (true, true) => {
            merged.title = remote.title.clone();
            changed_remotely = true;
            conflicts.push(make_conflict(
                &base.uid,
                "title",
                &base.title,
                &local.title,
                &remote.title,
                false,
                now_iso,
            ));
        }
    }

    // 2. Outcome
    match (
        local.outcome != base.outcome,
        remote.outcome != base.outcome,
    ) {
        (false, false) => {}
        (true, false) => {
            merged.outcome = local.outcome.clone();
            changed_locally = true;
        }
        (false, true) => {
            merged.outcome = remote.outcome.clone();
            changed_remotely = true;
        }
        (true, true) if local.outcome == remote.outcome => {
            merged.outcome = local.outcome.clone();
        }
        (true, true) => {
            merged.outcome = remote.outcome.clone();
            changed_remotely = true;
            conflicts.push(make_conflict(
                &base.uid,
                "outcome",
                &base.outcome,
                &local.outcome,
                &remote.outcome,
                true,
                now_iso,
            ));
        }
    }

    // 3. Acceptance criteria
    match (
        local.acceptance != base.acceptance,
        remote.acceptance != base.acceptance,
    ) {
        (false, false) => {}
        (true, false) => {
            merged.acceptance = local.acceptance.clone();
            changed_locally = true;
            acceptance_changed = true;
        }
        (false, true) => {
            merged.acceptance = remote.acceptance.clone();
            changed_remotely = true;
            acceptance_changed = true;
        }
        (true, true) if local.acceptance == remote.acceptance => {
            merged.acceptance = local.acceptance.clone();
            acceptance_changed = true;
        }
        (true, true) => {
            merged.acceptance = remote.acceptance.clone();
            changed_remotely = true;
            acceptance_changed = true;
            conflicts.push(make_conflict(
                &base.uid,
                "acceptance",
                &format_acceptance(&base.acceptance),
                &format_acceptance(&local.acceptance),
                &format_acceptance(&remote.acceptance),
                true,
                now_iso,
            ));
        }
    }

    // 4. Scope
    match (local.scope != base.scope, remote.scope != base.scope) {
        (false, false) => {}
        (true, false) => {
            merged.scope = local.scope.clone();
            changed_locally = true;
        }
        (false, true) => {
            merged.scope = remote.scope.clone();
            changed_remotely = true;
        }
        (true, true) if local.scope == remote.scope => {
            merged.scope = local.scope.clone();
        }
        (true, true) => {
            merged.scope = remote.scope.clone();
            changed_remotely = true;
            conflicts.push(make_conflict(
                &base.uid,
                "scope",
                &base.scope.join(", "),
                &local.scope.join(", "),
                &remote.scope.join(", "),
                false,
                now_iso,
            ));
        }
    }

    // 5. Verification & Proof
    match (
        local.verification != base.verification,
        remote.verification != base.verification,
    ) {
        (false, false) => {}
        (true, false) => {
            merged.verification = local.verification.clone();
            changed_locally = true;
            acceptance_changed = true;
        }
        (false, true) => {
            merged.verification = remote.verification.clone();
            changed_remotely = true;
            acceptance_changed = true;
        }
        (true, true) if local.verification == remote.verification => {
            merged.verification = local.verification.clone();
            acceptance_changed = true;
        }
        (true, true) => {
            merged.verification = remote.verification.clone();
            changed_remotely = true;
            acceptance_changed = true;
            conflicts.push(make_conflict(
                &base.uid,
                "verification",
                &format_verification(&base.verification),
                &format_verification(&local.verification),
                &format_verification(&remote.verification),
                true,
                now_iso,
            ));
        }
    }

    ReconcileOutcome {
        merged,
        conflicts,
        changed_remotely,
        changed_locally,
        acceptance_changed,
    }
}

fn make_conflict(
    work_uid: &str,
    field: &str,
    base: &str,
    local: &str,
    remote: &str,
    invalidates_proofs: bool,
    now_iso: &str,
) -> WorkConflict {
    let id_input = format!("{work_uid}\0{field}\0{base}\0{local}\0{remote}");
    let digest = sha256_hex(id_input.as_bytes());
    WorkConflict {
        binding_id: None,
        conflict_id: format!("c-{}", &digest[..12]),
        work_uid: work_uid.to_owned(),
        field: field.to_owned(),
        base_value: base.to_owned(),
        local_value: local.to_owned(),
        remote_value: remote.to_owned(),
        invalidates_proofs,
        resolution: None,
        detected_at: now_iso.to_owned(),
    }
}

fn format_acceptance(items: &[AcceptanceCriterion]) -> String {
    items
        .iter()
        .map(|a| format!("- [{}] {}", if a.checked { 'x' } else { ' ' }, a.text))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_verification(items: &[VerificationSpec]) -> String {
    items
        .iter()
        .map(|v| format!("- {}", v.check))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render a clean, idiomatic GitHub Issue body with ZERO Papertiger markup, handles, or DSLs.
/// Colleagues who have never heard of Papertiger read and edit this naturally in GitHub UI.
pub fn render_github_markdown(contract: &WorkContract) -> PtResult<String> {
    contract.validate_public()?;
    let mut out = String::new();
    out.push_str("## Outcome\n\n");
    out.push_str(contract.outcome.trim());
    out.push('\n');

    if !contract.acceptance.is_empty() {
        out.push_str("\n## Acceptance\n\n");
        for item in &contract.acceptance {
            let box_mark = if item.checked { 'x' } else { ' ' };
            out.push_str(&format!("- [{box_mark}] {}\n", item.text.trim()));
        }
    }

    if !contract.scope.is_empty() {
        out.push_str("\n## Scope\n\n");
        for path in &contract.scope {
            out.push_str(&format!("- `{}`\n", path.trim()));
        }
    }

    if !contract.verification.is_empty() || !contract.proof.is_empty() {
        out.push_str("\n## Verification\n\n");
        for v in &contract.verification {
            out.push_str(&format!("- {}\n", v.check.trim()));
        }
        for p in &contract.proof {
            out.push_str(&format!("- Proof: {}\n", p.trim()));
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGitHubIssue {
    pub outcome: String,
    pub acceptance: Vec<AcceptanceCriterion>,
    pub scope: Vec<String>,
    pub verification: Vec<VerificationSpec>,
    pub proof: Vec<String>,
    /// False if a human restructured the issue into free-form prose without standard headings.
    pub structured_complete: bool,
}

/// Parse an ordinary human-edited GitHub Issue body honestly.
/// Never guesses when a colleague rewrote the prose without headings; preserves raw text as `outcome`
/// and sets `structured_complete = false`.
pub fn parse_github_markdown(body: &str) -> ParsedGitHubIssue {
    let mut section = "";
    let mut outcome_lines = Vec::new();
    let mut acceptance = Vec::new();
    let mut scope = Vec::new();
    let mut verification = Vec::new();
    let mut proof = Vec::new();
    let mut saw_known_heading = false;

    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if let Some(heading) = trimmed.strip_prefix("## ") {
            let h = heading.trim().to_ascii_lowercase();
            match h.as_str() {
                "outcome" | "goal" | "summary" => {
                    section = "outcome";
                    saw_known_heading = true;
                    continue;
                }
                "acceptance" | "acceptance criteria" => {
                    section = "acceptance";
                    saw_known_heading = true;
                    continue;
                }
                "scope" | "paths" => {
                    section = "scope";
                    saw_known_heading = true;
                    continue;
                }
                "verification" | "checks" | "proof" => {
                    section = "verification";
                    saw_known_heading = true;
                    continue;
                }
                _ => {
                    section = "other";
                    continue;
                }
            }
        }
        match section {
            "outcome" => outcome_lines.push(raw_line),
            "acceptance" => {
                if let Some(rest) = trimmed
                    .strip_prefix("- [x] ")
                    .or_else(|| trimmed.strip_prefix("- [X] "))
                {
                    acceptance.push(AcceptanceCriterion {
                        text: rest.trim().to_owned(),
                        checked: true,
                    });
                } else if let Some(rest) = trimmed.strip_prefix("- [ ] ") {
                    acceptance.push(AcceptanceCriterion {
                        text: rest.trim().to_owned(),
                        checked: false,
                    });
                } else if let Some(rest) = trimmed.strip_prefix("- ") {
                    acceptance.push(AcceptanceCriterion {
                        text: rest.trim().to_owned(),
                        checked: false,
                    });
                }
            }
            "scope" => {
                if let Some(rest) = trimmed.strip_prefix("- ") {
                    scope.push(rest.trim().trim_matches('`').to_owned());
                }
            }
            "verification" => {
                if let Some(rest) = trimmed.strip_prefix("- Proof:") {
                    proof.push(rest.trim().to_owned());
                } else if let Some(rest) = trimmed.strip_prefix("- ") {
                    verification.push(VerificationSpec {
                        check: rest.trim().to_owned(),
                    });
                }
            }
            _ => {}
        }
    }

    if !saw_known_heading {
        return ParsedGitHubIssue {
            outcome: body.trim().to_owned(),
            acceptance: Vec::new(),
            scope: Vec::new(),
            verification: Vec::new(),
            proof: Vec::new(),
            structured_complete: false,
        };
    }

    ParsedGitHubIssue {
        outcome: outcome_lines.join("\n").trim().to_owned(),
        acceptance,
        scope,
        verification,
        proof,
        structured_complete: true,
    }
}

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
            && self.state.eq_ignore_ascii_case("open")
            && self.merged_at.is_none()
            && !self.is_draft
    }
}
