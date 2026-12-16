//! Stable remote identities and explicitly incomplete source data.
use crate::{PtError, PtResult, TaskKind, WorkObservation};
use serde::{Deserialize, Serialize};

pub struct RepoSlug(String);
impl RepoSlug {
    pub fn parse(raw: &str) -> PtResult<Self> {
        let invalid = || PtError::invalid("expected GitHub OWNER/REPO");
        let (owner, name) = raw.split_once('/').ok_or_else(invalid)?;
        if owner.is_empty()
            || owner.starts_with('-')
            || owner.ends_with('-')
            || !owner
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || matches!(name, "" | "." | "..")
            || name.starts_with('-')
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        {
            return Err(invalid());
        }
        Ok(Self(raw.into()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn issue(raw: &str) -> PtResult<(Self, i64)> {
        let invalid = || PtError::invalid("expected OWNER/REPO#N with a positive issue number");
        let (slug, n) = raw.split_once('#').ok_or_else(invalid)?;
        if !n.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        Ok((
            Self::parse(slug)?,
            n.parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(invalid)?,
        ))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct RepoRef {
    pub id: i64,
    pub full_name: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct IssueKey {
    pub repository: RepoRef,
    pub id: i64,
    pub node_id: String,
    pub number: i64,
    pub url: String,
}
impl IssueKey {
    pub fn validate(&self) -> PtResult<()> {
        RepoSlug::parse(&self.repository.full_name)?;
        if self.repository.id <= 0
            || self.id <= 0
            || self.number <= 0
            || self.node_id.trim().is_empty()
            || self.node_id.chars().any(char::is_control)
            || self.url
                != format!(
                    "https://github.com/{}/issues/{}",
                    self.repository.full_name, self.number
                )
        {
            return Err(PtError::external("invalid issue identity"));
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum IssueState {
    Open,
    Closed,
}
impl IssueState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IssueEdge {
    pub issue: IssueKey,
    pub state: IssueState,
    pub state_reason: Option<String>,
    pub created_at: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Coverage<T> {
    Complete(T),
    Partial { data: T, reason: String },
    Unknown { reason: String },
}
impl<T> Coverage<T> {
    pub fn data(&self) -> Option<&T> {
        match self {
            Self::Complete(data) | Self::Partial { data, .. } => Some(data),
            Self::Unknown { .. } => None,
        }
    }
    pub fn gap(&self) -> Option<&str> {
        match self {
            Self::Complete(_) => None,
            Self::Partial { reason, .. } | Self::Unknown { reason } => Some(reason),
        }
    }
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionTarget {
    Attach(i64),
    Create {
        plan: String,
        kind: TaskKind,
        parent: Option<i64>,
    },
}
#[derive(Clone, Debug)]
pub struct IssueAdmission {
    pub key: IssueKey,
    pub target: AdmissionTarget,
    pub observation: WorkObservation,
    pub holds: Vec<String>,
    pub adopt_plain: bool,
    pub expected: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct AdmissionReceipt {
    pub seq: i64,
    pub binding_id: i64,
    pub existing: bool,
}
