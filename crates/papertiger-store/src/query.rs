//! Fast indexed read queries, subtree-bounded briefs, inbox attention routing,
//! 4-judgment evidence verification, integrity audits, online backups, and JSON export/import.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use papertiger_core::{
    CommitAssociation, CompactTask, EventRecord, EvidenceApplicability, EvidenceAuthority,
    EvidenceIntegrity, EvidenceJudgment, EvidenceOutcome, ExternalReference, Gate, GateKind,
    GateStatus, InboxItem, InboxSnapshot, OrientSnapshot, Plan, PlanStatus, PlanSummary, Priority,
    PtError, PtResult, ReferenceKind, SubtreeBrief, Task, TaskDetail, TaskKind, TaskRef,
    TaskStatus, chain_commitment, hash_file_sha256,
};
use rusqlite::{Connection, OptionalExtension, backup::Backup, params};
use serde::{Deserialize, Serialize};

use crate::mutate::locator_scheme;
use crate::schema::{
    canonical_event_bytes, rebuild_all_projections, rebuild_commitments, rebuild_fts,
};
use crate::{Store, map_sql_err, write_guard};

/// Read-only Git inspection hook injected by `papertiger-ops` from `papertiger-git`
/// so `papertiger-store` never shells out or depends on Git directly.
pub trait EvidenceGitInspector {
    fn current_head(&self) -> Option<String> {
        None
    }
    fn commit_exists(&self, _oid: &str) -> Option<bool> {
        None
    }
    fn changed_paths_since(&self, _base_commit: &str) -> Option<Vec<String>> {
        None
    }
}

pub struct NoopGitInspector;
impl EvidenceGitInspector for NoopGitInspector {}

#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    pub plan: Option<String>,
    pub all_plans: bool,
    pub status: Option<ListStatusFilter>,
    pub kind: Option<TaskKind>,
    pub priority: Option<Priority>,
    pub tag: Option<String>,
    pub parent_seq: Option<i64>,
    pub ready_only: bool,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListStatusFilter {
    Unfinished,
    Exact(TaskStatus),
}

impl ListStatusFilter {
    pub fn parse(s: &str) -> PtResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "unfinished" | "open_all" => Ok(Self::Unfinished),
            other => Ok(Self::Exact(TaskStatus::parse(other)?)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_title: Option<String>,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub items: Vec<CompactTask>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusSnapshot {
    pub head_event_id: i64,
    pub active: Vec<CompactTask>,
    pub ready: Vec<CompactTask>,
    pub blocked: Vec<CompactTask>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeNode {
    pub depth: usize,
    pub task: CompactTask,
}

#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    pub task_seq: Option<i64>,
    pub plan: Option<String>,
    pub kind: Option<String>,
    pub before_event_id: Option<i64>,
    pub since_event_id: Option<i64>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogPage {
    pub events: Vec<EventRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsageRow {
    pub model: String,
    pub harness: String,
    pub sessions: usize,
    pub last_seen_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsReport {
    pub plans: usize,
    pub tasks_total: usize,
    pub tasks_proposed: usize,
    pub tasks_in_progress: usize,
    pub tasks_done: usize,
    pub tasks_retired: usize,
    pub tasks_rejected: usize,
    pub canonical_events: usize,
    pub quarantined_events: usize,
    pub open_gates: usize,
    pub commits: usize,
    pub shared_work_items: usize,
    pub open_conflicts: usize,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub models: Vec<ModelUsageRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditFinding {
    pub severity: String,
    pub check: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    pub ok: bool,
    pub head_event_id: i64,
    pub head_digest: String,
    pub deep_checked: bool,
    pub findings: Vec<AuditFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupReceipt {
    pub schema_version: i64,
    pub commitment_available: bool,
    pub destination: String,
    pub bytes: u64,
    pub sha256: String,
    pub head_event_id: i64,
    pub head_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReceipt {
    pub plans: usize,
    pub tasks: usize,
    pub events: usize,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

impl Store {
    /// O(1) indexed head event + chained SHA-256 commitment digest.
    pub fn head_commitment(&self) -> PtResult<(i64, String)> {
        read_head(&self.conn)
    }
    pub fn list_plans(&self) -> PtResult<Vec<Plan>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT plan_id, slug, title, intent, status, created_at, updated_at
                 FROM plans ORDER BY plan_id ASC",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let status_s: String = r.get(4).map_err(map_sql_err)?;
            out.push(Plan {
                plan_id: r.get(0).map_err(map_sql_err)?,
                slug: r.get(1).map_err(map_sql_err)?,
                title: r.get(2).map_err(map_sql_err)?,
                intent: r.get(3).map_err(map_sql_err)?,
                status: PlanStatus::parse(&status_s)?,
                created_at: r.get(5).map_err(map_sql_err)?,
                updated_at: r.get(6).map_err(map_sql_err)?,
            });
        }
        Ok(out)
    }

    pub fn plan_summaries(&self) -> PtResult<Vec<PlanSummary>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT p.slug, p.title, p.status,
                        COALESCE(ps.proposed, 0), COALESCE(ps.in_progress, 0),
                        COALESCE(ps.done, 0), COALESCE(ps.retired, 0),
                        COALESCE(ps.rejected, 0), COALESCE(ps.ready_count, 0),
                        COALESCE(ps.open_by_kind_json, '{}')
                 FROM plans p
                 LEFT JOIN plan_summary ps ON ps.plan_id = p.plan_id
                 ORDER BY CASE p.status WHEN 'active' THEN 0 WHEN 'paused' THEN 1 ELSE 2 END, p.plan_id ASC",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let status_s: String = r.get(2).map_err(map_sql_err)?;
            let by_kind_json: String = r.get(9).map_err(map_sql_err)?;
            let open_by_kind: BTreeMap<String, usize> =
                serde_json::from_str(&by_kind_json).unwrap_or_default();
            out.push(PlanSummary {
                slug: r.get(0).map_err(map_sql_err)?,
                title: r.get(1).map_err(map_sql_err)?,
                status: PlanStatus::parse(&status_s)?,
                proposed: r.get::<_, i64>(3).map_err(map_sql_err)?.max(0) as usize,
                in_progress: r.get::<_, i64>(4).map_err(map_sql_err)?.max(0) as usize,
                done: r.get::<_, i64>(5).map_err(map_sql_err)?.max(0) as usize,
                retired: r.get::<_, i64>(6).map_err(map_sql_err)?.max(0) as usize,
                rejected: r.get::<_, i64>(7).map_err(map_sql_err)?.max(0) as usize,
                ready: r.get::<_, i64>(8).map_err(map_sql_err)?.max(0) as usize,
                open_by_kind,
            });
        }
        Ok(out)
    }

    /// Answer-first orientation snapshot (one compact call replacing status + focus + claims).
    pub fn orient(
        &self,
        session_key: Option<&str>,
        plan: Option<&str>,
        ready_limit: usize,
    ) -> PtResult<OrientSnapshot> {
        let (head_event_id, head_digest) = self.head_commitment()?;
        let plans = self.plan_summaries()?;
        let plan_id = resolve_optional_plan_id(&self.conn, plan)?;
        let limit = ready_limit.clamp(1, 50);

        // Active in_progress tasks, prioritizing those claimed by this session
        let mine = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT t.task_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                            pt.kind, pt.seq, ts.immediate_unlocks, ts.open_gates, ts.claim_session,
                            e.why, wb.remote_url
                     FROM task_summary ts
                     JOIN tasks t ON t.task_id = ts.task_id
                     JOIN plans p ON p.plan_id = ts.plan_id
                     LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                     LEFT JOIN events e ON e.event_id = ts.last_note_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE t.status = 'in_progress' AND p.status = 'active'
                       AND (?1 IS NULL OR ts.plan_id = ?1)
                     ORDER BY CASE WHEN ts.claim_session = ?2 THEN 0 ELSE 1 END, ts.priority_rank ASC, ts.seq ASC
                     LIMIT 12",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![plan_id, session_key])
                .map_err(map_sql_err)?;
            collect_compact_tasks(&self.conn, &mut rows, false)?
        };

        // Top ready frontier ordered by priority, immediate_unlocks DESC, seq ASC
        let ready = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT t.task_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                            pt.kind, pt.seq, ts.immediate_unlocks, ts.open_gates, ts.claim_session,
                            e.why, wb.remote_url
                     FROM task_summary ts
                     JOIN tasks t ON t.task_id = ts.task_id
                     JOIN plans p ON p.plan_id = ts.plan_id
                     LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                     LEFT JOIN events e ON e.event_id = ts.last_note_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE t.status = 'proposed' AND ts.readiness = 0 AND p.status = 'active'
                       AND (?1 IS NULL OR ts.plan_id = ?1)
                     ORDER BY ts.priority_rank ASC, ts.immediate_unlocks DESC, ts.seq ASC
                     LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![plan_id, limit as i64])
                .map_err(map_sql_err)?;
            collect_compact_tasks(&self.conn, &mut rows, false)?
        };

        let conflicts: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM visible_work_conflicts WHERE resolution IS NULL")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;

        Ok(OrientSnapshot {
            authority: self.path.display().to_string(),
            head_event_id,
            head_digest,
            plans,
            mine,
            ready,
            conflicts: conflicts.max(0) as usize,
            stale_evidence: self.conn.query_row("SELECT count(*) FROM gates g JOIN work_items w ON w.proof_gate_id=g.gate_id WHERE g.status='open' AND w.proof_epoch>1",[],|r|r.get::<_,i64>(0)).map_err(map_sql_err)? as usize,
        })
    }

    /// Attention-routed triage board (6 groups computed in SQLite with zero server).
    pub fn inbox(&self, plan: Option<&str>, ready_sample_limit: usize) -> PtResult<InboxSnapshot> {
        let (head_event_id, _) = self.head_commitment()?;
        let plan_id = resolve_optional_plan_id(&self.conn, plan)?;
        let now = papertiger_core::now_rfc3339();
        let sample_limit = ready_sample_limit.clamp(1, 20) as i64;

        // 1. Conflicts
        let conflicts = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.kind, t.seq, p.slug, t.title, wc.field, wb.remote_url
                     FROM visible_work_conflicts wc
                     JOIN task_work_bindings twb ON twb.work_uid = wc.work_uid
                     JOIN tasks t ON t.task_id = twb.task_id
                     JOIN plans p ON p.plan_id = t.plan_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = wc.binding_id AND wb.identity_state='confirmed'
                     WHERE wc.resolution IS NULL AND (?1 IS NULL OR t.plan_id = ?1)
                     ORDER BY wc.detected_at DESC LIMIT 20",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query(params![plan_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let kind = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let seq: i64 = r.get(1).map_err(map_sql_err)?;
                let field: String = r.get(4).map_err(map_sql_err)?;
                out.push(InboxItem {
                    handle: kind.format_handle(seq),
                    plan: r.get(2).map_err(map_sql_err)?,
                    title: r.get(3).map_err(map_sql_err)?,
                    reason: format!("remote conflict on '{field}'"),
                    remote_url: r.get(5).map_err(map_sql_err)?,
                });
            }
            out
        };

        // 2. Needs you: open external/review gates OR expired in-progress claim
        let needs_you = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT DISTINCT t.kind, t.seq, p.slug, t.title,
                            CASE
                                WHEN EXISTS (SELECT 1 FROM gates g WHERE g.task_id=t.task_id AND g.status='open' AND g.kind IN ('external','review'))
                                    THEN 'awaiting external/review gate'
                                ELSE 'expired claim'
                            END AS reason,
                            wb.remote_url
                     FROM tasks t
                     JOIN task_summary ts ON ts.task_id = t.task_id
                     JOIN plans p ON p.plan_id = t.plan_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE p.status = 'active'
                       AND t.status IN ('proposed','in_progress')
                       AND (?1 IS NULL OR t.plan_id = ?1)
                       AND (
                           EXISTS (SELECT 1 FROM gates g WHERE g.task_id=t.task_id AND g.status='open' AND g.kind IN ('external','review'))
                           OR (t.status = 'in_progress' AND ts.claim_expires_at IS NOT NULL AND ts.claim_expires_at <= ?2)
                       )
                     ORDER BY ts.priority_rank ASC, t.seq ASC LIMIT 20",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query(params![plan_id, now]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let kind = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let seq: i64 = r.get(1).map_err(map_sql_err)?;
                out.push(InboxItem {
                    handle: kind.format_handle(seq),
                    plan: r.get(2).map_err(map_sql_err)?,
                    title: r.get(3).map_err(map_sql_err)?,
                    reason: r.get(4).map_err(map_sql_err)?,
                    remote_url: r.get(5).map_err(map_sql_err)?,
                });
            }
            out
        };

        // 3. Ready to review: linked PR observed OR in_progress with zero open obligations and commits attached
        let ready_to_review = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.kind,t.seq,p.slug,t.title,
                         (SELECT CASE WHEN count(*)=1 THEN max(b.remote_url) END
                          FROM work_bindings b JOIN work_observations o USING(binding_id)
                          WHERE b.work_uid=twb.work_uid AND b.identity_state='confirmed' AND o.reviewable_pr_count>0),
                         EXISTS(SELECT 1 FROM work_bindings b JOIN work_observations o USING(binding_id)
                          WHERE b.work_uid=twb.work_uid AND b.identity_state='confirmed' AND o.reviewable_pr_count>0) AS has_review
                     FROM tasks t JOIN task_summary ts USING(task_id) JOIN plans p ON p.plan_id=t.plan_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id=t.task_id
                     WHERE p.status='active' AND t.status IN ('proposed','in_progress')
                       AND (?1 IS NULL OR t.plan_id=?1)
                       AND (has_review OR (t.status='in_progress' AND ts.open_children=0 AND ts.open_deps=0
                            AND ts.open_gates=0 AND ts.work_blockers=0
                            AND NOT EXISTS(SELECT 1 FROM work_conflicts c WHERE c.work_uid=twb.work_uid AND c.resolution IS NULL AND c.invalidates_proofs=1)
                            AND EXISTS(SELECT 1 FROM commit_associations ca WHERE ca.task_id=t.task_id)))
                     ORDER BY ts.priority_rank ASC, t.seq ASC LIMIT 20",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query(params![plan_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let kind = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let seq: i64 = r.get(1).map_err(map_sql_err)?;
                let reason = if r.get::<_, bool>(5).map_err(map_sql_err)? {
                    "linked PR open".to_owned()
                } else {
                    "commits recorded, zero open obligations".to_owned()
                };
                out.push(InboxItem {
                    handle: kind.format_handle(seq),
                    plan: r.get(2).map_err(map_sql_err)?,
                    title: r.get(3).map_err(map_sql_err)?,
                    reason,
                    remote_url: r.get(4).map_err(map_sql_err)?,
                });
            }
            out
        };

        // 4. Running
        let running = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.kind, t.seq, p.slug, t.title, ts.claim_session, wb.remote_url
                     FROM tasks t
                     JOIN task_summary ts ON ts.task_id = t.task_id
                     JOIN plans p ON p.plan_id = t.plan_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE p.status = 'active' AND t.status = 'in_progress'
                       AND (?1 IS NULL OR t.plan_id = ?1)
                     ORDER BY ts.priority_rank ASC, t.seq ASC LIMIT 20",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query(params![plan_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let kind = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let seq: i64 = r.get(1).map_err(map_sql_err)?;
                let claim: Option<String> = r.get(4).map_err(map_sql_err)?;
                let reason = match claim {
                    Some(c) => format!("claimed by {c}"),
                    None => "in progress".to_owned(),
                };
                out.push(InboxItem {
                    handle: kind.format_handle(seq),
                    plan: r.get(2).map_err(map_sql_err)?,
                    title: r.get(3).map_err(map_sql_err)?,
                    reason,
                    remote_url: r.get(5).map_err(map_sql_err)?,
                });
            }
            out
        };

        // 5. Ready count + sample
        let ready_count: i64 = self
            .conn
            .prepare_cached(
                "SELECT COUNT(*) FROM task_summary ts
                 JOIN tasks t ON t.task_id = ts.task_id
                 JOIN plans p ON p.plan_id = ts.plan_id
                 WHERE p.status = 'active' AND t.status = 'proposed' AND ts.readiness = 0
                   AND (?1 IS NULL OR ts.plan_id = ?1)",
            )
            .map_err(map_sql_err)?
            .query_row(params![plan_id], |r| r.get(0))
            .map_err(map_sql_err)?;

        let ready_sample = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.kind, t.seq, p.slug, t.title, ts.immediate_unlocks, wb.remote_url
                     FROM task_summary ts
                     JOIN tasks t ON t.task_id = ts.task_id
                     JOIN plans p ON p.plan_id = ts.plan_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE p.status = 'active' AND t.status = 'proposed' AND ts.readiness = 0
                       AND (?1 IS NULL OR ts.plan_id = ?1)
                     ORDER BY ts.priority_rank ASC, ts.immediate_unlocks DESC, ts.seq ASC LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![plan_id, sample_limit])
                .map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let kind = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let seq: i64 = r.get(1).map_err(map_sql_err)?;
                let unlocks: i64 = r.get(4).map_err(map_sql_err)?;
                let reason = if unlocks > 0 {
                    format!("ready (unlocks {unlocks})")
                } else {
                    "ready".to_owned()
                };
                out.push(InboxItem {
                    handle: kind.format_handle(seq),
                    plan: r.get(2).map_err(map_sql_err)?,
                    title: r.get(3).map_err(map_sql_err)?,
                    reason,
                    remote_url: r.get(5).map_err(map_sql_err)?,
                });
            }
            out
        };

        // 6. Waiting count
        let waiting_count: i64 = self
            .conn
            .prepare_cached(
                "SELECT COUNT(*) FROM task_summary ts
                 JOIN tasks t ON t.task_id = ts.task_id
                 JOIN plans p ON p.plan_id = ts.plan_id
                 WHERE p.status = 'active' AND t.status IN ('proposed','in_progress') AND ts.readiness = 1
                   AND (?1 IS NULL OR ts.plan_id = ?1)",
            )
            .map_err(map_sql_err)?
            .query_row(params![plan_id], |r| r.get(0))
            .map_err(map_sql_err)?;

        Ok(InboxSnapshot {
            head_event_id,
            needs_you,
            conflicts,
            ready_to_review,
            running,
            ready_count: ready_count.max(0) as usize,
            ready_sample,
            waiting_count: waiting_count.max(0) as usize,
        })
    }

    pub fn focus(&self, plan: Option<&str>, limit: usize) -> PtResult<FocusSnapshot> {
        let (head_event_id, _) = self.head_commitment()?;
        let plan_id = resolve_optional_plan_id(&self.conn, plan)?;
        let cap = limit.clamp(1, 50) as i64;

        let active = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.task_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                            pt.kind, pt.seq, ts.immediate_unlocks, ts.open_gates, ts.claim_session,
                            e.why, wb.remote_url
                     FROM task_summary ts
                     JOIN tasks t ON t.task_id = ts.task_id
                     JOIN plans p ON p.plan_id = ts.plan_id
                     LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                     LEFT JOIN events e ON e.event_id = ts.last_note_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE p.status = 'active' AND t.status = 'in_progress'
                       AND (?1 IS NULL OR ts.plan_id = ?1)
                     ORDER BY ts.priority_rank ASC, ts.seq ASC LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query(params![plan_id, cap]).map_err(map_sql_err)?;
            collect_compact_tasks(&self.conn, &mut rows, false)?
        };

        let ready = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.task_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                            pt.kind, pt.seq, ts.immediate_unlocks, ts.open_gates, ts.claim_session,
                            e.why, wb.remote_url
                     FROM task_summary ts
                     JOIN tasks t ON t.task_id = ts.task_id
                     JOIN plans p ON p.plan_id = ts.plan_id
                     LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                     LEFT JOIN events e ON e.event_id = ts.last_note_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE p.status = 'active' AND t.status = 'proposed' AND ts.readiness = 0
                       AND (?1 IS NULL OR ts.plan_id = ?1)
                     ORDER BY ts.priority_rank ASC, ts.immediate_unlocks DESC, ts.seq ASC LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query(params![plan_id, cap]).map_err(map_sql_err)?;
            collect_compact_tasks(&self.conn, &mut rows, false)?
        };

        let blocked = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.task_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                            pt.kind, pt.seq, ts.immediate_unlocks, ts.open_gates, ts.claim_session,
                            e.why, wb.remote_url
                     FROM task_summary ts
                     JOIN tasks t ON t.task_id = ts.task_id
                     JOIN plans p ON p.plan_id = ts.plan_id
                     LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                     LEFT JOIN events e ON e.event_id = ts.last_note_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE p.status = 'active' AND t.status IN ('proposed','in_progress') AND ts.readiness = 1
                       AND (?1 IS NULL OR ts.plan_id = ?1)
                     ORDER BY ts.priority_rank ASC, ts.seq ASC LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query(params![plan_id, cap]).map_err(map_sql_err)?;
            collect_compact_tasks(&self.conn, &mut rows, true)?
        };

        Ok(FocusSnapshot {
            head_event_id,
            active,
            ready,
            blocked,
        })
    }

    pub fn show(&self, seq: i64, recent_limit: usize) -> PtResult<TaskDetail> {
        let task = self.load_task(seq)?;
        let task_id = task.task_id;

        let tags = {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT tag FROM task_tags WHERE task_id=?1 ORDER BY tag ASC")
                .map_err(map_sql_err)?;
            stmt.query_map([task_id], |r| r.get::<_, String>(0))
                .map_err(map_sql_err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(map_sql_err)?
        };

        // Ancestry upward from parent
        let mut ancestry = Vec::new();
        let mut ancestry_refs = Vec::new();
        let mut parent_ref = None;
        {
            let mut cur_parent: Option<i64> = self
                .conn
                .prepare_cached("SELECT parent_id FROM tasks WHERE task_id=?1")
                .map_err(map_sql_err)?
                .query_row([task_id], |r| r.get(0))
                .map_err(map_sql_err)?;
            let mut guard = 0usize;
            while let Some(pid) = cur_parent {
                guard += 1;
                if guard > 64 {
                    break;
                }
                let row: Option<(String, i64, String, String, Option<i64>)> = self
                    .conn
                    .prepare_cached(
                        "SELECT kind, seq, title, status, parent_id FROM tasks WHERE task_id=?1",
                    )
                    .map_err(map_sql_err)?
                    .query_row([pid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .optional()
                    .map_err(map_sql_err)?;
                let Some((k, s, title, st, next_p)) = row else {
                    break;
                };
                let handle = TaskKind::parse_any(&k)?.format_handle(s);
                let tref = TaskRef {
                    seq: s,
                    handle: handle.clone(),
                    title: Some(title.clone()),
                    status: TaskStatus::parse(&st).ok(),
                };
                if parent_ref.is_none() {
                    parent_ref = Some(tref.clone());
                }
                ancestry.push(format!("{handle} {title}"));
                ancestry_refs.push(tref);
                cur_parent = next_p;
            }
            ancestry.reverse();
            ancestry_refs.reverse();
        }

        let replacement_ref: Option<TaskRef> = self
            .conn
            .prepare_cached(
                "SELECT rt.kind, rt.seq, rt.title, rt.status
                 FROM tasks t JOIN tasks rt ON rt.task_id = t.replacement_task_id
                 WHERE t.task_id=?1",
            )
            .map_err(map_sql_err)?
            .query_row([task_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .optional()
            .map_err(map_sql_err)?
            .map(|(k, s, title, st)| -> PtResult<TaskRef> {
                Ok(TaskRef {
                    seq: s,
                    handle: TaskKind::parse_any(&k)?.format_handle(s),
                    title: Some(title),
                    status: TaskStatus::parse(&st).ok(),
                })
            })
            .transpose()?;

        let pickup_at: Option<String> = self
            .conn
            .prepare_cached("SELECT pickup_at FROM tasks WHERE task_id=?1")
            .map_err(map_sql_err)?
            .query_row([task_id], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?
            .flatten();

        let (deps, dep_refs) = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT dt.kind, dt.seq, dt.title, dt.status FROM deps d
                     JOIN tasks dt ON dt.task_id = d.depends_on
                     WHERE d.task_id = ?1 ORDER BY dt.seq ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([task_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            let mut refs = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let k = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let s: i64 = r.get(1).map_err(map_sql_err)?;
                let title: String = r.get(2).map_err(map_sql_err)?;
                let st_s: String = r.get(3).map_err(map_sql_err)?;
                let h = k.format_handle(s);
                out.push(format!("{h} ({st_s})"));
                refs.push(TaskRef {
                    seq: s,
                    handle: h,
                    title: Some(title),
                    status: TaskStatus::parse(&st_s).ok(),
                });
            }
            (out, refs)
        };

        let dependents = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT dt.kind, dt.seq, dt.status FROM deps d
                     JOIN tasks dt ON dt.task_id = d.task_id
                     WHERE d.depends_on = ?1 ORDER BY dt.seq ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([task_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let k = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let s: i64 = r.get(1).map_err(map_sql_err)?;
                let st: String = r.get(2).map_err(map_sql_err)?;
                out.push(format!("{} ({st})", k.format_handle(s)));
            }
            out
        };

        let children = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.task_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                            pt.kind, pt.seq, COALESCE(ts.immediate_unlocks,0), COALESCE(ts.open_gates,0), ts.claim_session,
                            e.why, wb.remote_url
                     FROM tasks t
                     JOIN plans p ON p.plan_id = t.plan_id
                     LEFT JOIN task_summary ts ON ts.task_id = t.task_id
                     LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                     LEFT JOIN events e ON e.event_id = ts.last_note_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE t.parent_id = ?1
                     ORDER BY t.seq ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([task_id]).map_err(map_sql_err)?;
            collect_compact_tasks(&self.conn, &mut rows, false)?
        };

        let gates = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT name, kind, requirement, status, evidence_locator, evidence_sha256, note, resolved_at
                     FROM gates WHERE task_id=?1 ORDER BY gate_id ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([task_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                out.push(Gate {
                    name: r.get(0).map_err(map_sql_err)?,
                    kind: GateKind::parse(&r.get::<_, String>(1).map_err(map_sql_err)?)?,
                    requirement: r.get(2).map_err(map_sql_err)?,
                    status: GateStatus::parse(&r.get::<_, String>(3).map_err(map_sql_err)?)?,
                    evidence_locator: r.get(4).map_err(map_sql_err)?,
                    evidence_sha256: r.get(5).map_err(map_sql_err)?,
                    note: r.get(6).map_err(map_sql_err)?,
                    resolved_at: r.get(7).map_err(map_sql_err)?,
                });
            }
            out
        };

        let commits = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT repository, commit_oid, note, recorded_at
                     FROM commit_associations WHERE task_id=?1 ORDER BY commit_association_id DESC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([task_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                out.push(CommitAssociation {
                    repository: r.get(0).map_err(map_sql_err)?,
                    commit_oid: r.get(1).map_err(map_sql_err)?,
                    note: r.get(2).map_err(map_sql_err)?,
                    recorded_at: r.get(3).map_err(map_sql_err)?,
                });
            }
            out
        };

        let references = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT kind, locator, sha256, note, recorded_at
                     FROM external_references WHERE task_id=?1 ORDER BY reference_id DESC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([task_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                out.push(ExternalReference {
                    kind: ReferenceKind::parse(&r.get::<_, String>(0).map_err(map_sql_err)?)?,
                    locator: r.get(1).map_err(map_sql_err)?,
                    sha256: r.get(2).map_err(map_sql_err)?,
                    note: r.get(3).map_err(map_sql_err)?,
                    recorded_at: r.get(4).map_err(map_sql_err)?,
                });
            }
            out
        };

        let latest_note = self
            .conn
            .prepare_cached(
                "SELECT event_id, at, actor, entity, entity_plan, entity_seq, gate_name, kind, why, payload
                 FROM canonical_events WHERE entity_seq=?1 AND kind='note' ORDER BY event_id DESC LIMIT 1",
            )
            .map_err(map_sql_err)?
            .query_row([seq], row_to_event)
            .optional()
            .map_err(map_sql_err)?;

        let recent_events = {
            let lim = recent_limit.clamp(1, 50) as i64;
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT event_id, at, actor, entity, entity_plan, entity_seq, gate_name, kind, why, payload
                     FROM canonical_events WHERE entity_seq=?1 ORDER BY event_id DESC LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            stmt.query_map(params![seq, lim], row_to_event)
                .map_err(map_sql_err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(map_sql_err)?
        };

        let mut urls=self.conn.prepare_cached(
            "SELECT wb.remote_url FROM task_work_bindings twb JOIN work_bindings wb USING(work_uid)
             WHERE twb.task_id=?1 AND wb.identity_state='confirmed' ORDER BY wb.repository,wb.remote_number",
        ).map_err(map_sql_err)?;
        let work_urls: Vec<String> = urls
            .query_map([task_id], |r| r.get(0))
            .map_err(map_sql_err)?
            .collect::<rusqlite::Result<_>>()
            .map_err(map_sql_err)?;
        let work_url = match work_urls.as_slice() {
            [url] => Some(url.clone()),
            _ => None,
        };
        let open_conflicts: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT wc.conflict_id, wc.field FROM visible_work_conflicts wc
                     JOIN task_work_bindings twb ON twb.work_uid = wc.work_uid
                     WHERE twb.task_id=?1 AND wc.resolution IS NULL ORDER BY wc.detected_at DESC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([task_id]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let cid: String = r.get(0).map_err(map_sql_err)?;
                let field: String = r.get(1).map_err(map_sql_err)?;
                out.push(format!("{cid} ({field})"));
            }
            out
        };

        Ok(TaskDetail {
            task,
            parent_ref,
            replacement_ref,
            tags,
            ancestry,
            ancestry_refs,
            deps,
            dep_refs,
            dependents,
            children,
            gates,
            commits,
            references,
            pickup_at,
            latest_note,
            recent_events,
            work_url,
            work_urls,
            open_conflicts,
        })
    }

    /// Strictly subtree-bounded context brief (never dumps whole-plan history).
    pub fn brief(&self, seq: i64, limit: usize) -> PtResult<SubtreeBrief> {
        let task = self.load_task(seq)?;
        let cap = limit.clamp(1, 30) as i64;

        let root_compact = CompactTask {
            seq: task.seq,
            handle: task.handle.clone(),
            plan: task.plan.clone(),
            title: task.title.clone(),
            kind: task.kind,
            status: task.status,
            priority: task.priority,
            parent: task.parent.clone(),
            unlocks: 0,
            open_gates: 0,
            blockers: Vec::new(),
            claim_session: task.claim_session.clone(),
            latest_note: None,
            remote_url: None,
            evidence_state: None,
        };

        let (total_desc, done_desc, open_desc): (i64, i64, i64) = self
            .conn
            .prepare_cached(
                "WITH RECURSIVE sub(task_id) AS (
                    SELECT task_id FROM tasks WHERE parent_id = ?1
                    UNION ALL
                    SELECT t.task_id FROM tasks t JOIN sub s ON t.parent_id = s.task_id
                 )
                 SELECT COUNT(*),
                        COALESCE(SUM(CASE WHEN t.status = 'done' THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN t.status IN ('proposed','in_progress') THEN 1 ELSE 0 END), 0)
                 FROM sub JOIN tasks t ON t.task_id = sub.task_id",
            )
            .map_err(map_sql_err)?
            .query_row([task.task_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(map_sql_err)?;

        let ready = {
            let mut stmt = self
                .conn
                .prepare(
                    "WITH RECURSIVE sub(task_id) AS (
                        SELECT ?1
                        UNION ALL
                        SELECT t.task_id FROM tasks t JOIN sub s ON t.parent_id = s.task_id
                     )
                     SELECT t.task_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                            pt.kind, pt.seq, ts.immediate_unlocks, ts.open_gates, ts.claim_session,
                            e.why, wb.remote_url
                     FROM sub
                     JOIN tasks t ON t.task_id = sub.task_id
                     JOIN task_summary ts ON ts.task_id = t.task_id
                     JOIN plans p ON p.plan_id = t.plan_id
                     LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                     LEFT JOIN events e ON e.event_id = ts.last_note_id
                     LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                     LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                     WHERE t.status IN ('proposed','in_progress') AND ts.readiness = 0
                     ORDER BY CASE t.status WHEN 'in_progress' THEN 0 ELSE 1 END, ts.priority_rank ASC, ts.immediate_unlocks DESC, t.seq ASC
                     LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![task.task_id, cap])
                .map_err(map_sql_err)?;
            collect_compact_tasks(&self.conn, &mut rows, false)?
        };

        let open_gates = {
            let mut stmt = self
                .conn
                .prepare(
                    "WITH RECURSIVE sub(task_id) AS (
                        SELECT ?1
                        UNION ALL
                        SELECT t.task_id FROM tasks t JOIN sub s ON t.parent_id = s.task_id
                     )
                     SELECT t.kind, t.seq, g.name, g.requirement
                     FROM sub
                     JOIN tasks t ON t.task_id = sub.task_id
                     JOIN gates g ON g.task_id = t.task_id
                     WHERE g.status = 'open'
                     ORDER BY t.seq ASC, g.gate_id ASC LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![task.task_id, cap])
                .map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let k = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let s: i64 = r.get(1).map_err(map_sql_err)?;
                out.push((
                    k.format_handle(s),
                    r.get::<_, String>(2).map_err(map_sql_err)?,
                    r.get::<_, String>(3).map_err(map_sql_err)?,
                ));
            }
            out
        };

        let recent_results = {
            let mut stmt = self
                .conn
                .prepare(
                    "WITH RECURSIVE sub(task_id) AS (
                        SELECT ?1
                        UNION ALL
                        SELECT t.task_id FROM tasks t JOIN sub s ON t.parent_id = s.task_id
                     )
                     SELECT t.kind, t.seq, t.result
                     FROM sub JOIN tasks t ON t.task_id = sub.task_id
                     WHERE t.status = 'done' AND t.result IS NOT NULL AND trim(t.result) <> ''
                     ORDER BY t.updated_at DESC, t.seq DESC LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![task.task_id, cap])
                .map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let k = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let s: i64 = r.get(1).map_err(map_sql_err)?;
                let res: String = r.get(2).map_err(map_sql_err)?;
                out.push((k.format_handle(s), truncate_inline(&res, 180)));
            }
            out
        };

        let recent_notes = {
            let mut stmt = self
                .conn
                .prepare(
                    "WITH RECURSIVE sub(task_id) AS (
                        SELECT ?1
                        UNION ALL
                        SELECT t.task_id FROM tasks t JOIN sub s ON t.parent_id = s.task_id
                     )
                     SELECT t.kind, t.seq, e.event_id, e.why
                     FROM sub
                     JOIN tasks t ON t.task_id = sub.task_id
                     JOIN canonical_events e ON e.entity_seq = t.seq
                     WHERE e.kind = 'note' AND e.why IS NOT NULL
                     ORDER BY e.event_id DESC LIMIT ?2",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt
                .query(params![task.task_id, cap])
                .map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let k = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let s: i64 = r.get(1).map_err(map_sql_err)?;
                let eid: i64 = r.get(2).map_err(map_sql_err)?;
                let why: String = r.get(3).map_err(map_sql_err)?;
                out.push((k.format_handle(s), eid, truncate_inline(&why, 180)));
            }
            out
        };

        Ok(SubtreeBrief {
            root: root_compact,
            intent: task.intent,
            total_descendants: total_desc.max(0) as usize,
            done_descendants: done_desc.max(0) as usize,
            open_descendants: open_desc.max(0) as usize,
            ready,
            open_gates,
            recent_results,
            recent_notes,
        })
    }

    /// Paginated SQL task listing supporting `--status unfinished` across single or all plans.
    pub fn list(&self, filter: &ListFilter) -> PtResult<ListPage> {
        let plan_id = if filter.all_plans {
            None
        } else {
            resolve_optional_plan_id(&self.conn, filter.plan.as_deref())?
        };
        let parent_id: Option<i64> = match filter.parent_seq {
            Some(pseq) => Some(
                self.conn
                    .prepare_cached("SELECT task_id FROM tasks WHERE seq=?1")
                    .map_err(map_sql_err)?
                    .query_row([pseq], |r| r.get(0))
                    .optional()
                    .map_err(map_sql_err)?
                    .ok_or_else(|| PtError::not_found(format!("parent task #{pseq} not found")))?,
            ),
            None => None,
        };

        let active_plans_only = i64::from(!filter.all_plans && filter.plan.is_none());
        let unfinished_only =
            i64::from(matches!(filter.status, Some(ListStatusFilter::Unfinished)));
        let ready_only = i64::from(filter.ready_only);
        let status_param = match filter.status {
            Some(ListStatusFilter::Exact(st)) => Some(st.as_str().to_owned()),
            _ => None,
        };
        let kind_param = filter.kind.map(|k| k.as_str().to_owned());
        let prio_param = filter.priority.map(|p| p.as_str().to_owned());

        let total: i64 = self
            .conn
            .prepare_cached(
                "SELECT COUNT(*) FROM tasks t
                 JOIN plans p ON p.plan_id = t.plan_id
                 JOIN task_summary ts ON ts.task_id = t.task_id
                 WHERE (?1 IS NULL OR t.plan_id = ?1)
                   AND (?7 = 0 OR p.status = 'active')
                   AND (?8 = 0 OR t.status IN ('proposed','in_progress'))
                   AND (?2 IS NULL OR t.status = ?2)
                   AND (?3 IS NULL OR t.kind = ?3)
                   AND (?4 IS NULL OR t.priority = ?4)
                   AND (?5 IS NULL OR EXISTS (SELECT 1 FROM task_tags tt WHERE tt.task_id = t.task_id AND tt.tag = ?5))
                   AND (?6 IS NULL OR t.parent_id = ?6)
                   AND (?9 = 0 OR (t.status = 'proposed' AND ts.readiness = 0))",
            )
            .map_err(map_sql_err)?
            .query_row(
                params![
                    plan_id,
                    status_param,
                    kind_param,
                    prio_param,
                    filter.tag,
                    parent_id,
                    active_plans_only,
                    unfinished_only,
                    ready_only
                ],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;

        let limit = if filter.limit == 0 {
            50
        } else {
            filter.limit.min(500)
        };
        let offset = filter.offset;

        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT t.task_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                        pt.kind, pt.seq, ts.immediate_unlocks, ts.open_gates, ts.claim_session,
                        e.why, wb.remote_url
                 FROM tasks t
                 JOIN plans p ON p.plan_id = t.plan_id
                 JOIN task_summary ts ON ts.task_id = t.task_id
                 LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                 LEFT JOIN events e ON e.event_id = ts.last_note_id
                 LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                 LEFT JOIN work_bindings wb ON wb.binding_id = (
                        SELECT CASE WHEN count(*)=1 THEN max(binding_id) END FROM work_bindings
                        WHERE work_uid=twb.work_uid AND identity_state='confirmed')
                 WHERE (?1 IS NULL OR t.plan_id = ?1)
                   AND (?7 = 0 OR p.status = 'active')
                   AND (?8 = 0 OR t.status IN ('proposed','in_progress'))
                   AND (?2 IS NULL OR t.status = ?2)
                   AND (?3 IS NULL OR t.kind = ?3)
                   AND (?4 IS NULL OR t.priority = ?4)
                   AND (?5 IS NULL OR EXISTS (SELECT 1 FROM task_tags tt WHERE tt.task_id = t.task_id AND tt.tag = ?5))
                   AND (?6 IS NULL OR t.parent_id = ?6)
                   AND (?9 = 0 OR (t.status = 'proposed' AND ts.readiness = 0))
                 ORDER BY CASE t.status WHEN 'in_progress' THEN 0 WHEN 'proposed' THEN 1 ELSE 2 END,
                          ts.priority_rank ASC, ts.immediate_unlocks DESC, t.seq ASC
                 LIMIT ?10 OFFSET ?11",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt
            .query(params![
                plan_id,
                status_param,
                kind_param,
                prio_param,
                filter.tag,
                parent_id,
                active_plans_only,
                unfinished_only,
                ready_only,
                limit as i64,
                offset as i64,
            ])
            .map_err(map_sql_err)?;
        let items = collect_compact_tasks(&self.conn, &mut rows, false)?;
        let total_u = total.max(0) as usize;
        let next_offset = if offset + items.len() < total_u {
            Some(offset + items.len())
        } else {
            None
        };

        let plan_title: Option<String> = match plan_id {
            Some(pid) => self
                .conn
                .prepare_cached("SELECT title FROM plans WHERE plan_id=?1")
                .map_err(map_sql_err)?
                .query_row([pid], |r| r.get(0))
                .optional()
                .map_err(map_sql_err)?,
            None => None,
        };

        Ok(ListPage {
            plan_slug: filter.plan.clone(),
            plan_title,
            total: total_u,
            limit,
            offset,
            items,
            next_offset,
        })
    }

    pub fn tree(
        &self,
        plan: Option<&str>,
        root_seq: Option<i64>,
        include_closed: bool,
        max_depth: usize,
        limit: usize,
    ) -> PtResult<Vec<TreeNode>> {
        let plan_id = resolve_optional_plan_id(&self.conn, plan)?;
        let cap = if limit == 0 { 120 } else { limit.min(500) };
        let depth_cap = if max_depth == 0 { 8 } else { max_depth };

        // Load relevant tasks for this plan or root subtree
        let rows: Vec<(i64, Option<i64>, CompactTask)> = if let Some(rseq) = root_seq {
            let root_id: i64 = self
                .conn
                .prepare_cached("SELECT task_id FROM tasks WHERE seq=?1")
                .map_err(map_sql_err)?
                .query_row([rseq], |r| r.get(0))
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| PtError::not_found(format!("task #{rseq} not found")))?;
            let mut stmt = self
                .conn
                .prepare(
                    "WITH RECURSIVE sub(task_id) AS (
                        SELECT ?1
                        UNION ALL
                        SELECT t.task_id FROM tasks t JOIN sub s ON t.parent_id = s.task_id
                     )
                     SELECT t.task_id, t.parent_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                            COALESCE(ts.immediate_unlocks,0), COALESCE(ts.open_gates,0), ts.claim_session
                     FROM sub
                     JOIN tasks t ON t.task_id = sub.task_id
                     JOIN plans p ON p.plan_id = t.plan_id
                     LEFT JOIN task_summary ts ON ts.task_id = t.task_id
                     ORDER BY t.seq ASC",
                )
                .map_err(map_sql_err)?;
            let mut r = stmt.query([root_id]).map_err(map_sql_err)?;
            collect_tree_rows(&mut r)?
        } else {
            let status_clause = if include_closed {
                ""
            } else {
                " AND t.status IN ('proposed','in_progress')"
            };
            let sql = format!(
                "SELECT t.task_id, t.parent_id, t.seq, t.kind, t.status, t.priority, t.title, p.slug,
                        COALESCE(ts.immediate_unlocks,0), COALESCE(ts.open_gates,0), ts.claim_session
                 FROM tasks t
                 JOIN plans p ON p.plan_id = t.plan_id
                 LEFT JOIN task_summary ts ON ts.task_id = t.task_id
                 WHERE (?1 IS NULL AND p.status = 'active' OR t.plan_id = ?1){status_clause}
                 ORDER BY t.seq ASC"
            );
            let mut stmt = self.conn.prepare(&sql).map_err(map_sql_err)?;
            let mut r = stmt.query([plan_id]).map_err(map_sql_err)?;
            collect_tree_rows(&mut r)?
        };

        let mut by_id = HashMap::new();
        let mut children_map = HashMap::<Option<i64>, Vec<i64>>::new();
        let id_set: HashSet<i64> = rows.iter().map(|(id, _, _)| *id).collect();
        for (id, parent_id, ct) in rows {
            if !include_closed && root_seq.is_none() && ct.status.is_terminal() {
                continue;
            }
            let effective_parent = parent_id.filter(|pid| id_set.contains(pid));
            children_map.entry(effective_parent).or_default().push(id);
            by_id.insert(id, ct);
        }

        let mut out = Vec::new();
        let mut stack: Vec<(i64, usize)> = children_map
            .get(&None)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .rev()
            .map(|id| (id, 0))
            .collect();

        while let Some((id, depth)) = stack.pop() {
            if out.len() >= cap {
                break;
            }
            if let Some(ct) = by_id.get(&id)
                && (include_closed || !ct.status.is_terminal() || depth == 0)
            {
                out.push(TreeNode {
                    depth,
                    task: ct.clone(),
                });
                if depth < depth_cap
                    && let Some(kids) = children_map.get(&Some(id))
                {
                    for &kid in kids.iter().rev() {
                        stack.push((kid, depth + 1));
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn log(&self, filter: &LogFilter) -> PtResult<LogPage> {
        let lim = if filter.limit == 0 {
            30
        } else {
            filter.limit.min(200)
        } as i64;
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT event_id, at, actor, entity, entity_plan, entity_seq, gate_name, kind, why, payload
                 FROM canonical_events
                 WHERE (?1 IS NULL OR entity_seq = ?1)
                   AND (?2 IS NULL OR entity_plan = ?2)
                   AND (?3 IS NULL OR kind = ?3)
                   AND (?4 IS NULL OR event_id < ?4)
                   AND (?5 IS NULL OR event_id > ?5)
                 ORDER BY event_id DESC LIMIT ?6",
            )
            .map_err(map_sql_err)?;
        let events = stmt
            .query_map(
                params![
                    filter.task_seq,
                    filter.plan,
                    filter.kind,
                    filter.before_event_id,
                    filter.since_event_id,
                    lim + 1
                ],
                row_to_event,
            )
            .map_err(map_sql_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?;

        let has_more = events.len() > lim as usize;
        let mut trimmed = events;
        if has_more {
            trimmed.truncate(lim as usize);
        }
        let next_before = if has_more {
            trimmed.last().map(|e| e.event_id)
        } else {
            None
        };
        Ok(LogPage {
            events: trimmed,
            next_before,
        })
    }

    pub fn stats(&self, by_model: bool) -> PtResult<StatsReport> {
        let plans: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM plans")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;
        let (proposed, in_progress, done, retired, rejected): (i64, i64, i64, i64, i64) = self
            .conn
            .prepare_cached(
                "SELECT COALESCE(SUM(proposed),0), COALESCE(SUM(in_progress),0),
                        COALESCE(SUM(done),0), COALESCE(SUM(retired),0), COALESCE(SUM(rejected),0)
                 FROM plan_summary",
            )
            .map_err(map_sql_err)?
            .query_row([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .map_err(map_sql_err)?;
        let canonical_events: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM canonical_events")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;
        let quarantined_events: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM event_quarantines")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;
        let open_gates: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM gates WHERE status='open'")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;
        let commits: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM commit_associations")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;
        let shared_work_items: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(DISTINCT work_uid) FROM work_bindings WHERE identity_state='confirmed'")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;
        let open_conflicts: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM visible_work_conflicts WHERE resolution IS NULL")
            .map_err(map_sql_err)?
            .query_row([], |r| r.get(0))
            .map_err(map_sql_err)?;

        let models = if by_model {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT COALESCE(model, '(unobserved)'), COALESCE(harness, '(direct)'),
                            COUNT(*), MAX(last_seen_at)
                     FROM sessions
                     GROUP BY COALESCE(model, '(unobserved)'), COALESCE(harness, '(direct)')
                     ORDER BY COUNT(*) DESC, MAX(last_seen_at) DESC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            let mut out = Vec::new();
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                out.push(ModelUsageRow {
                    model: r.get(0).map_err(map_sql_err)?,
                    harness: r.get(1).map_err(map_sql_err)?,
                    sessions: r.get::<_, i64>(2).map_err(map_sql_err)?.max(0) as usize,
                    last_seen_at: r.get(3).map_err(map_sql_err)?,
                });
            }
            out
        } else {
            Vec::new()
        };

        let total = proposed + in_progress + done + retired + rejected;
        Ok(StatsReport {
            plans: plans.max(0) as usize,
            tasks_total: total.max(0) as usize,
            tasks_proposed: proposed.max(0) as usize,
            tasks_in_progress: in_progress.max(0) as usize,
            tasks_done: done.max(0) as usize,
            tasks_retired: retired.max(0) as usize,
            tasks_rejected: rejected.max(0) as usize,
            canonical_events: canonical_events.max(0) as usize,
            quarantined_events: quarantined_events.max(0) as usize,
            open_gates: open_gates.max(0) as usize,
            commits: commits.max(0) as usize,
            shared_work_items: shared_work_items.max(0) as usize,
            open_conflicts: open_conflicts.max(0) as usize,
            models,
        })
    }

    /// Four-judgment evidence verification across `file:`, `note:`, `commit:`, `pr:`, and `receipt:`.
    pub fn evidence_verify(
        &self,
        seq: Option<i64>,
        project_root: Option<&Path>,
        git: &dyn EvidenceGitInspector,
    ) -> PtResult<Vec<EvidenceJudgment>> {
        let head_oid = git.current_head();
        let mut diff_cache = HashMap::<String, Option<Vec<String>>>::new();

        let sql = "SELECT t.task_id, t.kind, t.seq, g.name, coalesce(g.evidence_locator,er.locator),coalesce(g.evidence_sha256,er.digest),
                          er.subject_commit, er.declared_scope_json, er.outcome, er.authority,
                          w.work_uid IS NOT NULL AND (g.status!='resolved' OR er.work_proof_epoch IS NULL OR er.work_proof_epoch IS NOT w.proof_epoch OR er.work_proof_digest IS NOT w.proof_digest)
                   FROM gates g JOIN tasks t USING(task_id)
                   LEFT JOIN task_work_bindings tw USING(task_id) LEFT JOIN work_items w USING(work_uid)
                   LEFT JOIN evidence_receipts er ON er.receipt_id=coalesce(g.resolution_receipt_id,(
                       SELECT r2.receipt_id FROM evidence_receipts r2 WHERE r2.task_id=g.task_id AND r2.gate_name=g.name AND (w.work_uid IS NULL OR (w.proof_gate_id=g.gate_id AND g.status='open' AND r2.outcome='pass')) ORDER BY r2.recorded_at DESC,r2.rowid DESC LIMIT 1))
                   WHERE ((g.status='resolved' AND g.evidence_locator IS NOT NULL) OR (g.status='open' AND w.proof_gate_id=g.gate_id AND er.receipt_id IS NOT NULL))
                     AND (?1 IS NULL OR t.seq = ?1)
                   ORDER BY t.seq ASC, g.gate_id ASC";
        let mut stmt = self.conn.prepare(sql).map_err(map_sql_err)?;
        let mut rows = stmt.query(params![seq]).map_err(map_sql_err)?;
        let mut judgments = Vec::new();

        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let kind = TaskKind::parse_any(&r.get::<_, String>(1).map_err(map_sql_err)?)?;
            let tseq: i64 = r.get(2).map_err(map_sql_err)?;
            let gate_name: String = r.get(3).map_err(map_sql_err)?;
            let locator: String = r.get(4).map_err(map_sql_err)?;
            let expected_sha: Option<String> = r.get(5).map_err(map_sql_err)?;
            let subject_commit: Option<String> = r.get(6).map_err(map_sql_err)?;
            let scope_json: Option<String> = r.get(7).map_err(map_sql_err)?;
            let outcome_s: Option<String> = r.get(8).map_err(map_sql_err)?;
            let authority_s: Option<String> = r.get(9).map_err(map_sql_err)?;

            let scheme = locator_scheme(&locator);
            let (integrity, mut detail) = match scheme.as_str() {
                "file" => {
                    let rel = locator.strip_prefix("file:").unwrap_or("").trim();
                    let full = if Path::new(rel).is_absolute() {
                        PathBuf::from(rel)
                    } else if let Some(root) = project_root {
                        root.join(rel)
                    } else {
                        PathBuf::from(rel)
                    };
                    if !full.is_file() {
                        (
                            EvidenceIntegrity::Missing,
                            Some(format!("file not found: {}", full.display())),
                        )
                    } else {
                        match expected_sha.as_deref() {
                            None => (
                                EvidenceIntegrity::Unhashed,
                                Some("file exists but no sha256 digest recorded".into()),
                            ),
                            Some(exp) => match hash_file_sha256(&full) {
                                Ok((actual, _)) if actual.eq_ignore_ascii_case(exp) => {
                                    (EvidenceIntegrity::Verified, None)
                                }
                                Ok((actual, _)) => (
                                    EvidenceIntegrity::Mismatch,
                                    Some(format!(
                                        "sha256 mismatch: expected {}, actual {}",
                                        &exp[..12.min(exp.len())],
                                        &actual[..12.min(actual.len())]
                                    )),
                                ),
                                Err(e) => (EvidenceIntegrity::Missing, Some(e.message)),
                            },
                        }
                    }
                }
                "note" => {
                    let rest = locator.strip_prefix("note:").unwrap_or("").trim();
                    let id_str = rest.strip_prefix('@').unwrap_or(rest);
                    if let Ok(eid) = id_str.parse::<i64>() {
                        let exists: bool = self
                            .conn
                            .prepare_cached("SELECT 1 FROM canonical_events WHERE event_id=?1")
                            .map_err(map_sql_err)?
                            .query_row([eid], |_| Ok(true))
                            .optional()
                            .map_err(map_sql_err)?
                            .unwrap_or(false);
                        if exists {
                            (EvidenceIntegrity::Verified, None)
                        } else {
                            (
                                EvidenceIntegrity::Missing,
                                Some(format!("canonical event @{eid} not found or quarantined")),
                            )
                        }
                    } else if !rest.is_empty() {
                        // Legacy free-form `note:inline summary` recorded in v1.0 databases
                        (
                            EvidenceIntegrity::Unhashed,
                            Some("inline note reference without @event_id".into()),
                        )
                    } else {
                        (
                            EvidenceIntegrity::Missing,
                            Some("empty note locator".into()),
                        )
                    }
                }
                "commit" => {
                    let oid = locator.strip_prefix("commit:").unwrap_or("").trim();
                    match git.commit_exists(oid) {
                        Some(true) => (EvidenceIntegrity::Verified, None),
                        Some(false) => (
                            EvidenceIntegrity::Missing,
                            Some(format!("commit '{oid}' not found in repository")),
                        ),
                        None => (
                            EvidenceIntegrity::Unhashed,
                            Some("git repository unavailable to verify commit".into()),
                        ),
                    }
                }
                "pr" | "https" | "http" | "receipt" => (
                    EvidenceIntegrity::Unhashed,
                    Some("external/opaque locator".into()),
                ),
                _ => (
                    EvidenceIntegrity::Unsupported,
                    Some(format!("unrecognized evidence scheme '{scheme}'")),
                ),
            };

            // Conservative revision-aware applicability check
            let declared_scope: Vec<String> = scope_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            let mut changed_paths = Vec::new();
            let applicability = match (&subject_commit, &head_oid) {
                _ if r.get::<_, bool>(10).map_err(map_sql_err)? => EvidenceApplicability::Stale,
                (Some(subj), Some(head)) if subj.eq_ignore_ascii_case(head) => {
                    EvidenceApplicability::Current
                }
                (Some(subj), Some(_head)) => {
                    if declared_scope.is_empty() {
                        if detail.is_none() {
                            detail = Some(format!(
                                "HEAD moved past verified commit {}; re-verify or declare scope",
                                &subj[..12.min(subj.len())]
                            ));
                        }
                        EvidenceApplicability::Stale
                    } else {
                        let diff = diff_cache
                            .entry(subj.clone())
                            .or_insert_with(|| git.changed_paths_since(subj));
                        match diff {
                            Some(paths) => {
                                let overlapping: Vec<String> = paths
                                    .iter()
                                    .filter(|p| {
                                        declared_scope.iter().any(|sc| path_in_scope(p, sc))
                                    })
                                    .cloned()
                                    .collect();
                                if overlapping.is_empty() {
                                    EvidenceApplicability::Current
                                } else {
                                    changed_paths = overlapping;
                                    EvidenceApplicability::Stale
                                }
                            }
                            None => EvidenceApplicability::Unknown,
                        }
                    }
                }
                _ => EvidenceApplicability::Unknown,
            };

            let outcome = match outcome_s.as_deref() {
                Some("pass") => EvidenceOutcome::Pass,
                Some("fail") => EvidenceOutcome::Fail,
                _ => EvidenceOutcome::Recorded,
            };
            let authority = match authority_s.as_deref() {
                Some("trusted_ci") => EvidenceAuthority::TrustedCi,
                Some("human_attestation") => EvidenceAuthority::HumanAttestation,
                Some("external_observation") => EvidenceAuthority::ExternalObservation,
                _ => EvidenceAuthority::AgentReport,
            };

            judgments.push(EvidenceJudgment {
                task_handle: kind.format_handle(tseq),
                gate_name,
                locator,
                scheme,
                integrity,
                applicability,
                outcome,
                authority,
                subject_commit,
                changed_paths,
                detail,
            });
        }

        Ok(judgments)
    }

    pub fn audit(&self, deep: bool) -> PtResult<AuditReport> {
        let (head_event_id, head_digest) = self.head_commitment()?;
        let mut findings = Vec::new();

        // 1. Write-guard & canonical_events view check
        let drift = write_guard::check_drift(&self.conn)?;
        if !drift.is_clean() {
            findings.push(AuditFinding {
                severity: "error".into(),
                check: "write_guards".into(),
                message: format!(
                    "guard drift: {} missing, {} altered, {} foreign, view_altered={}",
                    drift.missing.len(),
                    drift.altered.len(),
                    drift.foreign.len(),
                    drift.view_altered
                ),
            });
        }

        // 2. Foreign key check
        {
            let mut stmt = self
                .conn
                .prepare("PRAGMA foreign_key_check")
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            let mut fk_count = 0usize;
            while rows.next().map_err(map_sql_err)?.is_some() {
                fk_count += 1;
            }
            if fk_count > 0 {
                findings.push(AuditFinding {
                    severity: "error".into(),
                    check: "foreign_keys".into(),
                    message: format!("{fk_count} foreign key violation(s) detected"),
                });
            }
        }

        // 3. Projection parity (task_summary vs tasks)
        let (task_cnt, sum_cnt): (i64, i64) = self
            .conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM tasks), (SELECT COUNT(*) FROM task_summary)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(map_sql_err)?;
        if task_cnt != sum_cnt {
            findings.push(AuditFinding {
                severity: "error".into(),
                check: "projection_parity".into(),
                message: format!(
                    "task_summary row count ({sum_cnt}) differs from tasks ({task_cnt})"
                ),
            });
        }

        // 4. Done tasks with open children or open gates
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT t.kind, t.seq, ts.open_children, ts.open_gates
                     FROM tasks t JOIN task_summary ts ON ts.task_id = t.task_id
                     WHERE t.status = 'done' AND (ts.open_children > 0 OR ts.open_gates > 0)",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let k = TaskKind::parse_any(&r.get::<_, String>(0).map_err(map_sql_err)?)?;
                let s: i64 = r.get(1).map_err(map_sql_err)?;
                let oc: i64 = r.get(2).map_err(map_sql_err)?;
                let og: i64 = r.get(3).map_err(map_sql_err)?;
                findings.push(AuditFinding {
                    severity: "warning".into(),
                    check: "done_with_open_obligations".into(),
                    message: format!(
                        "{} is done with {oc} open child(ren) and {og} open gate(s)",
                        k.format_handle(s)
                    ),
                });
            }
        }

        // 5. Dependency graph acyclicity (Kahn algorithm)
        {
            let mut adj = HashMap::<i64, Vec<i64>>::new();
            let mut indeg = HashMap::<i64, usize>::new();
            let mut stmt = self
                .conn
                .prepare("SELECT task_id, depends_on FROM deps")
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let u: i64 = r.get(0).map_err(map_sql_err)?;
                let v: i64 = r.get(1).map_err(map_sql_err)?;
                indeg.entry(u).or_insert(0);
                *indeg.entry(v).or_insert(0) += 1;
                adj.entry(u).or_default().push(v);
            }
            let mut q: VecDeque<i64> = indeg
                .iter()
                .filter_map(|(&k, &d)| (d == 0).then_some(k))
                .collect();
            let mut visited = 0usize;
            while let Some(u) = q.pop_front() {
                visited += 1;
                if let Some(nexts) = adj.get(&u) {
                    for &v in nexts {
                        if let Some(d) = indeg.get_mut(&v) {
                            *d -= 1;
                            if *d == 0 {
                                q.push_back(v);
                            }
                        }
                    }
                }
            }
            if visited < indeg.len() {
                findings.push(AuditFinding {
                    severity: "error".into(),
                    check: "dep_cycle".into(),
                    message: format!(
                        "dependency cycle detected involving {} task(s)",
                        indeg.len() - visited
                    ),
                });
            }
        }

        check_chain(&self.conn, deep, &mut findings)?;
        let holds: i64 = self
            .conn
            .query_row(
                "SELECT count(*) FROM work_legacy WHERE reviewed_at IS NULL",
                [],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        if holds > 0 {
            findings.push(AuditFinding {
                severity: "warning".into(),
                check: "legacy_review".into(),
                message: format!("{holds} legacy records require review; inspect conflicts"),
            });
        }
        if self.restore_required()? {
            findings.push(AuditFinding {
                severity: "warning".into(),
                check: "restore".into(),
                message: "restored authority: run sync --recover before publication".into(),
            });
        }
        let ok = findings.iter().all(|f| f.severity != "error");
        Ok(AuditReport {
            ok,
            head_event_id,
            head_digest,
            deep_checked: deep,
            findings,
        })
    }

    /// Safe SQLite online backup with SHA-256 verification.
    pub fn backup(&self, dest: &Path) -> PtResult<BackupReceipt> {
        Self::backup_existing(&self.path, dest)
    }

    /// Use a separate, read-only snapshot, including during an IMMEDIATE migration.
    pub fn backup_existing(src: &Path, dest: &Path) -> PtResult<BackupReceipt> {
        use rusqlite::{OpenFlags, backup::StepResult};
        let reader = Connection::open_with_flags(src, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(map_sql_err)?;
        crate::configure_connection(&reader, true)?;
        let snapshot = reader.unchecked_transaction().map_err(map_sql_err)?;
        let version = crate::authority_version(&snapshot, src)?;
        crate::reject_sidecars(dest)?;
        if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::File::create_new(dest)?;
        let mut copy = Connection::open_with_flags(dest, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(map_sql_err)?;
        {
            let backup = Backup::new(&snapshot, &mut copy).map_err(map_sql_err)?;
            let mut retries = 0;
            loop {
                match backup.step(256).map_err(map_sql_err)? {
                    StepResult::Done => break,
                    StepResult::More => {}
                    StepResult::Busy | StepResult::Locked if retries < 100 => {
                        retries += 1;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    _ => return Err(PtError::busy("SQLite backup could not finish")),
                }
            }
        }
        snapshot.commit().map_err(map_sql_err)?;
        if crate::authority_version(&copy, dest)? != version {
            return Err(PtError::schema_mismatch("copy version mismatch"));
        }
        if version == papertiger_core::SCHEMA_VERSION {
            crate::validate_open(&copy, dest, true)?;
            write_guard::admit_connection(&copy)?;
            copy.execute("INSERT INTO meta(key,value) VALUES ('sync_restore_required','1') ON CONFLICT(key) DO UPDATE SET value='1'",[]).map_err(map_sql_err)?;
        }
        crate::schema::check_integrity(&copy)?;
        let (head_event_id, head_digest) = if version == 14 {
            (
                copy.query_row("SELECT coalesce(max(event_id),0) FROM events", [], |r| {
                    r.get(0)
                })
                .map_err(map_sql_err)?,
                String::new(),
            )
        } else {
            verify_chain(&copy)?;
            read_head(&copy)?
        };
        let blocked: i64 = copy
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        if blocked != 0 {
            return Err(PtError::busy("backup checkpoint blocked"));
        }
        copy.close().map_err(|(_, err)| map_sql_err(err))?;
        crate::reject_sidecars(dest)?;
        let (sha256, bytes) = hash_file_sha256(dest)?;
        Ok(BackupReceipt {
            schema_version: version,
            commitment_available: version != 14,
            destination: dest.display().to_string(),
            sha256,
            bytes,
            head_event_id,
            head_digest,
        })
    }

    pub fn export_json(&self) -> PtResult<serde_json::Value> {
        let (head_event_id, head_digest) = self.head_commitment()?;
        let plans = self.list_plans()?;

        let mut tasks = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT task_id, seq, plan_id, parent_id, replacement_task_id, title, intent,
                            kind, result, status, priority, created_at, updated_at
                     FROM tasks ORDER BY seq ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                tasks.push(serde_json::json!({
                    "task_id": r.get::<_, i64>(0).map_err(map_sql_err)?,
                    "seq": r.get::<_, i64>(1).map_err(map_sql_err)?,
                    "plan_id": r.get::<_, i64>(2).map_err(map_sql_err)?,
                    "parent_id": r.get::<_, Option<i64>>(3).map_err(map_sql_err)?,
                    "replacement_task_id": r.get::<_, Option<i64>>(4).map_err(map_sql_err)?,
                    "title": r.get::<_, String>(5).map_err(map_sql_err)?,
                    "intent": r.get::<_, String>(6).map_err(map_sql_err)?,
                    "kind": r.get::<_, String>(7).map_err(map_sql_err)?,
                    "result": r.get::<_, Option<String>>(8).map_err(map_sql_err)?,
                    "status": r.get::<_, String>(9).map_err(map_sql_err)?,
                    "priority": r.get::<_, String>(10).map_err(map_sql_err)?,
                    "created_at": r.get::<_, String>(11).map_err(map_sql_err)?,
                    "updated_at": r.get::<_, String>(12).map_err(map_sql_err)?,
                }));
            }
        }

        let mut tags = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT task_id, tag FROM task_tags ORDER BY task_id, tag")
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                tags.push(serde_json::json!([
                    r.get::<_, i64>(0).map_err(map_sql_err)?,
                    r.get::<_, String>(1).map_err(map_sql_err)?,
                ]));
            }
        }

        let mut deps = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT task_id, depends_on FROM deps ORDER BY task_id, depends_on")
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                deps.push(serde_json::json!([
                    r.get::<_, i64>(0).map_err(map_sql_err)?,
                    r.get::<_, i64>(1).map_err(map_sql_err)?,
                ]));
            }
        }

        let mut gates = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT task_id, name, kind, requirement, status, evidence_locator, evidence_sha256, note, resolved_at
                     FROM gates ORDER BY gate_id ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                gates.push(serde_json::json!({
                    "task_id": r.get::<_, i64>(0).map_err(map_sql_err)?,
                    "name": r.get::<_, String>(1).map_err(map_sql_err)?,
                    "kind": r.get::<_, String>(2).map_err(map_sql_err)?,
                    "requirement": r.get::<_, String>(3).map_err(map_sql_err)?,
                    "status": r.get::<_, String>(4).map_err(map_sql_err)?,
                    "evidence_locator": r.get::<_, Option<String>>(5).map_err(map_sql_err)?,
                    "evidence_sha256": r.get::<_, Option<String>>(6).map_err(map_sql_err)?,
                    "note": r.get::<_, Option<String>>(7).map_err(map_sql_err)?,
                    "resolved_at": r.get::<_, Option<String>>(8).map_err(map_sql_err)?,
                }));
            }
        }

        let mut commits = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT task_id, repository, commit_oid, note, recorded_at
                     FROM commit_associations ORDER BY commit_association_id ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                commits.push(serde_json::json!({
                    "task_id": r.get::<_, i64>(0).map_err(map_sql_err)?,
                    "repository": r.get::<_, String>(1).map_err(map_sql_err)?,
                    "commit_oid": r.get::<_, String>(2).map_err(map_sql_err)?,
                    "note": r.get::<_, Option<String>>(3).map_err(map_sql_err)?,
                    "recorded_at": r.get::<_, String>(4).map_err(map_sql_err)?,
                }));
            }
        }

        let mut events = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT event_id, at, actor, entity, entity_id, entity_plan, entity_seq, gate_name, kind, why, payload
                     FROM events ORDER BY event_id ASC",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                events.push(serde_json::json!({
                    "event_id": r.get::<_, i64>(0).map_err(map_sql_err)?,
                    "at": r.get::<_, String>(1).map_err(map_sql_err)?,
                    "actor": r.get::<_, String>(2).map_err(map_sql_err)?,
                    "entity": r.get::<_, String>(3).map_err(map_sql_err)?,
                    "entity_id": r.get::<_, Option<i64>>(4).map_err(map_sql_err)?,
                    "entity_plan": r.get::<_, Option<String>>(5).map_err(map_sql_err)?,
                    "entity_seq": r.get::<_, Option<i64>>(6).map_err(map_sql_err)?,
                    "gate_name": r.get::<_, Option<String>>(7).map_err(map_sql_err)?,
                    "kind": r.get::<_, String>(8).map_err(map_sql_err)?,
                    "why": r.get::<_, Option<String>>(9).map_err(map_sql_err)?,
                    "payload": r.get::<_, Option<String>>(10).map_err(map_sql_err)?,
                }));
            }
        }

        Ok(serde_json::json!({
            "format": "papertiger.export.v2",
            "head_event_id": head_event_id,
            "head_digest": head_digest,
            "plans": plans,
            "tasks": tasks,
            "tags": tags,
            "deps": deps,
            "gates": gates,
            "commits": commits,
            "events": events,
        }))
    }

    pub fn import_json(&mut self, data: &serde_json::Value) -> PtResult<ImportReceipt> {
        if self.read_only {
            return Err(PtError::invalid_state(
                "cannot import into a read-only handle",
            ));
        }
        write_guard::admit_connection(&self.conn)?;

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        for table in write_guard::GUARDED_TABLES {
            let filter = if *table == "meta" {
                " WHERE key NOT IN ('authority','schema_version')"
            } else {
                ""
            };
            if tx
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table}{filter})"),
                    [],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(map_sql_err)?
            {
                return Err(PtError::conflict(
                    "refusing to import into a non-empty Papertiger authority",
                ));
            }
        }
        tx.execute_batch("PRAGMA defer_foreign_keys = ON;")
            .map_err(map_sql_err)?;

        let plans = data["plans"]
            .as_array()
            .ok_or_else(|| PtError::invalid("export JSON missing 'plans' array"))?;
        for p in plans {
            tx.execute(
                "INSERT INTO plans (plan_id, slug, title, intent, status, created_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    p["plan_id"].as_i64(),
                    p["slug"].as_str(),
                    p["title"].as_str(),
                    p["intent"].as_str().unwrap_or(""),
                    p["status"].as_str().unwrap_or("active"),
                    p["created_at"].as_str(),
                    p["updated_at"].as_str(),
                ],
            )
            .map_err(map_sql_err)?;
        }

        let tasks = data["tasks"]
            .as_array()
            .ok_or_else(|| PtError::invalid("export JSON missing 'tasks' array"))?;
        for t in tasks {
            tx.execute(
                "INSERT INTO tasks (task_id, seq, plan_id, parent_id, replacement_task_id, title, intent, kind, result, status, priority, created_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    t["task_id"].as_i64(),
                    t["seq"].as_i64(),
                    t["plan_id"].as_i64(),
                    t["parent_id"].as_i64(),
                    t["replacement_task_id"].as_i64(),
                    t["title"].as_str(),
                    t["intent"].as_str().unwrap_or(""),
                    t["kind"].as_str(),
                    t["result"].as_str(),
                    t["status"].as_str(),
                    t["priority"].as_str().unwrap_or("next"),
                    t["created_at"].as_str(),
                    t["updated_at"].as_str(),
                ],
            )
            .map_err(map_sql_err)?;
        }

        if let Some(tags) = data["tags"].as_array() {
            for pair in tags {
                if let (Some(tid), Some(tag)) = (pair[0].as_i64(), pair[1].as_str()) {
                    tx.execute(
                        "INSERT OR IGNORE INTO task_tags (task_id, tag) VALUES (?1, ?2)",
                        params![tid, tag],
                    )
                    .map_err(map_sql_err)?;
                }
            }
        }
        if let Some(deps) = data["deps"].as_array() {
            for pair in deps {
                if let (Some(tid), Some(dep)) = (pair[0].as_i64(), pair[1].as_i64()) {
                    tx.execute(
                        "INSERT OR IGNORE INTO deps (task_id, depends_on) VALUES (?1, ?2)",
                        params![tid, dep],
                    )
                    .map_err(map_sql_err)?;
                }
            }
        }
        if let Some(gates) = data["gates"].as_array() {
            for g in gates {
                tx.execute(
                    "INSERT INTO gates (task_id, name, kind, requirement, status, evidence_locator, evidence_sha256, note, resolved_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        g["task_id"].as_i64(),
                        g["name"].as_str(),
                        g["kind"].as_str(),
                        g["requirement"].as_str(),
                        g["status"].as_str(),
                        g["evidence_locator"].as_str(),
                        g["evidence_sha256"].as_str(),
                        g["note"].as_str(),
                        g["resolved_at"].as_str(),
                    ],
                )
                .map_err(map_sql_err)?;
            }
        }
        if let Some(commits) = data["commits"].as_array() {
            for c in commits {
                tx.execute(
                    "INSERT OR IGNORE INTO commit_associations (task_id, repository, commit_oid, note, recorded_at)
                     VALUES (?1,?2,?3,?4,?5)",
                    params![
                        c["task_id"].as_i64(),
                        c["repository"].as_str(),
                        c["commit_oid"].as_str(),
                        c["note"].as_str(),
                        c["recorded_at"].as_str(),
                    ],
                )
                .map_err(map_sql_err)?;
            }
        }

        let events = data["events"]
            .as_array()
            .ok_or_else(|| PtError::invalid("export JSON missing 'events' array"))?;
        for e in events {
            tx.execute(
                "INSERT INTO events (event_id, at, actor, entity, entity_id, entity_plan, entity_seq, gate_name, kind, why, payload)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![
                    e["event_id"].as_i64(),
                    e["at"].as_str(),
                    e["actor"].as_str(),
                    e["entity"].as_str(),
                    e["entity_id"].as_i64(),
                    e["entity_plan"].as_str(),
                    e["entity_seq"].as_i64(),
                    e["gate_name"].as_str(),
                    e["kind"].as_str(),
                    e["why"].as_str(),
                    e["payload"].as_str(),
                ],
            )
            .map_err(map_sql_err)?;
        }

        rebuild_commitments(&tx)?;
        rebuild_all_projections(&tx)?;
        rebuild_fts(&tx)?;
        tx.commit().map_err(map_sql_err)?;

        Ok(ImportReceipt {
            plans: plans.len(),
            tasks: tasks.len(),
            events: events.len(),
        })
    }

    pub fn load_task(&self, seq: i64) -> PtResult<Task> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT t.task_id, t.seq, t.kind, p.slug, pt.kind, pt.seq, rt.kind, rt.seq,
                        t.title, t.intent, t.result, t.status, t.priority, t.created_at, t.updated_at,
                        COALESCE(ts.revision, 1), ts.claim_session, ts.claim_expires_at, ts.claim_epoch,
                        twb.work_uid
                 FROM tasks t
                 JOIN plans p ON p.plan_id = t.plan_id
                 LEFT JOIN task_summary ts ON ts.task_id = t.task_id
                 LEFT JOIN tasks pt ON pt.task_id = t.parent_id
                 LEFT JOIN tasks rt ON rt.task_id = t.replacement_task_id
                 LEFT JOIN task_work_bindings twb ON twb.task_id = t.task_id
                 WHERE t.seq = ?1",
            )
            .map_err(map_sql_err)?
            .query_row([seq], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, String>(13)?,
                    r.get::<_, String>(14)?,
                    r.get::<_, i64>(15)?,
                    r.get::<_, Option<String>>(16)?,
                    r.get::<_, Option<String>>(17)?,
                    r.get::<_, Option<i64>>(18)?,
                    r.get::<_, Option<String>>(19)?,
                ))
            })
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| PtError::not_found(format!("task #{seq} not found")))?;

        let kind = TaskKind::parse_any(&row.2)?;
        let parent = match (row.4, row.5) {
            (Some(pk), Some(ps)) => Some(TaskKind::parse_any(&pk)?.format_handle(ps)),
            _ => None,
        };
        let replaced_by = match (row.6, row.7) {
            (Some(rk), Some(rs)) => Some(TaskKind::parse_any(&rk)?.format_handle(rs)),
            _ => None,
        };
        Ok(Task {
            task_id: row.0,
            seq: row.1,
            handle: kind.format_handle(row.1),
            uid: row.19,
            plan: row.3,
            parent,
            replaced_by,
            title: row.8,
            intent: row.9,
            kind,
            result: row.10,
            status: TaskStatus::parse(&row.11)?,
            priority: Priority::parse(&row.12)?,
            revision: row.15,
            created_at: row.13,
            updated_at: row.14,
            claim_session: row.16,
            claim_expires_at: row.17,
            claim_epoch: row.18.filter(|&e| e > 0),
        })
    }
}

pub(crate) fn resolve_optional_plan_id(
    conn: &Connection,
    slug: Option<&str>,
) -> PtResult<Option<i64>> {
    let Some(s) = slug else {
        return Ok(None);
    };
    let id: i64 = conn
        .prepare_cached("SELECT plan_id FROM plans WHERE slug=?1")
        .map_err(map_sql_err)?
        .query_row([s], |r| r.get(0))
        .optional()
        .map_err(map_sql_err)?
        .ok_or_else(|| PtError::not_found(format!("plan '{s}' not found")))?;
    Ok(Some(id))
}

fn collect_compact_tasks(
    conn: &Connection,
    rows: &mut rusqlite::Rows<'_>,
    load_blockers: bool,
) -> PtResult<Vec<CompactTask>> {
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(map_sql_err)? {
        let task_id: i64 = r.get(0).map_err(map_sql_err)?;
        let seq: i64 = r.get(1).map_err(map_sql_err)?;
        let kind = TaskKind::parse_any(&r.get::<_, String>(2).map_err(map_sql_err)?)?;
        let status = TaskStatus::parse(&r.get::<_, String>(3).map_err(map_sql_err)?)?;
        let priority = Priority::parse(&r.get::<_, String>(4).map_err(map_sql_err)?)?;
        let title: String = r.get(5).map_err(map_sql_err)?;
        let plan: String = r.get(6).map_err(map_sql_err)?;
        let pkind: Option<String> = r.get(7).map_err(map_sql_err)?;
        let pseq: Option<i64> = r.get(8).map_err(map_sql_err)?;
        let parent = match (pkind, pseq) {
            (Some(pk), Some(ps)) => Some(TaskKind::parse_any(&pk)?.format_handle(ps)),
            _ => None,
        };
        let unlocks: i64 = r.get(9).map_err(map_sql_err)?;
        let open_gates: i64 = r.get(10).map_err(map_sql_err)?;
        let claim_session: Option<String> = r.get(11).map_err(map_sql_err)?;
        let latest_note: Option<String> = r
            .get::<_, Option<String>>(12)
            .map_err(map_sql_err)?
            .map(|s| truncate_inline(&s, 140));
        let remote_url: Option<String> = r.get(13).map_err(map_sql_err)?;

        let blockers = if load_blockers {
            let mut bstmt = conn
                .prepare_cached(
                    "SELECT dt.kind, dt.seq FROM deps d
                     JOIN tasks dt ON dt.task_id = d.depends_on
                     WHERE d.task_id = ?1 AND dt.status IN ('proposed','in_progress','rejected')
                     ORDER BY dt.seq ASC",
                )
                .map_err(map_sql_err)?;
            let mut brows = bstmt.query([task_id]).map_err(map_sql_err)?;
            let mut bl = Vec::new();
            while let Some(br) = brows.next().map_err(map_sql_err)? {
                let bk = TaskKind::parse_any(&br.get::<_, String>(0).map_err(map_sql_err)?)?;
                let bs: i64 = br.get(1).map_err(map_sql_err)?;
                bl.push(bk.format_handle(bs));
            }
            if conn
                .prepare_cached("SELECT work_blockers>0 FROM task_summary WHERE task_id=?1")
                .map_err(map_sql_err)?
                .query_row([task_id], |r| r.get::<_, bool>(0))
                .map_err(map_sql_err)?
            {
                bl.push("remote review required".into());
            }
            bl
        } else {
            Vec::new()
        };

        out.push(CompactTask {
            seq,
            handle: kind.format_handle(seq),
            plan,
            title,
            kind,
            status,
            priority,
            parent,
            unlocks: unlocks.max(0) as usize,
            open_gates: open_gates.max(0) as usize,
            blockers,
            claim_session,
            latest_note,
            remote_url,
            evidence_state: None,
        });
    }
    Ok(out)
}

fn collect_tree_rows(
    rows: &mut rusqlite::Rows<'_>,
) -> PtResult<Vec<(i64, Option<i64>, CompactTask)>> {
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(map_sql_err)? {
        let task_id: i64 = r.get(0).map_err(map_sql_err)?;
        let parent_id: Option<i64> = r.get(1).map_err(map_sql_err)?;
        let seq: i64 = r.get(2).map_err(map_sql_err)?;
        let kind = TaskKind::parse_any(&r.get::<_, String>(3).map_err(map_sql_err)?)?;
        let status = TaskStatus::parse(&r.get::<_, String>(4).map_err(map_sql_err)?)?;
        let priority = Priority::parse(&r.get::<_, String>(5).map_err(map_sql_err)?)?;
        let title: String = r.get(6).map_err(map_sql_err)?;
        let plan: String = r.get(7).map_err(map_sql_err)?;
        let unlocks: i64 = r.get(8).map_err(map_sql_err)?;
        let open_gates: i64 = r.get(9).map_err(map_sql_err)?;
        let claim_session: Option<String> = r.get(10).map_err(map_sql_err)?;
        out.push((
            task_id,
            parent_id,
            CompactTask {
                seq,
                handle: kind.format_handle(seq),
                plan,
                title,
                kind,
                status,
                priority,
                parent: None,
                unlocks: unlocks.max(0) as usize,
                open_gates: open_gates.max(0) as usize,
                blockers: Vec::new(),
                claim_session,
                latest_note: None,
                remote_url: None,
                evidence_state: None,
            },
        ));
    }
    Ok(out)
}

fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRecord> {
    let payload_s: Option<String> = r.get(9)?;
    let payload = payload_s
        .as_deref()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    let model = payload
        .as_ref()
        .and_then(|p| p.get("model").and_then(|v| v.as_str()).map(str::to_owned));
    Ok(EventRecord {
        event_id: r.get(0)?,
        at: r.get(1)?,
        actor: r.get(2)?,
        model,
        entity: r.get(3)?,
        entity_plan: r.get(4)?,
        entity_seq: r.get(5)?,
        gate_name: r.get(6)?,
        kind: r.get(7)?,
        why: r.get(8)?,
        payload,
    })
}

fn path_in_scope(changed: &str, scope: &str) -> bool {
    let c = changed.replace('\\', "/");
    let s = scope.replace('\\', "/").trim_end_matches('/').to_owned();
    if s.is_empty() {
        return true;
    }
    if let Some(prefix) = s.strip_suffix("/**") {
        c == prefix || c.starts_with(&format!("{prefix}/"))
    } else if let Some(prefix) = s.strip_suffix("/*") {
        c == prefix || c.starts_with(&format!("{prefix}/"))
    } else {
        c == s || c.starts_with(&format!("{s}/"))
    }
}

pub(crate) fn truncate_inline(s: &str, max_chars: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = flat.chars().count();
    if count <= max_chars {
        flat
    } else {
        let cut: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{cut}…")
    }
}

fn check_chain(conn: &Connection, deep: bool, findings: &mut Vec<AuditFinding>) -> PtResult<()> {
    // 6. Commitment chain count check (fast) + full SHA-256 chain replay under --deep
    let (ev_cnt, com_cnt): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM canonical_events), (SELECT COUNT(*) FROM event_commitments)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(map_sql_err)?;
    if ev_cnt != com_cnt {
        findings.push(AuditFinding {
            severity: "error".into(),
            check: "commitment_count".into(),
            message: format!(
                "event_commitments ({com_cnt}) does not match canonical_events ({ev_cnt})"
            ),
        });
    }

    if deep {
        let mut stmt = conn
                .prepare(
                    "SELECT ce.event_id, ce.at, ce.actor, ce.entity, ce.entity_seq, ce.kind, ce.why, ce.payload, ec.digest
                     FROM canonical_events ce
                     LEFT JOIN event_commitments ec ON ec.event_id = ce.event_id
                     ORDER BY ce.event_id ASC",
                )
                .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        let mut prev: Option<[u8; 32]> = None;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let eid: i64 = r.get(0).map_err(map_sql_err)?;
            let at: String = r.get(1).map_err(map_sql_err)?;
            let actor: String = r.get(2).map_err(map_sql_err)?;
            let entity: String = r.get(3).map_err(map_sql_err)?;
            let entity_seq: Option<i64> = r.get(4).map_err(map_sql_err)?;
            let kind: String = r.get(5).map_err(map_sql_err)?;
            let why: Option<String> = r.get(6).map_err(map_sql_err)?;
            let payload: Option<String> = r.get(7).map_err(map_sql_err)?;
            let stored: Option<Vec<u8>> = r.get(8).map_err(map_sql_err)?;
            let bytes = canonical_event_bytes(
                eid,
                &at,
                &actor,
                &entity,
                entity_seq,
                &kind,
                why.as_deref(),
                payload.as_deref(),
            );
            let expected = chain_commitment(prev.as_ref(), &bytes);
            if stored.as_deref() != Some(expected.as_slice()) {
                findings.push(AuditFinding {
                    severity: "error".into(),
                    check: "commitment_chain".into(),
                    message: format!("commitment digest mismatch at event @{eid}"),
                });
                break;
            }
            prev = Some(expected);
        }
    }

    Ok(())
}
pub(crate) fn verify_chain(conn: &Connection) -> PtResult<()> {
    let mut findings = Vec::new();
    check_chain(conn, true, &mut findings)?;
    if let Some(first) = findings.first() {
        return Err(PtError::schema_mismatch(&first.message));
    }
    Ok(())
}

fn read_head(conn: &Connection) -> PtResult<(i64, String)> {
    let row: Option<(i64, Vec<u8>)> = conn
        .prepare_cached(
            "SELECT event_id, digest FROM event_commitments ORDER BY event_id DESC LIMIT 1",
        )
        .map_err(map_sql_err)?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(map_sql_err)?;
    match row {
        Some((id, bytes)) => Ok((id, hex_encode(&bytes))),
        None => Ok((0, "0".repeat(64))),
    }
}
