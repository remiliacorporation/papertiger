//! Owned table-driven CLI argument parser — zero `clap`, zero 16 MiB stack-overflow workarounds,
//! and explicit fail-closed refusals naming the exact corrective command.

use std::io::Read as _;
use std::path::PathBuf;

use papertiger_core::{
    EvidenceAuthority, EvidenceOutcome, GateKind, OutputFormat, PlanStatus, Priority, PtError,
    PtResult, ReferenceKind, TaskKind, parse_task_selector,
};
use papertiger_ops::{
    ClaimFilter, Command, DecomposeNode, ListFilter, ListStatusFilter, LogFilter, NewPlan, NewTask,
    SearchQuery, SessionOverrides, TaskEdit, VERBS, find_verb,
};

#[derive(Debug)]
pub struct ParsedCli {
    pub format: OutputFormat,
    pub db: Option<PathBuf>,
    pub project_root: Option<PathBuf>,
    pub session_overrides: SessionOverrides,
    pub action: CliAction,
}

#[derive(Debug)]
pub enum CliAction {
    Version,
    Help(String),
    Ops(Command),
    Mcp,
    HookSessionStart {
        target: String,
    },
    Install {
        check: bool,
        skip_plugin: bool,
        home_override: Option<PathBuf>,
    },
}

struct Cursor<'a> {
    args: &'a [String],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(args: &'a [String]) -> Self {
        Self { args, pos: 0 }
    }
    fn peek(&self) -> Option<&'a str> {
        self.args.get(self.pos).map(String::as_str)
    }
    fn next(&mut self) -> Option<&'a str> {
        let s = self.args.get(self.pos).map(String::as_str)?;
        self.pos += 1;
        Some(s)
    }
}

/// Split `--flag=value` into `("--flag", Some("value"))` while keeping `--flag` as `("--flag", None)`.
fn split_flag(token: &str) -> (&str, Option<&str>) {
    if token.starts_with("--")
        && let Some((k, v)) = token.split_once('=')
    {
        return (k, Some(v));
    }
    (token, None)
}

fn take_val<'a>(flag: &str, inline: Option<&'a str>, cur: &mut Cursor<'a>) -> PtResult<&'a str> {
    if let Some(v) = inline {
        return Ok(v);
    }
    cur.next()
        .ok_or_else(|| PtError::invalid(format!("flag '{flag}' requires a value")))
}

fn parse_usize(flag: &str, raw: &str) -> PtResult<usize> {
    raw.parse::<usize>().map_err(|_| {
        PtError::invalid(format!(
            "flag '{flag}' expects a non-negative integer, got '{raw}'"
        ))
    })
}

fn parse_u64(flag: &str, raw: &str) -> PtResult<u64> {
    raw.parse::<u64>().map_err(|_| {
        PtError::invalid(format!(
            "flag '{flag}' expects a non-negative integer, got '{raw}'"
        ))
    })
}

fn parse_i64(flag: &str, raw: &str) -> PtResult<i64> {
    raw.parse::<i64>()
        .map_err(|_| PtError::invalid(format!("flag '{flag}' expects an integer, got '{raw}'")))
}

pub fn parse_args(raw: &[String]) -> PtResult<ParsedCli> {
    let mut format = OutputFormat::Human;
    let mut db: Option<PathBuf> = None;
    let mut project_root: Option<PathBuf> = None;
    let mut session_overrides = SessionOverrides::default();
    let mut rest = Vec::with_capacity(raw.len());
    let mut after_double_dash = false;

    // Extract global flags from anywhere in argv so `papertiger orient --json` and `papertiger --json orient` both work!
    let mut i = 0usize;
    while i < raw.len() {
        let tok = raw[i].as_str();
        if after_double_dash {
            rest.push(raw[i].clone());
            i += 1;
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            rest.push(raw[i].clone());
            i += 1;
            continue;
        }
        let (flag, inline) = split_flag(tok);
        match flag {
            "--json" => {
                format = OutputFormat::Json;
                i += 1;
            }
            "--compact" | "--agent" => {
                format = OutputFormat::Agent;
                i += 1;
            }
            "--format" | "-f" => {
                let val = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        raw.get(i).map(String::as_str).ok_or_else(|| {
                            PtError::invalid("flag '--format' requires human, agent, or json")
                        })?
                    }
                };
                format = OutputFormat::parse(val)?;
                i += 1;
            }
            "--db" => {
                let val = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        raw.get(i)
                            .map(String::as_str)
                            .ok_or_else(|| PtError::invalid("flag '--db' requires a path"))?
                    }
                };
                db = Some(PathBuf::from(val));
                i += 1;
            }
            "--project-root" | "-C" => {
                let val = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        raw.get(i).map(String::as_str).ok_or_else(|| {
                            PtError::invalid("flag '--project-root' requires a directory path")
                        })?
                    }
                };
                project_root = Some(PathBuf::from(val));
                i += 1;
            }
            "--actor" => {
                let val = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        raw.get(i)
                            .map(String::as_str)
                            .ok_or_else(|| PtError::invalid("flag '--actor' requires a value"))?
                    }
                };
                session_overrides.actor = Some(val.to_owned());
                i += 1;
            }
            "--model" => {
                let val = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        raw.get(i)
                            .map(String::as_str)
                            .ok_or_else(|| PtError::invalid("flag '--model' requires a value"))?
                    }
                };
                session_overrides.model = Some(val.to_owned());
                i += 1;
            }
            "--session" => {
                let val = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        raw.get(i)
                            .map(String::as_str)
                            .ok_or_else(|| PtError::invalid("flag '--session' requires a value"))?
                    }
                };
                session_overrides.session_key = Some(val.to_owned());
                i += 1;
            }
            _ => {
                rest.push(raw[i].clone());
                i += 1;
            }
        }
    }

    if rest.is_empty() {
        return Ok(ParsedCli {
            format,
            db,
            project_root,
            session_overrides,
            action: CliAction::Help(render_top_help()),
        });
    }

    let first = rest[0].as_str();
    if matches!(first, "--version" | "-V" | "version") {
        return Ok(ParsedCli {
            format,
            db,
            project_root,
            session_overrides,
            action: CliAction::Version,
        });
    }
    if matches!(first, "--help" | "-h") {
        return Ok(ParsedCli {
            format,
            db,
            project_root,
            session_overrides,
            action: CliAction::Help(render_top_help()),
        });
    }

    // Per-verb `--help` / `-h`
    if rest.len() >= 2 && matches!(rest[1].as_str(), "--help" | "-h") {
        return Ok(ParsedCli {
            format,
            db,
            project_root,
            session_overrides,
            action: CliAction::Help(render_verb_help(first)?),
        });
    }

    let mut cur = Cursor::new(&rest[1..]);
    let action = match first {
        "init" => parse_init(&mut cur)?,
        "orient" | "status" => parse_orient(&mut cur)?,
        "inbox" | "triage" => parse_inbox(&mut cur)?,
        "focus" | "next" => parse_focus(&mut cur)?,
        "find" | "search" => parse_find(&mut cur)?,
        "show" | "inspect" => parse_show(&mut cur)?,
        "brief" => parse_brief(&mut cur)?,
        "list" | "ls" => parse_list(&mut cur)?,
        "tree" => parse_tree(&mut cur)?,
        "log" => parse_log(&mut cur)?,
        "stats" => parse_stats(&mut cur)?,
        "new" | "add" => parse_new(&mut cur)?,
        "decompose" => parse_decompose(&mut cur)?,
        "claim" => parse_claim(&mut cur)?,
        "start" => parse_start(&mut cur)?,
        "note" => parse_note(&mut cur)?,
        "edit" => parse_edit(&mut cur)?,
        "finish" | "done" => parse_finish(&mut cur)?,
        "record" => parse_record(&mut cur)?,
        "reopen" => parse_reopen(&mut cur)?,
        "retire" => parse_retire(&mut cur)?,
        "reject" => parse_reject(&mut cur)?,
        "dep" => parse_dep(&mut cur)?,
        "gate" => parse_gate(&mut cur)?,
        "commit" => parse_commit(&mut cur)?,
        "reference" | "ref" => parse_reference(&mut cur)?,
        "evidence" => parse_evidence(&mut cur)?,
        "public" => parse_public(&mut cur)?,
        "share" => parse_share(&mut cur)?,
        "swoop" => parse_swoop(&mut cur)?,
        "intake" => parse_intake(&mut cur)?,
        "sync" => parse_sync(&mut cur)?,
        "conflicts" => parse_conflicts(&mut cur)?,
        "resolve" => parse_resolve(&mut cur)?,
        "public-brief" => parse_public_brief(&mut cur)?,
        "plan" => parse_plan(&mut cur)?,
        "route" => parse_route(&mut cur)?,
        "audit" => parse_audit(&mut cur)?,
        "backup" => parse_backup(&mut cur)?,
        "export" => parse_export(&mut cur)?,
        "import" => parse_import(&mut cur)?,
        "repair-guards" => parse_repair_guards(&mut cur)?,
        "history" => parse_history(&mut cur)?,
        "commands" | "help" => {
            let words = rest[1..].to_vec();
            CliAction::Ops(Command::Commands { words })
        }
        "schema" => {
            let verb = cur.next().map(str::to_owned);
            CliAction::Ops(Command::Schema { verb })
        }
        "mcp" => CliAction::Mcp,
        "hook" => parse_hook(&mut cur)?,
        "install" => parse_install(&mut cur)?,
        other => {
            let suggestions: Vec<&str> = papertiger_ops::search_verbs(&[other.to_owned()])
                .into_iter()
                .take(4)
                .map(|v| v.name)
                .collect();
            let hint = if suggestions.is_empty() {
                "run `papertiger commands` to list all commands".to_owned()
            } else {
                format!(
                    "did you mean: {}? Run `papertiger commands` to search",
                    suggestions.join(", ")
                )
            };
            return Err(PtError::invalid(format!("unknown command '{other}'")).with_hint(hint));
        }
    };

    Ok(ParsedCli {
        format,
        db,
        project_root,
        session_overrides,
        action,
    })
}

fn render_top_help() -> String {
    let mut s = format!(
        "papertiger {} — local-first SQLite task planner & zero-lock-in GitHub sync\n\n\
         USAGE:\n  papertiger [GLOBAL FLAGS] <command> [args...]\n\n\
         GLOBAL FLAGS:\n  --format <human|agent|json> | --json | --compact\n  \
         --db <path> | --project-root <dir> | -C <dir>\n  \
         --actor <name> | --model <id> | --session <key>\n\n\
         KEY COMMANDS:\n",
        env!("CARGO_PKG_VERSION")
    );
    for v in VERBS {
        s.push_str(&format!("  {:<14} {}\n", v.name, v.summary));
    }
    s.push_str(
        "\nRun `papertiger commands <words>` or `papertiger <command> --help` for details.\n",
    );
    s
}

fn render_verb_help(name: &str) -> PtResult<String> {
    let v = find_verb(name).ok_or_else(|| {
        PtError::invalid(format!("unknown command '{name}'"))
            .with_hint("run `papertiger commands` to search commands")
    })?;
    Ok(format!(
        "{} — {}\n\nUsage:\n  {}\n\nExample:\n  {}\n",
        v.name, v.summary, v.usage, v.example
    ))
}

fn parse_orient(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut plan = None;
    let mut limit = 8usize;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => plan = Some(take_val(f, val, cur)?.to_owned()),
            "--limit" | "-n" => limit = parse_usize(f, take_val(f, val, cur)?)?,
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for orient"
                )));
            }
        }
    }
    Ok(CliAction::Ops(Command::Orient { plan, limit }))
}

fn parse_inbox(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut plan = None;
    let mut limit = 8usize;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => plan = Some(take_val(f, val, cur)?.to_owned()),
            "--limit" | "-n" => limit = parse_usize(f, take_val(f, val, cur)?)?,
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for inbox"
                )));
            }
        }
    }
    Ok(CliAction::Ops(Command::Inbox { plan, limit }))
}

fn parse_focus(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut plan = None;
    let mut limit = 10usize;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => plan = Some(take_val(f, val, cur)?.to_owned()),
            "--limit" | "-n" => limit = parse_usize(f, take_val(f, val, cur)?)?,
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for focus"
                )));
            }
        }
    }
    Ok(CliAction::Ops(Command::Focus { plan, limit }))
}

fn parse_find(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut query = SearchQuery {
        include_events: true,
        limit: 20,
        ..Default::default()
    };
    let mut terms = Vec::new();
    while let Some(tok) = cur.next() {
        if tok == "--" {
            while let Some(t) = cur.next() {
                terms.push(t.to_owned());
            }
            break;
        }
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => query.plan = Some(take_val(f, val, cur)?.to_owned()),
            "--status" => query.status = Some(ListStatusFilter::parse(take_val(f, val, cur)?)?),
            "--kind" | "-k" => query.kind = Some(TaskKind::parse_any(take_val(f, val, cur)?)?),
            "--near" => query.near_seq = Some(parse_task_selector(take_val(f, val, cur)?)?),
            "--events" => query.include_events = true,
            "--no-events" => query.include_events = false,
            "--limit" | "-n" => query.limit = parse_usize(f, take_val(f, val, cur)?)?,
            "--offset" => query.offset = parse_usize(f, take_val(f, val, cur)?)?,
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!("unknown flag '{other}' for find")));
            }
            word => terms.push(word.to_owned()),
        }
    }
    query.text = terms.join(" ");
    if query.text.trim().is_empty() {
        return Err(PtError::invalid("find requires a search query")
            .with_hint("run `papertiger find \"<query>\"`"));
    }
    Ok(CliAction::Ops(Command::Find(query)))
}

fn parse_show(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut events = 10usize;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--events" | "--limit" | "-n" => events = parse_usize(f, take_val(f, val, cur)?)?,
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!("unknown flag '{other}' for show")));
            }
            id => {
                if seq.is_some() {
                    return Err(PtError::invalid(format!(
                        "unexpected extra argument '{id}' for show"
                    )));
                }
                seq = Some(parse_task_selector(id)?);
            }
        }
    }
    let seq = seq.ok_or_else(|| PtError::invalid("show requires a task handle (e.g. F-441)"))?;
    Ok(CliAction::Ops(Command::Show { seq, events }))
}

fn parse_brief(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut limit = 10usize;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--limit" | "-n" => limit = parse_usize(f, take_val(f, val, cur)?)?,
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for brief"
                )));
            }
            id => seq = Some(parse_task_selector(id)?),
        }
    }
    let seq = seq.ok_or_else(|| PtError::invalid("brief requires a task handle (e.g. G-447)"))?;
    Ok(CliAction::Ops(Command::Brief { seq, limit }))
}

fn parse_list(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut filter = ListFilter {
        limit: 50,
        ..Default::default()
    };
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => filter.plan = Some(take_val(f, val, cur)?.to_owned()),
            "--all-plans" => filter.all_plans = true,
            "--status" => filter.status = Some(ListStatusFilter::parse(take_val(f, val, cur)?)?),
            "--kind" | "-k" => filter.kind = Some(TaskKind::parse_any(take_val(f, val, cur)?)?),
            "--priority" | "-p" => filter.priority = Some(Priority::parse(take_val(f, val, cur)?)?),
            "--tag" => filter.tag = Some(take_val(f, val, cur)?.to_owned()),
            "--parent" => filter.parent_seq = Some(parse_task_selector(take_val(f, val, cur)?)?),
            "--ready" => filter.ready_only = true,
            "--limit" | "-n" => filter.limit = parse_usize(f, take_val(f, val, cur)?)?,
            "--offset" | "--after-cursor" => {
                filter.offset = parse_usize(f, take_val(f, val, cur)?)?
            }
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for list"
                )));
            }
        }
    }
    Ok(CliAction::Ops(Command::List(filter)))
}

fn parse_tree(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut plan = None;
    let mut root_seq = None;
    let mut include_closed = false;
    let mut depth = 8usize;
    let mut limit = 120usize;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => plan = Some(take_val(f, val, cur)?.to_owned()),
            "--all" => include_closed = true,
            "--depth" => depth = parse_usize(f, take_val(f, val, cur)?)?,
            "--limit" | "-n" => limit = parse_usize(f, take_val(f, val, cur)?)?,
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!("unknown flag '{other}' for tree")));
            }
            id => root_seq = Some(parse_task_selector(id)?),
        }
    }
    Ok(CliAction::Ops(Command::Tree {
        plan,
        root_seq,
        include_closed,
        depth,
        limit,
    }))
}

fn parse_log(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut filter = LogFilter {
        limit: 30,
        ..Default::default()
    };
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => filter.plan = Some(take_val(f, val, cur)?.to_owned()),
            "--kind" => filter.kind = Some(take_val(f, val, cur)?.to_owned()),
            "--before" => filter.before_event_id = Some(parse_i64(f, take_val(f, val, cur)?)?),
            "--since" => filter.since_event_id = Some(parse_i64(f, take_val(f, val, cur)?)?),
            "--limit" | "-n" => filter.limit = parse_usize(f, take_val(f, val, cur)?)?,
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!("unknown flag '{other}' for log")));
            }
            id => filter.task_seq = Some(parse_task_selector(id)?),
        }
    }
    Ok(CliAction::Ops(Command::Log(filter)))
}

fn parse_stats(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut by_model = false;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--by" => {
                let target = take_val(f, val, cur)?;
                if target == "model" || target == "models" {
                    by_model = true;
                } else {
                    return Err(PtError::invalid(format!(
                        "unsupported --by '{target}'; use `--by model`"
                    )));
                }
            }
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for stats"
                )));
            }
        }
    }
    Ok(CliAction::Ops(Command::Stats { by_model }))
}

fn read_text_source(path_or_dash: &str) -> PtResult<String> {
    if path_or_dash == "-" {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        Ok(buf)
    } else {
        Ok(std::fs::read_to_string(path_or_dash)?)
    }
}

fn parse_new(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut plan = None;
    let mut parent_seq = None;
    let mut intent = String::new();
    let mut kind = TaskKind::Change;
    let mut priority = Priority::Next;
    let mut tags = Vec::new();
    let mut needs_seqs = Vec::new();
    let mut request_id = None;
    let mut start_now = false;
    let mut title_parts = Vec::new();

    while let Some(tok) = cur.next() {
        if tok == "--" {
            while let Some(t) = cur.next() {
                title_parts.push(t.to_owned());
            }
            break;
        }
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => plan = Some(take_val(f, val, cur)?.to_owned()),
            "--parent" => parent_seq = Some(parse_task_selector(take_val(f, val, cur)?)?),
            "--kind" | "-k" => kind = TaskKind::parse_assignable(take_val(f, val, cur)?)?,
            "--priority" | "-p" => priority = Priority::parse(take_val(f, val, cur)?)?,
            "--intent" | "--why" => {
                let v = take_val(f, val, cur)?;
                if intent.is_empty() {
                    intent = v.to_owned();
                }
            }
            "--intent-file" => intent = read_text_source(take_val(f, val, cur)?)?,
            "--start" => start_now = true,
            "--tag" | "-t" => tags.push(take_val(f, val, cur)?.to_owned()),
            "--needs" | "--dep" => needs_seqs.push(parse_task_selector(take_val(f, val, cur)?)?),
            "--request-id" => request_id = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!("unknown flag '{other}' for new")));
            }
            word => title_parts.push(word.to_owned()),
        }
    }

    let title = title_parts.join(" ");
    if title.trim().is_empty() {
        return Err(PtError::invalid("new requires a task title")
            .with_hint("run `papertiger new \"<title>\" --kind feature`"));
    }
    let task = NewTask {
        plan,
        parent_seq,
        title,
        intent,
        kind,
        priority,
        tags,
        needs_seqs,
        request_id,
    };
    if start_now {
        Ok(CliAction::Ops(Command::TaskAddAndStart(task)))
    } else {
        Ok(CliAction::Ops(Command::TaskAdd(task)))
    }
}

fn parse_decompose(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut plan = None;
    let mut parent_seq = None;
    let mut file_spec: Option<String> = None;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => plan = Some(take_val(f, val, cur)?.to_owned()),
            "--parent" => parent_seq = Some(parse_task_selector(take_val(f, val, cur)?)?),
            "--file" | "--outline-file" => file_spec = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for decompose"
                )));
            }
            id if parent_seq.is_none() => parent_seq = Some(parse_task_selector(id)?),
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for decompose"
                )));
            }
        }
    }
    let raw = match file_spec.as_deref() {
        Some(spec) => read_text_source(spec)?,
        None => read_text_source("-")?,
    };
    let val: serde_json::Value = serde_json::from_str(&raw)?;
    let nodes: Vec<DecomposeNode> = if val.is_array() {
        serde_json::from_value(val)?
    } else if let Some(arr) = val.get("tasks").or_else(|| val.get("children")) {
        serde_json::from_value(arr.clone())?
    } else {
        return Err(PtError::invalid(
            "decompose expects a JSON array of nodes, {\"tasks\": [...]}, or {\"children\": [...]}",
        ));
    };
    Ok(CliAction::Ops(Command::TaskDecompose {
        plan,
        parent_seq,
        nodes,
    }))
}

fn parse_claim(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut next_mode = false;
    let mut release = false;
    let mut force = false;
    let mut why = None;
    let mut filter = ClaimFilter {
        ttl_seconds: 1800,
        ..Default::default()
    };

    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--next" => next_mode = true,
            "--release" => release = true,
            "--force" => force = true,
            "--plan" => filter.plan = Some(take_val(f, val, cur)?.to_owned()),
            "--parent" => filter.parent_seq = Some(parse_task_selector(take_val(f, val, cur)?)?),
            "--kind" | "-k" => {
                filter.kind = Some(TaskKind::parse_assignable(take_val(f, val, cur)?)?)
            }
            "--tag" => filter.tag = Some(take_val(f, val, cur)?.to_owned()),
            "--ttl" => filter.ttl_seconds = parse_u64(f, take_val(f, val, cur)?)?,
            "--why" => why = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for claim"
                )));
            }
            id => seq = Some(parse_task_selector(id)?),
        }
    }

    if release {
        let seq = seq.ok_or_else(|| PtError::invalid("claim --release requires a task handle"))?;
        return Ok(CliAction::Ops(Command::TaskReleaseClaim { seq, why }));
    }
    if next_mode || seq.is_none() {
        return Ok(CliAction::Ops(Command::TaskClaimNext(filter)));
    }
    Ok(CliAction::Ops(Command::TaskStart {
        seq: seq.unwrap(),
        ttl_seconds: Some(filter.ttl_seconds),
        force,
    }))
}

fn parse_start(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut ttl_seconds = None;
    let mut force = false;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--ttl" => ttl_seconds = Some(parse_u64(f, take_val(f, val, cur)?)?),
            "--force" => force = true,
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for start"
                )));
            }
            id => seq = Some(parse_task_selector(id)?),
        }
    }
    let seq = seq.ok_or_else(|| PtError::invalid("start requires a task handle (e.g. F-441)"))?;
    Ok(CliAction::Ops(Command::TaskStart {
        seq,
        ttl_seconds,
        force,
    }))
}

/// Fail-closed note parser: eliminates the v1.0 silent global-note footgun.
fn parse_note(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut explicit_plan: Option<String> = None;
    let mut explicit_task: Option<i64> = None;
    let mut text_file: Option<String> = None;
    let mut positionals = Vec::new();

    while let Some(tok) = cur.next() {
        if tok == "--" {
            while let Some(t) = cur.next() {
                positionals.push(t.to_owned());
            }
            break;
        }
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => explicit_plan = Some(take_val(f, val, cur)?.to_owned()),
            "--task" => explicit_task = Some(parse_task_selector(take_val(f, val, cur)?)?),
            "--text-file" => text_file = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!("unknown flag '{other}' for note")));
            }
            arg => positionals.push(arg.to_owned()),
        }
    }

    let file_text = match text_file.as_deref() {
        Some(src) => Some(read_text_source(src)?),
        None => None,
    };

    if let Some(plan) = explicit_plan {
        let text = file_text.unwrap_or_else(|| positionals.join(" "));
        if text.trim().is_empty() {
            return Err(PtError::invalid("plan note requires non-empty text")
                .with_hint(format!("run `papertiger note --plan {plan} \"...\"`")));
        }
        return Ok(CliAction::Ops(Command::PlanNote {
            plan: Some(plan),
            text,
        }));
    }

    if let Some(seq) = explicit_task {
        let text = file_text.unwrap_or_else(|| positionals.join(" "));
        if text.trim().is_empty() {
            return Err(PtError::invalid(format!(
                "missing note text for task #{seq}"
            )));
        }
        return Ok(CliAction::Ops(Command::TaskNote { seq, text }));
    }

    if let Some(text) = file_text {
        let id = positionals
            .first()
            .ok_or_else(|| PtError::invalid("note --text-file requires a task handle or --plan"))?;
        let seq = parse_task_selector(id)?;
        return Ok(CliAction::Ops(Command::TaskNote { seq, text }));
    }

    if positionals.is_empty() {
        return Err(
            PtError::invalid("note requires a task handle and note text").with_hint(
                "run `papertiger note <id> \"...\"` or `papertiger note --plan <slug> \"...\"`",
            ),
        );
    }
    if positionals.len() == 1 {
        let sole = &positionals[0];
        if parse_task_selector(sole).is_ok() {
            return Err(
                PtError::invalid(format!("missing note text for task {sole}")).with_hint(format!(
                    "run `papertiger note {sole} \"<progress or handoff note>\"`"
                )),
            );
        }
        return Err(PtError::invalid(
            "refusing ambiguous note without a task handle or explicit `--plan <slug>`",
        )
        .with_hint(
            "pass `papertiger note <id> \"...\"` or `papertiger note --plan <slug> \"...\"`",
        ));
    }

    let seq = parse_task_selector(&positionals[0])?;
    let text = positionals[1..].join(" ");
    Ok(CliAction::Ops(Command::TaskNote { seq, text }))
}

fn parse_edit(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut edit = TaskEdit::default();
    let mut add_tags = Vec::new();
    let mut remove_tags = Vec::new();
    let mut move_plan = None;

    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--title" => edit.title = Some(take_val(f, val, cur)?.to_owned()),
            "--intent" => edit.intent = Some(take_val(f, val, cur)?.to_owned()),
            "--kind" | "-k" => {
                edit.kind = Some(TaskKind::parse_assignable(take_val(f, val, cur)?)?)
            }
            "--priority" | "-p" => edit.priority = Some(Priority::parse(take_val(f, val, cur)?)?),
            "--parent" => {
                let raw = take_val(f, val, cur)?;
                if raw.eq_ignore_ascii_case("none") || raw.is_empty() {
                    edit.parent_seq = Some(None);
                } else {
                    edit.parent_seq = Some(Some(parse_task_selector(raw)?));
                }
            }
            "--add-tag" | "--tag" => add_tags.push(take_val(f, val, cur)?.to_owned()),
            "--remove-tag" => remove_tags.push(take_val(f, val, cur)?.to_owned()),
            "--move-plan" => move_plan = Some(take_val(f, val, cur)?.to_owned()),
            "--rev" => edit.expected_revision = Some(parse_i64(f, take_val(f, val, cur)?)?),
            "--why" => edit.why = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!("unknown flag '{other}' for edit")));
            }
            id => seq = Some(parse_task_selector(id)?),
        }
    }
    let seq = seq.ok_or_else(|| PtError::invalid("edit requires a task handle"))?;
    Ok(CliAction::Ops(Command::TaskEdit {
        seq,
        edit,
        add_tags,
        remove_tags,
        move_plan,
    }))
}

fn parse_finish(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut result_flag = None;
    let mut result_parts = Vec::new();
    let mut commit_specs = Vec::new();
    let mut repo = None;
    let mut expected_revision = None;
    let mut request_id = None;

    while let Some(tok) = cur.next() {
        if tok == "--" {
            while let Some(t) = cur.next() {
                result_parts.push(t.to_owned());
            }
            break;
        }
        let (f, val) = split_flag(tok);
        match f {
            "--result" | "-r" => result_flag = Some(take_val(f, val, cur)?.to_owned()),
            "--commit" | "-c" => commit_specs.push(take_val(f, val, cur)?.to_owned()),
            "--repo" => repo = Some(take_val(f, val, cur)?.to_owned()),
            "--rev" => expected_revision = Some(parse_i64(f, take_val(f, val, cur)?)?),
            "--request-id" => request_id = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for finish"
                )));
            }
            arg => {
                if seq.is_none() {
                    seq = Some(parse_task_selector(arg)?);
                } else {
                    result_parts.push(arg.to_owned());
                }
            }
        }
    }
    let seq = seq.ok_or_else(|| PtError::invalid("finish requires a task handle (e.g. F-441)"))?;
    let result = result_flag.unwrap_or_else(|| result_parts.join(" "));
    Ok(CliAction::Ops(Command::TaskFinish {
        seq,
        result,
        commit_specs,
        repo,
        expected_revision,
        request_id,
    }))
}

fn parse_record(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut plan = None;
    let mut parent_seq = None;
    let mut intent = String::new();
    let mut kind = TaskKind::Change;
    let mut result = String::new();
    let mut tags = Vec::new();
    let mut commit_specs = Vec::new();
    let mut repo = None;
    let mut request_id = None;
    let mut title_parts = Vec::new();

    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--plan" => plan = Some(take_val(f, val, cur)?.to_owned()),
            "--parent" => parent_seq = Some(parse_task_selector(take_val(f, val, cur)?)?),
            "--kind" | "-k" => kind = TaskKind::parse_assignable(take_val(f, val, cur)?)?,
            "--intent" => intent = take_val(f, val, cur)?.to_owned(),
            "--result" | "-r" => result = take_val(f, val, cur)?.to_owned(),
            "--tag" | "-t" => tags.push(take_val(f, val, cur)?.to_owned()),
            "--commit" | "-c" => commit_specs.push(take_val(f, val, cur)?.to_owned()),
            "--repo" => repo = Some(take_val(f, val, cur)?.to_owned()),
            "--request-id" => request_id = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for record"
                )));
            }
            arg => title_parts.push(arg.to_owned()),
        }
    }
    let title = title_parts.join(" ");
    if title.trim().is_empty() {
        return Err(PtError::invalid("record requires a task title"));
    }
    Ok(CliAction::Ops(Command::TaskRecord {
        plan,
        parent_seq,
        title,
        intent,
        kind,
        result,
        tags,
        commit_specs,
        repo,
        request_id,
    }))
}

fn parse_reopen(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut why = String::new();
    let mut start_now = false;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--why" => why = take_val(f, val, cur)?.to_owned(),
            "--start" => start_now = true,
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for reopen"
                )));
            }
            arg => {
                if seq.is_none() {
                    seq = Some(parse_task_selector(arg)?);
                } else {
                    if !why.is_empty() {
                        why.push(' ');
                    }
                    why.push_str(arg);
                }
            }
        }
    }
    let seq = seq.ok_or_else(|| PtError::invalid("reopen requires a task handle"))?;
    Ok(CliAction::Ops(Command::TaskReopen {
        seq,
        why,
        start_now,
    }))
}

fn parse_retire(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut why = String::new();
    let mut into_seq = None;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--why" => why = take_val(f, val, cur)?.to_owned(),
            "--into" => into_seq = Some(parse_task_selector(take_val(f, val, cur)?)?),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for retire"
                )));
            }
            arg => {
                if seq.is_none() {
                    seq = Some(parse_task_selector(arg)?);
                } else {
                    if !why.is_empty() {
                        why.push(' ');
                    }
                    why.push_str(arg);
                }
            }
        }
    }
    let seq = seq.ok_or_else(|| PtError::invalid("retire requires a task handle"))?;
    Ok(CliAction::Ops(Command::TaskRetire { seq, why, into_seq }))
}

fn parse_reject(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut why = String::new();
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--why" => why = take_val(f, val, cur)?.to_owned(),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for reject"
                )));
            }
            arg => {
                if seq.is_none() {
                    seq = Some(parse_task_selector(arg)?);
                } else {
                    if !why.is_empty() {
                        why.push(' ');
                    }
                    why.push_str(arg);
                }
            }
        }
    }
    let seq = seq.ok_or_else(|| PtError::invalid("reject requires a task handle"))?;
    Ok(CliAction::Ops(Command::TaskReject { seq, why }))
}

fn parse_dep(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur
        .next()
        .ok_or_else(|| PtError::invalid("dep requires `add` or `remove`"))?;
    let a = parse_task_selector(
        cur.next()
            .ok_or_else(|| PtError::invalid("dep requires <task-id> <depends-on-id>"))?,
    )?;
    let b = parse_task_selector(
        cur.next()
            .ok_or_else(|| PtError::invalid("dep requires <task-id> <depends-on-id>"))?,
    )?;
    match sub {
        "add" => Ok(CliAction::Ops(Command::DepAdd {
            task_seq: a,
            depends_on_seq: b,
        })),
        "remove" | "rm" => Ok(CliAction::Ops(Command::DepRemove {
            task_seq: a,
            depends_on_seq: b,
        })),
        other => Err(PtError::invalid(format!(
            "unknown dep subcommand '{other}'; use add or remove"
        ))),
    }
}

fn parse_gate(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur
        .next()
        .ok_or_else(|| PtError::invalid("gate requires add, resolve, waive, reopen, or remove"))?;
    match sub {
        "add" => {
            let seq = parse_task_selector(cur.next().ok_or_else(|| {
                PtError::invalid("gate add requires <id> <name> <kind> <requirement>")
            })?)?;
            let name = cur
                .next()
                .ok_or_else(|| PtError::invalid("gate add requires <name>"))?
                .to_owned();
            let mut kind = GateKind::Test;
            let mut req_parts = Vec::new();
            let mut saw_kind = false;
            while let Some(tok) = cur.next() {
                let (f, val) = split_flag(tok);
                match f {
                    "--kind" | "-k" => {
                        kind = GateKind::parse(take_val(f, val, cur)?)?;
                        saw_kind = true;
                    }
                    "--requirement" | "--req" => req_parts.push(take_val(f, val, cur)?.to_owned()),
                    other if other.starts_with('-') => {
                        return Err(PtError::invalid(format!(
                            "unknown flag '{other}' for gate add"
                        )));
                    }
                    arg => {
                        if !saw_kind && req_parts.is_empty() && GateKind::parse(arg).is_ok() {
                            kind = GateKind::parse(arg)?;
                            saw_kind = true;
                        } else {
                            req_parts.push(arg.to_owned());
                        }
                    }
                }
            }
            Ok(CliAction::Ops(Command::GateAdd {
                seq,
                name,
                kind,
                requirement: req_parts.join(" "),
            }))
        }
        "resolve" => {
            let seq = parse_task_selector(
                cur.next()
                    .ok_or_else(|| PtError::invalid("gate resolve requires <id> <name>"))?,
            )?;
            let name = cur
                .next()
                .ok_or_else(|| PtError::invalid("gate resolve requires <name>"))?
                .to_owned();
            let mut evidence_locator = String::new();
            let mut evidence_sha256 = None;
            let mut note = None;
            let mut commit_spec = None;
            let mut declared_scope = Vec::new();
            let mut outcome = EvidenceOutcome::Pass;
            let mut authority = EvidenceAuthority::AgentReport;

            while let Some(tok) = cur.next() {
                let (f, val) = split_flag(tok);
                match f {
                    "--evidence" | "-e" => evidence_locator = take_val(f, val, cur)?.to_owned(),
                    "--sha256" => evidence_sha256 = Some(take_val(f, val, cur)?.to_owned()),
                    "--note" | "--why" => note = Some(take_val(f, val, cur)?.to_owned()),
                    "--commit" | "-c" => commit_spec = Some(take_val(f, val, cur)?.to_owned()),
                    "--scope" => declared_scope.push(take_val(f, val, cur)?.to_owned()),
                    "--outcome" => {
                        outcome = parse_evidence_outcome(take_val(f, val, cur)?)?;
                    }
                    "--authority" => {
                        authority = parse_evidence_authority(take_val(f, val, cur)?)?;
                    }
                    other if other.starts_with('-') => {
                        return Err(PtError::invalid(format!(
                            "unknown flag '{other}' for gate resolve"
                        )));
                    }
                    arg if evidence_locator.is_empty() => evidence_locator = arg.to_owned(),
                    other => {
                        return Err(PtError::invalid(format!(
                            "unexpected argument '{other}' for gate resolve"
                        )));
                    }
                }
            }
            Ok(CliAction::Ops(Command::GateResolve {
                seq,
                name,
                evidence_locator,
                evidence_sha256,
                note,
                commit_spec,
                declared_scope,
                outcome,
                authority,
            }))
        }
        "waive" => {
            let seq = parse_task_selector(cur.next().ok_or_else(|| {
                PtError::invalid("gate waive requires <id> <name> --why <reason>")
            })?)?;
            let name = cur
                .next()
                .ok_or_else(|| PtError::invalid("gate waive requires <name>"))?
                .to_owned();
            let why = parse_why_rest(cur)?;
            Ok(CliAction::Ops(Command::GateWaive { seq, name, why }))
        }
        "reopen" => {
            let seq = parse_task_selector(cur.next().ok_or_else(|| {
                PtError::invalid("gate reopen requires <id> <name> --why <reason>")
            })?)?;
            let name = cur
                .next()
                .ok_or_else(|| PtError::invalid("gate reopen requires <name>"))?
                .to_owned();
            let why = parse_why_rest(cur)?;
            Ok(CliAction::Ops(Command::GateReopen { seq, name, why }))
        }
        "remove" | "rm" => {
            let seq = parse_task_selector(
                cur.next()
                    .ok_or_else(|| PtError::invalid("gate remove requires <id> <name>"))?,
            )?;
            let name = cur
                .next()
                .ok_or_else(|| PtError::invalid("gate remove requires <name>"))?
                .to_owned();
            let why = parse_why_rest(cur)?;
            Ok(CliAction::Ops(Command::GateRemove {
                seq,
                name,
                why: (!why.is_empty()).then_some(why),
            }))
        }
        other => Err(PtError::invalid(format!(
            "unknown gate subcommand '{other}'; choose add, resolve, waive, reopen, or remove"
        ))),
    }
}

fn parse_why_rest(cur: &mut Cursor<'_>) -> PtResult<String> {
    let mut parts = Vec::new();
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--why" | "--note" => parts.push(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!("unknown flag '{other}'")));
            }
            arg => parts.push(arg.to_owned()),
        }
    }
    Ok(parts.join(" "))
}

fn parse_commit(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur
        .next()
        .ok_or_else(|| PtError::invalid("commit requires `list`, `add`, or `remove`"))?;
    let seq = parse_task_selector(
        cur.next()
            .ok_or_else(|| PtError::invalid("commit requires a task handle"))?,
    )?;
    if matches!(sub, "list" | "ls") {
        return Ok(CliAction::Ops(Command::CommitList { seq }));
    }
    let mut spec = None;
    let mut repo = None;
    let mut note = None;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--repo" => repo = Some(take_val(f, val, cur)?.to_owned()),
            "--note" => note = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for commit"
                )));
            }
            arg => spec = Some(arg.to_owned()),
        }
    }
    let spec = spec.ok_or_else(|| PtError::invalid("commit requires a revision, OID, or range"))?;
    match sub {
        "add" => Ok(CliAction::Ops(Command::CommitAdd {
            seq,
            spec,
            repo,
            note,
        })),
        "remove" | "rm" => Ok(CliAction::Ops(Command::CommitRemove {
            seq,
            oid: spec,
            repo,
        })),
        other => Err(PtError::invalid(format!(
            "unknown commit subcommand '{other}'; use list, add, or remove"
        ))),
    }
}

fn parse_reference(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur
        .next()
        .ok_or_else(|| PtError::invalid("reference requires `add` or `remove`"))?;
    let seq = parse_task_selector(
        cur.next()
            .ok_or_else(|| PtError::invalid("reference requires <id> <kind> <locator>"))?,
    )?;
    let mut kind: Option<ReferenceKind> = None;
    let mut sha256 = None;
    let mut note = None;
    let mut positionals = Vec::new();
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--kind" | "-k" => kind = Some(ReferenceKind::parse(take_val(f, val, cur)?)?),
            "--sha256" => sha256 = Some(take_val(f, val, cur)?.to_owned()),
            "--note" => note = Some(take_val(f, val, cur)?.to_owned()),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for reference"
                )));
            }
            arg => positionals.push(arg.to_owned()),
        }
    }
    let (kind, locator) = match (kind, positionals.as_slice()) {
        (Some(k), [loc]) => (k, loc.clone()),
        (None, [k, loc]) => (ReferenceKind::parse(k)?, loc.clone()),
        _ => {
            return Err(PtError::invalid(
                "reference requires <id> <kind> <locator> (or <id> <locator> --kind <kind>)",
            ));
        }
    };
    match sub {
        "add" => Ok(CliAction::Ops(Command::ReferenceAdd {
            seq,
            kind,
            locator,
            sha256,
            note,
        })),
        "remove" | "rm" => Ok(CliAction::Ops(Command::ReferenceRemove {
            seq,
            kind,
            locator,
        })),
        other => Err(PtError::invalid(format!(
            "unknown reference subcommand '{other}'; use add or remove"
        ))),
    }
}

fn parse_evidence(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur.peek().unwrap_or("verify");
    if sub == "verify" {
        cur.next();
        let seq = match cur.next() {
            Some(id) => Some(parse_task_selector(id)?),
            None => None,
        };
        return Ok(CliAction::Ops(Command::EvidenceVerify { seq }));
    }
    if sub == "record" {
        cur.next();
        let seq = parse_task_selector(
            cur.next()
                .ok_or_else(|| PtError::invalid("evidence record requires <id> <locator>"))?,
        )?;
        let locator = cur
            .next()
            .ok_or_else(|| PtError::invalid("evidence record requires <locator>"))?
            .to_owned();
        let mut gate_name = None;
        let mut digest = None;
        let mut commit_spec = None;
        let mut declared_scope = Vec::new();
        let mut outcome = EvidenceOutcome::Pass;
        let mut authority = EvidenceAuthority::AgentReport;
        while let Some(tok) = cur.next() {
            let (f, val) = split_flag(tok);
            match f {
                "--gate" => gate_name = Some(take_val(f, val, cur)?.to_owned()),
                "--sha256" => digest = Some(take_val(f, val, cur)?.to_owned()),
                "--commit" | "-c" => commit_spec = Some(take_val(f, val, cur)?.to_owned()),
                "--scope" => declared_scope.push(take_val(f, val, cur)?.to_owned()),
                "--outcome" => outcome = parse_evidence_outcome(take_val(f, val, cur)?)?,
                "--authority" => authority = parse_evidence_authority(take_val(f, val, cur)?)?,
                other => {
                    return Err(PtError::invalid(format!(
                        "unexpected argument '{other}' for evidence record"
                    )));
                }
            }
        }
        return Ok(CliAction::Ops(Command::EvidenceRecord {
            seq,
            gate_name,
            locator,
            digest,
            commit_spec,
            declared_scope,
            outcome,
            authority,
        }));
    }
    Err(PtError::invalid(format!(
        "unknown evidence subcommand '{sub}'; use verify or record"
    )))
}

fn required_value<'a>(f: &str, v: Option<&'a str>, cur: &mut Cursor<'a>) -> PtResult<&'a str> {
    let t = take_val(f, v, cur)?;
    if t.trim().is_empty() || t.starts_with("--") {
        return Err(PtError::invalid("missing flag value"));
    }
    Ok(t)
}
fn parse_public(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    use papertiger_core::PublicEdit;
    let seq = parse_task_selector(
        cur.next()
            .ok_or_else(|| PtError::invalid("public requires a task"))?,
    )?;
    let mut e = PublicEdit::default();
    let mut file = None;
    let mut cleared = std::collections::BTreeSet::new();
    while let Some(tok) = cur.next() {
        let (f, v) = split_flag(tok);
        if f == "--revoke" && v.is_none() && !e.revoke {
            e.revoke = true;
            continue;
        }
        let val = required_value(f, v, cur)?.to_owned();
        match f {
            "--parent" if e.parent.is_none() && !e.clear_parent => {
                e.parent = Some(parse_task_selector(&val)?)
            }
            "--needs" if !cleared.contains("needs") => e
                .needs
                .get_or_insert_default()
                .push(parse_task_selector(&val)?),
            "--clear" if val == "parent" && e.parent.is_none() && !e.clear_parent => {
                e.clear_parent = true
            }
            "--clear" if val == "needs" && e.needs.is_none() => {
                e.needs = Some(vec![]);
                cleared.insert("needs");
            }
            "--rev" if e.rev.is_none() => e.rev = Some(val),
            "--file" if file.is_none() => file = Some(val),
            "--title" if e.title.is_none() => e.title = Some(val),
            "--outcome" if e.outcome.is_none() => e.outcome = Some(val),
            _ => {
                let name = if f == "--clear" {
                    val.as_str()
                } else {
                    f.trim_start_matches("--")
                };
                let (field, key) = match name {
                    "acceptance" => (&mut e.acceptance, "acceptance"),
                    "scope" => (&mut e.scope, "scope"),
                    "verification" | "check" => (&mut e.verification, "verification"),
                    "proof" => (&mut e.proof, "proof"),
                    _ => return Err(PtError::invalid("unexpected public argument")),
                };
                if !f.starts_with("--") || cleared.contains(key) {
                    return Err(PtError::invalid("invalid public field"));
                }
                if f == "--clear" {
                    if field.is_some() {
                        return Err(PtError::invalid("cannot clear and replace"));
                    }
                    cleared.insert(key);
                    *field = Some(vec![]);
                } else {
                    field.get_or_insert_default().push(val);
                }
            }
        }
    }
    if let Some(path) = file {
        let rev = e.rev.take();
        if e != PublicEdit::default() {
            return Err(PtError::invalid("file replaces field arguments"));
        }
        e = serde_json::from_str(&read_text_source(&path)?)?;
        if rev.is_some() {
            if e.rev.is_some() {
                return Err(PtError::invalid("duplicate revision"));
            }
            e.rev = rev;
        }
    }
    Ok(CliAction::Ops(Command::Public {
        seq,
        edit: (e != PublicEdit::default()).then(|| Box::new(e)),
    }))
}
fn parse_share(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut seq = None;
    let mut repo = None;
    let mut confirm = None;
    let mut dry = false;
    let mut issue_format = None;
    while let Some(tok) = cur.next() {
        let (f, v) = split_flag(tok);
        match f {
            "--repo" if repo.is_none() => repo = Some(required_value(f, v, cur)?.into()),
            "--issue-format" if issue_format.is_none() => {
                issue_format = Some(papertiger_core::IssueFormat::parse(required_value(
                    f, v, cur,
                )?)?)
            }
            "--confirm" if !dry && confirm.is_none() => {
                confirm = Some(papertiger_core::validate_sha256(required_value(
                    f, v, cur,
                )?)?)
            }
            "--dry-run" if v.is_none() && !dry && confirm.is_none() => dry = true,
            id if !id.starts_with('-') && seq.is_none() => seq = Some(parse_task_selector(id)?),
            _ => return Err(PtError::invalid("invalid share arguments")),
        }
    }
    Ok(CliAction::Ops(Command::Share {
        seq: seq.ok_or_else(|| PtError::invalid("share requires a task"))?,
        repo,
        confirm,
        issue_format: issue_format.unwrap_or_default(),
    }))
}

fn parse_init(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let Some(tok) = cur.next() else {
        return Ok(CliAction::Ops(Command::Init));
    };
    let (flag, value) = split_flag(tok);
    if flag != "--backup" {
        return Err(PtError::invalid("init accepts only --backup NEW_PATH"));
    }
    let dest = take_val(flag, value, cur)?;
    if dest.trim().is_empty() || dest.starts_with('-') || cur.next().is_some() {
        return Err(PtError::invalid("init requires a single new backup path"));
    }
    Ok(CliAction::Ops(Command::InitBackedUp { dest: dest.into() }))
}
fn parse_sync(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut repo = None;
    let mut confirm = None;
    let mut apply = false;
    while let Some(tok) = cur.next() {
        let (f, v) = split_flag(tok);
        match f {
            "--recover"
                if v.is_none()
                    && !apply
                    && repo.is_none()
                    && confirm.is_none()
                    && cur.next().is_none() =>
            {
                return Ok(CliAction::Ops(Command::RecoverSync));
            }
            "--repo" if repo.is_none() => repo = Some(strict_val(f, v, cur)?.to_owned()),
            "--apply" | "--push" if v.is_none() && !apply => apply = true,
            "--confirm" if confirm.is_none() => confirm = Some(strict_val(f, v, cur)?.to_owned()),
            _ => return Err(PtError::invalid("unexpected or repeated argument for sync")),
        }
    }
    Ok(CliAction::Ops(Command::github_sync(repo, apply, confirm)?))
}

fn parse_conflicts(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut include_resolved = false;
    while let Some(tok) = cur.next() {
        match tok {
            "--all" => include_resolved = true,
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for conflicts"
                )));
            }
        }
    }
    Ok(CliAction::Ops(Command::Conflicts { include_resolved }))
}

fn parse_resolve(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let conflict_id = cur
        .next()
        .ok_or_else(|| {
            PtError::invalid("resolve requires <conflict-id> <keep_local|take_remote|merged>")
        })?
        .to_owned();
    let resolution = cur
        .next()
        .ok_or_else(|| PtError::invalid("resolve requires <keep_local|take_remote|merged>"))?
        .to_owned();
    let mut rev = None;
    let mut value = None;
    while let Some(tok) = cur.next() {
        let (f, v) = split_flag(tok);
        match f {
            "--rev" if rev.is_none() => rev = Some(required_value(f, v, cur)?.into()),
            "--value-json" if value.is_none() => {
                value = Some(serde_json::from_str(required_value(f, v, cur)?)?)
            }
            _ => return Err(PtError::invalid("unexpected resolve argument")),
        }
    }
    Ok(CliAction::Ops(Command::ResolveConflict(Box::new(
        papertiger_core::ResolveRequest::parse(
            conflict_id,
            rev.ok_or_else(|| PtError::invalid("resolve requires --rev TOKEN"))?,
            &resolution,
            value,
        )?,
    ))))
}

fn parse_public_brief(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let invalid = || {
        PtError::invalid(
            "public-brief requires <id> --refresh [--repo OWNER/REPO] [--ref BRANCH] [--base SHA] [--branch TOPIC] [--patch-only] [--policy plain|redtape] [--instructions FILE|-]",
        )
    };
    let seq = parse_task_selector(cur.next().ok_or_else(invalid)?)?;
    let mut repo = None;
    let mut base = None;
    let mut branch = None;
    let mut work_branch = None;
    let mut patch_only = false;
    let mut policy = None;
    let mut file = None;
    let mut refresh = false;
    while let Some(tok) = cur.next() {
        let (f, v) = split_flag(tok);
        match f {
            "--refresh" if v.is_none() && !refresh => refresh = true,
            "--patch-only" if v.is_none() && !patch_only => patch_only = true,
            "--repo" if repo.is_none() => repo = Some(required_value(f, v, cur)?.to_owned()),
            "--base" if base.is_none() => base = Some(required_value(f, v, cur)?.to_owned()),
            "--ref" if branch.is_none() => branch = Some(required_value(f, v, cur)?.to_owned()),
            "--branch" if work_branch.is_none() => {
                work_branch = Some(required_value(f, v, cur)?.to_owned())
            }
            "--policy" if policy.is_none() => {
                let raw = required_value(f, v, cur)?;
                policy = Some(match raw {
                    "plain" => papertiger_core::WorkerPolicy::Plain,
                    "redtape" => papertiger_core::WorkerPolicy::Redtape,
                    _ => return Err(PtError::invalid("expected --policy plain|redtape")),
                });
            }
            "--instructions" if file.is_none() => file = Some(required_value(f, v, cur)?),
            _ => return Err(invalid()),
        }
    }
    if !refresh {
        return Err(invalid());
    }
    if let Some(ref b) = branch {
        papertiger_core::validate_branch(b)?;
    }
    let mut instructions: papertiger_core::WorkerInstructions = match file {
        Some(src) => serde_json::from_str(&read_text_source(src)?)?,
        None => papertiger_core::WorkerInstructions::default(),
    };
    if let Some(wb) = work_branch {
        papertiger_core::validate_branch(&wb)?;
        instructions.branch = Some(wb);
    }
    if patch_only {
        instructions.allow_draft = Some(false);
    }
    if let Some(p) = policy {
        instructions.policy = Some(p);
    }
    Ok(CliAction::Ops(Command::PublicBrief(Box::new(
        papertiger_core::BriefRequest {
            seq,
            repo,
            branch,
            base,
            instructions,
            refresh,
        },
    ))))
}

fn parse_plan(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur.next().unwrap_or("list");
    match sub {
        "list" | "ls" => Ok(CliAction::Ops(Command::PlanList)),
        "add" | "new" => {
            let slug = cur
                .next()
                .ok_or_else(|| PtError::invalid("plan add requires <slug> <title>"))?
                .to_owned();
            let mut title_parts = Vec::new();
            let mut intent = String::new();
            while let Some(tok) = cur.next() {
                let (f, val) = split_flag(tok);
                match f {
                    "--intent" => intent = take_val(f, val, cur)?.to_owned(),
                    other if other.starts_with('-') => {
                        return Err(PtError::invalid(format!(
                            "unknown flag '{other}' for plan add"
                        )));
                    }
                    word => title_parts.push(word.to_owned()),
                }
            }
            Ok(CliAction::Ops(Command::PlanAdd(NewPlan {
                slug,
                title: title_parts.join(" "),
                intent,
            })))
        }
        "edit" | "set" => {
            let slug = cur
                .next()
                .ok_or_else(|| PtError::invalid("plan edit requires <slug>"))?
                .to_owned();
            let mut title = None;
            let mut intent = None;
            let mut status = None;
            let mut why = None;
            while let Some(tok) = cur.next() {
                let (f, val) = split_flag(tok);
                match f {
                    "--title" => title = Some(take_val(f, val, cur)?.to_owned()),
                    "--intent" => intent = Some(take_val(f, val, cur)?.to_owned()),
                    "--status" => status = Some(PlanStatus::parse(take_val(f, val, cur)?)?),
                    "--why" => why = Some(take_val(f, val, cur)?.to_owned()),
                    other => {
                        return Err(PtError::invalid(format!(
                            "unexpected argument '{other}' for plan edit"
                        )));
                    }
                }
            }
            Ok(CliAction::Ops(Command::PlanEdit {
                slug,
                title,
                intent,
                status,
                why,
            }))
        }
        other => Err(PtError::invalid(format!(
            "unknown plan subcommand '{other}'; use list, add, or edit"
        ))),
    }
}

fn parse_route(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur.next().unwrap_or("show");
    match sub {
        "show" => Ok(CliAction::Ops(Command::RouteShow)),
        "set" => {
            let target = cur
                .next()
                .ok_or_else(|| PtError::invalid("route set requires <target-path>"))?;
            Ok(CliAction::Ops(Command::RouteSet {
                target: PathBuf::from(target),
            }))
        }
        "clear" => Ok(CliAction::Ops(Command::RouteClear)),
        other => Err(PtError::invalid(format!(
            "unknown route subcommand '{other}'; use show, set, or clear"
        ))),
    }
}

fn parse_audit(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut deep = false;
    while let Some(tok) = cur.next() {
        match tok {
            "--deep" => deep = true,
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for audit"
                )));
            }
        }
    }
    Ok(CliAction::Ops(Command::Audit { deep }))
}

fn parse_backup(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut dest = None;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--output" | "--out" | "-o" => dest = Some(PathBuf::from(take_val(f, val, cur)?)),
            other if !other.starts_with('-') && dest.is_none() => dest = Some(PathBuf::from(other)),
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for backup"
                )));
            }
        }
    }
    let dest = dest.ok_or_else(|| PtError::invalid("backup requires a destination file path"))?;
    Ok(CliAction::Ops(Command::Backup { dest }))
}

fn parse_export(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut out = None;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--out" | "-o" => out = Some(PathBuf::from(take_val(f, val, cur)?)),
            other if !other.starts_with('-') && out.is_none() => out = Some(PathBuf::from(other)),
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for export"
                )));
            }
        }
    }
    Ok(CliAction::Ops(Command::Export { out }))
}

fn parse_import(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let path = cur
        .next()
        .ok_or_else(|| PtError::invalid("import requires a JSON export file path"))?;
    Ok(CliAction::Ops(Command::Import {
        path: PathBuf::from(path),
    }))
}

fn parse_repair_guards(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let why = parse_why_rest(cur)?;
    if why.trim().is_empty() {
        return Err(PtError::invalid("repair-guards requires `--why <reason>`"));
    }
    Ok(CliAction::Ops(Command::RepairGuards { why }))
}

fn parse_history(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur
        .next()
        .ok_or_else(|| PtError::invalid("history requires `quarantine`"))?;
    if sub != "quarantine" {
        return Err(PtError::invalid(format!(
            "unknown history subcommand '{sub}'; use `quarantine`"
        )));
    }
    let mut event_ids = Vec::new();
    let mut why = String::new();
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--why" => why = take_val(f, val, cur)?.to_owned(),
            other if other.starts_with('-') => {
                return Err(PtError::invalid(format!(
                    "unknown flag '{other}' for history quarantine"
                )));
            }
            arg => {
                let stripped = arg.strip_prefix('@').unwrap_or(arg);
                event_ids.push(parse_i64("event_id", stripped)?);
            }
        }
    }
    Ok(CliAction::Ops(Command::HistoryQuarantine {
        event_ids,
        why,
    }))
}

fn parse_hook(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let sub = cur
        .next()
        .ok_or_else(|| PtError::invalid("hook requires `session-start`"))?;
    if sub != "session-start" {
        return Err(PtError::invalid(format!(
            "unknown hook '{sub}'; choose `session-start`"
        )));
    }
    let mut target = "antigravity".to_owned();
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--target" => target = take_val(f, val, cur)?.to_ascii_lowercase(),
            "--plain" => target = "plain".to_owned(),
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for hook"
                )));
            }
        }
    }
    Ok(CliAction::HookSessionStart { target })
}

fn parse_install(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut check = false;
    let mut skip_plugin = false;
    let mut home_override = None;
    while let Some(tok) = cur.next() {
        let (f, val) = split_flag(tok);
        match f {
            "--check" => check = true,
            "--skip-plugin" => skip_plugin = true,
            "--home" => home_override = Some(PathBuf::from(take_val(f, val, cur)?)),
            other => {
                return Err(PtError::invalid(format!(
                    "unexpected argument '{other}' for install"
                )));
            }
        }
    }
    Ok(CliAction::Install {
        check,
        skip_plugin,
        home_override,
    })
}

fn parse_evidence_outcome(s: &str) -> PtResult<EvidenceOutcome> {
    match s.trim().to_ascii_lowercase().as_str() {
        "pass" => Ok(EvidenceOutcome::Pass),
        "fail" => Ok(EvidenceOutcome::Fail),
        "recorded" => Ok(EvidenceOutcome::Recorded),
        other => Err(PtError::invalid(format!(
            "unknown evidence outcome '{other}'; choose pass, fail, or recorded"
        ))),
    }
}

fn parse_evidence_authority(s: &str) -> PtResult<EvidenceAuthority> {
    match s.trim().to_ascii_lowercase().as_str() {
        "trusted_ci" | "ci" => Ok(EvidenceAuthority::TrustedCi),
        "human_attestation" | "human" => Ok(EvidenceAuthority::HumanAttestation),
        "agent_report" | "agent" => Ok(EvidenceAuthority::AgentReport),
        "external_observation" | "external" => Ok(EvidenceAuthority::ExternalObservation),
        other => Err(PtError::invalid(format!(
            "unknown evidence authority '{other}'; choose trusted_ci, human_attestation, agent_report, or external_observation"
        ))),
    }
}

fn strict_val<'a>(flag: &str, value: Option<&'a str>, cur: &mut Cursor<'a>) -> PtResult<&'a str> {
    let raw = take_val(flag, value, cur)?;
    if raw.trim().is_empty() || raw.starts_with("--") {
        return Err(PtError::invalid(format!("{flag} requires a value")));
    }
    Ok(raw)
}
fn parse_intake(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut req = papertiger_ops::IntakeRequest::default();
    while let Some(tok) = cur.next() {
        let (f, v) = split_flag(tok);
        match f {
            "--scan" if v.is_none() && !req.scan => req.scan = true,
            "--create" if v.is_none() && !req.create => req.create = true,
            "--adopt-plain" if v.is_none() && !req.adopt_plain => req.adopt_plain = true,
            "--repo" if req.repo.is_none() => req.repo = Some(strict_val(f, v, cur)?.into()),
            "--plan" if req.plan.is_none() => req.plan = Some(strict_val(f, v, cur)?.into()),
            "--state" if req.state.is_none() => req.state = Some(strict_val(f, v, cur)?.into()),
            "--confirm" if req.confirm.is_none() => {
                req.confirm = Some(strict_val(f, v, cur)?.into())
            }
            "--operation" if req.operation.is_none() => {
                req.operation = Some(strict_val(f, v, cur)?.into())
            }
            "--attach" if req.attach.is_none() => {
                req.attach = Some(parse_task_selector(strict_val(f, v, cur)?)?)
            }
            "--parent" if req.parent.is_none() => {
                req.parent = Some(parse_task_selector(strict_val(f, v, cur)?)?)
            }
            "--kind" if req.kind.is_none() => {
                req.kind = Some(TaskKind::parse_assignable(strict_val(f, v, cur)?)?)
            }
            locator if !locator.starts_with('-') && req.issue.is_none() => {
                req.issue = Some(locator.into())
            }
            _ => return Err(PtError::invalid("unexpected or repeated intake argument")),
        }
    }
    req.validate()?;
    Ok(CliAction::Ops(Command::Intake(Box::new(req))))
}

fn parse_swoop(cur: &mut Cursor<'_>) -> PtResult<CliAction> {
    let mut req = papertiger_ops::SwoopRequest::default();
    while let Some(tok) = cur.next() {
        let (f, v) = split_flag(tok);
        match f {
            "--repo" if req.repo.is_empty() => req.repo = strict_val(f, v, cur)?.into(),
            "--since" if req.since.is_none() => req.since = Some(strict_val(f, v, cur)?.into()),
            "--required" => req.required.push(strict_val(f, v, cur)?.into()),
            "--snapshot" if req.snapshot.is_none() => {
                req.snapshot = Some(serde_json::from_str(&read_text_source(strict_val(
                    f, v, cur,
                )?)?)?)
            }
            _ => return Err(PtError::invalid("unexpected or repeated swoop argument")),
        }
    }
    req.validate()?;
    Ok(CliAction::Ops(Command::Swoop(Box::new(req))))
}
