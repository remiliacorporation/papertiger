//! GitHub transport abstraction and native `gh` CLI adapter (zero HTTP/TLS crates).

use std::process::Command;

use papertiger_core::{PtError, PtResult, work::ObservedPr};
use serde::{Deserialize, Serialize};

pub const GITHUB_BACKEND: &str = "github";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteIssueSnapshot {
    pub number: i64,
    pub node_id: String,
    pub url: String,
    pub state: String,
    pub title: String,
    pub body: Option<String>,
    pub updated_at: String,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub linked_prs: Vec<ObservedPr>,
    #[serde(default)]
    pub blocked_by_numbers: Vec<i64>,
    #[serde(default)]
    pub sub_issue_numbers: Vec<i64>,
}

pub trait GitHubTransport {
    fn fetch_issue(&self, repo: &str, number: i64) -> PtResult<RemoteIssueSnapshot>;
}

/// Live GitHub adapter shelling directly to `gh` (argument vectors only, zero shell interpolation).
pub struct GhCliTransport;

impl GhCliTransport {
    fn run_gh(args: &[&str]) -> PtResult<Vec<u8>> {
        let output = Command::new("gh")
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .output()
            .map_err(|e| PtError::external(format!("failed to execute `gh`: {e}")))?;
        if !output.status.success() {
            return Err(PtError::external(format!(
                "gh api failed: {}",
                output.status
            )));
        }
        Ok(output.stdout)
    }

    fn split_repo(repo: &str) -> PtResult<(&str, &str)> {
        repo.split_once('/').ok_or_else(|| {
            PtError::invalid(format!(
                "GitHub repository must be 'owner/repo', got '{repo}'"
            ))
        })
    }
}

impl GitHubTransport for GhCliTransport {
    fn fetch_issue(&self, repo: &str, number: i64) -> PtResult<RemoteIssueSnapshot> {
        let (owner, name) = Self::split_repo(repo)?;
        let query = r#"
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) {
      number
      id
      url
      state
      title
      body
      updatedAt
      assignees(first: 20) { nodes { login } }
      labels(first: 20) { nodes { name } }
      timelineItems(first: 20, itemTypes: [CROSS_REFERENCED_EVENT, CONNECTED_EVENT]) {
        nodes {
          __typename
          ... on CrossReferencedEvent {
            source {
              ... on PullRequest {
                number
                url
                state
                isDraft
                headRefOid
                author { login }
              }
            }
          }
        }
      }
    }
  }
}"#;
        let num_str = number.to_string();
        let out = Self::run_gh(&[
            "api",
            "--hostname",
            "github.com",
            "graphql",
            "-H",
            "Accept: application/json",
            "-f",
            &format!("query={query}"),
            "-f",
            &format!("owner={owner}"),
            "-f",
            &format!("name={name}"),
            "-F",
            &format!("number={num_str}"),
        ])?;
        let v: serde_json::Value = serde_json::from_slice(&out)
            .map_err(|_| PtError::external("invalid GitHub response"))?;
        let issue = &v["data"]["repository"]["issue"];
        if issue.is_null() {
            return Err(PtError::not_found(format!(
                "GitHub issue {repo}#{number} not found"
            )));
        }

        let assignees = issue["assignees"]["nodes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|n| n["login"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let labels = issue["labels"]["nodes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|n| n["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        let mut linked_prs = Vec::new();
        if let Some(items) = issue["timelineItems"]["nodes"].as_array() {
            for item in items {
                let src = &item["source"];
                if let (Some(pr_num), Some(pr_url)) = (src["number"].as_i64(), src["url"].as_str())
                {
                    linked_prs.push(ObservedPr {
                        detail_confirmed: false,
                        merged_at: None,
                        number: pr_num,
                        url: pr_url.to_owned(),
                        state: src["state"].as_str().unwrap_or("UNKNOWN").to_owned(),
                        is_draft: src["isDraft"].as_bool().unwrap_or(true),
                        head_oid: src["headRefOid"].as_str().map(str::to_owned),
                        checks_state: None,
                        author: src["author"]["login"].as_str().map(str::to_owned),
                    });
                }
            }
        }

        Ok(RemoteIssueSnapshot {
            number: issue["number"].as_i64().unwrap_or(number),
            node_id: issue["id"].as_str().unwrap_or_default().to_owned(),
            url: issue["url"].as_str().unwrap_or_default().to_owned(),
            state: issue["state"].as_str().unwrap_or("UNKNOWN").to_owned(),
            title: issue["title"]
                .as_str()
                .ok_or_else(|| PtError::external("missing issue title"))?
                .to_owned(),
            body: decode_body(issue)?,
            updated_at: issue["updatedAt"]
                .as_str()
                .ok_or_else(|| PtError::external("missing issue timestamp"))?
                .to_owned(),
            assignees,
            labels,
            linked_prs,
            blocked_by_numbers: Vec::new(),
            sub_issue_numbers: Vec::new(),
        })
    }
}

/// `Value` indexing would silently turn an absent key into a JSON null.
pub(crate) fn decode_body(issue: &serde_json::Value) -> PtResult<Option<String>> {
    match issue.get("body") {
        Some(serde_json::Value::String(raw)) => Ok(Some(raw.clone())),
        Some(serde_json::Value::Null) => Ok(None),
        _ => Err(PtError::external("missing or malformed issue body")),
    }
}
