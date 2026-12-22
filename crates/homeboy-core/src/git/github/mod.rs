//! Component-aware GitHub primitives: issue and PR CRUD via the `gh` CLI.
//!
//! Shells out to `gh` (no new deps), mirroring the existing pattern used by
//! `core/release/executor::run_github_release`. All operations are scoped to a
//! component ID — the component's `remote_url` (or `git remote get-url origin`
//! fallback) resolves the GitHub owner/repo automatically.
//!
//! # Why this lives in `core/git`
//!
//! These operations are component-scoped git-graph operations, same shape as
//! `git commit`, `git push`, `git tag`. Grouping them under `git` keeps the
//! CLI surface coherent (`homeboy git issue create`, `homeboy git pr create`)
//! and reuses the existing `resolve_target` component → path resolution.
//!
//! # Error model
//!
//! When `gh` is missing, not authenticated, or fails, these functions return
//! a structured error with recovery hints. Callers get a real failure instead
//! of a silent skip — different from `run_github_release`, which soft-fails
//! because the tag is already pushed by that point.
//!
//! # Module layout
//!
//! This module was split from a single 2200-line file into focused submodules
//! (mechanical move; public API preserved via the re-exports below):
//! - [`client`] — component → owner/repo resolution, `gh` readiness/run
//!   wrappers, token discovery, shared parsing helpers.
//! - [`issues`] — issue create/comment/close/edit/find.
//! - [`pulls`] — PR create/edit/find/view/files/merge.
//! - [`pr_view_record`] — the one `gh pr view` field superset, args builder,
//!   and parser shared with the sibling `git::pr_land` / `git::pr_refresh`
//!   consumers.
//! - [`fleet`] — batch PR reporting and landing.
//! - [`readiness`] — CI-check classification and merge-readiness reasoning.

pub mod body_file;
mod checks;
mod client;
pub mod cook_ci;
#[cfg(all(test, unix))]
mod fake_gh;
mod fleet;
mod issues;
mod pr_view_record;
mod pulls;
mod readiness;

// Re-export the shared GitHub output/option types at this module path so
// existing `super::github::X` paths (parent `git` module + `github_pr_comments`)
// keep resolving after the split. This matches the exact type set the original
// single-file module exposed through `git::github::`.
pub use super::github_types::{
    GithubFindItem, GithubFindOutput, GithubIssueOutput, GithubPrOutput, GithubPrReadinessOutput,
    GithubPrView, IssueCloseOptions, IssueCloseReason, IssueCommentOptions, IssueCreateOptions,
    IssueEditOptions, IssueFindOptions, IssueState, PrCreateOptions, PrEditOptions, PrFindOptions,
    PrMergeOptions, PrMergeReadiness, PrMergeabilityReconcileOptions,
    PrMergeabilityReconcileOutput, PrReadinessBlocker, PrState,
};

// Internal helpers shared with sibling modules (e.g. `github_pr_comments`),
// re-exported at this module path so existing `super::github::X` paths keep
// resolving after the split.
pub use body_file::{push_api_markdown_body_file_arg, push_markdown_body_file_arg};
// Shared status-check classifier consumed by the readiness summary, the fleet
// rollup, and the sibling PR-land merge gate (`crate::git::pr_land`).
pub use checks::latest_checks;
pub(in crate::git) use checks::{classify_check, CheckClass};
pub(in crate::git) use client::resolve_component_github;
// The single `gh pr view` request/parse contract shared by `pulls::pr_view`
// and the sibling consumers `crate::git::pr_land` / `crate::git::pr_refresh`.
pub(in crate::git) use pr_view_record::pr_view_args;
pub use pr_view_record::{parse_pr_view, PrViewRecord};

// Public probe/token helpers.
pub use client::{gh_probe_succeeds, github_token_from_env_or_gh, publication_repository};

// Issue operations.
pub use issues::{issue_close, issue_comment, issue_create, issue_edit, issue_find};

// Pull-request operations.
pub use pulls::{
    pr_create, pr_create_with_token, pr_edit, pr_edit_with_token, pr_files, pr_find,
    pr_find_by_commit, pr_find_with_token, pr_merge, pr_ready, pr_ready_with_token, pr_view,
    pr_view_with_token,
};

// Fleet operations.
pub use fleet::pr_fleet;

// Readiness / mergeability reasoning.
pub use readiness::{pr_readiness, pr_reconcile_mergeability};
