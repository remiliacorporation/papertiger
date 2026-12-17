//! Explicit, GET-only target verification. No inference from the caller's checkout.
use crate::{
    GitHubTransport,
    intake::{ScanBudget, projection, traverse},
    sync::bound_key,
};
use papertiger_core::{
    BriefContext, BriefInputs, BriefRequest, PtError, PtResult, PublicIssue, RepoSlug, SessionInfo,
    VerifiedTarget, WorkerBrief, parse_issue_body, render_public_brief, sha256_hex, validate_oid,
};
use papertiger_store::Store;
use std::collections::BTreeMap;
fn stale() -> PtError {
    PtError::stale("target, issue or prerequisites changed; sync and review again")
}
fn verify_issue(
    gh: &dyn GitHubTransport,
    inputs: &BriefInputs,
    req: &BriefRequest,
) -> PtResult<Option<PublicIssue>> {
    let mut verified = vec![];
    for (binding, digest) in &inputs.prerequisite_bindings {
        let key = bound_key(binding)?;
        if gh.repository(&binding.repository)?.key != key.repository {
            return Err(stale());
        }
        let mut cache = BTreeMap::new();
        let graph = traverse(
            gh,
            std::slice::from_ref(&key),
            ScanBudget::default(),
            &mut cache,
        )?;
        let (o, holds) = projection(&cache[&key.id], &graph, binding.binding_id)?;
        if !holds.is_empty()
            || &o.remote_digest != digest
            || o.blocking_count != 0
            || !graph.nodes[&key.id].gaps.is_empty()
        {
            return Err(stale());
        }
        verified.push(key);
    }
    let Some(binding) = &inputs.binding else {
        return Ok(None);
    };
    let key = bound_key(binding)?;
    let mut cache = BTreeMap::new();
    let graph = traverse(
        gh,
        std::slice::from_ref(&key),
        ScanBudget::default(),
        &mut cache,
    )?;
    let snap = &cache[&key.id];
    let (o, holds) = projection(snap, &graph, binding.binding_id)?;
    let root = &graph.nodes[&key.id];
    if !holds.is_empty()
        || o.remote_state != "open"
        || graph.nodes.values().any(|n| !n.gaps.is_empty())
        || !root.children.is_empty()
        || root.blockers.iter().any(|e| !verified.contains(&e.issue))
        || inputs.remote_digest.as_ref() != Some(&o.remote_digest)
    {
        return Err(stale());
    }
    if let Some(native) = &req.instructions.native {
        let parsed = parse_issue_body(o.raw_body.as_deref().ok_or_else(stale)?, &o.labels);
        let check = parsed.analysis.done_check.ok_or_else(stale)?;
        if native.body_sha256 != o.body_digest
            || native.check != check.command
            || Some(native.expected_exit) != check.exit
            || native.match_text != check.match_text
            || !parsed.analysis.needs.is_empty()
        {
            return Err(stale());
        }
    }
    Ok(Some(PublicIssue {
        url: key.url,
        updated_at: snap.updated_at.clone(),
        raw_sha256: o.body_digest,
        dialect: o.dialect,
    }))
}
pub fn verified_brief(
    store: &Store,
    s: &SessionInfo,
    gh: &dyn GitHubTransport,
    repo: &str,
    req: &BriefRequest,
) -> PtResult<WorkerBrief> {
    if !req.refresh {
        return Err(PtError::invalid(
            "pass --refresh to verify repository, branch and issue online",
        ));
    }
    RepoSlug::parse(repo)?;
    req.instructions.validate(&req.branch)?;
    if let Some(base) = &req.base {
        validate_oid(base)?;
    }
    let inputs = store.brief_inputs(req.seq, repo, req.instructions.policy)?;
    let dest = gh.repository(repo)?;
    if !dest.key.full_name.eq_ignore_ascii_case(repo)
        || inputs.binding.as_ref().is_some_and(|b| {
            b.repository_id != Some(dest.key.id) || b.repository != dest.key.full_name
        })
    {
        return Err(stale());
    }
    let base = gh.branch_tip(&dest.key.full_name, &req.branch)?;
    validate_oid(&base)?;
    if req
        .base
        .as_ref()
        .is_some_and(|v| !v.eq_ignore_ascii_case(&base))
    {
        return Err(stale());
    }
    let issue = verify_issue(gh, &inputs, req)?;
    let context = BriefContext {
        target: VerifiedTarget {
            repo: dest.key.clone(),
            branch: req.branch.clone(),
            base: base.clone(),
        },
        issue,
        prerequisites: inputs.prerequisites.clone(),
        instructions: req.instructions.clone(),
    };
    let markdown = render_public_brief(&inputs.contract, &context)?;
    if gh.repository(repo)? != dest
        || verify_issue(gh, &inputs, req)? != context.issue
        || gh.branch_tip(&dest.key.full_name, &req.branch)? != base
        || store.brief_inputs(req.seq, repo, req.instructions.policy)? != inputs
    {
        return Err(stale());
    }
    store.check_public_bytes(s, &markdown)?;
    Ok(WorkerBrief {
        digest: sha256_hex(markdown.as_bytes()),
        markdown,
    })
}
