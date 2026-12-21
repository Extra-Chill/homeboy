//! Capacity inspection walks Pi model routes without running inference.
use super::*;
use crate::commands::agent_task::fake_pi_test::FakePi;
use crate::commands::agent_task_summary::{render_agent_task_summary, AgentTaskSummaryKind};
use homeboy::agents::agent_task_provider::AgentTaskExecutorProvider;
use serde_json::json;

fn capacity_args() -> AgentTaskCapacityArgs {
    AgentTaskCapacityArgs {
        backend: None,
        selector: None,
        model: None,
    }
}

fn save_provider_policy(default_backend: Option<&str>, rotation: Option<Value>) {
    let mut config = homeboy::core::defaults::load_config();
    config.agent_task.default_backend = default_backend.map(str::to_string);
    config.agent_task.rotation = rotation;
    homeboy::core::defaults::save_config(&config).expect("save provider policy");
}

fn catalog_with(providers: Vec<AgentTaskExecutorProvider>) -> AgentTaskProviderCatalog {
    AgentTaskProviderCatalog {
        providers,
        ..Default::default()
    }
}

#[test]
fn capacity_lists_only_configured_lab_runners_and_one_local_controller() {
    crate::test_support::with_isolated_home(|_| {
        homeboy::core::server::create(r#"{"id":"lab-a","host":"192.0.2.1","user":"user"}"#, false)
            .unwrap();
        homeboy::runner::runners::create(
            r#"{"id":"lab-a","kind":"ssh","server_id":"lab-a"}"#,
            false,
        )
        .unwrap();
        let (payload, _) = capacity_with_catalog(capacity_args(), catalog_with(vec![])).unwrap();
        for key in ["lab_routes", "lab_capacity"] {
            let rows = payload[key].as_array().unwrap();
            assert_eq!(rows.len(), 1, "{key}: {rows:?}");
            assert_eq!(rows[0]["runner_id"], "lab-a");
        }
        let summary = render_agent_task_summary(AgentTaskSummaryKind::Capacity, &payload).unwrap();
        assert!(summary.contains("Lab/lab-a:"), "{summary}");
        assert!(!summary.contains("Lab/local"), "{summary}");
        assert_eq!(summary.matches("Local:").count(), 1, "{summary}");
    });
}

#[test]
fn capacity_walks_the_rotation_dedupes_routes_and_probes_capacity_only() {
    crate::test_support::with_isolated_home(|home| {
        let log = home.path().join("inference.log");
        let fake = FakePi::with_probes(
            &format!("touch '{}'; exit 99", log.display()),
            "printf 'test model\\ntest fallback\\n'",
        );
        save_provider_policy(
            Some("pi"),
            Some(json!({"entries":[
                {"backend":"pi", "model":"test/model"},
                {"backend":"pi", "model":"test/model"},
                {"backend":"pi", "model":"test/fallback"}
            ]})),
        );
        let (payload, status) =
            capacity_with_catalog(capacity_args(), catalog_with(vec![fake.provider()])).unwrap();
        assert_eq!(status, 0);
        assert_eq!(payload["schema"], "homeboy/agent-task-capacity/v1");
        let routes = payload["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0]["models"], json!(["test/model"]));
        assert_eq!(routes[1]["models"], json!(["test/fallback"]));
        for route in routes {
            assert_eq!(route["backend"], "pi");
            assert_eq!(route["capacity"]["state"], "unknown");
        }
        assert!(payload["next_reset"].is_null());
        assert!(
            !log.exists(),
            "capacity inspection must never run inference"
        );
    });
}

#[test]
fn capacity_never_reports_a_mode_ignoring_runtime_as_publishing_capacity() {
    crate::test_support::with_isolated_home(|_home| {
        save_provider_policy(Some("ignorant"), None);
        let provider: AgentTaskExecutorProvider = serde_json::from_value(json!({
            "id": "ignorant.agent",
            "backend": "ignorant"
        }))
        .expect("provider fixture");

        let (payload, _) = capacity_with_catalog(capacity_args(), catalog_with(vec![provider]))
            .expect("capacity report");

        let routes = payload["routes"].as_array().expect("routes");
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0]["capacity"]["state"], "unknown");
        assert_eq!(
            routes[0]["capacity"]["reason"],
            "the provider's readiness invocation does not report capacity"
        );
        assert!(payload["next_reset"].is_null());
    });
}

#[test]
fn capacity_filters_narrow_the_rotation_walk() {
    crate::test_support::with_isolated_home(|_| {
        let fake = FakePi::with_probes("exit 99", "printf 'test model\\ntest fallback\\n'");
        save_provider_policy(
            Some("pi"),
            Some(json!({"entries":[
                {"backend":"pi", "selector":"pi.agent-task-executor", "model":"test/model"},
                {"backend":"pi", "selector":"pi.agent-task-executor", "model":"test/fallback"}
            ]})),
        );
        let catalog = catalog_with(vec![fake.provider()]);
        let (payload, _) = capacity_with_catalog(
            AgentTaskCapacityArgs {
                backend: Some("pi".into()),
                selector: Some("pi.agent-task-executor".into()),
                model: Some("test/fallback".into()),
            },
            catalog.clone(),
        )
        .unwrap();
        let routes = payload["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0]["models"], json!(["test/fallback"]));
        let (payload, _) = capacity_with_catalog(
            AgentTaskCapacityArgs {
                selector: Some("missing".into()),
                ..capacity_args()
            },
            catalog,
        )
        .unwrap();
        assert_eq!(payload["routes"], json!([]));
    });
}

#[test]
fn capacity_summary_renders_one_block_per_pool_and_line_per_account() {
    let payload = json!({
        "schema": "homeboy/agent-task-capacity/v1",
        "generated_at": "2026-09-24T20:00:00+00:00",
        "routes": [
            {
                "backend": "pi",
                "selector": null,
                "models": ["anthropic/claude-sonnet-5", "anthropic/claude-opus-5"],
                "scope": "pi:anthropic",
                "capacity": {
                    "state": "known", "remaining": 70, "limit": 100, "unit": "percent",
                    "accounts": [
                        { "account": "chubes@extrachill.com", "state": "exhausted", "remaining": 0, "reset_at": "2026-09-25T03:00:00Z" },
                        { "account": "claude@extrachill.com", "state": "available", "remaining": 70 },
                    ],
                },
            },
            {
                "backend": "pi",
                "selector": null,
                "models": ["openai/gpt-5.6"],
                "scope": "pi:openai",
                "capacity": {
                    "state": "exhausted",
                    "reset_at": "2026-09-27T15:26:09Z",
                    "reason": "5-hour usage limit reached",
                    "accounts": [],
                },
            },
            {
                "backend": "pi",
                "selector": null,
                "models": ["zai-coding-plan/glm-5.3"],
                "scope": "pi:zai-coding-plan",
                "capacity": {
                    "state": "known", "remaining": 37, "limit": 100, "unit": "percent",
                    "reset_at": "2026-09-29T02:00:00Z",
                },
            },
            {
                "backend": "pi",
                "selector": null,
                "models": ["pi-go/glm-5.3-flash"],
                "scope": null,
                "capacity": { "state": "unknown", "reason": "not published" },
            },
        ],
        "next_reset": "2026-09-25T03:00:00Z",
    });

    let summary = render_agent_task_summary(AgentTaskSummaryKind::Capacity, &payload)
        .expect("capacity summary");

    assert_eq!(
        summary,
        [
            "anthropic (2 plans): 70% remaining",
            "  chubes@extrachill.com  exhausted  resets 2026-09-25T03:00:00Z",
            "  claude@extrachill.com  available  70%",
            "openai: exhausted until 2026-09-27T15:26:09Z",
            "zai-coding-plan: 37% remaining, resets 2026-09-29T02:00:00Z",
            "pi-go/glm-5.3-flash: capacity not published",
        ]
        .join("\n")
    );

    let empty = json!({
        "schema": "homeboy/agent-task-capacity/v1",
        "generated_at": "2026-09-24T20:00:00+00:00",
        "routes": [],
        "next_reset": Value::Null,
    });
    assert_eq!(
        render_agent_task_summary(AgentTaskSummaryKind::Capacity, &empty).as_deref(),
        Some("Agent task capacity: no configured provider routes"),
    );
}

#[test]
fn capacity_renders_controller_behind_with_upgrade_hint() {
    use homeboy::runner::runners::RunnerVersionSkew;

    let admission = LabAdmissionFacts {
        skew: RunnerVersionSkew::compare("0.538.6", "0.542.2"),
        active_slots: Some(2),
        queued_jobs: None,
        gate_cpu_reserve: None,
        accepts_jobs: true,
        readiness_state: None,
        reasons: Vec::new(),
        pressure: Value::Null,
    };
    let route = lab_route_value("homeboy-lab", Some(4), None, None, Some(&admission));
    assert_eq!(
        route["skew"],
        json!({
            "state": "controller_behind",
            "controller_version": "0.538.6",
            "daemon_version": "0.542.2",
            "compatibility": "compatible",
        })
    );
    let summary = render_agent_task_summary(
        AgentTaskSummaryKind::Capacity,
        &json!({
            "schema": "homeboy/agent-task-capacity/v1",
            "routes": [],
            "lab_routes": [route, lab_route_value("other-lab", None, None, None, None)],
        }),
    )
    .unwrap();
    assert!(
        summary
            .lines()
            .any(|line| line.starts_with("Lab/homeboy-lab:")
                && line
                    .ends_with("skew=controller_behind (0.538.6 < 0.542.2); run: homeboy upgrade")),
        "{summary}"
    );
    assert!(
        summary
            .lines()
            .any(|line| line.starts_with("Lab/other-lab:") && line.ends_with("skew=unknown")),
        "{summary}"
    );
}

/// #17832: free slots come from the effective admission budget, and the next
/// admission verdict names why a Cook would wait.
#[test]
fn lab_route_free_slots_follow_the_effective_admission_budget() {
    let pressured = LabAdmissionFacts {
        skew: None,
        active_slots: Some(11),
        queued_jobs: None,
        gate_cpu_reserve: None,
        accepts_jobs: false,
        readiness_state: Some(
            homeboy::runner::runners::LabRunnerReadinessState::CapacityBlocked
                .as_str()
                .into(),
        ),
        reasons: vec!["pressure".into()],
        pressure: json!({"cpu": 1118}),
    };
    let route = lab_route_value("homeboy-lab", Some(32), Some(1), None, Some(&pressured));
    assert_eq!(route["effective_budget"], 32);
    assert_eq!(
        route["free_slots"], 0,
        "a pressure hold publishes no free slots"
    );
    assert_eq!(route["admissible"], false);
    assert_eq!(route["next_admission"]["refused"], true);
    assert_eq!(route["next_admission"]["hold"]["constraint"], "pressure");
    assert_eq!(
        route["next_admission"]["readiness_state"],
        homeboy::runner::runners::LabRunnerReadinessState::CapacityBlocked.as_str()
    );
    assert_eq!(route["next_admission"]["reasons"], json!(["pressure"]));
    assert_eq!(route["next_admission"]["pressure"]["cpu"], 1118);

    // #19790: with paired thresholds the hold names value against threshold.
    let measured = LabAdmissionFacts {
        skew: None,
        active_slots: Some(4),
        queued_jobs: None,
        gate_cpu_reserve: None,
        accepts_jobs: false,
        readiness_state: Some(
            homeboy::runner::runners::LabRunnerReadinessState::CapacityBlocked
                .as_str()
                .into(),
        ),
        reasons: vec!["pressure".into()],
        pressure: json!({"io": 2500, "pressure_thresholds": {"cpu": 10, "io": 20, "memory": 5, "load_per_cpu": 100}}),
    };
    let route = lab_route_value("homeboy-lab", Some(20), None, None, Some(&measured));
    assert_eq!(route["free_slots"], 0);
    let hold = &route["next_admission"]["hold"];
    assert_eq!(
        hold["detail"],
        "io pressure 25.00% > 20% with 16/20 slots free"
    );
    assert_eq!(
        hold["clear_condition"],
        "every pressure signal drops back under its threshold"
    );
    assert_eq!(hold["recheck_seconds"], 30);

    let idle = LabAdmissionFacts {
        skew: None,
        active_slots: Some(10),
        queued_jobs: None,
        gate_cpu_reserve: None,
        accepts_jobs: true,
        readiness_state: Some("connected_ready".into()),
        reasons: Vec::new(),
        pressure: Value::Null,
    };
    // High self-load must not turn a reduced observation into a cap.
    let route = lab_route_value("homeboy-lab", Some(24), Some(1), None, Some(&idle));
    assert_eq!(route["effective_budget"], 24);
    assert_eq!(route["free_slots"], 14);
    assert_eq!(route["admissible"], true);
    assert_eq!(route["next_admission"]["refused"], false);
    assert!(route["next_admission"]["hold"].is_null());
    assert!(route["slot_leak"].is_null());

    // #20092: held slots above the budget are a leak that names the holders.
    let holders = json!([{"owner": "wf-a", "job_id": "job-1", "pid": 42}]);
    let route = lab_route_value("homeboy-lab", Some(8), None, Some(&holders), Some(&idle));
    assert_eq!(route["slot_leak"]["excess_slots"], 2);
    assert_eq!(route["slot_leak"]["holders"], holders);

    // Without a host observation the configured limit is the budget.
    let route = lab_route_value("homeboy-lab", Some(4), None, None, Some(&idle));
    assert_eq!(route["free_slots"], 0);
    let route = lab_route_value("homeboy-lab", Some(4), None, None, None);
    assert!(route["free_slots"].is_null());
    assert!(route["next_admission"].is_null());
}

#[test]
fn capacity_names_the_gate_cpu_reserve_only_when_no_queued_gate_fits() {
    for (reserved, constraint, detail, slot_text, clears) in [
        (
            29,
            "gate_cpu_reserve",
            "gate CPU reserve 29/32; queued gates need 9, 8",
            "27 unused job slots",
            "running gates finish and release CPU weight",
        ),
        (
            24,
            "daemon_admission",
            "2 queued job(s) not admitted with 27/32 slots free",
            "27 free slots",
            "the runner daemon admits its queued jobs",
        ),
    ] {
        let observation = json!({"gate_reserve": {"cpu_weight": {
            "cpus": 32, "reserved": reserved,
            "gates": [
                {"admitted": true, "cpu_weight": 4, "light": false},
                {"admitted": false, "cpu_weight": 9, "light": false},
                {"admitted": false, "cpu_weight": 8, "light": false},
            ],
            "light_lane": {"active": 0, "slots": 2},
        }}});
        let facts = LabAdmissionFacts {
            skew: None,
            active_slots: Some(5),
            queued_jobs: Some(2),
            gate_cpu_reserve: GateCpuReserve::from_observation(&observation),
            accepts_jobs: true,
            readiness_state: Some("connected_ready".into()),
            reasons: Vec::new(),
            pressure: Value::Null,
        };
        let route = lab_route_value("homeboy-lab", Some(32), None, None, Some(&facts));
        assert_eq!(route["free_slots"], 27);
        let hold = &route["next_admission"]["hold"];
        assert_eq!(hold["constraint"], constraint);
        assert_eq!(hold["detail"], detail);
        assert_eq!(hold["clear_condition"], clears);
        assert_eq!(hold["recheck_seconds"], 30);

        let summary = render_agent_task_summary(
            AgentTaskSummaryKind::Capacity,
            &json!({"schema": "homeboy/agent-task-capacity/v1", "routes": [], "lab_routes": [route]}),
        )
        .unwrap();
        assert!(summary.contains(slot_text), "{summary}");
        assert!(
            summary.contains(&format!("held by {constraint}: {detail}")),
            "{summary}"
        );
    }
}

/// #20561: a runner whose own pressure snapshot refuses admission while its
/// readiness still accepts and slots are free. `capacity` names the load hold
/// and the queued jobs instead of advertising free slots, and `status` for the
/// queued gate names what it waits on and for how long.
#[test]
fn pressure_hold_with_free_slots_names_load_and_queued_jobs_in_capacity_and_status() {
    let held = LabAdmissionFacts {
        skew: None,
        active_slots: Some(5),
        queued_jobs: Some(9),
        gate_cpu_reserve: None,
        accepts_jobs: true,
        readiness_state: Some("connected_ready".into()),
        reasons: Vec::new(),
        pressure: json!({
            "cpu": 10200, "observed_load_per_cpu": 10200, "load_fallback": true,
            "logical_cpus": 30, "admission_reason": "pressure",
            "pressure_thresholds": {"cpu": 10, "io": 20, "memory": 5, "load_per_cpu": 100},
        }),
    };
    let route = lab_route_value("homeboy-lab", Some(32), None, None, Some(&held));
    assert_eq!(route["free_slots"], 0, "a pressure hold admits nothing");
    assert_eq!(route["queued_jobs"], 9);
    assert_eq!(route["next_admission"]["refused"], true);
    assert_eq!(route["next_admission"]["hold"]["constraint"], "pressure");

    let capacity = render_agent_task_summary(
        AgentTaskSummaryKind::Capacity,
        &json!({"schema": "homeboy/agent-task-capacity/v1", "routes": [], "lab_routes": [route]}),
    )
    .unwrap();
    assert!(
        capacity
            .lines()
            .any(|line| line.starts_with("Lab/homeboy-lab:")
                && line.contains("next admission waits (connected_ready: pressure)")
                && line.contains("queued jobs: 9")),
        "{capacity}"
    );
    assert!(
        capacity.contains(
            "  held by pressure: load 1.0200/CPU > 1.00/CPU (fallback threshold) with 27/32 slots free"
        ),
        "{capacity}"
    );

    // The daemon queue holding work with free slots, while the published
    // snapshot shows no pressure, still names the daemon as the binding hold.
    let quiet = LabAdmissionFacts {
        pressure: Value::Null,
        ..held
    };
    let route = lab_route_value("homeboy-lab", Some(32), None, None, Some(&quiet));
    assert_eq!(route["free_slots"], 27);
    assert_eq!(
        route["next_admission"]["hold"]["constraint"],
        "daemon_admission"
    );
    assert_eq!(
        route["next_admission"]["hold"]["detail"],
        "9 queued job(s) not admitted with 27/32 slots free"
    );

    let now = chrono::Utc::now();
    let wait = homeboy::agents::agent_task_gate::GateAdmissionWait {
        waiting_for: "pressure".into(),
        next_check_at: now,
        cpu_weight: None,
        weight_source: None,
        runner_id: Some("homeboy-lab".into()),
        detail: Some(
            "held by homeboy-lab pressure (observed load 1.02/CPU ≥ budget 1.00/CPU)".into(),
        ),
        waiting_since: Some(now - chrono::Duration::minutes(151)),
        ..Default::default()
    };
    let status = render_agent_task_summary(
        AgentTaskSummaryKind::Status,
        &json!({
            "schema": "homeboy/control-plane-run/v1",
            "run": "cook-1",
            "state": "running",
            "live_phase": {"admission_wait": wait, "admission_wait_summary": wait.status_line(now)},
        }),
    )
    .unwrap();
    assert!(
        status.contains(
            "Gate admission: gate queued=151m0s (held by homeboy-lab pressure (observed load 1.02/CPU ≥ budget 1.00/CPU); source: homeboy-lab) ran=0s"
        ),
        "{status}"
    );
}

#[test]
fn queued_gate_cpu_reserve_is_visible_in_status_and_diagnose() {
    let now = chrono::Utc::now();
    let wait = homeboy::agents::agent_task_gate::GateAdmissionWait {
        waiting_for: homeboy::core::lab_capacity::GATE_CPU_WEIGHT_REASON.into(),
        next_check_at: now,
        cpu_weight: Some(8),
        weight_source: None,
        runner_id: Some("homeboy-lab".into()),
        detail: Some("held by homeboy-lab gate CPU reserve".into()),
        ..Default::default()
    };
    let mut payload = json!({
        "schema": "homeboy/control-plane-run/v1",
        "run": "cook-1",
        "state": "running",
        "live_phase": {"admission_wait_summary": wait.status_line(now)},
    });
    let status = render_agent_task_summary(AgentTaskSummaryKind::Status, &payload).unwrap();
    payload["schema"] = json!("homeboy/agent-task-diagnose/v1");
    payload["summary"] = json!("Cook is still in flight");
    let diagnosis = render_agent_task_summary(AgentTaskSummaryKind::Diagnose, &payload).unwrap();
    for summary in [status, diagnosis] {
        assert!(
            summary.contains(
                "Gate admission: gate queued=unknown (held by homeboy-lab gate CPU reserve; source: homeboy-lab) ran=0s"
            ),
            "{summary}"
        );
    }
}
