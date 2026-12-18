#![forbid(unsafe_code)]

//! Zero-divergence synchronous stdio JSON-RPC 2.0 MCP server.
//!
//! Exposes 9 outcome-oriented tools and compact resources over `papertiger-ops`
//! with zero async runtime overhead and protocol support across `2024-11-05`..`2026-07-28`.

#[cfg(test)]
mod tests;

use std::io::{BufRead, Write};

use papertiger_core::{OutputFormat, Priority, PtError, PtResult, TaskKind, parse_task_selector};
use papertiger_ops::{
    AppContext, ClaimFilter, Command, ListStatusFilter, NewTask, SearchQuery, execute,
    render_outcome,
};
use serde_json::{Value, json};

pub const SUPPORTED_PROTOCOLS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

/// Run the synchronous newline-delimited JSON-RPC 2.0 loop until EOF.
pub fn run_stdio(
    ctx: &AppContext,
    mut input: impl BufRead,
    mut output: impl Write,
) -> PtResult<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = input.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(reply) = handle_raw_message(ctx, trimmed) {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}

/// Handle one JSON-RPC 2.0 request line. Returns `None` for notifications (no `id`).
pub fn handle_raw_message(ctx: &AppContext, raw: &str) -> Option<String> {
    let msg: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            return Some(
                json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                })
                .to_string(),
            );
        }
    };

    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    // JSON-RPC notifications omit `id` and expect no reply
    let req_id = id?;

    let result = match method {
        "initialize" => Ok(handle_initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(handle_tools_list()),
        "tools/call" => Ok(handle_tools_call(ctx, &params)),
        "resources/list" => Ok(handle_resources_list()),
        "resources/templates/list" => Ok(handle_resource_templates_list()),
        "resources/read" => handle_resources_read(ctx, &params),
        other => Err((-32601, format!("method not found: {other}"))),
    };

    let response = match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": req_id, "result": res }),
        Err((code, message)) => {
            json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": code, "message": message } })
        }
    };
    Some(response.to_string())
}

fn handle_initialize(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(SUPPORTED_PROTOCOLS[0]);
    let version = if SUPPORTED_PROTOCOLS.contains(&requested) {
        requested
    } else {
        SUPPORTED_PROTOCOLS[0]
    };
    json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false }
        },
        "serverInfo": {
            "name": "papertiger",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn sync_properties() -> Value {
    let mut props = json!({"action":{"type":"string","enum":["sync","conflicts","intake","swoop","public","share","resolve","public-brief"],"default":"sync"},"state":{"type":"string","enum":["open","closed","all"]},"required":{"type":"array","items":{"type":"string"}}});
    for (ty, keys) in [
        (
            "string",
            "id ref base branch policy conflict_id resolution rev repo issue attach parent plan kind confirm since operation",
        ),
        (
            "boolean",
            "refresh patch_only revoke dry_run recover create scan adopt_plain apply",
        ),
        ("object", "instructions value fields snapshot"),
    ] {
        for key in keys.split_whitespace() {
            props[key] = json!({"type":ty});
        }
    }
    props
}

fn handle_tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "pt_orient",
                "description": "Answer-first session orientation: active plans, in-progress work, ready frontier, open conflicts.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "plan": { "type": "string", "description": "Optional plan slug filter" },
                        "limit": { "type": "integer", "description": "Max ready tasks (default 8)" }
                    }
                }
            },
            {
                "name": "pt_inbox",
                "description": "Attention-routed triage board across needs_you, conflicts, ready_to_review, running, ready, waiting.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "plan": { "type": "string" },
                        "limit": { "type": "integer" }
                    }
                }
            },
            {
                "name": "pt_find",
                "description": "Hybrid exact + dual-FTS5 + typo-tolerant search across tasks, identifiers, commits, and notes.",
                "inputSchema": {
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string" },
                        "plan": { "type": "string" },
                        "status": { "type": "string" },
                        "near": { "type": "string", "description": "Task handle for graph-proximity ranking boost" },
                        "events": { "type": "boolean", "description": "Include event notes in FTS search" },
                        "limit": { "type": "integer" },
                        "offset": { "type": "integer" }
                    }
                }
            },
            {
                "name": "pt_inspect",
                "description": "Inspect one task in detail (`mode=show`) or get a strictly subtree-bounded brief (`mode=brief`).",
                "inputSchema": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": { "type": "string", "description": "Task handle (e.g. F-441) or sequence number" },
                        "mode": { "type": "string", "enum": ["show", "brief"] },
                        "limit": { "type": "integer" }
                    }
                }
            },
            {
                "name": "pt_claim",
                "description": "Atomically claim a specific task (`id`) or the highest-leverage ready unclaimed task (`next=true`).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "next": { "type": "boolean" },
                        "plan": { "type": "string" },
                        "parent": { "type": "string" },
                        "ttl_seconds": { "type": "integer" },
                        "force": { "type": "boolean" }
                    }
                }
            },
            {
                "name": "pt_create",
                "description": "Create a new task under a plan or parent.",
                "inputSchema": {
                    "type": "object",
                    "required": ["title"],
                    "properties": {
                        "title": { "type": "string" },
                        "kind": { "type": "string" },
                        "plan": { "type": "string" },
                        "parent": { "type": "string" },
                        "priority": { "type": "string", "enum": ["now", "next", "later"] },
                        "intent": { "type": "string" },
                        "tags": { "type": "array", "items": { "type": "string" } },
                        "needs": { "type": "array", "items": { "type": "string" } },
                        "request_id": { "type": "string" }
                    }
                }
            },
            {
                "name": "pt_note",
                "description": "Record a durable progress or decision note on a task.",
                "inputSchema": {
                    "type": "object",
                    "required": ["id", "text"],
                    "properties": {
                        "id": { "type": "string" },
                        "text": { "type": "string" }
                    }
                }
            },
            {
                "name": "pt_finish",
                "description": "Complete an in-progress task with a required outcome summary and optional Git commits.",
                "inputSchema": {
                    "type": "object",
                    "required": ["id", "result"],
                    "properties": {
                        "id": { "type": "string" },
                        "result": { "type": "string" },
                        "commits": { "type": "array", "items": { "type": "string" } },
                        "expected_revision": { "type": "integer" },
                        "request_id": { "type": "string" }
                    }
                }
            },
            {
                "name": "pt_sync",
                "description": "Pull GitHub observations only (default) or list local conflicts. Swoop scans PRs read-only. Intake observes issues; confirm a single preview to admit. Local recover revokes approvals; Public edits stay local. Share previews via GET; confirmation queues only. Explicit sync with apply:true and confirm:PLAN_SHA256 delivers just that approval. Recover an uncertain create via intake with attach and operation, then confirm the snapshot.",
                "inputSchema": {
                    "type": "object",
                    "properties": sync_properties(),"additionalProperties":false
                }
            }
        ]
    })
}

fn handle_tools_call(ctx: &AppContext, params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let res = dispatch_tool(ctx, name, &args);
    match res {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }),
        Err(err) => json!({
            "content": [{ "type": "text", "text": format!("error [{}]: {err}", err.code.as_str()) }],
            "isError": true
        }),
    }
}

fn dispatch_tool(ctx: &AppContext, name: &str, args: &Value) -> PtResult<String> {
    let cmd = match name {
        "pt_orient" => Command::Orient {
            plan: str_arg(args, "plan"),
            limit: u64_arg(args, "limit").unwrap_or(8) as usize,
        },
        "pt_inbox" => Command::Inbox {
            plan: str_arg(args, "plan"),
            limit: u64_arg(args, "limit").unwrap_or(8) as usize,
        },
        "pt_find" => {
            let query = str_arg(args, "query")
                .ok_or_else(|| PtError::invalid("pt_find requires 'query'"))?;
            let status = match str_arg(args, "status") {
                Some(s) => Some(ListStatusFilter::parse(&s)?),
                None => None,
            };
            let near_seq = match str_arg(args, "near") {
                Some(n) => Some(parse_task_selector(&n)?),
                None => None,
            };
            Command::Find(SearchQuery {
                text: query,
                plan: str_arg(args, "plan"),
                status,
                kind: None,
                near_seq,
                include_events: bool_arg(args, "events").unwrap_or(true),
                limit: u64_arg(args, "limit").unwrap_or(15) as usize,
                offset: u64_arg(args, "offset").unwrap_or(0) as usize,
            })
        }
        "pt_inspect" => {
            let id =
                str_arg(args, "id").ok_or_else(|| PtError::invalid("pt_inspect requires 'id'"))?;
            let seq = parse_task_selector(&id)?;
            let mode = str_arg(args, "mode").unwrap_or_else(|| "show".into());
            let limit = u64_arg(args, "limit").unwrap_or(10) as usize;
            if mode == "brief" {
                Command::Brief { seq, limit }
            } else {
                Command::Show { seq, events: limit }
            }
        }
        "pt_claim" => {
            if let Some(id) = str_arg(args, "id") {
                let seq = parse_task_selector(&id)?;
                Command::TaskStart {
                    seq,
                    ttl_seconds: u64_arg(args, "ttl_seconds"),
                    force: bool_arg(args, "force").unwrap_or(false),
                }
            } else {
                let parent_seq = match str_arg(args, "parent") {
                    Some(p) => Some(parse_task_selector(&p)?),
                    None => None,
                };
                Command::TaskClaimNext(ClaimFilter {
                    plan: str_arg(args, "plan"),
                    parent_seq,
                    kind: None,
                    tag: None,
                    ttl_seconds: u64_arg(args, "ttl_seconds").unwrap_or(1800),
                })
            }
        }
        "pt_create" => {
            let title = str_arg(args, "title")
                .ok_or_else(|| PtError::invalid("pt_create requires 'title'"))?;
            let kind = match str_arg(args, "kind") {
                Some(k) => TaskKind::parse_assignable(&k)?,
                None => TaskKind::Change,
            };
            let priority = match str_arg(args, "priority") {
                Some(p) => Priority::parse(&p)?,
                None => Priority::Next,
            };
            let parent_seq = match str_arg(args, "parent") {
                Some(p) => Some(parse_task_selector(&p)?),
                None => None,
            };
            let tags = str_list_arg(args, "tags");
            let mut needs_seqs = Vec::new();
            for n in str_list_arg(args, "needs") {
                needs_seqs.push(parse_task_selector(&n)?);
            }
            Command::TaskAdd(NewTask {
                plan: str_arg(args, "plan"),
                parent_seq,
                title,
                intent: str_arg(args, "intent").unwrap_or_default(),
                kind,
                priority,
                tags,
                needs_seqs,
                request_id: str_arg(args, "request_id"),
            })
        }
        "pt_note" => {
            let id =
                str_arg(args, "id").ok_or_else(|| PtError::invalid("pt_note requires 'id'"))?;
            let text =
                str_arg(args, "text").ok_or_else(|| PtError::invalid("pt_note requires 'text'"))?;
            Command::TaskNote {
                seq: parse_task_selector(&id)?,
                text,
            }
        }
        "pt_finish" => {
            let id =
                str_arg(args, "id").ok_or_else(|| PtError::invalid("pt_finish requires 'id'"))?;
            let result = str_arg(args, "result")
                .ok_or_else(|| PtError::invalid("pt_finish requires 'result'"))?;
            Command::TaskFinish {
                seq: parse_task_selector(&id)?,
                result,
                commit_specs: str_list_arg(args, "commits"),
                repo: None,
                expected_revision: u64_arg(args, "expected_revision").map(|v| v as i64),
                request_id: str_arg(args, "request_id"),
            }
        }
        "pt_sync" => sync_command(args)?,
        other => {
            return Err(PtError::invalid(format!("unknown MCP tool '{other}'")));
        }
    };

    let outcome = execute(ctx, cmd)?;
    Ok(render_outcome(&outcome, OutputFormat::Agent))
}

fn handle_resources_list() -> Value {
    json!({
        "resources": [
            {
                "uri": "papertiger://orient",
                "name": "Session Orientation",
                "description": "Compact active plans, running tasks, ready frontier, and conflict counts",
                "mimeType": "text/plain"
            },
            {
                "uri": "papertiger://inbox",
                "name": "Attention Inbox",
                "description": "Triage buckets across needs_you, conflicts, review, running, ready, waiting",
                "mimeType": "text/plain"
            }
        ]
    })
}

fn handle_resource_templates_list() -> Value {
    json!({
        "resourceTemplates": [
            {
                "uriTemplate": "papertiger://task/{id}",
                "name": "Task Detail",
                "description": "Detailed task state, dependencies, gates, commits, and latest note",
                "mimeType": "text/plain"
            },
            {
                "uriTemplate": "papertiger://task/{id}/brief",
                "name": "Subtree Brief",
                "description": "Strictly subtree-bounded context brief for a goal or feature",
                "mimeType": "text/plain"
            }
        ]
    })
}

fn handle_resources_read(ctx: &AppContext, params: &Value) -> Result<Value, (i32, String)> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or_else(|| (-32602, "missing resource uri".to_owned()))?;

    let cmd = if uri == "papertiger://orient" {
        Command::Orient {
            plan: None,
            limit: 8,
        }
    } else if uri == "papertiger://inbox" {
        Command::Inbox {
            plan: None,
            limit: 8,
        }
    } else if let Some(rest) = uri.strip_prefix("papertiger://task/") {
        if let Some(id_part) = rest.strip_suffix("/brief") {
            let seq = parse_task_selector(id_part).map_err(|e| (-32602, e.message))?;
            Command::Brief { seq, limit: 10 }
        } else {
            let seq = parse_task_selector(rest).map_err(|e| (-32602, e.message))?;
            Command::Show { seq, events: 8 }
        }
    } else {
        return Err((-32602, format!("unknown resource uri '{uri}'")));
    };

    let outcome = execute(ctx, cmd).map_err(|e| (-32000, e.to_string()))?;
    let text = render_outcome(&outcome, OutputFormat::Agent);
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": "text/plain",
            "text": text
        }]
    }))
}

fn str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn str_list_arg(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn sync_command(args: &Value) -> PtResult<Command> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        #[serde(default)]
        action: Action,
        repo: Option<String>,
        id: Option<String>,
        #[serde(rename = "ref")]
        branch: Option<String>,
        base: Option<String>,
        #[serde(rename = "branch")]
        work_branch: Option<String>,
        patch_only: Option<bool>,
        policy: Option<papertiger_core::WorkerPolicy>,
        instructions: Option<papertiger_core::WorkerInstructions>,
        refresh: Option<bool>,
        conflict_id: Option<String>,
        resolution: Option<String>,
        value: Option<Value>,
        fields: Option<papertiger_core::PublicEdit>,
        revoke: Option<bool>,
        rev: Option<String>,
        dry_run: Option<bool>,
        recover: Option<bool>,
        apply: Option<bool>,
        operation: Option<String>,
        issue: Option<String>,
        attach: Option<String>,
        parent: Option<String>,
        plan: Option<String>,
        kind: Option<String>,
        create: Option<bool>,
        scan: Option<bool>,
        state: Option<String>,
        confirm: Option<String>,
        adopt_plain: Option<bool>,
        since: Option<String>,
        required: Option<Vec<String>>,
        snapshot: Option<Value>,
    }
    #[derive(Default, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Action {
        #[default]
        Sync,
        Conflicts,
        Intake,
        Swoop,
        Public,
        Share,
        Resolve,
        #[serde(rename = "public-brief")]
        PublicBrief,
    }
    let bad = || PtError::invalid("invalid or unexpected pt_sync arguments");
    let map = args.as_object().ok_or_else(bad)?;
    if map.values().any(Value::is_null) {
        return Err(bad());
    }
    let a: Args = serde_json::from_value(args.clone()).map_err(|_| bad())?;
    match a.action {
        Action::PublicBrief
            if a.refresh == Some(true)
                && map.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "action"
                            | "id"
                            | "repo"
                            | "ref"
                            | "base"
                            | "branch"
                            | "patch_only"
                            | "policy"
                            | "instructions"
                            | "refresh"
                    )
                }) =>
        {
            let mut instructions = a.instructions.unwrap_or_default();
            if let Some(wb) = a.work_branch {
                papertiger_core::validate_branch(&wb)?;
                instructions.branch = Some(wb);
            }
            if a.patch_only == Some(true) {
                instructions.allow_draft = Some(false);
            }
            if let Some(p) = a.policy {
                instructions.policy = Some(p);
            }
            if let Some(ref b) = a.branch {
                instructions.validate(b)?;
            }
            Ok(Command::PublicBrief(Box::new(
                papertiger_core::BriefRequest {
                    seq: parse_task_selector(&a.id.ok_or_else(bad)?)?,
                    repo: a.repo,
                    base: a.base,
                    branch: a.branch,
                    instructions,
                    refresh: true,
                },
            )))
        }
        Action::Resolve
            if map.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "action" | "conflict_id" | "resolution" | "rev" | "value"
                )
            }) =>
        {
            Ok(Command::ResolveConflict(Box::new(
                papertiger_core::ResolveRequest::parse(
                    a.conflict_id.ok_or_else(bad)?,
                    a.rev.ok_or_else(bad)?,
                    &a.resolution.ok_or_else(bad)?,
                    a.value,
                )?,
            )))
        }
        Action::Share
            if map.keys().all(|k| {
                matches!(k.as_str(), "action" | "id" | "repo" | "dry_run" | "confirm")
            }) =>
        {
            if a.dry_run.is_some() && a.confirm.is_some() {
                return Err(bad());
            }
            Ok(Command::Share {
                seq: parse_task_selector(&a.id.ok_or_else(bad)?)?,
                repo: a.repo,
                confirm: a
                    .confirm
                    .as_deref()
                    .map(papertiger_core::validate_sha256)
                    .transpose()?,
                issue_format: papertiger_core::IssueFormat::Plain,
            })
        }
        Action::Public
            if map
                .keys()
                .all(|k| matches!(k.as_str(), "action" | "id" | "fields" | "rev" | "revoke")) =>
        {
            let mut e = a.fields.unwrap_or_default();
            if e.revoke || e.rev.is_some() {
                return Err(bad());
            }
            e.revoke = a.revoke.unwrap_or(false);
            e.rev = a.rev;
            Ok(Command::Public {
                seq: parse_task_selector(&a.id.ok_or_else(bad)?)?,
                edit: (e != Default::default()).then(|| Box::new(e)),
            })
        }
        Action::Conflicts if map.keys().all(|k| k == "action") => Ok(Command::Conflicts {
            include_resolved: false,
        }),
        Action::Sync
            if map.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "action" | "repo" | "recover" | "apply" | "confirm"
                )
            }) =>
        {
            if a.recover == Some(true) {
                if a.repo.is_some() || a.apply.is_some() || a.confirm.is_some() {
                    return Err(bad());
                }
                Ok(Command::RecoverSync)
            } else {
                if a.apply.is_some() && (a.recover.is_some() || !map.contains_key("action")) {
                    return Err(bad());
                }
                Command::github_sync(a.repo, a.apply.unwrap_or(false), a.confirm)
            }
        }
        Action::Swoop
            if map.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "action" | "repo" | "since" | "required" | "snapshot"
                )
            }) =>
        {
            let req = papertiger_ops::SwoopRequest {
                repo: a.repo.ok_or_else(bad)?,
                since: a.since,
                required: a.required.unwrap_or_default(),
                snapshot: a.snapshot,
            };
            req.validate()?;
            Ok(Command::Swoop(Box::new(req)))
        }
        Action::Intake
            if map.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "action"
                        | "repo"
                        | "issue"
                        | "attach"
                        | "parent"
                        | "plan"
                        | "kind"
                        | "create"
                        | "scan"
                        | "state"
                        | "confirm"
                        | "adopt_plain"
                        | "operation"
                )
            }) =>
        {
            let req = papertiger_ops::IntakeRequest {
                repo: a.repo,
                issue: a.issue,
                scan: a.scan.unwrap_or(false),
                state: a.state,
                create: a.create.unwrap_or(false),
                plan: a.plan,
                kind: a
                    .kind
                    .as_deref()
                    .map(TaskKind::parse_assignable)
                    .transpose()?,
                parent: a.parent.as_deref().map(parse_task_selector).transpose()?,
                attach: a.attach.as_deref().map(parse_task_selector).transpose()?,
                confirm: a.confirm,
                adopt_plain: a.adopt_plain.unwrap_or(false),
                operation: a.operation,
            };
            req.validate()?;
            Ok(Command::Intake(Box::new(req)))
        }
        _ => Err(bad()),
    }
}
