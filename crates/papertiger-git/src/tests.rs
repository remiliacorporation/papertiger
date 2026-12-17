use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::authority::{AuthoritySource, resolve_authority, route_clear, route_set, route_show};
use crate::plumbing::{
    commit_exists, current_head, diff_changed_paths, parse_github_slug, resolve_commit_spec,
};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "papertiger_git_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &PathBuf, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .expect("git must run");
    assert!(status.success(), "git {:?} failed", args);
}

#[test]
fn parses_github_remote_slugs() {
    assert_eq!(
        parse_github_slug("https://github.com/remiliacorporation/papertiger.git").as_deref(),
        Some("remiliacorporation/papertiger")
    );
    assert_eq!(
        parse_github_slug("git@github.com:remiliacorporation/example.git").as_deref(),
        Some("remiliacorporation/example")
    );
    assert_eq!(parse_github_slug("https://gitlab.com/a/b.git"), None);
}

#[test]
fn authority_discovery_handles_explicit_root_worktree_and_routes() {
    let base = temp_dir("authority");
    let main_repo = base.join("main");
    let wt_repo = base.join("wt");
    let companion = base.join("companion");
    std::fs::create_dir_all(&main_repo).unwrap();
    std::fs::create_dir_all(&companion).unwrap();

    git(&main_repo, &["init", "-b", "main"]);
    std::fs::write(main_repo.join("README.md"), "hello\n").unwrap();
    git(&main_repo, &["add", "."]);
    git(&main_repo, &["commit", "-m", "initial"]);

    // Create authority file in main repo
    let state_dir = main_repo.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let db_path = state_dir.join("papertiger.sqlite");
    std::fs::write(&db_path, b"placeholder").unwrap();

    // Linked worktree resolves main repo authority with zero subprocess spawns!
    git(
        &main_repo,
        &[
            "worktree",
            "add",
            wt_repo.to_str().unwrap(),
            "-b",
            "wt-branch",
        ],
    );
    let wt_res = resolve_authority(&wt_repo, None, None);
    assert_eq!(wt_res.source, AuthoritySource::LinkedWorktreeMainTree);
    assert!(wt_res.exists);
    assert_eq!(
        std::fs::canonicalize(&wt_res.db_path).unwrap(),
        std::fs::canonicalize(&db_path).unwrap()
    );

    std::fs::remove_file(&db_path).unwrap();
    let missing = resolve_authority(&wt_repo, None, None);
    assert_eq!(missing.source, AuthoritySource::LinkedWorktreeMainTree);
    assert!(!missing.exists);
    std::fs::write(&db_path, b"placeholder").unwrap();

    // Explicit --project-root pointing to nonexistent DB honestly reports exists=false!
    let missing_res = resolve_authority(&main_repo, None, Some(&companion));
    assert_eq!(missing_res.source, AuthoritySource::ExplicitProjectRoot);
    assert!(!missing_res.exists);

    // Companion repo routing via <git-common-dir>/papertiger-authority
    git(&companion, &["init", "-b", "main"]);
    let routed = route_set(&companion, &main_repo).unwrap();
    assert_eq!(routed.effective.source, AuthoritySource::GitCommonRoute);
    assert_eq!(
        std::fs::canonicalize(&routed.effective.db_path).unwrap(),
        std::fs::canonicalize(&db_path).unwrap()
    );

    let cleared = route_clear(&companion).unwrap();
    assert_eq!(cleared.effective.source, AuthoritySource::NotFound);
    assert!(route_show(&companion, None, None).routed_target.is_none());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn plumbing_resolves_revs_ranges_and_diffs() {
    let dir = temp_dir("plumbing");
    git(&dir, &["init", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "1\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-m", "c1"]);
    let c1 = current_head(&dir).expect("c1");

    std::fs::write(dir.join("b.txt"), "2\n").unwrap();
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-m", "c2"]);
    let c2 = current_head(&dir).expect("c2");

    assert_eq!(commit_exists(&dir, &c1), Some(true));
    assert_eq!(commit_exists(&dir, &"f".repeat(40)), Some(false));

    let range = resolve_commit_spec(&dir, &format!("{c1}..HEAD")).unwrap();
    assert_eq!(range, vec![c2.clone()]);

    let changed = diff_changed_paths(&dir, &c1).unwrap();
    assert_eq!(changed, vec!["b.txt"]);

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn branch_validation_rejects_option_and_revision_syntax() {
    for bad in [
        "-main",
        "refs/heads/main",
        "topic..other",
        "a@{1}",
        "HEAD~1",
        "$branch",
        "abc.lock",
        "bad//name",
        "bad/",
        "a;echo",
        "a b",
        "a/.git",
    ] {
        assert!(papertiger_core::validate_branch(bad).is_err(), "{bad}");
    }
    papertiger_core::validate_branch("release/1.2").unwrap();
}
#[test]
fn offline_git_does_not_lazy_fetch() {
    let origin = temp_dir("promisor-origin");
    let checkout = temp_dir("promisor-checkout");
    git(&origin, &["init", "-b", "main"]);
    git(&origin, &["commit", "--allow-empty", "-m", "test fixture"]);
    let oid = current_head(&origin).unwrap();
    git(&checkout, &["init", "-b", "main"]);
    git(
        &checkout,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&checkout, &["config", "remote.origin.promisor", "true"]);
    assert_eq!(commit_exists(&checkout, &oid), Some(false));
    assert!(resolve_commit_spec(&checkout, &oid).is_err());
    std::fs::remove_dir_all(origin).unwrap();
    std::fs::remove_dir_all(checkout).unwrap();
}
