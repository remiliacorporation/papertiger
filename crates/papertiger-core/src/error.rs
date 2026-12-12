//! Owned typed error model with machine-readable error codes and corrective hints.

use std::fmt;

use serde::Serialize;

/// Stable machine-readable error classification across CLI, JSON, and MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidInput,
    NotFound,
    InvalidState,
    OpenObligation,
    Conflict,
    StaleRevision,
    LeakRefused,
    AuthorityMissing,
    SchemaMismatch,
    WriteGuard,
    Busy,
    ExternalTool,
    Io,
    Internal,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::NotFound => "not_found",
            Self::InvalidState => "invalid_state",
            Self::OpenObligation => "open_obligation",
            Self::Conflict => "conflict",
            Self::StaleRevision => "stale_revision",
            Self::LeakRefused => "leak_refused",
            Self::AuthorityMissing => "authority_missing",
            Self::SchemaMismatch => "schema_mismatch",
            Self::WriteGuard => "write_guard",
            Self::Busy => "busy",
            Self::ExternalTool => "external_tool",
            Self::Io => "io",
            Self::Internal => "internal",
        }
    }

    pub const fn exit_code(self) -> i32 {
        match self {
            Self::InvalidInput => 2,
            Self::Conflict | Self::StaleRevision => 3,
            Self::Busy => 4,
            _ => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PtError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl PtError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidState, message)
    }

    pub fn open_obligation(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::OpenObligation, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }

    pub fn stale(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::StaleRevision, message)
    }

    pub fn leak(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::LeakRefused, message)
    }

    pub fn authority_missing(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AuthorityMissing, message)
    }

    pub fn schema_mismatch(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SchemaMismatch, message)
    }

    pub fn write_guard(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::WriteGuard, message)
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Busy, message)
    }

    pub fn external(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ExternalTool, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
}

impl fmt::Display for PtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, "; {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for PtError {}

impl From<std::io::Error> for PtError {
    fn from(err: std::io::Error) -> Self {
        Self::new(ErrorCode::Io, err.to_string())
    }
}

impl From<serde_json::Error> for PtError {
    fn from(err: serde_json::Error) -> Self {
        Self::new(ErrorCode::InvalidInput, format!("invalid JSON: {err}"))
    }
}

pub type PtResult<T> = Result<T, PtError>;
