//! End-to-end CLI binary tests covering lifecycle, guardrails, hooks, MCP stdio, and install.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

fn pt_bin() -> &'static str {
    env!("CARGO_BIN_EXE_papertiger")
}

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "papertiger_cli_e2e_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_pt(cwd: &PathBuf, args: &[&str]) -> std::process::Output {
    Command::new(pt_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("papertiger binary must run")
}

#[test]
fn full_cli_lifecycle_guardrails_and_discovery() {
    let dir = temp_dir("lifecycle");

    // 1. init & plan add (zero --model flag needed!)
    assert!(run_pt(&dir, &["init"]).status.success());
    assert!(
        run_pt(&dir, &["plan", "add", "core", "Core Work"])
            .status
            .success()
    );

    // 2. new task + orient
    let add = run_pt(
        &dir,
        &[
            "new",
            "Implement hybrid FTS5 search",
            "--kind",
            "feature",
            "--priority",
            "now",
            "--intent",
            "Sub-millisecond search",
            "--format",
            "agent",
        ],
    );
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    assert!(String::from_utf8_lossy(&add.stdout).contains("F-1"));

    // 3. Guardrail: `finish F-1 "done"` on unstarted proposed task MUST FAIL
    let bad_finish = run_pt(&dir, &["finish", "F-1", "skipped start"]);
    assert!(!bad_finish.status.success());
    assert!(String::from_utf8_lossy(&bad_finish.stderr).contains("invalid_state"));

    // 4. Guardrail: `note F-1` without text MUST FAIL (never creates global note!)
    let bad_note = run_pt(&dir, &["note", "F-1"]);
    assert!(!bad_note.status.success());
    assert!(String::from_utf8_lossy(&bad_note.stderr).contains("missing note text"));

    // 5. claim --next -> note -> gate add/resolve -> finish -> audit --deep
    let claim = run_pt(&dir, &["claim", "--next", "--format", "agent"]);
    assert!(claim.status.success());
    assert!(String::from_utf8_lossy(&claim.stdout).contains("F-1"));

    let note = run_pt(&dir, &["note", "F-1", "Benchmarked FTS5 at 3ms"]);
    assert!(note.status.success());

    assert!(
        run_pt(
            &dir,
            &["gate", "add", "F-1", "bench", "benchmark", "Under 10ms"]
        )
        .status
        .success()
    );
    assert!(
        run_pt(
            &dir,
            &["gate", "resolve", "F-1", "bench", "--evidence", "note:@4"]
        )
        .status
        .success()
    );

    let done = run_pt(&dir, &["finish", "F-1", "Dual FTS5 live and verified"]);
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );

    // 6. Search, inbox, stats --by model, commands, per-verb schema, audit --deep
    let find = run_pt(&dir, &["find", "benchmarked", "--format", "agent"]);
    assert!(find.status.success());
    assert!(String::from_utf8_lossy(&find.stdout).contains("F-1"));

    let schema = run_pt(&dir, &["schema", "finish", "--json"]);
    assert!(schema.status.success());
    assert!(
        schema.stdout.len() < 700,
        "per-verb schema must stay compact"
    );

    let audit = run_pt(&dir, &["audit", "--deep", "--format", "agent"]);
    assert!(audit.status.success());
    assert!(String::from_utf8_lossy(&audit.stdout).contains("audit ok"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_rust_session_start_hook_decodes_spaces_and_stays_compact() {
    let base = temp_dir("hook_spaces");
    let workspace = base.join("my workspace");
    std::fs::create_dir_all(&workspace).unwrap();

    assert!(run_pt(&workspace, &["init"]).status.success());
    assert!(
        run_pt(&workspace, &["plan", "add", "main", "Main"])
            .status
            .success()
    );
    assert!(
        run_pt(
            &workspace,
            &["new", "Track workspace spaces", "--priority", "now"]
        )
        .status
        .success()
    );

    let normalized = workspace
        .to_string_lossy()
        .replace('\\', "/")
        .replace(' ', "%20");
    let uri = if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    };

    let payload = json!({
        "hookEventName": "SessionStart",
        "workspacePaths": [uri]
    })
    .to_string();

    let mut child = Command::new(pt_bin())
        .args(["hook", "session-start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());

    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let msg = parsed["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("should inject systemMessage");
    assert!(msg.contains("<papertiger-state>"));
    assert!(msg.contains("Track workspace spaces"));
    assert!(
        msg.len() < 600,
        "hook output should stay <=120 tokens, got {} B",
        msg.len()
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn mcp_binary_responds_over_stdio() {
    let dir = temp_dir("mcp_bin");
    assert!(run_pt(&dir, &["init"]).status.success());
    assert!(run_pt(&dir, &["plan", "add", "p", "P"]).status.success());

    let reqs = format!(
        "{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28"}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"pt_orient","arguments":{}}})
    );

    let mut child = Command::new(pt_bin())
        .current_dir(&dir)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(reqs.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());

    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2026-07-28");
    assert_eq!(lines[1]["result"]["isError"], false);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn install_and_check_clean_legacy_plugin_duplicates() {
    let home = temp_dir("install_home");
    // Seed legacy hook.mjs and duplicate plugin skills/
    let plugin_dir = home.join(".gemini/config/plugins/papertiger");
    std::fs::create_dir_all(plugin_dir.join("skills/papertiger")).unwrap();
    std::fs::write(plugin_dir.join("hook.mjs"), "// legacy node hook").unwrap();
    std::fs::write(plugin_dir.join("skills/papertiger/SKILL.md"), "duplicate").unwrap();

    // install --check fails before install
    assert!(
        !run_pt(
            &home,
            &["install", "--check", "--home", home.to_str().unwrap()]
        )
        .status
        .success()
    );

    // install updates everything and removes legacy hook.mjs + duplicate skills/
    let inst = run_pt(&home, &["install", "--home", home.to_str().unwrap()]);
    assert!(
        inst.status.success(),
        "{}",
        String::from_utf8_lossy(&inst.stderr)
    );
    assert!(!plugin_dir.join("hook.mjs").exists());
    assert!(!plugin_dir.join("skills").exists());
    assert!(plugin_dir.join("hooks.json").is_file());
    assert!(home.join(".agents/skills/papertiger/SKILL.md").is_file());

    // install --check now passes cleanly from anywhere!
    let check = run_pt(
        &home,
        &["install", "--check", "--home", home.to_str().unwrap()],
    );
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn v1_consumer_cli_json_contracts_work_drop_in() {
    let dir = temp_dir("downstream_contracts");
    assert!(run_pt(&dir, &["init"]).status.success());
    assert!(
        run_pt(&dir, &["plan", "add", "eng", "Engineering"])
            .status
            .success()
    );

    // 1. `add ... --intent-file - --json`
    let mut add_child = Command::new(pt_bin())
        .current_dir(&dir)
        .args([
            "add",
            "Parent feature",
            "--kind",
            "feature",
            "--plan",
            "eng",
            "--intent-file",
            "-",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    add_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Intent loaded from stdin")
        .unwrap();
    let add_out = add_child.wait_with_output().unwrap();
    assert!(add_out.status.success());
    let add_json: Value = serde_json::from_slice(&add_out.stdout).unwrap();
    assert_eq!(add_json["events"][0]["task"]["seq"], 1);
    assert_eq!(add_json["events"][0]["task"]["handle"], "F-1");

    // 2. `decompose F-1 --outline-file - --json` with papertiger.task_outline.v2
    let outline = json!({
        "schema": "papertiger.task_outline.v2",
        "why": "Split into child",
        "children": [
            { "key": "c1", "title": "Child step", "intent": "Do work", "kind": "change" }
        ]
    })
    .to_string();
    let mut dec_child = Command::new(pt_bin())
        .current_dir(&dir)
        .args(["decompose", "F-1", "--outline-file", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    dec_child
        .stdin
        .take()
        .unwrap()
        .write_all(outline.as_bytes())
        .unwrap();
    let dec_out = dec_child.wait_with_output().unwrap();
    assert!(
        dec_out.status.success(),
        "{}",
        String::from_utf8_lossy(&dec_out.stderr)
    );
    let dec_json: Value = serde_json::from_slice(&dec_out.stdout).unwrap();
    assert_eq!(dec_json["created"][0]["handle"], "C-2");

    // 3. `note 2 --text-file -` + `reference add 2 <loc> --kind input`
    let mut note_child = Command::new(pt_bin())
        .current_dir(&dir)
        .args(["note", "2", "--text-file", "-", "--model", "astra-6.3"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    note_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Handoff: stdin note verified")
        .unwrap();
    assert!(note_child.wait_with_output().unwrap().status.success());

    assert!(
        run_pt(
            &dir,
            &[
                "reference",
                "add",
                "2",
                "https://example.com/issue/1",
                "--kind",
                "input"
            ]
        )
        .status
        .success()
    );

    // 4. `show F-1 --json` emits top-level `papertiger.task_context.v9`
    let show = run_pt(&dir, &["show", "F-1", "--json"]);
    assert!(show.status.success());
    let show_json: Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(show_json["schema"], "papertiger.task_context.v9");
    assert_eq!(show_json["task"]["handle"], "F-1");
    assert_eq!(show_json["children"][0]["handle"], "C-2");
    assert!(show_json["dependencies"].is_array());
    assert!(show_json["gates"].is_array());

    // 5. `list --plan eng --after-cursor 0 --json` emits `papertiger.task_list.v2`
    let list = run_pt(
        &dir,
        &["list", "--plan", "eng", "--after-cursor", "0", "--json"],
    );
    assert!(list.status.success());
    let list_json: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list_json["schema"], "papertiger.task_list.v2");
    assert_eq!(list_json["plan"]["title"], "Engineering");
    assert_eq!(list_json["tasks"].as_array().unwrap().len(), 2);

    // 6. `commit list C-2` and parent container auto-close once child finishes
    assert!(run_pt(&dir, &["start", "C-2"]).status.success());
    let oid = "a".repeat(40);
    assert!(
        run_pt(&dir, &["commit", "add", "C-2", &oid])
            .status
            .success()
    );
    let clist = run_pt(&dir, &["commit", "list", "C-2"]);
    assert!(clist.status.success());
    assert!(String::from_utf8_lossy(&clist.stdout).contains(&oid));

    assert!(
        run_pt(&dir, &["done", "C-2", "--result", "Child landed"])
            .status
            .success()
    );
    let p_done = run_pt(&dir, &["done", "F-1", "--result", "All children completed"]);
    assert!(
        p_done.status.success(),
        "{}",
        String::from_utf8_lossy(&p_done.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_backup_refusal_and_projection_help_are_actionable() {
    let dir = temp_dir("migration");
    for args in [
        vec!["init", "--backup", "copy.sqlite"],
        vec!["init", "--backup"],
        vec!["init", "extra"],
        vec!["init", "--backup", "one", "--backup", "two"],
    ] {
        assert!(!run_pt(&dir, &args).status.success());
    }
    assert!(!dir.join("state/papertiger.sqlite").exists());
    assert!(run_pt(&dir, &["init"]).status.success());
    assert!(
        run_pt(&dir, &["backup", "--output", "copy.sqlite"])
            .status
            .success()
    );
    assert!(!run_pt(&dir, &["backup", "copy.sqlite"]).status.success());
    assert!(
        run_pt(&dir, &["--db", "copy.sqlite", "sync", "--recover"])
            .status
            .success()
    );
    for args in [
        vec!["sync", "--recover=false"],
        vec!["sync", "--recover", "--repo", "org/repo"],
        vec!["sync", "--apply"],
        vec!["sync", "--push"],
    ] {
        assert!(!run_pt(&dir, &args).status.success());
    }
    let help = run_pt(&dir, &["schema", "export", "--json"]);
    assert!(String::from_utf8_lossy(&help.stdout).contains("projection"));
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn multiplayer_flags_fail_closed_and_help_matches_schema() {
    let dir = temp_dir("approval");
    let digest = "1".repeat(64);
    assert!(run_pt(&dir, &["init"]).status.success());
    for args in [
        vec!["sync", "--apply"],
        vec!["sync", "--confirm", &digest],
        vec!["sync", "--push", "--apply", "--confirm", &digest],
        vec!["sync", "--apply=false", "--confirm", &digest],
        vec!["sync", "--apply", "--recover", "--confirm", &digest],
        vec!["sync", "--apply", "--confirm", ""],
        vec![
            "sync",
            "--apply",
            "--confirm",
            &digest,
            "--confirm",
            &digest,
        ],
        vec!["intake", "org/repo#5", "--operation", "bad"],
        vec!["share", "1", "--dry-run", "--confirm", &digest],
    ] {
        assert!(!run_pt(&dir, &args).status.success(), "{args:?}");
    }
    for flag in ["--apply", "--push"] {
        let output = run_pt(
            &dir,
            &["sync", "--repo", "org/repo", flag, "--confirm", &digest],
        );
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("no approved operations"));
    }
    let schema = run_pt(&dir, &["schema", "sync", "--json"]);
    assert!(schema.status.success());
    let help = String::from_utf8_lossy(&schema.stdout);
    assert!(help.contains("--apply") && help.contains("--confirm"));
    std::fs::remove_dir_all(dir).unwrap();
}
