# Papertiger

Use `papertiger` as the durable project planner across sessions, repositories, and worktrees:

- Before multi-step, cross-session, or tracked engineering work, orient with `papertiger route show`, `papertiger status`, or `papertiger focus`. Resume existing in-progress tasks (`papertiger show <N>` / `brief <N>`) instead of creating duplicates.
- Existing project/domain authority wins (including from linked worktrees and routed companion repositories). Never run `papertiger init` to replace missing history or create duplicate planners inside worktrees or routed repos.
- Claim work with `papertiger start <N>` before editing; pass `--model <your exact model id>` on every mutation (never `human` or `runtime`).
- Record commits representing an outcome with `papertiger commit add <N> <full-oid>` before `papertiger done <N> "..."`, leave a handoff `papertiger note <N> "..."` (or `reopen`) if stopping incomplete, and run `papertiger audit` after planning changes.
- Keep Papertiger task handles inside Papertiger and out of shared Git commits, pull requests, and release notes.
