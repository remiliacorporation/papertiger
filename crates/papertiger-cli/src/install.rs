//! Self-contained native installer (`papertiger install [--check] [--skip-plugin]`).
//!
//! Embeds canonical skill and Antigravity plugin files via `include_str!` so `papertiger install`
//! and `papertiger install --check` work from ANY directory or directly from `PATH`.
//! Eliminates the duplicate `skills/` copy inside the Antigravity plugin and removes legacy `hook.mjs`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use papertiger_core::{OutputFormat, PtError, PtResult, hash_file_sha256, sha256_hex};
use serde::Serialize;

const SKILL_MD: &str = include_str!("../../../templates/skills/papertiger/SKILL.md");
const AGENT_INTEGRATION_MD: &str = include_str!("../../../templates/agent_integration.md");
const PLUGIN_AGENTS_MD: &str = include_str!("../../../templates/agy_plugin/rules/AGENTS.md");
const PLUGIN_JSON: &str = include_str!("../../../templates/agy_plugin/plugin.json");
const PLUGIN_LOGO_SVG: &str = include_str!("../../../templates/agy_plugin/assets/logo.svg");

#[derive(Debug, Clone, Serialize)]
struct InstallTargetStatus {
    target: String,
    status: String,
}

#[derive(Debug, Clone, Serialize)]
struct InstallReport {
    version: String,
    check_only: bool,
    current: bool,
    targets: Vec<InstallTargetStatus>,
}

pub fn run_install(
    check_only: bool,
    skip_plugin: bool,
    home_override: Option<&Path>,
    format: OutputFormat,
) -> PtResult<String> {
    let exe_path = std::env::current_exe()?;
    let (exe_sha, _) = hash_file_sha256(&exe_path)?;
    let exe_name = if cfg!(windows) {
        "papertiger.exe"
    } else {
        "papertiger"
    };

    let home = match home_override {
        Some(h) => h.to_path_buf(),
        None => detect_home_dir().ok_or_else(|| {
            PtError::invalid_state("cannot determine home directory (HOME / USERPROFILE unset)")
        })?,
    };

    let mut statuses = Vec::new();
    let mut all_current = true;

    // 1. Primary PATH binary (~/.local/bin/papertiger[.exe])
    let primary_bin = home.join(".local").join("bin").join(exe_name);
    let bin_status = sync_binary(&exe_path, &exe_sha, &primary_bin, check_only)?;
    if bin_status != "current" && bin_status != "installed" {
        all_current = false;
    }
    statuses.push(InstallTargetStatus {
        target: primary_bin.display().to_string(),
        status: bin_status,
    });

    // 2. Skill directories (~/.agents always; ~/.claude and ~/.gemini if parent exists)
    let skill_roots = [
        (home.join(".agents").join("skills").join("papertiger"), true),
        (
            home.join(".claude").join("skills").join("papertiger"),
            home.join(".claude").exists(),
        ),
        (
            home.join(".gemini").join("skills").join("papertiger"),
            home.join(".gemini").join("skills").exists(),
        ),
    ];

    for (skill_dir, should_install) in skill_roots {
        if !should_install {
            continue;
        }
        let skill_file = skill_dir.join("SKILL.md");
        let st_md = sync_text(SKILL_MD, &skill_file, check_only)?;
        if st_md != "current" && st_md != "installed" {
            all_current = false;
        }
        statuses.push(InstallTargetStatus {
            target: skill_file.display().to_string(),
            status: st_md,
        });

        let ref_file = skill_dir.join("references").join("agent_integration.md");
        let st_ref = sync_text(AGENT_INTEGRATION_MD, &ref_file, check_only)?;
        if st_ref != "current" && st_ref != "installed" {
            all_current = false;
        }
        statuses.push(InstallTargetStatus {
            target: ref_file.display().to_string(),
            status: st_ref,
        });

        let skill_bin = skill_dir.join("bin").join(exe_name);
        let st_bin = sync_binary(&exe_path, &exe_sha, &skill_bin, check_only)?;
        if st_bin != "current" && st_bin != "installed" {
            all_current = false;
        }
        statuses.push(InstallTargetStatus {
            target: skill_bin.display().to_string(),
            status: st_bin,
        });

        // Remove stale v1 files (MISE.md, old README/CHANGELOG/manifest, legacy papertiger-mise binary)
        for stale in [
            "MISE.md",
            "README.md",
            "CHANGELOG.md",
            "papertiger-release.json",
            "bin/papertiger-mise",
            "bin/papertiger-mise.exe",
        ] {
            let p = skill_dir.join(stale);
            if p.is_file() {
                if check_only {
                    all_current = false;
                    statuses.push(InstallTargetStatus {
                        target: p.display().to_string(),
                        status: "stale_legacy_file".into(),
                    });
                } else {
                    let _ = std::fs::remove_file(&p);
                    statuses.push(InstallTargetStatus {
                        target: p.display().to_string(),
                        status: "removed_legacy".into(),
                    });
                }
            }
        }
    }

    // 3. Antigravity plugin (~/.gemini/config/plugins/papertiger) — NO duplicate SKILL.md, NO Node hook.mjs!
    let plugin_parent = home.join(".gemini").join("config").join("plugins");
    if !skip_plugin
        && (plugin_parent.exists() || home.join(".gemini").exists() || home_override.is_some())
    {
        let plugin_dir = plugin_parent.join("papertiger");
        let hooks_json = render_hooks_json(&primary_bin);

        for (rel, content) in [
            ("plugin.json", PLUGIN_JSON),
            ("rules/AGENTS.md", PLUGIN_AGENTS_MD),
            ("hooks.json", hooks_json.as_str()),
            ("assets/logo.svg", PLUGIN_LOGO_SVG),
        ] {
            let path = plugin_dir.join(rel);
            let st = sync_text(content, &path, check_only)?;
            if st != "current" && st != "installed" {
                all_current = false;
            }
            statuses.push(InstallTargetStatus {
                target: path.display().to_string(),
                status: st,
            });
        }

        // Remove legacy Node hook.mjs and duplicate plugin skills/ tree!
        let legacy_hook = plugin_dir.join("hook.mjs");
        if legacy_hook.is_file() {
            if check_only {
                all_current = false;
                statuses.push(InstallTargetStatus {
                    target: legacy_hook.display().to_string(),
                    status: "stale_legacy_file".into(),
                });
            } else {
                let _ = std::fs::remove_file(&legacy_hook);
                statuses.push(InstallTargetStatus {
                    target: legacy_hook.display().to_string(),
                    status: "removed_legacy".into(),
                });
            }
        }
        let legacy_dup_skills = plugin_dir.join("skills");
        if legacy_dup_skills.is_dir() {
            if check_only {
                all_current = false;
                statuses.push(InstallTargetStatus {
                    target: legacy_dup_skills.display().to_string(),
                    status: "stale_duplicate_skills".into(),
                });
            } else {
                let _ = std::fs::remove_dir_all(&legacy_dup_skills);
                statuses.push(InstallTargetStatus {
                    target: legacy_dup_skills.display().to_string(),
                    status: "removed_duplicate".into(),
                });
            }
        }
        let legacy_staging = plugin_parent.join(".papertiger-install");
        if legacy_staging.is_dir() {
            if check_only {
                all_current = false;
                statuses.push(InstallTargetStatus {
                    target: legacy_staging.display().to_string(),
                    status: "stale_staging_dir".into(),
                });
            } else {
                let _ = std::fs::remove_dir_all(&legacy_staging);
                statuses.push(InstallTargetStatus {
                    target: legacy_staging.display().to_string(),
                    status: "removed_legacy".into(),
                });
            }
        }
    }

    let report = InstallReport {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        check_only,
        current: all_current,
        targets: statuses,
    };

    if check_only && !all_current {
        return Err(PtError::invalid_state(format!(
            "installed Papertiger artifacts are out of date with v{}",
            report.version
        ))
        .with_hint("run `papertiger install` to synchronize binaries, skills, and hooks"));
    }

    match format {
        OutputFormat::Json => Ok(serde_json::to_string(&report)?),
        OutputFormat::Agent | OutputFormat::Human => {
            let mut out = String::new();
            let mode = if check_only { "check ok" } else { "installed" };
            let _ = writeln!(out, "papertiger {} {mode}:", report.version);
            for t in &report.targets {
                let _ = writeln!(out, "  [{:<17}] {}", t.status, t.target);
            }
            Ok(out)
        }
    }
}

fn render_hooks_json(bin_path: &Path) -> String {
    let normalized = bin_path.to_string_lossy().replace('\\', "/");
    let cmd = if normalized.contains(' ') {
        format!("\"{normalized}\" hook session-start")
    } else {
        format!("{normalized} hook session-start")
    };
    serde_json::to_string_pretty(&serde_json::json!({
        "papertiger-session-context": {
            "SessionStart": [
                {
                    "type": "command",
                    "command": cmd,
                    "timeout": 5
                }
            ]
        }
    }))
    .unwrap_or_default()
        + "\n"
}

fn sync_text(expected: &str, dest: &Path, check_only: bool) -> PtResult<String> {
    let exp_sha = sha256_hex(expected.as_bytes());
    if dest.is_file() {
        if let Ok(cur) = std::fs::read(dest)
            && sha256_hex(&cur) == exp_sha
        {
            return Ok("current".to_owned());
        }
        if check_only {
            return Ok("drifted".to_owned());
        }
    } else if check_only {
        return Ok("missing".to_owned());
    }

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(dest, expected)?;
    Ok("installed".to_owned())
}

fn sync_binary(src: &Path, src_sha: &str, dest: &Path, check_only: bool) -> PtResult<String> {
    if dest.is_file() {
        if let Ok((cur_sha, _)) = hash_file_sha256(dest)
            && cur_sha == src_sha
        {
            return Ok("current".to_owned());
        }
        if check_only {
            return Ok("drifted".to_owned());
        }
    } else if check_only {
        return Ok("missing".to_owned());
    }

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Atomic-ish copy via sibling temp file (handles Windows replace cleanly)
    let tmp = dest.with_extension("tmp");
    std::fs::copy(src, &tmp)?;
    if dest.exists() {
        let _ = std::fs::remove_file(dest);
    }
    std::fs::rename(&tmp, dest)?;
    Ok("installed".to_owned())
}

fn detect_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}
