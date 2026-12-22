//! Explicit, GET-only target verification. No inference from the caller's checkout.
use crate::{
    GitHubTransport,
    intake::{ScanBudget, projection, traverse},
    sync::bound_key,
};
use papertiger_core::{
    BriefContext, BriefInputs, BriefRequest, NativeInstructions, PtError, PtResult, PublicIssue,
    RepoSlug, SessionInfo, VerifiedTarget, WorkerBrief, WorkerPolicy, done_check_command_digest,
    done_check_digest, now_rfc3339, parse_issue_body, render_public_brief, sha256_hex,
    validate_branch, validate_oid,
};
use papertiger_store::Store;
use std::collections::BTreeMap;
fn stale() -> PtError {
    PtError::stale("target, issue or prerequisites changed; sync and review again")
}
fn verify_issue(
    gh: &dyn GitHubTransport,
    inputs: &BriefInputs,
    policy: WorkerPolicy,
    explicit_native: Option<&NativeInstructions>,
) -> PtResult<(Option<PublicIssue>, Option<NativeInstructions>)> {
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
        return Ok((None, explicit_native.cloned()));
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
    let derived_native = if policy == WorkerPolicy::Redtape {
        let raw_body = o.raw_body.as_deref().ok_or_else(stale)?;
        let parsed = parse_issue_body(raw_body, &o.labels);
        let check = parsed.analysis.done_check.ok_or_else(stale)?;
        let check_digest = done_check_digest(raw_body)
            .unwrap_or_else(|| done_check_command_digest(&check.command));
        if !parsed.analysis.needs.is_empty() {
            return Err(stale());
        }
        if let Some(native) = explicit_native {
            if native.body_sha256 != o.body_digest
                || native.check != check.command
                || native.expected_exit != check.exit.unwrap_or(0)
                || native.match_text != check.match_text
                || native.task_digest_trailer.as_deref().is_some_and(|t| {
                    t.strip_prefix("Task-Digest: ")
                        .is_none_or(|d| !d.eq_ignore_ascii_case(&check_digest))
                })
            {
                return Err(stale());
            }
            Some(native.clone())
        } else {
            Some(NativeInstructions {
                body_sha256: o.body_digest.clone(),
                claim: None,
                pin: None,
                task_trailer: format!("Task: #{}", key.number),
                task_digest_trailer: Some(format!("Task-Digest: {check_digest}")),
                pin_trailer: None,
                check: check.command,
                expected_exit: check.exit.unwrap_or(0),
                match_text: check.match_text,
            })
        }
    } else {
        explicit_native.cloned()
    };
    Ok((
        Some(PublicIssue {
            url: key.url,
            updated_at: snap.updated_at.clone(),
            raw_sha256: o.body_digest,
            dialect: o.dialect,
        }),
        derived_native,
    ))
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
    if let Some(base) = &req.base {
        validate_oid(base)?;
    }
    let dest = gh.repository(repo)?;
    let target_branch = req
        .branch
        .as_deref()
        .unwrap_or(&dest.default_branch)
        .to_string();
    validate_branch(&target_branch)?;
    req.instructions.validate(&target_branch)?;
    let effective_policy = match req.instructions.policy {
        Some(p) => p,
        None => store.binding_policy(req.seq, repo)?,
    };
    let inputs = store.brief_inputs(req.seq, repo, effective_policy)?;
    if !dest.key.full_name.eq_ignore_ascii_case(repo)
        || inputs.binding.as_ref().is_some_and(|b| {
            b.repository_id != Some(dest.key.id) || b.repository != dest.key.full_name
        })
    {
        return Err(stale());
    }
    let base = gh.branch_tip(&dest.key.full_name, &target_branch)?;
    validate_oid(&base)?;
    if req
        .base
        .as_ref()
        .is_some_and(|v| !v.eq_ignore_ascii_case(&base))
    {
        return Err(stale());
    }
    let (issue, native) = verify_issue(
        gh,
        &inputs,
        effective_policy,
        req.instructions.native.as_ref(),
    )?;
    let mut instructions = req.instructions.clone();
    instructions.policy = Some(effective_policy);
    instructions.native = native;
    if instructions.neighbors.is_empty()
        && instructions.scanned_at.is_none()
        && let Ok(reads) = gh.pull_reads()
        && let Ok(pulls) = reads.list_pulls(&dest.key.full_name, "open")
    {
        instructions.neighbors = pulls
            .into_iter()
            .take(20)
            .map(|p| format!("#{} {}", p.number, p.head.name))
            .collect();
        instructions.scanned_at = Some(now_rfc3339());
        instructions.coverage = Some("live".into());
    }
    let context = BriefContext {
        target: VerifiedTarget {
            repo: dest.key.clone(),
            branch: target_branch.clone(),
            base: base.clone(),
        },
        issue,
        prerequisites: inputs.prerequisites.clone(),
        instructions,
    };
    let markdown = render_public_brief(&inputs.contract, &context)?;
    let (recheck_issue, _) = verify_issue(
        gh,
        &inputs,
        effective_policy,
        req.instructions.native.as_ref(),
    )?;
    if gh.repository(repo)? != dest
        || recheck_issue != context.issue
        || gh.branch_tip(&dest.key.full_name, &target_branch)? != base
        || store.brief_inputs(req.seq, repo, effective_policy)? != inputs
    {
        return Err(stale());
    }
    store.check_public_bytes(s, &markdown)?;
    Ok(WorkerBrief {
        digest: sha256_hex(markdown.as_bytes()),
        markdown,
    })
}
