use super::*;
use crate::commands::fuzz::execution::{effective_fuzz_run_id, ensure_strict_rig_source_is_clean};

fn install_fuzz_postprocess_helper(home: &std::path::Path) {
    let helper = home.join("fuzz-postprocess-helper");
    homeboy_test_support::write_executable(&helper, "#!/bin/sh\ncase \"$1\" in copy) cp \"$HOMEBOY_ARTIFACT_POSTPROCESS_INPUT\" \"$HOMEBOY_ARTIFACT_POSTPROCESS_OUTPUT\" ;; missing) : ;; esac\n", 0o755)
    .expect("helper");

    let registry = home.join("fuzz-postprocess-helpers.json");
    std::fs::write(
        &registry,
        serde_json::json!({
            "schema": homeboy::core::artifacts::ARTIFACT_POSTPROCESS_HELPER_REGISTRY_SCHEMA,
            "helpers": [{
                "id": "fixture",
                "path": helper,
                "sha256": homeboy_engine_primitives::content_hash::sha256_hex(&std::fs::read(&helper).expect("helper bytes")),
                "actions": ["copy", "missing"]
            }]
        })
        .to_string(),
    )
    .expect("registry");
    std::env::set_var(
        homeboy::core::artifacts::ARTIFACT_POSTPROCESS_HELPER_REGISTRY_ENV,
        registry,
    );
}

#[test]
fn strict_fuzz_rejects_dirty_linked_rig_packages() {
    let mut args = fuzz_run_args_with_run_id("dirty-rig");
    args.gate_profile = FuzzGateProfileArg::Strict;
    let dirty_linked = homeboy_core::extension::bench::parsing::RigPackageEvidence {
        rig_id: "rig".to_string(),
        package_root: "/tmp/rig".to_string(),
        source: "/tmp/rig".to_string(),
        source_root: Some("/tmp/rig".to_string()),
        rig_path: Some("/tmp/rig/rigs/rig/rig.json".to_string()),
        discovery_path: Some("/tmp/rig".to_string()),
        installed_source_revision: Some("abc123".to_string()),
        current_source_revision: Some("abc123".to_string()),
        source_content_hash: Some("a".repeat(64)),
        source_ref: Some("main".to_string()),
        source_dirty: true,
        linked: true,
        materialized: false,
        freshness: homeboy_core::extension::bench::parsing::RigPackageFreshness::Stale,
        freshness_verified: false,
        freshness_message: Some("content changed".to_string()),
        refresh_command: None,
    };

    let error = ensure_strict_rig_source_is_clean(&args, Some(&dirty_linked))
        .expect_err("strict dirty linked source must fail");
    assert!(error.message.contains("clean linked rig package source"));

    args.gate_profile = FuzzGateProfileArg::Evidence;
    ensure_strict_rig_source_is_clean(&args, Some(&dirty_linked))
        .expect("evidence profile retains exact dirty content provenance");
}

#[test]
fn auto_run_ids_scope_identical_payloads_while_explicit_ids_remain_stable() {
    let dir = tempfile::tempdir().expect("temp dir");
    let body = "x".repeat(homeboy::fuzz::INLINE_FUZZ_PAYLOAD_LIMIT_BYTES);
    let campaign = || -> homeboy::fuzz::FuzzCampaign {
        serde_json::from_value(serde_json::json!({
            "schema":"homeboy/fuzz-campaign/v1", "version":1, "id":"campaign",
            "safety_class":"read_only", "metadata":{"stdout":body}
        }))
        .expect("campaign")
    };
    let first_id = effective_fuzz_run_id(None);
    let second_id = effective_fuzz_run_id(None);
    assert_ne!(first_id, second_id);
    let mut first = campaign();
    let mut second = campaign();
    let first_payload = homeboy::fuzz::externalize_fuzz_campaign_payloads(
        &mut first,
        &dir.path().join("first"),
        &first_id,
        homeboy::fuzz::FuzzPayloadBudget::default(),
    )
    .expect("first payload");
    let second_payload = homeboy::fuzz::externalize_fuzz_campaign_payloads(
        &mut second,
        &dir.path().join("second"),
        &second_id,
        homeboy::fuzz::FuzzPayloadBudget::default(),
    )
    .expect("second payload");
    assert_ne!(first_payload.payloads[0].id, second_payload.payloads[0].id);
    assert_eq!(
        first_payload.payloads[0].sha256,
        second_payload.payloads[0].sha256
    );
    assert_eq!(
        effective_fuzz_run_id(Some(" explicit-run ")),
        "explicit-run"
    );
}

#[test]
fn fuzz_contract_exposes_only_declared_core_helper_environment() {
    let config = FuzzConfig {
        runtime_helpers: vec![homeboy_extension_contract::RuntimeHelperRequirement {
            id: homeboy_core::extension::invoke::RUNTIME_SETTINGS_HELPER_ID.to_string(),
            revision: None,
        }],
        ..Default::default()
    };
    let contract = fuzz_runner_contract(Some(&config));

    assert!(contract
        .env
        .contains(&homeboy_core::extension::invoke::RUNTIME_SETTINGS_HELPER_ENV.to_string()));
    assert!(!contract
        .env
        .contains(&"HOMEBOY_RUNTIME_HELPERS_PROVENANCE".to_string()));
}

#[test]
fn fuzz_run_persists_requested_run_id_and_results_artifact() {
    with_isolated_home(|home| {
        let mut args = fuzz_run_args_with_run_id("proof-1");
        args.tracker_refs = vec![homeboy::core::evidence_manifest::TrackerRef {
            kind: "github_issue".to_string(),
            id: "Extra-Chill/homeboy#123".to_string(),
            url: None,
            title: None,
            state: None,
        }];
        let results_path = home.path().join("fuzz-results.json");
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::write(&results_path, "{}").expect("results file");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");

        let persisted = persist_observed_fuzz_run(
            FuzzRunObservationStart {
                run_id: args.run_id.as_deref(),
                component_id: "component-a",
                rig_id: args.rig.as_deref(),
                rig_package: None,
                workload_id: args.workload_id.as_deref(),
                workload_path: Some("/tmp/fuzz/parser.json"),
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                component_revision: None,
            },
            FuzzRunEvidenceInput {
                status: "passed",
                exit_code: 0,
                success: true,
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                results_path: &results_path,
                artifacts_dir: &artifacts_dir,
                results: None,
                expected_metric_gates: &[],
                evidence_contract: &homeboy::fuzz::FuzzEvidenceContract::satisfied(),
                postprocess: &[],
                payloads: &[],
            },
        )
        .expect("persist fuzz run")
        .run;

        assert_eq!(persisted.id, "proof-1");
        assert_eq!(persisted.kind, "fuzz");
        assert_eq!(persisted.status, "pass");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .get_run("proof-1")
            .expect("get run")
            .expect("persisted run");
        assert_eq!(run.component_id.as_deref(), Some("component-a"));
        assert_eq!(run.rig_id.as_deref(), Some("package-fuzz"));
        assert_eq!(run.metadata_json["workload_id"], "parser");
        assert_eq!(run.metadata_json["seed"], "1234");
        assert_eq!(run.metadata_json["tracker_refs"][0]["kind"], "github_issue");
        assert_eq!(
            run.metadata_json["tracker_refs"][0]["id"],
            "Extra-Chill/homeboy#123"
        );
        assert!(run
            .command
            .as_deref()
            .unwrap_or_default()
            .contains("--tracker-ref github_issue:Extra-Chill/homeboy#123"));
        let artifacts = store.list_artifacts("proof-1").expect("artifacts");
        assert_eq!(artifacts.len(), 2);
        let results_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == "fuzz_results")
            .expect("fuzz results artifact");
        assert_eq!(results_artifact.artifact_type, "file");
        assert!(std::path::Path::new(&results_artifact.path).is_file());
        let dir_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == "fuzz_artifacts")
            .expect("fuzz artifacts directory");
        assert_eq!(dir_artifact.artifact_type, "directory");
        assert_eq!(
            dir_artifact.metadata_json["source"],
            "HOMEBOY_FUZZ_ARTIFACTS_DIR"
        );
    });
}

#[test]
fn fuzz_execution_request_artifact_records_runner_intent() {
    with_isolated_home(|_| {
        let run_dir = RunDir::create().expect("run dir");
        let mut args = fuzz_run_args_with_run_id("proof-destructive");
        args.allow_destructive = true;
        args.isolation = FuzzIsolationArg::Isolated;
        let proof_path = run_dir.step_file("isolation-proof.json");
        write_isolation_proof(&proof_path);
        args.isolation_proof = Some(proof_path.clone());
        args.max_duration = Some("90s".to_string());
        args.args = vec!["--runner-flag".to_string()];
        let inventory = destructive_inventory();

        let request = build_fuzz_execution_request(
            &args,
            "component-a",
            args.rig.as_deref(),
            args.workload_id.clone(),
            &inventory,
        )
        .expect("execution request");
        let request_path =
            persist_fuzz_execution_request(&run_dir, &request).expect("persist request");
        let results_path = run_dir.step_file(homeboy::core::engine::run_dir::files::FUZZ_RESULTS);
        let artifacts_dir =
            run_dir.step_file(homeboy::core::engine::run_dir::files::FUZZ_ARTIFACTS_DIR);
        let env = fuzz_runner_env(
            &args,
            None,
            None,
            &results_path,
            &run_dir,
            Some(&request_path),
            None,
        )
        .expect("runner env");

        assert!(request_path.is_file());
        assert!(env.contains(&(
            "HOMEBOY_FUZZ_EXECUTION_REQUEST_FILE".to_string(),
            request_path.to_string_lossy().to_string()
        )));

        let persisted: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&request_path).expect("read request artifact"),
        )
        .expect("request json");
        assert_eq!(persisted["schema"], "homeboy/fuzz-execution-request/v1");
        assert_eq!(persisted["id"], "proof-destructive");
        assert_eq!(persisted["component"], "component-a");
        assert_eq!(persisted["rig_id"], "package-fuzz");
        assert_eq!(persisted["workload_id"], "parser");
        assert_eq!(persisted["seed"], "1234");
        assert_eq!(persisted["max_duration"], "90s");
        assert_eq!(persisted["args"][0], "--runner-flag");
        assert_eq!(persisted["metadata"]["planner"]["allow_destructive"], true);
        assert_eq!(persisted["metadata"]["planner"]["isolation"], "isolated");
        assert_eq!(
            persisted["metadata"]["planner"]["destructive_allowed"],
            true
        );
        assert_eq!(persisted["metadata"]["isolation"]["mode"], "isolated");
        assert_eq!(
            persisted["isolation_proof"]["schema"],
            "homeboy/isolation-proof/v1"
        );
        assert_eq!(persisted["isolation_proof"]["disposable"], true);
        assert_eq!(
            persisted["isolation_proof"]["mutation_boundary"],
            "runner-workspace"
        );
        assert_eq!(
            persisted["metadata"]["target_inventory"]["id"],
            "component-a-inventory"
        );

        std::fs::write(&results_path, "{}").expect("results file");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");
        persist_observed_fuzz_run(
            FuzzRunObservationStart {
                run_id: args.run_id.as_deref(),
                component_id: "component-a",
                rig_id: args.rig.as_deref(),
                rig_package: None,
                workload_id: args.workload_id.as_deref(),
                workload_path: Some("/tmp/fuzz/parser.json"),
                args: &args,
                execution_request_path: Some(&request_path),
                sequence_plan_path: None,
                component_revision: None,
            },
            FuzzRunEvidenceInput {
                status: "passed",
                exit_code: 0,
                success: true,
                args: &args,
                execution_request_path: Some(&request_path),
                sequence_plan_path: None,
                results_path: &results_path,
                artifacts_dir: &artifacts_dir,
                results: None,
                expected_metric_gates: &[],
                evidence_contract: &homeboy::fuzz::FuzzEvidenceContract::satisfied(),
                postprocess: &[],
                payloads: &[],
            },
        )
        .expect("persist fuzz run");
        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .get_run("proof-destructive")
            .expect("get run")
            .expect("run record");
        assert_eq!(
            run.metadata_json["execution_request_file"],
            request_path.to_string_lossy().to_string()
        );
        let artifacts = store
            .list_artifacts("proof-destructive")
            .expect("artifacts");
        let request_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == "fuzz_execution_request")
            .expect("execution request artifact");
        assert_eq!(request_artifact.artifact_type, "file");
        assert_eq!(
            request_artifact.metadata_json["source"],
            "HOMEBOY_FUZZ_EXECUTION_REQUEST_FILE"
        );
    });
}

#[test]
fn fuzz_execution_request_generates_isolation_proof_for_allow_destructive() {
    let mut args = fuzz_run_args_with_run_id("proof-auto-destructive");
    args.allow_destructive = true;
    let request = build_fuzz_execution_request(
        &args,
        "component-a",
        args.rig.as_deref(),
        args.workload_id.clone(),
        &destructive_inventory(),
    )
    .expect("execution request");

    assert_eq!(request.metadata["planner"]["isolation"], "isolated");
    assert_eq!(request.metadata["planner"]["destructive_allowed"], true);
    let proof = request
        .isolation_proof
        .as_ref()
        .expect("generated isolation proof");
    assert_eq!(proof.schema, "homeboy/isolation-proof/v1");
    assert_eq!(proof.runtime_kind, "homeboy-fuzz-run-dir");
    assert!(proof.disposable);
    assert_eq!(
        proof.metadata["reason"],
        "--allow-destructive implies isolated fuzz mode for this fuzz run"
    );
}

#[test]
fn fuzz_run_cli_preserves_action_model_and_exploration_policy_in_execution_request() {
    let temp = tempfile::tempdir().expect("tempdir");
    let action_model = temp.path().join("action-model.json");
    let exploration_policy = temp.path().join("exploration-policy.json");
    fs::write(
        &action_model,
        serde_json::json!({
            "schema": "homeboy/fuzz-action-model/v1",
            "version": 1,
            "id": "generic-actions",
            "actions": [
                {
                    "id": "resource.read",
                    "kind": "read",
                    "family": "read",
                    "weight": 3.0,
                    "input_generators": ["generator:resource-id"],
                    "preconditions": ["resource.exists"],
                    "effects": ["observation.recorded"],
                    "invariants": ["resource.integrity"]
                }
            ]
        })
        .to_string(),
    )
    .expect("write action model");
    fs::write(
        &exploration_policy,
        serde_json::json!({
            "schema": "homeboy/fuzz-exploration-policy/v1",
            "version": 1,
            "id": "bounded-exploration",
            "action_model_ref": "generic-actions",
            "action_weights": { "resource.read": 3.0 },
            "case_budget": 50,
            "duration_budget_seconds": 300,
            "reset_cadence": "after_each_case",
            "replay_seed_ref": "seed:stable-1",
            "corpus_refs": ["corpus:generic-fixture"],
            "invariants": ["resource.integrity"]
        })
        .to_string(),
    )
    .expect("write exploration policy");

    let cli = FuzzCli::try_parse_from([
        "fuzz",
        "run",
        "component-a",
        "--workload",
        "api-fuzz",
        "--run-id",
        "proof-1",
        "--action-model",
        action_model.to_str().expect("utf8 action model path"),
        "--exploration-policy",
        exploration_policy
            .to_str()
            .expect("utf8 exploration policy path"),
    ])
    .expect("parse fuzz run cli");
    let Some(FuzzCommand::Run(args)) = cli.args.command else {
        panic!("expected fuzz run command");
    };

    let request = build_fuzz_execution_request(
        &args,
        "component-a",
        args.rig.as_deref(),
        args.workload_id.clone(),
        &planner_inventory(),
    )
    .expect("execution request");
    let run_dir = RunDir::create().expect("run dir");
    let request_path = persist_fuzz_execution_request(&run_dir, &request).expect("persist request");
    let persisted: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&request_path).expect("read request artifact"))
            .expect("request json");

    assert_eq!(persisted["schema"], "homeboy/fuzz-execution-request/v1");
    assert_eq!(persisted["id"], "proof-1");
    assert_eq!(
        persisted["metadata"]["action_model"]["schema"],
        "homeboy/fuzz-action-model/v1"
    );
    assert_eq!(
        persisted["metadata"]["action_model"]["actions"][0]["input_generators"],
        serde_json::json!(["generator:resource-id"])
    );
    assert_eq!(
        persisted["metadata"]["exploration_policy"]["schema"],
        "homeboy/fuzz-exploration-policy/v1"
    );
    assert_eq!(
        persisted["metadata"]["exploration_policy"]["corpus_refs"],
        serde_json::json!(["corpus:generic-fixture"])
    );
}

#[test]
fn fuzz_sequence_plan_flag_records_request_env_and_artifact() {
    with_isolated_home(|_| {
        let run_dir = RunDir::create().expect("run dir");
        let sequence_plan_path = run_dir.step_file("caller-sequence-plan.json");
        std::fs::write(
            &sequence_plan_path,
            serde_json::json!({
                "schema": "homeboy/fuzz-sequence-plan/v1",
                "version": 1,
                "id": "plan-123",
                "cases": [{
                    "id": "case-1",
                    "target_id": "target-1",
                    "operation_id": "operation-1",
                    "steps": [{
                        "id": "step-1",
                        "kind": "exercise",
                        "operation_id": "operation-1",
                        "input": { "value": 1 }
                    }]
                }]
            })
            .to_string(),
        )
        .expect("sequence plan file");
        let parsed = FuzzCli::try_parse_from([
            "fuzz",
            "run",
            "component-a",
            "--run-id",
            "proof-sequence",
            "--sequence-plan",
            sequence_plan_path.to_str().expect("utf8 path"),
        ])
        .expect("parse fuzz run cli");
        let Some(FuzzCommand::Run(mut args)) = parsed.args.command else {
            panic!("expected fuzz run args");
        };
        args.rig = Some("package-fuzz".to_string());
        args.workload_id = Some("parser".to_string());

        let request = build_fuzz_execution_request(
            &args,
            "component-a",
            args.rig.as_deref(),
            args.workload_id.clone(),
            &planner_inventory(),
        )
        .expect("execution request");
        assert_eq!(
            request.sequence_plan.as_ref().expect("sequence plan").id,
            "plan-123"
        );
        assert_eq!(
            request.metadata["sequence_plan_ref"]["schema"],
            "homeboy/fuzz-sequence-plan/v1"
        );
        assert_eq!(request.metadata["sequence_plan_ref"]["case_count"], 1);

        let request_path = persist_fuzz_execution_request(&run_dir, &request).expect("request");
        let persisted_plan_path =
            persist_fuzz_sequence_plan(&run_dir, request.sequence_plan.as_ref())
                .expect("persist sequence plan")
                .expect("sequence plan path");
        let results_path = run_dir.step_file(homeboy::core::engine::run_dir::files::FUZZ_RESULTS);
        let artifacts_dir =
            run_dir.step_file(homeboy::core::engine::run_dir::files::FUZZ_ARTIFACTS_DIR);
        std::fs::write(&results_path, "{}").expect("results file");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");

        let env = fuzz_runner_env(
            &args,
            None,
            None,
            &results_path,
            &run_dir,
            Some(&request_path),
            Some(&persisted_plan_path),
        )
        .expect("runner env");
        assert!(env.contains(&(
            "HOMEBOY_FUZZ_SEQUENCE_PLAN_FILE".to_string(),
            persisted_plan_path.to_string_lossy().to_string()
        )));

        persist_observed_fuzz_run(
            FuzzRunObservationStart {
                run_id: args.run_id.as_deref(),
                component_id: "component-a",
                rig_id: args.rig.as_deref(),
                rig_package: None,
                workload_id: args.workload_id.as_deref(),
                workload_path: Some("/tmp/fuzz/parser.json"),
                args: &args,
                execution_request_path: Some(&request_path),
                sequence_plan_path: Some(&persisted_plan_path),
                component_revision: None,
            },
            FuzzRunEvidenceInput {
                status: "passed",
                exit_code: 0,
                success: true,
                args: &args,
                execution_request_path: Some(&request_path),
                sequence_plan_path: Some(&persisted_plan_path),
                results_path: &results_path,
                artifacts_dir: &artifacts_dir,
                results: None,
                expected_metric_gates: &[],
                evidence_contract: &homeboy::fuzz::FuzzEvidenceContract::satisfied(),
                postprocess: &[],
                payloads: &[],
            },
        )
        .expect("persist fuzz run");

        let store = ObservationStore::open_initialized().expect("store");
        let run = store
            .get_run("proof-sequence")
            .expect("get run")
            .expect("run record");
        assert_eq!(
            run.metadata_json["sequence_plan_file"],
            persisted_plan_path.to_string_lossy().to_string()
        );
        let artifacts = store.list_artifacts("proof-sequence").expect("artifacts");
        let sequence_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == "fuzz_sequence_plan")
            .expect("sequence plan artifact");
        assert_eq!(sequence_artifact.artifact_type, "file");
        assert_eq!(
            sequence_artifact.metadata_json["schema"],
            "homeboy/fuzz-sequence-plan/v1"
        );
        let persisted_plan: FuzzSequencePlan = serde_json::from_str(
            &std::fs::read_to_string(&sequence_artifact.path).expect("read sequence artifact"),
        )
        .expect("parse persisted plan");
        assert_eq!(persisted_plan.id, "plan-123");
    });
}

#[test]
fn fuzz_run_persists_coverage_reconciliation_artifact() {
    with_isolated_home(|_| {
        let run_dir = RunDir::create().expect("run dir");
        let args = fuzz_run_args_with_run_id("proof-coverage");
        let request: FuzzExecutionRequest = serde_json::from_value(serde_json::json!({
            "schema": "homeboy/fuzz-execution-request/v1",
            "version": 1,
            "id": "proof-coverage",
            "component": "component-a",
            "case_ids": ["case-a", "case-b", "case-c"],
            "sampling": {
                "schema": "homeboy/fuzz-sampling-request/v1",
                "operation_strata": [
                    {
                        "id": "selected-operations",
                        "kind": "operation",
                        "values": ["op-a", "op-b", "op-c"]
                    }
                ]
            }
        }))
        .expect("request");
        let request_path =
            persist_fuzz_execution_request(&run_dir, &request).expect("request file");
        let results_path = run_dir.step_file(homeboy::core::engine::run_dir::files::FUZZ_RESULTS);
        let artifacts_dir =
            run_dir.step_file(homeboy::core::engine::run_dir::files::FUZZ_ARTIFACTS_DIR);
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");
        let mut campaign = empty_fuzz_campaign();
        campaign.cases = vec![
            fuzz_case("case-a", "op-a", serde_json::json!({ "status": "passed" })),
            fuzz_case(
                "case-b",
                "op-b",
                serde_json::json!({ "status": "skipped", "skip_reason": "unsupported" }),
            ),
        ];
        let mut coverage_summary = zero_coverage_summary();
        coverage_summary.skipped_operations = vec![FuzzCoverageSkip {
            id: "op-b".to_string(),
            reason: "unsupported".to_string(),
            label: None,
        }];
        campaign.coverage_summary = Some(coverage_summary);
        std::fs::write(
            &results_path,
            serde_json::to_string(&campaign).expect("campaign json"),
        )
        .expect("results file");

        persist_observed_fuzz_run(
            FuzzRunObservationStart {
                run_id: args.run_id.as_deref(),
                component_id: "component-a",
                rig_id: args.rig.as_deref(),
                rig_package: None,
                workload_id: args.workload_id.as_deref(),
                workload_path: Some("/tmp/fuzz/parser.json"),
                args: &args,
                execution_request_path: Some(&request_path),
                sequence_plan_path: None,
                component_revision: None,
            },
            FuzzRunEvidenceInput {
                status: "passed",
                exit_code: 0,
                success: true,
                args: &args,
                execution_request_path: Some(&request_path),
                sequence_plan_path: None,
                results_path: &results_path,
                artifacts_dir: &artifacts_dir,
                results: Some(&campaign),
                expected_metric_gates: &[],
                evidence_contract: &homeboy::fuzz::FuzzEvidenceContract::satisfied(),
                postprocess: &[],
                payloads: &[],
            },
        )
        .expect("persist fuzz run");

        let store = ObservationStore::open_initialized().expect("store");
        let artifacts = store.list_artifacts("proof-coverage").expect("artifacts");
        let reconciliation_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == "fuzz_coverage_reconciliation")
            .expect("coverage reconciliation artifact");
        assert_eq!(
            reconciliation_artifact.metadata_json["schema"],
            "homeboy/fuzz-coverage-reconciliation/v1"
        );
        let reconciliation: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&reconciliation_artifact.path).expect("reconciliation json"),
        )
        .expect("reconciliation");
        assert_eq!(reconciliation["planned_operations"], 3);
        assert_eq!(reconciliation["executed_operations"], 1);
        assert_eq!(reconciliation["skipped_operations"], 1);
        assert_eq!(reconciliation["untested_operations"], 1);
        assert_eq!(reconciliation["planned_cases"], 3);
        assert_eq!(reconciliation["executed_cases"], 1);
        assert_eq!(reconciliation["skipped_cases"], 1);
        assert_eq!(reconciliation["skipped_reason_counts"]["unsupported"], 2);
        assert_eq!(reconciliation["untested_operation_ids"][0], "op-c");
    });
}

fn fuzz_case(id: &str, operation_id: &str, metadata: serde_json::Value) -> FuzzCase {
    FuzzCase {
        schema: homeboy::fuzz::FUZZ_CASE_SCHEMA.to_string(),
        id: id.to_string(),
        target_id: Some("target-a".to_string()),
        operation_id: Some(operation_id.to_string()),
        workload_id: None,
        seed_id: None,
        replay_id: None,
        input: serde_json::Value::Null,
        expected: serde_json::Value::Null,
        observed: serde_json::Value::Null,
        metadata,
        extra: std::collections::BTreeMap::new(),
    }
}

#[test]
fn fuzz_run_persistence_generates_run_id_when_omitted() {
    with_isolated_home(|home| {
        let mut args = fuzz_run_args_with_run_id("ignored");
        args.run_id = None;
        let results_path = home.path().join("fuzz-results.json");
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::write(&results_path, "{}").expect("results file");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");

        let persisted = persist_observed_fuzz_run(
            FuzzRunObservationStart {
                run_id: args.run_id.as_deref(),
                component_id: "component-a",
                rig_id: args.rig.as_deref(),
                rig_package: None,
                workload_id: args.workload_id.as_deref(),
                workload_path: Some("/tmp/fuzz/parser.json"),
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                component_revision: None,
            },
            FuzzRunEvidenceInput {
                status: "passed",
                exit_code: 0,
                success: true,
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                results_path: &results_path,
                artifacts_dir: &artifacts_dir,
                results: None,
                expected_metric_gates: &[],
                evidence_contract: &homeboy::fuzz::FuzzEvidenceContract::satisfied(),
                postprocess: &[],
                payloads: &[],
            },
        )
        .expect("persist fuzz run")
        .run;

        assert!(persisted.id.starts_with("fuzz-"));
        let store = ObservationStore::open_initialized().expect("store");
        assert!(store.get_run(&persisted.id).expect("get run").is_some());
        assert_eq!(
            store
                .list_artifacts(&persisted.id)
                .expect("artifacts")
                .len(),
            2
        );
    });
}

#[test]
fn fuzz_run_persists_result_envelope_artifact_for_valid_campaign() {
    with_isolated_home(|home| {
        let args = fuzz_run_args_with_run_id("proof-envelope");
        let campaign = empty_fuzz_campaign();
        let results_path = home.path().join("fuzz-results.json");
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::write(
            &results_path,
            serde_json::to_string(&campaign).expect("campaign json"),
        )
        .expect("results file");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");

        let persisted = persist_observed_fuzz_run(
            FuzzRunObservationStart {
                run_id: args.run_id.as_deref(),
                component_id: "component-a",
                rig_id: args.rig.as_deref(),
                rig_package: None,
                workload_id: args.workload_id.as_deref(),
                workload_path: Some("/tmp/fuzz/parser.json"),
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                component_revision: None,
            },
            FuzzRunEvidenceInput {
                status: "passed",
                exit_code: 0,
                success: true,
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                results_path: &results_path,
                artifacts_dir: &artifacts_dir,
                results: Some(&campaign),
                expected_metric_gates: &[],
                evidence_contract: &homeboy::fuzz::FuzzEvidenceContract::satisfied(),
                postprocess: &[],
                payloads: &[],
            },
        )
        .expect("persist fuzz run");

        assert_eq!(persisted.evidence_refs.len(), 1);
        assert_eq!(
            persisted.evidence_refs[0].canonical_uri(),
            persisted.evidence_refs[0]
                .artifact
                .as_ref()
                .expect("artifact ref")
                .canonical_uri()
        );
        assert_eq!(persisted.evidence_refs[0].role.as_deref(), Some("result"));

        let store = ObservationStore::open_initialized().expect("store");
        let artifacts = store.list_artifacts("proof-envelope").expect("artifacts");
        let envelope_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == FUZZ_RESULT_ENVELOPE_ARTIFACT_KIND)
            .expect("fuzz result envelope artifact");
        assert_eq!(envelope_artifact.artifact_type, "file");
        assert_eq!(
            envelope_artifact.metadata_json["schema"],
            "homeboy/fuzz-result-envelope/v1"
        );
        assert_eq!(
            envelope_artifact.metadata_json["source"],
            "homeboy fuzz run"
        );
        assert_eq!(
            envelope_artifact.metadata_json["evidence"]["semantic_key"],
            "fuzz.result_envelope"
        );

        let envelope: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&envelope_artifact.path).expect("envelope artifact"),
        )
        .expect("envelope json");
        assert_eq!(envelope["schema"], "homeboy/fuzz-result-envelope/v1");
        assert_eq!(envelope["id"], "proof-envelope");
        assert_eq!(envelope["request"]["component"], "component-a");
        assert_eq!(envelope["campaign"]["id"], "campaign-1");
    });
}

fn open_finding() -> FuzzFinding {
    FuzzFinding {
        schema: homeboy::fuzz::FUZZ_FINDING_SCHEMA.to_string(),
        id: "finding-1".to_string(),
        title: "runner surfaced a failing case".to_string(),
        severity: "high".to_string(),
        status: FuzzFindingStatus::Open,
        surface_id: None,
        target_id: None,
        operation_id: None,
        case_id: Some("case-1".to_string()),
        workload_id: None,
        seed_id: None,
        fingerprint: None,
        artifact_ids: Vec::new(),
        source_refs: Vec::new(),
        metadata: serde_json::Value::Null,
        extra: std::collections::BTreeMap::new(),
    }
}

fn lifecycle_with_phase(
    kind: LifecyclePhaseKind,
    status: LifecyclePhaseStatus,
) -> LifecycleResultMetadata {
    LifecycleResultMetadata {
        schema: LIFECYCLE_RESULT_SCHEMA.to_string(),
        version: LIFECYCLE_CONTRACT_VERSION,
        phases: vec![LifecyclePhaseResult {
            id: "phase".to_string(),
            phase: kind,
            status,
            snapshot_ref: None,
            started_at: None,
            finished_at: None,
            message: Some("runner recorded a phase".to_string()),
        }],
        snapshot_refs: Vec::new(),
        metadata: std::collections::BTreeMap::new(),
    }
}

/// The campaign, not the transport exit code, decides a fuzz run's outcome:
/// strict/evidence profiles fail on any failure signal a successful command
/// reports, measurement records failures without failing, and timeouts,
/// skipped lifecycles and unsupported workloads are never proof.
#[test]
fn fuzz_run_outcome_classifies_campaign_signals_per_profile() {
    use homeboy::fuzz::FuzzGateProfile::{Evidence, Measurement, Strict};

    let with_metadata = |metadata: serde_json::Value| {
        let mut campaign = empty_fuzz_campaign();
        campaign.metadata = metadata.into();
        campaign
    };
    let failed_campaign = with_metadata(serde_json::json!({
        "status": "failed",
        "success": false,
        "case_counts": { "passed": 2, "failed": 1, "errored": 0 }
    }));
    let mut open_finding_campaign = empty_fuzz_campaign();
    open_finding_campaign.findings = vec![open_finding()];
    let mut failed_prepare = empty_fuzz_campaign();
    failed_prepare.lifecycle = Some(lifecycle_with_phase(
        LifecyclePhaseKind::Prepare,
        LifecyclePhaseStatus::Failed,
    ));
    let invariant_failure = with_metadata(serde_json::json!({
        "runner_fuzz_result": {
            "status": "passed",
            "success": true,
            "cases": [{
                "status": "passed",
                "metadata": { "observations": [{
                    "payload": { "metrics": { "side_effect_invariant_failure_count": 1 } }
                }] }
            }]
        }
    }));
    let mut measured_failures = with_metadata(serde_json::json!({
        "status": "failed",
        "success": false,
        "case_counts": { "passed": 2, "failed": 1, "errored": 0 },
        "nested": { "invariant_failure_count": 1 }
    }));
    measured_failures.lifecycle = Some(lifecycle_with_phase(
        LifecyclePhaseKind::Snapshot,
        LifecyclePhaseStatus::Failed,
    ));
    let passed_campaign = with_metadata(serde_json::json!({ "status": "passed" }));
    let mut skipped_lifecycle = empty_fuzz_campaign();
    skipped_lifecycle.lifecycle = Some(lifecycle_with_phase(
        LifecyclePhaseKind::Snapshot,
        LifecyclePhaseStatus::Skipped,
    ));
    let unsupported = with_metadata(serde_json::json!({
        "runner_fuzz_result": { "status": "unsupported", "success": true }
    }));
    let empty = empty_fuzz_campaign();

    // (label, runner exit, runner success, timed out, campaign, profile, status, exit)
    let cases = [
        (
            "failed campaign",
            0,
            true,
            false,
            Some(&failed_campaign),
            Strict,
            "failed",
            1,
        ),
        (
            "omitted campaign",
            0,
            true,
            false,
            None,
            Evidence,
            "failed",
            1,
        ),
        (
            "open finding",
            0,
            true,
            false,
            Some(&open_finding_campaign),
            Strict,
            "failed",
            1,
        ),
        (
            "open finding measured",
            0,
            true,
            false,
            Some(&open_finding_campaign),
            Measurement,
            "passed",
            0,
        ),
        (
            "passed campaign over transport failure",
            1,
            false,
            false,
            Some(&passed_campaign),
            Evidence,
            "passed",
            0,
        ),
        (
            "transport failure without passed campaign",
            1,
            false,
            false,
            Some(&empty),
            Evidence,
            "failed",
            1,
        ),
        (
            "failed lifecycle phase",
            0,
            true,
            false,
            Some(&failed_prepare),
            Strict,
            "failed",
            1,
        ),
        (
            "invariant failure count",
            0,
            true,
            false,
            Some(&invariant_failure),
            Strict,
            "failed",
            1,
        ),
        (
            "failures measured",
            0,
            true,
            false,
            Some(&measured_failures),
            Measurement,
            "passed",
            0,
        ),
        ("timeout", 0, true, true, None, Measurement, "timeout", 124),
        (
            "skipped lifecycle",
            0,
            true,
            false,
            Some(&skipped_lifecycle),
            Measurement,
            "skipped",
            1,
        ),
        (
            "unsupported",
            0,
            true,
            false,
            Some(&unsupported),
            Measurement,
            "unsupported",
            1,
        ),
    ];

    for (label, exit, success, timed_out, campaign, profile, status, exit_code) in cases {
        let outcome = fuzz_run_outcome(exit, success, timed_out, campaign, None, profile);
        assert_eq!(outcome.status, status, "{label}");
        assert_eq!(outcome.success, status == "passed", "{label}");
        assert_eq!(outcome.exit_code, exit_code, "{label}");
    }
}

#[test]
fn fuzz_run_outcome_preserves_legacy_metadata_wire_signals() {
    use homeboy::fuzz::FuzzGateProfile::{Measurement, Strict};
    use serde_json::json;

    for (metadata, profile, expected) in [
        // The WordPress projection supplies both root signals and nested runner evidence.
        (
            json!({
                "status": "unsupported",
                "success": false,
                "wordpress_fuzz_result": { "cases": [{ "status": "skipped" }] },
                "fuzz_result_envelope": { "status": "unsupported" }
            }),
            Strict,
            "unsupported",
        ),
        (
            json!({"z": {"status": "unsupported"}, "a": [{"status": " NOT-EXECUTED "}, {"status": "skip"}]}),
            Measurement,
            "not_executed",
        ),
        (
            json!([{"status": " SKIP "}, {"status": "unsupported"}]),
            Strict,
            "skipped",
        ),
        (json!({"status": "error"}), Strict, "failed"),
        (json!({"success": false}), Strict, "failed"),
        (json!({"case_counts": {"errored": 1}}), Strict, "failed"),
        (
            json!({"nested": [{"failure_count": "1.5"}]}),
            Strict,
            "failed",
        ),
        (
            json!({"nested": [{"failure_count": "1.5"}]}),
            Measurement,
            "passed",
        ),
        (
            json!({
                "status": " ERROR ",
                "success": "false",
                "case_counts": {"failed": "2", "errored": 0.5},
                "nested": {"status": "failed", "success": false, "failure_count": -1}
            }),
            Strict,
            "passed",
        ),
        (json!("skipped"), Strict, "passed"),
    ] {
        let campaign = serde_json::from_value(json!({
            "id": "wire-signals",
            "safety_class": "read_only",
            "metadata": metadata
        }))
        .expect("parse runner campaign");
        let outcome = fuzz_run_outcome(0, true, false, Some(&campaign), None, profile);
        assert_eq!(outcome.status, expected, "{metadata}");
        assert_eq!(outcome.success, expected == "passed", "{metadata}");
        assert_eq!(
            outcome.exit_code,
            i32::from(expected != "passed"),
            "{metadata}"
        );
    }
}

#[test]
fn fuzz_run_expected_metric_gate_fails_when_observed_metric_differs() {
    let mut campaign = empty_fuzz_campaign();
    campaign.metadata = serde_json::json!({
        "metrics": {
            "side_effect_grouped_created_count": 25,
            "simple_created": 25,
            "grouped_created": 25,
            "variation_created": 25
        }
    })
    .into();
    let expectations = vec![(
        "side_effect_grouped_created_count".to_string(),
        "2".to_string(),
    )];

    let gates = evaluate_expected_metric_gates(Some(&campaign), &expectations);
    let error = fuzz_expected_metric_error(&gates).expect("expected metric failure");
    let outcome = fuzz_run_outcome(
        0,
        true,
        false,
        Some(&campaign),
        Some(&error),
        homeboy::fuzz::FuzzGateProfile::Measurement,
    );

    assert_eq!(gate_status(&gates), "failed");
    assert!(gates.iter().any(|gate| {
        gate.gate_id == "expected-metric-side_effect_grouped_created_count"
            && gate.status == "failed"
            && gate.observed == 25.0
            && gate.expected == 2.0
    }));
    assert!(error.contains("side_effect_grouped_created_count expected 2 observed 25"));
    assert_eq!(outcome.status, "failed");
    assert!(!outcome.success);
    assert_eq!(outcome.exit_code, 1);
}

#[test]
fn fuzz_max_duration_parses_supported_units_and_rejects_others() {
    use std::time::Duration;
    for (raw, expected) in [
        ("250ms", Duration::from_millis(250)),
        ("60s", Duration::from_secs(60)),
        ("5m", Duration::from_secs(300)),
        ("1h", Duration::from_secs(3600)),
    ] {
        assert_eq!(fuzz_max_duration(Some(raw)).expect(raw), Some(expected));
    }
    for raw in ["0s", "10x"] {
        assert!(fuzz_max_duration(Some(raw)).is_err(), "{raw}");
    }
}

fn strict_artifact_args() -> FuzzRunArgs {
    let mut args = fuzz_run_args_with_run_id("strict-proof");
    args.require_case_log = true;
    args.require_coverage_summary = true;
    args.require_result_envelope = true;
    args
}

#[test]
fn strict_fuzz_run_artifact_validation_names_what_is_missing() {
    let args = strict_artifact_args();

    let error = fuzz_run_artifact_validation_error(&args, None).expect("strict error");
    assert!(error.contains("runner did not emit a fuzz campaign"));

    let campaign = artifact_complete_fuzz_campaign();
    let error = fuzz_run_artifact_validation_error(&args, Some(&campaign)).expect("strict error");
    assert!(!error.contains("case log"));
    assert!(!error.contains("coverage summary"));
    assert!(error.contains("result envelope"));
}

/// Required artifacts are satisfied by campaign artifacts or by metadata
/// `artifact_refs` roles.
#[test]
fn strict_fuzz_run_artifact_validation_accepts_campaign_artifacts_or_metadata_refs() {
    let args = strict_artifact_args();
    let mut with_artifacts = artifact_complete_fuzz_campaign();
    with_artifacts.artifacts.push(homeboy::fuzz::FuzzArtifact {
        schema: homeboy::fuzz::FUZZ_ARTIFACT_SCHEMA.to_string(),
        id: "result-envelope".to_string(),
        kind: "result_envelope".to_string(),
        artifact: None,
        metadata: serde_json::Value::Null,
        extra: std::collections::BTreeMap::new(),
    });
    let mut with_refs = empty_fuzz_campaign();
    with_refs.metadata = serde_json::json!({
        "artifact_refs": [
            { "name": "case-log", "role": "case_log", "path": "files/case-log.jsonl" },
            { "name": "coverage-summary", "role": "coverage_summary", "path": "files/coverage-summary.json" },
            { "name": "result-envelope", "role": "result_envelope", "path": "files/result-envelope.json" }
        ]
    })
    .into();

    for campaign in [with_artifacts, with_refs] {
        assert!(fuzz_run_artifact_validation_error(&args, Some(&campaign)).is_none());
    }
}

#[test]
fn fuzz_run_persists_raw_results_artifact_when_results_parse_fails() {
    with_isolated_home(|home| {
        let mut args = fuzz_run_args_with_run_id("proof-bad-results");
        args.seed = None;
        let results_path = home.path().join("fuzz-results.json");
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::write(
            &results_path,
            r#"{"schema":"unsupported/fuzz-result/v1","id":"raw-output"}"#,
        )
        .expect("results file");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");

        let persisted = persist_observed_fuzz_run(
            FuzzRunObservationStart {
                run_id: args.run_id.as_deref(),
                component_id: "component-a",
                rig_id: args.rig.as_deref(),
                rig_package: None,
                workload_id: args.workload_id.as_deref(),
                workload_path: Some("/tmp/fuzz/parser.json"),
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                component_revision: None,
            },
            FuzzRunEvidenceInput {
                status: "failed",
                exit_code: 1,
                success: false,
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                results_path: &results_path,
                artifacts_dir: &artifacts_dir,
                results: None,
                expected_metric_gates: &[],
                evidence_contract: &homeboy::fuzz::FuzzEvidenceContract::from_violations(vec![
                    homeboy::fuzz::FuzzEvidenceViolation::new(
                        homeboy::fuzz::FuzzEvidenceViolationCode::ResultsUnparseable,
                        "fuzz results schema must be homeboy/fuzz-campaign/v1, got unsupported/fuzz-result/v1",
                    )
                ]),
                postprocess: &[],
                payloads: &[],
            },
        )
        .expect("persist fuzz run")
        .run;

        assert_eq!(persisted.id, "proof-bad-results");
        assert_eq!(persisted.status, "fail");
        assert_eq!(
            persisted.metadata_json["campaign_id"],
            serde_json::Value::Null
        );
        assert!(
            persisted.metadata_json["evidence_contract"]["violations"][0]["message"]
                .as_str()
                .unwrap()
                .contains("unsupported/fuzz-result/v1")
        );

        let store = ObservationStore::open_initialized().expect("store");
        let artifacts = store
            .list_artifacts("proof-bad-results")
            .expect("artifacts");
        let results_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == "fuzz_results")
            .expect("fuzz results artifact");
        assert_eq!(results_artifact.mime.as_deref(), Some("application/json"));
        assert!(std::path::Path::new(&results_artifact.path).is_file());
        let raw = std::fs::read_to_string(&results_artifact.path).expect("raw artifact");
        assert!(raw.contains("unsupported/fuzz-result/v1"));
    });
}

#[test]
fn fuzz_artifact_ref_validation_reports_missing_local_refs() {
    with_isolated_home(|home| {
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");
        std::fs::write(artifacts_dir.join("present.json"), "{}").expect("present artifact");
        let mut campaign = empty_fuzz_campaign();
        campaign.artifacts.push(homeboy::fuzz::FuzzArtifact {
            schema: homeboy::fuzz::FUZZ_ARTIFACT_SCHEMA.to_string(),
            id: "case-log".to_string(),
            kind: "case_log".to_string(),
            artifact: Some(homeboy::core::artifact_contract::ArtifactContract {
                schema: homeboy::core::artifact_contract::ARTIFACT_CONTRACT_SCHEMA.to_string(),
                kind: "case_log".to_string(),
                artifact_type: "file".to_string(),
                path: Some("missing.json".to_string()),
                url: None,
                public_url: None,
                role: None,
                label: None,
                semantic_key: None,
                size_bytes: None,
                sha256: None,
                metadata: serde_json::Value::Null,
                extra: std::collections::BTreeMap::new(),
            }),
            metadata: serde_json::Value::Null,
            extra: std::collections::BTreeMap::new(),
        });
        campaign.metadata = serde_json::json!({
            "artifact_refs": ["present.json", "also-missing.json", "https://example.test/remote.json"]
        }).into();

        let validation = fuzz_artifact_ref_validation(Some(&campaign), &artifacts_dir);

        assert_eq!(
            validation
                .violations
                .iter()
                .filter_map(|violation| violation.declared_ref.clone())
                .collect::<Vec<_>>(),
            vec!["also-missing.json".to_string(), "missing.json".to_string()]
        );
        // Each violation names its code, resolution base, and the producer
        // contract that owed it.
        let violation = &validation.violations[0];
        assert_eq!(
            violation.code,
            homeboy::fuzz::FuzzEvidenceViolationCode::ArtifactRefMissing
        );
        assert_eq!(
            violation.resolution_base.as_deref(),
            Some(artifacts_dir.display().to_string().as_str())
        );
        assert_eq!(
            violation.producer_contract.as_deref(),
            Some("HOMEBOY_FUZZ_ARTIFACTS_DIR")
        );
        assert!(validation
            .summary()
            .as_deref()
            .unwrap_or_default()
            .contains("HOMEBOY_FUZZ_ARTIFACTS_DIR"));
    });
}

fn run_postprocess_step(
    home: &Path,
    step: serde_json::Value,
    results: &str,
) -> (
    Vec<super::super::types::FuzzArtifactPostprocessOutput>,
    PathBuf,
) {
    install_fuzz_postprocess_helper(home);
    let package_root = home.join("rig-package");
    std::fs::create_dir_all(&package_root).expect("package root");
    let workload_path = package_root.join("parser.json");
    std::fs::write(&workload_path, "{}").expect("workload");
    let spec: RigSpec = serde_json::from_value(serde_json::json!({
        "id": "package-fuzz",
        "fuzz_workloads": {
            "generic": [{
                "path": "${package.root}/parser.json",
                "artifact_postprocess": [step]
            }]
        }
    }))
    .expect("parse rig spec");
    let context = FuzzRigContext {
        spec,
        package_root: Some(package_root),
    };
    let workload = FuzzWorkloadOutput {
        id: "parser".to_string(),
        label: None,
        description: None,
        source: format!("rig_workloads:generic:{}", workload_path.display()),
        manifest_path: Some(workload_path.to_string_lossy().to_string()),
    };
    let results_path = home.join("fuzz-results.json");
    std::fs::write(&results_path, results).expect("results");
    let artifacts_dir = home.join("fuzz-artifacts");

    let outputs = run_fuzz_artifact_postprocess(
        Some(&context),
        Some("generic"),
        Some(&workload),
        &results_path,
        &artifacts_dir,
    )
    .expect("postprocess");
    (outputs, artifacts_dir)
}

#[test]
fn fuzz_artifact_postprocess_collects_declared_output_under_artifact_root() {
    with_isolated_home(|home| {
        let (outputs, artifacts_dir) = run_postprocess_step(
            home.path(),
            serde_json::json!({
                "id": "coverage-summary",
                "helper": "fixture",
                "action": "copy",
                "input": "${run.fuzz_results}",
                "output": "coverage/summary.json",
            }),
            r#"{"status":"ok"}"#,
        );

        assert_eq!(outputs.len(), 1);
        assert!(outputs[0].success);
        assert!(fuzz_postprocess_error(&outputs).is_none());
        assert_eq!(
            std::fs::read_to_string(artifacts_dir.join("coverage/summary.json"))
                .expect("collected"),
            r#"{"status":"ok"}"#
        );
    });
}

#[test]
fn required_fuzz_artifact_postprocess_fails_when_output_is_missing() {
    with_isolated_home(|home| {
        let (outputs, _) = run_postprocess_step(
            home.path(),
            serde_json::json!({
                "id": "gap-report",
                "helper": "fixture",
                "action": "missing",
                "output": "gaps/report.json"
            }),
            "{}",
        );

        assert_eq!(outputs.len(), 1);
        assert!(!outputs[0].success);
        let error = fuzz_postprocess_error(&outputs).expect("required failure");
        assert!(error.contains("gap-report"));
        assert!(error.contains("did not create required output"));
    });
}

#[test]
fn fuzz_report_persists_result_envelope_artifact_for_run_id() {
    with_isolated_home(|home| {
        let artifact_root = home.path().join("agent-readable-artifacts");
        homeboy::core::set_artifact_root_override(Some(artifact_root));
        seed_fuzz_run("report-run-1");
        let results_path = home.path().join("fuzz-campaign.json");
        std::fs::write(
            &results_path,
            serde_json::to_string(&empty_fuzz_campaign()).expect("serialize campaign"),
        )
        .expect("results file");

        let mut run_args = fuzz_run_args_with_run_id("report-run-1");
        run_args.gate_profile = FuzzGateProfileArg::Measurement;

        let output = run_report(FuzzReportArgs {
            results_file: results_path,
            run: run_args,
            output_envelope: None,
            envelope_id: None,
        })
        .expect("fuzz report");

        assert_eq!(output.envelope_file, None);
        assert_eq!(output.envelope.id, "report-run-1");
        assert!(output
            .performance_hotspots
            .slowest_timing_metrics
            .is_empty());
        assert!(output
            .performance_hotspots
            .hottest_metric_families
            .is_empty());
        // No gates were declared, so there is no pass to report (#11645).
        assert_eq!(output.status, "not_gated");
        assert!(output.gates.is_empty());
        assert!(output.envelope.gates.is_empty());
        assert!(output.envelope.required_artifacts.is_empty());
        let store = ObservationStore::open_initialized().expect("store");
        let artifacts = store.list_artifacts("report-run-1").expect("artifacts");
        let envelope_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == FUZZ_RESULT_ENVELOPE_ARTIFACT_KIND)
            .expect("fuzz result envelope artifact");
        assert_eq!(envelope_artifact.artifact_type, "file");
        assert_eq!(envelope_artifact.mime.as_deref(), Some("application/json"));
        assert_eq!(
            envelope_artifact.metadata_json["envelope_id"],
            "report-run-1"
        );
        let persisted = std::fs::read_to_string(&envelope_artifact.path).expect("artifact file");
        assert!(persisted.contains(homeboy::fuzz::FUZZ_RESULT_ENVELOPE_SCHEMA));

        let artifact_index =
            homeboy::core::observation::evidence_report::evidence_artifact_index(&artifacts);
        assert_eq!(artifact_index.count, 1);
        assert_eq!(artifact_index.file_count, 1);
        assert_eq!(
            artifact_index.artifacts[0].kind,
            FUZZ_RESULT_ENVELOPE_ARTIFACT_KIND
        );
        assert!(artifact_index.artifacts[0].fetch_command.is_some());
        homeboy::core::set_artifact_root_override(None);
    });
}

/// Strict reports gate on replay data: a campaign without seeds fails the
/// replay-data gate, and adding a seed satisfies it.
#[test]
fn fuzz_report_required_replay_data_gate_follows_seed_presence() {
    with_isolated_home(|home| {
        let seed = homeboy::fuzz::FuzzSeed {
            schema: homeboy::fuzz::FUZZ_SEED_SCHEMA.to_string(),
            id: "seed-1".to_string(),
            kind: "literal".to_string(),
            label: None,
            value: Some("seed-value".to_string()),
            artifact: None,
            tags: Vec::new(),
            metadata: serde_json::Value::Null,
            extra: std::collections::BTreeMap::new(),
        };
        for (run_id, seeds, status, observed) in [
            ("report-run-missing-replay", vec![], "failed", 0.0),
            ("report-run-with-replay", vec![seed], "passed", 1.0),
        ] {
            let mut campaign = artifact_complete_fuzz_campaign();
            campaign.seeds = seeds;
            let results_path = home.path().join(format!("{run_id}.json"));
            std::fs::write(
                &results_path,
                serde_json::to_string(&campaign).expect("serialize campaign"),
            )
            .expect("results file");

            let mut run_args = fuzz_run_args_with_run_id(run_id);
            run_args.gate_profile = FuzzGateProfileArg::Strict;

            let output = run_report(FuzzReportArgs {
                results_file: results_path,
                run: run_args,
                output_envelope: None,
                envelope_id: None,
            })
            .expect("fuzz report");

            assert_eq!(output.status, status, "{run_id}");
            assert_eq!(output.envelope.status, output.status, "{run_id}");
            assert!(
                output.gates.iter().any(|gate| {
                    gate.gate_id == "has-required-artifact-replay-data"
                        && gate.status == status
                        && gate.observed == observed
                }),
                "{run_id}"
            );
            assert!(output.gates.iter().any(|gate| {
                gate.gate_id == "has-required-artifact-result-envelope" && gate.status == "passed"
            }));
        }
    });
}

#[test]
fn fuzz_report_records_existing_output_envelope_path_as_artifact() {
    with_isolated_home(|home| {
        seed_fuzz_run("report-run-output");
        let results_path = home.path().join("fuzz-campaign.json");
        let envelope_path = home.path().join("fuzz-envelope.json");
        std::fs::write(
            &results_path,
            serde_json::to_string(&empty_fuzz_campaign()).expect("serialize campaign"),
        )
        .expect("results file");

        let mut run_args = fuzz_run_args_with_run_id("report-run-output");
        run_args.gate_profile = FuzzGateProfileArg::Measurement;

        run_report(FuzzReportArgs {
            results_file: results_path,
            run: run_args,
            output_envelope: Some(envelope_path.clone()),
            envelope_id: Some("custom-envelope".to_string()),
        })
        .expect("fuzz report");

        assert!(envelope_path.is_file());
        let store = ObservationStore::open_initialized().expect("store");
        let artifacts = store
            .list_artifacts("report-run-output")
            .expect("artifacts");
        let envelope_artifact = artifacts
            .iter()
            .find(|artifact| artifact.kind == FUZZ_RESULT_ENVELOPE_ARTIFACT_KIND)
            .expect("fuzz result envelope artifact");
        assert_eq!(
            envelope_artifact.metadata_json["envelope_id"],
            "custom-envelope"
        );
        assert!(std::path::Path::new(&envelope_artifact.path).is_file());
    });
}

#[test]
fn fuzz_evidence_followups_point_to_raw_results_when_parse_fails() {
    let results_path = Path::new("/tmp/homeboy-run/fuzz-results.json");
    let normalization_error =
        ["Unsupported ", "Word", "Press", " fuzz case status: error"].concat();

    let followups = fuzz_evidence_followups(
        Some("proof-bad-results"),
        Some(&normalization_error),
        results_path,
    );

    assert!(followups
        .iter()
        .any(|followup| followup == "homeboy runs artifacts proof-bad-results"));
    assert!(followups.iter().any(|followup| {
        followup.contains("/tmp/homeboy-run/fuzz-results.json")
            && followup.contains("normalization failed")
            && followup.contains(&normalization_error)
    }));
}

/// Build a campaign whose cases all pass and which declares one artifact that
/// the runner never wrote — the exact shape reported in #10513.
fn passing_campaign_with_declared_artifact(declared_ref: &str) -> FuzzCampaign {
    let mut campaign = empty_fuzz_campaign();
    campaign.cases = (0..19)
        .map(|index| {
            let mut case = FuzzCase {
                schema: homeboy::fuzz::FUZZ_CASE_SCHEMA.to_string(),
                id: format!("sqlite-artifact-mask-{index}"),
                target_id: None,
                operation_id: None,
                workload_id: None,
                seed_id: None,
                replay_id: None,
                input: serde_json::Value::Null,
                expected: serde_json::Value::Null,
                observed: serde_json::Value::Null,
                metadata: serde_json::Value::Null,
                extra: std::collections::BTreeMap::new(),
            };
            case.extra
                .insert("status".to_string(), serde_json::json!("passed"));
            case
        })
        .collect();
    campaign.metadata = serde_json::json!({ "artifact_refs": [declared_ref] }).into();
    campaign
}

#[test]
fn strict_fuzz_retains_portable_artifacts_from_multiple_cases() {
    with_isolated_home(|home| {
        let component = home.path().join("component");
        std::fs::create_dir(&component).unwrap();
        std::fs::write(
            component.join("homeboy.json"),
            serde_json::json!({ "id": "relative-fuzz", "scripts": { "fuzz": ["bash relative-fuzz.sh"] } }).to_string(),
        ).unwrap();
        std::fs::write(
            component.join("relative-fuzz.sh"),
            r#"set -eu
root="$HOMEBOY_FUZZ_ARTIFACTS_DIR"
: > "$root/case-log.jsonl"
for id in first second; do
    mkdir -p "$root/cases/$id/artifacts"
    printf '{"status":"passed"}\n' > "$root/cases/$id/trace-result.json"
    printf '%s\n' "$id" > "$root/cases/$id/artifacts/trace.log"
    printf '{"case_id":"%s","status":"passed"}\n' "$id" >> "$root/case-log.jsonl"
done
printf '{"trace":"cases/first/trace-result.json"}\n' > "$root/replay.json"
printf '{"case_log":"case-log.jsonl","replay":"replay.json"}\n' > "$root/results.json"
printf '{}\n' > "$root/coverage.json"
printf 'seed\n' > "$root/seed.txt"
cp campaign.json "$HOMEBOY_FUZZ_RESULTS_FILE"
"#,
        )
        .unwrap();
        let campaign = serde_json::json!({
            "id": "relative-fuzz",
            "safety_class": "read_only",
            "cases": (["first", "second"].map(|id| serde_json::json!({
                "id": id,
                "status": "passed",
                "metadata": { "artifact_refs": [
                    {"path": format!("cases/{id}/trace-result.json"), "artifact_type": "file"},
                    {"path": format!("cases/{id}/artifacts"), "artifact_type": "directory"}
                ] }
            }))),
            "replay": { "id": "replay", "seed": "1234", "artifact_refs": ["replay.json"] },
            "coverage_summary": {
                "declared_targets": 1, "executable_targets": 1, "proven_targets": 1,
                "declared_operations": 1, "executable_operations": 1, "proven_operations": 1
            },
            "seeds": [{"id": "seed", "kind": "file", "artifact": {
                "kind": "seed", "artifact_type": "file", "path": "seed.txt"
            }}],
            "metadata": { "status": "passed", "evidence": {
                "artifact_refs": {"semantic_key": "case-log", "path": "case-log.jsonl"}
            }, "artifact_refs": [
                {"role": "result_envelope", "path": "results.json"},
                {"role": "coverage_summary", "path": "coverage.json"}
            ] }
        });
        std::fs::write(component.join("campaign.json"), campaign.to_string()).unwrap();

        for (run_id, expected_status) in [("portable-fuzz", "passed"), ("missing-trace", "failed")]
        {
            if expected_status == "failed" {
                // This case still executed, but its trace was not delivered.
                let script = component.join("relative-fuzz.sh");
                let mut contents = std::fs::read_to_string(&script).unwrap();
                contents
                    .push_str("rm \"$root/cases/second/trace-result.json\" \"$root/seed.txt\"\n");
                std::fs::write(script, contents).unwrap();
            }
            let mut args = fuzz_run_args_with_run_id(run_id);
            args.rig = None;
            args.workload_id = None;
            args.comp.component = Some("relative-fuzz".to_string());
            args.comp.path = Some(component.display().to_string());
            args.gate_profile = FuzzGateProfileArg::Strict;
            args.require_case_log = true;
            args.require_coverage_summary = true;
            args.require_result_envelope = true;
            let (output, code) = super::super::execution::run_run(args).expect("run campaign");
            assert_eq!(output.status, expected_status);
            assert_eq!(code, i32::from(expected_status == "failed"));
            assert!(output.gates.iter().all(|gate| gate.status == "passed"));

            let store = ObservationStore::open_initialized().unwrap();
            let run = store.get_run(run_id).unwrap().unwrap();
            let evidence = &run.metadata_json["evidence_contract"];
            assert_eq!(evidence["complete"], expected_status == "passed");
            assert_eq!(run.metadata_json["case_totals"]["passed"], 2);
            if expected_status == "failed" {
                let violations = evidence["violations"].as_array().unwrap();
                assert_eq!(violations.len(), 2);
                for (violation, relative) in violations
                    .iter()
                    .zip(["cases/second/trace-result.json", "seed.txt"])
                {
                    assert_eq!(violation["code"], "artifact_ref_missing");
                    assert_eq!(violation["declared_ref"], relative);
                    let base = Path::new(violation["resolution_base"].as_str().unwrap());
                    assert_eq!(
                        violation["resolved_path"],
                        base.join(relative).display().to_string()
                    );
                }
                continue;
            }
            let artifacts = store.list_artifacts(run_id).unwrap();
            let retained =
                |kind| Path::new(&artifacts.iter().find(|a| a.kind == kind).unwrap().path);
            let root = retained("fuzz_artifacts");
            for id in ["first", "second"] {
                assert!(root.join(format!("cases/{id}/trace-result.json")).is_file());
                assert!(root
                    .join(format!("cases/{id}/artifacts/trace.log"))
                    .is_file());
            }
            for path in [
                "case-log.jsonl",
                "replay.json",
                "results.json",
                "coverage.json",
                "seed.txt",
            ] {
                assert!(root.join(path).is_file());
            }
            let envelope: homeboy::fuzz::FuzzResultEnvelope =
                serde_json::from_slice(&std::fs::read(retained("fuzz_result_envelope")).unwrap())
                    .unwrap();
            // Replay carries the same refs against the promoted copy, not the
            // original materialization directory.
            assert!(fuzz_artifact_ref_validation(envelope.campaign.as_ref(), root).complete);
            let envelope = serde_json::to_value(envelope).unwrap();
            assert_eq!(
                envelope["campaign"]["replay"]["artifact_refs"],
                serde_json::json!(["replay.json"])
            );
            assert_eq!(
                envelope["campaign"]["cases"][1]["metadata"]["artifact_refs"][0]["path"],
                "cases/second/trace-result.json"
            );
            assert_ne!(
                root,
                Path::new(&output.execution.unwrap().run_dir).join("fuzz-artifacts")
            );
        }
    });
}

#[test]
fn a_traversal_escaping_artifact_ref_is_reported_unresolvable() {
    with_isolated_home(|home| {
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");
        let mut campaign = passing_campaign_with_declared_artifact("../outside.json");
        let mut refs = campaign.metadata.as_json().clone();
        refs["artifact_refs"] = serde_json::json!([
            "../outside.json",
            "cases/../../outside.json",
            "..\\outside.json"
        ]);
        campaign.metadata = refs.into();

        let validation = fuzz_artifact_ref_validation(Some(&campaign), &artifacts_dir);

        assert_eq!(validation.violations.len(), 3);
        assert!(validation.violations.iter().all(|violation| violation.code
            == homeboy::fuzz::FuzzEvidenceViolationCode::ArtifactRefUnresolvable));
        assert!(!validation.complete);
    });
}

#[cfg(unix)]
#[test]
fn fuzz_artifact_refs_reject_leaf_and_ancestor_symlinks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("artifacts");
    let outside = temp.path().join("outside");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("trace.json"), "{}").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("linked-dir")).unwrap();
    std::os::unix::fs::symlink(outside.join("trace.json"), root.join("linked-file")).unwrap();
    for path in ["linked-dir/trace.json", "linked-file"] {
        let campaign = passing_campaign_with_declared_artifact(path);
        let validation = fuzz_artifact_ref_validation(Some(&campaign), &root);
        let violation = &validation.violations[0];
        assert_eq!(
            violation.code,
            homeboy::fuzz::FuzzEvidenceViolationCode::ArtifactRefUnresolvable
        );
        assert_eq!(violation.resolved_path.as_deref(), root.join(path).to_str());
    }
}

#[test]
fn an_artifact_declared_as_a_file_but_present_as_a_directory_is_wrong_kind() {
    with_isolated_home(|home| {
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::create_dir_all(artifacts_dir.join("coverage")).expect("artifact directory");
        let mut campaign = empty_fuzz_campaign();
        campaign.artifacts.push(homeboy::fuzz::FuzzArtifact {
            schema: homeboy::fuzz::FUZZ_ARTIFACT_SCHEMA.to_string(),
            id: "coverage".to_string(),
            kind: "coverage_summary".to_string(),
            artifact: Some(homeboy::core::artifact_contract::ArtifactContract {
                schema: homeboy::core::artifact_contract::ARTIFACT_CONTRACT_SCHEMA.to_string(),
                kind: "coverage_summary".to_string(),
                artifact_type: "file".to_string(),
                path: Some("coverage".to_string()),
                url: None,
                public_url: None,
                role: None,
                label: None,
                semantic_key: None,
                size_bytes: None,
                sha256: None,
                metadata: serde_json::Value::Null,
                extra: std::collections::BTreeMap::new(),
            }),
            metadata: serde_json::Value::Null,
            extra: std::collections::BTreeMap::new(),
        });

        let validation = fuzz_artifact_ref_validation(Some(&campaign), &artifacts_dir);

        assert_eq!(
            validation.violations[0].code,
            homeboy::fuzz::FuzzEvidenceViolationCode::ArtifactRefWrongKind
        );
    });
}

/// Refs that promise nothing Homeboy can check stay out of the verdict: a bare
/// `artifact_refs` string declares no `artifact_type`, and an absolute path
/// sits outside the base Homeboy handed the runner.
#[test]
fn unpromised_artifact_refs_stay_out_of_the_evidence_verdict() {
    with_isolated_home(|home| {
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::create_dir_all(artifacts_dir.join("coverage")).expect("artifact directory");

        for declared_ref in ["coverage", "/var/tmp/absent-homeboy-fixture.json"] {
            let campaign = passing_campaign_with_declared_artifact(declared_ref);
            let validation = fuzz_artifact_ref_validation(Some(&campaign), &artifacts_dir);

            assert!(validation.violations.is_empty(), "{declared_ref}");
            assert!(validation.complete, "{declared_ref}");
        }
    });
}

#[test]
fn every_undelivered_evidence_channel_lands_in_the_contract_with_its_own_code() {
    with_isolated_home(|home| {
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");
        let campaign = passing_campaign_with_declared_artifact("results.json");
        let artifact_refs = fuzz_artifact_ref_validation(Some(&campaign), &artifacts_dir);

        let contract = fuzz_evidence_contract(
            Some("runner result file is not valid JSON"),
            Some("required fuzz artifact postprocess step(s) failed: coverage"),
            Some("strict fuzz artifact validation failed; missing required artifact(s): case log"),
            &artifact_refs,
        );

        assert!(!contract.complete);
        let codes = contract
            .violations
            .iter()
            .map(|violation| violation.code)
            .collect::<Vec<_>>();
        assert!(codes.contains(&homeboy::fuzz::FuzzEvidenceViolationCode::ArtifactRefMissing));
        assert!(codes.contains(&homeboy::fuzz::FuzzEvidenceViolationCode::ResultsUnparseable));
        assert!(codes.contains(&homeboy::fuzz::FuzzEvidenceViolationCode::RequiredArtifactAbsent));
        assert!(
            codes.contains(&homeboy::fuzz::FuzzEvidenceViolationCode::RequiredPostprocessFailed)
        );
        // The artifact-reference violation leads the root cause chain.
        assert!(contract.root_cause_lines()[0].contains("artifact_ref_missing"));
    });
}

#[test]
fn persisted_fuzz_evidence_records_the_classified_contract_and_result_totals() {
    with_isolated_home(|home| {
        let run_dir = RunDir::create().expect("run dir");
        let results_path = run_dir.step_file("fuzz-results.json");
        let artifacts_dir = home.path().join("fuzz-artifacts");
        std::fs::create_dir_all(&artifacts_dir).expect("artifacts dir");
        let mut campaign = passing_campaign_with_declared_artifact("results.json");
        campaign.findings.push(FuzzFinding {
            schema: homeboy::fuzz::FUZZ_FINDING_SCHEMA.to_string(),
            id: "finding-1".to_string(),
            title: "panic".to_string(),
            severity: "high".to_string(),
            status: FuzzFindingStatus::Open,
            surface_id: None,
            target_id: None,
            operation_id: None,
            case_id: None,
            workload_id: None,
            seed_id: None,
            fingerprint: None,
            artifact_ids: Vec::new(),
            source_refs: Vec::new(),
            metadata: serde_json::Value::Null,
            extra: std::collections::BTreeMap::new(),
        });
        let artifact_refs = fuzz_artifact_ref_validation(Some(&campaign), &artifacts_dir);
        let contract = fuzz_evidence_contract(None, None, None, &artifact_refs);
        let args = fuzz_run_args_with_run_id("evidence-contract-run");

        persist_observed_fuzz_run(
            FuzzRunObservationStart {
                run_id: Some("evidence-contract-run"),
                component_id: "component-a",
                rig_id: Some("package-fuzz"),
                rig_package: None,
                workload_id: Some("parser"),
                workload_path: None,
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                component_revision: Some("0bb440eddd8ebe53c15fe826a30c5ec13b2f58b0"),
            },
            FuzzRunEvidenceInput {
                status: "failed",
                exit_code: 1,
                success: false,
                args: &args,
                execution_request_path: None,
                sequence_plan_path: None,
                results_path: &results_path,
                artifacts_dir: &artifacts_dir,
                results: Some(&campaign),
                expected_metric_gates: &[],
                evidence_contract: &contract,
                postprocess: &[],
                payloads: &[],
            },
        )
        .expect("persist evidence");

        let store = ObservationStore::open_initialized().expect("store");
        let run =
            homeboy::core::observation::runs_service::require_run(&store, "evidence-contract-run")
                .expect("run");

        // The exact component revision is recorded on the run.
        assert_eq!(
            run.git_sha.as_deref(),
            Some("0bb440eddd8ebe53c15fe826a30c5ec13b2f58b0")
        );
        assert_eq!(
            run.metadata_json
                .pointer("/evidence_contract/violations/0/code")
                .and_then(serde_json::Value::as_str),
            Some("artifact_ref_missing")
        );
        assert_eq!(
            run.metadata_json
                .pointer("/case_totals/passed")
                .and_then(serde_json::Value::as_u64),
            Some(19)
        );
        assert_eq!(
            run.metadata_json
                .pointer("/finding_totals/open")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );
        assert_eq!(
            run.metadata_json
                .pointer("/finding_totals/by_severity/high")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );

        // Campaign findings land in the shared findings store, carrying the
        // typed fuzz finding envelope as their payload.
        let findings = store
            .list_findings(homeboy::core::observation::FindingListFilter {
                run_id: Some("evidence-contract-run".to_string()),
                ..Default::default()
            })
            .expect("findings");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].tool, homeboy::fuzz::FUZZ_FINDING_TOOL);
        assert_eq!(findings[0].severity.as_deref(), Some("high"));
        assert_eq!(findings[0].message, "panic");
        assert_eq!(findings[0].fingerprint.as_deref(), Some("finding-1"));
        assert_eq!(
            findings[0].metadata_json["fuzz_finding"]["schema"],
            homeboy::fuzz::FUZZ_FINDING_SCHEMA
        );
        assert_eq!(findings[0].metadata_json["fuzz_finding"]["status"], "open");

        // And the reviewer projection reads back the separated verdicts.
        let proof = homeboy::fuzz::derive_fuzz_proof(&run)
            .expect("valid evidence")
            .expect("fuzz proof");
        assert!(!proof.verdict.overall);
        assert_eq!(
            proof.verdict.failure_domain,
            Some(homeboy::fuzz::FuzzFailureDomain::ProductFinding)
        );
        assert_eq!(proof.verdict.evidence.as_str(), "incomplete");
        let inspected = crate::commands::fuzz::inspect::run_inspect(
            crate::commands::fuzz::types::FuzzInspectArgs {
                run_id: run.id.clone(),
                raw: false,
                full: true,
            },
        )
        .expect("inspect canonical persisted evidence");
        assert_eq!(
            inspected.diagnostic.expect("diagnostic").failure_domain,
            "product_finding"
        );

        // A producer contradicting its own evidence contract never reaches the
        // store: the running observation is terminalized as an error that
        // carries only the rejection, with no contract and no evidence rows.
        let mut contradictory = run.metadata_json.clone();
        contradictory["evidence_contract"]["complete"] = serde_json::json!(true);
        let invalid_observation =
            homeboy::core::observation::ActiveObservation::start_with_stable_id(
                homeboy::core::observation::NewRunRecordBuilder::new("fuzz")
                    .component_id("component-a")
                    .build(),
                "invalid-evidence-producer",
            )
            .expect("start invalid producer run");
        let error = homeboy::fuzz::persist_fuzz_run_evidence(
            &invalid_observation,
            homeboy::fuzz::FuzzRunEvidence {
                status: homeboy::core::observation::RunStatus::Pass,
                metadata: contradictory,
                results_path: &results_path,
                execution_request_path: None,
                sequence_plan_path: None,
                artifacts_dir: &artifacts_dir,
                campaign: Some(&campaign),
                envelope: None,
                postprocess: Vec::new(),
                payloads: &[],
            },
        )
        .expect_err("contradictory evidence must not persist");
        assert_eq!(error.details["valid"], false);
        let invalid_row = store
            .get_run("invalid-evidence-producer")
            .expect("read invalid row")
            .expect("terminalized invalid row");
        assert_eq!(invalid_row.status, "error");
        assert!(invalid_row.metadata_json.get("evidence_contract").is_none());
        assert!(store
            .list_artifacts("invalid-evidence-producer")
            .expect("artifacts")
            .is_empty());
        assert!(store
            .list_findings(homeboy::core::observation::FindingListFilter {
                run_id: Some("invalid-evidence-producer".to_string()),
                ..Default::default()
            })
            .expect("findings")
            .is_empty());

        let mut unstructured = run.clone();
        unstructured.id = "unstructured-evidence-run".to_string();
        unstructured.metadata_json = serde_json::json!({ "success": true });
        store
            .upsert_imported_run(&unstructured)
            .expect("import unsupported row");
        let artifacts = store.list_artifacts(&run.id).expect("retained artifacts");
        let raw = artifacts
            .iter()
            .find(|artifact| artifact.kind.contains("envelope"))
            .expect("retained result envelope");
        store
            .record_artifact(
                &unstructured.id,
                "fuzz_results",
                std::path::Path::new(&raw.path),
            )
            .expect("retain unsupported run's raw bytes");
        let before = store.get_run(&unstructured.id).expect("row before");
        let error = crate::commands::fuzz::inspect::run_inspect(
            crate::commands::fuzz::types::FuzzInspectArgs {
                run_id: unstructured.id.clone(),
                raw: false,
                full: true,
            },
        )
        .err()
        .expect("unstructured metadata must not become a proof");
        assert_eq!(error.details["field"], "evidence_contract");
        assert!(homeboy::fuzz::derive_fuzz_proof(&unstructured).is_err());
        let raw_output = crate::commands::fuzz::inspect::run_inspect(
            crate::commands::fuzz::types::FuzzInspectArgs {
                run_id: unstructured.id.clone(),
                raw: true,
                full: false,
            },
        )
        .expect("raw inspection remains a byte retrieval operation");
        assert!(raw_output.raw.is_some());
        assert!(raw_output.diagnostic.is_none());
        assert_eq!(store.get_run(&unstructured.id).expect("row after"), before);
        assert!(std::path::Path::new(&raw.path).is_file());
    });
}
