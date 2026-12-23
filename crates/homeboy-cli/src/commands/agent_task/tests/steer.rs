use super::support::*;
use homeboy::agents::{agent_task_lifecycle as lifecycle, agent_task_service as service};
use serde_json::{json, Value};

#[cfg(unix)]
#[test]
fn steer_cook_fake_pi_queued_live_and_continuation() {
    with_isolated_home(|home| {
        let cook = "steer-fixture-cook";
        let run = "steer-fixture-attempt";
        let initial = home.path().join("initial.json");
        let next = home.path().join("next.json");
        let fake = super::super::fake_pi_test::FakePi::with_probes(
            &format!(
                r#"
[ "$2" = rpc ] || exit 91
IFS= read -r input || exit 92
printf '%s' "$input" > '{}'
printf '%s\n' '{{"type":"response","id":"initial","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
IFS= read -r input || exit 93
printf '%s' "$input" > '{}'
printf '%s\n' '{{"type":"turn_end"}}' '{{"type":"message_end","message":{{"role":"assistant","stopReason":"stop","content":[{{"type":"text","text":"Steered Pi completed."}}]}}}}' '{{"type":"agent_settled"}}'
if IFS= read -r unexpected; then exit 94; fi
"#,
                initial.display(),
                next.display()
            ),
            "printf 'test model\n'",
        );
        let plan = AgentTaskPlan::new(
            "steer-fixture-plan",
            vec![serde_json::from_value(json!({
            "task_id": "provider", "instructions": "Original task", "limits": {"timeout_ms": 10000},
            "executor": {"backend": "pi", "model": "test/model", "config": fake.config()}
        })).unwrap()],
        );
        super::lifecycle::persist_fixture_recipe(cook, run, plan.clone(), Some("a".repeat(40)));
        let store = lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
        lifecycle::submit_plan(&plan, Some(run)).unwrap();
        lifecycle::record_cook_attempt_in_store(&store, cook, 1, run).unwrap();
        let steer = |message: &str| {
            super::super::feedback::steer(super::super::args::SteerArgs {
                cook_id: cook.into(),
                message: message.into(),
            })
            .unwrap()
            .0
        };
        let amendment = home.path().join("amendment.txt");
        std::fs::write(&amendment, "Amended requirements").unwrap();
        let before = store.read_record(run).unwrap();
        let queued = steer(&format!("@{}", amendment.display()));
        assert_eq!(queued["run_id"], run);
        assert_eq!(queued["state"], "queued");
        assert_eq!(queued["delivery_mode"], "amended_prompt");
        let after = store.read_record(run).unwrap();
        assert_eq!(before.submitted_at, after.submitted_at);
        assert_eq!(before.state(), after.state());
        let launch = |run: &'static str, task: &str| {
            let _ = std::fs::remove_file(&initial);
            let worker = std::thread::spawn(move || {
                service::run_submitted(
                    run.into(),
                    std::sync::Arc::new(ExtensionProviderAgentTaskExecutor::discover()),
                )
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
            let prompt: Value = loop {
                if let Ok(bytes) = std::fs::read(&initial) {
                    if let Ok(prompt) = serde_json::from_slice(&bytes) {
                        break prompt;
                    }
                }
                if worker.is_finished() || std::time::Instant::now() >= deadline {
                    panic!(
                        "fake Pi never received prompt: {:?}",
                        worker.join().unwrap().err()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            assert_eq!(prompt["type"], "prompt");
            let message = prompt["message"].as_str().unwrap();
            let rule = "\n\nSearch and read only the workspace";
            assert!(message.starts_with(&format!("{task}{rule}")), "{message}");
            assert_eq!(message.matches(rule).count(), 1, "{message}");
            worker
        };
        let worker = launch(
            run,
            "Original task\n\nOperator amendment:\nAmended requirements",
        );
        let live = steer("Live requirements");
        assert_eq!(live["delivery_mode"], "live_session");
        worker.join().unwrap().unwrap();
        let rpc: Value = serde_json::from_slice(&std::fs::read(&next).unwrap()).unwrap();
        assert_eq!(rpc["type"], "steer");
        assert_eq!(rpc["message"], "Live requirements");
        lifecycle::rewrite_record_for_test(run, |record| {
            record.set_state_for_test(
                homeboy_lifecycle_contract::RunExecutionState::CandidateRecoverable,
            );
            record.set_cook_continuation_for_test(Some(
                lifecycle::CookContinuation::claimed_by_this_process_for_test(cook),
            ));
        })
        .unwrap();
        let continued = steer("Continuation requirements");
        assert_eq!(continued["delivery_mode"], "continuation");
        let ledger =
            homeboy::agents::agent_task_feedback::CookFeedbackStore::from_current_data_root()
                .unwrap();
        assert_eq!(
            ledger.list(cook).unwrap()[0].text,
            "Continuation requirements"
        );
        assert_eq!(service::cook_steers(&store, cook).len(), 3);
        let next_run = "steer-fixture-attempt-2";
        lifecycle::submit_plan(&plan, Some(next_run)).unwrap();
        lifecycle::record_cook_attempt_in_store(&store, cook, 2, next_run).unwrap();
        assert_eq!(steer("Later amendment")["delivery_mode"], "amended_prompt");
        let worker = launch(
            next_run,
            "Original task\n\nOperator feedback to address:\n\nContinuation requirements\n\nOperator amendment:\nLater amendment",
        );
        steer("Finish");
        worker.join().unwrap().unwrap();
        println!("{run}: queued prompt amended; Pi received steer RPC; finished attempt queued Cook feedback");
    });
}
