//! Best-effort, read-only comparison of a Cook's origin base with its parent.

use std::path::Path;
use std::time::{Duration, Instant};

use homeboy::core::engine::shell::quote_args;
use homeboy::core::git::{self, release_download::parse_github_url, GhClient};
use serde::{Deserialize, Serialize};

use super::run::{AgentTaskCookArgs, ResolvedCookRepository};
use super::run_destination::{
    resolve_cook_base, resolve_cook_issue_with_deadline, resolve_cook_pull_request_with_deadline,
};
use super::run_repository::cook_workspace_path;

pub(crate) const DEFAULT_BASE_BEHIND_THRESHOLD: u64 = 50;
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BaseBehindWarning {
    code: &'static str,
    message: String,
    behind_by: u64,
    sync_command: String,
}

#[derive(Deserialize)]
struct ForkMetadata {
    parent: Option<ParentRepository>,
}

#[derive(Deserialize)]
struct ParentRepository {
    owner: ParentOwner,
    clone_url: String,
}

#[derive(Deserialize)]
struct ParentOwner {
    login: String,
}

#[derive(Deserialize)]
struct Comparison {
    ahead_by: u64,
}

pub(super) fn preview_warning(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
    destination: Option<&Path>,
) -> Option<BaseBehindWarning> {
    let checkout = checkout_path(args, repository, destination)?;
    warning(&checkout, args.base_behind_threshold, || args.base.clone())
}

/// Resolve the same base as preview, without provisioning a worktree. Defer
/// issue/PR and default-branch resolution until we know there's a parent.
pub(crate) fn submission_warning(
    mut args: AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
) -> Option<BaseBehindWarning> {
    let checkout = checkout_path(&args, repository, None)?;
    warning(&checkout, args.base_behind_threshold, || {
        args.preview = true;
        let deadline = Some(Instant::now() + PROBE_TIMEOUT);
        resolve_cook_issue_with_deadline(&mut args, deadline).ok()?;
        resolve_cook_pull_request_with_deadline(&mut args, deadline).ok()?;
        resolve_cook_base(&mut args, repository).ok()?;
        args.base
    })
}

fn checkout_path(
    args: &AgentTaskCookArgs,
    repository: Option<&ResolvedCookRepository>,
    destination: Option<&Path>,
) -> Option<std::path::PathBuf> {
    repository
        .map(|repo| repo.root.clone())
        .or_else(|| {
            [
                args.dispatch.cwd.as_deref(),
                args.to_worktree.as_deref(),
                args.dispatch.workspace.as_deref(),
                args.repository_identity
                    .as_ref()
                    .and_then(|identity| identity["repository_path"].as_str()),
            ]
            .into_iter()
            .flatten()
            .find_map(|path| cook_workspace_path(path).ok().flatten())
        })
        .or_else(|| destination.map(Path::to_path_buf))
}

fn warning(
    checkout: &Path,
    threshold: u64,
    resolve_base: impl FnOnce() -> Option<String>,
) -> Option<BaseBehindWarning> {
    // Read the configured URL for GitHub identity, but let ls-remote use
    // Git's effective transport (including insteadOf rewrites).
    let remote_url = |key: &str| {
        git_read(checkout, &["config", "--get-all", key], PROBE_TIMEOUT)?
            .lines()
            .next()
            .map(str::to_owned)
    };
    let origin = remote_url("remote.origin.url")?;
    let upstream = remote_url("remote.upstream.url");
    let fork = parse_github_url(&origin);
    let client = fork.as_ref().map(GhClient::for_repo);
    let (parent_remote, parent_owner) = match &upstream {
        Some(url) => (
            "upstream".to_owned(),
            parse_github_url(url)
                .filter(|parent| fork.as_ref().is_some_and(|fork| parent.host == fork.host))
                .map(|parent| parent.owner),
        ),
        None => {
            let client = client.as_ref()?;
            let metadata: ForkMetadata = client
                .api_json_until(
                    &format!("repos/{}", client.repo()?),
                    Instant::now() + PROBE_TIMEOUT,
                )
                .ok()?;
            let parent = metadata.parent?;
            (parent.clone_url, Some(parent.owner.login))
        }
    };
    let base = resolve_base()?;
    let reference = format!("refs/heads/{base}");
    let origin_sha = remote_tip(checkout, "origin", &reference);
    let parent_sha = remote_tip(checkout, &parent_remote, &reference);
    let local = origin_sha.as_deref().zip(parent_sha.as_deref());
    let behind_by = local
        .and_then(|(origin, parent)| {
            if origin == parent {
                Some(0)
            } else {
                local_count(checkout, origin, parent)
            }
        })
        .or_else(|| {
            github_count(
                client.as_ref()?,
                parent_owner.as_deref()?,
                origin_sha.as_deref().unwrap_or(&base),
                parent_sha.as_deref().unwrap_or(&base),
            )
        })?;
    if behind_by <= threshold {
        return None;
    }
    let sync_command = if upstream.is_some() {
        let fetch = quote_args(&["git".into(), "fetch".into(), "upstream".into(), reference]);
        let refspec = format!("FETCH_HEAD:refs/heads/{base}");
        let push = quote_args(&["git".into(), "push".into(), "origin".into(), refspec]);
        format!("{fetch} && {push}")
    } else {
        let client = client.as_ref()?;
        let fork = client.repo()?;
        let fork = if client.host() == "github.com" {
            fork.to_owned()
        } else {
            format!("{}/{fork}", client.host())
        };
        quote_args(&[
            "gh".into(),
            "repo".into(),
            "sync".into(),
            fork,
            "--branch".into(),
            base.clone(),
        ])
    };
    Some(BaseBehindWarning {
        code: "base_behind_upstream",
        message: format!("origin/{base} is {behind_by} commits behind upstream/{base}"),
        behind_by,
        sync_command,
    })
}

fn remote_tip(checkout: &Path, remote: &str, reference: &str) -> Option<String> {
    let output = git_read(
        checkout,
        &["ls-remote", "--refs", "--", remote, reference],
        PROBE_TIMEOUT,
    )?;
    let (sha, name) = output.split_once('\t')?;
    (name == reference
        && matches!(sha.len(), 40 | 64)
        && sha.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| sha.to_owned())
}

fn local_count(checkout: &Path, origin: &str, parent: &str) -> Option<u64> {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let read = |args: &[&str]| {
        git_read(
            checkout,
            args,
            deadline.saturating_duration_since(Instant::now()),
        )
    };
    // Shallow history can produce a plausible but incorrect count. Requiring
    // a merge base also avoids treating unrelated histories as a stale fork.
    if read(&["rev-parse", "--is-shallow-repository"])? != "false" {
        return None;
    }
    read(&["merge-base", origin, parent])?;
    read(&["rev-list", "--count", &format!("{origin}..{parent}")])?
        .parse()
        .ok()
}

fn git_read(checkout: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    if timeout.is_zero() {
        return None;
    }
    let output = git::run_git_output_with_env_timeout(
        checkout,
        args,
        "Cook base freshness probe",
        &[
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ],
        timeout,
    )
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn github_count(client: &GhClient, parent_owner: &str, origin: &str, parent: &str) -> Option<u64> {
    // GitHub's ahead_by is the number of commits on the compare head (the
    // parent) that the comparison base (origin) lacks. Only need the count.
    let encode = |reference: &str| -> String {
        reference
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect()
    };
    let path = format!(
        "repos/{}/compare/{}...{}:{}?per_page=1",
        client.repo()?,
        encode(origin),
        encode(parent_owner),
        encode(parent),
    );
    let comparison: Comparison = client
        .api_json_until(&path, Instant::now() + PROBE_TIMEOUT)
        .ok()?;
    Some(comparison.ahead_by)
}

pub(crate) fn warning_lines(payload: &serde_json::Value) -> impl Iterator<Item = String> + '_ {
    payload["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|warning| {
            Some(format!(
                "Warning: {}\nSync: {}",
                warning["message"].as_str()?,
                warning["sync_command"].as_str()?
            ))
        })
}
