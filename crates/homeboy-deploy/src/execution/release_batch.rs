//! Two-phase apply for consecutive release-layout archive deployments.
use std::collections::HashMap;
use std::fmt::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use homeboy_core::context::RemoteProjectContext;
use homeboy_core::engine::template::render_map;
use homeboy_core::error::posix_quote_arg;
use homeboy_core::project::Project;
use homeboy_core::server::SshClient;
use homeboy_extension_contract::{DeployArchiveInstallPolicy, ExtensionManifest};

use super::strategies::{checked_artifact, finish_artifact_deploy};
use super::PreparedComponentDeploy;
use crate::generated_artifacts::GeneratedBuildArtifactCleanupGuard;
use crate::install_script::{self, Step};
use crate::lifecycle::DeployObservation;
use crate::release_layout;
use crate::safety_and_artifact::{
    artifact_file_name, deploy_artifact, ArtifactInstall, OverrideInstall,
};
use crate::types::{ComponentDeployResult, DeployResult};
use crate::version_overrides::{
    archive_install, deploy_override_template_vars, find_deploy_override, find_deploy_verification,
    RENAMEAT2_EXCHANGE_PY,
};

pub(crate) struct BatchPolicy(DeployArchiveInstallPolicy, ExtensionManifest);

pub(crate) fn batch_policy(prepared: &PreparedComponentDeploy) -> Option<BatchPolicy> {
    if matches!(
        prepared.component.deploy_strategy.as_deref(),
        Some("git" | "file" | "command")
    ) {
        return None;
    }
    let (_, extension, policy) = find_deploy_override(&prepared.install_dir)?;
    let policy = policy?;
    policy.release_layout.as_ref()?;
    Some(BatchPolicy(policy, extension))
}

struct Release {
    state: String,
    activate: String,
    after: String,
    discard: String,
    cleanup_upload: String,
    marker: String,
}

impl Release {
    fn new(policy: &DeployArchiveInstallPolicy, vars: &HashMap<String, String>, id: &str) -> Self {
        let layout = policy.release_layout.as_ref().expect("release layout");
        let target = posix_quote_arg(&vars["targetDir"]);
        let parent = posix_quote_arg(&vars["targetParentDir"]);
        let state = format!(
            "target={target}\nparent={parent}\n{}release_id={id}\nrelease_dir=\"$release_base/$release_id\"\nrelease_link=\"$release_rel_prefix/$release_id/$release_slug\"\nlink_tmp=\"$parent/.homeboy-link.$release_id\"\n",
            release_layout::target_state(layout),
        );
        // A failed exchange may leave a real directory at link_tmp. Never
        // remove it: it could hold the previous live tree.
        let discard = format!(
            "( {state}[ ! -L \"$link_tmp\" ] || rm -f -- \"$link_tmp\"\nif [ \"$(readlink \"$target\" 2>/dev/null)\" != \"$release_link\" ] && [ -f \"$release_dir/.homeboy-pending\" ]; then rm -rf -- \"$release_dir\"; fi\n)\n"
        );
        let activate = release_layout::activate(&posix_quote_arg(RENAMEAT2_EXCHANGE_PY));
        let hook = render_map(policy.after_switch_command.as_deref().unwrap_or(":"), vars);
        let after = format!(
            "( {hook}\n) </dev/null || true\n{}",
            release_layout::garbage_collect(layout)
        );
        let upload = posix_quote_arg(&vars["stagingArtifact"]);
        let staging_dir = posix_quote_arg(&format!(
            "{}/.homeboy-{id}",
            policy.staging_path.trim_end_matches('/')
        ));
        let cleanup_upload =
            format!("rm -f -- {upload}; rmdir -- {staging_dir} 2>/dev/null || true\n");
        let marker = format!("@@homeboy-activated {id}");
        Self {
            state,
            activate,
            after,
            discard,
            cleanup_upload,
            marker,
        }
    }
}

/// One non-replayed remote script: no SSH round trips, permission walks, or
/// runtime hooks between flips. Even on partial failure, run the cache hooks
/// for the prefix that switched. Each marker is emitted only after activation.
fn activation_script(releases: &[Release]) -> String {
    let mut script = String::from("batch_rc=0\n");
    for (i, release) in releases.iter().enumerate() {
        let Release {
            state,
            activate,
            marker,
            ..
        } = release;
        writeln!(script, "switched_{i}=0\nif [ \"$batch_rc\" -eq 0 ]; then\n( {state}{activate}\n)\nbatch_rc=$?\nif [ \"$batch_rc\" -eq 0 ]; then switched_{i}=1; printf '\\n%s\\n' '{marker}'; fi\nfi").unwrap();
    }
    for (
        i,
        Release {
            state,
            after,
            discard,
            cleanup_upload,
            ..
        },
    ) in releases.iter().enumerate()
    {
        writeln!(
            script,
            "if [ \"$switched_{i}\" -eq 1 ]; then\n( {state}{after}\n)\nelse\n{discard}fi\n{cleanup_upload}"
        )
        .unwrap();
    }
    script.push_str("exit \"$batch_rc\"\n");
    script
}

fn run_script(client: &SshClient, script: &str) -> homeboy_core::server::CommandOutput {
    // Stream the script: many components' PHP hooks may exceed argv limits.
    client.execute_with_input_and_timeout("sh -s", script.as_bytes(), Duration::from_secs(1800))
}

pub(crate) fn apply_release_batch(
    batch: &[(&PreparedComponentDeploy, BatchPolicy)],
    ctx: &RemoteProjectContext,
    base_path: &str,
    project: &Project,
    mut observation: Option<&mut DeployObservation>,
) -> Vec<ComponentDeployResult> {
    let _cleanup: Vec<_> = batch
        .iter()
        .map(|(p, _)| {
            GeneratedBuildArtifactCleanupGuard::new(
                Path::new(&p.component.local_path),
                p.cleanup_local_artifact,
            )
        })
        .collect();
    let mut releases = Vec::new();
    let mut staged = Vec::new();
    let mut failure = None;
    for (prepared, BatchPolicy(policy, extension)) in batch {
        let inputs = match checked_artifact(prepared, base_path) {
            Ok(inputs) => inputs,
            Err(row) => {
                failure = Some(row);
                break;
            }
        };
        let id = format!("batch-{}", uuid::Uuid::new_v4().simple());
        let layout = policy.release_layout.as_ref().expect("release layout");
        if let Err(error) = layout.validate() {
            failure = Some(ComponentDeployResult::failed(
                &prepared.component,
                base_path,
                prepared.local_version.clone(),
                prepared.remote_version.clone(),
                error,
            ));
            break;
        }
        let slug = Path::new(&prepared.install_dir)
            .file_name()
            .expect("target basename")
            .to_string_lossy();
        let parent = Path::new(prepared.install_dir.trim_end_matches('/'))
            .parent()
            .expect("target parent");
        let tree = parent
            .join(&layout.release_root_dir)
            .join(slug.as_ref())
            .join(&id)
            .join(slug.as_ref());
        let mut steps = Vec::new();
        if !policy.skip_permissions_fix {
            steps.extend(crate::permissions::fix_deployed_permissions_at(
                &tree.to_string_lossy(),
                parent.to_str().unwrap_or_default(),
                prepared.component.remote_owner.as_deref(),
            ));
        }
        let verification = find_deploy_verification(&prepared.install_dir);
        if let Some(command) = verification
            .as_ref()
            .and_then(|v| v.verify_command.as_deref())
        {
            // Only targetDir changes: the verification still reads the exact
            // uploaded artifact and the other original context variables.
            let command = command.replace("{{targetDir}}", &tree.to_string_lossy());
            steps.push(Step::requiring_output(&command, |_| unreachable!()));
        }
        let script = format!("{}:\n", install_script::render_nested_steps(&steps));
        let mut config = archive_install(policy, Some((&id, &script)));
        config.skip_permissions_fix = true;
        config.cleanup_command = None;
        // Separate staging paths, even when two artifacts have the same name.
        config.staging_path = format!(
            "{}/.homeboy-{id}",
            config.staging_path.trim_end_matches('/')
        );
        let install = ArtifactInstall::Override(OverrideInstall {
            config: &config,
            extension,
            site_root: Some(base_path),
            domain: project.domain.as_deref(),
            cli_path: prepared.component.cli_path.as_deref(),
        });
        let artifact_path = prepared.artifact_path.as_ref().expect("checked artifact");
        let filename = artifact_file_name(artifact_path).unwrap_or_default();
        let vars = deploy_override_template_vars(
            filename,
            &format!("{}/{filename}", config.staging_path),
            &prepared.install_dir,
            Some(base_path),
            prepared
                .component
                .cli_path
                .as_deref()
                .or_else(|| extension.cli.as_ref()?.default_cli_path.as_deref())
                .unwrap_or("wp"),
            project.domain.as_deref(),
        );
        let release = Release::new(policy, &vars, &id);
        let result = deploy_artifact(
            &ctx.client,
            artifact_path,
            &prepared.install_dir,
            &install,
            None,
            None,
            observation.as_deref_mut(),
        );
        releases.push(release);
        match result {
            Ok(mut result) if result.success => {
                if let Some(effect) = result.effect.as_mut() {
                    effect.verified = verification
                        .as_ref()
                        .is_some_and(|v| v.verify_command.is_some());
                }
                staged.push((inputs, result));
            }
            other => {
                failure = Some(finish_artifact_deploy(
                    prepared, ctx, base_path, project, inputs, other,
                ));
                break;
            }
        }
    }
    if let Some(failure) = failure {
        let failed_index = staged.len();
        let cleanup = releases
            .iter()
            .flat_map(|release| [release.discard.as_str(), release.cleanup_upload.as_str()])
            .collect::<String>();
        if !cleanup.is_empty() {
            run_script(&ctx.client, &cleanup);
        }
        let reason = format!(
            "Release batch did not switch: staging {} failed",
            failure.id
        );
        let mut failure = Some(failure);
        return batch
            .iter()
            .enumerate()
            .map(|(i, (p, _))| {
                if i == failed_index {
                    failure.take().expect("stage failure")
                } else {
                    ComponentDeployResult::failed(
                        &p.component,
                        base_path,
                        p.local_version.clone(),
                        p.remote_version.clone(),
                        reason.clone(),
                    )
                }
            })
            .collect();
    }

    let started = Instant::now();
    let output = run_script(&ctx.client, &activation_script(&releases));
    let finished = Instant::now();
    let mut warnings = Vec::new();
    install_script::collect_warnings(&output.stdout, &mut warnings);
    batch
        .iter()
        .zip(releases)
        .zip(staged)
        .map(|(((p, _), release), (inputs, mut result))| {
            result
                .phase_timings
                .record_ok("install.switch_batch", finished.duration_since(started));
            result.warnings.extend(warnings.iter().cloned());
            if !output.stdout.lines().any(|line| line == release.marker) {
                result = DeployResult::failure(
                    output.exit_code,
                    format!(
                        "Release batch did not confirm activation of {} (exit {}): {} {}",
                        p.component.id, output.exit_code, output.stdout, output.stderr,
                    ),
                )
                .with_warnings(result.warnings)
                .with_phase_timings(result.phase_timings);
            }
            finish_artifact_deploy(p, ctx, base_path, project, inputs, Ok(result))
        })
        .collect()
}
