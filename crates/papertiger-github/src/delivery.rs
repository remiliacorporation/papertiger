//! Explicit delivery only. The pull path does not import the sender. Network calls are
//! always outside SQLite transactions. No title searches, retries or issue edits.
use crate::{
    GitHubTransport, SyncReport,
    intake::{ScanBudget, projection, traverse},
    sync::{bound_key, sync_repository},
};
use papertiger_core::{
    Destination, ErrorCode, IssueKey, OutboxKind, OutboxState, PtError, PtResult, RepoSlug,
    SessionInfo, WorkObservation, validate_sha256,
};
use papertiger_store::{
    Store,
    work_store::delivery::{DeliveryHold, DrainPermit, SendCandidate},
};
use std::collections::BTreeMap;

pub fn apply_publication(
    store: &mut Store,
    s: &SessionInfo,
    gh: &dyn GitHubTransport,
    repo: &str,
    digest: &str,
) -> PtResult<SyncReport> {
    RepoSlug::parse(repo)?;
    if validate_sha256(digest)? != digest {
        return Err(PtError::invalid("exact confirmed plan digest required"));
    }
    store.require_publication_enabled()?;
    if store.delivery_statuses(repo, Some(digest))?.is_empty() {
        return Err(PtError::invalid(
            "no approved operations for this repository and digest",
        ));
    }
    let mut report=store.with_drain(s,|store,permit|{
        let (mut report,pulled)=match sync_repository(store,s,gh,repo){
            Ok(mut report)=>{report.warnings.retain(|w|!w.starts_with("Pull only:"));(report,true)},
            Err(e) if matches!(e.code,ErrorCode::ExternalTool|ErrorCode::Conflict|ErrorCode::StaleRevision|ErrorCode::LeakRefused)=>{
                let mut report=SyncReport{repository:repo.into(),..Default::default()};
                report.warnings.push(format!("Pull failed ({}); no sends. Refresh before applying.",e.code.as_str()));(report,false)
            },Err(e)=>return Err(e),
        };
        report.applying=Some(digest.to_owned());
        let mut queue=store.delivery_statuses(repo,Some(digest))?;
        // First settle all receipts, regardless of ordinal. A previous uncertain create
        // blocks the remaining plan until the operator explicitly identifies it.
        queue.sort_by_key(|row|(!row.state.recovery(),row.ordinal));
        let mut can_send=pulled;
        for entry in queue{
            let op=store.send_candidate(permit,&entry.operation_id)?;
            if op.status().plan_digest!=digest{return Err(PtError::stale("plan changed during delivery"));}
            if op.status().state.unsent() && !can_send{
                let why=if missing_endpoint(&op){DeliveryHold::Endpoint}else{DeliveryHold::Review};
                store.hold_delivery(permit,&op,why)?;
            }else if op.status().state.unsent() || op.status().state.recovery(){
                let result=process(store,permit,gh,&op,&mut report);
                if let Err(e)=result{
                    report.warnings.push(format!("{}: {} during delivery; inspect the operation and read back before continuing",entry.operation_id,e.code.as_str()));
                    let current=store.send_candidate(permit,&entry.operation_id)?;
                    if current.status().state.unsent(){store.hold_delivery(permit,&current,DeliveryHold::Observation)?;}
                    can_send=false;
                }else if store.send_candidate(permit,&entry.operation_id)?.status().state!=OutboxState::Done{can_send=false;}
            }
        }
        Ok(report)
    })?;
    // End-of-drain recovery also covers a failure to persist the response itself.
    report.load_queue(store)?;
    if report
        .operations
        .iter()
        .any(|o| o.kind == OutboxKind::CreateIssue && o.state == OutboxState::Uncertain)
    {
        match gh.list_issues(repo, "all") {
            Ok(keys) => {
                for key in keys {
                    key.validate()?;
                    if key.repository.full_name.eq_ignore_ascii_case(repo)
                        && store.binding_by_issue_id("github", key.id)?.is_none()
                    {
                        report.candidates.push(key);
                    }
                }
                report.warnings.push("Unbound locators are diagnostic only. Verify a specific issue with intake; absence is not evidence that creation failed.".into());
            }
            Err(e) => report.warnings.push(format!(
                "Diagnostic issue scan unavailable ({}); do not recreate.",
                e.code.as_str()
            )),
        }
    }
    Ok(report)
}
fn missing_endpoint(op: &SendCandidate) -> bool {
    op.status().kind != OutboxKind::CreateIssue
        && (op.source().remote_issue_id.is_none()
            || op.target().is_none_or(|b| b.remote_issue_id.is_none()))
}
fn read_one(
    gh: &dyn GitHubTransport,
    key: &IssueKey,
    binding: i64,
    cache: &mut BTreeMap<i64, crate::RemoteIssueSnapshot>,
) -> PtResult<WorkObservation> {
    let graph = traverse(gh, std::slice::from_ref(key), ScanBudget::default(), cache)?;
    let snap = cache
        .get(&key.id)
        .ok_or_else(|| PtError::external("missing issue readback"))?;
    if &snap.key != key {
        return Err(PtError::conflict("issue identity moved"));
    }
    Ok(projection(snap, &graph, binding)?.0)
}
fn link_readback(
    gh: &dyn GitHubTransport,
    op: &SendCandidate,
) -> PtResult<(WorkObservation, WorkObservation)> {
    let target = op
        .target()
        .ok_or_else(|| PtError::conflict("missing link target"))?;
    let mut cache = BTreeMap::new();
    let a = read_one(
        gh,
        &bound_key(op.source())?,
        op.source().binding_id,
        &mut cache,
    )?;
    let b = read_one(gh, &bound_key(target)?, target.binding_id, &mut cache)?;
    Ok((a, b))
}
fn destination(gh: &dyn GitHubTransport, op: &SendCandidate) -> PtResult<Destination> {
    let info = gh.repository(&op.source().repository)?;
    if Some(info.key.id) != op.source().repository_id
        || info.key.full_name != op.source().repository
    {
        return Err(PtError::stale("destination identity changed"));
    }
    Ok(Destination {
        repo: info.key,
        visibility: info.visibility,
    })
}
fn process(
    store: &mut Store,
    p: &DrainPermit,
    gh: &dyn GitHubTransport,
    op: &SendCandidate,
    report: &mut SyncReport,
) -> PtResult<()> {
    let create = op.status().kind == OutboxKind::CreateIssue;
    if create && op.status().state == OutboxState::Uncertain {
        return Ok(());
    }
    if missing_endpoint(op) {
        return store.hold_delivery(p, op, DeliveryHold::Endpoint);
    }
    let mut sent = false;
    if op.status().state.unsent() {
        let fresh = if create {
            None
        } else {
            let (a, b) = link_readback(gh, op)?;
            if op.link_present(&a, &b)? {
                destination(gh, op)?;
                store.confirm_link(p, op, &a, &b)?;
                report.confirmed_existing += 1;
                return Ok(());
            }
            Some((a, b))
        };
        let dest = match destination(gh, op) {
            Ok(d) => d,
            Err(e) if matches!(e.code, ErrorCode::Conflict | ErrorCode::StaleRevision) => {
                return store.hold_delivery(p, op, DeliveryHold::Destination);
            }
            Err(e) => return Err(e),
        };
        let Some(mut attempt) =
            store.claim_send(p, op, &dest, fresh.as_ref().map(|(a, b)| (a, b)))?
        else {
            return Ok(());
        };
        let response = match gh.post(attempt.take_request()?) {
            Ok(key) => Some(key),
            Err(e) => {
                report.warnings.push(format!(
                    "POST {} returned no verifiable receipt ({}); no retry",
                    op.status().operation_id,
                    e.code.as_str()
                ));
                None
            }
        };
        store.record_receipt(p, attempt, response)?;
        sent = true;
    }
    let current = store.send_candidate(p, &op.status().operation_id)?;
    if create {
        if let Some(receipt) = current.receipt() {
            destination(gh, &current)?;
            let obs = read_one(
                gh,
                &receipt.issue,
                current.source().binding_id,
                &mut BTreeMap::new(),
            )?;
            let matched = store.confirm_create(p, &current, &obs)?;
            if sent {
                report.created += 1;
            } else {
                report.confirmed_existing += 1;
            }
            if !matched {
                report.warnings.push(format!(
                    "{} identity confirmed; content requires manual review",
                    receipt.issue.url
                ));
            }
        }
    } else {
        // Includes a lost response: even definitive-looking errors are not retried.
        destination(gh, &current)?;
        let (a, b) = link_readback(gh, &current)?;
        if current.link_present(&a, &b)? {
            store.confirm_link(p, &current, &a, &b)?;
            if sent {
                report.confirmed_links += 1;
            } else {
                report.confirmed_existing += 1;
            }
        } else {
            report
                .warnings
                .push("Link still absent on readback; no automatic retry.".into());
        }
    }
    Ok(())
}
