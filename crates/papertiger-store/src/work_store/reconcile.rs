//! Compare a fresh, complete remote projection to a confirmed baseline. Never edit task prose.
use super::publication::{guard_bytes, quarantine, save_contract};
use super::*;
use papertiger_core::{
    BodyMode, ConflictKind, FieldConflict, IssueEdge, Resolution, ResolveRequest, WorkField,
    reconcile_three_way, render_github_markdown,
};
use serde_json::json;

pub(super) fn conflicts(db: &Connection, all: bool) -> PtResult<Vec<WorkConflict>> {
    let mut st=db.prepare("SELECT v.conflict_id,v.binding_id,v.work_uid,v.field,v.base_value,v.local_value,v.remote_value,v.invalidates_proofs,v.resolution,v.detected_at,c.status,c.fingerprint,b.generation,w.revision_digest,c.local_revision,w.public_generation FROM visible_work_conflicts v LEFT JOIN work_conflicts c ON c.conflict_id=v.conflict_id LEFT JOIN work_bindings b ON b.binding_id=v.binding_id JOIN work_items w ON w.work_uid=v.work_uid WHERE ?1 OR v.resolution IS NULL ORDER BY v.detected_at DESC,v.conflict_id").map_err(map_sql_err)?;
    let mut rows = st.query([all]).map_err(map_sql_err)?;
    let mut result = vec![];
    while let Some(r) = rows.next().map_err(map_sql_err)? {
        let text = |n: usize| r.get::<_, String>(n).map_err(map_sql_err);
        let field = text(3)?;
        let invalidates_proofs = r.get(7).map_err(map_sql_err)?;
        let id = text(0)?;
        let mut token = None;
        let resolution: Option<String> = r.get(8).map_err(map_sql_err)?;
        let kind = if let Some(f) = WorkField::ALL.into_iter().find(|f| f.name() == field) {
            if resolution.is_none() && text(13)? == text(14)? {
                token = Some(sha256_hex(&serde_json::to_vec(&(
                    &id,
                    text(11)?,
                    r.get::<_, i64>(12).map_err(map_sql_err)?,
                    text(13)?,
                    r.get::<_, i64>(15).map_err(map_sql_err)?,
                ))?));
            }
            ConflictKind::Field(Box::new(FieldConflict {
                field: f,
                base: serde_json::from_str(&text(4)?)?,
                local: serde_json::from_str(&text(5)?)?,
                remote: serde_json::from_str(&text(6)?)?,
                invalidates_proofs,
            }))
        } else {
            ConflictKind::Structural(text(6)?)
        };
        result.push(WorkConflict {
            schema: papertiger_core::work::WORK_CONFLICT_SCHEMA.into(),
            conflict_id: id,
            binding_id: r.get(1).map_err(map_sql_err)?,
            work_uid: text(2)?,
            field,
            kind,
            invalidates_proofs,
            status: r
                .get::<_, Option<String>>(10)
                .map_err(map_sql_err)?
                .unwrap_or_else(|| {
                    if resolution.is_some() {
                        "resolved".into()
                    } else {
                        "open".into()
                    }
                }),
            resolution,
            token,
            detected_at: text(9)?,
        });
    }
    Ok(result)
}
fn local(db: &Connection, b: &WorkBinding) -> PtResult<(i64, WorkContract, String)> {
    let (seq,raw,state)=db.query_row("SELECT seq,contract_json,publication_state FROM tasks JOIN task_work_bindings USING(task_id) JOIN work_items USING(work_uid) WHERE work_uid=?1",[&b.work_uid],|r|Ok((r.get(0)?,r.get::<_,String>(1)?,r.get(2)?))).map_err(map_sql_err)?;
    Ok((seq, serde_json::from_str(&raw)?, state))
}
pub(super) fn project(
    db: &Connection,
    b: &WorkBinding,
    o: &WorkObservation,
    c: &WorkContract,
) -> PtResult<Option<WorkContract>> {
    if b.body_mode != BodyMode::OwnedPlain
        || !o.structured_complete
        || o.dialect != "plain"
        || !o.coverage["gaps"].as_array().is_some_and(Vec::is_empty)
    {
        return Ok(None);
    }
    let node = &o.relations["nodes"][b
        .remote_issue_id
        .ok_or_else(|| PtError::conflict("missing identity"))?
        .to_string()];
    let map = |edge: IssueEdge| -> PtResult<Option<String>> {
        let key = edge.issue;
        key.validate()?;
        db.query_row("SELECT work_uid FROM work_bindings WHERE identity_state='confirmed' AND repository_id=?1 AND remote_issue_id=?2 AND remote_node_id=?3 AND remote_number=?4 AND remote_url=?5",params![key.repository.id,key.id,key.node_id,key.number,key.url],|r|r.get(0)).optional().map_err(map_sql_err)
    };
    let mut parent = None;
    let mut needs = vec![];
    if node.get("parent").is_none() {
        return Ok(None);
    }
    if let Some(edge) = serde_json::from_value::<Option<IssueEdge>>(node["parent"].clone())? {
        parent = map(edge)?;
        if parent.is_none() {
            return Ok(None);
        }
    }
    for e in serde_json::from_value::<Vec<IssueEdge>>(node["blockers"].clone())? {
        let Some(uid) = map(e)? else { return Ok(None) };
        needs.push(uid);
    }
    needs.sort();
    needs.dedup();
    let parsed = papertiger_core::parse_github_markdown(o.raw_body.as_deref().unwrap_or(""));
    let remote = WorkContract {
        uid: c.uid.clone(),
        kind: c.kind,
        schema: c.schema.clone(),
        title: o.raw_title.clone(),
        outcome: parsed.outcome,
        acceptance: parsed.acceptance,
        proof: parsed.proof,
        scope: parsed.scope,
        verification: parsed.verification,
        parent_uid: parent,
        needs_uids: needs,
    };
    if !parsed.structured_complete || remote.validate_public().is_err() {
        return Ok(None);
    }
    Ok(Some(remote))
}
pub(super) fn validate_graph(db: &Connection, c: &WorkContract) -> PtResult<()> {
    for hierarchy in [true, false] {
        let edges = |w: &WorkContract| {
            if hierarchy {
                w.parent_uid.iter().cloned().collect::<Vec<_>>()
            } else {
                w.needs_uids.clone()
            }
        };
        let mut stack = edges(c);
        let mut visited = BTreeSet::new();
        while let Some(uid) = stack.pop() {
            if uid == c.uid {
                return Err(PtError::conflict("public relation cycle"));
            }
            if !visited.insert(uid.clone()) {
                continue;
            }
            let raw=db.query_row("SELECT contract_json FROM work_items WHERE work_uid=?1 AND publication_state='curated'",[uid],|r|r.get::<_,String>(0)).optional().map_err(map_sql_err)?.ok_or_else(||PtError::conflict("unreviewed or unknown public endpoint"))?;
            stack.extend(edges(&serde_json::from_str(&raw)?));
        }
    }
    Ok(())
}
fn persist(
    db: &Connection,
    s: &SessionInfo,
    seq: i64,
    c: &WorkContract,
    now: &str,
) -> PtResult<()> {
    let t = load_task_core(db, seq)?;
    validate_graph(db, c)?;
    guard_bytes(db, &c.title)?;
    guard_bytes(db, &render_github_markdown(c)?)?;
    quarantine(db, t.task_id)?;
    save_contract(db, c, "github_review", now)?;
    super::proof::invalidate_obligations(db, c)?;
    crate::mutate::bump_revision(db, t.task_id)?;
    append_event(
        db,
        now,
        &s.actor,
        "task",
        Some(t.task_id),
        Some(&t.plan_slug),
        Some(seq),
        None,
        "public_reconciled",
        None,
        Some(&json!({"revision":c.revision_digest()})),
    )?;
    Ok(())
}
pub(super) fn confirm(
    db: &Connection,
    b: &WorkBinding,
    o: &WorkObservation,
    c: &WorkContract,
) -> PtResult<()> {
    db.execute("UPDATE work_bindings SET base_revision=?1,base_title=?2,base_body=?3,base_body_digest=?4,base_remote_digest=?5 WHERE binding_id=?6",params![c.revision_digest(),o.raw_title,o.raw_body,o.body_digest,o.remote_digest,b.binding_id]).map_err(map_sql_err)?;
    Ok(())
}
fn close(db: &Connection, id: &str, why: &str, now: &str) -> PtResult<()> {
    if db.execute("UPDATE work_conflicts SET status=CASE WHEN ?2='superseded' THEN 'superseded' ELSE 'resolved' END,resolution=?2,resolved_at=?3 WHERE conflict_id=?1 AND resolution IS NULL",params![id,why,now]).map_err(map_sql_err)?!=1{return Err(PtError::stale("conflict changed"));}
    Ok(())
}
impl Store {
    pub fn reconciliation_stamp(&self, b: &WorkBinding) -> PtResult<String> {
        stamp(&self.conn, b)
    }
    pub fn apply_reconciliation(
        &mut self,
        s: &SessionInfo,
        b: &WorkBinding,
        expected: &str,
        o: &WorkObservation,
        holds: &[String],
    ) -> PtResult<usize> {
        self.ensure_work_writable()?;
        let db = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        check_binding(&db, b)?;
        if stamp(&db, b)? != expected {
            return Err(PtError::stale("public draft moved during refresh"));
        }
        let (seq, c, state) = local(&db, b)?;
        let mut holds = holds.iter().map(String::as_str).collect::<Vec<_>>();
        let now = &o.observed_at;
        let remote = if holds.is_empty() && state == "curated" && b.base_revision.is_some() {
            project(&db, b, o, &c)?
        } else {
            None
        };
        if let Some(remote) = remote {
            let raw=db.query_row("SELECT contract_json FROM work_revisions WHERE work_uid=?1 AND revision_digest=?2",params![c.uid,b.base_revision],|r|r.get::<_,String>(0)).map_err(map_sql_err)?;
            let base = serde_json::from_str(&raw)?;
            let mut merged = reconcile_three_way(&base, &c, &remote, now).merged;
            let mut pending = false;
            for f in WorkField::ALL {
                let old=db.query_row("SELECT conflict_id,local_value,remote_value,chosen_json FROM work_conflicts WHERE binding_id=?1 AND field=?2 AND resolution IS NULL",params![b.binding_id,f.name()],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,Option<String>>(3)?))).optional().map_err(map_sql_err)?;
                let l = c.value(f);
                let r = remote.value(f);
                let bv = base.value(f);
                let lj = serde_json::to_string(&l)?;
                let rj = serde_json::to_string(&r)?;
                if let Some((id, prev_l, prev_r, chosen)) = &old {
                    if l == r {
                        close(&db, id, "confirmed", now)?;
                        continue;
                    }
                    merged.set_value(l.clone())?;
                    pending = true;
                    if *prev_r == rj && chosen.as_ref().unwrap_or(prev_l) == &lj {
                        continue;
                    }
                    close(&db, id, "superseded", now)?;
                } else if l == r || l == bv || r == bv {
                    continue;
                }
                pending = true;
                let fingerprint = sha256_hex(&serde_json::to_vec(&(&bv, &l, &r))?);
                db.execute("INSERT INTO work_conflicts(conflict_id,binding_id,work_uid,field,base_value,local_value,remote_value,invalidates_proofs,detected_at,generation,status,fingerprint,base_revision,local_revision,remote_digest) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'open',?11,?12,?13,?14)",params![new_uuid_v7(),b.binding_id,c.uid,f.name(),serde_json::to_string(&bv)?,lj,rj,f!=WorkField::Title,now,b.generation,fingerprint,b.base_revision,c.revision_digest(),o.remote_digest]).map_err(map_sql_err)?;
                append_event(
                    &db,
                    now,
                    &s.actor,
                    "task",
                    Some(load_task_core(&db, seq)?.task_id),
                    None,
                    Some(seq),
                    None,
                    "public_disagreement",
                    None,
                    Some(&json!({"field":f.name(),"fingerprint":fingerprint})),
                )?;
            }
            if merged != c {
                persist(&db, s, seq, &merged, now)?;
            }
            if !pending && merged == remote {
                confirm(&db, b, o, &remote)?;
            }
            db.execute("UPDATE work_conflicts SET local_revision=?1,remote_digest=?2 WHERE binding_id=?3 AND resolution IS NULL AND local_revision IS NOT NULL",params![merged.revision_digest(),o.remote_digest,b.binding_id]).map_err(map_sql_err)?;
        } else if holds.is_empty() {
            holds.push("projection_unknown");
        }
        if !holds
            .iter()
            .any(|f| matches!(*f, "incomplete_graph" | "projection_unknown"))
        {
            for f in [
                "dependencies",
                "hierarchy",
                "incomplete_graph",
                "raw_drift",
                "projection_unknown",
            ] {
                if !holds.contains(&f) {
                    db.execute("UPDATE work_conflicts SET status='resolved',resolution='fresh_observation',resolved_at=?1 WHERE binding_id=?2 AND field=?3 AND resolution IS NULL",params![now,b.binding_id,f]).map_err(map_sql_err)?;
                }
            }
        }
        let current = single_binding(&db, "binding_id=?1", [b.binding_id])?
            .ok_or_else(|| PtError::conflict("binding missing"))?;
        observe_in(&db, &current, o, &holds)?;
        let count = db
            .query_row(
                "SELECT count(*) FROM work_conflicts WHERE binding_id=?1 AND resolution IS NULL",
                [b.binding_id],
                |r| r.get::<_, i64>(0),
            )
            .map_err(map_sql_err)?;
        db.commit().map_err(map_sql_err)?;
        Ok(count as usize)
    }
    pub fn resolve_work_conflict(
        &mut self,
        s: &SessionInfo,
        b: &WorkBinding,
        o: &WorkObservation,
        req: &ResolveRequest,
    ) -> PtResult<WorkConflict> {
        self.ensure_work_writable()?;
        let db = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        check_binding(&db, b)?;
        let stale = || PtError::stale("conflict moved; pull and inspect conflicts again");
        let item = conflicts(&db, false)?
            .into_iter()
            .find(|x| {
                x.conflict_id == req.id
                    && x.binding_id == Some(b.binding_id)
                    && x.token.as_ref() == Some(&req.token)
                    && x.status == "open"
            })
            .ok_or_else(stale)?;
        let ConflictKind::Field(triple) = item.kind else {
            return Err(stale());
        };
        let (seq, mut c, state) = local(&db, b)?;
        if state!="curated" || o.binding_id!=b.binding_id || !db.query_row("SELECT EXISTS(SELECT 1 FROM work_conflicts c JOIN work_observations o USING(binding_id) JOIN work_bindings b USING(binding_id) WHERE c.conflict_id=?1 AND o.last_error IS NULL AND o.remote_digest=c.remote_digest AND c.remote_digest=?2 AND b.base_revision=c.base_revision AND c.local_revision=?3 AND NOT EXISTS(SELECT 1 FROM sync_outbox WHERE work_uid=c.work_uid AND state='sending') AND NOT EXISTS(SELECT 1 FROM work_conflicts x WHERE x.binding_id=c.binding_id AND x.resolution IS NULL AND x.local_revision IS NULL))",params![req.id,o.remote_digest,c.revision_digest()],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(stale());}
        let remote = project(&db, b, o, &c)?.ok_or_else(stale)?;
        if remote.value(triple.field) != triple.remote || c.value(triple.field) != triple.local {
            return Err(stale());
        }
        let (choice, value) = match &req.choice {
            Resolution::KeepLocal => ("keep_local", triple.local),
            Resolution::TakeRemote => ("take_remote", triple.remote),
            Resolution::Merged(v) => ("merged", v.clone()),
        };
        if value.field() != triple.field {
            return Err(PtError::invalid("merged value has wrong field type"));
        }
        let now = now_rfc3339();
        c.set_value(value)?;
        persist(&db, s, seq, &c, &now)?;
        let value = c.value(triple.field);
        db.execute("UPDATE work_conflicts SET status='awaiting_remote',choice=?1,chosen_json=?2 WHERE conflict_id=?3",params![choice,serde_json::to_string(&value)?,req.id]).map_err(map_sql_err)?;
        if value == remote.value(triple.field) {
            close(&db, &req.id, choice, &now)?;
        }
        db.execute("UPDATE work_conflicts SET local_revision=?1 WHERE binding_id=?2 AND resolution IS NULL AND local_revision IS NOT NULL",params![c.revision_digest(),b.binding_id]).map_err(map_sql_err)?;
        if c == remote {
            confirm(&db, b, o, &c)?;
        }
        refresh_work(&db, &c.uid)?;
        let result = conflicts(&db, true)?
            .into_iter()
            .find(|x| x.conflict_id == req.id)
            .ok_or_else(stale)?;
        db.commit().map_err(map_sql_err)?;
        Ok(result)
    }
}
fn stamp(db: &Connection, b: &WorkBinding) -> PtResult<String> {
    db.query_row("SELECT json_array(w.revision_digest,w.public_generation,b.generation,b.base_revision,o.remote_digest) FROM work_items w JOIN work_bindings b USING(work_uid) LEFT JOIN work_observations o USING(binding_id) WHERE binding_id=?1",[b.binding_id],|r|r.get(0)).map_err(map_sql_err)
}
