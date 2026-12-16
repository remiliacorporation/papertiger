//! Pull-only GitHub observations. No publication or changes to local task prose.
use crate::transport::{GITHUB_BACKEND, GitHubTransport};
use papertiger_core::{
    IdentityState, PtError, PtResult, SessionInfo, WorkObservation, now_rfc3339,
    parse_github_markdown, sha256_hex,
};
use papertiger_store::Store;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    pub repository: String,
    pub conflicts_detected: usize,
    pub observations_updated: usize,
    pub warnings: Vec<String>,
}

pub fn sync_repository(
    store: &mut Store,
    _session: &SessionInfo,
    transport: &dyn GitHubTransport,
    repository: &str,
) -> PtResult<SyncReport> {
    let mut report = SyncReport {
        repository: repository.to_owned(),
        ..Default::default()
    };
    let now = now_rfc3339();

    report.warnings.push("Pull only: publication, imports and automatic merges disabled; observations may be incomplete.".into());
    let legacy = store.legacy_hold_count()?;
    if legacy > 0 {
        report.warnings.push(format!(
            "{legacy} legacy records require review across this authority; inspect conflicts"
        ));
    }
    let mut snapshots = Vec::new();
    let mut adj = HashMap::new();
    for binding in store.list_work_bindings(GITHUB_BACKEND, repository)? {
        if binding.identity_state != IdentityState::Confirmed {
            report.warnings.push(format!(
                "binding {} requires identity review",
                binding.binding_id
            ));
            continue;
        }
        let number = binding
            .remote_number
            .ok_or_else(|| PtError::conflict("missing issue number"))?;
        let snapshot = match transport.fetch_issue(repository, number) {
            Ok(s)
                if s.number == number
                    && binding.remote_node_id.as_ref() == Some(&s.node_id)
                    && binding.remote_url.as_ref() == Some(&s.url) =>
            {
                s
            }
            result => {
                store.mark_observation_stale(&binding)?;
                result?;
                return Err(PtError::conflict("GitHub issue identity mismatch"));
            }
        };
        adj.insert(number, snapshot.blocked_by_numbers.clone());
        snapshots.push((binding, snapshot));
    }
    for (binding, snap) in snapshots {
        let parsed = parse_github_markdown(&snap.body);
        let mut holds = Vec::new();
        if binding.base_revision.is_none() {
            holds.push("unconfirmed_base");
        }
        if snap
            .blocked_by_numbers
            .iter()
            .any(|id| reaches(&adj, *id, snap.number))
        {
            holds.push("dependencies");
        }
        let obs = WorkObservation {
            binding_id: binding.binding_id,
            source: GITHUB_BACKEND.to_owned(),
            remote_digest: sha256_hex(&serde_json::to_vec(&snap)?),
            state_reason: None,
            raw_title: snap.title,
            raw_body: Some(snap.body.clone()),
            updated_remote_at: None,
            dialect: "unknown".into(),
            coverage: serde_json::json!({"complete":false}),
            relations: serde_json::json!({"children":snap.sub_issue_numbers,"blockers":snap.blocked_by_numbers}),
            blocking_count: 1,
            remote_state: snap.state,
            assignees: snap.assignees,
            labels: snap.labels,
            linked_prs: snap.linked_prs,
            observed_at: now.clone(),
            body_digest: sha256_hex(snap.body.as_bytes()),
            structured_complete: parsed.structured_complete,
        };
        store.record_observation(&binding, &obs, &holds)?;
        report.observations_updated += 1;
        report.conflicts_detected += holds.len();
    }
    Ok(report)
}

fn reaches(adj: &HashMap<i64, Vec<i64>>, start: i64, target: i64) -> bool {
    let mut visited = HashSet::new();
    let mut stack = vec![start];
    while let Some(u) = stack.pop() {
        if u == target {
            return true;
        }
        if !visited.insert(u) {
            continue;
        }
        if let Some(nexts) = adj.get(&u) {
            for v in nexts {
                stack.push(*v);
            }
        }
    }
    false
}
