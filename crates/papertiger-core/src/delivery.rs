//! Public delivery reports contain no queued issue bodies or private work identities.
use crate::{IssueKey, PtError, PtResult, RepoRef, sha256_hex};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutboxState {
    Pending,
    Blocked,
    Deferred,
    Sending,
    Uncertain,
    Received,
    Done,
    Quarantined,
    Superseded,
}
impl OutboxState {
    pub fn unsent(self) -> bool {
        matches!(self, Self::Pending | Self::Blocked | Self::Deferred)
    }
    pub fn recovery(self) -> bool {
        matches!(self, Self::Uncertain | Self::Received)
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutboxKind {
    CreateIssue,
    LinkSubIssue,
    AddBlockedBy,
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DeliveryStatus {
    pub operation_id: String,
    pub plan_digest: String,
    pub ordinal: i64,
    pub kind: OutboxKind,
    pub state: OutboxState,
    pub attempts: i64,
    pub reason: Option<String>,
    pub recovery: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RemoteReceipt {
    pub issue: IssueKey,
    pub target: Option<IssueKey>,
    pub request_digest: String,
}

/// Constructed from live reviewed fields and resolved identities, not queued JSON.
#[derive(Debug, PartialEq, Eq)]
pub enum OutboxPayload {
    CreateIssue {
        repo: RepoRef,
        title: String,
        body: String,
        labels: Vec<String>,
    },
    LinkSubIssue {
        parent: IssueKey,
        child: IssueKey,
    },
    AddBlockedBy {
        issue: IssueKey,
        blocker: IssueKey,
    },
}
impl OutboxPayload {
    pub fn repo(&self) -> &RepoRef {
        match self {
            Self::CreateIssue { repo, .. } => repo,
            Self::LinkSubIssue { parent, .. } => &parent.repository,
            Self::AddBlockedBy { issue, .. } => &issue.repository,
        }
    }
    pub fn endpoints(&self) -> Option<(&IssueKey, &IssueKey)> {
        match self {
            Self::CreateIssue { .. } => None,
            Self::LinkSubIssue { parent, child } => Some((parent, child)),
            Self::AddBlockedBy { issue, blocker } => Some((issue, blocker)),
        }
    }
    pub fn request(&self) -> PtResult<(String, Vec<u8>)> {
        let repo = self.repo();
        crate::RepoSlug::parse(&repo.full_name)?;
        if repo.id <= 0 {
            return Err(PtError::invalid("invalid destination identity"));
        }
        if let Some((a, b)) = self.endpoints() {
            a.validate()?;
            b.validate()?;
            if a.repository != b.repository || a.id == b.id {
                return Err(PtError::conflict("invalid link endpoints"));
            }
        }
        let root = format!("repos/{}/issues", repo.full_name);
        let (path, body) = match self {
            Self::CreateIssue {
                title,
                body,
                labels,
                ..
            } => {
                let mut payload = serde_json::json!({"title": title, "body": body});
                if !labels.is_empty() {
                    payload["labels"] = serde_json::json!(labels);
                }
                (root, payload)
            }
            Self::LinkSubIssue { parent, child } => (
                format!("{root}/{}/sub_issues", parent.number),
                serde_json::json!({"sub_issue_id":child.id}),
            ),
            Self::AddBlockedBy { issue, blocker } => (
                format!("{root}/{}/dependencies/blocked_by", issue.number),
                serde_json::json!({"issue_id":blocker.id}),
            ),
        };
        Ok((path, serde_json::to_vec(&body)?))
    }
    pub fn request_digest(&self) -> PtResult<String> {
        let (path, bytes) = self.request()?;
        Ok(sha256_hex(&serde_json::to_vec(&(
            "POST",
            self.repo(),
            path,
            bytes,
        ))?))
    }
}
