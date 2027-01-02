use clap::Parser;
use homeboy::agents::agent_task_lifecycle;
use homeboy::cli_surface::{Cli, Commands};
use homeboy::core::admission_verdict::AdmissionVerdict;
use homeboy::core::command_execution_plan::CommandSourceMaterialization;
use homeboy::core::component::{self, TargetSpec};
use homeboy::core::daemon::orchestration::WorkIntentReceipt;
use homeboy::core::git;
use homeboy::core::lab_routing::{
    self, ExecutionPlacementOutcomeTarget, LabRouteOutcome, LabRoutingRequest,
};
use homeboy::core::redaction::RedactionPolicy;
use homeboy::core::Error;
use homeboy::runner::lab_staging_controller::{LabStagingSource, GENERIC_LAB_REPLAY_SCHEMA};
use homeboy::runner::runners::{self, RunnerExecOptions};
use homeboy_lab_contract::lab::transport_failure::{
    preacceptance_transport_error, LabJobAcceptanceDisposition, LabTransportOperation,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use crate::agents::agent_task::VerifiedCookBaseline;
use crate::agents::agent_task_service::DerivedCookBaselineCapability;
use crate::commands::utils::resource_policy;
use crate::core::io::output_file::write_output_file;

/// Pin the public Cook ID before any admission probes. Daemon and runner
/// children already have an owner and must not announce a second receipt.
/// Returns whether this invocation is a new, controller-owned submission.
pub(crate) fn allocate_cli_cook_id(
    cli: &mut Cli,
    argv: &mut Vec<String>,
) -> homeboy::core::Result<bool> {
    let has_owner = runs_on_runner(cli) || local_detach::is_cook_step_child(cli);
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
    }) = &mut cli.command
    else {
        return Ok(false);
    };
    if cook.preview {
        return Ok(false);
    }
    if has_owner {
        return Ok(false);
    }
    if cook.dispatch.run_id.is_none() {
        let id = new_cook_id();
        let owned = crate::command_capability::homeboy_owned_args(argv).len();
        argv.splice(owned..owned, ["--run-id".to_string(), id.clone()]);
        cook.dispatch.run_id = Some(id);
    }
    let cook_id = cook.dispatch.run_id.as_deref().expect("Cook ID allocated");
    if cook_id.is_empty() {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "Cook ID must not be empty",
            None,
            None,
        ));
    }
    Ok(true)
}

pub(crate) fn new_cook_id() -> String {
    format!("agent-task-{}", uuid::Uuid::new_v4())
}

pub(crate) use local_detach::detach_cook_before_admission;

/// Routes typed commands while retaining their parser-source contract through
/// controller-side plan materialization and Lab handoff.
pub(crate) fn route_after_parse_with_provenance(
    cli: &Cli,
    normalized_args: &[String],
    output_file: Option<&str>,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
    launch: Option<&crate::commands::agent_task::run::ResolvedCookLaunch>,
) -> homeboy::core::Result<Option<i32>> {
    // Contradictory argument combinations are rejected before any transport
    // context is consulted. The bail-outs below skip routing, not validation:
    // an invalid combination stays invalid wherever the process runs, and
    // letting one through means cook executes a request it already knows it
    // cannot honor (#10917).
    reject_contradictory_cook_arguments(cli)?;
    if cli
        .command
        .portability_contract()
        .lab_command()
        .is_some_and(|contract| contract.routing_policy.read_only_polling)
        && homeboy::core::notification_route::current_resolution().is_some_and(|resolution| {
            matches!(
                resolution.classification.as_str(),
                "explicit" | "environment"
            )
        })
        && homeboy::core::notification_route::current().is_some()
    {
        return Err(Error::validation_invalid_argument(
            "notification_route",
            "Polling commands do not send outcome notifications",
            None,
            None,
        ));
    }
    if let Commands::Rig(args) = &cli.command {
        args.validate_source_placement(cli.runner.as_deref(), cli.placement)?;
    }

    if let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Retry(retry),
    }) = &cli.command
    {
        let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
        if agent_task_lifecycle::run_record_exists_resolved_in_store(&store, &retry.run_id)? {
            // Controller-owned retries reserve through the action adapter.
            // Their committed exact step owns transport. A runner-owned source
            // retains normal routing to the store that can reserve its intent.
            return Ok(None);
        }
    }

    // Preview is a controller-local read-only compilation. It must bypass every
    // placement route before runner selection or split Cook materialization can
    // create durable state or dispatch a provider.
    if resource_policy::is_cook_preview(&cli.command) {
        return Ok(None);
    }

    // A managed runner executes the controller-selected command once. Its argv
    // retains the controller's explicit placement for provenance, but must not
    // recursively route back through a runner-side controller daemon.
    let runner_side = runs_on_runner(cli);

    // Local Cook transfers durable ownership regardless of observation policy.
    // Runner-owned children consume their launch context and execute once.
    if runner_side
        || cli.placement == homeboy::cli_surface::Placement::Local
        || local_detach::is_cook_step_child(cli)
    {
        if let Some(exit_code) = local_detach::intercept_local_detached_cook(
            cli,
            normalized_args,
            output_file,
            runner_side,
            Some("local"),
        )? {
            return Ok(Some(exit_code));
        }
    }

    if runner_side {
        return Ok(None);
    }

    // A compact local changed-only review is commonly launched from an
    // interactive client. Hand its admitted observation to an independent
    // worker so closing that client cannot terminate setup or test execution.
    if cli.placement == homeboy::cli_surface::Placement::Local
        && std::env::var_os("HOMEBOY_DETACHED_REVIEW_RUN_ID").is_none()
    {
        if let Commands::Review(review) = &cli.command {
            if let Some(exit_code) = crate::commands::review::detach_changed_only_summary(
                review,
                normalized_args,
                !cli.detach_after_handoff(),
            )? {
                return Ok(Some(exit_code));
            }
        }
    }

    if let (Some(runner_id), Commands::Runs(args)) = (cli.runner.as_deref(), &cli.command) {
        if args.logs_run_id().is_none() {
            if !is_runs_list_runner_option(normalized_args)
                && !args.has_command_local_runner_option()
            {
                return Err(crate::commands::runs::global_runner_error(args, runner_id));
            }
            return Ok(None);
        }
    }

    if is_command_local_runner_option(&cli.command) {
        return Ok(None);
    }

    // `workflow ab` resolves placement itself: it admits its recipe on the
    // selected runner's daemon, so the front end always runs here.
    if matches!(&cli.command, Commands::Workflow(args) if args.is_ab()) {
        return Ok(None);
    }

    // Provider discovery without an explicit runner or Lab placement describes
    // this controller's extensions, runtime defaults, and credential readiness.
    // Keep that scope before generic routing can consume a previously captured
    // default-runner pressure decision.
    if unscoped_provider_discovery_is_controller_local(cli) {
        return Ok(None);
    }

    // Lifecycle records are durable at their controller owner. Resolve that
    // ownership before default-runner selection: forwarding a controller-local
    // read to an otherwise healthy Lab runner changes a successful lookup into
    // "record not found". An explicitly runner-resident record is absent here
    // and continues through normal runner routing.
    if controller_owns_agent_task_lifecycle_command(cli)? {
        return Ok(None);
    }

    // This is a command safety boundary, not an offload fallback decision.

    if let (Some(runner_id), Commands::Rig(args)) = (cli.runner.as_deref(), &cli.command) {
        if let Some(rig_id) = args.up_dry_run_rig_id() {
            let roots = homeboy::core::paths::PathRoots::from_environment()?;
            let (output, exit_code) =
                crate::commands::rig::up_runner_exec_plan(roots.config(), rig_id, runner_id)?;
            let stdout = serde_json::to_string_pretty(&output).map_err(|err| {
                Error::internal_io(
                    err.to_string(),
                    Some("serialize rig up runner exec plan".to_string()),
                )
            })?;
            if let Some(path) = output_file {
                write_output_file(path, &stdout)?;
            }
            println!("{stdout}");
            return Ok(Some(exit_code));
        }
        if args.is_runner_source_management_command() {
            if let Some((source, id, all)) = args.runner_install_request() {
                // Lab routing resolves rig components and path inputs on the
                // controller before dispatch, so runner-targeted installs must
                // keep the controller registry pointed at the same source.
                let roots = homeboy::core::paths::PathRoots::from_environment()?;
                homeboy::rig::install(roots.config(), source, id, all)?;
            }
            let (stdout, stderr, exit_code) = run_rig_source_management_on_runner(
                runner_id,
                normalized_args,
                output_file,
                args.source_list_json(),
            )?;
            if !stderr.is_empty() {
                eprint!("{stderr}");
            }
            print!("{stdout}");
            return Ok(Some(exit_code));
        }
    }

    let supports_lab = crate::commands::utils::resource_policy::lab_contract_for_cli(cli).is_some();
    let normalized_args = inline_portable_settings_profiles(cli, normalized_args)?;

    // Admission owns runner inventory. Routing consumes its immutable result;
    // reopening readiness here can otherwise turn an admitted Lab attempt into
    // a local fallback.
    let preflight = authoritative_preflight()?;
    let lab_readiness = preflight.lab_readiness.as_ref();
    let inferred_runner_id = if supports_lab {
        selected_lab_runner(&preflight.placement)
    } else {
        None
    };
    if cook_requires_unmaterialized_admission(cli, &preflight) {
        // Persist before provider execution. The scoped replay selector owns
        // ready-runner admission after this durable boundary.
        let owned_step;
        let launch = match launch {
            Some(launch) => launch,
            None => {
                // An already-owned step did not run the submission compiler.
                owned_step = resolve_owned_cook_admission(cli, provenance)?;
                &owned_step
            }
        };
        return admit_unmaterialized_cook(cli, launch, &normalized_args, &preflight, output_file)
            .map(Some);
    }
    if preflight.deferred_workload
        == homeboy::core::parsed_command_preflight::DeferredWorkloadDecision::Defer
    {
        let result = defer_until_runner_eligible(cli, &normalized_args, &preflight)?;
        println!("{result}");
        return Ok(Some(0));
    }

    // A cook-batch coordinator runs on this controller and each child Cook owns
    // its own Lab admission. A busy, pressured, or unobserved Lab is a wait
    // condition for those children, so it must not refuse the batch (#19177).
    if fanout_batch_awaits_lab_admission(
        &cli.command,
        cli.placement,
        inferred_runner_id,
        lab_readiness,
    ) {
        return Ok(None);
    }

    // A split-placement coordinator honors `--placement lab`; it must never fall
    // through to the generic local-only portability rejection, which contradicts
    // the documented guidance for Cook waves (#9373).
    if let Some(error) = split_placement_lab_runner_unavailable_error(
        &cli.command,
        cli.placement,
        inferred_runner_id,
        lab_readiness,
    ) {
        return Err(error);
    }
    if cli.placement == homeboy::cli_surface::Placement::Lab && inferred_runner_id.is_none() {
        return Err(required_lab_runner_unavailable_error(lab_readiness));
    }

    // A cook-batch only admits a workflow on this controller's daemon. Its
    // placement travels to each child Cook, so the batch itself runs here.
    if matches!(
        &cli.command,
        Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command: crate::commands::agent_task::AgentTaskCommand::Fanout(_),
        })
    ) {
        return Ok(None);
    }

    // Cooks must resolve provider ownership before the launcher can acknowledge
    // or observe them. Auto without a runner is a local provider placement and
    // needs the same daemon-owned supervision as explicit local execution.
    if needs_provider_resolved_cook_interception(cli, inferred_runner_id) {
        let provider_placement = if inferred_runner_id.is_some() {
            "lab"
        } else {
            "local"
        };
        if let Some(exit_code) = local_detach::intercept_local_detached_cook(
            cli,
            &normalized_args,
            output_file,
            false,
            Some(provider_placement),
        )? {
            return Ok(Some(exit_code));
        }
    }

    if let Some(exit_code) =
        run_split_placement_cook(cli, output_file, &preflight.placement, provenance)?
    {
        return Ok(Some(exit_code));
    }

    // Split-placement coordinators (cook, fanout) above own their own runner
    // selection: they stay controller-local by contract and hand only their
    // child provider attempts to a runner. Everything below is the *generic*
    // Lab route, and it may only consume a policy-selected default runner when
    // the command's own contract authorizes an automatic offload.
    //
    // Without this gate a default Lab runner was attached to every command that
    // merely *had* a Lab contract, baked into the canonical placement decision
    // as `selected: lab`, and then dispatched — which is how read-only
    // lifecycle commands ended up querying a machine that does not own their
    // durable record (#11597, #11599) and how an explicitly local run acquired
    // a Lab handoff it could not later recover (#11600).
    let route_runner_id = preflight.generic_route_runner_id.as_deref();
    if !supports_lab
        || (route_runner_id.is_none() && cli.placement != homeboy::cli_surface::Placement::Lab)
    {
        if let Some(key) = preflight.local_execution_denial.as_deref() {
            return Err(lab_policy_unavailable(
                key,
                preflight.selected_runner_id.as_deref(),
                None,
            ));
        }
        return Ok(None);
    }
    let lab_command = lab_offload_command(&cli.command)?;
    let run_handoff = if lab_command.is_some() && route_runner_id.is_some() {
        materialize_agent_task_run_handoff(cli, &normalized_args)?
    } else {
        None
    };
    dispatch_materialized_lab_command(
        cli,
        &normalized_args,
        output_file,
        &preflight,
        lab_command,
        run_handoff,
        None,
    )
}

fn dispatch_materialized_lab_command(
    cli: &Cli,
    normalized_args: &[String],
    output_file: Option<&str>,
    preflight: &homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult,
    lab_command: Option<runners::LabOffloadCommand>,
    run_handoff: Option<AgentTaskRunHandoff>,
    retry_handoff: Option<AgentTaskRetryHandoff>,
) -> homeboy::core::Result<Option<i32>> {
    let route_runner_id = preflight.generic_route_runner_id.as_deref();
    let lab_readiness = preflight.lab_readiness.as_ref();
    stage_retry_lab_handoff_before_preacceptance(retry_handoff.as_ref(), route_runner_id)?;
    let normalized_args = run_handoff
        .as_ref()
        .map(|handoff| handoff.args.as_slice())
        .or_else(|| {
            retry_handoff
                .as_ref()
                .map(|handoff| handoff.args.as_slice())
        })
        .unwrap_or(&normalized_args);
    let normalized_args = normalized_args.to_vec();
    // A controller-owned `run` becomes a portable `run-plan`. Route according
    // to that materialized command so Lab stages its workspace and rewrites the
    // structured plan instead of taking the original runner-resident path.
    let lab_command = if run_handoff.is_some()
        || retry_handoff
            .as_ref()
            .is_some_and(|handoff| handoff.replays_generic_command)
    {
        lab_offload_command_for_materialized_args(&normalized_args)?
    } else {
        lab_command
    };
    let read_only_polling = cli
        .command
        .portability_contract()
        .lab_command()
        .is_some_and(|contract| contract.routing_policy.read_only_polling);
    let detach_after_handoff = cli.detach_after_handoff() && !read_only_polling;
    let needs_generic_detached_handoff = lab_command.is_some()
        && route_runner_id.is_some()
        && detach_after_handoff
        && run_handoff.is_none()
        && retry_handoff.is_none();

    let capture_mutation_patch = cli.command.lab_offload_captures_mutation_patch();
    let mutation_flag = cli.command.lab_offload_mutation_flag();

    // For component-targeted fix commands (`homeboy review lint --fix <component>`), the component is
    // resolved on the controller to its source checkout and the args are
    // rewritten to `--path <source>`. Without this, the offload syncs and
    // diff-captures the controller's working directory while the remote re-resolves
    // the positional component to the runner's registered checkout and writes
    // fixes there — so the source-tree mutation lands outside the captured
    // workspace and the runner returns no patch to apply (#4315).
    let scoped_args = inject_lab_changed_files(&cli.command, &normalized_args)?;
    let normalized_args = scoped_args.as_deref().unwrap_or(&normalized_args);

    let rewritten_args =
        lab_route_source_path_args(&cli.command, normalized_args, capture_mutation_patch);
    let routed_args = rewritten_args.as_deref().unwrap_or(normalized_args);
    let generic_detached_source_path = needs_generic_detached_handoff
        .then(|| source_path_for_generic_detached_lab_handoff(routed_args))
        .transpose()?;
    // Resolve this once on the controller. The decision records the same source
    // worktree that will be snapshotted, never an ambient identity inferred by a
    // later provider process.
    let routing_source_path = run_handoff
        .as_ref()
        .map(|handoff| handoff.primary_workspace.clone())
        .or_else(|| {
            retry_handoff
                .as_ref()
                .map(|handoff| handoff.primary_workspace.clone())
        })
        .or_else(|| generic_detached_source_path.clone())
        .map(Ok)
        .unwrap_or_else(|| authoritative_lab_source_path(routed_args))?;
    let job_overrides = lab_job_overrides(cli)?;

    let placement_decision = preflight
        .placement
        .finalize(materialized_placement_identity(
            "command",
            Some(&routing_source_path),
        ));
    let generic_detached_handoff = needs_generic_detached_handoff
        .then(|| {
            materialize_generic_detached_lab_handoff(
                routed_args,
                &routing_source_path,
                lab_command
                    .as_ref()
                    .expect("generic detached handoff has a Lab command"),
                placement_decision.clone(),
            )
        })
        .transpose()?;
    // Only durable agent-task handoffs own placement outcomes.
    let placement_outcome_target = placement_outcome_target(
        retry_handoff
            .as_ref()
            .map(|handoff| handoff.run_id.as_str()),
        generic_detached_handoff
            .as_ref()
            .map(|handoff| handoff.run_id.as_str()),
    );
    // Lab routing carries the durable plan opaquely as JSON (core does not
    // depend on the agent-task subsystem); serialize the selected typed plan.
    let durable_plan = run_handoff
        .as_ref()
        .map(|handoff| &handoff.plan)
        .or_else(|| retry_handoff.as_ref().map(|handoff| &handoff.plan))
        .or_else(|| {
            generic_detached_handoff
                .as_ref()
                .map(|handoff| &handoff.plan)
        });
    let durable_agent_task_plan = durable_plan
        .as_ref()
        .map(|plan| {
            serde_json::to_value(plan).map_err(|error| {
                Error::internal_json(
                    error.to_string(),
                    Some("serialize durable agent-task plan".to_string()),
                )
            })
        })
        .transpose()?;
    let durable_run_id = generic_detached_handoff
        .as_ref()
        .map(|handoff| handoff.run_id.as_str())
        .or_else(|| {
            retry_handoff
                .as_ref()
                .filter(|handoff| handoff.replays_generic_command)
                .map(|handoff| handoff.run_id.as_str())
        });

    if let (Some(runner_id), Some(plan)) = (route_runner_id, durable_plan) {
        if !homeboy::runner::agent_task_runner_provider_secret_env_names(plan).is_empty() {
            let runner = homeboy::runner::load(runner_id)?;
            homeboy::runner::preflight_agent_task_runner_provider_secret_env_plan(
                runner_id, &runner, plan,
            )?;
        }
    }

    let allow_local_fallback = placement_decision.permits_local_fallback();
    let outcome = lab_routing::dispatch_lab_offload(
        LabRoutingRequest {
            placement_decision,
            command: lab_command,
            normalized_args: routed_args,
            explicit_runner: cli.runner.as_deref(),
            placement: cli.placement,
            allow_local_fallback,
            allow_dirty_lab_workspace: cli.allow_dirty_lab_workspace,
            skip_deps_hydration: cli.skip_deps_hydration,
            delete_workspace_on_failure: cli.delete_workspace_on_failure,
            capture_patch: capture_mutation_patch,
            mutation_flag,
            timeout: lab_route_dispatch_timeout(&cli.command),
            placement_outcome_target,
            detach_after_handoff,
            output_file_requested: output_file.is_some(),
            read_only_polling,
            local_output_file: output_file,
            durable_agent_task_plan: durable_agent_task_plan.as_ref(),
            durable_run_id,
            // A serialized run-plan has no workspace CLI argument. Carry its
            // canonical plan root through the portable source channel so Lab
            // snapshots it before remapping nested plan/config paths.
            source_path: Some(&routing_source_path),
            expected_source_snapshot_identity: retry_handoff
                .as_ref()
                .and_then(|handoff| handoff.expected_source_snapshot_identity.as_deref()),
            verified_cook_baseline: retry_handoff
                .as_ref()
                .and_then(|handoff| retry_verified_cook_baseline(&handoff.plan))
                .map(serde_json::to_value)
                .transpose()
                .map_err(|error| Error::internal_json(error.to_string(), None))?
                .as_ref(),
            require_controller_git_bundle: false,
            job_overrides,
        },
        route_runner_id,
    )
    .map_err(|error| match retry_handoff.as_ref() {
        Some(handoff) => {
            persist_retry_handoff_preacceptance_failure(handoff, route_runner_id, error)
        }
        None => {
            if let Some(key) = preflight.local_execution_denial.as_deref() {
                let diagnostic = lab_policy_unavailable(key, route_runner_id, Some(&error.message));
                error.with_hint(diagnostic.message)
            } else {
                error
            }
        }
    })?;

    match outcome {
        LabRouteOutcome::RunLocal(route) => {
            if let Some(key) = preflight.local_execution_denial.as_deref() {
                let error = lab_policy_unavailable(key, route_runner_id, None);
                return Err(route.into_refusal_error(error, route_runner_id));
            }
            if let Some(warning) = agent_task_local_fanout_warning(&cli.command, lab_readiness) {
                eprintln!("{warning}");
            }
            Ok(None)
        }
        LabRouteOutcome::InFlight(mut output) => {
            if cli.review_no_wait().is_some() {
                add_review_lab_handoff_commands(
                    &mut output,
                    &preflight.normalized_args,
                    durable_run_id,
                );
            }
            emit_lab_route_output(output, output_file)
        }
        LabRouteOutcome::Offloaded(output) => emit_lab_route_output(output, output_file),
    }
}

fn add_review_lab_handoff_commands(
    output: &mut homeboy::core::lab_routing::LabRouteOutput,
    argv: &[String],
    durable_run_id: Option<&str>,
) {
    for content in std::iter::once(&mut output.stdout).chain(output.output_file_content.iter_mut())
    {
        if let Ok(serde_json::Value::Object(object)) = serde_json::from_str(content) {
            let mut handoff = serde_json::Value::Object(object);
            crate::commands::review::add_handoff_commands(&mut handoff, argv, durable_run_id);
            *content = format!("{handoff:#}\n");
        }
    }
}

fn emit_lab_route_output(
    output: homeboy::core::lab_routing::LabRouteOutput,
    output_file: Option<&str>,
) -> homeboy::core::Result<Option<i32>> {
    if !output.stderr.is_empty() {
        eprint!("{}", output.stderr);
    }
    if let Some(path) = output_file {
        write_offloaded_stdout(
            path,
            output
                .output_file_content
                .as_deref()
                .unwrap_or(&output.stdout),
        )?;
    }
    print!("{}", output.stdout);
    Ok(Some(output.exit_code))
}

pub(crate) fn run_runner_provider_query(
    runner_id: &str,
    normalized_args: &[String],
) -> homeboy::core::Result<(homeboy::runner::runners::RunnerExecOutput, i32)> {
    let command = runner_provider_query_command(normalized_args);
    let options = homeboy::runner::runners::RunnerExecOptions {
        command,
        raw_exec: true,
        print_handoff: false,
        mirror_evidence: false,
        ..Default::default()
    };
    homeboy::runner::runners::exec_request(homeboy::runner::runners::RunnerExecRequest::new(
        runner_id, options,
    ))
}

fn runner_provider_query_command(normalized_args: &[String]) -> Vec<String> {
    let mut command = vec!["homeboy".to_string()];
    let mut skip_value = false;
    for argument in crate::command_capability::homeboy_owned_args(normalized_args)
        .iter()
        .skip(1)
    {
        if skip_value {
            skip_value = false;
            continue;
        }
        if matches!(
            argument.as_str(),
            "--runner"
                | "--placement"
                | "--output"
                | "--artifact-root"
                | "--runner-env"
                | "--runner-secret-env"
                | "--lab-env-json"
                | "--runner-workspace-root"
        ) {
            skip_value = true;
            continue;
        }
        if argument.starts_with("--runner=")
            || argument.starts_with("--placement=")
            || argument.starts_with("--output=")
            || argument.starts_with("--artifact-root=")
            || argument.starts_with("--runner-env=")
            || argument.starts_with("--runner-secret-env=")
            || argument.starts_with("--lab-env-json=")
            || argument.starts_with("--runner-workspace-root=")
            || matches!(
                argument.as_str(),
                "--allow-dirty-lab-workspace"
                    | "--skip-deps-hydration"
                    | "--delete-workspace-on-failure"
                    | "--wait"
            )
        {
            continue;
        }
        command.push(argument.clone());
    }
    command
}

pub(crate) fn is_agent_task_providers_query(args: &[String]) -> bool {
    args.windows(2)
        .any(|window| window[0] == "agent-task" && window[1] == "providers")
}

pub(crate) fn is_provider_readiness_query(args: &[String]) -> bool {
    let args = crate::command_capability::homeboy_owned_args(args);
    is_agent_task_providers_query(args)
        && args
            .iter()
            .any(|argument| argument == "--validate-readiness")
}

fn materialized_placement_identity(
    task: &str,
    source_path: Option<&Path>,
) -> homeboy_lab_contract::ExecutionPlacementIdentity {
    homeboy_lab_contract::ExecutionPlacementIdentity {
        repository: source_path
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "runner-resident-or-unmaterialized".to_string()),
        workspace: source_path
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "runner-resident-or-unmaterialized".to_string()),
        task: task.to_string(),
        candidate: source_path.and_then(homeboy::core::git::head_sha),
        base: source_path.and_then(|path| homeboy::core::git::rev_parse(path, "origin/HEAD")),
    }
}

fn needs_provider_resolved_cook_interception(cli: &Cli, inferred_runner_id: Option<&str>) -> bool {
    // Explicit local placement was already intercepted before provider
    // resolution; running it through this pass again would detach twice.
    cli.placement != homeboy::cli_surface::Placement::Local
        && (inferred_runner_id.is_some()
            || cli.placement.allows_local_fallback()
            || cli.placement == homeboy::cli_surface::Placement::Auto)
}

fn authoritative_preflight(
) -> homeboy::core::Result<homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult> {
    homeboy::core::parsed_command_preflight::captured_result().ok_or_else(|| {
        Error::internal_unexpected("route requires a completed parsed-command preflight result")
    })
}

fn finalize_placement(
    directive: &homeboy::core::parsed_command_preflight::PlacementDirective,
    task: &str,
    source_path: Option<&Path>,
) -> homeboy_lab_contract::ExecutionPlacementDecision {
    directive.finalize(materialized_placement_identity(task, source_path))
}

/// The host placement policy's refusal when a Lab-required workload could not
/// reach Lab. `denial` is the policy label preflight recorded.
fn lab_policy_unavailable(
    denial: &str,
    runner: Option<&str>,
    reason: Option<&str>,
) -> homeboy::core::Error {
    homeboy::core::placement_policy::local_denied_by_host_error(
        &homeboy::core::placement_policy::resolve(),
        &format!("Lab is unavailable for this workload under {denial}"),
        runner,
        reason,
    )
}

#[cfg(test)]
fn fixture_preflight_decision(
    cli: &Cli,
    runner_id: Option<&str>,
    task: &str,
    source_path: Option<&Path>,
) -> homeboy::core::Result<homeboy_lab_contract::ExecutionPlacementDecision> {
    let normalized = vec!["homeboy".to_string()];
    let result = homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult::new(
        normalized.clone(),
        resource_policy::parsed_command_preflight_input(cli, &normalized),
        None,
        None,
        homeboy::core::parsed_command_preflight::DeferredWorkloadDecision::NotApplicable,
        homeboy::core::parsed_command_preflight::FallbackDirective::None,
        crate::cli_runtime::placement_directive(cli, runner_id, false),
        runner_id.map(str::to_string),
    );
    Ok(finalize_placement(&result.placement, task, source_path))
}

#[cfg(test)]
fn placement_decision(
    cli: &Cli,
    runner_id: Option<&str>,
    task: &str,
    source_path: Option<&Path>,
) -> homeboy::core::Result<homeboy_lab_contract::ExecutionPlacementDecision> {
    fixture_preflight_decision(cli, runner_id, task, source_path)
}

fn authoritative_lab_source_path(args: &[String]) -> homeboy::core::Result<PathBuf> {
    let mut args = args.iter().skip(1);
    while let Some(argument) = args.next() {
        if argument == "--" {
            break;
        }
        if matches!(
            argument.as_str(),
            "--path" | "--cwd" | "--workspace" | "--to-worktree"
        ) {
            let value = args.next().ok_or_else(|| {
                Error::validation_invalid_argument(
                    argument.trim_start_matches("--"),
                    format!("{argument} requires a source worktree"),
                    None,
                    None,
                )
            })?;
            // The resolved path outlives this process: durable staging replays
            // it from a controller daemon whose cwd is unrelated to the
            // operator's checkout, so `--path .` must bind here (#16166).
            return homeboy::core::paths::absolute_local_path(PathBuf::from(value));
        }
        if let Some(value) = argument
            .strip_prefix("--path=")
            .or_else(|| argument.strip_prefix("--cwd="))
        {
            return homeboy::core::paths::absolute_local_path(PathBuf::from(value));
        }
    }
    std::env::current_dir().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("resolve controller source worktree".to_string()),
        )
    })
}

/// A runner-resident plan, or a nested command targeting the runner that
/// selected this process, executes in place. The execution-provenance marker
/// survives the parent handoff, while controller transport markers are
/// intentionally consumed before provider code runs.
fn runs_on_runner(cli: &Cli) -> bool {
    lab_routing::is_lab_offload_subprocess()
        || resource_policy::is_managed_runner_placement_context()
        || runner_resident_execution(cli)
}

fn runner_resident_execution(cli: &Cli) -> bool {
    homeboy::core::resource_policy_context::lab_execution_runner_id().is_some_and(|runner_id| {
        matches!(
            &cli.command,
            Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
                command: crate::commands::agent_task::AgentTaskCommand::RunPlan(_),
            })
        ) || cli.runner.as_deref() == Some(runner_id.as_str())
    })
}

/// The coordinators that implement split placement: the coordinator itself
/// stays controller-owned while each provider attempt is dispatched to the
/// selected Lab runner (`run_split_placement_cook` /
/// `run_split_placement_fanout`).
///
/// For these commands `--placement lab` is supported and documented guidance,
/// even though their portability contract is `LocalOnly` — the contract
/// describes the *coordinator*, not the attempt.
fn split_placement_coordinator_label(command: &Commands) -> Option<&'static str> {
    use crate::commands::agent_task::{AgentTaskArgs, AgentTaskCommand};

    match command {
        Commands::AgentTask(AgentTaskArgs {
            command: AgentTaskCommand::Cook(cook),
        }) if !cook.dispatch.core.queue_only => Some("agent-task cook"),
        Commands::AgentTask(args)
            if matches!(&args.command, AgentTaskCommand::Fanout(_))
                && args.command.admits_durable_cook_work() =>
        {
            Some("agent-task fanout cook-batch --run-plan")
        }
        _ => None,
    }
}

/// Preserve durable Cook admission when no provider route is currently
/// executable. Automatic local execution under pressure needs the separately
/// audited local-capacity fallback; a stale or failed runner refresh is not it.
pub(crate) fn cook_requires_unmaterialized_admission(
    cli: &Cli,
    preflight: &homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult,
) -> bool {
    let is_cook = matches!(
        cli.command,
        Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command: crate::commands::agent_task::AgentTaskCommand::Cook(_),
        })
    );
    is_cook && cook_requires_unmaterialized_admission_for_placement(cli.placement, preflight)
}

pub(crate) fn cook_requires_unmaterialized_admission_for_placement(
    placement: homeboy::cli_surface::Placement,
    preflight: &homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult,
) -> bool {
    (!placement.allows_local_fallback()
        && !matches!(placement, homeboy::cli_surface::Placement::Local)
        // Wait policy cannot turn an admitted local route into a Lab request.
        && (placement == homeboy::cli_surface::Placement::Lab
            || preflight.selected_runner_id.is_some()
            || matches!(preflight.input.runner, homeboy::core::parsed_command_preflight::RunnerIntent::Explicit(_))))
        // A busy or unobserved Lab queues an auto Cook with Lab placement even
        // when no runner is selectable yet (#17705).
        || (matches!(placement, homeboy::cli_surface::Placement::Auto)
            && preflight.queued_for_lab_admission())
        || (matches!(placement, homeboy::cli_surface::Placement::Auto)
            && preflight.selected_runner_id.is_none()
            && matches!(
                preflight.resource_admission,
                homeboy::core::parsed_command_preflight::ResourceAdmissionDecision::Rejected { .. }
            )
            && !matches!(
                preflight.fallback,
                homeboy::core::parsed_command_preflight::FallbackDirective::LocalCapacity
            ))
}

/// Admission facts shared by Cook routing and its read-only projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CookAdmissionDecision {
    Admitted,
    Blocked {
        reason: String,
        next_action: Option<String>,
    },
    Indeterminate {
        reason: String,
        next_action: String,
    },
}

impl CookAdmissionDecision {
    pub(crate) fn unchecked() -> Self {
        Self::Indeterminate {
            reason: "static inputs only; admission not checked".into(),
            next_action: "run with --placement local to authorize controller execution".into(),
        }
    }
}

pub(crate) fn cook_admission_decision(
    preflight: &homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult,
) -> CookAdmissionDecision {
    use homeboy::core::parsed_command_preflight::{
        ResourceAdmissionDecision, ResourceAdmissionEvidence,
    };
    use homeboy_lab_contract::{EffectiveExecutionPlacement, Placement};
    let requested = preflight.placement.requested;
    if requested == Placement::Local {
        return CookAdmissionDecision::Admitted;
    }
    if preflight.queued_for_lab_admission() {
        let readiness = preflight
            .lab_readiness
            .as_ref()
            .expect("queued Lab admission carries readiness evidence");
        return lab_readiness_decision(readiness, None);
    }
    if preflight.placement.selected == EffectiveExecutionPlacement::Local {
        if let ResourceAdmissionDecision::Rejected {
            label, evidence, ..
        } = &preflight.resource_admission
        {
            let state = if *evidence == ResourceAdmissionEvidence::Unavailable {
                "unavailable"
            } else {
                "rejected"
            };
            return CookAdmissionDecision::Indeterminate {
                reason: format!("resource admission {state} for {label}"),
                next_action: "homeboy self doctor".into(),
            };
        }
        let unmaterialized =
            cook_requires_unmaterialized_admission_for_placement(requested, preflight);
        return if requested == Placement::LabOrLocal || !unmaterialized {
            CookAdmissionDecision::Admitted
        } else {
            CookAdmissionDecision::Indeterminate {
                reason: "detached Cook admission will be revalidated before execution".into(),
                next_action: "homeboy self doctor".into(),
            }
        };
    }
    let Some(runner) = preflight.placement.runner.as_ref() else {
        return CookAdmissionDecision::unchecked();
    };
    let Some(readiness) = preflight.lab_readiness.as_ref() else {
        return CookAdmissionDecision::unchecked();
    };
    // The persisted runner reconciliation is evidence for the next action
    // only; the verdict owner decides admit, wait, or refuse.
    let runner_id = &runner.runner_id;
    let reconciliation_action = homeboy::runner::runners::persisted_status(runner_id)
        .ok()
        .and_then(|status| {
            let snapshot = homeboy::runner::runners::runner_admission_snapshot_for_status(
                status,
                homeboy::runner::runners::RunnerAdmissionReadiness::Observation,
            );
            crate::commands::runner::reconciliation_outcome(
                runner_id,
                &snapshot.status,
                &snapshot.summary,
            )
            .next_action
        });
    lab_readiness_decision(readiness, reconciliation_action)
}

/// The Cook admission projection of a Lab readiness, derived only from
/// [`AdmissionVerdict::for_lab_readiness`]: `Wait` is a queued (indeterminate)
/// admission and `Refuse` is blocked.
fn lab_readiness_decision(
    readiness: &homeboy::core::parsed_command_preflight::LabReadinessSnapshot,
    refusal_action: Option<String>,
) -> CookAdmissionDecision {
    let remediation = readiness.remediation_commands.first().cloned();
    match AdmissionVerdict::for_lab_readiness(readiness) {
        AdmissionVerdict::Admit => CookAdmissionDecision::Admitted,
        AdmissionVerdict::Wait { reason } => CookAdmissionDecision::Indeterminate {
            reason: format!("queued for Lab admission ({reason})"),
            next_action: remediation.unwrap_or_else(|| "homeboy runner status".to_string()),
        },
        AdmissionVerdict::Refuse { reason } => CookAdmissionDecision::Blocked {
            reason,
            next_action: refusal_action.or(remediation),
        },
    }
}

fn admission_digest(value: impl AsRef<[u8]>) -> String {
    format!(
        "sha256:{}",
        homeboy_engine_primitives::content_hash::sha256_hex(value.as_ref())
    )
}

fn resolve_owned_cook_admission(
    cli: &Cli,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> homeboy::core::Result<crate::commands::agent_task::run::ResolvedCookLaunch> {
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
    }) = &cli.command
    else {
        return Err(Error::internal_unexpected(
            "unmaterialized admission called for a non-Cook command",
        ));
    };
    let mut args = *cook.clone();
    let repository = crate::commands::agent_task::run::prepare_cook_request(&mut args, provenance)?;
    let args =
        crate::commands::agent_task::run::resolve_cook_destination(args, repository.as_ref())?;
    // Run every check the replay worker will run, including model-override
    // confirmation, before any admission record is persisted (#15009). A
    // queued Lab admission has no TTY to prompt against, so a submission that
    // needs `--acknowledge-model-override` is refused here, named, at submit
    // time — not admitted only to fail the same deterministic check on every
    // bounded replay attempt for the next hour.
    crate::commands::agent_task::run::require_model_override_acknowledgement_for_cook(&args)?;
    Ok(crate::commands::agent_task::run::ResolvedCookLaunch { args, repository })
}

/// Persist references and request bindings without materializing the destination.
fn admit_unmaterialized_cook(
    cli: &Cli,
    launch: &crate::commands::agent_task::run::ResolvedCookLaunch,
    normalized_args: &[String],
    preflight: &homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult,
    output_file: Option<&str>,
) -> homeboy::core::Result<i32> {
    let resolved = &launch.args;
    if !resolved.no_progress {
        eprintln!("Cook: checking runner resource admission; waiting for eligibility");
    }
    crate::commands::agent_task::run::preflight_cook_source_history(
        resolved,
        launch.repository.as_ref(),
        false,
        Some(preflight),
    )?;
    let mut replay_args = normalized_args.to_vec();
    crate::commands::agent_task::run::rewrite_cook_identity_replay_argv(&mut replay_args, resolved);
    let cook_id = resolved.dispatch.run_id.clone().unwrap_or_else(new_cook_id);
    let readiness_state = cook_runner_readiness_label(preflight.lab_readiness.as_ref());
    let (state, reason) = unmaterialized_admission_state(preflight.lab_readiness.as_ref());
    let digest_json =
        |value: serde_json::Value| admission_digest(serde_json::to_vec(&value).unwrap_or_default());
    let current_notification = homeboy::core::notification_route::current();
    let request_ref = digest_json(serde_json::json!({
        "argv": &replay_args,
        "notification": current_notification,
    }));
    use homeboy::agents::agent_task_service::{acquire_cook_admission_key, CookAdmissionKeyClaim};
    let key_guard = match resolved.admission_key.as_deref() {
        Some(key) => match acquire_cook_admission_key(key, &cook_id)? {
            CookAdmissionKeyClaim::Available(guard) => Some(guard),
            CookAdmissionKeyClaim::InFlight(report) => {
                let report = serde_json::to_value(report)
                    .map_err(|error| Error::internal_json(error.to_string(), None))?;
                return Ok(super::output_runtime::emit_existing_cook(
                    report,
                    output_file,
                ));
            }
        },
        None => None,
    };
    let step_job = local_detach::bound_supervisor_job_id();
    let existing = agent_task_lifecycle::precheck_unmaterialized_cook_admission(
        &cook_id,
        &request_ref,
        step_job.as_deref(),
    )?;
    let notification = current_notification.as_ref().map(|route| {
        serde_json::json!({
            "transport": route.transport,
            "route_ref": admission_digest(&route.route),
        })
    });
    let mut staged_intent = if existing.is_none() {
        Some(stage_cook_admission_inputs(
            &replay_args,
            &cook_id,
            current_notification.as_ref(),
            resolved
                .prompt_snapshot
                .as_ref()
                .map(|snapshot| snapshot.content.as_str()),
        )?)
    } else {
        None
    };
    let caller_workspace =
        crate::commands::agent_task::run::existing_cook_caller_workspace(resolved)?;
    let binding = staged_intent.as_ref().map(|staged| serde_json::json!({
        "schema": "homeboy/unmaterialized-cook-binding/v1",
        "caller_workspace": caller_workspace,
        "request_ref": request_ref,
        "candidate_policy": resolved.candidate_completion,
        "placement": {
            "requested": preflight.placement.requested,
            "local_fallback": preflight.placement.fallback.local_allowed,
            "runner_ref": preflight.placement.runner.as_ref().map(|runner| &runner.runner_id),
            "resource_policy": preflight.resource_policy,
        },
        "source": {
            "repository": resolved.dispatch.repo.primary(),
            "repository_identity": resolved.repository_identity,
            "task_refs": resolved.dispatch.task_url.iter().collect::<Vec<_>>(),
        },
        "base": resolved.base,
        "base_resolution": resolved.base_resolution,
        "head": resolved.head,
        "worktree_ref": resolved.to_worktree,
        "task": {
            "goal_ref": resolved.goal.as_ref().map(|value| admission_digest(value)),
            "prompt_ref": crate::commands::agent_task::run::cook_prompt_ref(resolved),
            "task_count": resolved.dispatch.tasks.len().max(1),
        },
        "gates": {
            "public_count": resolved.gates.verify.len(),
            "private_count": resolved.gates.private_verify.len(),
            "binding": digest_json(serde_json::json!({
                "public": resolved.gates.verify,
                "private": resolved.gates.private_verify,
            })),
        },
        "provider_runtime_refs": {
            "backend": resolved.dispatch.backend,
            "selector": resolved.dispatch.selector,
            "model": resolved.dispatch.model,
            "required_capabilities": resolved.dispatch.required_capabilities,
            "secret_env_names": resolved.dispatch.secret_env,
            "provider_config_ref": resolved.dispatch.provider_config.as_ref().map(|value| admission_digest(value)),
            "runtime_generation": homeboy::core::build_identity::current().display,
        },
        "retry": {
            "max_attempts": resolved.max_attempts,
            "provider_executions": resolved.dispatch.core.attempts,
            "same_provider_retries": resolved.dispatch.core.same_provider_retries,
        },
        "publication": {
            "finalize": !resolved.no_finalize,
            "draft": resolved.draft_pr,
            "acceptance_required": resolved.require_acceptance,
        },
        "notification": notification,
        "admission_inputs": staged.intent.as_ref().expect("staged intent"),
        "input_publication": {
            "state": "staged",
            "staging_root": staged.staging_root.display().to_string(),
            "published_root": staged.published_root.display().to_string(),
        },
    }));
    let record = if let Some(existing) = existing {
        if existing
            .unmaterialized_admission()
            .is_some_and(|admission| {
                admission.state
                    == agent_task_lifecycle::UnmaterializedAdmissionState::PreparingInputs
            })
        {
            agent_task_lifecycle::recover_unmaterialized_cook_input_publication_in_store(
                &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
                &cook_id,
            )?
        } else {
            existing
        }
    } else {
        staged_intent
            .take()
            .expect("new admission snapshot")
            .retain_for_recovery();
        agent_task_lifecycle::prepare_unmaterialized_cook_admission_for_supervisor(
            &cook_id,
            binding.expect("new admission binding"),
            state,
            &reason,
            step_job.as_deref(),
        )?;
        agent_task_lifecycle::recover_unmaterialized_cook_input_publication_in_store(
            &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
            &cook_id,
        )?
    };
    if let Some(guard) = key_guard {
        guard.claim(&record.run_id)?;
    }
    report_unmaterialized_cook_admission(cli, &record, readiness_state, output_file)
}

/// Report a recorded unmaterialized Cook admission. The local controller
/// daemon schedules it, so the submitter starts that daemon first (#17506);
/// only a daemon that cannot be started is reported as the blocker, with its
/// start error and recovery (#16181). A `--wait` submission waits on the
/// scheduled work only when the daemon is up.
fn report_unmaterialized_cook_admission(
    cli: &Cli,
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    readiness_state: &str,
    output_file: Option<&str>,
) -> homeboy::core::Result<i32> {
    let cook_id = &record.run_id;
    let blocker = homeboy::agents::agent_task_service::ensure_scheduling_daemon();
    if !cli.detach_after_handoff() && blocker.is_none() {
        let _suspended = crate::runner::StagingIdentityScope::suspend();
        let (output, exit_code) =
            crate::commands::agent_task::status::wait_for_terminal_status(cook_id)?;
        let stdout = serde_json::to_string_pretty(&output).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize terminal Cook status".to_string()),
            )
        })?;
        if let Some(path) = output_file {
            write_output_file(path, &stdout)?;
        }
        println!("{stdout}");
        return Ok(exit_code);
    }
    let mut output = serde_json::json!({
        "schema": "homeboy/unmaterialized-cook-admission-result/v1",
        "status": homeboy::core::pending_admission::PENDING_RESOURCE_ADMISSION,
        "admission_state": record
            .unmaterialized_admission()
            .map(|admission| admission.state.as_str()),
        "cook_id": cook_id,
        "run_id": cook_id,
        "materialized": false,
        "runner_readiness": readiness_state,
        "commands": {
            "status": format!("homeboy agent-task status {cook_id}"),
            "watch": format!("homeboy agent-task status {cook_id} --watch"),
            "cancel": format!("homeboy agent-task cancel {cook_id}"),
            "resume": format!("homeboy agent-task recover {cook_id}"),
        },
        "scheduling": record.execution_scheduling(),
        "admission_wait": homeboy::agents::agent_task_service::cook_admission_wait(record),
    });
    if let Some(blocker) = blocker {
        output["waiting_for"] = blocker["waiting_for"].clone();
        output["blocker"] = blocker;
    }
    if let Some(reason) = homeboy::agents::agent_task_service::cook_controller_behind_wait(
        record,
        &output["admission_wait"],
    ) {
        output["waiting_for"] = serde_json::json!(reason);
    }
    let stdout = serde_json::to_string_pretty(&output).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize unmaterialized Cook admission".to_string()),
        )
    })?;
    if let Some(path) = output_file {
        write_output_file(path, &stdout)?;
    }
    println!("{stdout}");
    Ok(0)
}

const COOK_ADMISSION_INPUTS_SCHEMA: &str = "homeboy/cook-admission-inputs/v1";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CookAdmissionInputs {
    schema: String,
    cook_id: String,
    argv: Vec<String>,
    input_refs: Vec<CookAdmissionInputRef>,
    input_manifest: CookAdmissionInputRef,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CookAdmissionInputRef {
    kind: String,
    path: String,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    argv_token: Option<String>,
}

#[cfg(test)]
pub(crate) fn build_cook_admission_inputs(
    normalized_args: &[String],
    cook_id: &str,
    notification: Option<&homeboy::core::notification_route::NotificationRoute>,
) -> homeboy::core::Result<CookAdmissionInputs> {
    stage_cook_admission_inputs(normalized_args, cook_id, notification, None)?.publish()
}

struct StagedCookAdmissionInputs {
    intent: Option<CookAdmissionInputs>,
    staging_root: PathBuf,
    published_root: PathBuf,
    published: bool,
}

impl StagedCookAdmissionInputs {
    #[cfg(test)]
    fn publish(mut self) -> homeboy::core::Result<CookAdmissionInputs> {
        let published_parent = self.published_root.parent().ok_or_else(|| {
            Error::internal_unexpected("Cook replay publication root has no parent directory")
        })?;
        std::fs::create_dir_all(published_parent).map_err(|error| {
            Error::internal_io(
                error.to_string(),
                Some(published_parent.display().to_string()),
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(published_parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| {
                    Error::internal_io(
                        error.to_string(),
                        Some(published_parent.display().to_string()),
                    )
                })?;
        }
        if self.published_root.exists() {
            std::fs::remove_dir_all(&self.staging_root).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(self.staging_root.display().to_string()),
                )
            })?;
        } else {
            std::fs::rename(&self.staging_root, &self.published_root).map_err(|error| {
                Error::internal_io(
                    error.to_string(),
                    Some(format!(
                        "publish {} -> {}",
                        self.staging_root.display(),
                        self.published_root.display()
                    )),
                )
            })?;
        }
        self.published = true;
        Ok(self.intent.take().expect("staged replay intent"))
    }

    fn retain_for_recovery(mut self) {
        self.published = true;
    }
}

impl Drop for StagedCookAdmissionInputs {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_dir_all(&self.staging_root);
        }
    }
}

fn stage_cook_admission_inputs(
    normalized_args: &[String],
    cook_id: &str,
    notification: Option<&homeboy::core::notification_route::NotificationRoute>,
    stdin_prompt: Option<&str>,
) -> homeboy::core::Result<StagedCookAdmissionInputs> {
    let published_root = admission_inputs_storage_root(cook_id)?;
    let admission_dir = published_root.parent().ok_or_else(|| {
        Error::internal_unexpected("Cook replay input root has no parent directory")
    })?;
    let admissions_root = admission_dir.parent().ok_or_else(|| {
        Error::internal_unexpected("Cook replay admission directory has no parent")
    })?;
    std::fs::create_dir_all(admissions_root).map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some(admissions_root.display().to_string()),
        )
    })?;
    let cook_segment = admission_dir
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("cook");
    let root = admissions_root.join(format!(
        ".{cook_segment}-inputs-stage-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root)
        .map_err(|error| Error::internal_io(error.to_string(), Some(root.display().to_string())))?;
    let mut staged = StagedCookAdmissionInputs {
        intent: None,
        staging_root: root.clone(),
        published_root: published_root.clone(),
        published: false,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).map_err(
            |error| Error::internal_io(error.to_string(), Some(root.display().to_string())),
        )?;
    }
    let mut argv = Vec::with_capacity(normalized_args.len() + 2);
    let mut input_refs = Vec::new();
    let mut index = 0usize;
    let mut has_run_id = false;
    let mut has_notification_route = false;
    let mut has_notification_transport = false;
    // Only flags before the bare separator are Homeboy's own. Rewriting a
    // forwarded `--prompt` or `--verify` into a replay reference would corrupt
    // the argument the provider was asked to run (#11577).
    let owned = crate::command_capability::homeboy_owned_args(normalized_args).len();
    while index < owned {
        let arg = &normalized_args[index];
        if arg == "--notification-route" || arg.starts_with("--notification-route=") {
            has_notification_route = true;
        }
        if arg == "--notification-transport" || arg.starts_with("--notification-transport=") {
            has_notification_transport = true;
        }
        if arg == "--runner" {
            require_admission_value(normalized_args, index, arg)?;
            index += 2;
            continue;
        }
        if arg.starts_with("--runner=") {
            index += 1;
            continue;
        }
        if unsafe_inline_admission_flag(arg) {
            return Err(unsafe_inline_admission_error(arg));
        }
        if let Some((flag, value)) = arg.split_once('=') {
            if unsafe_inline_admission_flag(flag) {
                return Err(unsafe_inline_admission_error(flag));
            }
            if matches!(
                flag,
                "--prompt" | "--verify" | "--private-verify" | "--repro"
            ) {
                let (replacement_flag, reference) =
                    snapshot_admission_input(&root, flag, value, input_refs.len(), stdin_prompt)?;
                let replay_value = if replacement_flag == "--prompt" {
                    reference
                        .argv_token
                        .clone()
                        .expect("prompt replay input has an argv token")
                } else {
                    reference.path.clone()
                };
                argv.push(format!("{replacement_flag}={replay_value}"));
                input_refs.push(reference);
                index += 1;
                continue;
            }
            if admission_file_reference_flag(flag) {
                let (rendered, reference) =
                    canonical_admission_file_reference(&root, flag, value, input_refs.len())?;
                argv.push(format!("{flag}={rendered}"));
                input_refs.push(reference);
                index += 1;
                continue;
            }
            if admission_text_value_flag(flag) {
                let (token, reference) =
                    snapshot_admission_argv_value(&root, flag, value, input_refs.len())?;
                argv.push(format!("{flag}={token}"));
                input_refs.push(reference);
                index += 1;
                continue;
            }
        }
        if admission_text_value_flag(arg) {
            let value = require_admission_value(normalized_args, index, arg)?;
            let (token, reference) =
                snapshot_admission_argv_value(&root, arg, value, input_refs.len())?;
            argv.push(arg.clone());
            argv.push(token);
            input_refs.push(reference);
            index += 2;
            continue;
        }
        if matches!(
            arg.as_str(),
            "--prompt" | "--verify" | "--private-verify" | "--repro"
        ) {
            let value = require_admission_value(normalized_args, index, arg)?;
            let (replacement_flag, reference) =
                snapshot_admission_input(&root, arg, value, input_refs.len(), stdin_prompt)?;
            argv.push(replacement_flag.to_string());
            argv.push(if replacement_flag == "--prompt" {
                reference
                    .argv_token
                    .clone()
                    .expect("prompt replay input has an argv token")
            } else {
                reference.path.clone()
            });
            input_refs.push(reference);
            index += 2;
            continue;
        }
        if admission_file_reference_flag(arg) {
            let value = require_admission_value(normalized_args, index, arg)?;
            let (rendered, reference) =
                canonical_admission_file_reference(&root, arg, value, input_refs.len())?;
            argv.push(arg.clone());
            argv.push(rendered);
            input_refs.push(reference);
            index += 2;
            continue;
        }
        if arg == "--run-id" || arg.starts_with("--run-id=") {
            has_run_id = true;
        }
        let flag = if arg.starts_with('-') {
            arg.split('=').next().unwrap_or(arg)
        } else {
            argv.last()
                .filter(|previous| previous.starts_with('-'))
                .map_or("argv", String::as_str)
        };
        reject_inline_credentials(flag, arg)?;
        if homeboy::core::redaction::redact_string(arg) != *arg {
            return Err(unsafe_inline_admission_error(flag));
        }
        argv.push(arg.clone());
        index += 1;
    }
    if !input_refs
        .iter()
        .any(|reference| reference.kind == "client-context")
    {
        if let Some(context) =
            homeboy::agents::agent_task_dispatch_plan::capture_client_context_spec(None)?
        {
            let (token, reference) =
                persist_admission_client_context(&root, &context, input_refs.len())?;
            argv.extend(["--client-context".to_string(), token]);
            input_refs.push(reference);
        }
    }
    if !has_run_id {
        argv.push("--run-id".to_string());
        argv.push(cook_id.to_string());
    }
    if !has_notification_route {
        if let Some(notification) = notification {
            let (token, reference) = snapshot_admission_argv_value(
                &root,
                "--notification-route",
                &notification.route,
                input_refs.len(),
            )?;
            if !has_notification_transport {
                argv.extend([
                    "--notification-transport".to_string(),
                    notification.transport.clone(),
                ]);
            }
            argv.extend(["--notification-route".to_string(), token]);
            input_refs.push(reference);
        }
    }
    // Carry the forwarded tail through verbatim, separator included, so the
    // provider receives exactly what it was given. Secret and credential
    // rejection still applies: a secret is no less secret past the separator.
    for argument in &normalized_args[owned..] {
        reject_inline_credentials("provider argv", argument)?;
        if homeboy::core::redaction::redact_string(argument) != *argument {
            return Err(unsafe_inline_admission_error("provider argv"));
        }
        argv.push(argument.clone());
    }
    let staging_prefix = root.display().to_string();
    let published_prefix = published_root.display().to_string();
    for argument in &mut argv {
        *argument = argument.replace(&staging_prefix, &published_prefix);
    }
    for reference in &mut input_refs {
        reference.path = reference.path.replace(&staging_prefix, &published_prefix);
    }
    let manifest = serde_json::to_string(&input_refs).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize Cook replay input manifest".to_string()),
        )
    })?;
    let mut input_manifest =
        persist_admission_input(&root, "manifest", &manifest, input_refs.len(), None)?;
    input_manifest.path = input_manifest
        .path
        .replace(&staging_prefix, &published_prefix);
    staged.intent = Some(CookAdmissionInputs {
        schema: COOK_ADMISSION_INPUTS_SCHEMA.to_string(),
        cook_id: cook_id.to_string(),
        argv,
        input_refs,
        input_manifest,
    });
    // Complete durable staging before ownership can transfer to the source
    // transaction. Files are immutable and all live directly in this root.
    for entry in std::fs::read_dir(&root)
        .map_err(|error| Error::internal_io(error.to_string(), Some(root.display().to_string())))?
    {
        let path = entry
            .map_err(|error| Error::internal_io(error.to_string(), None))?
            .path();
        std::fs::File::open(&path)
            .and_then(|file| file.sync_all())
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(path.display().to_string()))
            })?;
    }
    for directory in [Some(root.as_path()), root.parent()].into_iter().flatten() {
        std::fs::File::open(directory)
            .and_then(|file| file.sync_all())
            .map_err(|error| {
                Error::internal_io(error.to_string(), Some(directory.display().to_string()))
            })?;
    }
    Ok(staged)
}

fn admission_inputs_storage_root(cook_id: &str) -> homeboy::core::Result<PathBuf> {
    Ok(homeboy::core::paths::homeboy_data()?
        .join("agent-task-cook-admissions")
        .join(homeboy::core::paths::sanitize_path_segment(cook_id))
        .join("inputs"))
}

fn require_admission_value<'a>(
    args: &'a [String],
    index: usize,
    flag: &str,
) -> homeboy::core::Result<&'a str> {
    args.get(index + 1).map(String::as_str).ok_or_else(|| {
        admission_input_error(
            flag,
            "<missing>",
            "bind replay input",
            "is not a replayable value",
        )
    })
}

fn unsafe_inline_admission_flag(flag: &str) -> bool {
    matches!(
        flag.split('=').next().unwrap_or(flag),
        "--runner-env" | "--lab-env-json" | "--resolved-provider-policy" | "--tasks"
    )
}

fn admission_input_error(
    flag: &str,
    token: impl std::fmt::Display,
    rule: &str,
    reason: &str,
) -> Error {
    let summary = format!("{flag}: `{token}` {reason} (rule: {rule})").replace(['\n', '\r'], " ");
    let mut error = Error::invalid_argument(flag, &summary);
    error.message = summary;
    error.details["rule"] = rule.into();
    error
}

fn unsafe_inline_admission_error(flag: &str) -> Error {
    admission_input_error(flag, "[redacted]", "replay input must not embed credentials", "is an unsafe inline value")
        .with_hint("Use --runner-secret-env/--secret-env names, --gate-env-from references, or @file provider/client configuration.")
}

fn safe_input_label(value: &str) -> String {
    value
        .chars()
        .take(160)
        .flat_map(char::escape_debug)
        .collect()
}

fn admission_file_reference_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--provider-config"
            | "--client-context"
            | "--verify-file"
            | "--private-verify-file"
            | "--repro-file"
    )
}

fn admission_text_value_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--task"
            | "--goal"
            | "--title"
            | "--commit-message"
            | "--command-policy-reason"
            | "--notification-route"
            | "--deny-command"
            | "--allow-command"
            | "--acceptance-authority"
            | "--acceptance-policy"
            | "--gate-toolchain-spec"
            | "--gate-toolchain"
            | "--gate-package-artifact"
            | "--gate-extension-input"
            | "--gate-input"
            | "--gate-env"
            | "--provider-evidence"
            | "--provider-argv"
    )
}

fn canonical_admission_file_reference(
    root: &Path,
    flag: &str,
    value: &str,
    index: usize,
) -> homeboy::core::Result<(String, CookAdmissionInputRef)> {
    let requires_at = matches!(flag, "--provider-config" | "--client-context");
    let path_value = if requires_at {
        value
            .strip_prefix('@')
            .ok_or_else(|| unsafe_inline_admission_error(flag))?
    } else {
        value
    };
    if path_value == "-" || path_value.starts_with("prompt:") {
        return Err(unsafe_inline_admission_error(flag));
    }
    let content = if requires_at {
        let content = std::fs::read_to_string(path_value).map_err(|error| {
            admission_input_error(
                flag,
                safe_input_label(path_value),
                "bind replay input",
                &format!("cannot be read: {error}"),
            )
        })?;
        reject_secret_bearing_admission_content(flag, &content, true)?;
        if flag == "--client-context" {
            let context = homeboy::agents::agent_task_dispatch_plan::capture_client_context_spec(
                Some(&content),
            )?
            .expect("explicit client context");
            return persist_admission_client_context(root, &context, index);
        }
        content
    } else {
        let content = crate::commands::agent_task::args::read_cook_gate_file(flag, path_value)?;
        reject_secret_bearing_admission_content(flag, &content, false)?;
        content
    };
    let reference =
        persist_admission_input(root, flag.trim_start_matches('-'), &content, index, None)?;
    let rendered = if requires_at {
        format!("@{}", reference.path)
    } else {
        reference.path.clone()
    };
    Ok((rendered, reference))
}

fn persist_admission_client_context(
    root: &Path,
    context: &str,
    index: usize,
) -> homeboy::core::Result<(String, CookAdmissionInputRef)> {
    reject_secret_bearing_admission_content("--client-context", context, true)?;
    let reference = persist_admission_input(root, "client-context", context, index, None)?;
    Ok((format!("@{}", reference.path), reference))
}

fn snapshot_admission_input(
    root: &Path,
    flag: &str,
    value: &str,
    index: usize,
    stdin_prompt: Option<&str>,
) -> homeboy::core::Result<(&'static str, CookAdmissionInputRef)> {
    let (replacement, kind, content) = match flag {
        "--prompt" => (
            "--prompt",
            "prompt",
            match stdin_prompt.filter(|_| value.trim() == "-") {
                Some(content) => content.to_string(),
                None => homeboy::agents::agent_task_prompts::read_prompt_input(value).map_err(
                    |error| {
                        admission_input_error(
                            flag,
                            safe_input_label(value),
                            "bind replay input",
                            &error.message,
                        )
                    },
                )?,
            },
        ),
        "--verify" => ("--verify-file", "verify", value.to_string()),
        "--private-verify" => ("--private-verify-file", "private-verify", value.to_string()),
        "--repro" => ("--repro-file", "repro", value.to_string()),
        _ => unreachable!("snapshot input flag is closed"),
    };
    if flag != "--prompt" {
        reject_secret_bearing_admission_content(flag, &content, false)?;
    }
    let argv_token = (flag == "--prompt").then(|| {
        format!(
            "homeboy-admission-ref:{index}:{}",
            admission_digest(content.as_bytes()).trim_start_matches("sha256:")
        )
    });
    let reference = persist_admission_input(root, kind, &content, index, argv_token)?;
    Ok((replacement, reference))
}

fn snapshot_admission_argv_value(
    root: &Path,
    flag: &str,
    value: &str,
    index: usize,
) -> homeboy::core::Result<(String, CookAdmissionInputRef)> {
    reject_secret_bearing_admission_content(flag, value, false)?;
    let sha256 = admission_digest(value.as_bytes());
    let token = format!(
        "homeboy-admission-ref:{index}:{}",
        sha256.trim_start_matches("sha256:")
    );
    let reference = persist_admission_input(
        root,
        flag.trim_start_matches('-'),
        value,
        index,
        Some(token.clone()),
    )?;
    Ok((token, reference))
}

fn reject_secret_bearing_admission_content(
    flag: &str,
    content: &str,
    require_json: bool,
) -> homeboy::core::Result<()> {
    if matches!(
        flag,
        "--goal" | "--title" | "--task" | "--commit-message" | "--command-policy-reason"
    ) {
        reject_inline_credentials(flag, content)?;
        return reject_high_entropy_value(flag, content);
    }
    reject_inline_credentials(flag, content)?;
    let policy = RedactionPolicy::default();
    let parsed = serde_json::from_str::<serde_json::Value>(content);
    if require_json && parsed.is_err() {
        return Err(admission_input_error(
            flag,
            "<file contents>",
            "JSON replay input",
            "is not valid JSON",
        ));
    }
    if let Ok(value) = parsed {
        if admission_json_contains_inline_secret(&value, &policy) {
            return Err(unsafe_inline_admission_error(flag));
        }
    } else if policy.redact_string(content) != content {
        return Err(unsafe_inline_admission_error(flag));
    }
    Ok(())
}

fn admission_json_contains_inline_secret(
    value: &serde_json::Value,
    policy: &RedactionPolicy,
) -> bool {
    match value {
        serde_json::Value::Object(object) => object.iter().any(|(key, value)| {
            let normalized = key.to_ascii_lowercase().replace('-', "_");
            let configured_reference = normalized == "secret_env"
                || normalized.ends_with("_env")
                || normalized.ends_with("_ref")
                || normalized.ends_with("_refs");
            ((policy.is_sensitive_key(key) || policy.is_sensitive_header(key))
                && !configured_reference
                && !value.is_null())
                || admission_json_contains_inline_secret(value, policy)
        }),
        serde_json::Value::Array(values) => values
            .iter()
            .any(|value| admission_json_contains_inline_secret(value, policy)),
        serde_json::Value::String(value) => policy.redact_env_value(value) != *value,
        _ => false,
    }
}

fn persist_admission_input(
    root: &Path,
    kind: &str,
    content: &str,
    index: usize,
    argv_token: Option<String>,
) -> homeboy::core::Result<CookAdmissionInputRef> {
    let sha256 = admission_digest(content.as_bytes());
    let safe_kind = kind
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' {
                character
            } else {
                '-'
            }
        })
        .collect::<String>();
    let path = root.join(format!(
        "{index}-{safe_kind}-{}.txt",
        sha256.trim_start_matches("sha256:")
    ));
    if path.exists() {
        let existing = std::fs::read_to_string(&path).map_err(|error| {
            Error::internal_io(error.to_string(), Some(path.display().to_string()))
        })?;
        if existing != content {
            return Err(Error::validation_invalid_argument(
                "cook_admission.admission_inputs",
                "immutable replay input digest collision",
                Some(path.display().to_string()),
                None,
            ));
        }
    } else {
        homeboy_engine_primitives::local_files::write_file_owner_only(
            &path,
            &content,
            "persist Cook replay input",
        )?;
    }
    Ok(CookAdmissionInputRef {
        kind: kind.to_string(),
        path: path.display().to_string(),
        sha256,
        argv_token,
    })
}

fn credential_bearing_url(value: &str) -> bool {
    let Some((_, remainder)) = value.split_once("://") else {
        return false;
    };
    let authority = remainder.split(['/', '?', '#']).next().unwrap_or_default();
    let credential_query = value
        .split_once('?')
        .map(|(_, query)| query.split('#').next().unwrap_or(query))
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter_map(|pair| pair.split_once('=').map(|(key, _)| key))
        .any(|key| {
            matches!(
                key.to_ascii_lowercase().as_str(),
                "token" | "secret" | "password" | "authorization" | "auth" | "api_key" | "apikey"
            )
        });
    authority.contains('@') || credential_query
}

// Admission recognizes credentials in prose without interpreting key/value
// pairs. Structured replay inputs still use the stricter redaction policy.
fn reject_inline_credentials(flag: &str, content: &str) -> homeboy::core::Result<()> {
    use std::sync::LazyLock;
    static SHAPES: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"\b(?:(?P<github>(?:gh[pousr]_|github_pat_)[\w-]+)",
            r"|(?P<openai>sk-[A-Za-z0-9_-]{12,})",
            r"|(?P<slack>xox[baprs]-[A-Za-z0-9-]+)",
            r"|(?P<aws>(?:AKIA|ASIA)[A-Z0-9]{16})",
            r"|(?i:Bearer)[ \t]+(?P<bearer>[A-Za-z0-9_~+/.=-]{8,}))"
        ))
        .expect("valid credential regex")
    });
    if let Some(captures) = SHAPES.captures(content) {
        for (name, label, prefix) in [
            ("github", "is a GitHub token", 7),
            ("openai", "is an API token", 3),
            ("slack", "is a Slack token", 5),
            ("aws", "is an AWS access key", 4),
            ("bearer", "is a Bearer token", 0),
        ] {
            if let Some(token) = captures.name(name) {
                // Keep at least one character private regardless of match length.
                let prefix = prefix.min(token.as_str().chars().count() - 1);
                let preview: String = token.as_str().chars().take(prefix).collect();
                return Err(admission_input_error(
                    flag,
                    format!("{preview}…"),
                    "inline credential",
                    label,
                ));
            }
        }
    }
    for word in
        content.split(|ch: char| ch.is_whitespace() || matches!(ch, '\'' | '"' | '`' | '<' | '>'))
    {
        if credential_bearing_url(word) {
            return Err(admission_input_error(
                flag,
                "<redacted URL>",
                "inline credential",
                "is a credential-bearing URL",
            ));
        }
    }
    Ok(())
}

fn reject_high_entropy_value(flag: &str, content: &str) -> homeboy::core::Result<()> {
    for word in
        content.split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '-' | '+'))
    {
        if word.len() < 32
            || !word.bytes().any(|ch| ch.is_ascii_digit())
            || !word.bytes().any(|ch| ch.is_ascii_alphabetic())
        {
            continue;
        }
        let mut counts = [0u32; 128];
        for byte in word.bytes() {
            counts[byte as usize] += 1;
        }
        let entropy: f64 = counts
            .into_iter()
            .filter(|count| *count != 0)
            .map(|count| {
                let frequency = f64::from(count) / word.len() as f64;
                -frequency * frequency.log2()
            })
            .sum();
        if entropy >= 4.2 {
            return Err(admission_input_error(
                flag,
                "<redacted value>",
                "inline credential",
                "is a long high-entropy value",
            ));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct TerminalCookWorkHandler;

const TERMINAL_COOK_WORK_TYPE: &str = "agent-task-cook-terminal-continuation";
const TERMINAL_COOK_JOB_VERSION: u32 = 1;

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct TerminalCookJobRequest {
    schema: String,
    cook_id: String,
    run_id: String,
    #[serde(default)]
    generation: u64,
    /// Checkpoint-only: the worker process consuming this continuation. A
    /// daemon restart re-adopts it by kernel identity instead of losing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker: Option<TerminalCookWorker>,
    /// Checkpoint-only: workers that exited without publishing an outcome.
    #[serde(default, skip_serializing_if = "is_zero")]
    interrupted_workers: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// One spawned continuation worker: its exact process instance and the file
/// it publishes its outcome to before exiting.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct TerminalCookWorker {
    pid: u32,
    start_identity: homeboy::core::process::ProcessStartIdentity,
    outcome_path: PathBuf,
}

/// What a worker reports back to its supervising work job.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum TerminalCookWorkerOutcome {
    Complete {
        result: serde_json::Value,
    },
    Continue {
        wait_ms: u64,
    },
    Failed {
        /// Stable `ErrorCode` string, so the daemon re-raises the same class.
        code: String,
        message: String,
        details: serde_json::Value,
    },
}

const TERMINAL_COOK_WORKER_SCHEMA: &str = "homeboy/terminal-cook-continuation-worker/v1";
/// Poll interval while a worker runs. Short enough that a finished pass is
/// settled promptly, long enough to be negligible daemon load.
const TERMINAL_COOK_WORKER_POLL: Duration = Duration::from_secs(1);
/// A worker that repeatedly dies before publishing an outcome is a fault, not
/// recoverable work; fail the job rather than respawn forever.
const TERMINAL_COOK_MAX_INTERRUPTED_WORKERS: u32 = 3;

/// Submission key and active fence for one continuation job. Each retry
/// generation is a fresh durable job, fenced against other generations of the
/// same attempt. The fence is per attempt: attempt N+1's continuation must
/// never wait on attempt N's still-running job, and each attempt's claim on its
/// own lifecycle row already serializes consumers of that attempt.
fn terminal_cook_job_idempotency_keys(
    cook_id: &str,
    run_id: &str,
    generation: u64,
) -> (String, String) {
    (
        format!("terminal-cook:{cook_id}:{run_id}:generation-{generation}"),
        format!("terminal-cook:{cook_id}:{run_id}"),
    )
}

fn parse_terminal_cook_job(
    request: &serde_json::Value,
) -> homeboy::core::Result<TerminalCookJobRequest> {
    let parsed: TerminalCookJobRequest =
        serde_json::from_value(request.clone()).map_err(|error| {
            Error::validation_invalid_argument(
                "terminal_cook_continuation",
                format!("invalid terminal Cook continuation request: {error}"),
                None,
                None,
            )
        })?;
    if parsed.schema != "homeboy/terminal-cook-continuation-request/v1"
        || parsed.cook_id.trim().is_empty()
        || parsed.run_id.trim().is_empty()
    {
        return Err(Error::validation_invalid_argument(
            "terminal_cook_continuation",
            "terminal Cook continuation request has an invalid schema or identity",
            None,
            None,
        ));
    }
    Ok(parsed)
}

impl crate::agents::agent_task_service::WorkJobHandler for TerminalCookWorkHandler {
    fn work_type(&self) -> &'static str {
        TERMINAL_COOK_WORK_TYPE
    }

    fn version(&self) -> u32 {
        TERMINAL_COOK_JOB_VERSION
    }

    fn linked_durable_run_id(&self, request: &serde_json::Value) -> Option<String> {
        parse_terminal_cook_job(request)
            .ok()
            .map(|request| request.run_id)
    }

    fn public_request(
        &self,
        request: &serde_json::Value,
    ) -> homeboy::core::Result<serde_json::Value> {
        let request = parse_terminal_cook_job(request)?;
        Ok(serde_json::json!({ "cook_id": request.cook_id, "run_id": request.run_id }))
    }

    fn public_progress(
        &self,
        progress: &serde_json::Value,
    ) -> homeboy::core::Result<serde_json::Value> {
        Ok(progress.clone())
    }

    fn public_result(
        &self,
        result: &serde_json::Value,
    ) -> homeboy::core::Result<serde_json::Value> {
        Ok(result.clone())
    }

    fn validate_secret_references(&self, request: &serde_json::Value) -> homeboy::core::Result<()> {
        parse_terminal_cook_job(request).map(|_| ())
    }

    fn prepare(&self, request: serde_json::Value) -> homeboy::core::Result<serde_json::Value> {
        let mut request = parse_terminal_cook_job(&request)?;
        // Worker custody is established by `advance`, never admitted inline.
        request.worker = None;
        request.interrupted_workers = 0;
        serde_json::to_value(request).map_err(|error| Error::internal_json(error.to_string(), None))
    }

    fn execution_owner(
        &self,
        state: &serde_json::Value,
    ) -> homeboy::core::Result<
        homeboy::core::daemon::controller_job_driver::ControllerJobExecutionOwner,
    > {
        use homeboy::core::daemon::controller_job_driver::ControllerJobExecutionOwner;
        // Before a worker is recorded no process exists. A worker spawned but
        // not yet checkpointed holds the durable claim, which `advance`
        // observes instead of spawning a second consumer.
        Ok(match parse_terminal_cook_job(state)?.worker {
            Some(worker) => {
                ControllerJobExecutionOwner::supervised(worker.pid, worker.start_identity)
            }
            None => ControllerJobExecutionOwner::None,
        })
    }

    fn initial_progress(
        &self,
        checkpoint: &serde_json::Value,
    ) -> homeboy::core::Result<serde_json::Value> {
        let request = parse_terminal_cook_job(checkpoint)?;
        Ok(serde_json::json!({
            "phase": "terminal_continuation",
            "cook_id": request.cook_id,
            "run_id": request.run_id,
        }))
    }

    fn terminal_result(
        &self,
        _checkpoint: &serde_json::Value,
    ) -> homeboy::core::Result<Option<serde_json::Value>> {
        Ok(None)
    }

    fn advance(
        &self,
        checkpoint: serde_json::Value,
        _invocation: crate::agents::agent_task_service::WorkJobInvocation,
    ) -> homeboy::core::Result<crate::agents::agent_task_service::WorkJobStep> {
        let progress = self.initial_progress(&checkpoint)?;
        let request = parse_terminal_cook_job(&checkpoint)?;
        let outcome = supervise_terminal_cook_worker(request.clone(), progress);
        if let Err(error) = &outcome {
            let worker_log_tail = error.details.get("worker_log_tail").cloned().or_else(|| {
                request.worker.as_ref().and_then(|worker| worker.outcome_path.parent())
                    .and_then(|dir| crate::agents::agent_task_provider::structured_error::read_runtime_stream_tail(&dir.join("worker.log")))
                    .map(|tail| serde_json::Value::String(tail.redacted))
            });
            let diagnostic = homeboy::core::redaction::RedactionPolicy::default().redact_json(
                &serde_json::json!({
                    "code": error.code.as_str(),
                    "message": error.message,
                    "details": error.details,
                    "worker_log_tail": worker_log_tail,
                    "phase": "terminal_continuation",
                    "deepest_cause": crate::agents::agent_task_service::terminal_continuation_declared_cause(error),
                }),
            );
            // Recording is diagnostic evidence; it must never replace the
            // worker's own failure as the step outcome.
            if let Err(record_error) =
                agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().and_then(
                    |store| {
                        crate::agents::agent_task_lifecycle::record_cook_controller_failure_in_store(
                            &store,
                            &request.run_id,
                            &diagnostic,
                        )
                    },
                )
            {
                homeboy::log_status!(
                    "agent-task",
                    "could not record terminal continuation failure for {}: {}",
                    request.run_id,
                    record_error.message
                );
            }
        }
        outcome
    }

    fn cancelled(
        &self,
        _checkpoint: serde_json::Value,
    ) -> homeboy::core::Result<serde_json::Value> {
        Ok(serde_json::json!({ "claimed": false, "cancelled": true }))
    }

    fn cancel(&self, _checkpoint: &serde_json::Value) -> homeboy::core::Result<()> {
        Ok(())
    }
}

/// Advance one terminal continuation by supervising a worker process.
///
/// The Cook pass runs in its own `homeboy` process, never on a daemon thread:
/// a daemon restart re-adopts the live worker by kernel identity, and a worker
/// that died is re-run, its dead `owner_pid` claim making it reclaimable.
fn supervise_terminal_cook_worker(
    mut request: TerminalCookJobRequest,
    progress: serde_json::Value,
) -> homeboy::core::Result<crate::agents::agent_task_service::WorkJobStep> {
    use crate::agents::agent_task_provider::structured_error::read_runtime_stream_tail;
    use crate::agents::agent_task_service::WorkJobStep;
    use homeboy::core::process::ProcessIdentityState;

    let to_checkpoint = |request: &TerminalCookJobRequest| {
        serde_json::to_value(request).map_err(|error| Error::internal_json(error.to_string(), None))
    };
    if let Some(worker) = request.worker.clone() {
        match homeboy::core::process::process_identity_state_with_start_identity(
            worker.pid,
            None,
            Some(&worker.start_identity),
        ) {
            ProcessIdentityState::Live | ProcessIdentityState::Unverifiable => {
                let mut progress = progress;
                if let Ok(record) = agent_task_lifecycle::exact_record(&request.run_id) {
                    if let Some(live) = agent_task_lifecycle::cook_live_phase(&record) {
                        progress = crate::agents::agent_task_service::terminal_cook_worker_progress(
                            progress, &live,
                        );
                    }
                }
                return Ok(WorkJobStep::Continue {
                    checkpoint: to_checkpoint(&request)?,
                    progress,
                    wait: TERMINAL_COOK_WORKER_POLL,
                });
            }
            ProcessIdentityState::Dead | ProcessIdentityState::IdentityMismatch => {}
        }
        request.worker = None;
        let mut outcome = read_terminal_cook_worker_outcome(&worker.outcome_path);
        if let (Some(outcome), Some(dir)) = (&mut outcome, worker.outcome_path.parent()) {
            if let TerminalCookWorkerOutcome::Failed { details, .. } = outcome {
                if let Some(tail) = read_runtime_stream_tail(&dir.join("worker.log")) {
                    if !details.is_object() {
                        *details = serde_json::json!({ "worker_details": details });
                    }
                    details["worker_log_tail"] = tail.redacted.into();
                }
            }
            let _ = std::fs::remove_dir_all(dir);
        }
        match outcome {
            Some(TerminalCookWorkerOutcome::Complete { result }) => {
                return Ok(WorkJobStep::Complete(result));
            }
            Some(TerminalCookWorkerOutcome::Failed {
                code,
                message,
                details,
            }) => {
                let code = homeboy::core::error::ErrorCode::from_str(&code)
                    .unwrap_or(homeboy::core::error::ErrorCode::InternalUnexpected);
                return Err(Error::new(code, message, details));
            }
            Some(TerminalCookWorkerOutcome::Continue { wait_ms }) => {
                return Ok(WorkJobStep::Continue {
                    checkpoint: to_checkpoint(&request)?,
                    progress,
                    wait: Duration::from_millis(wait_ms),
                });
            }
            None => {
                request.interrupted_workers += 1;
                if request.interrupted_workers > TERMINAL_COOK_MAX_INTERRUPTED_WORKERS
                    && !agent_task_lifecycle::exact_record(&request.run_id)
                        .is_ok_and(|record| record.cook_continuation_cancellation().is_some())
                {
                    return Err(Error::internal_unexpected(format!(
                        "terminal Cook continuation worker exited without an outcome {} times",
                        request.interrupted_workers
                    )));
                }
            }
        }
    }

    let store = crate::agents::agent_task_service::CookRecipeStore::from_current_data_root()?;
    match crate::agents::agent_task_service::terminal_cook_supervision_step(
        &store,
        &request.cook_id,
        &request.run_id,
    )? {
        Some(WorkJobStep::Complete(result)) => return Ok(WorkJobStep::Complete(result)),
        Some(WorkJobStep::Continue { wait, progress, .. }) => {
            return Ok(WorkJobStep::Continue {
                checkpoint: to_checkpoint(&request)?,
                progress,
                wait,
            })
        }
        None => {}
    }
    request.worker = Some(spawn_terminal_cook_worker(&request)?);
    Ok(WorkJobStep::Continue {
        checkpoint: to_checkpoint(&request)?,
        progress,
        wait: TERMINAL_COOK_WORKER_POLL,
    })
}

fn read_terminal_cook_worker_outcome(path: &Path) -> Option<TerminalCookWorkerOutcome> {
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (value["schema"] == TERMINAL_COOK_WORKER_SCHEMA)
        .then(|| serde_json::from_value(value["outcome"].clone()).ok())
        .flatten()
}

fn spawn_terminal_cook_worker(
    request: &TerminalCookJobRequest,
) -> homeboy::core::Result<TerminalCookWorker> {
    let dir = homeboy::core::paths::artifact_root()?
        .join("terminal-continuations")
        .join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&dir)
        .map_err(|error| Error::internal_io(error.to_string(), Some(dir.display().to_string())))?;
    let log_path = dir.join("worker.log");
    let log = std::fs::File::create(&log_path).map_err(|error| {
        Error::internal_io(error.to_string(), Some(log_path.display().to_string()))
    })?;
    let log_err = log.try_clone().map_err(|error| {
        Error::internal_io(error.to_string(), Some(log_path.display().to_string()))
    })?;
    let outcome_path = dir.join("outcome.json");
    let request_json = serde_json::json!({
        "schema": "homeboy/terminal-cook-continuation-request/v1",
        "cook_id": request.cook_id,
        "run_id": request.run_id,
        "generation": request.generation,
    })
    .to_string();
    let exe = homeboy::core::daemon::launchable_executable().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("resolve current executable".to_string()),
        )
    })?;
    let mut command = std::process::Command::new(exe);
    command
        .args(["agent-task", "terminal-continuation-worker", "--request"])
        .arg(&request_json)
        .arg("--outcome")
        .arg(&outcome_path)
        // The caller's temp root belongs to the caller and is reclaimed when
        // it ends; the detached worker outlives it and allocates its own
        // (#20937).
        .env_remove("TMPDIR")
        .env_remove("TMP")
        .env_remove("TEMP")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    // The worker leads its own session so a daemon restart leaves it running.
    homeboy::core::process::detach_from_caller_session(&mut command);
    let mut process = command.spawn().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("spawn terminal Cook continuation worker".to_string()),
        )
    })?;
    let pid = process.id();
    // Capture the start identity while the child is still unreaped.
    let start_identity = match homeboy::core::process::process_start_identity(pid) {
        Ok(Some(identity)) => identity,
        other => {
            let _ = homeboy::core::process::terminate_process_tree(
                pid,
                homeboy::core::process::PROCESS_TREE_SIGTERM_GRACE,
            );
            let _ = process.wait();
            return Err(Error::internal_unexpected(format!(
                "terminal Cook continuation worker start identity is unavailable: {other:?}"
            )));
        }
    };
    // Reap in the background so a finished worker does not linger as a
    // zombie, which would still read as live to the identity check.
    std::thread::spawn(move || {
        let _ = process.wait();
    });
    Ok(TerminalCookWorker {
        pid,
        start_identity,
        outcome_path,
    })
}

/// Entry point of `homeboy agent-task terminal-continuation-worker`: run one
/// continuation pass and publish its outcome for the supervising work job.
///
/// The returned payload carries a failed pass's typed cause under `failure`,
/// so the worker's own log names it rather than "exited 1 without reporting a
/// failure cause".
pub(crate) fn run_terminal_cook_worker(
    request: &str,
    outcome_path: &Path,
) -> homeboy::core::Result<(serde_json::Value, i32)> {
    use crate::agents::agent_task_service::WorkJobStep;

    // Own the temp root this worker and its children use, pinned to this
    // process, so no other process's exit can reclaim it mid-pass (#20937).
    let temp_root = homeboy::core::engine::temp::RuntimeTempOwner::allocate(
        "terminal-continuation",
        "terminal-continuation-worker",
    )?;
    for (name, value) in temp_root.child_env_vars() {
        std::env::set_var(name, value);
    }
    let request = parse_terminal_cook_job(&serde_json::from_str(request).map_err(|error| {
        Error::validation_invalid_argument(
            "terminal_cook_continuation",
            format!("invalid terminal Cook continuation request: {error}"),
            None,
            None,
        )
    })?)?;
    // SIGTERM cancels the in-flight gate job, launches no further gate and
    // lets the pass settle and exit instead of being ignored (#19844).
    let pass = homeboy::core::foreground_wait::with_foreground_wait(Default::default(), || {
        homeboy::core::foreground_wait::observe_signals();
        run_terminal_cook_continuation(&request, serde_json::Value::Null, serde_json::Value::Null)
    });
    let (outcome, exit_code) = match pass {
        Ok(WorkJobStep::Complete(result)) => (TerminalCookWorkerOutcome::Complete { result }, 0),
        Ok(WorkJobStep::Continue { wait, .. }) => (
            TerminalCookWorkerOutcome::Continue {
                wait_ms: wait.as_millis() as u64,
            },
            0,
        ),
        Err(error) => (
            TerminalCookWorkerOutcome::Failed {
                code: error.code.as_str().to_string(),
                message: error.message,
                details: error.details,
            },
            1,
        ),
    };
    let mut body = serde_json::json!({ "schema": TERMINAL_COOK_WORKER_SCHEMA, "outcome": outcome });
    // Publish atomically: a partially written outcome must read as absent.
    let staging = outcome_path.with_extension("json.tmp");
    std::fs::write(&staging, serde_json::to_vec(&body).unwrap_or_default())
        .and_then(|()| std::fs::rename(&staging, outcome_path))
        .map_err(|error| {
            Error::internal_io(error.to_string(), Some(outcome_path.display().to_string()))
        })?;
    if let TerminalCookWorkerOutcome::Failed {
        code,
        message,
        details,
    } = &outcome
    {
        body["failure"] = serde_json::json!({
            "code": code,
            "message": message,
            "details": details,
        });
    }
    Ok((body, exit_code))
}

fn run_terminal_cook_continuation(
    request: &TerminalCookJobRequest,
    checkpoint: serde_json::Value,
    progress: serde_json::Value,
) -> homeboy::core::Result<crate::agents::agent_task_service::WorkJobStep> {
    let store = crate::agents::agent_task_service::CookRecipeStore::from_current_data_root()?;
    crate::agents::agent_task_service::run_terminal_cook_continuation(
        &store,
        &request.cook_id,
        &request.run_id,
        &reconstruct_cook_attempt_dispatcher,
        |cook_id, run_id| {
            let mut pass_failure = None;
            let executor = Arc::new(
                crate::agents::agent_task_provider::ExtensionProviderAgentTaskExecutor::discover(),
            );
            crate::agents::agent_task_service::CookService::advance(
                cook_id,
                run_id,
                &reconstruct_cook_attempt_dispatcher,
                crate::agents::agent_task_service::CookRuntime::production(
                    executor,
                    &store,
                    &agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?,
                )
                .replay_keeping_recorded_transport(),
            )
            .map(|result| {
                if result.exit_code != 0 {
                    pass_failure = serde_json::to_value(&result.value).ok().and_then(|report| {
                        crate::commands::utils::response::nested_report_failure(
                            result.exit_code,
                            &report,
                        )
                    });
                }
                (
                    result.exit_code,
                    result.value.disposition,
                    pass_failure.take(),
                )
            })
        },
        checkpoint,
        progress,
    )
}

fn terminal_cook_work_submission(
    request: &serde_json::Value,
) -> homeboy::core::Result<serde_json::Value> {
    let parsed = parse_terminal_cook_job(request)?;
    let (key, active_key) =
        terminal_cook_job_idempotency_keys(&parsed.cook_id, &parsed.run_id, parsed.generation);
    let mut submission = crate::agents::agent_task_service::work_job_submission(
        &TerminalCookWorkHandler,
        key,
        request.clone(),
    )?;
    submission["active_idempotency_key"] = serde_json::json!(active_key);
    Ok(submission)
}

fn schedule_terminal_cook_continuation(
    request: &serde_json::Value,
) -> homeboy::core::Result<WorkIntentReceipt> {
    schedule_terminal_cook_continuation_with(request, |submission| {
        let client = homeboy::core::daemon::LocalControllerJobClient::connect_current_build()?;
        Ok(client.submit(submission)?.id.to_string())
    })
}

/// Submit one terminal continuation unless durable state already superseded
/// it (#18151). Both the work-intent outbox and the terminal projection path
/// schedule through here, so a superseded generation is acknowledged instead
/// of colliding with the attempt's active fence, which a job for another
/// generation of the same attempt holds under a different request body.
fn schedule_terminal_cook_continuation_with(
    request: &serde_json::Value,
    submit: impl FnOnce(serde_json::Value) -> homeboy::core::Result<String>,
) -> homeboy::core::Result<WorkIntentReceipt> {
    let parsed = parse_terminal_cook_job(request)?;
    let store = crate::agents::agent_task_service::CookRecipeStore::from_current_data_root()?;
    if store.terminal_continuation_superseded(&parsed.run_id, parsed.generation) {
        return Ok(WorkIntentReceipt::superseded(serde_json::Map::from_iter([
            ("cook_id".into(), parsed.cook_id.into()),
            ("run_id".into(), parsed.run_id.into()),
            ("generation".into(), parsed.generation.into()),
        ])));
    }
    WorkIntentReceipt::scheduled(submit(terminal_cook_work_submission(request)?)?)
}

pub(crate) fn register_execution_orchestration() {
    crate::agents::agent_task_service::register_execution_step_hooks();
    crate::agents::agent_task_service::register_cook_feedback_work();
    crate::agents::agent_task_service::register_execution_step_runner_target(Arc::new(
        homeboy::runner::lab_runner_wait_target,
    ));
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    REGISTERED.get_or_init(|| {
        crate::commands::agent_task::landing::work::register();
        crate::agents::agent_task_service::register_terminal_cook_scheduler(Arc::new(
            schedule_terminal_cook_continuation,
        ));
        crate::agents::agent_task_service::register_work_job_handler(Arc::new(
            TerminalCookWorkHandler,
        ))
        .expect("register terminal Cook continuation work handler");
        homeboy::core::daemon::orchestration::register_work_intent_scheduler(
            "terminal-cook-continuation",
            1,
            Arc::new(schedule_terminal_cook_continuation),
        )
        .expect("register terminal Cook work intent scheduler");
    });
}

/// Refusal for an admitted Cook whose execution step found no eligible
/// runner. A busy Lab (pressure, capacity) or a configured runner that is down
/// (disconnected, stale daemon) is a wait, not a failure: the refusal names the
/// runner to wait on, so the step waits in the daemon queue and spends no
/// recovery budget (#18058, #18549). Agents owns the durable wait disposition;
/// any other unpinned selection failure remains a genuine recovery failure.
fn unmaterialized_selection_refusal(
    reason: String,
    pinned: Option<String>,
    wait_target: impl FnOnce() -> Option<String>,
) -> Error {
    let wait_target = pinned.or_else(|| {
        homeboy::core::substrate_wait::admitted_work_waits_through(&reason)
            .then(wait_target)
            .flatten()
    });
    let mut error = Error::validation_invalid_argument("runner", reason, None, None);
    error.retryable = Some(true);
    if let Some(runner) = wait_target {
        error.details["execution_step_disposition"] = serde_json::json!("runner_ineligible");
        error.details["runner_eligible"] = serde_json::json!(runner);
    }
    error
}

/// Parsing and Lab transport adapter for an agents-authorized exact admission.
/// The agents executor has already checked the fence and input manifest. The
/// recorded request keeps its own handoff mode: a detached Cook ends this step
/// at durable runner handoff and the controller job owns terminal projection.
pub(crate) fn execute_admitted_cook_arguments(
    argv: Vec<String>,
    runner: Option<String>,
) -> homeboy::core::Result<(serde_json::Value, i32)> {
    let mut timer = homeboy_engine_primitives::phase_timing::PhaseTimer::current();
    let mut cli = timer.time("cook.startup.parse_arguments", || {
        Cli::try_parse_from(&argv).map_err(|error| {
            Error::validation_invalid_argument(
                "execution_intent.argv",
                error.to_string(),
                None,
                None,
            )
        })
    })?;
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
    }) = &mut cli.command
    else {
        return Err(Error::validation_invalid_argument(
            "execution_intent.argv",
            "admission requires Cook arguments",
            None,
            None,
        ));
    };
    cook.gates.skip_deps_hydration = cli.skip_deps_hydration;
    let _identities = crate::runner::StagingIdentityScope::enter();
    let selected_runner = timer.time("cook.startup.runner_selection", || {
        if cli.placement == homeboy::cli_surface::Placement::Local {
            return Ok(None);
        }
        let runner_ref = cli.runner.as_deref().or(runner.as_deref());
        let required = cook
            .dispatch
            .required_capabilities
            .iter()
            .map(String::as_str)
            .collect();
        let selection = crate::cli_runtime::select_unmaterialized_cook_runner(
            runner_ref, &required,
        )?
        .map_err(|reason| {
            unmaterialized_selection_refusal(reason, runner_ref.map(str::to_owned), || {
                homeboy::runner::lab_runner_wait_target().ok().flatten()
            })
        })?;
        Ok::<_, Error>(Some(selection))
    })?;
    let preflight = timer.time("cook.startup.preflight", || {
        crate::cli_runtime::execution_step_cook_preflight(&cli, &argv, selected_runner.as_deref())
    })?;
    // The Cook report is returned with its exit code so the execution step can
    // publish the report's declared failure as its own cause (#19411).
    if let Some(reported) =
        run_split_placement_cook_with_runtime(&cli, None, &preflight.placement, None, None, None)?
    {
        return Ok(reported);
    }
    let Commands::AgentTask(args) = cli.command else {
        unreachable!()
    };
    crate::commands::agent_task::run(args)
}

pub(crate) struct CliExecutionStepTransport;

impl crate::agents::agent_task_service::ExecutionStepTransport for CliExecutionStepTransport {
    fn recovery(
        &self,
        run_id: &str,
        step: &crate::agents::agent_task_service::CookRecoveryStep,
        overrides: &crate::agents::agent_task_service::CookRecoveryOverrides,
        regate: &crate::agents::agent_task_service::CookRegateInputs,
    ) -> homeboy::core::Result<(serde_json::Value, i32)> {
        crate::commands::agent_task::recover::execute_admitted_step(run_id, step, overrides, regate)
    }
    fn admission(&self, argv: Vec<String>, runner: Option<String>) -> homeboy::core::Result<i32> {
        execute_admitted_cook_arguments(argv, runner).map(|(_, code)| code)
    }
    fn admission_reported(
        &self,
        argv: Vec<String>,
        runner: Option<String>,
    ) -> homeboy::core::Result<(serde_json::Value, i32)> {
        execute_admitted_cook_arguments(argv, runner)
    }

    fn queued_preflight(
        &self,
        record: &agent_task_lifecycle::AgentTaskRunRecord,
        plan: &mut crate::agents::agent_task_scheduler::AgentTaskPlan,
        intent: &crate::agents::agent_task_service::ExecutionStepIntent,
    ) -> homeboy::core::Result<()> {
        validate_generic_lab_command_replay_workspace(plan)?;
        if intent.runner.is_some() {
            if !record.cook_id().is_some() {
                retry_plan_primary_workspace(plan)?;
            }
            let (cli, argv) = execution_step_run_arguments(record, intent)?;
            crate::cli_runtime::execution_step_cook_preflight(&cli, &argv, None)?;
        }
        Ok(())
    }

    fn dispatch_queued(
        &self,
        record: &agent_task_lifecycle::AgentTaskRunRecord,
        plan: &crate::agents::agent_task_scheduler::AgentTaskPlan,
        intent: &crate::agents::agent_task_service::ExecutionStepIntent,
    ) -> homeboy::core::Result<Option<i32>> {
        if intent.runner.is_none() {
            return Ok(None);
        }
        let (cli, argv) = execution_step_run_arguments(record, intent)?;
        let preflight = crate::cli_runtime::execution_step_cook_preflight(&cli, &argv, None)?;
        let handoff = retry_handoff_for_reserved_plan(record, plan.clone(), &argv)?;
        dispatch_materialized_lab_command(
            &cli,
            &argv,
            None,
            &preflight,
            lab_offload_command(&cli.command)?,
            None,
            Some(handoff),
        )
    }
}

fn execution_step_run_arguments(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    intent: &crate::agents::agent_task_service::ExecutionStepIntent,
) -> homeboy::core::Result<(Cli, Vec<String>)> {
    let mut argv = vec!["homeboy".to_string(), "--wait".to_string()];
    if let Some(runner) = &intent.runner {
        argv.extend(["--runner".into(), runner.clone()]);
    }
    argv.extend(["agent-task".into(), "run".into(), record.run_id.clone()]);
    let cli = Cli::try_parse_from(&argv).map_err(|error| {
        Error::validation_invalid_argument("execution_intent.argv", error.to_string(), None, None)
    })?;
    Ok((cli, argv))
}

/// Admission state and the reason it names for a Cook admitted before it
/// materializes, derived from [`AdmissionVerdict::for_lab_readiness`]. A
/// ready runner, or one the verdict says to wait on, is `queued` and replays
/// through its execution step; a refused readiness is blocked.
fn unmaterialized_admission_state(
    readiness: Option<&homeboy::core::parsed_command_preflight::LabReadinessSnapshot>,
) -> (&'static str, String) {
    let runner = readiness
        .and_then(|value| value.selected_runner_id.as_deref())
        .unwrap_or("the selected Lab runner");
    let reported = |fallback: String| {
        readiness
            .and_then(|value| value.reasons.first())
            .cloned()
            .unwrap_or(fallback)
    };
    let unavailable = || "no eligible Lab runner is currently available".to_string();
    let Some(readiness) = readiness else {
        return ("blocked_runner_unavailable", unavailable());
    };
    match AdmissionVerdict::for_lab_readiness(readiness) {
        AdmissionVerdict::Admit => (
            "queued",
            format!("admitted to {runner}; waiting for execution scheduling"),
        ),
        AdmissionVerdict::Wait { .. } if pressure_binds(readiness) => (
            "queued",
            format!("{runner} is under host resource pressure; waiting for it to clear"),
        ),
        AdmissionVerdict::Wait { reason } => (
            "queued",
            reported(format!("{runner} is not admitting yet ({reason}); waiting")),
        ),
        AdmissionVerdict::Refuse { .. } if readiness.state == "stale" => {
            ("blocked_runner_stale", reported(unavailable()))
        }
        AdmissionVerdict::Refuse { .. } => ("blocked_runner_unavailable", reported(unavailable())),
    }
}

/// A `capacity_blocked` readiness whose binding reason is host pressure
/// (#18377), as [`AdmissionVerdict::binding_reason`] decides.
fn pressure_binds(
    readiness: &homeboy::core::parsed_command_preflight::LabReadinessSnapshot,
) -> bool {
    readiness.state == runners::LabRunnerReadinessState::CapacityBlocked.as_str()
        && AdmissionVerdict::binding_reason(readiness.reasons.iter().map(String::as_str))
            == Some("pressure")
}

/// The `runner_readiness` a queued Cook admission reports. Readiness labels
/// pressure and exhausted slots alike `capacity_blocked`; the Cook result names
/// the one it observed, so it never claims capacity is exhausted while the
/// runner publishes free slots (#18377).
fn cook_runner_readiness_label(
    readiness: Option<&homeboy::core::parsed_command_preflight::LabReadinessSnapshot>,
) -> &str {
    match readiness {
        Some(readiness) if pressure_binds(readiness) => "pressure_blocked",
        Some(readiness) => readiness.state.as_str(),
        None => "absent",
    }
}

/// Explain a Lab placement that cannot be served, without contradicting the
/// documented guidance.
///
/// Docs recommend global `--placement lab` for Cook waves, and the runtime
/// honors it: the coordinator stays controller-owned while provider attempts go
/// to the selected runner. When no runner can be selected, the generic
/// portability rejection ("`--placement lab` is unavailable for this local-only
/// command") is a contradiction the operator has to reverse-engineer (#9373).
/// Report the real cause — no ready Lab runner — with the readiness verdict and
/// its remediation commands instead.
///
/// `--placement lab-or-local` intentionally does not reach here: it authorizes
/// controller execution when Lab cannot be served.
/// A `--placement lab` cook-batch with no selectable runner whose Lab readiness
/// only awaits admission. Its children queue for Lab admission exactly as a
/// single `--placement lab` Cook does; hard refusals (disconnected, missing
/// capabilities) still fail the batch.
fn fanout_batch_awaits_lab_admission(
    command: &Commands,
    placement: homeboy::cli_surface::Placement,
    inferred_runner_id: Option<&str>,
    readiness: Option<&homeboy::core::parsed_command_preflight::LabReadinessSnapshot>,
) -> bool {
    placement == homeboy::cli_surface::Placement::Lab
        && inferred_runner_id.is_none()
        && matches!(
            command,
            Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
                command: crate::commands::agent_task::AgentTaskCommand::Fanout(_),
            })
        )
        && readiness.is_some_and(|readiness| {
            homeboy::core::admission_verdict::AdmissionVerdict::for_lab_readiness(readiness)
                .is_wait()
        })
}

fn split_placement_lab_runner_unavailable_error(
    command: &Commands,
    placement: homeboy::cli_surface::Placement,
    inferred_runner_id: Option<&str>,
    readiness: Option<&homeboy::core::parsed_command_preflight::LabReadinessSnapshot>,
) -> Option<Error> {
    if placement != homeboy::cli_surface::Placement::Lab || inferred_runner_id.is_some() {
        return None;
    }
    let label = split_placement_coordinator_label(command)?;
    let state = readiness
        .map(|readiness| readiness.state.as_str())
        .unwrap_or("unknown");
    let mut hints = Vec::new();
    if let Some(readiness) = readiness {
        hints.extend(
            readiness
                .reasons
                .iter()
                .map(|reason| format!("Lab runner readiness: {reason}")),
        );
        hints.extend(readiness.remediation_commands.iter().cloned());
    }
    hints.push(format!(
        "`--placement lab` is the supported spelling for {label} waves: it selects the Lab runner for each provider attempt while the coordinator stays on this controller."
    ));
    hints.push(
        "Pin one runner explicitly with `--runner <runner-id>` when several are configured."
            .to_string(),
    );
    hints.push(
        "Use `--placement lab-or-local` to authorize controller execution when no Lab runner is ready."
            .to_string(),
    );
    Some(Error::validation_invalid_argument(
        "placement",
        format!(
            "{label} accepts `--placement lab` but requires an eligible Lab runner; none could be selected (readiness: {state}), so controller-owned target preparation did not start and no provider attempt was dispatched"
        ),
        Some("lab".to_string()),
        Some(hints),
    ))
}

fn required_lab_runner_unavailable_error(
    readiness: Option<&homeboy::core::parsed_command_preflight::LabReadinessSnapshot>,
) -> Error {
    let state = readiness
        .map(|readiness| readiness.state.as_str())
        .unwrap_or("unknown");
    let mut hints = readiness
        .into_iter()
        .flat_map(|readiness| readiness.remediation_commands.iter().cloned())
        .collect::<Vec<_>>();
    hints.push(
        "Wait for an eligible runner, or use `--runner <runner-id>` to pin one that is ready."
            .to_string(),
    );
    Error::validation_invalid_argument(
        "placement",
        format!(
            "required Lab placement has no selected ready runner (readiness: {state}); controller-side source preparation did not start and no workload executed locally"
        ),
        Some("lab".to_string()),
        Some(hints),
    )
}

fn reject_deferred_terminal_wait(
    cli: &Cli,
    preflight: &homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult,
) -> homeboy::core::Result<()> {
    if cli.detach_after_handoff()
        || preflight.deferred_workload
            != homeboy::core::parsed_command_preflight::DeferredWorkloadDecision::Defer
    {
        return Ok(());
    }
    let readiness = preflight.lab_readiness.as_ref();
    let state = readiness
        .map(|readiness| readiness.state.as_str())
        .unwrap_or("unknown");
    let mut hints = readiness
        .into_iter()
        .flat_map(|readiness| readiness.remediation_commands.iter().cloned())
        .collect::<Vec<_>>();
    hints.push("Run the same --wait command with an eligible ready runner or in CI, or retry when controller resource admission permits execution.".to_string());
    hints.push("Use --no-wait instead of --wait to request durable asynchronous deferral; that acknowledgment is not terminal test verification.".to_string());
    let mut error = Error::validation_invalid_argument(
        "wait",
        format!("review test --wait cannot obtain terminal execution evidence: controller resource admission refused execution and no eligible ready runner was admitted (readiness: {state}); no tests executed and nothing was queued"),
        Some("true".to_string()),
        Some(hints),
    );
    error.details["resource_admission"] =
        serde_json::to_value(&preflight.resource_admission).expect("resource admission serializes");
    error.details["lab_readiness"] = serde_json::json!(state);
    Err(error)
}

/// Schema of the acknowledgment printed when a command is queued as a step
/// that waits for a Lab runner. Gates read it to classify the command as
/// deferred rather than passed.
pub(crate) const RUNNER_WAIT_STEP_SCHEMA: &str = "homeboy/runner-wait-step/v1";
const RUNNER_WAIT_STEP_KEY_PREFIX: &str = "runner-wait:";

/// Queue a portable review test as one daemon `step` that waits until a Lab
/// runner accepts jobs, then runs the command against that runner.
///
/// The step job row is the only durable record: the daemon evaluates the
/// `runner_eligible` wait, spawns `homeboy --runner <id> --wait ...` from the
/// source workspace with the admitted environment, and records the exit. A
/// terminal observer is rejected before anything is queued, because waiting
/// for a runner yields no execution result for this caller.
fn defer_until_runner_eligible(
    cli: &Cli,
    normalized_args: &[String],
    preflight: &homeboy::core::parsed_command_preflight::ParsedCommandPreflightResult,
) -> homeboy::core::Result<serde_json::Value> {
    reject_deferred_terminal_wait(cli, preflight)?;
    let runner_id = homeboy::runner::lab_runner_wait_target()?.ok_or_else(|| {
        Error::validation_invalid_argument(
            "runner",
            "review test cannot wait for a Lab runner: no preferred Lab runner is configured and the configured Lab runners are not exactly one",
            None,
            Some(vec![
                "Set lab.preferred_runner, pass --runner <id> to a ready runner, or run the command in CI.".to_string(),
            ]),
        )
    })?;
    let program = homeboy::core::daemon::step_job::durable_step_program()?;
    let portable_args = portable_route_args(normalized_args);
    let source = authoritative_lab_source_path(&portable_args)?;
    let cwd = source.canonicalize().map_err(|error| {
        Error::internal_io(error.to_string(), Some(source.display().to_string()))
    })?;
    let args = runner_wait_step_args(&portable_args, &runner_id, &lab_job_overrides(cli)?);
    let content_identity =
        homeboy::runner::generic_lab_replay_artifact_identity_for_runner(&runner_id, &cwd)?;
    let key = runner_wait_step_key(&args, &cwd, &runner_id, &content_identity)?;
    let environment = homeboy::agents::agent_task_service::admitted_homeboy_step_environment(
        Vec::new(),
        homeboy::core::notification_route::child_env(local_detach::detached_route(cli).as_ref())
            .into_iter()
            .map(|(name, value)| (name.to_string(), value)),
    );
    let request = homeboy::core::daemon::step_job::StepJobRequest::new(
        key,
        program.display().to_string(),
        args,
        cwd.display().to_string(),
        environment,
        homeboy::core::daemon::step_job::STEP_RECEIPT_CONSUMER,
    )
    // It dispatches to the Lab runner and waits; the runner's own admission
    // owns the heavy work, so this step holds no local capacity.
    .without_capacity_slot()
    .with_wait(homeboy::core::daemon::step_job::StepWait {
        not_before: None,
        runner_eligible: Some(runner_id.clone()),
    });
    let client = homeboy::core::daemon::LocalControllerJobClient::connect_current_build()?;
    let job_id = local_detach::submit_step(&client, &request)?;
    let job = client.status(&job_id)?;
    let mut handoff = serde_json::json!({
        "schema": RUNNER_WAIT_STEP_SCHEMA,
        "status": "deferred",
        "command": "review test",
        "job_id": job_id,
        "job_status": job.status,
        "wait": { "runner_eligible": runner_id },
        "diagnostics": {
            "reason": "no eligible Lab runner is ready and controller resource admission refused local execution",
            "status_command": format!("homeboy daemon jobs show {job_id} --full"),
            "watch_command": format!("homeboy daemon jobs watch {job_id}"),
            "ci_alternative": "Run the same command in CI or configure a ready Homeboy runner.",
        },
    });
    // A deferred step has a daemon job ID, not a run ID. Its existing daemon
    // watch command remains the way to observe that job without resubmitting.
    crate::commands::review::add_handoff_commands(&mut handoff, &preflight.normalized_args, None);
    Ok(handoff)
}

/// The step argv (after the program): the portable command pinned to the
/// runner it waits for, with terminal observation and the controller-resolved
/// runner environment, so the step child never re-derives either from an
/// environment it does not have.
fn runner_wait_step_args(
    portable_args: &[String],
    runner_id: &str,
    overrides: &runners::LabJobOverrides,
) -> Vec<String> {
    let mut args = vec!["--runner".to_string(), runner_id.to_string()];
    if !crate::command_capability::homeboy_owned_args(portable_args)
        .iter()
        .any(|arg| arg == "--wait")
    {
        args.push("--wait".to_string());
    }
    for (name, value) in &overrides.env {
        args.extend(["--runner-env".to_string(), format!("{name}={value}")]);
    }
    for name in &overrides.secret_env_names {
        args.extend(["--runner-secret-env".to_string(), name.clone()]);
    }
    let (owned, passthrough) =
        portable_args.split_at(crate::command_capability::homeboy_owned_args(portable_args).len());
    args.extend(
        owned
            .iter()
            .skip(1)
            .filter(|arg| *arg != "--no-wait")
            .cloned(),
    );
    args.extend_from_slice(passthrough);
    args
}

/// One deferral per command, workspace content, and runner: repeating an
/// identical deferral converges on the same step instead of queueing another.
fn runner_wait_step_key(
    args: &[String],
    cwd: &Path,
    runner_id: &str,
    content_identity: &str,
) -> homeboy::core::Result<String> {
    let identity = serde_json::to_vec(&serde_json::json!({
        "args": args,
        "cwd": cwd,
        "runner": runner_id,
        "content_identity": content_identity,
    }))
    .map_err(|error| Error::internal_json(error.to_string(), None))?;
    Ok(format!(
        "{RUNNER_WAIT_STEP_KEY_PREFIX}{}",
        homeboy_engine_primitives::content_hash::sha256_hex(&identity)
    ))
}

/// Reject `agent-task cook` requests whose flags contradict each other.
///
/// These are properties of the argument combination alone, not of the execution
/// context, so they are evaluated before `route_after_parse` consults any
/// transport state. The bail-outs at the top of routing exist to stop a
/// runner-side process recursing back through controller routing; they do not
/// waive validation, so an inherited controller-transport variable cannot let a
/// contradictory cook through to real worktree and provider work (#10917).
///
/// This is the only place this rejection lives. `run_split_placement_cook`
/// deliberately does not repeat it: duplicated validation drifts, and which
/// message an operator sees should never depend on the path taken to reach it.
///
/// `--placement local --detach-after-handoff` is not a contradiction: this
/// controller serves it by re-executing the Cook in its own session, so its
/// verdict belongs to [`local_detach::intercept_local_detached_cook`] (#11476).
fn reject_contradictory_cook_arguments(cli: &Cli) -> homeboy::core::Result<()> {
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
    }) = &cli.command
    else {
        return Ok(());
    };

    if cook.dispatch.core.queue_only {
        return Err(Error::validation_invalid_argument(
            "queue-only",
            "agent-task cook cannot queue its controller-owned lifecycle; it must retain provider completion to ingest artifacts, promote candidates, run gates, and finalize",
            None,
            Some(vec![
                "Use `homeboy agent-task run-plan --plan <materialized-plan> --record-run-id <run-id> --queue-only` only when a controller owns the corresponding continuation.".to_string(),
            ]),
        ));
    }

    Ok(())
}

fn selected_lab_runner(
    directive: &homeboy::core::parsed_command_preflight::PlacementDirective,
) -> Option<&str> {
    directive
        .runner
        .as_ref()
        .filter(|_| directive.selected == homeboy_lab_contract::EffectiveExecutionPlacement::Lab)
        .map(|runner| runner.runner_id.as_str())
}

/// Refuse a detached Cook that has no eligible Lab runner, naming why the Lab
/// was not selected and any controller/daemon build skew with the action that
/// converges it.
fn detached_cook_without_lab_runner(
    directive: &homeboy::core::parsed_command_preflight::PlacementDirective,
    skews: &[(String, crate::runner::runners::RunnerVersionSkew)],
) -> Error {
    let mut problem = "a detached Cook requires an eligible Lab runner; controller-local execution was not authorized".to_string();
    if let Some(reason) = directive.fallback.reason.as_deref() {
        problem.push_str(&format!(". Lab readiness: {reason}"));
    }
    let mut tried = Vec::new();
    for (runner_id, skew) in skews {
        if let Some(explanation) = skew.explanation(runner_id) {
            problem.push_str(&format!(". Version skew={skew}: {explanation}"));
        }
        tried.extend(skew.next_action(runner_id));
    }
    tried.extend([
        "Wait for a Lab runner to reconnect or free capacity, then retry.".to_string(),
        "Use `--placement local` to explicitly authorize controller execution.".to_string(),
    ]);
    Error::validation_invalid_argument("runner", problem, None, Some(tried))
}

/// Cook owns controller-local target resolution, promotion, gates, retries, and
/// finalization. Its provider attempt is the only portable unit: a materialized
/// typed run-plan that mirrors its aggregate and artifacts back into the same
/// durable attempt record before this controller resumes.
fn run_split_placement_cook(
    cli: &Cli,
    output_file: Option<&str>,
    directive: &homeboy::core::parsed_command_preflight::PlacementDirective,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
) -> homeboy::core::Result<Option<i32>> {
    run_split_placement_cook_with_runtime(cli, output_file, directive, provenance, None, None)
        .map(|reported| reported.map(|(_, exit_code)| exit_code))
}

fn run_split_placement_cook_with_runtime(
    cli: &Cli,
    output_file: Option<&str>,
    directive: &homeboy::core::parsed_command_preflight::PlacementDirective,
    provenance: Option<&crate::cli_surface::CommandArgumentProvenance>,
    dispatcher_override: Option<
        Arc<dyn crate::agents::agent_task_service::AgentTaskCookAttemptDispatcher>,
    >,
    executor_override: Option<homeboy::agents::agent_task_scheduler::SharedAgentTaskExecutor>,
) -> homeboy::core::Result<Option<(serde_json::Value, i32)>> {
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Cook(cook),
    }) = &cli.command
    else {
        return Ok(None);
    };
    // Contradictory combinations are already rejected by
    // `reject_contradictory_cook_arguments` before any routing decision, so
    // reaching here means the request is internally consistent.
    //
    // `--runner` implies Lab placement and is mutually exclusive with an
    // explicit `--placement` at argument parsing, so `--placement local` here
    // always means a fully local cook with no pinned runner.
    if cli.placement == homeboy::cli_surface::Placement::Local {
        return Ok(None);
    }
    let Some(runner_id) = selected_lab_runner(directive) else {
        if cli.detach_after_handoff() {
            return Err(detached_cook_without_lab_runner(
                directive,
                &crate::runner::runners::configured_lab_runner_version_skews(),
            ));
        }
        return Ok(None);
    };

    let cook_id = cook.dispatch.run_id.clone().unwrap_or_else(new_cook_id);
    let attempt_run_id = agent_task_lifecycle::cook_attempt_run_id(&cook_id, 1);
    let source_path = cook.dispatch.cwd.as_ref().map(PathBuf::from);
    let progress_reporter =
        crate::commands::agent_task::CookProgressReporter::new(cook.no_progress);
    let mut controller = cook.clone();
    controller.dispatch.run_id = Some(cook_id);
    controller.attempt_run_id = Some(attempt_run_id.clone());
    let dispatcher = homeboy_engine_primitives::phase_timing::PhaseTimer::current().time(
        "cook.startup.transport_setup",
        || -> homeboy::core::Result<_> {
            if let Some(dispatcher) = dispatcher_override {
                return Ok(dispatcher);
            }
            Ok(Arc::new(LabCookAttemptDispatcher {
                runner_id: runner_id.to_string(),
                placement_decision: finalize_placement(
                    directive,
                    &attempt_run_id,
                    source_path.as_deref(),
                ),
                allow_local_fallback: cli.runner.is_none() && cli.placement.allows_local_fallback(),
                allow_dirty_lab_workspace: cli.allow_dirty_lab_workspace,
                skip_deps_hydration: cli.skip_deps_hydration,
                detach_after_handoff: cli.detach_after_handoff(),
                source_path,
                job_overrides: lab_job_overrides(cli)?,
                progress_reporter: progress_reporter.clone(),
            }))
        },
    )?;
    let progress = |phase: &str,
                    cook_id: Option<&str>,
                    run_id: Option<&str>,
                    activity: Option<&str>,
                    terminal_retry_command: Option<&str>| {
        if cook.no_progress && phase == "durable_identity" {
            if let Some(run_id) = run_id {
                crate::commands::agent_task::run::announce_durable_cook_identity(cook_id, run_id);
                crate::commands::agent_task::run::announce_resolved_execution_placement();
            }
        } else {
            progress_reporter.report(phase, cook_id, run_id, activity, terminal_retry_command);
        }
        Ok(())
    };
    let (value, exit_code) = crate::commands::agent_task::run::run_cook(
        *controller,
        crate::commands::agent_task::run::CookEntryContext {
            executor: executor_override
                .unwrap_or_else(crate::commands::agent_task::discover_cook_executor),
            attempt_dispatcher: Some(dispatcher),
            progress: Some(&progress),
            provenance,
        },
    )?;
    let stdout = serde_json::to_string_pretty(&value).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize controller-owned cook result".to_string()),
        )
    })?;
    if let Some(path) = output_file {
        write_output_file(path, &stdout)?;
    }
    print!("{stdout}");
    Ok(Some((value, exit_code)))
}

/// The controller supplies this transport to the cook service. Every attempt
/// uses the same durable run id, while Lab only executes the provider plan.
#[derive(Debug, Clone)]
struct LabCookAttemptDispatcher {
    runner_id: String,
    placement_decision: homeboy_lab_contract::ExecutionPlacementDecision,
    allow_local_fallback: bool,
    allow_dirty_lab_workspace: bool,
    skip_deps_hydration: bool,
    detach_after_handoff: bool,
    source_path: Option<PathBuf>,
    job_overrides: runners::LabJobOverrides,
    progress_reporter: crate::commands::agent_task::CookProgressReporter,
}

pub(crate) fn reconstruct_cook_attempt_dispatcher(
    recipe: &serde_json::Value,
) -> homeboy::core::Result<
    Option<Arc<dyn crate::agents::agent_task_service::AgentTaskCookAttemptDispatcher>>,
> {
    let kind = recipe
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.promotion_transport.attempt_dispatch",
                "durable attempt dispatcher recipe is missing its kind",
                None,
                None,
            )
        })?;
    if kind == "local" {
        return Ok(None);
    }
    if kind != "lab" {
        return Err(Error::validation_invalid_argument(
            "cook_recipe.promotion_transport.attempt_dispatch.kind",
            format!("unsupported durable attempt dispatcher kind `{kind}`"),
            None,
            None,
        ));
    }
    let value = |name: &str| {
        recipe.get(name).cloned().ok_or_else(|| {
            Error::validation_invalid_argument(
                "cook_recipe.promotion_transport.attempt_dispatch",
                format!("Lab attempt dispatcher recipe is missing `{name}`"),
                None,
                None,
            )
        })
    };
    let overrides = value("job_overrides")?;
    let dispatcher = LabCookAttemptDispatcher {
        runner_id: decode_cook_dispatch_field("runner_id", value("runner_id")?)?,
        placement_decision: decode_cook_dispatch_field(
            "execution_placement_decision",
            value("execution_placement_decision")?,
        )?,
        allow_local_fallback: decode_cook_dispatch_field(
            "allow_local_fallback",
            value("allow_local_fallback")?,
        )?,
        allow_dirty_lab_workspace: decode_cook_dispatch_field(
            "allow_dirty_lab_workspace",
            value("allow_dirty_lab_workspace")?,
        )?,
        skip_deps_hydration: decode_cook_dispatch_field(
            "skip_deps_hydration",
            value("skip_deps_hydration")?,
        )?,
        detach_after_handoff: decode_cook_dispatch_field(
            "detach_after_handoff",
            recipe
                .get("detach_after_handoff")
                .cloned()
                .unwrap_or(serde_json::json!(false)),
        )?,
        source_path: decode_cook_dispatch_field("source_path", value("source_path")?)?,
        job_overrides: runners::LabJobOverrides {
            env: decode_cook_dispatch_field("job_overrides.env", overrides["env"].clone())?,
            secret_env_names: decode_cook_dispatch_field(
                "job_overrides.secret_env_names",
                overrides["secret_env_names"].clone(),
            )?,
            workspace_root: decode_cook_dispatch_field(
                "job_overrides.workspace_root",
                overrides["workspace_root"].clone(),
            )?,
        },
        progress_reporter: crate::commands::agent_task::CookProgressReporter::new(false),
    };
    Ok(Some(Arc::new(dispatcher)))
}

fn decode_cook_dispatch_field<T: serde::de::DeserializeOwned>(
    name: &str,
    value: serde_json::Value,
) -> homeboy::core::Result<T> {
    serde_json::from_value(value).map_err(|error| {
        Error::validation_invalid_argument(
            "cook_recipe.promotion_transport.attempt_dispatch",
            format!("malformed Lab attempt dispatcher field `{name}`: {error}"),
            None,
            None,
        )
    })
}

impl crate::agents::agent_task_service::AgentTaskCookAttemptDispatcher
    for LabCookAttemptDispatcher
{
    fn durable_recipe(&self) -> homeboy::core::Result<serde_json::Value> {
        Ok(serde_json::json!({
            "kind": "lab",
            "runner_id": self.runner_id,
            "execution_placement_decision": self.placement_decision,
            "allow_local_fallback": self.allow_local_fallback,
            "allow_dirty_lab_workspace": self.allow_dirty_lab_workspace,
            "skip_deps_hydration": self.skip_deps_hydration,
            "detach_after_handoff": self.detach_after_handoff,
            "source_path": self.source_path,
            "job_overrides": {
                "env": self.job_overrides.env,
                "secret_env_names": self.job_overrides.secret_env_names,
                "workspace_root": self.job_overrides.workspace_root,
            },
        }))
    }

    fn placement_decision(&self) -> Option<&homeboy_lab_contract::ExecutionPlacementDecision> {
        Some(&self.placement_decision)
    }

    fn allows_preacceptance_fallback(&self) -> bool {
        self.placement_decision.permits_local_fallback()
    }

    fn prepare_for_cook(&self) -> homeboy::core::Result<()> {
        runners::prepare_explicit_lab_runner_for_offload(&self.runner_id)?;
        runners::preaccept_cook_runner(
            &self.runner_id,
            self.job_overrides.workspace_root.as_deref(),
        )
    }

    fn pre_execution_failure_phase(&self) -> &'static str {
        "transport_dispatcher_prepare"
    }

    fn dispatch_attempt(
        &self,
        mut plan: homeboy::agents::agent_task_schedule::AgentTaskPlan,
        run_id: &str,
        derived_cook_baseline: Option<&DerivedCookBaselineCapability>,
    ) -> homeboy::core::Result<()> {
        let timing = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
            .and_then(|store| store.open_observation_initialized())
            .ok();
        let _timing = timing
            .as_ref()
            .map(|store| homeboy::core::observation::phase_context::for_run(store, run_id));
        let _dispatch = homeboy_engine_primitives::phase_timing::PhaseTimer::current()
            .into_guard("stage.lab.handoff");
        // Preserve the controller's canonical decision across ordinary retry,
        // continuation, and fanout replay. A derived baseline is the declared
        // pre-staging transition where a changed candidate may replace it.
        let source_path = plan
            .tasks
            .first()
            .and_then(|task| {
                homeboy::agents::agent_task::WorkspaceEvidence::Continuation
                    .get(&task.metadata)
                    .and_then(|evidence| evidence.get("candidate_source_root"))
                    .and_then(serde_json::Value::as_str)
            })
            .map(PathBuf::from)
            .or_else(|| {
                derived_cook_baseline.map(|capability| capability.canonical_path().to_path_buf())
            })
            .or_else(|| {
                plan.tasks
                    .first()
                    .and_then(|task| task.workspace.root.as_deref())
                    .map(PathBuf::from)
            })
            .or_else(|| self.source_path.clone());
        let task = plan
            .tasks
            .first()
            .map(|task| task.task_id.clone())
            .unwrap_or_else(|| self.placement_decision.identity.task.clone());
        let placement_decision = resolve_cook_attempt_placement_decision(
            &mut plan,
            run_id,
            &self.placement_decision,
            &self.runner_id,
            &task,
            source_path.as_deref(),
        )?;
        // The capability has already bound the promoted artifact and exact
        // baseline to this retry; only its evidence crosses the Lab boundary.
        let verified_cook_baseline =
            derived_cook_baseline.map(DerivedCookBaselineCapability::verified_baseline_provenance);
        if let Some(verified_cook_baseline) = verified_cook_baseline.as_ref() {
            attach_verified_cook_baseline(&mut plan, verified_cook_baseline);
        }
        let verified_cook_baseline = verified_cook_baseline
            .map(serde_json::to_value)
            .transpose()
            .map_err(|error| Error::internal_json(error.to_string(), None))?;
        let serialized_plan = serde_json::to_string(&plan).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize Lab cook attempt plan".to_string()),
            )
        })?;
        // Lab routing carries the durable plan opaquely as JSON (only its
        // presence is consulted); serialize the typed plan for the request.
        let durable_agent_task_plan = serde_json::to_value(&plan).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize durable agent-task plan".to_string()),
            )
        })?;
        let provider_args = lab_cook_attempt_args(serialized_plan, run_id);
        let provider_cli = Cli::try_parse_from(&provider_args).map_err(|error| {
            Error::validation_invalid_argument(
                "agent-task cook",
                format!("build Lab provider attempt: {error}"),
                Some(run_id.to_string()),
                None,
            )
        })?;
        // Stage the controller-owned identity before Lab preflight. A rejected
        // handoff can then terminalize this record with a retryable diagnosis.
        agent_task_lifecycle::submit_plan(&plan, Some(run_id))?;
        offer_routed_placement(run_id, &placement_decision)?;
        stage_controller_lab_handoff_before_preacceptance(
            run_id,
            &self.runner_id,
            &provider_args,
            &plan,
        )?;
        let (heartbeat_stop, heartbeat_wait) = mpsc::channel();
        let heartbeat_run_id = run_id.to_string();
        let heartbeat_progress_reporter = self.progress_reporter.clone();
        let outcome = std::thread::scope(|scope| {
            scope.spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    heartbeat_wait.recv_timeout(Duration::from_secs(15))
                {
                    // A Lab-offloaded attempt runs the provider on the runner,
                    // so neither the local process tree nor a local worktree
                    // describes it. Report liveness without activity rather
                    // than sampling this host and reporting someone else's
                    // work as the provider's (#11482).
                    heartbeat_progress_reporter.report(
                        "heartbeat",
                        None,
                        Some(&heartbeat_run_id),
                        None,
                        None,
                    );
                }
            });
            let outcome = await_controller_lab_admission(
                run_id,
                &self.runner_id,
                &placement_decision,
                homeboy::core::substrate_wait::SUBSTRATE_WAIT_DEADLINE,
                |decision| {
                    Ok(lab_routing::dispatch_lab_offload(
                        LabRoutingRequest {
                            placement_decision: decision.clone(),
                            command: lab_offload_command(&provider_cli.command)?,
                            normalized_args: &provider_args,
                            explicit_runner: Some(&self.runner_id),
                            placement: homeboy::cli_surface::Placement::Lab,
                            allow_local_fallback: self.allow_local_fallback,
                            allow_dirty_lab_workspace: self.allow_dirty_lab_workspace,
                            skip_deps_hydration: self.skip_deps_hydration,
                            delete_workspace_on_failure: false,
                            capture_patch: false,
                            mutation_flag: None,
                            timeout: None,
                            placement_outcome_target: Some(
                                ExecutionPlacementOutcomeTarget::AgentTaskLifecycle { run_id },
                            ),
                            detach_after_handoff: self.detach_after_handoff,
                            output_file_requested: false,
                            read_only_polling: false,
                            require_controller_git_bundle: false,
                            local_output_file: None,
                            durable_agent_task_plan: Some(&durable_agent_task_plan),
                            durable_run_id: None,
                            // A retry's baseline is controller-owned capability, not plan
                            // data. Stage that exact clean checkout; never substitute the
                            // controller's original workspace during nested Lab dispatch.
                            source_path: source_path.as_deref(),
                            expected_source_snapshot_identity: None,
                            verified_cook_baseline: verified_cook_baseline.as_ref(),
                            job_overrides: self.job_overrides.clone(),
                        },
                        Some(&self.runner_id),
                    ))
                },
            );
            let _ = heartbeat_stop.send(());
            outcome
        });
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(_error) if agent_task_lifecycle::has_accepted_runner_handoff(run_id)? => {
                // The daemon owns an accepted job. A controller session can
                // disappear during a refresh, but its durable runner/job IDs
                // remain sufficient for later authoritative reconciliation.
                return Ok(());
            }
            Err(error) => {
                // This boundary is reached only after runner preflight has
                // accepted the Cook but before a provider command is handed
                // off. Transport, daemon publication, and reconciliation
                // failures here are safe to retry and must not spend provider
                // budget by being classified as invalid input.
                let error =
                    durable_lab_preacceptance_transport_error(run_id, &self.runner_id, error);
                let recovery = format!(
                    "Resolve the Lab handoff, then retry controller-owned attempt `{run_id}`."
                );
                return Err(
                    match agent_task_lifecycle::record_pre_execution_failure(
                        run_id,
                        &plan,
                        error.details["pre_execution_phase"]
                            .as_str()
                            .unwrap_or("lab_handoff_preacceptance"),
                        &error,
                    ) {
                        Ok(_) => error.with_hint(recovery),
                        Err(record_error) => error.with_hint(format!(
                            "{recovery} Homeboy also could not persist the handoff failure: {}",
                            record_error.message
                        )),
                    },
                );
            }
        };
        match outcome {
            LabRouteOutcome::Offloaded(remote) if remote.exit_code == 0 => Ok(()),
            LabRouteOutcome::Offloaded(remote) => Err(Error::validation_invalid_argument(
                "agent-task cook attempt",
                format!("Lab provider attempt {run_id} failed with exit code {}", remote.exit_code),
                Some(run_id.to_string()),
                Some(vec![format!(
                    "Inspect the controller-owned attempt with `homeboy agent-task status {run_id}`."
                )]),
            )),
            LabRouteOutcome::RunLocal(route) => Err(controller_lab_local_refusal(
                run_id,
                &self.runner_id,
                *route,
            )),
            LabRouteOutcome::InFlight(_) => Ok(()),
        }
    }
}

/// Hand a controller-owned Cook attempt to Lab, waiting while no runner has
/// accepted its job.
///
/// A queued attempt waits through transient substrate refusals (pressure,
/// readiness, runtime promotion, runner connect) instead of terminalizing
/// (#17765). A controller-owned attempt cannot run locally: only transient
/// `RunLocal` refusals are polled, and an exhausted wait cannot trigger
/// another automatic transport attempt.
fn await_controller_lab_admission(
    run_id: &str,
    runner_id: &str,
    decision: &homeboy_lab_contract::ExecutionPlacementDecision,
    wait_budget: Duration,
    mut dispatch: impl FnMut(
        &homeboy_lab_contract::ExecutionPlacementDecision,
    ) -> homeboy::core::Result<homeboy::core::Result<LabRouteOutcome>>,
) -> homeboy::core::Result<LabRouteOutcome> {
    if decision.selected != homeboy_lab_contract::EffectiveExecutionPlacement::Lab
        || decision
            .runner
            .as_ref()
            .map(|runner| runner.runner_id.as_str())
            != Some(runner_id)
    {
        use homeboy::core::lab_offload::{LabRefusal, LabRefusingCheck};
        let reason = if decision.selected != homeboy_lab_contract::EffectiveExecutionPlacement::Lab
        {
            "placement decision selected local execution"
        } else {
            "placement decision does not select the target runner"
        };
        let error = Error::validation_invalid_argument(
            "execution_placement_decision",
            reason,
            Some(run_id.to_string()),
            None,
        );
        let route = lab_routing::LabLocalRoute::new(
            LabRefusal::new(LabRefusingCheck::PlacementContract, reason),
            decision.clone(),
        );
        return Err(route.into_refusal_error(error.with_retryable(false), Some(runner_id)));
    }
    let mut wait = agent_task_lifecycle::AdmissionWait {
        started_at: chrono::Utc::now().to_rfc3339(),
        blocker: None,
        owner: None,
    };
    agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?
        .record_admission_wait(run_id, Some(wait.clone()))?;
    homeboy::core::substrate_wait::wait_through(
        "Lab handoff",
        wait_budget,
        || false,
        |error, _, _| {
            if let Ok(store) = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment() {
                wait.blocker = Some(error.message.clone());
                let _ = store.record_admission_wait(run_id, Some(wait.clone()));
            }
            Ok(())
        },
        || match dispatch(decision)? {
            Ok(LabRouteOutcome::RunLocal(route)) => {
                let transient = route.is_transient();
                let error = controller_lab_local_refusal(run_id, runner_id, *route);
                if transient {
                    Err(error)
                } else {
                    Ok(Err(error))
                }
            }
            Err(error) if agent_task_lifecycle::preacceptance_retry_safe(run_id)? => Err(error),
            outcome => Ok(outcome),
        },
    )
    .map_err(|mut error| {
        if error.details["substrate_wait_exhausted"] == true {
            error.details["lab_admission_wait_exhausted"] = serde_json::json!(true);
            error.message = format!("Lab admission wait expired: {}", error.message);
        }
        error
    })
    .and_then(|outcome| outcome)
}

fn controller_lab_local_refusal(
    run_id: &str,
    runner_id: &str,
    route: lab_routing::LabLocalRoute,
) -> Error {
    use homeboy::core::ErrorCode;
    let transient = route.is_transient();
    let mut details = serde_json::json!({ "run_id": run_id, "runner_id": runner_id });
    let code = if transient {
        details["blocker_code"] = serde_json::json!("blocked_runner_unavailable");
        details["execution_step_disposition"] = serde_json::json!("runner_ineligible");
        ErrorCode::RunnerLabUnavailable
    } else {
        details["field"] = serde_json::json!("placement_lab");
        ErrorCode::ValidationInvalidArgument
    };
    let error = Error::new(code, "Lab handoff refused", details).with_retryable(transient);
    route.into_refusal_error(error, Some(runner_id))
}

fn finalize_replacement_attempt(
    prior: &homeboy_lab_contract::ExecutionPlacementDecision,
    runner_id: &str,
    task: &str,
    source_path: Option<&Path>,
) -> homeboy_lab_contract::ExecutionPlacementDecision {
    let mut directive = homeboy::core::parsed_command_preflight::PlacementDirective::from(prior);
    // This dispatcher already owns a Lab route. Rebinding the runner on a
    // replayed local decision must also replace the selected placement.
    directive.selected = homeboy_lab_contract::EffectiveExecutionPlacement::Lab;
    directive.runner = Some(homeboy_lab_contract::ExecutionPlacementRunnerSelection {
        runner_id: runner_id.to_string(),
        source: prior
            .runner
            .as_ref()
            .map(|runner| runner.source)
            .unwrap_or(homeboy_lab_contract::RunnerSelectionSource::Policy),
    });
    directive.finalize(homeboy_lab_contract::ExecutionPlacementIdentity {
        repository: source_path
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| prior.identity.repository.clone()),
        workspace: source_path
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| prior.identity.workspace.clone()),
        task: task.to_string(),
        candidate: source_path
            .and_then(homeboy::core::git::head_sha)
            .or_else(|| prior.identity.candidate.clone()),
        base: source_path
            .and_then(|path| homeboy::core::git::rev_parse(path, "origin/HEAD"))
            .or_else(|| prior.identity.base.clone()),
    })
}

fn resolve_cook_attempt_placement_decision(
    plan: &mut homeboy::agents::agent_task_schedule::AgentTaskPlan,
    run_id: &str,
    initial: &homeboy_lab_contract::ExecutionPlacementDecision,
    runner_id: &str,
    task: &str,
    source_path: Option<&Path>,
) -> homeboy::core::Result<homeboy_lab_contract::ExecutionPlacementDecision> {
    let replacement = finalize_replacement_attempt(initial, runner_id, task, source_path);
    // The attempt record owns the decision this route preserves; a run not
    // yet recorded starts from the dispatcher's initial decision.
    let persisted = if agent_task_lifecycle::run_record_exists(run_id)? {
        agent_task_lifecycle::exact_record(run_id)?
            .execution_placement_decision()
            .filter(|decision| !decision.is_submission_stamp())
            .cloned()
    } else {
        None
    };
    let placement_decision = persisted.unwrap_or_else(|| initial.clone());
    // Set or cleared for this submission; a replayed plan keeps no evidence of
    // an earlier route.
    plan.execution_placement_invalidation = placement_decision.invalidated_by(&replacement);
    Ok(if plan.execution_placement_invalidation.is_some() {
        replacement
    } else {
        placement_decision
    })
}

/// Offer this route's decision to the attempt record, the decision's only
/// owner. The record's adoption rule refuses a Lab-to-local downgrade.
fn offer_routed_placement(
    run_id: &str,
    decision: &homeboy_lab_contract::ExecutionPlacementDecision,
) -> homeboy::core::Result<()> {
    if !decision.is_valid() {
        return Err(Error::validation_invalid_argument(
            "execution_placement_decision",
            "the routed placement decision is invalid",
            Some(run_id.to_string()),
            None,
        ));
    }
    let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    if !store.adopt_execution_placement(
        run_id,
        decision,
        agent_task_lifecycle::ExecutionPlacementSource::Route,
    )? && store.read_record(run_id)?.execution_placement_decision() != Some(decision)
    {
        return Err(Error::validation_invalid_argument(
            "execution_placement_decision",
            "the routed placement does not match the durable attempt decision",
            Some(run_id.to_string()),
            None,
        ));
    }
    Ok(())
}

/// Establish controller authority before Lab routing can reconcile a runner
/// snapshot. Lab source staging and preflight may observe an accepted daemon
/// job before the offload executor reaches its later proxy-recording step.
fn stage_controller_lab_handoff_before_preacceptance(
    run_id: &str,
    runner_id: &str,
    remote_command: &[String],
    plan: &homeboy::agents::agent_task_schedule::AgentTaskPlan,
) -> homeboy::core::Result<()> {
    agent_task_lifecycle::record_lab_offload_planned(agent_task_lifecycle::LabOffloadProxyPlan {
        run_id,
        runner_id,
        // Lab replaces this controller-side placeholder with its materialized
        // workspace once it reaches the executor.
        remote_workspace: "pending",
        remote_command,
        durable_plan: Some(plan),
    })?;
    Ok(())
}

fn stage_retry_lab_handoff_before_preacceptance(
    handoff: Option<&AgentTaskRetryHandoff>,
    runner_id: Option<&str>,
) -> homeboy::core::Result<()> {
    if let (Some(handoff), Some(runner_id)) = (handoff, runner_id) {
        stage_controller_lab_handoff_before_preacceptance(
            &handoff.run_id,
            runner_id,
            &handoff.args,
            &handoff.plan,
        )?;
    }
    Ok(())
}

/// A recovered retry replays a plan whose derived Cook baseline evidence is
/// already bound to its task. Carry that evidence across the Lab boundary like
/// the original Cook attempt does, so the runner admits the synced baseline.
fn retry_verified_cook_baseline(
    plan: &homeboy::agents::agent_task_schedule::AgentTaskPlan,
) -> Option<&VerifiedCookBaseline> {
    plan.tasks.iter().find_map(|task| {
        task.verified_cook_baseline()
            .filter(|baseline| baseline.bound_task_id == task.task_id)
    })
}

fn attach_verified_cook_baseline(
    plan: &mut homeboy::agents::agent_task_schedule::AgentTaskPlan,
    baseline: &VerifiedCookBaseline,
) {
    for task in &mut plan.tasks {
        if task.task_id == baseline.bound_task_id {
            task.bind_verified_cook_baseline(baseline.clone());
        }
    }
}

/// Build the runner-side child invocation after the controller has consumed
/// Lab selection. The accepted runner workspace is the child's local context.
fn lab_cook_attempt_args(serialized_plan: String, run_id: &str) -> Vec<String> {
    vec![
        "homeboy".to_string(),
        "--placement".to_string(),
        "local".to_string(),
        "agent-task".to_string(),
        "run-plan".to_string(),
        "--plan".to_string(),
        serialized_plan,
        "--record-run-id".to_string(),
        run_id.to_string(),
    ]
}

fn inject_effective_validation_dependency_setting(
    settings: &crate::commands::utils::args::SettingArgs,
    profile_values: &[(String, serde_json::Value)],
    mut args: Vec<String>,
) -> homeboy::core::Result<Vec<String>> {
    let Some(value) = settings.effective_json_override("validation_dependencies", profile_values)
    else {
        return Ok(args);
    };
    let metadata = serde_json::to_string(&value).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize effective validation dependency setting".to_string()),
        )
    })?;
    let insertion = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    args.splice(
        insertion..insertion,
        [
            "--homeboy-validation-dependencies-json".to_string(),
            metadata,
        ],
    );
    Ok(args)
}

fn inline_portable_settings_profiles(
    cli: &Cli,
    args: &[String],
) -> homeboy::core::Result<Vec<String>> {
    let (settings, command_token) = match &cli.command {
        Commands::Review(review) => match review.command.as_ref() {
            Some(crate::commands::review::ReviewCommand::Test(test)) => {
                (&test.setting_args, "test")
            }
            _ => return Ok(args.to_vec()),
        },
        _ => return Ok(args.to_vec()),
    };
    if settings.settings_json_file.is_empty() {
        return inject_effective_validation_dependency_setting(settings, &[], args.to_vec());
    }

    let profile_values = settings.settings_profile_json_overrides()?;
    if let Some(key) = profile_values
        .iter()
        .find_map(|(key, value)| credential_shaped_setting_key(key, value))
    {
        return Err(Error::validation_invalid_argument(
            "settings-json-file",
            format!(
                "settings profile contains credential-shaped setting `{key}` and cannot be inlined into a portable or deferred command; use --runner-secret-env NAME for a runner-owned secret reference"
            ),
            Some(key.clone()),
            Some(vec![
                "Move the credential to the runner-owned secret store and pass its explicit identity with `--runner-secret-env NAME`. Keep only non-secret connection settings in the profile.".to_string(),
            ]),
        ));
    }
    let mut rewritten = Vec::with_capacity(args.len() + profile_values.len() * 2);
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            rewritten.push(arg.clone());
            rewritten.extend(iter.cloned());
            break;
        }
        if arg == "--settings-json-file" {
            let _ = iter.next();
            continue;
        }
        if arg.starts_with("--settings-json-file=") {
            continue;
        }
        rewritten.push(arg.clone());
    }

    let insertion = rewritten
        .iter()
        .rposition(|arg| arg == command_token)
        .map(|index| index + 1)
        .ok_or_else(|| {
            Error::internal_unexpected("settings profile normalization lost the portable command")
        })?;
    let mut portable_profile_args = Vec::with_capacity(profile_values.len() * 2);
    for (key, value) in &profile_values {
        let value = serde_json::to_string(&value).map_err(|error| {
            Error::internal_json(
                error.to_string(),
                Some("serialize test settings profile".to_string()),
            )
        })?;
        portable_profile_args.push("--setting-json".to_string());
        portable_profile_args.push(format!("{key}={value}"));
    }
    rewritten.splice(insertion..insertion, portable_profile_args);
    inject_effective_validation_dependency_setting(settings, &profile_values, rewritten)
}

fn credential_shaped_setting_key(key: &str, value: &serde_json::Value) -> Option<String> {
    if credential_shaped_key(key) {
        return Some(key.to_string());
    }
    match value {
        serde_json::Value::Object(values) => values.iter().find_map(|(nested, value)| {
            credential_shaped_setting_key(&format!("{key}.{nested}"), value)
        }),
        serde_json::Value::Array(values) => values
            .iter()
            .find_map(|value| credential_shaped_setting_key(key, value)),
        _ => None,
    }
}

fn credential_shaped_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "password",
        "secret",
        "token",
        "credential",
        "api_key",
        "apikey",
        "private_key",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

/// Preserve a command which can be replayed with an explicit runner. Placement
/// is controller selection state, not portable workload intent.
fn portable_route_args(args: &[String]) -> Vec<String> {
    let mut result = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--placement" || arg == "--runner" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--placement=") || arg.starts_with("--runner=") {
            continue;
        }
        result.push(arg.clone());
    }
    result
}

struct GenericDetachedLabHandoff {
    run_id: String,
    plan: homeboy::agents::agent_task_schedule::AgentTaskPlan,
}

#[derive(Debug, serde::Deserialize)]
struct GenericLabCommandReplay {
    schema: String,
    normalized_args: Vec<String>,
    materialization: GenericLabMaterialization,
}

#[derive(Debug, serde::Deserialize)]
struct GenericLabMaterialization {
    canonical_root: String,
    content_identity: String,
}

fn structured_command_inputs(args: &[String]) -> serde_json::Value {
    let mut options = BTreeMap::<String, Vec<serde_json::Value>>::new();
    let mut positional = Vec::new();
    let mut passthrough = Vec::new();
    let mut iter = args.iter().skip(1).peekable();
    let mut after_separator = false;
    while let Some(arg) = iter.next() {
        if after_separator {
            passthrough.push(arg.clone());
            continue;
        }
        if arg == "--" {
            after_separator = true;
            continue;
        }
        if let Some(option) = arg.strip_prefix("--") {
            if let Some((name, value)) = option.split_once('=') {
                options
                    .entry(name.to_string())
                    .or_default()
                    .push(serde_json::Value::String(value.to_string()));
            } else if iter.peek().is_some_and(|value| !value.starts_with('-')) {
                options
                    .entry(option.to_string())
                    .or_default()
                    .push(serde_json::Value::String(
                        iter.next().expect("peeked value").clone(),
                    ));
            } else {
                options
                    .entry(option.to_string())
                    .or_default()
                    .push(serde_json::Value::Bool(true));
            }
        } else {
            positional.push(arg.clone());
        }
    }
    serde_json::json!({
        "positional": positional,
        "options": options,
        "passthrough": passthrough,
    })
}

/// Give detached portable commands a controller-owned identity before Lab
/// admission. Agent-task commands retain their richer command-specific plans.
fn materialize_generic_detached_lab_handoff(
    args: &[String],
    source_path: &Path,
    command: &runners::LabOffloadCommand,
    placement_decision: homeboy_lab_contract::ExecutionPlacementDecision,
) -> homeboy::core::Result<GenericDetachedLabHandoff> {
    let run_id =
        explicit_run_id(args).unwrap_or_else(|| format!("lab-offload-{}", uuid::Uuid::new_v4()));
    let source = LabStagingSource::resolve(command, source_path)?;
    let canonical_root = source.canonical_root.canonicalize().map_err(|error| {
        Error::validation_invalid_argument(
            "workspace",
            "detached Lab handoff could not canonicalize its source workspace",
            Some(source_path.display().to_string()),
            Some(vec![error.to_string()]),
        )
    })?;
    let runner_id = placement_decision.runner.as_ref().ok_or_else(|| {
        Error::validation_invalid_argument(
            "runner",
            "detached Lab replay requires a selected runner to bind its transfer policy",
            None,
            None,
        )
    })?;
    let content_identity = homeboy::runner::generic_lab_replay_artifact_identity_for_runner(
        &runner_id.runner_id,
        &canonical_root,
    )
    // Plan-only controller tests may construct a placement decision without a
    // persisted runner. A real replay still rejects that legacy/default policy
    // if the selected runner later resolves any additional exclusion.
    .or_else(|error| {
        (error.message == "Runner not found")
            .then(|| homeboy::runner::generic_lab_replay_artifact_identity(&canonical_root))
            .transpose()?
            .ok_or(error)
    })?;
    let repository_remote =
        homeboy::core::git::release_download::detect_remote_url(&canonical_root);
    let revision = homeboy::core::git::head_sha(&canonical_root);
    let portable_args = portable_route_args(args);
    let mut replay = serde_json::json!({
        "schema": GENERIC_LAB_REPLAY_SCHEMA,
        "normalized_args": portable_args,
        "inputs": structured_command_inputs(args),
        "lab_command": command,
        "materialization": {
            "canonical_root": canonical_root,
            "content_identity": content_identity,
            "repository_remote": repository_remote,
            "revision": revision,
        },
    });
    if let Some(subdirectory) = source.review_subdirectory {
        replay["materialization"]["review_subdirectory"] = serde_json::json!(subdirectory);
    }
    let mut plan = homeboy::agents::agent_task_schedule::AgentTaskPlan::new(
        format!("lab-offload-{run_id}"),
        Vec::new(),
    );
    plan.metadata = serde_json::json!({
        "generic_lab_command_replay": replay,
    });
    if agent_task_lifecycle::run_record_exists(&run_id)? {
        let persisted = agent_task_lifecycle::load_controller_plan(&run_id)?;
        let persisted_decision = agent_task_lifecycle::exact_record(&run_id)?
            .execution_placement_decision()
            .cloned();
        if persisted.plan_id != plan.plan_id
            || persisted_decision.as_ref() != Some(&placement_decision)
            || persisted.metadata.get("generic_lab_command_replay")
                != plan.metadata.get("generic_lab_command_replay")
        {
            return Err(Error::validation_invalid_argument(
                "run_id",
                "detached Lab run id already belongs to a different immutable handoff",
                Some(run_id),
                None,
            ));
        }
    } else {
        agent_task_lifecycle::submit_plan(&plan, Some(&run_id))?;
        offer_routed_placement(&run_id, &placement_decision)?;
    }
    Ok(GenericDetachedLabHandoff { run_id, plan })
}

fn explicit_run_id(args: &[String]) -> Option<String> {
    args.iter().enumerate().find_map(|(index, arg)| {
        arg.strip_prefix("--run-id=")
            .map(str::to_string)
            .or_else(|| {
                (arg == "--run-id")
                    .then(|| args.get(index + 1).cloned())
                    .flatten()
            })
    })
}

fn source_path_for_generic_detached_lab_handoff(args: &[String]) -> homeboy::core::Result<PathBuf> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == "--path" || arg == "--cwd" {
            let path = args.next().ok_or_else(|| {
                Error::validation_invalid_argument(
                    "path",
                    "Lab handoff source flag requires a value",
                    None,
                    None,
                )
            })?;
            // Bind relative values (`--path .`) to this process's cwd before
            // the path is persisted into durable staging state (#16166).
            return homeboy::core::paths::absolute_local_path(PathBuf::from(
                shellexpand::tilde(path).to_string(),
            ));
        }
        if let Some(path) = arg
            .strip_prefix("--path=")
            .or_else(|| arg.strip_prefix("--cwd="))
        {
            return homeboy::core::paths::absolute_local_path(PathBuf::from(
                shellexpand::tilde(path).to_string(),
            ));
        }
    }
    std::env::current_dir().map_err(|error| {
        Error::internal_io(
            error.to_string(),
            Some("read cwd for Lab handoff".to_string()),
        )
    })
}

fn lab_route_dispatch_timeout(command: &Commands) -> Option<std::time::Duration> {
    // An explicitly runner-scoped provider catalog read is still a diagnostic
    // read. Bound its dispatch so `--runner <id>` degrades to a labelled
    // dispatch-timeout error, with durable runner/job identity to follow, well
    // inside a caller's patience (#9763).
    if matches!(
        command,
        Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command: crate::commands::agent_task::AgentTaskCommand::Providers(_),
        })
    ) {
        return Some(lab_routing::lab_provider_discovery_dispatch_timeout());
    }
    None
}

struct AgentTaskRetryHandoff {
    args: Vec<String>,
    run_id: String,
    plan: homeboy::agents::agent_task_schedule::AgentTaskPlan,
    primary_workspace: PathBuf,
    replays_generic_command: bool,
    expected_source_snapshot_identity: Option<String>,
}

fn generic_lab_command_replay(
    plan: &homeboy::agents::agent_task_schedule::AgentTaskPlan,
) -> homeboy::core::Result<Option<GenericLabCommandReplay>> {
    let Some(value) = plan.metadata.get("generic_lab_command_replay") else {
        return Ok(None);
    };
    let replay: GenericLabCommandReplay =
        serde_json::from_value(value.clone()).map_err(|error| {
            Error::validation_invalid_argument(
                "generic_lab_command_replay",
                format!("persisted Lab replay plan is malformed: {error}"),
                Some(plan.plan_id.clone()),
                None,
            )
        })?;
    if replay.schema != GENERIC_LAB_REPLAY_SCHEMA
        || replay.normalized_args.is_empty()
        || replay.materialization.canonical_root.trim().is_empty()
        || replay.materialization.content_identity.trim().is_empty()
    {
        return Err(Error::validation_invalid_argument(
            "generic_lab_command_replay",
            "persisted Lab replay plan lacks required rematerialization identity",
            Some(plan.plan_id.clone()),
            None,
        ));
    }
    Ok(Some(replay))
}

#[derive(Debug)]
struct AgentTaskRunHandoff {
    args: Vec<String>,
    plan: homeboy::agents::agent_task_schedule::AgentTaskPlan,
    primary_workspace: PathBuf,
}

/// A submitted run is portable only after its controller-owned plan has been
/// serialized into the runner command. A missing local record is runner-owned,
/// so preserve the original command for the runner to resolve from its store.
fn materialize_agent_task_run_handoff(
    cli: &Cli,
    normalized_args: &[String],
) -> homeboy::core::Result<Option<AgentTaskRunHandoff>> {
    let Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
        command: crate::commands::agent_task::AgentTaskCommand::Run(run),
    }) = &cli.command
    else {
        return Ok(None);
    };
    if !agent_task_lifecycle::run_record_exists(&run.run_id)? {
        return Ok(None);
    }
    if agent_task_lifecycle::exact_record(&run.run_id)
        .ok()
        .is_some_and(|record| agent_task_lifecycle::is_unmaterialized_cook_admission(&record))
    {
        return Err(Error::validation_invalid_argument(
            "run_id",
            "unmaterialized Cook admission must continue through its fenced resume path",
            Some(run.run_id.clone()),
            Some(vec![format!("homeboy agent-task recover {}", run.run_id)]),
        )
        .with_hint(format!("Run `homeboy agent-task recover {}`.", run.run_id)));
    }

    let plan = agent_task_lifecycle::load_plan(&run.run_id)?;
    let serialized_plan = serde_json::to_string(&plan).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize agent-task run plan for Lab handoff".to_string()),
        )
    })?;
    let agent_task_index = normalized_args
        .iter()
        .position(|arg| arg == "agent-task")
        .ok_or_else(|| Error::internal_unexpected("agent-task run argv was missing agent-task"))?;
    let primary_workspace = plan_primary_workspace(&plan)?;
    let mut args = retry_handoff_prefix(&normalized_args[..agent_task_index]);
    args.extend([
        "agent-task".to_string(),
        "run-plan".to_string(),
        "--plan".to_string(),
        serialized_plan,
        "--record-run-id".to_string(),
        run.run_id.clone(),
    ]);
    if let Some(timeout_ms) = run.timeout_ms {
        args.extend(["--timeout-ms".to_string(), timeout_ms.to_string()]);
    }

    Ok(Some(AgentTaskRunHandoff {
        args,
        primary_workspace,
        plan,
    }))
}

/// The single place that reads a task's declared source root, in priority
/// order: `workspace.root`, then `executor.config.workspace_root`, then
/// `metadata.workspace.root`. Both the run and retry handoff paths resolve the
/// primary checkout from this one chain so they never drift apart.
fn task_declared_source_root(task: &homeboy::agents::agent_task::AgentTaskRequest) -> Option<&str> {
    task.workspace
        .root
        .as_deref()
        .or_else(|| {
            task.executor
                .config
                .get("workspace_root")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            task.metadata
                .get("workspace")
                .and_then(|workspace| workspace.get("root"))
                .and_then(serde_json::Value::as_str)
        })
        .filter(|root| !root.trim().is_empty())
}

fn plan_primary_workspace(
    plan: &homeboy::agents::agent_task_schedule::AgentTaskPlan,
) -> homeboy::core::Result<PathBuf> {
    let mut roots = BTreeSet::new();
    for task in &plan.tasks {
        if let Some(root) = task_declared_source_root(task) {
            roots.insert(PathBuf::from(root));
        }
    }
    match roots.len() {
        0 => Err(Error::validation_invalid_argument(
            "workspace",
            "agent-task run through Lab requires exactly one task workspace before handoff",
            Some(format!("plan_id={}", plan.plan_id)),
            Some(vec![
                "Declare one task workspace.root, executor.config.workspace_root, or metadata.workspace.root in the submitted plan.".to_string(),
            ]),
        )),
        1 => {
            let root = roots.into_iter().next().expect("one workspace root");
            root.canonicalize().map_err(|error| {
                Error::validation_invalid_argument(
                    "workspace",
                    "agent-task run through Lab could not resolve the declared task workspace before handoff",
                    Some(format!("workspace={}", root.display())),
                    Some(vec![
                        error.to_string(),
                        "Restore the managed worktree or submit a plan with an existing workspace root before retrying.".to_string(),
                    ]),
                )
            })
        }
        _ => Err(Error::validation_invalid_argument(
            "workspace",
            "agent-task run through Lab found multiple task workspaces and cannot choose a primary checkout",
            Some(
                roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Some(vec![
                "Run one workspace-scoped plan at a time, or split the tasks into separate runs."
                    .to_string(),
            ]),
        )),
    }
}

/// Retries are controller-owned because the source plan lives in the local
/// durable lifecycle store. Materialize it before Lab dispatch, then run the
/// replacement plan remotely under the new durable run id.
/// Existing Lab retry transport, given the already-reserved exact subject.
fn retry_handoff_for_reserved_plan(
    record: &agent_task_lifecycle::AgentTaskRunRecord,
    plan: crate::agents::agent_task_scheduler::AgentTaskPlan,
    normalized_args: &[String],
) -> homeboy::core::Result<AgentTaskRetryHandoff> {
    if let Some(replay) = generic_lab_command_replay(&plan)? {
        let primary_workspace = PathBuf::from(&replay.materialization.canonical_root);
        return Ok(AgentTaskRetryHandoff {
            args: replay.normalized_args,
            run_id: record.run_id.clone(),
            plan,
            primary_workspace,
            replays_generic_command: true,
            expected_source_snapshot_identity: Some(replay.materialization.content_identity),
        });
    }
    let primary_workspace = match retry_plan_primary_workspace(&plan) {
        Ok(workspace) => workspace,
        Err(error) => {
            agent_task_lifecycle::record_pre_execution_failure(
                &record.run_id,
                &plan,
                "validate_retry_workspace",
                &error,
            )?;
            return Err(error);
        }
    };
    let serialized_plan = serde_json::to_string(&plan).map_err(|error| {
        Error::internal_json(
            error.to_string(),
            Some("serialize agent-task retry plan for Lab handoff".to_string()),
        )
    })?;
    let agent_task_index = normalized_args
        .iter()
        .position(|arg| arg == "agent-task")
        .ok_or_else(|| {
            Error::internal_unexpected("agent-task retry argv was missing agent-task")
        })?;
    let mut args = retry_handoff_prefix(&normalized_args[..agent_task_index]);
    // A retry executes the original task, not the controller invocation. Carry
    // its checkout through the route request rather than emitting an unsupported
    // global --cwd argument; staging makes it the git-backed Lab primary.
    args.extend([
        "agent-task".to_string(),
        "run-plan".to_string(),
        "--plan".to_string(),
        serialized_plan,
        "--record-run-id".to_string(),
        record.run_id.clone(),
    ]);

    Ok(AgentTaskRetryHandoff {
        args,
        run_id: record.run_id.clone(),
        plan,
        primary_workspace,
        replays_generic_command: false,
        expected_source_snapshot_identity: None,
    })
}

pub(crate) fn validate_generic_lab_command_replay_workspace(
    plan: &homeboy::agents::agent_task_schedule::AgentTaskPlan,
) -> homeboy::core::Result<()> {
    let Some(replay) = generic_lab_command_replay(plan)? else {
        return Ok(());
    };
    let primary_workspace = PathBuf::from(&replay.materialization.canonical_root);
    if homeboy::runner::generic_lab_replay_identity_excludes(
        &replay.materialization.content_identity,
    )
    .is_err()
    {
        return Err(Error::validation_invalid_argument(
            "generic_lab_command_replay",
            "agent-task retry uses a legacy Lab replay identity that cannot attest an immutable transfer artifact",
            Some(primary_workspace.display().to_string()),
            Some(vec!["Reissue the command as a new Lab run to create an immutable replay artifact.".to_string()]),
        ));
    }
    Ok(())
}

fn retry_handoff_prefix(args: &[String]) -> Vec<String> {
    let mut rewritten = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--cwd" || arg == "--path" {
            let _ = iter.next();
            continue;
        }
        if arg.starts_with("--cwd=") || arg.starts_with("--path=") {
            continue;
        }
        rewritten.push(arg.clone());
    }
    rewritten
}

/// Resolve the durable managed worktree a retry task should continue against.
///
/// Returns `Ok(Some(git_root))` when the task carries a Homeboy worktree handle
/// (its recorded `workspace.slug`) that still resolves to an active checkout,
/// `Ok(None)` when the task was never anchored to a managed worktree (so the
/// caller falls back to the recorded `workspace.root`), and a precise
/// recoverable error when the handle is recorded but no longer usable. This is
/// what keeps a cleaned-up ephemeral initial-baseline directory from being
/// mistaken for the canonical continuation workspace (#9195).
fn retry_task_managed_worktree(
    task: &homeboy::agents::agent_task::AgentTaskRequest,
) -> homeboy::core::Result<Option<PathBuf>> {
    let Some(handle) = task
        .workspace
        .slug
        .as_deref()
        .filter(|handle| !handle.trim().is_empty())
    else {
        return Ok(None);
    };

    let Some(record) = homeboy::core::worktree::resolve_workspace_ref_if_present(handle)? else {
        // No Homeboy record for this handle: the task was not anchored to a
        // managed worktree, so leave resolution to the recorded root fallback.
        return Ok(None);
    };

    if !record.state().holds_checkout() {
        return Err(Error::validation_invalid_argument(
            "workspace",
            format!(
                "agent-task retry task '{}' managed worktree '{}' is no longer active; its work is unavailable for continuation",
                task.task_id,
                record.handle()
            ),
            Some(handle.to_string()),
            Some(vec![
                "Recreate the worktree with `homeboy worktree add`, or retry against an explicit replacement workspace.".to_string(),
            ]),
        ));
    }

    let path = PathBuf::from(record.path());
    let git_root = git::repo_root(&path).ok_or_else(|| {
        Error::validation_invalid_argument(
            "workspace",
            format!(
                "agent-task retry task '{}' managed worktree '{}' points at a missing checkout {}",
                task.task_id,
                record.handle(),
                path.display()
            ),
            Some(path.display().to_string()),
            Some(vec![
                "Recreate the worktree with `homeboy worktree add`, or remove the stale record and retry against an explicit replacement workspace.".to_string(),
            ]),
        )
    })?;
    Ok(Some(git_root))
}

fn retry_plan_primary_workspace(
    plan: &homeboy::agents::agent_task_schedule::AgentTaskPlan,
) -> homeboy::core::Result<PathBuf> {
    let mut roots = BTreeSet::new();
    for task in &plan.tasks {
        // The authoritative continuation workspace is the managed worktree the
        // task was recorded against, not whichever `workspace.root` the original
        // plan captured. A pre-provider or gate-failed cook may have run against
        // an ephemeral initial-baseline directory that has since been cleaned
        // up; trusting that path fails retry with "not inside a git checkout"
        // even though the durable worktree record still resolves. Prefer the
        // recorded worktree handle so baseline artifacts stay evidence, never
        // the canonical continuation workspace (#9195).
        if let Some(git_root) = retry_task_managed_worktree(task)? {
            roots.insert(git_root);
            continue;
        }

        if let Some(root) = task_declared_source_root(task) {
            let path = PathBuf::from(root);
            let git_root = git::repo_root(&path).ok_or_else(|| {
                Error::validation_invalid_argument(
                    "workspace",
                    format!(
                        "agent-task retry task '{}' workspace is not inside a git checkout",
                        task.task_id
                    ),
                    Some(path.display().to_string()),
                    Some(vec![
                        "Retry the task from a plan with a git-backed workspace root, or record its managed worktree handle so retry can resolve the durable checkout.".to_string(),
                    ]),
                )
            })?;
            roots.insert(git_root);
        }
    }

    match roots.len() {
        1 => Ok(roots.into_iter().next().expect("one retry workspace")),
        0 => Err(Error::validation_invalid_argument(
            "workspace",
            "agent-task retry --run through Lab cannot rematerialize a task workspace because the original persisted plan has none; the controller cwd cannot become the task primary",
            None,
            Some(vec![
                "Record workspace.root or executor.config.workspace_root in the task plan before retrying.".to_string(),
            ]),
        )),
        _ => Err(Error::validation_invalid_argument(
            "workspace",
            "agent-task retry --run through Lab found multiple task workspaces and cannot choose a primary checkout",
            Some(
                roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Some(vec![
                "Retry a plan whose tasks share one git-backed workspace, or split the tasks into separate retries.".to_string(),
            ]),
        )),
    }
}

fn persist_retry_handoff_preacceptance_failure(
    handoff: &AgentTaskRetryHandoff,
    route_runner_id: Option<&str>,
    error: Error,
) -> Error {
    let selected_runner = route_runner_id
        .map(str::to_string)
        .or_else(|| {
            agent_task_lifecycle::reconcile_status(&handoff.run_id)
                .ok()
                .and_then(|record| record.runner_id().map(str::to_string))
        })
        .unwrap_or_else(|| "selected-lab-runner".to_string());
    let error = durable_lab_preacceptance_transport_error(&handoff.run_id, &selected_runner, error);
    let recovery = format!(
        "Fix the Lab preflight failure, then retry with `homeboy agent-task retry {} --run --runner <runner-id>`.",
        handoff.run_id
    );
    if let Err(record_error) = agent_task_lifecycle::record_pre_execution_failure(
        &handoff.run_id,
        &handoff.plan,
        "detached_lab_handoff_preacceptance",
        &error,
    ) {
        return error.with_hint(format!(
            "{recovery} Homeboy also could not persist the replacement-run failure: {}",
            record_error.message
        ));
    }
    error.with_hint(recovery)
}

fn durable_lab_preacceptance_transport_error(
    run_id: &str,
    selected_runner: &str,
    mut error: Error,
) -> Error {
    if error.code == homeboy::core::ErrorCode::DependencyHydrationFailed
        || error.details["lab_admission_wait_exhausted"] == true
        || error.retryable == Some(false)
    {
        return error;
    }
    error.retryable = Some(true);
    let is_transport = matches!(
        error.code.as_str(),
        "internal.io_error" | "runner.lab_transport_failure"
    ) || error.details.get("daemon_transport_error").is_some();
    if !is_transport {
        return error;
    }
    preacceptance_transport_error(
        run_id,
        selected_runner,
        LabTransportOperation::DispatchCookAttempt,
        LabJobAcceptanceDisposition::NoJobAccepted,
        error,
    )
}

/// Insert one env pair into the overrides, recording the key as secret when
/// the redaction policy considers the key sensitive or the value redacted.
fn insert_lab_env_override(
    overrides: &mut runners::LabJobOverrides,
    policy: &RedactionPolicy,
    name: String,
    value: String,
) -> homeboy::core::Result<()> {
    if policy.is_sensitive_key(&name) || policy.redact_string(&value) != value {
        return Err(Error::validation_invalid_argument(
            "runner-env",
            format!(
                "inline environment value for `{name}` is sensitive; use `--runner-secret-env {name}`"
            ),
            Some(name),
            Some(vec![
                "Configure the runner-owned secret reference and use `--runner-secret-env NAME` instead."
                    .to_string(),
            ]),
        ));
    }
    overrides.env.insert(name, value);
    Ok(())
}

fn validate_explicit_runner_env(
    policy: &RedactionPolicy,
    name: &str,
    value: &str,
) -> homeboy::core::Result<()> {
    if policy.is_sensitive_key(name) || policy.redact_string(value) != value {
        return Err(Error::validation_invalid_argument(
            "runner-env",
            format!(
                "--runner-env {name}=… carries a sensitive value and cannot be persisted or dispatched inline; use `--runner-secret-env {name}`"
            ),
            Some(name.to_string()),
            Some(vec![format!(
                "Configure the runner-owned secret reference and use `--runner-secret-env {name}` instead."
            )]),
        ));
    }
    Ok(())
}

fn lab_job_overrides(cli: &Cli) -> homeboy::core::Result<runners::LabJobOverrides> {
    let mut overrides = runners::LabJobOverrides::default();
    let policy = RedactionPolicy::default();
    let portable_env = portable_test_env(cli)?;

    for (name, value) in portable_env.public_env {
        insert_lab_env_override(&mut overrides, &policy, name, value)?;
    }
    // References name the runner-owned secret_env entries. They never read the
    // controller environment and are the only secret data retained by deferral.
    overrides
        .secret_env_names
        .extend(portable_env.secret_env.into_keys());

    for raw in &cli.runner_env {
        let (name, value) = parse_lab_env_pair("runner-env", raw)?;
        validate_explicit_runner_env(&policy, &name, &value)?;
        insert_lab_env_override(&mut overrides, &policy, name, value)?;
    }

    for name in &cli.runner_secret_env {
        let name = validate_lab_env_name("runner-secret-env", name)?;
        overrides.secret_env_names.push(name);
    }

    if let Some(raw_json) = cli.lab_env_json.as_deref() {
        let value: serde_json::Value = serde_json::from_str(raw_json).map_err(|err| {
            Error::validation_invalid_argument(
                "lab-env-json",
                format!("--lab-env-json must be a JSON object: {err}"),
                Some(raw_json.to_string()),
                None,
            )
        })?;
        let object = value.as_object().ok_or_else(|| {
            Error::validation_invalid_argument(
                "lab-env-json",
                "--lab-env-json must be a JSON object of string or null values",
                Some(raw_json.to_string()),
                None,
            )
        })?;
        for (name, value) in object {
            let name = validate_lab_env_name("lab-env-json", name)?;
            let value = match value {
                serde_json::Value::String(value) => value.clone(),
                serde_json::Value::Null => String::new(),
                _ => {
                    return Err(Error::validation_invalid_argument(
                        "lab-env-json",
                        format!("--lab-env-json value for `{name}` must be a string or null"),
                        Some(value.to_string()),
                        None,
                    ));
                }
            };
            insert_lab_env_override(&mut overrides, &policy, name, value)?;
        }
    }

    overrides.secret_env_names.sort();
    overrides.secret_env_names.dedup();
    overrides.workspace_root = cli
        .runner_workspace_root
        .as_ref()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    Ok(overrides)
}

/// The test manifest, not the ambient controller, owns portable environment.
/// This runs before direct Lab dispatch and deferred-plan persistence.
fn portable_test_env(
    cli: &Cli,
) -> homeboy::core::Result<homeboy_core::extension::test::PortableTestEnv> {
    let Commands::Review(review) = &cli.command else {
        return Ok(homeboy_core::extension::test::PortableTestEnv {
            public_env: Vec::new(),
            secret_env: Default::default(),
        });
    };
    let Some(crate::commands::review::ReviewCommand::Test(args)) = review.command.as_ref() else {
        return Ok(homeboy_core::extension::test::PortableTestEnv {
            public_env: Vec::new(),
            secret_env: Default::default(),
        });
    };
    let context = crate::commands::source_command::resolve_source_context(
        &args.comp,
        &args.setting_args,
        &args.extension_override,
        Some(homeboy_extension_contract::ExtensionCapability::Test),
    )?;
    homeboy_core::extension::test::portable_env(&context.component)
}

fn parse_lab_env_pair(source: &str, raw: &str) -> homeboy::core::Result<(String, String)> {
    let (name, value) = raw.split_once('=').ok_or_else(|| {
        Error::validation_invalid_argument(
            source,
            format!("--{source} expects KEY=VALUE"),
            Some(raw.to_string()),
            None,
        )
    })?;
    Ok((validate_lab_env_name(source, name)?, value.to_string()))
}

fn validate_lab_env_name(source: &str, name: &str) -> homeboy::core::Result<String> {
    let name = name.trim();
    if name.is_empty()
        || name.contains('=')
        || !name
            .chars()
            .all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
    {
        return Err(Error::validation_invalid_argument(
            source,
            format!("--{source} environment names must be non-empty ASCII identifiers"),
            Some(name.to_string()),
            None,
        ));
    }
    Ok(name.to_string())
}

/// Warn before N provider attempts run on the controller instead of the Lab.
///
/// Batch fanout is the command most likely to overwhelm a controller, so it is
/// covered here alongside `cook`. When a Lab runner was looked for and none was
/// eligible, the readiness verdict carries the only explanation of why, and its
/// remediation commands are the operator's shortest path back to the Lab.
fn agent_task_local_fanout_warning(
    command: &Commands,
    readiness: Option<&homeboy::core::parsed_command_preflight::LabReadinessSnapshot>,
) -> Option<String> {
    use crate::commands::agent_task::{AgentTaskArgs, AgentTaskCommand};

    let (label, concurrency, task_count) = match command {
        Commands::AgentTask(AgentTaskArgs {
            command: AgentTaskCommand::Cook(args),
        }) => {
            let tasks = args.dispatch.tasks.len()
                + usize::from(args.dispatch.prompt.is_some())
                + usize::from(args.dispatch.core.tasks_json.is_some());
            if args.dispatch.concurrency <= 1 && tasks <= 1 {
                return None;
            }
            (
                "agent-task cook local fanout",
                args.dispatch.concurrency.to_string(),
                tasks.to_string(),
            )
        }
        _ => return None,
    };

    let mut warning = format!(
        "HOMEBOY_LOCAL_FANOUT_WARNING: {label} will execute on this controller with concurrency={concurrency}, tasks={task_count}, execution_location=local. Use --runner <runner-id> or --placement lab to prevent local provider fanout."
    );
    if let Some(readiness) = readiness {
        for reason in &readiness.reasons {
            warning.push_str(&format!(" lab_unavailable_reason={reason}"));
        }
        for remediation in &readiness.remediation_commands {
            warning.push_str(&format!(" remediation=`{remediation}`"));
        }
    }
    Some(warning)
}

fn inject_lab_changed_files(
    command: &Commands,
    normalized_args: &[String],
) -> homeboy::core::Result<Option<Vec<String>>> {
    let Commands::Review(args) = command else {
        return Ok(None);
    };
    let Some(component_args) = args.lab_changed_scope_component_args() else {
        return Ok(None);
    };
    if has_lab_changed_files_json(normalized_args) {
        return Ok(None);
    }

    let target = component::resolve_target(TargetSpec::new(
        component_args.component.as_deref(),
        component_args.path.as_deref(),
    ))?;
    let source_path = target.source_path.to_string_lossy();
    let changed_files = git::get_dirty_files(&source_path)?;
    let payload = serde_json::to_string(&changed_files).map_err(|error| {
        homeboy::core::Error::internal_unexpected(format!(
            "failed to encode Lab changed-file payload: {error}"
        ))
    })?;

    let mut rewritten = Vec::with_capacity(normalized_args.len() + 2);
    let insert_at = normalized_args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(normalized_args.len());
    rewritten.extend_from_slice(&normalized_args[..insert_at]);
    rewritten.push("--lab-changed-files-json".to_string());
    rewritten.push(payload);
    rewritten.extend_from_slice(&normalized_args[insert_at..]);
    Ok(Some(rewritten))
}

fn has_lab_changed_files_json(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "--lab-changed-files-json" || arg.starts_with("--lab-changed-files-json=")
    })
}

fn placement_outcome_target<'a>(
    retry_run_id: Option<&'a str>,
    detached_run_id: Option<&'a str>,
) -> Option<ExecutionPlacementOutcomeTarget<'a>> {
    retry_run_id
        .or(detached_run_id)
        .map(|run_id| ExecutionPlacementOutcomeTarget::AgentTaskLifecycle { run_id })
}

mod local_detach;
mod rig_source;
use rig_source::*;
pub(crate) fn is_runs_list_runner_option(args: &[String]) -> bool {
    let Some(runs_index) = args.iter().position(|arg| arg == "runs") else {
        return false;
    };
    let Some(list_index) = args.iter().position(|arg| arg == "list") else {
        return false;
    };

    list_index > runs_index
        && args.iter().enumerate().any(|(index, arg)| {
            index > list_index && (arg == "--runner" || arg.starts_with("--runner="))
        })
}

fn is_command_local_runner_option(command: &Commands) -> bool {
    match command {
        Commands::Runs(args) if args.has_command_local_runner_option() => true,
        Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
            command: crate::commands::agent_task::AgentTaskCommand::Doctor(_),
        }) => true,
        // This command coordinates its own sync and runner executions. Routing
        // the coordinator itself would make its child executions re-enter Lab.
        Commands::Extension(args) => args.owns_runner_execution(),
        _ => false,
    }
}

fn write_offloaded_stdout(path: &str, stdout: &str) -> homeboy::core::Result<()> {
    write_output_file(path, stdout)
}

pub(crate) fn lab_offload_command(
    command: &Commands,
) -> homeboy::core::Result<Option<runners::LabOffloadCommand>> {
    let Some(route_contract) = command.lab_route_contract()? else {
        return Ok(None);
    };
    Ok(Some(lab_routing::lab_offload_command_from_route_contract(
        route_contract,
    )))
}

fn unscoped_provider_discovery_is_controller_local(cli: &Cli) -> bool {
    matches!(
        (&cli.command, cli.runner.as_deref(), cli.placement),
        (
            Commands::AgentTask(crate::commands::agent_task::AgentTaskArgs {
                command: crate::commands::agent_task::AgentTaskCommand::Providers(_),
            }),
            None,
            homeboy::cli_surface::Placement::Auto,
        )
    )
}

pub(crate) fn controller_owns_agent_task_lifecycle_command(
    cli: &Cli,
) -> homeboy::core::Result<bool> {
    use crate::commands::agent_task::AgentTaskCommand;

    if let Commands::Runs(args) = &cli.command {
        if args.workflow_reader_id().is_some() || args.workflow_discovery() {
            return Ok(true);
        }
        if let Some(run_id) = args.logs_run_id() {
            let store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
            return agent_task_lifecycle::run_record_exists_resolved_in_store(&store, run_id);
        }
        return match args.cook_reader_id() {
            Some(id) => crate::commands::runs::cook::owns(id),
            None => Ok(false),
        };
    }
    let Commands::AgentTask(agent_task) = &cli.command else {
        return Ok(false);
    };
    let run_id = match &agent_task.command {
        AgentTaskCommand::Run(args)
            if agent_task_lifecycle::exact_record(&args.run_id)
                .ok()
                .is_some_and(|record| {
                    agent_task_lifecycle::is_unmaterialized_cook_admission(&record)
                }) =>
        {
            Some(&args.run_id)
        }
        AgentTaskCommand::List(_) => return Ok(true),
        AgentTaskCommand::Recover(args) => Some(&args.id),
        AgentTaskCommand::Status(args)
            if args.batch.is_some() || args.all || !args.more_run_ids.is_empty() =>
        {
            return Ok(true)
        }
        AgentTaskCommand::Status(args)
            if !args.exact
                && crate::agents::agent_task_service::is_github_pull_request_url(&args.run_id) =>
        {
            return Ok(
                crate::agents::agent_task_service::resolve_published_cook_id(&args.run_id)?
                    .is_some(),
            );
        }
        AgentTaskCommand::Status(args) => Some(&args.run_id),
        AgentTaskCommand::Diagnose(args) => Some(&args.run_id),
        AgentTaskCommand::Review(args) => Some(&args.run_id),
        AgentTaskCommand::Retry(args) => Some(&args.run_id),
        AgentTaskCommand::Reconcile(args) => args.run_id.as_ref(),
        _ => None,
    };
    let Some(run_id) = run_id else {
        return Ok(false);
    };
    let lifecycle_store = agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()?;
    let present =
        agent_task_lifecycle::run_record_exists_resolved_in_store(&lifecycle_store, run_id)?;
    if !present
        && crate::commands::utils::resource_policy::is_cook_id_route(&cli.command)
        && (crate::agents::agent_task_service::recipe_exists(run_id)?
            || crate::agents::agent_task_service::load_recipe_for_attempt(run_id, None)?.is_some())
    {
        return Ok(true);
    }
    // Exact agent-task identity takes precedence over a workflow-shaped ID.
    if present && !matches!(&agent_task.command, AgentTaskCommand::Retry(_)) {
        return Ok(true);
    }
    // A cook-batch parent is a controller workflow instance (#17708).
    if run_id.starts_with("wf-")
        && matches!(
            &agent_task.command,
            AgentTaskCommand::Status(_) | AgentTaskCommand::Diagnose(_)
        )
    {
        return Ok(true);
    }
    if !present {
        return Ok(false);
    }
    if let AgentTaskCommand::Retry(args) = &agent_task.command {
        if args.run {
            let record = agent_task_lifecycle::reconcile_status_in_store(
                &lifecycle_store,
                run_id,
                agent_task_lifecycle::AgentTaskStatusOptions::default(),
                false,
            )?
            .record;
            return Ok(record.cook_id().is_some()
                || (record.state().is_terminal()
                    && agent_task_lifecycle::is_unmaterialized_cook_admission(&record)));
        }
    }
    Ok(true)
}

fn lab_offload_command_for_materialized_args(
    args: &[String],
) -> homeboy::core::Result<Option<runners::LabOffloadCommand>> {
    let cli = Cli::try_parse_from(args).map_err(|error| {
        Error::validation_invalid_argument(
            "agent-task run",
            format!("build materialized Lab run-plan: {error}"),
            None,
            None,
        )
    })?;
    lab_offload_command(&cli.command)
}

fn lab_route_source_path_args(
    command: &Commands,
    normalized_args: &[String],
    capture_mutation_patch: bool,
) -> Option<Vec<String>> {
    if capture_mutation_patch || command_prefers_controller_source_path(command) {
        if let Some(rewritten) = rewrite_component_target_to_path(command, normalized_args) {
            return Some(rewritten);
        }
    }

    bind_git_review_source_path(command, normalized_args)
        .or_else(|| rewrite_ad_hoc_lab_workspace_to_path(command, normalized_args))
}

/// Scoped umbrella review and batch need the Git repository of the effective
/// target, not the controller's ambient working directory. Keep the component
/// ID in the argv, but bind the runner to the staged checkout with `--path`.
fn bind_git_review_source_path(command: &Commands, args: &[String]) -> Option<Vec<String>> {
    use crate::commands::review::ReviewCommand;

    let Commands::Review(review) = command else {
        return None;
    };
    match &review.command {
        None if review.changed.changed_since().is_some() => {}
        Some(ReviewCommand::Batch(_)) => {}
        _ => return None,
    }
    let target = review.effective_component_args();
    if target.path.is_some() {
        return None;
    }
    let component = target.load().ok()?;
    if let Some(id) = &target.component {
        // A positional directory is a controller path rather than an ID.
        if id != &component.id {
            return Some(strip_component_target_args(args, id, &component.local_path));
        }
    }
    Some(insert_path_arg_before_passthrough(
        args,
        &component.local_path,
    ))
}

fn command_prefers_controller_source_path(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Review(crate::commands::review::ReviewArgs {
            command: Some(
                crate::commands::review::ReviewCommand::Lint(_)
                    | crate::commands::review::ReviewCommand::Test(_)
            ),
            ..
        })
    )
}

/// When a review lint or test command targets a component by id
/// (positionally or via `--component`/`--components`), resolve that component to
/// its on-disk source path and rewrite the offload args to `--path <source>`.
///
/// The Lab offload patch-capture pipeline (`lab_offload_source_path` →
/// workspace sync → before/after diff) keys entirely off the resolved source
/// path. A bare positional component id resolves to the controller working
/// directory for the sync/diff, but on the remote runner it re-resolves to the
/// runner's registered component checkout — so write fixes land outside the
/// captured workspace and no patch is produced (#4315). Rewriting to `--path`
/// makes the synced workspace, the remote command's working tree, and the
/// captured diff all reference the same directory.
///
/// Returns `None` (leaving args untouched) when there is nothing to rewrite:
/// no component target, an explicit `--path` is already present, the component
/// cannot be resolved, or the command is not a component-targeted lint or test.
fn rewrite_component_target_to_path(
    command: &Commands,
    normalized_args: &[String],
) -> Option<Vec<String>> {
    let (component_id, has_path_override) = match command {
        Commands::Review(args) => match &args.command {
            Some(crate::commands::review::ReviewCommand::Lint(lint_args)) => (
                lint_args.lab_offload_positional_component(),
                lint_args.lab_offload_has_path_override(),
            ),
            Some(crate::commands::review::ReviewCommand::Test(test_args)) => (
                test_args.comp.component.clone(),
                test_args.comp.path.is_some(),
            ),
            _ => return None,
        },
        _ => return None,
    };

    if has_path_override {
        return None;
    }
    let component_id = component_id?;

    let source_path = resolve_component_source_path(&component_id)?;
    Some(strip_component_target_args(
        normalized_args,
        &component_id,
        &source_path,
    ))
}

/// Resolve a component id to its canonical on-disk source path. Returns `None`
/// when resolution fails so the caller can fall back to the original args and
/// let the normal offload path surface any downstream error.
fn resolve_component_source_path(component_id: &str) -> Option<String> {
    let target = component::resolve_target(TargetSpec::new(Some(component_id), None)).ok()?;
    Some(target.source_path.to_string_lossy().to_string())
}

/// Lab sync already materializes the controller CWD when no explicit source path
/// is supplied. For component commands, make that implicit source explicit so
/// the runner re-enters the command through `--path <runner-workspace>` and can
/// synthesize an ad-hoc component instead of requiring registry state there.
fn rewrite_ad_hoc_lab_workspace_to_path(
    command: &Commands,
    normalized_args: &[String],
) -> Option<Vec<String>> {
    let contract = command.lab_contract()?;
    let plan = lab_routing::lab_route_plan_from_contract(contract);
    if plan.source_materialization != CommandSourceMaterialization::ControllerCwdAsPathArg {
        return None;
    }

    let needs_path = matches!(
        command,
        Commands::Review(args)
            if args.nested_component_args().is_some_and(|component| {
                component.component.is_none() && component.path.is_none()
            })
    );
    if !needs_path {
        return None;
    }

    let source_path = std::env::current_dir().ok()?;
    Some(insert_path_arg_before_passthrough(
        normalized_args,
        &source_path.to_string_lossy(),
    ))
}

fn insert_path_arg_before_passthrough(
    normalized_args: &[String],
    source_path: &str,
) -> Vec<String> {
    let mut rewritten = Vec::with_capacity(normalized_args.len() + 2);
    let mut inserted = false;
    for arg in normalized_args {
        if !inserted && arg == "--" {
            rewritten.push("--path".to_string());
            rewritten.push(source_path.to_string());
            inserted = true;
        }
        rewritten.push(arg.clone());
    }
    if !inserted {
        rewritten.push("--path".to_string());
        rewritten.push(source_path.to_string());
    }
    rewritten
}

/// Drop component-targeting args (the bare positional id and any
/// `-c`/`--component`/`--components` flags) and append `--path <source_path>`.
fn strip_component_target_args(
    normalized_args: &[String],
    component_id: &str,
    source_path: &str,
) -> Vec<String> {
    let mut rewritten = Vec::with_capacity(normalized_args.len() + 1);
    let mut iter = normalized_args.iter().peekable();
    let mut passthrough = false;
    let mut positional_stripped = false;
    while let Some(arg) = iter.next() {
        if rewritten.is_empty() {
            rewritten.push(arg.clone());
            continue;
        }
        if passthrough {
            rewritten.push(arg.clone());
            continue;
        }
        if arg == "--" {
            passthrough = true;
            rewritten.push(arg.clone());
            continue;
        }
        // Flagged component selectors that consume a following value.
        if arg == "-c" || arg == "--component" || arg == "--components" {
            let _ = iter.next();
            continue;
        }
        // Inline `--component=<id>` / `--components=<list>` / `-c<id>` forms.
        if arg.starts_with("--component=")
            || arg.starts_with("--components=")
            || (arg.starts_with("-c") && arg.len() > 2 && !arg.starts_with("--"))
        {
            continue;
        }
        // The bare positional component token (strip only the first match so an
        // unrelated later argument that happens to equal the id is preserved).
        if !positional_stripped && !arg.starts_with('-') && arg == component_id {
            positional_stripped = true;
            continue;
        }
        rewritten.push(arg.clone());
    }
    insert_path_arg_before_passthrough(&rewritten, source_path)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod workflow_read_routing_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parsed_workflow_reads_are_controller_local_and_observations_are_unchanged() {
        for argv in [
            vec!["homeboy", "runs", "show", "wf-x"],
            vec!["homeboy", "runs", "watch", "wf-x"],
            vec!["homeboy", "runs", "list", "--kind", "workflow"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap();
            assert!(controller_owns_agent_task_lifecycle_command(&cli).unwrap());
            let normalized = argv.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert_eq!(
                route_after_parse_with_provenance(&cli, &normalized, None, None, None).unwrap(),
                None
            );
        }
        let cli = Cli::try_parse_from(["homeboy", "runs", "show", "observation-x"]).unwrap();
        assert!(!controller_owns_agent_task_lifecycle_command(&cli).unwrap());
        let Commands::Runs(args) = cli.command else {
            unreachable!()
        };
        assert!(args.workflow_reader_id().is_none());
        assert!(!args.workflow_discovery());
    }
}
