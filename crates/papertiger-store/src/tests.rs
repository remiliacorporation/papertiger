use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use papertiger_core::{
    ErrorCode, EvidenceApplicability, EvidenceAuthority, EvidenceIntegrity, EvidenceOutcome,
    GateKind, Priority, ProvenanceSource, SessionInfo, TaskKind, TaskStatus,
};
use rusqlite::Connection;

use crate::Store;
use crate::mutate::{
    ClaimFilter, DecomposeNode, FinishTask, NewPlan, NewTask, RecordTask, ResolveGate, TaskEdit,
};
use crate::query::{EvidenceGitInspector, ListFilter, ListStatusFilter};
use crate::schema::InitOutcome;
use crate::search::SearchQuery;

fn test_session(name: &str) -> SessionInfo {
    SessionInfo {
        session_key: format!("sess-{name}"),
        actor: name.to_owned(),
        harness: Some("test-harness".into()),
        provider: Some("test".into()),
        model: Some("test-model".into()),
        reasoning_effort: None,
        source: ProvenanceSource::Harness,
    }
}

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "papertiger_store_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct MockGit {
    head: String,
    existing_commits: Vec<String>,
    changed_paths: Vec<String>,
}

impl EvidenceGitInspector for MockGit {
    fn current_head(&self) -> Option<String> {
        Some(self.head.clone())
    }
    fn commit_exists(&self, oid: &str) -> Option<bool> {
        Some(self.existing_commits.iter().any(|c| c == oid))
    }
    fn changed_paths_since(&self, _base_commit: &str) -> Option<Vec<String>> {
        Some(self.changed_paths.clone())
    }
}

#[test]
fn write_guard_blocks_raw_sql_and_allows_public_api() {
    let dir = temp_dir("guard");
    let db = dir.join("papertiger.sqlite");
    let (mut store, outcome) = Store::init(&db).unwrap();
    assert_eq!(outcome, InitOutcome::Created);

    let s = test_session("alice");
    store
        .plan_add(
            &s,
            &NewPlan {
                slug: "core".into(),
                title: "Core".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    drop(store);

    // Raw SQLite connection without admission UDF MUST be refused by triggers
    let raw = Connection::open(&db).unwrap();
    let err = raw
        .execute(
            "INSERT INTO plans (slug, title, status, created_at, updated_at) VALUES ('rogue','Rogue','active','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("papertiger_write_requires_public_api")
    );
    drop(raw);

    let ro = Store::open_read_only(&db).unwrap();
    let audit = ro.audit(true).unwrap();
    assert!(audit.ok, "audit findings: {:?}", audit.findings);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn strict_completion_and_retrospective_record() {
    let mut store = Store::open_in_memory().unwrap();
    let s = test_session("worker");
    store
        .plan_add(
            &s,
            &NewPlan {
                slug: "main".into(),
                title: "Main".into(),
                intent: String::new(),
            },
        )
        .unwrap();

    let added = store
        .task_add(
            &s,
            &NewTask {
                plan: Some("main".into()),
                parent_seq: None,
                title: "Build hybrid index".into(),
                intent: "Sub-millisecond FTS5".into(),
                kind: TaskKind::Feature,
                priority: Priority::Now,
                tags: vec!["search".into()],
                needs_seqs: vec![],
                request_id: Some("req-1".into()),
            },
        )
        .unwrap();
    assert_eq!(added.handle.as_deref(), Some("F-1"));

    // Idempotent replay with same request_id
    let replayed = store
        .task_add(
            &s,
            &NewTask {
                plan: Some("main".into()),
                parent_seq: None,
                title: "Build hybrid index".into(),
                intent: "Sub-millisecond FTS5".into(),
                kind: TaskKind::Feature,
                priority: Priority::Now,
                tags: vec!["search".into()],
                needs_seqs: vec![],
                request_id: Some("req-1".into()),
            },
        )
        .unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.seq, added.seq);

    // Refuses finishing unstarted proposed task!
    let err = store
        .task_finish(
            &s,
            &FinishTask {
                seq: 1,
                result: "done".into(),
                commits: vec![],
                expected_revision: None,
                request_id: None,
            },
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidState);

    // Start task, add open gate, verify finish refuses open gate and blank result
    store.task_start(&s, 1, Some(600), false).unwrap();
    store
        .gate_add(&s, 1, "tests", GateKind::Test, "cargo test passes")
        .unwrap();

    let err_empty = store
        .task_finish(
            &s,
            &FinishTask {
                seq: 1,
                result: "   ".into(),
                commits: vec![],
                expected_revision: None,
                request_id: None,
            },
        )
        .unwrap_err();
    assert_eq!(err_empty.code, ErrorCode::InvalidInput);

    let err_gate = store
        .task_finish(
            &s,
            &FinishTask {
                seq: 1,
                result: "implemented".into(),
                commits: vec![],
                expected_revision: None,
                request_id: None,
            },
        )
        .unwrap_err();
    assert_eq!(err_gate.code, ErrorCode::OpenObligation);

    // Record a note and resolve gate via note:@<id>
    let note = store.task_note(&s, 1, "All 42 unit tests passed").unwrap();
    store
        .gate_resolve(
            &s,
            &ResolveGate {
                seq: 1,
                name: "tests".into(),
                evidence_locator: format!("note:@{}", note.event_id),
                evidence_sha256: None,
                note: Some("green".into()),
                subject_commit: Some("a".repeat(40)),
                declared_scope: vec!["crates/papertiger-store".into()],
                outcome: EvidenceOutcome::Pass,
                authority: EvidenceAuthority::AgentReport,
            },
            None,
        )
        .unwrap();

    // Finish with commit atomically
    let done = store
        .task_finish(
            &s,
            &FinishTask {
                seq: 1,
                result: "Built dual FTS5 index and verified all tests".into(),
                commits: vec![("papertiger".into(), "a".repeat(40))],
                expected_revision: None,
                request_id: None,
            },
        )
        .unwrap();
    assert_eq!(done.detail.as_deref(), Some("done"));

    // Retrospective `record` creates and completes in one call
    let rec = store
        .task_record(
            &s,
            &RecordTask {
                plan: Some("main".into()),
                parent_seq: None,
                title: "Hotfix typo".into(),
                intent: String::new(),
                kind: TaskKind::Bug,
                result: "Fixed comment".into(),
                tags: vec![],
                commits: vec![],
                request_id: None,
            },
        )
        .unwrap();
    assert_eq!(rec.handle.as_deref(), Some("B-2"));
    assert_eq!(store.load_task(2).unwrap().status, TaskStatus::Done);
    assert!(store.audit(true).unwrap().ok);
}

#[test]
fn claim_next_respects_priority_and_unlocks_and_decompose() {
    let mut store = Store::open_in_memory().unwrap();
    let s1 = test_session("agent-1");
    let s2 = test_session("agent-2");
    store
        .plan_add(
            &s1,
            &NewPlan {
                slug: "v2".into(),
                title: "V2".into(),
                intent: String::new(),
            },
        )
        .unwrap();

    let dec = store
        .task_decompose(
            &s1,
            Some("v2"),
            None,
            &[
                DecomposeNode {
                    key: "root".into(),
                    title: "Ship v2".into(),
                    intent: String::new(),
                    kind: Some("goal".into()),
                    priority: Some("now".into()),
                    parent_key: None,
                    needs_keys: vec![],
                    tags: vec![],
                },
                DecomposeNode {
                    key: "a".into(),
                    title: "Foundation schema".into(),
                    intent: String::new(),
                    kind: Some("change".into()),
                    priority: Some("next".into()),
                    parent_key: Some("root".into()),
                    needs_keys: vec![],
                    tags: vec![],
                },
                DecomposeNode {
                    key: "b".into(),
                    title: "Dependent feature 1".into(),
                    intent: String::new(),
                    kind: Some("feature".into()),
                    priority: Some("now".into()),
                    parent_key: Some("root".into()),
                    needs_keys: vec!["a".into()],
                    tags: vec![],
                },
                DecomposeNode {
                    key: "c".into(),
                    title: "Side chore".into(),
                    intent: String::new(),
                    kind: Some("change".into()),
                    priority: Some("next".into()),
                    parent_key: Some("root".into()),
                    needs_keys: vec![],
                    tags: vec![],
                },
            ],
        )
        .unwrap();
    assert_eq!(dec.created.len(), 4);

    // Ready leaves are `a` (unlocks `b`, count=1) and `c` (unlocks=0). `a` MUST be claimed first!
    let c1 = store
        .task_claim_next(&s1, &ClaimFilter::default())
        .unwrap()
        .expect("should claim a");
    assert_eq!(c1.detail.as_deref(), Some("Foundation schema"));

    // Second worker automatically claims `c` without collision!
    let c2 = store
        .task_claim_next(&s2, &ClaimFilter::default())
        .unwrap()
        .expect("should claim c");
    assert_eq!(c2.detail.as_deref(), Some("Side chore"));

    // No more ready unclaimed leaves until `a` finishes
    assert!(
        store
            .task_claim_next(&s2, &ClaimFilter::default())
            .unwrap()
            .is_none()
    );

    // Optimistic revision check rejects stale edit
    let stale = store
        .task_edit(
            &s1,
            c1.seq.unwrap(),
            &TaskEdit {
                title: Some("Renamed".into()),
                expected_revision: Some(999),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRevision);
}

#[test]
fn hybrid_search_handles_identifiers_notes_typos_and_exact_ids() {
    let mut store = Store::open_in_memory().unwrap();
    let s = test_session("dev");
    store
        .plan_add(
            &s,
            &NewPlan {
                slug: "eng".into(),
                title: "Engineering".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    let t1 = store
        .task_add(
            &s,
            &NewTask {
                plan: Some("eng".into()),
                parent_seq: None,
                title: "Refactor ResidentBrain in src/read_model.rs::task_activity".into(),
                intent: "Eliminate O(N) evidence hashing".into(),
                kind: TaskKind::Feature,
                priority: Priority::Now,
                tags: vec!["perf".into()],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap();
    store
        .commit_add(
            &s,
            t1.seq.unwrap(),
            "papertiger",
            &"deadbeef".repeat(5),
            None,
        )
        .unwrap();
    store
        .task_note(&s, t1.seq.unwrap(), "Benchmarked sqlite wal latency at 2ms")
        .unwrap();

    // 1. Exact handle
    let r = store
        .search(&SearchQuery {
            text: "F-1".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r.hits[0].handle, "F-1");
    assert_eq!(r.hits[0].match_source, "handle");

    // 2. Commit OID prefix
    let r = store
        .search(&SearchQuery {
            text: "deadbeefdead".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r.hits[0].handle, "F-1");
    assert_eq!(r.hits[0].match_source, "commit");

    // 3. CamelCase & path decomposition via FTS5
    let r = store
        .search(&SearchQuery {
            text: "resident task_activity".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r.hits[0].handle, "F-1");

    // 4. Event note FTS5
    let r = store
        .search(&SearchQuery {
            text: "benchmarked latency".into(),
            include_events: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r.hits[0].handle, "F-1");
    assert!(r.hits[0].event_id.is_some());

    // 5. Typo fallback (`evidenc` / `resdent`)
    let r = store
        .search(&SearchQuery {
            text: "resdent".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(!r.hits.is_empty());
}

#[test]
fn evidence_verify_supports_file_note_commit_and_scope_invalidation() {
    let dir = temp_dir("evidence");
    let db = dir.join("papertiger.sqlite");
    let artifact = dir.join("bench.json");
    std::fs::write(&artifact, b"{\"ms\": 3}\n").unwrap();

    let (mut store, _) = Store::init(&db).unwrap();
    let s = test_session("qa");
    store
        .plan_add(
            &s,
            &NewPlan {
                slug: "qa".into(),
                title: "QA".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    store
        .task_add(
            &s,
            &NewTask {
                plan: Some("qa".into()),
                parent_seq: None,
                title: "Verify store speed".into(),
                intent: String::new(),
                kind: TaskKind::Change,
                priority: Priority::Now,
                tags: vec![],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap();

    store
        .gate_add(&s, 1, "bench", GateKind::Benchmark, "save bench.json")
        .unwrap();
    store
        .gate_add(&s, 1, "review", GateKind::Review, "note review")
        .unwrap();
    store
        .gate_add(&s, 1, "commit", GateKind::Build, "commit exists")
        .unwrap();

    let note = store.task_note(&s, 1, "Reviewed carefully").unwrap();
    let c1 = "1".repeat(40);
    let c2 = "2".repeat(40);

    // Resolve file: (auto-hashes!) with declared_scope = crates/papertiger-store
    store
        .gate_resolve(
            &s,
            &ResolveGate {
                seq: 1,
                name: "bench".into(),
                evidence_locator: "file:bench.json".into(),
                evidence_sha256: None,
                note: None,
                subject_commit: Some(c1.clone()),
                declared_scope: vec!["crates/papertiger-store".into()],
                outcome: EvidenceOutcome::Pass,
                authority: EvidenceAuthority::TrustedCi,
            },
            Some(&dir),
        )
        .unwrap();

    // Resolve note:@<id> without declared scope -> conservative exact-commit invalidation
    store
        .gate_resolve(
            &s,
            &ResolveGate {
                seq: 1,
                name: "review".into(),
                evidence_locator: format!("note:@{}", note.event_id),
                evidence_sha256: None,
                note: None,
                subject_commit: Some(c1.clone()),
                declared_scope: vec![],
                outcome: EvidenceOutcome::Pass,
                authority: EvidenceAuthority::HumanAttestation,
            },
            Some(&dir),
        )
        .unwrap();

    // Resolve commit:<oid>
    store
        .gate_resolve(
            &s,
            &ResolveGate {
                seq: 1,
                name: "commit".into(),
                evidence_locator: format!("commit:{c1}"),
                evidence_sha256: None,
                note: None,
                subject_commit: Some(c2.clone()),
                declared_scope: vec![],
                outcome: EvidenceOutcome::Pass,
                authority: EvidenceAuthority::AgentReport,
            },
            Some(&dir),
        )
        .unwrap();

    // HEAD moved to c2, but only README.md changed:
    // - `bench` (scoped to crates/papertiger-store) stays CURRENT + VERIFIED
    // - `review` (no scope, verified at c1 != c2) becomes STALE + VERIFIED
    // - `commit` (verified at c2 == HEAD) stays CURRENT + VERIFIED
    let git_unrelated = MockGit {
        head: c2.clone(),
        existing_commits: vec![c1.clone(), c2.clone()],
        changed_paths: vec!["README.md".into()],
    };
    let j = store
        .evidence_verify(Some(1), Some(&dir), &git_unrelated)
        .unwrap();
    assert_eq!(j.len(), 3);
    assert_eq!(j[0].integrity, EvidenceIntegrity::Verified);
    assert_eq!(j[0].applicability, EvidenceApplicability::Current);
    assert_eq!(j[1].integrity, EvidenceIntegrity::Verified);
    assert_eq!(j[1].applicability, EvidenceApplicability::Stale);
    assert_eq!(j[2].integrity, EvidenceIntegrity::Verified);
    assert_eq!(j[2].applicability, EvidenceApplicability::Current);

    // Now change a file inside crates/papertiger-store AND tamper with bench.json!
    std::fs::write(&artifact, b"tampered").unwrap();
    let git_in_scope = MockGit {
        head: c2,
        existing_commits: vec![c1],
        changed_paths: vec!["crates/papertiger-store/src/query.rs".into()],
    };
    let j2 = store
        .evidence_verify(Some(1), Some(&dir), &git_in_scope)
        .unwrap();
    assert_eq!(j2[0].integrity, EvidenceIntegrity::Mismatch);
    assert_eq!(j2[0].applicability, EvidenceApplicability::Stale);
    assert_eq!(
        j2[0].changed_paths,
        vec!["crates/papertiger-store/src/query.rs"]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lossless_v14_to_v15_migration_preserves_rows_and_archives_mise() {
    let dir = temp_dir("migrate_v14");
    let db = dir.join("legacy.sqlite");
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO meta VALUES ('authority', 'papertiger.planner');
            INSERT INTO meta VALUES ('schema_version', '14');
            CREATE TABLE plans (
                plan_id INTEGER PRIMARY KEY, slug TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                intent TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'active',
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            INSERT INTO plans VALUES (1, 'legacy', 'Legacy Plan', 'Old intent', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            CREATE TABLE tasks (
                task_id INTEGER PRIMARY KEY, seq INTEGER NOT NULL UNIQUE, plan_id INTEGER NOT NULL,
                parent_id INTEGER, replacement_task_id INTEGER, title TEXT NOT NULL,
                intent TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL, result TEXT,
                status TEXT NOT NULL DEFAULT 'proposed', priority TEXT NOT NULL DEFAULT 'next',
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                pickup_session TEXT, pickup_at TEXT, pickup_host TEXT, pickup_pid INTEGER, pickup_process TEXT
            );
            INSERT INTO tasks VALUES (1, 1, 1, NULL, NULL, 'Migrate authority cleanly', 'Preserve all events', 'feature', NULL, 'proposed', 'now', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL, NULL, NULL, NULL, NULL);
            CREATE TABLE task_tags (task_id INTEGER NOT NULL, tag TEXT NOT NULL, UNIQUE(task_id, tag));
            CREATE TABLE deps (task_id INTEGER NOT NULL, depends_on INTEGER NOT NULL, UNIQUE(task_id, depends_on));
            CREATE TABLE gates (
                gate_id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL, name TEXT NOT NULL,
                kind TEXT NOT NULL, requirement TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'open',
                evidence_locator TEXT, evidence_sha256 TEXT, note TEXT, resolved_at TEXT
            );
            CREATE TABLE events (
                event_id INTEGER PRIMARY KEY, at TEXT NOT NULL, actor TEXT NOT NULL,
                entity TEXT NOT NULL, entity_id INTEGER, entity_plan TEXT, entity_seq INTEGER,
                gate_name TEXT, kind TEXT NOT NULL, why TEXT, payload TEXT
            );
            INSERT INTO events VALUES (1, '2026-01-01T00:00:00Z', 'onno', 'task', 1, 'legacy', 1, NULL, 'create', 'historical reason', '{}');
            CREATE TABLE commit_associations (
                commit_association_id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL,
                repository TEXT NOT NULL, commit_oid TEXT NOT NULL, note TEXT, recorded_at TEXT NOT NULL
            );
            CREATE TABLE external_references (
                reference_id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL, kind TEXT NOT NULL,
                locator TEXT NOT NULL, sha256 TEXT, note TEXT, recorded_at TEXT NOT NULL
            );
            CREATE TABLE event_quarantines (
                event_id INTEGER PRIMARY KEY, recovery_event_id INTEGER NOT NULL UNIQUE
            );
            CREATE TABLE task_mise_projections (
                projection_sha256 TEXT PRIMARY KEY, task_id INTEGER NOT NULL, campaign_id TEXT NOT NULL,
                manifest_sha256 TEXT NOT NULL, candidate_id TEXT NOT NULL, nomination_id TEXT,
                disposition TEXT NOT NULL, projection_json TEXT NOT NULL, recorded_by TEXT NOT NULL,
                recorded_at TEXT NOT NULL
            );
            INSERT INTO task_mise_projections VALUES ('a1', 1, 'camp-1', 'm1', 'cand-1', NULL, 'held', '{}', 'onno', '2026-01-01T00:00:00Z');
            "#,
        )
        .unwrap();
    }

    // Read-only open on v14 refuses cleanly with migration hint
    let mismatch = Store::open_read_only(&db).err().expect("should refuse v14");
    assert_eq!(mismatch.code, ErrorCode::SchemaMismatch);

    // Init migrates in-place losslessly!
    let (store, outcome) = Store::init(&db).unwrap();
    assert_eq!(
        outcome,
        InitOutcome::Migrated {
            from: 14,
            to: 15,
            archived_mise_rows: 1
        }
    );
    let audit = store.audit(true).unwrap();
    assert!(audit.ok, "migrated audit findings: {:?}", audit.findings);

    let archived: String = store
        .conn()
        .query_row(
            "SELECT value FROM meta WHERE key='legacy_mise_projections_v14'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(archived.contains("camp-1"));

    // Search and list immediately work on migrated rows!
    let list = store
        .list(&ListFilter {
            all_plans: true,
            status: Some(ListStatusFilter::Unfinished),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(list.total, 1);

    let found = store
        .search(&SearchQuery {
            text: "historical".into(),
            include_events: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(found.hits.len(), 1);
    assert_eq!(found.hits[0].handle, "F-1");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backup_and_export_import_round_trip() {
    let dir = temp_dir("backup_export");
    let db1 = dir.join("a.sqlite");
    let backup_path = dir.join("a.backup.sqlite");
    let db2 = dir.join("b.sqlite");

    let (mut store, _) = Store::init(&db1).unwrap();
    let s = test_session("ops");
    store
        .plan_add(
            &s,
            &NewPlan {
                slug: "p".into(),
                title: "P".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    store
        .task_add(
            &s,
            &NewTask {
                plan: Some("p".into()),
                parent_seq: None,
                title: "Round trip task".into(),
                intent: String::new(),
                kind: TaskKind::Change,
                priority: Priority::Next,
                tags: vec!["tag1".into()],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap();

    let b = store.backup(&backup_path).unwrap();
    assert!(b.bytes > 0);
    assert_eq!(b.sha256.len(), 64);

    let exported = store.export_json().unwrap();
    let (mut store2, _) = Store::init(&db2).unwrap();
    let imp = store2.import_json(&exported).unwrap();
    assert_eq!(imp.plans, 1);
    assert_eq!(imp.tasks, 1);
    assert!(store2.audit(true).unwrap().ok);

    let _ = std::fs::remove_dir_all(&dir);
}
