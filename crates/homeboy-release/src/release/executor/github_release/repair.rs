//! Manual-recovery command builders, hints, and logging for failed releases.

use homeboy_core::component::{Component, GithubConfig};
use homeboy_core::error::posix_quote_arg;
use homeboy_core::git::release_download::GitHubRepo;

use super::gh_cli::{
    gh_env_hint, gh_env_prefix, gh_latest_release_tag, github_cli_env, safe_filename,
};

/// Decide which Latest flag publishing `tag` must pass, for the publication
/// itself and for its printed recovery commands.
///
/// Release runs overlap, so an older version can publish after a newer one. It
/// must not take the marker back from a newer release of the same component,
/// even when that component is configured to own it. Call this right before
/// publishing: the answer goes stale as soon as another release publishes.
pub(super) fn release_latest_arg(
    component: &Component,
    github: &GitHubRepo,
    tag: &str,
) -> Option<&'static str> {
    let configured = match component.github.release_latest {
        Some(false) => return Some("--latest=false"),
        Some(true) => Some("--latest"),
        None => None,
    };
    match gh_latest_release_tag(github, &component.github) {
        Ok(Some(current)) if is_newer_release(component, &current, tag) => {
            homeboy_core::log_status!(
                "release",
                "{} is newer than {} — leaving it as GitHub's Latest release",
                current,
                tag
            );
            Some("--latest=false")
        }
        Ok(_) => configured,
        Err(error) => {
            homeboy_core::log_status!(
                "release",
                "Could not read GitHub's Latest release, so {} was not compared with it: {}",
                tag,
                error
            );
            configured
        }
    }
}

/// Whether `current` is a higher version of this component than `tag`. Tags
/// outside the component's namespace are never comparable.
fn is_newer_release(component: &Component, current: &str, tag: &str) -> bool {
    let version = |tag: &str| {
        homeboy_version::component_release_tag_version(component, tag)
            .ok()
            .flatten()
            .and_then(|version| semver::Version::parse(&version).ok())
    };
    matches!((version(current), version(tag)), (Some(current), Some(tag)) if current > tag)
}

/// Shared by every draft-publication path and its printed recovery command.
pub(super) fn publish_release_args<'a>(
    tag: &'a str,
    repo: &'a str,
    latest_arg: Option<&'a str>,
) -> Vec<&'a str> {
    let mut args = vec!["release", "edit", tag, "--draft=false"];
    args.extend(latest_arg);
    args.extend(["-R", repo]);
    args
}

#[derive(Debug, Clone)]
pub(crate) struct GitHubReleaseRepairCommands {
    pub(crate) notes_file: String,
    pub(crate) notes_guidance: String,
    pub(crate) generate_notes_command: String,
    pub(crate) create_command: String,
    pub(crate) upload_command: String,
    pub(crate) publish_command: String,
    pub(crate) view_command: String,
    pub(crate) env_hint: Option<String>,
    /// True when `notes_file` is the persisted exact Homeboy release body
    /// (issue #3508), so recovery reproduces the identical body rather than
    /// regenerating notes that could diverge.
    pub(crate) exact_body_available: bool,
}

pub(crate) fn github_release_repair_commands(
    tag: &str,
    github: &GitHubRepo,
    config: &GithubConfig,
    artifact_paths: &[String],
    previous_tag: Option<&str>,
    persisted_notes_path: Option<&str>,
    latest_arg: Option<&str>,
) -> GitHubReleaseRepairCommands {
    github_release_repair_commands_with_env(
        tag,
        github,
        artifact_paths,
        previous_tag,
        persisted_notes_path,
        github_cli_env(github, config),
        latest_arg,
    )
}

#[cfg(test)]
pub(crate) fn github_release_repair_commands_with_proxy(
    tag: &str,
    github: &GitHubRepo,
    artifact_paths: &[String],
    previous_tag: Option<&str>,
    proxy_hint: Option<&str>,
) -> GitHubReleaseRepairCommands {
    let env = proxy_hint
        .filter(|value| !value.trim().is_empty())
        .map(|proxy| {
            let mut env = Vec::new();
            if github.host != "github.com" {
                env.push(("GH_HOST".to_string(), github.host.clone()));
            }
            env.push(("HTTPS_PROXY".to_string(), proxy.trim().to_string()));
            env
        })
        .unwrap_or_else(|| {
            if github.host != "github.com" {
                vec![("GH_HOST".to_string(), github.host.clone())]
            } else {
                Vec::new()
            }
        });
    github_release_repair_commands_with_env(
        tag,
        github,
        artifact_paths,
        previous_tag,
        None,
        env,
        None,
    )
}

fn github_release_repair_commands_with_env(
    tag: &str,
    github: &GitHubRepo,
    artifact_paths: &[String],
    previous_tag: Option<&str>,
    persisted_notes_path: Option<&str>,
    env: Vec<(String, String)>,
    latest_arg: Option<&str>,
) -> GitHubReleaseRepairCommands {
    let env_prefix = gh_env_prefix(&env);
    let repo_flag = format!("{}/{}", github.owner, github.repo);
    // When the exact Homeboy release body was persisted to disk (issue #3508),
    // point recovery at THAT file so a manual `gh release create` reproduces the
    // identical body. Only fall back to regenerating notes into a fresh file
    // when no persisted body exists (gh missing/unauth paths, write failure).
    let exact_body_available = persisted_notes_path.is_some();
    let notes_file = persisted_notes_path
        .map(str::to_string)
        .unwrap_or_else(|| format!("build/{}-release-notes.md", safe_filename(tag)));
    let endpoint = format!(
        "repos/{}/{}/releases/generate-notes",
        github.owner, github.repo
    );
    let mut generate_notes = vec![
        format!("{}gh", env_prefix),
        "api".to_string(),
        posix_quote_arg(&endpoint),
        "-f".to_string(),
        posix_quote_arg(&format!("tag_name={}", tag)),
    ];
    if let Some(previous) = previous_tag {
        generate_notes.push("-f".to_string());
        generate_notes.push(posix_quote_arg(&format!("previous_tag_name={}", previous)));
    }
    generate_notes.push("--jq".to_string());
    generate_notes.push(posix_quote_arg(".body"));
    let regenerate_command = format!(
        "{} > {}",
        generate_notes.join(" "),
        posix_quote_arg(&notes_file)
    );
    // The notes-generation step is only meaningful when there is no persisted
    // exact body. With a persisted body, regenerating would risk a divergent
    // result, so the "generate" step becomes a no-op note that reuses the file.
    let generate_notes_command = if exact_body_available {
        format!(
            "# Exact Homeboy release body already saved at {} — use it as-is",
            notes_file
        )
    } else {
        regenerate_command
    };

    let mut create = vec![
        format!("{}gh", env_prefix),
        "release".to_string(),
        "create".to_string(),
        posix_quote_arg(tag),
        "--title".to_string(),
        posix_quote_arg(tag),
        "--notes-file".to_string(),
        posix_quote_arg(&notes_file),
    ];
    for path in artifact_paths {
        create.push(posix_quote_arg(path));
    }
    if let Some(latest) = latest_arg {
        create.push(latest.to_string());
    }
    create.push("-R".to_string());
    create.push(posix_quote_arg(&repo_flag));

    let mut upload = vec![
        format!("{}gh", env_prefix),
        "release".to_string(),
        "upload".to_string(),
        posix_quote_arg(tag),
    ];
    for path in artifact_paths {
        upload.push(posix_quote_arg(path));
    }
    upload.extend([
        "--clobber".to_string(),
        "-R".to_string(),
        posix_quote_arg(&repo_flag),
    ]);
    let publish_command = format!(
        "{}gh {}",
        env_prefix,
        publish_release_args(tag, &repo_flag, latest_arg)
            .iter()
            .map(|arg| posix_quote_arg(arg))
            .collect::<Vec<_>>()
            .join(" ")
    );

    let view_command = format!(
        "{}gh release view {} -R {}",
        env_prefix,
        posix_quote_arg(tag),
        posix_quote_arg(&repo_flag)
    );
    let env_hint = gh_env_hint(github, &env);

    let notes_guidance = if exact_body_available {
        format!(
            "The exact GitHub Release body Homeboy generated is saved at {}. Create the release straight from it (no regeneration) so the body matches byte-for-byte.",
            notes_file
        )
    } else {
        "Review the generated markdown body in the notes file before creating the release; keep it as the content passed to --notes-file.".to_string()
    };

    GitHubReleaseRepairCommands {
        notes_file,
        notes_guidance,
        generate_notes_command,
        create_command: create.join(" "),
        upload_command: upload.join(" "),
        publish_command,
        view_command,
        env_hint,
        exact_body_available,
    }
}

/// Surface the manual recovery commands as step hints so a failed
/// `github.release` step tells the operator exactly how to finish the release
/// from the already-pushed tag + built artifacts without re-tagging.
pub(super) fn repair_hints(repair: &GitHubReleaseRepairCommands) -> Vec<homeboy_core::error::Hint> {
    let mut hints = Vec::new();
    if let Some(env_hint) = repair.env_hint.as_deref() {
        hints.push(homeboy_core::error::Hint {
            message: env_hint.to_string(),
        });
    }
    hints.push(homeboy_core::error::Hint {
        message: format!("Generate release notes: {}", repair.generate_notes_command),
    });
    hints.push(homeboy_core::error::Hint {
        message: format!(
            "Create the GitHub Release from the pushed tag and built artifacts (no new tag): {}",
            repair.create_command
        ),
    });
    hints.push(homeboy_core::error::Hint {
        message: format!("Verify the release exists: {}", repair.view_command),
    });
    hints
}

pub(super) fn existing_draft_repair_hints(
    repair: &GitHubReleaseRepairCommands,
) -> Vec<homeboy_core::error::Hint> {
    let mut hints = Vec::new();
    if let Some(env_hint) = repair.env_hint.as_deref() {
        hints.push(homeboy_core::error::Hint {
            message: env_hint.to_string(),
        });
    }
    hints.push(homeboy_core::error::Hint {
        message: format!(
            "Resume the existing draft by uploading the built artifacts: {}",
            repair.upload_command
        ),
    });
    hints.push(homeboy_core::error::Hint {
        message: format!(
            "After verifying its assets, publish that existing draft: {}",
            repair.publish_command
        ),
    });
    hints.push(homeboy_core::error::Hint {
        message: format!(
            "Verify the release and attached assets: {}",
            repair.view_command
        ),
    });
    hints
}

pub(super) fn repair_data(repair: &GitHubReleaseRepairCommands) -> serde_json::Value {
    serde_json::json!({
        "notes_file": repair.notes_file,
        "notes_guidance": repair.notes_guidance,
        "generate_notes_command": repair.generate_notes_command,
        "create_command": repair.create_command,
        "upload_command": repair.upload_command,
        "publish_command": repair.publish_command,
        "view_command": repair.view_command,
        "env_hint": repair.env_hint,
        "exact_body_available": repair.exact_body_available,
    })
}

pub(super) fn log_repair_commands(repair: &GitHubReleaseRepairCommands) {
    if let Some(hint) = repair.env_hint.as_deref() {
        homeboy_core::log_status!("release", "{}", hint);
    }
    homeboy_core::log_status!(
        "release",
        "Repair release notes file: {}",
        repair.notes_file
    );
    homeboy_core::log_status!("release", "{}", repair.notes_guidance);
    homeboy_core::log_status!(
        "release",
        "Generate notes: `{}`",
        repair.generate_notes_command
    );
    homeboy_core::log_status!("release", "Create release: `{}`", repair.create_command);
    homeboy_core::log_status!("release", "Verify release: `{}`", repair.view_command);
}

pub(crate) fn gh_auth_failure_message(
    github: &GitHubRepo,
    repair: &GitHubReleaseRepairCommands,
) -> String {
    if github.host == "github.com" {
        return "`gh` is not authenticated; GitHub Release was not created.".to_string();
    }

    let proxy_context = repair
        .env_hint
        .as_deref()
        .filter(|hint| hint.contains("Proxy environment is included"))
        .map(|_| " with the inherited/configured proxy environment")
        .unwrap_or("");

    format!(
        "`gh auth status --hostname {}` failed{}; GitHub Release was not created. Authenticate this host with `gh auth login --hostname {}`, or verify the proxy/keyring environment used by the printed repair commands.",
        github.host, proxy_context, github.host
    )
}
