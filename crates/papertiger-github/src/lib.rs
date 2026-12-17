#![forbid(unsafe_code)]

pub mod intake;
pub use intake::{IntakeReport, IntakeRequest, intake};
pub mod sync;
pub mod transport;

#[cfg(test)]
mod tests;

pub use sync::{SyncReport, sync_repository};
pub use transport::{
    GhCliTransport, GhRunner, GitHubTransport, ProcessGh, RemoteIssueSnapshot, RepoInfo,
};

pub mod pulls;

pub mod swoop;
pub use swoop::{SwoopReport, SwoopRequest, swoop};
mod brief;
pub use brief::verified_brief;
mod delivery;
pub use delivery::apply_publication;
