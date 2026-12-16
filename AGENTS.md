# Papertiger — Agent Instructions

Local-first SQLite task planner (`papertiger`) with sub-millisecond FTS5 search,
revision-aware evidence verification, native stdio MCP, and zero-lock-in GitHub
multiplayer. Single Rust binary, seven modular workspace crates, no server.

## How To Use This File

This file is the always-loaded repository contract. Load operational details
only when needed:

- **Planner usage**: `templates/skills/papertiger/SKILL.md` and
  `templates/agent_integration.md`.
- **Architecture boundaries**: `.config/boundaries` (enforced on every
  `cargo test` by `crates/papertiger-cli/tests/boundaries.rs`).
- **Live truth**: `papertiger orient` / `inbox` / `show <id>`, never markdown.
  This repository's authority is `state/papertiger.sqlite` (binary schema v16).

**Do not grow this file with operational detail.** Keep `AGENTS.md` and
`CLAUDE.md` byte-identical and each under 32 KiB.

## Hard Rules

- **Never run `git clean` in this repository.** `state/` is Git-ignored:
  `-x`/`-X` irrecoverably deletes `state/papertiger.sqlite`. Delete explicit
  paths with `rm -f`; never sweep.
- `state/papertiger.sqlite` is mutated **only** through `papertiger` commands
  and `papertiger-store` public APIs (enforced by SQLite admission triggers).
  If a database is missing or schema-empty where work clearly existed, stop and
  ask the operator; never initialize a fresh authority over missing history.
- `papertiger init` is the only schema migration path (`v14/v15 -> v16` runs
  in-place and losslessly). Read commands refuse older schemas with the exact
  command to run; use `init --backup <new-path>` deliberately.
- One canonical planning worktree owns the DB. Linked worktrees and routed
  companion repos resolve to the canonical authority automatically; never
  initialize a second planner inside a linked worktree.
- Keep Papertiger task handles (`F-441`, `G-447`) and agent session IDs out of
  shared Git commits, pull requests, changelogs, and public issue bodies.

## Coding & Architecture Contract

- Toolchain is pinned by `rust-toolchain.toml` (`rust-version = "1.95"`). Run
  `## Verification` before claiming done; clippy warnings are defects.
- **Workspace modularity**: All 7 crates (`papertiger-core`, `papertiger-store`,
  `papertiger-git`, `papertiger-github`, `papertiger-ops`, `papertiger-mcp`,
  `papertiger-cli`) obey `.config/boundaries`, `#![forbid(unsafe_code)]`, and
  minimal external dependencies (`rusqlite`, `serde`, `serde_json` only).
- **Fail-closed standard**: No error swallowing, no silent fallbacks, no
  overwriting concurrent remote edits. `finish`/`done` refuses unstarted
  `proposed` tasks, blank outcomes, open gates/deps/children, and unresolved
  proof-invalidating remote conflicts; use `record` for retrospective work.
- **Doc–code honesty**: `README.md`, `SKILL.md`, and `CHANGELOG.md` state
  capabilities in the present tense only when code enforces them and tests prove
  them.
- **Zero-lock-in multiplayer**: `share` compiles leak-checked `work.contract.v1`
  items into clean native GitHub Issues/Sub-issues/`blocked_by` with zero
  Papertiger markup. Colleagues who never install Papertiger edit GitHub
  normally; `sync` reconciles via 3-way merge and materializes explicit
  `work_conflicts` rather than clobbering edits.

## Verification

    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
    papertiger audit --deep
