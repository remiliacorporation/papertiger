//! Crisp wire formatters (`human`, `agent`, `json`) with answer-first brevity and zero bloat.

use std::fmt::Write as _;

use papertiger_core::{
    CompactTask, EvidenceApplicability, EvidenceIntegrity, OutputFormat, Priority,
};
use papertiger_store::schema::InitOutcome;

use crate::dispatch::Outcome;

pub fn render_outcome(outcome: &Outcome, format: OutputFormat) -> String {
    match format {
        OutputFormat::Json => render_json(outcome),
        OutputFormat::Agent => render_agent(outcome),
        OutputFormat::Human => render_human(outcome),
    }
}

fn render_json(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Schema(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".into()),
        Outcome::Export {
            written_to: None,
            payload: Some(p),
        } => serde_json::to_string(p).unwrap_or_else(|_| "{}".into()),
        Outcome::Show(d) => {
            let last_at = d
                .recent_events
                .first()
                .map(|e| e.at.as_str())
                .unwrap_or(d.task.updated_at.as_str());
            let pickup = d.pickup_at.as_ref().map(|at| {
                serde_json::json!({
                    "at": at,
                    "session": d.task.claim_session,
                })
            });
            let mut v = serde_json::json!({
                "schema": "papertiger.task_context.v9",
                "task": d.task,
                "parent": d.parent_ref,
                "replacement": d.replacement_ref,
                "ancestry": d.ancestry_refs,
                "children": d.children,
                "dependencies": d.dep_refs,
                "dependents": d.dependents,
                "gates": d.gates,
                "tags": d.tags,
                "commit_associations": d.commits,
                "external_references": d.references,
                "recent_events": d.recent_events,
                "latest_note": d.latest_note,
                "pickup": pickup,
                "activity": { "last_event": { "at": last_at } },
                "work_url": d.work_url,
                "open_conflicts": d.open_conflicts,
            });
            if !d.work_urls.is_empty() {
                v["work_urls"] = serde_json::json!(d.work_urls);
            }
            serde_json::to_string(&v).unwrap_or_else(|_| "{}".into())
        }
        Outcome::List(p) => {
            let tasks: Vec<serde_json::Value> = p
                .items
                .iter()
                .map(|t| serde_json::json!({ "task": t }))
                .collect();
            let next_cursor = p.next_offset.map(|n| n.to_string());
            let v = serde_json::json!({
                "schema": "papertiger.task_list.v2",
                "plan": {
                    "slug": p.plan_slug.as_deref().unwrap_or(""),
                    "title": p.plan_title.as_deref().unwrap_or(""),
                },
                "total": p.total,
                "limit": p.limit,
                "offset": p.offset,
                "next_offset": p.next_offset,
                "next_cursor": next_cursor,
                "tasks": tasks,
                "items": p.items,
            });
            serde_json::to_string(&v).unwrap_or_else(|_| "{}".into())
        }
        Outcome::Mutation(r) => {
            let events = match (r.seq, r.handle.as_deref()) {
                (Some(seq), Some(handle)) => vec![serde_json::json!({
                    "event_id": r.event_id,
                    "task": { "seq": seq, "handle": handle },
                })],
                _ => vec![serde_json::json!({ "event_id": r.event_id })],
            };
            let v = serde_json::json!({
                "schema": "papertiger.mutation.v2",
                "event_id": r.event_id,
                "seq": r.seq,
                "handle": r.handle,
                "revision": r.revision,
                "claim_epoch": r.claim_epoch,
                "plan": r.plan,
                "detail": r.detail,
                "replayed": r.replayed,
                "events": events,
            });
            serde_json::to_string(&v).unwrap_or_else(|_| "{}".into())
        }
        Outcome::Decompose(d) => {
            let created: Vec<serde_json::Value> = d
                .created
                .iter()
                .map(|(key, handle, seq)| {
                    serde_json::json!({ "key": key, "handle": handle, "seq": seq })
                })
                .collect();
            let v = serde_json::json!({
                "schema": "papertiger.decompose.v2",
                "plan": d.plan,
                "event_id": d.event_id,
                "created": created,
            });
            serde_json::to_string(&v).unwrap_or_else(|_| "{}".into())
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
    }
}

fn fmt_compact_line(t: &CompactTask, show_plan: bool) -> String {
    let mut s = String::new();
    let prio = match t.priority {
        Priority::Now => " [now]",
        Priority::Next => "",
        Priority::Later => " [later]",
    };
    let _ = write!(s, "{} {}", t.status.glyph(), t.handle);
    if show_plan {
        let _ = write!(s, " ({})", t.plan);
    }
    let _ = write!(s, "{prio} {}", t.title);
    if t.unlocks > 0 {
        let _ = write!(s, " (+{})", t.unlocks);
    }
    if t.open_gates > 0 {
        let _ = write!(s, " [gates:{}]", t.open_gates);
    }
    if !t.blockers.is_empty() {
        let _ = write!(s, " [needs:{}]", t.blockers.join(","));
    }
    if let Some(ref url) = t.remote_url {
        let _ = write!(s, " {url}");
    }
    s
}

/// Ultra-low-token agent format: zero ceremonial prose, answer-first, compact truncation hints.
fn render_agent(outcome: &Outcome) -> String {
    let mut out = String::new();
    match outcome {
        Outcome::Init { db_path, outcome } => match outcome {
            InitOutcome::Created => {
                let _ = writeln!(
                    out,
                    "created {db_path} (v{})",
                    papertiger_core::SCHEMA_VERSION
                );
            }
            InitOutcome::Current => {
                let _ = writeln!(
                    out,
                    "current {db_path} (v{})",
                    papertiger_core::SCHEMA_VERSION
                );
            }
            InitOutcome::Migrated {
                from,
                to,
                archived_mise_rows,
                archived_work_rows,
                backup,
            } => {
                let _ = writeln!(
                    out,
                    "migrated {db_path} v{from}->v{to} (archived_mise={archived_mise_rows}, archived_work={archived_work_rows}) backup {} sha256:{}",
                    backup.destination, backup.sha256
                );
            }
        },
        Outcome::Orient(o) => {
            let _ = writeln!(
                out,
                "head @{} {} | conflicts:{}",
                o.head_event_id,
                &o.head_digest[..12.min(o.head_digest.len())],
                o.conflicts
            );
            for p in &o.plans {
                if p.status == papertiger_core::PlanStatus::Active
                    || p.in_progress > 0
                    || p.proposed > 0
                {
                    let _ = writeln!(
                        out,
                        "plan {}: active={} ready={} open={} done={}",
                        p.slug, p.in_progress, p.ready, p.proposed, p.done
                    );
                }
            }
            if !o.mine.is_empty() {
                let _ = writeln!(out, "active:");
                for t in &o.mine {
                    let _ = writeln!(out, "  {}", fmt_compact_line(t, true));
                }
            }
            if !o.ready.is_empty() {
                let _ = writeln!(out, "ready:");
                for t in &o.ready {
                    let _ = writeln!(out, "  {}", fmt_compact_line(t, true));
                }
            }
        }
        Outcome::Inbox(i) => {
            let _ = writeln!(
                out,
                "inbox @{} | needs_you:{} conflicts:{} review:{} running:{} ready:{} waiting:{}",
                i.head_event_id,
                i.needs_you.len(),
                i.conflicts.len(),
                i.ready_to_review.len(),
                i.running.len(),
                i.ready_count,
                i.waiting_count
            );
            for (label, items) in [
                ("conflicts", &i.conflicts),
                ("needs_you", &i.needs_you),
                ("review", &i.ready_to_review),
                ("running", &i.running),
                ("ready", &i.ready_sample),
            ] {
                if !items.is_empty() {
                    let _ = writeln!(out, "{label}:");
                    for item in items {
                        let _ = writeln!(
                            out,
                            "  {} ({}) {} — {}",
                            item.handle, item.plan, item.title, item.reason
                        );
                    }
                }
            }
        }
        Outcome::Focus(f) => {
            let _ = writeln!(out, "focus @{}", f.head_event_id);
            if !f.active.is_empty() {
                let _ = writeln!(out, "active:");
                for t in &f.active {
                    let _ = writeln!(out, "  {}", fmt_compact_line(t, true));
                }
            }
            if !f.ready.is_empty() {
                let _ = writeln!(out, "ready:");
                for t in &f.ready {
                    let _ = writeln!(out, "  {}", fmt_compact_line(t, true));
                }
            }
            if !f.blocked.is_empty() {
                let _ = writeln!(out, "blocked:");
                for t in &f.blocked {
                    let _ = writeln!(out, "  {}", fmt_compact_line(t, true));
                }
            }
        }
        Outcome::Search(r) => {
            let bound = if r.total_is_lower_bound { "+" } else { "" };
            let _ = writeln!(out, "find {:?}: {}{bound} match(es)", r.query, r.total);
            for h in &r.hits {
                let ev = h.event_id.map(|id| format!(" @{id}")).unwrap_or_default();
                let _ = writeln!(
                    out,
                    "  {} {} ({}) [{}]{ev} {} | {}",
                    h.status.glyph(),
                    h.handle,
                    h.plan,
                    h.match_source,
                    h.title,
                    h.excerpt
                );
            }
            if let Some(next) = r.next_offset {
                let _ = writeln!(out, "  (+more; --offset {next})");
            }
        }
        Outcome::Show(d) => {
            let t = &d.task;
            let _ = writeln!(
                out,
                "{} {} ({}) [{} {} rev:{}] {}",
                t.status.glyph(),
                t.handle,
                t.plan,
                t.status.as_str(),
                t.priority.as_str(),
                t.revision,
                t.title
            );
            if !t.intent.is_empty() {
                let _ = writeln!(out, "intent: {}", t.intent);
            }
            if let Some(ref res) = t.result {
                let _ = writeln!(out, "result: {res}");
            }
            if !d.tags.is_empty() {
                let _ = writeln!(out, "tags: {}", d.tags.join(", "));
            }
            if !d.deps.is_empty() {
                let _ = writeln!(out, "needs: {}", d.deps.join(", "));
            }
            if !d.dependents.is_empty() {
                let _ = writeln!(out, "unlocks: {}", d.dependents.join(", "));
            }
            if !d.gates.is_empty() {
                for g in &d.gates {
                    let ev = g.evidence_locator.as_deref().unwrap_or("-");
                    let _ = writeln!(
                        out,
                        "gate {}: [{} {}] {} ({ev})",
                        g.name,
                        g.status.as_str(),
                        g.kind.as_str(),
                        g.requirement
                    );
                }
            }
            if !d.children.is_empty() {
                let _ = writeln!(out, "children ({}):", d.children.len());
                for c in &d.children {
                    let _ = writeln!(out, "  {}", fmt_compact_line(c, false));
                }
            }
            if !d.commits.is_empty() {
                let shas: Vec<&str> = d
                    .commits
                    .iter()
                    .take(5)
                    .map(|c| &c.commit_oid[..12.min(c.commit_oid.len())])
                    .collect();
                let _ = writeln!(out, "commits: {}", shas.join(", "));
            }
            for url in &d.work_urls {
                let _ = writeln!(out, "remote: {url}");
            }
            if !d.open_conflicts.is_empty() {
                let _ = writeln!(out, "conflicts: {}", d.open_conflicts.join(", "));
            }
            if let Some(ref n) = d.latest_note {
                let _ = writeln!(
                    out,
                    "note @{}: {}",
                    n.event_id,
                    n.why.as_deref().unwrap_or("")
                );
            }
        }
        Outcome::Brief(b) => {
            let _ = writeln!(
                out,
                "brief {} ({}) [done:{}/{} open:{}] {}",
                b.root.handle,
                b.root.plan,
                b.done_descendants,
                b.total_descendants,
                b.open_descendants,
                b.root.title
            );
            if !b.intent.is_empty() {
                let _ = writeln!(out, "intent: {}", b.intent);
            }
            if !b.ready.is_empty() {
                let _ = writeln!(out, "ready:");
                for t in &b.ready {
                    let _ = writeln!(out, "  {}", fmt_compact_line(t, false));
                }
            }
            if !b.open_gates.is_empty() {
                let _ = writeln!(out, "open_gates:");
                for (h, name, req) in &b.open_gates {
                    let _ = writeln!(out, "  {h} {name}: {req}");
                }
            }
            if !b.recent_results.is_empty() {
                let _ = writeln!(out, "recent_results:");
                for (h, res) in &b.recent_results {
                    let _ = writeln!(out, "  {h}: {res}");
                }
            }
            if !b.recent_notes.is_empty() {
                let _ = writeln!(out, "recent_notes:");
                for (h, eid, txt) in &b.recent_notes {
                    let _ = writeln!(out, "  {h} @{eid}: {txt}");
                }
            }
        }
        Outcome::List(p) => {
            let _ = writeln!(out, "list: {}/{} shown", p.items.len(), p.total);
            for t in &p.items {
                let _ = writeln!(out, "  {}", fmt_compact_line(t, true));
            }
            if let Some(next) = p.next_offset {
                let _ = writeln!(out, "  (+{} more; --offset {next})", p.total - next);
            }
        }
        Outcome::Tree(nodes) => {
            for n in nodes {
                let indent = "  ".repeat(n.depth);
                let _ = writeln!(out, "{indent}{}", fmt_compact_line(&n.task, false));
            }
        }
        Outcome::Log(page) => {
            for e in &page.events {
                let target = e
                    .entity_seq
                    .map(|s| format!("#{s}"))
                    .or_else(|| e.entity_plan.clone())
                    .unwrap_or_else(|| e.entity.clone());
                let why = e.why.as_deref().unwrap_or("");
                let _ = writeln!(
                    out,
                    "@{} {} {} {target}: {why}",
                    e.event_id, e.actor, e.kind
                );
            }
            if let Some(before) = page.next_before {
                let _ = writeln!(out, "(+more; --before {before})");
            }
        }
        Outcome::Stats(s) => {
            let _ = writeln!(
                out,
                "plans:{} tasks:{} (active:{} open:{} done:{} retired:{} rejected:{}) events:{} gates_open:{} commits:{} shared:{} conflicts:{}",
                s.plans,
                s.tasks_total,
                s.tasks_in_progress,
                s.tasks_proposed,
                s.tasks_done,
                s.tasks_retired,
                s.tasks_rejected,
                s.canonical_events,
                s.open_gates,
                s.commits,
                s.shared_work_items,
                s.open_conflicts
            );
            for m in &s.models {
                let _ = writeln!(
                    out,
                    "  model={} harness={} sessions={} last={}",
                    m.model, m.harness, m.sessions, m.last_seen_at
                );
            }
        }
        Outcome::Plans(plans) => {
            for p in plans {
                let _ = writeln!(out, "{} [{}] {}", p.slug, p.status.as_str(), p.title);
            }
        }
        Outcome::Commits(commits) => {
            for c in commits {
                let note = c.note.as_deref().unwrap_or("");
                let _ = writeln!(out, "{} {} {note}", c.repository, c.commit_oid);
            }
        }
        Outcome::Mutation(r) => {
            let target = r.handle.as_deref().or(r.plan.as_deref()).unwrap_or("ok");
            let detail = r.detail.as_deref().unwrap_or("ok");
            let replay = if r.replayed { " (replayed)" } else { "" };
            let _ = writeln!(out, "{target} @{} {detail}{replay}", r.event_id);
        }
        Outcome::BatchMutations(rs) => {
            for r in rs {
                let target = r.handle.as_deref().unwrap_or("ok");
                let detail = r.detail.as_deref().unwrap_or("ok");
                let _ = writeln!(out, "{target} @{} {detail}", r.event_id);
            }
        }
        Outcome::Decompose(d) => {
            let _ = writeln!(
                out,
                "decomposed {} task(s) in {} @{}",
                d.created.len(),
                d.plan,
                d.event_id
            );
            for (k, h, _) in &d.created {
                let _ = writeln!(out, "  {k} -> {h}");
            }
        }
        Outcome::ClaimEmpty => {
            let _ = writeln!(out, "no ready unclaimed tasks");
        }
        Outcome::Evidence(items) => {
            if items.is_empty() {
                let _ = writeln!(out, "no resolved evidence records");
            }
            for e in items {
                let int = match e.integrity {
                    EvidenceIntegrity::Verified => "verified",
                    EvidenceIntegrity::Mismatch => "MISMATCH",
                    EvidenceIntegrity::Missing => "MISSING",
                    EvidenceIntegrity::Unhashed => "unhashed",
                    EvidenceIntegrity::Unsupported => "unsupported",
                };
                let app = match e.applicability {
                    EvidenceApplicability::Current => "current",
                    EvidenceApplicability::Stale => "STALE",
                    EvidenceApplicability::Unknown => "unknown",
                };
                let extra = e.detail.as_deref().unwrap_or("");
                let _ = writeln!(
                    out,
                    "{} gate:{} [{int}/{app}] {} {extra}",
                    e.task_handle, e.gate_name, e.locator
                );
            }
        }
        Outcome::Swoop(report) => {
            let _ = writeln!(
                out,
                "{} since {} | {}..{} | {} GET requests (non-atomic)",
                report.repository.key.full_name,
                report.since,
                report.started_at,
                report.ended_at,
                report.requests
            );
            for m in &report.members {
                let p = &m.detail.pull;
                let _ = writeln!(
                    out,
                    "{} {} {:?} by {:?} base={:?} head={} merge={:?} checks={:?} receipt={} overlap_unknown={} -> {}",
                    p.url,
                    m.state,
                    p.title,
                    p.author,
                    p.base.name,
                    p.head.sha,
                    m.detail.merge_oid,
                    m.checks.verdict,
                    m.receipt,
                    m.overlap_unknown,
                    m.next_action
                );
                for (issue, source) in &m.links {
                    let _ = writeln!(out, "  {issue} ({source})");
                }
                for owner in &m.owners {
                    let _ = writeln!(
                        out,
                        "  owner candidate {:?}: {:?}",
                        owner.login, owner.source
                    );
                }
                for run in &m.checks.evidence.runs {
                    let _ = writeln!(
                        out,
                        "  {:?} app={:?} {:?} {:?} {:?}",
                        run.context, run.app_id, run.verdict, run.at, run.url
                    );
                }
                if let Some(ref res) = m.result
                    && let Some(ref status) = res.status
                {
                    let _ = writeln!(out, "  result: status={status}");
                }
                for stale in &m.stale_task_digests {
                    let current = stale
                        .issue_digest
                        .as_deref()
                        .map(|d| &d[..12.min(d.len())])
                        .unwrap_or("none");
                    let _ = writeln!(
                        out,
                        "  stale Task-Digest {}: pr={} issue={}",
                        stale.issue,
                        &stale.pr_digest[..12.min(stale.pr_digest.len())],
                        current
                    );
                }
                for gap in &m.gaps {
                    let _ = writeln!(out, "  gap: {gap:?}");
                }
            }
            for c in &report.clusters {
                let noise = if c.noise_paths.is_empty() {
                    String::new()
                } else {
                    format!(" noise={:?}", c.noise_paths)
                };
                let _ = writeln!(
                    out,
                    "compare {:?}: {:?} paths={:?}{noise} candidate_supersession={}",
                    c.members, c.why, c.paths, c.candidate_supersession
                );
            }
            if let Some(total) = report.queued_runs_total
                && total > 0
            {
                let _ = writeln!(out, "queued_runs: {total}");
                for run in report.queued_runs.iter().take(10) {
                    let _ = writeln!(
                        out,
                        "  queued #{} {:?} branch={:?} since={} {:?}",
                        run.run_number, run.name, run.branch, run.created_at, run.url
                    );
                }
            }
            for gap in &report.gaps {
                let _ = writeln!(out, "gap: {gap:?}");
            }
        }
        Outcome::PublicBrief(b) => out.push_str(&b.markdown),
        Outcome::Public(d) => {
            let _ = writeln!(
                out,
                "{} revision={}\n{}\n{}",
                d.state, d.revision, d.title, d.body
            );
        }
        Outcome::Share(p) => {
            use papertiger_core::PlannedOp::*;
            let _ = writeln!(
                out,
                "{} id={} visibility={} excluded={} queued={}",
                p.destination.repo.full_name,
                p.destination.repo.id,
                p.destination.visibility,
                p.excluded,
                p.queued
            );
            for a in &p.actions {
                match a {
                    CreateIssue {
                        slot,
                        title,
                        body,
                        labels,
                    } => {
                        if labels.is_empty() {
                            let _ = writeln!(out, "create {slot}: {title}\n{body}");
                        } else {
                            let _ = writeln!(
                                out,
                                "create {slot} [{}]: {title}\n{body}",
                                labels.join(",")
                            );
                        }
                    }
                    Existing {
                        slot,
                        url,
                        manual_change,
                        title,
                        body,
                    } => {
                        let _ = writeln!(
                            out,
                            "existing {slot} {url} manual_change={manual_change}: {title}\n{body}"
                        );
                    }
                    LinkSubIssue { parent, child } => {
                        let _ = writeln!(out, "link {parent} -> child {child}");
                    }
                    AddBlockedBy { issue, blocker } => {
                        let _ = writeln!(out, "{issue} blocked by {blocker}");
                    }
                }
            }
            let _ = writeln!(out, "plan {} (no sends)", p.digest);
        }
        Outcome::Intake(report) => {
            for key in &report.issues {
                let _ = writeln!(
                    out,
                    "{} (repo {}, issue {})",
                    key.url, key.repository.id, key.id
                );
            }
            if let Some(title) = &report.title {
                let _ = writeln!(out, "{title:?} {:?}", report.dialect);
            }
            if let Some(graph) = &report.graph {
                for n in graph.nodes.values() {
                    let _ = writeln!(
                        out,
                        "{} {:?} blockers={} children={} gaps={:?}",
                        n.key.url,
                        n.settlement,
                        n.blockers.len(),
                        n.children.len(),
                        n.gaps
                    );
                }
                for key in graph.frontier.values() {
                    let _ = writeln!(out, "unknown: {}", key.url);
                }
            }
            if let Some(op) = &report.operation {
                let _ = writeln!(
                    out,
                    "recover operation {op} by explicit identity; differences remain held for review"
                );
            }
            if let Some(raw) = &report.raw_digest {
                let _ = writeln!(out, "body sha256:{raw}");
            }
            if let Some(digest) = &report.snapshot_digest {
                let _ = writeln!(out, "snapshot {digest}");
            }
            if let Some(receipt) = &report.admission {
                let _ = writeln!(
                    out,
                    "bound task {} (existing={})",
                    receipt.seq, receipt.existing
                );
            } else if let Some(target) = &report.target {
                let _ = writeln!(
                    out,
                    "preview {target:?}; adopt_plain={}; rerun with --confirm <snapshot> to admit",
                    report.adopt_plain
                );
            } else {
                out.push_str("Observation only; no local changes.\n");
            }
        }
        Outcome::Sync(s) => {
            if let Some(hash) = &s.applying {
                let _ = writeln!(
                    out,
                    "apply {} plan {}: created={} confirmed_existing={} confirmed_links={} uncertain={} received={} blocked={} deferred={} quarantined={}",
                    s.repository,
                    hash,
                    s.created,
                    s.confirmed_existing,
                    s.confirmed_links,
                    s.uncertain,
                    s.received,
                    s.blocked,
                    s.deferred,
                    s.quarantined
                );
            } else {
                let _ = writeln!(
                    out,
                    "pull {}: conflicts={} obs={}",
                    s.repository, s.conflicts_detected, s.observations_updated
                );
            }
            for row in &s.operations {
                let _ = writeln!(
                    out,
                    "  {} {:?} {:?} attempts={} plan={} ordinal={}",
                    row.operation_id,
                    row.kind,
                    row.state,
                    row.attempts,
                    row.plan_digest,
                    row.ordinal
                );
                if let Some(reason) = &row.reason {
                    let _ = writeln!(out, "    {reason:?}");
                }
                if let Some(hint) = &row.recovery {
                    let _ = writeln!(out, "    {hint}");
                }
            }
            for key in &s.candidates {
                let _ = writeln!(
                    out,
                    "  unverified candidate {} (issue ID {})",
                    key.url, key.id
                );
            }
            for w in &s.warnings {
                let _ = writeln!(out, "  warn: {w}");
            }
        }
        Outcome::Conflicts(cs) => {
            if cs.is_empty() {
                let _ = writeln!(out, "no conflicts");
            }
            for c in cs {
                let res = c.status.as_str();
                let _ = writeln!(
                    out,
                    "{} [{res}] field={} invalidates_proofs={} values={:?} rev={:?}",
                    c.conflict_id, c.field, c.invalidates_proofs, c.kind, c.token
                );
            }
        }
        Outcome::Route(r) => {
            let _ = writeln!(
                out,
                "authority={} exists={} source={:?}",
                r.effective.db_path.display(),
                r.effective.exists,
                r.effective.source
            );
            if let Some(ref target) = r.routed_target {
                let _ = writeln!(out, "route={}", target.display());
            }
        }
        Outcome::Audit(a) => {
            let status = if a.ok { "ok" } else { "FAILED" };
            let _ = writeln!(
                out,
                "audit {status} @{} {} (findings:{})",
                a.head_event_id,
                &a.head_digest[..12.min(a.head_digest.len())],
                a.findings.len()
            );
            for f in &a.findings {
                let _ = writeln!(out, "  [{}] {}: {}", f.severity, f.check, f.message);
            }
        }
        Outcome::Backup(b) => {
            let _ = writeln!(
                out,
                "backup {} ({} B, sha256:{}, @{}, {})",
                b.destination,
                b.bytes,
                b.sha256,
                b.head_event_id,
                if b.commitment_available {
                    &b.head_digest
                } else {
                    "commitment unavailable"
                }
            );
        }
        Outcome::Export {
            written_to,
            payload,
        } => {
            if let Some(path) = written_to {
                let _ = writeln!(out, "exported to {path}");
            } else if let Some(v) = payload {
                out.push_str(&serde_json::to_string_pretty(v).unwrap_or_default());
                out.push('\n');
            }
        }
        Outcome::Import(i) => {
            let _ = writeln!(
                out,
                "imported plans={} tasks={} events={}",
                i.plans, i.tasks, i.events
            );
        }
        Outcome::RepairGuards(before) => {
            if before.is_clean() {
                let _ = writeln!(out, "guards already clean");
            } else {
                let _ = writeln!(
                    out,
                    "repaired guards (missing={} altered={} foreign={})",
                    before.missing.len(),
                    before.altered.len(),
                    before.foreign.len()
                );
            }
        }
        Outcome::Commands(verbs) => {
            for v in verbs {
                let _ = writeln!(out, "{:<14} [{}] {}", v.name, v.group, v.summary);
            }
        }
        Outcome::Schema(v) => {
            out.push_str(&serde_json::to_string_pretty(v).unwrap_or_default());
            out.push('\n');
        }
    }
    out
}

fn render_human(outcome: &Outcome) -> String {
    // Clean, structured human presentation (shares compact layout without fluff)
    let mut out = String::new();
    match outcome {
        Outcome::Commands(verbs) => {
            let _ = writeln!(out, "Papertiger 2.0 commands ({} shown):\n", verbs.len());
            for v in verbs {
                let aliases = if v.aliases.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", v.aliases.join(", "))
                };
                let _ = writeln!(out, "  {:<15} {}{}", v.name, v.summary, aliases);
                let _ = writeln!(out, "                  {}", v.usage);
            }
            out
        }
        _ => render_agent(outcome),
    }
}
