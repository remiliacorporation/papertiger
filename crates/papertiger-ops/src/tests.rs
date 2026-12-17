use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use papertiger_core::{OutputFormat, Priority, TaskKind};
use papertiger_store::mutate::{NewPlan, NewTask};

use crate::catalog::{find_verb, search_verbs, verb_schema_json};
use crate::dispatch::{AppContext, Command, Outcome, execute};
use crate::format::render_outcome;
use crate::session::{SessionOverrides, resolve_session};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "papertiger_ops_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn catalog_discovery_and_per_verb_schema_stay_compact() {
    assert!(find_verb("orient").is_some());
    assert!(find_verb("intake").unwrap().usage.contains("--confirm"));
    assert_eq!(find_verb("done").unwrap().name, "finish");
    assert_eq!(find_verb("search").unwrap().name, "find");

    let hits = search_verbs(&["conflict".into()]);
    assert!(hits.iter().any(|v| v.name == "conflicts"));

    let one = verb_schema_json(Some("finish")).to_string();
    assert!(
        one.len() < 600,
        "per-verb schema must stay tiny, got {} B",
        one.len()
    );
}

#[test]
fn session_resolver_never_refuses_missing_model() {
    let s = resolve_session(&SessionOverrides::default());
    assert!(!s.actor.is_empty());
    assert!(!s.session_key.is_empty());
}

#[test]
fn end_to_end_ops_lifecycle_without_model_flag() {
    let dir = temp_dir("lifecycle");
    let db = dir.join("state/papertiger.sqlite");
    let ctx = AppContext {
        cwd: dir.clone(),
        explicit_db: Some(db),
        explicit_project_root: None,
        session: resolve_session(&SessionOverrides {
            actor: Some("onno".into()),
            ..Default::default()
        }),
    };

    execute(&ctx, Command::Init).unwrap();
    execute(
        &ctx,
        Command::PlanAdd(NewPlan {
            slug: "main".into(),
            title: "Main".into(),
            intent: String::new(),
        }),
    )
    .unwrap();
    execute(
        &ctx,
        Command::TaskAdd(NewTask {
            plan: Some("main".into()),
            parent_seq: None,
            title: "Ship Papertiger 2.0".into(),
            intent: "Fast zero-bloat task planner".into(),
            kind: TaskKind::Feature,
            priority: Priority::Now,
            tags: vec![],
            needs_seqs: vec![],
            request_id: None,
        }),
    )
    .unwrap();

    let orient = execute(
        &ctx,
        Command::Orient {
            plan: None,
            limit: 5,
        },
    )
    .unwrap();
    let text = render_outcome(&orient, OutputFormat::Agent);
    assert!(text.contains("F-1"));
    assert!(text.contains("Ship Papertiger 2.0"));

    let audit = execute(&ctx, Command::Audit { deep: true }).unwrap();
    match audit {
        Outcome::Audit(a) => assert!(a.ok),
        _ => panic!("expected audit"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn plain_brief_snapshot_executes_in_clean_clone_without_planner() {
    use papertiger_core::{
        AcceptanceCriterion, BriefContext, RepoRef, VerificationSpec, VerifiedTarget, WorkContract,
        render_public_brief,
    };
    let root = temp_dir("worker");
    let git = |cwd: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&root, &["init", "-b", "main", "origin"]);
    let origin = root.join("origin");
    std::fs::write(origin.join("README.md"), "Guide\n").unwrap();
    git(&origin, &["add", "README.md"]);
    git(&origin, &["commit", "-m", "guide"]);
    let base = git(&origin, &["rev-parse", "HEAD"]);
    let c = WorkContract {
        schema: papertiger_core::work::WORK_CONTRACT_SCHEMA.into(),
        uid: papertiger_core::new_uuid_v7(),
        title: "Guide".into(),
        kind: TaskKind::Change,
        outcome: "Explain startup".into(),
        scope: vec!["README.md".into()],
        acceptance: vec![AcceptanceCriterion {
            text: "Startup documented".into(),
            checked: false,
        }],
        verification: vec![VerificationSpec {
            check: "git diff --check".into(),
        }],
        proof: vec!["Exit status".into()],
        parent_uid: None,
        needs_uids: vec![],
    };
    let instructions=serde_json::from_value(serde_json::json!({"tools":["Git 2.45"],"bootstrap":["git status"],"owned":["README.md"],"exclusions":[],"new_paths":[],"shared":[],"shared_editor":"none","neighbors":[],"scanned_at":"2026-12-17T00:00:00Z","coverage":"complete","branch":"worker/guide","review_utc":"2026-12-17T01:00:00Z","time_stop":"30 minutes","spend_stop":"zero","integration_owner":"maintainer","return_channel":"review thread","policy":"plain","allow_draft":false})).unwrap();
    let ctx = BriefContext {
        target: VerifiedTarget {
            repo: RepoRef {
                id: 1,
                full_name: "org/guide".into(),
            },
            branch: "main".into(),
            base: base.clone(),
        },
        issue: None,
        prerequisites: vec![],
        instructions,
    };
    let md = render_public_brief(&c, &ctx).unwrap();
    // Substitute an isolated fixture path for the verified origin. Never execute arbitrary Markdown.
    assert!(
        md.contains(
            "git clone --single-branch --branch main https://github.com/org/guide.git work"
        )
    );
    git(
        &root,
        &[
            "clone",
            "--single-branch",
            "--branch",
            "main",
            "origin",
            "work",
        ],
    );
    let work = root.join("work");
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), base);
    assert!(md.contains(&base));
    assert!(git(&work, &["status", "--porcelain"]).is_empty());
    assert!(md.contains("git switch -c worker/guide"));
    git(&work, &["switch", "-c", "worker/guide"]);
    assert!(md.contains("`git status`"));
    git(&work, &["status"]);
    std::fs::write(work.join("README.md"), "Guide\nStartup\n").unwrap();
    assert!(md.contains("git diff --check"));
    git(&work, &["diff", "--check"]);
    assert!(!work.join("state").exists());
    std::fs::remove_dir_all(root).unwrap();
}
