#![forbid(unsafe_code)]

pub mod mutate;
pub mod query;
pub mod schema;
pub mod search;
pub mod work_store;
pub mod write_guard;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::Duration;

use papertiger_core::{
    AUTHORITY_IDENTITY, AUTHORITY_IDENTITY_KEY, ErrorCode, PtError, PtResult, SCHEMA_VERSION,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};

pub const BUSY_TIMEOUT_MS: u64 = 2_000;

/// Opened SQLite authority handle (read-only or read-write).
pub struct Store {
    conn: Connection,
    path: PathBuf,
    read_only: bool,
}

impl Store {
    /// Open an existing authority in read-only mode (enforced at SQLite file level).
    pub fn open_read_only(path: impl AsRef<Path>) -> PtResult<Self> {
        let path = path.as_ref().to_path_buf();
        if !path.is_file() {
            return Err(PtError::authority_missing(format!(
                "no Papertiger authority found at {}",
                path.display()
            ))
            .with_hint("check `papertiger route show`; restore missing history, or use `init` only for a new project"));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags).map_err(map_sql_err)?;
        configure_connection(&conn, true)?;
        validate_open(&conn, &path, false)?;
        Ok(Self {
            conn,
            path,
            read_only: true,
        })
    }

    /// Open an existing authority in read-write mode.
    pub fn open_read_write(path: impl AsRef<Path>) -> PtResult<Self> {
        let path = path.as_ref().to_path_buf();
        if !path.is_file() {
            return Err(PtError::authority_missing(format!(
                "no Papertiger authority found at {}",
                path.display()
            ))
            .with_hint("check `papertiger route show`; restore missing history, or use `init` only for a new project"));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags).map_err(map_sql_err)?;
        configure_connection(&conn, false)?;
        validate_open(&conn, &path, true)?;
        Ok(Self {
            conn,
            path,
            read_only: false,
        })
    }

    /// Only a new path can create a planner. Existing files must identify themselves.
    pub fn init(path: impl AsRef<Path>) -> PtResult<(Self, schema::InitOutcome)> {
        Self::initialize(path.as_ref(), None)
    }
    pub fn init_with_backup(
        path: impl AsRef<Path>,
        dest: &Path,
    ) -> PtResult<(Self, schema::InitOutcome)> {
        Self::initialize(path.as_ref(), Some(dest))
    }
    fn initialize(path: &Path, backup: Option<&Path>) -> PtResult<(Self, schema::InitOutcome)> {
        let fresh = !path.try_exists()?;
        if fresh {
            if backup.is_some() {
                return Err(PtError::authority_missing(
                    "migration requires an existing planner",
                ));
            }
            reject_sidecars(path)?;
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::File::create_new(path)?;
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(map_sql_err)?;
        configure_connection(&conn, false)?;
        let outcome = schema::init_or_migrate(&conn, path, fresh, backup)?;
        Ok((
            Self {
                conn,
                path: path.to_owned(),
                read_only: false,
            },
            outcome,
        ))
    }

    /// Open an in-memory initialized authority for fast isolated unit tests.
    pub fn open_in_memory() -> PtResult<Self> {
        let conn = Connection::open_in_memory().map_err(map_sql_err)?;
        configure_connection(&conn, false)?;
        let path = PathBuf::from(":memory:");
        let _ = schema::init_or_migrate(&conn, &path, true, None)?;
        Ok(Self {
            conn,
            path,
            read_only: false,
        })
    }

    /// Open raw connection for `repair-guards` even when guard drift blocks normal writes.
    pub fn open_for_repair(path: impl AsRef<Path>) -> PtResult<Self> {
        let path = path.as_ref().to_path_buf();
        if !path.is_file() {
            return Err(PtError::authority_missing(format!(
                "no Papertiger authority found at {}",
                path.display()
            )));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags).map_err(map_sql_err)?;
        configure_connection(&conn, false)?;
        validate_open(&conn, &path, false)?;
        Ok(Self {
            conn,
            path,
            read_only: false,
        })
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }
}

pub(crate) fn configure_connection(conn: &Connection, read_only: bool) -> PtResult<()> {
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(map_sql_err)?;
    conn.execute_batch(if read_only {
        "PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY; PRAGMA query_only = ON;"
    } else {
        "PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY; PRAGMA synchronous = NORMAL;"
    })
    .map_err(map_sql_err)?;
    Ok(())
}

fn reject_sidecars(path: &Path) -> PtResult<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        if path
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(suffix)
            || Path::new(&sidecar).try_exists()?
            || Path::new(&sidecar).is_symlink()
        {
            return Err(PtError::invalid(
                "refusing SQLite sidecar or destination with existing sidecars",
            ));
        }
    }
    Ok(())
}
fn authority_version(conn: &Connection, path: &Path) -> PtResult<i64> {
    let has_meta: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='meta'",
            [],
            |_| Ok(true),
        )
        .optional()
        .map_err(map_sql_err)?
        .unwrap_or(false);
    if !has_meta {
        return Err(PtError::schema_mismatch(format!(
            "{} is not a Papertiger authority (missing meta table)",
            path.display()
        )));
    }
    let identity: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key=?1",
            [AUTHORITY_IDENTITY_KEY],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if identity.as_deref() != Some(AUTHORITY_IDENTITY) {
        return Err(PtError::schema_mismatch(format!(
            "{} is not a Papertiger planner authority (authority={:?})",
            path.display(),
            identity
        )));
    }
    let version_str: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    let version = version_str
        .as_deref()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    if !(14..=SCHEMA_VERSION).contains(&version) {
        return Err(PtError::schema_mismatch(format!(
            "unsupported authority version {version}"
        )));
    }
    Ok(version)
}
fn migration_required(path: &Path, version: i64) -> PtError {
    PtError::schema_mismatch(format!(
        "{} is schema v{version}, but this binary requires v{SCHEMA_VERSION}",
        path.display()
    ))
    .with_hint(format!(
        r#"run `papertiger --db "{}" init --backup "<new-path>"` to migrate in place"#,
        path.display()
    ))
}
fn validate_open(conn: &Connection, path: &Path, check_guards: bool) -> PtResult<()> {
    let version = authority_version(conn, path)?;
    if version != SCHEMA_VERSION {
        return Err(migration_required(path, version));
    }
    if check_guards {
        let drift = write_guard::check_drift(conn)?;
        if !drift.is_clean() {
            return Err(PtError::write_guard(format!(
                "write guard drift detected in {}: {} missing, {} altered, {} foreign trigger(s)",
                path.display(),
                drift.missing.len(),
                drift.altered.len(),
                drift.foreign.len()
            ))
            .with_hint(
                "run `papertiger repair-guards --why \"...\"` after reviewing `papertiger audit`",
            ));
        }
    }
    Ok(())
}

pub(crate) fn map_sql_err(err: rusqlite::Error) -> PtError {
    if let rusqlite::Error::SqliteFailure(ref f, ref msg) = err {
        if matches!(
            f.code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        ) {
            return PtError::busy(format!(
                "authority is busy after {}ms lock grace: {}",
                BUSY_TIMEOUT_MS,
                msg.as_deref().unwrap_or("locked")
            ))
            .with_hint("retry the command once the concurrent writer finishes");
        }
        if let Some(m) = msg {
            if m.contains("papertiger_write_requires_public_api") {
                return PtError::write_guard(m.clone());
            }
            if m.contains("append-only") {
                return PtError::write_guard(m.clone());
            }
        }
    }
    PtError::new(ErrorCode::Internal, format!("SQLite error: {err}"))
}
