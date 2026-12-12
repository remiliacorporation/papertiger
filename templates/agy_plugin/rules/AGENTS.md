# Papertiger

Use `papertiger` as the durable planner across sessions, repos, and worktrees:

- Orient with `papertiger orient` or `papertiger inbox`; existing project authority wins (never `init` over missing history or inside worktrees).
- Claim with `papertiger start <id>` or `claim --next`; close with `papertiger finish <id> "<result>" --commit HEAD` (or `record` for retrospective work).
- Keep Papertiger handles and session IDs out of shared Git commits, PRs, and public docs.
