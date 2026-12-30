//! Split partition of agent_task_lifecycle tests (see mod.rs for shared setup).
#![cfg(test)]

use super::*;
use crate::agent_task::AgentTaskArtifact;
use crate::agent_task_scheduler::{
    AgentTaskAggregate, AgentTaskAggregateTotals, AgentTaskExecutionBudget,
    AGENT_TASK_AGGREGATE_SCHEMA,
};
use homeboy_core::test_support::with_isolated_home;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::io::{BufRead, BufReader};
#[cfg(unix)]
use std::process::Stdio;
use std::sync::Arc;

/// The tests below drive the store-rooted lifecycle entry points. Resolving the
/// store once here keeps the ambient lookup in a single place instead of at
/// every call site, and lets the ambient wrappers be deleted (#7505).
fn test_lifecycle_store() -> AgentTaskLifecycleStore {
    AgentTaskLifecycleStore::from_environment().expect("lifecycle store")
}

#[test]
fn cook_alias_status_projects_active_adoption_from_earlier_attempt() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let cook_id = "cook-issue-9168-active";
    let earlier = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "adoption-earlier", |_| Ok(json!({})))
        .expect("earlier run");
    record_cook_attempt_in_store(&lifecycle_store, cook_id, 1, &earlier.run_id)
        .expect("index earlier run");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &earlier.run_id,
        "1111111111111111111111111111111111111111",
        "openai/gpt-5.6-sol",
        "cargo test",
        false,
        false,
    )
    .expect("start earlier adoption");

    let latest = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "adoption-latest", |_| Ok(json!({})))
        .expect("latest run");
    record_cook_attempt_in_store(&lifecycle_store, cook_id, 2, &latest.run_id)
        .expect("index latest run");

    let unrelated = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "adoption-unrelated", |_| Ok(json!({})))
        .expect("unrelated run");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &unrelated.run_id,
        "9999999999999999999999999999999999999999",
        "openai/gpt-5.6-sol",
        "cargo test",
        false,
        false,
    )
    .expect("start unrelated adoption");

    let mut projected = reconcile_status_in_store(
        &lifecycle_store,
        cook_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("Cook alias status")
    .record;
    assert_eq!(projected.run_id, latest.run_id);
    assert_eq!(projected.state(), latest.state());
    assert!(!project_interrupted_adoption(&mut projected));
    assert!(projected
        .run_owner(RunOwnerRole::CandidateAdoption)
        .is_none());
    assert!(lifecycle_store
        .read_record(&earlier.run_id)
        .expect("source attempt")
        .run_owner(RunOwnerRole::CandidateAdoption)
        .is_some());
    assert_eq!(
        projected.adoption_run_id.as_deref(),
        Some(earlier.run_id.as_str())
    );
    let adoption = projected.candidate_adoption().expect("projected adoption");
    assert_eq!(adoption.state, "verification_running");
    assert_eq!(
        adoption.candidate_sha,
        "1111111111111111111111111111111111111111"
    );
}

#[test]
fn cook_alias_status_has_no_adoption_projection_without_indexed_adoption() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let cook_id = "cook-issue-9168-none";
    let first = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "no-adoption-first", |_| Ok(json!({})))
        .expect("first run");
    record_cook_attempt_in_store(&lifecycle_store, cook_id, 1, &first.run_id)
        .expect("index first run");
    let latest = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "no-adoption-latest", |_| Ok(json!({})))
        .expect("latest run");
    record_cook_attempt_in_store(&lifecycle_store, cook_id, 2, &latest.run_id)
        .expect("index latest run");

    let projected = reconcile_status_in_store(
        &lifecycle_store,
        cook_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("Cook alias status")
    .record;
    assert_eq!(projected.run_id, latest.run_id);
    assert!(projected.adoption_run_id.is_none());
    assert!(projected.candidate_adoption().is_none());
}

#[test]
fn cook_alias_status_selects_latest_terminal_adoption_then_index_order() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let cook_id = "cook-issue-9168-terminal";
    let mut runs = Vec::new();
    for attempt in 1..=3 {
        let run = lifecycle_store
            .submit_plan_with_runtime_admission(
                &test_plan(),
                &format!("terminal-adoption-{attempt}"),
                |_| Ok(json!({})),
            )
            .expect("terminal run");
        record_cook_attempt_in_store(&lifecycle_store, cook_id, attempt, &run.run_id)
            .expect("index terminal run");
        start_candidate_adoption_with_policy_in_store(
            &lifecycle_store,
            &run.run_id,
            &format!("{attempt:040}"),
            "openai/gpt-5.6-sol",
            "cargo test",
            false,
            false,
        )
        .expect("start terminal adoption");
        finish_candidate_adoption_in_store(
            &lifecycle_store,
            &run.run_id,
            (attempt != 1).then(|| format!("attempt {attempt} failed")),
            false,
        )
        .expect("finish terminal adoption");
        runs.push(run);
    }
    for (run, timestamp) in runs.iter().zip([
        "2026-07-20T12:00:03+00:00",
        "2026-07-20T12:00:01+00:00",
        "2026-07-20T12:00:03+00:00",
    ]) {
        homeboy_core::test_support::with_isolated_home(|_| {
            let _config = homeboy_core::test_support::EnvVarGuard::set(
                homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
                lifecycle_store.roots().config(),
            );
            let _data = homeboy_core::test_support::EnvVarGuard::set(
                homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
                lifecycle_store.roots().data(),
            );
            rewrite_record_for_test(&run.run_id, |record| {
                record
                    .candidate_adoption_for_test()
                    .as_mut()
                    .expect("terminal adoption")
                    .updated_at = timestamp.to_string();
            })
        })
        .expect("set deterministic adoption timestamp");
    }

    let projected = reconcile_status_in_store(
        &lifecycle_store,
        cook_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("Cook alias status")
    .record;
    assert_eq!(projected.run_id, runs[2].run_id);
    assert_eq!(
        projected.adoption_run_id.as_deref(),
        Some(runs[2].run_id.as_str())
    );
    let adoption = projected.candidate_adoption().expect("terminal projection");
    assert_eq!(adoption.state, "failed");
    assert_eq!(adoption.candidate_sha, format!("{:040}", 3));
}

#[test]
fn exact_run_id_status_keeps_its_own_adoption_without_alias_projection() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let cook_id = "cook-issue-9168-exact";
    let earlier = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "exact-earlier", |_| Ok(json!({})))
        .expect("earlier run");
    record_cook_attempt_in_store(&lifecycle_store, cook_id, 1, &earlier.run_id)
        .expect("index earlier run");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &earlier.run_id,
        "2222222222222222222222222222222222222222",
        "openai/gpt-5.6-sol",
        "cargo test",
        false,
        false,
    )
    .expect("start earlier adoption");
    let latest = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "exact-latest", |_| Ok(json!({})))
        .expect("latest run");
    record_cook_attempt_in_store(&lifecycle_store, cook_id, 2, &latest.run_id)
        .expect("index latest run");

    let exact_earlier = reconcile_status_in_store(
        &lifecycle_store,
        &earlier.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("exact earlier status")
    .record;
    assert_eq!(exact_earlier.run_id, earlier.run_id);
    assert!(exact_earlier.adoption_run_id.is_none());
    assert_eq!(
        exact_earlier
            .candidate_adoption()
            .expect("own adoption")
            .candidate_sha,
        "2222222222222222222222222222222222222222"
    );

    let exact_latest = reconcile_status_in_store(
        &lifecycle_store,
        &latest.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("exact latest status")
    .record;
    assert_eq!(exact_latest.run_id, latest.run_id);
    assert!(exact_latest.adoption_run_id.is_none());
    assert!(exact_latest.candidate_adoption().is_none());
}

#[test]
fn candidate_adoption_status_persists_running_stale_resume_and_completion() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "adoption-progress", |_| Ok(json!({})))
        .expect("submit");
    let candidate = "a3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1";

    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        candidate,
        "openai/gpt-5.6-terra",
        "cargo test",
        false,
        false,
    )
    .expect("claim before verifier starts");
    let running = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("status exposes active adoption")
    .record;
    let adoption = running
        .candidate_adoption()
        .expect("durable adoption attempt");
    assert_eq!(adoption.state, "verification_running");
    assert_eq!(adoption.candidate_sha, candidate);
    assert_eq!(adoption.active_gate, "cargo test");

    let duplicate = start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        candidate,
        "openai/gpt-5.6-terra",
        "cargo test",
        false,
        false,
    )
    .expect_err("live duplicate is rejected");
    assert_eq!(duplicate.details["field"], "candidate_ref");

    homeboy_core::test_support::with_isolated_home(|_| {
        let _config = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
            lifecycle_store.roots().config(),
        );
        let _data = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
            lifecycle_store.roots().data(),
        );
        rewrite_record_for_test(&record.run_id, |record| {
            record.release_run_owner(&SealedWrite::for_test(), RunOwnerRole::CandidateAdoption);
        })
    })
    .expect("make owner stale without sleeping");
    let interrupted = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("status reconciles stale owner")
    .record;
    assert_eq!(
        interrupted.candidate_adoption().expect("attempt").state,
        "interrupted"
    );

    for (other_candidate, other_model) in [
        (
            "b3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1",
            "openai/gpt-5.6-terra",
        ),
        (candidate, "openai/gpt-5.6-sol"),
    ] {
        let conflict = start_candidate_adoption_with_policy_in_store(
            &lifecycle_store,
            &record.run_id,
            other_candidate,
            other_model,
            "cargo test",
            false,
            false,
        )
        .expect_err("interrupted attempt only resumes with exact candidate and model");
        assert_eq!(conflict.details["field"], "candidate_ref");
    }

    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        candidate,
        "openai/gpt-5.6-terra",
        "cargo test",
        false,
        false,
    )
    .expect("same immutable candidate resumes");
    checkpoint_candidate_adoption_in_store(
        &lifecycle_store,
        &record.run_id,
        "finalization",
        "finalize pull request",
    )
    .expect("finalization checkpoint");
    let finalizing = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("finalization status")
    .record;
    let adoption = finalizing.candidate_adoption().expect("attempt");
    assert_eq!(adoption.phase, "finalization");
    assert_eq!(adoption.active_gate, "finalize pull request");
    finish_candidate_adoption_in_store(&lifecycle_store, &record.run_id, None, false)
        .expect("terminal completion");
    let completed = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("completed status")
    .record;
    assert_eq!(completed.state(), RunExecutionState::Queued);
    assert!(completed
        .run_owner(RunOwnerRole::CandidateAdoption)
        .is_none());
    let adoption = completed
        .candidate_adoption()
        .expect("terminal attempt retained");
    assert_eq!(adoption.state, "completed");
    assert_eq!(adoption.resume_count, 1);
    assert!(adoption.completed_at.is_some());
    assert!(start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        candidate,
        "openai/gpt-5.6-terra",
        "cargo test",
        false,
        false,
    )
    .is_err());
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        candidate,
        "openai/gpt-5.6-terra",
        "cargo test",
        true,
        false,
    )
    .expect("explicit recipe policy permits a completed gate rerun");
}

#[test]
fn candidate_adoption_start_reconciles_dead_owner_without_status_poll() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = "adoption-owner-death-direct-resume";
    let candidate = "a3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1";
    let model = "openai/gpt-5.6-terra";
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), run_id, |_| Ok(json!({})))
        .expect("submitted");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        candidate,
        model,
        "candidate verification",
        false,
        false,
    )
    .expect("start adoption");
    homeboy_core::test_support::with_isolated_home(|_| {
        let _config = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
            lifecycle_store.roots().config(),
        );
        let _data = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
            lifecycle_store.roots().data(),
        );
        rewrite_record_for_test(run_id, |record| {
            record.release_run_owner(&SealedWrite::for_test(), RunOwnerRole::CandidateAdoption);
        })
    })
    .expect("simulate dead owner");

    let resumed = start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        run_id,
        candidate,
        model,
        "candidate verification",
        false,
        false,
    )
    .expect("same adoption resumes without a status poll");
    let adoption = resumed.candidate_adoption().expect("adoption");
    assert_eq!(adoption.state, "verification_running");
    assert_eq!(adoption.phase, "verification");
    assert_eq!(adoption.resume_count, 1);
    assert!(adoption.terminal_error.is_none());
}

#[test]
fn interrupted_candidate_adoption_can_be_explicitly_replaced_with_audit_history() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "adoption-replacement", |_| Ok(json!({})))
        .expect("submit");
    let original = "a3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1";
    let replacement = "b3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1";
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        original,
        "openai/gpt-5.6-terra",
        "cargo test",
        false,
        false,
    )
    .expect("start original adoption");
    assert!(start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        replacement,
        "openai/gpt-5.6-sol",
        "cargo test",
        false,
        true,
    )
    .is_err());

    homeboy_core::test_support::with_isolated_home(|_| {
        let _config = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
            lifecycle_store.roots().config(),
        );
        let _data = homeboy_core::test_support::EnvVarGuard::set(
            homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
            lifecycle_store.roots().data(),
        );
        rewrite_record_for_test(&record.run_id, |record| {
            record.release_run_owner(&SealedWrite::for_test(), RunOwnerRole::CandidateAdoption);
        })
    })
    .unwrap();
    reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("reconcile stale owner");
    let replaced = start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        replacement,
        "openai/gpt-5.6-sol",
        "cargo test",
        false,
        true,
    )
    .expect("explicitly replace interrupted adoption");

    let replacements = &replaced.candidate_acceptance().adoption_replacements;
    let current = replaced.candidate_adoption().expect("replacement adoption");
    assert_eq!(current.candidate_sha, replacement);
    assert_eq!(current.ai_model, "openai/gpt-5.6-sol");
    assert_eq!(replacements.len(), 1);
    assert_eq!(replacements[0].candidate_sha, original);
    assert_eq!(replacements[0].state, "interrupted");
}

#[test]
fn public_candidate_adoption_gate_progress_is_durable() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "adoption-gate-supervision", |_| {
            Ok(json!({}))
        })
        .expect("submit");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        "c3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1",
        "openai/gpt-5.6-terra",
        "cargo test",
        false,
        false,
    )
    .expect("start adoption");
    start_candidate_adoption_gate_in_store(
        &lifecycle_store,
        &record.run_id,
        "cargo test",
        u32::MAX,
        1800,
    )
    .expect("persist gate identity before child work");
    heartbeat_candidate_adoption_gate_in_store(
        &lifecycle_store,
        &record.run_id,
        crate::agent_task_gate::AgentTaskGateVisibility::Visible,
        crate::agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence,
        &crate::agent_task_gate::AgentTaskGateLiveStatus {
            command_started: true,
            visibility: crate::agent_task_gate::AgentTaskGateVisibility::Visible,
            reveal_policy: crate::agent_task_gate::AgentTaskGateRevealPolicy::FullEvidence,
            runner_job_id: None,
            lab_run_id: None,
            admission_wait: None,
            elapsed_ms: 42,
            queued_ms: None,
            last_progress_ms_ago: Some(7),
            progress: Some(homeboy_engine_primitives::command::CommandProgress {
                phase: "tests".to_string(),
                current: Some("case".to_string()),
                ..Default::default()
            }),
            output_tail: "running output tail".to_string(),
            preparation_step: None,
        },
    )
    .expect("persist periodic gate heartbeat");
    let running = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("read running adoption")
    .record;
    let adoption = running.candidate_adoption().expect("active adoption");
    assert_eq!(adoption.phase, "gate_running");
    assert_eq!(adoption.gate_process_group, Some(u32::MAX));
    assert_eq!(adoption.gate_timeout_seconds, Some(1800));
    assert_eq!(adoption.gate_output_tail, "running output tail");
    assert_eq!(adoption.gate_last_progress_ms_ago, Some(7));
    assert_eq!(
        adoption
            .gate_progress
            .as_ref()
            .expect("public progress")
            .current
            .as_deref(),
        Some("case")
    );
}

#[test]
fn private_candidate_adoption_gate_progress_is_redacted_before_persistence() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(
            &test_plan(),
            "private-adoption-gate-supervision",
            |_| Ok(json!({})),
        )
        .expect("submit");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        "d3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1",
        "openai/gpt-5.6-terra",
        "private gate",
        false,
        false,
    )
    .expect("start adoption");
    start_candidate_adoption_gate_in_store(
        &lifecycle_store,
        &record.run_id,
        "private gate",
        u32::MAX,
        1800,
    )
    .expect("persist gate identity before child work");
    heartbeat_candidate_adoption_gate_in_store(
        &lifecycle_store,
        &record.run_id,
        crate::agent_task_gate::AgentTaskGateVisibility::Private,
        crate::agent_task_gate::AgentTaskGateRevealPolicy::SummaryOnly,
        &crate::agent_task_gate::AgentTaskGateLiveStatus {
            command_started: true,
            visibility: crate::agent_task_gate::AgentTaskGateVisibility::Private,
            reveal_policy: crate::agent_task_gate::AgentTaskGateRevealPolicy::SummaryOnly,
            runner_job_id: None,
            lab_run_id: None,
            admission_wait: None,
            elapsed_ms: 42,
            queued_ms: None,
            last_progress_ms_ago: Some(7),
            progress: Some(homeboy_engine_primitives::command::CommandProgress {
                phase: "private-phase-secret".to_string(),
                current: Some("sha256:private-digest-123 count=42".to_string()),
                ..Default::default()
            }),
            output_tail: "private output secret".to_string(),
            preparation_step: None,
        },
    )
    .expect("persist policy-filtered heartbeat");

    let adoption = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("read running adoption")
    .record
    .candidate_adoption()
    .cloned()
    .expect("active adoption");
    assert_eq!(adoption.gate_output_tail, "private gate output withheld");
    assert!(adoption.gate_last_progress_ms_ago.is_none());
    assert!(adoption.gate_progress.is_none());
    let persisted = serde_json::to_string(&adoption).expect("adoption serializes");
    assert!(!persisted.contains("private-phase-secret"));
    assert!(!persisted.contains("private-digest-123"));
    assert!(!persisted.contains("private output secret"));
}

#[test]
fn cook_alias_status_projects_active_adoption_remediation() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let cook_id = "cook-adoption-remediation-status";
    let source_run_id = "cook-adoption-remediation-status-attempt-1";
    let remediation_run_id = "cook-adoption-remediation-status-attempt-2";
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, source_run_id, |_| Ok(json!({})))
        .expect("source run");
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, remediation_run_id, |_| Ok(json!({})))
        .expect("remediation run");
    record_cook_attempt_in_store(&lifecycle_store, cook_id, 1, source_run_id)
        .expect("source attempt");
    record_cook_attempt_in_store(&lifecycle_store, cook_id, 2, remediation_run_id)
        .expect("remediation attempt");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        source_run_id,
        "candidate",
        "model",
        "cargo test",
        false,
        false,
    )
    .expect("active adoption");

    checkpoint_candidate_adoption_remediation_in_store(
        &lifecycle_store,
        source_run_id,
        remediation_run_id,
    )
    .expect("remediation checkpoint");

    let projected = reconcile_status_in_store(
        &lifecycle_store,
        cook_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("Cook alias status")
    .record;
    assert_eq!(projected.adoption_run_id.as_deref(), Some(source_run_id));
    let adoption = projected.candidate_adoption().expect("projected adoption");
    assert_eq!(adoption.state, "verification_running");
    assert_eq!(adoption.phase, "provider_remediation");
    assert_eq!(
        adoption.remediation_run_id.as_deref(),
        Some(remediation_run_id)
    );
    assert_eq!(
        adoption.remediation_status_command.as_deref(),
        Some("homeboy agent-task status cook-adoption-remediation-status-attempt-2")
    );
}

#[cfg(unix)]
#[test]
fn candidate_adoption_reconciles_and_cancels_an_orphaned_gate_group() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "adoption-orphaned-gate", |_| {
            Ok(json!({}))
        })
        .expect("submit");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        "d3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1",
        "openai/gpt-5.6-terra",
        "sleep 30",
        false,
        false,
    )
    .expect("start adoption");
    let mut command = std::process::Command::new("sh");
    command.args(["-lc", "sleep 30"]);
    homeboy_core::engine::command::isolate_process_tree(&mut command);
    let mut child = command.spawn().expect("spawn isolated fake gate");
    let gate_pid = child.id();
    // Reap concurrently: an unreaped child remains a group member on macOS.
    let reaper = std::thread::spawn(move || child.wait());
    start_candidate_adoption_gate_in_store(
        &lifecycle_store,
        &record.run_id,
        "sleep 30",
        gate_pid,
        1800,
    )
    .expect("persist gate identity");
    // Keep the fixture rooted in its own store. Waiting for the global
    // environment lock can outlive the fake gate under parallel test load.
    lifecycle_store
        .rewrite_record_for_test(&record.run_id, |record| {
            record.release_run_owner(&SealedWrite::for_test(), RunOwnerRole::CandidateAdoption);
        })
        .expect("simulate controller interruption");

    let interrupted = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("reconcile orphaned gate")
    .record;
    assert_eq!(
        interrupted.candidate_adoption().expect("adoption").phase,
        "gate_orphaned"
    );
    assert!(start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        "d3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1",
        "openai/gpt-5.6-terra",
        "sleep 30",
        false,
        false,
    )
    .is_err());
    let cancelled = cancel_run_in_store(
        &lifecycle_store,
        &record.run_id,
        Some("recover orphaned gate"),
    )
    .expect("cancel orphaned gate");
    assert_eq!(
        cancelled.candidate_adoption().expect("adoption").state,
        "cancelled"
    );
    assert!(
        !homeboy_engine_primitives::command::process_group_is_running(gate_pid)
            .expect("inspect terminated gate group")
    );
    reaper.join().expect("join gate reaper").expect("reap gate");
}

#[cfg(unix)]
#[test]
fn candidate_adoption_cancellation_persists_request_before_group_termination() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "adoption-cancel-race", |_| Ok(json!({})))
        .expect("submit");
    start_candidate_adoption_with_policy_in_store(
        &lifecycle_store,
        &record.run_id,
        "e3c3ad9c2b75f8b03d503f4a09f0e2c4d47b57e1",
        "openai/gpt-5.6-terra",
        "sleep 30",
        false,
        false,
    )
    .expect("start adoption");
    let mut command = std::process::Command::new("sh");
    command.args(["-lc", "trap '' TERM; while :; do :; done"]);
    homeboy_core::engine::command::isolate_process_tree(&mut command);
    let mut child = command.spawn().expect("spawn isolated gate");
    start_candidate_adoption_gate_in_store(
        &lifecycle_store,
        &record.run_id,
        "sleep 30",
        child.id(),
        1800,
    )
    .expect("persist gate identity");
    let reaper = std::thread::spawn(move || child.wait());

    let cancelled = cancel_run_in_store(&lifecycle_store, &record.run_id, Some("operator cancel"))
        .expect("cancelled");
    let adoption = cancelled.candidate_adoption().expect("adoption");
    assert!(adoption.cancel_requested_at.is_some());
    assert_eq!(adoption.state, "cancelled");
    reaper
        .join()
        .expect("join gate reaper")
        .expect("reap isolated gate");
}

#[test]
fn execution_budget_reads_default_omission_and_reject_unsupported_versions_without_rewrite() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(&test_plan(), "future-budget", |_| Ok(json!({})))
        .expect("submitted");
    let mut raw: Value =
        serde_json::from_str(&std::fs::read_to_string(&record.plan_path).expect("persisted plan"))
            .expect("plan json");
    let mut omitted = raw.clone();
    omitted["options"]
        .as_object_mut()
        .expect("schedule options")
        .remove("execution_budget");
    std::fs::write(
        &record.plan_path,
        serde_json::to_vec(&omitted).expect("serialize authored defaults"),
    )
    .expect("replace plan");

    let preview = load_plan_in_store(&lifecycle_store, &record.run_id).expect("read-only preview");
    assert_eq!(
        preview.options.execution_budget,
        AgentTaskExecutionBudget::default()
    );
    let before = std::fs::read_to_string(&record.plan_path).expect("unmodified preview file");
    assert!(!before.contains("execution_budget"));

    let executed = load_plan_for_execution_in_store(&lifecycle_store, &record.run_id)
        .expect("canonical execution read");
    assert_eq!(executed, preview);
    assert_eq!(std::fs::read_to_string(&record.plan_path).unwrap(), before);

    for version in [0, 99] {
        raw["options"]["execution_budget"]["version"] = json!(version);
        let unsupported = serde_json::to_string_pretty(&raw).expect("serialize unsupported plan");
        std::fs::write(&record.plan_path, &unsupported).expect("replace plan");
        for result in [
            load_plan_in_store(&lifecycle_store, &record.run_id),
            load_plan_for_execution_in_store(&lifecycle_store, &record.run_id),
        ] {
            let error = result.expect_err("unsupported version rejected");
            assert_eq!(error.code, ErrorCode::ValidationInvalidArgument);
            assert!(error.message.contains(&format!(
                "unsupported agent-task execution budget version {version}"
            )));
        }
        let invalid: AgentTaskPlan = serde_json::from_value(raw.clone()).unwrap();
        lifecycle_store
            .write_controller_plan(&record.run_id, &invalid)
            .expect_err("store writes cannot restamp unsupported budgets");
        assert_eq!(
            std::fs::read_to_string(&record.plan_path).expect("unsupported plan retained"),
            unsupported
        );
    }
    raw["options"]["execution_budget"]
        .as_object_mut()
        .unwrap()
        .remove("version");
    let unversioned = serde_json::to_string_pretty(&raw).unwrap();
    std::fs::write(&record.plan_path, &unversioned).unwrap();
    load_plan_for_execution_in_store(&lifecycle_store, &record.run_id)
        .expect_err("an explicit budget requires its version");
    assert_eq!(
        std::fs::read_to_string(&record.plan_path).unwrap(),
        unversioned
    );
}

#[test]
fn detached_lab_handoff_persists_inspectable_running_record() {
    super::ensure_runner_continuation_provider_reset_hook();
    with_isolated_home(|_| {
        // A detached running record reconciles against runner connectivity. Install
        // a connected runner so the record is not flagged `runner_disconnected`
        // stale by the no-op default (#8964). The guard restores the default on drop.
        let _runner =
            RunnerContinuationTestGuard::install(Box::new(super::ConnectedRunnerProvider));
        for (run_id, handoff) in [
            ("agent-task-detached-cook", "cook"),
            ("agent-task-detached-batch", "cook-batch"),
            ("agent-task-detached-retry", "run-plan"),
        ] {
            let command = vec![
                "homeboy".to_string(),
                "agent-task".to_string(),
                handoff.to_string(),
            ];
            let record = record_detached_lab_run(DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: "job-123",
                remote_workspace: "/runner/workspace/repo",
                remote_command: &command,
            })
            .expect("detached handoff recorded");

            let loaded = reconcile_status(run_id).expect("status resolves");
            let log = logs(run_id).expect("logs resolve");
            let artifacts = artifacts(run_id).expect("artifacts resolve");

            assert_eq!(record.run_id, run_id);
            assert_eq!(loaded.state(), RunExecutionState::Running);
            assert_eq!(loaded.tasks[0].state(), ControlPlaneState::Running);
            assert_eq!(loaded.runner_id(), Some("homeboy-lab"));
            assert_eq!(loaded.runner_job_id(), Some("job-123"));
            assert!(!loaded.is_stale_running());
            assert_eq!(log.events.len(), 1);
            assert!(artifacts.evidence_refs.is_empty());
        }
    });
}

#[test]
fn retry_uses_controller_plan_when_runner_projection_replaces_plan_path() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "runner-projected-retry", |_| Ok(json!({})))
        .expect("controller plan submitted");
    let mut projected = lifecycle_store
        .read_record(&record.run_id)
        .expect("source record");
    projected.plan_path =
        "/home/chubes/.local/share/homeboy/agent-task-runs/runner-projected-retry/plan.json"
            .to_string();
    lifecycle_store
        .write_record(&projected)
        .expect("runner projection mirrored");

    let retry_record = retry_with_runtime_admission_in_store(
        &lifecycle_store,
        &record.run_id,
        Some("runner-projected-retry-local"),
        false,
        false,
        |_| Ok(json!({})),
    )
    .expect("local retry uses controller plan");
    assert_eq!(
        load_plan_in_store(&lifecycle_store, &retry_record.run_id).expect("retry plan"),
        plan
    );

    std::fs::remove_file(record.plan_path).expect("remove authoritative controller plan");
    let error = retry_with_runtime_admission_in_store(
        &lifecycle_store,
        &record.run_id,
        Some("missing-controller-plan"),
        false,
        false,
        |_| Ok(json!({})),
    )
    .expect_err("missing controller plan fails closed");
    assert_eq!(error.code, ErrorCode::InternalIoError);
}

/// Persisting a terminal Lab-bound record from inside a config-lock section is
/// the deadlock class behind #10751.
///
/// `store::write_record` reaches `workspace_authority::persist_terminal_from_record`,
/// which acquires the config lock, but only when the record is terminal *and*
/// Lab-runner bound *and* carries a `remote_workspace`. `flock(2)` is owned by
/// the open file description, so before the reentrancy repair that nested
/// acquisition blocked in the kernel forever, poisoning the process-wide
/// isolated-home mutex and wedging every remaining test in this binary.
///
/// #10754 removed the one nesting site it found (`store::mutate_record`); the
/// stall reappeared at `agent_task_service::execution`, which holds the lock
/// across `record_cook_attempt` -> `store::write_record`. This pins the shape
/// rather than either individual call site.
///
/// The write runs on a worker thread under a bounded wait so a regression fails
/// this test by name instead of consuming the entire CI test phase silently.
#[test]
fn terminal_lab_record_persists_from_inside_a_config_lock_section() {
    with_isolated_home(|_| {
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        let mut record = record_detached_lab_run(DetachedLabRunRecord {
            run_id: "config-lock-nested-terminal",
            runner_id: "homeboy-lab",
            runner_job_id: "job-nested",
            remote_workspace: "/runner/workspace/homeboy",
            remote_command: &command,
        })
        .expect("detached lab run");
        record.set_state_for_test(RunExecutionState::Succeeded);

        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(homeboy_core::config::with_config_lock(|| {
                test_lifecycle_store().write_record(&record)
            }));
        });

        receiver
            .recv_timeout(std::time::Duration::from_secs(90))
            .expect(
                "persisting a terminal Lab-bound record inside a config-lock section deadlocked; \
                 the config lock is not reentrancy-safe",
            )
            .expect("terminal record persists");

        let stored = store::read_record("config-lock-nested-terminal").expect("stored record");
        assert_eq!(stored.state(), RunExecutionState::Succeeded);

        let authority =
            crate::agent_task_lifecycle::workspace_authority::resolve_workspace_terminal_authority(
                "config-lock-nested-terminal",
                "homeboy-lab",
                "/runner/workspace/homeboy",
                Some("job-nested"),
            )
            .expect("terminal authority resolves");
        assert!(
            authority.is_some(),
            "the nested write must still persist terminal workspace authority, not skip it"
        );
    });
}

#[test]
fn accepted_handoff_waits_for_authoritative_aggregate_after_terminal_daemon_status() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    for (run_id, job_status) in [
        (
            "agent-task-remote-failure",
            homeboy_core::api_jobs::JobStatus::Failed,
        ),
        (
            "agent-task-remote-cancellation",
            homeboy_core::api_jobs::JobStatus::Cancelled,
        ),
    ] {
        let mut record = record_detached_lab_run_in_store(
            &lifecycle_store,
            DetachedLabRunRecord {
                run_id,
                runner_id: "homeboy-lab",
                runner_job_id: "00000000-0000-0000-0000-000000000123",
                remote_workspace: "/runner/workspace/repo",
                remote_command: &command,
            },
        )
        .expect("accepted handoff");
        let mut snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
        snapshot.job.status = job_status;
        snapshot.events.clear();

        reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
            .expect("terminal daemon result records pending synchronization");

        assert_eq!(record.state(), RunExecutionState::Running);
        assert_eq!(record.runner_job_status(), Some(job_status));
        assert!(matches!(
            record.runner_synchronization(),
            Some(RunnerSynchronization::Pending)
        ));
        assert_eq!(
            record.runner_phase().phase.as_deref(),
            Some("awaiting_runner_synchronization")
        );
    }
}

#[test]
fn terminal_projection_keeps_prior_commit_when_interrupted_before_commit() {
    with_isolated_home(|_| {
        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        let mut record = record_detached_lab_run(DetachedLabRunRecord {
            run_id: "agent-task-disconnected-child",
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        })
        .expect("running proxy");
        let before = record.clone();
        let snapshot = terminal_child_snapshot(&succeeded_aggregate(&test_plan()));
        store::fail_next_record_write_for_test();

        reconcile_runner_job_snapshot_in_store(&test_lifecycle_store(), &mut record, &snapshot)
            .expect_err("controller persistence failure is surfaced");

        assert_eq!(record, before);
        let persisted = reconcile_status(&record.run_id).expect("persisted controller record");
        assert_eq!(persisted.state(), RunExecutionState::Running);
        assert!(persisted.artifact_refs.is_empty());
        assert!(store::read_aggregate(&record.run_id).is_err());
    });
}

#[test]
fn terminal_proxy_reconciliation_hydrates_persisted_nested_result_idempotently() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let mut record = record_detached_lab_run_in_store(
        &lifecycle_store,
        DetachedLabRunRecord {
            run_id: "agent-task-persisted-result",
            runner_id: "homeboy-lab",
            runner_job_id: "00000000-0000-0000-0000-000000000123",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        },
    )
    .expect("running proxy");
    record.plan_path =
        "/home/lab/.local/share/homeboy/agent-task-runs/agent-task-persisted-result/plan.json"
            .to_string();
    lifecycle_store
        .write_record(&record)
        .expect("runner-local plan projection");
    apply_runner_job_terminal_state(
        &mut record,
        homeboy_core::api_jobs::JobStatus::Succeeded,
        &[],
    );
    lifecycle_store
        .write_record(&record)
        .expect("legacy terminal projection without aggregate");

    let mut aggregate = succeeded_aggregate(&test_plan());
    aggregate.outcomes[0].artifacts = vec![AgentTaskArtifact {
        schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
        id: "final-patch".to_string(),
        kind: "patch".to_string(),
        name: Some("final.patch".to_string()),
        label: None,
        role: Some("patch".to_string()),
        semantic_key: None,
        path: Some("artifacts/final.patch".to_string()),
        url: None,
        mime: Some("text/x-diff".to_string()),
        size_bytes: Some(18_928),
        sha256: Some(
            "062f5c460c2dfb279277b75d5a16a04e3178ace1f35ce7b10da5e17441b37071".to_string(),
        ),
        metadata: json!({ "source_snapshot": "snapshot-1" }),
    }];
    aggregate.outcomes[0].evidence_refs = vec![AgentTaskEvidenceRef {
        kind: "transcript".to_string(),
        uri: "homeboy://lab/transcript".to_string(),
        label: Some("Provider transcript".to_string()),
    }];
    aggregate.outcomes[0].metadata = json!({
        "provider": "pi",
        "provider_run_id": "provider-run-1",
    });
    let snapshot = persisted_terminal_result_snapshot(&aggregate);

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("hydrate persisted result");
    let status = reconcile_status_in_store(
        &lifecycle_store,
        &record.run_id,
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("hydrated status without runner plan access")
    .record;
    let artifact_report =
        artifacts_in_store(&lifecycle_store, &record.run_id).expect("hydrated artifacts");
    assert_eq!(status.state(), RunExecutionState::Succeeded);
    assert_eq!(artifact_report.artifacts.len(), 1);
    assert_eq!(artifact_report.artifacts[0].id, "final-patch");
    assert_eq!(artifact_report.artifacts[0].size_bytes, Some(18_928));
    assert_eq!(
        artifact_report.artifacts[0].sha256.as_deref(),
        Some("062f5c460c2dfb279277b75d5a16a04e3178ace1f35ce7b10da5e17441b37071")
    );
    assert!(artifact_report
        .evidence_refs
        .iter()
        .any(|reference| reference.kind == "transcript"));
    let aggregate = lifecycle_store
        .read_aggregate(&record.run_id)
        .expect("persisted authoritative aggregate");
    let review = crate::agent_task_aggregate::AgentTaskAggregateReport::from(aggregate.outcomes);
    assert_eq!(review.summary.apply_candidates, 0);

    reconcile_runner_job_snapshot_in_store(&lifecycle_store, &mut record, &snapshot)
        .expect("idempotent replay");
    assert_eq!(
        artifacts_in_store(&lifecycle_store, &record.run_id)
            .expect("replayed artifacts")
            .artifacts
            .len(),
        1
    );
}

#[test]
fn transport_proxy_snapshot_reconciliation_advances_queued_lifecycle() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let command = vec!["homeboy".to_string(), "agent-task".to_string()];
    let mut record = record_lab_offload_planned_with_submission_in_store(
        &lifecycle_store,
        LabOffloadProxyPlan {
            run_id: "agent-task-disconnected-child",
            runner_id: "homeboy-lab",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
            durable_plan: None,
        },
        &stub_lab_offload_submission,
    )
    .expect("planned proxy");
    let job_id = "00000000-0000-0000-0000-000000000123";
    record.set_runner_binding_for_test(Some("homeboy-lab"), Some(job_id));
    record.set_runner_execution_for_test(
        homeboy_core::runner_execution_envelope::RunnerExecutionRecord::in_flight(
            job_id,
            "homeboy-lab",
            "daemon",
        )
        .with_job_id(job_id),
    );

    let aggregate = succeeded_aggregate(&test_plan());
    reconcile_runner_job_snapshot_in_store(
        &lifecycle_store,
        &mut record,
        &terminal_child_snapshot(&aggregate),
    )
    .expect("transport proxy reconciliation");

    assert_eq!(record.state(), RunExecutionState::Succeeded);
    assert_eq!(record.tasks[0].state(), ControlPlaneState::Succeeded);
    assert_eq!(
        record
            .runner_job_status()
            .map(|status| status.as_str())
            .unwrap_or_default(),
        "succeeded"
    );
    assert_eq!(
        record.runner_execution_status().unwrap_or_default(),
        "succeeded"
    );
}

#[test]
fn terminal_executor_artifacts_are_projected_under_logical_ids() {
    with_isolated_home(|_| {
        let lifecycle_store = test_lifecycle_store();
        let root = tempfile::tempdir().expect("executor artifact root");
        let patch = root.path().join("patch.diff");
        std::fs::write(&patch, "patch bytes").expect("write patch");
        let plan = test_plan();
        let mut aggregate = succeeded_aggregate(&plan);
        let task_selector =
            homeboy_core::execution_contract::encode_uri_component(&aggregate.outcomes[0].task_id);
        aggregate.outcomes[0].evidence_refs.push(crate::agent_task::AgentTaskEvidenceRef {
        kind: "patch".to_string(),
        uri: format!("homeboy://agent-task/run/projection-parity/artifacts#task={task_selector}&artifact=patch"),
        label: None,
    });
        aggregate.outcomes[0].artifacts.push(AgentTaskArtifact {
            schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
            id: "patch".to_string(),
            kind: "patch".to_string(),
            name: None,
            label: None,
            role: None,
            semantic_key: None,
            path: Some(patch.display().to_string()),
            url: None,
            mime: Some("text/x-patch".to_string()),
            size_bytes: Some(11),
            sha256: Some(homeboy_core::artifact_metadata::sha256_file(&patch).expect("sha")),
            metadata: json!({ "executor_artifact_finalized": true }),
        });
        for (id, kind, bytes) in [
            ("transcript", "transcript", b"transcript bytes".as_slice()),
            (
                "agent-result",
                "agent-result",
                b"agent result bytes".as_slice(),
            ),
        ] {
            let artifact = root.path().join(id);
            std::fs::write(&artifact, bytes).expect("write terminal artifact");
            aggregate.outcomes[0].artifacts.push(AgentTaskArtifact {
                schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
                id: id.to_string(),
                kind: kind.to_string(),
                name: None,
                label: None,
                role: None,
                semantic_key: None,
                path: Some(artifact.display().to_string()),
                url: None,
                mime: Some("text/plain".to_string()),
                size_bytes: Some(bytes.len() as u64),
                sha256: Some(homeboy_core::artifact_metadata::sha256_file(&artifact).expect("sha")),
                metadata: json!({ "executor_artifact_finalized": true }),
            });
        }
        lifecycle_store
            .submit_plan_with_runtime_admission(&plan, "projection-parity", |_| Ok(json!({})))
            .expect("submit");
        record_run_aggregate_in_store(&lifecycle_store, "projection-parity", &plan, &aggregate)
            .expect("record aggregate");
        reconcile_terminal_artifact_projection("projection-parity").expect("idempotent projection");
        let record = reconcile_status_in_store(
            &lifecycle_store,
            "projection-parity",
            AgentTaskStatusOptions::default(),
            false,
        )
        .expect("terminal record")
        .record;
        assert!(
            matches!(
                record.terminal_evidence().artifact_projection,
                Some(crate::agent_task_lifecycle::ArtifactProjection::Complete)
            ),
            "{:#}",
            record.metadata()
        );

        let store = homeboy_core::observation::ObservationStore::open_initialized_in_roots(
            lifecycle_store.roots(),
        )
        .expect("store");
        let artifact = homeboy_core::observation::runs_service::resolve_artifact_for_run(
            &store,
            "projection-parity",
            "patch",
        )
        .expect("resolve logical patch id");
        assert_eq!(artifact.run_id, "projection-parity");
        assert_eq!(artifact.kind, "patch");
        let canonical_id = artifact.id.clone();
        let digest = artifact.sha256.clone().expect("retained digest");
        // The reference service owns pointer identities; the byte selector consumes
        // its actual metadata rather than assuming a content-ID hashing convention.
        use homeboy_control_plane_contract::{ControlPlaneReferenceType, ReferenceId, RunId};
        let service = crate::orchestration::OrchestrationService::new(
            crate::orchestration::LifecycleStoreLookup::new(lifecycle_store),
        );
        let run = RunId::new("projection-parity").expect("run");
        let status = service.run(&run).expect("status resource");
        let reference = status
            .artifacts
            .iter()
            .find(|reference| {
                reference
                    .uri
                    .starts_with("homeboy://agent-task/run/projection-parity/artifacts#")
            })
            .expect("status producer reference");
        assert_ne!(reference.id, canonical_id);
        let records = store.list_artifacts(run.as_str()).expect("inventory");
        std::fs::remove_file(&patch).expect("remove original producer path");
        for token in [reference.id.clone(), format!("artifact/{}", reference.id)] {
            let selected = homeboy_core::observation::runs_service::select_artifact_record(
                run.as_str(),
                &token,
                &records,
                |id| {
                    service
                        .reference(
                            &run,
                            ControlPlaneReferenceType::Artifact,
                            &ReferenceId::new(id).expect("reference id"),
                        )
                        .map_err(|error| {
                            homeboy_core::Error::internal_unexpected(error.to_string())
                        })
                },
            )
            .expect("select status reference")
            .expect("canonical bytes record");
            assert_eq!(selected.id, canonical_id);
            let destination = root.path().join(format!(
                "reference-{}.patch",
                token.starts_with("artifact/")
            ));
            homeboy_core::observation::runs_service::copy_local_file_artifact(
                selected,
                Some(destination.clone()),
            )
            .expect("copy retained bytes");
            assert_eq!(
                std::fs::read(&destination).expect("destination"),
                b"patch bytes"
            );
            assert_eq!(
                homeboy_core::artifact_metadata::sha256_file(&destination)
                    .expect("independent digest"),
                digest
            );
        }
        assert_eq!(
            std::fs::read(&artifact.path).expect("projected bytes"),
            b"patch bytes"
        );
        let fetched = homeboy_core::observation::runs_service::copy_local_file_artifact(
            homeboy_core::observation::runs_service::resolve_artifact_for_run(
                &store,
                "projection-parity",
                "patch",
            )
            .expect("resolve runs artifact token"),
            Some(root.path().join("retrieved.patch")),
        )
        .expect("retrieve projected artifact");
        assert_eq!(
            std::fs::read(fetched.output_path).expect("retrieved bytes"),
            b"patch bytes"
        );
        for (id, bytes) in [
            ("transcript", b"transcript bytes".as_slice()),
            ("agent-result", b"agent result bytes".as_slice()),
        ] {
            let artifact = homeboy_core::observation::runs_service::resolve_artifact_for_run(
                &store,
                "projection-parity",
                id,
            )
            .expect("resolve logical terminal artifact");
            assert_eq!(
                std::fs::read(artifact.path).expect("projected bytes"),
                bytes
            );
        }
    });
}

#[test]
fn terminal_executor_artifact_projection_rejects_mismatched_bytes() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let root = tempfile::tempdir().expect("executor artifact root");
    let patch = root.path().join("patch.diff");
    std::fs::write(&patch, "expected patch").expect("write patch");
    let plan = test_plan();
    let mut aggregate = succeeded_aggregate(&plan);
    aggregate.outcomes[0].artifacts.push(AgentTaskArtifact {
        schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
        id: "patch".to_string(),
        kind: "patch".to_string(),
        name: None,
        label: None,
        role: None,
        semantic_key: None,
        path: Some(patch.display().to_string()),
        url: None,
        mime: Some("text/x-patch".to_string()),
        size_bytes: Some("expected patch".len() as u64),
        sha256: Some(homeboy_core::artifact_metadata::sha256_file(&patch).expect("sha")),
        metadata: json!({ "executor_artifact_finalized": true }),
    });
    std::fs::write(&patch, "tampered patch").expect("tamper patch");
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "projection-tampered", |_| Ok(json!({})))
        .expect("submit");
    record_run_aggregate_in_store(&lifecycle_store, "projection-tampered", &plan, &aggregate)
        .expect("record aggregate");

    let record = reconcile_status_in_store(
        &lifecycle_store,
        "projection-tampered",
        AgentTaskStatusOptions::default(),
        false,
    )
    .expect("terminal record")
    .record;
    assert!(matches!(
        record.terminal_evidence().artifact_projection,
        Some(crate::agent_task_lifecycle::ArtifactProjection::Failed(_))
    ));
    assert!(record
        .terminal_evidence()
        .artifact_projection
        .as_ref()
        .and_then(|projection| projection.failure())
        .is_some_and(|failure| failure.error.contains("does not match")));
    let store = homeboy_core::observation::ObservationStore::open_initialized_in_roots(
        &context.path_roots(),
    )
    .expect("store");
    assert!(
        homeboy_core::observation::runs_service::resolve_artifact_for_run(
            &store,
            "projection-tampered",
            "patch",
        )
        .is_err()
    );
}

#[test]
fn controller_leaves_runner_artifact_projection_pending_when_it_cannot_mirror_bytes() {
    with_isolated_home(|_| {
        let plan = test_plan();
        let mut aggregate = succeeded_aggregate(&plan);
        aggregate.outcomes[0].artifacts = vec![
            AgentTaskArtifact {
                schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
                id: "report".to_string(),
                kind: "patch".to_string(),
                name: None,
                label: None,
                role: None,
                semantic_key: None,
                path: Some("/runner/private/one.patch".to_string()),
                url: None,
                mime: Some("text/x-patch".to_string()),
                size_bytes: Some(3),
                sha256: Some("one".to_string()),
                metadata: json!({ "executor_artifact_finalized": true }),
            },
            AgentTaskArtifact {
                schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
                id: "patch".to_string(),
                kind: "report".to_string(),
                name: None,
                label: None,
                role: None,
                semantic_key: None,
                path: Some("/runner/private/two.json".to_string()),
                url: None,
                mime: Some("application/json".to_string()),
                size_bytes: Some(3),
                sha256: Some("two".to_string()),
                metadata: json!({ "executor_artifact_finalized": true }),
            },
        ];
        let submitted = submit_plan(&plan, Some("projection/run with space")).expect("submit");
        record_runner_job_identity(&submitted.run_id, "runner/a:lab", "job-1")
            .expect("runner identity");
        record_run_aggregate(&submitted.run_id, &plan, &aggregate).expect("controller projection");

        let record = reconcile_status(&submitted.run_id).expect("status");
        assert!(matches!(
            record.terminal_evidence().artifact_projection,
            Some(crate::agent_task_lifecycle::ArtifactProjection::Pending(_))
        ));
        assert!(record
            .terminal_evidence()
            .artifact_projection
            .as_ref()
            .and_then(|projection| projection.failure())
            .is_some_and(|failure| !failure.error.is_empty()));
        assert_eq!(
            record
                .terminal_evidence()
                .artifact_projection
                .as_ref()
                .and_then(|projection| projection.failure())
                .expect("recoverable projection")
                .recovery_action
                .command,
            format!("homeboy agent-task status {}", submitted.run_id)
        );
        assert!(
            run_owes_candidate_follow_up_in_store(&test_lifecycle_store(), &submitted.run_id)
                .expect("pending import retains the runner workspace")
        );
        let store = homeboy_core::observation::ObservationStore::open_initialized().expect("store");
        let canonical_id = store
            .list_artifacts(&submitted.run_id)
            .unwrap()
            .into_iter()
            .find(|artifact| {
                artifact
                    .metadata_json
                    .pointer("/agent_task/logical_artifact_id")
                    .and_then(Value::as_str)
                    == Some("report")
            })
            .unwrap()
            .id;
        let remote_alias = homeboy_core::observation::runs_service::resolve_artifact_for_run(
            &store,
            &submitted.run_id,
            &canonical_id,
        )
        .expect("runner artifact alias remains available");
        assert_eq!(remote_alias.artifact_type, "remote_file");
        assert!(
            homeboy_core::execution_contract::is_remote_runner_artifact_path(&remote_alias.path)
        );
        assert_eq!(
            verified_controller_artifact_projection_path(
                &submitted.run_id,
                &aggregate.outcomes[0].task_id,
                &aggregate.outcomes[0].artifacts[0],
            )
            .expect("verify controller projection"),
            None,
        );
    });
}

#[test]
fn duplicate_runner_artifact_ids_fail_closed_before_projection() {
    with_isolated_home(|_| {
        let plan = test_plan();
        let mut aggregate = succeeded_aggregate(&plan);
        let bytes = b"runner patch";
        let artifact = AgentTaskArtifact {
            schema: crate::agent_task::AGENT_TASK_ARTIFACT_SCHEMA.to_string(),
            id: "patch".to_string(),
            kind: "patch".to_string(),
            name: None,
            label: None,
            role: None,
            semantic_key: None,
            path: Some("/runner/private/patch.diff".to_string()),
            url: None,
            mime: Some("text/x-patch".to_string()),
            size_bytes: Some(bytes.len() as u64),
            sha256: Some(format!("{:x}", Sha256::digest(bytes))),
            metadata: json!({ "executor_artifact_finalized": true }),
        };
        aggregate.outcomes[0].artifacts.push(artifact.clone());
        let mut duplicate_outcome = aggregate.outcomes[0].clone();
        duplicate_outcome.task_id = "task-b".to_string();
        duplicate_outcome.artifacts = vec![artifact];
        aggregate.outcomes.push(duplicate_outcome);

        let submitted = submit_plan(&plan, Some("duplicate-runner-artifact")).expect("submit");
        record_runner_job_identity(&submitted.run_id, "homeboy-lab", "job-1")
            .expect("runner identity");
        record_run_aggregate(&submitted.run_id, &plan, &aggregate).expect("record aggregate");

        let record = reconcile_status(&submitted.run_id).expect("terminal record");
        assert!(matches!(
            record.terminal_evidence().artifact_projection,
            Some(crate::agent_task_lifecycle::ArtifactProjection::Failed(_))
        ));
        assert!(record
            .terminal_evidence()
            .artifact_projection
            .as_ref()
            .and_then(|projection| projection.failure())
            .is_some_and(|failure| failure.error.contains("reuses artifact id 'patch'")));
        assert!(
            run_owes_candidate_follow_up_in_store(&test_lifecycle_store(), &submitted.run_id)
                .expect("duplicate identity retains the runner workspace")
        );
        let artifacts = homeboy_core::observation::ObservationStore::open_initialized()
            .expect("store")
            .list_artifacts(&submitted.run_id)
            .expect("artifact records");
        assert!(
            artifacts.is_empty(),
            "no ambiguous artifact may be imported"
        );
    });
}

#[test]
fn corrected_promotion_replaces_gate_failed_latest_proof() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    let run_id = "run-corrected-promotion";
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, run_id, |_| Ok(json!({})))
        .expect("submitted");

    let gate_failed = json!({
        "schema": "homeboy/agent-task-promotion-report/v1",
        "status": "gate_failed",
        "source": { "kind": "aggregate", "task_id": "task-a", "run_id": run_id },
        "to_worktree": "homeboy@fix-8307",
        "target": { "worktree": "homeboy@fix-8307", "path": "/repo" },
        "candidate": { "base_sha": "base", "candidate_sha": "first.patch", "tree_sha": "tree" },
        "changed_files": ["src/lib.rs"],
        "gate_results": [{ "id": "test", "name": "cargo test", "kind": "command", "status": "failed" }],
        "provenance": { "candidate": { "kind": "git", "fingerprint": { "schema": "homeboy/agent-task-candidate-fingerprint/v2", "target_path": "/repo", "head": "base", "changed_files": ["src/lib.rs"], "tree": "first" } } },
        "operator_notification": { "status": "blocked", "message": "gates failed" }
    });
    let corrected = json!({
        "schema": "homeboy/agent-task-promotion-report/v1",
        "status": "applied",
        "source": { "kind": "aggregate", "task_id": "task-a", "run_id": run_id },
        "to_worktree": "homeboy@fix-8307",
        "target": { "worktree": "homeboy@fix-8307", "path": "/repo" },
        "candidate": { "base_sha": "base", "candidate_sha": "corrected.patch", "tree_sha": "corrected-tree" },
        "changed_files": ["src/lib.rs"],
        "gate_results": [{ "id": "test", "name": "cargo test", "kind": "command", "status": "passed" }],
        "provenance": { "candidate": { "kind": "git", "fingerprint": { "schema": "homeboy/agent-task-candidate-fingerprint/v2", "target_path": "/repo", "head": "base", "changed_files": ["src/lib.rs"], "tree": "corrected" } } },
        "operator_notification": { "status": "completed", "message": "gates passed" }
    });

    record_promotion_in_store(&lifecycle_store, run_id, gate_failed)
        .expect("gate failure recorded");
    let gate_failed_record = lifecycle_store
        .read_record(run_id)
        .expect("gate failure lifecycle state");
    assert_eq!(
        gate_failed_record.state(),
        RunExecutionState::CandidateRecoverable,
        "a promoted candidate blocked by gates remains recoverable rather than successful"
    );
    let updated = record_promotion_in_store(&lifecycle_store, run_id, corrected.clone())
        .expect("correction recorded");

    let latest: crate::agent_task_promotion::AgentTaskPromotionReport = serde_json::from_value(
        updated
            .cook_delivery()
            .artifacts()
            .promotion
            .clone()
            .unwrap(),
    )
    .expect("latest promotion is finalization proof");
    assert_eq!(
        latest.status,
        crate::agent_task_promotion::AgentTaskPromotionStatus::Applied
    );
    assert_eq!(
        latest.candidate.as_ref().unwrap().candidate_sha,
        "corrected.patch"
    );
    assert_eq!(updated.cook_delivery().artifacts().promotions.len(), 2);
    assert_eq!(updated.state(), RunExecutionState::CandidateRecoverable);
}

#[test]
fn sparse_aggregate_only_remote_dispatch_failure_adds_remote_evidence_refs() {
    with_isolated_home(|_| {
        let aggregate = AgentTaskAggregate {
            schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: "remote-plan".to_string(),
            totals: AgentTaskAggregateTotals {
                failed: 1,
                ..AgentTaskAggregateTotals::default()
            },
            outcomes: vec![AgentTaskOutcome {
                task_id: "cook-conductor".to_string(),
                status: crate::agent_task::AgentTaskOutcomeStatus::Failed,
                summary: Some("Remote provider agent task failed.".to_string()),
                failure_classification: Some(AgentTaskFailureClassification::Provider),
                outputs: serde_json::json!({}),
                metadata: serde_json::json!({
                    "provider": "fixture.agent-task-executor",
                    "provider_run_result": {
                        "schema": "custom-provider/agent-task-run-result/v1",
                        "status": "failed",
                        "failure_classification": "runtime"
                    }
                }),
                ..Default::default()
            }],
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: AgentTaskQueueStatus {
                max_concurrency: 1,
                completed: 1,
                ..AgentTaskQueueStatus::default()
            },
        };
        let envelope = serde_json::json!({
            "schema": "homeboy/agent-task-dispatch/v1",
            "run_id": "remote-run",
            "plan_id": "remote-plan",
            "state": "failed",
            "aggregate": aggregate,
        });

        record_remote_dispatch_failure(
            AgentTaskRemoteDispatchFailure {
                identity: RunDispatchIdentity {
                    run_id: "local-sparse-run",
                    runner_id: "lab-a",
                },
                local_command: vec![
                    "homeboy".to_string(),
                    "agent-task".to_string(),
                    "cook".to_string(),
                ],
                remote_command: vec![
                    "homeboy".to_string(),
                    "agent-task".to_string(),
                    "cook".to_string(),
                ],
                remote_workspace: "/runner/workspace/conductor",
                stdout: "",
                stderr: &envelope.to_string(),
                exit_code: 1,
            },
            &envelope,
        )
        .expect("sparse dispatch failure recorded")
        .expect("dispatch envelope recognized");

        let loaded = reconcile_status("local-sparse-run").expect("status loaded");
        let artifacts = artifacts("local-sparse-run").expect("artifacts loaded");
        let raw_aggregate = test_lifecycle_store()
            .aggregate_source("local-sparse-run")
            .expect("aggregate source");

        assert_eq!(loaded.tasks[0].task_id, "cook-conductor");
        assert_eq!(loaded.tasks[0].backend, "fixture.agent-task-executor");
        assert_eq!(loaded.remote_run_id().unwrap_or_default(), "remote-run");
        assert!(artifacts
            .evidence_refs
            .iter()
            .any(|evidence| evidence.kind == "remote-agent-task-logs"));
        assert!(artifacts
            .evidence_refs
            .iter()
            .any(|evidence| evidence.kind == "remote-agent-task-review"));
        assert!(raw_aggregate.contains("custom-provider/agent-task-run-result/v1"));
        assert!(raw_aggregate.contains("failure_classification"));
    });
}

/// Status, logs, artifacts and existence describe the same sanitized run identity.
#[test]
fn lifecycle_store_round_trips_record_log_artifacts_and_lifecycle_contract() {
    with_isolated_home(|_| {
        let lifecycle_store = test_lifecycle_store();
        let mut plan = test_plan();
        plan.tasks[0].workspace.cleanup = Some("preserve".to_string());
        let mut aggregate = succeeded_aggregate(&plan);
        aggregate.outcomes[0].artifacts = vec![artifact_ref_artifact(
            "patch",
            "patch",
            None,
            Some("/tmp/patch.diff"),
        )];
        aggregate.outcomes[0].evidence_refs = vec![AgentTaskEvidenceRef {
            kind: "transcript".to_string(),
            uri: "file:///tmp/transcript.json".to_string(),
            label: Some("provider transcript".to_string()),
        }];

        let record = record_completed_run(&plan, &aggregate, Some("run/store-contract"))
            .expect("completed run recorded");
        let loaded = reconcile_status_in_store(
            &lifecycle_store,
            "run/store-contract",
            AgentTaskStatusOptions::default(),
            false,
        )
        .expect("status loaded by unsanitized id")
        .record;
        let log = logs_in_store(&lifecycle_store, "run/store-contract")
            .expect("logs loaded by unsanitized id");
        let artifact_report = artifacts_in_store(&lifecycle_store, "run/store-contract")
            .expect("artifacts loaded by unsanitized id");
        let records = list_records_in_store(&lifecycle_store).expect("records listed");

        assert_eq!(record.run_id, "run_store-contract");
        assert!(
            run_record_exists_in_store(&lifecycle_store, "run/store-contract")
                .expect("record exists")
        );
        assert_eq!(loaded.state(), RunExecutionState::Succeeded);
        assert_eq!(loaded.lifecycle.schema, RUN_LIFECYCLE_RECORD_SCHEMA);
        assert_eq!(
            loaded.lifecycle.execution.state,
            RunExecutionState::Succeeded
        );
        assert_eq!(loaded.lifecycle.cleanup.state, CleanupState::Preserved);
        assert_eq!(
            loaded.lifecycle.artifact_retention.status,
            ArtifactRetentionStatus::Retained
        );
        assert_eq!(
            log.schema,
            homeboy_control_plane_contract::CONTROL_PLANE_EVENT_PAGE_SCHEMA
        );
        assert!(
            log.events
                .iter()
                .any(|event| event.data["state"] == "succeeded"),
            "canonical logs retain the terminal aggregate state"
        );
        assert_eq!(artifact_report.schema, schemas::RUN_ARTIFACTS);
        assert_eq!(artifact_report.artifacts[0].id, "patch");
        assert_eq!(artifact_report.evidence_refs[0].kind, "transcript");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].run_id, "run_store-contract");
    });
}

#[test]
fn retry_submits_new_run_from_existing_plan() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "run-original", |_| Ok(json!({})))
        .expect("submitted");
    let mut source = lifecycle_store.read_record("run-original").expect("source");
    source.metadata_for_test()["notification_route"] = json!({
        "transport": "extension",
        "route": "opaque-origin"
    });
    lifecycle_store
        .write_record(&source)
        .expect("route persisted");

    let record = retry_with_runtime_admission_in_store(
        &lifecycle_store,
        "run-original",
        Some("run-retry"),
        false,
        false,
        |_| Ok(json!({})),
    )
    .expect("retry submitted");
    let loaded_plan = load_plan_in_store(&lifecycle_store, "run-retry").expect("retry plan loaded");

    assert_eq!(record.run_id, "run-retry");
    assert_eq!(record.state(), RunExecutionState::Queued);
    assert_eq!(record.retry_of(), Some("run-original"));
    assert_eq!(
        record.metadata()["notification_route"]["route"],
        "opaque-origin"
    );
    assert_eq!(loaded_plan.plan_id, "plan-a");
}

#[test]
fn mark_running_reclaims_stale_running_record() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    lifecycle_store
        .submit_plan_with_runtime_admission(&plan, "run-stale-dead-owner", |_| Ok(json!({})))
        .expect("submitted");
    let mut record = lifecycle_store
        .read_record("run-stale-dead-owner")
        .expect("record");
    record.set_state_for_test(RunExecutionState::Running);
    *record.metadata_for_test() = json!({});
    record.set_runner_pid_for_test(u32::MAX);
    lifecycle_store
        .write_record(&record)
        .expect("stored stale record");

    let running =
        mark_running_in_store(&lifecycle_store, "run-stale-dead-owner").expect("reclaimed");

    assert_eq!(running.state(), RunExecutionState::Running);
    assert!(running.runner_phase().reclaimed_stale_running);
    assert_eq!(
        running
            .run_owner(crate::agent_task_lifecycle::RunOwnerRole::Runner)
            .and_then(|owner| owner.pid()),
        Some(std::process::id())
    );
}

#[cfg(unix)]
#[test]
fn cancel_run_signals_live_running_record() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let plan = test_plan();
    submit_plan_in_store(&lifecycle_store, &plan, Some("run-cancel-live")).expect("submitted");
    mark_running_in_store(&lifecycle_store, "run-cancel-live").expect("marked running");

    // The test binary cannot be a cancellation target: process cleanup
    // correctly excludes the current PID. Use a separate owner with a
    // descendant that ignores SIGTERM, proving the SIGKILL path reaps both.
    let mut child = std::process::Command::new("sh")
        .args([
            "-c",
            "trap '' TERM; (trap '' TERM; exec sleep 30) & echo $!; wait",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn live owned process tree");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout);
    let mut descendant_pid = String::new();
    stdout
        .read_line(&mut descendant_pid)
        .expect("read descendant pid");
    let descendant_pid: u32 = descendant_pid.trim().parse().expect("descendant pid");
    let owner_pid = child.id();
    let owner_identity = homeboy_core::process::process_start_identity(owner_pid)
        .expect("probe owner process identity")
        .expect("live owner exposes a process identity");
    let mut running = lifecycle_store
        .read_record("run-cancel-live")
        .expect("running record");
    running.set_run_owner_for_test(crate::agent_task_lifecycle::StoredRunOwner::for_test(
        crate::agent_task_lifecycle::RunOwnerRole::Runner,
        owner_pid,
        Some(owner_identity),
    ));
    lifecycle_store
        .write_record(&running)
        .expect("persist owned process identity");

    let cancelled =
        cancel_run_in_store(&lifecycle_store, "run-cancel-live", None).expect("live run cancelled");

    assert_eq!(cancelled.state(), RunExecutionState::Cancelled);
    assert_eq!(cancelled.tasks[0].state(), ControlPlaneState::Cancelled);
    assert_eq!(
        cancelled.cancellation().unwrap().live.as_ref().unwrap()["owner_pid"],
        json!(owner_pid)
    );
    assert_eq!(
        cancelled.cancellation().unwrap().live.as_ref().unwrap()["signal"],
        json!("SIGKILL")
    );
    assert!(
        cancelled.cancellation().unwrap().live.as_ref().unwrap()["killed_pids"]
            .as_array()
            .expect("SIGKILL targets")
            .iter()
            .any(|pid| pid == &json!(descendant_pid))
    );
    assert!(!homeboy_engine_primitives::command::process_is_running(
        owner_pid
    ));
    assert!(!homeboy_engine_primitives::command::process_is_running(
        descendant_pid
    ));
}

#[cfg(unix)]
#[test]
fn cancel_run_settles_provider_result_landed_after_signal() {
    use crate::agent_task::AgentTaskOutcomeStatus;

    for (verified_owner, during_grace, owner_exits_before_signal, status, expected) in [
        (
            true,
            false,
            false,
            AgentTaskOutcomeStatus::Failed,
            RunExecutionState::Cancelled,
        ),
        (
            true,
            false,
            false,
            AgentTaskOutcomeStatus::Succeeded,
            RunExecutionState::Succeeded,
        ),
        (
            false,
            false,
            false,
            AgentTaskOutcomeStatus::Failed,
            RunExecutionState::Failed,
        ),
        (
            true,
            false,
            true,
            AgentTaskOutcomeStatus::Failed,
            RunExecutionState::Failed,
        ),
        (
            true,
            true,
            false,
            AgentTaskOutcomeStatus::Failed,
            RunExecutionState::Cancelled,
        ),
    ] {
        let context = homeboy_core::test_support::HermeticTestContext::new();
        let store = AgentTaskLifecycleStore::new(context.path_roots());
        let run_id = "run-cancel-provider-result";
        let plan = test_plan();
        submit_plan_in_store(&store, &plan, Some(run_id)).unwrap();
        mark_running_in_store(&store, run_id).unwrap();
        let mut child = if during_grace {
            std::process::Command::new("sh")
                .args([
                    "-c",
                    "trap 'echo term; read -r release; echo released; exit 0' TERM; echo ready; read -r idle",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
        } else {
            std::process::Command::new("sleep").arg("30").spawn()
        }
        .unwrap();
        let owner_pid = child.id();
        let identity = homeboy_core::process::process_start_identity(owner_pid)
            .unwrap()
            .unwrap();
        store
            .rewrite_record_for_test(run_id, |record| {
                record.set_run_owner_for_test(StoredRunOwner::for_test(
                    RunOwnerRole::Runner,
                    child.id(),
                    verified_owner.then_some(identity),
                ));
            })
            .unwrap();
        let diagnostic = "provider diagnostic retained verbatim";
        let aggregate = AgentTaskAggregate {
            schema: AGENT_TASK_AGGREGATE_SCHEMA.to_string(),
            plan_id: plan.plan_id.clone(),
            outcomes: vec![AgentTaskOutcome {
                task_id: plan.tasks[0].task_id.clone(),
                status,
                summary: Some(diagnostic.into()),
                ..Default::default()
            }],
            totals: AgentTaskAggregateTotals::default(),
            events: Vec::new(),
            artifact_lineage: Vec::new(),
            child_runs: Vec::new(),
            artifact_bindings: Vec::new(),
            queue: AgentTaskQueueStatus::default(),
        };
        let result_store = AgentTaskLifecycleStore::new(context.path_roots());
        if during_grace {
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let stdin = child.stdin.take().unwrap();
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ready");
            // The existing cancellation hooks run before signalling or after
            // teardown. Pause here instead, after real TERM delivery but
            // before the grace timer can expire.
            homeboy_core::process::install_after_process_tree_sigterm_for_test(move || {
                line.clear();
                stdout.read_line(&mut line).unwrap();
                assert_eq!(line.trim(), "term");
                // Probe the OS lock: a same-thread store write by itself could
                // silently reuse a lock still held by cancellation.
                assert!(
                    result_store.store_lock_holder().is_none(),
                    "cancellation held the store lock during TERM grace"
                );
                record_run_aggregate_in_store(&result_store, run_id, &plan, &aggregate).unwrap();
                // The trap cannot exit until we close stdin, so an earlier
                // exit means cancellation killed the owner too early.
                drop(stdin);
                line.clear();
                stdout.read_line(&mut line).unwrap();
                assert_eq!(line.trim(), "released");
            });
        } else {
            let mut child = Some(child);
            if owner_exits_before_signal {
                let mut child = child.take().unwrap();
                super::super::cancellation::install_before_local_signal_for_test(move || {
                    child.kill().unwrap();
                    child.wait().unwrap();
                });
            }
            super::super::cancellation::install_after_live_cancellation_for_test(move || {
                assert_eq!(
                    homeboy_engine_primitives::command::process_is_running(owner_pid),
                    !verified_owner,
                );
                if let Some(mut child) = child {
                    if !verified_owner {
                        child.kill().unwrap();
                    }
                    let _ = child.wait();
                }
                record_run_aggregate_in_store(&result_store, run_id, &plan, &aggregate).unwrap();
            });
        }

        let record = cancel_run_in_store(&store, run_id, Some("operator requested stop")).unwrap();
        assert_eq!(record.state(), expected);
        assert_eq!(store.read_record(run_id).unwrap().state(), expected);
        assert_eq!(
            store.read_aggregate(run_id).unwrap().outcomes[0]
                .summary
                .as_deref(),
            Some(diagnostic),
        );
    }
}

/// A run that finished with a recoverable candidate is terminal, so
/// `set_run_state` stamps `finished_at` exactly as for the other terminal
/// states; a non-terminal state does not. Guards the drift where the setter's
/// hand-listed terminal subset omitted `CandidateRecoverable`.
#[test]
fn set_run_state_stamps_finished_at_only_for_terminal_states() {
    let context = homeboy_core::test_support::HermeticTestContext::new();
    let lifecycle_store =
        crate::agent_task_lifecycle::AgentTaskLifecycleStore::new(context.path_roots());
    let record = lifecycle_store
        .submit_plan_with_runtime_admission(
            &test_plan(),
            "candidate-recoverable-finished-at",
            |_| Ok(json!({})),
        )
        .expect("submit");
    for (state, stamped) in [
        (RunExecutionState::CandidateRecoverable, true),
        (RunExecutionState::Running, false),
    ] {
        let mut record = record.clone();
        record.lifecycle.execution.finished_at = None;
        set_run_state(&mut record, state);
        assert_eq!(record.state(), state);
        assert_eq!(
            record.lifecycle.execution.finished_at.is_some(),
            stamped,
            "{state:?}"
        );
    }
}

/// A runner-continuation provider that counts every runner interaction so a
/// test can assert that a read performed *none* (#10418).
struct CountingRunnerProvider {
    interactions: Arc<std::sync::atomic::AtomicUsize>,
}

impl CountingRunnerProvider {
    fn record(&self) {
        self.interactions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl RunnerContinuationProvider for CountingRunnerProvider {
    fn runner_job_log_snapshot(
        &self,
        _runner_id: &str,
        _job_id: &str,
    ) -> Result<homeboy_core::api_jobs::RunnerJobLogSnapshot> {
        self.record();
        Err(Error::internal_unexpected("counted runner snapshot"))
    }

    fn is_runner_connected(&self, _runner_id: &str) -> bool {
        self.record();
        true
    }

    fn runner_authority(&self, _runner_id: &str) -> RunnerAuthority {
        self.record();
        RunnerAuthority::Configured
    }

    fn run_continuation_exec(
        &self,
        _runner_id: &str,
        _cwd: &str,
        _command: &[String],
        _run_id: &str,
    ) -> Result<i32> {
        self.record();
        Err(Error::internal_unexpected("counted runner exec"))
    }
}

#[test]
fn controller_local_status_answers_without_any_runner_interaction() {
    super::ensure_runner_continuation_provider_reset_hook();
    with_isolated_home(|_| {
        let interactions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _provider = RunnerContinuationTestGuard::install(Box::new(CountingRunnerProvider {
            interactions: interactions.clone(),
        }));

        let record = submit_plan(&test_plan(), Some("controller-local-status")).expect("submit");
        mark_running(&record.run_id).expect("mark running");

        let outcome = reconcile_status_in_store(
            &test_lifecycle_store(),
            &record.run_id,
            AgentTaskStatusOptions::default(),
            false,
        )
        .expect("controller-local status resolves");

        // The whole point of #10418: a known controller-local run must be
        // answerable while the Lab is wedged, so the read must not reach the
        // runner subsystem at all.
        assert_eq!(
            interactions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a controller-local status must not interact with any runner"
        );
        assert_eq!(outcome.record.state(), RunExecutionState::Running);
        assert!(outcome.runner_probe.controller_local);
        assert!(!outcome.runner_probe.performed);
        assert_eq!(
            outcome.runner_probe.skipped_reason,
            Some(RUNNER_PROBE_SKIPPED_CONTROLLER_LOCAL)
        );
    });
}

#[test]
fn runner_backed_status_probes_unless_the_caller_opts_out() {
    super::ensure_runner_continuation_provider_reset_hook();
    with_isolated_home(|_| {
        let interactions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _provider = RunnerContinuationTestGuard::install(Box::new(CountingRunnerProvider {
            interactions: interactions.clone(),
        }));
        for (suffix, options, expected_skip) in [
            ("auto", AgentTaskStatusOptions::default(), None),
            (
                "local",
                AgentTaskStatusOptions {
                    runner_probe: AgentTaskRunnerProbe::Never,
                },
                Some(RUNNER_PROBE_SKIPPED_CALLER_OPTED_OUT),
            ),
        ] {
            let run_id = format!("runner-backed-status-{suffix}");
            let command = vec!["homeboy".to_string(), "agent-task".to_string()];
            record_detached_lab_run(DetachedLabRunRecord {
                run_id: &run_id,
                runner_id: "homeboy-lab",
                runner_job_id: &format!("job-{suffix}"),
                remote_workspace: "/runner/workspace/repo",
                remote_command: &command,
            })
            .expect("detached handoff recorded");
            interactions.store(0, std::sync::atomic::Ordering::SeqCst);
            let outcome =
                reconcile_status_in_store(&test_lifecycle_store(), &run_id, options, false)
                    .expect("status resolves");
            let probed = expected_skip.is_none();
            assert_eq!(
                interactions.load(std::sync::atomic::Ordering::SeqCst) > 0,
                probed,
                "{suffix}"
            );
            assert!(!outcome.runner_probe.controller_local);
            assert_eq!(outcome.runner_probe.performed, probed);
            assert_eq!(outcome.runner_probe.skipped_reason, expected_skip);
        }
    });
}

#[test]
fn durable_reads_return_partial_local_evidence_without_a_runner_probe() {
    super::ensure_runner_continuation_provider_reset_hook();
    with_isolated_home(|_| {
        let interactions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _provider = RunnerContinuationTestGuard::install(Box::new(CountingRunnerProvider {
            interactions: interactions.clone(),
        }));

        let command = vec!["homeboy".to_string(), "agent-task".to_string()];
        record_detached_lab_run(DetachedLabRunRecord {
            run_id: "runner-backed-durable-read",
            runner_id: "homeboy-lab",
            runner_job_id: "job-11166",
            remote_workspace: "/runner/workspace/repo",
            remote_command: &command,
        })
        .expect("detached handoff recorded");

        let snapshot =
            durable_local_read("runner-backed-durable-read").expect("durable local read resolves");
        let artifacts =
            artifacts("runner-backed-durable-read").expect("durable local artifacts resolve");
        let log = logs("runner-backed-durable-read").expect("durable logs resolve");

        assert_eq!(snapshot.record.run_id, "runner-backed-durable-read");
        assert!(snapshot.aggregate.is_none());
        assert_eq!(snapshot.unavailable_sources.len(), 1);
        assert_eq!(snapshot.unavailable_sources[0].source, "aggregate");
        assert_eq!(
            snapshot.unavailable_sources[0].reason_code,
            "durable_read.authoritative_aggregate_absent"
        );
        assert_eq!(artifacts.run_id, "runner-backed-durable-read");
        assert_eq!(log.run.as_str(), "runner-backed-durable-read");
        assert_eq!(
            interactions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "durable reads, artifacts and logs must answer locally without probing an unavailable runner"
        );
    });
}

#[test]
fn durable_aggregate_read_returns_within_the_readonly_sqlite_contention_budget() {
    with_isolated_home(|_| {
        let record = submit_plan(&test_plan(), Some("contended-durable-read")).expect("record");
        let path = homeboy_core::observation::store::database_path().expect("database path");
        let lock = rusqlite::Connection::open(path).expect("lock connection");
        lock.execute_batch(
            "PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; UPDATE runs SET status = status;",
        )
        .expect("exclusive lock");

        let error = durable_local_read(&record.run_id).expect_err("contended read fails bounded");

        // The contract is "one read-only busy budget, then a classified busy
        // refusal", not a wall-clock number: SQLite's busy timeout sums its
        // requested sleeps, which overshoot by a host-dependent amount
        // (macOS timer coalescing), so an absolute bound measured the host. Each
        // contended read-only step waits exactly one budget and then fails,
        // so the bound holds iff the first contended step — the read-only
        // open's schema version check, in front of the Cook-alias lookup and
        // the record — reports busy and the read stops there instead of
        // spending a second budget on the record (#14832).
        assert_eq!(error.code, ErrorCode::ObservationStoreBusy, "{error:?}");
        assert_eq!(
            error.details["operation"], "read observation store schema version",
            "the read must stop at the first contended step: {error:?}"
        );
        assert_eq!(error.details["timeout_ms"], 750);
    });
}

#[test]
fn live_verification_pending_promotion_heartbeat_is_visible_to_logs_and_status() {
    with_isolated_home(|_| {
        let lifecycle_store = test_lifecycle_store();
        let run_id = "live-verification-pending-heartbeat";
        let plan = test_plan();
        submit_plan(&plan, Some(run_id)).expect("submit run");
        {
            let _config = homeboy_core::test_support::EnvVarGuard::set(
                homeboy_core::paths::HOMEBOY_CONFIG_ROOT_ENV,
                lifecycle_store.roots().config(),
            );
            let _data = homeboy_core::test_support::EnvVarGuard::set(
                homeboy_core::paths::HOMEBOY_DATA_DIR_ENV,
                lifecycle_store.roots().data(),
            );
            rewrite_record_for_test(run_id, |record| {
                set_run_state(record, RunExecutionState::Running);
                crate::agent_task_service::set_cook_delivery_artifact_for_test(
                    record.cook_delivery_for_test(),
                    "/promotion",
                    json!({
                        "status": "verification_pending"
                    }),
                );
                record.set_provider_execution_for_test(ProviderExecutionState::Succeeded);
                record.set_runner_pid_for_test(std::process::id());
            })
        }
        .expect("prepare verification pending record");

        record_promotion_progress_in_store(
            &lifecycle_store,
            run_id,
            "gate",
            Some("cargo test"),
            Some("gate process started"),
            None,
        )
        .expect("record live gate start");
        record_promotion_progress_in_store(
            &lifecycle_store,
            run_id,
            "gate",
            Some("cargo test"),
            Some("gate elapsed=5000ms last-progress=100ms"),
            Some("compiling\nwaiting for admitted runner gate on homeboy-lab (job job-7)\n"),
        )
        .expect("record live gate heartbeat");

        let log = logs(run_id).expect("logs");
        assert!(log.events.iter().any(|event| event.kind == "gate.started"));
        assert!(log.events.iter().any(|event| event.kind == "gate.heartbeat"
            && event.data["output_tail"]
                .as_str()
                .is_some_and(|tail| tail.contains("waiting for admitted runner gate"))));
        let status = crate::orchestration::project_record(
            &lifecycle_store.read_record(run_id).expect("record"),
            None,
            None,
        )
        .expect("status");
        assert_eq!(
            status.state,
            homeboy_control_plane_contract::ControlPlaneState::Running
        );
        assert_eq!(status.phase.as_deref(), Some("gate"));
        assert_eq!(status.gates[0].id.as_deref(), Some("cargo test"));
        assert!(status.heartbeat_at.is_some());
        // A quiet gate wait names what it is waiting on and for how long.
        let progress = status.progress.expect("live progress line");
        assert!(
            progress.starts_with(
                "cargo test: waiting for admitted runner gate on homeboy-lab (job job-7) ("
            ),
            "{progress}"
        );
        assert!(progress.ends_with("s)"), "{progress}");
    });
}
