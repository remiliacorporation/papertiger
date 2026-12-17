//! Receipts are not acknowledgements. Verify identity, content and native edges from
//! GETs, then save the actual (possibly partial) graph base and ack in one transaction.
use super::*;
use crate::work_store::{publication::Plan, reconcile};
use papertiger_core::{IssueEdge, render_github_markdown};
use serde_json::{Value, json};

fn gap() -> PtError {
    PtError::conflict("incomplete or conflicting GitHub readback")
}
fn root<'a>(obs: &'a WorkObservation, key: &IssueKey) -> PtResult<&'a Value> {
    let graph = &obs.relations;
    let node = &graph["nodes"][key.id.to_string()];
    if obs.source != "github"
        || node["key"] != json!(key)
        || node["state"] != obs.remote_state
        || obs.remote_state != "open"
        || !graph["frontier"].as_object().is_some_and(|x| x.is_empty())
        || !graph["dependency_cycles"]
            .as_array()
            .is_some_and(Vec::is_empty)
        || !graph["hierarchy_cycles"]
            .as_array()
            .is_some_and(Vec::is_empty)
        || !graph["nodes"].as_object().is_some_and(|nodes| {
            nodes
                .values()
                .all(|n| n["gaps"].as_array().is_some_and(Vec::is_empty))
        })
    {
        return Err(gap());
    }
    Ok(node)
}
fn edges(node: &Value, field: &str) -> PtResult<Vec<IssueEdge>> {
    serde_json::from_value(node[field].clone()).map_err(|_| gap())
}
fn parent(node: &Value) -> PtResult<Option<IssueKey>> {
    let p: Option<IssueEdge> =
        serde_json::from_value(node.get("parent").ok_or_else(gap)?.clone()).map_err(|_| gap())?;
    Ok(p.map(|e| e.issue))
}
impl SendCandidate {
    /// Both graphs are read outside the write transaction. Test reachability in the
    /// matching edge family only; inverse parent and child links are not a cycle.
    pub fn link_present(&self, a: &WorkObservation, b: &WorkObservation) -> PtResult<bool> {
        let target = self.target.as_ref().ok_or_else(stale)?;
        let from = issue(&self.source)?;
        let to = issue(target)?;
        if a.binding_id != self.source.binding_id
            || b.binding_id != target.binding_id
            || from.id == to.id
            || from.repository != to.repository
        {
            return Err(stale());
        }
        let source = root(a, &from)?;
        let dest = root(b, &to)?;
        let field = match self.status.kind {
            OutboxKind::LinkSubIssue => "children",
            OutboxKind::AddBlockedBy => "blockers",
            _ => return Err(stale()),
        };
        let present = edges(source, field)?.iter().any(|e| e.issue == to);
        if field == "children" && parent(dest)?.as_ref() != present.then_some(&from) {
            return Err(gap());
        }
        let mut stack = vec![to.id];
        let mut seen = BTreeSet::new();
        while let Some(id) = stack.pop() {
            if id == from.id {
                return Err(gap());
            }
            if seen.insert(id) {
                stack.extend(
                    edges(&b.relations["nodes"][id.to_string()], field)?
                        .into_iter()
                        .map(|e| e.issue.id),
                );
            }
        }
        Ok(present)
    }
}
/// A second GET between pull and claim must not quietly introduce a content edit.
pub(super) fn check_preflight(
    db: &Connection,
    op: &SendCandidate,
    fresh: Option<(&WorkObservation, &WorkObservation)>,
) -> PtResult<()> {
    match (op.status.kind, fresh) {
        (OutboxKind::CreateIssue, None) => Ok(()),
        (OutboxKind::CreateIssue, Some(_)) | (_, None) => Err(gap()),
        (_, Some((a, b))) => {
            if op.link_present(a, b)? {
                return Err(gap());
            }
            for o in [a, b] {
                if !db.query_row("SELECT EXISTS(SELECT 1 FROM work_observations WHERE binding_id=?1 AND raw_title=?2 AND raw_body=?3 AND remote_state='open' AND last_error IS NULL)",params![o.binding_id,o.raw_title,o.raw_body],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(gap());}
            }
            Ok(())
        }
    }
}
fn revision(db: &Connection, uid: &str, digest: &str) -> PtResult<WorkContract> {
    let raw: String = db
        .query_row(
            "SELECT contract_json FROM work_revisions WHERE work_uid=?1 AND revision_digest=?2",
            params![uid, digest],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    let c: WorkContract = serde_json::from_str(&raw)?;
    if c.uid != uid || c.revision_digest() != digest {
        return Err(stale());
    }
    Ok(c)
}
fn snapshot_base(
    db: &Connection,
    b: &WorkBinding,
    o: &WorkObservation,
    c: &WorkContract,
) -> PtResult<()> {
    db.execute("INSERT INTO work_revisions(work_uid,revision_digest,contract_json,source,observed_at) VALUES(?1,?2,?3,'delivery_readback',?4) ON CONFLICT(work_uid,revision_digest) DO NOTHING",params![c.uid,c.revision_digest(),serde_json::to_string(c)?,o.observed_at]).map_err(map_sql_err)?;
    reconcile::confirm(db, b, o, c)
}
fn ensure_unique(db: &Connection, key: &IssueKey, b: &WorkBinding) -> PtResult<()> {
    key.validate()?;
    if b.identity_state!=IdentityState::Pending || b.repository_id!=Some(key.repository.id) || b.repository!=key.repository.full_name || db.query_row("SELECT EXISTS(SELECT 1 FROM work_bindings WHERE binding_id<>?1 AND (remote_issue_id=?2 OR remote_node_id=?3 OR (repository=?4 AND (remote_number=?5 OR repository_id<>?6)) OR (repository_id=?6 AND repository<>?4))) OR EXISTS(SELECT 1 FROM sync_outbox WHERE binding_id<>?1 AND state='received' AND op_kind='create_issue' AND json_extract(remote_receipt,'$.issue.id')=?2)",params![b.binding_id,key.id,key.node_id,key.repository.full_name,key.number,key.repository.id],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(PtError::conflict("issue identity or pending target already bound or disputed"));}
    Ok(())
}
fn bind_create(
    db: &Connection,
    op: &SendCandidate,
    p: &Plan,
    key: &IssueKey,
    obs: &WorkObservation,
) -> PtResult<bool> {
    ensure_unique(db, key, &op.source)?;
    let id = op.source.binding_id;
    if obs.relations["nodes"][key.id.to_string()]["key"] != json!(key)
        || obs.source != "github"
        || obs.binding_id != id
    {
        return Err(gap());
    }
    let slot = p.slots.get(op.status.ordinal as usize).ok_or_else(stale)?;
    let c = revision(db, &op.source.work_uid, &slot.revision)?;
    let mut baseline = c.clone();
    baseline.parent_uid = None;
    baseline.needs_uids.clear();
    let matched = root(obs, key).is_ok()
        && obs.structured_complete
        && obs.dialect == "plain"
        && obs.raw_title == c.title
        && obs.raw_body.as_ref() == Some(&render_github_markdown(&c)?)
        && obs.blocking_count == 0
        && parent(&obs.relations["nodes"][key.id.to_string()])?.is_none();
    one(db.execute("UPDATE work_bindings SET identity_state='confirmed',remote_issue_id=?1,remote_node_id=?2,remote_number=?3,remote_url=?4,body_mode=?5,generation=generation+1,updated_at=?6 WHERE binding_id=?7 AND identity_state='pending' AND base_revision IS NULL AND remote_issue_id IS NULL AND remote_node_id IS NULL AND remote_number IS NULL AND remote_url IS NULL",params![key.id,key.node_id,key.number,key.url,if matched{"owned_plain"}else{"observe"},obs.observed_at,id]).map_err(map_sql_err)?)?;
    let current = binding(db, id)?;
    observe_in(
        db,
        &current,
        obs,
        if matched { &[] } else { &["unconfirmed_base"] },
    )?;
    if matched {
        snapshot_base(db, &current, obs, &baseline)?;
    }
    Ok(matched)
}
fn save_link_observation(db: &Connection, b: &WorkBinding, o: &WorkObservation) -> PtResult<bool> {
    let Some(base) = b.base_revision.as_deref() else {
        return Err(gap());
    };
    let c = revision(db, &b.work_uid, base)?;
    let actual = reconcile::project(db, b, o, &c)?;
    let comparable = actual.filter(|x| {
        let mut projected = c.clone();
        projected.parent_uid = x.parent_uid.clone();
        projected.needs_uids = x.needs_uids.clone();
        projected == *x
    });
    if let Some(remote) = comparable {
        reconcile::validate_graph(db, &remote)?;
        observe_in(db, b, o, &[])?;
        snapshot_base(db, b, o, &remote)?;
        Ok(true)
    } else {
        observe_in(db, b, o, &["projection_unknown"])?;
        Ok(false)
    }
}
fn ack(
    db: &Connection,
    op: &SendCandidate,
    receipt: &RemoteReceipt,
    matched: bool,
    mode: &str,
) -> PtResult<()> {
    let now = now_rfc3339();
    let raw = serde_json::to_string(receipt)?;
    let id = &op.status.operation_id;
    let reason = if matched {
        None
    } else {
        Some("identity verified; content disputed, review before continuing")
    };
    if op.status.attempts > 0 {
        one(db.execute("UPDATE sync_attempts SET finished_at=?2,result=?3,receipt_json=?4,error=?5 WHERE operation_id=?1 AND token=(SELECT attempt_token FROM sync_outbox WHERE operation_id=?1) AND result IN ('uncertain','received') AND json_extract(receipt_json,'$.request_digest')=?6",params![id,now,mode,raw,reason,receipt.request_digest]).map_err(map_sql_err)?)?;
    }
    one(db.execute("UPDATE sync_outbox SET state='done',remote_receipt=?2,last_error=?3,updated_at=?4 WHERE operation_id=?1 AND state IN ('uncertain','received','pending','blocked','deferred')",params![id,raw,reason,now]).map_err(map_sql_err)?)?;
    refresh_work(db, &op.source.work_uid)?;
    if let Some(t) = &op.target {
        refresh_work(db, &t.work_uid)?;
    }
    Ok(())
}
impl Store {
    /// GET by durable receipt only. No path from missing receipt to an automatic bind.
    pub fn confirm_create(
        &mut self,
        permit: &DrainPermit,
        op: &SendCandidate,
        obs: &WorkObservation,
    ) -> PtResult<bool> {
        let db = self.drain_tx(permit)?;
        check_candidate(&db, op)?;
        if op.status.kind != OutboxKind::CreateIssue
            || op.status.state != OutboxState::Received
            || op.status.attempts != 1
        {
            return Err(stale());
        }
        let p = validation::approved(&db, op)?;
        let r = op.receipt.as_ref().ok_or_else(stale)?;
        if r.target.is_some()
            || r.request_digest != validation::payload(&p, op)?.request_digest()?
        {
            return Err(stale());
        }
        let matched = bind_create(&db, op, &p, &r.issue, obs)?;
        ack(&db, op, r, matched, "confirmed")?;
        db.commit().map_err(map_sql_err)?;
        Ok(matched)
    }
    /// An already-present edge and a lost POST response both require the same exact
    /// two-ended readback. Neither is permission to send another request.
    pub fn confirm_link(
        &mut self,
        permit: &DrainPermit,
        op: &SendCandidate,
        a: &WorkObservation,
        b: &WorkObservation,
    ) -> PtResult<bool> {
        let db = self.drain_tx(permit)?;
        check_candidate(&db, op)?;
        if !(op.status.state.unsent() || op.status.state.recovery()) || !op.link_present(a, b)? {
            return Err(gap());
        }
        let p = validation::approved(&db, op)?;
        let payload = validation::payload(&p, op)?;
        let (source, target) = payload.endpoints().ok_or_else(stale)?;
        let receipt = RemoteReceipt {
            issue: source.clone(),
            target: Some(target.clone()),
            request_digest: payload.request_digest()?,
        };
        if op.receipt.as_ref().is_some_and(|prior| prior != &receipt) {
            return Err(stale());
        }
        let first = save_link_observation(&db, &op.source, a)?;
        let second = save_link_observation(&db, op.target.as_ref().ok_or_else(stale)?, b)?;
        ack(&db, op, &receipt, first && second, "verified_link")?;
        db.commit().map_err(map_sql_err)?;
        Ok(first && second)
    }
    pub fn operation_admission_digest(
        &self,
        op_id: &str,
        input: &IssueAdmission,
    ) -> PtResult<String> {
        let db = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        Ok(recovery(&db, op_id, input)?.0)
    }
    pub fn admit_operation(
        &mut self,
        s: &SessionInfo,
        op_id: &str,
        input: &IssueAdmission,
    ) -> PtResult<AdmissionReceipt> {
        self.with_drain(s, |store, permit| {
            let db = store.drain_tx(permit)?;
            let (digest, op, plan, seq) = recovery(&db, op_id, input)?;
            if input.expected != digest {
                return Err(PtError::stale("recovery preview changed; review again"));
            }
            let mut obs = input.observation.clone();
            obs.binding_id = op.source.binding_id;
            let matched = bind_create(&db, &op, &plan, &input.key, &obs)?;
            let receipt = RemoteReceipt {
                issue: input.key.clone(),
                target: None,
                request_digest: validation::payload(&plan, &op)?.request_digest()?,
            };
            ack(&db, &op, &receipt, matched, "operator_confirmed")?;
            let t = load_task_core(&db, seq)?;
            append_event(
                &db,
                &now_rfc3339(),
                &s.actor,
                "task",
                Some(t.task_id),
                Some(&t.plan_slug),
                Some(seq),
                None,
                "operation_admitted",
                None,
                Some(&json!({"operation":op_id,"digest":digest,"matched":matched})),
            )?;
            db.commit().map_err(map_sql_err)?;
            Ok(AdmissionReceipt {
                seq,
                binding_id: op.source.binding_id,
                existing: false,
            })
        })
    }
}
fn recovery(
    db: &Connection,
    id: &str,
    input: &IssueAdmission,
) -> PtResult<(String, SendCandidate, Plan, i64)> {
    let AdmissionTarget::Attach(seq) = input.target else {
        return Err(stale());
    };
    let op = candidate(db, id)?;
    let plan = validation::approved(db, &op)?;
    if input.adopt_plain || op.status.kind!=OutboxKind::CreateIssue || op.status.state!=OutboxState::Uncertain || op.receipt.is_some() || plan.dest.repo!=input.key.repository || plan.slots.get(op.status.ordinal as usize).is_none_or(|s|s.seq!=seq || s.uid!=op.source.work_uid) || !db.query_row("SELECT EXISTS(SELECT 1 FROM tasks JOIN task_work_bindings USING(task_id) WHERE seq=?1 AND work_uid=?2)",params![seq,op.source.work_uid],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(PtError::conflict("recovery requires the uncertain create and its exact pending target"));}
    ensure_unique(db, &input.key, &op.source)?;
    let digest = sha256_hex(&serde_json::to_vec(&(
        "operation_admission.v1",
        target_digest(db, input)?,
        &op.status,
        &op.source,
    ))?);
    Ok((digest, op, plan, seq))
}
