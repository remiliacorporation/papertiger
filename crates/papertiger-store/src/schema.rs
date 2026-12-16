//! Schema v16 creation, backed-up v14/v15 in-place migration, and derived projection rebuilds.

use std::collections::HashMap;
use std::path::Path;

use papertiger_core::{
    AUTHORITY_IDENTITY, AUTHORITY_IDENTITY_KEY, Priority, PtError, PtResult, SCHEMA_VERSION,
    TaskStatus, chain_commitment, tokenize_engineering,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::{map_sql_err, write_guard};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InitOutcome {
    Created,
    Current,
    Migrated {
        from: i64,
        to: i64,
        archived_mise_rows: usize,
        archived_work_rows: i64,
        backup: crate::query::BackupReceipt,
    },
}

pub(crate) const CORE_TABLES_DDL: &str = r#"
CREATE TABLE meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE plans (
    plan_id INTEGER PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    intent TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','paused','done','retired')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE tasks (
    task_id INTEGER PRIMARY KEY,
    seq INTEGER NOT NULL UNIQUE,
    plan_id INTEGER NOT NULL REFERENCES plans(plan_id),
    parent_id INTEGER REFERENCES tasks(task_id),
    replacement_task_id INTEGER REFERENCES tasks(task_id),
    title TEXT NOT NULL,
    intent TEXT NOT NULL DEFAULT '',
    kind TEXT NOT NULL CHECK (kind IN ('goal','feature','change','bug','probe','decision','release','work')),
    result TEXT,
    status TEXT NOT NULL DEFAULT 'proposed' CHECK (status IN ('proposed','in_progress','done','retired','rejected')),
    priority TEXT NOT NULL DEFAULT 'next' CHECK (priority IN ('now','next','later')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    pickup_session TEXT,
    pickup_at TEXT,
    pickup_host TEXT,
    pickup_pid INTEGER,
    pickup_process TEXT
);

CREATE TABLE task_tags (
    task_id INTEGER NOT NULL REFERENCES tasks(task_id),
    tag TEXT NOT NULL,
    UNIQUE (task_id, tag)
);

CREATE TABLE deps (
    task_id INTEGER NOT NULL REFERENCES tasks(task_id),
    depends_on INTEGER NOT NULL REFERENCES tasks(task_id),
    UNIQUE (task_id, depends_on),
    CHECK (task_id <> depends_on)
);

CREATE TABLE gates (
    gate_id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES tasks(task_id),
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('test','benchmark','review','capture','fixture','build','doc','external','other')),
    requirement TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','resolved','waived')),
    evidence_locator TEXT,
    evidence_sha256 TEXT,
    note TEXT,
    resolved_at TEXT,
    UNIQUE (task_id, name)
);

CREATE TABLE events (
    event_id INTEGER PRIMARY KEY,
    at TEXT NOT NULL,
    actor TEXT NOT NULL,
    entity TEXT NOT NULL,
    entity_id INTEGER,
    entity_plan TEXT,
    entity_seq INTEGER,
    gate_name TEXT,
    kind TEXT NOT NULL,
    why TEXT,
    payload TEXT
);

CREATE TABLE commit_associations (
    commit_association_id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES tasks(task_id),
    repository TEXT NOT NULL,
    commit_oid TEXT NOT NULL,
    note TEXT,
    recorded_at TEXT NOT NULL,
    UNIQUE (task_id, repository, commit_oid)
);

CREATE TABLE external_references (
    reference_id INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES tasks(task_id),
    kind TEXT NOT NULL CHECK (kind IN ('pull_request','issue','review','adr','input','other')),
    locator TEXT NOT NULL,
    sha256 TEXT,
    note TEXT,
    recorded_at TEXT NOT NULL,
    UNIQUE (task_id, kind, locator)
);

CREATE TABLE event_quarantines (
    event_id INTEGER PRIMARY KEY REFERENCES events(event_id),
    recovery_event_id INTEGER NOT NULL UNIQUE REFERENCES events(event_id),
    CHECK (event_id < recovery_event_id)
);
"#;

pub(crate) const V15_ADDITIONS_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS event_commitments (
    event_id INTEGER PRIMARY KEY REFERENCES events(event_id),
    digest BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_key TEXT PRIMARY KEY,
    actor TEXT NOT NULL,
    harness TEXT,
    provider TEXT,
    model TEXT,
    reasoning_effort TEXT,
    source TEXT NOT NULL DEFAULT 'unobserved',
    first_seen_at TEXT NOT NULL,
    last_seen_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS task_summary (
    task_id INTEGER PRIMARY KEY REFERENCES tasks(task_id),
    plan_id INTEGER NOT NULL,
    seq INTEGER NOT NULL UNIQUE,
    revision INTEGER NOT NULL DEFAULT 1,
    last_event_id INTEGER,
    last_note_id INTEGER,
    last_structural_event_id INTEGER,
    open_children INTEGER NOT NULL DEFAULT 0,
    total_children INTEGER NOT NULL DEFAULT 0,
    open_deps INTEGER NOT NULL DEFAULT 0,
    external_blockers INTEGER NOT NULL DEFAULT 0,
    open_gates INTEGER NOT NULL DEFAULT 0,
    immediate_unlocks INTEGER NOT NULL DEFAULT 0,
    readiness INTEGER NOT NULL DEFAULT 0,
    priority_rank INTEGER NOT NULL DEFAULT 1,
    claim_session TEXT,
    claim_expires_at TEXT,
    claim_epoch INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS plan_summary (
    plan_id INTEGER PRIMARY KEY REFERENCES plans(plan_id),
    proposed INTEGER NOT NULL DEFAULT 0,
    in_progress INTEGER NOT NULL DEFAULT 0,
    done INTEGER NOT NULL DEFAULT 0,
    retired INTEGER NOT NULL DEFAULT 0,
    rejected INTEGER NOT NULL DEFAULT 0,
    ready_count INTEGER NOT NULL DEFAULT 0,
    open_by_kind_json TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS evidence_receipts (
    receipt_id TEXT PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES tasks(task_id),
    gate_name TEXT,
    scheme TEXT NOT NULL,
    locator TEXT NOT NULL,
    digest TEXT,
    subject_commit TEXT,
    declared_scope_json TEXT NOT NULL DEFAULT '[]',
    outcome TEXT NOT NULL DEFAULT 'recorded',
    authority TEXT NOT NULL DEFAULT 'agent_report',
    metadata_json TEXT,
    recorded_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS work_items (
    work_uid TEXT PRIMARY KEY,
    authority_kind TEXT NOT NULL DEFAULT 'github',
    title TEXT NOT NULL,
    contract_json TEXT NOT NULL,
    definition_digest TEXT NOT NULL,
    acceptance_digest TEXT NOT NULL,
    revision_digest TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS task_work_bindings (
    task_id INTEGER PRIMARY KEY REFERENCES tasks(task_id),
    work_uid TEXT NOT NULL UNIQUE REFERENCES work_items(work_uid),
    bound_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS work_bindings (
    work_uid TEXT NOT NULL REFERENCES work_items(work_uid),
    backend TEXT NOT NULL,
    repository TEXT NOT NULL,
    remote_node_id TEXT,
    remote_number INTEGER,
    remote_url TEXT,
    base_revision TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (work_uid, backend, repository)
);

CREATE TABLE IF NOT EXISTS work_revisions (
    revision_digest TEXT NOT NULL,
    work_uid TEXT NOT NULL REFERENCES work_items(work_uid),
    contract_json TEXT NOT NULL,
    source TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    PRIMARY KEY (work_uid, revision_digest)
);

CREATE TABLE IF NOT EXISTS work_observations (
    work_uid TEXT PRIMARY KEY REFERENCES work_items(work_uid),
    source TEXT NOT NULL,
    remote_state TEXT NOT NULL,
    assignees_json TEXT NOT NULL DEFAULT '[]',
    labels_json TEXT NOT NULL DEFAULT '[]',
    linked_prs_json TEXT NOT NULL DEFAULT '[]',
    body_digest TEXT NOT NULL,
    structured_complete INTEGER NOT NULL DEFAULT 1,
    observed_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS work_conflicts (
    conflict_id TEXT PRIMARY KEY,
    work_uid TEXT NOT NULL REFERENCES work_items(work_uid),
    field TEXT NOT NULL,
    base_value TEXT NOT NULL,
    local_value TEXT NOT NULL,
    remote_value TEXT NOT NULL,
    invalidates_proofs INTEGER NOT NULL DEFAULT 0,
    resolution TEXT,
    detected_at TEXT NOT NULL,
    resolved_at TEXT
);

CREATE TABLE IF NOT EXISTS sync_outbox (
    operation_id TEXT PRIMARY KEY,
    work_uid TEXT NOT NULL REFERENCES work_items(work_uid),
    backend TEXT NOT NULL,
    repository TEXT NOT NULL,
    op_kind TEXT NOT NULL,
    expected_revision TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',
    attempts INTEGER NOT NULL DEFAULT 0,
    remote_receipt TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS mutation_requests (
    request_id TEXT PRIMARY KEY,
    request_digest TEXT NOT NULL,
    receipt_json TEXT NOT NULL,
    committed_at TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS task_fts USING fts5(
    title,
    identifiers,
    tags,
    intent,
    result,
    tokenize='unicode61',
    prefix='2 3 4'
);

CREATE VIRTUAL TABLE IF NOT EXISTS event_fts USING fts5(
    task_seq UNINDEXED,
    event_id UNINDEXED,
    rationale,
    tokenize='unicode61',
    prefix='2 3 4'
);

CREATE INDEX IF NOT EXISTS idx_tasks_plan ON tasks(plan_id);
CREATE INDEX IF NOT EXISTS idx_tasks_parent ON tasks(parent_id);
CREATE INDEX IF NOT EXISTS idx_tasks_plan_status ON tasks(plan_id, status);
CREATE INDEX IF NOT EXISTS idx_tasks_unfinished ON tasks(seq) WHERE status IN ('proposed','in_progress');
CREATE INDEX IF NOT EXISTS idx_tasks_replacement ON tasks(replacement_task_id) WHERE replacement_task_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_task_tags_reverse ON task_tags(tag, task_id);
CREATE INDEX IF NOT EXISTS idx_deps_depends_on ON deps(depends_on);
CREATE INDEX IF NOT EXISTS idx_gates_status ON gates(status);
CREATE INDEX IF NOT EXISTS idx_events_entity ON events(entity, entity_id);
CREATE INDEX IF NOT EXISTS idx_events_entity_seq ON events(entity_seq, event_id);
CREATE INDEX IF NOT EXISTS idx_events_quarantine ON events(event_id) WHERE kind = 'quarantine_event';
CREATE INDEX IF NOT EXISTS idx_events_notes ON events(entity_seq, event_id DESC) WHERE kind = 'note';
CREATE INDEX IF NOT EXISTS idx_events_notes_global ON events(event_id DESC) WHERE kind = 'note';
CREATE INDEX IF NOT EXISTS idx_commit_associations_lookup ON commit_associations(repository, commit_oid);
CREATE INDEX IF NOT EXISTS idx_commit_associations_oid ON commit_associations(commit_oid);
CREATE INDEX IF NOT EXISTS idx_external_references_locator ON external_references(locator, task_id);
CREATE INDEX IF NOT EXISTS idx_focus_ready ON task_summary(plan_id, readiness, priority_rank, immediate_unlocks DESC, seq);
CREATE INDEX IF NOT EXISTS idx_summary_ready_global ON task_summary(priority_rank, immediate_unlocks DESC, seq) WHERE readiness = 0;
CREATE INDEX IF NOT EXISTS idx_summary_blocked_global ON task_summary(priority_rank, seq) WHERE readiness = 1;
CREATE INDEX IF NOT EXISTS idx_tasks_in_progress ON tasks(plan_id, seq) WHERE status = 'in_progress';
CREATE INDEX IF NOT EXISTS idx_evidence_task ON evidence_receipts(task_id, recorded_at DESC);
CREATE INDEX IF NOT EXISTS idx_work_conflicts_open ON work_conflicts(work_uid) WHERE resolution IS NULL;
CREATE INDEX IF NOT EXISTS idx_sync_outbox_pending ON sync_outbox(state, created_at) WHERE state = 'pending';
"#;

const V16_DDL: &str = include_str!("v16.sql");

pub(crate) fn init_or_migrate(
    conn: &Connection,
    path: &Path,
    fresh: bool,
    backup: Option<&Path>,
) -> PtResult<InitOutcome> {
    write_guard::admit_connection(conn)?;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let outcome = if fresh {
        if tx
            .query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(map_sql_err)?
            != 0
        {
            return Err(PtError::schema_mismatch("expected a new, empty file"));
        }
        tx.execute_batch(CORE_TABLES_DDL).map_err(map_sql_err)?;
        tx.execute_batch(V15_ADDITIONS_DDL).map_err(map_sql_err)?;
        upgrade_v15(&tx)?;
        write_guard::install(&tx)?;
        tx.execute(
            "INSERT INTO meta(key,value) VALUES (?1,?2),('schema_version',?3)",
            params![
                AUTHORITY_IDENTITY_KEY,
                AUTHORITY_IDENTITY,
                SCHEMA_VERSION.to_string()
            ],
        )
        .map_err(map_sql_err)?;
        InitOutcome::Created
    } else {
        let version = crate::authority_version(&tx, path)?;
        if version == SCHEMA_VERSION {
            if backup.is_some() {
                return Err(PtError::invalid(
                    "init --backup requires v14 or v15; use backup for current authorities",
                ));
            }
            crate::validate_open(&tx, path, true)?;
            InitOutcome::Current
        } else {
            let dest = backup.ok_or_else(|| crate::migration_required(path, version))?;
            if version == 15 && !write_guard::check_v15(&tx)?.is_clean() {
                return Err(PtError::write_guard(
                    "refusing migration with v15 guard drift",
                ));
            }
            // No schema or data writes until the separate reader's copy has been verified.
            let receipt = crate::Store::backup_existing(path, dest)?;
            let archived_mise_rows = if version == 14 { upgrade_v14(&tx)? } else { 0 };
            let archived_work_rows = upgrade_v15(&tx)?;
            write_guard::install(&tx)?;
            if version == 14 {
                rebuild_commitments(&tx)?;
                rebuild_all_projections(&tx)?;
                rebuild_fts(&tx)?;
            } else {
                crate::work_store::refresh_held_tasks(&tx)?;
            }
            check_integrity(&tx)?;
            crate::query::verify_chain(&tx)?;
            if !write_guard::check_drift(&tx)?.is_clean() {
                return Err(PtError::write_guard("migration guard verification failed"));
            }
            if tx
                .execute(
                    "UPDATE meta SET value=?1 WHERE key='schema_version'",
                    params![SCHEMA_VERSION.to_string()],
                )
                .map_err(map_sql_err)?
                != 1
            {
                return Err(PtError::schema_mismatch("missing schema version"));
            }
            InitOutcome::Migrated {
                from: version,
                to: SCHEMA_VERSION,
                archived_mise_rows,
                archived_work_rows,
                backup: receipt,
            }
        }
    };
    tx.commit().map_err(map_sql_err)?;
    enable_wal(conn)?;
    Ok(outcome)
}

pub(crate) fn check_integrity(conn: &Connection) -> PtResult<()> {
    if conn
        .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
        .map_err(map_sql_err)?
        != "ok"
        || conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
                [],
                |r| r.get::<_, bool>(0),
            )
            .map_err(map_sql_err)?
    {
        return Err(PtError::schema_mismatch(
            "database integrity or foreign key check failed",
        ));
    }
    Ok(())
}
fn upgrade_v15(conn: &Connection) -> PtResult<i64> {
    conn.execute_batch(V16_DDL).map_err(map_sql_err)?;
    let (old, new): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM old_bindings)+(SELECT count(*) FROM old_observations)
            +(SELECT count(*) FROM old_conflicts)+(SELECT count(*) FROM old_outbox),
            (SELECT count(*) FROM work_legacy)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(map_sql_err)?;
    if old != new {
        return Err(PtError::schema_mismatch(
            "work migration row count mismatch",
        ));
    }
    conn.execute_batch("DROP TABLE old_outbox; DROP TABLE old_conflicts; DROP TABLE old_observations; DROP TABLE old_bindings;").map_err(map_sql_err)?;
    Ok(new)
}

fn enable_wal(conn: &Connection) -> PtResult<()> {
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .map_err(map_sql_err)?;
    if !matches!(mode.as_str(), "wal" | "memory") {
        let actual: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        if actual != "wal" {
            return Err(PtError::invalid_state("could not enable SQLite WAL mode"));
        }
    }
    Ok(())
}

/// Losslessly upgrade a v14 Papertiger authority to v15.
/// Preserves every historical row, archives any legacy Mise projections into `meta`,
/// builds O(1) chained `event_commitments`, materializes `task_summary` + `plan_summary`,
/// and builds dual FTS5 indexes (`task_fts` + `event_fts`).
fn upgrade_v14(tx: &Connection) -> PtResult<usize> {
    // Drop legacy v14 triggers before schema additions
    let old_triggers: Vec<String> = {
        let mut stmt = tx
            .prepare("SELECT name FROM sqlite_schema WHERE type='trigger'")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?
    };
    for name in old_triggers {
        let escaped = name.replace('"', "\"\"");
        tx.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{escaped}\";"))
            .map_err(map_sql_err)?;
    }

    // Archive any legacy task_mise_projections rows losslessly into meta before dropping the table
    let has_mise_table: bool = tx
        .query_row(
            "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='task_mise_projections'",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(map_sql_err)?
        .unwrap_or(false);
    let mut archived_mise_rows = 0usize;
    if has_mise_table {
        let mut rows_json = Vec::new();
        {
            let mut stmt = tx
                .prepare("SELECT projection_sha256, task_id, campaign_id, manifest_sha256, candidate_id, nomination_id, disposition, projection_json, recorded_by, recorded_at FROM task_mise_projections ORDER BY recorded_at, projection_sha256")
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                rows_json.push(serde_json::json!({
                    "projection_sha256": r.get::<_, String>(0).map_err(map_sql_err)?,
                    "task_id": r.get::<_, i64>(1).map_err(map_sql_err)?,
                    "campaign_id": r.get::<_, String>(2).map_err(map_sql_err)?,
                    "manifest_sha256": r.get::<_, String>(3).map_err(map_sql_err)?,
                    "candidate_id": r.get::<_, String>(4).map_err(map_sql_err)?,
                    "nomination_id": r.get::<_, Option<String>>(5).map_err(map_sql_err)?,
                    "disposition": r.get::<_, String>(6).map_err(map_sql_err)?,
                    "projection_json": r.get::<_, String>(7).map_err(map_sql_err)?,
                    "recorded_by": r.get::<_, String>(8).map_err(map_sql_err)?,
                    "recorded_at": r.get::<_, String>(9).map_err(map_sql_err)?,
                }));
            }
        }
        archived_mise_rows = rows_json.len();
        if archived_mise_rows > 0 {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('legacy_mise_projections_v14', ?1)",
                params![serde_json::Value::Array(rows_json).to_string()],
            )
            .map_err(map_sql_err)?;
        }
        tx.execute_batch("DROP TABLE task_mise_projections;")
            .map_err(map_sql_err)?;
    }

    // Install v15 tables, FTS5 virtual tables, and indexes
    tx.execute_batch(V15_ADDITIONS_DDL).map_err(map_sql_err)?;

    Ok(archived_mise_rows)
}

/// Canonical byte representation of one event row for incremental SHA-256 chaining.
#[allow(clippy::too_many_arguments)]
pub(crate) fn canonical_event_bytes(
    event_id: i64,
    at: &str,
    actor: &str,
    entity: &str,
    entity_seq: Option<i64>,
    kind: &str,
    why: Option<&str>,
    payload: Option<&str>,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(
        64 + at.len()
            + actor.len()
            + entity.len()
            + kind.len()
            + why.map_or(0, str::len)
            + payload.map_or(0, str::len),
    );
    buf.extend_from_slice(&event_id.to_be_bytes());
    buf.push(0);
    buf.extend_from_slice(at.as_bytes());
    buf.push(0);
    buf.extend_from_slice(actor.as_bytes());
    buf.push(0);
    buf.extend_from_slice(entity.as_bytes());
    buf.push(0);
    if let Some(seq) = entity_seq {
        buf.extend_from_slice(&seq.to_be_bytes());
    }
    buf.push(0);
    buf.extend_from_slice(kind.as_bytes());
    buf.push(0);
    if let Some(w) = why {
        buf.extend_from_slice(w.as_bytes());
    }
    buf.push(0);
    if let Some(p) = payload {
        buf.extend_from_slice(p.as_bytes());
    }
    buf
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn append_commitment_row(
    conn: &Connection,
    event_id: i64,
    at: &str,
    actor: &str,
    entity: &str,
    entity_seq: Option<i64>,
    kind: &str,
    why: Option<&str>,
    payload: Option<&str>,
) -> PtResult<[u8; 32]> {
    let prev: Option<Vec<u8>> = conn
        .prepare_cached("SELECT digest FROM event_commitments ORDER BY event_id DESC LIMIT 1")
        .map_err(map_sql_err)?
        .query_row([], |r| r.get(0))
        .optional()
        .map_err(map_sql_err)?;
    let prev_arr: Option<[u8; 32]> = prev.and_then(|v| v.try_into().ok());
    let bytes = canonical_event_bytes(event_id, at, actor, entity, entity_seq, kind, why, payload);
    let digest = chain_commitment(prev_arr.as_ref(), &bytes);
    conn.prepare_cached("INSERT INTO event_commitments (event_id, digest) VALUES (?1, ?2)")
        .map_err(map_sql_err)?
        .execute(params![event_id, digest.as_slice()])
        .map_err(map_sql_err)?;
    Ok(digest)
}

pub fn rebuild_commitments(conn: &Connection) -> PtResult<()> {
    conn.execute("DELETE FROM event_commitments", [])
        .map_err(map_sql_err)?;
    let mut stmt = conn
        .prepare(
            "SELECT event_id, at, actor, entity, entity_seq, kind, why, payload FROM canonical_events ORDER BY event_id ASC",
        )
        .map_err(map_sql_err)?;
    let mut insert = conn
        .prepare("INSERT INTO event_commitments (event_id, digest) VALUES (?1, ?2)")
        .map_err(map_sql_err)?;
    let mut prev: Option<[u8; 32]> = None;
    let mut rows = stmt.query([]).map_err(map_sql_err)?;
    while let Some(r) = rows.next().map_err(map_sql_err)? {
        let event_id: i64 = r.get(0).map_err(map_sql_err)?;
        let at: String = r.get(1).map_err(map_sql_err)?;
        let actor: String = r.get(2).map_err(map_sql_err)?;
        let entity: String = r.get(3).map_err(map_sql_err)?;
        let entity_seq: Option<i64> = r.get(4).map_err(map_sql_err)?;
        let kind: String = r.get(5).map_err(map_sql_err)?;
        let why: Option<String> = r.get(6).map_err(map_sql_err)?;
        let payload: Option<String> = r.get(7).map_err(map_sql_err)?;
        let bytes = canonical_event_bytes(
            event_id,
            &at,
            &actor,
            &entity,
            entity_seq,
            &kind,
            why.as_deref(),
            payload.as_deref(),
        );
        let digest = chain_commitment(prev.as_ref(), &bytes);
        insert
            .execute(params![event_id, digest.as_slice()])
            .map_err(map_sql_err)?;
        prev = Some(digest);
    }
    Ok(())
}

/// Rebuild `task_summary` and `plan_summary` in O(V + E) in-memory Rust over one bulk SQL read.
pub fn rebuild_all_projections(conn: &Connection) -> PtResult<()> {
    conn.execute("DELETE FROM task_summary", [])
        .map_err(map_sql_err)?;
    conn.execute("DELETE FROM plan_summary", [])
        .map_err(map_sql_err)?;

    struct RawTask {
        task_id: i64,
        plan_id: i64,
        seq: i64,
        parent_id: Option<i64>,
        replacement_task_id: Option<i64>,
        kind: String,
        status: TaskStatus,
        priority: Priority,
        pickup_session: Option<String>,
        work_blockers: i64,
    }

    let mut tasks = Vec::new();
    let mut by_id = HashMap::<i64, usize>::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT task_id, plan_id, seq, parent_id, replacement_task_id, kind, status, priority, pickup_session,coalesce((SELECT hold_count FROM task_work_bindings JOIN work_items USING(work_uid) WHERE task_id=tasks.task_id),0) FROM tasks",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let status_s: String = r.get(6).map_err(map_sql_err)?;
            let prio_s: String = r.get(7).map_err(map_sql_err)?;
            let idx = tasks.len();
            let task_id: i64 = r.get(0).map_err(map_sql_err)?;
            by_id.insert(task_id, idx);
            tasks.push(RawTask {
                task_id,
                plan_id: r.get(1).map_err(map_sql_err)?,
                seq: r.get(2).map_err(map_sql_err)?,
                parent_id: r.get(3).map_err(map_sql_err)?,
                replacement_task_id: r.get(4).map_err(map_sql_err)?,
                kind: r.get(5).map_err(map_sql_err)?,
                status: TaskStatus::parse(&status_s)?,
                priority: Priority::parse(&prio_s)?,
                pickup_session: r.get(8).map_err(map_sql_err)?,
                work_blockers: r.get(9).map_err(map_sql_err)?,
            });
        }
    }

    let n = tasks.len();
    let mut total_children = vec![0i64; n];
    let mut open_children = vec![0i64; n];
    for t in &tasks {
        if let Some(pid) = t.parent_id
            && let Some(&pidx) = by_id.get(&pid)
        {
            total_children[pidx] += 1;
            if t.status.is_open() {
                open_children[pidx] += 1;
            }
        }
    }

    // Resolve prerequisite settlement (retired without replacement settles; retired --into follows chain)
    let is_settled = |mut id: i64| -> bool {
        let mut hops = 0usize;
        while hops < 32 {
            let Some(&idx) = by_id.get(&id) else {
                return true;
            };
            let t = &tasks[idx];
            if t.work_blockers > 0 {
                return false;
            }
            match t.status {
                TaskStatus::Done => return true,
                TaskStatus::Retired => {
                    if let Some(rep) = t.replacement_task_id {
                        id = rep;
                        hops += 1;
                    } else {
                        return true;
                    }
                }
                TaskStatus::Proposed | TaskStatus::InProgress | TaskStatus::Rejected => {
                    return false;
                }
            }
        }
        false
    };

    let mut open_deps = vec![0i64; n];
    let mut deps_list = Vec::<(usize, usize)>::new();
    {
        let mut stmt = conn
            .prepare("SELECT task_id, depends_on FROM deps")
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let tid: i64 = r.get(0).map_err(map_sql_err)?;
            let dep: i64 = r.get(1).map_err(map_sql_err)?;
            if let (Some(&tidx), Some(&didx)) = (by_id.get(&tid), by_id.get(&dep))
                && !is_settled(dep)
            {
                open_deps[tidx] += 1;
                deps_list.push((tidx, didx));
            }
        }
    }

    let mut open_gates = vec![0i64; n];
    let mut external_blockers = vec![0i64; n];
    {
        let mut stmt = conn
            .prepare("SELECT task_id, kind FROM gates WHERE status='open'")
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let tid: i64 = r.get(0).map_err(map_sql_err)?;
            let kind: String = r.get(1).map_err(map_sql_err)?;
            if let Some(&tidx) = by_id.get(&tid) {
                open_gates[tidx] += 1;
                if kind == "external" {
                    external_blockers[tidx] += 1;
                }
            }
        }
    }

    // Immediate unlocks: how many open leaf tasks have `didx` as their sole remaining open dep
    let mut immediate_unlocks = vec![0i64; n];
    for &(tidx, didx) in &deps_list {
        if tasks[tidx].status.is_open()
            && open_children[tidx] == 0
            && external_blockers[tidx] == 0
            && tasks[tidx].work_blockers == 0
            && open_deps[tidx] == 1
        {
            immediate_unlocks[didx] += 1;
        }
    }

    // Last event / note / structural event per seq in ONE scan of canonical_events
    let mut last_event = HashMap::<i64, i64>::new();
    let mut last_note = HashMap::<i64, i64>::new();
    let mut last_structural = HashMap::<i64, i64>::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT entity_seq, event_id, kind FROM canonical_events WHERE entity_seq IS NOT NULL",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let seq: i64 = r.get(0).map_err(map_sql_err)?;
            let eid: i64 = r.get(1).map_err(map_sql_err)?;
            let kind: String = r.get(2).map_err(map_sql_err)?;
            last_event
                .entry(seq)
                .and_modify(|cur| *cur = (*cur).max(eid))
                .or_insert(eid);
            if kind == "note" {
                last_note
                    .entry(seq)
                    .and_modify(|cur| *cur = (*cur).max(eid))
                    .or_insert(eid);
            } else {
                last_structural
                    .entry(seq)
                    .and_modify(|cur| *cur = (*cur).max(eid))
                    .or_insert(eid);
            }
        }
    }

    // Plan accumulators
    #[derive(Default)]
    struct PlanAcc {
        proposed: i64,
        in_progress: i64,
        done: i64,
        retired: i64,
        rejected: i64,
        ready: i64,
        open_by_kind: std::collections::BTreeMap<String, i64>,
    }
    let mut plan_accs = HashMap::<i64, PlanAcc>::new();
    {
        let mut stmt = conn
            .prepare("SELECT plan_id FROM plans")
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            plan_accs.insert(r.get::<_, i64>(0).map_err(map_sql_err)?, PlanAcc::default());
        }
    }

    {
        let mut ins = conn
            .prepare(
                "INSERT INTO task_summary (
                    task_id, plan_id, seq, revision, last_event_id, last_note_id,
                    last_structural_event_id, open_children, total_children, open_deps,
                    external_blockers, open_gates, immediate_unlocks, readiness,
                    priority_rank, claim_session, claim_expires_at, claim_epoch,work_blockers
                ) VALUES (?1,?2,?3,1,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,NULL,0,?16)",
            )
            .map_err(map_sql_err)?;

        for (i, t) in tasks.iter().enumerate() {
            // readiness: 0=ready, 1=blocked, 2=parent_open, 3=terminal
            let readiness = if t.status.is_terminal() {
                3
            } else if open_children[i] > 0 {
                2
            } else if open_deps[i] > 0 || external_blockers[i] > 0 || t.work_blockers > 0 {
                1
            } else {
                0
            };

            let acc = plan_accs.entry(t.plan_id).or_default();
            match t.status {
                TaskStatus::Proposed => {
                    acc.proposed += 1;
                    *acc.open_by_kind.entry(t.kind.clone()).or_default() += 1;
                    if readiness == 0 {
                        acc.ready += 1;
                    }
                }
                TaskStatus::InProgress => {
                    acc.in_progress += 1;
                    *acc.open_by_kind.entry(t.kind.clone()).or_default() += 1;
                }
                TaskStatus::Done => acc.done += 1,
                TaskStatus::Retired => acc.retired += 1,
                TaskStatus::Rejected => acc.rejected += 1,
            }

            ins.execute(params![
                t.task_id,
                t.plan_id,
                t.seq,
                last_event.get(&t.seq).copied(),
                last_note.get(&t.seq).copied(),
                last_structural.get(&t.seq).copied(),
                open_children[i],
                total_children[i],
                open_deps[i],
                external_blockers[i],
                open_gates[i],
                immediate_unlocks[i],
                readiness,
                t.priority.rank(),
                t.pickup_session,
                t.work_blockers,
            ])
            .map_err(map_sql_err)?;
        }
    }

    {
        let mut ins_plan = conn
            .prepare(
                "INSERT INTO plan_summary (plan_id, proposed, in_progress, done, retired, rejected, ready_count, open_by_kind_json)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            )
            .map_err(map_sql_err)?;
        for (plan_id, acc) in plan_accs {
            let by_kind = serde_json::to_string(&acc.open_by_kind).unwrap_or_else(|_| "{}".into());
            ins_plan
                .execute(params![
                    plan_id,
                    acc.proposed,
                    acc.in_progress,
                    acc.done,
                    acc.retired,
                    acc.rejected,
                    acc.ready,
                    by_kind,
                ])
                .map_err(map_sql_err)?;
        }
    }

    Ok(())
}

/// Build dual FTS5 indexes (`task_fts` + `event_fts`) with native engineering tokenization.
pub fn rebuild_fts(conn: &Connection) -> PtResult<()> {
    conn.execute("DELETE FROM task_fts", [])
        .map_err(map_sql_err)?;
    conn.execute("DELETE FROM event_fts", [])
        .map_err(map_sql_err)?;

    let mut tags_by_task = HashMap::<i64, Vec<String>>::new();
    {
        let mut stmt = conn
            .prepare("SELECT task_id, tag FROM task_tags")
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            tags_by_task
                .entry(r.get::<_, i64>(0).map_err(map_sql_err)?)
                .or_default()
                .push(r.get::<_, String>(1).map_err(map_sql_err)?);
        }
    }

    {
        let mut stmt = conn
            .prepare("SELECT task_id, title, intent, result FROM tasks")
            .map_err(map_sql_err)?;
        let mut ins = conn
            .prepare("INSERT INTO task_fts(rowid, title, identifiers, tags, intent, result) VALUES (?1,?2,?3,?4,?5,?6)")
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let task_id: i64 = r.get(0).map_err(map_sql_err)?;
            let title: String = r.get(1).map_err(map_sql_err)?;
            let intent: String = r.get(2).map_err(map_sql_err)?;
            let result: String = r
                .get::<_, Option<String>>(3)
                .map_err(map_sql_err)?
                .unwrap_or_default();
            let tags = tags_by_task
                .get(&task_id)
                .map(|v| v.join(" "))
                .unwrap_or_default();
            let combined = format!("{title} {tags} {intent} {result}");
            let identifiers = tokenize_engineering(&combined).join(" ");
            ins.execute(params![task_id, title, identifiers, tags, intent, result])
                .map_err(map_sql_err)?;
        }
    }

    {
        let mut stmt = conn
            .prepare(
                "SELECT event_id, entity_seq, why FROM canonical_events WHERE entity_seq IS NOT NULL AND why IS NOT NULL AND trim(why) <> ''",
            )
            .map_err(map_sql_err)?;
        let mut ins = conn
            .prepare(
                "INSERT INTO event_fts(rowid, task_seq, event_id, rationale) VALUES (?1,?2,?3,?4)",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let eid: i64 = r.get(0).map_err(map_sql_err)?;
            let seq: i64 = r.get(1).map_err(map_sql_err)?;
            let why: String = r.get(2).map_err(map_sql_err)?;
            ins.execute(params![eid, seq, eid, why])
                .map_err(map_sql_err)?;
        }
    }

    Ok(())
}
