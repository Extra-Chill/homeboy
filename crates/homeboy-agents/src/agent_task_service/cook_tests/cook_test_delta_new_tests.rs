use super::*;

const CARGO_EMPTY: &str =
    "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.00s";
const CARGO_PASS: &str = "test fixture::new_test ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s";
const VITEST_EMPTY: &str = "No test files found, exiting with code 1";
const VITEST_PASS: &str = "Tests  1 passed (1)";
const VITEST_FAIL: &str = "FAIL new.test.ts > new_test\nTests  1 failed (1)\nprivate_output_marker";

struct CandidateEdit {
    add_test: bool,
    starts: Arc<AtomicUsize>,
    gate_runs: std::path::PathBuf,
}

impl AgentTaskExecutorAdapter for CandidateEdit {
    fn execute(
        &self,
        request: AgentTaskRequest,
        context: crate::agent_task_schedule::AgentTaskExecutionContext,
    ) -> crate::agent_task::AgentTaskOutcome {
        assert!(
            !self.gate_runs.exists(),
            "a test gate ran before provider execution"
        );
        let root = std::path::Path::new(request.workspace.root.as_deref().unwrap());
        std::fs::write(root.join("tracked.txt"), "candidate\n").unwrap();
        if self.add_test {
            std::fs::write(root.join("new.test.ts"), "new test fixture\n").unwrap();
        }
        self.starts.fetch_add(1, Ordering::SeqCst);
        ImmediateSuccessExecutor.execute(request, context)
    }
}

fn with_new_test_gate(
    cargo: bool,
    add_test: bool,
    failing: bool,
    private: bool,
    check: impl FnOnce(&CookRequest, &AgentTaskPromotionReport, i32),
) {
    homeboy_core::test_support::with_isolated_home(|home| {
        let (_repo, mut options, _) = repro_cook_fixture("cook-test-delta-new-tests", "exit 1");
        options.gates.repro.clear();
        options.provider_transport.attempt_dispatcher = None;
        options.gates.hydrate_dependencies = false;
        let runs = home.path().join("gate-runs");
        options
            .gates
            .gate_environment
            .variables
            .insert("GATE_RUNS".into(), runs.display().to_string());
        let (runner, args, empty, empty_exit, candidate) = if cargo {
            (
                "cargo",
                "test -p fixture fixture::new_test",
                CARGO_EMPTY,
                0,
                CARGO_PASS,
            )
        } else {
            (
                "vitest",
                "run new.test.ts",
                VITEST_EMPTY,
                1,
                if failing { VITEST_FAIL } else { VITEST_PASS },
            )
        };
        let candidate_exit = i32::from(failing);
        // Replay harness output from a shell function, but run real provider
        // execution, candidate comparison, and gate reporting.
        let command = format!(
            "{runner}() {{\n tr -d '\\n' < tracked.txt >> \"$GATE_RUNS\"; echo >> \"$GATE_RUNS\"\n \
             if [ -f new.test.ts ]; then printf '%s\\n' '{candidate}'; return {candidate_exit}; fi\n \
             printf '%s\\n' '{empty}'; return {empty_exit}\n}}\n{runner} {args}"
        );
        if private {
            options.gates.private_verify = vec![command];
        } else {
            options.gates.verify = vec![command];
        }
        let starts = Arc::new(AtomicUsize::new(0));
        let report = run_cook(CookContext::new(
            options.clone(),
            Arc::new(CandidateEdit {
                add_test,
                starts: starts.clone(),
                gate_runs: runs.clone(),
            }),
        ))
        .unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1, "{report:#?}");
        let promotion = report
            .value
            .attempts
            .last()
            .and_then(|attempt| attempt.promotion.as_ref())
            .expect("candidate reached promotion gates");
        let observed = std::fs::read_to_string(runs).unwrap();
        assert_eq!(
            observed,
            match (add_test, failing) {
                (_, true) => "candidate\nbase\ncandidate\n",
                (false, false) => "candidate\nbase\n",
                (true, false) => "candidate\n",
            }
        );
        let gate = &promotion.deterministic_gates[0];
        let measurements = test_lifecycle_store()
            .open_observation_initialized()
            .unwrap()
            .coordination_records("cook-test-base-v1")
            .unwrap();
        if add_test && !failing {
            assert!(measurements.is_empty());
            assert!(gate.cook_test_delta.is_none());
        } else {
            assert!(gate.cook_test_delta.as_ref().unwrap().base_no_tests_matched);
            assert_eq!(measurements.len(), 1);
            assert_eq!(
                measurements[0].payload,
                serde_json::json!({"ids": [], "passed": 0, "failed": 0})
            );
        }
        check(&options, promotion, report.exit_code);
    });
}

#[test]
fn a_cook_starts_its_agent_without_testing_the_base_first() {
    for cargo in [true, false] {
        with_new_test_gate(cargo, true, false, false, |options, promotion, exit| {
            assert_eq!(exit, 0, "{promotion:#?}");
            seed_review_form_aggregate(
                &options.identity.initial_run_id,
                &options.identity.initial_plan,
            );
            let body = repro_pr_body(options, promotion);
            assert!(!body.contains("no matching tests on base"), "{body}");
        });
    }
}

#[test]
fn a_gate_that_matches_no_tests_on_the_candidate_fails() {
    for cargo in [true, false] {
        with_new_test_gate(cargo, false, false, false, |_, promotion, exit| {
            assert_ne!(exit, 0, "{promotion:#?}");
            let gate = &promotion.deterministic_gates[0];
            let feedback = crate::agent_task_cook_loop::visible_gate_failure(gate, "fixture");
            assert!(
                feedback.agent_feedback.contains(
                    "matched no tests on the base or the candidate; the change must add them"
                ),
                "{feedback:#?}"
            );
        });
    }
}

#[test]
fn a_new_test_that_fails_blocks_the_candidate() {
    with_new_test_gate(false, true, true, false, |_, promotion, exit| {
        assert_ne!(exit, 0, "{promotion:#?}");
        let gate = &promotion.deterministic_gates[0];
        let evidence = gate.failure_evidence.as_ref().unwrap();
        assert_eq!(evidence.failed_tests.len(), 1);
        assert_eq!(evidence.failed_tests[0].id, "new.test.ts > new_test");
        assert!(evidence.agent_feedback.contains("Newly failing tests"));
    });
}

#[test]
fn a_private_gate_for_new_tests_does_not_reveal_its_command() {
    for failing in [false, true] {
        with_new_test_gate(false, failing, failing, true, |options, promotion, exit| {
            assert_ne!(exit, 0, "{promotion:#?}");
            let gate = &promotion.deterministic_gates[0];
            let feedback = crate::agent_task_cook_loop::visible_gate_failure(
                gate,
                &options.identity.initial_run_id,
            );
            let feedback = serde_json::to_string(&feedback).unwrap();
            assert!(feedback.contains("private deterministic"), "{feedback}");
            let operator_feedback = crate::agent_task_service::gate_failure_projection(
                &serde_json::to_value(promotion).unwrap(),
                None,
            )
            .unwrap()
            .to_string();
            for hidden in [
                "vitest",
                "new.test.ts",
                "new_test",
                "private_output_marker",
                "No test files found",
            ] {
                assert!(!feedback.contains(hidden), "{feedback}");
                assert!(!operator_feedback.contains(hidden), "{operator_feedback}");
            }
        });
    }
}
