# Papertiger

**Local-first SQLite task planning and zero-lock-in GitHub sync for engineers and coding agents.**

Long-running engineering work outlives any single chat window, branch, or terminal session. Markdown TODO lists go stale, issue trackers force online round-trips for every small decision, and agent sessions lose track of what was actually verified versus what was merely attempted.

Papertiger keeps your plan in a single local SQLite database (`state/papertiger.sqlite`) shared automatically across Git worktrees and companion repositories. It runs as one self-contained Rust binary with no server, no background daemon, and no cloud account required.

---

## Why Papertiger?

- **Built for real multi-session and multi-worktree work:** One canonical database per project automatically serves every linked Git worktree and routed companion repository, with atomic task claiming (`claim --next`) and lease expiry so parallel agents do not step on each other.
- **Evidence that stays honest after code changes:** Closing work (`finish`) refuses unstarted tasks, blank outcomes, open gates, unfinished children, and unresolved remote conflicts. Verification evidence can point to hashed files, recorded notes, Git commits, or PRs—and `evidence verify` checks `git diff` against declared files to flag stale proofs after later commits.
- **Sub-millisecond reads and hybrid search:** Materialized task and plan summaries make `orient` and `inbox` instant even on databases with thousands of tasks. `find` combines exact handle/commit/URL/tag lookups, dual SQLite FTS5 indexes with code-aware tokenization (`CamelCase`, `snake_case`, file paths), typo fallback, and graph-proximity ranking (`--near`).
- **GitHub observations:** Explicit `sync` refreshes local observations of identity-confirmed issues. It never writes to GitHub.
- **Low token overhead for coding agents:** Compact `--format agent` views, subtree-bounded `brief` output, on-demand command/schema lookup (`commands`, `schema`), a fast native Rust `SessionStart` hook, and a built-in stdio MCP server (`papertiger mcp`) keep context windows lean across Claude Code, Codex, Antigravity, Pi, OpenCode, and Cursor.
- **Minimal footprint:** Single native Rust binary, `#![forbid(unsafe_code)]`, and three direct external dependencies (`rusqlite`, `serde`, `serde_json`).

---

## Quick Start

```bash
# Initialize a new project database (see below for upgrades)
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

Run `papertiger sync --repo OWNER/REPO` to fetch observations via `gh` for confirmed issue bindings. This uses GitHub.com REST reads via `gh`: repository identity, issue details, paginated timeline, children and blockers, parent lookup where necessary, and linked pull requests. Traversal includes unbound and cross-repository issues, up to 128 nodes per root. Missing permissions, unknown parents, incomplete graphs and unverified closures do not count as settlement. Inspect local disagreements with `papertiger conflicts`.

Use `papertiger intake OWNER/REPO#N` for observation without a planner, or `papertiger intake --repo OWNER/REPO --scan --state open` for discovery. Neither creates tasks. Add `--attach <id>` or `--create --plan SLUG --kind KIND` to a single issue for a preview, then repeat with `--confirm SNAPSHOT_SHA256` to refetch and admit that exact intent locally. Only an open issue can create a task. Attach never replaces private task text. Imported work remains unreviewed; adopting canonical plain text requires separately curated, matching fields. A closed issue never finishes a task. In MCP use `pt_sync` with `action: "intake"` and the same options as typed arguments.

### Reviewing concurrent work

`papertiger swoop --repo OWNER/REPO --json` is an online, GET-only scan, not an atomic snapshot. It needs no local database. It pages open PRs across all bases, closed PRs for recent merges (default seven days, override `--since RFC3339`), and open issues for links. Directly linked older merges can also appear. Expect additional calls for linked graphs, PR detail before and after files, reviews, exact-head statuses, check runs, classic checks, effective rules and a final inventory check. The report counts `gh api` invocations, not internal pagination requests.

Use repeated `--required CONTEXT@APP_ID` to add constraints, not replace policy. Missing policy, stale SHA and ambiguous producers cannot prove green. `--snapshot FILE` accepts prior JSON to reuse complete, matching file pairs only; external data is advisory, never cached implicitly. Treat the report as local: it includes paths and contributor metadata. Clusters suggest comparisons, not winners. Neither passing checks nor a merge proves settlement; verify the exact pushed-SHA receipt separately. No CI, comments, assignment or merge is performed.

A refresh retains the observed title, nullable body, remote timestamp and digest separately from local task text. Only a plain body that renders back to exactly the same bytes and fields qualifies as a complete plain projection. That does not grant ownership. Hand-written and form-style Redtape tasks, generated packs, comments, unknown sections and free prose remain observation-only. A Done-check is untrusted text, not a command to run or evidence of success.

Author each included task with `public <id> --title TEXT --outcome TEXT` or a strict JSON `--file`. Lists replace prior values. Review the exact destination, visibility, issue bytes and native edges with `share <id> --repo OWNER/REPO`; repeat with `--confirm PLAN_SHA256` to queue locally. `public <id> --revoke` cancels unsent work, not remote history. Review prose yourself: pattern checks cannot recognize all private content.

Use `conflicts` to inspect typed values, then `resolve <conflict-id> take_remote --rev TOKEN`, `keep_local` or `merged --value-json JSON` with a tagged field and value. Structural holds require observation or repair. `public-obligations` is a managed review gate: supply passing local evidence at a pinned commit. A checkbox or an issue edit is not evidence.

`papertiger public-brief <id> --repo OWNER/REPO --ref main --instructions worker.json --refresh` reads the selected repository, branch tip and any bound issue graph twice. Supply `--base SHA` to pin an expected tip. It never uses the current checkout as a base. Curate scope, acceptance, checks and proof first. An unfiled plain brief is possible only without bindings. A prerequisite needs completed local work and reviewed public commit evidence matching its managed review; missing or ambiguous evidence stops delegation. The open-head scan in the file is your reviewed input, not a live PR scan. Example instructions (replace values after review):

```json
{
  "tools": ["Git 2.45"], "bootstrap": ["git status"],
  "exclusions": [], "owned": ["docs/"], "new_paths": [],
  "shared": [], "shared_editor": "none", "neighbors": [],
  "scanned_at": "2026-12-17T00:00:00Z", "coverage": "complete",
  "branch": "worker/guide", "review_utc": "2026-12-17T01:00:00Z",
  "time_stop": "30 minutes", "spend_stop": "zero",
  "integration_owner": "maintainer", "return_channel": "review thread",
  "policy": "plain", "allow_draft": false
}
```

Refresh never drains queued work, changes task prose, imports children or updates GitHub. `public` curates local fields. `share` previews via GET; confirmation queues only. Reviewed plain issues reconcile into public fields only. `resolve` checks a fresh remote revision; differing choices await manual readback. Changed obligations require fresh local proof. `public-brief` requires explicit instructions and online `--refresh`; publication delivery is disabled. Keep manual changes on GitHub; a read followed by a write cannot guarantee that nobody else edited the issue in between.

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

### Backups, upgrades and recovery

Use `papertiger backup --output NEW_PATH` for a verified SQLite snapshot. JSON `export`/`import` is a local projection, **not** a recovery format: it omits multiplayer state. Never initialize over a missing planner.

For an identified v14 or v15 authority, `init --backup` reserves a writer, verifies a new backup of the old schema, then migrates in one transaction. Plain `init` cannot upgrade. Use a new destination each time:

```bash
papertiger --db SOURCE init --backup NEW_PATH
papertiger --db SOURCE audit --deep
```

Migration retains old issue identities, observations, conflicts and operations for review. It does not confirm old bases or replay queued work. `conflicts` lists local review holds. Legacy bindings are skipped by pull until their identities can be confirmed. In `show`, only one confirmed destination gives a single URL; multiple URLs are listed separately.

Stop all writers before restoring. A v16 online backup carries a restore marker on the copy, not the source. On the restored authority run `papertiger sync --recover` **locally**, then `audit --deep`. Recovery revokes approvals, marks observations stale and treats pending creates as uncertain: the original could have sent them after the backup. Verify remote identities before any new review. An external byte copy has no reliable restore marker: use the same recovery procedure and never operate two copies as independent publishers.

Legacy `papertiger-mise` from 1.0 was retired in 2.0 and remains preserved at Git tag `archive/mise-v1`.

---

## Architecture

Papertiger is organized into seven role-bounded Rust crates enforced automatically on every `cargo test` via `.config/boundaries`:

| Crate | Role | Responsibility |
| --- | --- | --- |
| `papertiger-core` | `core` | Domain types, pure-Rust SHA-256, RFC 3339 / UUIDv7, code-aware tokenizer, leak guard, 3-way merge |
| `papertiger-store` | `store` | SQLite WAL + dual FTS5 storage, v14/v15→v16 migration, write guards, projections, search, audit, backup |
| `papertiger-git` | `adapter` | Zero-subprocess `.git` / worktree / route discovery and Git commit/diff plumbing |
| `papertiger-github` | `adapter` | Pull-only `gh` CLI transport and observations |
| `papertiger-ops` | `verbs` | Unified verb catalog (`commands` / `schema`), session metadata, dispatcher, output formatters |
| `papertiger-mcp` | `transport` | Synchronous stdio JSON-RPC 2.0 MCP server over `papertiger-ops` |
| `papertiger-cli` | `bin` | Single CLI binary, native `hook session-start`, and self-contained `install` |

---

## License

Licensed under the GNU Affero General Public License, version 3 only (`AGPL-3.0-only`); see [LICENSE](LICENSE).
Distributions include [LICENSE](LICENSE), [LICENSE-SSL](LICENSE-SSL), and [LICENSE-VPL](LICENSE-VPL).
