//! Optional zero-friction session provenance resolution across harnesses and shells.
//!
//! Never refuses a write for missing `--model`; captures whatever harness, model, and
//! actor metadata is honestly observable and tags its `ProvenanceSource`.

use papertiger_core::{ProvenanceSource, SessionInfo};

#[derive(Debug, Clone, Default)]
pub struct SessionOverrides {
    pub actor: Option<String>,
    pub model: Option<String>,
    pub session_key: Option<String>,
    pub harness: Option<String>,
    pub provider: Option<String>,
    pub reasoning_effort: Option<String>,
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

pub fn resolve_session(overrides: &SessionOverrides) -> SessionInfo {
    let detected_harness = overrides.harness.clone().or_else(|| {
        if non_empty_env("ANTIGRAVITY_SESSION_ID").is_some()
            || non_empty_env("AGY_CONVERSATION_ID").is_some()
        {
            Some("antigravity".into())
        } else if non_empty_env("CLAUDE_SESSION_ID").is_some()
            || non_empty_env("CLAUDECODE").is_some()
        {
            Some("claude-code".into())
        } else if non_empty_env("CODEX_THREAD_ID").is_some()
            || non_empty_env("CODEX_SESSION_ID").is_some()
        {
            Some("codex".into())
        } else if non_empty_env("PI_SESSION_ID").is_some() {
            Some("pi".into())
        } else if non_empty_env("OPENCODE_SESSION_ID").is_some() {
            Some("opencode".into())
        } else if non_empty_env("CURSOR_SESSION_ID").is_some() {
            Some("cursor".into())
        } else if non_empty_env("GEMINI_SESSION_ID").is_some() {
            Some("gemini-cli".into())
        } else {
            non_empty_env("PAPERTIGER_HARNESS")
        }
    });

    let detected_session_id = overrides
        .session_key
        .clone()
        .or_else(|| non_empty_env("PAPERTIGER_SESSION"))
        .or_else(|| non_empty_env("ANTIGRAVITY_SESSION_ID"))
        .or_else(|| non_empty_env("AGY_CONVERSATION_ID"))
        .or_else(|| non_empty_env("CLAUDE_SESSION_ID"))
        .or_else(|| non_empty_env("CODEX_THREAD_ID"))
        .or_else(|| non_empty_env("CODEX_SESSION_ID"))
        .or_else(|| non_empty_env("PI_SESSION_ID"))
        .or_else(|| non_empty_env("OPENCODE_SESSION_ID"))
        .or_else(|| non_empty_env("CURSOR_SESSION_ID"))
        .or_else(|| non_empty_env("GEMINI_SESSION_ID"));

    let (model, source) = if let Some(m) = overrides.model.clone().filter(|s| !s.trim().is_empty())
    {
        if m.eq_ignore_ascii_case("human") {
            (None, ProvenanceSource::Human)
        } else {
            (Some(m), ProvenanceSource::Flag)
        }
    } else if let Some(m) = non_empty_env("PAPERTIGER_MODEL")
        .or_else(|| non_empty_env("ANTIGRAVITY_MODEL"))
        .or_else(|| non_empty_env("CLAUDE_MODEL"))
        .or_else(|| non_empty_env("CODEX_MODEL"))
        .or_else(|| non_empty_env("PI_MODEL"))
    {
        if detected_harness.is_some() {
            (Some(m), ProvenanceSource::Harness)
        } else {
            (Some(m), ProvenanceSource::Environment)
        }
    } else if detected_harness.is_some() {
        (None, ProvenanceSource::Harness)
    } else {
        (None, ProvenanceSource::Human)
    };

    let actor = overrides
        .actor
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| non_empty_env("PAPERTIGER_ACTOR"))
        .or_else(|| detected_harness.clone())
        .or_else(|| non_empty_env("USER"))
        .or_else(|| non_empty_env("USERNAME"))
        .or_else(|| non_empty_env("LOGNAME"))
        .unwrap_or_else(|| "operator".to_owned());

    let session_key = detected_session_id.unwrap_or_else(|| {
        let h = detected_harness.as_deref().unwrap_or("cli");
        format!("{h}:{actor}")
    });

    SessionInfo {
        session_key,
        actor,
        harness: detected_harness,
        provider: overrides
            .provider
            .clone()
            .or_else(|| non_empty_env("PAPERTIGER_PROVIDER")),
        model,
        reasoning_effort: overrides
            .reasoning_effort
            .clone()
            .or_else(|| non_empty_env("PAPERTIGER_REASONING_EFFORT")),
        source,
    }
}
