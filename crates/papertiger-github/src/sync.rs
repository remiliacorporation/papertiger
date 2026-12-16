//! Pull-only GitHub observations. No publication or changes to local task prose.
use crate::transport::{GITHUB_BACKEND, GitHubTransport};
use papertiger_core::{
    PtError, PtResult, SessionInfo, WorkConflict, WorkObservation, now_rfc3339,
    parse_github_markdown, render_github_markdown, sha256_hex,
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
    let bindings = store.list_work_bindings(GITHUB_BACKEND, repository)?;
    let mut remote_blocked_edges: Vec<(String, i64, Vec<i64>)> = Vec::new();
    let mut number_to_uid = HashMap::<i64, String>::new();
    for b in &bindings {
        if let Some(num) = b.remote_number {
            number_to_uid.insert(num, b.work_uid.clone());
        }
    }

    for binding in bindings {
        let Some(remote_number) = binding.remote_number else {
            continue;
        };
        let work_rec = store
            .get_work_item(&binding.work_uid)?
            .ok_or_else(|| PtError::conflict("binding missing work item"))?;
        let remote_snap = transport.fetch_issue(repository, remote_number)?;
        if remote_snap.number != remote_number
            || remote_snap.node_id.is_empty()
            || binding.remote_node_id.as_ref() != Some(&remote_snap.node_id)
        {
            return Err(PtError::conflict("GitHub issue identity mismatch"));
        }
        let parsed = parse_github_markdown(&remote_snap.body);
        let obs = WorkObservation {
            work_uid: binding.work_uid.clone(),
            source: GITHUB_BACKEND.to_owned(),
            remote_state: remote_snap.state.clone(),
            assignees: remote_snap.assignees.clone(),
            labels: remote_snap.labels.clone(),
            linked_prs: remote_snap.linked_prs.clone(),
            observed_at: now.clone(),
            body_digest: sha256_hex(remote_snap.body.as_bytes()),
            structured_complete: parsed.structured_complete,
        };
        store.save_work_observation(&obs)?;
        report.observations_updated += 1;

        if !remote_snap.blocked_by_numbers.is_empty() {
            remote_blocked_edges.push((
                binding.work_uid.clone(),
                remote_number,
                remote_snap.blocked_by_numbers.clone(),
            ));
        }

        // Never substitute local content for a missing baseline or advance the base on pull.
        let base = store.load_work_revision(&binding.work_uid, &binding.base_revision)?;
        if !base.is_some_and(|b| {
            b.title == remote_snap.title
                && render_github_markdown(&b).is_ok_and(|body| body == remote_snap.body)
        }) {
            let digest = sha256_hex(remote_snap.body.as_bytes());
            let fingerprint = sha256_hex(
                format!(
                    "{}:{repository}:{remote_number}:{}:{digest}",
                    binding.work_uid, remote_snap.title
                )
                .as_bytes(),
            );
            store.record_work_conflict(&WorkConflict {
                conflict_id: format!("drift-{fingerprint}"),
                work_uid: binding.work_uid,
                field: "remote_revision".into(),
                base_value: binding.base_revision,
                local_value: work_rec.revision_digest,
                remote_value: fingerprint,
                invalidates_proofs: true,
                resolution: None,
                detected_at: now.clone(),
            })?;
            report.conflicts_detected += 1;
        }
    }

    let mut adj = HashMap::<String, Vec<String>>::new();
    for (uid, _num, blockers) in &remote_blocked_edges {
        for bnum in blockers {
            if let Some(buid) = number_to_uid.get(bnum) {
                adj.entry(uid.clone()).or_default().push(buid.clone());
            }
        }
    }
    let mut reported_cycles = HashSet::new();
    for (uid, num, blockers) in &remote_blocked_edges {
        for &bnum in blockers {
            if let Some(buid) = number_to_uid.get(&bnum)
                && reaches(&adj, buid, uid)
                && reported_cycles.insert(uid.clone())
            {
                let cid_digest = sha256_hex(format!("{uid}\0dep_cycle\0{bnum}").as_bytes());
                let conflict = WorkConflict {
                    conflict_id: format!("c-{}", &cid_digest[..12]),
                    work_uid: uid.clone(),
                    field: "dependencies".to_owned(),
                    base_value: "acyclic".to_owned(),
                    local_value: format!("issue #{num} acyclic"),
                    remote_value: format!("remote blocked_by cycle with #{bnum}"),
                    invalidates_proofs: true,
                    resolution: None,
                    detected_at: now.clone(),
                };
                store.record_work_conflict(&conflict)?;
                report.conflicts_detected += 1;
            }
        }
    }

    Ok(report)
}

fn reaches(adj: &HashMap<String, Vec<String>>, start: &str, target: &str) -> bool {
    let mut visited = HashSet::new();
    let mut stack = vec![start.to_owned()];
    while let Some(u) = stack.pop() {
        if u == target {
            return true;
        }
        if !visited.insert(u.clone()) {
            continue;
        }
        if let Some(nexts) = adj.get(&u) {
            for v in nexts {
                stack.push(v.clone());
            }
        }
    }
    false
}
