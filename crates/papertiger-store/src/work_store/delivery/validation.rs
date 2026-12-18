//! Authenticate the immutable approval, then reconstruct the request from *current*
//! authority rows. A finished create may resolve a symbolic slot, never change its content.
use super::*;
use crate::work_store::publication::{self, Plan, Slot};
use papertiger_core::PlannedOp;

pub(super) fn approved(db: &Connection, op: &SendCandidate) -> PtResult<Plan> {
    let raw: String = db
        .query_row(
            "SELECT plan_json FROM sync_outbox WHERE operation_id=?1",
            [&op.status.operation_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if sha256_hex(raw.as_bytes()) != op.status.plan_digest {
        return Err(stale());
    }
    let plan: Plan = serde_json::from_str(&raw)?;
    let root = plan.slots.first().ok_or_else(stale)?;
    if plan.version!=1 || serde_json::to_string(&plan)?!=raw || !db.query_row("SELECT EXISTS(SELECT 1 FROM canonical_events WHERE entity_seq=?1 AND kind='publication_approved' AND json_extract(payload,'$.digest')=?2)",params![root.seq,op.status.plan_digest],|r|r.get::<_,bool>(0)).map_err(map_sql_err)? {return Err(stale());}
    check_row(db, &plan, op, &raw)?;
    Ok(plan)
}
fn slot(p: &Plan, n: usize) -> PtResult<&Slot> {
    p.slots
        .get(n.checked_sub(1).ok_or_else(stale)?)
        .ok_or_else(stale)
}
fn verify_slot(p: &Plan, n: usize, b: &WorkBinding) -> PtResult<()> {
    let s = slot(p, n)?;
    if s.uid != b.work_uid
        || b.backend != "github"
        || b.repository_id != Some(p.dest.repo.id)
        || b.repository != p.dest.repo.full_name
    {
        return Err(stale());
    }
    if let Some(old) = &s.binding
        && (old.binding_id != b.binding_id || issue(old)? != issue(b)?)
    {
        return Err(stale());
    }
    Ok(())
}
fn check_row(db: &Connection, p: &Plan, op: &SendCandidate, raw: &str) -> PtResult<()> {
    let action = p
        .actions
        .get(op.status.ordinal as usize)
        .ok_or_else(stale)?;
    let (kind, n, target) = match *action {
        PlannedOp::CreateIssue { slot, .. } => (OutboxKind::CreateIssue, slot, None),
        PlannedOp::Existing { .. } => return Err(stale()),
        PlannedOp::LinkSubIssue { parent, child } => {
            (OutboxKind::LinkSubIssue, parent, Some(child))
        }
        PlannedOp::AddBlockedBy { issue, blocker } => {
            (OutboxKind::AddBlockedBy, issue, Some(blocker))
        }
    };
    verify_slot(p, n, &op.source)?;
    match (target, &op.target) {
        (None, None) => {}
        (Some(n), Some(b)) => verify_slot(p, n, b)?,
        _ => return Err(stale()),
    }
    let s = slot(p, n)?;
    let payload = serde_json::to_string(action)?;
    if kind!=op.status.kind || !db.query_row("SELECT EXISTS(SELECT 1 FROM sync_outbox WHERE operation_id=?1 AND expected_revision=?2 AND payload_json=?3 AND payload_digest=?4 AND approval_generation=?5 AND plan_json=?6 AND work_uid=?7)",params![op.status.operation_id,s.revision,payload,sha256_hex(payload.as_bytes()),s.generation,raw,s.uid],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(stale());}
    Ok(())
}
pub(super) fn payload(p: &Plan, op: &SendCandidate) -> PtResult<OutboxPayload> {
    match p
        .actions
        .get(op.status.ordinal as usize)
        .ok_or_else(stale)?
    {
        PlannedOp::CreateIssue {
            title,
            body,
            labels,
            ..
        } => Ok(OutboxPayload::CreateIssue {
            repo: p.dest.repo.clone(),
            title: title.clone(),
            body: body.clone(),
            labels: labels.clone(),
        }),
        PlannedOp::LinkSubIssue { .. } => Ok(OutboxPayload::LinkSubIssue {
            parent: issue(&op.source)?,
            child: issue(op.target.as_ref().ok_or_else(stale)?)?,
        }),
        PlannedOp::AddBlockedBy { .. } => Ok(OutboxPayload::AddBlockedBy {
            issue: issue(&op.source)?,
            blocker: issue(op.target.as_ref().ok_or_else(stale)?)?,
        }),
        PlannedOp::Existing { .. } => Err(stale()),
    }
}
fn check_rows(db: &Connection, p: &Plan, op: &SendCandidate) -> PtResult<()> {
    let raw = serde_json::to_string(p)?;
    let mut st=db.prepare("SELECT operation_id FROM sync_outbox WHERE plan_digest=?1 AND state NOT IN ('superseded','quarantined') ORDER BY ordinal,operation_id").map_err(map_sql_err)?;
    let mut rows = st.query([&op.status.plan_digest]).map_err(map_sql_err)?;
    for (ordinal, action) in p.actions.iter().enumerate() {
        if matches!(action, PlannedOp::Existing { .. }) {
            continue;
        }
        let id: String = rows
            .next()
            .map_err(map_sql_err)?
            .ok_or_else(stale)?
            .get(0)
            .map_err(map_sql_err)?;
        let row = candidate(db, &id)?;
        if row.status.ordinal != ordinal as i64 {
            return Err(stale());
        }
        check_row(db, p, &row, &raw)?;
        if row.status.state.recovery() || row.status.state == OutboxState::Sending {
            return Err(PtError::conflict("earlier attempt requires readback"));
        }
        if row.status.state.unsent() && (row.status.attempts != 0 || row.receipt.is_some()) {
            return Err(stale());
        }
        if row.status.kind == OutboxKind::CreateIssue {
            match row.status.state {
                OutboxState::Done => {
                    let receipt = row.receipt.as_ref().ok_or_else(stale)?;
                    if receipt.issue != issue(&row.source)?
                        || receipt.target.is_some()
                        || receipt.request_digest != payload(p, &row)?.request_digest()?
                    {
                        return Err(stale());
                    }
                }
                _ if row.source.identity_state != IdentityState::Pending
                    || row.source.remote_number.is_some()
                    || row.source.remote_issue_id.is_some()
                    || row.source.remote_node_id.is_some()
                    || row.source.remote_url.is_some()
                    || row.source.base_revision.is_some() =>
                {
                    return Err(stale());
                }
                _ => {}
            }
        }
    }
    if rows.next().map_err(map_sql_err)?.is_some() {
        return Err(stale());
    }
    Ok(())
}
fn verify_existing(db: &Connection, b: &WorkBinding) -> PtResult<()> {
    // Never use a green from a failed refresh, or mistake a content disagreement for
    // permission to publish some other member. Open prerequisites are not graph gaps.
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM work_observations o JOIN work_bindings b USING(binding_id) WHERE binding_id=?1 AND last_error IS NULL AND remote_state='open' AND structured_complete=1 AND dialect='plain' AND b.body_mode='owned_plain' AND b.base_revision IS NOT NULL AND b.base_title=o.raw_title AND b.base_body=o.raw_body AND json_array_length(coverage_json,'$.gaps')=0 AND NOT EXISTS(SELECT 1 FROM json_each(coverage_json,'$.frontier')))",[b.binding_id],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(PtError::conflict("refresh or review required"));}
    Ok(())
}
pub(super) fn review(
    db: &Connection,
    op: &SendCandidate,
    dest: &Destination,
) -> PtResult<OutboxPayload> {
    let p = approved(db, op)?;
    if &p.dest != dest {
        return Err(stale());
    }
    check_rows(db, &p, op)?;
    // Generation and ancestry are checked even for slots already delivered. An
    // ordinary private note or title change does not alter approved public bytes.
    for s in &p.slots {
        let d = publication::load(db, s.seq)?.ok_or_else(stale)?;
        if d.generation != s.generation
            || d.revision != s.revision
            || d.state != "curated"
            || d.contract.uid != s.uid
        {
            return Err(stale());
        }
    }
    let mut live = publication::compile_plan_with_format(db, p.slots[0].seq, dest, p.format)?;
    if live.slots.len() != p.slots.len() || live.actions.len() != p.actions.len() {
        return Err(stale());
    }
    for (i, (before, after)) in p.slots.iter().zip(&mut live.slots).enumerate() {
        if let Some(b) = &after.binding {
            verify_slot(&p, i + 1, b)?;
            verify_existing(db, b)?;
            if before.binding.is_none() {
                // The verified done receipt above is the only allowed substitution.
                let PlannedOp::Existing {
                    slot,
                    title,
                    body,
                    manual_change: false,
                    ..
                } = &live.actions[i]
                else {
                    return Err(stale());
                };
                live.actions[i] = PlannedOp::CreateIssue {
                    slot: *slot,
                    title: title.clone(),
                    body: body.clone(),
                    labels: if p.format == papertiger_core::IssueFormat::Redtape {
                        vec!["task".to_string()]
                    } else {
                        Vec::new()
                    },
                };
            }
            // Observing an approved edge advances the confirmed graph base. Compare
            // immutable locator and freshly observed text, not the old pull counter.
            after.binding = before.binding.clone();
        }
    }
    if sha256_hex(&serde_json::to_vec(&live)?) != op.status.plan_digest {
        return Err(stale());
    }
    payload(&live, op)
}
