//! Top-level `runs` command dispatch and `RunsArgs` inherent helpers.
//!
//! Routes parsed subcommands to their handlers and provides the global
//! `--runner` guidance surfaced when operators misuse the top-level flag.

use std::path::Path;

use homeboy::core::observation::ObservationStore;
use homeboy::core::paths::PathRoots;
use homeboy::core::Error;

use super::types::{
    RunsArgs, RunsArtifactArgs, RunsArtifactCommand, RunsArtifactGetArgs, RunsArtifactShowArgs,
    RunsArtifactsArgs, RunsCommand, RunsOutput,
};
use super::CmdResult;
use super::{
    compare, distribution, evidence, findings, handlers, hotspots, latest, reconcile, refs, report,
    resources, watch,
};

impl RunsArgs {
    pub(crate) fn logs_run_id(&self) -> Option<&str> {
        match &self.command {
            RunsCommand::Logs(args) => Some(&args.run_id),
            _ => None,
        }
    }

    /// Whether this is a `runs show <id>` invocation eligible for the
    /// compact human summary (i.e. the caller asked for neither `--json`
    /// nor `--format json`).
    pub(crate) fn show_summary_eligible(&self) -> bool {
        if self.workflow_reader_id().is_some() {
            return false;
        }
        match &self.command {
            RunsCommand::Show {
                json,
                presentation,
                field,
                ..
            } => field.is_empty() && !presentation.json_or_flag(*json),
            _ => false,
        }
    }

    /// Whether this is a `runs evidence <id> --dossier` invocation eligible for the
    /// compact human dossier (i.e. the caller asked for neither `--json`
    /// nor `--format json`).
    pub(crate) fn dossier_summary_eligible(&self) -> bool {
        match &self.command {
            RunsCommand::Evidence {
                dossier: true,
                json,
                presentation,
                field,
                ..
            } => field.is_empty() && !presentation.json_or_flag(*json),
            _ => false,
        }
    }

    /// Whether this is a `runs evidence <id> --proof` invocation eligible for the compact
    /// human summary (i.e. the caller asked for neither `--json` nor
    /// `--format json`).
    pub(crate) fn proof_summary_eligible(&self) -> bool {
        match &self.command {
            RunsCommand::Evidence {
                proof: true,
                json,
                presentation,
                field,
                ..
            } => field.is_empty() && !presentation.json_or_flag(*json),
            _ => false,
        }
    }

    pub(crate) fn absorb_global_runner_for_command_option(
        &mut self,
        runner: Option<String>,
    ) -> Option<String> {
        match (&mut self.command, runner) {
            (RunsCommand::List(args), Some(runner_id)) if args.runner.is_none() => {
                args.runner = Some(runner_id);
                None
            }
            (RunsCommand::List(args), Some(runner_id))
                if args.runner.as_deref() == Some(runner_id.as_str()) =>
            {
                None
            }
            (RunsCommand::Find(args), Some(runner_id)) if args.runner.is_none() => {
                args.runner = Some(runner_id);
                None
            }
            (RunsCommand::Find(args), Some(runner_id))
                if args.runner.as_deref() == Some(runner_id.as_str()) =>
            {
                None
            }
            (RunsCommand::Artifacts(args), Some(runner_id)) if args.runner.is_none() => {
                args.runner = Some(runner_id);
                None
            }
            (RunsCommand::Artifacts(args), Some(runner_id))
                if args.runner.as_deref() == Some(runner_id.as_str()) =>
            {
                None
            }
            (
                RunsCommand::Artifact(RunsArtifactArgs {
                    command: RunsArtifactCommand::Get(args),
                }),
                Some(runner_id),
            ) if args.runner.is_none() => {
                args.runner = Some(runner_id);
                None
            }
            (
                RunsCommand::Artifact(RunsArtifactArgs {
                    command: RunsArtifactCommand::Get(args),
                }),
                Some(runner_id),
            ) if args.runner.as_deref() == Some(runner_id.as_str()) => None,
            (_, runner) => runner,
        }
    }

    pub(crate) fn is_artifacts(&self) -> bool {
        matches!(self.command, RunsCommand::Artifacts(_))
    }

    pub(crate) fn is_find(&self) -> bool {
        matches!(self.command, RunsCommand::Find(_))
    }

    /// Whether this is a `runs find` invocation eligible for the compact human
    /// summary (the caller did not pass `--json`).
    pub(crate) fn find_summary_eligible(&self) -> bool {
        matches!(&self.command, RunsCommand::Find(args) if !args.json)
    }

    /// Split `runs compare --format=table` and markdown `runs report`
    /// invocations (raw markdown) from every other runs invocation (JSON
    /// envelope).
    pub(crate) fn into_markdown(self) -> Result<RunsMarkdown, Self> {
        let markdown = match self.command {
            RunsCommand::Compare(compare) if compare::is_table_mode(&compare) => {
                RunsMarkdownCommand::Compare(compare)
            }
            RunsCommand::Report(report_args) if report::is_markdown_mode(&report_args) => {
                RunsMarkdownCommand::Report(report_args)
            }
            command => return Err(Self { command, ..self }),
        };
        Ok(RunsMarkdown(markdown))
    }

    pub(crate) fn into_artifact_show(self) -> Result<RunsArtifactShowArgs, Self> {
        match self.command {
            RunsCommand::Artifact(RunsArtifactArgs {
                command: RunsArtifactCommand::Show(args),
            }) => Ok(args),
            _ => Err(self),
        }
    }

    pub(crate) fn is_bundle_export(&self) -> bool {
        matches!(self.command, RunsCommand::Export(_))
    }

    pub(crate) fn artifact_destination_conflicts_with(&self, json_output: &Path) -> bool {
        let RunsCommand::Artifact(args) = &self.command else {
            return false;
        };
        let destination = match &args.command {
            RunsArtifactCommand::Get(args) => args.output.as_deref(),
            RunsArtifactCommand::GetHandle(args) => args.output.as_deref(),
            _ => None,
        };
        let resolve = |path: &Path| {
            let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
            let resolved = homeboy::core::engine::invocation::canonical_budget_path(&absolute);
            homeboy::core::paths::normalize_local_path(resolved)
        };
        destination.is_some_and(|path| resolve(path) == resolve(json_output))
    }

    pub(crate) fn is_artifact_get(&self) -> bool {
        matches!(
            self.command,
            RunsCommand::Artifact(RunsArtifactArgs {
                command: RunsArtifactCommand::Get(_),
            })
        )
    }

    pub(crate) fn has_command_local_runner_option(&self) -> bool {
        matches!(
            self.command,
            RunsCommand::Artifacts(RunsArtifactsArgs {
                runner: Some(_),
                ..
            }) | RunsCommand::Find(super::find::RunsFindArgs {
                runner: Some(_),
                ..
            }) | RunsCommand::Artifact(RunsArtifactArgs {
                command: RunsArtifactCommand::Get(RunsArtifactGetArgs {
                    runner: Some(_),
                    ..
                }),
            }) | RunsCommand::Artifact(RunsArtifactArgs {
                command: RunsArtifactCommand::Attach(_),
            })
        )
    }

    fn global_runner_guidance(&self, runner_id: &str) -> (String, Vec<String>) {
        match &self.command {
            RunsCommand::List(_) => (
                format!(
                    "Use the runs-list runner option after the subcommand: `homeboy runs list --runner {runner_id}`."
                ),
                vec![
                    "The top-level --runner flag is reserved for Lab offload commands, not observation-store queries.".to_string(),
                    format!("Run `homeboy runs list --runner {runner_id}` to query the connected runner daemon."),
                ],
            ),
            RunsCommand::Show { run_id, .. }
            | RunsCommand::Evidence { run_id, .. }
            | RunsCommand::Env { run_id } => (
                format!(
                    "Lab-offloaded run records are mirrored locally; inspect run `{run_id}` with `homeboy runs show {run_id}` without --runner."
                ),
                vec![
                    format!("Run `homeboy runs show {run_id}` to inspect the mirrored local run record."),
                    format!("Run `homeboy runs artifacts {run_id}` to list mirrored artifact records."),
                    "Use `homeboy runs artifact get <run-id> <artifact-id>` for retrievable runner artifacts recorded in the local observation store.".to_string(),
                ],
            ),
            RunsCommand::Artifact(_) => (
                "Runner artifact commands use the local mirrored observation store; rerun without top-level --runner.".to_string(),
                vec![
                    "Run `homeboy runs artifacts <run-id>` without --runner to find the artifact id.".to_string(),
                    "Run `homeboy runs artifact get <run-id> <artifact-id>` without --runner to retrieve a recorded runner artifact.".to_string(),
                ],
            ),
            _ => (
                "The top-level --runner flag is reserved for Lab offload commands; runs queries inspect the local observation store unless a subcommand documents its own --runner option.".to_string(),
                vec![
                    "Omit top-level --runner for local mirrored run records.".to_string(),
                    "Use `homeboy runs list --runner <id>` only when listing runs from a connected runner daemon.".to_string(),
                ],
            ),
        }
    }
}

pub fn run(args: RunsArgs) -> CmdResult<RunsOutput> {
    if let RunsCommand::Interventions { since, limit } = &args.command {
        let since = since
            .as_deref()
            .map(|value| {
                let duration = crate::commands::utils::watch::parse_duration("--since", value)?;
                chrono::Duration::from_std(duration)
                    .ok()
                    .and_then(|duration| chrono::Utc::now().checked_sub_signed(duration))
                    .map(|time| time.to_rfc3339())
                    .ok_or_else(|| {
                        homeboy::core::Error::validation_invalid_argument(
                            "since",
                            "duration is out of range",
                            Some(value.into()),
                            None,
                        )
                    })
            })
            .transpose()?;
        let store = ObservationStore::open_readonly()?;
        return Ok((
            RunsOutput::Cook(serde_json::json!(
                store.interventions(since.as_deref(), *limit)?
            )),
            0,
        ));
    }
    if let RunsCommand::List(list) = &args.command {
        super::cook::validate_discovery(list)?;
    }
    if args.workflow_reader_id().is_some() || args.workflow_discovery() {
        return super::workflow::run(args);
    }
    if args.cook_discovery() {
        let RunsCommand::List(list) = args.command else {
            unreachable!()
        };
        return super::cook::discover(list).map(|(value, code)| (RunsOutput::Cook(value), code));
    }
    // Lease release and in-step artifact registration act on the rig lease and
    // the active run's manifest; neither reads the observation store.
    if let RunsCommand::Resources(resources::RunsResourcesArgs {
        release_lock: Some(rig_id),
        force,
        ..
    }) = &args.command
    {
        let roots = PathRoots::from_environment()?;
        return resources::release_rig_lock(roots.config(), rig_id, *force);
    }
    if let RunsCommand::Artifact(RunsArtifactArgs {
        command: RunsArtifactCommand::Register(register),
    }) = &args.command
    {
        return handlers::artifact_register(register);
    }
    // Durable events must not depend on opening the observation store.
    if let RunsCommand::Logs(args) = args.command {
        return super::logs(args).map(|(events, code)| (RunsOutput::Cook(events), code));
    }
    // Boundary: one `homeboy runs` invocation is one unit of work, so the
    // observation store is opened exactly once here and handed to the handlers
    // below so a single command never resolves several independent stores
    // (#7505).
    let roots = PathRoots::from_environment()?;
    let store = if matches!(
        &args.command,
        RunsCommand::Artifact(RunsArtifactArgs {
            command: RunsArtifactCommand::List(_),
        })
    ) {
        ObservationStore::open_readonly_in_roots(&roots)?
    } else {
        ObservationStore::open_initialized_in_roots(&roots)?
    };
    match args.command {
        RunsCommand::Interventions { .. } => unreachable!("interventions dispatched above"),
        RunsCommand::Logs(_) => unreachable!("durable logs dispatched before opening the store"),
        RunsCommand::List(args) => handlers::list_runs(&store, args, "runs.list"),
        RunsCommand::Distribution(args) => {
            distribution::runs_distribution(&store, args, "runs.distribution")
        }
        RunsCommand::LatestRun(args) => latest::latest_run(args),
        RunsCommand::Find(args) => super::find::find(&store, args),
        RunsCommand::Compare(args) => compare::compare_runs(&store, args),
        RunsCommand::Hotspots(args) => hotspots::runs_hotspots(&store, args),
        RunsCommand::Profile(args) => super::profile::runs_profile(&store, args),
        RunsCommand::Friction(args) => super::friction::friction(&store, args),
        RunsCommand::Reconcile(args) => reconcile::reconcile_runs(&store, args),
        RunsCommand::Watch(args) => watch::watch_run(&store, args),
        RunsCommand::Cancel { run_id, reason } => {
            let result = handlers::cancel_run(&store, &run_id)?;
            homeboy::core::observation::store::record_intervention(
                &store,
                &run_id,
                "runs cancel",
                reason.as_deref(),
            )?;
            Ok(result)
        }
        RunsCommand::Show {
            run_id,
            json: _,
            presentation: _,
            field,
        } => {
            let (output, exit_code) = handlers::show_run_in_store(&store, &run_id)?;
            if field.is_empty() {
                Ok((output, exit_code))
            } else {
                handlers::apply_field_selection(output, &field)
            }
        }
        RunsCommand::Evidence {
            run_id,
            full,
            kind,
            task,
            failure_only,
            field,
            proof,
            dossier,
            json: _,
            presentation: _,
        } => {
            let (output, exit_code) = if proof || dossier {
                evidence::project(&store, &run_id, full, proof, dossier)?
            } else {
                evidence::evidence_from_args(
                    &store,
                    super::cook::EvidenceArgs {
                        run_id,
                        full,
                        kind,
                        task,
                        failure_only,
                    },
                )?
            };
            if field.is_empty() {
                Ok((output, exit_code))
            } else {
                handlers::apply_field_selection(output, &field)
            }
        }
        RunsCommand::Env { run_id } => handlers::env(&store, &run_id),
        RunsCommand::Artifacts(args) => handlers::artifacts_from_args(&store, args),
        RunsCommand::Artifact(args) => handlers::artifact_command(&store, args),
        RunsCommand::Findings(args) => findings::findings(&store, args),
        RunsCommand::Export(args) => super::bundle::export_runs(&store, args),
        RunsCommand::Import(args) => super::bundle::import_runs(&store, args),
        RunsCommand::Refs(args) => refs::runs_refs(&store, args),
        RunsCommand::Resources(args) => {
            resources::runs_resources_in_store(&store, roots.config(), args)
        }
        RunsCommand::Report(args) => {
            report::run(args).map(|(output, exit_code)| (RunsOutput::Report(output), exit_code))
        }
    }
}

pub(crate) fn global_runner_error(args: &RunsArgs, runner_id: &str) -> Error {
    let (message, hints) = args.global_runner_guidance(runner_id);
    Error::validation_invalid_argument("runner", message, Some(runner_id.to_string()), Some(hints))
}

/// A runs invocation that renders raw markdown instead of a JSON envelope.
pub(crate) struct RunsMarkdown(RunsMarkdownCommand);

enum RunsMarkdownCommand {
    Compare(compare::RunsCompareArgs),
    Report(report::ReportArgs),
}

pub(crate) fn run_markdown(markdown: RunsMarkdown) -> CmdResult<String> {
    // Same boundary rule as `run`: one invocation, one store (#7505).
    let roots = PathRoots::from_environment()?;
    let store = ObservationStore::open_initialized_in_roots(&roots)?;
    match markdown.0 {
        RunsMarkdownCommand::Compare(args) => compare::run_markdown(&store, args),
        RunsMarkdownCommand::Report(args) => report::run_markdown(args),
    }
}

#[cfg(test)]
mod presentation_tests {
    use super::RunsArgs;
    use clap::Parser;

    /// Minimal CLI wrapper so these tests exercise the real clap surface
    /// (including the flattened `PresentationArgs`) rather than a hand-built
    /// `RunsCommand` value.
    #[derive(Parser)]
    struct RunsCli {
        #[command(flatten)]
        runs: RunsArgs,
    }

    fn parse(args: &[&str]) -> RunsArgs {
        RunsCli::try_parse_from(args)
            .expect("runs args should parse")
            .runs
    }

    #[test]
    fn cook_event_page_serializes_as_the_canonical_payload() {
        let page =
            serde_json::json!({"schema": "homeboy/control-plane-event-page/v1", "events": []});
        assert_eq!(
            serde_json::to_value(super::RunsOutput::Cook(page.clone())).unwrap(),
            page,
        );
    }

    #[test]
    fn summary_eligibility_follows_projection_and_json_presentation() {
        // (argv, show, proof, dossier) eligibility.
        let cases: &[(&[&str], bool, bool, bool)] = &[
            (&["runs", "show", "run-1"], true, false, false),
            (&["runs", "evidence", "run-1"], false, false, false),
            (
                &["runs", "evidence", "run-1", "--proof"],
                false,
                true,
                false,
            ),
            (
                &["runs", "evidence", "run-1", "--dossier"],
                false,
                false,
                true,
            ),
            (&["runs", "show", "run-1", "--json"], false, false, false),
            (
                &["runs", "show", "run-1", "--format", "json"],
                false,
                false,
                false,
            ),
            (
                &["runs", "show", "run-1", "--json", "--format=json"],
                false,
                false,
                false,
            ),
            (
                &["runs", "show", "run-1", "--format=json", "-q", "$.status"],
                false,
                false,
                false,
            ),
            (
                &["runs", "show", "run-1", "--format", "auto"],
                true,
                false,
                false,
            ),
            (
                &["runs", "show", "run-1", "--format", "markdown"],
                true,
                false,
                false,
            ),
            (
                &["runs", "show", "run-1", "--format", "text"],
                true,
                false,
                false,
            ),
            (
                &["runs", "evidence", "run-1", "--proof", "--json"],
                false,
                false,
                false,
            ),
            (
                &["runs", "evidence", "run-1", "--proof", "--format", "json"],
                false,
                false,
                false,
            ),
            (
                &["runs", "evidence", "run-1", "--dossier", "--json"],
                false,
                false,
                false,
            ),
            (
                &["runs", "evidence", "run-1", "--dossier", "--format", "json"],
                false,
                false,
                false,
            ),
            // `--detail` never changes the presentation; format is the only knob.
            (
                &["runs", "show", "run-1", "--detail", "full"],
                true,
                false,
                false,
            ),
            (
                &["runs", "show", "run-1", "--detail", "summary", "--json"],
                false,
                false,
                false,
            ),
        ];
        for (argv, show, proof, dossier) in cases {
            let args = parse(argv);
            assert_eq!(args.show_summary_eligible(), *show, "{argv:?} show");
            assert_eq!(args.proof_summary_eligible(), *proof, "{argv:?} proof");
            assert_eq!(
                args.dossier_summary_eligible(),
                *dossier,
                "{argv:?} dossier"
            );
        }
    }

    #[test]
    fn report_subcommands_parse_under_runs() {
        let report = parse(&[
            "runs",
            "report",
            "failure-digest",
            "--output-dir",
            "artifacts",
            "--results",
            r#"{"audit":"pass"}"#,
        ]);
        assert!(report.into_markdown().is_ok());
    }
}
