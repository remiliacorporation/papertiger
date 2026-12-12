//! Explicit share boundary, crash-resumable outbox draining, honest 3-way reconciliation,
//! remote sub-issue import, and cycle-conflict materialization.

use std::collections::{HashMap, HashSet};

use papertiger_core::{
    PtResult, SessionInfo, TaskKind, WorkBinding, WorkConflict, WorkContract, WorkObservation,
    WorkRevision, new_uuid_v7, now_rfc3339, parse_github_markdown, reconcile_three_way,
    render_github_markdown, sha256_hex, work::WORK_CONTRACT_SCHEMA,
};
use papertiger_store::Store;
use papertiger_store::work_store::NewOutboxOp;
use serde::Serialize;

use crate::transport::{GITHUB_BACKEND, GitHubTransport, RemoteIssueSnapshot};

#[derive(Debug, Clone, Serialize)]
pub struct ShareItemPreview {
    pub handle: String,
    pub seq: i64,
    pub work_uid: String,
    pub title: String,
    pub action: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShareReport {
    pub repository: String,
    pub dry_run: bool,
    pub shared: Vec<ShareItemPreview>,
    pub skipped_private: Vec<i64>,
    pub enqueued_ops: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    pub repository: String,
    pub created_issues: usize,
    pub updated_issues: usize,
    pub linked_relations: usize,
    pub merged_from_remote: usize,
    pub imported_subtasks: usize,
    pub conflicts_detected: usize,
    pub observations_updated: usize,
    pub warnings: Vec<String>,
}

/// Explicitly compile a local task or subtree into leak-checked `work.contract.v1`
/// items and enqueue crash-resumable GitHub publication operations.
///
/// Private probes and tasks tagged `private` / `local-only` are never shared.
pub fn share_subtree(
    store: &mut Store,
    session: &SessionInfo,
    root_seq: i64,
    repository: &str,
    dry_run: bool,
) -> PtResult<ShareReport> {
    let entries = store.collect_shareable_subtree(root_seq)?;
    let mut shared = Vec::new();
    let mut skipped_private = Vec::new();
    let mut shareable_seqs = Vec::new();

    for (seq, include) in entries {
        if include {
            shareable_seqs.push(seq);
        } else {
            skipped_private.push(seq);
        }
    }

    let mut enqueued_ops = 0usize;
    let mut seq_to_uid = HashMap::<i64, String>::new();

    // First pass: validate every contract (fail-closed on any leak!) and bind work items
    for &seq in &shareable_seqs {
        let task = store.load_task(seq)?;
        let contract = store.build_contract_from_task(seq)?;
        // Also validate rendered GitHub Markdown explicitly
        let body = render_github_markdown(&contract)?;

        let existing_binding = store.get_work_binding(&contract.uid, GITHUB_BACKEND, repository)?;
        let action = if existing_binding
            .as_ref()
            .and_then(|b| b.remote_number)
            .is_some()
        {
            "update"
        } else {
            "create"
        };

        if !dry_run {
            let rec = store.bind_task_to_work_item(session, seq, &contract)?;
            seq_to_uid.insert(seq, rec.work_uid.clone());

            if existing_binding.is_none() {
                store.upsert_work_binding(&WorkBinding {
                    work_uid: rec.work_uid.clone(),
                    backend: GITHUB_BACKEND.to_owned(),
                    repository: repository.to_owned(),
                    remote_node_id: None,
                    remote_number: None,
                    remote_url: None,
                    base_revision: rec.revision_digest.clone(),
                })?;
            }

            let op_kind = if action == "create" {
                "create_issue"
            } else {
                "update_issue"
            };
            let payload = serde_json::json!({
                "title": contract.title,
                "body": body,
                "kind": contract.kind.as_str(),
            })
            .to_string();
            store.enqueue_sync_outbox(&NewOutboxOp {
                work_uid: rec.work_uid.clone(),
                backend: GITHUB_BACKEND.to_owned(),
                repository: repository.to_owned(),
                op_kind: op_kind.to_owned(),
                expected_revision: rec.revision_digest.clone(),
                payload_json: payload,
            })?;
            enqueued_ops += 1;
        }

        shared.push(ShareItemPreview {
            handle: task.handle,
            seq,
            work_uid: contract.uid,
            title: contract.title,
            action: action.to_owned(),
        });
    }

    // Second pass: enqueue sub-issue & blocked_by links between shared items
    if !dry_run {
        for &seq in &shareable_seqs {
            let contract = store.build_contract_from_task(seq)?;
            if let Some(ref puid) = contract.parent_uid {
                let payload = serde_json::json!({
                    "parent_uid": puid,
                    "child_uid": contract.uid,
                })
                .to_string();
                store.enqueue_sync_outbox(&NewOutboxOp {
                    work_uid: contract.uid.clone(),
                    backend: GITHUB_BACKEND.to_owned(),
                    repository: repository.to_owned(),
                    op_kind: "link_sub_issue".to_owned(),
                    expected_revision: contract.revision_digest(),
                    payload_json: payload,
                })?;
                enqueued_ops += 1;
            }
            for blocker_uid in &contract.needs_uids {
                let payload = serde_json::json!({
                    "issue_uid": contract.uid,
                    "blocker_uid": blocker_uid,
                })
                .to_string();
                store.enqueue_sync_outbox(&NewOutboxOp {
                    work_uid: contract.uid.clone(),
                    backend: GITHUB_BACKEND.to_owned(),
                    repository: repository.to_owned(),
                    op_kind: "add_blocked_by".to_owned(),
                    expected_revision: contract.revision_digest(),
                    payload_json: payload,
                })?;
                enqueued_ops += 1;
            }
        }
    }

    Ok(ShareReport {
        repository: repository.to_owned(),
        dry_run,
        shared,
        skipped_private,
        enqueued_ops,
    })
}

/// Resumably drain pending outbox operations, fetch live GitHub issue/PR observations,
/// perform honest 3-way reconciliation across (Base, Local, Remote), import new
/// colleague-created sub-issues, and materialize explicit conflicts when concurrent edits collide.
pub fn sync_repository(
    store: &mut Store,
    session: &SessionInfo,
    transport: &dyn GitHubTransport,
    repository: &str,
) -> PtResult<SyncReport> {
    let mut report = SyncReport {
        repository: repository.to_owned(),
        ..Default::default()
    };
    let now = now_rfc3339();

    // Step 1: Drain crash-resumable outbox
    let pending = store.list_pending_outbox(GITHUB_BACKEND, repository)?;
    for op in pending {
        match op.op_kind.as_str() {
            "create_issue" => {
                let payload: serde_json::Value = serde_json::from_str(&op.payload_json)?;
                let title = payload["title"].as_str().unwrap_or_default();
                let body = payload["body"].as_str().unwrap_or_default();

                // Reconcile uncertain prior attempt before creating to guarantee idempotency
                let existing = if op.state == "uncertain" {
                    transport.search_issue_by_title(repository, title)?
                } else {
                    None
                };

                let created_ref = match existing {
                    Some(found) => found,
                    None => {
                        store.mark_outbox_state(&op.operation_id, "uncertain", None)?;
                        transport.create_issue(repository, title, body, &[])?
                    }
                };

                store.upsert_work_binding(&WorkBinding {
                    work_uid: op.work_uid.clone(),
                    backend: GITHUB_BACKEND.to_owned(),
                    repository: repository.to_owned(),
                    remote_node_id: Some(created_ref.node_id.clone()),
                    remote_number: Some(created_ref.number),
                    remote_url: Some(created_ref.url.clone()),
                    base_revision: op.expected_revision.clone(),
                })?;
                store.mark_outbox_state(
                    &op.operation_id,
                    "done",
                    Some(&format!("#{}", created_ref.number)),
                )?;
                report.created_issues += 1;
            }
            "update_issue" => {
                let Some(binding) =
                    store.get_work_binding(&op.work_uid, GITHUB_BACKEND, repository)?
                else {
                    store.mark_outbox_state(&op.operation_id, "done", None)?;
                    continue;
                };
                let Some(num) = binding.remote_number else {
                    continue;
                };
                // Check remote before overwriting: if remote changed since base, defer to 3-way reconcile below
                let remote_snap = transport.fetch_issue(repository, num)?;
                let base_opt = store.load_work_revision(&op.work_uid, &binding.base_revision)?;
                let remote_changed = match &base_opt {
                    Some(base) => {
                        let remote_contract = snapshot_to_contract(base, &remote_snap);
                        remote_contract.revision_digest() != base.revision_digest()
                    }
                    None => false,
                };
                if remote_changed {
                    // Defer to Step 2 3-way reconciliation; do not blindly clobber colleague's edit!
                    store.mark_outbox_state(&op.operation_id, "deferred_conflict_check", None)?;
                } else {
                    let payload: serde_json::Value = serde_json::from_str(&op.payload_json)?;
                    let title = payload["title"].as_str().unwrap_or_default();
                    let body = payload["body"].as_str().unwrap_or_default();
                    let updated = transport.update_issue(repository, num, title, body)?;
                    store.upsert_work_binding(&WorkBinding {
                        work_uid: op.work_uid.clone(),
                        backend: GITHUB_BACKEND.to_owned(),
                        repository: repository.to_owned(),
                        remote_node_id: Some(updated.node_id),
                        remote_number: Some(updated.number),
                        remote_url: Some(updated.url),
                        base_revision: op.expected_revision.clone(),
                    })?;
                    store.mark_outbox_state(&op.operation_id, "done", None)?;
                    report.updated_issues += 1;
                }
            }
            "link_sub_issue" => {
                let payload: serde_json::Value = serde_json::from_str(&op.payload_json)?;
                let puid = payload["parent_uid"].as_str().unwrap_or_default();
                let cuid = payload["child_uid"].as_str().unwrap_or_default();
                let pb = store.get_work_binding(puid, GITHUB_BACKEND, repository)?;
                let cb = store.get_work_binding(cuid, GITHUB_BACKEND, repository)?;
                if let (Some(pid), Some(cid)) = (
                    pb.and_then(|b| b.remote_node_id),
                    cb.and_then(|b| b.remote_node_id),
                ) {
                    match transport.link_sub_issue(repository, &pid, &cid) {
                        Ok(()) => {
                            store.mark_outbox_state(&op.operation_id, "done", None)?;
                            report.linked_relations += 1;
                        }
                        Err(e) => {
                            report
                                .warnings
                                .push(format!("sub-issue link deferred: {e}"));
                        }
                    }
                }
            }
            "add_blocked_by" => {
                let payload: serde_json::Value = serde_json::from_str(&op.payload_json)?;
                let iuid = payload["issue_uid"].as_str().unwrap_or_default();
                let buid = payload["blocker_uid"].as_str().unwrap_or_default();
                let ib = store.get_work_binding(iuid, GITHUB_BACKEND, repository)?;
                let bb = store.get_work_binding(buid, GITHUB_BACKEND, repository)?;
                if let (Some(iid), Some(bid)) = (
                    ib.and_then(|b| b.remote_node_id),
                    bb.and_then(|b| b.remote_node_id),
                ) {
                    match transport.add_blocked_by(repository, &iid, &bid) {
                        Ok(()) => {
                            store.mark_outbox_state(&op.operation_id, "done", None)?;
                            report.linked_relations += 1;
                        }
                        Err(e) => {
                            report
                                .warnings
                                .push(format!("blocked_by link deferred: {e}"));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Step 2: Pull remote observations, run honest 3-way reconciliation, and import colleague sub-issues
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
        let Some(work_rec) = store.get_work_item(&binding.work_uid)? else {
            continue;
        };

        let remote_snap = transport.fetch_issue(repository, remote_number)?;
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

        // Rebuild local contract from current task state + curated contract fields
        let base_contract = store
            .load_work_revision(&binding.work_uid, &binding.base_revision)?
            .unwrap_or_else(|| work_rec.contract.clone());
        let local_contract = store.build_contract_from_task(work_rec.task_seq)?;
        let remote_contract = snapshot_to_contract(&base_contract, &remote_snap);

        let outcome = reconcile_three_way(&base_contract, &local_contract, &remote_contract, &now);

        if !outcome.conflicts.is_empty() {
            for conflict in &outcome.conflicts {
                store.record_work_conflict(conflict)?;
                report.conflicts_detected += 1;
            }
        } else if outcome.changed_remotely || outcome.changed_locally {
            let merged_rev = outcome.merged.revision_digest();
            store.update_work_item_contract(&outcome.merged)?;
            store.save_work_revision(&WorkRevision {
                revision_digest: merged_rev.clone(),
                work_uid: binding.work_uid.clone(),
                contract: outcome.merged.clone(),
                source: if outcome.changed_remotely && outcome.changed_locally {
                    "merged".into()
                } else if outcome.changed_remotely {
                    GITHUB_BACKEND.into()
                } else {
                    "local".into()
                },
                observed_at: now.clone(),
            })?;

            if outcome.changed_remotely {
                store.apply_remote_task_updates(
                    session,
                    work_rec.task_seq,
                    &outcome.merged.title,
                    &outcome.merged.outcome,
                )?;
                report.merged_from_remote += 1;
            }
            if outcome.changed_locally {
                // Only push merged markdown back if remote wasn't unstructured prose that we'd clobber
                if parsed.structured_complete {
                    let merged_body = render_github_markdown(&outcome.merged)?;
                    transport.update_issue(
                        repository,
                        remote_number,
                        &outcome.merged.title,
                        &merged_body,
                    )?;
                    report.updated_issues += 1;
                }
            }
            store.upsert_work_binding(&WorkBinding {
                base_revision: merged_rev,
                ..binding.clone()
            })?;
        }

        // Import any colleague-created sub-issues that do not yet exist locally
        let sub_issues = transport.list_sub_issues(repository, remote_number)?;
        for sub in sub_issues {
            if store
                .find_binding_by_remote_number(GITHUB_BACKEND, repository, sub.number)?
                .is_some()
            {
                continue;
            }
            let sub_parsed = parse_github_markdown(&sub.body);
            let sub_uid = new_uuid_v7();
            let sub_contract = WorkContract {
                schema: WORK_CONTRACT_SCHEMA.to_owned(),
                uid: sub_uid.clone(),
                title: sub.title.clone(),
                kind: TaskKind::Change,
                outcome: if sub_parsed.outcome.is_empty() {
                    sub.title.clone()
                } else {
                    sub_parsed.outcome
                },
                acceptance: sub_parsed.acceptance,
                scope: sub_parsed.scope,
                verification: sub_parsed.verification,
                proof: sub_parsed.proof,
                parent_uid: Some(binding.work_uid.clone()),
                needs_uids: Vec::new(),
            };
            let sub_rev = sub_contract.revision_digest();
            let sub_binding = WorkBinding {
                work_uid: sub_uid.clone(),
                backend: GITHUB_BACKEND.to_owned(),
                repository: repository.to_owned(),
                remote_node_id: Some(sub.node_id.clone()),
                remote_number: Some(sub.number),
                remote_url: Some(sub.url.clone()),
                base_revision: sub_rev,
            };
            store.import_remote_subtask(session, work_rec.task_seq, &sub_contract, &sub_binding)?;
            number_to_uid.insert(sub.number, sub_uid);
            report.imported_subtasks += 1;
        }
    }

    // Step 3: Detect remote blocked_by dependency cycles and materialize explicit conflicts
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

fn snapshot_to_contract(base: &WorkContract, snap: &RemoteIssueSnapshot) -> WorkContract {
    let parsed = parse_github_markdown(&snap.body);
    WorkContract {
        schema: base.schema.clone(),
        uid: base.uid.clone(),
        title: snap.title.trim().to_owned(),
        kind: base.kind,
        outcome: parsed.outcome,
        acceptance: if parsed.structured_complete {
            parsed.acceptance
        } else {
            base.acceptance.clone()
        },
        scope: if parsed.structured_complete {
            parsed.scope
        } else {
            base.scope.clone()
        },
        verification: if parsed.structured_complete {
            parsed.verification
        } else {
            base.verification.clone()
        },
        proof: if parsed.structured_complete {
            parsed.proof
        } else {
            base.proof.clone()
        },
        parent_uid: base.parent_uid.clone(),
        needs_uids: base.needs_uids.clone(),
    }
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
