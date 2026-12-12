#![forbid(unsafe_code)]

pub mod authority;
pub mod plumbing;

#[cfg(test)]
mod tests;

pub use authority::{
    AuthorityResolution, AuthoritySource, RouteInfo, resolve_authority, route_clear, route_set,
    route_show,
};
pub use plumbing::{
    commit_exists, current_head, detect_github_repo, diff_changed_paths, repository_name,
    resolve_commit_spec, resolve_rev,
};
