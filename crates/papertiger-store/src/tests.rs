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
fn lossless_v14_to_v16_migration_preserves_rows_and_archives_mise() {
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

    assert!(Store::init(&db).is_err());
    let dest = dir.join("pristine.sqlite");
    let (store, outcome) = Store::init_with_backup(&db, &dest).unwrap();
    let InitOutcome::Migrated {
        from: 14,
        to: 16,
        archived_mise_rows: 1,
        backup,
        ..
    } = outcome
    else {
        panic!("unexpected migration outcome")
    };
    assert!(!backup.commitment_available);
    assert_eq!(backup.head_event_id, 1);
    assert_eq!(
        Connection::open(&dest)
            .unwrap()
            .query_row("SELECT count(*) FROM task_mise_projections", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        1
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

    let restored = Store::open_read_only(&backup_path).unwrap();
    assert!(restored.restore_required().unwrap());
    assert!(restored.audit(true).unwrap().ok);
    drop(restored);
    let exported = store.export_json().unwrap();
    assert!(exported.get("work_bindings").is_none());
    let (mut store2, _) = Store::init(&db2).unwrap();
    let imp = store2.import_json(&exported).unwrap();
    assert_eq!(imp.plans, 1);
    assert_eq!(imp.tasks, 1);
    assert!(!store2.restore_required().unwrap());
    assert!(store2.audit(true).unwrap().ok);

    let _ = std::fs::remove_dir_all(&dir);
}

fn fixture_v15(path: &std::path::Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    crate::configure_connection(&conn, false).unwrap();
    conn.execute_batch(crate::schema::CORE_TABLES_DDL).unwrap();
    conn.execute_batch(crate::schema::V15_ADDITIONS_DDL)
        .unwrap();
    crate::write_guard::admit_connection(&conn).unwrap();
    crate::write_guard::install_v15(&conn).unwrap();
    conn.execute_batch("INSERT INTO meta VALUES('authority','papertiger.planner'),('schema_version','15');
        INSERT INTO plans(plan_id,slug,title,created_at,updated_at) VALUES(1,'old','Old','t','t');
        INSERT INTO tasks(task_id,seq,plan_id,title,kind,created_at,updated_at,pickup_session) VALUES(1,1,1,'Preserved milestone','feature','t','t','owner');
        INSERT INTO task_summary(task_id,plan_id,seq,revision,claim_session,claim_expires_at,claim_epoch) VALUES(1,1,1,19,'owner','later',7);
        INSERT INTO events(event_id,at,actor,entity,entity_id,entity_seq,kind) VALUES(1,'t','test','task',1,1,'create');
        INSERT INTO work_items VALUES('w','github','Public','{}','def','acc','rev','t','t');
        INSERT INTO task_work_bindings VALUES(1,'w','t');
        INSERT INTO work_bindings VALUES('w','github','org/one','node',17,'old-url','rev','t');
        INSERT INTO work_observations VALUES('w','github','open','[]','[]','[]','digest',1,'t');").unwrap();
    crate::schema::rebuild_commitments(&conn).unwrap();
    crate::schema::rebuild_fts(&conn).unwrap();
    conn
}

#[test]
fn old_reads_refuse_backup_works_and_failed_init_is_atomic() {
    let dir = temp_dir("old_backup");
    let db = dir.join("planner.sqlite");
    let conn = fixture_v15(&db);
    conn.execute_batch("CREATE TABLE sync_attempts(unexpected TEXT)")
        .unwrap();
    drop(conn);
    for result in [
        Store::open_read_only(&db),
        Store::open_read_write(&db),
        Store::open_for_repair(&db),
    ] {
        let err = result.err().unwrap();
        assert_eq!(err.code, ErrorCode::SchemaMismatch);
        assert!(err.hint.unwrap().contains("init --backup"));
    }
    let copy = dir.join("before.sqlite");
    let receipt = Store::backup_existing(&db, &copy).unwrap();
    assert_eq!(receipt.schema_version, 15);
    assert!(Store::init_with_backup(&db, &copy).is_err());
    assert_eq!(
        papertiger_core::hash_file_sha256(&copy).unwrap().0,
        receipt.sha256
    );
    assert!(Store::init_with_backup(&db, &dir.join("other.sqlite")).is_err());
    let conn = Connection::open(&db).unwrap();
    assert_eq!(crate::authority_version(&conn, &db).unwrap(), 15);
    assert!(crate::write_guard::check_v15(&conn).unwrap().is_clean());
    assert_eq!(
        conn.query_row("SELECT base_revision FROM work_bindings", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        "rev"
    );
    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn v15_upgrade_preserves_claims_commitments_fts_and_guard_drift_refusal() {
    let dir = temp_dir("v15");
    let db = dir.join("planner.sqlite");
    let conn = fixture_v15(&db);
    conn.execute_batch("CREATE TRIGGER foreign_guard BEFORE UPDATE ON tasks BEGIN SELECT 1; END")
        .unwrap();
    let before = dir.join("before.sqlite");
    assert!(Store::init_with_backup(&db, &before).is_err());
    assert!(!before.exists());
    conn.execute_batch("DROP TRIGGER foreign_guard").unwrap();
    drop(conn);
    let (store, outcome) = Store::init_with_backup(&db, &before).unwrap();
    let InitOutcome::Migrated {
        from: 15,
        to: 16,
        archived_work_rows: 2,
        backup,
        ..
    } = outcome
    else {
        panic!("unexpected outcome")
    };
    assert_eq!(store.head_commitment().unwrap(), (1, backup.head_digest));
    assert!(store.conn().query_row("SELECT revision=19 AND claim_epoch=7 AND claim_expires_at='later' AND claim_session='owner' AND work_blockers>0 AND readiness=1 FROM task_summary",[],|r|r.get::<_,bool>(0)).unwrap());
    assert_eq!(
        store
            .conn()
            .query_row(
                "SELECT count(*) FROM task_fts WHERE task_fts MATCH 'milestone'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    let b = store
        .get_work_binding("w", "github", "ORG/one")
        .unwrap()
        .unwrap();
    assert_eq!(b.identity_state, papertiger_core::IdentityState::Legacy);
    assert!(b.base_revision.is_none());
    assert!(store.conn().query_row("SELECT blocking_count>0 AND reviewable_pr_count=0 AND NOT structured_complete FROM work_observations",[],|r|r.get::<_,bool>(0)).unwrap());
    let audit = store.audit(true).unwrap();
    assert!(audit.ok, "{:?}", audit.findings);
    drop(store);
    assert_eq!(Store::init(&db).unwrap().1, InitOutcome::Current);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn migration_quarantines_ambiguous_observations_conflicts_and_legacy_sends() {
    let dir = temp_dir("legacy");
    let db = dir.join("planner.sqlite");
    fixture_v15(&db).execute_batch("INSERT INTO work_bindings VALUES('w','github','ORG/ONE','other',18,'other-url','rev','t'),('w','github','org/two','node',17,'url','rev','t');
        INSERT INTO work_conflicts VALUES('choice','w','acceptance','a,b','local','remote',1,NULL,'t',NULL);
        INSERT INTO sync_outbox VALUES ('op','w','github','org/one','create_issue','rev','{}','uncertain',1,'receipt','t','t'),('link','w','github','org/one','link_sub_issue','rev','{}','deferred_conflict_check',0,NULL,'t','t')").unwrap();
    let (mut store, _) = Store::init_with_backup(&db, &dir.join("pre.sqlite")).unwrap();
    assert_eq!(store.legacy_hold_count().unwrap(), 7);
    assert_eq!(store.list_work_conflicts(false).unwrap().len(), 7);
    assert!(store.get_work_binding("w", "github", "org/one").is_err());
    assert!(store.conn().query_row("SELECT count(*)=3 AND min(identity_state)='ambiguous' AND max(identity_state)='ambiguous' FROM work_bindings",[],|r|r.get::<_,bool>(0)).unwrap());
    assert!(store.conn().query_row("SELECT NOT EXISTS(SELECT 1 FROM sync_outbox) AND NOT EXISTS(SELECT 1 FROM work_observations) AND EXISTS(SELECT 1 FROM work_legacy WHERE legacy_key='op' AND json_extract(row_json,'$.remote_receipt')='receipt')",[],|r|r.get::<_,bool>(0)).unwrap());
    assert!(
        store
            .task_start(&test_session("test"), 1, None, true)
            .is_err()
    );
    assert_eq!(store.show(1, 1).unwrap().open_conflicts.len(), 7);
    assert!(
        store
            .audit(true)
            .unwrap()
            .findings
            .iter()
            .any(|f| f.check == "legacy_review")
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn no_foreign_empty_or_future_authority_is_migrated() {
    let dir = temp_dir("refuse_init");
    let db = dir.join("existing.sqlite");
    assert!(Store::init_with_backup(&db, &dir.join("pre")).is_err());
    assert!(!db.exists());
    std::fs::File::create_new(&db).unwrap();
    assert!(Store::init(&db).is_err());
    let conn = Connection::open(&db).unwrap();
    for sql in [
        "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT)",
        "INSERT INTO meta VALUES('authority','other'),('schema_version','14')",
        "UPDATE meta SET value='papertiger.planner' WHERE key='authority';UPDATE meta SET value='99' WHERE key='schema_version'",
    ] {
        conn.execute_batch(sql).unwrap();
        assert!(Store::init(&db).is_err());
        assert!(Store::init_with_backup(&db, &dir.join("pre")).is_err());
    }
    drop(conn);
    std::fs::remove_dir_all(dir).unwrap();
}

fn work_fixture(store: &mut Store) -> String {
    let session = test_session("fixture");
    store
        .plan_add(
            &session,
            &NewPlan {
                slug: "work".into(),
                title: "Work".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    store
        .task_add(
            &session,
            &NewTask {
                plan: Some("work".into()),
                title: "Milestone".into(),
                intent: "Document startup".into(),
                kind: TaskKind::Feature,
                priority: Priority::Next,
                parent_seq: None,
                tags: vec![],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap();
    store
        .edit_public(
            &session,
            1,
            &papertiger_core::PublicEdit {
                title: Some("Milestone".into()),
                outcome: Some("Document startup".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .contract
        .uid
}
fn bind(
    store: &mut Store,
    uid: &str,
    repo: &str,
    rid: i64,
    id: i64,
    node: &str,
) -> papertiger_core::PtResult<i64> {
    store.insert_confirmed_binding(
        uid,
        &crate::work_store::ConfirmedIssue {
            repository: repo,
            repository_id: rid,
            number: 17,
            issue_id: id,
            node_id: node,
            url: &format!("https://github.com/{repo}/issues/17"),
        },
    )
}
fn observation(binding_id: i64) -> papertiger_core::WorkObservation {
    papertiger_core::WorkObservation {
        binding_id,
        source: "github".into(),
        remote_state: "open".into(),
        state_reason: None,
        assignees: vec![],
        labels: vec![],
        linked_prs: vec![],
        observed_at: "now".into(),
        body_digest: "digest".into(),
        structured_complete: false,
        raw_title: format!("Title {binding_id}"),
        raw_body: None,
        remote_digest: "raw".into(),
        updated_remote_at: None,
        dialect: "foreign".into(),
        coverage: serde_json::json!({}),
        relations: serde_json::json!({}),
        blocking_count: 1,
    }
}

#[test]
fn duplicate_remote_ids_nodes_and_repo_numbers_refuse_binding() {
    let mut store = Store::open_in_memory().unwrap();
    let uid = work_fixture(&mut store);
    let id = bind(&mut store, &uid, "org/one", 1, 6991062935, "node").unwrap();
    assert_eq!(
        store
            .binding_by_issue_id("github", 6991062935)
            .unwrap()
            .unwrap()
            .binding_id,
        id
    );
    for (repo, rid, issue, node) in [
        ("org/two", 2, 6991062935, "other"),
        ("org/two", 2, 8, "node"),
        ("Org/ONE", 2, 9, "other"),
        ("org/two", 1, 9, "other"),
        ("org/one", 1, 8, "other"),
    ] {
        assert!(bind(&mut store, &uid, repo, rid, issue, node).is_err());
    }
}
#[test]
fn two_repositories_same_number_have_distinct_observations_and_one_task_row() {
    let mut store = Store::open_in_memory().unwrap();
    let uid = work_fixture(&mut store);
    for i in [1, 2] {
        let id = bind(
            &mut store,
            &uid,
            &format!("org/repo{i}"),
            i,
            100 + i,
            &format!("n{i}"),
        )
        .unwrap();
        let b = store.binding_by_id(id).unwrap().unwrap();
        store.record_observation(&b, &observation(id), &[]).unwrap();
    }
    let detail = store.show(1, 1).unwrap();
    assert!(detail.work_url.is_none());
    assert_eq!(detail.work_urls.len(), 2);
    assert_eq!(
        store
            .list(&ListFilter {
                all_plans: true,
                ..Default::default()
            })
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        store
            .conn()
            .query_row(
                "SELECT count(DISTINCT raw_title) FROM work_observations",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        2
    );
    crate::schema::rebuild_all_projections(store.conn()).unwrap();
    assert!(
        store
            .task_claim_next(&test_session("worker"), &ClaimFilter::default())
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .task_start(&test_session("worker"), 1, None, true)
            .is_err()
    );
}

#[test]
fn inbox_filters_closed_merged_draft_unknown_before_limit_and_preserves_commit_reason() {
    let mut store = Store::open_in_memory().unwrap();
    let uid = work_fixture(&mut store);
    store
        .task_start(&test_session("fixture"), 1, None, false)
        .unwrap();
    store
        .gate_resolve(
            &test_session("fixture"),
            &ResolveGate {
                seq: 1,
                name: "public-obligations".into(),
                evidence_locator: "note:checked".into(),
                evidence_sha256: None,
                note: None,
                subject_commit: Some("a".repeat(40)),
                declared_scope: vec![],
                outcome: EvidenceOutcome::Pass,
                authority: EvidenceAuthority::HumanAttestation,
            },
            None,
        )
        .unwrap();
    store.conn().execute_batch("INSERT INTO commit_associations(task_id,repository,commit_oid,recorded_at) VALUES(1,'repo','oid','now')").unwrap();
    let id = bind(&mut store, &uid, "org/one", 1, 99, "node").unwrap();
    let mut b = store.binding_by_id(id).unwrap().unwrap();
    let mut obs = observation(id);
    obs.blocking_count = 0;
    for (state, draft, confirmed, merged) in [
        ("CLOSED", false, true, false),
        ("OPEN", false, true, true),
        ("OPEN", true, true, false),
        ("OPEN", false, false, false),
        ("OPEN", false, true, false),
    ] {
        obs.linked_prs = vec![papertiger_core::work::ObservedPr {
            repository: Some("org/repo".into()),
            id: Some(400),
            base_ref: Some("main".into()),
            base_oid: Some("a".repeat(40)),
            merge_oid: None,
            review_state: None,
            coverage: Some("complete".into()),
            number: 8,
            url: "url".into(),
            state: state.into(),
            is_draft: draft,
            head_oid: Some("b".repeat(40)),
            checks_state: None,
            author: None,
            detail_confirmed: confirmed,
            merged_at: merged.then(|| "today".into()),
        }];
        store.record_observation(&b, &obs, &[]).unwrap();
        assert!(store.record_observation(&b, &obs, &[]).is_err());
        b = store.binding_by_id(id).unwrap().unwrap();
        let reviews = store.inbox(None, 5).unwrap().ready_to_review;
        assert_eq!(reviews.len(), 1);
        assert_eq!(
            reviews[0].reason.starts_with("linked"),
            state == "OPEN" && confirmed && !merged && !draft
        );
    }
    store.mark_observation_stale(&b).unwrap();
    assert!(store.inbox(None, 5).unwrap().ready_to_review.is_empty());
}

#[test]
fn backup_restore_blocks_even_explicit_replay_until_recovery() {
    let dir = temp_dir("restore");
    let db = dir.join("db.sqlite");
    let copy = dir.join("copy.sqlite");
    let (mut store, _) = Store::init(&db).unwrap();
    let uid = work_fixture(&mut store);
    let id = bind(&mut store, &uid, "org/one", 1, 99, "node").unwrap();
    store.conn().execute("INSERT INTO sync_outbox(operation_id,work_uid,binding_id,op_kind,expected_revision,payload_json,payload_digest,plan_digest,plan_json,approval_generation,ordinal,state,created_at,updated_at) VALUES('op',?1,?2,'create_issue','rev','{}','digest','plan','{}',0,1,'pending','t','t')",rusqlite::params![uid,id]).unwrap();
    store.conn().execute_batch("INSERT INTO sync_drainer VALUES(1,'stale','t');INSERT INTO sync_attempts(operation_id,attempt,token,started_at) VALUES('op',1,'attempt','t')").unwrap();
    let receipt = store.backup(&copy).unwrap();
    assert_eq!(
        receipt.sha256,
        papertiger_core::hash_file_sha256(&copy).unwrap().0
    );
    assert!(!store.restore_required().unwrap());
    assert!(store.backup(&copy).is_err());
    let mut restored = Store::open_read_write(&copy).unwrap();
    assert!(restored.require_publication_enabled().is_err());
    let lock = restored.lock_sync().unwrap();
    assert!(restored.recover_sync().is_err());
    drop(lock);
    assert_eq!(restored.recover_sync().unwrap(), 1);
    restored.require_publication_enabled().unwrap();
    assert!(restored.conn().query_row("SELECT state='uncertain' AND NOT EXISTS(SELECT 1 FROM sync_drainer) AND EXISTS(SELECT 1 FROM sync_attempts) FROM sync_outbox",[],|r|r.get::<_,bool>(0)).unwrap());
    assert!(restored.audit(true).unwrap().ok);
    drop(restored);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn new_authoritative_tables_require_admission() {
    let dir = temp_dir("guards");
    let db = dir.join("db.sqlite");
    drop(Store::init(&db).unwrap());
    let raw = Connection::open(&db).unwrap();
    for table in [
        "work_legacy",
        "sync_attempts",
        "sync_drainer",
        "work_bindings",
        "work_observations",
        "work_conflicts",
        "sync_outbox",
    ] {
        assert!(
            raw.execute(&format!("DELETE FROM {table}"), [])
                .unwrap_err()
                .to_string()
                .contains(crate::write_guard::ADMISSION_FN)
        );
    }
    drop(raw);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn missing_base_skipped_write_and_edit_between_reads_never_advance_base() {
    let mut store = Store::open_in_memory().unwrap();
    let uid = work_fixture(&mut store);
    let id = bind(&mut store, &uid, "org/one", 1, 99, "node").unwrap();
    let binding = store.binding_by_id(id).unwrap().unwrap();
    let mut obs = observation(id);
    obs.raw_body = Some("## Outcome\n\nDocument startup\n".into());
    obs.body_digest = papertiger_core::sha256_hex(obs.raw_body.as_ref().unwrap().as_bytes());
    obs.dialect = "plain".into();
    obs.structured_complete = true;
    obs.blocking_count = 0;
    store.record_observation(&binding, &obs, &[]).unwrap();
    assert!(store.manual_proposal(id, "raw").is_err());
    assert_eq!(
        store.binding_by_id(id).unwrap().unwrap().base_revision,
        None
    );
    // Fixture only: the existing owned baseline differs from the reviewed local title.
    let revision = store.get_work_item(&uid).unwrap().unwrap().revision_digest;
    store.conn().execute("UPDATE work_bindings SET base_revision=?1,base_title=?2,base_body=?3,base_body_digest=?4,base_remote_digest=?5,body_mode='owned_plain' WHERE binding_id=?6",rusqlite::params![revision,obs.raw_title,obs.raw_body,obs.body_digest,obs.remote_digest,id]).unwrap();
    store
        .conn()
        .execute(
            "UPDATE work_items SET publication_state='curated' WHERE work_uid=?1",
            [&uid],
        )
        .unwrap();
    let proposal = store.manual_proposal(id, "raw").unwrap().unwrap();
    assert_eq!(proposal.before.title, obs.raw_title);
    assert_eq!(proposal.proposed_title, "Milestone");
    let refreshed = store.binding_by_id(id).unwrap().unwrap();
    obs.raw_title = "Edited by colleague".into();
    obs.remote_digest = "other".into();
    store
        .record_observation(&refreshed, &obs, &["raw_drift"])
        .unwrap();
    assert!(store.manual_proposal(id, "raw").is_err());
    assert!(store.manual_proposal(id, "other").is_err());
    assert_eq!(
        store
            .conn()
            .query_row(
                "SELECT base_remote_digest FROM work_bindings WHERE binding_id=?1",
                [id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "raw"
    );
}
#[test]
fn approval_rolls_back_last_insert_and_rejects_stale_preview() {
    use papertiger_core::{Destination, PublicEdit, RepoRef};
    let mut st = Store::open_in_memory().unwrap();
    work_fixture(&mut st);
    let s = test_session("fixture");
    let dest = Destination {
        repo: RepoRef {
            id: 7,
            full_name: "org/project".into(),
        },
        visibility: "public".into(),
    };
    let p = st.preview_publication(1, &dest).unwrap();
    st.conn.execute_batch("CREATE TEMP TRIGGER fail_queue BEFORE INSERT ON sync_outbox BEGIN SELECT RAISE(ABORT,'insert failed'); END;").unwrap();
    assert!(st.enqueue_publication(&s, 1, &dest, &p.digest).is_err());
    assert!(
        st.list_work_bindings("github", "org/project")
            .unwrap()
            .is_empty()
    );
    st.conn.execute_batch("DROP TRIGGER fail_queue").unwrap();
    for _ in 0..2 {
        assert!(
            st.enqueue_publication(&s, 1, &dest, &p.digest)
                .unwrap()
                .queued
        );
    }
    assert!(
        st.list_work_bindings("github", "org/project").unwrap()[0]
            .base_revision
            .is_none()
    );
    let counts = |st: &Store, state: &str| {
        st.conn
            .query_row(
                "SELECT count(*) FROM sync_outbox WHERE state=?1",
                [state],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(counts(&st, "pending"), 1);
    st.task_tag_add(&s, 1, "internal").unwrap();
    assert!(st.preview_publication(1, &dest).is_err());
    assert_eq!(counts(&st, "quarantined"), 1);
    st.task_tag_remove(&s, 1, "internal").unwrap();
    assert!(st.enqueue_publication(&s, 1, &dest, &p.digest).is_err());
    let next = st.preview_publication(1, &dest).unwrap();
    st.enqueue_publication(&s, 1, &dest, &next.digest).unwrap();
    st.edit_public(
        &s,
        1,
        &PublicEdit {
            revoke: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(st.preview_publication(1, &dest).is_err());
    assert_eq!(counts(&st, "quarantined"), 2);
}
#[test]
fn proof_change_after_green_stales_receipt_until_fresh_pass() {
    let mut st = Store::open_in_memory().unwrap();
    work_fixture(&mut st);
    let s = test_session("fixture");
    let name = "public-obligations";
    let mut input = ResolveGate {
        seq: 1,
        name: name.into(),
        evidence_locator: "note:checked".into(),
        evidence_sha256: None,
        note: None,
        subject_commit: Some("a".repeat(40)),
        declared_scope: vec![],
        outcome: EvidenceOutcome::Fail,
        authority: EvidenceAuthority::HumanAttestation,
    };
    assert!(st.gate_resolve(&s, &input, None).is_err());
    assert!(st.gate_waive(&s, 1, name, "skip").is_err());
    assert!(st.gate_remove(&s, 1, name, None).is_err());
    let git = MockGit {
        head: "a".repeat(40),
        existing_commits: vec![],
        changed_paths: vec![],
    };
    input.outcome = EvidenceOutcome::Pass;
    st.gate_resolve(&s, &input, None).unwrap();
    let verify = |st: &Store| st.evidence_verify(Some(1), None, &git).unwrap()[0].applicability;
    assert_eq!(verify(&st), EvidenceApplicability::Current);
    st.edit_public(
        &s,
        1,
        &papertiger_core::PublicEdit {
            title: Some("Better title".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(verify(&st), EvidenceApplicability::Current);
    for proof in [vec!["check fixtures".into()], vec![]] {
        st.edit_public(
            &s,
            1,
            &papertiger_core::PublicEdit {
                proof: Some(proof),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(verify(&st), EvidenceApplicability::Stale);
        assert!(crate::work_store::proof::require_current(st.conn(), 1).is_err());
    }
    st.gate_resolve(&s, &input, None).unwrap();
    assert_eq!(verify(&st), EvidenceApplicability::Current);
    crate::work_store::proof::require_current(st.conn(), 1).unwrap();
}

mod delivery_faults {
    use super::*;
    use papertiger_core::{Destination, IssueKey, OutboxState, RepoRef};
    use serde_json::json;
    fn destination() -> Destination {
        Destination {
            repo: RepoRef {
                id: 42,
                full_name: "team/fixture".into(),
            },
            visibility: "public".into(),
        }
    }
    fn setup(st: &mut Store, s: &SessionInfo) -> String {
        work_fixture(st);
        let dest = destination();
        let p = st.preview_publication(1, &dest).unwrap();
        st.enqueue_publication(s, 1, &dest, &p.digest).unwrap();
        st.delivery_statuses(&dest.repo.full_name, Some(&p.digest))
            .unwrap()
            .remove(0)
            .operation_id
    }
    fn sync_mode(st: &Store) -> i64 {
        st.conn()
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap()
    }
    #[test]
    fn crash_after_receipt_or_between_bind_and_ack_recovers_by_id() {
        let dir = temp_dir("crash-receipt");
        let db = dir.join("db.sqlite");
        let (mut st, _) = Store::init(&db).unwrap();
        let s = test_session("fixture");
        let op_id = setup(&mut st, &s);
        let dest = destination();
        let p = st.begin_drain(&s).unwrap();
        assert_eq!(sync_mode(&st), 2);
        let op = st.send_candidate(&p, &op_id).unwrap();
        let mut attempt = st.claim_send(&p, &op, &dest, None).unwrap().unwrap();
        let key = IssueKey {
            repository: dest.repo.clone(),
            number: 27,
            id: 9000000000,
            node_id: "node-27".into(),
            url: "https://github.com/team/fixture/issues/27".into(),
        };
        let request = attempt.take_request().unwrap();
        assert_eq!(request.payload().repo(), &dest.repo);
        st.record_receipt(&p, attempt, Some(key.clone())).unwrap();
        drop(p);
        drop(st);
        let mut st = Store::open_read_write(&db).unwrap();
        let p = st.begin_drain(&s).unwrap();
        let current = st.send_candidate(&p, &op_id).unwrap();
        assert_eq!(current.status().state, OutboxState::Received);
        assert!(st.claim_send(&p, &current, &dest, None).is_err());
        let id = current.source().binding_id;
        let draft = st.public_draft(1).unwrap();
        let mut obs = observation(id);
        obs.raw_title = draft.title;
        obs.body_digest = papertiger_core::sha256_hex(draft.body.as_bytes());
        obs.raw_body = Some(draft.body);
        obs.dialect = "plain".into();
        obs.structured_complete = true;
        obs.blocking_count = 0;
        obs.coverage = json!({"gaps":[],"frontier":{}});
        obs.relations = json!({"nodes":{key.id.to_string():{"key":key,"state":"open","gaps":[],"parent":null,"blockers":[],"children":[]}},"frontier":{},"dependency_cycles":[],"hierarchy_cycles":[]});
        let mut moved = obs.clone();
        moved.relations["nodes"][key.id.to_string()]["key"]["node_id"] = json!("other");
        assert!(st.confirm_create(&p, &current, &moved).is_err());
        st.conn().execute_batch("CREATE TEMP TRIGGER fail_ack BEFORE UPDATE OF state ON sync_outbox WHEN NEW.state='done' BEGIN SELECT RAISE(ABORT,'injected crash at ack'); END;").unwrap();
        assert!(st.confirm_create(&p, &current, &obs).is_err());
        assert!(st.observed_revision(id).unwrap().is_none());
        assert_eq!(st.binding_by_id(id).unwrap().unwrap().remote_issue_id, None);
        assert_eq!(
            st.send_candidate(&p, &op_id).unwrap().status().state,
            OutboxState::Received
        );
        drop(p);
        drop(st);
        let mut st = Store::open_read_write(&db).unwrap();
        let p = st.begin_drain(&s).unwrap();
        let op = st.send_candidate(&p, &op_id).unwrap();
        assert!(st.confirm_create(&p, &op, &obs).unwrap());
        assert!(st.confirm_create(&p, &op, &obs).is_err());
        let b = st.binding_by_id(id).unwrap().unwrap();
        assert_eq!(b.remote_issue_id, Some(key.id));
        assert_eq!(b.base_revision, Some(draft.revision));
        assert!(st.conn().query_row("SELECT count(*)=1 AND max(attempt)=1 AND max(result)='confirmed' FROM sync_attempts",[],|r|r.get::<_,bool>(0)).unwrap());
        st.end_drain(p).unwrap();
        assert_eq!(sync_mode(&st), 1);
        assert!(st.audit(true).unwrap().ok);
        drop(st);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn payload_drift_quarantines_even_before_first_attempt() {
        for change in [
            "payload_json='{}'",
            "plan_json='{}'",
            "payload_digest='unknown'",
            "approval_generation=approval_generation+1",
            "expected_revision='bad'",
        ] {
            let mut st = Store::open_in_memory().unwrap();
            let s = test_session("fixture");
            let id = setup(&mut st, &s);
            st.conn()
                .execute(&format!("UPDATE sync_outbox SET {change}"), [])
                .unwrap();
            let p = st.begin_drain(&s).unwrap();
            assert!(st.begin_drain(&s).is_err());
            let op = st.send_candidate(&p, &id).unwrap();
            assert!(
                st.claim_send(&p, &op, &destination(), None)
                    .unwrap()
                    .is_none()
            );
            let held = st.send_candidate(&p, &id).unwrap();
            assert_eq!(held.status().state, OutboxState::Quarantined);
            assert_eq!(held.status().attempts, 0);
            st.end_drain(p).unwrap();
        }
    }
    #[test]
    fn failed_receipt_commit_becomes_uncertain_and_releases_owner() {
        let mut st = Store::open_in_memory().unwrap();
        let s = test_session("fixture");
        let id = setup(&mut st, &s);
        st.conn().execute_batch("CREATE TEMP TRIGGER fail_receipt BEFORE UPDATE ON sync_attempts WHEN NEW.result='received' BEGIN SELECT RAISE(ABORT,'injected receipt commit failure'); END;").unwrap();
        let result = st.with_drain(&s, |st, p| {
            let op = st.send_candidate(p, &id)?;
            let mut send = st.claim_send(p, &op, &destination(), None)?.unwrap();
            send.take_request()?;
            st.record_receipt(
                p,
                send,
                Some(IssueKey {
                    repository: destination().repo,
                    number: 8,
                    id: 9,
                    node_id: "node".into(),
                    url: "https://github.com/team/fixture/issues/8".into(),
                }),
            )
        });
        assert!(result.is_err());
        let p = st.begin_drain(&s).unwrap();
        let op = st.send_candidate(&p, &id).unwrap();
        assert_eq!(op.status().state, OutboxState::Uncertain);
        assert!(op.receipt().is_none());
        assert_eq!(op.status().attempts, 1);
        assert!(st.claim_send(&p, &op, &destination(), None).is_err());
        st.end_drain(p).unwrap();
    }
}
