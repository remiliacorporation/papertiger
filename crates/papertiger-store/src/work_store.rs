//! Persistent multiplayer work contracts, bindings, base revisions, remote observations,
//! explicit 3-way conflicts, and crash-resumable sync outbox.

use std::collections::{BTreeSet, VecDeque};

use papertiger_core::{
    AcceptanceCriterion, PtError, PtResult, SessionInfo, TaskKind, VerificationSpec, WorkBinding,
    WorkConflict, WorkContract, WorkObservation, WorkRevision, new_uuid_v7, now_rfc3339,
    work::WORK_CONTRACT_SCHEMA,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::mutate::{append_event, load_task_core, refresh_tasks_and_plans, upsert_session};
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOutboxEntry {
    pub operation_id: String,
    pub work_uid: String,
    pub backend: String,
    pub repository: String,
    pub op_kind: String,
    pub expected_revision: String,
    pub payload_json: String,
    pub state: String,
    pub attempts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_receipt: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct NewOutboxOp {
    pub work_uid: String,
    pub backend: String,
    pub repository: String,
    pub op_kind: String,
    pub expected_revision: String,
    pub payload_json: String,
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
             VALUES (?1,'github',?2,?3,?4,?5,?6,?7,?7)
             ON CONFLICT(work_uid) DO UPDATE SET
                title = excluded.title,
                contract_json = excluded.contract_json,
                definition_digest = excluded.definition_digest,
                acceptance_digest = excluded.acceptance_digest,
                revision_digest = excluded.revision_digest,
                updated_at = excluded.updated_at",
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
            "INSERT OR IGNORE INTO task_work_bindings (task_id, work_uid, bound_at) VALUES (?1,?2,?3)",
            params![cur.task_id, contract.uid, now],
        )
        .map_err(map_sql_err)?;

        tx.execute(
            "INSERT OR IGNORE INTO work_revisions (revision_digest, work_uid, contract_json, source, observed_at)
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

    pub fn update_work_item_contract(&mut self, contract: &WorkContract) -> PtResult<()> {
        self.ensure_work_writable()?;
        contract.validate_public()?;
        let def_dig = contract.definition_digest();
        let acc_dig = contract.acceptance_digest();
        let rev_dig = contract.revision_digest();
        let json = serde_json::to_string(contract)?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE work_items SET title=?1, contract_json=?2, definition_digest=?3, acceptance_digest=?4, revision_digest=?5, updated_at=?6
             WHERE work_uid=?7",
            params![contract.title, json, def_dig, acc_dig, rev_dig, now, contract.uid],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    pub fn upsert_work_binding(&mut self, binding: &WorkBinding) -> PtResult<()> {
        self.ensure_work_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO work_bindings (work_uid, backend, repository, remote_node_id, remote_number, remote_url, base_revision, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(work_uid, backend, repository) DO UPDATE SET
                remote_node_id = COALESCE(excluded.remote_node_id, work_bindings.remote_node_id),
                remote_number = COALESCE(excluded.remote_number, work_bindings.remote_number),
                remote_url = COALESCE(excluded.remote_url, work_bindings.remote_url),
                base_revision = excluded.base_revision,
                updated_at = excluded.updated_at",
            params![
                binding.work_uid,
                binding.backend,
                binding.repository,
                binding.remote_node_id,
                binding.remote_number,
                binding.remote_url,
                binding.base_revision,
                now,
            ],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    pub fn get_work_binding(
        &self,
        work_uid: &str,
        backend: &str,
        repository: &str,
    ) -> PtResult<Option<WorkBinding>> {
        self.conn
            .prepare_cached(
                "SELECT work_uid, backend, repository, remote_node_id, remote_number, remote_url, base_revision
                 FROM work_bindings WHERE work_uid=?1 AND backend=?2 AND repository=?3",
            )
            .map_err(map_sql_err)?
            .query_row(params![work_uid, backend, repository], |r| {
                Ok(WorkBinding {
                    work_uid: r.get(0)?,
                    backend: r.get(1)?,
                    repository: r.get(2)?,
                    remote_node_id: r.get(3)?,
                    remote_number: r.get(4)?,
                    remote_url: r.get(5)?,
                    base_revision: r.get(6)?,
                })
            })
            .optional()
            .map_err(map_sql_err)
    }

    pub fn list_work_bindings(
        &self,
        backend: &str,
        repository: &str,
    ) -> PtResult<Vec<WorkBinding>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT work_uid, backend, repository, remote_node_id, remote_number, remote_url, base_revision
                 FROM work_bindings WHERE backend=?1 AND repository=?2 ORDER BY COALESCE(remote_number, 999999999) ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![backend, repository], |r| {
                Ok(WorkBinding {
                    work_uid: r.get(0)?,
                    backend: r.get(1)?,
                    repository: r.get(2)?,
                    remote_node_id: r.get(3)?,
                    remote_number: r.get(4)?,
                    remote_url: r.get(5)?,
                    base_revision: r.get(6)?,
                })
            })
            .map_err(map_sql_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)
    }

    pub fn find_binding_by_remote_number(
        &self,
        backend: &str,
        repository: &str,
        remote_number: i64,
    ) -> PtResult<Option<WorkBinding>> {
        self.conn
            .prepare_cached(
                "SELECT work_uid, backend, repository, remote_node_id, remote_number, remote_url, base_revision
                 FROM work_bindings WHERE backend=?1 AND repository=?2 AND remote_number=?3 LIMIT 1",
            )
            .map_err(map_sql_err)?
            .query_row(params![backend, repository, remote_number], |r| {
                Ok(WorkBinding {
                    work_uid: r.get(0)?,
                    backend: r.get(1)?,
                    repository: r.get(2)?,
                    remote_node_id: r.get(3)?,
                    remote_number: r.get(4)?,
                    remote_url: r.get(5)?,
                    base_revision: r.get(6)?,
                })
            })
            .optional()
            .map_err(map_sql_err)
    }

    pub fn save_work_revision(&mut self, rev: &WorkRevision) -> PtResult<()> {
        self.ensure_work_writable()?;
        let json = serde_json::to_string(&rev.contract)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO work_revisions (revision_digest, work_uid, contract_json, source, observed_at)
             VALUES (?1,?2,?3,?4,?5)",
            params![rev.revision_digest, rev.work_uid, json, rev.source, rev.observed_at],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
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

    pub fn save_work_observation(&mut self, obs: &WorkObservation) -> PtResult<()> {
        self.ensure_work_writable()?;
        let assignees = serde_json::to_string(&obs.assignees)?;
        let labels = serde_json::to_string(&obs.labels)?;
        let prs = serde_json::to_string(&obs.linked_prs)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO work_observations (work_uid, source, remote_state, assignees_json, labels_json, linked_prs_json, body_digest, structured_complete, observed_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(work_uid) DO UPDATE SET
                source = excluded.source,
                remote_state = excluded.remote_state,
                assignees_json = excluded.assignees_json,
                labels_json = excluded.labels_json,
                linked_prs_json = excluded.linked_prs_json,
                body_digest = excluded.body_digest,
                structured_complete = excluded.structured_complete,
                observed_at = excluded.observed_at",
            params![
                obs.work_uid,
                obs.source,
                obs.remote_state,
                assignees,
                labels,
                prs,
                obs.body_digest,
                i64::from(obs.structured_complete),
                obs.observed_at
            ],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    pub fn record_work_conflict(&mut self, conflict: &WorkConflict) -> PtResult<()> {
        self.ensure_work_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO work_conflicts (conflict_id, work_uid, field, base_value, local_value, remote_value, invalidates_proofs, resolution, detected_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                conflict.conflict_id,
                conflict.work_uid,
                conflict.field,
                conflict.base_value,
                conflict.local_value,
                conflict.remote_value,
                i64::from(conflict.invalidates_proofs),
                conflict.resolution,
                conflict.detected_at,
            ],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    pub fn list_work_conflicts(&self, include_resolved: bool) -> PtResult<Vec<WorkConflict>> {
        let sql = if include_resolved {
            "SELECT conflict_id, work_uid, field, base_value, local_value, remote_value, invalidates_proofs, resolution, detected_at
             FROM work_conflicts ORDER BY detected_at DESC"
        } else {
            "SELECT conflict_id, work_uid, field, base_value, local_value, remote_value, invalidates_proofs, resolution, detected_at
             FROM work_conflicts WHERE resolution IS NULL ORDER BY detected_at DESC"
        };
        let mut stmt = self.conn.prepare(sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(WorkConflict {
                    conflict_id: r.get(0)?,
                    work_uid: r.get(1)?,
                    field: r.get(2)?,
                    base_value: r.get(3)?,
                    local_value: r.get(4)?,
                    remote_value: r.get(5)?,
                    invalidates_proofs: r.get::<_, i64>(6)? != 0,
                    resolution: r.get(7)?,
                    detected_at: r.get(8)?,
                })
            })
            .map_err(map_sql_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)
    }

    pub fn resolve_work_conflict(
        &mut self,
        session: &SessionInfo,
        conflict_id: &str,
        resolution: &str,
    ) -> PtResult<WorkConflict> {
        self.ensure_work_writable()?;
        let res = resolution.trim();
        if !matches!(res, "keep_local" | "take_remote" | "merged") {
            return Err(PtError::invalid(format!(
                "invalid conflict resolution '{res}'; choose keep_local, take_remote, or merged"
            )));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let existing: WorkConflict = tx
            .prepare_cached(
                "SELECT conflict_id, work_uid, field, base_value, local_value, remote_value, invalidates_proofs, resolution, detected_at
                 FROM work_conflicts WHERE conflict_id=?1",
            )
            .map_err(map_sql_err)?
            .query_row([conflict_id], |r| {
                Ok(WorkConflict {
                    conflict_id: r.get(0)?,
                    work_uid: r.get(1)?,
                    field: r.get(2)?,
                    base_value: r.get(3)?,
                    local_value: r.get(4)?,
                    remote_value: r.get(5)?,
                    invalidates_proofs: r.get::<_, i64>(6)? != 0,
                    resolution: r.get(7)?,
                    detected_at: r.get(8)?,
                })
            })
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| PtError::not_found(format!("conflict '{conflict_id}' not found")))?;

        tx.execute(
            "UPDATE work_conflicts SET resolution=?1, resolved_at=?2 WHERE conflict_id=?3",
            params![res, now, conflict_id],
        )
        .map_err(map_sql_err)?;

        let task_seq: Option<i64> = tx
            .prepare_cached(
                "SELECT t.seq FROM task_work_bindings twb JOIN tasks t ON t.task_id=twb.task_id WHERE twb.work_uid=?1",
            )
            .map_err(map_sql_err)?
            .query_row([&existing.work_uid], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "conflict_id": conflict_id,
            "field": existing.field,
            "resolution": res,
        });
        append_event(
            &tx,
            &now,
            &session.actor,
            "work",
            None,
            None,
            task_seq,
            None,
            "conflict_resolve",
            Some(res),
            Some(&payload),
        )?;
        tx.commit().map_err(map_sql_err)?;

        let mut updated = existing;
        updated.resolution = Some(res.to_owned());
        Ok(updated)
    }

    pub fn enqueue_sync_outbox(&mut self, op: &NewOutboxOp) -> PtResult<SyncOutboxEntry> {
        self.ensure_work_writable()?;
        let now = now_rfc3339();
        let operation_id = new_uuid_v7();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO sync_outbox (operation_id, work_uid, backend, repository, op_kind, expected_revision, payload_json, state, attempts, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'pending',0,?8,?8)",
            params![
                operation_id,
                op.work_uid,
                op.backend,
                op.repository,
                op.op_kind,
                op.expected_revision,
                op.payload_json,
                now
            ],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(SyncOutboxEntry {
            operation_id,
            work_uid: op.work_uid.clone(),
            backend: op.backend.clone(),
            repository: op.repository.clone(),
            op_kind: op.op_kind.clone(),
            expected_revision: op.expected_revision.clone(),
            payload_json: op.payload_json.clone(),
            state: "pending".to_owned(),
            attempts: 0,
            remote_receipt: None,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub fn list_pending_outbox(
        &self,
        backend: &str,
        repository: &str,
    ) -> PtResult<Vec<SyncOutboxEntry>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT operation_id, work_uid, backend, repository, op_kind, expected_revision,
                        payload_json, state, attempts, remote_receipt, created_at, updated_at
                 FROM sync_outbox
                 WHERE backend=?1 AND repository=?2 AND state IN ('pending','uncertain')
                 ORDER BY created_at ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![backend, repository], |r| {
                Ok(SyncOutboxEntry {
                    operation_id: r.get(0)?,
                    work_uid: r.get(1)?,
                    backend: r.get(2)?,
                    repository: r.get(3)?,
                    op_kind: r.get(4)?,
                    expected_revision: r.get(5)?,
                    payload_json: r.get(6)?,
                    state: r.get(7)?,
                    attempts: r.get(8)?,
                    remote_receipt: r.get(9)?,
                    created_at: r.get(10)?,
                    updated_at: r.get(11)?,
                })
            })
            .map_err(map_sql_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)
    }

    pub fn mark_outbox_state(
        &mut self,
        operation_id: &str,
        state: &str,
        remote_receipt: Option<&str>,
    ) -> PtResult<()> {
        self.ensure_work_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE sync_outbox SET state=?1, attempts=attempts+1, remote_receipt=COALESCE(?2, remote_receipt), updated_at=?3
             WHERE operation_id=?4",
            params![state, remote_receipt, now, operation_id],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    /// Update a bound local task's title/intent after an honest 3-way remote merge.
    pub fn apply_remote_task_updates(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        title: &str,
        intent: &str,
    ) -> PtResult<()> {
        self.ensure_work_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;
        tx.execute(
            "UPDATE tasks SET title=?1, intent=?2, updated_at=?3 WHERE task_id=?4",
            params![title.trim(), intent.trim(), now, cur.task_id],
        )
        .map_err(map_sql_err)?;
        let payload = serde_json::json!({ "title": title.trim(), "source": "remote_sync" });
        append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "remote_sync",
            None,
            Some(&payload),
        )?;
        let affected = BTreeSet::from([cur.task_id]);
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[cur.task_id])?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    /// Import a brand-new sub-issue created directly on GitHub by a colleague who does not use Papertiger.
    pub fn import_remote_subtask(
        &mut self,
        session: &SessionInfo,
        parent_seq: i64,
        contract: &WorkContract,
        binding: &WorkBinding,
    ) -> PtResult<i64> {
        self.ensure_work_writable()?;
        contract.validate_public()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let parent = load_task_core(&tx, parent_seq)?;
        let seq: i64 = tx
            .prepare_cached("SELECT COALESCE(MAX(seq), 0) + 1 FROM tasks")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;

        let kind = if contract.kind == TaskKind::Work {
            TaskKind::Change
        } else {
            contract.kind
        };

        tx.execute(
            "INSERT INTO tasks (seq, plan_id, parent_id, title, intent, kind, status, priority, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,'proposed','next',?7,?7)",
            params![
                seq,
                parent.plan_id,
                parent.task_id,
                contract.title.trim(),
                contract.outcome.trim(),
                kind.as_str(),
                now
            ],
        )
        .map_err(map_sql_err)?;
        let task_id = tx.last_insert_rowid();

        let def_dig = contract.definition_digest();
        let acc_dig = contract.acceptance_digest();
        let rev_dig = contract.revision_digest();
        let cjson = serde_json::to_string(contract)?;

        tx.execute(
            "INSERT INTO work_items (work_uid, authority_kind, title, contract_json, definition_digest, acceptance_digest, revision_digest, created_at, updated_at)
             VALUES (?1,'github',?2,?3,?4,?5,?6,?7,?7)",
            params![contract.uid, contract.title, cjson, def_dig, acc_dig, rev_dig, now],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO task_work_bindings (task_id, work_uid, bound_at) VALUES (?1,?2,?3)",
            params![task_id, contract.uid, now],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO work_bindings (work_uid, backend, repository, remote_node_id, remote_number, remote_url, base_revision, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                binding.work_uid,
                binding.backend,
                binding.repository,
                binding.remote_node_id,
                binding.remote_number,
                binding.remote_url,
                binding.base_revision,
                now
            ],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO work_revisions (revision_digest, work_uid, contract_json, source, observed_at)
             VALUES (?1,?2,?3,'github',?4)",
            params![rev_dig, contract.uid, cjson, now],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "work_uid": contract.uid,
            "remote_number": binding.remote_number,
            "remote_url": binding.remote_url,
            "imported_from": binding.backend,
        });
        append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(task_id),
            Some(&parent.plan_slug),
            Some(seq),
            None,
            "remote_import",
            None,
            Some(&payload),
        )?;

        let affected = BTreeSet::from([task_id, parent.task_id]);
        refresh_tasks_and_plans(&tx, &affected, &[parent.plan_id], &[task_id])?;
        tx.commit().map_err(map_sql_err)?;
        Ok(seq)
    }
}
