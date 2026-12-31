use super::*;
use crate as runner;
use crate::execution::{RunnerExtensionRevisionOutcome, RunnerExtensionRevisionTarget};
use crate::extension_materialization::runner_extension_git_install_command;
use crate::Runner;
use crate::RunnerExecOptions;
use homeboy_core::Result;
use homeboy_engine_primitives::text::short_sha;
use homeboy_upgrade::upgrade::ExtensionUpgradeEntry;
use homeboy_upgrade::upgrade::RunnerExtensionSyncEntry;

/// Build the desired extension set from the upgrade entries, hand it to the
/// extension-parity owner, and map its outcomes onto upgrade reporting.
pub fn sync_runner_extensions(
    runner: &Runner,
    homeboy_path: &str,
    extension_updates: &[ExtensionUpgradeEntry],
    exec: &mut impl FnMut(&str, RunnerExecOptions) -> Result<(runner::RunnerExecOutput, i32)>,
) -> (
    Vec<RunnerExtensionSyncEntry>,
    Vec<RunnerExtensionSyncEntry>,
    Vec<RunnerExtensionSyncEntry>,
) {
    let mut synced = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    // Extension sync finishes converging the runner the upgrade just
    // refreshed, so it is admitted as convergence like that refresh. As bulk
    // workload it queued behind the saturated Lab's gates for minutes per
    // job while the upgrade reported only that it was refreshing runners.
    let exec = &mut |runner_id: &str, options: RunnerExecOptions| {
        progress::begin_item(sync_progress_item(&options.command));
        exec(runner_id, convergence_admission(options))
    };

    // Unsupported and unrefreshable extensions never reach the parity owner.
    let mut desired: Vec<(&ExtensionUpgradeEntry, RunnerExtensionRevisionTarget<'_>)> = Vec::new();
    for extension in extension_updates {
        let (Some(source_url), Some(source_revision)) = (
            extension.source_url.as_deref(),
            extension.source_revision.as_deref(),
        ) else {
            skipped.push(RunnerExtensionSyncEntry {
                extension_id: extension.extension_id.clone(),
                source_revision: extension.source_revision.clone().unwrap_or_default(),
                synced: false,
                detail: Some(extension.source_update.update_note.clone().unwrap_or_else(|| {
                    "unrefreshable: installed extension lacks reproducible source URL or revision"
                        .to_string()
                })),
                recovery_commands: Vec::new(),
            });
            continue;
        };
        if !runner_supports_extension_sync(runner, &extension.extension_id) {
            skipped.push(RunnerExtensionSyncEntry {
                extension_id: extension.extension_id.clone(),
                source_revision: source_revision.to_string(),
                synced: false,
                detail: Some("skipped by runner supported_extensions policy".to_string()),
                recovery_commands: Vec::new(),
            });
            continue;
        }
        desired.push((
            extension,
            RunnerExtensionRevisionTarget {
                id: &extension.extension_id,
                source_url,
                source_revision,
            },
        ));
    }

    let targets: Vec<_> = desired.iter().map(|(_, target)| *target).collect();
    let outcomes =
        crate::execution::ensure_runner_extension_revisions(runner, homeboy_path, &targets, exec);
    for ((extension, target), outcome) in desired.into_iter().zip(outcomes) {
        match outcome {
            RunnerExtensionRevisionOutcome::AlreadyCurrent => synced.push(synced_entry(
                runner,
                extension,
                target.source_revision,
                true,
            )),
            RunnerExtensionRevisionOutcome::Installed => synced.push(synced_entry(
                runner,
                extension,
                target.source_revision,
                false,
            )),
            RunnerExtensionRevisionOutcome::Failed { detail } => {
                failed.push(failed_entry(runner, homeboy_path, &target, &detail))
            }
        }
    }

    (synced, skipped, failed)
}

/// Let the runner converge its own product installs and honor its own pins.
pub(super) fn refresh_runner_release_extensions(
    runner: &Runner,
    homeboy_path: &str,
    exec: &mut impl FnMut(&str, RunnerExecOptions) -> Result<(runner::RunnerExecOutput, i32)>,
) -> (
    Vec<RunnerExtensionSyncEntry>,
    Vec<RunnerExtensionSyncEntry>,
    Vec<RunnerExtensionSyncEntry>,
) {
    use homeboy_extension_contract::update_output::{UpdateEntry, UpdateSkippedEntry};

    progress::begin_item("installed release extensions".to_string());
    let options = RunnerExecOptions::raw_command(
        [
            homeboy_path,
            "extension",
            "update",
            "--all",
            "--placement",
            "local",
            "--for-release",
            "--product-only",
        ]
        .map(str::to_owned)
        .to_vec(),
    )
    .for_setup_step("extension-materialization");
    let mut synced = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    let result = exec(&runner.id, convergence_admission(options)).and_then(|(output, code)| {
        if code != 0 {
            return Err(homeboy_core::Error::invalid_argument(
                "extension",
                output.stderr,
            ));
        }
        #[derive(serde::Deserialize)]
        struct Response {
            data: ExtensionPhase,
        }
        #[derive(serde::Deserialize)]
        struct ExtensionPhase {
            updated: Vec<UpdateEntry>,
            skipped_details: Vec<UpdateSkippedEntry>,
        }
        serde_json::from_str::<Response>(&output.stdout)
            .map(|response| response.data)
            .map_err(|error| homeboy_core::Error::internal_json(error.to_string(), None))
    });
    match result {
        Ok(result) => {
            synced.extend(
                result
                    .updated
                    .into_iter()
                    .map(|entry| RunnerExtensionSyncEntry {
                        extension_id: entry.extension_id,
                        source_revision: entry
                            .source_update
                            .new_source_revision
                            .unwrap_or_default(),
                        synced: true,
                        detail: entry.source_update.update_note,
                        recovery_commands: Vec::new(),
                    }),
            );
            for entry in result.skipped_details {
                let destination = if entry
                    .reason
                    .starts_with(homeboy_core::extension::lifecycle::OPERATOR_PIN_PREFIX)
                {
                    &mut skipped
                } else {
                    &mut failed
                };
                destination.push(RunnerExtensionSyncEntry {
                    extension_id: entry.extension_id,
                    source_revision: String::new(),
                    synced: false,
                    detail: Some(entry.reason),
                    recovery_commands: Vec::new(),
                });
            }
        }
        Err(error) => failed.push(RunnerExtensionSyncEntry {
            extension_id: "release extensions".to_string(),
            source_revision: String::new(),
            synced: false,
            detail: Some(error.attributed_message()),
            recovery_commands: Vec::new(),
        }),
    }
    (synced, skipped, failed)
}

/// Name the runner job extension sync is waiting on: the inventory probe or
/// the extensions one install job replaces.
fn sync_progress_item(command: &[String]) -> String {
    if command.get(2).map(String::as_str) != Some("install") {
        return "inventory".to_string();
    }
    let ids: Vec<&str> = command
        .windows(2)
        .filter(|pair| pair[0] == "--id")
        .map(|pair| pair[1].as_str())
        .collect();
    format!("install {}", ids.join(", "))
}

/// How long one `homeboy upgrade` may spend syncing extensions onto its
/// runners. Binary and daemon convergence finish first; extension setup can
/// download hundreds of megabytes on a slow link, so without a phase bound an
/// operator's upgrade blocks for as long as the slowest setup (#20126).
pub(crate) const RUNNER_EXTENSION_SYNC_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);

/// Bound every runner job `exec` issues by one shared `deadline`: each job's
/// timeout is capped at the time left, and once it is spent no further job
/// starts. The extension sync owner then reports every unsynced extension as
/// failed with its recovery command, so the upgrade returns partial promptly.
pub(crate) fn within_deadline<'a>(
    deadline: std::time::Instant,
    exec: &'a mut impl FnMut(&str, RunnerExecOptions) -> Result<(runner::RunnerExecOutput, i32)>,
) -> impl FnMut(&str, RunnerExecOptions) -> Result<(runner::RunnerExecOutput, i32)> + 'a {
    move |runner_id, mut options| {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(homeboy_core::Error::validation_invalid_argument(
                "runner_upgrade",
                format!(
                    "not attempted: the upgrade's {}-minute runner extension sync budget is spent",
                    RUNNER_EXTENSION_SYNC_BUDGET.as_secs() / 60
                ),
                Some(runner_id.to_string()),
                None,
            ));
        }
        let timeout = options
            .diagnostic_ssh_timeout
            .unwrap_or(crate::homeboy_refresh::SSH_REFRESH_TIMEOUT);
        options.diagnostic_ssh_timeout = Some(timeout.min(remaining));
        exec(runner_id, options)
    }
}

/// Admit a runner job outside bulk pressure admission, as the daemon does for
/// a Homeboy refresh (#18376). Process capacity is still reserved.
pub(crate) fn convergence_admission(mut options: RunnerExecOptions) -> RunnerExecOptions {
    options.env.insert(
        homeboy_core::runner_pressure::ADMISSION_CLASS_ENV.to_string(),
        homeboy_core::runner_pressure::CONVERGENCE_ADMISSION_CLASS.to_string(),
    );
    options
}

pub(crate) fn runner_supports_extension_sync(runner: &Runner, extension_id: &str) -> bool {
    runner.policy.supported_extensions.is_empty()
        || runner
            .policy
            .supported_extensions
            .iter()
            .any(|supported| supported == extension_id)
}

fn synced_entry(
    runner: &Runner,
    extension: &ExtensionUpgradeEntry,
    source_revision: &str,
    already_current: bool,
) -> RunnerExtensionSyncEntry {
    homeboy_core::log_status!(
        "upgrade",
        "  {} extension {} {} at {}",
        runner.id,
        extension.extension_id,
        if already_current {
            "unchanged"
        } else {
            "synced"
        },
        short_sha(&source_revision)
    );
    RunnerExtensionSyncEntry {
        extension_id: extension.extension_id.clone(),
        source_revision: source_revision.to_string(),
        synced: true,
        detail: already_current.then(|| "already at revision".to_string()),
        recovery_commands: Vec::new(),
    }
}

fn failed_entry(
    runner: &Runner,
    homeboy_path: &str,
    target: &RunnerExtensionRevisionTarget<'_>,
    err: &str,
) -> RunnerExtensionSyncEntry {
    RunnerExtensionSyncEntry {
        extension_id: target.id.to_string(),
        source_revision: target.source_revision.to_string(),
        synced: false,
        detail: Some(format!("sync failed: {err}")),
        recovery_commands: runner_exec_recovery_commands(
            runner,
            &runner_extension_git_install_command(
                homeboy_path,
                target.source_url,
                &[target.id],
                target.source_revision,
            ),
        ),
    }
}
