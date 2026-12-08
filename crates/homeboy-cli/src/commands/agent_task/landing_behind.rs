//! What landing does with a green head that is behind its base.
//!
//! Being behind alone is not a reason to refresh: a base that moves faster
//! than CI would otherwise exhaust every update budget. A behind head merges
//! as is when the base does not require up-to-date branches, the merge is
//! clean, and the base's changes since the merge base touch none of the
//! head's files.
use super::gh_json;
use homeboy::core::{Error, Result};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path, time::Duration};

/// Local merge evidence for a behind head against the current base.
pub(super) struct MergeEvidence {
    /// `git merge-tree --write-tree <base> <head>` exited cleanly.
    pub clean: bool,
    /// Files the base changed since the merge base.
    pub base_files: BTreeSet<String>,
    /// Files the head changed since the merge base.
    pub head_files: BTreeSet<String>,
}

#[derive(Debug, PartialEq)]
pub(super) enum BehindLanding {
    /// Merge the head as is, pinned to its commit.
    Merge,
    /// Refresh the head with the base, naming why.
    Update(String),
    /// The head conflicts with the base; its Cook must repair it.
    Repair,
}

/// The landing decision for a green head that is behind its base. Evidence is
/// gathered only when protection allows merging a behind head.
pub(super) fn decide(
    requires_up_to_date: bool,
    evidence: impl FnOnce() -> Result<MergeEvidence>,
) -> BehindLanding {
    if requires_up_to_date {
        return BehindLanding::Update("base protection requires up-to-date branches".into());
    }
    match evidence() {
        Err(error) => {
            BehindLanding::Update(format!("merge evidence unavailable: {}", error.message))
        }
        Ok(evidence) if !evidence.clean => BehindLanding::Repair,
        Ok(evidence) if !evidence.base_files.is_disjoint(&evidence.head_files) => {
            BehindLanding::Update("base changed files the head also changes".into())
        }
        Ok(_) => BehindLanding::Merge,
    }
}

/// Whether branch protection or a ruleset on `branch` requires heads to be up
/// to date. Unreadable protection counts as required.
pub(super) fn requires_up_to_date(repo: &str, branch: &str, merge_state: &Value) -> bool {
    // GitHub reports BEHIND only when protection requires an up-to-date head.
    if merge_state == "BEHIND" {
        return true;
    }
    let classic = gh_json(&[
        "api",
        &format!("repos/{repo}/branches/{branch}/protection/required_status_checks"),
    ]);
    let classic_strict = match classic {
        Ok(checks) => checks["strict"] == true,
        // Unprotected, or protected without required status checks.
        Err(error) if error.message.contains("HTTP 404") => false,
        Err(_) => return true,
    };
    let rules = match gh_json(&["api", &format!("repos/{repo}/rules/branches/{branch}")]) {
        Ok(rules) => rules,
        Err(_) => return true,
    };
    classic_strict
        || rules.as_array().into_iter().flatten().any(|rule| {
            rule["type"] == "required_status_checks"
                && rule["parameters"]["strict_required_status_checks_policy"] == true
        })
}

/// Fetch `base` and `head` into a scratch blobless repository and read the
/// merge result and each side's changed files since their merge base.
pub(super) fn merge_evidence(repo: &str, base: &str, head: &str) -> Result<MergeEvidence> {
    let dir = tempfile::tempdir().map_err(|e| Error::internal_io(e.to_string(), None))?;
    let root = dir.path();
    let git = |args: &[&str]| homeboy_core::git::run_git(root, args, "landing merge evidence");
    git(&["init", "--bare", "--quiet"])?;
    git(&[
        "remote",
        "add",
        "origin",
        &format!("https://github.com/{repo}.git"),
    ])?;
    git(&["config", "credential.helper", "!gh auth git-credential"])?;
    homeboy_core::git::run_git_with_env_timeout(
        root,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--filter=blob:none",
            "origin",
            base,
            head,
        ],
        "git fetch",
        &[],
        Duration::from_secs(300),
    )?;
    let merge_base = git(&["merge-base", base, head])?.trim().to_string();
    let changed = |tip: &str| -> Result<BTreeSet<String>> {
        Ok(
            git(&["diff", "--name-only", "--no-renames", &merge_base, tip])?
                .lines()
                .map(str::to_string)
                .collect(),
        )
    };
    Ok(MergeEvidence {
        clean: merge_tree_clean(root, base, head)?,
        base_files: changed(base)?,
        head_files: changed(head)?,
    })
}

fn merge_tree_clean(root: &Path, base: &str, head: &str) -> Result<bool> {
    let output = homeboy_core::git::run_git_output(
        root,
        &["merge-tree", "--write-tree", base, head],
        "git merge-tree",
    )?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::internal_unexpected(format!(
            "git merge-tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behind_green_head_merges_only_when_clean_disjoint_and_unprotected() {
        let files = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect();
        for (requires_up_to_date, clean, base_files, expected) in [
            (false, true, &["base.rs"][..], "merge"),
            (false, true, &["base.rs", "head.rs"][..], "update"),
            (false, false, &["base.rs"][..], "repair"),
            (true, true, &["base.rs"][..], "update"),
        ] {
            let decision = decide(requires_up_to_date, || {
                assert!(!requires_up_to_date, "evidence is read only when needed");
                Ok(MergeEvidence {
                    clean,
                    base_files: files(base_files),
                    head_files: files(&["head.rs"]),
                })
            });
            let got = match decision {
                BehindLanding::Merge => "merge",
                BehindLanding::Update(_) => "update",
                BehindLanding::Repair => "repair",
            };
            assert_eq!(
                got, expected,
                "{requires_up_to_date} {clean} {base_files:?}"
            );
        }
    }
}
