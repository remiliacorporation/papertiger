//! Read-only GitHub refresh. No queued operation is consumed by a pull.
use crate::{
    intake::{ScanBudget, projection, traverse},
    transport::{GITHUB_BACKEND, GitHubTransport},
};
use papertiger_core::{
    IdentityState, IssueKey, PtError, PtResult, RepoRef, RepoSlug, SessionInfo, WorkBinding,
};
use papertiger_store::Store;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    pub repository: String,
    pub conflicts_detected: usize,
    pub observations_updated: usize,
    pub warnings: Vec<String>,
}

pub(crate) fn bound_key(b: &WorkBinding) -> PtResult<IssueKey> {
    let missing = || PtError::conflict("incomplete binding identity");
    let key = IssueKey {
        repository: RepoRef {
            id: b.repository_id.ok_or_else(missing)?,
            full_name: b.repository.clone(),
        },
        id: b.remote_issue_id.ok_or_else(missing)?,
        number: b.remote_number.ok_or_else(missing)?,
        node_id: b.remote_node_id.clone().ok_or_else(missing)?,
        url: b.remote_url.clone().ok_or_else(missing)?,
    };
    key.validate()?;
    Ok(key)
}
pub fn sync_repository(
    store: &mut Store,
    session: &SessionInfo,
    gh: &dyn GitHubTransport,
    repository: &str,
) -> PtResult<SyncReport> {
    RepoSlug::parse(repository)?;
    let mut report = SyncReport {
        repository: repository.into(),
        ..Default::default()
    };
    report
        .warnings
        .push("Pull only: no publication, imports or private task rewrites.".into());
    let legacy = store.legacy_hold_count()?;
    if legacy > 0 {
        report.warnings.push(format!(
            "{legacy} legacy records require review across this authority; inspect conflicts"
        ));
    }
    let mut cache = BTreeMap::new();
    let mut failure = None;
    for b in store.list_work_bindings(GITHUB_BACKEND, repository)? {
        if b.identity_state != IdentityState::Confirmed {
            report
                .warnings
                .push(format!("binding {} requires identity review", b.binding_id));
            continue;
        }
        let stamp = store.reconciliation_stamp(&b)?;
        let key = bound_key(&b)?;
        let graph = match traverse(
            gh,
            std::slice::from_ref(&key),
            ScanBudget::default(),
            &mut cache,
        ) {
            Ok(graph) => graph,
            Err(err) => {
                store.mark_observation_stale(&b)?;
                failure = Some(err);
                continue;
            }
        };
        let snap = &cache[&key.id];
        let (obs, mut holds) = projection(snap, &graph, b.binding_id)?;
        if b.base_revision.is_none() {
            holds.push("unconfirmed_base".into());
        }
        if !obs.structured_complete {
            holds.push("raw_drift".into());
        }
        for n in graph.nodes.values() {
            report.warnings.extend(n.gaps.clone());
        }
        if !graph.frontier.is_empty() {
            report.warnings.push(format!(
                "{} dependency nodes inaccessible or beyond budget",
                graph.frontier.len()
            ));
        }
        match store.apply_reconciliation(session, &b, &stamp, &obs, &holds) {
            Ok(count) => {
                report.conflicts_detected += count;
                report.observations_updated += 1;
            }
            Err(e) => {
                store.mark_observation_stale(&b)?;
                failure = Some(e);
            }
        }
    }
    if let Some(err) = failure {
        return Err(err);
    }
    Ok(report)
}
pub fn resolve_conflict(
    store: &mut Store,
    s: &SessionInfo,
    gh: &dyn GitHubTransport,
    req: &papertiger_core::ResolveRequest,
) -> PtResult<papertiger_core::WorkConflict> {
    let id = store
        .list_work_conflicts(false)?
        .into_iter()
        .find(|c| c.conflict_id == req.id && c.token.as_ref() == Some(&req.token))
        .and_then(|c| c.binding_id)
        .ok_or_else(|| PtError::stale("refresh conflict token"))?;
    let b = store
        .binding_by_id(id)?
        .ok_or_else(|| PtError::conflict("binding missing"))?;
    let key = bound_key(&b)?;
    let mut cache = BTreeMap::new();
    let graph = traverse(
        gh,
        std::slice::from_ref(&key),
        ScanBudget::default(),
        &mut cache,
    )?;
    let (obs, holds) = projection(&cache[&key.id], &graph, id)?;
    if !holds.is_empty() {
        return Err(PtError::conflict("repair graph before resolving"));
    }
    store.resolve_work_conflict(s, &b, &obs, req)
}
