use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use homeboy_agents::agent_task_gate::placement::{
    execute_with_context, register_lab_gate_transport,
};
use homeboy_agents::agent_task_gate::{
    preflight_gate_toolchains, AgentTaskGateEnvironmentPolicy, AgentTaskGateToolchainRequirement,
};
use homeboy_core::api_jobs::JobStore;
use homeboy_core::runner_job_execution_context::RunnerJobExecutionContext;
use serde_json::{json, Value};

use super::*;

const RUNNER: &str = "gate-tool-lookup-fixture";
const MISSING: &str = "homeboy-missing-executable-21593";
const EXTENSION: &str = "lookup-fixture";
const EXTENSION_SOURCE: &str = "https://example.invalid/lookup-fixture.git";

struct FixtureTransport {
    session: crate::RunnerSession,
    jobs: AtomicUsize,
    installed_extension: bool,
}

impl LabGateTransport for FixtureTransport {
    fn confirm_gate_tools(&self, request: &LabGateRequest, names: &[&str]) -> bool {
        if self.installed_extension {
            assert!(request.environment.isolate_home);
            let [source] = request.environment.extension_sources.as_slice() else {
                panic!("preflight request must carry the installed extension source");
            };
            assert_eq!(source.id, EXTENSION);
            assert_eq!(source.source, EXTENSION_SOURCE);
        }
        confirm_daemon_gate_tools(&self.session, names)
    }

    fn execute(
        &self,
        cwd: &Path,
        request: &LabGateRequest,
        _supervision: Option<&GateSupervision>,
    ) -> Result<LabGateReceipt> {
        assert!(request.preflight_only);
        self.jobs.fetch_add(1, Ordering::Relaxed);
        let context = RunnerJobExecutionContext::direct_daemon(
            Some("controller-run"),
            RUNNER,
            "job",
            "homeboy",
            "reservation",
        )?;
        execute_with_context(request.clone(), cwd, &context)
    }
}

fn check_preflight(
    tools: &[AgentTaskGateToolchainRequirement],
    old_runner: bool,
    lookup_names: &[&str],
    jobs: usize,
    installed_extension: bool,
) -> Result<()> {
    // Use the real daemon route and runner HTTP client. Only admission and the
    // full job's transport are fixtures; the fallback still produces a real
    // readiness receipt through runner-side gate execution.
    homeboy_core::test_support::with_isolated_home(|home| {
        let root = tempfile::tempdir().unwrap();
        homeboy_core::git::run_git_trimmed(root.path(), &["init", "-q"]).unwrap();
        if installed_extension {
            std::fs::write(
                root.path().join("homeboy.json"),
                json!({"id": "lookup-component", "extensions": { (EXTENSION): {} }}).to_string(),
            )
            .unwrap();
            let dir = homeboy_core::paths::extension(EXTENSION).unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{EXTENSION}.json")),
                json!({"id": EXTENSION, "name": "Lookup Fixture", "version": "1.0.0"}).to_string(),
            )
            .unwrap();
            std::fs::write(dir.join(".source-url"), EXTENSION_SOURCE).unwrap();
        }
        for args in [
            &["add", "--all"][..],
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.com",
                "commit",
                "--allow-empty",
                "-qm",
                "fixture",
            ][..],
        ] {
            homeboy_core::git::run_git_trimmed(root.path(), args).unwrap();
        }
        let daemon = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let session = serde_json::from_value(json!({
            "runner_id": RUNNER,
            "local_url": format!("http://{}", daemon.server_addr()),
            "homeboy_version": "fixture",
            "connected_at": "fixture",
        }))
        .unwrap();
        let transport = Arc::new(FixtureTransport {
            session,
            jobs: AtomicUsize::new(0),
            installed_extension,
        });
        register_lab_gate_transport(transport.clone());
        let store = JobStore::open_without_reconciliation(home.path().join("jobs.db")).unwrap();
        std::thread::scope(|scope| {
            let serve = scope.spawn(|| {
                if !lookup_names.is_empty() {
                    let mut request = daemon
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap()
                        .expect("gate lookup request");
                    assert_eq!(request.method(), &tiny_http::Method::Post);
                    assert_eq!(request.url(), homeboy_core::daemon::gate_tool_lookup::PATH);
                    let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
                    assert_eq!(body, json!({"names": lookup_names}));
                    let response = if old_runner {
                        tiny_http::Response::from_string(
                            r#"{"success":false,"error":{"message":"not found"}}"#,
                        )
                        .with_status_code(404)
                    } else {
                        let reply = homeboy_core::daemon::route_with_body(
                            "POST",
                            request.url(),
                            Some(body),
                            &store,
                        );
                        assert_eq!(reply.status_code, 200);
                        tiny_http::Response::from_string(
                            json!({"success": true, "data": reply.body}).to_string(),
                        )
                    };
                    request.respond(response).unwrap();
                }
            });
            let (result, timings) = homeboy_engine_primitives::phase_timing::capture_spans(|| {
                preflight_gate_toolchains(
                    root.path(),
                    &AgentTaskGateEnvironmentPolicy {
                        lab_runner: Some(RUNNER.into()),
                        isolate_home: true,
                        hydrate_dependencies: false,
                        hydrate_rust_cache: false,
                        ..Default::default()
                    },
                    tools,
                    &[],
                    None,
                    Duration::from_secs(5),
                )
            });
            assert!(timings.span("admit.gate_toolchains").is_some());
            assert_eq!(
                timings
                    .span("admit.gate_toolchains.lab_path_lookup")
                    .is_some(),
                !lookup_names.is_empty()
            );
            serve.join().unwrap();
            assert!(
                daemon.try_recv().unwrap().is_none(),
                "unexpected daemon request"
            );
            assert_eq!(transport.jobs.load(Ordering::Relaxed), jobs);
            result
        })
    })
}

fn executable(command: &str) -> AgentTaskGateToolchainRequirement {
    AgentTaskGateToolchainRequirement {
        command: command.into(),
        resolve_only: true,
        probe_arguments: vec![],
    }
}

#[test]
fn bare_executables_are_confirmed_without_a_gate_job() {
    check_preflight(
        &[executable("sh"), executable("git")],
        false,
        &["sh", "git"],
        0,
        false,
    )
    .unwrap();
}

#[test]
fn a_component_with_an_installed_extension_uses_the_quick_lookup() {
    check_preflight(&[executable("sh")], false, &["sh"], 0, true).unwrap();
}

#[test]
fn a_missing_executable_falls_back_to_the_full_preflight() {
    let error = check_preflight(
        &[executable("sh"), executable(MISSING)],
        false,
        &["sh", MISSING],
        1,
        false,
    )
    .expect_err("full preflight must refuse a missing executable");
    assert_eq!(error.code, homeboy_core::ErrorCode::GateRuntimeUnavailable);
    let action = format!("Install `{MISSING}` on runner `{RUNNER}` and expose it on the gate PATH, or select a runner that provides it, then retry Cook.");
    assert_eq!(error.details["next_action"], action);
    assert_eq!(error.message, format!("gate `{MISSING}` requires unavailable executable `{MISSING}` on runner `{RUNNER}`. {action}"));
}

#[test]
fn an_older_runner_falls_back_to_the_full_preflight() {
    check_preflight(&[executable("sh")], true, &["sh"], 1, false).unwrap();
}

#[test]
fn command_probes_keep_the_full_preflight() {
    check_preflight(
        &[AgentTaskGateToolchainRequirement {
            command: "sh".into(),
            resolve_only: false,
            probe_arguments: vec!["-c".into(), "exit 0".into()],
        }],
        false,
        &[],
        1,
        false,
    )
    .unwrap();
}
