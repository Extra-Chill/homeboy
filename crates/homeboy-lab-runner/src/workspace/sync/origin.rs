//! Exact Git pins fetched with runner-owned credentials.
use super::protocol::io;
use super::*;
use std::process::Command;

pub(super) fn allowed(origin: &str) -> bool {
    !origin.chars().any(char::is_whitespace)
        && source_materialization::validate_lab_stack_repository(origin, "source").is_ok()
        && !source_materialization::requires_controller_routed_workspace_sync(origin)
}

pub(super) fn command() -> Command {
    let mut git = Command::new("git");
    git.args([
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.https.allow=always",
        "-c",
        "protocol.ssh.allow=always",
    ])
    .env("GIT_ALLOW_PROTOCOL", "https:ssh")
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
    .env("SSH_ASKPASS_REQUIRE", "never");
    git
}

pub(super) fn valid_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn contains(cache: &Path, sha: &str, control: &WorkspaceControl) -> bool {
    valid_sha(sha)
        && control
            .output(
                command()
                    .current_dir(cache)
                    .env("GIT_NO_LAZY_FETCH", "1")
                    .args(["rev-parse", "--verify", &format!("{sha}^{{commit}}")]),
                "verify runner Git pin",
            )
            .is_ok_and(|out| {
                out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == sha
            })
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FetchFailure {
    AuthDenied,
    OriginUnreachable,
    OriginFetchFailed,
    OriginTransportUnsupported,
}

impl FetchFailure {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::AuthDenied => "auth_denied",
            Self::OriginUnreachable => "origin_unreachable",
            Self::OriginFetchFailed => "origin_fetch_failed",
            Self::OriginTransportUnsupported => "origin_transport_unsupported",
        }
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct FetchInventory {
    pub verified: Vec<String>,
    pub fetched: bool,
    pub failure: Option<FetchFailure>,
}

/// Missing pins are normal (a controller worktree can contain unpublished commits).
/// Return only a classified failure to the controller, not runner credential diagnostics.
pub(super) fn fetch(
    cache: &Path,
    origin: &str,
    pins: &[String],
    control: &WorkspaceControl,
) -> Result<FetchInventory> {
    let mut inventory = FetchInventory::default();
    if pins.is_empty() || !pins.iter().all(|sha| valid_sha(sha)) {
        return Err(io("invalid runner Git pins"));
    }
    if !allowed(origin) {
        inventory.failure = Some(FetchFailure::OriginTransportUnsupported);
        return Ok(inventory);
    }
    let parent = cache.parent().ok_or_else(|| io("invalid Git cache path"))?;
    fs::create_dir_all(parent).map_err(io)?;
    let lock = fs::File::create(cache.with_extension("gate-lock")).map_err(io)?;
    lock.lock().map_err(io)?;
    control.checkpoint()?;
    if !cache.join("HEAD").is_file() {
        let format = if pins[0].len() == 64 {
            "sha256"
        } else {
            "sha1"
        };
        let output = control.output(
            &mut homeboy_core::git::git_command(
                parent,
                &[
                    std::ffi::OsStr::new("init"),
                    std::ffi::OsStr::new("--bare"),
                    std::ffi::OsStr::new("--object-format"),
                    std::ffi::OsStr::new(format),
                    cache.as_os_str(),
                ],
                &[],
            ),
            "initialize runner Git cache",
        )?;
        super::protocol::child_output(output, "initialize runner Git cache")?;
    }
    let rewritten = control.output(
        command()
            .current_dir(cache)
            .args(["ls-remote", "--get-url", "--", origin]),
        "resolve runner origin transport",
    )?;
    if !rewritten.status.success() || !allowed(String::from_utf8_lossy(&rewritten.stdout).trim()) {
        inventory.failure = Some(FetchFailure::OriginTransportUnsupported);
        return Ok(inventory);
    }
    let fetch_ref = |refspec: &str| {
        control.output(
            command().current_dir(cache).args([
                "-c",
                "gc.auto=0",
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                "http.lowSpeedTime=15",
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
                origin,
                refspec,
            ]),
            "fetch exact source pin from runner origin",
        )
    };
    for sha in pins {
        if !contains(cache, sha, control) {
            let output = fetch_ref(&format!("+{sha}:refs/homeboy/{sha}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
                if [
                    "not our ref",
                    "unadvertised object",
                    "couldn't find remote ref",
                ]
                .iter()
                .any(|pattern| stderr.contains(pattern))
                {
                    continue;
                }
                inventory.failure = Some(
                    if [
                        "authentication",
                        "permission denied",
                        "repository not found",
                        "could not read username",
                        "returned error: 403",
                        "returned error: 401",
                    ]
                    .iter()
                    .any(|pattern| stderr.contains(pattern))
                    {
                        FetchFailure::AuthDenied
                    } else if [
                        "could not resolve",
                        "failed to connect",
                        "connection refused",
                        "connection timed out",
                        "network is unreachable",
                        "proxy",
                        "connection reset",
                        "operation too slow",
                        "remote end hung up",
                    ]
                    .iter()
                    .any(|pattern| stderr.contains(pattern))
                    {
                        FetchFailure::OriginUnreachable
                    } else {
                        FetchFailure::OriginFetchFailed
                    },
                );
                break;
            }
            if !contains(cache, sha, control) {
                return Err(io(
                    "runner origin fetch did not verify the requested commit",
                ));
            }
            inventory.fetched = true;
        }
        if !inventory.verified.contains(sha) {
            inventory.verified.push(sha.clone());
        }
    }
    // A server may refuse unadvertised SHAs even when reachable from a
    // published tip. Fetch the remote default tip when exact pins were missing.
    if inventory.failure.is_none() && pins.iter().any(|sha| !contains(cache, sha, control)) {
        let output = fetch_ref("+HEAD:refs/homeboy/origin-head")?;
        if output.status.success() {
            let tip = control.read_git_evidence(
                cache,
                &["rev-parse", "--verify", "refs/homeboy/origin-head^{commit}"],
            )?;
            if contains(cache, &tip, control) && !inventory.verified.contains(&tip) {
                inventory.verified.push(tip);
            }
            inventory.fetched = true;
        }
    }
    for sha in pins {
        if !inventory.verified.contains(sha) && contains(cache, sha, control) {
            inventory.verified.push(sha.clone());
        }
    }
    control.checkpoint()?;
    Ok(inventory)
}
