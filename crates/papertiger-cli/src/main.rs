#![forbid(unsafe_code)]

mod hook;
mod install;
mod parser;

use std::io::Write as _;
use std::process::ExitCode;

use papertiger_core::{OutputFormat, PtError};
use papertiger_ops::{AppContext, execute, render_outcome, resolve_session};

use crate::parser::{CliAction, parse_args};

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    match run(&raw_args) {
        Ok(text) => {
            if !text.is_empty() {
                let mut stdout = std::io::stdout().lock();
                let _ = stdout.write_all(text.as_bytes());
                if !text.ends_with('\n') {
                    let _ = stdout.write_all(b"\n");
                }
            }
            ExitCode::SUCCESS
        }
        Err((err, format)) => {
            let code = err.code.exit_code() as u8;
            match format {
                OutputFormat::Json => {
                    let body = serde_json::json!({ "error": err });
                    eprintln!("{body}");
                }
                OutputFormat::Agent | OutputFormat::Human => {
                    eprintln!("error [{}]: {err}", err.code.as_str());
                }
            }
            ExitCode::from(code)
        }
    }
}

fn run(raw_args: &[String]) -> Result<String, (PtError, OutputFormat)> {
    let parsed = parse_args(raw_args).map_err(|e| (e, OutputFormat::Human))?;
    let format = parsed.format;
    let cwd = std::env::current_dir().map_err(|e| (PtError::from(e), format))?;
    let session = resolve_session(&parsed.session_overrides);
    let ctx = AppContext {
        cwd: cwd.clone(),
        explicit_db: parsed.db,
        explicit_project_root: parsed.project_root,
        session,
    };

    match parsed.action {
        CliAction::Version => Ok(format!("papertiger {}", env!("CARGO_PKG_VERSION"))),
        CliAction::Help(text) => Ok(text),
        CliAction::Ops(cmd) => {
            let outcome = execute(&ctx, cmd).map_err(|e| (e, format))?;
            Ok(render_outcome(&outcome, format))
        }
        CliAction::Mcp => {
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            papertiger_mcp::run_stdio(&ctx, stdin.lock(), stdout.lock())
                .map_err(|e| (e, format))?;
            Ok(String::new())
        }
        CliAction::HookSessionStart { target } => {
            let stdin = std::io::stdin();
            hook::run_session_start(stdin.lock(), &target).map_err(|e| (e, format))
        }
        CliAction::Install {
            check,
            skip_plugin,
            home_override,
        } => install::run_install(check, skip_plugin, home_override.as_deref(), format)
            .map_err(|e| (e, format)),
    }
}
