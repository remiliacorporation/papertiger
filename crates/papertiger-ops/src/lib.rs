#![forbid(unsafe_code)]

pub mod catalog;
pub mod dispatch;
pub mod format;
pub mod session;

#[cfg(test)]
mod tests;

pub use catalog::{VERBS, VerbSpec, find_verb, search_verbs, verb_schema_json};
pub use dispatch::{AppContext, Command, Outcome, execute};
pub use format::render_outcome;
pub use papertiger_store::mutate::{ClaimFilter, DecomposeNode, NewPlan, NewTask, TaskEdit};
pub use papertiger_store::query::{ListFilter, ListStatusFilter, LogFilter};
pub use papertiger_store::search::SearchQuery;
pub use session::{SessionOverrides, resolve_session};

pub use papertiger_github::{IntakeReport, IntakeRequest};
pub use papertiger_github::{SwoopReport, SwoopRequest};
