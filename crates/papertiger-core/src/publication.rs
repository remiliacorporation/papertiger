use crate::{RepoRef, WorkContract};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicEdit {
    pub title: Option<String>,
    pub outcome: Option<String>,
    pub acceptance: Option<Vec<String>>,
    pub scope: Option<Vec<String>>,
    pub verification: Option<Vec<String>>,
    pub proof: Option<Vec<String>>,
    pub parent: Option<i64>,
    pub needs: Option<Vec<i64>>,
    #[serde(default)]
    pub clear_parent: bool,
    pub rev: Option<String>,
    #[serde(default)]
    pub revoke: bool,
}
#[derive(Debug, Clone, Serialize)]
pub struct PublicDraft {
    pub state: String,
    pub generation: i64,
    pub revision: String,
    #[serde(skip)]
    pub contract: WorkContract,
    pub title: String,
    pub body: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Destination {
    pub repo: RepoRef,
    pub visibility: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlannedOp {
    CreateIssue {
        slot: usize,
        title: String,
        body: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        labels: Vec<String>,
    },
    Existing {
        slot: usize,
        url: String,
        manual_change: bool,
        title: String,
        body: String,
    },
    LinkSubIssue {
        parent: usize,
        child: usize,
    },
    AddBlockedBy {
        issue: usize,
        blocker: usize,
    },
}
#[derive(Debug, Clone, Serialize)]
pub struct ShareReport {
    pub destination: Destination,
    pub actions: Vec<PlannedOp>,
    pub excluded: usize,
    pub digest: String,
    pub queued: bool,
}
