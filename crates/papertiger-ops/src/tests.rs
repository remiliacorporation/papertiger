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
