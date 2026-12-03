use homeboy_core::build_identity;
use homeboy_core::error::Result;

use super::helpers::{current_version, detect_install_method};
use super::release_catalog::{self, InstallableSelection, ReleaseEntry};
use super::types::{InstallMethod, VersionCheck};

/// Whether this install method resolves a *specific* published release before
/// downloading it. That is the only method for which the check can promise the
/// reported release is the one the upgrade will install.
///
pub(crate) fn selects_an_installable_release(method: InstallMethod) -> bool {
    method == InstallMethod::Binary
}

pub fn check_for_updates() -> Result<VersionCheck> {
    check_for_updates_with_catalog().map(|(check, _)| check)
}

/// The update verdict together with the release catalog it was derived from,
/// so callers that also need release metadata read GitHub once.
pub(crate) fn check_for_updates_with_catalog() -> Result<(VersionCheck, Vec<ReleaseEntry>)> {
    let install_method = detect_install_method();
    let current = current_version();
    let releases = release_catalog::fetch_release_catalog()?;
    let check = if selects_an_installable_release(install_method) {
        installable_check(install_method, current, &releases)
    } else {
        newest_release_check(install_method, current, &releases)?
    };
    Ok((check, releases))
}

/// Verdict for install methods that do not download a release asset: the
/// newest stable release is the answer, with no asset verification.
fn newest_release_check(
    install_method: InstallMethod,
    current: &str,
    releases: &[ReleaseEntry],
) -> Result<VersionCheck> {
    let latest = release_catalog::newest_stable_version(releases)?;
    let update_available = build_identity::is_newer(&latest, current);

    Ok(VersionCheck {
        command: "upgrade.check".to_string(),
        token_source: crate::upgrade::github_api::token_source(),
        current_version: current.to_string(),
        latest_version: Some(latest.clone()),
        update_available,
        install_method,
        target: release_catalog::running_target_triple().map(str::to_string),
        newest_version: Some(latest),
        uninstallable_versions: Vec::new(),
        notice: None,
        runners: Vec::new(),
    })
}

/// `upgrade --check` with runner selection: the controller verdict plus a
/// read-only view of each selected runner's selected binary and runner-service
/// binaries against the version that runner would converge to (#15733).
pub fn check_for_updates_with_runners(
    runner_targets: &[String],
    runner_only: bool,
) -> Result<VersionCheck> {
    let mut check = check_for_updates()?;
    let target = runner_check_target_version(&check, runner_only);
    if runner_targets.is_empty() {
        if !check.update_available {
            let (runners, advisory) = current_controller_runner_skew(&target)?;
            check.runners = runners;
            if let Some(advisory) = advisory {
                let notice = check.notice.get_or_insert_with(String::new);
                if !notice.is_empty() {
                    notice.push_str("; ");
                }
                notice.push_str(&advisory);
            }
        }
    } else {
        check.runners = super::with_runner_upgrade(|provider| {
            provider.check_configured_runners(runner_targets, &target)
        })?;
    }
    Ok(check)
}

/// Runner mutation remains opt-in. Use the existing read-only upgrade checks
/// to report positive evidence of skew, not unknown or newer runner versions.
pub(super) fn current_controller_runner_skew(
    target: &str,
) -> Result<(Vec<super::types::RunnerCheckEntry>, Option<String>)> {
    let checks = super::with_runner_upgrade(|provider| {
        let ids = provider.configured_runner_ids()?;
        provider.check_configured_runners(&ids, target)
    })?;
    let mut behind = Vec::new();
    let mut advisories = Vec::new();
    for check in checks {
        let versions = check.selected_binary_version.iter().chain(
            check
                .service_binaries
                .iter()
                .flat_map(|unit| unit.binary_version.iter().chain(&unit.running_version)),
        );
        let stale: std::collections::BTreeSet<_> = versions
            .filter(|version| build_identity::is_newer(target, version))
            .map(String::as_str)
            .collect();
        if !stale.is_empty() {
            let runner = &check.runner_id;
            let versions = stale.into_iter().collect::<Vec<_>>().join(", ");
            advisories.push(format!(
                "runner {runner} ({versions}) is behind controller {target}; run homeboy upgrade --runner-only --upgrade-runner {}",
                homeboy_core::error::posix_quote_arg(runner),
            ));
            behind.push(check);
        }
    }
    let advisory = (!advisories.is_empty()).then(|| advisories.join("; "));
    Ok((behind, advisory))
}

/// Runners converge to the controller identity. `--runner-only` leaves the
/// controller in place, so its current version is the target; otherwise an
/// installable update is what the controller (and then its runners) becomes.
pub(crate) fn runner_check_target_version(check: &VersionCheck, runner_only: bool) -> String {
    if runner_only || !check.update_available {
        return check.current_version.clone();
    }
    check
        .latest_version
        .clone()
        .unwrap_or_else(|| check.current_version.clone())
}

/// Build a check verdict from the caller's release catalog.
pub(crate) fn installable_check(
    install_method: InstallMethod,
    current: &str,
    releases: &[ReleaseEntry],
) -> VersionCheck {
    let target = release_catalog::running_target_triple();
    let selection = release_catalog::select_installable(releases, target);

    version_check_from_selection(install_method, current, target, &selection)
}

/// Pure projection of a selection into the reported verdict.
///
/// `update_available` is deliberately keyed off the *installable* release. The
/// bug this fixes is `--check` answering a question the operator did not ask:
/// it reported an update was available for a release this platform could not
/// install, and the upgrade then 404'd (#11750).
pub(crate) fn version_check_from_selection(
    install_method: InstallMethod,
    current: &str,
    target: Option<&str>,
    selection: &InstallableSelection,
) -> VersionCheck {
    let installable = selection
        .installable
        .as_ref()
        .map(|entry| entry.version.clone());
    let newest = selection.newest.as_ref().map(|entry| entry.version.clone());

    let update_available = installable
        .as_ref()
        .map(|version| build_identity::is_newer(version, current))
        .unwrap_or(false);

    let notice = match (target, &installable) {
        (Some(target), Some(_)) => selection.check_fallback_notice(target),
        (Some(target), None) => selection.newest.as_ref().map(|newest| {
            format!(
                "No published release ships a {target} asset (newest release: {}). Upgrade with --method source --source-path <PATH>, or wait for a release that publishes this target.",
                newest.tag
            )
        }),
        (None, _) => Some(format!(
            "The running target triple could not be determined ({}), so release asset availability was not verified.",
            release_catalog::running_platform_description()
        )),
    };

    VersionCheck {
        command: "upgrade.check".to_string(),
        token_source: crate::upgrade::github_api::token_source(),
        current_version: current.to_string(),
        latest_version: installable,
        update_available,
        install_method,
        target: target.map(str::to_string),
        newest_version: newest,
        uninstallable_versions: selection.skipped_versions(),
        notice,
        runners: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upgrade::release_catalog::ReleaseRef;

    const LINUX: &str = "x86_64-unknown-linux-gnu";

    fn release_ref(version: &str) -> ReleaseRef {
        ReleaseRef {
            tag: format!("v{version}"),
            version: version.to_string(),
        }
    }

    /// The reported defect: `--check` said an update was available for
    /// `v0.333.0`, and `upgrade` then 404'd because that release has no Linux
    /// asset. The verdict must describe the release that can actually be
    /// installed.
    #[test]
    fn check_reports_the_installable_release_not_the_newest_tag() {
        let selection = InstallableSelection {
            newest: Some(release_ref("0.333.0")),
            installable: Some(release_ref("0.332.0")),
            skipped: vec![release_ref("0.333.0")],
        };

        let check =
            version_check_from_selection(InstallMethod::Binary, "0.327.0", Some(LINUX), &selection);

        assert!(check.update_available);
        assert_eq!(check.latest_version.as_deref(), Some("0.332.0"));
        assert_eq!(check.newest_version.as_deref(), Some("0.333.0"));
        assert_eq!(check.uninstallable_versions, vec!["0.333.0".to_string()]);
        assert_eq!(check.target.as_deref(), Some(LINUX));
        assert!(check
            .notice
            .as_deref()
            .expect("fallback is explained")
            .contains("v0.332.0 is the newest installable release"));
    }

    /// The narrowest statement of the bug: when the *only* newer release is
    /// uninstallable here, `--check` must not report an available update. It
    /// would send the operator straight into the 404.
    #[test]
    fn check_refuses_to_report_an_uninstallable_release_as_available() {
        let selection = InstallableSelection {
            newest: Some(release_ref("0.333.0")),
            installable: Some(release_ref("0.327.0")),
            skipped: vec![release_ref("0.333.0")],
        };

        let check =
            version_check_from_selection(InstallMethod::Binary, "0.327.0", Some(LINUX), &selection);

        assert!(!check.update_available);
        assert_eq!(check.latest_version.as_deref(), Some("0.327.0"));
        assert_eq!(check.newest_version.as_deref(), Some("0.333.0"));
    }

    /// No artifact anywhere is not "you are up to date". It is reported as no
    /// installable release, with the newest tag still visible so the operator
    /// can see what they are missing.
    #[test]
    fn check_reports_no_installable_release_without_claiming_currency() {
        let selection = InstallableSelection {
            newest: Some(release_ref("0.333.0")),
            installable: None,
            skipped: Vec::new(),
        };

        let check =
            version_check_from_selection(InstallMethod::Binary, "0.327.0", Some(LINUX), &selection);

        assert!(!check.update_available);
        assert!(check.latest_version.is_none());
        assert_eq!(check.newest_version.as_deref(), Some("0.333.0"));
        assert!(check
            .notice
            .as_deref()
            .expect("absence is explained")
            .contains("No published release ships a x86_64-unknown-linux-gnu asset"));
    }

    /// An undetermined target must say so instead of guessing a triple and
    /// reporting a verified-looking verdict.
    #[test]
    fn check_says_so_when_the_running_target_is_undetermined() {
        let selection = InstallableSelection {
            newest: Some(release_ref("0.333.0")),
            installable: Some(release_ref("0.333.0")),
            skipped: Vec::new(),
        };

        let check =
            version_check_from_selection(InstallMethod::Binary, "0.327.0", None, &selection);

        assert!(check.target.is_none());
        assert!(check.update_available);
        assert!(check
            .notice
            .as_deref()
            .expect("undetermined target is explained")
            .contains("could not be determined"));
    }

    #[test]
    fn healthy_release_train_reports_no_notice() {
        let selection = InstallableSelection {
            newest: Some(release_ref("0.333.0")),
            installable: Some(release_ref("0.333.0")),
            skipped: Vec::new(),
        };

        let check =
            version_check_from_selection(InstallMethod::Binary, "0.327.0", Some(LINUX), &selection);

        assert!(check.update_available);
        assert!(check.notice.is_none());
        assert!(check.uninstallable_versions.is_empty());
    }

    /// Non-binary installs read the same catalog and report its newest stable
    /// release without verifying any asset.
    #[test]
    fn non_binary_check_reports_the_newest_catalog_release() {
        use crate::upgrade::helpers::TEST_INSTALL_METHOD;
        use crate::upgrade::release_catalog::tests::with_catalog_server;

        let body = serde_json::json!([
            {"tag_name": "v99.1.0", "draft": true},
            {"tag_name": "v99.0.0", "assets": []},
            {"tag_name": "v98.0.0", "assets": []}
        ])
        .to_string();
        TEST_INSTALL_METHOD.set(Some(InstallMethod::Source));
        let count = with_catalog_server("200 OK", &body, |_| {
            let check = check_for_updates();
            TEST_INSTALL_METHOD.set(None);
            let check = check.expect("catalog answers the non-binary check");
            assert_eq!(check.install_method, InstallMethod::Source);
            assert_eq!(check.latest_version.as_deref(), Some("99.0.0"));
            assert_eq!(check.newest_version.as_deref(), Some("99.0.0"));
            assert!(check.update_available);
            assert!(check.notice.is_none());
            assert!(check.uninstallable_versions.is_empty());
        });
        assert_eq!(count, 1);
    }

    fn check(current: &str, latest: Option<&str>, update_available: bool) -> VersionCheck {
        VersionCheck {
            command: "upgrade.check".to_string(),
            token_source: crate::upgrade::github_api::token_source(),
            current_version: current.to_string(),
            latest_version: latest.map(str::to_string),
            update_available,
            install_method: InstallMethod::Binary,
            target: None,
            newest_version: None,
            uninstallable_versions: Vec::new(),
            notice: None,
            runners: Vec::new(),
        }
    }

    /// #15733: `--runner-only --check` converges runners to the controller in
    /// place; a plain check targets the release the controller would install.
    #[test]
    fn runner_check_targets_the_version_runners_converge_to() {
        assert_eq!(
            runner_check_target_version(&check("0.417.15", Some("0.418.0"), true), true),
            "0.417.15"
        );
        assert_eq!(
            runner_check_target_version(&check("0.417.15", Some("0.418.0"), true), false),
            "0.418.0"
        );
        assert_eq!(
            runner_check_target_version(&check("0.417.15", Some("0.417.15"), false), false),
            "0.417.15"
        );
    }
}
