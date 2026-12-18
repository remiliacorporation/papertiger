//! Single static verb catalog driving CLI help, `commands <words>` discovery,
//! per-verb `schema <verb>` introspection, and MCP tool metadata.

use serde::Serialize;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct VerbSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub group: &'static str,
    pub summary: &'static str,
    pub usage: &'static str,
    pub read_only: bool,
    pub example: &'static str,
}

pub const VERBS: &[VerbSpec] = &[
    // Orientation & Reading
    VerbSpec {
        name: "orient",
        aliases: &["status"],
        group: "read",
        summary: "Answer-first session orientation: plans, active tasks, ready frontier, conflicts",
        usage: "papertiger orient [--plan <slug>] [--limit <n>]",
        read_only: true,
        example: "papertiger orient --format agent",
    },
    VerbSpec {
        name: "inbox",
        aliases: &["triage"],
        group: "read",
        summary: "Attention-routed triage board: needs you, conflicts, ready to review, running, ready, waiting",
        usage: "papertiger inbox [--plan <slug>] [--limit <n>]",
        read_only: true,
        example: "papertiger inbox",
    },
    VerbSpec {
        name: "focus",
        aliases: &["next"],
        group: "read",
        summary: "Active tasks, highest-leverage ready frontier, and blocked work with blockers",
        usage: "papertiger focus [--plan <slug>] [--limit <n>]",
        read_only: true,
        example: "papertiger focus --limit 10",
    },
    VerbSpec {
        name: "find",
        aliases: &["search"],
        group: "read",
        summary: "Hybrid exact + dual-FTS5 + typo-tolerant search across tasks, identifiers, commits, and notes",
        usage: "papertiger find <query> [--plan <slug>] [--status <st>] [--kind <k>] [--near <id>] [--events] [--limit <n>] [--offset <n>]",
        read_only: true,
        example: "papertiger find \"ResidentBrain\" --near G-447",
    },
    VerbSpec {
        name: "show",
        aliases: &["inspect"],
        group: "read",
        summary: "Full task details, ancestry, dependencies, gates, commits, references, and recent events",
        usage: "papertiger show <id> [--events <n>]",
        read_only: true,
        example: "papertiger show F-441",
    },
    VerbSpec {
        name: "brief",
        aliases: &[],
        group: "read",
        summary: "Strictly subtree-bounded context brief for a goal or feature",
        usage: "papertiger brief <id> [--limit <n>]",
        read_only: true,
        example: "papertiger brief G-447",
    },
    VerbSpec {
        name: "list",
        aliases: &["ls"],
        group: "read",
        summary: "Paginated task listing with status/plan/kind/priority/tag/ready filters",
        usage: "papertiger list [--plan <slug> | --all-plans] [--status <unfinished|proposed|in_progress|done|retired|rejected>] [--kind <k>] [--priority <p>] [--tag <t>] [--parent <id>] [--ready] [--limit <n>] [--offset <n>]",
        read_only: true,
        example: "papertiger list --all-plans --status unfinished --limit 50",
    },
    VerbSpec {
        name: "tree",
        aliases: &[],
        group: "read",
        summary: "Bounded hierarchy tree for a plan or task subtree",
        usage: "papertiger tree [<id>] [--plan <slug>] [--all] [--depth <n>] [--limit <n>]",
        read_only: true,
        example: "papertiger tree G-447 --depth 3",
    },
    VerbSpec {
        name: "log",
        aliases: &[],
        group: "read",
        summary: "Cursor-paginated canonical event history",
        usage: "papertiger log [<id>] [--plan <slug>] [--kind <k>] [--before <eid>] [--since <eid>] [--limit <n>]",
        read_only: true,
        example: "papertiger log F-441 --limit 15",
    },
    VerbSpec {
        name: "stats",
        aliases: &[],
        group: "read",
        summary: "Authority counts and optional session/model authorship breakdown",
        usage: "papertiger stats [--by model]",
        read_only: true,
        example: "papertiger stats --by model",
    },
    // Execution & Mutations
    VerbSpec {
        name: "new",
        aliases: &["add"],
        group: "write",
        summary: "Create a new task under a plan or parent",
        usage: "papertiger new <title> [--kind <k>] [--plan <slug>] [--parent <id>] [--priority <now|next|later>] [--intent <text>] [--tag <t>]... [--needs <id>]... [--request-id <id>]",
        read_only: false,
        example: "papertiger new \"Build FTS5 search\" --kind feature --parent G-447 --priority now",
    },
    VerbSpec {
        name: "decompose",
        aliases: &[],
        group: "write",
        summary: "Batch-create a validated task tree with internal dependencies from a JSON outline (stdin or --file)",
        usage: "papertiger decompose [--plan <slug>] [--parent <id>] [--file <path>]",
        read_only: false,
        example: "papertiger decompose --parent G-447 --file outline.json",
    },
    VerbSpec {
        name: "claim",
        aliases: &[],
        group: "write",
        summary: "Atomically claim a specific task or the highest-leverage ready task (`--next`) with a TTL",
        usage: "papertiger claim [<id> | --next] [--plan <slug>] [--parent <id>] [--kind <k>] [--tag <t>] [--ttl <secs>] [--force] [--release]",
        read_only: false,
        example: "papertiger claim --next --ttl 1800",
    },
    VerbSpec {
        name: "start",
        aliases: &[],
        group: "write",
        summary: "Mark a task in progress and associate it with the active session",
        usage: "papertiger start <id> [--ttl <secs>] [--force]",
        read_only: false,
        example: "papertiger start F-441",
    },
    VerbSpec {
        name: "note",
        aliases: &[],
        group: "write",
        summary: "Record a durable timestamped progress or decision note on a task (or explicit --plan)",
        usage: "papertiger note <id> <text> | papertiger note --plan <slug> <text>",
        read_only: false,
        example: "papertiger note F-441 \"Verified WAL contention with 8 parallel workers\"",
    },
    VerbSpec {
        name: "edit",
        aliases: &[],
        group: "write",
        summary: "Edit task title, intent, kind, priority, parent, tags, or plan",
        usage: "papertiger edit <id> [--title <t>] [--intent <i>] [--kind <k>] [--priority <p>] [--parent <id|none>] [--add-tag <t>] [--remove-tag <t>] [--move-plan <slug>] [--rev <n>] [--why <text>]",
        read_only: false,
        example: "papertiger edit F-441 --priority now --add-tag search",
    },
    VerbSpec {
        name: "finish",
        aliases: &["done"],
        group: "write",
        summary: "Complete an in-progress task with required outcome summary and optional Git commits",
        usage: "papertiger finish <id> <result> [--commit <rev|range>]... [--repo <name>] [--rev <n>] [--request-id <id>]",
        read_only: false,
        example: "papertiger finish F-441 \"Switched search to dual FTS5\" --commit HEAD",
    },
    VerbSpec {
        name: "record",
        aliases: &[],
        group: "write",
        summary: "Atomically log a retrospective completed task with its result and commits",
        usage: "papertiger record <title> --result <summary> [--kind <k>] [--plan <slug>] [--parent <id>] [--commit <rev|range>]...",
        read_only: false,
        example: "papertiger record \"Hotfix Windows path escape\" --kind bug --result \"Decoded %20\" --commit HEAD",
    },
    VerbSpec {
        name: "reopen",
        aliases: &[],
        group: "write",
        summary: "Reopen a completed, retired, or rejected task with required rationale",
        usage: "papertiger reopen <id> --why <reason> [--start]",
        read_only: false,
        example: "papertiger reopen F-441 --why \"Edge case found on Windows\"",
    },
    VerbSpec {
        name: "retire",
        aliases: &[],
        group: "write",
        summary: "Retire an obsolete open task (optionally superseding it `--into <id>`)",
        usage: "papertiger retire <id> --why <reason> [--into <id>]",
        read_only: false,
        example: "papertiger retire F-441 --why \"Superseded by F-450\" --into F-450",
    },
    VerbSpec {
        name: "reject",
        aliases: &[],
        group: "write",
        summary: "Reject an open task that will not be pursued",
        usage: "papertiger reject <id> --why <reason>",
        read_only: false,
        example: "papertiger reject P-12 --why \"Benchmark showed regression\"",
    },
    VerbSpec {
        name: "dep",
        aliases: &[],
        group: "write",
        summary: "Add or remove a prerequisite dependency edge (cycle-checked)",
        usage: "papertiger dep add <id> <needs-id> | papertiger dep remove <id> <needs-id>",
        read_only: false,
        example: "papertiger dep add F-10 F-9",
    },
    VerbSpec {
        name: "gate",
        aliases: &[],
        group: "write",
        summary: "Add, resolve (auto-hashing file: artifacts), waive, reopen, or remove verification gates",
        usage: "papertiger gate <add|resolve|waive|reopen|remove> <id> <name> [...]",
        read_only: false,
        example: "papertiger gate resolve F-441 tests --evidence note:@3050 --commit HEAD",
    },
    VerbSpec {
        name: "commit",
        aliases: &[],
        group: "write",
        summary: "Associate Git commit(s) (`HEAD`, hash, or range `HEAD~3..HEAD`) with a task",
        usage: "papertiger commit add <id> <rev|range> [--repo <name>] [--note <text>] | papertiger commit remove <id> <oid> [--repo <name>]",
        read_only: false,
        example: "papertiger commit add F-441 HEAD",
    },
    VerbSpec {
        name: "reference",
        aliases: &["ref"],
        group: "write",
        summary: "Attach or remove an external reference (PR, issue, ADR, review)",
        usage: "papertiger reference add <id> <kind> <locator> [--sha256 <hex>] [--note <text>] | papertiger reference remove <id> <kind> <locator>",
        read_only: false,
        example: "papertiger reference add F-441 pull_request https://github.com/org/repo/pull/82",
    },
    VerbSpec {
        name: "evidence",
        aliases: &[],
        group: "read",
        summary: "Verify gate evidence integrity and revision-aware applicability, or record standalone evidence receipts",
        usage: "papertiger evidence verify [<id>] | papertiger evidence record <id> <locator> [--gate <name>] [--commit <rev>] [--scope <path>]...",
        read_only: false,
        example: "papertiger evidence verify",
    },
    // Multiplayer & Portable Contracts
    VerbSpec {
        name: "swoop",
        aliases: &[],
        group: "multiplayer",
        read_only: true,
        summary: "Scan all open PR bases and recent merges online (GET only). Compare competing drafts and report missing evidence.",
        usage: "papertiger swoop --repo OWNER/REPO [--since RFC3339] [--required CONTEXT[@APP_ID]]... [--snapshot FILE|-]",
        example: "papertiger swoop --repo OWNER/REPO --json",
    },
    VerbSpec {
        name: "intake",
        aliases: &[],
        group: "multiplayer",
        summary: "Observe GitHub issues and dependencies online. Only a confirmed single-issue preview admits local work.",
        usage: "papertiger intake OWNER/REPO#N [--attach <id> [--adopt-plain | --operation OP] | --create --plan SLUG --kind KIND [--parent <id>]] [--confirm SNAPSHOT_SHA256] | intake --repo OWNER/REPO --scan [--state open|closed|all]",
        read_only: false,
        example: "papertiger intake OWNER/REPO#1",
    },
    VerbSpec {
        name: "public",
        aliases: &[],
        group: "multiplayer",
        summary: "View, curate or revoke public fields locally. Never sends.",
        usage: "papertiger public <id> [--title TEXT] [--outcome TEXT] [--acceptance TEXT]... [--scope PATH]... [--check TEXT]... [--proof TEXT]... [--parent ID] [--needs ID]... [--clear FIELD]... [--rev DIGEST] [--file FILE|-] [--revoke]",
        read_only: false,
        example: "papertiger public <id> --file draft.json",
    },
    VerbSpec {
        name: "share",
        aliases: &[],
        group: "multiplayer",
        summary: "GET destination and preview exact publication; confirm queues locally only",
        usage: "papertiger share <id> [--repo <owner/repo>] [--issue-format plain|redtape] [--dry-run | --confirm PLAN_SHA256]",
        read_only: false,
        example: "papertiger share <id> --dry-run",
    },
    VerbSpec {
        name: "sync",
        aliases: &[],
        group: "multiplayer",
        summary: "Pull and report only by default. --apply (--push) plus a confirmed digest enables approved creates and additive links. --recover revokes approvals offline",
        usage: "papertiger sync [--repo OWNER/REPO] [--apply --confirm PLAN_SHA256] | sync --recover",
        read_only: false,
        example: "papertiger sync",
    },
    VerbSpec {
        name: "conflicts",
        aliases: &[],
        group: "multiplayer",
        summary: "List unresolved (or all) remote reconciliation conflicts",
        usage: "papertiger conflicts [--all]",
        read_only: true,
        example: "papertiger conflicts",
    },
    VerbSpec {
        name: "resolve",
        aliases: &[],
        group: "multiplayer",
        summary: "Refetch issue and choose typed local values; no GitHub write",
        usage: "papertiger resolve <conflict-id> <keep_local|take_remote|merged> --rev TOKEN [--value-json JSON]",
        read_only: false,
        example: "papertiger resolve <conflict-id> take_remote --rev TOKEN",
    },
    VerbSpec {
        name: "public-brief",
        aliases: &[],
        group: "multiplayer",
        summary: "GET and recheck target and issue; render verified draft or patch-only worker brief with auto-derived defaults",
        usage: "papertiger public-brief <id> --refresh [--repo OWNER/REPO] [--ref BRANCH] [--base SHA] [--branch TOPIC] [--patch-only] [--policy plain|redtape] [--instructions FILE|-]",
        read_only: true,
        example: "papertiger public-brief <id> --repo owner/repo --refresh",
    },
    // Plans, Routing, Maintenance & Discovery
    VerbSpec {
        name: "plan",
        aliases: &[],
        group: "admin",
        summary: "List, create, or update plans",
        usage: "papertiger plan list | papertiger plan add <slug> <title> [--intent <text>] | papertiger plan edit <slug> [--title <t>] [--intent <i>] [--status <st>] [--why <text>]",
        read_only: false,
        example: "papertiger plan add core \"Core Architecture\"",
    },
    VerbSpec {
        name: "route",
        aliases: &[],
        group: "admin",
        summary: "Inspect, set, or clear repository authority routing",
        usage: "papertiger route show | papertiger route set <target> | papertiger route clear",
        read_only: false,
        example: "papertiger route show",
    },
    VerbSpec {
        name: "init",
        aliases: &[],
        group: "admin",
        summary: "Initialize v16 or migrate v14/v15 with a new verified backup",
        usage: "papertiger init [--backup NEW_PATH]",
        read_only: false,
        example: "papertiger init",
    },
    VerbSpec {
        name: "audit",
        aliases: &[],
        group: "admin",
        summary: "Verify write guards, foreign keys, DAG acyclicity, projections, and optional `--deep` hash chain",
        usage: "papertiger audit [--deep]",
        read_only: true,
        example: "papertiger audit --deep",
    },
    VerbSpec {
        name: "backup",
        aliases: &[],
        group: "admin",
        summary: "Create a SHA-256 verified SQLite online backup",
        usage: "papertiger backup <destination-path>",
        read_only: true,
        example: "papertiger backup state/backup.sqlite",
    },
    VerbSpec {
        name: "export",
        aliases: &[],
        group: "admin",
        summary: "Export a local JSON projection, not a recovery backup",
        usage: "papertiger export [--out <path>]",
        read_only: true,
        example: "papertiger export --out state/export.json",
    },
    VerbSpec {
        name: "import",
        aliases: &[],
        group: "admin",
        summary: "Import a local JSON projection, not multiplayer recovery, into an empty authority",
        usage: "papertiger import <path>",
        read_only: false,
        example: "papertiger import state/export.json",
    },
    VerbSpec {
        name: "repair-guards",
        aliases: &[],
        group: "admin",
        summary: "Reinstall canonical write-guard triggers and record an audited repair event",
        usage: "papertiger repair-guards --why <reason>",
        read_only: false,
        example: "papertiger repair-guards --why \"Restore guards after recovery\"",
    },
    VerbSpec {
        name: "history",
        aliases: &[],
        group: "admin",
        summary: "Quarantine damaged/accidental events from canonical views while keeping append-only provenance",
        usage: "papertiger history quarantine <event-id>... --why <reason>",
        read_only: false,
        example: "papertiger history quarantine 3044 --why \"Revert accidental probe\"",
    },
    VerbSpec {
        name: "commands",
        aliases: &["help"],
        group: "discover",
        summary: "Find commands matching keywords (compact keyword discovery)",
        usage: "papertiger commands [words...]",
        read_only: true,
        example: "papertiger commands sync conflict",
    },
    VerbSpec {
        name: "schema",
        aliases: &[],
        group: "discover",
        summary: "Print compact JSON contract for one verb (or verb index when omitted)",
        usage: "papertiger schema [<verb>]",
        read_only: true,
        example: "papertiger schema finish",
    },
    VerbSpec {
        name: "mcp",
        aliases: &[],
        group: "transport",
        summary: "Run synchronous stdio JSON-RPC 2.0 MCP server (9 outcome tools + resources)",
        usage: "papertiger mcp",
        read_only: false,
        example: "papertiger mcp",
    },
    VerbSpec {
        name: "hook",
        aliases: &[],
        group: "transport",
        summary: "Native Rust harness hooks (`session-start` emits compact <=120-token orientation)",
        usage: "papertiger hook session-start",
        read_only: true,
        example: "papertiger hook session-start",
    },
    VerbSpec {
        name: "install",
        aliases: &[],
        group: "admin",
        summary: "Install/update the single Papertiger binary, skills, and native Antigravity plugin (or verify with `--check`)",
        usage: "papertiger install [--check] [--skip-plugin]",
        read_only: false,
        example: "papertiger install --check",
    },
];

pub fn find_verb(name: &str) -> Option<&'static VerbSpec> {
    let lower = name.trim().to_ascii_lowercase();
    VERBS
        .iter()
        .find(|v| v.name == lower || v.aliases.contains(&lower.as_str()))
}

pub fn search_verbs(words: &[String]) -> Vec<&'static VerbSpec> {
    if words.is_empty() {
        return VERBS.iter().collect();
    }
    let lowered: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
    let mut scored: Vec<(usize, &'static VerbSpec)> = VERBS
        .iter()
        .filter_map(|v| {
            let mut score = 0usize;
            for w in &lowered {
                if v.name == w || v.aliases.contains(&w.as_str()) {
                    score += 10;
                } else if v.name.contains(w.as_str())
                    || v.aliases.iter().any(|a| a.contains(w.as_str()))
                {
                    score += 6;
                } else if v.group.contains(w.as_str()) {
                    score += 3;
                } else if v.summary.to_ascii_lowercase().contains(w.as_str())
                    || v.usage.to_ascii_lowercase().contains(w.as_str())
                {
                    score += 2;
                }
            }
            (score > 0).then_some((score, v))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(b.1.name)));
    scored.into_iter().map(|(_, v)| v).collect()
}

pub fn verb_schema_json(verb: Option<&str>) -> serde_json::Value {
    match verb {
        None => serde_json::json!({
            "schema": "papertiger.catalog.v2",
            "verbs": VERBS.iter().map(|v| serde_json::json!({
                "name": v.name,
                "aliases": v.aliases,
                "group": v.group,
                "read_only": v.read_only,
                "summary": v.summary,
            })).collect::<Vec<_>>(),
            "hint": "run `papertiger schema <verb>` for detailed usage and example"
        }),
        Some(name) => match find_verb(name) {
            Some(v) => serde_json::json!({
                "schema": "papertiger.verb.v2",
                "name": v.name,
                "aliases": v.aliases,
                "group": v.group,
                "read_only": v.read_only,
                "summary": v.summary,
                "usage": v.usage,
                "example": v.example,
            }),
            None => serde_json::json!({
                "error": format!("unknown verb '{name}'"),
                "matches": search_verbs(&[name.to_owned()]).iter().take(5).map(|v| v.name).collect::<Vec<_>>(),
            }),
        },
    }
}
