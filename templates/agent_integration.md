# Papertiger 2.0 Agent Operating Contract

- **Authority**: Single SQLite WAL file (`state/papertiger.sqlite`, schema v16) per project/domain. Linked worktrees and routed companion repos resolve to the canonical authority automatically without spawning subprocesses.
- **Read-only vs write separation**: Read commands (`orient`, `inbox`, `focus`, `find`, `show`, `brief`, `list`, `tree`, `log`, `stats`, `audit`, `evidence verify`, `conflicts`) open with `SQLITE_OPEN_READ_ONLY`. Writes run inside one `BEGIN IMMEDIATE` transaction with admission triggers and O(1) chained SHA-256 commitments.
- **Provenance**: Session, harness, actor, and optional model are resolved automatically from environment or optional flags (`--actor`, `--model`, `--session`). Missing `--model` is never an error.
- **Completion discipline**: `finish` (`done`) requires `in_progress`, a non-empty outcome summary, zero open children/deps/gates, and zero unresolved proof-invalidating remote conflicts. Retrospective completed work uses `record`.
- **Evidence**: Gates support `file:` (auto-hashed at resolution), `note:@<event_id>` (verified against `canonical_events`), `commit:<oid>`, and `pr:`/`https:`. Applicability uses exact-commit checking by default or declared-scope `git diff --name-only` path matching.
- **Multiplayer**: `sync` pulls partial observations for confirmed bindings only. After restoring a backup run `sync --recover` locally to invalidate approvals; JSON export is not recovery. It never publishes or imports tasks. `share`, `resolve` and `public-brief` are disabled.
- **Interfaces**: CLI (`--format human|agent|json`), discovery (`commands [words]`, `schema [<verb>]`), native Rust hook (`hook session-start`), and stdio JSON-RPC 2.0 MCP server (`mcp`).
