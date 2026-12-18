//! Candidate comparison, including for candidates that predate base admission.
use super::*;
use crate::agent_task_gate::{
    AgentTaskGateDifferentialResult, AgentTaskGateEnvironmentPolicy, AgentTaskGateReport,
    AgentTaskGateRevealPolicy, AgentTaskGateStatus, AgentTaskGateVisibility,
};

/// Counts only gate runs inside a detached base checkout, in `$BASE_RUNS`.
const BASE_COUNTING_GATE: &str =
    "case \"$PWD\" in *gate-baseline-*) echo base >> \"$BASE_RUNS\";; esac; cat failures.txt; exit 1";

fn counting_environment(counter: &std::path::Path) -> AgentTaskGateEnvironmentPolicy {
    let mut environment = AgentTaskGateEnvironmentPolicy::default();
    environment.hydrate_dependencies = false;
    environment
        .variables
        .insert("BASE_RUNS".into(), counter.display().to_string());
    environment
}

fn base_runs(counter: &std::path::Path) -> usize {
    std::fs::read_to_string(counter)
        .map(|runs| runs.lines().count())
        .unwrap_or(0)
}

fn git(path: &std::path::Path, args: &[&str]) -> String {
    let output = homeboy_test_support::git::GitFixture::new(path).execute(args);
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A repository whose base records `test A` failing, plus `siblings` linked
/// worktrees of that base, one per sibling Cook.
fn sibling_cook_repository(siblings: usize) -> (tempfile::TempDir, String, Vec<PathBuf>) {
    let repository = tempfile::tempdir().expect("repository");
    let root = repository.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Test"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    std::fs::write(root.join("failures.txt"), "test A ... FAILED\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "base"]);
    let base = git(&root, &["rev-parse", "HEAD"]);
    let worktrees = (0..siblings)
        .map(|index| {
            let path = repository.path().join(format!("cook-{index}"));
            git(
                &root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    path.to_str().unwrap(),
                    &base,
                ],
            );
            path
        })
        .collect();
    (repository, base, worktrees)
}

fn candidate_gate(workspace: &std::path::Path, counter: &std::path::Path) -> AgentTaskGateReport {
    let gate = crate::agent_task_gate::run_gate_command_with_supervision(
        workspace,
        1,
        BASE_COUNTING_GATE,
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
        None,
        None,
        &counting_environment(counter),
        &[],
    )
    .unwrap();
    assert_eq!(gate.status, AgentTaskGateStatus::Failed, "{gate:#?}");
    gate
}

fn classify(
    store: &homeboy_core::observation::store::ObservationStore,
    workspace: &std::path::Path,
    base: &str,
    gate: AgentTaskGateReport,
) -> AgentTaskGateReport {
    let mut gates = vec![gate];
    crate::agent_task_service::compare_gate_failures(
        store,
        &mut gates,
        1,
        &crate::agent_task_gate::VerifyGateOptions::default(),
        workspace,
        base,
        std::time::Duration::from_secs(30),
        None,
        |_, _| Ok(()),
    )
    .unwrap();
    gates.remove(0)
}

#[test]
fn passing_candidate_gate_needs_no_base_comparison() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (repository, base, worktrees) = sibling_cook_repository(1);
        let counter = repository.path().join("base-runs");
        let source = &worktrees[0];
        let mut promotion = promotion_with_existing_path("comparison-passing", source);
        promotion.deterministic_gates[0].status = AgentTaskGateStatus::Succeeded;
        promotion.deterministic_gates[0].exit_code = 0;
        let store = homeboy_core::observation::store::ObservationStore::open_initialized_at(
            repository.path().join("baseline.sqlite"),
        )
        .unwrap();
        crate::agent_task_service::compare_gate_failures_to_verified_base(
            &store,
            &mut promotion,
            &crate::agent_task_gate::VerifyGateOptions::default(),
            source,
            &base,
            std::time::Duration::from_secs(30),
            None,
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(base_runs(&counter), 0);
        let gate = &promotion.deterministic_gates[0];
        assert!(gate.baseline_comparison.is_none());
        assert_eq!(
            gate.baseline_status.as_deref(),
            Some("skipped: candidate passed")
        );
    });
}

#[test]
fn lazy_baseline_failing_candidate_runs_base_and_classifies_inherited_vs_new() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (repository, base, worktrees) = sibling_cook_repository(2);
        let counter = repository.path().join("base-runs");
        let store = homeboy_core::observation::store::ObservationStore::open_initialized_at(
            repository.path().join("baseline.sqlite"),
        )
        .unwrap();

        // The candidate reproduces only the base's failure: inherited.
        let inherited = classify(
            &store,
            &worktrees[0],
            &base,
            candidate_gate(&worktrees[0], &counter),
        );
        assert_eq!(base_runs(&counter), 1, "the failing gate ran on base once");
        assert_eq!(
            inherited.status,
            AgentTaskGateStatus::AcceptedInheritedFailure,
            "{inherited:#?}"
        );
        let attribution = inherited
            .baseline_comparison
            .as_ref()
            .unwrap()
            .failure_attribution
            .as_ref()
            .unwrap();
        assert!(attribution.new_failures.is_empty(), "{attribution:#?}");
        assert!(inherited.baseline_status.is_none(), "a fresh base run");

        // The candidate adds a failure the base does not have: new.
        std::fs::write(
            worktrees[1].join("failures.txt"),
            "test A ... FAILED\ntest B ... FAILED\n",
        )
        .unwrap();
        let new = classify(
            &store,
            &worktrees[1],
            &base,
            candidate_gate(&worktrees[1], &counter),
        );
        assert_eq!(new.status, AgentTaskGateStatus::Failed, "{new:#?}");
        let comparison = new.baseline_comparison.as_ref().unwrap();
        assert_eq!(
            comparison.result,
            AgentTaskGateDifferentialResult::CandidateRegression
        );
        let attribution = comparison.failure_attribution.as_ref().unwrap();
        assert!(attribution
            .new_failures
            .iter()
            .any(|failure| failure.contains('B')));
        assert!(attribution
            .inherited_failures
            .iter()
            .any(|failure| failure.contains('A')));
        assert!(new
            .baseline_status
            .as_deref()
            .is_some_and(|status| status.starts_with("reused: baseline-")));
        // The primary base run was reused; only the bounded flake check took
        // one more base sample.
        assert_eq!(base_runs(&counter), 2);
    });
}

#[test]
fn lazy_baseline_sibling_cooks_on_one_base_reuse_one_base_run() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (repository, base, worktrees) = sibling_cook_repository(3);
        let counter = repository.path().join("base-runs");
        let store = homeboy_core::observation::store::ObservationStore::open_initialized_at(
            repository.path().join("baseline.sqlite"),
        )
        .unwrap();
        let mut statuses = Vec::new();
        for worktree in &worktrees {
            let gate = classify(&store, worktree, &base, candidate_gate(worktree, &counter));
            assert_eq!(
                gate.status,
                AgentTaskGateStatus::AcceptedInheritedFailure,
                "{gate:#?}"
            );
            statuses.push(gate.baseline_status);
        }
        assert_eq!(base_runs(&counter), 1, "siblings share one base run");
        assert!(statuses[0].is_none());
        assert_eq!(statuses[1], statuses[2]);
        assert!(statuses[1]
            .as_deref()
            .is_some_and(|status| status.starts_with("reused: baseline-")));
    });
}

#[test]
fn inherited_failure_vitest_baseline_names_test_and_admits_candidate() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (_repository, mut options, dispatches) = repro_cook_fixture("vitest-inherited", "true");
        let workspace = options.workspace.source_worktree_path.clone().unwrap();
        let base = git(&workspace, &["rev-parse", "HEAD"]);
        // Replay the normalized sidecars for a one-test Vitest fixture
        // (`expect(1).toBe(2)`) at the extension boundary. The Cook test is
        // offline and uses the same parser and digest transport as review test.
        use homeboy_core::extension::test::{
            failure_digest::test_failure_evidence_lines, parse_failures_file,
            parse_test_results_file,
        };
        let id = "suite.test.mjs::keeps the fixture red";
        let fixture = tempfile::tempdir().unwrap();
        let failures = fixture.path().join("failures.json");
        let results = fixture.path().join("results.json");
        std::fs::write(
            &failures,
            serde_json::json!([{
                "test_name": id, "test_file": "suite.test.mjs", "error_type": "AssertionError",
                "message": "expected 1 to be 2"
            }])
            .to_string(),
        )
        .unwrap();
        std::fs::write(&results, r#"{"total":1,"passed":0,"failed":1,"skipped":0}"#).unwrap();
        let counts = parse_test_results_file(&results).unwrap().unwrap();
        let failures = parse_failures_file(&failures).unwrap().unwrap();
        let digest = test_failure_evidence_lines(Some(&counts), Some(&failures)).join("\n");
        let command = format!(
            r#"printf '%01200000d\n' 0
printf '%s\n' '{digest}' | sed "s/expected 1 to be 2/expected 1 to be $(cat tracked.txt)/" >&2
exit 1"#,
        );
        options.gates.repro.clear();
        options.gates.verify = vec![command.clone()];
        options.gates.hydrate_dependencies = false;
        options.gates.gate_environment.hydrate_dependencies = false;

        run_cook(CookContext::new(options.clone(), Arc::new(UnusedExecutor)))
            .expect("the identified red base admits the Cook");
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
        let lifecycle = test_lifecycle_store();
        let record = lifecycle
            .read_record(&options.identity.initial_run_id)
            .unwrap();
        let verdict = &record.metadata["cook_gate_baseline"][0];
        assert_eq!(verdict["status"], "baseline_red");
        assert_eq!(verdict["failing_tests"], serde_json::json!([id]));
        let summary =
            crate::agent_task_service::cook_summary::cook_summary_with_attempts(&record, &[]);
        assert_eq!(summary.gates[0].failing_tests, vec![id]);

        // Change an unrelated file; even different assertion text must not
        // change the test identity between the base and candidate checkouts.
        std::fs::write(workspace.join("tracked.txt"), "candidate\n").unwrap();
        let gate = crate::agent_task_gate::run_gate_command_with_supervision(
            &workspace,
            1,
            &command,
            AgentTaskGateVisibility::Visible,
            AgentTaskGateRevealPolicy::FullEvidence,
            None,
            None,
            &options.gates.gate_environment,
            &[],
        )
        .unwrap();
        assert!(gate.capture.stdout.truncated);
        let store = lifecycle.open_observation_initialized().unwrap();
        let inherited = classify(&store, &workspace, &base, gate);
        assert_eq!(
            inherited.status,
            AgentTaskGateStatus::AcceptedInheritedFailure
        );
        let attribution = inherited
            .baseline_comparison
            .as_ref()
            .unwrap()
            .failure_attribution
            .as_ref()
            .unwrap();
        assert_eq!(attribution.inherited_failures, vec![format!("test:{id}")]);
        assert!(attribution.new_failures.is_empty());
        let mut promotion = promotion_with_existing_path("vitest-inherited", &workspace);
        promotion.deterministic_gates = vec![inherited];
        assert!(promotion.finalization_eligible());
    });
}

#[test]
fn strict_baseline_policy_still_observes_base_and_stops_red_base_before_dispatch() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let (repository, mut options, dispatches) =
            repro_cook_fixture("strict-baseline-red", "true");
        let counter = repository.path().join("base-runs");
        options.gates.repro = Vec::new();
        options.gates.verify =
            vec!["echo base >> \"$BASE_RUNS\"; printf 'test A ... FAILED\\n'; exit 1".to_string()];
        options.gates.hydrate_dependencies = false;
        options.gates.gate_environment = counting_environment(&counter);
        options.gates.baseline_policy = crate::agent_task_gate::BaselinePolicy::Strict;

        let report = run_cook(CookContext::new(options, Arc::new(UnusedExecutor)))
            .expect("a red strict base is a typed Cook outcome");
        assert_eq!(dispatches.load(Ordering::SeqCst), 0, "{report:#?}");
        assert_eq!(base_runs(&counter), 1, "strict admission ran the base gate");
        assert!(report
            .value
            .stop_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("baseline red:")));
    });
}
