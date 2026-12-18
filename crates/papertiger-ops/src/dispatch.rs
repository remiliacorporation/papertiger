//! Unified verb dispatcher bridging `papertiger-store`, `papertiger-git`, and `papertiger-github`.

use std::path::{Path, PathBuf};

use papertiger_core::{
    CommitAssociation, EvidenceAuthority, EvidenceJudgment, EvidenceOutcome, GateKind,
    InboxSnapshot, OrientSnapshot, Plan, PlanStatus, Priority, PtError, PtResult, ReferenceKind,
    SearchResult, SessionInfo, SubtreeBrief, TaskDetail, TaskKind, WorkConflict,
};
use papertiger_git::{
    AuthorityResolution, RouteInfo, commit_exists, current_head, detect_github_repo,
    diff_changed_paths, repository_name, resolve_authority, resolve_commit_spec, route_clear,
    route_set, route_show,
};
use papertiger_github::{
    GhCliTransport, GitHubTransport, IntakeReport, IntakeRequest, ProcessGh, SyncReport, intake,
    sync_repository,
};
use papertiger_store::Store;
use papertiger_store::mutate::{
    ClaimFilter, DecomposeNode, DecomposeReceipt, FinishTask, MutationReceipt, NewEvidenceReceipt,
    NewPlan, NewTask, RecordTask, ResolveGate, TaskEdit,
};
use papertiger_store::query::{
    AuditReport, BackupReceipt, EvidenceGitInspector, FocusSnapshot, ImportReceipt, ListFilter,
    ListPage, LogFilter, LogPage, StatsReport, TreeNode,
};
use papertiger_store::schema::InitOutcome;
use papertiger_store::search::SearchQuery;
use papertiger_store::write_guard::{self, GuardDrift};
use serde::Serialize;

use crate::catalog::{VerbSpec, search_verbs, verb_schema_json};

#[derive(Debug, Clone)]
pub struct AppContext {
    pub cwd: PathBuf,
    pub explicit_db: Option<PathBuf>,
    pub explicit_project_root: Option<PathBuf>,
    pub session: SessionInfo,
}

impl AppContext {
    pub fn resolve(&self) -> AuthorityResolution {
        resolve_authority(
            &self.cwd,
            self.explicit_db.as_deref(),
            self.explicit_project_root.as_deref(),
        )
    }
}

#[derive(Debug, Clone)]
pub enum Command {
    Init,
    InitBackedUp {
        dest: PathBuf,
    },
    RecoverSync,
    Orient {
        plan: Option<String>,
        limit: usize,
    },
    Inbox {
        plan: Option<String>,
        limit: usize,
    },
    Focus {
        plan: Option<String>,
        limit: usize,
    },
    Find(SearchQuery),
    Show {
        seq: i64,
        events: usize,
    },
    Brief {
        seq: i64,
        limit: usize,
    },
    List(ListFilter),
    Tree {
        plan: Option<String>,
        root_seq: Option<i64>,
        include_closed: bool,
        depth: usize,
        limit: usize,
    },
    Log(LogFilter),
    Stats {
        by_model: bool,
    },
    PlanList,
    PlanAdd(NewPlan),
    PlanEdit {
        slug: String,
        title: Option<String>,
        intent: Option<String>,
        status: Option<PlanStatus>,
        why: Option<String>,
    },
    TaskAdd(NewTask),
    TaskAddAndStart(NewTask),
    TaskDecompose {
        plan: Option<String>,
        parent_seq: Option<i64>,
        nodes: Vec<DecomposeNode>,
    },
    TaskStart {
        seq: i64,
        ttl_seconds: Option<u64>,
        force: bool,
    },
    TaskClaimNext(ClaimFilter),
    TaskReleaseClaim {
        seq: i64,
        why: Option<String>,
    },
    TaskNote {
        seq: i64,
        text: String,
    },
    PlanNote {
        plan: Option<String>,
        text: String,
    },
    TaskEdit {
        seq: i64,
        edit: TaskEdit,
        add_tags: Vec<String>,
        remove_tags: Vec<String>,
        move_plan: Option<String>,
    },
    TaskFinish {
        seq: i64,
        result: String,
        commit_specs: Vec<String>,
        repo: Option<String>,
        expected_revision: Option<i64>,
        request_id: Option<String>,
    },
    TaskRecord {
        plan: Option<String>,
        parent_seq: Option<i64>,
        title: String,
        intent: String,
        kind: TaskKind,
        result: String,
        tags: Vec<String>,
        commit_specs: Vec<String>,
        repo: Option<String>,
        request_id: Option<String>,
    },
    TaskReopen {
        seq: i64,
        why: String,
        start_now: bool,
    },
    TaskRetire {
        seq: i64,
        why: String,
        into_seq: Option<i64>,
    },
    TaskReject {
        seq: i64,
        why: String,
    },
    DepAdd {
        task_seq: i64,
        depends_on_seq: i64,
    },
    DepRemove {
        task_seq: i64,
        depends_on_seq: i64,
    },
    GateAdd {
        seq: i64,
        name: String,
        kind: GateKind,
        requirement: String,
    },
    GateResolve {
        seq: i64,
        name: String,
        evidence_locator: String,
        evidence_sha256: Option<String>,
        note: Option<String>,
        commit_spec: Option<String>,
        declared_scope: Vec<String>,
        outcome: EvidenceOutcome,
        authority: EvidenceAuthority,
    },
    GateWaive {
        seq: i64,
        name: String,
        why: String,
    },
    GateReopen {
        seq: i64,
        name: String,
        why: String,
    },
    GateRemove {
        seq: i64,
        name: String,
        why: Option<String>,
    },
    CommitList {
        seq: i64,
    },
    CommitAdd {
        seq: i64,
        spec: String,
        repo: Option<String>,
        note: Option<String>,
    },
    CommitRemove {
        seq: i64,
        oid: String,
        repo: Option<String>,
    },
    ReferenceAdd {
        seq: i64,
        kind: ReferenceKind,
        locator: String,
        sha256: Option<String>,
        note: Option<String>,
    },
    ReferenceRemove {
        seq: i64,
        kind: ReferenceKind,
        locator: String,
    },
    EvidenceVerify {
        seq: Option<i64>,
    },
    EvidenceRecord {
        seq: i64,
        gate_name: Option<String>,
        locator: String,
        digest: Option<String>,
        commit_spec: Option<String>,
        declared_scope: Vec<String>,
        outcome: EvidenceOutcome,
        authority: EvidenceAuthority,
    },
    Public {
        seq: i64,
        edit: Option<Box<papertiger_core::PublicEdit>>,
    },
    Share {
        seq: i64,
        repo: Option<String>,
        confirm: Option<String>,
        issue_format: papertiger_core::IssueFormat,
    },
    Intake(Box<IntakeRequest>),
    Swoop(Box<crate::SwoopRequest>),
    Sync {
        repo: Option<String>,
        apply: Option<String>,
    },
    Conflicts {
        include_resolved: bool,
    },
    ResolveConflict(Box<papertiger_core::ResolveRequest>),
    PublicBrief(Box<papertiger_core::BriefRequest>),
    RouteShow,
    RouteSet {
        target: PathBuf,
    },
    RouteClear,
    Audit {
        deep: bool,
    },
    Backup {
        dest: PathBuf,
    },
    Export {
        out: Option<PathBuf>,
    },
    Import {
        path: PathBuf,
    },
    RepairGuards {
        why: String,
    },
    HistoryQuarantine {
        event_ids: Vec<i64>,
        why: String,
    },
    Commands {
        words: Vec<String>,
    },
    Schema {
        verb: Option<String>,
    },
}

impl Command {
    /// Both transports must supply the switch AND the exact reviewed plan digest.
    pub fn github_sync(
        repo: Option<String>,
        apply: bool,
        confirm: Option<String>,
    ) -> PtResult<Self> {
        if let Some(slug) = &repo {
            papertiger_core::RepoSlug::parse(slug)?;
        }
        if apply != confirm.is_some()
            || confirm.as_ref().is_some_and(|s| {
                s.len() != 64
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
        {
            return Err(PtError::invalid(
                "delivery requires --apply --confirm PLAN_SHA256; omit both to pull only",
            ));
        }
        Ok(Self::Sync {
            repo,
            apply: confirm,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Outcome {
    Init {
        db_path: String,
        outcome: InitOutcome,
    },
    Orient(OrientSnapshot),
    Inbox(InboxSnapshot),
    Focus(FocusSnapshot),
    Search(SearchResult),
    Show(Box<TaskDetail>),
    Brief(SubtreeBrief),
    List(ListPage),
    Tree(Vec<TreeNode>),
    Log(LogPage),
    Stats(StatsReport),
    Plans(Vec<Plan>),
    Commits(Vec<CommitAssociation>),
    Mutation(MutationReceipt),
    BatchMutations(Vec<MutationReceipt>),
    Decompose(DecomposeReceipt),
    ClaimEmpty,
    Evidence(Vec<EvidenceJudgment>),

    PublicBrief(papertiger_core::WorkerBrief),
    Public(Box<papertiger_core::PublicDraft>),
    Share(papertiger_core::ShareReport),
    Intake(Box<IntakeReport>),
    Swoop(Box<crate::SwoopReport>),
    Sync(SyncReport),
    Conflicts(Vec<WorkConflict>),

    Route(RouteInfo),
    Audit(AuditReport),
    Backup(BackupReceipt),
    Export {
        written_to: Option<String>,
        payload: Option<serde_json::Value>,
    },
    Import(ImportReceipt),
    RepairGuards(GuardDrift),
    Commands(Vec<VerbSpec>),
    Schema(serde_json::Value),
}

struct LocalGitInspector<'a> {
    repo_dir: &'a Path,
}

impl EvidenceGitInspector for LocalGitInspector<'_> {
    fn current_head(&self) -> Option<String> {
        current_head(self.repo_dir)
    }
    fn commit_exists(&self, oid: &str) -> Option<bool> {
        commit_exists(self.repo_dir, oid)
    }
    fn changed_paths_since(&self, base_commit: &str) -> Option<Vec<String>> {
        diff_changed_paths(self.repo_dir, base_commit)
    }
}

fn resolve_commits(
    cwd: &Path,
    specs: &[String],
    repo_override: Option<&str>,
) -> PtResult<Vec<(String, String)>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let repo = repo_override
        .map(str::to_owned)
        .unwrap_or_else(|| repository_name(cwd));
    let mut out = Vec::new();
    for spec in specs {
        let trimmed = spec.trim();
        if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            out.push((repo.clone(), trimmed.to_ascii_lowercase()));
        } else {
            for oid in resolve_commit_spec(cwd, trimmed)? {
                out.push((repo.clone(), oid));
            }
        }
    }
    Ok(out)
}

fn resolve_github_repo(cwd: &Path, explicit: Option<&str>) -> PtResult<String> {
    let slug = explicit
        .map(str::to_owned)
        .or_else(|| detect_github_repo(cwd))
        .ok_or_else(|| PtError::invalid("pass --repo OWNER/REPO"))?;
    papertiger_core::RepoSlug::parse(&slug)?;
    Ok(slug)
}

pub fn execute_github(
    ctx: &AppContext,
    cmd: Command,
    gh: &dyn GitHubTransport,
) -> PtResult<Outcome> {
    match cmd {
        Command::ResolveConflict(req) => {
            let mut store = Store::open_read_write(ctx.resolve().db_path)?;
            Ok(Outcome::Conflicts(vec![
                papertiger_github::sync::resolve_conflict(&mut store, &ctx.session, gh, &req)?,
            ]))
        }
        Command::PublicBrief(req) => {
            let slug = resolve_github_repo(&ctx.cwd, req.repo.as_deref())?;
            let store = Store::open_read_only(ctx.resolve().db_path)?;
            Ok(Outcome::PublicBrief(papertiger_github::verified_brief(
                &store,
                &ctx.session,
                gh,
                &slug,
                &req,
            )?))
        }
        Command::Share {
            seq,
            repo,
            confirm,
            issue_format,
        } => {
            let slug = resolve_github_repo(&ctx.cwd, repo.as_deref())?;
            if let Some(hash) = &confirm {
                papertiger_core::validate_sha256(hash)?;
            }
            let path = ctx.resolve().db_path;
            let store = Store::open_read_only(&path)?;
            store.public_draft_for(seq, &slug)?;
            let info = gh.repository(&slug)?;
            if !info.key.full_name.eq_ignore_ascii_case(&slug) {
                return Err(PtError::conflict("destination changed"));
            }
            let dest = papertiger_core::Destination {
                repo: info.key,
                visibility: info.visibility,
            };
            Ok(Outcome::Share(if let Some(hash) = confirm {
                Store::open_read_write(path)?.enqueue_publication_with_format(
                    &ctx.session,
                    seq,
                    &dest,
                    &hash,
                    issue_format,
                )?
            } else {
                store.preview_publication_with_format(seq, &dest, issue_format)?
            }))
        }
        Command::Swoop(req) => Ok(Outcome::Swoop(Box::new(papertiger_github::swoop(
            gh, &req,
        )?))),
        Command::Intake(req) => Ok(Outcome::Intake(Box::new(intake(
            gh,
            &ctx.session,
            &ctx.resolve().db_path,
            &req,
        )?))),
        Command::Sync { repo, apply } => {
            let slug = resolve_github_repo(&ctx.cwd, repo.as_deref())?;
            let mut store = Store::open_read_write(ctx.resolve().db_path)?;
            Ok(Outcome::Sync(match apply {
                Some(digest) => papertiger_github::apply_publication(
                    &mut store,
                    &ctx.session,
                    gh,
                    &slug,
                    &digest,
                )?,
                None => sync_repository(&mut store, &ctx.session, gh, &slug)?,
            }))
        }
        _ => Err(PtError::invalid("expected GitHub command")),
    }
}

pub fn execute(ctx: &AppContext, cmd: Command) -> PtResult<Outcome> {
    match cmd {
        Command::Commands { words } => {
            let matches: Vec<VerbSpec> = search_verbs(&words).into_iter().copied().collect();
            return Ok(Outcome::Commands(matches));
        }
        Command::Schema { verb } => {
            return Ok(Outcome::Schema(verb_schema_json(verb.as_deref())));
        }
        Command::RouteShow => {
            return Ok(Outcome::Route(route_show(
                &ctx.cwd,
                ctx.explicit_db.as_deref(),
                ctx.explicit_project_root.as_deref(),
            )));
        }
        Command::RouteSet { target } => {
            return Ok(Outcome::Route(route_set(&ctx.cwd, &target)?));
        }
        Command::RouteClear => {
            return Ok(Outcome::Route(route_clear(&ctx.cwd)?));
        }
        Command::Init | Command::InitBackedUp { .. } => {
            let res = ctx.resolve();
            if !res.exists
                && matches!(
                    res.source,
                    papertiger_git::AuthoritySource::GitCommonRoute
                        | papertiger_git::AuthoritySource::LinkedWorktreeMainTree
                )
            {
                return Err(PtError::authority_missing(
                    "missing canonical authority; restore it before continuing",
                ));
            }
            let (_store, outcome) = if let Command::InitBackedUp { dest } = cmd {
                Store::init_with_backup(&res.db_path, &dest)?
            } else {
                Store::init(&res.db_path)?
            };
            return Ok(Outcome::Init {
                db_path: res.db_path.display().to_string(),
                outcome,
            });
        }
        Command::RepairGuards { why } => {
            let res = ctx.resolve();
            let store = Store::open_for_repair(&res.db_path)?;
            let before = write_guard::repair_guards(store.conn(), &ctx.session.actor, &why)?;
            return Ok(Outcome::RepairGuards(before));
        }
        _ => {}
    }

    let res = ctx.resolve();
    let project_root = res.project_root.clone();

    match cmd {
        // Read-only commands open with SQLITE_OPEN_READ_ONLY!
        Command::Orient { plan, limit } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Orient(store.orient(
                Some(&ctx.session.session_key),
                plan.as_deref(),
                limit,
            )?))
        }
        Command::Inbox { plan, limit } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Inbox(store.inbox(plan.as_deref(), limit)?))
        }
        Command::Focus { plan, limit } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Focus(store.focus(plan.as_deref(), limit)?))
        }
        Command::Find(query) => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Search(store.search(&query)?))
        }
        Command::Show { seq, events } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Show(Box::new(store.show(seq, events)?)))
        }
        Command::Brief { seq, limit } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Brief(store.brief(seq, limit)?))
        }
        Command::List(filter) => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::List(store.list(&filter)?))
        }
        Command::Tree {
            plan,
            root_seq,
            include_closed,
            depth,
            limit,
        } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Tree(store.tree(
                plan.as_deref(),
                root_seq,
                include_closed,
                depth,
                limit,
            )?))
        }
        Command::Log(filter) => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Log(store.log(&filter)?))
        }
        Command::Stats { by_model } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Stats(store.stats(by_model)?))
        }
        Command::CommitList { seq } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Commits(store.show(seq, 1)?.commits))
        }
        Command::PlanList => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Plans(store.list_plans()?))
        }
        Command::EvidenceVerify { seq } => {
            let store = Store::open_read_only(&res.db_path)?;
            let git = LocalGitInspector { repo_dir: &ctx.cwd };
            Ok(Outcome::Evidence(store.evidence_verify(
                seq,
                Some(&project_root),
                &git,
            )?))
        }
        Command::Conflicts { include_resolved } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Conflicts(
                store.list_work_conflicts(include_resolved)?,
            ))
        }
        Command::Public { seq, edit } => Ok(Outcome::Public(Box::new(if let Some(edit) = edit {
            Store::open_read_write(&res.db_path)?.edit_public(&ctx.session, seq, &edit)?
        } else {
            Store::open_read_only(&res.db_path)?.public_draft(seq)?
        }))),
        Command::PublicBrief(_) => {
            execute_github(ctx, cmd, &GhCliTransport::<ProcessGh>::default())
        }
        Command::Audit { deep } => {
            let store = Store::open_read_only(&res.db_path)?;
            Ok(Outcome::Audit(store.audit(deep)?))
        }
        Command::Backup { dest } => Ok(Outcome::Backup(Store::backup_existing(
            &res.db_path,
            &dest,
        )?)),
        Command::RecoverSync => {
            let count = Store::open_read_write(&res.db_path)?.recover_sync()?;
            Ok(Outcome::Sync(SyncReport {
                repository: "local recovery".into(),
                warnings: vec![format!(
                    "{count} operations held; refresh and review before publication. No network used."
                )],
                ..Default::default()
            }))
        }
        Command::Export { out } => {
            let store = Store::open_read_only(&res.db_path)?;
            let payload = store.export_json()?;
            if let Some(path) = out {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, serde_json::to_string_pretty(&payload)?)?;
                Ok(Outcome::Export {
                    written_to: Some(path.display().to_string()),
                    payload: None,
                })
            } else {
                Ok(Outcome::Export {
                    written_to: None,
                    payload: Some(payload),
                })
            }
        }

        // Write commands open with SQLITE_OPEN_READ_WRITE
        Command::PlanAdd(input) => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.plan_add(&ctx.session, &input)?))
        }
        Command::PlanEdit {
            slug,
            title,
            intent,
            status,
            why,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.plan_edit(
                &ctx.session,
                &slug,
                title.as_deref(),
                intent.as_deref(),
                status,
                why.as_deref(),
            )?))
        }
        Command::TaskAdd(input) => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_add(&ctx.session, &input)?))
        }
        Command::TaskAddAndStart(input) => {
            let mut store = Store::open_read_write(&res.db_path)?;
            let added = store.task_add(&ctx.session, &input)?;
            if let Some(seq) = added.seq {
                let started = store.task_start(&ctx.session, seq, None, false)?;
                Ok(Outcome::Mutation(started))
            } else {
                Ok(Outcome::Mutation(added))
            }
        }
        Command::TaskDecompose {
            plan,
            parent_seq,
            nodes,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Decompose(store.task_decompose(
                &ctx.session,
                plan.as_deref(),
                parent_seq,
                &nodes,
            )?))
        }
        Command::TaskStart {
            seq,
            ttl_seconds,
            force,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_start(
                &ctx.session,
                seq,
                ttl_seconds,
                force,
            )?))
        }
        Command::TaskClaimNext(filter) => {
            let mut store = Store::open_read_write(&res.db_path)?;
            match store.task_claim_next(&ctx.session, &filter)? {
                Some(r) => Ok(Outcome::Mutation(r)),
                None => Ok(Outcome::ClaimEmpty),
            }
        }
        Command::TaskReleaseClaim { seq, why } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_release_claim(
                &ctx.session,
                seq,
                why.as_deref(),
            )?))
        }
        Command::TaskNote { seq, text } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_note(
                &ctx.session,
                seq,
                &text,
            )?))
        }
        Command::PlanNote { plan, text } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.plan_note(
                &ctx.session,
                plan.as_deref(),
                &text,
            )?))
        }
        Command::TaskEdit {
            seq,
            edit,
            add_tags,
            remove_tags,
            move_plan,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            let mut last = None;
            let has_field_edit = edit.title.is_some()
                || edit.intent.is_some()
                || edit.kind.is_some()
                || edit.priority.is_some()
                || edit.parent_seq.is_some();
            if has_field_edit {
                last = Some(store.task_edit(&ctx.session, seq, &edit)?);
            }
            for t in add_tags {
                last = Some(store.task_tag_add(&ctx.session, seq, &t)?);
            }
            for t in remove_tags {
                last = Some(store.task_tag_remove(&ctx.session, seq, &t)?);
            }
            if let Some(target_plan) = move_plan {
                last = Some(store.task_move_plan(&ctx.session, seq, &target_plan)?);
            }
            let receipt = last.ok_or_else(|| {
                PtError::invalid("no edit fields provided")
                    .with_hint("pass at least one of --title, --intent, --kind, --priority, --parent, --add-tag, --remove-tag, or --move-plan")
            })?;
            Ok(Outcome::Mutation(receipt))
        }
        Command::TaskFinish {
            seq,
            result,
            commit_specs,
            repo,
            expected_revision,
            request_id,
        } => {
            let commits = resolve_commits(&ctx.cwd, &commit_specs, repo.as_deref())?;
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_finish(
                &ctx.session,
                &FinishTask {
                    seq,
                    result,
                    commits,
                    expected_revision,
                    request_id,
                },
            )?))
        }
        Command::TaskRecord {
            plan,
            parent_seq,
            title,
            intent,
            kind,
            result,
            tags,
            commit_specs,
            repo,
            request_id,
        } => {
            let commits = resolve_commits(&ctx.cwd, &commit_specs, repo.as_deref())?;
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_record(
                &ctx.session,
                &RecordTask {
                    plan,
                    parent_seq,
                    title,
                    intent,
                    kind,
                    result,
                    tags,
                    commits,
                    request_id,
                },
            )?))
        }
        Command::TaskReopen {
            seq,
            why,
            start_now,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_reopen(
                &ctx.session,
                seq,
                &why,
                start_now,
            )?))
        }
        Command::TaskRetire { seq, why, into_seq } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_retire(
                &ctx.session,
                seq,
                &why,
                into_seq,
            )?))
        }
        Command::TaskReject { seq, why } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.task_reject(
                &ctx.session,
                seq,
                &why,
            )?))
        }
        Command::DepAdd {
            task_seq,
            depends_on_seq,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.dep_add(
                &ctx.session,
                task_seq,
                depends_on_seq,
            )?))
        }
        Command::DepRemove {
            task_seq,
            depends_on_seq,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.dep_remove(
                &ctx.session,
                task_seq,
                depends_on_seq,
            )?))
        }
        Command::GateAdd {
            seq,
            name,
            kind,
            requirement,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.gate_add(
                &ctx.session,
                seq,
                &name,
                kind,
                &requirement,
            )?))
        }
        Command::GateResolve {
            seq,
            name,
            evidence_locator,
            evidence_sha256,
            note,
            commit_spec,
            declared_scope,
            outcome,
            authority,
        } => {
            let subject_commit = match commit_spec {
                Some(ref spec) => {
                    let resolved = resolve_commits(&ctx.cwd, std::slice::from_ref(spec), None)?;
                    resolved.into_iter().last().map(|(_, c)| c)
                }
                None => current_head(&ctx.cwd),
            };
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.gate_resolve(
                &ctx.session,
                &ResolveGate {
                    seq,
                    name,
                    evidence_locator,
                    evidence_sha256,
                    note,
                    subject_commit,
                    declared_scope,
                    outcome,
                    authority,
                },
                Some(&project_root),
            )?))
        }
        Command::GateWaive { seq, name, why } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.gate_waive(
                &ctx.session,
                seq,
                &name,
                &why,
            )?))
        }
        Command::GateReopen { seq, name, why } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.gate_reopen(
                &ctx.session,
                seq,
                &name,
                &why,
            )?))
        }
        Command::GateRemove { seq, name, why } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.gate_remove(
                &ctx.session,
                seq,
                &name,
                why.as_deref(),
            )?))
        }
        Command::CommitAdd {
            seq,
            spec,
            repo,
            note,
        } => {
            let commits = resolve_commits(&ctx.cwd, &[spec], repo.as_deref())?;
            let mut store = Store::open_read_write(&res.db_path)?;
            let mut receipts = Vec::with_capacity(commits.len());
            for (r, oid) in commits {
                receipts.push(store.commit_add(&ctx.session, seq, &r, &oid, note.as_deref())?);
            }
            if receipts.len() == 1 {
                Ok(Outcome::Mutation(receipts.remove(0)))
            } else {
                Ok(Outcome::BatchMutations(receipts))
            }
        }
        Command::CommitRemove { seq, oid, repo } => {
            let repo_name = repo.unwrap_or_else(|| repository_name(&ctx.cwd));
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.commit_remove(
                &ctx.session,
                seq,
                &repo_name,
                &oid,
            )?))
        }
        Command::ReferenceAdd {
            seq,
            kind,
            locator,
            sha256,
            note,
        } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.reference_add(
                &ctx.session,
                seq,
                kind,
                &locator,
                sha256.as_deref(),
                note.as_deref(),
            )?))
        }
        Command::ReferenceRemove { seq, kind, locator } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.reference_remove(
                &ctx.session,
                seq,
                kind,
                &locator,
            )?))
        }
        Command::EvidenceRecord {
            seq,
            gate_name,
            locator,
            digest,
            commit_spec,
            declared_scope,
            outcome,
            authority,
        } => {
            let subject_commit = match commit_spec {
                Some(ref spec) => {
                    let resolved = resolve_commits(&ctx.cwd, std::slice::from_ref(spec), None)?;
                    resolved.into_iter().last().map(|(_, c)| c)
                }
                None => current_head(&ctx.cwd),
            };
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.evidence_record(
                &ctx.session,
                &NewEvidenceReceipt {
                    seq,
                    gate_name,
                    locator,
                    digest,
                    subject_commit,
                    declared_scope,
                    outcome,
                    authority,
                    metadata: None,
                },
            )?))
        }
        Command::ResolveConflict(_)
        | Command::Share { .. }
        | Command::Sync { .. }
        | Command::Intake(_)
        | Command::Swoop(_) => execute_github(ctx, cmd, &GhCliTransport::<ProcessGh>::default()),
        Command::Import { path } => {
            let text = std::fs::read_to_string(&path)?;
            let data: serde_json::Value = serde_json::from_str(&text)?;
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Import(store.import_json(&data)?))
        }
        Command::HistoryQuarantine { event_ids, why } => {
            let mut store = Store::open_read_write(&res.db_path)?;
            Ok(Outcome::Mutation(store.history_quarantine(
                &ctx.session,
                &event_ids,
                &why,
            )?))
        }
        Command::Init
        | Command::InitBackedUp { .. }
        | Command::RouteShow
        | Command::RouteSet { .. }
        | Command::RouteClear
        | Command::RepairGuards { .. }
        | Command::Commands { .. }
        | Command::Schema { .. } => unreachable!(),
    }
}

pub fn parse_priority_opt(s: Option<&str>) -> PtResult<Option<Priority>> {
    match s {
        Some(v) => Ok(Some(Priority::parse(v)?)),
        None => Ok(None),
    }
}
