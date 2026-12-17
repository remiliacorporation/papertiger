---
name: papertiger
description: Use to orient, claim ready tasks, record durable progress and evidence, and sync clean GitHub issues across sessions and worktrees. Skip small untracked edits.
---

# Papertiger

Local-first SQLite task planner with sub-millisecond FTS5 search, revision-aware evidence verification, and zero-lock-in GitHub multiplayer.

## Core Loop

1. **Orient first**: `papertiger orient` (or `papertiger inbox` for attention triage). Use `papertiger route show` if authority discovery is unclear. Existing project/domain authority wins across linked worktrees and routed repos — never run `papertiger init` to replace missing history.
2. **Inspect & search**: `papertiger find "<query>" [--near <id>]`, `papertiger show <id>`, `papertiger brief <id>` (strictly subtree-bounded).
3. **Claim before editing**: `papertiger start <id>` or `papertiger claim --next`. Create work with `papertiger new "<title>" --kind <kind> [--parent <id>]` or batch trees with `papertiger decompose`.
4. **Track progress & proof**:
   - Durable note: `papertiger note <id> "<finding or handoff>"`
   - Verification gate: `papertiger gate resolve <id> <name> --evidence <file:...|note:@id|commit:oid>`
   - Verify evidence freshness: `papertiger evidence verify [<id>]`
5. **Close honestly**: `papertiger finish <id> "<outcome>" --commit HEAD` (refuses unstarted tasks, empty results, open gates/deps/children, and unresolved blocking conflicts). For retrospective work already landed, use `papertiger record "<title>" --result "<outcome>" --commit HEAD`.
6. **Multiplayer (zero colleague lock-in)**:
   - `papertiger swoop --repo OWNER/REPO` scans PRs, including drafts and recent merges, without writes. Compare overlaps and verify receipts manually.
   - Observe with `papertiger intake OWNER/REPO#N`. Preview an explicit `--attach <id>` or `--create --plan SLUG --kind KIND`, then confirm only the reviewed snapshot. Closed is not verified.
   - `papertiger sync` pulls partial observations for confirmed issues only. After a restore use local `sync --recover` before reviewing remote work. Inspect `papertiger conflicts`. `public` curates local fields. `share` previews via GET; confirmation queues only. Reviewed plain issues reconcile into public fields only. `resolve` checks a fresh remote revision; differing choices await manual readback. Changed obligations require fresh local proof. `public-brief` requires explicit instructions and online `--refresh`; publication delivery is disabled.

## Discoverability & Rules

- Find commands on demand: `papertiger commands [words...]` or `papertiger schema <verb>`.
- Use `--format agent` (or `--json`) for compact machine output; `papertiger mcp` exposes 9 outcome tools over stdio JSON-RPC.
- Keep local Papertiger handles (`F-441`, `G-447`) and session IDs out of shared Git commits, pull requests, and release notes.
- Run `papertiger audit` after significant planning edits.
