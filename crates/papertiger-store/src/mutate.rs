//! Single-transaction write API with atomic projections, O(1) chained commitments,
//! optional request-id idempotency, optimistic revision checks, and strict fail-closed transitions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

use papertiger_core::{
    EvidenceAuthority, EvidenceOutcome, GateKind, MAX_TAG_LEN, MAX_TITLE_LEN, PlanStatus, Priority,
    PtError, PtResult, ReferenceKind, SessionInfo, TaskKind, TaskStatus, format_rfc3339_utc_millis,
    hash_file_sha256, new_uuid_v7, now_rfc3339, now_unix_millis, sha256_hex, tokenize_engineering,
    validate_sha256,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::schema::{append_commitment_row, rebuild_commitments, rebuild_fts};
use crate::{Store, map_sql_err, write_guard};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationReceipt {
    pub event_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_epoch: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replayed: bool,
}

#[derive(Debug, Clone)]
pub struct NewPlan {
    pub slug: String,
    pub title: String,
    pub intent: String,
}

#[derive(Debug, Clone)]
pub struct NewTask {
    pub plan: Option<String>,
    pub parent_seq: Option<i64>,
    pub title: String,
    pub intent: String,
    pub kind: TaskKind,
    pub priority: Priority,
    pub tags: Vec<String>,
    pub needs_seqs: Vec<i64>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DecomposeNode {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub intent: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub parent_key: Option<String>,
    #[serde(default)]
    pub needs_keys: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecomposeReceipt {
    pub plan: String,
    pub created: Vec<(String, String, i64)>, // (key, handle, seq)
    pub event_id: i64,
}

#[derive(Debug, Clone, Default)]
pub struct TaskEdit {
    pub title: Option<String>,
    pub intent: Option<String>,
    pub kind: Option<TaskKind>,
    pub priority: Option<Priority>,
    pub parent_seq: Option<Option<i64>>,
    pub why: Option<String>,
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct FinishTask {
    pub seq: i64,
    pub result: String,
    pub commits: Vec<(String, String)>, // (repository, commit_oid)
    pub expected_revision: Option<i64>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RecordTask {
    pub plan: Option<String>,
    pub parent_seq: Option<i64>,
    pub title: String,
    pub intent: String,
    pub kind: TaskKind,
    pub result: String,
    pub tags: Vec<String>,
    pub commits: Vec<(String, String)>,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ClaimFilter {
    pub plan: Option<String>,
    pub parent_seq: Option<i64>,
    pub kind: Option<TaskKind>,
    pub tag: Option<String>,
    pub ttl_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct ResolveGate {
    pub seq: i64,
    pub name: String,
    pub evidence_locator: String,
    pub evidence_sha256: Option<String>,
    pub note: Option<String>,
    pub subject_commit: Option<String>,
    pub declared_scope: Vec<String>,
    pub outcome: EvidenceOutcome,
    pub authority: EvidenceAuthority,
}

#[derive(Debug, Clone)]
pub struct NewEvidenceReceipt {
    pub seq: i64,
    pub gate_name: Option<String>,
    pub locator: String,
    pub digest: Option<String>,
    pub subject_commit: Option<String>,
    pub declared_scope: Vec<String>,
    pub outcome: EvidenceOutcome,
    pub authority: EvidenceAuthority,
    pub metadata: Option<serde_json::Value>,
}

pub fn validate_slug(slug: &str) -> PtResult<&str> {
    let s = slug.trim();
    if s.is_empty() || s.len() > 64 {
        return Err(PtError::invalid(
            "plan slug must be 1..=64 ASCII lowercase characters, digits, '-', or '_'",
        ));
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(PtError::invalid(format!(
            "invalid plan slug '{s}'; use lowercase ASCII letters, digits, '-', or '_'"
        )));
    }
    Ok(s)
}

pub fn validate_title(title: &str) -> PtResult<String> {
    let clean = title.trim();
    if clean.is_empty() {
        return Err(PtError::invalid("title must not be empty"));
    }
    if clean.chars().count() > MAX_TITLE_LEN {
        return Err(PtError::invalid(format!(
            "title exceeds {MAX_TITLE_LEN} characters"
        )));
    }
    Ok(clean.to_owned())
}

pub fn validate_tag(tag: &str) -> PtResult<String> {
    let clean = tag.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > MAX_TAG_LEN {
        return Err(PtError::invalid(format!(
            "tag must be 1..={MAX_TAG_LEN} characters"
        )));
    }
    if !clean.bytes().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'/' | b':')
    }) {
        return Err(PtError::invalid(format!(
            "invalid tag '{tag}'; use lowercase letters, digits, '-', '_', '/', or ':'"
        )));
    }
    Ok(clean)
}

pub fn normalize_commit_oid(raw: &str) -> PtResult<String> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.len() != 40 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PtError::invalid(format!(
            "commit OID must be a 40-character hex SHA-1 digest, got '{raw}'"
        ))
        .with_hint("pass a Git ref like HEAD or resolve the full 40-char commit hash"));
    }
    Ok(clean)
}

pub fn locator_scheme(locator: &str) -> String {
    if let Some((scheme, _)) = locator.split_once(':') {
        scheme.trim().to_ascii_lowercase()
    } else {
        "opaque".to_owned()
    }
}

impl Store {
    fn ensure_writable(&mut self) -> PtResult<()> {
        if self.read_only {
            return Err(PtError::invalid_state(
                "cannot mutate a read-only Papertiger authority handle",
            ));
        }
        write_guard::admit_connection(&self.conn)
    }

    pub fn plan_add(
        &mut self,
        session: &SessionInfo,
        input: &NewPlan,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let slug = validate_slug(&input.slug)?.to_owned();
        let title = validate_title(&input.title)?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let exists: bool = tx
            .prepare_cached("SELECT 1 FROM plans WHERE slug=?1")
            .map_err(map_sql_err)?
            .query_row([&slug], |_| Ok(true))
            .optional()
            .map_err(map_sql_err)?
            .unwrap_or(false);
        if exists {
            return Err(PtError::conflict(format!("plan '{slug}' already exists")));
        }

        tx.execute(
            "INSERT INTO plans (slug, title, intent, status, created_at, updated_at) VALUES (?1,?2,?3,'active',?4,?4)",
            params![slug, title, input.intent.trim(), now],
        )
        .map_err(map_sql_err)?;
        let plan_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO plan_summary (plan_id) VALUES (?1)",
            params![plan_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "slug": slug,
            "title": title,
            "intent": input.intent.trim(),
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "plan",
            Some(plan_id),
            Some(&slug),
            None,
            None,
            "create",
            None,
            Some(&payload),
        )?;

        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: None,
            handle: None,
            revision: None,
            claim_epoch: None,
            plan: Some(slug),
            detail: Some("plan created".into()),
            replayed: false,
        })
    }

    pub fn plan_edit(
        &mut self,
        session: &SessionInfo,
        slug: &str,
        title: Option<&str>,
        intent: Option<&str>,
        status: Option<PlanStatus>,
        why: Option<&str>,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let (plan_id, cur_title, cur_intent, cur_status): (i64, String, String, String) = tx
            .prepare_cached("SELECT plan_id, title, intent, status FROM plans WHERE slug=?1")
            .map_err(map_sql_err)?
            .query_row([slug], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| PtError::not_found(format!("plan '{slug}' not found")))?;

        let new_title = match title {
            Some(t) => validate_title(t)?,
            None => cur_title,
        };
        let new_intent = intent.map(|s| s.trim().to_owned()).unwrap_or(cur_intent);
        let new_status = status.map(|s| s.as_str().to_owned()).unwrap_or(cur_status);

        tx.execute(
            "UPDATE plans SET title=?1, intent=?2, status=?3, updated_at=?4 WHERE plan_id=?5",
            params![new_title, new_intent, new_status, now, plan_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "title": new_title,
            "status": new_status,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "plan",
            Some(plan_id),
            Some(slug),
            None,
            None,
            "edit",
            why,
            Some(&payload),
        )?;

        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: None,
            handle: None,
            revision: None,
            claim_epoch: None,
            plan: Some(slug.to_owned()),
            detail: Some(format!("plan updated ({new_status})")),
            replayed: false,
        })
    }

    pub fn task_add(
        &mut self,
        session: &SessionInfo,
        input: &NewTask,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let receipt = add_task_in(&tx, session, input)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(receipt)
    }

    /// Batch-create a validated task tree + internal dependency edges in ONE transaction.
    pub fn task_decompose(
        &mut self,
        session: &SessionInfo,
        plan: Option<&str>,
        root_parent_seq: Option<i64>,
        nodes: &[DecomposeNode],
    ) -> PtResult<DecomposeReceipt> {
        self.ensure_writable()?;
        if nodes.is_empty() {
            return Err(PtError::invalid(
                "decompose outline must contain at least one task",
            ));
        }

        // Validate keys, titles, kinds, priorities, parent links, and dependency acyclicity up-front
        let mut by_key = HashMap::<&str, usize>::new();
        let mut parsed_nodes = Vec::with_capacity(nodes.len());
        for (idx, n) in nodes.iter().enumerate() {
            let key = n.key.trim();
            if key.is_empty() {
                return Err(PtError::invalid("decompose node key must not be empty"));
            }
            if by_key.insert(key, idx).is_some() {
                return Err(PtError::invalid(format!(
                    "duplicate decompose node key '{key}'"
                )));
            }
            let title = validate_title(&n.title)?;
            let kind = match &n.kind {
                Some(k) => TaskKind::parse_assignable(k)?,
                None => TaskKind::Change,
            };
            let priority = match &n.priority {
                Some(p) => Priority::parse(p)?,
                None => Priority::Next,
            };
            let mut tags = Vec::with_capacity(n.tags.len());
            for t in &n.tags {
                tags.push(validate_tag(t)?);
            }
            parsed_nodes.push((key, title, n.intent.trim(), kind, priority, tags, n));
        }

        // Verify all parent_key & needs_keys resolve and form a DAG
        let mut indegree = vec![0usize; nodes.len()];
        let mut adj = vec![Vec::<usize>::new(); nodes.len()];
        for (i, n) in nodes.iter().enumerate() {
            if let Some(pk) = &n.parent_key {
                let &pidx = by_key.get(pk.trim()).ok_or_else(|| {
                    PtError::invalid(format!(
                        "node '{}' references unknown parent_key '{pk}'",
                        n.key
                    ))
                })?;
                if pidx == i {
                    return Err(PtError::invalid(format!(
                        "node '{}' cannot be its own parent",
                        n.key
                    )));
                }
                adj[pidx].push(i);
                indegree[i] += 1;
            }
            for dk in &n.needs_keys {
                let &didx = by_key.get(dk.trim()).ok_or_else(|| {
                    PtError::invalid(format!(
                        "node '{}' references unknown needs_key '{dk}'",
                        n.key
                    ))
                })?;
                if didx == i {
                    return Err(PtError::invalid(format!(
                        "node '{}' cannot depend on itself",
                        n.key
                    )));
                }
                adj[didx].push(i);
                indegree[i] += 1;
            }
        }
        // Kahn topological sort guarantees both parent-before-child and cycle freedom
        let mut q = VecDeque::new();
        for (i, &deg) in indegree.iter().enumerate() {
            if deg == 0 {
                q.push_back(i);
            }
        }
        let mut order = Vec::with_capacity(nodes.len());
        while let Some(u) = q.pop_front() {
            order.push(u);
            for &v in &adj[u] {
                indegree[v] -= 1;
                if indegree[v] == 0 {
                    q.push_back(v);
                }
            }
        }
        if order.len() != nodes.len() {
            return Err(PtError::invalid(
                "decompose outline contains a parent or dependency cycle",
            ));
        }

        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let (root_parent_id, parent_plan_id) = match root_parent_seq {
            Some(pseq) => {
                let (pid, plid): (i64, i64) = tx
                    .prepare_cached("SELECT task_id, plan_id FROM tasks WHERE seq=?1")
                    .map_err(map_sql_err)?
                    .query_row([pseq], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .map_err(map_sql_err)?
                    .ok_or_else(|| PtError::not_found(format!("parent task #{pseq} not found")))?;
                (Some(pid), Some(plid))
            }
            None => (None, None),
        };
        let (plan_id, plan_slug) = resolve_target_plan(&tx, plan, parent_plan_id)?;

        let base_seq: i64 = tx
            .prepare_cached("SELECT COALESCE(MAX(seq), 0) + 1 FROM tasks")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;

        let mut key_to_id = HashMap::<&str, (i64, i64, String)>::new();
        let mut affected = BTreeSet::new();
        let mut fts_tasks = Vec::with_capacity(nodes.len());
        if let Some(pid) = root_parent_id {
            affected.insert(pid);
        }

        let mut last_event_id = 0i64;
        for (offset, idx) in order.into_iter().enumerate() {
            let (key, ref title, intent, kind, priority, ref tags, raw) = parsed_nodes[idx];
            let seq = base_seq + offset as i64;
            let parent_id = match &raw.parent_key {
                Some(pk) => Some(key_to_id[pk.trim()].0),
                None => root_parent_id,
            };
            let parent_seq_val = match &raw.parent_key {
                Some(pk) => Some(key_to_id[pk.trim()].1),
                None => root_parent_seq,
            };
            tx.execute(
                "INSERT INTO tasks (seq, plan_id, parent_id, title, intent, kind, status, priority, created_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,'proposed',?7,?8,?8)",
                params![
                    seq,
                    plan_id,
                    parent_id,
                    title,
                    intent,
                    kind.as_str(),
                    priority.as_str(),
                    now
                ],
            )
            .map_err(map_sql_err)?;
            let task_id = tx.last_insert_rowid();
            let handle = kind.format_handle(seq);
            key_to_id.insert(key, (task_id, seq, handle));
            affected.insert(task_id);
            fts_tasks.push(task_id);

            for tag in tags {
                tx.execute(
                    "INSERT OR IGNORE INTO task_tags (task_id, tag) VALUES (?1, ?2)",
                    params![task_id, tag],
                )
                .map_err(map_sql_err)?;
            }
            for dk in &raw.needs_keys {
                let dep_id = key_to_id[dk.trim()].0;
                tx.execute(
                    "INSERT OR IGNORE INTO deps (task_id, depends_on) VALUES (?1, ?2)",
                    params![task_id, dep_id],
                )
                .map_err(map_sql_err)?;
                affected.insert(dep_id);
            }

            let payload = serde_json::json!({
                "title": title,
                "kind": kind.as_str(),
                "priority": priority.as_str(),
                "parent": parent_seq_val,
                "decompose_key": key,
            });
            last_event_id = append_event(
                &tx,
                &now,
                &session.actor,
                "task",
                Some(task_id),
                Some(&plan_slug),
                Some(seq),
                None,
                "create",
                None,
                Some(&payload),
            )?;
        }

        refresh_tasks_and_plans(&tx, &affected, &[plan_id], &fts_tasks)?;
        tx.commit().map_err(map_sql_err)?;

        let created = nodes
            .iter()
            .map(|n| {
                let (_, seq, handle) = &key_to_id[n.key.trim()];
                (n.key.clone(), handle.clone(), *seq)
            })
            .collect();
        Ok(DecomposeReceipt {
            plan: plan_slug,
            created,
            event_id: last_event_id,
        })
    }

    pub fn task_edit(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        edit: &TaskEdit,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let cur = load_task_core(&tx, seq)?;
        check_expected_revision(&tx, cur.task_id, edit.expected_revision)?;

        let new_title = match &edit.title {
            Some(t) => validate_title(t)?,
            None => cur.title.clone(),
        };
        let new_intent = edit
            .intent
            .as_ref()
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|| cur.intent.clone());
        let new_kind = match edit.kind {
            Some(TaskKind::Work) => {
                return Err(PtError::invalid("legacy kind 'work' cannot be assigned"));
            }
            Some(k) => k,
            None => cur.kind,
        };
        let new_priority = edit.priority.unwrap_or(cur.priority);
        let new_parent_id = match edit.parent_seq {
            None => cur.parent_id,
            Some(None) => None,
            Some(Some(pseq)) => {
                let (pid, pplan): (i64, i64) = tx
                    .prepare_cached("SELECT task_id, plan_id FROM tasks WHERE seq=?1")
                    .map_err(map_sql_err)?
                    .query_row([pseq], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .map_err(map_sql_err)?
                    .ok_or_else(|| PtError::not_found(format!("parent task #{pseq} not found")))?;
                if pid == cur.task_id || would_cycle_parent(&tx, cur.task_id, pid)? {
                    return Err(PtError::invalid(
                        "cannot set parent: would create a hierarchy cycle",
                    ));
                }
                if pplan != cur.plan_id {
                    return Err(PtError::invalid(
                        "parent task belongs to a different plan; move plans first",
                    ));
                }
                Some(pid)
            }
        };

        tx.execute(
            "UPDATE tasks SET title=?1, intent=?2, kind=?3, priority=?4, parent_id=?5, updated_at=?6 WHERE task_id=?7",
            params![
                new_title,
                new_intent,
                new_kind.as_str(),
                new_priority.as_str(),
                new_parent_id,
                now,
                cur.task_id
            ],
        )
        .map_err(map_sql_err)?;

        if cur.kind != new_kind || new_parent_id != cur.parent_id {
            crate::work_store::publication::quarantine(&tx, cur.task_id)?;
        }
        let payload = serde_json::json!({
            "title": new_title,
            "kind": new_kind.as_str(),
            "priority": new_priority.as_str(),
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "edit",
            edit.why.as_deref(),
            Some(&payload),
        )?;

        let rev = bump_revision(&tx, cur.task_id)?;
        let mut affected = BTreeSet::new();
        affected.insert(cur.task_id);
        if let Some(old_p) = cur.parent_id {
            affected.insert(old_p);
        }
        if let Some(new_p) = new_parent_id {
            affected.insert(new_p);
        }
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[cur.task_id])?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(new_kind.format_handle(seq)),
            revision: Some(rev),
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some("edited".into()),
            replayed: false,
        })
    }

    pub fn task_start(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        ttl_seconds: Option<u64>,
        force: bool,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let cur = load_task_core(&tx, seq)?;
        if cur.status.is_terminal() {
            return Err(PtError::invalid_state(format!(
                "{} is already {} and cannot be started",
                cur.handle(),
                cur.status.as_str()
            ))
            .with_hint(format!(
                "run `papertiger reopen {} --why \"...\"` first if work must resume",
                cur.handle()
            )));
        }

        require_no_work_holds(&tx, cur.task_id)?;
        // Check active non-expired claim held by a different session
        let (existing_claim, existing_exp, mut claim_epoch): (Option<String>, Option<String>, i64) = tx
            .prepare_cached("SELECT claim_session, claim_expires_at, claim_epoch FROM task_summary WHERE task_id=?1")
            .map_err(map_sql_err)?
            .query_row([cur.task_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
            .map_err(map_sql_err)?
            .unwrap_or((None, None, 0));

        if let Some(holder) = existing_claim.as_deref() {
            let expired = existing_exp
                .as_deref()
                .is_some_and(|exp| exp <= now.as_str());
            if holder != session.session_key && !expired && !force {
                return Err(PtError::conflict(format!(
                    "{} is currently claimed by session '{holder}'",
                    cur.handle()
                ))
                .with_hint("pass `--force` to take over or pick another ready task with `papertiger claim --next`".to_string()));
            }
        }

        claim_epoch += 1;
        let expires_at = ttl_seconds.map(|secs| {
            let delta = i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX / 2);
            format_rfc3339_utc_millis(now_unix_millis().saturating_add(delta))
        });

        tx.execute(
            "UPDATE tasks SET status='in_progress', updated_at=?1, pickup_session=?2, pickup_at=?1 WHERE task_id=?3",
            params![now, session.session_key, cur.task_id],
        )
        .map_err(map_sql_err)?;

        tx.execute(
            "UPDATE task_summary SET claim_session=?1, claim_expires_at=?2, claim_epoch=?3 WHERE task_id=?4",
            params![session.session_key, expires_at, claim_epoch, cur.task_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "from": cur.status.as_str(),
            "to": "in_progress",
            "claim_session": session.session_key,
            "claim_epoch": claim_epoch,
            "claim_expires_at": expires_at,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "status",
            None,
            Some(&payload),
        )?;

        let rev = bump_revision(&tx, cur.task_id)?;
        let affected = neighborhood_for_status_change(&tx, cur.task_id, cur.parent_id)?;
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: Some(rev),
            claim_epoch: Some(claim_epoch),
            plan: Some(cur.plan_slug),
            detail: Some("in_progress".into()),
            replayed: false,
        })
    }

    /// Atomically select and claim the highest-priority ready, unclaimed (or expired-claim) leaf task.
    pub fn task_claim_next(
        &mut self,
        session: &SessionInfo,
        filter: &ClaimFilter,
    ) -> PtResult<Option<MutationReceipt>> {
        self.ensure_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let plan_id_filter: Option<i64> = match &filter.plan {
            Some(slug) => Some(
                tx.prepare_cached("SELECT plan_id FROM plans WHERE slug=?1")
                    .map_err(map_sql_err)?
                    .query_row([slug], |r| r.get(0))
                    .optional()
                    .map_err(map_sql_err)?
                    .ok_or_else(|| PtError::not_found(format!("plan '{slug}' not found")))?,
            ),
            None => None,
        };

        let parent_id_filter: Option<i64> = match filter.parent_seq {
            Some(pseq) => Some(
                tx.prepare_cached("SELECT task_id FROM tasks WHERE seq=?1")
                    .map_err(map_sql_err)?
                    .query_row([pseq], |r| r.get(0))
                    .optional()
                    .map_err(map_sql_err)?
                    .ok_or_else(|| PtError::not_found(format!("parent task #{pseq} not found")))?,
            ),
            None => None,
        };

        // Gather ready candidate seqs ordered by priority_rank ASC, immediate_unlocks DESC, seq ASC
        let candidate_seq: Option<i64> = {
            let kind_s = filter.kind.map(|k| k.as_str().to_owned());
            let mut stmt = tx
                .prepare_cached(
                    "SELECT t.seq, t.task_id, t.parent_id
                     FROM task_summary ts
                     JOIN tasks t ON t.task_id = ts.task_id
                     JOIN plans p ON p.plan_id = ts.plan_id
                     WHERE p.status = 'active'
                       AND t.status = 'proposed'
                       AND ts.readiness = 0
                       AND (ts.claim_session IS NULL OR (ts.claim_expires_at IS NOT NULL AND ts.claim_expires_at <= ?1))
                       AND (?2 IS NULL OR ts.plan_id = ?2)
                       AND (?3 IS NULL OR t.kind = ?3)
                       AND (?4 IS NULL OR EXISTS (SELECT 1 FROM task_tags tt WHERE tt.task_id = t.task_id AND tt.tag = ?4))
                     ORDER BY ts.priority_rank ASC, ts.immediate_unlocks DESC, ts.seq ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![now, plan_id_filter, kind_s, filter.tag])
                .map_err(map_sql_err)?;

            let mut chosen = None;
            let allowed_subtree = if let Some(pid) = parent_id_filter {
                Some(collect_descendant_ids(&tx, pid)?)
            } else {
                None
            };
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let seq: i64 = r.get(0).map_err(map_sql_err)?;
                let tid: i64 = r.get(1).map_err(map_sql_err)?;
                if let Some(ref set) = allowed_subtree
                    && !set.contains(&tid)
                {
                    continue;
                }
                chosen = Some(seq);
                break;
            }
            chosen
        };

        let Some(seq) = candidate_seq else {
            tx.commit().map_err(map_sql_err)?;
            return Ok(None);
        };

        let cur = load_task_core(&tx, seq)?;
        let prev_epoch: i64 = tx
            .prepare_cached("SELECT claim_epoch FROM task_summary WHERE task_id=?1")
            .map_err(map_sql_err)?
            .query_row([cur.task_id], |r| r.get(0))
            .map_err(map_sql_err)?;
        let claim_epoch = prev_epoch + 1;
        let ttl = if filter.ttl_seconds == 0 {
            1800
        } else {
            filter.ttl_seconds
        };
        let delta = i64::try_from(ttl.saturating_mul(1000)).unwrap_or(i64::MAX / 2);
        let expires_at = format_rfc3339_utc_millis(now_unix_millis().saturating_add(delta));

        tx.execute(
            "UPDATE tasks SET status='in_progress', updated_at=?1, pickup_session=?2, pickup_at=?1 WHERE task_id=?3",
            params![now, session.session_key, cur.task_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE task_summary SET claim_session=?1, claim_expires_at=?2, claim_epoch=?3 WHERE task_id=?4",
            params![session.session_key, expires_at, claim_epoch, cur.task_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "from": "proposed",
            "to": "in_progress",
            "claim_session": session.session_key,
            "claim_epoch": claim_epoch,
            "claim_expires_at": expires_at,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "status",
            None,
            Some(&payload),
        )?;
        let rev = bump_revision(&tx, cur.task_id)?;
        let affected = neighborhood_for_status_change(&tx, cur.task_id, cur.parent_id)?;
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        tx.commit().map_err(map_sql_err)?;

        Ok(Some(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: Some(rev),
            claim_epoch: Some(claim_epoch),
            plan: Some(cur.plan_slug),
            detail: Some(cur.title),
            replayed: false,
        }))
    }

    pub fn task_release_claim(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        why: Option<&str>,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        tx.execute(
            "UPDATE tasks SET pickup_session=NULL, pickup_at=NULL, updated_at=?1 WHERE task_id=?2",
            params![now, cur.task_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE task_summary SET claim_session=NULL, claim_expires_at=NULL WHERE task_id=?1",
            params![cur.task_id],
        )
        .map_err(map_sql_err)?;

        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "release_claim",
            why,
            None,
        )?;
        let rev = bump_revision(&tx, cur.task_id)?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: Some(rev),
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some("claim released".into()),
            replayed: false,
        })
    }

    /// Strict fail-closed task completion: requires `in_progress`, non-empty `result`,
    /// zero open children/deps/gates, and zero unresolved proof-invalidating work conflicts.
    pub fn task_finish(
        &mut self,
        session: &SessionInfo,
        input: &FinishTask,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_result = input.result.trim();
        if clean_result.is_empty() {
            return Err(
                PtError::invalid("finishing a task requires a non-empty outcome summary")
                    .with_hint("pass `--result \"<what changed and how it was verified>\"`"),
            );
        }

        let mut norm_commits = Vec::with_capacity(input.commits.len());
        for (repo, oid) in &input.commits {
            norm_commits.push((repo.trim().to_owned(), normalize_commit_oid(oid)?));
        }

        let req_digest = input.request_id.as_ref().map(|_| {
            sha256_hex(
                serde_json::json!({
                    "op": "task_finish",
                    "seq": input.seq,
                    "result": clean_result,
                    "commits": norm_commits,
                })
                .to_string()
                .as_bytes(),
            )
        });

        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        if let (Some(rid), Some(dig)) = (&input.request_id, &req_digest)
            && let Some(mut receipt) = check_idempotency(&tx, rid, dig)?
        {
            receipt.replayed = true;
            return Ok(receipt);
        }
        upsert_session(&tx, session, &now)?;

        let cur = load_task_core(&tx, input.seq)?;
        check_expected_revision(&tx, cur.task_id, input.expected_revision)?;

        let (total_children, open_children, open_deps, open_gates): (i64, i64, i64, i64) = tx
            .prepare_cached(
                "SELECT total_children, open_children, open_deps, open_gates FROM task_summary WHERE task_id=?1",
            )
            .map_err(map_sql_err)?
            .query_row([cur.task_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(map_sql_err)?;

        match cur.status {
            TaskStatus::Proposed if total_children == 0 => {
                return Err(PtError::invalid_state(format!(
                    "cannot finish unstarted proposed task {}",
                    cur.handle()
                ))
                .with_hint(format!(
                    "run `papertiger start {}` first, or use `papertiger record` for retrospective work",
                    cur.handle()
                )));
            }
            TaskStatus::Proposed | TaskStatus::InProgress => {}
            TaskStatus::Done | TaskStatus::Retired | TaskStatus::Rejected => {
                return Err(PtError::invalid_state(format!(
                    "{} is already {}",
                    cur.handle(),
                    cur.status.as_str()
                )));
            }
        }

        // Check unresolved proof-invalidating remote conflicts first so disputed contracts surface clearly
        let blocking_conflicts: i64 = tx
            .prepare_cached(
                "SELECT COUNT(*) FROM work_conflicts wc
                 JOIN task_work_bindings twb ON twb.work_uid = wc.work_uid
                 WHERE twb.task_id = ?1 AND wc.resolution IS NULL AND wc.invalidates_proofs = 1",
            )
            .map_err(map_sql_err)?
            .query_row([cur.task_id], |r| r.get(0))
            .map_err(map_sql_err)?;
        if blocking_conflicts > 0 {
            return Err(PtError::conflict(format!(
                "cannot finish {}: {blocking_conflicts} unresolved proof-invalidating remote conflict(s)",
                cur.handle()
            ))
            .with_hint("inspect with `papertiger conflicts`"));
        }

        require_no_work_holds(&tx, cur.task_id)?;
        crate::work_store::proof::require_current(&tx, cur.task_id)?;
        // Check open children, unsettled deps, and open gates
        if open_children > 0 {
            return Err(PtError::open_obligation(format!(
                "cannot finish {}: {open_children} open child task(s) remain",
                cur.handle()
            ))
            .with_hint(format!(
                "finish or retire child tasks first (`papertiger show {}`)",
                cur.handle()
            )));
        }
        if open_deps > 0 {
            return Err(PtError::open_obligation(format!(
                "cannot finish {}: {open_deps} unsettled dependency(ies) remain",
                cur.handle()
            ))
            .with_hint(format!(
                "complete prerequisites before closing (`papertiger show {}`)",
                cur.handle()
            )));
        }
        if open_gates > 0 {
            return Err(PtError::open_obligation(format!(
                "cannot finish {}: {open_gates} open gate(s) remain",
                cur.handle()
            ))
            .with_hint(format!(
                "resolve or waive each gate first (`papertiger show {}`)",
                cur.handle()
            )));
        }

        for (repo, oid) in &norm_commits {
            tx.execute(
                "INSERT OR IGNORE INTO commit_associations (task_id, repository, commit_oid, recorded_at)
                 VALUES (?1,?2,?3,?4)",
                params![cur.task_id, repo, oid, now],
            )
            .map_err(map_sql_err)?;
            let c_payload = serde_json::json!({ "repository": repo, "commit_oid": oid });
            append_event(
                &tx,
                &now,
                &session.actor,
                "task",
                Some(cur.task_id),
                Some(&cur.plan_slug),
                Some(input.seq),
                None,
                "commit_association_add",
                None,
                Some(&c_payload),
            )?;
        }

        tx.execute(
            "UPDATE tasks SET status='done', result=?1, updated_at=?2, pickup_session=NULL, pickup_at=NULL WHERE task_id=?3",
            params![clean_result, now, cur.task_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE task_summary SET claim_session=NULL, claim_expires_at=NULL WHERE task_id=?1",
            params![cur.task_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "from": cur.status.as_str(),
            "to": "done",
            "result": clean_result,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(input.seq),
            None,
            "status",
            Some(clean_result),
            Some(&payload),
        )?;

        let rev = bump_revision(&tx, cur.task_id)?;
        let affected = neighborhood_for_status_change(&tx, cur.task_id, cur.parent_id)?;
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[cur.task_id])?;

        let receipt = MutationReceipt {
            event_id,
            seq: Some(input.seq),
            handle: Some(cur.handle()),
            revision: Some(rev),
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some("done".into()),
            replayed: false,
        };
        if let (Some(rid), Some(dig)) = (&input.request_id, &req_digest) {
            record_idempotency(&tx, rid, dig, &receipt, &now)?;
        }
        tx.commit().map_err(map_sql_err)?;
        Ok(receipt)
    }

    /// Atomic retrospective task logging: creates and closes a completed piece of work in one call.
    pub fn task_record(
        &mut self,
        session: &SessionInfo,
        input: &RecordTask,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let title = validate_title(&input.title)?;
        let clean_result = input.result.trim();
        if clean_result.is_empty() {
            return Err(PtError::invalid(
                "recording retrospective work requires a non-empty --result summary",
            ));
        }
        if input.kind == TaskKind::Work {
            return Err(PtError::invalid("legacy kind 'work' cannot be assigned"));
        }
        let mut clean_tags = Vec::with_capacity(input.tags.len());
        for t in &input.tags {
            clean_tags.push(validate_tag(t)?);
        }
        let mut norm_commits = Vec::with_capacity(input.commits.len());
        for (repo, oid) in &input.commits {
            norm_commits.push((repo.trim().to_owned(), normalize_commit_oid(oid)?));
        }

        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let (parent_id, parent_plan_id) = match input.parent_seq {
            Some(pseq) => {
                let (pid, plid): (i64, i64) = tx
                    .prepare_cached("SELECT task_id, plan_id FROM tasks WHERE seq=?1")
                    .map_err(map_sql_err)?
                    .query_row([pseq], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()
                    .map_err(map_sql_err)?
                    .ok_or_else(|| PtError::not_found(format!("parent task #{pseq} not found")))?;
                (Some(pid), Some(plid))
            }
            None => (None, None),
        };
        let (plan_id, plan_slug) = resolve_target_plan(&tx, input.plan.as_deref(), parent_plan_id)?;
        let seq: i64 = tx
            .prepare_cached("SELECT COALESCE(MAX(seq), 0) + 1 FROM tasks")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;

        tx.execute(
            "INSERT INTO tasks (seq, plan_id, parent_id, title, intent, kind, result, status, priority, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'done','next',?8,?8)",
            params![
                seq,
                plan_id,
                parent_id,
                title,
                input.intent.trim(),
                input.kind.as_str(),
                clean_result,
                now
            ],
        )
        .map_err(map_sql_err)?;
        let task_id = tx.last_insert_rowid();

        for tag in &clean_tags {
            tx.execute(
                "INSERT OR IGNORE INTO task_tags (task_id, tag) VALUES (?1, ?2)",
                params![task_id, tag],
            )
            .map_err(map_sql_err)?;
        }
        for (repo, oid) in &norm_commits {
            tx.execute(
                "INSERT OR IGNORE INTO commit_associations (task_id, repository, commit_oid, recorded_at)
                 VALUES (?1,?2,?3,?4)",
                params![task_id, repo, oid, now],
            )
            .map_err(map_sql_err)?;
        }

        let payload = serde_json::json!({
            "title": title,
            "kind": input.kind.as_str(),
            "retrospective": true,
            "result": clean_result,
            "commits": norm_commits.iter().map(|(_, c)| c).collect::<Vec<_>>(),
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(task_id),
            Some(&plan_slug),
            Some(seq),
            None,
            "record_done",
            Some(clean_result),
            Some(&payload),
        )?;

        let mut affected = BTreeSet::new();
        affected.insert(task_id);
        if let Some(pid) = parent_id {
            affected.insert(pid);
        }
        refresh_tasks_and_plans(&tx, &affected, &[plan_id], &[task_id])?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(input.kind.format_handle(seq)),
            revision: Some(1),
            claim_epoch: None,
            plan: Some(plan_slug),
            detail: Some("recorded done".into()),
            replayed: false,
        })
    }

    pub fn task_reopen(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        why: &str,
        start_now: bool,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_why = why.trim();
        if clean_why.is_empty() {
            return Err(PtError::invalid(
                "reopening a task requires a non-empty --why reason",
            ));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let cur = load_task_core(&tx, seq)?;
        if cur.status.is_open() {
            return Err(PtError::invalid_state(format!(
                "{} is already open ({})",
                cur.handle(),
                cur.status.as_str()
            )));
        }
        let next_status = if start_now { "in_progress" } else { "proposed" };
        tx.execute(
            "UPDATE tasks SET status=?1, replacement_task_id=NULL, updated_at=?2 WHERE task_id=?3",
            params![next_status, now, cur.task_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "from": cur.status.as_str(),
            "to": next_status,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "status",
            Some(clean_why),
            Some(&payload),
        )?;
        let rev = bump_revision(&tx, cur.task_id)?;
        let affected = neighborhood_for_status_change(&tx, cur.task_id, cur.parent_id)?;
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        if let Some(uid) = tx
            .query_row(
                "SELECT work_uid FROM task_work_bindings WHERE task_id=?1",
                [cur.task_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(map_sql_err)?
        {
            crate::work_store::refresh_work(&tx, &uid)?;
        }
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: Some(rev),
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(next_status.into()),
            replayed: false,
        })
    }

    pub fn task_retire(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        why: &str,
        into_seq: Option<i64>,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_why = why.trim();
        if clean_why.is_empty() {
            return Err(PtError::invalid(
                "retiring a task requires a non-empty --why reason",
            ));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let cur = load_task_core(&tx, seq)?;
        if cur.status.is_terminal() {
            return Err(PtError::invalid_state(format!(
                "{} is already {}",
                cur.handle(),
                cur.status.as_str()
            )));
        }
        let open_children: i64 = tx
            .prepare_cached("SELECT open_children FROM task_summary WHERE task_id=?1")
            .map_err(map_sql_err)?
            .query_row([cur.task_id], |r| r.get(0))
            .map_err(map_sql_err)?;
        if open_children > 0 {
            return Err(PtError::open_obligation(format!(
                "cannot retire {}: {open_children} open child task(s) remain",
                cur.handle()
            )));
        }

        let replacement_id = match into_seq {
            Some(rseq) => {
                if rseq == seq {
                    return Err(PtError::invalid("a task cannot retire into itself"));
                }
                let rid: i64 = tx
                    .prepare_cached("SELECT task_id FROM tasks WHERE seq=?1")
                    .map_err(map_sql_err)?
                    .query_row([rseq], |r| r.get(0))
                    .optional()
                    .map_err(map_sql_err)?
                    .ok_or_else(|| {
                        PtError::not_found(format!("replacement task #{rseq} not found"))
                    })?;
                if would_cycle_replacement(&tx, cur.task_id, rid)? {
                    return Err(PtError::invalid("replacement chain would form a cycle"));
                }
                Some(rid)
            }
            None => None,
        };

        tx.execute(
            "UPDATE tasks SET status='retired', replacement_task_id=?1, updated_at=?2, pickup_session=NULL, pickup_at=NULL WHERE task_id=?3",
            params![replacement_id, now, cur.task_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE task_summary SET claim_session=NULL, claim_expires_at=NULL WHERE task_id=?1",
            params![cur.task_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "from": cur.status.as_str(),
            "to": "retired",
            "into": into_seq,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "status",
            Some(clean_why),
            Some(&payload),
        )?;
        let rev = bump_revision(&tx, cur.task_id)?;
        let affected = neighborhood_for_status_change(&tx, cur.task_id, cur.parent_id)?;
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        if let Some(uid) = tx
            .query_row(
                "SELECT work_uid FROM task_work_bindings WHERE task_id=?1",
                [cur.task_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(map_sql_err)?
        {
            crate::work_store::refresh_work(&tx, &uid)?;
        }
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: Some(rev),
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some("retired".into()),
            replayed: false,
        })
    }

    pub fn task_reject(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        why: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_why = why.trim();
        if clean_why.is_empty() {
            return Err(PtError::invalid(
                "rejecting a task requires a non-empty --why reason",
            ));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let cur = load_task_core(&tx, seq)?;
        if cur.status.is_terminal() {
            return Err(PtError::invalid_state(format!(
                "{} is already {}",
                cur.handle(),
                cur.status.as_str()
            )));
        }
        let open_children: i64 = tx
            .prepare_cached("SELECT open_children FROM task_summary WHERE task_id=?1")
            .map_err(map_sql_err)?
            .query_row([cur.task_id], |r| r.get(0))
            .map_err(map_sql_err)?;
        if open_children > 0 {
            return Err(PtError::open_obligation(format!(
                "cannot reject {}: {open_children} open child task(s) remain",
                cur.handle()
            )));
        }

        tx.execute(
            "UPDATE tasks SET status='rejected', updated_at=?1, pickup_session=NULL, pickup_at=NULL WHERE task_id=?2",
            params![now, cur.task_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE task_summary SET claim_session=NULL, claim_expires_at=NULL WHERE task_id=?1",
            params![cur.task_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "from": cur.status.as_str(),
            "to": "rejected",
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "status",
            Some(clean_why),
            Some(&payload),
        )?;
        let rev = bump_revision(&tx, cur.task_id)?;
        let affected = neighborhood_for_status_change(&tx, cur.task_id, cur.parent_id)?;
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        if let Some(uid) = tx
            .query_row(
                "SELECT work_uid FROM task_work_bindings WHERE task_id=?1",
                [cur.task_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(map_sql_err)?
        {
            crate::work_store::refresh_work(&tx, &uid)?;
        }
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: Some(rev),
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some("rejected".into()),
            replayed: false,
        })
    }

    pub fn task_note(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        text: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean = text.trim();
        if clean.is_empty() {
            return Err(PtError::invalid("note text must not be empty"));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let cur = load_task_core(&tx, seq)?;
        let payload = session
            .model
            .as_ref()
            .map(|m| serde_json::json!({ "model": m }));
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "note",
            Some(clean),
            payload.as_ref(),
        )?;
        tx.execute(
            "UPDATE task_summary SET last_event_id=?1, last_note_id=?1 WHERE task_id=?2",
            params![event_id, cur.task_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE tasks SET updated_at=?1 WHERE task_id=?2",
            params![now, cur.task_id],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some("note recorded".into()),
            replayed: false,
        })
    }

    pub fn plan_note(
        &mut self,
        session: &SessionInfo,
        plan_slug: Option<&str>,
        text: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean = text.trim();
        if clean.is_empty() {
            return Err(PtError::invalid("note text must not be empty"));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        let (plan_id, slug) = match plan_slug {
            Some(s) => {
                let id: i64 = tx
                    .prepare_cached("SELECT plan_id FROM plans WHERE slug=?1")
                    .map_err(map_sql_err)?
                    .query_row([s], |r| r.get(0))
                    .optional()
                    .map_err(map_sql_err)?
                    .ok_or_else(|| PtError::not_found(format!("plan '{s}' not found")))?;
                (Some(id), Some(s.to_owned()))
            }
            None => (None, None),
        };

        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "plan",
            plan_id,
            slug.as_deref(),
            None,
            None,
            "note",
            Some(clean),
            None,
        )?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: None,
            handle: None,
            revision: None,
            claim_epoch: None,
            plan: slug,
            detail: Some("plan note recorded".into()),
            replayed: false,
        })
    }

    pub fn task_tag_add(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        tag: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean = validate_tag(tag)?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        tx.execute(
            "INSERT OR IGNORE INTO task_tags (task_id, tag) VALUES (?1, ?2)",
            params![cur.task_id, clean],
        )
        .map_err(map_sql_err)?;
        let payload = serde_json::json!({ "tag": clean });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "tag_add",
            None,
            Some(&payload),
        )?;
        refresh_task_fts(&tx, cur.task_id)?;
        crate::work_store::publication::quarantine(&tx, cur.task_id)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("+{clean}")),
            replayed: false,
        })
    }

    pub fn task_tag_remove(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        tag: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean = validate_tag(tag)?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        tx.execute(
            "DELETE FROM task_tags WHERE task_id=?1 AND tag=?2",
            params![cur.task_id, clean],
        )
        .map_err(map_sql_err)?;
        let payload = serde_json::json!({ "tag": clean });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "tag_remove",
            None,
            Some(&payload),
        )?;
        refresh_task_fts(&tx, cur.task_id)?;
        crate::work_store::publication::quarantine(&tx, cur.task_id)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("-{clean}")),
            replayed: false,
        })
    }

    pub fn task_move_plan(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        target_plan: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;
        let (target_plan_id, target_slug) = resolve_target_plan(&tx, Some(target_plan), None)?;
        if target_plan_id == cur.plan_id {
            return Err(PtError::invalid_state(format!(
                "{} is already in plan '{target_slug}'",
                cur.handle()
            )));
        }
        let subtree = collect_descendant_ids(&tx, cur.task_id)?;
        let mut all_ids = BTreeSet::new();
        all_ids.insert(cur.task_id);
        for id in subtree {
            all_ids.insert(id);
        }
        for &tid in &all_ids {
            tx.execute(
                "UPDATE tasks SET plan_id=?1, updated_at=?2 WHERE task_id=?3",
                params![target_plan_id, now, tid],
            )
            .map_err(map_sql_err)?;
        }
        // Detach parent if parent remained in the old plan
        if let Some(pid) = cur.parent_id
            && !all_ids.contains(&pid)
        {
            tx.execute(
                "UPDATE tasks SET parent_id=NULL WHERE task_id=?1",
                params![cur.task_id],
            )
            .map_err(map_sql_err)?;
            all_ids.insert(pid);
        }
        let payload = serde_json::json!({
            "from_plan": cur.plan_slug,
            "to_plan": target_slug,
            "moved_count": all_ids.len(),
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&target_slug),
            Some(seq),
            None,
            "move_plan",
            None,
            Some(&payload),
        )?;
        refresh_tasks_and_plans(&tx, &all_ids, &[cur.plan_id, target_plan_id], &[])?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(target_slug),
            detail: Some("moved plan".into()),
            replayed: false,
        })
    }

    pub fn dep_add(
        &mut self,
        session: &SessionInfo,
        task_seq: i64,
        depends_on_seq: i64,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        if task_seq == depends_on_seq {
            return Err(PtError::invalid("a task cannot depend on itself"));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let task = load_task_core(&tx, task_seq)?;
        let dep = load_task_core(&tx, depends_on_seq)?;

        if would_cycle_dep(&tx, task.task_id, dep.task_id)? {
            return Err(PtError::conflict(format!(
                "adding dependency {} -> {} would create a cycle",
                task.handle(),
                dep.handle()
            )));
        }

        tx.execute(
            "INSERT OR IGNORE INTO deps (task_id, depends_on) VALUES (?1, ?2)",
            params![task.task_id, dep.task_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({ "depends_on": depends_on_seq });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(task.task_id),
            Some(&task.plan_slug),
            Some(task_seq),
            None,
            "dep_add",
            None,
            Some(&payload),
        )?;

        let mut affected = BTreeSet::new();
        affected.insert(task.task_id);
        affected.insert(dep.task_id);
        for existing_dep in direct_deps_of(&tx, task.task_id)? {
            affected.insert(existing_dep);
        }
        refresh_tasks_and_plans(&tx, &affected, &[task.plan_id, dep.plan_id], &[])?;
        crate::work_store::publication::quarantine(&tx, task.task_id)?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(task_seq),
            handle: Some(task.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(task.plan_slug),
            detail: Some(format!("needs {}", dep.handle())),
            replayed: false,
        })
    }

    pub fn dep_remove(
        &mut self,
        session: &SessionInfo,
        task_seq: i64,
        depends_on_seq: i64,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let task = load_task_core(&tx, task_seq)?;
        let dep = load_task_core(&tx, depends_on_seq)?;

        tx.execute(
            "DELETE FROM deps WHERE task_id=?1 AND depends_on=?2",
            params![task.task_id, dep.task_id],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({ "depends_on": depends_on_seq });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(task.task_id),
            Some(&task.plan_slug),
            Some(task_seq),
            None,
            "dep_remove",
            None,
            Some(&payload),
        )?;

        let mut affected = BTreeSet::new();
        affected.insert(task.task_id);
        affected.insert(dep.task_id);
        for existing_dep in direct_deps_of(&tx, task.task_id)? {
            affected.insert(existing_dep);
        }
        refresh_tasks_and_plans(&tx, &affected, &[task.plan_id, dep.plan_id], &[])?;
        crate::work_store::publication::quarantine(&tx, task.task_id)?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(task_seq),
            handle: Some(task.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(task.plan_slug),
            detail: Some(format!("removed dep {}", dep.handle())),
            replayed: false,
        })
    }

    pub fn gate_add(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        name: &str,
        kind: GateKind,
        requirement: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_name = validate_tag(name)?;
        if clean_name == crate::work_store::proof::MANAGED {
            return Err(PtError::invalid("reserved managed review gate"));
        }
        let clean_req = requirement.trim();
        if clean_req.is_empty() {
            return Err(PtError::invalid("gate requirement must not be empty"));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        let dup: bool = tx
            .prepare_cached("SELECT 1 FROM gates WHERE task_id=?1 AND name=?2")
            .map_err(map_sql_err)?
            .query_row(params![cur.task_id, clean_name], |_| Ok(true))
            .optional()
            .map_err(map_sql_err)?
            .unwrap_or(false);
        if dup {
            return Err(PtError::conflict(format!(
                "gate '{clean_name}' already exists on {}",
                cur.handle()
            )));
        }

        tx.execute(
            "INSERT INTO gates (task_id, name, kind, requirement, status) VALUES (?1,?2,?3,?4,'open')",
            params![cur.task_id, clean_name, kind.as_str(), clean_req],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "kind": kind.as_str(),
            "requirement": clean_req,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "gate",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            Some(&clean_name),
            "create",
            None,
            Some(&payload),
        )?;

        let mut affected = BTreeSet::new();
        affected.insert(cur.task_id);
        for d in direct_deps_of(&tx, cur.task_id)? {
            affected.insert(d);
        }
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("gate '{clean_name}' added")),
            replayed: false,
        })
    }

    pub fn gate_resolve(
        &mut self,
        session: &SessionInfo,
        input: &ResolveGate,
        project_root: Option<&Path>,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_name = validate_tag(&input.name)?;
        let locator = input.evidence_locator.trim();
        if locator.is_empty() {
            return Err(PtError::invalid(
                "resolving a gate requires a non-empty --evidence locator (e.g. file:..., commit:..., note:..., pr:...)",
            ));
        }

        let scheme = locator_scheme(locator);
        let digest = match &input.evidence_sha256 {
            Some(d) => Some(validate_sha256(d)?),
            None if scheme == "file" => {
                // Auto-hash file: artifacts at resolution time when readable!
                let rel = locator.strip_prefix("file:").unwrap_or("").trim();
                let candidate = if Path::new(rel).is_absolute() {
                    std::path::PathBuf::from(rel)
                } else if let Some(root) = project_root {
                    root.join(rel)
                } else {
                    std::path::PathBuf::from(rel)
                };
                if candidate.is_file() {
                    Some(hash_file_sha256(&candidate)?.0)
                } else {
                    return Err(PtError::not_found(format!(
                        "evidence file '{}' does not exist",
                        candidate.display()
                    ))
                    .with_hint(
                        "pass an existing file path or specify --sha256 explicitly if archived",
                    ));
                }
            }
            None => None,
        };

        let subject_commit = match &input.subject_commit {
            Some(c) => Some(normalize_commit_oid(c)?),
            None => None,
        };

        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, input.seq)?;

        if clean_name == crate::work_store::proof::MANAGED
            && (cur.status.is_terminal()
                || subject_commit.is_none()
                || input.outcome != EvidenceOutcome::Pass
                || !matches!(
                    input.authority,
                    EvidenceAuthority::AgentReport | EvidenceAuthority::HumanAttestation
                )
                || !matches!(
                    scheme.as_str(),
                    "note" | "file" | "commit" | "https" | "pr" | "receipt"
                )
                || !locator
                    .split_once(':')
                    .is_some_and(|(_, v)| !v.trim().is_empty())
                || locator.chars().any(char::is_control))
        {
            return Err(PtError::invalid(
                "managed review needs open work, local passing evidence, valid locator and pinned subject",
            ));
        }
        let changed = tx
            .execute(
                "UPDATE gates SET status='resolved', evidence_locator=?1, evidence_sha256=?2, note=?3, resolved_at=?4
                 WHERE task_id=?5 AND name=?6",
                params![locator, digest, input.note, now, cur.task_id, clean_name],
            )
            .map_err(map_sql_err)?;
        if changed == 0 {
            return Err(PtError::not_found(format!(
                "gate '{clean_name}' not found on {}",
                cur.handle()
            )));
        }

        let receipt_id = new_uuid_v7();
        let scope_json =
            serde_json::to_string(&input.declared_scope).unwrap_or_else(|_| "[]".into());
        let outcome_str = match input.outcome {
            EvidenceOutcome::Pass => "pass",
            EvidenceOutcome::Fail => "fail",
            EvidenceOutcome::Recorded => "recorded",
        };
        let authority_str = match input.authority {
            EvidenceAuthority::TrustedCi => "trusted_ci",
            EvidenceAuthority::HumanAttestation => "human_attestation",
            EvidenceAuthority::AgentReport => "agent_report",
            EvidenceAuthority::ExternalObservation => "external_observation",
        };
        tx.execute(
            "INSERT INTO evidence_receipts (
                receipt_id, task_id, gate_name, scheme, locator, digest,
                subject_commit, declared_scope_json, outcome, authority, recorded_at,work_proof_epoch,work_proof_digest
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,(SELECT proof_epoch FROM work_items JOIN task_work_bindings USING(work_uid) WHERE task_id=?2),(SELECT proof_digest FROM work_items JOIN task_work_bindings USING(work_uid) WHERE task_id=?2))",
            params![
                receipt_id,
                cur.task_id,
                clean_name,
                scheme,
                locator,
                digest,
                subject_commit,
                scope_json,
                outcome_str,
                authority_str,
                now
            ],
        )
        .map_err(map_sql_err)?;

        tx.execute(
            "UPDATE gates SET resolution_receipt_id=?1 WHERE task_id=?2 AND name=?3",
            params![receipt_id, cur.task_id, clean_name],
        )
        .map_err(map_sql_err)?;
        let payload = serde_json::json!({
            "status": "resolved",
            "evidence_locator": locator,
            "evidence_sha256": digest,
            "subject_commit": subject_commit,
            "receipt_id": receipt_id,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "gate",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(input.seq),
            Some(&clean_name),
            "resolve",
            input.note.as_deref(),
            Some(&payload),
        )?;

        let mut affected = BTreeSet::new();
        affected.insert(cur.task_id);
        for d in direct_deps_of(&tx, cur.task_id)? {
            affected.insert(d);
        }
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(input.seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("gate '{clean_name}' resolved")),
            replayed: false,
        })
    }

    pub fn gate_waive(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        name: &str,
        why: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_name = validate_tag(name)?;
        if clean_name == crate::work_store::proof::MANAGED {
            return Err(PtError::invalid("reserved managed review gate"));
        }
        let clean_why = why.trim();
        if clean_why.is_empty() {
            return Err(PtError::invalid(
                "waiving a gate requires a non-empty --why reason",
            ));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        let changed = tx
            .execute(
                "UPDATE gates SET status='waived', note=?1, resolved_at=?2 WHERE task_id=?3 AND name=?4",
                params![clean_why, now, cur.task_id, clean_name],
            )
            .map_err(map_sql_err)?;
        if changed == 0 {
            return Err(PtError::not_found(format!(
                "gate '{clean_name}' not found on {}",
                cur.handle()
            )));
        }

        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "gate",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            Some(&clean_name),
            "waive",
            Some(clean_why),
            None,
        )?;
        let mut affected = BTreeSet::new();
        affected.insert(cur.task_id);
        for d in direct_deps_of(&tx, cur.task_id)? {
            affected.insert(d);
        }
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("gate '{clean_name}' waived")),
            replayed: false,
        })
    }

    pub fn gate_reopen(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        name: &str,
        why: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_name = validate_tag(name)?;
        let clean_why = why.trim();
        if clean_why.is_empty() {
            return Err(PtError::invalid(
                "reopening a gate requires a non-empty --why reason",
            ));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        let changed = tx
            .execute(
                "UPDATE gates SET status='open', resolution_receipt_id=NULL,evidence_locator=NULL,evidence_sha256=NULL,resolved_at=NULL WHERE task_id=?1 AND name=?2",
                params![cur.task_id, clean_name],
            )
            .map_err(map_sql_err)?;
        if changed == 0 {
            return Err(PtError::not_found(format!(
                "gate '{clean_name}' not found on {}",
                cur.handle()
            )));
        }
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "gate",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            Some(&clean_name),
            "reopen",
            Some(clean_why),
            None,
        )?;
        let mut affected = BTreeSet::new();
        affected.insert(cur.task_id);
        for d in direct_deps_of(&tx, cur.task_id)? {
            affected.insert(d);
        }
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        if let Some(uid) = tx
            .query_row(
                "SELECT work_uid FROM task_work_bindings WHERE task_id=?1",
                [cur.task_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(map_sql_err)?
        {
            crate::work_store::refresh_work(&tx, &uid)?;
        }
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("gate '{clean_name}' reopened")),
            replayed: false,
        })
    }

    pub fn gate_remove(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        name: &str,
        why: Option<&str>,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let clean_name = validate_tag(name)?;
        if clean_name == crate::work_store::proof::MANAGED {
            return Err(PtError::invalid("reserved managed review gate"));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        let changed = tx
            .execute(
                "DELETE FROM gates WHERE task_id=?1 AND name=?2",
                params![cur.task_id, clean_name],
            )
            .map_err(map_sql_err)?;
        if changed == 0 {
            return Err(PtError::not_found(format!(
                "gate '{clean_name}' not found on {}",
                cur.handle()
            )));
        }
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "gate",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            Some(&clean_name),
            "remove",
            why,
            None,
        )?;
        let mut affected = BTreeSet::new();
        affected.insert(cur.task_id);
        for d in direct_deps_of(&tx, cur.task_id)? {
            affected.insert(d);
        }
        refresh_tasks_and_plans(&tx, &affected, &[cur.plan_id], &[])?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("gate '{clean_name}' removed")),
            replayed: false,
        })
    }

    pub fn commit_add(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        repository: &str,
        commit_oid: &str,
        note: Option<&str>,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let oid = normalize_commit_oid(commit_oid)?;
        let repo = repository.trim();
        if repo.is_empty() {
            return Err(PtError::invalid("repository name must not be empty"));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        let changed = tx
            .execute(
                "INSERT OR IGNORE INTO commit_associations (task_id, repository, commit_oid, note, recorded_at)
                 VALUES (?1,?2,?3,?4,?5)",
                params![cur.task_id, repo, oid, note, now],
            )
            .map_err(map_sql_err)?;
        if changed == 0 {
            return Err(PtError::conflict(format!(
                "commit {oid} ({repo}) is already associated with {}",
                cur.handle()
            )));
        }

        let payload = serde_json::json!({ "repository": repo, "commit_oid": oid });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "commit_association_add",
            note,
            Some(&payload),
        )?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("commit {}", &oid[..12])),
            replayed: false,
        })
    }

    pub fn commit_remove(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        repository: &str,
        commit_oid: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let oid = normalize_commit_oid(commit_oid)?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        let changed = tx
            .execute(
                "DELETE FROM commit_associations WHERE task_id=?1 AND repository=?2 AND commit_oid=?3",
                params![cur.task_id, repository.trim(), oid],
            )
            .map_err(map_sql_err)?;
        if changed == 0 {
            return Err(PtError::not_found(format!(
                "commit {oid} not associated with {}",
                cur.handle()
            )));
        }
        let payload = serde_json::json!({ "repository": repository.trim(), "commit_oid": oid });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "commit_association_remove",
            None,
            Some(&payload),
        )?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(format!("removed {}", &oid[..12])),
            replayed: false,
        })
    }

    pub fn reference_add(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        kind: ReferenceKind,
        locator: &str,
        sha256: Option<&str>,
        note: Option<&str>,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let loc = locator.trim();
        if loc.is_empty() {
            return Err(PtError::invalid("reference locator must not be empty"));
        }
        let digest = match sha256 {
            Some(s) => Some(validate_sha256(s)?),
            None => None,
        };
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        tx.execute(
            "INSERT OR REPLACE INTO external_references (task_id, kind, locator, sha256, note, recorded_at)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![cur.task_id, kind.as_str(), loc, digest, note, now],
        )
        .map_err(map_sql_err)?;

        let payload =
            serde_json::json!({ "kind": kind.as_str(), "locator": loc, "sha256": digest });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "reference_add",
            note,
            Some(&payload),
        )?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(loc.to_owned()),
            replayed: false,
        })
    }

    pub fn reference_remove(
        &mut self,
        session: &SessionInfo,
        seq: i64,
        kind: ReferenceKind,
        locator: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, seq)?;

        let changed = tx
            .execute(
                "DELETE FROM external_references WHERE task_id=?1 AND kind=?2 AND locator=?3",
                params![cur.task_id, kind.as_str(), locator.trim()],
            )
            .map_err(map_sql_err)?;
        if changed == 0 {
            return Err(PtError::not_found(format!(
                "reference '{}' not found on {}",
                locator.trim(),
                cur.handle()
            )));
        }
        let payload = serde_json::json!({ "kind": kind.as_str(), "locator": locator.trim() });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "task",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(seq),
            None,
            "reference_remove",
            None,
            Some(&payload),
        )?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some("reference removed".into()),
            replayed: false,
        })
    }

    pub fn evidence_record(
        &mut self,
        session: &SessionInfo,
        input: &NewEvidenceReceipt,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        let locator = input.locator.trim();
        if locator.is_empty() {
            return Err(PtError::invalid("evidence locator must not be empty"));
        }
        let digest = match &input.digest {
            Some(d) => Some(validate_sha256(d)?),
            None => None,
        };
        let subject_commit = match &input.subject_commit {
            Some(c) => Some(normalize_commit_oid(c)?),
            None => None,
        };
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;
        let cur = load_task_core(&tx, input.seq)?;

        let receipt_id = new_uuid_v7();
        let scheme = locator_scheme(locator);
        let scope_json =
            serde_json::to_string(&input.declared_scope).unwrap_or_else(|_| "[]".into());
        let meta_json = input.metadata.as_ref().map(|m| m.to_string());
        let outcome_str = match input.outcome {
            EvidenceOutcome::Pass => "pass",
            EvidenceOutcome::Fail => "fail",
            EvidenceOutcome::Recorded => "recorded",
        };
        let authority_str = match input.authority {
            EvidenceAuthority::TrustedCi => "trusted_ci",
            EvidenceAuthority::HumanAttestation => "human_attestation",
            EvidenceAuthority::AgentReport => "agent_report",
            EvidenceAuthority::ExternalObservation => "external_observation",
        };

        tx.execute(
            "INSERT INTO evidence_receipts (
                receipt_id, task_id, gate_name, scheme, locator, digest,
                subject_commit, declared_scope_json, outcome, authority, metadata_json, recorded_at,work_proof_epoch,work_proof_digest
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,(SELECT proof_epoch FROM work_items JOIN task_work_bindings USING(work_uid) WHERE task_id=?2),(SELECT proof_digest FROM work_items JOIN task_work_bindings USING(work_uid) WHERE task_id=?2))",
            params![
                receipt_id,
                cur.task_id,
                input.gate_name,
                scheme,
                locator,
                digest,
                subject_commit,
                scope_json,
                outcome_str,
                authority_str,
                meta_json,
                now
            ],
        )
        .map_err(map_sql_err)?;

        let payload = serde_json::json!({
            "receipt_id": receipt_id,
            "locator": locator,
            "subject_commit": subject_commit,
            "outcome": outcome_str,
        });
        let event_id = append_event(
            &tx,
            &now,
            &session.actor,
            "evidence",
            Some(cur.task_id),
            Some(&cur.plan_slug),
            Some(input.seq),
            input.gate_name.as_deref(),
            "record",
            None,
            Some(&payload),
        )?;
        tx.commit().map_err(map_sql_err)?;
        Ok(MutationReceipt {
            event_id,
            seq: Some(input.seq),
            handle: Some(cur.handle()),
            revision: None,
            claim_epoch: None,
            plan: Some(cur.plan_slug),
            detail: Some(receipt_id),
            replayed: false,
        })
    }

    pub fn history_quarantine(
        &mut self,
        session: &SessionInfo,
        event_ids: &[i64],
        why: &str,
    ) -> PtResult<MutationReceipt> {
        self.ensure_writable()?;
        if event_ids.is_empty() {
            return Err(PtError::invalid(
                "provide at least one event ID to quarantine",
            ));
        }
        let clean_why = why.trim();
        if clean_why.is_empty() {
            return Err(PtError::invalid(
                "quarantining events requires a non-empty --why reason",
            ));
        }
        let now = now_rfc3339();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        upsert_session(&tx, session, &now)?;

        for &eid in event_ids {
            let exists: bool = tx
                .prepare_cached("SELECT 1 FROM events WHERE event_id=?1")
                .map_err(map_sql_err)?
                .query_row([eid], |_| Ok(true))
                .optional()
                .map_err(map_sql_err)?
                .unwrap_or(false);
            if !exists {
                return Err(PtError::not_found(format!("event @{eid} not found")));
            }
        }

        let payload = serde_json::json!({ "quarantined": event_ids });
        tx.execute(
            "INSERT INTO events (at, actor, entity, kind, why, payload) VALUES (?1,?2,'history','quarantine_event',?3,?4)",
            params![now, session.actor, clean_why, payload.to_string()],
        )
        .map_err(map_sql_err)?;
        let recovery_id = tx.last_insert_rowid();

        for &eid in event_ids {
            tx.execute(
                "INSERT OR IGNORE INTO event_quarantines (event_id, recovery_event_id) VALUES (?1, ?2)",
                params![eid, recovery_id],
            )
            .map_err(map_sql_err)?;
        }

        // Quarantine changes the canonical event sequence -> rebuild commitments & FTS atomically
        rebuild_commitments(&tx)?;
        rebuild_fts(&tx)?;
        tx.commit().map_err(map_sql_err)?;

        Ok(MutationReceipt {
            event_id: recovery_id,
            seq: None,
            handle: None,
            revision: None,
            claim_epoch: None,
            plan: None,
            detail: Some(format!("quarantined {} event(s)", event_ids.len())),
            replayed: false,
        })
    }
}

// ============================================================================
// Internal transaction helpers
// ============================================================================

pub(crate) struct TaskCore {
    pub task_id: i64,
    pub seq: i64,
    pub plan_id: i64,
    pub plan_slug: String,
    pub parent_id: Option<i64>,
    pub title: String,
    pub intent: String,
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub priority: Priority,
}

impl TaskCore {
    pub fn handle(&self) -> String {
        self.kind.format_handle(self.seq)
    }
}

pub(crate) fn load_task_core(conn: &Connection, seq: i64) -> PtResult<TaskCore> {
    let row = conn
        .prepare_cached(
            "SELECT t.task_id, t.seq, t.plan_id, p.slug, t.parent_id, t.title, t.intent, t.kind, t.status, t.priority
             FROM tasks t JOIN plans p ON p.plan_id = t.plan_id
             WHERE t.seq = ?1",
        )
        .map_err(map_sql_err)?
        .query_row([seq], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
            ))
        })
        .optional()
        .map_err(map_sql_err)?
        .ok_or_else(|| PtError::not_found(format!("task #{seq} not found")))?;

    Ok(TaskCore {
        task_id: row.0,
        seq: row.1,
        plan_id: row.2,
        plan_slug: row.3,
        parent_id: row.4,
        title: row.5,
        intent: row.6,
        kind: TaskKind::parse_any(&row.7)?,
        status: TaskStatus::parse(&row.8)?,
        priority: Priority::parse(&row.9)?,
    })
}

pub(crate) fn upsert_session(conn: &Connection, s: &SessionInfo, now: &str) -> PtResult<()> {
    conn.prepare_cached(
        "INSERT INTO sessions (session_key, actor, harness, provider, model, reasoning_effort, source, first_seen_at, last_seen_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8)
         ON CONFLICT(session_key) DO UPDATE SET
            actor = excluded.actor,
            harness = COALESCE(excluded.harness, sessions.harness),
            provider = COALESCE(excluded.provider, sessions.provider),
            model = COALESCE(excluded.model, sessions.model),
            reasoning_effort = COALESCE(excluded.reasoning_effort, sessions.reasoning_effort),
            source = excluded.source,
            last_seen_at = excluded.last_seen_at",
    )
    .map_err(map_sql_err)?
    .execute(params![
        s.session_key,
        s.actor,
        s.harness,
        s.provider,
        s.model,
        s.reasoning_effort,
        s.source.as_str(),
        now,
    ])
    .map_err(map_sql_err)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn append_event(
    conn: &Connection,
    at: &str,
    actor: &str,
    entity: &str,
    entity_id: Option<i64>,
    entity_plan: Option<&str>,
    entity_seq: Option<i64>,
    gate_name: Option<&str>,
    kind: &str,
    why: Option<&str>,
    payload: Option<&serde_json::Value>,
) -> PtResult<i64> {
    let payload_str = payload.map(|p| p.to_string());
    conn.prepare_cached(
        "INSERT INTO events (at, actor, entity, entity_id, entity_plan, entity_seq, gate_name, kind, why, payload)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
    )
    .map_err(map_sql_err)?
    .execute(params![
        at,
        actor,
        entity,
        entity_id,
        entity_plan,
        entity_seq,
        gate_name,
        kind,
        why,
        payload_str
    ])
    .map_err(map_sql_err)?;
    let event_id = conn.last_insert_rowid();

    append_commitment_row(
        conn,
        event_id,
        at,
        actor,
        entity,
        entity_seq,
        kind,
        why,
        payload_str.as_deref(),
    )?;

    if let (Some(seq), Some(w)) = (entity_seq, why)
        && !w.trim().is_empty()
    {
        conn.prepare_cached(
            "INSERT INTO event_fts(rowid, task_seq, event_id, rationale) VALUES (?1,?2,?3,?4)",
        )
        .map_err(map_sql_err)?
        .execute(params![event_id, seq, event_id, w])
        .map_err(map_sql_err)?;
    }

    Ok(event_id)
}

fn check_idempotency(
    conn: &Connection,
    request_id: &str,
    request_digest: &str,
) -> PtResult<Option<MutationReceipt>> {
    let row: Option<(String, String)> = conn
        .prepare_cached(
            "SELECT request_digest, receipt_json FROM mutation_requests WHERE request_id=?1",
        )
        .map_err(map_sql_err)?
        .query_row([request_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sql_err)?;
    let Some((stored_digest, receipt_json)) = row else {
        return Ok(None);
    };
    if stored_digest != request_digest {
        return Err(PtError::conflict(format!(
            "request_id '{request_id}' was already committed with different parameters"
        )));
    }
    let receipt: MutationReceipt = serde_json::from_str(&receipt_json)?;
    Ok(Some(receipt))
}

fn record_idempotency(
    conn: &Connection,
    request_id: &str,
    request_digest: &str,
    receipt: &MutationReceipt,
    now: &str,
) -> PtResult<()> {
    conn.prepare_cached(
        "INSERT INTO mutation_requests (request_id, request_digest, receipt_json, committed_at)
         VALUES (?1,?2,?3,?4)",
    )
    .map_err(map_sql_err)?
    .execute(params![
        request_id,
        request_digest,
        serde_json::to_string(receipt)?,
        now
    ])
    .map_err(map_sql_err)?;
    Ok(())
}

fn resolve_target_plan(
    conn: &Connection,
    explicit: Option<&str>,
    parent_plan_id: Option<i64>,
) -> PtResult<(i64, String)> {
    if let Some(slug) = explicit {
        let id: i64 = conn
            .prepare_cached("SELECT plan_id FROM plans WHERE slug=?1")
            .map_err(map_sql_err)?
            .query_row([slug], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| {
                PtError::not_found(format!("plan '{slug}' not found")).with_hint(format!(
                    "create it with `papertiger plan add {slug} \"<title>\"`"
                ))
            })?;
        return Ok((id, slug.to_owned()));
    }
    if let Some(pid) = parent_plan_id {
        let slug: String = conn
            .prepare_cached("SELECT slug FROM plans WHERE plan_id=?1")
            .map_err(map_sql_err)?
            .query_row([pid], |r| r.get(0))
            .map_err(map_sql_err)?;
        return Ok((pid, slug));
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT plan_id, slug FROM plans WHERE status='active' ORDER BY plan_id ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .map_err(map_sql_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(map_sql_err)?;
    match rows.as_slice() {
        [(id, slug)] => Ok((*id, slug.clone())),
        [] => Err(
            PtError::invalid_state("no active plan exists in this authority")
                .with_hint("create one with `papertiger plan add <slug> \"<title>\"`"),
        ),
        many => {
            let names: Vec<&str> = many.iter().map(|(_, s)| s.as_str()).collect();
            Err(PtError::invalid(format!(
                "multiple active plans exist ({}); specify `--plan <slug>`",
                names.join(", ")
            )))
        }
    }
}

fn check_expected_revision(conn: &Connection, task_id: i64, expected: Option<i64>) -> PtResult<()> {
    let Some(exp) = expected else {
        return Ok(());
    };
    let actual: i64 = conn
        .prepare_cached("SELECT revision FROM task_summary WHERE task_id=?1")
        .map_err(map_sql_err)?
        .query_row([task_id], |r| r.get(0))
        .optional()
        .map_err(map_sql_err)?
        .unwrap_or(1);
    if actual != exp {
        return Err(PtError::stale(format!(
            "stale revision: expected rev {exp}, current rev is {actual}"
        ))
        .with_hint("re-read the task with `papertiger show` and retry"));
    }
    Ok(())
}

pub(crate) fn bump_revision(conn: &Connection, task_id: i64) -> PtResult<i64> {
    conn.prepare_cached("UPDATE task_summary SET revision = revision + 1 WHERE task_id=?1")
        .map_err(map_sql_err)?
        .execute([task_id])
        .map_err(map_sql_err)?;
    let rev: i64 = conn
        .prepare_cached("SELECT revision FROM task_summary WHERE task_id=?1")
        .map_err(map_sql_err)?
        .query_row([task_id], |r| r.get(0))
        .map_err(map_sql_err)?;
    Ok(rev)
}

fn would_cycle_parent(conn: &Connection, task_id: i64, proposed_parent: i64) -> PtResult<bool> {
    let mut cur = Some(proposed_parent);
    let mut hops = 0usize;
    while let Some(id) = cur {
        if id == task_id {
            return Ok(true);
        }
        hops += 1;
        if hops > 512 {
            return Ok(true);
        }
        cur = conn
            .prepare_cached("SELECT parent_id FROM tasks WHERE task_id=?1")
            .map_err(map_sql_err)?
            .query_row([id], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?
            .flatten();
    }
    Ok(false)
}

fn would_cycle_replacement(conn: &Connection, task_id: i64, proposed_rep: i64) -> PtResult<bool> {
    let mut cur = Some(proposed_rep);
    let mut hops = 0usize;
    while let Some(id) = cur {
        if id == task_id {
            return Ok(true);
        }
        hops += 1;
        if hops > 64 {
            return Ok(true);
        }
        cur = conn
            .prepare_cached("SELECT replacement_task_id FROM tasks WHERE task_id=?1")
            .map_err(map_sql_err)?
            .query_row([id], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?
            .flatten();
    }
    Ok(false)
}

fn would_cycle_dep(conn: &Connection, task_id: i64, depends_on: i64) -> PtResult<bool> {
    // Adding edge task_id -> depends_on creates a cycle iff task_id is reachable from depends_on.
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(depends_on);
    visited.insert(depends_on);
    while let Some(u) = queue.pop_front() {
        let mut stmt = conn
            .prepare_cached("SELECT depends_on FROM deps WHERE task_id=?1")
            .map_err(map_sql_err)?;
        let nexts = stmt
            .query_map([u], |r| r.get::<_, i64>(0))
            .map_err(map_sql_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?;
        for v in nexts {
            if v == task_id {
                return Ok(true);
            }
            if visited.insert(v) {
                queue.push_back(v);
            }
        }
    }
    Ok(false)
}

fn collect_descendant_ids(conn: &Connection, root_id: i64) -> PtResult<HashSet<i64>> {
    let mut out = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(root_id);
    while let Some(u) = queue.pop_front() {
        let mut stmt = conn
            .prepare_cached("SELECT task_id FROM tasks WHERE parent_id=?1")
            .map_err(map_sql_err)?;
        let kids = stmt
            .query_map([u], |r| r.get::<_, i64>(0))
            .map_err(map_sql_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?;
        for k in kids {
            if out.insert(k) {
                queue.push_back(k);
            }
        }
    }
    Ok(out)
}

fn direct_deps_of(conn: &Connection, task_id: i64) -> PtResult<Vec<i64>> {
    let mut stmt = conn
        .prepare_cached("SELECT depends_on FROM deps WHERE task_id=?1")
        .map_err(map_sql_err)?;
    let res = stmt
        .query_map([task_id], |r| r.get::<_, i64>(0))
        .map_err(map_sql_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(map_sql_err)?;
    Ok(res)
}

fn require_no_work_holds(conn: &Connection, tid: i64) -> PtResult<()> {
    let held = conn
        .prepare_cached("SELECT work_blockers>0 FROM task_summary WHERE task_id=?1")
        .map_err(map_sql_err)?
        .query_row([tid], |r| r.get::<_, bool>(0))
        .map_err(map_sql_err)?;
    if held {
        return Err(PtError::conflict(
            "work held for remote review; inspect conflicts and sync",
        ));
    }
    Ok(())
}

/// Collect exact local neighborhood whose readiness / open_deps / immediate_unlocks may change
/// when `task_id` changes status or retirement replacement.
pub(crate) fn neighborhood_for_status_change(
    conn: &Connection,
    task_id: i64,
    parent_id: Option<i64>,
) -> PtResult<BTreeSet<i64>> {
    let mut affected = BTreeSet::new();
    affected.insert(task_id);
    if let Some(pid) = parent_id {
        affected.insert(pid);
    }
    // Tasks that retired into `task_id` (reverse replacement chain)
    let mut targets = vec![task_id];
    let mut q = VecDeque::from([task_id]);
    let mut seen_rep = HashSet::from([task_id]);
    while let Some(t) = q.pop_front() {
        let mut stmt = conn
            .prepare_cached("SELECT task_id FROM tasks WHERE replacement_task_id=?1")
            .map_err(map_sql_err)?;
        let prevs = stmt
            .query_map([t], |r| r.get::<_, i64>(0))
            .map_err(map_sql_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?;
        for p in prevs {
            if seen_rep.insert(p) {
                targets.push(p);
                q.push_back(p);
            }
        }
    }

    // Dependents of any target + their own dependencies (for immediate_unlocks accuracy)
    let mut dependents = Vec::new();
    for t in &targets {
        let mut stmt = conn
            .prepare_cached("SELECT task_id FROM deps WHERE depends_on=?1")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([t], |r| r.get::<_, i64>(0))
            .map_err(map_sql_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?;
        for d in rows {
            affected.insert(d);
            dependents.push(d);
        }
    }
    for d in direct_deps_of(conn, task_id)? {
        affected.insert(d);
    }
    for dep_task in dependents {
        for other_dep in direct_deps_of(conn, dep_task)? {
            affected.insert(other_dep);
        }
    }
    Ok(affected)
}

fn is_task_settled(conn: &Connection, mut task_id: i64) -> PtResult<bool> {
    for _ in 0..32 {
        let row: Option<(String, Option<i64>, bool)> = conn
            .prepare_cached(
                "SELECT status,replacement_task_id,EXISTS(
                SELECT 1 FROM task_work_bindings JOIN work_items USING(work_uid)
                WHERE task_id=?1 AND hold_count>0) FROM tasks WHERE task_id=?1",
            )
            .map_err(map_sql_err)?
            .query_row([task_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
            .map_err(map_sql_err)?;
        let Some((status_s, rep, false)) = row else {
            return Ok(false);
        };
        match TaskStatus::parse(&status_s)? {
            TaskStatus::Done => return Ok(true),
            TaskStatus::Retired => match rep {
                Some(r) => task_id = r,
                None => return Ok(true),
            },
            TaskStatus::Proposed | TaskStatus::InProgress | TaskStatus::Rejected => {
                return Ok(false);
            }
        }
    }
    Ok(false)
}

/// Incrementally recompute `task_summary` for `affected_tasks`, `task_fts` for `fts_tasks`,
/// and `plan_summary` for all touched `plan_ids` (plus plans of affected tasks).
pub(crate) fn refresh_tasks_and_plans(
    conn: &Connection,
    affected_tasks: &BTreeSet<i64>,
    extra_plan_ids: &[i64],
    fts_tasks: &[i64],
) -> PtResult<()> {
    let mut plan_ids: BTreeSet<i64> = extra_plan_ids.iter().copied().collect();

    // Pass 1: update counts and readiness for every affected task
    for &tid in affected_tasks {
        let row = conn
            .prepare_cached(
                "SELECT plan_id,seq,status,priority,pickup_session,coalesce((SELECT hold_count FROM task_work_bindings JOIN work_items USING(work_uid) WHERE task_id=?1),0) FROM tasks WHERE task_id=?1",
            )
            .map_err(map_sql_err)?
            .query_row([tid], |r| {
                Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?,r.get::<_,i64>(5)?))
            })
            .optional()
            .map_err(map_sql_err)?;
        let Some((plan_id, seq, status_s, prio_s, pickup_session, work_blockers)) = row else {
            continue;
        };
        plan_ids.insert(plan_id);
        let status = TaskStatus::parse(&status_s)?;
        let priority = Priority::parse(&prio_s)?;

        let (total_children, open_children): (i64, i64) = conn
            .prepare_cached(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN status IN ('proposed','in_progress') THEN 1 ELSE 0 END), 0)
                 FROM tasks WHERE parent_id=?1",
            )
            .map_err(map_sql_err)?
            .query_row([tid], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(map_sql_err)?;

        let mut open_deps = 0i64;
        for dep_id in direct_deps_of(conn, tid)? {
            if !is_task_settled(conn, dep_id)? {
                open_deps += 1;
            }
        }

        let (open_gates, external_blockers): (i64, i64) = conn
            .prepare_cached(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN kind='external' THEN 1 ELSE 0 END), 0)
                 FROM gates WHERE task_id=?1 AND status='open'",
            )
            .map_err(map_sql_err)?
            .query_row([tid], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(map_sql_err)?;

        let readiness = if status.is_terminal() {
            3
        } else if open_children > 0 {
            2
        } else if open_deps > 0 || external_blockers > 0 || work_blockers > 0 {
            1
        } else {
            0
        };

        let last_event_id: Option<i64> = conn
            .prepare_cached("SELECT MAX(event_id) FROM canonical_events WHERE entity_seq=?1")
            .map_err(map_sql_err)?
            .query_row([seq], |r| r.get(0))
            .map_err(map_sql_err)?;
        let last_note_id: Option<i64> = conn
            .prepare_cached(
                "SELECT MAX(event_id) FROM canonical_events WHERE entity_seq=?1 AND kind='note'",
            )
            .map_err(map_sql_err)?
            .query_row([seq], |r| r.get(0))
            .map_err(map_sql_err)?;
        let last_structural_id: Option<i64> = conn
            .prepare_cached(
                "SELECT MAX(event_id) FROM canonical_events WHERE entity_seq=?1 AND kind <> 'note'",
            )
            .map_err(map_sql_err)?
            .query_row([seq], |r| r.get(0))
            .map_err(map_sql_err)?;

        conn.prepare_cached(
            "INSERT INTO task_summary (
                task_id, plan_id, seq, revision, last_event_id, last_note_id,
                last_structural_event_id, open_children, total_children, open_deps,
                external_blockers, open_gates, immediate_unlocks, readiness,
                priority_rank, claim_session, claim_expires_at, claim_epoch,work_blockers
             ) VALUES (?1,?2,?3,1,?4,?5,?6,?7,?8,?9,?10,?11,0,?12,?13,?14,NULL,0,?15)
             ON CONFLICT(task_id) DO UPDATE SET
                plan_id = excluded.plan_id,
                last_event_id = excluded.last_event_id,
                last_note_id = excluded.last_note_id,
                last_structural_event_id = excluded.last_structural_event_id,
                open_children = excluded.open_children,
                total_children = excluded.total_children,
                open_deps = excluded.open_deps,
                external_blockers = excluded.external_blockers,
                open_gates = excluded.open_gates,
                work_blockers=excluded.work_blockers,readiness = excluded.readiness,
                priority_rank = excluded.priority_rank",
        )
        .map_err(map_sql_err)?
        .execute(params![
            tid,
            plan_id,
            seq,
            last_event_id,
            last_note_id,
            last_structural_id,
            open_children,
            total_children,
            open_deps,
            external_blockers,
            open_gates,
            readiness,
            priority.rank(),
            pickup_session,
            work_blockers,
        ])
        .map_err(map_sql_err)?;
    }

    // Pass 2: recompute immediate_unlocks for every affected task (now that dependents' open_deps are updated)
    for &tid in affected_tasks {
        let unlocks: i64 = if is_task_settled(conn, tid)? {
            0
        } else {
            conn.prepare_cached(
                "SELECT COUNT(*) FROM deps d
                 JOIN tasks dt ON dt.task_id = d.task_id
                 JOIN task_summary ts ON ts.task_id = d.task_id
                 WHERE d.depends_on = ?1
                   AND dt.status IN ('proposed','in_progress')
                   AND ts.open_children = 0
                   AND ts.external_blockers = 0 AND ts.work_blockers=0
                   AND ts.open_deps = 1",
            )
            .map_err(map_sql_err)?
            .query_row([tid], |r| r.get(0))
            .map_err(map_sql_err)?
        };
        conn.prepare_cached("UPDATE task_summary SET immediate_unlocks=?1 WHERE task_id=?2")
            .map_err(map_sql_err)?
            .execute(params![unlocks, tid])
            .map_err(map_sql_err)?;
    }

    // Pass 3: refresh task_fts for modified content
    for &tid in fts_tasks {
        refresh_task_fts(conn, tid)?;
    }

    // Pass 4: refresh plan_summary for every touched plan via one indexed GROUP BY query
    for pid in plan_ids {
        refresh_plan_summary(conn, pid)?;
    }
    Ok(())
}

pub(crate) fn refresh_task_fts(conn: &Connection, task_id: i64) -> PtResult<()> {
    conn.prepare_cached("DELETE FROM task_fts WHERE rowid=?1")
        .map_err(map_sql_err)?
        .execute([task_id])
        .map_err(map_sql_err)?;
    let row: Option<(String, String, Option<String>)> = conn
        .prepare_cached("SELECT title, intent, result FROM tasks WHERE task_id=?1")
        .map_err(map_sql_err)?
        .query_row([task_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .map_err(map_sql_err)?;
    let Some((title, intent, result)) = row else {
        return Ok(());
    };
    let result = result.unwrap_or_default();
    let tags: String = {
        let mut stmt = conn
            .prepare_cached("SELECT tag FROM task_tags WHERE task_id=?1 ORDER BY tag")
            .map_err(map_sql_err)?;
        stmt.query_map([task_id], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?
            .join(" ")
    };
    let combined = format!("{title} {tags} {intent} {result}");
    let identifiers = tokenize_engineering(&combined).join(" ");
    conn.prepare_cached(
        "INSERT INTO task_fts(rowid, title, identifiers, tags, intent, result) VALUES (?1,?2,?3,?4,?5,?6)",
    )
    .map_err(map_sql_err)?
    .execute(params![task_id, title, identifiers, tags, intent, result])
    .map_err(map_sql_err)?;
    Ok(())
}

fn refresh_plan_summary(conn: &Connection, plan_id: i64) -> PtResult<()> {
    let mut proposed = 0i64;
    let mut in_progress = 0i64;
    let mut done = 0i64;
    let mut retired = 0i64;
    let mut rejected = 0i64;
    let mut ready = 0i64;
    let mut open_by_kind = BTreeMap::<String, i64>::new();

    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT t.status, t.kind, ts.readiness, COUNT(*)
                 FROM tasks t
                 JOIN task_summary ts ON ts.task_id = t.task_id
                 WHERE t.plan_id = ?1
                 GROUP BY t.status, t.kind, ts.readiness",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([plan_id]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let status: String = r.get(0).map_err(map_sql_err)?;
            let kind: String = r.get(1).map_err(map_sql_err)?;
            let readiness: i64 = r.get(2).map_err(map_sql_err)?;
            let count: i64 = r.get(3).map_err(map_sql_err)?;
            match status.as_str() {
                "proposed" => {
                    proposed += count;
                    *open_by_kind.entry(kind).or_default() += count;
                    if readiness == 0 {
                        ready += count;
                    }
                }
                "in_progress" => {
                    in_progress += count;
                    *open_by_kind.entry(kind).or_default() += count;
                }
                "done" => done += count,
                "retired" => retired += count,
                "rejected" => rejected += count,
                _ => {}
            }
        }
    }

    let by_kind_json = serde_json::to_string(&open_by_kind).unwrap_or_else(|_| "{}".into());
    conn.prepare_cached(
        "INSERT INTO plan_summary (plan_id, proposed, in_progress, done, retired, rejected, ready_count, open_by_kind_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
         ON CONFLICT(plan_id) DO UPDATE SET
            proposed = excluded.proposed,
            in_progress = excluded.in_progress,
            done = excluded.done,
            retired = excluded.retired,
            rejected = excluded.rejected,
            ready_count = excluded.ready_count,
            open_by_kind_json = excluded.open_by_kind_json",
    )
    .map_err(map_sql_err)?
    .execute(params![
        plan_id,
        proposed,
        in_progress,
        done,
        retired,
        rejected,
        ready,
        by_kind_json
    ])
    .map_err(map_sql_err)?;
    Ok(())
}

pub(crate) fn add_task_in(
    tx: &Connection,
    session: &SessionInfo,
    input: &NewTask,
) -> PtResult<MutationReceipt> {
    let title = validate_title(&input.title)?;
    if input.kind == TaskKind::Work {
        return Err(PtError::invalid(
            "legacy kind 'work' cannot be assigned to new tasks",
        ));
    }
    let mut clean_tags = Vec::with_capacity(input.tags.len());
    for t in &input.tags {
        clean_tags.push(validate_tag(t)?);
    }

    let req_digest = input.request_id.as_ref().map(|_| {
        sha256_hex(
            serde_json::json!({
                "op": "task_add",
                "plan": input.plan,
                "parent": input.parent_seq,
                "title": title,
                "intent": input.intent,
                "kind": input.kind.as_str(),
                "priority": input.priority.as_str(),
                "tags": clean_tags,
                "needs": input.needs_seqs,
            })
            .to_string()
            .as_bytes(),
        )
    });

    let now = now_rfc3339();
    if let (Some(rid), Some(dig)) = (&input.request_id, &req_digest)
        && let Some(mut receipt) = check_idempotency(tx, rid, dig)?
    {
        receipt.replayed = true;
        return Ok(receipt);
    }

    upsert_session(tx, session, &now)?;

    // Resolve parent & plan
    let (parent_id, parent_plan_id) = match input.parent_seq {
        Some(pseq) => {
            let (pid, plid): (i64, i64) = tx
                .prepare_cached("SELECT task_id, plan_id FROM tasks WHERE seq=?1")
                .map_err(map_sql_err)?
                .query_row([pseq], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| PtError::not_found(format!("parent task #{pseq} not found")))?;
            (Some(pid), Some(plid))
        }
        None => (None, None),
    };

    let (plan_id, plan_slug) = resolve_target_plan(tx, input.plan.as_deref(), parent_plan_id)?;

    // Resolve dependency IDs
    let mut dep_ids = Vec::with_capacity(input.needs_seqs.len());
    for &dseq in &input.needs_seqs {
        let did: i64 = tx
            .prepare_cached("SELECT task_id FROM tasks WHERE seq=?1")
            .map_err(map_sql_err)?
            .query_row([dseq], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| PtError::not_found(format!("dependency task #{dseq} not found")))?;
        dep_ids.push(did);
    }

    let seq: i64 = tx
        .prepare_cached("SELECT COALESCE(MAX(seq), 0) + 1 FROM tasks")
        .map_err(map_sql_err)?
        .query_row([], |r| r.get(0))
        .map_err(map_sql_err)?;

    tx.execute(
            "INSERT INTO tasks (seq, plan_id, parent_id, title, intent, kind, status, priority, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,'proposed',?7,?8,?8)",
            params![
                seq,
                plan_id,
                parent_id,
                title,
                input.intent.trim(),
                input.kind.as_str(),
                input.priority.as_str(),
                now
            ],
        )
        .map_err(map_sql_err)?;
    let task_id = tx.last_insert_rowid();

    for tag in &clean_tags {
        tx.execute(
            "INSERT OR IGNORE INTO task_tags (task_id, tag) VALUES (?1, ?2)",
            params![task_id, tag],
        )
        .map_err(map_sql_err)?;
    }

    for &did in &dep_ids {
        tx.execute(
            "INSERT OR IGNORE INTO deps (task_id, depends_on) VALUES (?1, ?2)",
            params![task_id, did],
        )
        .map_err(map_sql_err)?;
    }

    let payload = serde_json::json!({
        "title": title,
        "kind": input.kind.as_str(),
        "priority": input.priority.as_str(),
        "parent": input.parent_seq,
        "tags": clean_tags,
        "needs": input.needs_seqs,
    });
    let event_id = append_event(
        tx,
        &now,
        &session.actor,
        "task",
        Some(task_id),
        Some(&plan_slug),
        Some(seq),
        None,
        "create",
        None,
        Some(&payload),
    )?;

    let mut affected = BTreeSet::new();
    affected.insert(task_id);
    if let Some(pid) = parent_id {
        affected.insert(pid);
    }
    for &did in &dep_ids {
        affected.insert(did);
    }
    refresh_tasks_and_plans(tx, &affected, &[plan_id], &[task_id])?;

    let receipt = MutationReceipt {
        event_id,
        seq: Some(seq),
        handle: Some(input.kind.format_handle(seq)),
        revision: Some(1),
        claim_epoch: None,
        plan: Some(plan_slug),
        detail: Some(title),
        replayed: false,
    };
    if let (Some(rid), Some(dig)) = (&input.request_id, &req_digest) {
        record_idempotency(tx, rid, dig, &receipt, &now)?;
    }
    Ok(receipt)
}
