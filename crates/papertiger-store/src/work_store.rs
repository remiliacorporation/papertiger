//! Persistent multiplayer work contracts, bindings, base revisions, remote observations,
//! conflicts and inert legacy outbox.

use std::collections::{BTreeSet, VecDeque};

use papertiger_core::{
    AcceptanceCriterion, PtError, PtResult, SessionInfo, VerificationSpec, WorkBinding,
    WorkConflict, WorkContract, WorkObservation, new_uuid_v7, now_rfc3339,
    work::WORK_CONTRACT_SCHEMA,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::mutate::{append_event, load_task_core, upsert_session};
use crate::{Store, map_sql_err, write_guard};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkItemRecord {
    pub work_uid: String,
    pub task_id: i64,
    pub task_seq: i64,
    pub authority_kind: String,
    pub contract: WorkContract,
    pub definition_digest: String,
    pub acceptance_digest: String,
    pub revision_digest: String,
}

/// A verified issue, not an upsert key. Only the store allocates binding IDs.
pub struct ConfirmedIssue<'a> {
    pub repository: &'a str,
    pub repository_id: i64,
    pub issue_id: i64,
    pub number: i64,
    pub node_id: &'a str,
    pub url: &'a str,
}

impl Store {
    fn ensure_work_writable(&mut self) -> PtResult<()> {
        if self.read_only {
            return Err(PtError::invalid_state("cannot mutate a read-only handle"));
        }
        write_guard::admit_connection(&self.conn)
    }

    /// Collect a task and all descendants in breadth-first order, skipping tasks tagged
    /// `private` or `local-only` unless they are the explicitly requested root.
    pub fn collect_shareable_subtree(&self, root_seq: i64) -> PtResult<Vec<(i64, bool)>> {
        let root_id: i64 = self
            .conn
            .prepare_cached("SELECT task_id FROM tasks WHERE seq=?1")
            .map_err(map_sql_err)?
            .query_row([root_seq], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| PtError::not_found(format!("task #{root_seq} not found")))?;

        let mut out = Vec::new();
        let mut queue = VecDeque::from([root_id]);
        while let Some(tid) = queue.pop_front() {
            let (seq, kind_s): (i64, String) = self
                .conn
                .prepare_cached("SELECT seq, kind FROM tasks WHERE task_id=?1")
                .map_err(map_sql_err)?
                .query_row([tid], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(map_sql_err)?;

            let is_private: bool = self
                .conn
                .prepare_cached(
                    "SELECT 1 FROM task_tags WHERE task_id=?1 AND tag IN ('private','local-only','internal') LIMIT 1",
                )
                .map_err(map_sql_err)?
                .query_row([tid], |_| Ok(true))
                .optional()
                .map_err(map_sql_err)?
                .unwrap_or(false);

            // Private probe tasks or explicitly tagged local-only tasks are skipped by default
            let skip = is_private || (tid != root_id && kind_s == "probe");
            out.push((seq, !skip));
            if !skip {
                let mut stmt = self
                    .conn
                    .prepare_cached("SELECT task_id FROM tasks WHERE parent_id=?1 ORDER BY seq ASC")
                    .map_err(map_sql_err)?;
                let kids = stmt
                    .query_map([tid], |r| r.get::<_, i64>(0))
                    .map_err(map_sql_err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(map_sql_err)?;
                for k in kids {
                    queue.push_back(k);
                }
            }
        }
        Ok(out)
    }

    /// Synthesize a leak-checked public `WorkContract` from a local task.
    /// Reuses an existing `work_uid` if already bound, otherwise allocates a fresh UUIDv7.
    pub fn build_contract_from_task(&self, seq: i64) -> PtResult<WorkContract> {
        let detail = self.show(seq, 1)?;
        let existing_uid = detail.task.uid.clone();
        let uid = existing_uid.unwrap_or_else(new_uuid_v7);

        let parent_uid: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT twb.work_uid FROM tasks t
                 JOIN task_work_bindings twb ON twb.task_id = t.parent_id
                 WHERE t.task_id = ?1",
            )
            .map_err(map_sql_err)?
            .query_row([detail.task.task_id], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?;

        let needs_uids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT twb.work_uid FROM deps d
                     JOIN task_work_bindings twb ON twb.task_id = d.depends_on
                     WHERE d.task_id = ?1 ORDER BY d.depends_on ASC",
                )
                .map_err(map_sql_err)?;
            stmt.query_map([detail.task.task_id], |r| r.get::<_, String>(0))
                .map_err(map_sql_err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(map_sql_err)?
        };

        // Preserve any previously curated acceptance/scope fields if already bound
        let existing_contract: Option<WorkContract> =
            self.get_work_item_for_task(seq)?.map(|r| r.contract);

        let outcome = if detail.task.intent.trim().is_empty() {
            detail.task.title.clone()
        } else {
            detail.task.intent.clone()
        };

        let acceptance = existing_contract
            .as_ref()
            .map(|c| c.acceptance.clone())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| {
                detail
                    .gates
                    .iter()
                    .map(|g| AcceptanceCriterion {
                        text: format!("{}: {}", g.name, g.requirement),
                        checked: g.status != papertiger_core::GateStatus::Open,
                    })
                    .collect()
            });

        let scope = existing_contract
            .as_ref()
            .map(|c| c.scope.clone())
            .unwrap_or_default();

        let verification = existing_contract
            .as_ref()
            .map(|c| c.verification.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                detail
                    .gates
                    .iter()
                    .filter(|g| {
                        matches!(
                            g.kind,
                            papertiger_core::GateKind::Test
                                | papertiger_core::GateKind::Build
                                | papertiger_core::GateKind::Benchmark
                        )
                    })
                    .map(|g| VerificationSpec {
                        check: g.requirement.clone(),
                    })
                    .collect()
            });

        let proof = existing_contract
            .as_ref()
            .map(|c| c.proof.clone())
            .unwrap_or_default();

        let contract = WorkContract {
            schema: WORK_CONTRACT_SCHEMA.to_owned(),
            uid,
            title: detail.task.title,
            kind: detail.task.kind,
            outcome,
            acceptance,
            scope,
            verification,
            proof,
            parent_uid,
            needs_uids,
        };
        contract.validate_public()?;
        Ok(contract)
    }

    pub fn bind_task_to_work_item(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        contract: &WorkContract,
    ) -> PtResult<WorkItemRecord> {
        self.ensure_work_writable()?;
        contract.validate_public()?;

        let def_dig = contract.definition_digest();
        let acc_dig = contract.acceptance_digest();
        let rev_dig = contract.revision_digest();
        let contract_json = serde_json::to_string(contract)?;
        let now = now_rfc3339();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        tx.execute(
            "INSERT INTO work_items (work_uid, authority_kind, title, contract_json, definition_digest, acceptance_digest, revision_digest, created_at, updated_at)
             VALUES (?1,'github',?2,?3,?4,?5,?6,?7,?7)",
            params![
                contract.uid,
                contract.title,
                contract_json,
                def_dig,
                acc_dig,
                rev_dig,
                now
            ],
        )
        .map_err(map_sql_err)?;

        tx.execute(
            "INSERT INTO task_work_bindings (task_id, work_uid, bound_at) VALUES (?1,?2,?3)",
            params![cur.task_id, contract.uid, now],
        )
        .map_err(map_sql_err)?;

        tx.execute(
            "INSERT INTO work_revisions (revision_digest, work_uid, contract_json, source, observed_at)
             VALUES (?1,?2,?3,'local',?4)",
            params![rev_dig, contract.uid, contract_json, now],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "work_uid": contract.uid,
            "revision_digest": rev_dig,
        });
        append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "work_bind",
            None,
            Some(&payload),
        )?;

        tx.commit().map_err(map_sql_err)?;
        Ok(WorkItemRecord {
            work_uid: contract.uid.clone(),
            task_id: cur.task_id,
            task_seq: seq,
            authority_kind: "github".to_owned(),
            contract: contract.clone(),
            definition_digest: def_dig,
            acceptance_digest: acc_dig,
            revision_digest: rev_dig,
        })
    }

    pub fn get_work_item_for_task(&self, seq: i64) -> PtResult<Option<WorkItemRecord>> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT wi.work_uid, t.task_id, t.seq, wi.authority_kind, wi.contract_json,
                        wi.definition_digest, wi.acceptance_digest, wi.revision_digest
                 FROM tasks t
                 JOIN task_work_bindings twb ON twb.task_id = t.task_id
                 JOIN work_items wi ON wi.work_uid = twb.work_uid
                 WHERE t.seq = ?1",
            )
            .map_err(map_sql_err)?
            .query_row([seq], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .optional()
            .map_err(map_sql_err)?;
        match row {
            None => Ok(None),
            Some((uid, tid, tseq, auth, cjson, dd, ad, rd)) => Ok(Some(WorkItemRecord {
                work_uid: uid,
                task_id: tid,
                task_seq: tseq,
                authority_kind: auth,
                contract: serde_json::from_str(&cjson)?,
                definition_digest: dd,
                acceptance_digest: ad,
                revision_digest: rd,
            })),
        }
    }

    pub fn get_work_item(&self, work_uid: &str) -> PtResult<Option<WorkItemRecord>> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT wi.work_uid, t.task_id, t.seq, wi.authority_kind, wi.contract_json,
                        wi.definition_digest, wi.acceptance_digest, wi.revision_digest
                 FROM work_items wi
                 JOIN task_work_bindings twb ON twb.work_uid = wi.work_uid
                 JOIN tasks t ON t.task_id = twb.task_id
                 WHERE wi.work_uid = ?1",
            )
            .map_err(map_sql_err)?
            .query_row([work_uid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .optional()
            .map_err(map_sql_err)?;
        match row {
            None => Ok(None),
            Some((uid, tid, tseq, auth, cjson, dd, ad, rd)) => Ok(Some(WorkItemRecord {
                work_uid: uid,
                task_id: tid,
                task_seq: tseq,
                authority_kind: auth,
                contract: serde_json::from_str(&cjson)?,
                definition_digest: dd,
                acceptance_digest: ad,
                revision_digest: rd,
            })),
        }
    }

    pub fn load_work_revision(
        &self,
        work_uid: &str,
        revision_digest: &str,
    ) -> PtResult<Option<WorkContract>> {
        let json: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT contract_json FROM work_revisions WHERE work_uid=?1 AND revision_digest=?2",
            )
            .map_err(map_sql_err)?
            .query_row(params![work_uid, revision_digest], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?;
        match json {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn insert_confirmed_binding(
        &mut self,
        uid: &str,
        issue: &ConfirmedIssue<'_>,
    ) -> PtResult<i64> {
        self.ensure_work_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let id = insert_binding(&tx, uid, issue)?;
        refresh_work(&tx, uid)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(id)
    }

    pub fn binding_by_id(&self, id: i64) -> PtResult<Option<WorkBinding>> {
        single_binding(&self.conn, "binding_id=?1", [id])
    }

    pub fn binding_by_issue_id(&self, backend: &str, id: i64) -> PtResult<Option<WorkBinding>> {
        single_binding(
            &self.conn,
            "backend=?1 AND remote_issue_id=?2 AND identity_state='confirmed'",
            params![backend, id],
        )
    }

    pub fn get_work_binding(
        &self,
        uid: &str,
        backend: &str,
        repository: &str,
    ) -> PtResult<Option<WorkBinding>> {
        single_binding(
            &self.conn,
            "work_uid=?1 AND backend=?2 AND repository=?3",
            [uid, backend, repository],
        )
    }

    pub fn find_binding_by_remote_number(
        &self,
        backend: &str,
        repository: &str,
        number: i64,
    ) -> PtResult<Option<WorkBinding>> {
        single_binding(
            &self.conn,
            "backend=?1 AND repository=?2 AND remote_number=?3",
            params![backend, repository, number],
        )
    }

    pub fn list_work_bindings(
        &self,
        backend: &str,
        repository: &str,
    ) -> PtResult<Vec<WorkBinding>> {
        bindings(
            &self.conn,
            "backend=?1 AND repository=?2 ORDER BY binding_id",
            [backend, repository],
        )
    }

    pub fn list_work_conflicts(&self, include_resolved: bool) -> PtResult<Vec<WorkConflict>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT conflict_id,binding_id,work_uid,field,base_value,local_value,remote_value,
                    invalidates_proofs,resolution,detected_at FROM visible_work_conflicts
             WHERE ?1 OR resolution IS NULL ORDER BY detected_at DESC,conflict_id",
            )
            .map_err(map_sql_err)?;
        stmt.query_map([include_resolved], |r| {
            Ok(WorkConflict {
                conflict_id: r.get(0)?,
                binding_id: r.get(1)?,
                work_uid: r.get(2)?,
                field: r.get(3)?,
                base_value: r.get(4)?,
                local_value: r.get(5)?,
                remote_value: r.get(6)?,
                invalidates_proofs: r.get(7)?,
                resolution: r.get(8)?,
                detected_at: r.get(9)?,
            })
        })
        .map_err(map_sql_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(map_sql_err)
    }

    pub fn legacy_hold_count(&self) -> PtResult<i64> {
        self.conn
            .query_row(
                "SELECT count(*) FROM work_legacy WHERE reviewed_at IS NULL",
                [],
                |r| r.get(0),
            )
            .map_err(map_sql_err)
    }

    /// Observations and structural holds become visible together. A pull cannot resolve a dispute.
    pub fn record_observation(
        &mut self,
        b: &WorkBinding,
        obs: &WorkObservation,
        holds: &[&str],
    ) -> PtResult<()> {
        self.ensure_work_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        observe_in(&tx, b, obs, holds)?;
        tx.commit().map_err(map_sql_err)
    }

    pub fn mark_observation_stale(&mut self, b: &WorkBinding) -> PtResult<()> {
        self.ensure_work_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        check_binding(&tx, b)?;
        tx.execute("UPDATE work_observations SET last_error='refresh failed',reviewable_pr_count=0,blocking_count=max(1,blocking_count) WHERE binding_id=?1",[b.binding_id]).map_err(map_sql_err)?;
        tx.execute(
            "UPDATE work_bindings SET generation=generation+1 WHERE binding_id=?1",
            [b.binding_id],
        )
        .map_err(map_sql_err)?;
        refresh_work(&tx, &b.work_uid)?;
        tx.commit().map_err(map_sql_err)
    }

    pub fn restore_required(&self) -> PtResult<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key='sync_restore_required')",
                [],
                |r| r.get(0),
            )
            .map_err(map_sql_err)
    }

    pub fn require_publication_enabled(&self) -> PtResult<()> {
        if self.restore_required()? {
            return Err(PtError::conflict(
                "restore requires local sync --recover before publication",
            ));
        }
        Ok(())
    }

    /// Local recovery never sends. A create pending in a copy might have been sent by the original.
    pub fn recover_sync(&mut self) -> PtResult<usize> {
        self.ensure_work_writable()?;
        let _lock = self.lock_sync()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute("DELETE FROM sync_drainer", [])
            .map_err(map_sql_err)?;
        let count = tx
            .execute(
                "UPDATE sync_outbox SET state=CASE WHEN op_kind='create_issue' OR state='sending'
                THEN 'uncertain' ELSE 'quarantined' END,
                last_error='restored: verify remote before review',updated_at=?1
             WHERE state IN ('sending','pending','deferred','blocked')",
                [now_rfc3339()],
            )
            .map_err(map_sql_err)?;
        tx.execute_batch("UPDATE work_bindings SET generation=generation+1;
            UPDATE work_observations SET reviewable_pr_count=0,last_error='restored: refresh required',blocking_count=max(1,blocking_count);
            UPDATE work_items SET public_generation=public_generation+1,publication_state=CASE WHEN publication_state='revoked' THEN 'revoked' ELSE 'unreviewed' END;").map_err(map_sql_err)?;
        let uids = tx
            .prepare("SELECT work_uid FROM work_items")
            .map_err(map_sql_err)?
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?;
        for uid in uids {
            refresh_work(&tx, &uid)?;
        }
        tx.execute("DELETE FROM meta WHERE key='sync_restore_required'", [])
            .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(count)
    }
    pub(crate) fn lock_sync(&self) -> PtResult<Option<std::fs::File>> {
        if self.path == std::path::Path::new(":memory:") {
            return Ok(None);
        }
        let mut path = self.path.canonicalize()?.into_os_string();
        path.push(".sync.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()
            .map_err(|e| PtError::busy(format!("exclusive sync lock unavailable: {e}")))?;
        Ok(Some(file))
    }
}

fn row_to_binding(r: &rusqlite::Row<'_>) -> rusqlite::Result<WorkBinding> {
    use papertiger_core::{BodyMode, IdentityState};
    Ok(WorkBinding {
        binding_id: r.get(0)?,
        work_uid: r.get(1)?,
        backend: r.get(2)?,
        repository: r.get(3)?,
        repository_id: r.get(4)?,
        remote_issue_id: r.get(5)?,
        remote_node_id: r.get(6)?,
        remote_number: r.get(7)?,
        remote_url: r.get(8)?,
        base_revision: r.get(9)?,
        generation: r.get(10)?,
        identity_state: match r.get::<_, String>(11)?.as_str() {
            "confirmed" => IdentityState::Confirmed,
            "pending" => IdentityState::Pending,
            "legacy" => IdentityState::Legacy,
            "ambiguous" => IdentityState::Ambiguous,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
        body_mode: match r.get::<_, String>(12)?.as_str() {
            "observe" => BodyMode::Observe,
            "owned_plain" => BodyMode::OwnedPlain,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
    })
}
fn bindings(
    conn: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> PtResult<Vec<WorkBinding>> {
    let sql = format!(
        "SELECT binding_id,work_uid,backend,repository,repository_id,remote_issue_id,
        remote_node_id,remote_number,remote_url,base_revision,generation,identity_state,body_mode
        FROM work_bindings WHERE {filter}"
    );
    conn.prepare_cached(&sql)
        .map_err(map_sql_err)?
        .query_map(args, row_to_binding)
        .map_err(map_sql_err)?
        .collect::<rusqlite::Result<_>>()
        .map_err(map_sql_err)
}
fn single_binding(
    conn: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> PtResult<Option<WorkBinding>> {
    let mut found = bindings(conn, filter, args)?;
    if found.len() > 1
        || found
            .first()
            .is_some_and(|b| b.identity_state == papertiger_core::IdentityState::Ambiguous)
    {
        return Err(PtError::conflict(
            "ambiguous work identity; review required",
        ));
    }
    Ok(found.pop())
}
fn check_binding(tx: &Connection, b: &WorkBinding) -> PtResult<()> {
    if b.identity_state != papertiger_core::IdentityState::Confirmed
        || single_binding(tx, "binding_id=?1", [b.binding_id])?.as_ref() != Some(b)
    {
        return Err(PtError::stale("binding changed during observation"));
    }
    Ok(())
}
fn refresh_work(conn: &Connection, uid: &str) -> PtResult<()> {
    let count=conn.execute("UPDATE work_items SET hold_count=
        (SELECT count(*) FROM work_legacy WHERE work_uid=?1 AND reviewed_at IS NULL)+
        (SELECT count(*) FROM sync_outbox WHERE work_uid=?1 AND state IN ('uncertain','received','sending'))+
        (SELECT count(*) FROM work_conflicts WHERE work_uid=?1 AND resolution IS NULL AND invalidates_proofs=1)+
        (SELECT coalesce(sum(coalesce(o.blocking_count,1)),0) FROM work_bindings b LEFT JOIN work_observations o USING(binding_id) WHERE b.work_uid=?1 AND b.identity_state='confirmed')
        WHERE work_uid=?1",[uid]).map_err(map_sql_err)?;
    if count != 1 {
        return Err(PtError::conflict("missing work item"));
    }
    let (task,parent)=conn.query_row("SELECT t.task_id,t.parent_id FROM tasks t JOIN task_work_bindings USING(task_id) WHERE work_uid=?1",[uid],|r|Ok((r.get(0)?,r.get(1)?))).map_err(map_sql_err)?;
    let affected = crate::mutate::neighborhood_for_status_change(conn, task, parent)?;
    crate::mutate::refresh_tasks_and_plans(conn, &affected, &[], &[])
}
pub(crate) fn refresh_held_tasks(conn: &Connection) -> PtResult<()> {
    let mut affected = BTreeSet::new();
    let mut stmt=conn.prepare("SELECT t.task_id,t.parent_id FROM tasks t JOIN task_work_bindings USING(task_id) JOIN work_items USING(work_uid) WHERE hold_count>0").map_err(map_sql_err)?;
    let mut rows = stmt.query([]).map_err(map_sql_err)?;
    while let Some(row) = rows.next().map_err(map_sql_err)? {
        affected.extend(crate::mutate::neighborhood_for_status_change(
            conn,
            row.get(0).map_err(map_sql_err)?,
            row.get(1).map_err(map_sql_err)?,
        )?);
    }
    crate::mutate::refresh_tasks_and_plans(conn, &affected, &[], &[])
}

/// Operator-only revision; intentionally absent from task/search/brief projections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedRevision {
    pub title: String,
    pub body: Option<String>,
    pub updated_at: Option<String>,
    pub body_digest: String,
    pub remote_digest: String,
    pub dialect: String,
    pub stale: bool,
}

/// Display-only before/after text. It carries no authority to send, adopt or acknowledge a base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualProposal {
    pub before: ObservedRevision,
    pub proposed_title: String,
    pub proposed_body: String,
}

impl Store {
    pub fn observed_revision(&self, binding_id: i64) -> PtResult<Option<ObservedRevision>> {
        self.conn.prepare_cached(
            "SELECT raw_title,raw_body,updated_remote_at,body_digest,remote_digest,dialect,last_error IS NOT NULL
             FROM work_observations WHERE binding_id=?1 AND raw_title IS NOT NULL AND remote_digest IS NOT NULL",
        ).map_err(map_sql_err)?.query_row([binding_id], |r| Ok(ObservedRevision{
            title:r.get(0)?,body:r.get(1)?,updated_at:r.get(2)?,body_digest:r.get(3)?,remote_digest:r.get(4)?,dialect:r.get(5)?,stale:r.get(6)?,
        })).optional().map_err(map_sql_err)
    }

    /// Only compare an independently curated contract with an exact owned revision.
    /// A preview is not a compare-and-swap. Never splice old foreign bytes into the proposal.
    pub fn manual_proposal(
        &self,
        binding_id: i64,
        expected_remote: &str,
    ) -> PtResult<Option<ManualProposal>> {
        let tx = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        let before = self
            .observed_revision(binding_id)?
            .ok_or_else(|| PtError::stale("refresh the issue before review"))?;
        if before.stale || before.remote_digest != expected_remote {
            return Err(PtError::stale(
                "remote revision changed; refresh before review",
            ));
        }
        let contract_json: Option<String> = tx
            .query_row(
                "SELECT w.contract_json FROM work_bindings b JOIN work_items w USING(work_uid)
             JOIN work_observations o USING(binding_id)
             WHERE b.binding_id=?1 AND b.identity_state='confirmed' AND b.body_mode='owned_plain'
               AND b.base_revision IS NOT NULL AND b.base_remote_digest=o.remote_digest
               AND b.base_title=o.raw_title AND b.base_body=o.raw_body AND o.structured_complete=1
               AND o.dialect='plain' AND w.publication_state='curated' AND w.hold_count=0",
                [binding_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        let contract: WorkContract = serde_json::from_str(&contract_json.ok_or_else(|| {
            PtError::conflict(
                "manual comparison requires reviewed plain text and a confirmed baseline",
            )
        })?)?;
        let proposed_body = papertiger_core::render_github_markdown(&contract)?;
        if before.title == contract.title && before.body.as_ref() == Some(&proposed_body) {
            return Ok(None);
        }
        Ok(Some(ManualProposal {
            before,
            proposed_title: contract.title,
            proposed_body,
        }))
    }
}

fn insert_binding(tx: &Connection, uid: &str, issue: &ConfirmedIssue<'_>) -> PtResult<i64> {
    papertiger_core::RepoSlug::parse(issue.repository)?;
    if issue.url
        != format!(
            "https://github.com/{}/issues/{}",
            issue.repository, issue.number
        )
        || issue.node_id.trim().is_empty()
        || issue.number <= 0
        || issue.issue_id <= 0
        || issue.repository_id <= 0
    {
        return Err(PtError::invalid("invalid issue identity"));
    }
    if tx.query_row("SELECT EXISTS(SELECT 1 FROM work_bindings WHERE backend='github' AND
            (remote_issue_id=?1 OR remote_node_id=?2 OR (repository=?3 AND (work_uid=?4 OR remote_number=?5 OR repository_id<>?6))
             OR (repository_id=?6 AND repository<>?3)))",params![issue.issue_id,issue.node_id,issue.repository,uid,issue.number,issue.repository_id],|r|r.get::<_,bool>(0)).map_err(map_sql_err)? {
            return Err(PtError::conflict("issue or repository identity already bound or disputed"));
        }
    let id=tx.query_row("INSERT INTO work_bindings(work_uid,backend,repository,repository_id,remote_issue_id,remote_node_id,remote_number,remote_url,identity_state,updated_at)
            VALUES(?1,'github',?2,?3,?4,?5,?6,?7,'confirmed',?8) RETURNING binding_id",params![uid,issue.repository,issue.repository_id,issue.issue_id,issue.node_id,issue.number,issue.url,now_rfc3339()],|r|r.get(0)).map_err(map_sql_err)?;
    Ok(id)
}

fn observe_in(
    tx: &Connection,
    b: &WorkBinding,
    obs: &WorkObservation,
    holds: &[&str],
) -> PtResult<()> {
    check_binding(tx, b)?;
    if obs.binding_id != b.binding_id || obs.source != b.backend {
        return Err(PtError::invalid("wrong observation target"));
    }
    let reviews = obs
        .linked_prs
        .iter()
        .filter(|pr| pr.is_reviewable())
        .count();
    let sql="INSERT INTO work_observations(
                binding_id,source,remote_state,state_reason,assignees_json,labels_json,linked_prs_json,
                body_digest,structured_complete,observed_at,raw_title,raw_body,updated_remote_at,
                remote_digest,dialect,coverage_json,relations_json,reviewable_pr_count,blocking_count)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
            ON CONFLICT(binding_id) DO UPDATE SET
                remote_state=excluded.remote_state,state_reason=excluded.state_reason,
                assignees_json=excluded.assignees_json,labels_json=excluded.labels_json,
                linked_prs_json=excluded.linked_prs_json,body_digest=excluded.body_digest,
                structured_complete=excluded.structured_complete,observed_at=excluded.observed_at,
                raw_title=excluded.raw_title,raw_body=excluded.raw_body,
                updated_remote_at=excluded.updated_remote_at,remote_digest=excluded.remote_digest,
                dialect=excluded.dialect,coverage_json=excluded.coverage_json,relations_json=excluded.relations_json,
                reviewable_pr_count=excluded.reviewable_pr_count,
                blocking_count=excluded.blocking_count,last_error=NULL";
    tx.execute(
        sql,
        params![
            obs.binding_id,
            obs.source,
            obs.remote_state,
            obs.state_reason,
            serde_json::to_string(&obs.assignees)?,
            serde_json::to_string(&obs.labels)?,
            serde_json::to_string(&obs.linked_prs)?,
            obs.body_digest,
            obs.structured_complete,
            obs.observed_at,
            obs.raw_title,
            obs.raw_body,
            obs.updated_remote_at,
            obs.remote_digest,
            obs.dialect,
            obs.coverage.to_string(),
            obs.relations.to_string(),
            reviews as i64,
            obs.blocking_count as i64
        ],
    )
    .map_err(map_sql_err)?;
    for field in holds {
        tx.execute("INSERT INTO work_conflicts(conflict_id,binding_id,work_uid,field,base_value,local_value,remote_value,invalidates_proofs,detected_at,generation,status,fingerprint)
                VALUES (?1,?2,?3,?4,'null','null',?5,1,?6,?7,'open',?8)
                ON CONFLICT(binding_id,field) WHERE resolution IS NULL DO UPDATE SET remote_value=excluded.remote_value,fingerprint=excluded.fingerprint,detected_at=excluded.detected_at WHERE fingerprint<>excluded.fingerprint",
                params![new_uuid_v7(),b.binding_id,b.work_uid,field,serde_json::json!({"structural":field,"digest":obs.remote_digest}).to_string(),obs.observed_at,b.generation,obs.remote_digest]).map_err(map_sql_err)?;
    }
    tx.execute(
        "UPDATE work_bindings SET generation=generation+1 WHERE binding_id=?1",
        [b.binding_id],
    )
    .map_err(map_sql_err)?;
    refresh_work(tx, &b.work_uid)?;
    Ok(())
}

use papertiger_core::{AdmissionReceipt, AdmissionTarget, IssueAdmission, Priority, sha256_hex};

fn target_digest(tx: &Connection, input: &IssueAdmission) -> PtResult<String> {
    input.key.validate()?;
    let obs = &input.observation;
    if obs.source != "github" || !matches!(obs.remote_state.as_str(), "open" | "closed") {
        return Err(PtError::invalid("invalid issue source or state"));
    }
    let task_revision = |seq: i64| -> PtResult<String> {
        tx.query_row("SELECT json_array(t.task_id,t.kind,t.status,t.plan_id,s.revision,s.last_structural_event_id,w.revision_digest,w.public_generation)
            FROM tasks t JOIN task_summary s USING(task_id) LEFT JOIN task_work_bindings b USING(task_id) LEFT JOIN work_items w USING(work_uid) WHERE t.seq=?1",[seq],|r|r.get(0)).optional().map_err(map_sql_err)?.ok_or_else(||PtError::not_found("intake target missing"))
    };
    let target = match &input.target {
        AdmissionTarget::Attach(seq) => task_revision(*seq)?,
        AdmissionTarget::Create { plan, kind, parent } => {
            if obs.remote_state != "open"
                || input.adopt_plain
                || *kind == papertiger_core::TaskKind::Work
            {
                return Err(PtError::invalid(
                    "creation requires a new open issue and assignable kind",
                ));
            }
            crate::mutate::validate_title(&obs.raw_title)?;
            if obs.raw_title.chars().any(char::is_control) {
                return Err(PtError::invalid(
                    "unsupported control character in issue title",
                ));
            }
            let version:String=tx.query_row("SELECT json_array(plan_id,slug,title,updated_at) FROM plans WHERE slug=?1 AND status='active'",[plan],|r|r.get(0)).optional().map_err(map_sql_err)?.ok_or_else(||PtError::invalid("active target plan required"))?;
            let parent_revision = if let Some(seq) = parent {
                let p = load_task_core(tx, *seq)?;
                if p.plan_slug != *plan || !p.status.is_open() {
                    return Err(PtError::invalid("open parent in selected plan required"));
                }
                Some(task_revision(*seq)?)
            } else {
                None
            };
            serde_json::to_string(&(version, parent_revision))?
        }
    };
    Ok(sha256_hex(&serde_json::to_vec(&(
        "intake.v1",
        &input.target,
        target,
        &input.key,
        &obs.remote_digest,
        &obs.raw_title,
        &obs.raw_body,
        &obs.remote_state,
        &obs.coverage,
        &obs.relations,
        &input.holds,
        input.adopt_plain,
    ))?))
}

impl Store {
    pub fn admission_digest(&self, input: &IssueAdmission) -> PtResult<String> {
        let tx = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        target_digest(&tx, input)
    }
    pub fn admit_issue(
        &mut self,
        session: &SessionInfo,
        input: &IssueAdmission,
    ) -> PtResult<AdmissionReceipt> {
        self.ensure_work_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let key = &input.key;
        if input.expected != target_digest(&tx, input)? {
            return Err(PtError::stale("intake intent changed; preview again"));
        }
        let mut verified_existing = None;
        if let Some(b) = single_binding(&tx, "backend='github' AND remote_issue_id=?1", [key.id])? {
            let seq=tx.query_row("SELECT seq FROM tasks JOIN task_work_bindings USING(task_id) WHERE work_uid=?1",[&b.work_uid],|r|r.get(0)).map_err(map_sql_err)?;
            let task = load_task_core(&tx, seq)?;
            let same_target = match &input.target {
                AdmissionTarget::Attach(other) => *other == seq,
                AdmissionTarget::Create { plan, kind, parent } => {
                    task.plan_slug == *plan
                        && task.kind == *kind
                        && task.parent_id
                            == parent
                                .map(|n| load_task_core(&tx, n).map(|p| p.task_id))
                                .transpose()?
                }
            };
            if !same_target
                || b.repository_id != Some(key.repository.id)
                || b.remote_number != Some(key.number)
                || b.remote_node_id.as_ref() != Some(&key.node_id)
            {
                return Err(PtError::conflict(
                    "issue already mapped to a different target",
                ));
            }
            if b.repository != key.repository.full_name {
                // A verified rename is an explicit attach, never a redirect followed on pull.
                if !matches!(input.target,AdmissionTarget::Attach(_)) || tx.query_row("SELECT EXISTS(SELECT 1 FROM work_bindings WHERE repository=?1 AND binding_id<>?2 AND (repository_id IS NULL OR repository_id<>?3))",params![key.repository.full_name,b.binding_id,key.repository.id],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(PtError::conflict("repository rename requires explicit identity review"));}
                tx.execute("UPDATE work_bindings SET repository=?1,remote_url=?2,generation=generation+1 WHERE binding_id=?3",params![key.repository.full_name,key.url,b.binding_id]).map_err(map_sql_err)?;
                verified_existing = Some(b.binding_id);
            } else if input.adopt_plain && b.body_mode != papertiger_core::BodyMode::OwnedPlain {
                verified_existing = Some(b.binding_id);
            } else {
                return Ok(AdmissionReceipt {
                    seq,
                    binding_id: b.binding_id,
                    existing: true,
                });
            }
        }
        let now = now_rfc3339();
        upsert_session(&tx, session, &now)?;
        let seq = match &input.target {
            AdmissionTarget::Attach(seq) => *seq,
            AdmissionTarget::Create { plan, kind, parent } => crate::mutate::add_task_in(
                &tx,
                session,
                &crate::mutate::NewTask {
                    plan: Some(plan.clone()),
                    kind: *kind,
                    parent_seq: *parent,
                    title: input.observation.raw_title.clone(),
                    intent: String::new(),
                    priority: Priority::Next,
                    tags: vec![],
                    needs_seqs: vec![],
                    request_id: None,
                },
            )?
            .seq
            .ok_or_else(|| PtError::invalid_state("missing created task"))?,
        };
        let task = load_task_core(&tx, seq)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT work_uid FROM task_work_bindings WHERE task_id=?1",
                [task.task_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;
        let mut obs = input.observation.clone();
        let uid = if let Some(uid) = existing {
            uid
        } else {
            let parsed = papertiger_core::parse_issue_body(
                obs.raw_body.as_deref().unwrap_or(""),
                &obs.labels,
            );
            let contract = WorkContract {
                schema: WORK_CONTRACT_SCHEMA.into(),
                uid: new_uuid_v7(),
                title: obs.raw_title.clone(),
                kind: task.kind,
                outcome: if parsed.structured_complete {
                    parsed.outcome
                } else {
                    String::new()
                },
                acceptance: parsed.acceptance,
                scope: if parsed.structured_complete {
                    parsed.scope
                } else {
                    vec![]
                },
                verification: parsed.verification,
                proof: parsed.proof,
                parent_uid: None,
                needs_uids: vec![],
            };
            let json = serde_json::to_string(&contract)?;
            let rev = contract.revision_digest();
            tx.execute("INSERT INTO work_items(work_uid,title,contract_json,definition_digest,acceptance_digest,revision_digest,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?7)",params![contract.uid,contract.title,json,contract.definition_digest(),contract.acceptance_digest(),rev,now]).map_err(map_sql_err)?;
            tx.execute(
                "INSERT INTO task_work_bindings(task_id,work_uid,bound_at) VALUES(?1,?2,?3)",
                params![task.task_id, contract.uid, now],
            )
            .map_err(map_sql_err)?;
            tx.execute("INSERT INTO work_revisions(work_uid,revision_digest,contract_json,source,observed_at) VALUES(?1,?2,?3,'github',?4)",params![contract.uid,rev,json,now]).map_err(map_sql_err)?;
            contract.uid
        };
        let binding_id = if let Some(id) = verified_existing {
            id
        } else if let Some(legacy) = single_binding(
            &tx,
            "backend='github' AND work_uid=?1 AND repository=?2 AND identity_state='legacy'",
            [uid.as_str(), key.repository.full_name.as_str()],
        )? {
            if legacy.remote_number != Some(key.number)
                || legacy.remote_node_id.as_ref() != Some(&key.node_id)
                || legacy.remote_url.as_ref() != Some(&key.url)
            {
                return Err(PtError::conflict(
                    "legacy identity mismatch; explicit repair required",
                ));
            }
            tx.execute("UPDATE work_bindings SET identity_state='confirmed',repository_id=?1,remote_issue_id=?2,generation=generation+1 WHERE binding_id=?3",params![key.repository.id,key.id,legacy.binding_id]).map_err(map_sql_err)?;
            tx.execute("UPDATE work_legacy SET reviewed_at=?1 WHERE work_uid=?2 AND kind='binding' AND json_extract(row_json,'$.repository')=?3",params![now,uid,legacy.repository]).map_err(map_sql_err)?;
            legacy.binding_id
        } else {
            insert_binding(
                &tx,
                &uid,
                &ConfirmedIssue {
                    repository: &key.repository.full_name,
                    repository_id: key.repository.id,
                    issue_id: key.id,
                    number: key.number,
                    node_id: &key.node_id,
                    url: &key.url,
                },
            )?
        };
        let mut holds = input.holds.iter().map(String::as_str).collect::<Vec<_>>();
        if input.adopt_plain {
            let reviewed:Option<String>=tx.query_row("SELECT contract_json FROM work_items WHERE work_uid=?1 AND publication_state='curated'",[&uid],|r|r.get(0)).optional().map_err(map_sql_err)?;
            let c: WorkContract = serde_json::from_str(&reviewed.ok_or_else(|| {
                PtError::conflict("review public fields before adopting plain text")
            })?)?;
            if !obs.structured_complete
                || obs.dialect != "plain"
                || !holds.is_empty()
                || obs.blocking_count != 0
                || obs.raw_title != c.title
                || obs.raw_body.as_ref() != Some(&papertiger_core::render_github_markdown(&c)?)
                || !obs.coverage["gaps"].as_array().is_some_and(Vec::is_empty)
                || !obs.relations["nodes"][key.id.to_string()]["parent"].is_null()
                || !c.needs_uids.is_empty()
                || c.parent_uid.is_some()
            {
                return Err(PtError::conflict(
                    "plain adoption requires matching reviewed values and complete relations",
                ));
            }
            tx.execute("UPDATE work_conflicts SET status='resolved',resolution='reviewed_baseline',resolved_at=?1 WHERE binding_id=?2 AND field IN ('unconfirmed_base','raw_drift') AND resolution IS NULL",params![now,binding_id]).map_err(map_sql_err)?;
            tx.execute("UPDATE work_bindings SET body_mode='owned_plain',base_revision=?1,base_title=?2,base_body=?3,base_body_digest=?4,base_remote_digest=?5 WHERE binding_id=?6",params![c.revision_digest(),obs.raw_title,obs.raw_body,obs.body_digest,obs.remote_digest,binding_id]).map_err(map_sql_err)?;
        } else {
            holds.push("unconfirmed_base");
        }
        let b = single_binding(&tx, "binding_id=?1", [binding_id])?
            .ok_or_else(|| PtError::conflict("binding missing"))?;
        obs.binding_id = binding_id;
        append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(task.task_id),
            Some(&task.plan_slug),
            Some(seq),
            None,
            "issue_admitted",
            None,
            Some(&serde_json::json!({"binding_id":binding_id,"digest":input.expected})),
        )?;
        observe_in(&tx, &b, &obs, &holds)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(AdmissionReceipt {
            seq,
            binding_id,
            existing: verified_existing.is_some(),
        })
    }
}
