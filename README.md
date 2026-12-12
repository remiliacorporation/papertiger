# Papertiger

Local-first SQLite task planner and zero-lock-in GitHub multiplayer coordinator for human engineers and coding agents.

Papertiger 2.0 ships as a single native Rust binary with three direct external dependencies (`rusqlite`, `serde`, `serde_json`), `#![forbid(unsafe_code)]` across all seven workspace crates, zero server processes, and lossless schema upgrades from Papertiger 1.0 (`v14 -> v15`).

## Highlights

- **Sub-millisecond reads & hybrid search**: Materialized `task_summary`/`plan_summary` projections, O(1) chained SHA-256 `event_commitments`, zero-subprocess `.git`/worktree authority discovery, and 3-stage hybrid search (exact handles/commits/URLs/tags → dual FTS5 `task_fts` + `event_fts` with engineering tokenization → bounded typo fallback + `--near` graph proximity).
- **Fail-closed execution & evidence**: Single-transaction `BEGIN IMMEDIATE` writes with SQLite admission triggers, atomic `claim --next` with lease expiry, strict `finish`/`done` refusal on unstarted tasks or open obligations (`record` for retrospective work), and 4-judgment evidence verification (`Integrity`, `Applicability`, `Outcome`, `Authority`) across `file:` (auto-hashed), `note:@<event_id>`, `commit:<oid>`, and `pr:` with exact-commit and declared-scope `git diff` staleness detection.
- **Zero-lock-in multiplayer via native GitHub**: `share` compiles leak-checked `work.contract.v1` subtrees into clean, ordinary GitHub Issues, sub-issues, and `blocked_by` links with zero Papertiger markup or private data. Colleagues and external orchestrators (such as Politburo) work directly on GitHub Issues and PRs without installing Papertiger; `sync` drains the crash-resumable outbox, observes PRs into `inbox`, runs honest 3-way merges, imports colleague-created sub-issues, and materializes explicit `work_conflicts` rather than overwriting concurrent edits.
- **Ultra-low token footprint across every harness**: `--format agent` compact output, strictly subtree-bounded `brief`, on-demand `commands [words]` and per-verb `schema <verb>`, native Rust `papertiger hook session-start` (zero Node.js, ≤120 tokens), and synchronous stdio JSON-RPC 2.0 MCP server (`papertiger mcp`) exposing 9 outcome tools + resources.

## Quick Start

```bash
# Initialize a project authority (or migrate an existing v14 DB losslessly)
papertiger init
papertiger plan add core "Core Platform"

# Orient, create, claim, track, verify, and close
papertiger orient --format agent
papertiger new "Build hybrid FTS5 search" --kind feature --priority now
papertiger claim --next
papertiger note F-1 "Indexed task_fts + event_fts with engineering tokenizer"
papertiger gate add F-1 tests test "cargo test --workspace passes"
papertiger gate resolve F-1 tests --evidence note:@3 --commit HEAD
papertiger finish F-1 "Dual FTS5 search live and verified" --commit HEAD
papertiger audit --deep
```

## Multiplayer Sync (GitHub via `gh`)

```bash
# Preview leak-checked public issues (skips private probes and local-only tags)
papertiger share G-1 --dry-run

# Queue publication and synchronize with GitHub Issues/PRs
papertiger share G-1
papertiger sync

# Inspect attention buckets (including colleague/Politburo PRs and conflicts)
papertiger inbox
papertiger conflicts
papertiger resolve <conflict-id> take_remote

# Generate a self-contained public worker brief with zero private leaks
papertiger public-brief F-1
```

## Installation & Harnesses

```bash
# Build and install binary, skills (~/.agents, ~/.claude, ~/.gemini), and native Antigravity plugin
cargo build --release --workspace --bins
./target/release/papertiger install

# Verify installed copies from anywhere on PATH
papertiger install --check

# Start stdio JSON-RPC 2.0 MCP server (9 outcome tools + resources)
papertiger mcp
```

## Architecture

Seven role-bounded crates enforced by `.config/boundaries` on every `cargo test`:

| Crate | Role | Responsibility |
| --- | --- | --- |
| `papertiger-core` | `core` | Domain types, pure-Rust SHA-256, RFC3339/UUIDv7, engineering tokenizer, leak guard, `work.contract.v1`, 3-way merge |
| `papertiger-store` | `store` | SQLite WAL + dual FTS5 authority, v14→v15 migration, admission guards, incremental projections, search, audit, backup |
| `papertiger-git` | `adapter` | Zero-subprocess `.git`/worktree/route discovery and `git` rev/range/diff plumbing |
| `papertiger-github` | `adapter` | Native `gh` CLI transport, crash-resumable outbox, 3-way reconciliation, colleague sub-issue import |
| `papertiger-ops` | `verbs` | Unified verb catalog (`commands`/`schema`), session resolver, dispatcher, `human`/`agent`/`json` formatters |
| `papertiger-mcp` | `transport` | Synchronous stdio JSON-RPC 2.0 MCP server over `papertiger-ops` |
| `papertiger-cli` | `bin` | Single binary, owned table-driven CLI parser, native Rust `hook session-start`, self-contained `install` |

Legacy `papertiger-mise` from 1.0 was retired in 2.0 and remains preserved at Git tag `archive/mise-v1`.

## License

AGPL-3.0-only (see `LICENSE`).
