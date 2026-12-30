use std::collections::HashMap;

use serde_json::Value;

use homeboy::core::redaction::RedactionPolicy;
use homeboy::core::server::{RunnerPolicy, RunnerSettings};
use homeboy::core::MergeOutput;
use homeboy::runner::runners::{self as runner, Runner};
use homeboy_engine_primitives::shell::shell_arg;
use homeboy_runner_contract::{
    RunnerApiListRequest, RunnerApiListResponse, RunnerKind, RUNNER_API_LIST_REQUEST_SCHEMA,
    RUNNER_API_V1,
};

use super::super::output_runtime::{CommandPresentation, CommandRun};
use super::super::{CmdResult, DynamicSetArgs};
use super::cli::RunnerKindArg;
use super::types::{
    RunnerConnectionOutput, RunnerDisconnectStatus, RunnerExtra, RunnerInventoryConcurrency,
    RunnerInventoryEvidence, RunnerInventorySummary, RunnerListOutput, RunnerListRows,
    RunnerListTruncation, RunnerOutput, RunnerShowEntity, RunnerShowOutput, REDACTED_ENV_VALUE,
};

pub(super) struct RunnerAddInput {
    pub(super) json: Option<String>,
    pub(super) skip_existing: bool,
    pub(super) id: Option<String>,
    pub(super) kind: Option<RunnerKindArg>,
    pub(super) server: Option<String>,
    pub(super) workspace_root: Option<String>,
    pub(super) settings: RunnerSettings,
}

pub(super) fn add(input: RunnerAddInput) -> CmdResult<RunnerOutput> {
    let json_spec = if let Some(spec) = input.json {
        spec
    } else {
        let id = input.id.ok_or_else(|| {
            homeboy::core::Error::validation_invalid_argument(
                "id",
                "Missing required argument: id",
                None,
                None,
            )
        })?;
        let kind = input.kind.map(RunnerKind::from).unwrap_or_else(|| {
            if input.server.is_some() {
                RunnerKind::Ssh
            } else {
                RunnerKind::Local
            }
        });
        let new_runner = Runner {
            id,
            kind,
            server_id: input.server,
            workspace_root: input.workspace_root,
            settings: input.settings,
            env: HashMap::new(),
            secret_env: HashMap::new(),
            resources: HashMap::<String, Value>::new(),
            policy: RunnerPolicy::default(),
        };

        homeboy::core::config::to_json_string(&new_runner)?
    };

    match runner::create(&json_spec, input.skip_existing)? {
        homeboy::core::CreateOutput::Single(result) => Ok((
            RunnerOutput {
                command: "runner.add".to_string(),
                id: Some(result.id),
                entity: Some(result.entity),
                updated_fields: vec!["created".to_string()],
                ..Default::default()
            },
            0,
        )),
        homeboy::core::CreateOutput::Bulk(summary) => {
            let exit_code = summary.exit_code();
            Ok((
                RunnerOutput {
                    command: "runner.add".to_string(),
                    import: Some(summary),
                    ..Default::default()
                },
                exit_code,
            ))
        }
    }
}

const RUNNER_LIST_LIMIT: usize = 10;
const RUNNER_LIST_TEXT_LIMIT: usize = 256;
/// Wire budget for the default runner-list envelope.
const RUNNER_LIST_PROJECTION_BYTES: usize = 12 * 1024;

pub(super) fn list(full: bool) -> CmdResult<RunnerListOutput> {
    let sessions = runner::statuses()?;

    if full {
        return Ok((full_list_output(runner::list()?, sessions), 0));
    }

    let descriptors = descriptors_from_list_response(runner::RunnerDiscoveryService::list_api(
        &RunnerApiListRequest {
            schema: RUNNER_API_LIST_REQUEST_SCHEMA.to_string(),
            api_version: RUNNER_API_V1,
        },
    )?)?;
    Ok((
        bounded_list_output(compact_list_output(&descriptors, &sessions)),
        0,
    ))
}

fn descriptors_from_list_response(
    response: RunnerApiListResponse,
) -> homeboy::core::Result<Vec<runner::RunnerDescriptor>> {
    if let Some(failure) = response.failure {
        let failure_code = serde_json::to_value(failure.code)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string));
        return Err(homeboy::core::Error::validation_invalid_argument(
            "runner_api.list",
            failure.message,
            failure_code,
            None,
        ));
    }

    Ok(response.descriptors)
}

fn full_list_output(
    mut entities: Vec<Runner>,
    sessions: Vec<runner::RunnerStatusReport>,
) -> RunnerListOutput {
    for runner in &mut entities {
        redact_runner_env(runner);
    }
    RunnerListOutput {
        command: "runner.list",
        variant: "list",
        rows: RunnerListRows::full(entities),
        sessions,
        truncation: None,
    }
}

fn compact_list_output(
    descriptors: &[runner::RunnerDescriptor],
    sessions: &[runner::RunnerStatusReport],
) -> RunnerListOutput {
    compact_list_output_with_skew(
        descriptors,
        sessions,
        runner::RunnerStatusReport::version_skew,
    )
}

fn compact_list_output_with_skew(
    descriptors: &[runner::RunnerDescriptor],
    sessions: &[runner::RunnerStatusReport],
    version_skew: impl Fn(&runner::RunnerStatusReport) -> Option<runner::RunnerVersionSkew>,
) -> RunnerListOutput {
    let runner_summaries = descriptors
        .iter()
        .take(RUNNER_LIST_LIMIT)
        .map(|descriptor| {
            let status = sessions
                .iter()
                .find(|status| status.runner_id == descriptor.runner_id);
            runner_inventory_summary(descriptor, status, status.and_then(&version_skew))
        })
        .collect::<Vec<_>>();
    RunnerListOutput {
        command: "runner.list",
        variant: "list",
        truncation: Some(RunnerListTruncation {
            shown: runner_summaries.len(),
            omitted: descriptors.len().saturating_sub(runner_summaries.len()),
            evidence_ref: "runner:configured-inventory",
            full_command: "homeboy runner list --full",
        }),
        rows: RunnerListRows::summaries(runner_summaries),
        sessions: Vec::new(),
    }
}

fn runner_inventory_summary(
    configured: &runner::RunnerDescriptor,
    status: Option<&runner::RunnerStatusReport>,
    skew: Option<runner::RunnerVersionSkew>,
) -> RunnerInventorySummary {
    let identity = bounded_list_text(&configured.runner_id);
    let is_local = configured.kind == RunnerKind::Local
        && !runner::is_host_daemon_runner(&configured.runner_id);
    let (skew, next_action) = match status {
        Some(status) => {
            let operator = super::status::operator_summary_with_skew(status, None, skew);
            (operator.skew, operator.next_action)
        }
        None if is_local => (
            None,
            format!("homeboy runner show {}", shell_arg(&configured.runner_id)),
        ),
        None => (None, "homeboy runner status --full".to_string()),
    };
    let admission = status.map(|status| {
        homeboy::runner::runners::runner_admission_snapshot_for_status(
            status.clone(),
            homeboy::runner::runners::RunnerAdmissionReadiness::Configured,
        )
    });
    RunnerInventorySummary {
        environment: runner::RunnerDiscoveryService::environment(&configured.runner_id).ok(),
        pressure: admission
            .as_ref()
            .and_then(|snapshot| snapshot.summary.pressure.clone()),
        identity: identity.clone(),
        kind: format!("{:?}", configured.kind).to_ascii_lowercase(),
        connection_state: if is_local {
            "not_applicable".to_string()
        } else {
            status
                .map(|status| format!("{:?}", status.state).to_ascii_lowercase())
                .unwrap_or_else(|| "disconnected".to_string())
        },
        admission_state: if is_local {
            "local".to_string()
        } else {
            admission
                .as_ref()
                .map(homeboy::runner::RunnerAdmissionSnapshot::admission_label)
                .unwrap_or_else(|| "blocked".to_string())
        },
        concurrency: RunnerInventoryConcurrency {
            active: status.and_then(|status| {
                (status.active_job_state == runner::RunnerActiveJobState::Available)
                    .then_some(status.active_job_count)
            }),
            limit: configured.concurrency_limit,
        },
        drift: if is_local {
            "not_applicable"
        } else {
            match status {
                Some(status) => match status.stale_daemon.as_ref() {
                    Some(warning) if warning.is_unverified() => "unverified",
                    Some(_) => "detected",
                    None if status
                        .daemon_freshness
                        .as_ref()
                        .is_some_and(|report| report.fresh) =>
                    {
                        "none"
                    }
                    None => "unverified",
                },
                None => "unverified",
            }
        }
        .to_string(),
        skew,
        next_action,
        evidence: RunnerInventoryEvidence {
            environment_ref: format!("runner:{}:environment", configured.runner_id),
            environment_command: format!("homeboy runner env {}", shell_arg(&configured.runner_id)),
            full_ref: format!("runner:{}:configuration", configured.runner_id),
            full_command: "homeboy runner list --full",
        },
    }
}

fn bounded_list_output(output: RunnerListOutput) -> RunnerListOutput {
    if list_envelope_bytes(&output).is_ok_and(|bytes| bytes <= RUNNER_LIST_PROJECTION_BYTES) {
        return output;
    }
    let omitted = output
        .truncation
        .as_ref()
        .map_or(0, |truncation| truncation.shown + truncation.omitted);
    RunnerListOutput {
        command: "runner.list",
        variant: "list",
        rows: RunnerListRows::summaries(Vec::new()),
        sessions: Vec::new(),
        truncation: Some(RunnerListTruncation {
            shown: 0,
            omitted,
            evidence_ref: "runner:configured-inventory",
            full_command: "homeboy runner list --full",
        }),
    }
}

fn bounded_list_text(value: &str) -> String {
    homeboy_engine_primitives::text::truncate_chars(value, RUNNER_LIST_TEXT_LIMIT, "...")
}

pub(crate) fn compact_list_command_run(
    stdout_result: homeboy::core::Result<Value>,
    exit_code: i32,
) -> CommandRun {
    let summary = stdout_result.as_ref().ok().and_then(render_list_summary);
    CommandRun::from_stdout_result(stdout_result, exit_code).with_presentation(
        CommandPresentation {
            stdout: summary,
            stderr: None,
        },
    )
}

fn list_envelope_bytes(output: &RunnerListOutput) -> homeboy::core::Result<usize> {
    let data = serde_json::to_value(output)?;
    let run = compact_list_command_run(Ok(data), 0).with_identity(
        &crate::commands::utils::response::CommandIdentity::with_operation("runner", "list"),
    );
    run.stdout_bytes()
}

pub(crate) fn render_list_summary(payload: &Value) -> Option<String> {
    let summaries = payload.get("entities").and_then(Value::as_array);
    let mut rendered = format!(
        "Runner summaries\nRunners shown: {}",
        summaries.map_or(0, Vec::len)
    );
    for summary in summaries.into_iter().flatten() {
        let skew: Option<runner::RunnerVersionSkew> =
            serde_json::from_value(summary.get("skew")?.clone()).ok()?;
        let skew = super::status::skew_label(skew.as_ref());
        rendered.push_str(&format!(
            "\n{} | {} | connection={} | admission={} | concurrency={}/{} | drift={} | skew={skew}\nNext: {}",
            summary.get("identity")?.as_str()?,
            summary.get("kind")?.as_str()?,
            summary.get("connection_state")?.as_str()?,
            summary.get("admission_state")?.as_str()?,
            summary
                .get("concurrency")?
                .get("active")
                .and_then(Value::as_u64)
                .map_or_else(|| "unknown".to_string(), |active| active.to_string()),
            summary
                .get("concurrency")?
                .get("limit")
                .and_then(Value::as_u64)
                .map_or_else(|| "default".to_string(), |limit| limit.to_string()),
            summary.get("drift")?.as_str()?,
            summary.get("next_action")?.as_str()?,
        ));
        if summary["admission_state"] == "pressure" {
            let pressure: Option<homeboy::core::runner_pressure::RunnerPressure> =
                serde_json::from_value(summary["pressure"].clone()).ok();
            if let Some(description) = pressure.as_ref().and_then(|pressure| {
                pressure.refusal_summary(pressure.pressure_thresholds.as_ref()?)
            }) {
                rendered.push_str(&format!("\nPressure over limit: {description}"));
            }
        }
        if let Some(environment) = summary.get("environment").cloned().and_then(|value| {
            serde_json::from_value::<homeboy_runner_contract::RunnerEnvironment>(value).ok()
        }) {
            rendered.push_str(&format!("\nEnvironment: {environment}"));
        }
    }
    Some(rendered)
}

pub(super) fn enable(
    server_id: &str,
    workspace_root: Option<String>,
    settings: RunnerSettings,
) -> CmdResult<RunnerOutput> {
    let mut spec = serde_json::Map::new();
    if let Some(workspace_root) = workspace_root {
        spec.insert("workspace_root".to_string(), workspace_root.into());
    }
    if let Some(homeboy_path) = settings.homeboy_path {
        spec.insert("homeboy_path".to_string(), homeboy_path.into());
    }
    if settings.daemon {
        spec.insert("daemon".to_string(), true.into());
    }
    if let Some(concurrency_limit) = settings.concurrency_limit {
        spec.insert("concurrency_limit".to_string(), concurrency_limit.into());
    }
    if let Some(timeout) = settings.runner_exec_wait_timeout_secs {
        spec.insert("runner_exec_wait_timeout_secs".to_string(), timeout.into());
    }
    if let Some(cancel) = settings.cancel_on_wait_timeout {
        spec.insert("cancel_on_wait_timeout".to_string(), cancel.into());
    }
    if let Some(artifact_policy) = settings.artifact_policy {
        spec.insert("artifact_policy".to_string(), artifact_policy.into());
    }
    let runner = runner::enable_server_runner(server_id, Value::Object(spec))?;
    Ok((
        RunnerOutput {
            command: "runner.enable".to_string(),
            id: Some(runner.id.clone()),
            entity: Some(runner),
            updated_fields: vec!["runner".to_string()],
            ..Default::default()
        },
        0,
    ))
}

pub(super) fn show(id: &str) -> CmdResult<RunnerShowOutput> {
    let runner = runner::load(id)?;
    Ok((
        RunnerShowOutput {
            variant: "show",
            command: "runner.show",
            id: runner.id.clone(),
            environment_command: format!("homeboy runner env {}", shell_arg(&runner.id)),
            entity: RunnerShowEntity {
                id: runner.id,
                kind: runner.kind,
                server_id: runner.server_id,
                workspace_root: runner.workspace_root,
                settings: runner.settings,
                resources: runner.resources,
                policy: runner.policy,
            },
        },
        0,
    ))
}

pub(super) fn set(args: DynamicSetArgs) -> CmdResult<RunnerOutput> {
    let merged = super::super::merge_dynamic_args(&args)?.ok_or_else(|| {
        homeboy::core::Error::validation_invalid_argument(
            "spec",
            "Provide --json '<object>' or --base64 <encoded-json>",
            None,
            Some(vec![
                "Arbitrary runner updates must use explicit JSON input.".to_string(),
                "Example: homeboy runner set <id> --json '{\"workspace_root\":\"/srv/homeboy\"}'"
                    .to_string(),
            ]),
        )
    })?;
    let (json_string, replace_fields) = super::super::finalize_set_spec(&merged, &args.replace)?;

    match runner::merge(args.id.as_deref(), &json_string, &replace_fields)? {
        MergeOutput::Single(result) => {
            let entity = runner::load(&result.id)?;
            Ok((
                RunnerOutput {
                    command: "runner.set".to_string(),
                    id: Some(result.id),
                    entity: Some(entity),
                    updated_fields: result.updated_fields,
                    ..Default::default()
                },
                0,
            ))
        }
        MergeOutput::Bulk(summary) => {
            let exit_code = summary.exit_code();
            Ok((
                RunnerOutput {
                    command: "runner.set".to_string(),
                    batch: Some(summary),
                    ..Default::default()
                },
                exit_code,
            ))
        }
    }
}

pub(super) fn remove(id: &str) -> CmdResult<RunnerOutput> {
    runner::delete_safe(id)?;
    Ok((
        RunnerOutput {
            command: "runner.remove".to_string(),
            id: Some(id.to_string()),
            deleted: vec![id.to_string()],
            ..Default::default()
        },
        0,
    ))
}

pub(super) fn connect(id: &str) -> CmdResult<RunnerOutput> {
    // Bring the runner binary to the controller's release first. A dead daemon
    // generation needs no recovery mode: the daemon this starts recovers its
    // predecessor's jobs (#17429).
    let (report, exit_code) = runner::connect_converging_binary(id)?;
    Ok((
        RunnerOutput {
            command: "runner.connect".to_string(),
            id: Some(report.runner_id.clone()),
            extra: RunnerExtra {
                connection: Some(RunnerConnectionOutput::Connect(Box::new(report))),
                ..Default::default()
            },
            ..Default::default()
        },
        exit_code,
    ))
}

pub(super) fn disconnect(id: &str) -> CmdResult<RunnerOutput> {
    Ok((disconnect_output(id, runner::disconnect(id)?), 0))
}

fn disconnect_output(
    id: &str,
    report: homeboy::runner::runners::RunnerDisconnectReport,
) -> RunnerOutput {
    let status = if report.disconnected {
        RunnerDisconnectStatus::Disconnected
    } else {
        RunnerDisconnectStatus::AlreadyDisconnected
    };
    RunnerOutput {
        command: "runner.disconnect".to_string(),
        id: Some(id.to_string()),
        extra: RunnerExtra {
            connection: Some(RunnerConnectionOutput::Disconnect(Box::new(report))),
            disconnect_status: Some(status),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub(super) fn redact_runner_output_env(output: &mut RunnerOutput) {
    if let Some(runner) = output.entity.as_mut() {
        redact_runner_env(runner);
    }

    for runner in output.entities.iter_mut().flatten() {
        redact_runner_env(runner);
    }
}

fn redact_runner_env(runner: &mut Runner) {
    let policy = RedactionPolicy::default();
    for (key, value) in runner.env.iter_mut() {
        if policy.is_sensitive_key(key) {
            *value = REDACTED_ENV_VALUE.to_string();
        } else {
            *value = policy.redact_string(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy::runner::runners::RunnerDisconnectReport;

    #[test]
    fn disconnect_reports_whether_a_session_was_closed() {
        for (disconnected, expected) in [(true, "disconnected"), (false, "already_disconnected")] {
            let output = disconnect_output(
                "homeboy-lab",
                RunnerDisconnectReport {
                    runner_id: "homeboy-lab".to_string(),
                    disconnected,
                    session: None,
                    session_path: "/tmp/homeboy-lab.json".to_string(),
                },
            );
            let value = serde_json::to_value(output).expect("serialize disconnect output");
            assert_eq!(value["status"], expected);
            assert_eq!(value["connection"]["action"], "disconnect");
        }
    }

    /// `runner list` must default to the compact view and keep the diagnostic
    /// mass behind `--full` (#9487).
    mod list_output_shape {
        use std::collections::HashMap;

        use super::super::*;

        fn configured_runner(id: &str) -> Runner {
            Runner {
                id: id.to_string(),
                kind: RunnerKind::Local,
                server_id: None,
                workspace_root: None,
                settings: RunnerSettings::default(),
                env: (0..50)
                    .map(|index| (format!("ENV_{index}"), "value".repeat(50)))
                    .chain(std::iter::once((
                        "PATH".to_string(),
                        "/long/path".repeat(5_000),
                    )))
                    .collect(),
                secret_env: HashMap::new(),
                resources: HashMap::new(),
                policy: RunnerPolicy::default(),
            }
        }

        fn ssh_status(
            id: &str,
            active_job_state: runner::RunnerActiveJobState,
        ) -> runner::RunnerStatusReport {
            runner::RunnerStatusReport {
                runner_id: id.to_string(),
                connected: true,
                state: runner::RunnerSessionState::Connected,
                session: None,
                stale_daemon: None,
                configured_job_binary_build_identity: None,
                daemon_freshness: None,
                active_jobs: Vec::new(),
                active_runner_jobs: Vec::new(),
                stale_runner_jobs: Vec::new(),
                active_job_count: 0,
                stale_runner_job_count: 0,
                active_job_state,
                active_job_source: None,
                active_job_error: None,
                recent_observation_failure: None,
                session_path: "test".to_string(),
            }
        }

        fn descriptor(configured: &Runner) -> runner::RunnerDescriptor {
            runner::RunnerDescriptor {
                schema: runner::RUNNER_DESCRIPTOR_SCHEMA.to_string(),
                runner_id: configured.id.clone(),
                kind: configured.kind.clone(),
                server_id: configured.server_id.clone(),
                workspace_root: configured.workspace_root.clone(),
                concurrency_limit: configured.settings.concurrency_limit,
            }
        }

        #[test]
        fn typed_api_failure_is_not_treated_as_an_empty_inventory() {
            let error = descriptors_from_list_response(RunnerApiListResponse {
                schema: homeboy_runner_contract::RUNNER_API_LIST_RESPONSE_SCHEMA.to_string(),
                api_version: RUNNER_API_V1,
                descriptors: Vec::new(),
                failure: Some(homeboy_runner_contract::RunnerApiOperationFailure {
                    code: homeboy_runner_contract::RunnerApiOperationFailureCode::UnsupportedApiVersion,
                    message: "unsupported Runner API version".to_string(),
                }),
            })
            .expect_err("typed failure must fail the command");

            assert!(error.message.contains("unsupported Runner API version"));
            assert_eq!(error.details["id"], "unsupported_api_version");
        }

        #[test]
        fn default_projection_omits_environment_and_bounds_the_real_wire_envelope() {
            let runners = (0..25)
                .map(|index| descriptor(&configured_runner(&format!("lab-{index}"))))
                .collect::<Vec<_>>();
            let output = bounded_list_output(compact_list_output(&runners, &[]));
            let data = serde_json::to_value(super::super::super::types::RunnerCommandOutput::List(
                Box::new(output),
            ))
            .expect("list output serializes");
            let run = compact_list_command_run(Ok(data), 0).with_identity(
                &crate::commands::utils::response::CommandIdentity::with_operation(
                    "runner", "list",
                ),
            );
            let wire = run.stdout_envelope();
            let wire_json = serde_json::to_value(&wire).expect("wire serializes");

            assert!(wire.stdout_json().unwrap().len() <= RUNNER_LIST_PROJECTION_BYTES);
            assert!(wire_json["data"].get("sessions").is_none());
            assert!(!wire_json["data"].to_string().contains("ENV_0"));
            // Summaries are the canonical `entities` rows (#14876).
            assert_eq!(wire_json["data"]["entities"].as_array().unwrap().len(), 10);
            assert_eq!(wire_json["data"]["entities"][0]["identity"], "lab-0");
            assert_eq!(wire_json["data"]["truncation"]["shown"], 10);
            assert_eq!(wire_json["data"]["truncation"]["omitted"], 15);
            assert_eq!(
                wire_json["data"]["truncation"]["full_command"],
                "homeboy runner list --full"
            );
            assert!(wire_json["presentation"]["stdout"]
                .as_str()
                .unwrap()
                .starts_with("Runner summaries"));
        }

        #[test]
        fn projection_keeps_exact_quoted_environment_followup_or_falls_back() {
            let id = "lab 'quoted' \\ target";
            let runners = vec![descriptor(&configured_runner(id))];
            let output = bounded_list_output(compact_list_output(&runners, &[]));
            let summary = &output.runner_summaries()[0];

            assert_eq!(summary.identity, id);
            assert_eq!(
                summary.evidence.environment_ref,
                format!("runner:{id}:environment")
            );
            assert_eq!(
                summary.evidence.environment_command,
                "homeboy runner env 'lab '\\''quoted'\\'' \\ target'"
            );
            assert_eq!(
                summary.next_action,
                "homeboy runner show 'lab '\\''quoted'\\'' \\ target'"
            );
        }

        #[test]
        fn oversized_exact_followups_trigger_the_bounded_fallback() {
            let runners = vec![descriptor(&configured_runner(&"\"\\\n".repeat(10_000)))];
            let output = bounded_list_output(compact_list_output(&runners, &[]));

            assert!(output.runner_summaries().is_empty());
            assert_eq!(output.truncation.as_ref().unwrap().shown, 0);
            assert_eq!(output.truncation.as_ref().unwrap().omitted, 1);
            assert!(list_envelope_bytes(&output).unwrap() <= RUNNER_LIST_PROJECTION_BYTES);

            let value = serde_json::to_value(&output).expect("fallback serializes");
            assert_eq!(value["entities"], serde_json::json!([]));
        }

        #[test]
        fn empty_runner_lists_emit_entities_array() {
            let compact = serde_json::to_value(bounded_list_output(compact_list_output(&[], &[])))
                .expect("compact list serializes");
            assert_eq!(compact["entities"], serde_json::json!([]));

            let full = serde_json::to_value(full_list_output(Vec::new(), Vec::new()))
                .expect("full list serializes");
            assert_eq!(full["entities"], serde_json::json!([]));
        }

        #[test]
        fn inventory_renders_version_skew() {
            let mut configured = configured_runner("lab");
            configured.kind = RunnerKind::Ssh;
            let descriptor = descriptor(&configured);
            let controller = homeboy_product_identity::product_version();
            let controller_build = format!("{controller}+93bc3e103459");
            let other_build = format!("{controller}+0000000");
            let upgrade_to_release = format!("homeboy upgrade --version v{controller}");
            let cases = [
                (
                    "999.0.0",
                    None,
                    "controller_behind",
                    "major_version",
                    format!("controller_behind ({controller} < 999.0.0)"),
                    Some("homeboy upgrade"),
                ),
                (
                    "0.0.0",
                    None,
                    "daemon_behind",
                    "minor_distance",
                    format!("daemon_behind ({controller} > 0.0.0)"),
                    Some("homeboy runner refresh-homeboy lab"),
                ),
                (
                    controller,
                    None,
                    "none",
                    "compatible",
                    "none".to_string(),
                    None,
                ),
                // Same release, different build must not render as `skew=none`.
                (
                    controller,
                    Some(format!("homeboy {other_build}")),
                    "build_differs",
                    "compatible",
                    format!("build_differs ({controller_build} != {other_build})"),
                    Some(upgrade_to_release.as_str()),
                ),
            ];
            for (daemon, daemon_build, state, compatibility, label, next) in cases {
                let mut status = ssh_status("lab", runner::RunnerActiveJobState::Available);
                status.daemon_freshness = Some(homeboy::core::daemon::DaemonFreshnessReport {
                    fresh: true,
                    stale_reason_code: None,
                    restartable: false,
                    lease_id: Some("lease-live".to_string()),
                    pid: Some(42),
                    recovery_evidence: None,
                    ownership_evidence: None,
                    daemon_version: Some(daemon.to_string()),
                    daemon_build_identity: daemon_build.clone(),
                    runtime_paths: None,
                    active_jobs: 0,
                    termination_evidence: None,
                    repair_plan: Vec::new(),
                });
                let output = bounded_list_output(compact_list_output_with_skew(
                    std::slice::from_ref(&descriptor),
                    &[status],
                    |status| status.version_skew_against(&controller_build),
                ));
                let data = serde_json::to_value(output).expect("serialize inventory");
                let mut expected_skew = serde_json::json!({
                    "state": state,
                    "controller_version": controller,
                    "daemon_version": daemon,
                    "compatibility": compatibility,
                });
                if daemon_build.is_some() {
                    expected_skew["controller_build"] = serde_json::json!(controller_build);
                    expected_skew["daemon_build"] = serde_json::json!(other_build);
                }
                assert_eq!(data["entities"][0]["skew"], expected_skew);
                let run = compact_list_command_run(Ok(data), 0);
                let envelope =
                    serde_json::to_value(run.stdout_envelope()).expect("serialize envelope");
                let text = envelope["presentation"]["stdout"]
                    .as_str()
                    .expect("human summary");
                assert!(
                    text.contains(&format!("drift=none | skew={label}\n")),
                    "{text}"
                );
                if let Some(next) = next {
                    assert_eq!(text.lines().last(), Some(format!("Next: {next}").as_str()));
                } else {
                    assert!(!text.contains("Next: homeboy upgrade"), "{text}");
                    assert!(
                        !text.contains("Next: homeboy runner refresh-homeboy"),
                        "{text}"
                    );
                }
                println!("{text}");
            }
        }

        #[test]
        fn ssh_projection_does_not_turn_missing_observations_into_healthy_zeroes() {
            let mut configured = configured_runner("lab");
            configured.kind = RunnerKind::Ssh;
            let status = ssh_status("lab", runner::RunnerActiveJobState::Unavailable);
            let output = compact_list_output(&[descriptor(&configured)], &[status]);
            let value =
                serde_json::to_value(&output.runner_summaries()[0]).expect("summary serializes");

            assert_eq!(value["connection_state"], "connected");
            assert_eq!(value["admission_state"], "blocked");
            assert!(value["concurrency"]["active"].is_null());
            assert_eq!(value["drift"], "unverified");
        }

        /// #17648: a connected runner whose jobs keep losing contact is not
        /// reported as plainly `accepting`.
        #[test]
        fn ssh_projection_reports_job_observation_failures_as_degraded() {
            let mut configured = configured_runner("lab");
            configured.kind = RunnerKind::Ssh;
            let mut status = ssh_status("lab", runner::RunnerActiveJobState::Available);
            // A status that observed the job binary has proven its capabilities.
            status.configured_job_binary_build_identity =
                Some(homeboy::core::build_identity::current().display);
            status.daemon_freshness = Some(homeboy::core::daemon::DaemonFreshnessReport {
                fresh: true,
                stale_reason_code: None,
                restartable: false,
                lease_id: Some("lease-live".to_string()),
                pid: Some(42),
                recovery_evidence: None,
                ownership_evidence: None,
                daemon_version: None,
                daemon_build_identity: None,
                runtime_paths: None,
                active_jobs: 0,
                termination_evidence: None,
                repair_plan: Vec::new(),
            });
            let admission = |status: &runner::RunnerStatusReport| {
                let output = compact_list_output(&[descriptor(&configured)], &[status.clone()]);
                serde_json::to_value(&output.runner_summaries()[0]).expect("summary serializes")
                    ["admission_state"]
                    .clone()
            };
            assert_eq!(admission(&status), "accepting");

            status.recent_observation_failure = Some(runner::RunnerObservationFailure {
                code: "controller_disconnected".to_string(),
                message: "lost contact with in-flight runner job `job-1`".to_string(),
                observed_at: chrono::Utc::now().to_rfc3339(),
            });
            assert_eq!(admission(&status), "degraded: controller_disconnected");

            status.recent_observation_failure = None;
            let freshness = status.daemon_freshness.as_mut().expect("freshness");
            freshness.fresh = false;
            freshness.stale_reason_code =
                Some(homeboy::core::daemon::DaemonStaleReasonCode::ObservationUnavailable);
            assert_eq!(admission(&status), "degraded: observation_unavailable");
        }

        #[test]
        fn full_list_shape_preserves_configuration_except_sensitive_values() {
            let mut configured = configured_runner("lab");
            configured
                .env
                .insert("PI_API_KEY".to_string(), "secret-token".to_string());
            configured
                .env
                .insert("PUBLIC_SETTING".to_string(), "kept".to_string());
            let output = full_list_output(vec![configured], Vec::new());
            let value = serde_json::to_value(output).expect("full list serializes");

            assert_eq!(
                value["entities"][0]["env"]["PI_API_KEY"],
                REDACTED_ENV_VALUE
            );
            assert_eq!(value["entities"][0]["env"]["PUBLIC_SETTING"], "kept");
            assert_eq!(
                value["entities"][0]["env"]["PATH"],
                "/long/path".repeat(5_000)
            );
            assert!(value.get("truncation").is_none());
        }
    }
}
