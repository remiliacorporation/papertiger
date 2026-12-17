//! FTS5-safe, single-query write-guard verification and admission boundary.
//!
//! Guards only the explicit authoritative tables (never FTS5 virtual/shadow tables)
//! and verifies every canonical trigger + `canonical_events` view in ONE `sqlite_schema` query.

use std::collections::{BTreeMap, BTreeSet};

use papertiger_core::{PtResult, now_rfc3339};
use rusqlite::{Connection, functions::FunctionFlags, params};
use serde::Serialize;

use crate::map_sql_err;

pub const ADMISSION_FN: &str = "papertiger_write_requires_public_api";

pub const CANONICAL_EVENTS_VIEW_SQL: &str = "CREATE VIEW canonical_events AS SELECT events.* FROM events WHERE NOT EXISTS (SELECT 1 FROM event_quarantines q WHERE q.event_id=events.event_id)";

/// Authoritative tables protected by admission triggers.
/// Derived FTS5 virtual/shadow tables (`task_fts*`, `event_fts*`) and rebuildable caches
/// (`task_summary`, `plan_summary`) are explicitly excluded so FTS5 stays fast and valid.
pub const GUARDED_TABLES: &[&str] = &[
    "meta",
    "plans",
    "tasks",
    "task_tags",
    "deps",
    "gates",
    "events",
    "commit_associations",
    "external_references",
    "event_quarantines",
    "event_commitments",
    "sessions",
    "evidence_receipts",
    "work_items",
    "task_work_bindings",
    "work_bindings",
    "work_revisions",
    "work_observations",
    "work_conflicts",
    "sync_outbox",
    "mutation_requests",
    "work_legacy",
    "sync_drainer",
    "sync_attempts",
];

#[derive(Debug, Clone, Default, Serialize)]
pub struct GuardDrift {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub altered: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub foreign: Vec<String>,
    pub view_altered: bool,
}

impl GuardDrift {
    pub fn is_clean(&self) -> bool {
        self.missing.is_empty()
            && self.altered.is_empty()
            && self.foreign.is_empty()
            && !self.view_altered
    }
}

const V15_TABLE_COUNT: usize = 21;

fn canonical_triggers(tables: &[&str]) -> Vec<(String, String)> {
    let mut specs = Vec::with_capacity(GUARDED_TABLES.len() * 3 + 6);

    // Append-only history guards
    specs.push((
        "events_append_only_update".into(),
        "CREATE TRIGGER events_append_only_update BEFORE UPDATE ON events BEGIN SELECT RAISE(ABORT, 'papertiger events are append-only'); END".into(),
    ));
    specs.push((
        "events_append_only_delete".into(),
        "CREATE TRIGGER events_append_only_delete BEFORE DELETE ON events BEGIN SELECT RAISE(ABORT, 'papertiger events are append-only'); END".into(),
    ));
    specs.push((
        "event_quarantines_append_only_update".into(),
        "CREATE TRIGGER event_quarantines_append_only_update BEFORE UPDATE ON event_quarantines BEGIN SELECT RAISE(ABORT, 'papertiger history quarantine is append-only'); END".into(),
    ));
    specs.push((
        "event_quarantines_append_only_delete".into(),
        "CREATE TRIGGER event_quarantines_append_only_delete BEFORE DELETE ON event_quarantines BEGIN SELECT RAISE(ABORT, 'papertiger history quarantine is append-only'); END".into(),
    ));

    // Public API admission triggers across all authoritative tables
    for &table in tables {
        for (op_key, op_sql) in [
            ("insert", "INSERT"),
            ("update", "UPDATE"),
            ("delete", "DELETE"),
        ] {
            let name = format!("papertiger_admit_{table}_{op_key}");
            let sql = format!(
                "CREATE TRIGGER {name} BEFORE {op_sql} ON {table} BEGIN SELECT {ADMISSION_FN}(); END"
            );
            specs.push((name, sql));
        }
    }
    specs
}

fn normalize_sql(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Register the connection-local admission UDF so triggers permit mutations from this API.
pub fn admit_connection(conn: &Connection) -> PtResult<()> {
    conn.create_scalar_function(
        ADMISSION_FN,
        0,
        FunctionFlags::SQLITE_DETERMINISTIC,
        |_ctx| Ok(1i64),
    )
    .map_err(map_sql_err)
}

/// Install or refresh all canonical write-guard triggers and the `canonical_events` view.
pub fn install(conn: &Connection) -> PtResult<()> {
    install_for(conn, GUARDED_TABLES)
}
#[cfg(test)]
pub(crate) fn install_v15(conn: &Connection) -> PtResult<()> {
    install_for(conn, &GUARDED_TABLES[..V15_TABLE_COUNT])
}
fn install_for(conn: &Connection, tables: &[&str]) -> PtResult<()> {
    // Drop existing triggers (including legacy v14 triggers) cleanly
    let existing: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type='trigger'")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sql_err)?
    };
    for name in existing {
        let escaped = name.replace('"', "\"\"");
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS \"{escaped}\";"))
            .map_err(map_sql_err)?;
    }
    conn.execute_batch(&format!(
        "DROP VIEW IF EXISTS canonical_events; {CANONICAL_EVENTS_VIEW_SQL};"
    ))
    .map_err(map_sql_err)?;

    for (_, sql) in canonical_triggers(tables) {
        conn.execute_batch(&format!("{sql};"))
            .map_err(map_sql_err)?;
    }
    Ok(())
}

/// Single-query verification of all canonical triggers, foreign triggers, and `canonical_events` view.
pub fn check_drift(conn: &Connection) -> PtResult<GuardDrift> {
    check_for(conn, GUARDED_TABLES)
}
pub(crate) fn check_v15(conn: &Connection) -> PtResult<GuardDrift> {
    check_for(conn, &GUARDED_TABLES[..V15_TABLE_COUNT])
}
fn check_for(conn: &Connection, tables: &[&str]) -> PtResult<GuardDrift> {
    let mut observed_triggers = BTreeMap::<String, String>::new();
    let mut observed_view: Option<String> = None;

    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT type, name, sql FROM sqlite_schema WHERE type IN ('trigger','view')",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([]).map_err(map_sql_err)?;
        while let Some(row) = rows.next().map_err(map_sql_err)? {
            let kind: String = row.get(0).map_err(map_sql_err)?;
            let name: String = row.get(1).map_err(map_sql_err)?;
            let sql: Option<String> = row.get(2).map_err(map_sql_err)?;
            if kind == "trigger" {
                observed_triggers.insert(name, sql.unwrap_or_default());
            } else if kind == "view" && name == "canonical_events" {
                observed_view = sql;
            }
        }
    }

    let expected = canonical_triggers(tables);
    let expected_names: BTreeSet<&str> = expected.iter().map(|(n, _)| n.as_str()).collect();
    let mut drift = GuardDrift::default();

    for (name, expected_sql) in &expected {
        match observed_triggers.get(name) {
            None => drift.missing.push(name.clone()),
            Some(actual) if normalize_sql(actual) != normalize_sql(expected_sql) => {
                drift.altered.push(name.clone());
            }
            Some(_) => {}
        }
    }
    for name in observed_triggers.keys() {
        if !expected_names.contains(name.as_str()) {
            drift.foreign.push(name.clone());
        }
    }
    drift.view_altered = observed_view.as_deref().map(normalize_sql).as_deref()
        != Some(&normalize_sql(CANONICAL_EVENTS_VIEW_SQL));

    Ok(drift)
}

/// Reinstall canonical guards, remove foreign triggers, and record an audited repair event.
pub fn repair_guards(conn: &Connection, actor: &str, why: &str) -> PtResult<GuardDrift> {
    admit_connection(conn)?;
    let before = check_drift(conn)?;
    if before.is_clean() {
        return Ok(before);
    }
    let tx = conn.unchecked_transaction().map_err(map_sql_err)?;
    install(&tx)?;
    let payload = serde_json::json!({
        "missing": before.missing,
        "altered": before.altered,
        "foreign": before.foreign,
        "view_altered": before.view_altered,
    });
    let now = now_rfc3339();
    let payload_str = payload.to_string();
    tx.execute(
        "INSERT INTO events (at, actor, entity, kind, why, payload) VALUES (?1, ?2, 'plan', 'repair_guards', ?3, ?4)",
        params![now, actor, why, payload_str],
    )
    .map_err(map_sql_err)?;
    let eid = tx.last_insert_rowid();
    crate::schema::append_commitment_row(
        &tx,
        eid,
        &now,
        actor,
        "plan",
        None,
        "repair_guards",
        Some(why),
        Some(&payload_str),
    )?;
    tx.commit().map_err(map_sql_err)?;
    Ok(before)
}
