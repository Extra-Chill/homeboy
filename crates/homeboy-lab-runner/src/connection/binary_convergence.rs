//! Runner-binary convergence: bring a runner's configured Homeboy binary to a
//! target controller release. `homeboy runner connect` converges to its own
//! build before attaching (#16825); `homeboy upgrade --upgrade-runner`
//! converges to the controller it just installed, because the process running
//! the upgrade is still the old controller (#16845).
//!
//! Convergence is one decision over two observations: the target controller
//! build and the configured remote binary's identity. Active jobs the
//! restarted daemon would not re-adopt defer convergence: the install reports
//! `deferred` with the restart command instead of interrupting them (#20228).
//! Installation reuses the verified release path of `refresh-homeboy` pinned to the target's exact version tag, so it never
//! resolves "latest" and never builds from source. That refresh owns its own
//! runtime-promotion lease and replaces the daemon through its existing
//! in-place restart mechanism (in-place restart or service-unit repoint). It runs
//! before connect takes its own lease, and refresh's reconnect attaches
//! through the non-converging connect, so convergence never re-enters itself.

use homeboy_product_identity::BuildIdentity;

use super::remote_daemon::{remote_homeboy_identity, resolve_ssh_runner};
use super::{load, remote_runner_homeboy_path};
use crate::homeboy_refresh::{install_controller_release, ControllerReleaseInstall};
use crate::{RunnerBinaryConvergence, RunnerBinaryConvergenceStatus};

/// The configured remote binary, as its identity probe reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedRemoteBinary {
    pub(crate) version: String,
    pub(crate) build_identity: Option<String>,
}

/// Converge `runner_id`'s configured binary on the `controller` release.
/// Never fails: every outcome, including an install failure, is reported so
/// the caller decides what follows from whichever binary is configured
/// afterwards.
pub(crate) fn converge_runner_binary(
    runner_id: &str,
    controller: &BuildIdentity,
) -> RunnerBinaryConvergence {
    converge_runner_binary_with(
        controller,
        || configured_remote_binary(runner_id),
        || install_controller_release(runner_id, controller),
    )
}

/// [`converge_runner_binary`] with its observations and install injected.
pub(crate) fn converge_runner_binary_with(
    controller: &BuildIdentity,
    remote: impl FnOnce() -> Result<ObservedRemoteBinary, String>,
    install: impl FnOnce() -> ControllerReleaseInstall,
) -> RunnerBinaryConvergence {
    let to = Some(controller.display.clone());
    let report = |status, from: Option<String>, detail: Option<String>| RunnerBinaryConvergence {
        status,
        from,
        to: to.clone(),
        detail,
        path_binaries: Vec::new(),
        readopted_jobs: 0,
    };
    // A dev or source build has no published release to install; the runner
    // binary is left alone and not even probed.
    let Some(controller_version) = controller_release_version(controller) else {
        return report(
            RunnerBinaryConvergenceStatus::SkippedDevBuild,
            None,
            Some("the controller is not a published release build".to_string()),
        );
    };
    let remote = match remote() {
        Ok(remote) => remote,
        Err(detail) => {
            return report(
                RunnerBinaryConvergenceStatus::SkippedUnverifiable,
                None,
                Some(detail),
            )
        }
    };
    let from = Some(
        remote
            .build_identity
            .clone()
            .unwrap_or_else(|| format!("homeboy {}", remote.version)),
    );
    let Ok(remote_version) =
        semver::Version::parse(homeboy_core::build_identity::canonical(&remote.version))
    else {
        return report(
            RunnerBinaryConvergenceStatus::SkippedUnverifiable,
            from,
            Some(format!(
                "the runner's homeboy reported an unparseable version `{}`",
                remote.version
            )),
        );
    };
    // Same release version: the runner is current. A different build commit
    // at the same version is an explicit dev-sync or select, which
    // convergence must not override.
    if remote_version == controller_version {
        return report(RunnerBinaryConvergenceStatus::AlreadyCurrent, from, None);
    }
    if remote_version > controller_version {
        return report(
            RunnerBinaryConvergenceStatus::SkippedRemoteNewer,
            from,
            Some("the runner's homeboy is newer than the controller; never downgraded".to_string()),
        );
    }
    match install() {
        ControllerReleaseInstall::Installed {
            identity,
            path_binaries,
            readopted_jobs,
        } => RunnerBinaryConvergence {
            status: RunnerBinaryConvergenceStatus::Converged,
            from,
            to: identity.or(to),
            detail: None,
            path_binaries,
            readopted_jobs,
        },
        ControllerReleaseInstall::Deferred {
            reason,
            restart_command,
        } => report(
            RunnerBinaryConvergenceStatus::Deferred,
            from,
            Some(format!(
                "daemon restart pending: {reason}; run `{restart_command}` once it is idle"
            )),
        ),
        ControllerReleaseInstall::Failed(detail) => {
            report(RunnerBinaryConvergenceStatus::Failed, from, Some(detail))
        }
    }
}

/// The controller's release version when it is a published release build: a
/// plain `MAJOR.MINOR.PATCH` version built from a clean, known commit.
fn controller_release_version(controller: &BuildIdentity) -> Option<semver::Version> {
    if controller.git_commit.is_none() || controller.git_dirty != Some(false) {
        return None;
    }
    semver::Version::parse(&controller.version)
        .ok()
        .filter(|version| version.pre.is_empty() && version.build.is_empty())
}

fn configured_remote_binary(runner_id: &str) -> Result<ObservedRemoteBinary, String> {
    let runner = load(runner_id).map_err(|error| error.message)?;
    let homeboy = remote_runner_homeboy_path(&runner, "runner binary convergence")
        .map_err(|error| error.message)?;
    let Some((_, _, client)) = resolve_ssh_runner(&runner).map_err(|error| error.message)? else {
        return Err("binary convergence applies to SSH runners only".to_string());
    };
    let identity = remote_homeboy_identity(&client, homeboy)?;
    Ok(ObservedRemoteBinary {
        version: identity.version,
        build_identity: identity.build_identity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller(version: &str, commit: Option<&str>, dirty: Option<bool>) -> BuildIdentity {
        BuildIdentity {
            version: version.to_string(),
            git_commit: commit.map(str::to_string),
            git_dirty: dirty,
            display: format!("homeboy {version}+{}", commit.unwrap_or("unknown")),
        }
    }

    fn release() -> BuildIdentity {
        controller("0.439.0", Some("abc1234"), Some(false))
    }

    fn remote(version: &str) -> Result<ObservedRemoteBinary, String> {
        Ok(ObservedRemoteBinary {
            version: version.to_string(),
            build_identity: Some(format!("homeboy {version}+def5678")),
        })
    }

    fn never_installs() -> ControllerReleaseInstall {
        panic!("convergence must not install")
    }

    #[test]
    fn converges_when_the_remote_is_older() {
        let report = converge_runner_binary_with(
            &release(),
            || remote("0.438.2"),
            || ControllerReleaseInstall::Installed {
                identity: Some("homeboy 0.439.0+abc1234".to_string()),
                path_binaries: Vec::new(),
                readopted_jobs: 0,
            },
        );
        assert_eq!(report.status, RunnerBinaryConvergenceStatus::Converged);
        assert_eq!(report.from.as_deref(), Some("homeboy 0.438.2+def5678"));
        assert_eq!(report.to.as_deref(), Some("homeboy 0.439.0+abc1234"));
    }

    #[test]
    fn never_installs_over_a_current_or_newer_remote() {
        for (version, expected) in [
            ("0.439.0", RunnerBinaryConvergenceStatus::AlreadyCurrent),
            ("0.440.0", RunnerBinaryConvergenceStatus::SkippedRemoteNewer),
        ] {
            let report =
                converge_runner_binary_with(&release(), || remote(version), never_installs);
            assert_eq!(report.status, expected, "runner {version}");
        }
    }

    #[test]
    fn a_dev_build_controller_keeps_todays_behavior_without_probing() {
        for dev in [
            controller("0.439.0", Some("abc1234"), Some(true)),
            controller("0.439.0", None, None),
            controller("0.440.0-dev", Some("abc1234"), Some(false)),
        ] {
            let report = converge_runner_binary_with(
                &dev,
                || panic!("a dev build must not probe the runner"),
                never_installs,
            );
            assert_eq!(
                report.status,
                RunnerBinaryConvergenceStatus::SkippedDevBuild
            );
            assert_eq!(report.from, None);
        }
    }

    #[test]
    fn an_install_failure_is_reported_not_raised() {
        let report = converge_runner_binary_with(
            &release(),
            || remote("0.438.2"),
            || ControllerReleaseInstall::Failed("checksum mismatch".to_string()),
        );
        assert_eq!(report.status, RunnerBinaryConvergenceStatus::Failed);
        assert_eq!(report.detail.as_deref(), Some("checksum mismatch"));
        assert_eq!(report.from.as_deref(), Some("homeboy 0.438.2+def5678"));
        assert_eq!(report.to.as_deref(), Some("homeboy 0.439.0+abc1234"));
    }

    #[test]
    fn an_unreadable_remote_identity_is_unverifiable() {
        let report = converge_runner_binary_with(
            &release(),
            || Err("ssh exited 255".to_string()),
            never_installs,
        );
        assert_eq!(
            report.status,
            RunnerBinaryConvergenceStatus::SkippedUnverifiable
        );
    }

    #[test]
    fn refresh_reconnect_never_reenters_convergence() {
        let refresh = include_str!("../homeboy_refresh.rs");
        assert!(!refresh.contains("connect_converging_binary"));
        assert!(!refresh.contains("converge_runner_binary"));
    }
}
