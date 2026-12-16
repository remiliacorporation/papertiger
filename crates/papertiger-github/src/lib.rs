#![forbid(unsafe_code)]

pub mod sync;
pub mod transport;

#[cfg(test)]
mod tests;

pub use sync::{SyncReport, sync_repository};
pub use transport::{GhCliTransport, GitHubTransport, RemoteIssueSnapshot};
