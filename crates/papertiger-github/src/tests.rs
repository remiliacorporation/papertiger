use std::collections::BTreeMap;
use std::sync::Mutex;

use papertiger_core::{
    ErrorCode, Priority, ProvenanceSource, PtError, PtResult, SessionInfo, TaskKind,
    work::ObservedPr,
};
use papertiger_store::Store;
use papertiger_store::mutate::{FinishTask, NewPlan, NewTask, TaskEdit};

use crate::sync::sync_repository;
use crate::transport::{GitHubTransport, RemoteIssueSnapshot};

use crate::transport::RepoInfo;
use papertiger_core::{Coverage, IssueEdge, IssueKey, IssueState, RepoRef};
fn key(repo: &str, rid: i64, n: i64) -> IssueKey {
    IssueKey {
        repository: RepoRef {
            id: rid,
            full_name: repo.into(),
        },
        id: rid * 7000000000 + n,
        node_id: format!("node_{rid}_{n}"),
        number: n,
        url: format!("https://github.com/{repo}/issues/{n}"),
    }
}
fn edge(repo: &str, rid: i64, n: i64) -> IssueEdge {
    IssueEdge {
        issue: key(repo, rid, n),
        state: IssueState::Open,
        state_reason: None,
        created_at: "2026-01-01T00:00:00Z".into(),
    }
}
fn snapshot(repo: &str, rid: i64, n: i64) -> RemoteIssueSnapshot {
    RemoteIssueSnapshot {
        key: key(repo, rid, n),
        state: IssueState::Open,
        state_reason: None,
        title: "Document startup".into(),
        body: Some("## Outcome\n\nExplain setup\n".into()),
        updated_at: "2026-01-01T00:00:00Z".into(),
        assignees: Coverage::Complete(vec![]),
        labels: Coverage::Complete(vec![]),
        linked_prs: Coverage::Complete(vec![]),
        blocked_by: Coverage::Complete(vec![]),
        sub_issues: Coverage::Complete(vec![]),
        parent: Coverage::Complete(None),
    }
}
mod delivery;
#[derive(Default)]
struct MockState {
    delivery: delivery::Writer,
    issues: BTreeMap<(i64, i64), RemoteIssueSnapshot>,
}
#[derive(Default)]
struct MockGitHub {
    state: Mutex<MockState>,
}
impl GitHubTransport for MockGitHub {
    fn post(
        &self,
        request: papertiger_store::work_store::delivery::AuthorizedPost,
    ) -> PtResult<IssueKey> {
        GhCliTransport::new(self).post(request)
    }
    fn branch_tip(&self, _repo: &str, _branch: &str) -> PtResult<String> {
        Ok("a".repeat(40))
    }
    fn pull_reads(&self) -> PtResult<&dyn crate::pulls::PullReads> {
        Err(PtError::external("fixture has no pull inventory"))
    }
    fn repository(&self, repo: &str) -> PtResult<RepoInfo> {
        let st = self.state.lock().unwrap();
        let key = st
            .issues
            .values()
            .find(|s| s.key.repository.full_name == repo)
            .ok_or_else(|| PtError::not_found("repository missing"))?
            .key
            .repository
            .clone();
        Ok(RepoInfo {
            key,
            default_branch: "main".into(),
            visibility: "public".into(),
        })
    }
    fn list_issues(&self, repo: &str, _state: &str) -> PtResult<Vec<IssueKey>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .issues
            .values()
            .filter(|s| s.key.repository.full_name == repo)
            .map(|s| s.key.clone())
            .collect())
    }
    fn fetch_issue(&self, repo: &str, number: i64) -> PtResult<RemoteIssueSnapshot> {
        let rid = self.repository(repo)?.key.id;
        self.state
            .lock()
            .unwrap()
            .issues
            .get(&(rid, number))
            .cloned()
            .ok_or_else(|| PtError::not_found("issue missing"))
    }
}

fn sess(actor: &str) -> SessionInfo {
    SessionInfo {
        session_key: format!("s-{actor}"),
        actor: actor.to_owned(),
        harness: Some("test".into()),
        provider: None,
        model: None,
        reasoning_effort: None,
        source: ProvenanceSource::Human,
    }
}

#[test]
fn hostile_zero_lock_in_multiplayer_acceptance_suite() {
    let repo = "remilia/shared-repo";
    let dir = std::env::temp_dir().join(papertiger_core::new_uuid_v7());
    let db = dir.join("planner.sqlite");
    let (mut store, _) = Store::init(&db).unwrap();
    let onno = sess("onno");
    store
        .plan_add(
            &onno,
            &NewPlan {
                slug: "multiplayer".into(),
                title: "Multiplayer Sync".into(),
                intent: String::new(),
            },
        )
        .unwrap();

    // 1. Onno creates 12-task subtree including 2 private probes (must NEVER leak to GitHub!)
    let root = store
        .task_add(
            &onno,
            &NewTask {
                plan: Some("multiplayer".into()),
                parent_seq: None,
                title: "Ship streaming parser".into(),
                intent: "Support zero-copy chunk decoding across platforms".into(),
                kind: TaskKind::Goal,
                priority: Priority::Now,
                tags: vec![],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap()
        .seq
        .unwrap();

    let mut public_children = Vec::new();
    for i in 1..=9 {
        let needs = if i == 2 {
            vec![public_children[0]]
        } else {
            vec![]
        };
        let seq = store
            .task_add(
                &onno,
                &NewTask {
                    plan: Some("multiplayer".into()),
                    parent_seq: Some(root),
                    title: format!("Public milestone {i}"),
                    intent: format!("Deliver public outcome {i}"),
                    kind: TaskKind::Feature,
                    priority: Priority::Next,
                    tags: vec![],
                    needs_seqs: needs,
                    request_id: None,
                },
            )
            .unwrap()
            .seq
            .unwrap();
        public_children.push(seq);
    }

    // Add 2 private probes (one by kind=Probe, one by tag="private")
    store
        .task_add(
            &onno,
            &NewTask {
                plan: Some("multiplayer".into()),
                parent_seq: Some(root),
                title: "Private spike on C:\\Users\\Onno\\secret".into(),
                intent: "Internal scratch".into(),
                kind: TaskKind::Probe,
                priority: Priority::Later,
                tags: vec![],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap();
    store
        .task_add(
            &onno,
            &NewTask {
                plan: Some("multiplayer".into()),
                parent_seq: Some(root),
                title: "Local-only timing notes for F-2".into(),
                intent: "Private".into(),
                kind: TaskKind::Change,
                priority: Priority::Later,
                tags: vec!["private".into()],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap();

    // Private notes on a public task must NEVER appear in GitHub body
    store
        .task_note(
            &onno,
            public_children[0],
            "PRIVATE THOUGHT: maybe check F-99",
        )
        .unwrap();

    store
        .task_start(&onno, public_children[1], None, false)
        .unwrap();
    let gh = MockGitHub::writer(repo);
    let entries = std::iter::once(root)
        .chain(public_children.iter().copied())
        .collect::<Vec<_>>();
    for &seq in &entries {
        store
            .edit_public(
                &onno,
                seq,
                &papertiger_core::PublicEdit {
                    title: Some(format!("Milestone {seq}")),
                    outcome: Some(format!("Public outcome {seq}")),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let dest = papertiger_core::Destination {
        repo: key(repo, 1, 1).repository,
        visibility: "public".into(),
    };
    let preview = store.preview_publication(root, &dest).unwrap();
    assert_eq!(preview.excluded, 2);
    assert_eq!(preview.actions.len(), 20);
    let api = GhCliTransport::new(&gh);
    for _ in 0..2 {
        store
            .enqueue_publication(&onno, root, &dest, &preview.digest)
            .unwrap();
    }
    gh.fault(1, delivery::Fault::LostResponse);
    let failed = crate::apply_publication(&mut store, &onno, &api, repo, &preview.digest).unwrap();
    assert_eq!(failed.uncertain, 1);
    assert_eq!(failed.blocked, 10);
    assert_eq!(failed.deferred, 9);
    assert_eq!(failed.candidates.len(), 1);
    for _ in 0..2 {
        let pull = sync_repository(&mut store, &onno, &api, repo).unwrap();
        assert_eq!(pull.operations.len(), 20);
        assert_eq!(gh.posts().len(), 1);
    }
    let mut recovery = IntakeRequest {
        issue: Some(format!("{repo}#1")),
        attach: Some(root),
        operation: Some(failed.operations[0].operation_id.clone()),
        ..Default::default()
    };
    recovery.confirm = intake(&api, &onno, &db, &recovery).unwrap().snapshot_digest;
    assert!(
        intake(&api, &onno, &db, &recovery)
            .unwrap()
            .admission
            .is_some()
    );
    let result = crate::apply_publication(&mut store, &onno, &api, repo, &preview.digest).unwrap();
    assert_eq!(result.created, 9, "{result:?}");
    assert_eq!(result.confirmed_links, 10, "{result:?}");
    assert!(
        result
            .operations
            .iter()
            .all(|o| o.state == papertiger_core::OutboxState::Done && o.attempts == 1)
    );
    assert_eq!(gh.posts().len(), 20);
    for _ in 0..2 {
        let report = sync_repository(&mut store, &onno, &api, repo).unwrap();
        assert_eq!(report.observations_updated, 10);
        assert!(store.list_work_conflicts(false).unwrap().is_empty());
    }
    for (i, seq) in entries.iter().enumerate() {
        let b = store
            .find_binding_by_remote_number("github", repo, i as i64 + 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            store.get_work_item(&b.work_uid).unwrap().unwrap().task_seq,
            *seq
        );
    }
    // Verify ZERO Papertiger markup, handles, or private notes leaked to any GitHub issue!
    {
        let st = gh.state.lock().unwrap();
        for issue in st.issues.values() {
            assert!(!issue.body.as_ref().unwrap().contains("papertiger"));
            assert!(!issue.body.as_ref().unwrap().contains("PRIVATE THOUGHT"));
            assert!(!issue.body.as_ref().unwrap().contains("F-2"));
            assert!(!issue.body.as_ref().unwrap().contains("C:\\Users"));
        }
    }

    // 4. Colleague Maya (zero Papertiger installed) + external automation act directly on GitHub:
    //    - External worker opens PR #105 targeting issue #2 (public_children[0])
    //    - Maya edits issue #2's acceptance criteria while Onno edits issue #2's title offline (disjoint!)
    //    - Maya AND Onno both edit issue #3's outcome (true conflict!)
    //    - Maya rewrites issue #4 into unstructured free-form prose
    //    - Maya adds a brand-new sub-issue #99 under root issue #1
    {
        let mut st = gh.state.lock().unwrap();
        // External PR + Maya acceptance edit on issue #2
        let i2 = st.issues.get_mut(&(1, 2)).unwrap();
        i2.linked_prs = Coverage::Complete(vec![ObservedPr {
            repository: Some("org/repo".into()),
            id: Some(400),
            base_ref: Some("main".into()),
            base_oid: Some("a".repeat(40)),
            merge_oid: None,
            review_state: None,
            coverage: Some("complete".into()),
            detail_confirmed: true,
            merged_at: None,
            number: 105,
            url: format!("https://github.com/{repo}/pull/105"),
            state: "OPEN".into(),
            is_draft: false,
            head_oid: Some("b".repeat(40)),
            checks_state: Some("SUCCESS".into()),
            author: Some("ci-worker-bot".into()),
        }]);
        i2.body
            .as_mut()
            .unwrap()
            .push_str("\n## Acceptance\n\n- [ ] Handle EOF cleanly\n");

        // Maya concurrent outcome edit on issue #3
        let i3 = st.issues.get_mut(&(1, 3)).unwrap();
        i3.body = Some("## Outcome\n\nMaya rewrote outcome 2 for streaming backpressure\n".into());

        // Maya unstructured free-form prose on issue #4
        let i4 = st.issues.get_mut(&(1, 4)).unwrap();
        i4.body = Some("Hey team, let's just handle retries with exponential backoff here.".into());

        // Maya creates brand-new sub-issue #99 under root #1
        let mut child = snapshot(repo, 1, 99);
        child.title = "Add fuzz corpus for malformed frames".into();
        child.assignees = Coverage::Complete(vec!["maya".into()]);
        st.issues.insert((1, 99), child);
        st.issues.get_mut(&(1, 1)).unwrap().sub_issues =
            Coverage::Complete((2..=10).chain([99]).map(|n| edge(repo, 1, n)).collect());
        st.issues.get_mut(&(1, 5)).unwrap().blocked_by = Coverage::Complete(vec![edge(repo, 1, 6)]);
        st.issues.get_mut(&(1, 6)).unwrap().blocked_by = Coverage::Complete(vec![edge(repo, 1, 5)]);
    }

    // Onno edits offline:
    // - issue #2 (public_children[0]): disjoint title change
    store
        .task_edit(
            &onno,
            public_children[0],
            &TaskEdit {
                title: Some("Public milestone 1 (zero-copy)".into()),
                ..Default::default()
            },
        )
        .unwrap();
    // - issue #3 (public_children[1]): concurrent outcome change -> must materialize conflict!
    store
        .task_edit(
            &onno,
            public_children[1],
            &TaskEdit {
                intent: Some("Onno rewrote outcome 2 for SIMD decoding".into()),
                ..Default::default()
            },
        )
        .unwrap();

    store
        .edit_public(
            &onno,
            public_children[0],
            &papertiger_core::PublicEdit {
                title: Some("Zero-copy decoding".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .edit_public(
            &onno,
            public_children[1],
            &papertiger_core::PublicEdit {
                outcome: Some("Vectorized decoding".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let before = gh.state.lock().unwrap().issues.clone();
    let report = sync_repository(&mut store, &onno, &gh, repo).unwrap();
    assert_eq!(gh.state.lock().unwrap().issues, before);
    assert!(
        store
            .find_binding_by_remote_number("github", repo, 99)
            .unwrap()
            .is_none()
    );
    assert!(report.conflicts_detected >= 3);
    assert!(
        store
            .list_work_conflicts(false)
            .unwrap()
            .iter()
            .any(|c| c.field == "dependencies")
    );
    let rec2 = store
        .get_work_item_for_task(public_children[0])
        .unwrap()
        .unwrap();
    assert_eq!(rec2.contract.title, "Zero-copy decoding");
    assert_eq!(rec2.contract.acceptance[0].text, "Handle EOF cleanly");
    assert_eq!(gh.fetch_issue(repo, 2).unwrap().title, "Milestone 2");
    assert!(
        store
            .list_work_conflicts(false)
            .unwrap()
            .iter()
            .any(|c| c.field == "outcome")
    );
    assert_eq!(
        store.load_task(public_children[0]).unwrap().title,
        "Public milestone 1 (zero-copy)"
    );
    // Verify external PR #105 appears in local `inbox().ready_to_review`!
    let inbox = store.inbox(None, 5).unwrap();
    assert!(
        inbox
            .ready_to_review
            .iter()
            .any(|i| i.title.contains("Public milestone 1")),
        "external PR should route task to ready_to_review"
    );
    assert!(!inbox.conflicts.is_empty(), "conflicts surfaced in inbox");

    // Verify unresolved proof-invalidating conflict on issue #3 BLOCKS `task_finish`!
    let finish_err = store
        .task_finish(
            &onno,
            &FinishTask {
                seq: public_children[1],
                result: "attempted close while conflicted".into(),
                commits: vec![],
                expected_revision: None,
                request_id: None,
            },
        )
        .unwrap_err();
    assert_eq!(finish_err.code, ErrorCode::Conflict);

    // Verify Maya's unstructured prose on issue #4 was NOT overwritten!
    let i4_after = gh
        .state
        .lock()
        .unwrap()
        .issues
        .get(&(1, 4))
        .unwrap()
        .clone();
    assert!(
        i4_after
            .body
            .as_ref()
            .unwrap()
            .contains("exponential backoff")
    );
    let mut create = IntakeRequest {
        issue: Some(format!("{repo}#99")),
        create: true,
        plan: Some("multiplayer".into()),
        kind: Some(TaskKind::Feature),
        parent: Some(root),
        ..Default::default()
    };
    create.confirm = intake(&gh, &onno, &db, &create).unwrap().snapshot_digest;
    let imported = intake(&gh, &onno, &db, &create).unwrap().admission.unwrap();
    assert!(!imported.existing);
    assert!(store.audit(true).unwrap().ok);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn leak_guard_refuses_private_handle_or_path_before_share() {
    let mut store = Store::open_in_memory().unwrap();
    let onno = sess("onno");
    store
        .plan_add(
            &onno,
            &NewPlan {
                slug: "leak".into(),
                title: "Leak".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    let seq = store
        .task_add(
            &onno,
            &NewTask {
                plan: Some("leak".into()),
                parent_seq: None,
                title: format!("Fix {}-{} regression", 'F', 123),
                intent: "Depends on internal handle".into(),
                kind: TaskKind::Bug,
                priority: Priority::Now,
                tags: vec![],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap()
        .seq
        .unwrap();

    let err = store
        .edit_public(
            &onno,
            seq,
            &papertiger_core::PublicEdit {
                title: Some(format!("Fix {}-{} regression", 'F', 123)),
                outcome: Some("safe".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(store.get_work_item_for_task(seq).unwrap().is_none());
    assert_eq!(err.code, ErrorCode::LeakRefused);
}

#[test]
fn foreign_prose_unknown_section_and_crlf_remain_byte_exact() {
    let repo = "org/foreign";
    let mut store = Store::open_in_memory().unwrap();
    let actor = sess("test");
    store
        .plan_add(
            &actor,
            &NewPlan {
                slug: "work".into(),
                title: "Work".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    store
        .task_add(
            &actor,
            &NewTask {
                title: "Local title".into(),
                intent: "Local outcome".into(),
                kind: TaskKind::Change,
                priority: Priority::Next,
                plan: Some("work".into()),
                parent_seq: None,
                tags: vec![],
                needs_seqs: vec![],
                request_id: None,
            },
        )
        .unwrap();
    let contract = store
        .edit_public(
            &actor,
            1,
            &papertiger_core::PublicEdit {
                title: Some("Local title".into()),
                outcome: Some("Local outcome".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .contract;
    let url = format!("https://github.com/{repo}/issues/1");
    let id = store
        .insert_confirmed_binding(
            &contract.uid,
            &papertiger_store::work_store::ConfirmedIssue {
                repository: repo,
                repository_id: 1,
                issue_id: 9,
                number: 1,
                node_id: "node",
                url: &url,
            },
        )
        .unwrap();
    let gh = MockGitHub::default();
    let mut revisions = std::collections::BTreeSet::new();
    for body in [
        Some("  Café ☕   \r\n"),
        Some("## Outcome\n\nCafé\n\n## Unknown\n\n<!-- preserve -->\n"),
        Some("## Outcome\r\n\r\nCafé\r\n"),
        Some("## Outcome\n\nCafé\n"),
        Some(""),
        Some("null"),
        None,
    ] {
        let mut snap = snapshot(repo, 1, 1);
        snap.key.id = 9;
        snap.key.node_id = "node".into();
        snap.title = "Foreign title  ".into();
        snap.body = body.map(str::to_owned);
        gh.state.lock().unwrap().issues.insert((1, 1), snap.clone());
        sync_repository(&mut store, &actor, &gh, repo).unwrap();
        let raw = store.observed_revision(id).unwrap().unwrap();
        assert_eq!(raw.body.as_deref(), body);
        assert_eq!(raw.title, snap.title);
        assert!(revisions.insert(raw.remote_digest.clone()));
        if let Some(text) = body {
            assert_eq!(
                raw.body_digest,
                papertiger_core::sha256_hex(text.as_bytes())
            );
        }
        sync_repository(&mut store, &actor, &gh, repo).unwrap();
        assert_eq!(store.observed_revision(id).unwrap().unwrap(), raw);
        assert!(store.manual_proposal(id, &raw.remote_digest).is_err());
        assert_eq!(
            store.binding_by_id(id).unwrap().unwrap().base_revision,
            None
        );
        assert_eq!(
            store
                .get_work_item(&contract.uid)
                .unwrap()
                .unwrap()
                .contract,
            contract
        );
        assert_eq!(gh.fetch_issue(repo, 1).unwrap(), snap);
    }
    gh.state.lock().unwrap().issues.clear();
    assert!(sync_repository(&mut store, &actor, &gh, repo).is_err());
    let stale = store.observed_revision(id).unwrap().unwrap();
    assert!(stale.stale);
    assert!(stale.body.is_none());
    assert!(crate::transport::decode_body(&serde_json::json!({})).is_err());
    assert!(crate::transport::decode_body(&serde_json::json!({"body":false})).is_err());
    assert_eq!(
        crate::transport::decode_body(&serde_json::json!({"body":null})).unwrap(),
        None
    );
}

use crate::intake::{ScanBudget, Settlement, observe_graph};
use crate::{GhCliTransport, GhRunner, IntakeRequest, intake};
use serde_json::{Value, json};
#[derive(Default)]
struct Recording {
    replies: BTreeMap<String, Vec<u8>>,
    calls: Mutex<Vec<String>>,
}
impl Recording {
    fn set(&mut self, path: &str, data: Value) {
        self.replies
            .insert(path.into(), serde_json::to_vec(&data).unwrap());
    }
    fn repo(&mut self, name: &str, id: i64) {
        self.set(
            &format!("repos/{name}"),
            json!({"id":id,"full_name":name,"visibility":"public","default_branch":"main"}),
        );
    }
}
impl GhRunner for Recording {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> PtResult<Vec<u8>> {
        assert_eq!(
            &args[..5],
            ["api", "--hostname", "github.com", "--method", "GET"]
        );
        assert!(stdin.is_none());
        assert_eq!(
            &args[6..10],
            [
                "-H",
                "Accept: application/vnd.github+json",
                "-H",
                "X-GitHub-Api-Version: 2022-11-28"
            ]
        );
        let path = args[5];
        assert!(path.starts_with("repos/"));
        if path.contains("per_page=100") {
            assert_eq!(&args[10..], ["--paginate", "--slurp"]);
        } else {
            assert_eq!(args.len(), 10);
        }
        self.calls.lock().unwrap().push(path.into());
        self.replies
            .get(path)
            .cloned()
            .ok_or_else(|| PtError::external("fixture endpoint unavailable"))
    }
}
fn rest_issue(repo: &str, n: i64, id: i64) -> Value {
    json!({"id":id,"number":n,"node_id":format!("I{id}"),"title":"Document setup","html_url":format!("https://github.com/{repo}/issues/{n}"),"repository_url":format!("https://api.github.com/repos/{repo}"),"state":"open","state_reason":null,"body":null,"updated_at":"2026-01-01T00:00:00Z","created_at":"2026-01-01T00:00:00Z","parent_issue_url":null,"labels":[],"assignees":[]})
}
#[test]
fn rest_slurp_decodes_array_and_object_pages_and_rejects_bad_page_two() {
    let mut runner = Recording::default();
    runner.repo("org/repo", 7);
    let path = "repos/org/repo/issues?state=all&per_page=100";
    let a = rest_issue("org/repo", 1, 100);
    let b = rest_issue("org/repo", 2, 101);
    runner.set(path, json!([[a], [b]]));
    let mut gh = GhCliTransport::new(runner);
    assert_eq!(gh.list_issues("org/repo", "all").unwrap().len(), 2);
    for invalid in [
        json!([]),
        json!([[a], {}]),
        json!([[a], [a]]),
        json!([[a],[{"number":2}]]),
    ] {
        gh.runner.set(path, invalid);
        assert!(gh.list_issues("org/repo", "all").is_err());
    }
    gh.runner.set(path, json!([[]]));
    assert!(gh.list_issues("org/repo", "all").unwrap().is_empty());
    gh.runner
        .set(path, json!([{"total_count":2},{"total_count":2}]));
    assert_eq!(
        gh.pages::<BTreeMap<String, i64>>("repos/org/repo/issues?state=all")
            .unwrap()
            .len(),
        2
    );
}
#[test]
fn rest_rejects_pr_invalid_utf8_missing_id_and_numeric_overflow() {
    let mut runner = Recording::default();
    runner.repo("org/repo", 7);
    let mut gh = GhCliTransport::new(runner);
    let path = "repos/org/repo/issues/1";
    for (field, val) in [
        ("pull_request", json!({})),
        ("id", json!(null)),
        ("id", json!(u64::MAX)),
        ("number", json!(2)),
        ("body", json!(false)),
        (
            "repository_url",
            json!("https://other.invalid/repos/org/repo"),
        ),
    ] {
        let mut v = rest_issue("org/repo", 1, 100);
        v[field] = val;
        gh.runner.set(path, v);
        assert!(gh.fetch_issue("org/repo", 1).is_err());
    }
    gh.runner.replies.insert(path.into(), vec![0xff]);
    assert!(gh.fetch_issue("org/repo", 1).is_err());
}
#[test]
fn rest_keeps_more_than_twenty_labels_assignees_and_timeline_sources() {
    let mut runner = Recording::default();
    runner.repo("org/repo", 7);
    let mut root = rest_issue("org/repo", 1, 100);
    let mut events = vec![];
    for n in 1..=24 {
        root["labels"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":format!("label{n}")}));
        root["assignees"]
            .as_array_mut()
            .unwrap()
            .push(json!({"login":format!("login{n}")}));
        let mut pr = rest_issue("org/repo", n, 200 + n);
        pr["pull_request"] = json!({});
        events.push(json!({"event":"cross-referenced","source":{"issue":pr}}));
        runner.set(&format!("repos/org/repo/pulls/{n}"),json!({"id":400+n,"number":n,"base":{"ref":"main","sha":"a".repeat(40),"repo":{"id":7,"full_name":"org/repo"}},"head":{"sha":"b".repeat(40)},"html_url":format!("https://github.com/org/repo/pull/{n}"),"state":"open","merged_at":null,"draft":false,"user":{"login":"worker"}}));
    }
    events.push(json!({"event":"connected"}));
    runner.set("repos/org/repo/issues/1", root);
    runner.set(
        "repos/org/repo/issues/1/timeline?per_page=100",
        json!([events]),
    );
    let gh = GhCliTransport::new(runner);
    let s = gh.fetch_issue("org/repo", 1).unwrap();
    assert_eq!(s.labels.data().unwrap().len(), 24);
    assert_eq!(s.assignees.data().unwrap().len(), 24);
    assert_eq!(s.linked_prs.data().unwrap().len(), 24);
    assert!(s.linked_prs.gap().is_some());
    assert!(s.blocked_by.gap().is_some());
}
#[test]
fn cross_repo_blocker_uses_issue_id_not_number_or_node() {
    let mut runner = Recording::default();
    runner.repo("org/character-studio", 1);
    runner.repo("org/workbench", 2);
    runner.set(
        "repos/org/character-studio/issues/2",
        rest_issue("org/character-studio", 2, 5),
    );
    runner.set(
        "repos/org/character-studio/issues/2/dependencies/blocked_by?per_page=100",
        json!([[rest_issue("org/workbench", 348, 6991062935)]]),
    );
    let gh = GhCliTransport::new(runner);
    let snap = gh.fetch_issue("org/character-studio", 2).unwrap();
    let key = &snap.blocked_by.data().unwrap()[0].issue;
    assert_eq!(key.id, 6991062935);
    assert_eq!(key.number, 348);
    assert_eq!(key.repository.id, 2);
    assert!(snap.sub_issues.gap().is_some());
}
#[test]
fn inaccessible_renamed_and_reassigned_repositories_fail_closed() {
    let mut gh = GhCliTransport::new(Recording::default());
    for bad in [
        "org",
        "a/..",
        "org/repo?x",
        "-a/r",
        "org/repo/other",
        "https://github.com/org/repo",
        "org/a#1",
    ] {
        assert!(gh.repository(bad).is_err());
    }
    assert!(gh.runner.calls.lock().unwrap().is_empty());
    assert!(gh.repository("org/repo").is_err());
    gh.runner.repo("org/repo", 7);
    gh.repository("org/repo").unwrap();
    gh.runner.repo("org/repo", 8);
    assert!(gh.repository("org/repo").is_err());
    gh.runner.repo("org/other", 7);
    assert!(gh.repository("org/other").is_err());
}
#[test]
fn unbound_cross_repo_cycle_is_detected() {
    let gh = MockGitHub::default();
    let mut root = snapshot("org/a", 1, 1);
    let mut other = snapshot("org/b", 2, 1);
    root.blocked_by = Coverage::Complete(vec![edge("org/b", 2, 1)]);
    other.blocked_by = Coverage::Complete(vec![edge("org/a", 1, 1)]);
    root.sub_issues = Coverage::Complete(vec![edge("org/b", 2, 1)]);
    other.parent = Coverage::Complete(Some(edge("org/a", 1, 1)));
    gh.state.lock().unwrap().issues = BTreeMap::from([((1, 1), root.clone()), ((2, 1), other)]);
    let graph = observe_graph(&gh, &[root.key], ScanBudget::default()).unwrap();
    assert_eq!(graph.dependency_cycles.len(), 1);
    assert!(graph.hierarchy_cycles.is_empty());
    assert!(
        graph
            .nodes
            .values()
            .all(|n| n.settlement == Settlement::Cycle)
    );
}
#[test]
fn unknown_and_closed_children_are_neither_ready_nor_verified() {
    let gh = MockGitHub::default();
    let mut root = snapshot("org/a", 1, 1);
    let mut child = snapshot("org/b", 2, 1);
    child.state = IssueState::Closed;
    child.state_reason = Some("not_planned".into());
    root.sub_issues = Coverage::Complete(vec![edge("org/b", 2, 1), edge("org/b", 2, 2)]);
    gh.state.lock().unwrap().issues =
        BTreeMap::from([((1, 1), root.clone()), ((2, 1), child.clone())]);
    let graph = observe_graph(&gh, std::slice::from_ref(&root.key), ScanBudget::default()).unwrap();
    assert_eq!(graph.frontier.len(), 1);
    assert_eq!(
        graph.nodes[&child.key.id].settlement,
        Settlement::ClosedUnverified
    );
    assert!(
        crate::intake::projection(&root, &graph, 1)
            .unwrap()
            .0
            .blocking_count
            > 0
    );
    assert_eq!(
        observe_graph(&gh, &[root.key], ScanBudget { nodes: 1 })
            .unwrap()
            .frontier
            .len(),
        2
    );
}
#[test]
fn intake_scan_is_observe_only_attach_and_create_are_identity_idempotent() {
    let gh = MockGitHub::default();
    let actor = sess("worker");
    let dir = std::env::temp_dir().join(papertiger_core::new_uuid_v7());
    let db = dir.join("planner.sqlite");
    let mut root = snapshot("org/a", 1, 1);
    root.body = Some("Foreign prose".into());
    let second = snapshot("org/b", 2, 1);
    gh.state.lock().unwrap().issues = BTreeMap::from([((1, 1), root), ((2, 1), second)]);
    let scan = IntakeRequest {
        scan: true,
        repo: Some("org/a".into()),
        ..Default::default()
    };
    assert_eq!(intake(&gh, &actor, &db, &scan).unwrap().issues.len(), 1);
    assert!(!db.exists());
    let (mut store, _) = Store::init(&db).unwrap();
    store
        .plan_add(
            &actor,
            &NewPlan {
                slug: "work".into(),
                title: "Work".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    let mut req = IntakeRequest {
        create: true,
        plan: Some("work".into()),
        kind: Some(TaskKind::Feature),
        issue: Some("org/a#1".into()),
        ..Default::default()
    };
    let head = store.head_commitment().unwrap();
    req.confirm = intake(&gh, &actor, &db, &req).unwrap().snapshot_digest;
    assert_eq!(head, store.head_commitment().unwrap());
    gh.state
        .lock()
        .unwrap()
        .issues
        .get_mut(&(1, 1))
        .unwrap()
        .title = "Updated".into();
    assert!(intake(&gh, &actor, &db, &req).is_err());
    assert_eq!(head, store.head_commitment().unwrap());
    req.confirm = None;
    req.confirm = intake(&gh, &actor, &db, &req).unwrap().snapshot_digest;
    let receipt = intake(&gh, &actor, &db, &req).unwrap().admission.unwrap();
    assert!(!receipt.existing);
    assert!(
        intake(&gh, &actor, &db, &req)
            .unwrap()
            .admission
            .unwrap()
            .existing
    );
    let mut attach = IntakeRequest {
        issue: Some("org/b#1".into()),
        attach: Some(receipt.seq),
        ..Default::default()
    };
    attach.confirm = intake(&gh, &actor, &db, &attach).unwrap().snapshot_digest;
    intake(&gh, &actor, &db, &attach).unwrap();
    assert_eq!(store.show(receipt.seq, 1).unwrap().work_urls.len(), 2);
    assert_eq!(store.load_task(1).unwrap().title, "Updated");
    assert_eq!(store.inbox(None, 5).unwrap().ready_count, 0);
    attach.confirm = None;
    attach.confirm = intake(&gh, &actor, &db, &attach).unwrap().snapshot_digest;
    assert!(
        intake(&gh, &actor, &db, &attach)
            .unwrap()
            .admission
            .unwrap()
            .existing
    );
    assert!(store.audit(true).unwrap().ok);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

use crate::{
    SwoopRequest,
    pulls::{PullReads, Requirement, Verdict, evaluate},
    swoop,
};
fn swoop_request() -> SwoopRequest {
    SwoopRequest {
        repo: "org/repo".into(),
        since: Some("2026-01-01T00:00:00Z".into()),
        ..Default::default()
    }
}
fn pull_json(n: i64) -> Value {
    json!({"id":n+500,"number":n,"html_url":format!("https://github.com/org/repo/pull/{n}"),"title":"Document setup","body":"Refs #348","user":{"login":format!("worker{n}")},"draft":true,"state":"open","merged":false,"merged_at":null,"updated_at":"2026-02-01T00:00:00Z","changed_files":1,
        "base":{"repo":{"id":7,"full_name":"org/repo"},"ref":"release/v1","sha":"a".repeat(40)},
        "head":{"repo":{"id":7,"full_name":"org/repo"},"ref":format!("feature/{n}"),"sha":format!("{n:040x}")}})
}
fn run_json(oid: &str) -> Value {
    json!({"id":100,"name":"test","app":{"id":42},"head_sha":oid,"status":"completed","conclusion":"success","run_attempt":1,"started_at":"2026-02-01T00:00:00Z","details_url":"https://github.com/org/repo/actions/runs/10"})
}
fn pull_runner(pulls: &[Value]) -> Recording {
    let mut r = Recording::default();
    r.repo("org/repo", 7);
    let mut issue = rest_issue("org/repo", 348, 6991062935);
    issue["body"] = json!("## Outcome\n\nDocument setup\n");
    r.set(
        "repos/org/repo/issues?state=open&per_page=100",
        json!([[issue]]),
    );
    r.set("repos/org/repo/issues/348", issue);
    for suffix in ["sub_issues", "dependencies/blocked_by", "timeline"] {
        r.set(
            &format!("repos/org/repo/issues/348/{suffix}?per_page=100"),
            json!([[]]),
        );
    }
    let (open, closed): (Vec<_>, Vec<_>) = pulls.iter().partition(|p| p["state"] == "open");
    r.set(
        "repos/org/repo/pulls?state=open&per_page=100",
        json!([open]),
    );
    r.set(
        "repos/org/repo/pulls?state=closed&sort=updated&direction=desc&per_page=50",
        json!(closed),
    );
    for p in pulls {
        let n = &p["number"];
        let oid = p["head"]["sha"].as_str().unwrap();
        r.set(&format!("repos/org/repo/pulls/{n}"), p.clone());
        r.set(
            &format!("repos/org/repo/pulls/{n}/files?per_page=100"),
            json!([[{"filename":format!("file{n}.rs"),"status":"added"}]]),
        );
        r.set(&format!("repos/org/repo/pulls/{n}/reviews?per_page=100"),json!([[{"id":50,"user":{"login":"reviewer"},"state":"APPROVED","commit_id":"b".repeat(40)}]]));
        r.set(
            &format!("repos/org/repo/commits/{oid}/status?per_page=100"),
            json!([{"sha":oid,"total_count":0,"statuses":[]}]),
        );
        r.set(
            &format!("repos/org/repo/commits/{oid}/check-runs?filter=all&per_page=100"),
            json!([{"total_count":1,"check_runs":[run_json(oid)]}]),
        );
    }
    r.set(
        "repos/org/repo/branches/release%2Fv1/protection/required_status_checks",
        json!({"contexts":["test"],"checks":[{"context":"test","app_id":42}]}),
    );
    r.set(
        "repos/org/repo/rules/branches/release%2Fv1?per_page=100",
        json!([[]]),
    );
    r
}
#[test]
fn swoop_landed_357_open_348_prioritizes_missing_receipt() {
    let mut landed = pull_json(357);
    landed["merged"] = json!(true);
    landed["state"] = json!("closed");
    landed["draft"] = json!(false);
    landed["merged_at"] = json!("2025-12-01T00:00:00Z");
    landed["merge_commit_sha"] = json!("c".repeat(40));
    let gh = GhCliTransport::new(pull_runner(&[pull_json(12), landed]));
    let report = swoop(&gh, &swoop_request()).unwrap();
    let m = &report.members[0];
    assert_eq!(m.detail.pull.number, 357);
    assert_eq!(m.state, "landed_awaiting_receipt");
    assert_eq!(m.receipt, "unknown");
    assert!(m.next_action.contains("receipt"));
    assert_eq!(m.detail.merge_oid, Some("c".repeat(40)));
    assert_eq!(report.requests, gh.runner.calls.lock().unwrap().len());
}
#[test]
fn swoop_two_green_substitutable_drafts_never_selects() {
    let gh = GhCliTransport::new(pull_runner(&[pull_json(1), pull_json(2)]));
    let report = swoop(&gh, &swoop_request()).unwrap();
    assert!(report.members.iter().all(|m| m.state == "draft"
        && m.checks.verdict == Verdict::Passed
        && m.reviews.is_empty()
        && m.next_action.contains("compare")));
    assert!(
        report
            .clusters
            .iter()
            .any(|c| c.candidate_supersession && c.members == [1, 2])
    );
}
#[test]
fn swoop_rename_previous_name_and_shared_manifest_cluster() {
    let mut r = pull_runner(&[pull_json(1), pull_json(2)]);
    r.set(
        "repos/org/repo/pulls/1/files?per_page=100",
        json!([[{"filename":"new.toml","previous_filename":"Cargo.toml","status":"renamed"}]]),
    );
    r.set(
        "repos/org/repo/pulls/2/files?per_page=100",
        json!([[{"filename":"Cargo.toml","status":"modified"}]]),
    );
    let report = swoop(&GhCliTransport::new(r), &swoop_request()).unwrap();
    assert!(report.clusters[0].paths.contains("Cargo.toml"));
    assert!(report.clusters[0].why.contains("shared interface"));
}
#[test]
fn swoop_disjoint_same_outcome_and_stacked_heads_are_not_independent() {
    let mut p = pull_json(2);
    p["body"] = json!("");
    p["base"]["ref"] = json!("feature/1");
    let report = swoop(
        &GhCliTransport::new(pull_runner(&[pull_json(1), p])),
        &swoop_request(),
    )
    .unwrap();
    assert!(report.clusters[0].why.contains("stack: feature/1"));
    assert!(report.clusters[0].candidate_supersession);
}
#[test]
fn swoop_moved_head_base_truncated_files_and_forbidden_page_are_unknown() {
    let mut r = pull_runner(&[pull_json(1), pull_json(2), pull_json(3)]);
    let mut moved = pull_json(1);
    moved["base"]["sha"] = json!("b".repeat(40));
    r.set("repos/org/repo/pulls/1", moved);
    r.set("repos/org/repo/pulls/2/files?per_page=100", json!([[]]));
    r.replies
        .remove("repos/org/repo/pulls/3/files?per_page=100");
    let report = swoop(&GhCliTransport::new(r), &swoop_request()).unwrap();
    assert!(report.members.iter().all(|m| m.overlap_unknown));
    assert!(report.snapshots.iter().all(|s| !s.complete));
}
#[test]
fn swoop_wrong_sha_app_missing_context_and_pending_rerun_never_green() {
    let mut gh = GhCliTransport::new(pull_runner(&[pull_json(1)]));
    let oid = format!("{:040x}", 1);
    let repo = "org/repo";
    let check = |gh: &GhCliTransport<Recording>, extra: &[Requirement]| {
        evaluate(
            &oid,
            gh.checks(repo, &oid),
            gh.requirements(repo, "release/v1"),
            extra,
        )
        .verdict
    };
    assert_eq!(check(&gh, &[]), Verdict::Passed);
    assert_eq!(
        check(&gh, &[Requirement::parse("other@42").unwrap()]),
        Verdict::Unknown
    );
    let path = format!("repos/org/repo/commits/{oid}/check-runs?filter=all&per_page=100");
    for (field, val) in [
        ("head_sha", json!("e".repeat(40))),
        ("app", json!({"id":41})),
        ("conclusion", json!("skipped")),
    ] {
        let mut run = run_json(&oid);
        run[field] = val;
        gh.runner
            .set(&path, json!([{"total_count":1,"check_runs":[run]}]));
        assert_eq!(check(&gh, &[]), Verdict::Unknown);
    }
    let mut rerun = run_json(&oid);
    rerun["id"] = json!(101);
    rerun["run_attempt"] = json!(2);
    rerun["status"] = json!("queued");
    rerun["conclusion"] = Value::Null;
    gh.runner.set(&path,json!([{"total_count":2,"check_runs":[run_json(&oid)]},{"total_count":2,"check_runs":[rerun]}]));
    assert_eq!(check(&gh, &[]), Verdict::Pending);
    gh.runner.set(
        &path,
        json!([{"total_count":2,"check_runs":[run_json(&oid)]}]),
    );
    assert_eq!(check(&gh, &[]), Verdict::Unknown);
}
#[test]
fn swoop_cache_reuses_only_exact_complete_pairs_and_refreshes_checks() {
    let mut gh = GhCliTransport::new(pull_runner(&[pull_json(1)]));
    let mut req = swoop_request();
    let report = swoop(&gh, &req).unwrap();
    req.snapshot = Some(serde_json::to_value(report).unwrap());
    gh.runner.calls.lock().unwrap().clear();
    let cached = swoop(&gh, &req).unwrap();
    assert!(cached.snapshots[0].advisory);
    {
        let calls = gh.runner.calls.lock().unwrap();
        assert!(!calls.iter().any(|s| s.contains("/files")));
        assert!(calls.iter().any(|s| s.contains("/check-runs")));
        assert!(calls.iter().any(|s| s.contains("/reviews")));
    }
    let mut p = pull_json(1);
    p["head"]["sha"] = json!("d".repeat(40));
    gh.runner = pull_runner(&[p]);
    assert!(!swoop(&gh, &req).unwrap().snapshots[0].advisory);
    req.snapshot.as_mut().unwrap()["snapshots"][0]["files"][0]["filename"] = json!("edited");
    assert!(swoop(&gh, &req).is_err());
}
#[test]
fn each_typed_resolution_converges_after_two_refreshes() {
    use crate::sync::resolve_conflict;
    use papertiger_core::{
        AdmissionTarget, FieldValue, IssueAdmission, PublicEdit, Resolution, ResolveRequest,
    };
    let mut st = Store::open_in_memory().unwrap();
    let s = sess("worker");
    let repo = "org/demo";
    let gh = MockGitHub::default();
    let mut snap = snapshot(repo, 1, 1);
    st.plan_add(
        &s,
        &NewPlan {
            slug: "work".into(),
            title: "Work".into(),
            intent: String::new(),
        },
    )
    .unwrap();
    st.task_add(
        &s,
        &NewTask {
            title: "Private".into(),
            intent: String::new(),
            kind: TaskKind::Feature,
            plan: Some("work".into()),
            parent_seq: None,
            needs_seqs: vec![],
            tags: vec![],
            priority: Priority::Next,
            request_id: None,
        },
    )
    .unwrap();
    st.edit_public(
        &s,
        1,
        &PublicEdit {
            title: Some(snap.title.clone()),
            outcome: Some("Explain setup".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let publish = |snap: &RemoteIssueSnapshot| {
        gh.state.lock().unwrap().issues.insert((1, 1), snap.clone());
    };
    publish(&snap);
    let graph = observe_graph(&gh, std::slice::from_ref(&snap.key), ScanBudget::default()).unwrap();
    let (observation, holds) = crate::intake::projection(&snap, &graph, 0).unwrap();
    let mut input = IssueAdmission {
        target: AdmissionTarget::Attach(1),
        key: snap.key.clone(),
        observation,
        holds,
        adopt_plain: true,
        expected: String::new(),
    };
    input.expected = st.admission_digest(&input).unwrap();
    st.admit_issue(&s, &input).unwrap();
    st.edit_public(
        &s,
        1,
        &PublicEdit {
            title: Some("Local".into()),
            outcome: Some("Local work".into()),
            proof: Some(vec!["local proof".into()]),
            ..Default::default()
        },
    )
    .unwrap();
    snap.title = "Remote".into();
    snap.body =
        Some("## Outcome\n\nRemote work\n\n## Verification\n\n- Proof: remote proof\n".into());
    publish(&snap);
    sync_repository(&mut st, &s, &gh, repo).unwrap();
    assert_eq!(st.list_work_conflicts(false).unwrap().len(), 3);
    for (field, choice) in [
        ("title", Resolution::KeepLocal),
        ("outcome", Resolution::TakeRemote),
        (
            "proof",
            Resolution::Merged(FieldValue::Proof(vec!["merged proof".into()])),
        ),
    ] {
        let c = st
            .list_work_conflicts(false)
            .unwrap()
            .into_iter()
            .find(|c| c.field == field)
            .unwrap();
        let mut req = ResolveRequest {
            id: c.conflict_id,
            token: c.token.unwrap(),
            choice: Resolution::Merged(FieldValue::Kind(TaskKind::Bug)),
        };
        assert!(resolve_conflict(&mut st, &s, &gh, &req).is_err());
        req.choice = choice;
        let result = resolve_conflict(&mut st, &s, &gh, &req).unwrap();
        assert_eq!(result.resolution.is_some(), field == "outcome");
        assert!(resolve_conflict(&mut st, &s, &gh, &req).is_err());
    }
    for _ in 0..2 {
        sync_repository(&mut st, &s, &gh, repo).unwrap();
        assert_eq!(st.list_work_conflicts(false).unwrap().len(), 2);
    }
    let d = st.public_draft(1).unwrap();
    assert_eq!(d.title, "Local");
    assert_eq!(d.contract.outcome, "Remote work");
    assert_eq!(d.contract.proof, ["merged proof"]);
    snap.title = d.title;
    snap.body = Some(d.body);
    publish(&snap);
    for _ in 0..2 {
        sync_repository(&mut st, &s, &gh, repo).unwrap();
        assert!(st.list_work_conflicts(false).unwrap().is_empty());
    }
    assert_eq!(st.load_task(1).unwrap().title, "Private");
    assert!(st.audit(true).unwrap().ok);
}
#[test]
fn brief_verifies_selected_branch_and_refuses_stale_or_private_work() {
    use papertiger_core::{BriefRequest, PublicEdit};
    let mut st = Store::open_in_memory().unwrap();
    let s = sess("worker");
    let repo = "org/demo";
    let gh = MockGitHub::default();
    gh.state
        .lock()
        .unwrap()
        .issues
        .insert((1, 1), snapshot(repo, 1, 1));
    st.plan_add(
        &s,
        &NewPlan {
            slug: "work".into(),
            title: "Work".into(),
            intent: String::new(),
        },
    )
    .unwrap();
    st.task_add(
        &s,
        &NewTask {
            title: "Private details".into(),
            intent: String::new(),
            kind: TaskKind::Feature,
            plan: Some("work".into()),
            parent_seq: None,
            needs_seqs: vec![],
            tags: vec![],
            priority: Priority::Next,
            request_id: None,
        },
    )
    .unwrap();
    let draft = st
        .edit_public(
            &s,
            1,
            &PublicEdit {
                title: Some("Startup guide".into()),
                outcome: Some("Explain setup".into()),
                acceptance: Some(vec!["Guide is readable".into()]),
                scope: Some(vec!["docs/".into()]),
                verification: Some(vec!["git diff --check".into()]),
                proof: Some(vec!["Diff check exit status".into()]),
                ..Default::default()
            },
        )
        .unwrap();
    // Zero-JSON interactive public-brief works with auto-derived defaults (default branch, onno/ topic branch, scope).
    let minimal = BriefRequest {
        seq: 1,
        repo: Some(repo.into()),
        refresh: true,
        branch: None,
        base: None,
        instructions: papertiger_core::WorkerInstructions::default(),
    };
    let auto_brief = crate::verified_brief(&st, &s, &gh, repo, &minimal).unwrap();
    assert!(
        auto_brief
            .markdown
            .contains("git switch -c onno/startup-guide")
    );
    assert!(auto_brief.markdown.contains("- Owned: docs/"));
    assert!(auto_brief.markdown.contains("one draft only"));

    let mut req=BriefRequest{seq:1,repo:Some(repo.into()),refresh:true,branch:Some("release/1".into()),base:Some("a".repeat(40)),instructions:serde_json::from_value(json!({"tools":["git 2.45"],"bootstrap":["git status"],"owned":["docs/"],"exclusions":[],"new_paths":[],"shared":[],"shared_editor":"none","neighbors":[],"scanned_at":"2026-12-17T00:00:00Z","coverage":"complete","branch":"worker/docs","review_utc":"2026-12-17T01:00:00Z","time_stop":"30 minutes","spend_stop":"zero","integration_owner":"maintainer","return_channel":"review thread","policy":"plain","allow_draft":false})).unwrap()};
    let brief = crate::verified_brief(&st, &s, &gh, repo, &req).unwrap();
    assert_eq!(
        brief.digest,
        papertiger_core::sha256_hex(brief.markdown.as_bytes())
    );
    for good in [
        "unfiled",
        "--branch release/1",
        "git diff --check",
        "Return a patch",
        "git switch -c worker/docs",
        &"a".repeat(40),
    ] {
        assert!(brief.markdown.contains(good));
    }
    for bad in [
        "Private details",
        &s.session_key,
        &draft.contract.uid,
        "<!--",
    ] {
        assert!(!brief.markdown.contains(bad));
    }
    req.base = Some("b".repeat(40));
    assert!(crate::verified_brief(&st, &s, &gh, repo, &req).is_err());
    req.base = None;
    req.instructions.branch = Some("release/1".into());
    assert!(crate::verified_brief(&st, &s, &gh, repo, &req).is_err());
    req.instructions.branch = Some("worker/docs".into());
    let mut snap = snapshot(repo, 1, 1);
    snap.title = draft.title;
    snap.body = Some(draft.body);
    gh.state.lock().unwrap().issues.insert((1, 1), snap.clone());
    let graph = observe_graph(&gh, std::slice::from_ref(&snap.key), ScanBudget::default()).unwrap();
    let (observation, holds) = crate::intake::projection(&snap, &graph, 0).unwrap();
    let mut input = papertiger_core::IssueAdmission {
        target: papertiger_core::AdmissionTarget::Attach(1),
        key: snap.key.clone(),
        observation,
        holds,
        adopt_plain: true,
        expected: String::new(),
    };
    input.expected = st.admission_digest(&input).unwrap();
    st.admit_issue(&s, &input).unwrap();
    req.instructions.allow_draft = Some(true);
    let brief = crate::verified_brief(&st, &s, &gh, repo, &req).unwrap();
    assert!(brief.markdown.contains(&snap.key.url) && brief.markdown.contains("one draft only"));
    assert!(
        st.brief_inputs(1, "org/other", req.instructions.effective_policy())
            .is_err()
    );
    gh.state
        .lock()
        .unwrap()
        .issues
        .get_mut(&(1, 1))
        .unwrap()
        .title = "Moved".into();
    assert!(crate::verified_brief(&st, &s, &gh, repo, &req).is_err());
    let body = "## What\nExplain setup\n## Where\n- `docs/`\n## Acceptance\nGiven a guide\nWhen opened\nThen setup is clear\n## Done-check\n```sh\ngit diff --check\n```\nExit 0\n";
    snap.body = Some(body.into());
    gh.state.lock().unwrap().issues.insert((1, 1), snap.clone());
    sync_repository(&mut st, &s, &gh, repo).unwrap();
    // Auto-detected Redtape policy derives zero-btl Task-Digest instructions straight from verified live issue!
    let auto_redtape = crate::verified_brief(&st, &s, &gh, repo, &minimal).unwrap();
    let expected_digest = papertiger_core::done_check_digest(body).unwrap();
    assert!(
        auto_redtape.markdown.contains("Task: #1")
            && auto_redtape
                .markdown
                .contains(&format!("Task-Digest: {expected_digest}"))
            && !auto_redtape.markdown.contains("bt-entry.ts")
            && !auto_redtape.markdown.contains("btl-claim")
            && !auto_redtape.markdown.contains("Pin:")
            && !auto_redtape.markdown.contains("Task: org/demo#1")
            && !auto_redtape.markdown.contains("Use Refs")
            && auto_redtape.markdown.contains("expect exit 0")
            && auto_redtape.markdown.contains("git diff --check")
            && auto_redtape
                .markdown
                .contains("git rev-parse --is-inside-work-tree")
            && auto_redtape.markdown.contains("RESULT\n")
            && auto_redtape.markdown.contains("END RESULT")
    );
    // Explicit --policy plain works cleanly even on redtape_hand/redtape_form issues!
    let mut plain_override = minimal.clone();
    plain_override.instructions.policy = Some(papertiger_core::WorkerPolicy::Plain);
    let plain_on_redtape = crate::verified_brief(&st, &s, &gh, repo, &plain_override).unwrap();
    assert!(
        plain_on_redtape
            .markdown
            .contains("Use Refs, never auto-close.")
    );
    assert!(!plain_on_redtape.markdown.contains("bt-entry.ts"));

    req.instructions.policy = Some(papertiger_core::WorkerPolicy::Redtape);
    req.instructions.native = Some(papertiger_core::NativeInstructions {
        body_sha256: papertiger_core::sha256_hex(body.as_bytes()),
        claim: Some("Claim in review thread".into()),
        pin: Some("Pin before editing".into()),
        task_trailer: "Task: org/demo#1".into(),
        task_digest_trailer: Some(format!("Task-Digest: {expected_digest}")),
        pin_trailer: Some(format!("Pin: {}", "a".repeat(40))),
        check: "git diff --check".into(),
        expected_exit: 0,
        match_text: None,
    });
    let native = crate::verified_brief(&st, &s, &gh, repo, &req).unwrap();
    assert!(
        native.markdown.contains("Task: org/demo#1")
            && native
                .markdown
                .contains(&format!("Task-Digest: {expected_digest}"))
            && native.markdown.contains("Pin: ")
            && native.markdown.contains("expect exit 0")
    );
    req.instructions.native.as_mut().unwrap().expected_exit = 1;
    assert!(crate::verified_brief(&st, &s, &gh, repo, &req).is_err());
    st.task_tag_add(&s, 1, "private").unwrap();
    assert!(
        st.brief_inputs(1, repo, req.instructions.effective_policy())
            .is_err()
    );
}

#[test]
fn swoop_flags_open_pr_with_stale_task_digest_and_parses_result_block() {
    let current_body = "## What\nDocument setup\n\n## Done-check\n\n```sh\ncargo test --workspace\n```\n\nExit 0.\n";
    let current_digest = papertiger_core::done_check_digest(current_body).unwrap();
    let stale_digest = papertiger_core::done_check_command_digest("cargo test --lib");

    let mut fresh_pr = pull_json(10);
    fresh_pr["body"] = json!(format!(
        "Task: #348\nTask-Digest: {current_digest}\n\n```text\nRESULT\nstatus: ok\ntask: #348\ntask-digest: {current_digest}\nchecks: cargo test --workspace => pass\nEND RESULT\n```"
    ));

    let mut stale_pr = pull_json(11);
    stale_pr["body"] = json!(format!(
        "Task: #348\nTask-Digest: {stale_digest}\n\nRESULT\nstatus: ok\ntask: #348\ntask-digest: {stale_digest}\nEND RESULT\n"
    ));

    let mut r = pull_runner(&[fresh_pr, stale_pr]);
    let mut issue = rest_issue("org/repo", 348, 6991062935);
    issue["body"] = json!(current_body);
    r.set(
        "repos/org/repo/issues?state=open&per_page=100",
        json!([[issue]]),
    );
    r.set("repos/org/repo/issues/348", issue);

    let report = swoop(&GhCliTransport::new(r), &swoop_request()).unwrap();
    let m_fresh = report
        .members
        .iter()
        .find(|m| m.detail.pull.number == 10)
        .expect("fresh PR");
    let m_stale = report
        .members
        .iter()
        .find(|m| m.detail.pull.number == 11)
        .expect("stale PR");

    assert!(m_fresh.stale_task_digests.is_empty());
    assert_eq!(m_fresh.task_digests, vec![current_digest.clone()]);
    assert_eq!(
        m_fresh
            .result
            .as_ref()
            .and_then(|res| res.status.as_deref()),
        Some("ok")
    );

    assert_eq!(m_stale.stale_task_digests.len(), 1);
    assert_eq!(m_stale.stale_task_digests[0].issue, "org/repo#348");
    assert_eq!(m_stale.stale_task_digests[0].pr_digest, stale_digest);
    assert_eq!(
        m_stale.stale_task_digests[0].issue_digest.as_deref(),
        Some(current_digest.as_str())
    );
    assert!(m_stale.gaps.iter().any(|g| g.contains("stale Task-Digest")));
    assert_eq!(
        m_stale.next_action,
        "re-verify against updated Done-check (stale Task-Digest)"
    );
}

#[test]
fn swoop_separates_noise_paths_from_hand_written_overlaps() {
    assert!(crate::swoop::is_noise_path("bun.lock"));
    assert!(crate::swoop::is_noise_path("vendor/remilia-sdk/a.ts"));
    assert!(crate::swoop::is_noise_path(".moonveil/ledger/foo.json"));
    assert!(crate::swoop::is_noise_path("packages/api/types.gen.ts"));
    assert!(!crate::swoop::is_noise_path("src/main.rs"));
    assert!(!crate::swoop::is_noise_path("Cargo.toml"));
}
#[test]
fn branch_lookup_encodes_path_and_checks_exact_name() {
    let mut runner = Recording::default();
    runner.set(
        "repos/org/demo/branches/release%2F1",
        json!({"name":"release/1","commit":{"sha":"b".repeat(40)}}),
    );
    let gh = GhCliTransport::new(runner);
    assert_eq!(
        gh.branch_tip("org/demo", "release/1").unwrap(),
        "b".repeat(40)
    );
    assert!(gh.branch_tip("org/demo", "bad~1").is_err());
    assert!(gh.branch_tip("org/demo/extra", "main").is_err());
}
