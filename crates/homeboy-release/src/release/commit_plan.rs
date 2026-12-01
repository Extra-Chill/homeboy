//! Commit-level release preview (#19675).
//!
//! `--dry-run` must explain *why* a component would (not) release, whoever owns
//! the release and whether or not the full plan validates: the commits in the
//! component's release pathspec since the last tag, each commit's category,
//! and the bump and version they produce. Built from local history only, so a
//! CI-owned deferral still never fetches or mutates the checkout.

use homeboy_core::component::Component;
use homeboy_core::error::{Error, Result};
use homeboy_core::git;

use super::scope::ReleaseScope;
use super::types::{
    ReleaseCommandInput, ReleaseCommitPlan, ReleaseCommitPlanEntry, ReleasePlanInvalidRule,
};

/// Build the commit plan for `input` and its releasable-commit count. The bump
/// comes from [`super::workflow::command_bump`], the same owner the release
/// itself uses.
pub(super) fn build(
    input: &ReleaseCommandInput,
    component: &Component,
    scope: &ReleaseScope,
) -> Result<(ReleaseCommitPlan, usize)> {
    let scope = scope.clone().with_local_history();
    let (latest_tag, commits) = scope.commits_since_latest_tag()?;
    let (bump, releasable) = super::workflow::command_bump(input, component, &scope)?;
    let current_version = super::version::read_component_version(component)
        .ok()
        .map(|info| info.version);
    let new_version = current_version
        .as_deref()
        .and_then(|current| next_version(&scope, current, &bump));

    let plan = ReleaseCommitPlan {
        range: latest_tag
            .as_deref()
            .map(|tag| format!("{tag}..HEAD"))
            .unwrap_or_else(|| "HEAD".to_string()),
        latest_tag,
        bump_reason: bump_reason(input, &commits, &bump, releasable),
        commits: commits.iter().map(entry).collect(),
        bump,
        current_version,
        new_version,
        invalid_rules: Vec::new(),
    };
    Ok((plan, releasable))
}

/// The rules named by a planner validation error.
pub(super) fn invalid_rules(error: &Error) -> Vec<ReleasePlanInvalidRule> {
    let rule = |value: &serde_json::Value| {
        Some(ReleasePlanInvalidRule {
            rule: value.get("field")?.as_str()?.to_string(),
            problem: value.get("problem")?.as_str()?.to_string(),
        })
    };
    let rules: Vec<_> = match error.details.get("errors").and_then(|v| v.as_array()) {
        Some(errors) => errors.iter().filter_map(rule).collect(),
        None => rule(&error.details).into_iter().collect(),
    };
    if rules.is_empty() {
        return vec![ReleasePlanInvalidRule {
            rule: "release-plan".to_string(),
            problem: error.message.clone(),
        }];
    }
    rules
}

fn next_version(scope: &ReleaseScope, current: &str, bump: &str) -> Option<String> {
    match bump {
        "none" => None,
        "head" => Some(current.to_string()),
        _ => {
            let base = super::planning_semver::release_version_baseline(scope, current)
                .map(|baseline| baseline.authoritative)
                .unwrap_or_else(|_| current.to_string());
            super::version::increment_version(&base, bump)
        }
    }
}

fn entry(commit: &git::CommitInfo) -> ReleaseCommitPlanEntry {
    let category = super::planning_semver::commit_type(&commit.category);
    let bump = commit.category.bump();
    let reason = match (&commit.category, bump) {
        (git::CommitCategory::Breaking, _) => "breaking change requires a major bump".to_string(),
        (git::CommitCategory::Other, _) => {
            "no conventional-commit prefix; treated as a patch".to_string()
        }
        (git::CommitCategory::Merge, _) => "merge commit; skipped".to_string(),
        (git::CommitCategory::Release, _) => "release commit; skipped".to_string(),
        (_, Some(bump)) => format!("`{category}` requires a {} bump", bump.as_str()),
        (_, None) => format!("`{category}` does not release on its own; skipped"),
    };
    ReleaseCommitPlanEntry {
        sha: commit.hash.clone(),
        subject: commit.subject.clone(),
        category: category.to_string(),
        bump: bump.map(|bump| bump.as_str().to_string()),
        reason,
    }
}

fn bump_reason(
    input: &ReleaseCommandInput,
    commits: &[git::CommitInfo],
    bump: &str,
    releasable: usize,
) -> String {
    if input.pipeline.head {
        return "--head releases the version already at HEAD".to_string();
    }
    if let Some(requested) = input.bump_override.as_deref() {
        return format!("--bump {requested} was requested");
    }
    let Some(highest) = git::recommended_bump_from_commits(commits) else {
        return match bump {
            "none" => format!(
                "none of the {} considered commit(s) requires a release",
                commits.len()
            ),
            _ => format!("{bump}: dependency lock refresh requires a release"),
        };
    };
    let mut reason = format!(
        "{bump}: highest commit category requires {} ({releasable} releasable of {} considered commit(s))",
        highest.as_str(),
        commits.len()
    );
    if bump != highest.as_str() {
        reason.push_str(&format!(
            "; release policy adjusted {} to {bump} (pre-1.0 breaking changes are minor; oversized patch releases are minor)",
            highest.as_str()
        ));
    }
    reason
}
