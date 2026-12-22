#![forbid(unsafe_code)]

pub mod digest;
pub mod error;
mod issue_body;
pub mod model;
pub mod privacy;
pub mod redtape_fold;
pub mod remote;
pub use remote::*;
pub mod time;
pub mod tokenizer;
pub mod work;

#[cfg(test)]
mod tests;

pub use digest::{Sha256, chain_commitment, hash_file_sha256, sha256_hex, validate_sha256};
pub use error::{ErrorCode, PtError, PtResult};
pub use issue_body::{
    BodyAnalysis, BodyDialect, DoneCheck, IssueFormat, done_check_command_digest,
    done_check_digest, parse_issue_body, render_redtape_rv1_markdown,
};
pub use model::*;
pub use privacy::{Leak, LeakClass, find_leak, require_leak_free};
pub use redtape_fold::{
    ClaimFold, ClaimHolder, ClaimProgress, IssueCommentRecord, RedtapePin, RedtapeReceipt,
    ResultBlock, TaskDigestTrailer, extract_task_digests, fold_redtape_claims, fold_redtape_pin,
    fold_redtape_receipt, parse_result_block, parse_result_blocks, trusted_commenter,
};
pub use time::{
    ParsedTimestamp, build_uuid_v7, format_rfc3339_utc_millis, new_uuid_v7, now_rfc3339,
    now_unix_millis, parse_rfc3339, validate_uuid_v7,
};
pub use tokenizer::{QueryClass, classify_query, levenshtein_bounded, tokenize_engineering};
pub use work::{
    AcceptanceCriterion, BodyMode, ConflictKind, FieldConflict, FieldValue, IdentityState,
    ParsedGitHubIssue, ReconcileOutcome, Resolution, ResolveRequest, VerificationSpec, WorkBinding,
    WorkConflict, WorkContract, WorkField, WorkObservation, WorkRevision, parse_github_markdown,
    reconcile_three_way, render_github_markdown,
};
mod publication;
pub use publication::*;

mod worker;
pub use worker::*;
mod delivery;
pub use delivery::*;
