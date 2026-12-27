//! A service-managed daemon recovers the jobs of another daemon scope on the
//! same store only once that scope's daemon is proven gone (#20974).
//!
//! The proof reads the Linux process table, so these run only there.
use super::*;
use crate::daemon::*;
use crate::paths;
use crate::test_support::EnvVarGuard;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};

fn wait(condition: &dyn Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn store_of(state_dir: &Path, lease: &str) -> JobStore {
    JobStore::open_without_reconciliation(paths::observation_db().unwrap())
        .unwrap()
        .with_daemon_scope(daemon_scope_for_state_path(&state_dir.join("state.json")))
        .with_daemon_lease(lease.to_string())
}

/// A state directory whose daemon stopped and released its owner lock.
fn stopped_scope(home: &Path, name: &str) -> std::path::PathBuf {
    let dir = home.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(DAEMON_OWNER_LOCK_FILE), "").unwrap();
    dir
}

/// Serve the current `HOMEBOY_DAEMON_STATE_DIR` until the flag is set.
fn serve_here(
    manager: Option<DaemonServiceManager>,
) -> (Arc<AtomicBool>, std::thread::JoinHandle<Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let owner = acquire_daemon_owner_lock().unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let flag = shutdown.clone();
    let server = std::thread::spawn(move || {
        serve::serve_locked(
            listener,
            UnsupportedAnalysisJobRunner,
            owner,
            None,
            Some(flag),
            manager,
        )
        .map(|_| ())
    });
    (shutdown, server)
}

#[test]
fn client_reaches_the_managed_daemon_in_another_state_directory() {
    with_isolated_home(|home| {
        let dir = home.path().join("service-daemon");
        std::fs::create_dir(&dir).unwrap();
        let peer_inventory = || {
            // The test daemon is a thread, not a process in a systemd cgroup.
            vec![store_peers::StorePeer {
                pid: std::process::id(),
                service: Some("homeboy-runner.service".to_string()),
                state_dirs: vec![dir.clone()],
            }]
        };
        {
            let _default_dir = EnvVarGuard::unset(paths::DAEMON_STATE_DIR_ENV);
            assert!(control::resolve_client_peer(peer_inventory)
                .unwrap()
                .is_none());
        }
        let service_dir = EnvVarGuard::set(paths::DAEMON_STATE_DIR_ENV, &dir);
        assert!(
            control::resolve_client_peer(|| panic!("explicit scope must skip inventory"))
                .unwrap()
                .is_none()
        );
        let state_path = dir.join("state.json");
        let (stop, server) = serve_here(Some(DaemonServiceManager::Systemd));
        wait(&|| read_status_for_state_path(state_path.clone()).is_ok_and(|s| s.admits_work()));
        // The lease is published before startup recovery. Wait for a response
        // before clearing the fixture's environment for the client call.
        LocalControllerJobClient::connect_existing_job("readiness")
            .unwrap()
            .workflow_list()
            .unwrap();

        let result = {
            let _default_dir = EnvVarGuard::unset(paths::DAEMON_STATE_DIR_ENV);
            // Inject only the inventory; lease validation and HTTP are real.
            let client = LocalControllerJobClient::connect_with_inventory(peer_inventory);
            let default_path = paths::daemon_state_file().unwrap();
            let default_unused = !default_path.exists()
                && !default_path.with_file_name(DAEMON_OWNER_LOCK_FILE).exists();
            client.and_then(|client| {
                client.workflow_list()?;
                Ok((client.state_path, default_unused))
            })
        };

        stop.store(true, Ordering::Release);
        server.join().unwrap().unwrap();
        drop(service_dir);
        let (connected_path, default_unused) = result.unwrap();
        assert_eq!(connected_path, state_path);
        assert!(
            default_unused,
            "the client must not spawn in its default scope"
        );
    });
}

/// Daemon A stops mid-workflow. The managed daemon B, in another state
/// directory, finishes the workflow without running the first step again.
#[test]
fn a_managed_daemon_resumes_a_dead_foreign_scopes_workflow() {
    with_isolated_home(|home| {
        let (runs, release) = (home.path().join("runs"), home.path().join("release"));
        let request = request(
            json!({
                "schema": "homeboy/workflow/v1", "id": "dead-scope",
                "steps": [
                    {"id": "a", "exec": sh(&format!(
                        "echo a >> {}; n=0; while [ ! -f {} ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done",
                        runs.display(), release.display()))},
                    {"id": "b", "needs": ["a"], "exec": sh(&format!("echo b >> {}", runs.display()))}
                ]
            }),
            home.path(),
        );
        let dir_a = home.path().join("daemon-a");
        std::fs::create_dir_all(&dir_a).unwrap();
        let env_a = EnvVarGuard::set(paths::DAEMON_STATE_DIR_ENV, &dir_a);
        let a = store_of(&dir_a, "reader");
        let job_id = admit(&a, &request);
        let (stop, server) = serve_here(None);
        wait(&|| runs.exists());
        stop.store(true, Ordering::Release);
        server.join().unwrap().unwrap();
        // A real process exit ends A's runtime; as a thread it yields at the
        // step boundary instead, without scheduling the next step.
        std::fs::write(&release, "go").unwrap();
        let runtime = controller_job_runtime_key(&a, job_id);
        wait(&|| {
            !controller_job_runtimes()
                .lock()
                .unwrap()
                .contains_key(&runtime)
        });
        let reader = || store_of(&dir_a, "reader").get(job_id).unwrap();
        assert!(!reader().status.is_terminal());
        drop(env_a);

        let dir_b = home.path().join("daemon-b");
        std::fs::create_dir_all(&dir_b).unwrap();
        let _env_b = EnvVarGuard::set(paths::DAEMON_STATE_DIR_ENV, &dir_b);
        let (stop, server) = serve_here(Some(DaemonServiceManager::Systemd));
        wait(&|| reader().status.is_terminal());
        assert_eq!(reader().status, JobStatus::Succeeded);
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "a\nb\n");
        stop.store(true, Ordering::Release);
        server.join().unwrap().unwrap();
    });
}

/// The same cancelled workflow is left alone while its scope's daemon is live
/// or unverifiable, and settles as cancelled once the daemon is proven gone.
#[test]
fn only_a_proven_dead_foreign_scope_is_recovered() {
    with_isolated_home(|home| {
        let runs = home.path().join("runs");
        let request = request(
            json!({
                "schema": "homeboy/workflow/v1", "id": "cancelled-scope",
                "steps": [{"id": "a", "exec": sh(&format!("echo a >> {}", runs.display()))}]
            }),
            home.path(),
        );
        let dir_a = stopped_scope(home.path(), "daemon-a");
        let a = store_of(&dir_a, "dead-a");
        let job_id = admit(&a, &request);
        a.claim_controller_execution(job_id, false).unwrap();
        a.request_controller_cancellation(job_id, "operator".to_string())
            .unwrap();
        let b = store_of(&home.path().join("daemon-b"), "live-b");
        let untouched = |why: &str| {
            let row = |store: &JobStore| serde_json::to_value(store.get(job_id).unwrap()).unwrap();
            let before = row(&a);
            scope_adoption::recover_dead_scopes(&b).unwrap();
            let after = store_of(&dir_a, "dead-a");
            assert!(after.foreign_active_scopes().is_empty(), "{why}");
            assert_eq!(row(&after), before, "{why}");
        };

        let lock_file = dir_a.join(DAEMON_OWNER_LOCK_FILE);
        let live = acquire_daemon_owner_lock_at(&dir_a.join("state.json"), Duration::ZERO).unwrap();
        untouched("the owner lock is held");
        drop(live);

        let hidden = dir_a.join("hidden");
        std::fs::rename(&lock_file, &hidden).unwrap();
        untouched("no owner lock file to prove anything by");
        std::fs::rename(&hidden, &lock_file).unwrap();

        let managed = dir_a.join("service-manager-owner");
        std::fs::write(&managed, "systemd").unwrap();
        untouched("its service manager restarts it");
        std::fs::remove_file(&managed).unwrap();

        scope_adoption::recover_dead_scopes(&b).unwrap();
        assert_eq!(wait_terminal(&b, job_id, 30).status, JobStatus::Cancelled);
        assert!(!runs.exists(), "a cancelled workflow starts no step");
    });
}
