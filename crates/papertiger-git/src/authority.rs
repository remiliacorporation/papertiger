//! Zero-subprocess authority discovery and Git-common-dir routing.
//!
//! Resolves `state/papertiger.sqlite` across ordinary repositories, nested subdirectories,
//! linked Git worktrees, and routed companion repositories without spawning `git` on hot paths.

use std::path::{Path, PathBuf};

use papertiger_core::{PtError, PtResult};
use serde::Serialize;

pub const DEFAULT_DB_REL: &str = "state/papertiger.sqlite";
pub const ROUTE_FILE_NAME: &str = "papertiger-authority";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthoritySource {
    ExplicitDb,
    ExplicitProjectRoot,
    EnvDb,
    EnvProjectRoot,
    LocalTree,
    GitCommonRoute,
    LinkedWorktreeMainTree,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthorityResolution {
    pub db_path: PathBuf,
    pub project_root: PathBuf,
    pub source: AuthoritySource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_file: Option<PathBuf>,
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RouteInfo {
    pub cwd: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_common_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routed_target: Option<PathBuf>,
    pub effective: AuthorityResolution,
}

fn default_db_path(root: &Path) -> PathBuf {
    root.join("state").join("papertiger.sqlite")
}

/// Resolve the active Papertiger SQLite authority according to precedence:
/// 1. Explicit `--db`
/// 2. Explicit `--project-root`
/// 3. `PAPERTIGER_DB` env var
/// 4. `PAPERTIGER_PROJECT_ROOT` env var
/// 5. Upward walk from `cwd` for `state/papertiger.sqlite`
/// 6. `<git-common-dir>/papertiger-authority` route file
/// 7. Main worktree `<main-root>/state/papertiger.sqlite` when inside a linked worktree
pub fn resolve_authority(
    cwd: &Path,
    explicit_db: Option<&Path>,
    explicit_project_root: Option<&Path>,
) -> AuthorityResolution {
    if let Some(db) = explicit_db {
        let db_path = absolutize(cwd, db);
        let project_root = infer_project_root_from_db(&db_path);
        let exists = db_path.is_file();
        return AuthorityResolution {
            db_path,
            project_root,
            source: AuthoritySource::ExplicitDb,
            route_file: None,
            exists,
        };
    }

    if let Some(root) = explicit_project_root {
        let project_root = absolutize(cwd, root);
        let db_path = default_db_path(&project_root);
        let exists = db_path.is_file();
        return AuthorityResolution {
            db_path,
            project_root,
            source: AuthoritySource::ExplicitProjectRoot,
            route_file: None,
            exists,
        };
    }

    if let Ok(env_db) = std::env::var("PAPERTIGER_DB")
        && !env_db.trim().is_empty()
    {
        let db_path = absolutize(cwd, Path::new(env_db.trim()));
        let project_root = infer_project_root_from_db(&db_path);
        let exists = db_path.is_file();
        return AuthorityResolution {
            db_path,
            project_root,
            source: AuthoritySource::EnvDb,
            route_file: None,
            exists,
        };
    }

    if let Ok(env_root) = std::env::var("PAPERTIGER_PROJECT_ROOT")
        && !env_root.trim().is_empty()
    {
        let project_root = absolutize(cwd, Path::new(env_root.trim()));
        let db_path = default_db_path(&project_root);
        let exists = db_path.is_file();
        return AuthorityResolution {
            db_path,
            project_root,
            source: AuthoritySource::EnvProjectRoot,
            route_file: None,
            exists,
        };
    }

    // Walk upward from cwd checking local tree first, then Git common dir route, then linked main tree
    let mut cur = Some(cwd);
    let mut git_common_found: Option<(PathBuf, Option<PathBuf>)> = None;

    while let Some(dir) = cur {
        let candidate = default_db_path(dir);
        if candidate.is_file() {
            return AuthorityResolution {
                db_path: candidate,
                project_root: dir.to_path_buf(),
                source: AuthoritySource::LocalTree,
                route_file: None,
                exists: true,
            };
        }
        if git_common_found.is_none()
            && let Some(info) = inspect_git_dir_at(dir)
        {
            git_common_found = Some(info);
        }
        cur = dir.parent();
    }

    if let Some((common_dir, main_root)) = git_common_found {
        let route_file = common_dir.join(ROUTE_FILE_NAME);
        if let Some(target) = read_route_file(&route_file, &common_dir) {
            let (db_path, project_root) = normalize_target_path(&target);
            let exists = db_path.is_file();
            return AuthorityResolution {
                db_path,
                project_root,
                source: AuthoritySource::GitCommonRoute,
                route_file: Some(route_file),
                exists,
            };
        }
        if let Some(root) = main_root {
            let candidate = default_db_path(&root);
            if candidate.is_file()
                || find_git_toplevel(cwd).is_some_and(|top| top.join(".git").is_file())
            {
                let exists = candidate.is_file();
                return AuthorityResolution {
                    db_path: candidate,
                    project_root: root,
                    source: AuthoritySource::LinkedWorktreeMainTree,
                    route_file: None,
                    exists,
                };
            }
        }
    }

    let project_root = find_git_toplevel(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let db_path = default_db_path(&project_root);
    AuthorityResolution {
        db_path,
        project_root,
        source: AuthoritySource::NotFound,
        route_file: None,
        exists: false,
    }
}

pub fn route_show(
    cwd: &Path,
    explicit_db: Option<&Path>,
    explicit_project_root: Option<&Path>,
) -> RouteInfo {
    let git_common_dir = find_git_common_dir(cwd);
    let route_file = git_common_dir.as_ref().map(|d| d.join(ROUTE_FILE_NAME));
    let routed_target = route_file
        .as_ref()
        .zip(git_common_dir.as_ref())
        .and_then(|(rf, common)| read_route_file(rf, common));
    let effective = resolve_authority(cwd, explicit_db, explicit_project_root);
    RouteInfo {
        cwd: cwd.to_path_buf(),
        git_common_dir,
        route_file,
        routed_target,
        effective,
    }
}

pub fn route_set(cwd: &Path, target: &Path) -> PtResult<RouteInfo> {
    let common_dir = find_git_common_dir(cwd).ok_or_else(|| {
        PtError::invalid_state(format!(
            "{} is not inside a Git repository; cannot store a repository route",
            cwd.display()
        ))
    })?;
    let abs_target = absolutize(cwd, target);
    let (db_path, _) = normalize_target_path(&abs_target);
    if !db_path.is_file() {
        return Err(PtError::authority_missing(format!(
            "cannot route to {}: Papertiger authority does not exist at {}",
            abs_target.display(),
            db_path.display()
        ))
        .with_hint("point `papertiger route set` at an existing authority root or SQLite file"));
    }
    let route_file = common_dir.join(ROUTE_FILE_NAME);
    std::fs::write(&route_file, format!("{}\n", db_path.display()))?;
    Ok(route_show(cwd, None, None))
}

pub fn route_clear(cwd: &Path) -> PtResult<RouteInfo> {
    let common_dir = find_git_common_dir(cwd).ok_or_else(|| {
        PtError::invalid_state(format!("{} is not inside a Git repository", cwd.display()))
    })?;
    let route_file = common_dir.join(ROUTE_FILE_NAME);
    if route_file.is_file() {
        std::fs::remove_file(&route_file)?;
    }
    Ok(route_show(cwd, None, None))
}

pub fn find_git_toplevel(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

pub fn find_git_common_dir(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if let Some((common, _)) = inspect_git_dir_at(dir) {
            return Some(common);
        }
        cur = dir.parent();
    }
    None
}

/// Inspect `<dir>/.git` without spawning a subprocess.
/// Returns `(git_common_dir, Option<main_worktree_root>)`.
fn inspect_git_dir_at(dir: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let dot_git = dir.join(".git");
    if dot_git.is_dir() {
        return Some((dot_git, Some(dir.to_path_buf())));
    }
    if dot_git.is_file() {
        let content = std::fs::read_to_string(&dot_git).ok()?;
        let gitdir_line = content.lines().find_map(|l| {
            let t = l.trim();
            t.strip_prefix("gitdir:").map(str::trim)
        })?;
        let gitdir = absolutize(dir, Path::new(gitdir_line));
        let commondir_file = gitdir.join("commondir");
        let common = if commondir_file.is_file() {
            let rel = std::fs::read_to_string(&commondir_file).ok()?;
            let joined = absolutize(&gitdir, Path::new(rel.trim()));
            canonicalize_best_effort(&joined)
        } else {
            canonicalize_best_effort(&gitdir)
        };
        let main_root = if common.file_name().and_then(|n| n.to_str()) == Some(".git") {
            common.parent().map(Path::to_path_buf)
        } else {
            None
        };
        return Some((common, main_root));
    }
    None
}

fn read_route_file(route_file: &Path, base_dir: &Path) -> Option<PathBuf> {
    if !route_file.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(route_file).ok()?;
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    Some(absolutize(base_dir, Path::new(line)))
}

fn normalize_target_path(target: &Path) -> (PathBuf, PathBuf) {
    let is_sqlite_file = target.is_file()
        || target
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"));
    if is_sqlite_file {
        let root = infer_project_root_from_db(target);
        (target.to_path_buf(), root)
    } else {
        (default_db_path(target), target.to_path_buf())
    }
}

fn infer_project_root_from_db(db_path: &Path) -> PathBuf {
    if let Some(parent) = db_path.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some("state")
            && let Some(grand) = parent.parent()
        {
            return grand.to_path_buf();
        }
        return parent.to_path_buf();
    }
    PathBuf::from(".")
}

fn absolutize(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_lexical(path)
    } else {
        normalize_lexical(&base.join(path))
    }
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    // Avoid Windows `\\?\` UNC prefix when returning clean display paths
    normalize_lexical(path)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
