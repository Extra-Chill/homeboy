//! Tests for the agent-task notification emitters.
//!
//! Mounted with `#[path]` from `agent_task_notify.rs` rather than living inside
//! it, following `cook.rs` -> `cook_tests.rs`. Keeping them inline pushed the
//! module past the audit's 1500-line `god_file` threshold, which would have been
//! a brand-new finding with no baseline entry.

use super::*;
use crate::agent_task_service::{AgentTaskCookFailureContext, AgentTaskCookRecoveryAction};

fn cook_terminal(report: &AgentTaskCookReport, component: Option<&str>, exit_code: i32) {
    cook_terminal_in_store(&test_lifecycle_store(), report, component, exit_code);
}

fn cook_terminal_with(
    report: &AgentTaskCookReport,
    component: Option<&str>,
    exit_code: i32,
    resolved_tracker: impl FnOnce(&str) -> Option<tracker::TrackerResolution>,
) {
    let store = crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
    cook_terminal_in_store_with(&store, report, component, exit_code, resolved_tracker);
}

/// The tests below drive the store-rooted entry points. Resolving the store
/// once here keeps the ambient lookup in one place and lets the ambient
/// wrappers be deleted (#7505).
fn test_lifecycle_store() -> crate::agent_task_lifecycle::AgentTaskLifecycleStore {
    crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment()
        .expect("lifecycle store")
}

fn report(status: &str, finalization: Option<serde_json::Value>) -> AgentTaskCookReport {
    AgentTaskCookReport {
        schema: "homeboy/agent-task-cook/v1",
        cook_id: "cook-abc".to_string(),
        latest_run_id: Some("run-1".to_string()),
        history_run_ids: Vec::new(),
        invocation_run_ids: Vec::new(),
        status: homeboy_core::cook_status::CookStatus::from_status(status).unwrap(),
        // These tests all build terminal payloads; the notification only
        // fires for a terminal disposition in the first place.
        disposition: homeboy_core::cook_status::CookDisposition::Terminal,
        attempts: Vec::new(),
        finalization,
        intentional_no_change: None,
        selected_candidate: None,
        stop_reason: None,
        terminal_phase: None,
        terminal_failure_classification: None,
        primary_failure: None,
        provider_route_notes: Vec::new(),
        failure_context: None,
        report_stores: None,
    }
}

fn failure_context() -> AgentTaskCookFailureContext {
    AgentTaskCookFailureContext {
        recovery_step: None,
        cook_id: "cook-abc".to_string(),
        latest_run_id: "run-1".to_string(),
        selected_run_id: None,
        selected_task_id: None,
        selected_candidate_sha: None,
        promotion_provenance: None,
        durable_recipe_ref: "recipe".to_string(),
        lifecycle_state: "failed".to_string(),
        phase: "controller".to_string(),
        reason_code: "validation_invalid_argument".to_string(),
        diagnostic: None,
        continuation_admission: None,
        blocking_claim: None,
        provider_budget_consumed: true,
        provider_executions_consumed: 1,
        recovery_legal: true,
        recovery_reason: "the durable recipe is intact".to_string(),
        legal_actions: vec![AgentTaskCookRecoveryAction {
            action: "continue".to_string(),
            command: "homeboy agent-task recover cook-abc".to_string(),
        }],
        next_actions: vec![AgentTaskCookRecoveryAction {
            action: "diagnose".to_string(),
            command: "homeboy agent-task diagnose cook-abc".to_string(),
        }],
    }
}

#[test]
fn inherited_red_is_visible_in_completion_and_report_summary() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let report = report(
            "review_ready",
            Some(json!({
                "status": "review_ready",
                "pr_url": "https://github.com/Extra-Chill/homeboy/pull/42",
                "gate_results": [{"name": "verify", "status": "accepted_inherited_failure"}]
            })),
        );
        assert_eq!(report.inherited_failure_count(), 1);
        assert_eq!(
            serde_json::to_value(&report).unwrap()["inherited_failures"],
            1
        );
        let payload = terminal_payload(&report, Some("homeboy"), 0);
        assert_eq!(payload.kind, NotifyEventKind::Completed);
        assert!(payload
            .facts
            .iter()
            .any(|fact| fact.label == "Inherited failures" && fact.value.contains("1 red gate")));
    });
}

#[test]
fn task_resolved_outside_homeboy_completes_without_an_alert() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let mut report = report("superseded", None);
        report.stop_reason = Some(
            "task resolved outside Homeboy: https://github.com/o/r/issues/1 is closed as completed, merged, or closed without merging"
                .to_string(),
        );
        let payload = terminal_payload(&report, Some("homeboy"), 0);
        assert_eq!(payload.kind, NotifyEventKind::Completed);
        assert!(payload.title.as_deref().unwrap().contains("superseded"));
        assert!(payload
            .facts
            .iter()
            .any(|fact| fact.label == "Resolved externally"
                && fact.value.contains("issues/1 is closed")));
    });
}

#[test]
fn terminal_outcomes_lead_with_work_and_offer_only_useful_actions() {
    homeboy_core::test_support::with_isolated_home(|_| {
        for (status, code, title, facts, actions) in [
            (
                "review_ready",
                0,
                "Fix notifications",
                vec!["Model", "Gates"],
                vec![],
            ),
            (
                "gate_failed",
                1,
                "homeboy: Cook task — needs attention",
                vec!["Stop reason", "Gates"],
                vec!["diagnose"],
            ),
            (
                "cancelled",
                1,
                "homeboy: Cook task — cancelled",
                vec!["Stop reason"],
                vec![],
            ),
        ] {
            let success = status == "review_ready";
            let mut report = report(status, success.then(|| json!({
            "status": "review_ready", "title": "Fix notifications",
            "pr_url": "https://github.com/Extra-Chill/homeboy/pull/42",
            "pr_action": "created pull request", "ai_model": "gpt-6.1-sol",
            "gate_results": [{"name": "lint", "status": "passed"}],
            "review_dossier": {"source_relationships": [{"kind": "closes", "reference": "#41"}]}
        })));
            if !success {
                report.stop_reason = Some("lint failed".to_string());
                report.terminal_failure_classification = Some("gate_failure".to_string());
                report.failure_context = Some(failure_context());
            }
            if status == "gate_failed" {
                report.finalization =
                    Some(json!({"gate_results": [{"name": "lint", "status": "failed"}]}));
            }
            if status == "cancelled" {
                // A stale failure context must not offer recovery before materialization.
                report.latest_run_id = None;
                report.status = homeboy_core::cook_status::CookStatus::DurableFailure;
                seed_run_with_route("cook-abc", "cancel-thread");
                crate::agent_task_lifecycle::cancel_run("cook-abc", Some("operator cancellation"))
                    .expect("cancel before materialization");
                assert!(report.attempts.is_empty());
            }
            let payload = terminal_payload(&report, Some("homeboy"), code);
            assert_eq!(payload.title.as_deref(), Some(title));
            let expected_kind = match status {
                "review_ready" => NotifyEventKind::Completed,
                "cancelled" => NotifyEventKind::Cancelled,
                _ => NotifyEventKind::NeedsAttention,
            };
            assert_eq!(payload.kind, expected_kind, "{status}");
            assert_eq!(
                payload.subject.as_ref().unwrap().component.as_deref(),
                Some("homeboy")
            );
            let labels: Vec<_> = payload
                .facts
                .iter()
                .map(|fact| fact.label.as_str())
                .collect();
            for fact in facts {
                assert!(labels.contains(&fact), "{status}: {labels:?}");
            }
            for absent in ["Status", "Attempts", "Completion", "Pull request"] {
                assert!(!labels.contains(&absent), "{status}: {labels:?}");
            }
            if status == "cancelled" {
                assert_eq!(labels, vec!["Stop reason"]);
            }
            assert_eq!(
                payload
                    .actions
                    .iter()
                    .map(|action| action.label.as_str())
                    .collect::<Vec<_>>(),
                actions
            );
            let body = payload.render_body();
            assert!(body.starts_with(title), "{body}");
            assert!(!body.contains("Batch:"), "{body}");
            assert!(!body.contains("Attempt:"), "{body}");
            // Commands are forwarded verbatim; the cook id appears only inside them.
            for line in body.lines().filter(|line| !line.starts_with("Next — ")) {
                assert!(!line.contains("cook-abc"), "{body}");
            }
            assert!(!body.contains("--watch"), "{body}");
            assert!(!body.contains("run-1"), "{body}");
            if success {
                assert!(body.contains("homeboy#42: https://github.com/Extra-Chill/homeboy/pull/42"));
                assert!(body.contains("1/1 passed"));
                assert!(!labels.contains(&"Failure classification"));
                assert!(!labels.contains(&"Stop reason"));
            }
            if status == "gate_failed" {
                assert!(payload
                    .facts
                    .iter()
                    .any(|fact| fact.label == "Gates" && fact.value.contains("lint failed")));
                assert!(!labels.contains(&"Model"));
                assert!(!labels.contains(&"Closes"));
            }
        }
    });
}

/// #15881: a primary route skipped before dispatch is named in the terminal
/// notification as one bounded line per skipped route.
#[test]
fn terminal_notification_names_skipped_provider_routes() {
    let mut route_note_report = report("no_changes", None);
    route_note_report.provider_route_notes = vec![
        "Ran on openai/gpt-6-luna; anthropic/claude-sonnet-5-5 skipped: credentials_unusable (Refresh the configured provider credentials, then retry.)"
            .to_string(),
        "xai/grok-4.7 skipped: usage_capped (Wait for the provider usage cap to reset.)"
            .to_string(),
    ];
    let payload = terminal_payload(&route_note_report, None, 1);
    let body = payload.render_body();
    assert!(
        body.contains(
            "Ran on openai/gpt-6-luna; anthropic/claude-sonnet-5-5 skipped: credentials_unusable"
        ),
        "{body}"
    );
    assert!(
        body.contains("xai/grok-4.7 skipped: usage_capped"),
        "{body}"
    );

    // Without skips the notification gains no extra fact.
    let plain = terminal_payload(&report("review_ready", None), None, 0);
    assert!(!plain.render_body().contains("Skipped route:"),);
}

#[test]
fn disconnected_lab_notification_names_connect_then_regate() {
    let promotion = serde_json::from_value(json!({
        "status": "gate_environment_unavailable",
        "source": {"kind": "aggregate", "task_id": "task", "run_id": "run-1"},
        "to_worktree": "fixture", "target": {"worktree": "fixture", "path": "/fixture"},
        "candidate": null,
        "deterministic_gates": [{"id": "gate-1", "status": "unavailable",
            "command": ["true"], "exit_code": 0,
            "lab_receipt": {"diagnostic": {"code": "runner.lab_transport_failure",
                "message": "not_connected", "details": {"next_action": "homeboy runner connect homeboy-lab"}}}}],
        "operator_notification": {"status": "completed", "message": "blocked"}
    })).unwrap();
    let mut failed = report("gate_environment_unavailable", None);
    failed
        .attempts
        .push(crate::agent_task_service::AgentTaskCookAttemptReport {
            attempt: 1,
            run_id: "run-1".into(),
            run_state: "candidate_recoverable".into(),
            promotion: Some(promotion),
            feedback: None,
        });
    let body = terminal_payload(&failed, None, 1).render_body();
    assert!(body.contains("not_connected"));
    assert!(body.contains("homeboy runner connect homeboy-lab"));
    assert!(body.contains("homeboy agent-task recover cook-abc --regate"));
}

#[test]
fn rotation_exhaustion_notification_preserves_the_terminal_cause() {
    let mut report = report("provider_failure", None);
    report.terminal_phase = Some("provider".to_string());
    report.terminal_failure_classification = Some("provider_rotation_exhausted".to_string());
    report.stop_reason = Some(
        "provider rotation exhausted without a candidate: xai/grok-4.6: provider_account_blocked; zai-coding-plan/glm-5.3: rate_limited; pi-go/kimi-k3: stalled".to_string(),
    );

    let payload = terminal_payload(&report, None, 1);
    let body = payload.render_body();

    assert!(body.contains("xai/grok-4.6: provider_account_blocked"));
    assert!(body.contains("zai-coding-plan/glm-5.3: rate_limited"));
}

#[test]
fn reserve_pressure_notification_names_the_filesystem_and_scoped_inventory() {
    let mut failed = report("pre_execution_failure", None);
    failed.terminal_failure_classification = Some("capacity".to_string());
    failed.stop_reason = Some(
        "Filesystem reserve shortfall at /worktrees/new-task: 90 bytes available, 100 bytes reserved, 10 bytes short".to_string(),
    );
    let mut context = failure_context();
    context.phase = "worktree_capacity_admission".to_string();
    context.reason_code = "resource.capacity_reserve".to_string();
    context.legal_actions = vec![AgentTaskCookRecoveryAction {
        action: "inspect reclaimable artifacts across repository worktrees".to_string(),
        command:
            "homeboy cleanup artifacts --path /worktrees/repository --all-worktrees --merged-only"
                .to_string(),
    }];
    context.next_actions = context.legal_actions.clone();
    failed.failure_context = Some(context);

    let payload = terminal_payload(&failed, None, 1);
    let body = payload.render_body();

    assert!(body.contains("Filesystem reserve shortfall at /worktrees/new-task"));

    assert!(payload.actions.iter().any(|action| {
        action.command
            == "homeboy cleanup artifacts --path /worktrees/repository --all-worktrees --merged-only"
    }));
}

#[test]
fn failure_recommends_only_the_first_legal_next_action() {
    for (next, legal, recovery_legal, expected) in [
        (
            vec!["diagnose", "recover"],
            vec!["recover"],
            true,
            "diagnose",
        ),
        (vec![], vec!["recover", "diagnose"], true, "recover"),
        (
            vec!["recover", "diagnose"],
            vec!["recover"],
            false,
            "diagnose",
        ),
        (vec!["watch"], vec![], true, "diagnose"),
    ] {
        let actions = |names: Vec<&str>| {
            names
                .into_iter()
                .map(|name| AgentTaskCookRecoveryAction {
                    action: name.to_string(),
                    command: format!("homeboy agent-task {name} cook-abc"),
                })
                .collect()
        };
        let mut context = failure_context();
        context.next_actions = actions(next);
        context.legal_actions = actions(legal);
        context.recovery_legal = recovery_legal;
        let mut failed = report("durable_failure", None);
        failed.failure_context = Some(context);
        let payload = terminal_payload(&failed, None, 1);
        assert_eq!(payload.actions.len(), 1);
        assert_eq!(payload.actions[0].label, expected);
        for label in ["Phase", "Reason code", "Recovery"] {
            assert!(!payload.facts.iter().any(|fact| fact.label == label));
        }
    }
}

/// The terminal kind follows the Cook status and its publication evidence,
/// never the exit code alone: a provider cannot advertise publication without
/// a PR receipt, and a green Cook without a PR links nothing.
#[test]
fn terminal_kind_follows_status_and_publication_evidence() {
    use NotifyEventKind::{Completed, NeedsAttention};
    let published = json!({"status": "review_ready", "pr_url": "https://example.test/pull/43"});
    for (status, finalization, exit_code, kind, outcome, linked) in [
        ("failed", None, 1, NeedsAttention, "needs attention", false),
        ("failed", None, 0, NeedsAttention, "needs attention", false),
        (
            "no_candidate",
            None,
            1,
            NeedsAttention,
            "needs attention",
            false,
        ),
        (
            "intentional_no_change",
            None,
            0,
            Completed,
            "succeeded",
            false,
        ),
        ("green_no_finalize", None, 0, Completed, "succeeded", false),
        ("review_ready", Some(published), 0, Completed, "", true),
    ] {
        let payload = terminal_payload(&report(status, finalization), None, exit_code);
        assert_eq!(payload.kind, kind, "{status}/{exit_code}");
        assert!(payload.render_body().contains(outcome), "{status}");
        assert_eq!(!payload.links.is_empty(), linked, "{status}");
    }
}

#[test]
fn started_payload_answers_what_did_i_just_start() {
    let payload = started_payload(
        "cook-abc",
        "run-1",
        "fix the notifier",
        Some("homeboy"),
        "main",
        3,
        "claude",
    );
    assert_eq!(payload.kind, NotifyEventKind::Started);
    let subject = payload.subject.clone().expect("subject");
    assert_eq!(subject.id, "cook-abc");
    assert_eq!(subject.parent_id.as_deref(), Some("run-1"));
    assert_eq!(subject.phase.as_deref(), Some("durable_identity"));
    let body = payload.render_body();
    assert!(
        body.contains("homeboy: fix the notifier — started"),
        "{body}"
    );
    assert!(body.contains("3"), "{body}");
    assert!(payload.actions.is_empty());

    let untitled = started_payload("cook-abc", "run-1", "", None, "main", 3, "claude");
    assert_eq!(untitled.title.as_deref(), Some("cook-abc — started"));
}

#[test]
fn retry_payload_names_the_attempt_and_the_budget() {
    let payload = retry_payload("cook-abc", "run-1", None, 2, 3);
    assert_eq!(payload.kind, NotifyEventKind::Progress);
    assert_eq!(payload.subject.clone().unwrap().attempt, None);
    assert!(payload.title.as_deref().unwrap().contains("attempt 2 of 3"));
    assert!(!payload.render_body().contains("Attempt:"));
}

#[test]
fn only_terminal_events_reach_an_ambient_default_transport() {
    // The noise contract. A configured default transport keeps receiving
    // outcomes and must not start receiving per-attempt progress.
    assert!(should_deliver(NotifyEventKind::Completed, false));
    assert!(should_deliver(NotifyEventKind::NeedsAttention, false));
    assert!(!should_deliver(NotifyEventKind::Started, false));
    assert!(!should_deliver(NotifyEventKind::Progress, false));
    // An explicitly routed cook gets the full arc.
    assert!(should_deliver(NotifyEventKind::Started, true));
    assert!(should_deliver(NotifyEventKind::Progress, true));
}

fn route(destination: &str) -> NotificationRoute {
    NotificationRoute::new("extension", destination).expect("route")
}

fn seed_run_with_route(run_id: &str, destination: &str) {
    let plan = crate::agent_task_scheduler::AgentTaskPlan::new("notify-plan", Vec::new());
    crate::agent_task_lifecycle::submit_plan(&plan, Some(run_id)).expect("durable run");
    crate::agent_task_lifecycle::persist_notification_route(run_id, &route(destination))
        .expect("persist route");
}

#[test]
fn gate_admission_failure_reaches_transport_once_with_receipt() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let sender = home.path().join("transport.sh");
        let calls = home.path().join("transport-calls");
        std::fs::write(
            &sender,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" \"$HOMEBOY_NOTIFY_PAYLOAD\" >> '{}'\nprintf '%s\\n' '{{\"status\":\"delivered\",\"receipt\":{{\"exit_code\":0}}}}'\n",
                calls.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sender, std::fs::Permissions::from_mode(0o755)).unwrap();
        install_transport("extension", vec![sender.to_str().unwrap()]);
        use crate::agent_task_lifecycle as lifecycle;
        let store = test_lifecycle_store();
        let plan = crate::agent_task_scheduler::AgentTaskPlan::new("notify-plan", Vec::new());
        notification_route::with_current(Some(route("sample:v1:thread:42")), || {
            lifecycle::record_detached_cook_handoff_parent_in_store(&store, "admission-cook")
                .unwrap();
        });
        lifecycle::submit_plan_in_store(&store, &plan, Some("admission-run")).unwrap();
        lifecycle::record_cook_attempt_in_store(&store, "admission-cook", 1, "admission-run")
            .unwrap();
        for _ in 0..2 {
            lifecycle::record_pre_execution_failure_in_store(
                &store,
                "admission-run",
                &plan,
                "gate_admission",
                &homeboy_core::Error::validation_invalid_argument(
                    "runner",
                    "gate admission rejected: runner unavailable",
                    None,
                    None,
                ),
            )
            .unwrap();
        }
        let observed = std::fs::read_to_string(calls)
            .unwrap_or_else(|error| panic!("{error}: {:?}", latest_delivery("admission-cook")));
        assert_eq!(
            observed.matches("--route\nsample:v1:thread:42\n").count(),
            1
        );
        assert!(observed.contains("gate admission rejected: runner unavailable"));
        // Render the sample transport's next line from the payload it received.
        let payload: NotifyPayload = serde_json::from_str(observed.lines().last().unwrap())
            .expect("structured payload after transport argv");
        let action = payload.actions.first().expect("next action");
        assert_eq!(
            format!("next: `{}`", action.command),
            "next: `homeboy agent-task diagnose admission-cook`"
        );
        assert!(
            observed.contains("needs attention"),
            "terminal failure status: {observed}"
        );
        let delivery = latest_delivery("admission-cook");
        assert_eq!(delivery["status"], "delivered");
        assert_eq!(delivery["transport_result"]["receipt"]["exit_code"], 0);
    });
}

#[test]
fn started_announcement_is_durable_once_per_cook_across_recipe_reentry() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport("extension", vec!["false"]);
        seed_run_with_route("cook-once-attempt-1-aaaa", "original-thread");
        seed_run_with_route("cook-once-attempt-2-bbbb", "later-thread");
        assert!(notification_route::current().is_none());

        let start = |run_id| {
            cook_started(
                &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
                "cook-once",
                run_id,
                "task",
                None,
                "main",
                3,
                "claude",
            );
        };
        start("cook-once-attempt-1-aaaa");
        let pending = homeboy_core::notify_outbox::pending_entries();
        assert_eq!(pending.len(), 1, "first admission must announce");
        assert_eq!(pending[0].event.kind, NotifyEventKind::Started);
        assert_eq!(pending[0].event.route.as_deref(), Some("original-thread"));
        assert_eq!(pending[0].event.transport.as_deref(), Some("extension"));
        assert_eq!(pending[0].event.run_id, "cook-once");
        assert_eq!(
            pending[0].once_marker.as_ref().unwrap().subject_id,
            "cook-once"
        );

        // Re-entering the existing recipe, even with a different attempt and
        // route, cannot enqueue another start. The original route survives in
        // the pending event for the eventual drain.
        start("cook-once-attempt-1-aaaa");
        start("cook-once-attempt-2-bbbb");
        let pending = homeboy_core::notify_outbox::pending_entries();
        assert_eq!(pending.len(), 1, "a queued start consumes the claim");
        assert_eq!(pending[0].event.route.as_deref(), Some("original-thread"));

        // Started and terminal have independent Cook-scoped eligibility.
        assert!(
            crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &test_lifecycle_store(),
                "cook-once",
                "test"
            )
            .unwrap()
        );
    });
}

#[test]
fn unrouted_admission_does_not_consume_the_started_announcement() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport("extension", vec!["false"]);
        set_default_transport("extension");
        cook_started(
            &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
            "cook-late-route",
            "missing",
            "task",
            None,
            "main",
            3,
            "claude",
        );
        assert!(homeboy_core::notify_outbox::pending_entries().is_empty());

        seed_run_with_route("cook-late-route-attempt-1-aaaa", "thread-42");
        cook_started(
            &crate::agent_task_lifecycle::AgentTaskLifecycleStore::from_environment().unwrap(),
            "cook-late-route",
            "cook-late-route-attempt-1-aaaa",
            "task",
            None,
            "main",
            3,
            "claude",
        );
        assert_eq!(homeboy_core::notify_outbox::pending_entries().len(), 1);
    });
}

/// #19751: a Cook whose explicit route the transport rejects never records a
/// start or an outcome as `delivered`, and `agent-task status` names the
/// transport's rejection while the Cook runs and after it ends.
#[cfg(unix)]
#[test]
fn explicit_route_the_transport_rejects_is_never_recorded_as_delivered() {
    homeboy_core::test_support::with_isolated_home(|home| {
        // Rejects any route but `sample:v1:thread:<id>` before attempting
        // delivery, with the envelope and exit code the Discord transport uses.
        let calls = home.path().join("transport-calls");
        let script = home.path().join("route-checking-transport.sh");
        homeboy_test_support::write_executable(
            &script,
            format!(
                r#"#!/bin/sh
echo "$*" >> '{calls}'
route=""
while [ $# -gt 0 ]; do [ "$1" = --route ] && route="$2"; shift; done
case "$route" in
  sample:v1:thread:*) printf '%s\n' '{{"schema":"homeboy/notification-transport-result/v1","status":"delivered","attempts":1}}' ;;
  *) printf '%s\n' '{{"schema":"homeboy/notification-transport-result/v1","status":"rejected","attempts":0,"terminal_rejection":{{"schema":"homeboy/notification-transport-rejection/v1","reason_code":"invalid_route","validation_field":"route"}},"error":{{"kind":"input_error","message":"route must be sample:v1:thread:<destination-id>"}}}}'; exit 1 ;;
esac
"#,
                calls = calls.display()
            ),
            0o755,
        )
        .unwrap();
        install_transport("extension", vec![script.to_str().unwrap()]);
        let store = test_lifecycle_store();
        let cook_id = "cook-bare-route";
        let run_id = "cook-bare-route-attempt-1-aaaa";
        seed_run_with_route(run_id, "1577038563906818199");
        store
            .mutate_record(run_id, |record| {
                record.metadata["cook_id"] = serde_json::json!(cook_id);
                true
            })
            .unwrap();
        let status = || {
            crate::agent_task_service::cook_summary_in_store(
                &store,
                &store.read_record(run_id).unwrap(),
            )
            .notification
        };
        let marker = |name: &str| store.cook_dir(cook_id).join(format!("{name}.json"));

        // Admission, then a continuation re-entering the same boundary.
        for _ in 0..2 {
            cook_started(&store, cook_id, run_id, "task", None, "main", 3, "claude");
            assert_eq!(
                status().as_deref(),
                Some("rejected: invalid_route (input_error)")
            );
            assert!(!marker("notification-started").exists());
        }

        let mut terminal = report("durable_failure", None);
        terminal.cook_id = cook_id.to_string();
        terminal.latest_run_id = Some(run_id.to_string());
        cook_terminal_in_store(&store, &terminal, None, 1);
        let outcome = latest_delivery(cook_id);
        assert_eq!(outcome["event_id"], "terminal");
        assert_eq!(outcome["route_classification"], "explicit");
        assert_eq!(outcome["status"], "rejected");
        assert_eq!(outcome["transport_result"]["status"], "rejected");
        assert_eq!(
            status().as_deref(),
            Some("rejected: invalid_route (input_error)")
        );
        assert!(!marker("notification").exists());
        assert!(!cook_terminal_announced(cook_id));
        let calls = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(calls.matches("--route 1577038563906818199").count(), 3);
    });
}

#[test]
fn terminal_detached_handoff_failure_announces_without_polling() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "test.handoff",
            homeboy_core::test_support::confirming_transport_command(),
        );
        set_default_transport("test.handoff");
        let store = test_lifecycle_store();
        let cook_id = "failed-starting-daemon-handoff";
        crate::agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook_id)
            .unwrap();
        let failed = crate::agent_task_lifecycle::fail_detached_cook_handoff_parent_in_store(
            &store,
            cook_id,
            "daemon never became reachable",
        )
        .unwrap();
        assert!(failed.state().is_terminal());
        assert!(
            crate::agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)
                .unwrap()
                .is_some()
        );
    });
}

#[test]
fn expired_detached_parent_does_not_announce_a_handoff_failure() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "test.expiry",
            homeboy_core::test_support::confirming_transport_command(),
        );
        set_default_transport("test.expiry");
        let store = test_lifecycle_store();
        let cook_id = "expired-parent-anchor";
        crate::agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook_id)
            .unwrap();
        store
            .mutate_record(cook_id, |record| {
                // The writer is gone; only the lease decides.
                let handoff = record.detached_handoff_for_test();
                handoff.deadline = Some("2020-01-01T00:00:00Z".parse().unwrap());
                handoff.launcher = None;
                true
            })
            .unwrap();
        assert!(
            crate::agent_task_lifecycle::expire_detached_cook_admission_in_store(&store, cook_id)
                .unwrap()
        );
        assert!(store.read_record(cook_id).unwrap().state().is_terminal());
        assert!(
            crate::agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)
                .unwrap()
                .is_none()
        );
        assert!(!store.cook_dir(cook_id).exists());
    });
}

fn install_transport(id: &str, command: Vec<&str>) {
    let mut manifest: homeboy_extension_contract::ExtensionManifest =
        serde_json::from_value(serde_json::json!({
            "name": "Test transport",
            "version": "1.0.0",
            "notification_transports": [{
                "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                "id": id,
                "command": command,
            }]
        }))
        .expect("manifest");
    manifest.id = "cook-notify-test".to_string();
    homeboy_core::config::save(&manifest).expect("install transport");
}

/// Update only the notification transport of the isolated config. Saving a
/// whole `HomeboyConfig::default()` here once replaced an operator's real
/// config when an inherited `HOMEBOY_CONFIG_ROOT` escaped isolation (#16106).
fn set_default_transport(id: &str) {
    let mut config = homeboy_core::defaults::load_config();
    config.notifications.default_transport = Some(id.to_string());
    homeboy_core::defaults::save_config(&config).expect("configure transport");
}

fn latest_delivery(cook_id: &str) -> Value {
    crate::agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)
        .expect("read outcome")
        .expect("outcome")
}

#[test]
fn detached_attempt_terminal_preserves_cook_notification_for_final_report() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "test.cook",
            homeboy_core::test_support::confirming_transport_command(),
        );
        set_default_transport("test.cook");
        let store = test_lifecycle_store();
        let cook_id = "cook-detached-notify";
        crate::agent_task_lifecycle::record_detached_cook_handoff_parent_in_store(&store, cook_id)
            .expect("parent");
        let attempt_id = "cook-detached-notify-attempt-1-abcd1234";
        let plan = crate::agent_task_scheduler::AgentTaskPlan::new("notify-attempt", Vec::new());
        crate::agent_task_lifecycle::submit_plan(&plan, Some(attempt_id)).expect("attempt");
        crate::agent_task_lifecycle::record_cook_attempt_in_store(&store, cook_id, 1, attempt_id)
            .expect("index");
        assert!(
            crate::agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)
                .expect("read outcome")
                .is_none(),
            "indexing an attempt is admission bookkeeping, not a terminal cook"
        );
        store
            .mutate_record(attempt_id, |record| {
                record.set_state_for_test(homeboy_lifecycle_contract::RunExecutionState::Failed);
                true
            })
            .expect("fail attempt");
        assert!(
            crate::agent_task_lifecycle::cook_terminal_notification_outcome(cook_id)
                .expect("read outcome")
                .is_none(),
            "provider outcome must not consume Cook's terminal notification"
        );
        let attempt = store.read_record(attempt_id).expect("raw provider record");
        assert_eq!(
            attempt.state(),
            homeboy_lifecycle_contract::RunExecutionState::Failed
        );
        crate::agent_task_service::finish_cook_terminal(&test_lifecycle_store(), cook_id)
            .expect("detached finalizer");
        let delivery = latest_delivery(cook_id);
        assert_eq!(delivery["status"], "delivered");
        assert_eq!(delivery["transport"], "test.cook");
    });
}

#[test]
fn pending_gate_fix_and_finalization_rejection_do_not_announce_success() {
    let mut pending = report("gate_failed", None);
    pending.stop_reason = Some("gate fix pending".to_string());
    let gate = terminal_payload(&pending, None, 1);
    assert_eq!(gate.kind, NotifyEventKind::NeedsAttention);
    assert!(gate.render_body().contains("Gates: failed"));
    assert!(gate.render_body().contains("gate fix pending"));

    let mut rejected = report(
        "finalization_failed",
        Some(serde_json::json!({
            "status": "publication_rejected", "reason": "component finalization rejected"
        })),
    );
    rejected.stop_reason = Some("component finalization rejected".to_string());
    let finalization = terminal_payload(&rejected, None, 0);
    assert_eq!(finalization.kind, NotifyEventKind::NeedsAttention);
    assert!(finalization
        .render_body()
        .contains("component finalization rejected"));
    assert!(finalization.links.is_empty());
}

#[test]
fn terminal_delivery_records_success_and_confirms_the_once_marker() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "test.cook",
            homeboy_core::test_support::confirming_transport_command(),
        );
        set_default_transport("test.cook");

        cook_terminal(&report("review_ready", None), None, 0);
        let delivery = latest_delivery("cook-abc");
        assert_eq!(delivery["status"], "delivered");
        assert_eq!(delivery["transport"], "test.cook");
        assert_eq!(delivery["route_classification"], "default");
        assert!(
            !crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &test_lifecycle_store(),
                "cook-abc",
                "test"
            )
            .unwrap()
        );
    });
}

#[test]
fn non_delivery_is_recorded_and_leaves_terminal_delivery_eligible() {
    homeboy_core::test_support::with_isolated_home(|_| {
        assert!(!cook_terminal_announced("cook-abc"), "no outcome yet");
        cook_terminal(&report("durable_failure", None), None, 1);
        let delivery = latest_delivery("cook-abc");
        assert_eq!(delivery["status"], "not_configured");
        assert_eq!(delivery["error_class"], "not_configured");
        assert!(
            !cook_terminal_announced("cook-abc"),
            "an undelivered terminal leaves the continuation alert as the only signal"
        );
        assert!(
            crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &test_lifecycle_store(),
                "cook-abc",
                "test"
            )
            .unwrap()
        );
        crate::agent_task_lifecycle::release_cook_terminal_notification_claim_in_store(
            &test_lifecycle_store(),
            "cook-abc",
        )
        .unwrap();
    });
}

#[test]
fn transport_spawn_failure_is_queued_with_typed_diagnostic() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "test.spawn",
            vec!["/definitely/not/a/notification-transport"],
        );
        set_default_transport("test.spawn");
        let mut spawn = report("durable_failure", None);
        spawn.cook_id = "cook-spawn".to_string();
        cook_terminal(&spawn, None, 1);
        let spawned = latest_delivery("cook-spawn");
        assert_eq!(spawned["error_class"], "transport_spawn_failed");
        assert_eq!(spawned["status"], "queued");
    });
}

/// #19751: a transport that exits 0 without a result envelope confirmed
/// nothing, so the outcome is queued as unconfirmed rather than `delivered`.
#[test]
fn silent_exit_zero_transport_is_recorded_as_unconfirmed_not_delivered() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport("test.silent", vec!["sh", "-c", "exit 0"]);
        set_default_transport("test.silent");
        cook_terminal(&report("durable_failure", None), None, 1);
        let outcome = latest_delivery("cook-abc");
        assert_eq!(outcome["status"], "queued");
        assert_eq!(outcome["error_class"], "transport_unconfirmed");
        assert!(outcome["transport_result"].is_null());
        assert_eq!(homeboy_core::notify_outbox::pending_entries().len(), 1);
    });
}

/// #20292: a transport that exits 0 with `status: skipped` declined the event
/// on purpose. The start records `skipped: <reason>` on the Cook summary with
/// no retry or dead letter, and a skipped terminal never counts as announced.
#[test]
fn intentionally_skipped_notification_is_final_and_never_hides_a_terminal() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "extension",
            vec!["sh", "-c", "printf '%s\\n' '{\"schema\":\"homeboy/discord-notification-result/v1\",\"status\":\"skipped\",\"delivery\":{\"mode\":\"skipped\",\"reason\":\"progress_only_without_post_destination\"},\"attempts\":0}'"],
        );
        let store = test_lifecycle_store();
        let cook_id = "cook-skip";
        let run_id = "cook-skip-attempt-1-aaaa";
        seed_run_with_route(run_id, "thread-42");
        store
            .mutate_record(run_id, |record| {
                record.metadata["cook_id"] = serde_json::json!(cook_id);
                true
            })
            .unwrap();
        let line = || {
            crate::agent_task_service::cook_summary_in_store(
                &store,
                &store.read_record(run_id).unwrap(),
            )
            .notification
        };
        let no_retry = || {
            assert!(homeboy_core::notify_outbox::pending_entries().is_empty());
            assert!(homeboy_core::notify_outbox::dead_letter_entries().is_empty());
        };

        cook_started(&store, cook_id, run_id, "task", None, "main", 3, "claude");
        let started = latest_delivery(cook_id);
        assert_eq!(started["status"], "skipped");
        assert_eq!(
            started["skip_reason"],
            "progress_only_without_post_destination"
        );
        assert!(started["error_class"].is_null());
        assert_eq!(
            started["transport_result"]["reason"],
            "progress_only_without_post_destination"
        );
        assert_eq!(
            line().as_deref(),
            Some("skipped: progress_only_without_post_destination")
        );
        no_retry();

        let mut terminal = report("durable_failure", None);
        terminal.cook_id = cook_id.to_string();
        terminal.latest_run_id = Some(run_id.to_string());
        cook_terminal_in_store(&store, &terminal, None, 1);
        let outcome = latest_delivery(cook_id);
        assert_eq!(outcome["event_id"], "terminal");
        assert_eq!(outcome["status"], "skipped");
        no_retry();
        assert!(!cook_terminal_announced(cook_id));
        assert!(
            crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &store, cook_id, "test"
            )
            .unwrap(),
            "a skipped terminal leaves the outcome eligible for a later observer"
        );
    });
}

#[test]
fn rejected_before_attempt_records_safe_context_and_remains_resendable() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "test.reject-before-attempt",
            vec!["sh", "-c", "printf '%s\\n' '{\"schema\":\"homeboy/notification-transport-result/v1\",\"status\":\"rejected\",\"attempts\":0,\"terminal_rejection\":{\"schema\":\"homeboy/notification-transport-rejection/v1\",\"reason_code\":\"invalid_route\",\"validation_field\":\"route\"}}'; exit 1"],
        );
        set_default_transport("test.reject-before-attempt");

        cook_terminal(&report("durable_failure", None), None, 1);
        let rejected = latest_delivery("cook-abc");
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["error_class"], "transport_rejected");
        assert_eq!(rejected["rejection_reason"], "invalid_route");
        assert_eq!(rejected["validation_context"]["validation_field"], "route");
        assert!(homeboy_core::notify_outbox::pending_entries().is_empty());
        assert_eq!(homeboy_core::notify_outbox::dead_letter_entries().len(), 1);
        assert!(
            crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &test_lifecycle_store(),
                "cook-abc",
                "test"
            )
            .unwrap()
        );
    });
}

#[test]
fn a_terminal_outcome_survives_a_transport_outage() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport("test.outage", vec!["false"]);
        set_default_transport("test.outage");
        cook_terminal(&report("review_ready", None), None, 0);
        let delivery = latest_delivery("cook-abc");
        assert_eq!(delivery["status"], "queued");
        assert_eq!(delivery["error_class"], "transport_rejected");
        assert!(delivery["outbox_entry_id"].is_string());

        let queued = homeboy_core::notify_outbox::pending_entries();
        assert_eq!(queued.len(), 1, "{queued:?}");
        assert_eq!(queued[0].event.run_id, "cook-abc");
        assert_eq!(
            queued[0]
                .once_marker
                .as_ref()
                .map(|marker| marker.subject_id.as_str()),
            Some("cook-abc"),
        );
        // Once the event is durable the outbox owns delivery. A merely *held*
        // claim would let its lease expire inside the retry budget, and a
        // second observer would announce the same outcome twice.
        assert!(
            !crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &test_lifecycle_store(),
                "cook-abc",
                "test"
            )
            .unwrap(),
            "a queued terminal event must not stay re-claimable",
        );

        // The transport comes back. The daemon tick's drain delivers it,
        // and no producer had to be alive for that to happen.
        install_transport(
            "test.outage",
            homeboy_core::test_support::confirming_transport_command(),
        );
        let drained =
            homeboy_core::notify_outbox::drain(chrono::Utc::now() + chrono::Duration::seconds(60));
        assert_eq!(drained.delivered, 1, "{drained:?}");
        assert!(homeboy_core::notify_outbox::pending_entries().is_empty());
    });
}

/// #20076: a failing transport's HTTP status, failure kind and the retry
/// attempts are on the Cook's status rather than a bare non-delivery, and the
/// line follows the outbox through its retries to the dead letter.
#[test]
fn failed_terminal_delivery_reports_its_reason_and_retry_progress_on_cook_status() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "test.http-503",
            vec!["sh", "-c", "printf '%s\\n' '{\"status\":\"failed\",\"attempts\":1,\"error\":{\"kind\":\"delivery_error\",\"message\":\"Discord returned 503.\",\"http_status\":503}}'; exit 1"],
        );
        set_default_transport("test.http-503");
        let plan = crate::agent_task_scheduler::AgentTaskPlan::new("notify-plan", Vec::new());
        crate::agent_task_lifecycle::submit_plan(&plan, Some("run-1")).expect("durable run");
        test_lifecycle_store()
            .mutate_record("run-1", |record| {
                record.metadata["cook_id"] = serde_json::json!("cook-abc");
                true
            })
            .expect("index cook");
        let line = || {
            crate::agent_task_service::cook_summary_for_run("run-1")
                .and_then(|summary| summary.notification)
        };

        cook_terminal(&report("durable_failure", None), None, 1);
        let delivery = latest_delivery("cook-abc");
        assert_eq!(delivery["transport_result"]["error"]["http_status"], 503);
        assert_eq!(
            delivery["transport_result"]["error"]["kind"],
            "delivery_error"
        );
        assert!(delivery["transport_result"]["error"]["message"].is_null());
        assert_eq!(
            line().as_deref(),
            Some("queued: transport_rejected (HTTP 503, delivery_error, 1/8 attempts)")
        );

        let mut now = chrono::Utc::now();
        now += chrono::Duration::seconds(60);
        assert_eq!(homeboy_core::notify_outbox::drain(now).retrying, 1);
        assert_eq!(
            line().as_deref(),
            Some("queued: transport_rejected (HTTP 503, delivery_error, 2/8 attempts)")
        );

        for _ in 2..homeboy_core::notify_outbox::MAX_ATTEMPTS {
            now += chrono::Duration::seconds(3_600);
            homeboy_core::notify_outbox::drain(now);
        }
        assert_eq!(
            line().as_deref(),
            Some("dead_lettered: transport_rejected (HTTP 503, delivery_error, 8/8 attempts)")
        );
    });
}

#[test]
fn resumed_terminal_delivery_uses_the_durable_route_and_stays_deduplicated() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "extension",
            homeboy_core::test_support::confirming_transport_command(),
        );
        seed_run_with_route("cook-resumed-attempt-1-aaaa", "secret-destination");
        let mut resumed = report("review_ready", None);
        resumed.cook_id = "cook-resumed".to_string();
        resumed.latest_run_id = Some("cook-resumed-attempt-1-aaaa".to_string());

        cook_terminal(&resumed, None, 0);
        cook_terminal(&resumed, None, 0);

        let delivery = latest_delivery("cook-resumed");
        assert_eq!(delivery["status"], "delivered");
        assert_eq!(delivery["route_classification"], "explicit");
        assert!(!delivery.to_string().contains("secret-destination"));
    });
}

#[test]
fn effective_route_prefers_the_bound_route_then_the_durable_record() {
    // `notification_route::current()` is thread-local, so a process
    // that did not launch the cook (`agent-task recover`, controller adoption,
    // claimed continuation) has none and must recover the route from the
    // durable record. A route bound in this process is the caller's live
    // intent and still wins; an unroutable run is silent, not a failure.
    homeboy_core::test_support::with_isolated_home(|_| {
        seed_run_with_route("cook-resumed-attempt-1-aaaa", "thread-42");
        assert!(notification_route::current().is_none());

        assert_eq!(
            effective_route("cook-resumed-attempt-1-aaaa"),
            Some(route("thread-42"))
        );
        let bound = notification_route::with_current(Some(route("live-thread")), || {
            effective_route("cook-resumed-attempt-1-aaaa")
        });
        assert_eq!(bound, Some(route("live-thread")));
        assert!(effective_route("no-such-run").is_none());
        assert!(effective_route("").is_none());
    });
}

#[test]
fn the_terminal_event_is_claimed_once_per_cook_not_once_per_attempt() {
    // The pre-existing exactly-once marker is a column on one `runs` row,
    // so it cannot dedupe an event whose subject is the cook. Durable route
    // rehydration lets a second process reach the same terminal boundary,
    // so the claim has to be keyed the way the event is.
    homeboy_core::test_support::with_isolated_home(|_| {
        let claim = |cook_id: &str| {
            crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &test_lifecycle_store(),
                cook_id,
                "test",
            )
            .expect("claim")
        };

        assert!(claim("cook-once"));
        assert!(!claim("cook-once"));
        // Every other cook still gets its one delivery.
        assert!(claim("cook-other"));
        // An empty id is never claimable, so it can never suppress a real one.
        assert!(!claim(""));
    });
}

#[test]
fn continuation_failed_payload_names_the_stop_and_the_rearm_command() {
    let payload = continuation_failed_payload(
        "cook-stalled",
        "cook-stalled-attempt-1-abcd1234",
        "cook continuation retry budget exhausted",
    );
    assert_eq!(payload.kind, NotifyEventKind::NeedsAttention);
    let body = payload.render_body();

    assert!(body.contains("cook continuation retry budget exhausted"));
    assert!(payload.actions.iter().any(|action| action
        .command
        .contains("agent-task recover cook-stalled-attempt-1-abcd1234")));
}

/// A failed automatic terminal continuation is announced once per attempt and
/// never consumes the Cook's own terminal announcement (#15831).
#[test]
fn failed_terminal_continuation_is_announced_once_without_consuming_cook_terminal() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport(
            "test.cook",
            homeboy_core::test_support::confirming_transport_command(),
        );
        set_default_transport("test.cook");
        let store = test_lifecycle_store();
        let cook_id = "cook-continuation-failed";
        let run_id = "cook-continuation-failed-attempt-1-abcd1234";

        cook_continuation_failed(cook_id, run_id, "cook continuation retry budget exhausted");
        assert!(
            !store
                .claim_cook_continuation_failed_notification(cook_id, run_id)
                .unwrap(),
            "a delivered announcement consumes its once marker"
        );
        assert!(
            store
                .claim_cook_continuation_failed_notification(cook_id, "another-attempt")
                .unwrap(),
            "the marker is scoped to one attempt"
        );
        assert!(
            crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &store, cook_id, "test"
            )
            .unwrap(),
            "the Cook terminal announcement stays eligible"
        );
    });
}

#[test]
fn routed_stuck_finalization_shares_the_cooks_terminal_marker() {
    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport("extension", vec!["false"]);
        seed_run_with_route("cook-abc", "request-thread");
        for _ in 0..2 {
            cook_continuation_failed("cook-abc", "run-1", "publication timed out");
        }
        cook_terminal(&report("candidate_recoverable", None), None, 1);
        let pending = notify_outbox::pending_entries();
        assert_eq!(pending.len(), 1);
        let event = &pending[0].event;
        assert_eq!(event.route.as_deref(), Some("request-thread"));
        assert_eq!(event.kind, NotifyEventKind::NeedsAttention);
        let payload = event.payload.as_ref().unwrap();
        assert!(payload
            .facts
            .iter()
            .any(|fact| fact.value == "publication timed out"));
        assert_eq!(
            payload.actions[0].command,
            "homeboy agent-task diagnose cook-abc"
        );
    });
}

#[test]
fn routed_terminal_outcomes_enqueue_once_even_if_tracker_is_closed() {
    let closed = "https://github.com/o/r/pull/7";
    for (status, exit, kind) in [
        ("green_no_finalize", 0, NotifyEventKind::Completed),
        ("provider_failure", 1, NotifyEventKind::NeedsAttention),
        ("gate_failed", 1, NotifyEventKind::NeedsAttention),
        ("finalization_failed", 1, NotifyEventKind::NeedsAttention),
    ] {
        homeboy_core::test_support::with_isolated_home(|_| {
            install_transport("extension", vec!["false"]);
            seed_run_with_route("cook-abc", "request-thread");
            let mut report = report(status, None);
            report.stop_reason = Some(format!("blocker in {status}"));
            for _ in 0..2 {
                cook_terminal_with(&report, None, exit, |_| {
                    Some(tracker::TrackerResolution::ClosedUnmerged {
                        url: closed.to_string(),
                    })
                });
            }
            let pending = notify_outbox::pending_entries();
            assert_eq!(pending.len(), 1, "{status}");
            let event = &pending[0].event;
            assert_eq!(event.route.as_deref(), Some("request-thread"));
            assert_eq!(event.kind, kind);
            if exit != 0 {
                let payload = event.payload.as_ref().unwrap();
                // The external closure, not the Cook's own blocker, is
                // why it stopped (#20363).
                assert!(payload.facts.iter().any(|fact| fact.label == "Stop reason"
                    && fact.value == format!("{closed} was closed outside Homeboy")));
                assert_eq!(
                    payload.actions[0].command,
                    "homeboy agent-task diagnose cook-abc"
                );
            }
        });
    }
}

/// A Cook whose published pull request merged outside it while its driver ran
/// its final checks stopped at `candidate_recoverable`; its routed terminal
/// announcement is `Completed`, never `needs_attention` (#20363).
#[test]
fn routed_candidate_recoverable_with_merged_pull_request_announces_completed() {
    let merged = "https://github.com/o/r/pull/4343";
    let finalization = serde_json::json!({
        "status": "review_ready",
        "pr_url": merged,
        "pr_action": "created",
    });
    let mut candidate = report("candidate_recoverable", Some(finalization));
    candidate.stop_reason = Some("Cook stopped at candidate_recoverable".to_string());

    let payload = terminal_payload_with(
        &candidate,
        None,
        1,
        Some(&tracker::TrackerResolution::Completed {
            url: merged.to_string(),
        }),
    );
    assert_eq!(payload.kind, NotifyEventKind::Completed);
    assert!(payload.actions.is_empty(), "{:?}", payload.actions);
    assert!(payload
        .facts
        .iter()
        .any(|fact| fact.label == "Resolved externally"
            && fact.value == format!("task resolved outside Homeboy: {merged} is merged")));
    assert!(!payload.facts.iter().any(|fact| fact.label == "Stop reason"));
    assert!(payload.links.iter().any(|link| link.url == merged));

    // Unresolved, the same report still needs attention.
    let unresolved = terminal_payload(&candidate, None, 1);
    assert_eq!(unresolved.kind, NotifyEventKind::NeedsAttention);
    assert_eq!(unresolved.actions[0].label, "diagnose");

    homeboy_core::test_support::with_isolated_home(|_| {
        install_transport("extension", vec!["false"]);
        seed_run_with_route("cook-abc", "request-thread");
        cook_terminal_with(&candidate, None, 1, |_| {
            Some(tracker::TrackerResolution::Completed {
                url: merged.to_string(),
            })
        });
        let pending = notify_outbox::pending_entries();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].event.kind, NotifyEventKind::Completed);
        assert!(pending[0]
            .event
            .payload
            .as_ref()
            .unwrap()
            .actions
            .is_empty());
    });
}

/// A Cook terminal outcome, whether delivered or suppressed for resolved work,
/// silences later continuation alerts for every attempt of that Cook.
#[test]
fn terminal_outcome_suppresses_continuation_alerts_across_attempts() {
    for (tracker, status, delivered) in [
        (None, "delivered", 1),
        (
            Some("https://github.com/o/r/issues/628".to_string()),
            "suppressed",
            0,
        ),
    ] {
        homeboy_core::test_support::with_isolated_home(|home| {
            let marker = install_counting_transport(home.path());
            let store = test_lifecycle_store();
            let cook_id = "cook-abc";

            cook_terminal_with(&report("durable_failure", None), None, 1, |_| {
                tracker.map(|url| tracker::TrackerResolution::Completed { url })
            });
            assert_eq!(latest_delivery(cook_id)["status"], status);
            assert!(cook_terminal_announced(cook_id), "{status}");
            cook_continuation_failed(cook_id, "cook-abc-attempt-3", "failed");
            cook_continuation_failed(cook_id, "cook-abc-attempt-1", "failed");
            assert_eq!(deliveries(&marker), delivered, "{status}");
            for run_id in ["cook-abc-attempt-3", "cook-abc-attempt-1"] {
                assert!(store
                    .claim_cook_continuation_failed_notification(cook_id, run_id)
                    .unwrap());
            }
        });
    }
}

#[test]
fn undelivered_continuation_failure_stays_eligible() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let store = test_lifecycle_store();
        cook_continuation_failed("cook-x", "cook-x-attempt-1", "failed");
        assert!(store
            .claim_cook_continuation_failed_notification("cook-x", "cook-x-attempt-1")
            .unwrap());
    });
}

/// A transport that records each delivery, so a test can tell an announcement
/// that was withheld from one that reached the operator.
fn install_counting_transport(home: &std::path::Path) -> std::path::PathBuf {
    let marker = home.join("deliveries");
    let script = format!(
        "echo delivered >> '{}'; printf '{{\"status\":\"delivered\"}}'",
        marker.display()
    );
    install_transport("test.cook", vec!["sh", "-c", &script]);
    set_default_transport("test.cook");
    marker
}

fn deliveries(marker: &std::path::Path) -> usize {
    std::fs::read_to_string(marker)
        .map(|raw| raw.lines().count())
        .unwrap_or(0)
}

#[test]
fn needs_attention_for_a_resolved_tracker_is_recorded_but_not_delivered() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let marker = install_counting_transport(home.path());
        let tracker = "https://github.com/o/r/issues/628";

        cook_terminal_with(&report("durable_failure", None), None, 1, |cook_id| {
            assert_eq!(cook_id, "cook-abc");
            Some(tracker::TrackerResolution::Completed {
                url: tracker.to_string(),
            })
        });

        assert_eq!(deliveries(&marker), 0, "resolved work must not page anyone");
        let outcome = latest_delivery("cook-abc");
        assert_eq!(outcome["status"], "suppressed");
        assert_eq!(outcome["suppression_reason"], "tracker_resolved");
        assert_eq!(outcome["tracker"], tracker);
        assert_eq!(outcome["event_kind"], "needs_attention");
        assert!(cook_terminal_announced("cook-abc"));
        assert!(
            !crate::agent_task_lifecycle::claim_cook_terminal_notification_in_store(
                &test_lifecycle_store(),
                "cook-abc",
                "test"
            )
            .unwrap(),
            "a withheld announcement still consumes the once marker"
        );
    });
}

#[test]
fn success_is_announced_without_asking_the_tracker() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let marker = install_counting_transport(home.path());
        let finalization = serde_json::json!({
            "status": "review_ready",
            "pr_url": "https://github.com/o/r/pull/9",
            "pr_action": "created",
        });
        cook_terminal_with(&report("review_ready", Some(finalization)), None, 0, |_| {
            panic!("a success never consults the tracker")
        });
        assert_eq!(deliveries(&marker), 1);
    });
}

#[test]
fn continuation_failure_for_a_resolved_tracker_is_not_delivered() {
    homeboy_core::test_support::with_isolated_home(|home| {
        let marker = install_counting_transport(home.path());
        let store = test_lifecycle_store();
        let (cook_id, run_id) = ("cook-resolved", "cook-resolved-attempt-1-abcd1234");

        cook_continuation_failed_with(cook_id, run_id, "internal.io_error", |_| {
            Some(tracker::TrackerResolution::Completed {
                url: "https://github.com/o/r/issues/628".to_string(),
            })
        });

        assert_eq!(deliveries(&marker), 0);
        assert!(
            !store
                .claim_cook_continuation_failed_notification(cook_id, run_id)
                .unwrap(),
            "the withheld announcement consumes its once marker"
        );

        cook_continuation_failed_with(cook_id, "cook-resolved-attempt-2", "failed", |_| None);
        assert_eq!(deliveries(&marker), 1, "open work still pages");
    });
}

#[test]
fn pull_request_link_reads_every_tolerated_receipt_identity() {
    // The link reads the delivery read model's publication: a receipt that
    // spells its URL `pull_request_url` links it too (#16049).
    let report = report(
        "review_ready",
        Some(serde_json::json!({
            "status": "review_ready",
            "pull_request_url": "https://example.test/pull/44",
        })),
    );
    let payload = terminal_payload(&report, None, 0);
    assert_eq!(payload.links[0].label, "example.test#44");
    assert_eq!(payload.links[0].url, "https://example.test/pull/44");
}

#[test]
fn notification_text_bounds_preserve_words_and_first_sentence() {
    for (input, max, expected) in [
        ("A short title".to_string(), 80, "A short title".to_string()),
        (
            "word ".repeat(30),
            80,
            format!("{}…", "word ".repeat(15).trim()),
        ),
        (
            "First sentence. Unneeded detail.".to_string(),
            200,
            "First sentence.".to_string(),
        ),
        (
            "reason ".repeat(100),
            200,
            format!("{}…", "reason ".repeat(28).trim()),
        ),
    ] {
        let actual = if max == 80 {
            terminal_work::short_title(&input)
        } else {
            terminal_work::stop_reason(&input)
        };
        assert_eq!(actual, expected);
        assert!(actual.chars().count() <= max);
    }
}

#[test]
fn cook_notification_payload_fixtures() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let mut cases = Vec::new();
        for (name, status, title) in [
            ("success", "review_ready", "Fix notifications".to_string()),
            ("attention", "gate_failed", "Work on Studio draft PR and resolve all of the outstanding publication and validation concerns ".repeat(3)),
            ("cancelled", "cancelled", "Fix notifications".to_string()),
        ] {
            let mut report = report(status, Some(json!({
                "status": "review_ready", "title": title,
                "pr_url": "https://github.example/Extra-Chill/homeboy/pull/123",
                "pr_action": "created pull request", "ai_model": "gpt-6.1-sol",
                "gate_results": [{"name": "lint", "status": if status == "review_ready" {"passed"} else {"failed"}}],
                "review_dossier": {"source_relationships": [{"kind": "closes", "reference": "#100"}]}
            })));
            report.stop_reason = Some("Lint failed. Internal detail follows.".to_string());
            report.failure_context = Some(failure_context());
            cases.push(json!({"name": name, "payload": terminal_payload(&report, Some("studio"), if status == "review_ready" {0} else {1})}));
        }
        let mut retry = NotifyPayload::new(
            NotifyEventKind::Progress,
            NotifySubject::new("agent_task_cook", "cook-abc"),
        )
        .with_fact("Reason", "the previous attempt did not pass its gates");
        retry.title = Some(terminal_work::retry_title("cook-abc", Some("studio"), 2, 3));
        cases.push(json!({"name": "retry", "payload": retry}));
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/notify-payloads.json");
        let json = format!("{}\n", serde_json::to_string_pretty(&cases).unwrap());
        if std::env::var_os("UPDATE_NOTIFY_FIXTURES").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &json).unwrap();
        }
        assert_eq!(std::fs::read_to_string(path).unwrap(), json);
    });
}

/// A published Cook announces `Completed` with the PR link and the remote
/// commit, even when the verified target is still current.
#[test]
fn published_cook_announces_completed_with_the_publication_revision() {
    homeboy_core::test_support::with_isolated_home(|_| {
        for behind_by in [0_u64, 5] {
            let finalization = json!({
                "status": "review_ready",
                "pr_number": 1862,
                "pr_url": "https://github.com/Extra-Chill/extrachill/pull/1862",
                "gate_results": [
                    {"name": "lint", "status": "passed"},
                    {"name": "test", "status": "passed"}
                ],
                "normalized_gate_results": [{"id": "test", "name": "test", "kind": "command", "status": "passed"}],
                "publication_proof": {
                    "publication_sha": "cccccccccccccccccccccccccccccccccccccccc",
                    "target": {
                        "base": "main",
                        "verified_base_sha": "fef1e29be4c1aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "publication_base_sha": "693009d07d01bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "publication_base_behind_by": behind_by,
                    }
                },
            });
            let run_id = format!("run-published-{behind_by}");
            let plan = crate::agent_task_scheduler::AgentTaskPlan::new("notify-plan", Vec::new());
            crate::agent_task_lifecycle::submit_plan(&plan, Some(&run_id)).expect("run");
            test_lifecycle_store()
                .mutate_record(&run_id, |record| {
                    record.set_state_for_test(
                        homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                    );
                    crate::agent_task_service::set_cook_delivery_artifact_for_test(
                        &mut record.metadata,
                        "/finalization",
                        finalization.clone(),
                    );
                    true
                })
                .expect("seed published attempt");

            let mut report = report("review_ready", Some(finalization));
            report.latest_run_id = Some(run_id);
            let payload = terminal_payload(&report, None, 0);
            assert_eq!(payload.kind, NotifyEventKind::Completed, "{behind_by}");
            assert!(
                payload.facts.iter().all(|fact| fact.label != "Stop reason"),
                "{behind_by}"
            );
            assert!(payload
                .links
                .iter()
                .any(|link| link.url.ends_with("/pull/1862")));
            let publication = payload
                .facts
                .iter()
                .find(|fact| fact.label == "Publication");
            let expected = if behind_by > 0 {
                "published cccccccccccc · verified against main@fef1e29be4c1 · base_behind_by: 5 (main tip 693009d07d01)"
            } else {
                "published cccccccccccc · verified against main@fef1e29be4c1"
            };
            assert_eq!(publication.map(|fact| fact.value.as_str()), Some(expected));
        }
    });
}

/// #20363: the base branch moved while the Cook gated, re-verification on the
/// new target passed and the candidate published, while the terminal Lab
/// result had already enqueued (unclaimed) continuation work. That Cook has
/// succeeded: status reads `Succeeded` and it announces `Completed`. When
/// re-verification failed, nothing published and it still needs attention.
#[test]
fn published_candidate_reverified_on_a_moved_target_announces_completed() {
    use crate::agent_task_lifecycle::{
        CookContinuation, CookContinuationStage, CookContinuationWork, CookRunPhase, CookRunState,
    };
    homeboy_core::test_support::with_isolated_home(|_| {
        for reverified in [true, false] {
            let finalization = serde_json::json!({
                "status": "review_ready",
                "pr_number": 20369,
                "pr_url": "https://github.com/Extra-Chill/homeboy/pull/20369",
                "normalized_gate_results": [{"id": "test", "name": "test", "kind": "command", "status": "passed"}],
                "publication_intent": {"target": {"publication_base_reverified": true}},
                "publication_proof": {
                    "publication_sha": "0bfe11e54fb6312f04129cbfb2f55a623d44c62e",
                    "target": {
                        "base": "main",
                        "verified_base_sha": "cc217f5466ecaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "publication_base_sha": "fb35b3532d0fbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "publication_base_reverified": true,
                    }
                },
            });
            let run_id = format!("run-moved-target-{reverified}");
            let plan = crate::agent_task_scheduler::AgentTaskPlan::new("notify-plan", Vec::new());
            crate::agent_task_lifecycle::submit_plan(&plan, Some(&run_id)).expect("run");
            test_lifecycle_store()
                .mutate_record(&run_id, |record| {
                    record.set_state_for_test(
                        homeboy_lifecycle_contract::RunExecutionState::Succeeded,
                    );
                    // The terminal Lab result's continuation, not yet claimed.
                    record.set_cook_continuation_for_test(Some(CookContinuation {
                        work: Some(CookContinuationWork {
                            cook_id: "cook-abc".to_string(),
                            stage: CookContinuationStage::Pending {
                                next_attempt_at: None,
                                diagnostic: None,
                            },
                            retries: 0,
                            generation: 0,
                        }),
                        scheduler: None,
                    }));
                    if reverified {
                        crate::agent_task_service::set_cook_delivery_artifact_for_test(
                            &mut record.metadata,
                            "/finalization",
                            finalization.clone(),
                        );
                    }
                    true
                })
                .expect("seed attempt");
            let record = test_lifecycle_store().read_record(&run_id).unwrap();
            let state = CookRunState::of(&record);

            let (mut report, exit) = if reverified {
                (report("review_ready", Some(finalization.clone())), 0)
            } else {
                let mut failed = report("candidate_recoverable", None);
                failed.stop_reason = Some(
                    "gated on cc217f5466ec, target now fb35b3532d0f, re-verified: no; gate test failed"
                        .to_string(),
                );
                (failed, 1)
            };
            report.latest_run_id = Some(run_id);
            let payload = terminal_payload(&report, None, exit);
            if reverified {
                assert_eq!(state.phase, CookRunPhase::Succeeded, "{state:?}");
                assert_eq!(payload.kind, NotifyEventKind::Completed, "{payload:?}");
                assert!(payload.actions.is_empty(), "{:?}", payload.actions);
                assert!(payload.facts.iter().all(|fact| fact.label != "Stop reason"));
                assert!(payload.facts.iter().any(|fact| fact.label == "Publication"
                    && fact
                        .value
                        .ends_with("target now fb35b3532d0f, re-verified: yes")));
            } else {
                assert_eq!(state.phase, CookRunPhase::CandidateRecoverable, "{state:?}");
                assert_eq!(payload.kind, NotifyEventKind::NeedsAttention);
                assert!(payload
                    .facts
                    .iter()
                    .any(|fact| fact.label == "Stop reason"
                        && fact.value.contains("re-verified: no")));
            }
        }
    });
}

/// #18817: the terminal notification carries the same versioned
/// `cook_summary` every Cook read surface emits, with `why_no_pr` whenever no
/// pull request exists.
#[test]
fn terminal_notification_carries_the_cook_summary_contract() {
    for (status, finalization) in [
        ("durable_failure", None),
        (
            "review_ready",
            Some(serde_json::json!({
                "status": "review_ready",
                "pr_number": 42,
                "pr_url": "https://github.com/Extra-Chill/homeboy/pull/42",
            })),
        ),
    ] {
        let payload = terminal_payload(&report(status, finalization), None, 0);
        let summary: homeboy_control_plane_contract::CookSummary = serde_json::from_value(
            payload
                .cook_summary
                .clone()
                .expect("terminal payload carries cook_summary"),
        )
        .expect("cook_summary contract");
        summary.validate().expect("valid cook_summary");
        assert_eq!(
            summary.schema,
            homeboy_control_plane_contract::COOK_SUMMARY_SCHEMA
        );
        assert!(
            summary.pr_url.is_some() || summary.why_no_pr.is_some(),
            "{status}"
        );
    }
}

/// #18869: a bench gate's notification fact names its verdict, policy,
/// aggregate deltas, and artifact.
#[test]
fn bench_compare_fact_names_verdict_policy_and_artifact() {
    let evidence = homeboy_core::extension::workload::corpus::BenchCompareGateEvidence {
        schema: homeboy_core::extension::workload::corpus::GATE_EVIDENCE_SCHEMA.to_string(),
        compare_id: "bench-compare-1".to_string(),
        passed: true,
        fail_on: homeboy_core::extension::workload::corpus::BenchCompareFailOn::Regressions,
        summary: homeboy_core::extension::workload::corpus::BenchCompareSummary {
            routes: 3,
            unchanged: 3,
            ..Default::default()
        },
        violations: Vec::new(),
        artifact_path: "/data/bench-compare/1/bench-compare.json".to_string(),
    };
    let fact = bench_compare_fact(&evidence);
    assert!(
        fact.starts_with("passed (regressions): 3 route(s), 0 regressed"),
        "{fact}"
    );
    assert!(
        fact.ends_with("artifact /data/bench-compare/1/bench-compare.json"),
        "{fact}"
    );
}
