//! `homeboy runs profile`: where CPU goes across recent runs (#18461).

use clap::Args;
use serde::Serialize;

use homeboy::core::observation::ObservationStore;
use homeboy::core::performance_hotspots::{
    resource_profile, ResourceProfile, ResourceProfileQuery,
};

use super::{CmdResult, RunsOutput};

#[derive(Args, Clone, Debug)]
pub struct RunsProfileArgs {
    /// Only runs started within this window (e.g. 24h, 7d).
    #[arg(long, default_value = "24h")]
    pub since: String,
    /// Only instances of this workflow definition.
    #[arg(long)]
    pub workflow: Option<String>,
    /// Only runs of this component.
    #[arg(long)]
    pub component: Option<String>,
    /// Most step or phase names to report (bounded at 200).
    #[arg(long, default_value_t = 30)]
    pub limit: usize,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct RunsProfileOutput {
    pub command: &'static str,
    pub since: String,
    #[serde(flatten)]
    pub profile: ResourceProfile,
}

pub(crate) fn runs_profile(
    store: &ObservationStore,
    args: RunsProfileArgs,
) -> CmdResult<RunsOutput> {
    let since = super::common::since_threshold(&args.since)?;
    let profile = resource_profile(
        store,
        &ResourceProfileQuery {
            since: Some(since.clone()),
            workflow: args.workflow,
            component: args.component,
            limit: args.limit,
        },
    )?;
    Ok((
        RunsOutput::Profile(RunsProfileOutput {
            command: "runs.profile",
            since,
            profile,
        }),
        0,
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use homeboy::core::api_jobs::{JobStatus, JobStore};
    use homeboy::core::daemon::step_job::{
        recorded_step_usage, StepJobRequest, STEP_RECEIPT_CONSUMER,
    };
    use homeboy::core::workflow::{
        advance, Command, Event, FinishedStatus, InstanceState, StepResult, WorkflowDefinition,
    };
    use homeboy::test_support::with_isolated_home;
    use serde_json::json;

    use super::*;

    #[test]
    fn concurrent_workflow_steps_charge_only_their_own_cpu() {
        with_isolated_home(|home| {
            let definition = WorkflowDefinition::from_value(json!({
                "schema": "homeboy/workflow/v1", "id": "cpu-proof",
                "steps": [{"id": "work", "exec": {"program": "/bin/sh"}}]
            }))
            .unwrap();
            let jobs =
                JobStore::open_without_reconciliation(&home.path().join("step-jobs.db")).unwrap();
            homeboy::core::daemon::step_job::register_step_job_driver();
            let service = homeboy::core::daemon::DaemonControllerJobService::new(jobs.clone());
            let store = ObservationStore::open_initialized().unwrap();
            let start = |id: &str, script: &str| {
                let state = InstanceState::new(&definition, id, BTreeMap::new());
                let (state, commands) = advance(&definition, &state, &Event::Start, 0);
                let key = commands
                    .into_iter()
                    .find_map(|command| match command {
                        Command::SubmitStep(step) => Some(step.key),
                        _ => None,
                    })
                    .unwrap();
                store
                    .record_workflow_timing("cpu-proof", false, &state)
                    .unwrap();
                let mut request = StepJobRequest::new(
                    &key,
                    "/bin/sh",
                    vec!["-c".into(), script.into()],
                    home.path().display().to_string(),
                    Default::default(),
                    STEP_RECEIPT_CONSUMER,
                )
                .without_capacity_slot();
                request.root_durable_run_id = Some(id.into());
                let job = service
                    .submit_with_disposition(request.submission().unwrap())
                    .unwrap()
                    .job;
                (state, key, job.id)
            };
            let light = start("wf-cpu-proof-000000000001",
                "touch light-ready; for i in $(seq 400); do [ ! -f release-light ] || exit 0; sleep 0.05; done; exit 1");
            let heavy = start("wf-cpu-proof-000000000002",
                "for i in $(seq 400); do [ ! -f light-ready ] || break; sleep 0.05; done; [ -f light-ready ] || exit 1; i=0; while [ $i -lt 1000000 ]; do i=$((i+1)); done");
            let started = Instant::now();
            let wait = |(state, key, job_id): (InstanceState, String, _)| {
                loop {
                    let job = jobs.get(job_id).unwrap();
                    let phases = store.recorded_phase_spans(&state.instance).unwrap();
                    if job.status.is_terminal() && phases.span("controller.job").is_some() {
                        assert_eq!(job.status, JobStatus::Succeeded);
                        break;
                    }
                    assert!(
                        started.elapsed() < Duration::from_secs(20),
                        "{}: {:?}",
                        state.instance,
                        job.status
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                let now = started.elapsed().as_millis() as u64;
                let usage = recorded_step_usage(&job_id.to_string(), now).unwrap();
                let cpu = usage.cpu_usage_usec as f64 / 1_000_000.0;
                let (state, _) = advance(
                    &definition,
                    &state,
                    &Event::StepFinished(StepResult {
                        key,
                        status: FinishedStatus::Succeeded,
                        usage: Some(usage),
                        error: None,
                        blocker_code: None,
                        recovery: None,
                        outcome: None,
                        output: None,
                        run_id: None,
                        failure_fingerprint: None,
                        started_at_ms: None,
                        finished_at_ms: None,
                    }),
                    now,
                );
                assert!(state.status.is_terminal());
                store
                    .record_workflow_timing("cpu-proof", false, &state)
                    .unwrap();
                (state.instance, cpu)
            };
            // The heavy child has been reaped by this same process while the
            // light child's controller spans are still open.
            let heavy = wait(heavy);
            std::fs::write(home.path().join("release-light"), "").unwrap();
            let light = wait(light);
            assert!(
                heavy.1 > 0.05 && heavy.1 > 4.0 * light.1,
                "{heavy:?} {light:?}"
            );

            let close = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "{a} != {b}");
            let mut total = 0.0;
            for (instance, step_cpu) in [light, heavy] {
                let (RunsOutput::Show(show), _) =
                    super::super::handlers::show_run_in_store(&store, &instance).unwrap()
                else {
                    panic!("runs show output");
                };
                let resources = show.run.resources.unwrap();
                let reported = serde_json::to_value(&resources).unwrap();
                let phases = reported["phases"].as_array().unwrap();
                assert!(phases
                    .iter()
                    .any(|row| row["phase"] == "controller.step.wait_for_child"));
                for row in phases
                    .iter()
                    .filter(|row| row["phase"].as_str().unwrap().starts_with("controller."))
                {
                    close(
                        row["cpu_seconds"].as_f64().unwrap(),
                        row["homeboy_cpu_seconds"].as_f64().unwrap_or_default(),
                    );
                }
                let cpu = reported["cpu_seconds"].as_f64().unwrap();
                close(cpu, step_cpu + resources.overhead.homeboy_cpu_seconds);
                close(
                    cpu,
                    phases
                        .iter()
                        .filter_map(|row| row["cpu_seconds"].as_f64())
                        .sum(),
                );
                close(resources.overhead.workload_cpu_seconds, step_cpu);
                total += cpu;
            }
            let (RunsOutput::Profile(profile), _) = runs_profile(
                &store,
                RunsProfileArgs {
                    since: "24h".into(),
                    workflow: Some("cpu-proof".into()),
                    component: None,
                    limit: 30,
                },
            )
            .unwrap() else {
                panic!("runs profile output");
            };
            assert_eq!(profile.profile.runs_with_usage, 2);
            close(
                serde_json::to_value(&profile.profile).unwrap()["cpu_seconds"]
                    .as_f64()
                    .unwrap(),
                total,
            );
            close(
                profile
                    .profile
                    .phases
                    .iter()
                    .map(|row| row.cpu_seconds_total)
                    .sum(),
                total,
            );
        });
    }
}
