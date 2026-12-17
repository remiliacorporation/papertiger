//! Stateful REST harness. Every call goes through the actual argument builder and
//! decoder. Unrecognized endpoints, extra options, payload fields or retries fail tests.
use super::*;
#[derive(Clone, Copy, Debug)]
pub(super) enum Fault {
    LostResponse,
    BeforeWrite,
    Malformed,
    Readback,
    Edited,
}
#[derive(Default)]
pub(super) struct Writer {
    repo: String,
    posts: Vec<(String, Value)>,
    failures: BTreeMap<usize, Fault>,
    fail_read: bool,
    visibility: Option<String>,
}
impl MockGitHub {
    pub(super) fn writer(repo: &str) -> Self {
        let gh = Self::default();
        gh.state.lock().unwrap().delivery.repo = repo.into();
        gh
    }
    pub(super) fn fault(&self, n: usize, f: Fault) {
        self.state.lock().unwrap().delivery.failures.insert(n, f);
    }
    pub(super) fn posts(&self) -> Vec<(String, Value)> {
        self.state.lock().unwrap().delivery.posts.clone()
    }
}
fn raw(s: &RemoteIssueSnapshot) -> Value {
    let mut v = rest_issue(&s.key.repository.full_name, s.key.number, s.key.id);
    v["node_id"] = json!(s.key.node_id);
    v["title"] = json!(s.title);
    v["body"] = json!(s.body);
    v["state"] = json!(s.state);
    v["updated_at"] = json!(s.updated_at);
    if let Some(Some(p)) = s.parent.data() {
        v["parent_issue_url"] = json!(p.issue.url);
    }
    v
}
fn post(st: &mut MockState, path: &str, data: Value) -> PtResult<Vec<u8>> {
    let repo = &st.delivery.repo;
    let root = format!("repos/{repo}/issues");
    st.delivery.posts.push((path.into(), data.clone()));
    let no = st.delivery.posts.len();
    let fault = st.delivery.failures.remove(&no);
    if matches!(fault, Some(Fault::BeforeWrite)) {
        return Err(PtError::external("timeout before observation"));
    }
    let result = if path == root {
        assert_eq!(data.as_object().unwrap().len(), 2);
        let n = st.issues.keys().map(|(_, n)| *n).max().unwrap_or(0) + 1;
        let mut snap = snapshot(repo, 1, n);
        snap.title = data["title"].as_str().unwrap().into();
        snap.body = Some(data["body"].as_str().unwrap().into());
        let reply = raw(&snap);
        if matches!(fault, Some(Fault::Edited)) {
            snap.body = Some("Changed outside the planner\r\n".into());
        }
        st.issues.insert((1, n), snap);
        reply
    } else {
        assert_eq!(data.as_object().unwrap().len(), 1);
        let (source, verb) = path
            .strip_prefix(&format!("{root}/"))
            .unwrap()
            .split_once('/')
            .unwrap();
        let n = source.parse::<i64>().unwrap();
        let field = match verb {
            "sub_issues" => "sub_issue_id",
            "dependencies/blocked_by" => "issue_id",
            _ => panic!("unexpected POST"),
        };
        let id = data[field].as_i64().unwrap();
        let other = st
            .issues
            .values()
            .find(|s| s.key.id == id)
            .unwrap()
            .key
            .number;
        assert!(id > u32::MAX as i64);
        let source = st.issues.get_mut(&(1, n)).unwrap();
        let Coverage::Complete(list) = (if field == "issue_id" {
            &mut source.blocked_by
        } else {
            &mut source.sub_issues
        }) else {
            panic!("incomplete endpoint")
        };
        assert!(!list.iter().any(|e| e.issue.id == id));
        list.push(edge(repo, 1, other));
        if field == "sub_issue_id" {
            let child = st.issues.get_mut(&(1, other)).unwrap();
            assert_eq!(child.parent, Coverage::Complete(None));
            child.parent = Coverage::Complete(Some(edge(repo, 1, n)));
        }
        json!({})
    };
    match fault {
        Some(Fault::LostResponse) => return Err(PtError::external("response lost")),
        Some(Fault::Malformed) => return Ok(b"{".to_vec()),
        Some(Fault::Readback) => st.delivery.fail_read = true,
        _ => {}
    }
    Ok(serde_json::to_vec(&result).unwrap())
}
impl GhRunner for &MockGitHub {
    fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> PtResult<Vec<u8>> {
        assert_eq!(&args[..4], ["api", "--hostname", "github.com", "--method"]);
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
        let mut st = self.state.lock().unwrap();
        if args[4] == "POST" {
            assert_eq!(&args[10..], ["--input", "-"]);
            return post(
                &mut st,
                path,
                serde_json::from_slice(stdin.unwrap()).unwrap(),
            );
        }
        assert_eq!(args[4], "GET");
        assert!(stdin.is_none());
        let repo = &st.delivery.repo;
        let root = format!("repos/{repo}");
        let paged = path.ends_with("per_page=100");
        if paged {
            assert_eq!(&args[10..], ["--paginate", "--slurp"]);
        } else {
            assert_eq!(args.len(), 10);
        }
        let result = if path == root {
            json!({"id":1,"full_name":repo,"visibility":st.delivery.visibility.as_deref().unwrap_or("public"),"default_branch":"main"})
        } else if path == format!("{root}/issues?state=all&per_page=100") {
            json!([st.issues.values().map(raw).collect::<Vec<_>>()])
        } else {
            if std::mem::take(&mut st.delivery.fail_read) {
                return Err(PtError::external("injected GET failure"));
            }
            let rel = path.strip_prefix(&format!("{root}/issues/")).unwrap();
            let (n, endpoint) = rel.split_once('/').unwrap_or((rel, ""));
            let n = n.parse::<i64>().unwrap();
            let snap = st
                .issues
                .get(&(1, n))
                .ok_or_else(|| PtError::external("fixture issue inaccessible"))?;
            let resolve = |e: &IssueEdge| raw(&st.issues[&(1, e.issue.number)]);
            match endpoint {
                "" => raw(snap),
                "parent" => resolve(snap.parent.data().unwrap().as_ref().unwrap()),
                "timeline?per_page=100" => json!([[]]),
                "sub_issues?per_page=100" | "dependencies/blocked_by?per_page=100" => {
                    let edges = if endpoint.starts_with("sub_") {
                        &snap.sub_issues
                    } else {
                        &snap.blocked_by
                    };
                    json!([edges
                        .data()
                        .ok_or_else(|| PtError::external("fixture gap"))?
                        .iter()
                        .map(resolve)
                        .collect::<Vec<_>>()])
                }
                _ => panic!("unexpected GET {path}"),
            }
        };
        Ok(serde_json::to_vec(&result).unwrap())
    }
}

use crate::{SyncReport, apply_publication};
use papertiger_core::{Destination, OutboxState, PublicEdit};
const REPO: &str = "team/planner";
fn dest() -> Destination {
    Destination {
        repo: key(REPO, 1, 1).repository,
        visibility: "public".into(),
    }
}
fn queue(store: &mut Store, s: &SessionInfo, child: bool) -> String {
    store
        .plan_add(
            s,
            &NewPlan {
                slug: "work".into(),
                title: "Example".into(),
                intent: String::new(),
            },
        )
        .unwrap();
    for i in 1..=if child { 2 } else { 1 } {
        store
            .task_add(
                s,
                &NewTask {
                    title: "Private note".into(),
                    intent: "Not public".into(),
                    plan: Some("work".into()),
                    kind: TaskKind::Feature,
                    priority: Priority::Next,
                    tags: vec![],
                    needs_seqs: vec![],
                    parent_seq: (i == 2).then_some(1),
                    request_id: None,
                },
            )
            .unwrap();
        store
            .edit_public(
                s,
                i,
                &PublicEdit {
                    title: Some("Same title".into()),
                    outcome: Some(format!("Approved {i}")),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let p = store.preview_publication(1, &dest()).unwrap();
    store.enqueue_publication(s, 1, &dest(), &p.digest).unwrap();
    p.digest
}
fn apply(store: &mut Store, s: &SessionInfo, gh: &MockGitHub, digest: &str) -> SyncReport {
    apply_publication(store, s, &GhCliTransport::new(gh), REPO, digest).unwrap()
}
#[test]
fn double_share_coalesces_one_create_and_latest_approved_revision() {
    let mut store = Store::open_in_memory().unwrap();
    let s = sess("author");
    let gh = MockGitHub::writer(REPO);
    let digest = queue(&mut store, &s, false);
    store.enqueue_publication(&s, 1, &dest(), &digest).unwrap();
    let before = sync_repository(&mut store, &s, &GhCliTransport::new(&gh), REPO).unwrap();
    assert_eq!(before.operations.len(), 1);
    assert!(gh.posts().is_empty());
    store
        .edit_public(
            &s,
            1,
            &PublicEdit {
                title: Some("Reviewed again".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let next = store.preview_publication(1, &dest()).unwrap();
    assert_ne!(next.digest, digest);
    store
        .enqueue_publication(&s, 1, &dest(), &next.digest)
        .unwrap();
    store
        .task_edit(
            &s,
            1,
            &TaskEdit {
                title: Some("Private later edit".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let retired = apply(&mut store, &s, &gh, &digest);
    assert_eq!(retired.quarantined, 1);
    assert!(gh.posts().is_empty());
    let applied = apply(&mut store, &s, &gh, &next.digest);
    assert_eq!(applied.created, 1, "{applied:?}");
    assert_eq!(
        gh.posts(),
        [(
            "repos/team/planner/issues".into(),
            json!({"title":"Reviewed again","body":"## Outcome\n\nApproved 1\n"})
        )]
    );
    assert_eq!(apply(&mut store, &s, &gh, &next.digest).created, 0);
    assert_eq!(gh.posts().len(), 1);
}
#[test]
fn rest_runner_uses_only_api_get_and_three_allowed_posts() {
    let mut st = Store::open_in_memory().unwrap();
    let s = sess("author");
    let gh = MockGitHub::writer(REPO);
    let old = queue(&mut st, &s, true);
    st.dep_add(&s, 2, 1).unwrap();
    let p = st.preview_publication(1, &dest()).unwrap();
    assert_ne!(old, p.digest);
    st.enqueue_publication(&s, 1, &dest(), &p.digest).unwrap();
    let r = apply(&mut st, &s, &gh, &p.digest);
    assert_eq!(r.confirmed_links, 2, "{r:?}");
    assert_eq!(
        gh.posts()[2..],
        [
            (
                "repos/team/planner/issues/1/sub_issues".into(),
                json!({"sub_issue_id":7000000002_i64})
            ),
            (
                "repos/team/planner/issues/2/dependencies/blocked_by".into(),
                json!({"issue_id":7000000001_i64})
            )
        ]
    );
    let again = st.preview_publication(1, &dest()).unwrap();
    st.enqueue_publication(&s, 1, &dest(), &again.digest)
        .unwrap();
    let r = apply(&mut st, &s, &gh, &again.digest);
    assert_eq!(r.confirmed_existing, 2, "{r:?}");
    assert!(r.operations.iter().all(|o| o.attempts == 0));
    assert_eq!(gh.posts().len(), 4);
}
#[test]
fn uncertain_without_visible_candidate_never_reposts() {
    let mut st = Store::open_in_memory().unwrap();
    let s = sess("author");
    let gh = MockGitHub::writer(REPO);
    gh.fault(1, Fault::BeforeWrite);
    let digest = queue(&mut st, &s, true);
    for _ in 0..3 {
        let r = apply(&mut st, &s, &gh, &digest);
        assert_eq!((r.uncertain, r.deferred, r.blocked), (1, 1, 1));
        assert!(r.candidates.is_empty());
        assert_eq!(r.operations[0].attempts, 1);
        assert_eq!(gh.posts().len(), 1);
    }
    assert!(st.enqueue_publication(&s, 1, &dest(), &digest).is_err());
    st.edit_public(
        &s,
        1,
        &PublicEdit {
            revoke: true,
            ..Default::default()
        },
    )
    .unwrap();
    let r = apply(&mut st, &s, &gh, &digest);
    assert_eq!((r.uncertain, r.quarantined), (1, 2));
    assert_eq!(gh.posts().len(), 1);
}
#[test]
fn timeout_after_success_and_duplicate_titles_require_confirmed_binding() {
    let dir = std::env::temp_dir().join(papertiger_core::new_uuid_v7());
    let db = dir.join("planner.sqlite");
    let (mut st, _) = Store::init(&db).unwrap();
    let s = sess("author");
    let gh = MockGitHub::writer(REPO);
    gh.fault(1, Fault::Malformed);
    let mut duplicate = snapshot(REPO, 1, 7);
    duplicate.title = "Same title".into();
    duplicate.body = Some("## Outcome\n\nApproved 1\n".into());
    gh.state.lock().unwrap().issues.insert((1, 7), duplicate);
    let digest = queue(&mut st, &s, false);
    let r = apply(&mut st, &s, &gh, &digest);
    assert_eq!(r.candidates.len(), 2);
    assert_eq!(r.uncertain, 1);
    assert_eq!(apply(&mut st, &s, &gh, &digest).uncertain, 1);
    assert_eq!(gh.posts().len(), 1);
    let api = GhCliTransport::new(&gh);
    let mut req = IntakeRequest {
        issue: Some(format!("{REPO}#8")),
        operation: Some(r.operations[0].operation_id.clone()),
        attach: Some(1),
        ..Default::default()
    };
    req.confirm = intake(&api, &s, &db, &req).unwrap().snapshot_digest;
    let mut wrong = req.clone();
    wrong.issue = Some(format!("{REPO}#7"));
    assert!(intake(&api, &s, &db, &wrong).is_err());
    gh.state
        .lock()
        .unwrap()
        .issues
        .get_mut(&(1, 8))
        .unwrap()
        .title = "Human edit".into();
    assert!(intake(&api, &s, &db, &req).is_err());
    req.confirm = None;
    req.confirm = intake(&api, &s, &db, &req).unwrap().snapshot_digest;
    let id = intake(&api, &s, &db, &req)
        .unwrap()
        .admission
        .unwrap()
        .binding_id;
    let b = st.binding_by_id(id).unwrap().unwrap();
    assert_eq!(b.remote_number, Some(8));
    assert_eq!(b.base_revision, None);
    assert_eq!(b.body_mode, papertiger_core::BodyMode::Observe);
    assert!(intake(&api, &s, &db, &req).is_err());
    assert!(st.preview_publication(1, &dest()).is_err());
    assert_eq!(
        apply(&mut st, &s, &gh, &digest).operations[0].state,
        OutboxState::Done
    );
    assert_eq!(gh.posts().len(), 1);
    assert!(st.audit(true).unwrap().ok);
    drop(st);
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn crash_after_receipt_recovers_by_id_and_content_drift_never_gets_a_base() {
    for fault in [Fault::Readback, Fault::Edited] {
        let dir = std::env::temp_dir().join(papertiger_core::new_uuid_v7());
        let db = dir.join("planner.sqlite");
        let (mut st, _) = Store::init(&db).unwrap();
        let s = sess("author");
        let gh = MockGitHub::writer(REPO);
        gh.fault(1, fault);
        let digest = queue(&mut st, &s, false);
        let r = apply(&mut st, &s, &gh, &digest);
        if matches!(fault, Fault::Readback) {
            assert_eq!(r.received, 1);
            assert!(
                st.find_binding_by_remote_number("github", REPO, 1)
                    .unwrap()
                    .is_none()
            );
        }
        drop(st);
        let mut st = Store::open_read_write(&db).unwrap();
        let r = apply(&mut st, &s, &gh, &digest);
        assert_eq!(r.operations[0].state, OutboxState::Done);
        assert_eq!(r.operations[0].attempts, 1);
        let b = st
            .find_binding_by_remote_number("github", REPO, 1)
            .unwrap()
            .unwrap();
        assert_eq!(b.base_revision.is_some(), matches!(fault, Fault::Readback));
        assert_eq!(gh.posts().len(), 1);
        assert!(st.audit(true).unwrap().ok);
        drop(st);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
#[test]
fn partial_link_recovery_reads_back_before_post() {
    for fault in [Fault::LostResponse, Fault::Readback, Fault::BeforeWrite] {
        let mut st = Store::open_in_memory().unwrap();
        let s = sess("author");
        let gh = MockGitHub::writer(REPO);
        gh.fault(3, fault);
        let digest = queue(&mut st, &s, true);
        let r = apply(&mut st, &s, &gh, &digest);
        assert_eq!(r.created, 2, "{r:?}");
        assert_eq!(
            r.operations[2].state,
            match fault {
                Fault::LostResponse => OutboxState::Done,
                Fault::Readback => OutboxState::Received,
                _ => OutboxState::Uncertain,
            }
        );
        let r = apply(&mut st, &s, &gh, &digest);
        assert_eq!(gh.posts().len(), 3);
        assert_eq!(r.operations[2].attempts, 1);
        if matches!(fault, Fault::BeforeWrite) {
            assert_eq!(r.uncertain, 1);
            let mut state = gh.state.lock().unwrap();
            state.issues.get_mut(&(1, 1)).unwrap().sub_issues =
                Coverage::Complete(vec![edge(REPO, 1, 2)]);
            state.issues.get_mut(&(1, 2)).unwrap().parent =
                Coverage::Complete(Some(edge(REPO, 1, 1)));
        }
        let r = apply(&mut st, &s, &gh, &digest);
        assert!(
            r.operations.iter().all(|o| o.state == OutboxState::Done),
            "{r:?}"
        );
        assert_eq!(gh.posts().len(), 3);
        let b = st
            .find_binding_by_remote_number("github", REPO, 2)
            .unwrap()
            .unwrap();
        let c = st
            .load_work_revision(&b.work_uid, b.base_revision.as_ref().unwrap())
            .unwrap()
            .unwrap();
        assert!(c.parent_uid.is_some());
    }
}
#[test]
fn destination_drift_revocation_and_retag_quarantine_all_unsent_actions() {
    for mode in ["visibility", "tag", "revoke"] {
        let mut st = Store::open_in_memory().unwrap();
        let s = sess("author");
        let gh = MockGitHub::writer(REPO);
        let digest = queue(&mut st, &s, true);
        match mode {
            "visibility" => gh.state.lock().unwrap().delivery.visibility = Some("private".into()),
            "tag" => {
                st.task_tag_add(&s, 1, "private").unwrap();
                st.task_tag_remove(&s, 1, "private").unwrap();
            }
            _ => {
                st.edit_public(
                    &s,
                    2,
                    &PublicEdit {
                        revoke: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
        }
        let r = apply(&mut st, &s, &gh, &digest);
        assert_eq!(r.quarantined, 3);
        assert!(gh.posts().is_empty());
        assert!(r.operations.iter().all(|o| o.attempts == 0));
    }
}

#[test]
fn two_connections_one_drainer_one_post() {
    use std::sync::{Arc, Barrier};
    struct Paused<'a> {
        gh: &'a MockGitHub,
        entered: Arc<Barrier>,
        resume: Arc<Barrier>,
    }
    impl GhRunner for Paused<'_> {
        fn run(&self, args: &[&str], stdin: Option<&[u8]>) -> PtResult<Vec<u8>> {
            if stdin.is_some() {
                self.entered.wait();
                self.resume.wait();
            }
            self.gh.run(args, stdin)
        }
    }
    let dir = std::env::temp_dir().join(papertiger_core::new_uuid_v7());
    let db = dir.join("planner.sqlite");
    let (mut st, _) = Store::init(&db).unwrap();
    let s = sess("author");
    let gh = MockGitHub::writer(REPO);
    let digest = queue(&mut st, &s, false);
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        let paused = Paused {
            gh: &gh,
            entered: entered.clone(),
            resume: resume.clone(),
        };
        let hash = &digest;
        let path = &db;
        let session = &s;
        let running = scope.spawn(move || {
            let mut writer = Store::open_read_write(path).unwrap();
            apply_publication(
                &mut writer,
                session,
                &GhCliTransport::new(paused),
                REPO,
                hash,
            )
        });
        entered.wait();
        let second = apply_publication(&mut st, &s, &GhCliTransport::new(&gh), REPO, &digest);
        let pending = st.delivery_statuses(REPO, None);
        let note = st.task_note(&s, 1, "concurrent private note");
        let revoke = st.edit_public(
            &s,
            1,
            &PublicEdit {
                revoke: true,
                ..Default::default()
            },
        );
        let recover = st.recover_sync();
        resume.wait();
        assert_eq!(second.unwrap_err().code, ErrorCode::Busy);
        assert_eq!(pending.unwrap()[0].state, OutboxState::Sending);
        assert!(note.is_ok());
        assert_eq!(revoke.unwrap_err().code, ErrorCode::Busy);
        assert!(recover.is_err());
        assert_eq!(running.join().unwrap().unwrap().created, 1);
    });
    assert_eq!(apply(&mut st, &s, &gh, &digest).created, 0);
    assert_eq!(gh.posts().len(), 1);
    assert!(st.audit(true).unwrap().ok);
    drop(st);
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn interruption_after_durable_claim_is_never_replayed_even_from_a_backup() {
    let dir = std::env::temp_dir().join(papertiger_core::new_uuid_v7());
    let db = dir.join("planner.sqlite");
    let copy = dir.join("copy.sqlite");
    let (mut st, _) = Store::init(&db).unwrap();
    let s = sess("author");
    let gh = MockGitHub::writer(REPO);
    let digest = queue(&mut st, &s, false);
    st.backup(&copy).unwrap();
    let p = st.begin_drain(&s).unwrap();
    let id = st
        .delivery_statuses(REPO, None)
        .unwrap()
        .remove(0)
        .operation_id;
    let op = st.send_candidate(&p, &id).unwrap();
    let mut attempt = st.claim_send(&p, &op, &dest(), None).unwrap().unwrap();
    let response = GhCliTransport::new(&gh)
        .post(attempt.take_request().unwrap())
        .unwrap();
    assert_eq!(response.number, 1);
    assert!(attempt.take_request().is_err());
    // Simulate process loss after success but before saving the receipt. The file
    // lock is released, but the owner and attempt rows survive on disk.
    drop(attempt);
    drop(p);
    drop(st);
    for path in [&db, &copy] {
        let mut st = Store::open_read_write(path).unwrap();
        if path == &copy {
            assert!(
                apply_publication(&mut st, &s, &GhCliTransport::new(&gh), REPO, &digest).is_err()
            );
            st.recover_sync().unwrap();
        }
        for _ in 0..2 {
            let r = apply(&mut st, &s, &gh, &digest);
            assert_eq!(r.uncertain, 1);
            assert_eq!(r.operations[0].attempts, if path == &db { 1 } else { 0 });
            assert_eq!(gh.posts().len(), 1);
        }
        assert!(st.audit(true).unwrap().ok);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
