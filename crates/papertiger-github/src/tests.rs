use std::collections::BTreeMap;
use std::sync::Mutex;

use papertiger_core::{
    AcceptanceCriterion, ErrorCode, Priority, ProvenanceSource, PtError, PtResult, SessionInfo,
    TaskKind, work::ObservedPr,
};
use papertiger_store::Store;
use papertiger_store::mutate::{FinishTask, NewPlan, NewTask, TaskEdit};

use crate::sync::{share_subtree, sync_repository};
use crate::transport::{GitHubTransport, RemoteIssueRef, RemoteIssueSnapshot};

struct MockState {
    next_number: i64,
    issues: BTreeMap<i64, RemoteIssueSnapshot>,
    sub_links: Vec<(i64, i64)>,
    blocked_links: Vec<(i64, i64)>,
    drop_after_create_once: bool,
}

struct MockGitHub {
    state: Mutex<MockState>,
}

impl MockGitHub {
    fn new() -> Self {
        Self {
            state: Mutex::new(MockState {
                next_number: 1,
                issues: BTreeMap::new(),
                sub_links: Vec::new(),
                blocked_links: Vec::new(),
                drop_after_create_once: false,
            }),
        }
    }

    fn number_for_node(st: &MockState, node_id: &str) -> Option<i64> {
        st.issues
            .values()
            .find(|i| i.node_id == node_id)
            .map(|i| i.number)
    }
}

impl GitHubTransport for MockGitHub {
    fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
    ) -> PtResult<RemoteIssueRef> {
        let mut st = self.state.lock().unwrap();
        let num = st.next_number;
        st.next_number += 1;
        let node_id = format!("I_node_{num}");
        let url = format!("https://github.com/{repo}/issues/{num}");
        st.issues.insert(
            num,
            RemoteIssueSnapshot {
                number: num,
                node_id: node_id.clone(),
                url: url.clone(),
                state: "OPEN".into(),
                title: title.to_owned(),
                body: body.to_owned(),
                assignees: vec![],
                labels: labels.to_vec(),
                linked_prs: vec![],
                blocked_by_numbers: vec![],
                sub_issue_numbers: vec![],
            },
        );
        // Simulate a network timeout AFTER GitHub persisted the issue!
        if st.drop_after_create_once {
            st.drop_after_create_once = false;
            return Err(PtError::external("simulated connection reset after POST"));
        }
        Ok(RemoteIssueRef {
            number: num,
            node_id,
            url,
        })
    }

    fn update_issue(
        &self,
        _repo: &str,
        number: i64,
        title: &str,
        body: &str,
    ) -> PtResult<RemoteIssueRef> {
        let mut st = self.state.lock().unwrap();
        let issue = st
            .issues
            .get_mut(&number)
            .ok_or_else(|| PtError::not_found(format!("issue #{number} missing")))?;
        issue.title = title.to_owned();
        issue.body = body.to_owned();
        Ok(RemoteIssueRef {
            number: issue.number,
            node_id: issue.node_id.clone(),
            url: issue.url.clone(),
        })
    }

    fn fetch_issue(&self, _repo: &str, number: i64) -> PtResult<RemoteIssueSnapshot> {
        let st = self.state.lock().unwrap();
        st.issues
            .get(&number)
            .cloned()
            .ok_or_else(|| PtError::not_found(format!("issue #{number} missing")))
    }

    fn list_sub_issues(
        &self,
        _repo: &str,
        parent_number: i64,
    ) -> PtResult<Vec<RemoteIssueSnapshot>> {
        let st = self.state.lock().unwrap();
        let parent = st.issues.get(&parent_number);
        let nums: Vec<i64> = parent
            .map(|p| p.sub_issue_numbers.clone())
            .unwrap_or_default();
        Ok(nums
            .iter()
            .filter_map(|n| st.issues.get(n).cloned())
            .collect())
    }

    fn link_sub_issue(
        &self,
        _repo: &str,
        parent_node_id: &str,
        child_node_id: &str,
    ) -> PtResult<()> {
        let mut st = self.state.lock().unwrap();
        if let (Some(p), Some(c)) = (
            Self::number_for_node(&st, parent_node_id),
            Self::number_for_node(&st, child_node_id),
        ) {
            st.sub_links.push((p, c));
            if let Some(parent) = st.issues.get_mut(&p)
                && !parent.sub_issue_numbers.contains(&c)
            {
                parent.sub_issue_numbers.push(c);
            }
        }
        Ok(())
    }

    fn add_blocked_by(
        &self,
        _repo: &str,
        issue_node_id: &str,
        blocker_node_id: &str,
    ) -> PtResult<()> {
        let mut st = self.state.lock().unwrap();
        if let (Some(i), Some(b)) = (
            Self::number_for_node(&st, issue_node_id),
            Self::number_for_node(&st, blocker_node_id),
        ) {
            st.blocked_links.push((i, b));
            if let Some(issue) = st.issues.get_mut(&i)
                && !issue.blocked_by_numbers.contains(&b)
            {
                issue.blocked_by_numbers.push(b);
            }
        }
        Ok(())
    }

    fn search_issue_by_title(&self, _repo: &str, title: &str) -> PtResult<Option<RemoteIssueRef>> {
        let st = self.state.lock().unwrap();
        Ok(st
            .issues
            .values()
            .find(|i| i.title == title)
            .map(|i| RemoteIssueRef {
                number: i.number,
                node_id: i.node_id.clone(),
                url: i.url.clone(),
            }))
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

    // 2. Share subtree: selects 10 public tasks, skips 2 private ones
    let share = share_subtree(&mut store, &onno, root, repo, false).unwrap();
    assert_eq!(share.shared.len(), 10);
    assert_eq!(share.skipped_private.len(), 2);

    // 3. Inject mid-flight network drop on first create_issue, verify resumable idempotency!
    let gh = MockGitHub::new();
    gh.state.lock().unwrap().drop_after_create_once = true;
    let dropped = sync_repository(&mut store, &onno, &gh, repo);
    assert!(dropped.is_err());

    // Resume sync: must reconcile issue #1 without creating a duplicate!
    let synced = sync_repository(&mut store, &onno, &gh, repo).unwrap();
    assert_eq!(gh.state.lock().unwrap().issues.len(), 10);
    assert_eq!(synced.created_issues, 10);
    assert!(synced.linked_relations >= 10); // 9 sub-issue links + 1 blocked_by link

    // Verify ZERO Papertiger markup, handles, or private notes leaked to any GitHub issue!
    {
        let st = gh.state.lock().unwrap();
        for issue in st.issues.values() {
            assert!(!issue.body.contains("papertiger"));
            assert!(!issue.body.contains("PRIVATE THOUGHT"));
            assert!(!issue.body.contains("F-2"));
            assert!(!issue.body.contains("C:\\Users"));
        }
    }

    // 4. Colleague Maya (zero Papertiger installed) + Politburo worker act directly on GitHub:
    //    - Politburo worker opens PR #105 targeting issue #2 (public_children[0])
    //    - Maya edits issue #2's acceptance criteria while Onno edits issue #2's title offline (disjoint!)
    //    - Maya AND Onno both edit issue #3's outcome (true conflict!)
    //    - Maya rewrites issue #4 into unstructured free-form prose
    //    - Maya adds a brand-new sub-issue #99 under root issue #1
    {
        let mut st = gh.state.lock().unwrap();
        // Politburo PR + Maya acceptance edit on issue #2
        let i2 = st.issues.get_mut(&2).unwrap();
        i2.linked_prs.push(ObservedPr {
            number: 105,
            url: format!("https://github.com/{repo}/pull/105"),
            state: "OPEN".into(),
            is_draft: false,
            head_oid: Some("b".repeat(40)),
            checks_state: Some("SUCCESS".into()),
            author: Some("politburo-bot".into()),
        });
        i2.body
            .push_str("\n## Acceptance\n\n- [ ] Handle EOF cleanly\n");

        // Maya concurrent outcome edit on issue #3
        let i3 = st.issues.get_mut(&3).unwrap();
        i3.body = "## Outcome\n\nMaya rewrote outcome 2 for streaming backpressure\n".into();

        // Maya unstructured free-form prose on issue #4
        let i4 = st.issues.get_mut(&4).unwrap();
        i4.body = "Hey team, let's just handle retries with exponential backoff here.".into();

        // Maya creates brand-new sub-issue #99 under root #1
        st.issues.insert(
            99,
            RemoteIssueSnapshot {
                number: 99,
                node_id: "I_node_99".into(),
                url: format!("https://github.com/{repo}/issues/99"),
                state: "OPEN".into(),
                title: "Add fuzz corpus for malformed frames".into(),
                body: "## Outcome\n\nSeed cargo-fuzz with truncated chunks\n".into(),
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

    // 5. Reconnect and sync!
    let report = sync_repository(&mut store, &onno, &gh, repo).unwrap();
    assert_eq!(report.imported_subtasks, 1, "Maya's sub-issue #99 imported");
    assert!(
        report.conflicts_detected >= 2,
        "outcome conflict + dep cycle conflict"
    );

    // Verify disjoint merge on issue #2 converged cleanly with BOTH Onno's title AND Maya's acceptance!
    let i2_after = gh.state.lock().unwrap().issues.get(&2).unwrap().clone();
    assert_eq!(i2_after.title, "Public milestone 1 (zero-copy)");
    assert!(i2_after.body.contains("Handle EOF cleanly"));
    let rec2 = store
        .get_work_item_for_task(public_children[0])
        .unwrap()
        .unwrap();
    assert_eq!(
        rec2.contract.acceptance,
        vec![AcceptanceCriterion {
            text: "Handle EOF cleanly".into(),
            checked: false
        }]
    );

    // Verify Politburo PR #105 appears in local `inbox().ready_to_review`!
    let inbox = store.inbox(None, 5).unwrap();
    assert!(
        inbox
            .ready_to_review
            .iter()
            .any(|i| i.title.contains("Public milestone 1")),
        "Politburo PR should route task to ready_to_review"
    );
    assert!(!inbox.conflicts.is_empty(), "conflicts surfaced in inbox");

    // Verify unresolved proof-invalidating conflict on issue #3 BLOCKS `task_finish`!
    store
        .task_start(&onno, public_children[1], None, false)
        .unwrap();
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
    assert!(i4_after.body.contains("exponential backoff"));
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
                title: "Fix F-441 regression".into(),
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

    let err = share_subtree(&mut store, &onno, seq, "org/repo", false).unwrap_err();
    assert_eq!(err.code, ErrorCode::LeakRefused);
}
