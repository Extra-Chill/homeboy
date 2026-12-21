//! Read-only validation of an explicit Cook base against the promotion remote.

use super::run::*;
use homeboy::core::{git, Error, ErrorCode, Result};
use std::time::{Duration, Instant};

const BASE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BRANCH_SUGGESTIONS: usize = 11;

pub(super) fn validate_explicit_cook_base(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
) -> Result<()> {
    let Some(base) = args.base.as_deref() else {
        return Ok(());
    };
    let identity = |key| args.repository_identity.as_ref()?.get(key)?.as_str();
    let destination = args.dispatch.cwd.as_deref().or(args.to_worktree.as_deref());
    let checkout = destination
        .map(cook_workspace_path)
        .transpose()?
        .flatten()
        .or_else(|| repository.map(|repo| repo.source_checkout.clone()))
        .or_else(|| identity("repository_path").map(PathBuf::from))
        .or_else(|| identity("workspace_path").map(PathBuf::from));
    if let Some(path) = checkout {
        // Provider-owned workspaces can intentionally have no origin. Leave
        // those to their existing workspace/base contract.
        if git::remote_origin_url(&path).is_some() {
            return validate_origin_branch(&path, "origin", base);
        }
    } else if let Some(url) = identity("remote_url") {
        // A URL-only repository will be cloned with this URL as its origin.
        return validate_origin_branch(&std::env::temp_dir(), url, base);
    }
    Ok(())
}

fn validate_origin_branch(path: &Path, remote: &str, base: &str) -> Result<()> {
    let deadline = Instant::now() + BASE_PROBE_TIMEOUT;
    let reference = format!("refs/heads/{base}");
    let exact = probe_origin(path, &["--heads", "--", remote, &reference], deadline)?;
    // ls-remote patterns can match ref tails or globs; only the exact branch
    // name divided from its object ID by a tab is evidence of existence.
    if exact.lines().any(|line| {
        line.split_once('\t')
            .is_some_and(|(_, name)| name == reference)
    }) {
        return Ok(());
    }

    // A second read is only needed for diagnostics. Include HEAD in the same
    // advertisement so the default is based on origin, not stale local refs.
    let listing = probe_origin(
        path,
        &["--symref", "--", remote, "HEAD", "refs/heads/*"],
        deadline,
    )
    .unwrap_or_default();
    let mut branches = Vec::new();
    let mut default = None;
    for (oid, name) in listing.lines().filter_map(|line| line.split_once('\t')) {
        if let Some(branch) = name.strip_prefix("refs/heads/") {
            branches.push(branch);
        } else if name == "HEAD" {
            default = oid.strip_prefix("ref: refs/heads/").or(default);
        }
    }
    let unqualified = base.split_once('/').map(|(_, branch)| branch);
    let suggestion = unqualified
        .filter(|branch| branches.contains(branch))
        .map(|branch| format!("--base {}", homeboy::core::error::posix_quote_arg(branch)));
    branches.sort_unstable_by_key(|branch| {
        (
            Some(*branch) != default,
            Some(*branch) != unqualified,
            homeboy_engine_primitives::text::levenshtein(unqualified.unwrap_or(base), branch),
            *branch,
        )
    });
    branches.dedup();
    branches.truncate(MAX_BRANCH_SUGGESTIONS);
    let mut message = format!("Cook base `{base}` does not exist as a branch on origin.");
    if !branches.is_empty() {
        message.push_str(&format!(" Branches on origin: {}.", branches.join(", ")));
    }
    if let Some(fix) = &suggestion {
        message.push_str(&format!(" Use `{fix}`."));
    }
    Err(Error::validation_invalid_argument(
        "base",
        message,
        Some(base.to_string()),
        suggestion.map(|fix| vec![fix]),
    ))
}

fn probe_origin(path: &Path, args: &[&str], deadline: Instant) -> Result<String> {
    let mut command = vec!["ls-remote"];
    command.extend_from_slice(args);
    let output = git::run_git_output_with_env_timeout(
        path,
        &command,
        "check Cook base on origin",
        &[("GIT_TERMINAL_PROMPT".to_string(), "0".to_string())],
        deadline.saturating_duration_since(Instant::now()),
    );
    match output {
        Ok(output) if output.status.success() => {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        // Transport failure is not proof a branch is missing. Do not include
        // raw Git diagnostics (which can contain remote credentials).
        _ => Err(Error::new(
            ErrorCode::RemoteCommandFailed,
            "Could not check the Cook base on origin; check Git connectivity and credentials, then retry",
            json!({"operation": "git ls-remote", "remote": "origin"}),
        )
        .with_retryable(true)),
    }
}
