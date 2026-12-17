use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use papertiger_ops::{AppContext, Command, NewPlan, SessionOverrides, execute, resolve_session};
use serde_json::{Value, json};

use crate::{handle_raw_message, run_stdio};

fn temp_ctx(label: &str) -> (AppContext, PathBuf) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "papertiger_mcp_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("state/papertiger.sqlite");
    let ctx = AppContext {
        cwd: dir.clone(),
        explicit_db: Some(db),
        explicit_project_root: None,
        session: resolve_session(&SessionOverrides {
            actor: Some("mcp-agent".into()),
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
    (ctx, dir)
}

#[test]
fn mcp_initialize_tools_and_resources_work_end_to_end() {
    let (ctx, dir) = temp_ctx("e2e");

    // 1. Initialize
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-11-25" }
    })
    .to_string();
    let init_res: Value =
        serde_json::from_str(&handle_raw_message(&ctx, &init_req).unwrap()).unwrap();
    assert_eq!(init_res["result"]["protocolVersion"], "2025-11-25");

    // 2. Notification produces no reply
    let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
    assert!(handle_raw_message(&ctx, &notif).is_none());

    // 3. tools/list returns exactly 9 outcome tools
    let list_req = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string();
    let list_res: Value =
        serde_json::from_str(&handle_raw_message(&ctx, &list_req).unwrap()).unwrap();
    assert_eq!(list_res["result"]["tools"].as_array().unwrap().len(), 9);

    let sync = list_res["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "pt_sync")
        .unwrap();
    assert_eq!(
        sync["inputSchema"]["properties"]["recover"]["type"],
        "boolean"
    );

    // 4. Create -> Claim -> Note -> Finish via stdio loop
    let script = [
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "pt_create", "arguments": { "title": "Wire stdio MCP", "kind": "feature", "priority": "now" } }
        }).to_string(),
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "pt_claim", "arguments": { "next": true } }
        }).to_string(),
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "resources/read",
            "params": { "uri": "papertiger://task/F-1" }
        }).to_string(),
        json!({
            "jsonrpc": "2.0", "id": 6, "method": "tools/call",
            "params": { "name": "pt_finish", "arguments": { "id": "F-1", "result": "Wired MCP over ops" } }
        }).to_string(),
    ]
    .join("\n")
        + "\n";

    let mut out = Vec::new();
    run_stdio(&ctx, script.as_bytes(), &mut out).unwrap();
    let lines: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["result"]["isError"], false);
    assert_eq!(lines[1]["result"]["isError"], false);
    assert!(
        lines[2]["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Wire stdio MCP")
    );
    assert_eq!(lines[3]["result"]["isError"], false);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pt_sync_rejects_unknown_action_bad_types_and_implicit_approval() {
    let (ctx, dir) = temp_ctx("pull");
    for args in [
        json!({"action":"typo"}),
        json!({"action":0}),
        json!({"repo":null}),
        json!({"apply":true}),
        json!({"dry_run":false}),
        json!({"action":"share","id":"1"}),
    ] {
        assert!(crate::dispatch_tool(&ctx, "pt_sync", &args).is_err());
    }
    let result = crate::dispatch_tool(&ctx, "pt_sync", &json!({"repo":"org/repo"})).unwrap();
    assert!(result.contains("Pull only"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn intake_requires_one_explicit_target_and_typed_confirmation() {
    use crate::sync_command;
    for args in [
        json!({"action":"intake","issue":"org/repo#0"}),
        json!({"action":"intake","issue":"org/repo#1","confirm":true}),
        json!({"action":"intake","repo":"org/repo","scan":true,"attach":"1"}),
        json!({"action":"sync","issue":"org/repo#1"}),
        json!({"action":"intake","issue":"org/repo#1","create":true}),
    ] {
        assert!(sync_command(&args).is_err());
    }
    let cmd=sync_command(&json!({"action":"intake","issue":"org/repo#42","create":true,"plan":"main","kind":"feature"})).unwrap();
    assert!(matches!(cmd,Command::Intake(req) if req.confirm.is_none() && req.create));
}
#[test]
fn sync_delivery_requires_explicit_action_switch_and_digest() {
    let hash = "a".repeat(64);
    let op = papertiger_core::new_uuid_v7();
    for args in [
        json!({"action":"sync","apply":false,"confirm":hash}),
        json!({"action":"sync","apply":true}),
        json!({"action":"sync","confirm":hash}),
        json!({"apply":true,"confirm":hash}),
        json!({"action":"sync","apply":"true","confirm":hash}),
        json!({"action":"sync","recover":true,"apply":true,"confirm":hash}),
        json!({"action":"share","apply":true,"confirm":hash,"id":"1"}),
        json!({"action":"intake","issue":"org/repo#1","operation":op}),
        json!({"action":"intake","issue":"org/repo#1","attach":"1","operation":op,"adopt_plain":true}),
    ] {
        assert!(crate::sync_command(&args).is_err(), "{args}");
    }
    assert!(
        matches!(crate::sync_command(&json!({"action":"sync","repo":"org/repo","apply":true,"confirm":hash})).unwrap(),Command::Sync{apply:Some(v),..} if v==hash)
    );
    assert!(
        matches!(crate::sync_command(&json!({"action":"intake","issue":"org/repo#1","operation":op,"attach":"1"})).unwrap(),Command::Intake(r) if r.operation.as_ref()==Some(&op))
    );
    assert!(matches!(
        crate::sync_command(&json!({})).unwrap(),
        Command::Sync { apply: None, .. }
    ));
}
