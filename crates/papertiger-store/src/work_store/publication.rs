//! The public projection and its authorization live entirely inside the authority transaction.
use super::*;
use papertiger_core::{
    AcceptanceCriterion, Destination, IssueFormat, PlannedOp, PublicDraft, PublicEdit, RepoSlug,
    ShareReport, VerificationSpec, render_github_markdown, render_redtape_rv1_markdown,
    require_leak_free,
};
use std::collections::{BTreeMap, VecDeque};

pub(crate) fn quarantine(db: &Connection, task: i64) -> PtResult<()> {
    // The durable attempt is the point of no return. A concurrent edit cannot recall it.
    if db.query_row("WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT task_id FROM tasks JOIN tree ON parent_id=tree.id), touched AS (SELECT binding_id FROM work_bindings JOIN task_work_bindings USING(work_uid) WHERE task_id IN tree) SELECT EXISTS(SELECT 1 FROM sync_outbox WHERE state='sending' AND (binding_id IN touched OR target_binding_id IN touched))",[task],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(PtError::busy("publication already in flight; request cannot be recalled, retry edit after readback"));}
    db.execute("WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT task_id FROM tasks JOIN tree ON parent_id=tree.id)
    UPDATE work_items SET public_generation=public_generation+1 WHERE work_uid IN (SELECT work_uid FROM task_work_bindings WHERE task_id IN tree)",[task]).map_err(map_sql_err)?;
    db.execute("WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT task_id FROM tasks JOIN tree ON parent_id=tree.id),
    touched AS (SELECT binding_id FROM work_bindings JOIN task_work_bindings USING(work_uid) WHERE task_id IN tree)
    UPDATE sync_outbox SET state='quarantined',last_error='policy or draft changed; review again',updated_at=?2 WHERE state IN ('pending','blocked','deferred') AND plan_digest IN (SELECT plan_digest FROM sync_outbox WHERE binding_id IN touched OR target_binding_id IN touched)",params![task,now_rfc3339()]).map_err(map_sql_err)?;
    Ok(())
}
fn excluded(db: &Connection, id: i64) -> PtResult<bool> {
    db.query_row("SELECT kind='probe' OR EXISTS(SELECT 1 FROM task_tags WHERE task_id=?1 AND lower(trim(tag)) IN ('private','local-only','internal')) FROM tasks WHERE task_id=?1",[id],|r|r.get(0)).map_err(map_sql_err)
}
fn policy(db: &Connection, id: i64) -> PtResult<()> {
    let mut next = Some(id);
    let mut seen = BTreeSet::new();
    while let Some(t) = next {
        if !seen.insert(t) || excluded(db, t)? {
            return Err(PtError::conflict("publication excluded by local policy"));
        }
        next = db
            .query_row("SELECT parent_id FROM tasks WHERE task_id=?1", [t], |r| {
                r.get(0)
            })
            .map_err(map_sql_err)?;
    }
    Ok(())
}
pub(super) fn guard_bytes(db: &Connection, text: &str) -> PtResult<()> {
    require_leak_free("public bytes", text)?;
    let decoded = papertiger_core::privacy::decoded(text);
    if db.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE length(session_key)>0 AND (instr(?1,session_key)>0 OR instr(?2,session_key)>0))",params![text,decoded],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(PtError::leak("public bytes contain a known session identifier"));}
    Ok(())
}
pub(super) fn load(db: &Connection, seq: i64) -> PtResult<Option<PublicDraft>> {
    let row=db.query_row("SELECT publication_state,public_generation,revision_digest,contract_json FROM tasks JOIN task_work_bindings USING(task_id) JOIN work_items USING(work_uid) WHERE seq=?1",[seq],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get::<_,String>(3)?))).optional().map_err(map_sql_err)?;
    let Some((state, generation, revision, json)) = row else {
        return Ok(None);
    };
    let contract: WorkContract = serde_json::from_str(&json)?;
    Ok(Some(PublicDraft {
        state,
        generation,
        revision,
        contract,
        title: String::new(),
        body: String::new(),
    }))
}
fn display(db: &Connection, mut d: PublicDraft) -> PtResult<PublicDraft> {
    if d.state == "curated" {
        d.body = render_github_markdown(&d.contract)?;
        d.title = d.contract.title.clone();
        guard_bytes(db, &d.title)?;
        guard_bytes(db, &d.body)?;
    }
    Ok(d)
}
pub(super) fn require_publishable(db: &Connection, seq: i64, dest: &str) -> PtResult<PublicDraft> {
    eligible(db, seq, dest, None)
}
fn eligible(db: &Connection, seq: i64, dest: &str, native: Option<i64>) -> PtResult<PublicDraft> {
    RepoSlug::parse(dest)?;
    guard_bytes(db, dest)?;
    let t = load_task_core(db, seq)?;
    policy(db, t.task_id)?;
    let d = load(db, seq)?
        .ok_or_else(|| PtError::conflict("author public fields for every included task first"))?;
    if d.state!="curated" || d.contract.kind!=t.kind || d.contract.revision_digest()!=d.revision || db.query_row("SELECT EXISTS(SELECT 1 FROM work_conflicts WHERE work_uid=?1 AND status='open' AND (binding_id IS NOT ?2 OR field NOT IN ('unconfirmed_base','raw_drift'))) OR EXISTS(SELECT 1 FROM work_legacy WHERE work_uid=?1 AND reviewed_at IS NULL) OR EXISTS(SELECT 1 FROM work_bindings b LEFT JOIN work_observations o USING(binding_id) WHERE work_uid=?1 AND (identity_state IN ('legacy','ambiguous') OR (identity_state='confirmed' AND ((base_revision IS NULL AND b.binding_id IS NOT ?2) OR last_error IS NOT NULL OR o.binding_id IS NULL)))) OR EXISTS(SELECT 1 FROM sync_outbox WHERE work_uid=?1 AND state IN ('sending','received','uncertain'))",params![d.contract.uid,native],|r|r.get::<_,bool>(0)).map_err(map_sql_err)? {return Err(PtError::conflict("public review or binding repair required"));}
    if db.query_row("SELECT EXISTS(SELECT 1 FROM work_revisions WHERE work_uid=?1 AND revision_digest=?2 AND source='github_review') AND NOT EXISTS(SELECT 1 FROM work_bindings WHERE work_uid=?1 AND repository=?3 AND body_mode='owned_plain')",params![d.contract.uid,d.revision,dest],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(PtError::conflict("review remote changes locally before sharing to another repository"));}
    display(db, d)
}
pub(super) fn save_contract(
    db: &Connection,
    c: &WorkContract,
    source: &str,
    now: &str,
) -> PtResult<()> {
    let json = serde_json::to_string(c)?;
    let rev = c.revision_digest();
    db.execute("INSERT INTO work_items(work_uid,title,contract_json,definition_digest,acceptance_digest,revision_digest,publication_state,public_generation,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,'curated',1,?7,?7) ON CONFLICT(work_uid) DO UPDATE SET title=?2,contract_json=?3,definition_digest=?4,acceptance_digest=?5,revision_digest=?6,publication_state='curated',updated_at=?7",params![c.uid,c.title,json,c.definition_digest(),c.acceptance_digest(),rev,now]).map_err(map_sql_err)?;
    db.execute("INSERT INTO work_revisions(work_uid,revision_digest,contract_json,source,observed_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(work_uid,revision_digest) DO NOTHING",params![c.uid,rev,json,source,now]).map_err(map_sql_err)?;
    Ok(())
}
impl Store {
    pub fn public_draft(&self, seq: i64) -> PtResult<PublicDraft> {
        let db = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        let d = load(&db, seq)?
            .ok_or_else(|| PtError::not_found("no public draft; provide title and outcome"))?;
        policy(&db, load_task_core(&db, seq)?.task_id)?;
        display(&db, d)
    }
    pub fn public_draft_for(&self, seq: i64, repo: &str) -> PtResult<PublicDraft> {
        let db = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        require_publishable(&db, seq, repo)
    }
    pub fn edit_public(
        &mut self,
        s: &SessionInfo,
        seq: i64,
        edit: &PublicEdit,
    ) -> PtResult<PublicDraft> {
        self.ensure_work_writable()?;
        let db = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let now = now_rfc3339();
        upsert_session(&db, s, &now)?;
        let t = load_task_core(&db, seq)?;
        let old = load(&db, seq)?;
        if let Some(rev) = &edit.rev
            && old.as_ref().map(|d| &d.revision) != Some(rev)
        {
            return Err(PtError::stale("public revision changed"));
        }
        let empty = PublicEdit {
            rev: edit.rev.clone(),
            revoke: edit.revoke,
            ..Default::default()
        };
        if edit.revoke != (*edit == empty) {
            return Err(PtError::invalid("supply fields or revoke, not both"));
        }
        quarantine(&db, t.task_id)?;
        if edit.revoke {
            let d = old.ok_or_else(|| PtError::invalid("no draft to revoke"))?;
            db.execute(
                "UPDATE work_items SET publication_state='revoked' WHERE work_uid=?1",
                [&d.contract.uid],
            )
            .map_err(map_sql_err)?;
        } else {
            policy(&db, t.task_id)?;
            let uid = old
                .as_ref()
                .map(|d| d.contract.uid.clone())
                .unwrap_or_else(new_uuid_v7);
            let mut c = old
                .filter(|d| d.state == "curated")
                .map(|d| d.contract)
                .unwrap_or_else(|| WorkContract {
                    uid,
                    schema: WORK_CONTRACT_SCHEMA.into(),
                    kind: t.kind,
                    title: String::new(),
                    outcome: String::new(),
                    acceptance: vec![],
                    scope: vec![],
                    verification: vec![],
                    proof: vec![],
                    parent_uid: None,
                    needs_uids: vec![],
                });
            c.kind = t.kind;
            if let Some(v) = &edit.title {
                c.title = v.clone();
            }
            if let Some(v) = &edit.outcome {
                c.outcome = v.clone();
            }
            if let Some(v) = &edit.scope {
                c.scope = v.clone();
            }
            if let Some(v) = &edit.proof {
                c.proof = v.clone();
            }
            if let Some(v) = &edit.acceptance {
                c.acceptance = v
                    .iter()
                    .map(|text| AcceptanceCriterion {
                        text: text.clone(),
                        checked: false,
                    })
                    .collect();
            }
            if let Some(v) = &edit.verification {
                c.verification = v
                    .iter()
                    .map(|check| VerificationSpec {
                        check: check.clone(),
                    })
                    .collect();
            }
            let endpoint = |n: i64| -> PtResult<String> {
                policy(&db, load_task_core(&db, n)?.task_id)?;
                Ok(load(&db, n)?
                    .filter(|d| d.state == "curated")
                    .ok_or_else(|| PtError::conflict("curated endpoint required"))?
                    .contract
                    .uid)
            };
            if edit.clear_parent && edit.parent.is_some() {
                return Err(PtError::invalid("cannot set and clear parent"));
            }
            if edit.clear_parent {
                c.parent_uid = None;
            }
            if let Some(n) = edit.parent {
                c.parent_uid = Some(endpoint(n)?);
            }
            if let Some(needs) = &edit.needs {
                c.needs_uids = needs
                    .iter()
                    .copied()
                    .map(endpoint)
                    .collect::<PtResult<_>>()?;
                c.needs_uids.sort();
                c.needs_uids.dedup();
            }
            super::reconcile::validate_graph(&db, &c)?;
            guard_bytes(&db, &c.title)?;
            guard_bytes(&db, &render_github_markdown(&c)?)?;
            save_contract(&db, &c, "local", &now)?;
            db.execute("INSERT INTO task_work_bindings(task_id,work_uid,bound_at) VALUES(?1,?2,?3) ON CONFLICT(task_id) DO NOTHING",params![t.task_id,c.uid,now]).map_err(map_sql_err)?;
            super::proof::invalidate_obligations(&db, &c)?;
        }
        let draft = display(
            &db,
            load(&db, seq)?.ok_or_else(|| PtError::invalid_state("draft missing"))?,
        )?;
        append_event(
            &db,
            &now,
            &s.actor,
            "task",
            Some(t.task_id),
            Some(&t.plan_slug),
            Some(seq),
            None,
            "public_edit",
            None,
            Some(&serde_json::json!({"state":draft.state,"revision":draft.revision})),
        )?;
        crate::mutate::bump_revision(&db, t.task_id)?;
        refresh_work(&db, &draft.contract.uid)?;
        db.commit().map_err(map_sql_err)?;
        Ok(draft)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Slot {
    pub seq: i64,
    pub uid: String,
    pub generation: i64,
    pub revision: String,
    pub binding: Option<WorkBinding>,
    pub structural: i64,
    pub parent: Option<String>,
    pub needs: Vec<String>,
}
fn is_plain_format(f: &IssueFormat) -> bool {
    *f == IssueFormat::Plain
}

#[derive(Serialize, Deserialize, Debug)]
pub(super) struct Plan {
    pub version: u8,
    pub dest: Destination,
    #[serde(default, skip_serializing_if = "is_plain_format")]
    pub format: IssueFormat,
    pub slots: Vec<Slot>,
    pub actions: Vec<PlannedOp>,
    pub excluded: usize,
}
impl Plan {
    fn report(self, digest: String, queued: bool) -> ShareReport {
        ShareReport {
            destination: self.dest,
            actions: self.actions,
            excluded: self.excluded,
            digest,
            queued,
        }
    }
}
fn list(db: &Connection, sql: &str, id: i64) -> PtResult<Vec<i64>> {
    db.prepare_cached(sql)
        .map_err(map_sql_err)?
        .query_map([id], |r| r.get(0))
        .map_err(map_sql_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(map_sql_err)
}
pub(super) fn compile_plan_with_format(
    db: &Connection,
    root: i64,
    dest: &Destination,
    format: IssueFormat,
) -> PtResult<Plan> {
    let repo = &dest.repo.full_name;
    if dest.repo.id<=0 || !matches!(dest.visibility.as_str(),"public"|"internal"|"private") || db.query_row("SELECT EXISTS(SELECT 1 FROM work_bindings WHERE (repository=?1 AND repository_id!=?2) OR (repository_id=?2 AND repository!=?1)) OR EXISTS(SELECT 1 FROM meta WHERE key='sync_restore_required')",params![repo,dest.repo.id],|r|r.get::<_,bool>(0)).map_err(map_sql_err)? {return Err(PtError::conflict("review destination identity or recover restored authority first"));}
    let mut p = Plan {
        version: 1,
        dest: dest.clone(),
        format,
        slots: vec![],
        actions: vec![],
        excluded: 0,
    };
    let mut queue = VecDeque::from([root]);
    let mut ids = BTreeMap::new();
    let mut tasks = vec![];
    while let Some(seq) = queue.pop_front() {
        let task = load_task_core(db, seq)?;
        if seq != root && excluded(db, task.task_id)? {
            p.excluded += 1;
            continue;
        }
        let draft = require_publishable(db, seq, repo)?;
        let uid = draft.contract.uid.clone();
        let slot = p.slots.len() + 1;
        if ids.insert(task.task_id, slot).is_some() {
            return Err(PtError::conflict("hierarchy cycle"));
        }
        queue.extend(list(
            db,
            "SELECT seq FROM tasks WHERE parent_id=?1 ORDER BY seq",
            task.task_id,
        )?);
        let binding = single_binding(db, "work_uid=?1 AND repository=?2", [&uid, repo])?
            .filter(|b| b.identity_state != papertiger_core::IdentityState::Pending);
        let (rendered_body, create_labels) = match format {
            IssueFormat::Plain => (draft.body, Vec::new()),
            IssueFormat::Redtape => {
                let rv1 = render_redtape_rv1_markdown(&draft.contract)?;
                guard_bytes(db, &rv1)?;
                (rv1, vec!["task".to_string()])
            }
        };
        let action = if let Some(b) = &binding {
            let url = b
                .remote_url
                .clone()
                .ok_or_else(|| PtError::conflict("unverified endpoint"))?;
            guard_bytes(db, &url)?;
            let manual_change=db.query_row("SELECT raw_title IS NOT ?1 OR raw_body IS NOT ?2 FROM work_observations WHERE binding_id=?3",params![draft.title,rendered_body,b.binding_id],|r|r.get(0)).map_err(map_sql_err)?;
            PlannedOp::Existing {
                slot,
                url,
                manual_change,
                title: draft.title,
                body: rendered_body,
            }
        } else {
            PlannedOp::CreateIssue {
                slot,
                title: draft.title,
                body: rendered_body,
                labels: create_labels,
            }
        };
        let structural = db
            .query_row(
                "SELECT coalesce(max(event_id),0) FROM canonical_events WHERE entity_seq=?1 AND kind IN ('add','dep_add','dep_remove','tag_add','tag_remove','public_edit','public_reconciled')",
                [task.seq],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        p.actions.push(action);
        p.slots.push(Slot {
            seq,
            uid,
            generation: draft.generation,
            revision: draft.revision,
            binding,
            structural,
            parent: draft.contract.parent_uid,
            needs: draft.contract.needs_uids,
        });
        tasks.push(task);
    }
    let by_uid = p
        .slots
        .iter()
        .enumerate()
        .map(|(i, s)| (s.uid.clone(), i + 1))
        .collect::<BTreeMap<_, _>>();
    let missing =
        || PtError::conflict("required endpoint outside approved subtree; select a common root");
    for t in tasks {
        let issue = ids[&t.task_id];
        let mut c = load(db, t.seq)?.ok_or_else(missing)?.contract;
        let initial = p.slots[issue - 1].binding.is_none();
        if initial
            && c.parent_uid.is_none()
            && let Some(n) = t.parent_id.and_then(|id| ids.get(&id))
        {
            c.parent_uid = Some(p.slots[n - 1].uid.clone());
        }
        if let Some(uid) = &c.parent_uid {
            let parent = *by_uid.get(uid).ok_or_else(missing)?;
            p.actions.push(PlannedOp::LinkSubIssue {
                parent,
                child: issue,
            });
        }
        for id in list(
            db,
            "SELECT depends_on FROM deps WHERE task_id=?1 ORDER BY depends_on",
            t.task_id,
        )? {
            let blocker = *ids.get(&id).ok_or_else(missing)?;
            let uid = &p.slots[blocker - 1].uid;
            if !c.needs_uids.contains(uid) {
                if initial {
                    c.needs_uids.push(uid.clone());
                } else {
                    return Err(PtError::conflict(
                        "review public needs against local dependencies",
                    ));
                }
            }
        }
        c.needs_uids.sort();
        for uid in &c.needs_uids {
            let blocker = *by_uid.get(uid).ok_or_else(missing)?;
            p.actions.push(PlannedOp::AddBlockedBy { issue, blocker });
        }
        super::reconcile::validate_graph(db, &c)?;
        let slot = &mut p.slots[issue - 1];
        slot.revision = c.revision_digest();
        slot.needs = c.needs_uids;
        slot.parent = c.parent_uid;
    }
    Ok(p)
}
impl Store {
    pub fn preview_publication(&self, root: i64, dest: &Destination) -> PtResult<ShareReport> {
        self.preview_publication_with_format(root, dest, IssueFormat::Plain)
    }
    pub fn preview_publication_with_format(
        &self,
        root: i64,
        dest: &Destination,
        format: IssueFormat,
    ) -> PtResult<ShareReport> {
        let db = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        let p = compile_plan_with_format(&db, root, dest, format)?;
        let hash = sha256_hex(&serde_json::to_vec(&p)?);
        Ok(p.report(hash, false))
    }
    pub fn enqueue_publication(
        &mut self,
        s: &SessionInfo,
        root: i64,
        dest: &Destination,
        expected: &str,
    ) -> PtResult<ShareReport> {
        self.enqueue_publication_with_format(s, root, dest, expected, IssueFormat::Plain)
    }
    pub fn enqueue_publication_with_format(
        &mut self,
        s: &SessionInfo,
        root: i64,
        dest: &Destination,
        expected: &str,
        format: IssueFormat,
    ) -> PtResult<ShareReport> {
        self.ensure_work_writable()?;
        let db = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let now = now_rfc3339();
        upsert_session(&db, s, &now)?;
        let p = compile_plan_with_format(&db, root, dest, format)?;
        let json = serde_json::to_string(&p)?;
        let hash = sha256_hex(json.as_bytes());
        if expected != hash {
            return Err(PtError::stale("publication plan changed; preview again"));
        }
        if db.query_row("SELECT EXISTS(SELECT 1 FROM sync_outbox WHERE plan_digest=?1 AND state NOT IN ('superseded','quarantined'))",[&hash],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Ok(p.report(hash,true));}
        let mut ids = vec![0];
        for slot in &p.slots {
            let mut c = load(&db, slot.seq)?
                .ok_or_else(|| PtError::conflict("missing public draft"))?
                .contract;
            if c.revision_digest() != slot.revision {
                c.parent_uid = slot.parent.clone();
                c.needs_uids = slot.needs.clone();
                super::reconcile::validate_graph(&db, &c)?;
                save_contract(&db, &c, "reviewed_edges", &now)?;
                super::proof::invalidate_obligations(&db, &c)?;
                crate::mutate::bump_revision(&db, load_task_core(&db, slot.seq)?.task_id)?;
                refresh_work(&db, &c.uid)?;
            }

            db.execute("INSERT INTO work_bindings(work_uid,backend,repository,repository_id,identity_state,updated_at) VALUES(?1,'github',?2,?3,'pending',?4) ON CONFLICT(work_uid,backend,repository) WHERE identity_state!='ambiguous' DO NOTHING",params![slot.uid,dest.repo.full_name,dest.repo.id,now]).map_err(map_sql_err)?;
            let id=db.query_row("SELECT binding_id FROM work_bindings WHERE work_uid=?1 AND repository=?2 AND repository_id=?3",params![slot.uid,dest.repo.full_name,dest.repo.id],|r|r.get::<_,i64>(0)).map_err(map_sql_err)?;
            ids.push(id);
            db.execute("UPDATE sync_outbox SET state='superseded',updated_at=?2 WHERE state IN ('pending','blocked','deferred') AND plan_digest IN (SELECT plan_digest FROM sync_outbox WHERE binding_id=?1 OR target_binding_id=?1)",params![id,now]).map_err(map_sql_err)?;
        }
        for (i, act) in p.actions.iter().enumerate() {
            let (kind, n, target) = match *act {
                PlannedOp::Existing { .. } => continue,
                PlannedOp::CreateIssue { slot, .. } => ("create_issue", slot, None),
                PlannedOp::LinkSubIssue { parent, child } => {
                    ("link_sub_issue", parent, Some(ids[child]))
                }
                PlannedOp::AddBlockedBy { issue, blocker } => {
                    ("add_blocked_by", issue, Some(ids[blocker]))
                }
            };
            let slot = &p.slots[n - 1];
            let payload = serde_json::to_string(act)?;
            db.execute("INSERT INTO sync_outbox(operation_id,work_uid,binding_id,target_binding_id,op_kind,expected_revision,payload_json,payload_digest,plan_digest,plan_json,approval_generation,ordinal,state,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'pending',?13,?13)",params![new_uuid_v7(),slot.uid,ids[n],target,kind,slot.revision,payload,sha256_hex(payload.as_bytes()),hash,json,slot.generation,i as i64,now]).map_err(map_sql_err)?;
        }
        let t = load_task_core(&db, root)?;
        append_event(
            &db,
            &now,
            &s.actor,
            "task",
            Some(t.task_id),
            Some(&t.plan_slug),
            Some(root),
            None,
            "publication_approved",
            None,
            Some(&serde_json::json!({"digest":hash})),
        )?;
        db.commit().map_err(map_sql_err)?;
        Ok(p.report(hash, true))
    }
}

use papertiger_core::{BriefInputs, PublicPrerequisite, TaskStatus, WorkerPolicy};
fn brief_gap() -> PtError {
    PtError::conflict(
        "refresh and review the selected issue and all public prerequisites before delegation",
    )
}
fn observed_digest(db: &Connection, b: &WorkBinding) -> PtResult<String> {
    db.query_row("SELECT remote_digest FROM work_observations WHERE binding_id=?1 AND last_error IS NULL AND remote_digest IS NOT NULL",[b.binding_id],|r|r.get(0)).optional().map_err(map_sql_err)?.ok_or_else(brief_gap)
}
impl Store {
    /// A fresh read snapshot, not an outbound authorization. A native issue may be observed
    /// without owning its body, but the adapter must verify the reviewed raw hash and check.
    pub fn binding_policy(&self, seq: i64, repo: &str) -> PtResult<WorkerPolicy> {
        let dialect: Option<String> = self
            .conn
            .query_row(
                "SELECT o.dialect FROM tasks t
                 JOIN task_work_bindings tw ON tw.task_id = t.task_id
                 JOIN work_bindings b ON b.work_uid = tw.work_uid
                 JOIN work_observations o ON o.binding_id = b.binding_id
                 WHERE t.seq = ?1 AND lower(b.repository) = lower(?2) AND b.identity_state = 'confirmed'
                 LIMIT 1",
                params![seq, repo],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        Ok(match dialect.as_deref() {
            Some("redtape_hand" | "redtape_form") => WorkerPolicy::Redtape,
            _ => WorkerPolicy::Plain,
        })
    }
    pub fn brief_inputs(
        &self,
        seq: i64,
        repo: &str,
        policy: WorkerPolicy,
    ) -> PtResult<BriefInputs> {
        let db = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        let task = load_task_core(&db, seq)?;
        if !task.status.is_open() {
            return Err(brief_gap());
        }
        let all = bindings(
            &db,
            "work_uid=(SELECT work_uid FROM task_work_bindings WHERE task_id=?1)",
            [task.task_id],
        )?;
        let binding = all
            .iter()
            .find(|b| {
                b.repository.eq_ignore_ascii_case(repo)
                    && b.identity_state == papertiger_core::IdentityState::Confirmed
            })
            .cloned();
        if (!all.is_empty() || policy == WorkerPolicy::Redtape) && binding.is_none() {
            return Err(brief_gap());
        }
        let is_redtape_dialect = binding
            .as_ref()
            .and_then(|b| {
                db.query_row(
                    "SELECT dialect FROM work_observations WHERE binding_id=?1",
                    [b.binding_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
            })
            .is_some_and(|d| matches!(d.as_str(), "redtape_hand" | "redtape_form"));
        let native = if policy == WorkerPolicy::Redtape || is_redtape_dialect {
            binding.as_ref().map(|b| b.binding_id)
        } else {
            None
        };
        let draft = eligible(&db, seq, repo, native)?;
        if db.query_row("SELECT EXISTS(SELECT 1 FROM work_conflicts WHERE work_uid=?1 AND resolution IS NULL AND (binding_id IS NOT ?2 OR field NOT IN ('unconfirmed_base','raw_drift'))) OR EXISTS(SELECT 1 FROM gates WHERE task_id=?3 AND kind='external' AND status='open') OR EXISTS(SELECT 1 FROM tasks WHERE parent_id=?3 AND status!='done') OR EXISTS(SELECT 1 FROM work_bindings b LEFT JOIN work_observations o USING(binding_id) WHERE work_uid=?1 AND (identity_state!='confirmed' OR (b.binding_id IS NOT ?2 AND (b.base_revision IS NOT ?4 OR o.remote_digest IS NOT b.base_remote_digest)) OR (repository!=?5 AND o.blocking_count>0)))",params![draft.contract.uid,native,task.task_id,draft.revision,repo],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(brief_gap());}
        let remote_digest = binding
            .as_ref()
            .map(|b| observed_digest(&db, b))
            .transpose()?;
        let mut deps=list(&db,"SELECT seq FROM tasks JOIN deps ON tasks.task_id=deps.depends_on WHERE deps.task_id=?1",task.task_id)?.into_iter().collect::<BTreeSet<_>>();
        for uid in &draft.contract.needs_uids {
            deps.insert(db.query_row("SELECT seq FROM tasks JOIN task_work_bindings USING(task_id) WHERE work_uid=?1",[uid],|r|r.get(0)).optional().map_err(map_sql_err)?.ok_or_else(brief_gap)?);
        }
        let mut prerequisites = vec![];
        let mut prerequisite_bindings = vec![];
        for dep in deps {
            let t = load_task_core(&db, dep)?;
            if t.status != TaskStatus::Done {
                return Err(brief_gap());
            }
            super::proof::require_current(&db, t.task_id)?;
            let b = single_binding(
                &db,
                "work_uid=(SELECT work_uid FROM task_work_bindings WHERE task_id=?1)",
                [t.task_id],
            )?
            .ok_or_else(brief_gap)?;
            let d = require_publishable(&db, dep, &b.repository)?;
            let subject:String=db.query_row("SELECT r.subject_commit FROM work_items w JOIN gates g ON w.proof_gate_id=g.gate_id JOIN evidence_receipts r ON r.receipt_id=g.resolution_receipt_id JOIN work_bindings b USING(work_uid) JOIN work_observations o USING(binding_id) WHERE b.binding_id=?1 AND w.revision_digest=b.base_revision AND b.base_remote_digest=o.remote_digest AND w.hold_count=0 AND r.outcome='pass' AND r.work_proof_epoch=w.proof_epoch AND r.work_proof_digest=w.proof_digest",[b.binding_id],|r|r.get(0)).optional().map_err(map_sql_err)?.ok_or_else(brief_gap)?;
            papertiger_core::validate_oid(&subject)?;
            let evidence = format!("https://github.com/{}/commit/{subject}", b.repository);
            if !d.contract.proof.contains(&evidence) {
                return Err(brief_gap());
            }
            prerequisites.push(PublicPrerequisite {
                title: d.title,
                outcome: d.contract.outcome,
                evidence,
            });
            let digest = observed_digest(&db, &b)?;
            prerequisite_bindings.push((b, digest));
        }
        Ok(BriefInputs {
            contract: draft.contract,
            generation: draft.generation,
            binding,
            remote_digest,
            prerequisites,
            prerequisite_bindings,
        })
    }
    pub fn check_public_bytes(&self, s: &SessionInfo, text: &str) -> PtResult<()> {
        if !s.session_key.is_empty()
            && papertiger_core::privacy::decoded(text).contains(&s.session_key)
        {
            return Err(PtError::leak("current session identifier in output"));
        }
        guard_bytes(&self.conn, text)
    }
}
