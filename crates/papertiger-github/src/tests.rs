use std::collections::BTreeMap;
use std::sync::Mutex;

use papertiger_core::{
    ErrorCode, Priority, ProvenanceSource, PtError, PtResult, SessionInfo, TaskKind,
    render_github_markdown, work::ObservedPr,
};
use papertiger_store::Store;
use papertiger_store::mutate::{FinishTask, NewPlan, NewTask, TaskEdit};

use crate::sync::sync_repository;
use crate::transport::{GitHubTransport, RemoteIssueSnapshot};

#[derive(Default)]
struct MockState {
    issues: BTreeMap<i64, RemoteIssueSnapshot>,
}
#[derive(Default)]
struct MockGitHub {
    state: Mutex<MockState>,
}
impl GitHubTransport for MockGitHub {
    fn fetch_issue(&self, _repo: &str, number: i64) -> PtResult<RemoteIssueSnapshot> {
        let st = self.state.lock().unwrap();
        st.issues
            .get(&number)
            .cloned()
            .ok_or_else(|| PtError::not_found(format!("issue #{number} missing")))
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
    let mut store = Store::open_in_memory().unwrap();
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
    let entries = store.collect_shareable_subtree(root).unwrap();
    assert_eq!(entries.iter().filter(|(_, included)| !included).count(), 2);
    let gh = MockGitHub::default();
    for (idx, (seq, _)) in entries
        .into_iter()
        .filter(|(_, included)| *included)
        .enumerate()
    {
        let contract = store.build_contract_from_task(seq).unwrap();
        let record = store.bind_task_to_work_item(&onno, seq, &contract).unwrap();
        let number = idx as i64 + 1;
        let node_id = format!("node_{number}");
        let url = format!("https://github.com/{repo}/issues/{number}");
        store
            .insert_confirmed_binding(
                &record.work_uid,
                &papertiger_store::work_store::ConfirmedIssue {
                    repository: repo,
                    repository_id: 1,
                    issue_id: 7000000000 + number,
                    number,
                    node_id: &node_id,
                    url: &url,
                },
            )
            .unwrap();
        gh.state.lock().unwrap().issues.insert(
            number,
            RemoteIssueSnapshot {
                number,
                node_id,
                url,
                state: "OPEN".into(),
                body: Some(render_github_markdown(&contract).unwrap()),
                updated_at: "2026-01-01T00:00:00Z".into(),
                title: contract.title,
                assignees: vec![],
                labels: vec![],
                linked_prs: vec![],
                blocked_by_numbers: if number == 3 { vec![2] } else { vec![] },
                sub_issue_numbers: if number == 1 {
                    (2..=10).collect()
                } else {
                    vec![]
                },
            },
        );
    }
    for _ in 0..2 {
        let report = sync_repository(&mut store, &onno, &gh, repo).unwrap();
        assert_eq!(report.observations_updated, 10);
        assert_eq!(store.list_work_conflicts(false).unwrap().len(), 10);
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
        let i2 = st.issues.get_mut(&2).unwrap();
        i2.linked_prs.push(ObservedPr {
            detail_confirmed: true,
            merged_at: None,
            number: 105,
            url: format!("https://github.com/{repo}/pull/105"),
            state: "OPEN".into(),
            is_draft: false,
            head_oid: Some("b".repeat(40)),
            checks_state: Some("SUCCESS".into()),
            author: Some("ci-worker-bot".into()),
        });
        i2.body
            .as_mut()
            .unwrap()
            .push_str("\n## Acceptance\n\n- [ ] Handle EOF cleanly\n");

        // Maya concurrent outcome edit on issue #3
        let i3 = st.issues.get_mut(&3).unwrap();
        i3.body = Some("## Outcome\n\nMaya rewrote outcome 2 for streaming backpressure\n".into());

        // Maya unstructured free-form prose on issue #4
        let i4 = st.issues.get_mut(&4).unwrap();
        i4.body = Some("Hey team, let's just handle retries with exponential backoff here.".into());

        // Maya creates brand-new sub-issue #99 under root #1
        st.issues.insert(
            99,
            RemoteIssueSnapshot {
                number: 99,
                node_id: "I_node_99".into(),
                url: format!("https://github.com/{repo}/issues/99"),
                state: "OPEN".into(),
                title: "Add fuzz corpus for malformed frames".into(),
                body: Some("## Outcome\n\nSeed cargo-fuzz with truncated chunks\n".into()),
                updated_at: "2026-01-01T00:00:00Z".into(),
                assignees: vec!["maya".into()],
                labels: vec![],
                linked_prs: vec![],
                blocked_by_numbers: vec![],
                sub_issue_numbers: vec![],
            },
        );
        st.issues.get_mut(&1).unwrap().sub_issue_numbers.push(99);

        // Maya accidentally adds a blocked_by cycle: #5 blocked_by #6 and #6 blocked_by #5
        st.issues.get_mut(&5).unwrap().blocked_by_numbers.push(6);
        st.issues.get_mut(&6).unwrap().blocked_by_numbers.push(5);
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
    assert_eq!(rec2.contract.title, "Public milestone 1");
    assert!(rec2.contract.acceptance.is_empty());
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
    let i4_after = gh.state.lock().unwrap().issues.get(&4).unwrap().clone();
    assert!(
        i4_after
            .body
            .as_ref()
            .unwrap()
            .contains("exponential backoff")
    );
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

    let err = store.build_contract_from_task(seq).unwrap_err();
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
    let contract = store.build_contract_from_task(1).unwrap();
    store.bind_task_to_work_item(&actor, 1, &contract).unwrap();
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
        let snap = RemoteIssueSnapshot {
            number: 1,
            node_id: "node".into(),
            url: url.clone(),
            state: "OPEN".into(),
            title: "Foreign title  ".into(),
            body: body.map(str::to_owned),
            updated_at: "2026-01-02T00:00:00Z".into(),
            assignees: vec![],
            labels: vec![],
            linked_prs: vec![],
            sub_issue_numbers: vec![],
            blocked_by_numbers: vec![],
        };
        gh.state.lock().unwrap().issues.insert(1, snap.clone());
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
