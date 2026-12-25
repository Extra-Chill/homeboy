use clap::Args;
use serde::Serialize;

use homeboy::core::observation::{
    runs_service, FindingListFilter, ObservationStore, RecordedHomeboyFinding,
};

use crate::commands::{runs::RunsOutput, CmdResult};

#[derive(Args, Clone, Default)]
pub struct RunsFindingsArgs {
    /// Observation run ID
    pub run_id: String,
    /// Finding tool, for example lint
    #[arg(long)]
    pub tool: Option<String>,
    /// Finding file path
    #[arg(long)]
    pub file: Option<String>,
    /// Finding fingerprint
    #[arg(long)]
    pub fingerprint: Option<String>,
    /// Maximum findings to return
    #[arg(long, default_value_t = 100)]
    pub limit: i64,
}

#[derive(Serialize)]
pub struct RunsFindingsOutput {
    pub command: &'static str,
    pub run_id: String,
    pub findings: Vec<RecordedHomeboyFinding>,
}

pub fn findings(store: &ObservationStore, args: RunsFindingsArgs) -> CmdResult<RunsOutput> {
    let run_id = args.run_id;
    // Route run lookup through the observation facade so `runs findings` shares
    // the one activity-aware surface: durable label aliases, Lab mirror
    // resolution, and the stable missing-run error with runner guidance (#6768).
    // Filter on the resolved record id — the facade accepts labels, which are
    // not themselves finding `run_id` values.
    let run_id = runs_service::require_run(&store, &run_id)?.id;
    let findings = store
        .list_findings(FindingListFilter {
            run_id: Some(run_id.clone()),
            tool: args.tool,
            file: args.file,
            fingerprint: args.fingerprint,
            limit: Some(args.limit),
        })?
        .into_iter()
        .map(RecordedHomeboyFinding::from)
        .collect();

    Ok((
        RunsOutput::Findings(RunsFindingsOutput {
            command: "runs.findings",
            run_id,
            findings,
        }),
        0,
    ))
}

#[cfg(test)]
mod tests {

    /// The observation store the enclosing isolated home installs.
    ///
    /// A test is the entry point for its own unit of work, so opening once here
    /// is a boundary open, not an ambient one inside production code (#7505).
    fn test_store() -> homeboy::core::observation::ObservationStore {
        homeboy::core::observation::ObservationStore::open_initialized().expect("observation store")
    }
    use homeboy::core::observation::{NewFindingRecord, ObservationStore};
    use homeboy::test_support::with_isolated_home;
    use serde_json::json;

    use super::*;

    fn labeled_run(store: &ObservationStore, label: &str) -> String {
        store
            .start_run(
                homeboy::core::observation::NewRunRecordBuilder::new("bench")
                    .component_id("homeboy")
                    .command(format!(
                        "homeboy workload run --kind bench homeboy --run-id {label}"
                    ))
                    .cwd_path(std::path::Path::new("/tmp/homeboy-fixture"))
                    .homeboy_version("test-version")
                    .rig_id("studio")
                    .metadata(json!({ "requested_run_id": label }))
                    .build(),
            )
            .expect("run")
            .id
    }

    fn record_finding(store: &ObservationStore, run_id: &str) {
        store
            .record_findings(&[NewFindingRecord {
                run_id: run_id.to_string(),
                tool: "lint".to_string(),
                rule: Some("style".to_string()),
                file: Some("src/lib.rs".to_string()),
                line: Some(7),
                severity: Some("error".to_string()),
                fingerprint: Some("lint::style".to_string()),
                message: "style violation".to_string(),
                fixable: None,
                metadata_json: json!({}),
            }])
            .expect("finding");
    }

    #[test]
    fn findings_resolve_record_ids_and_durable_labels_to_the_record_id() {
        // Filtering on the resolved id (not the caller's string) is what makes
        // a durable label return the run's findings instead of an empty list.
        with_isolated_home(|_home| {
            let _xdg = homeboy_core::test_support::EnvVarGuard::unset("XDG_DATA_HOME");
            let store = ObservationStore::open_initialized().expect("store");
            let run_id = labeled_run(&store, "findings-label");
            record_finding(&store, &run_id);

            for requested in ["findings-label", run_id.as_str()] {
                let (output, exit) = findings(
                    &test_store(),
                    RunsFindingsArgs {
                        run_id: requested.to_string(),
                        limit: 100,
                        ..Default::default()
                    },
                )
                .expect("run resolves");

                assert_eq!(exit, 0);
                let RunsOutput::Findings(output) = output else {
                    panic!("expected findings output");
                };
                assert_eq!(output.run_id, run_id, "{requested}");
                assert_eq!(output.findings.len(), 1, "{requested}");
            }

            // `RunsOutput` is not `Debug`, so match rather than `expect_err`.
            let error = match findings(
                &test_store(),
                RunsFindingsArgs {
                    run_id: "definitely-missing-run".to_string(),
                    limit: 100,
                    ..Default::default()
                },
            ) {
                Ok(_) => panic!("expected a missing-run error"),
                Err(error) => error,
            };
            assert!(error.message.contains("run record not found"));
        });
    }
}
