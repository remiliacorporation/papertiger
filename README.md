# Papertiger

**Local-first SQLite task planning and zero-lock-in GitHub sync for engineers and coding agents.**

Long-running engineering work outlives any single chat window, branch, or terminal session. Markdown TODO lists go stale, issue trackers force online round-trips for every small decision, and agent sessions lose track of what was actually verified versus what was merely attempted.

Papertiger keeps your plan in a single local SQLite database (`state/papertiger.sqlite`) shared automatically across Git worktrees and companion repositories. It runs as one self-contained Rust binary with no server, no background daemon, and no cloud account required—and when you are ready to collaborate, it projects selected tasks onto ordinary GitHub Issues and PRs that teammates can work with normally without ever installing Papertiger.

---

## Why Papertiger?

- **Built for real multi-session and multi-worktree work:** One canonical database per project automatically serves every linked Git worktree and routed companion repository, with atomic task claiming (`claim --next`) and lease expiry so parallel agents do not step on each other.
- **Evidence that stays honest after code changes:** Closing work (`finish`) refuses unstarted tasks, blank outcomes, open gates, unfinished children, and unresolved remote conflicts. Verification evidence can point to hashed files, recorded notes, Git commits, or PRs—and `evidence verify` checks `git diff` against declared files to flag stale proofs after later commits.
- **Sub-millisecond reads and hybrid search:** Materialized task and plan summaries make `orient` and `inbox` instant even on databases with thousands of tasks. `find` combines exact handle/commit/URL/tag lookups, dual SQLite FTS5 indexes with code-aware tokenization (`CamelCase`, `snake_case`, file paths), typo fallback, and graph-proximity ranking (`--near`).
- **Multiplayer without tool lock-in:** `share` publishes chosen task subtrees to GitHub as clean, standard Issues, sub-issues, and `blocked_by` dependencies—checked automatically to prevent private task handles, local file paths, or internal notes from leaking. Teammates edit Issues and open PRs on GitHub as usual; `sync` reconciles changes via 3-way merge, imports teammate-created sub-issues, surfaces PRs in your local `inbox`, and flags real conflicts instead of silently overwriting anyone's edits.
- **Low token overhead for coding agents:** Compact `--format agent` views, subtree-bounded `brief` output, on-demand command/schema lookup (`commands`, `schema`), a fast native Rust `SessionStart` hook, and a built-in stdio MCP server (`papertiger mcp`) keep context windows lean across Claude Code, Codex, Antigravity, Pi, OpenCode, and Cursor.
- **Minimal footprint:** Single native Rust binary, `#![forbid(unsafe_code)]`, and three direct external dependencies (`rusqlite`, `serde`, `serde_json`).

---

## Quick Start

```bash
# Initialize a project database (or upgrade an existing 1.0 database in place)
papertiger init
papertiger plan add core "Core Platform"

# Create a task, claim it, record progress and verification, then finish
papertiger new "Add streaming parser" --kind feature --priority now
papertiger claim --next
papertiger note F-1 "Implemented zero-copy frame reader and edge-case tests"
papertiger gate add F-1 tests test "cargo test --workspace passes"
papertiger gate resolve F-1 tests --evidence note:@3 --commit HEAD
papertiger finish F-1 "Streaming parser landed and verified" --commit HEAD

# Orient at the start of a new session, search history, or verify integrity
papertiger orient
papertiger find "frame reader"
papertiger audit --deep
```

Already finished work before opening the planner? Use `papertiger record` to log retrospective outcomes cleanly without bypassing `finish` guardrails on active tasks.

---

## Collaborating on GitHub (Zero Lock-In)

When part of your local plan belongs in a shared repository, publish only that subtree via the GitHub CLI (`gh`):

```bash
# Preview the clean public issues that will be created (private probes and local tags are skipped)
papertiger share G-1 --dry-run

# Queue publication and synchronize with GitHub Issues and PRs
papertiger share G-1
papertiger sync

# Review incoming teammate PRs, edits, and any 3-way merge conflicts
papertiger inbox
papertiger conflicts
papertiger resolve <conflict-id> take_remote

# Generate a self-contained public brief for a collaborator or external worker
papertiger public-brief F-1
```

Colleagues never see Papertiger markup or internal task IDs in GitHub issues. Everything they edit or open on GitHub reconciles cleanly back into your local planner on the next `papertiger sync`.

---

## Installation & Agent Harnesses

### Prebuilt releases

Download the archive for your platform from [GitHub Releases](https://github.com/remiliacorporation/papertiger/releases) (`windows-x86_64`, `linux-x86_64`, `linux-arm64`, `macos-arm64`, or `macos-x86_64`), verify its checksum against `SHA256SUMS.txt` (or the adjacent `.sha256` file), unpack it, and run:

```bash
./papertiger/bin/papertiger install
```

### Build and install from source

Requires Rust `1.95` or newer (pinned in `rust-toolchain.toml`):

```bash
cargo build --release --workspace --bins
./target/release/papertiger install
```

`papertiger install` installs the binary to `~/.local/bin`, syncs the agent skill to `~/.agents/skills/papertiger` (plus `~/.claude/skills/papertiger` and `~/.gemini/skills/papertiger` when present), and configures the native Antigravity plugin. Verify every installed copy at any time with:

```bash
papertiger install --check
```

### Hooks and MCP

- **Session-start hook:** `papertiger hook session-start` (or `--target claude` for Claude Code, `--target plain` for scripts) inspects the active repository in milliseconds and emits a compact summary of active and ready tasks—or empty output outside Papertiger repositories.
- **MCP server:** `papertiger mcp` runs a synchronous stdio JSON-RPC 2.0 server exposing nine outcome-oriented tools and read-only resources for MCP-capable clients.

### Upgrading from Papertiger 1.0

Papertiger 2.0 migrates schema v14 databases to v15 losslessly in place. Take a backup first, then run `init`:

```bash
papertiger backup --output state/papertiger-v14-backup.sqlite
papertiger init
papertiger audit --deep
```

Legacy `papertiger-mise` from 1.0 was retired in 2.0 and remains preserved at Git tag `archive/mise-v1`.

---

## Architecture

Papertiger is organized into seven role-bounded Rust crates enforced automatically on every `cargo test` via `.config/boundaries`:

| Crate | Role | Responsibility |
| --- | --- | --- |
| `papertiger-core` | `core` | Domain types, pure-Rust SHA-256, RFC 3339 / UUIDv7, code-aware tokenizer, leak guard, 3-way merge |
| `papertiger-store` | `store` | SQLite WAL + dual FTS5 storage, v14→v15 migration, write guards, projections, search, audit, backup |
| `papertiger-git` | `adapter` | Zero-subprocess `.git` / worktree / route discovery and Git commit/diff plumbing |
| `papertiger-github` | `adapter` | `gh` CLI transport, crash-resumable outbox, 3-way reconciliation, collaborator sub-issue import |
| `papertiger-ops` | `verbs` | Unified verb catalog (`commands` / `schema`), session metadata, dispatcher, output formatters |
| `papertiger-mcp` | `transport` | Synchronous stdio JSON-RPC 2.0 MCP server over `papertiger-ops` |
| `papertiger-cli` | `bin` | Single CLI binary, native `hook session-start`, and self-contained `install` |

---

## License

Licensed under the GNU Affero General Public License, version 3 only (`AGPL-3.0-only`); see [LICENSE](LICENSE).
Distributions include [LICENSE](LICENSE), [LICENSE-SSL](LICENSE-SSL), and [LICENSE-VPL](LICENSE-VPL).
