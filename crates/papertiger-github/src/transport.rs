//! GitHub transport abstraction and native `gh` CLI adapter (zero HTTP/TLS crates).

use std::process::Command;

use papertiger_core::{PtError, PtResult, work::ObservedPr};
use serde::{Deserialize, Serialize};

pub const GITHUB_BACKEND: &str = "github";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteIssueRef {
    pub number: i64,
    pub node_id: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteIssueSnapshot {
    pub number: i64,
    pub node_id: String,
    pub url: String,
    pub state: String,
    pub title: String,
    pub body: String,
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
    fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> PtResult<RemoteIssueRef>;

    fn update_issue(
        &self,
        repo: &str,
        number: i64,
        title: &str,
        body: &str,
    ) -> PtResult<RemoteIssueRef>;

    fn fetch_issue(&self, repo: &str, number: i64) -> PtResult<RemoteIssueSnapshot>;

    fn list_sub_issues(&self, repo: &str, parent_number: i64)
    -> PtResult<Vec<RemoteIssueSnapshot>>;

    fn link_sub_issue(&self, repo: &str, parent_node_id: &str, child_node_id: &str)
    -> PtResult<()>;

    fn add_blocked_by(
        &self,
        repo: &str,
        issue_node_id: &str,
        blocker_node_id: &str,
    ) -> PtResult<()>;

    fn search_issue_by_title(&self, repo: &str, title: &str) -> PtResult<Option<RemoteIssueRef>>;
}

/// Live GitHub adapter shelling directly to `gh` (argument vectors only, zero shell interpolation).
pub struct GhCliTransport;

impl GhCliTransport {
    fn run_gh(args: &[&str], stdin_body: Option<&str>) -> PtResult<String> {
        use std::io::Write as _;
        use std::process::Stdio;

        let mut cmd = Command::new("gh");
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin_body.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        let mut child = cmd.spawn().map_err(|e| {
            PtError::external(format!("failed to execute `gh`: {e}"))
                .with_hint("install GitHub CLI (`gh`) and authenticate with `gh auth login`")
        })?;
        if let Some(input) = stdin_body
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(input.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(PtError::external(format!(
                "gh {} failed: {}",
                args.first().copied().unwrap_or(""),
                if stderr.is_empty() {
                    "non-zero exit".to_owned()
                } else {
                    stderr
                }
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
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
    fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> PtResult<RemoteIssueRef> {
        let (owner, name) = Self::split_repo(repo)?;
        let endpoint = format!("repos/{owner}/{name}/issues");
        let payload = serde_json::json!({
            "title": title,
            "body": body,
            "labels": labels,
        })
        .to_string();
        let out = Self::run_gh(
            &["api", "-X", "POST", &endpoint, "--input", "-"],
            Some(&payload),
        )?;
        let v: serde_json::Value = serde_json::from_str(&out)?;
        Ok(RemoteIssueRef {
            number: v["number"]
                .as_i64()
                .ok_or_else(|| PtError::external("GitHub create_issue missing 'number'"))?,
            node_id: v["node_id"].as_str().unwrap_or_default().to_owned(),
            url: v["html_url"].as_str().unwrap_or_default().to_owned(),
        })
    }

    fn update_issue(
        &self,
        repo: &str,
        number: i64,
        title: &str,
        body: &str,
    ) -> PtResult<RemoteIssueRef> {
        let (owner, name) = Self::split_repo(repo)?;
        let endpoint = format!("repos/{owner}/{name}/issues/{number}");
        let payload = serde_json::json!({
            "title": title,
            "body": body,
        })
        .to_string();
        let out = Self::run_gh(
            &["api", "-X", "PATCH", &endpoint, "--input", "-"],
            Some(&payload),
        )?;
        let v: serde_json::Value = serde_json::from_str(&out)?;
        Ok(RemoteIssueRef {
            number: v["number"].as_i64().unwrap_or(number),
            node_id: v["node_id"].as_str().unwrap_or_default().to_owned(),
            url: v["html_url"].as_str().unwrap_or_default().to_owned(),
        })
    }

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
        let out = Self::run_gh(
            &[
                "api",
                "graphql",
                "-H",
                "GraphQL-Features: sub_issues",
                "-f",
                &format!("query={query}"),
                "-f",
                &format!("owner={owner}"),
                "-f",
                &format!("name={name}"),
                "-F",
                &format!("number={num_str}"),
            ],
            None,
        )?;
        let v: serde_json::Value = serde_json::from_str(&out)?;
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
                        number: pr_num,
                        url: pr_url.to_owned(),
                        state: src["state"].as_str().unwrap_or("OPEN").to_owned(),
                        is_draft: src["isDraft"].as_bool().unwrap_or(false),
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
            state: issue["state"].as_str().unwrap_or("OPEN").to_owned(),
            title: issue["title"].as_str().unwrap_or_default().to_owned(),
            body: issue["body"].as_str().unwrap_or_default().to_owned(),
            assignees,
            labels,
            linked_prs,
            blocked_by_numbers: Vec::new(),
            sub_issue_numbers: Vec::new(),
        })
    }

    fn list_sub_issues(
        &self,
        repo: &str,
        parent_number: i64,
    ) -> PtResult<Vec<RemoteIssueSnapshot>> {
        let (owner, name) = Self::split_repo(repo)?;
        let endpoint = format!("repos/{owner}/{name}/issues/{parent_number}/sub_issues");
        let Ok(out) = Self::run_gh(&["api", &endpoint], None) else {
            return Ok(Vec::new());
        };
        let arr: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap_or_default();
        let mut out_snaps = Vec::new();
        for item in arr {
            let Some(num) = item["number"].as_i64() else {
                continue;
            };
            out_snaps.push(RemoteIssueSnapshot {
                number: num,
                node_id: item["node_id"].as_str().unwrap_or_default().to_owned(),
                url: item["html_url"].as_str().unwrap_or_default().to_owned(),
                state: item["state"]
                    .as_str()
                    .unwrap_or("open")
                    .to_ascii_uppercase(),
                title: item["title"].as_str().unwrap_or_default().to_owned(),
                body: item["body"].as_str().unwrap_or_default().to_owned(),
                assignees: Vec::new(),
                labels: Vec::new(),
                linked_prs: Vec::new(),
                blocked_by_numbers: Vec::new(),
                sub_issue_numbers: Vec::new(),
            });
        }
        Ok(out_snaps)
    }

    fn link_sub_issue(
        &self,
        _repo: &str,
        parent_node_id: &str,
        child_node_id: &str,
    ) -> PtResult<()> {
        let mutation = r#"
mutation($parent: ID!, $child: ID!) {
  addSubIssue(input: { issueId: $parent, subIssueId: $child }) {
    issue { id }
  }
}"#;
        let _ = Self::run_gh(
            &[
                "api",
                "graphql",
                "-H",
                "GraphQL-Features: sub_issues",
                "-f",
                &format!("query={mutation}"),
                "-f",
                &format!("parent={parent_node_id}"),
                "-f",
                &format!("child={child_node_id}"),
            ],
            None,
        )?;
        Ok(())
    }

    fn add_blocked_by(
        &self,
        _repo: &str,
        issue_node_id: &str,
        blocker_node_id: &str,
    ) -> PtResult<()> {
        let mutation = r#"
mutation($issue: ID!, $blocker: ID!) {
  addBlockedBy(input: { issueId: $issue, blockingIssueId: $blocker }) {
    issue { id }
  }
}"#;
        let _ = Self::run_gh(
            &[
                "api",
                "graphql",
                "-f",
                &format!("query={mutation}"),
                "-f",
                &format!("issue={issue_node_id}"),
                "-f",
                &format!("blocker={blocker_node_id}"),
            ],
            None,
        )?;
        Ok(())
    }

    fn search_issue_by_title(&self, repo: &str, title: &str) -> PtResult<Option<RemoteIssueRef>> {
        let (owner, name) = Self::split_repo(repo)?;
        let endpoint = format!("repos/{owner}/{name}/issues?state=all&per_page=100");
        let out = Self::run_gh(&["api", &endpoint], None)?;
        let arr: Vec<serde_json::Value> = serde_json::from_str(&out)?;
        for item in arr {
            if item["title"].as_str() == Some(title)
                && item["pull_request"].is_null()
                && let Some(num) = item["number"].as_i64()
            {
                return Ok(Some(RemoteIssueRef {
                    number: num,
                    node_id: item["node_id"].as_str().unwrap_or_default().to_owned(),
                    url: item["html_url"].as_str().unwrap_or_default().to_owned(),
                }));
            }
        }
        Ok(None)
    }
}
