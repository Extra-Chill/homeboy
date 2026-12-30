#[cfg(unix)]
use super::{
    run_gate_command_with_timeout, AgentTaskGateEnvironmentPolicy, AgentTaskGateRevealPolicy,
    AgentTaskGateStatus, AgentTaskGateVisibility,
};
#[cfg(unix)]
use homeboy_core::test_support::{HermeticTestContext, TestBinary};
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};
#[cfg(unix)]
#[test]
fn bounded_gate_reaps_background_descendants_before_reader_join() {
    let _home = homeboy_core::test_support::HomeGuard::new();
    let temp = tempfile::tempdir().expect("tempdir");
    let pid_file = temp.path().join("descendant.pid");
    // Publish the pid atomically: `>` creates the file before `echo` writes
    // it, so a cancellation between the two would leave an empty pid file.
    let staged_pid_file = temp.path().join("descendant.pid.tmp");
    // The descendant's `$0` carries a marker unique to this tempdir, so the
    // test can find it in the process table without trusting the pid file.
    let marker = temp.path().join("gate-descendant-marker");
    let report = run_gate_command_with_timeout(
        temp.path(),
        1,
        &format!(
            "sh -c 'trap \"\" TERM; while :; do sleep 1; done' '{marker}' & echo $! > '{staged}'; mv '{staged}' '{published}'; wait",
            marker = marker.display(),
            staged = staged_pid_file.display(),
            published = pid_file.display(),
        ),
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
        temp.path(),
        // Long enough that the shell always forks the descendant and publishes
        // its pid before cancellation; `wait` never returns on its own, so the
        // gate still always times out.
        Duration::from_secs(2),
        &AgentTaskGateEnvironmentPolicy::default(),
        &[],
    )
    .expect("bounded gate report");

    assert_eq!(report.status, AgentTaskGateStatus::Failed);
    assert_eq!(report.exit_code, 124);
    assert!(report.stderr.contains("was cancelled"));
    let descendant_pid = std::fs::read_to_string(&pid_file)
        .expect("descendant pid published before the gate timed out")
        .trim()
        .parse::<libc::pid_t>()
        .expect("numeric descendant pid");
    assert!(
        !homeboy_engine_primitives::command::process_is_running(descendant_pid as u32),
        "bounded gate left descendant {descendant_pid} runnable"
    );
    let processes = Command::new("ps")
        .args(["-A", "-o", "pid=,args="])
        .output()
        .expect("list processes");
    let marker = marker.display().to_string();
    let survivors: Vec<_> = String::from_utf8_lossy(&processes.stdout)
        .lines()
        .filter(|line| line.contains(&marker))
        .map(str::to_string)
        .collect();
    assert!(
        survivors.is_empty(),
        "bounded gate left marked descendants running: {survivors:?}"
    );
}

/// Re-exec target for [`killing_the_gate_controller_reaps_its_background_descendant`].
/// Runs a deterministic gate whose command backgrounds a SIGTERM-ignoring
/// descendant and then blocks on it, standing in for an agent process that
/// is mid-gate (e.g. running `cargo test -p ... --lib`) when it is killed.
/// Only runs under the env var the parent test sets; a bare `cargo test`
/// invocation of the full suite exercises this as a no-op.
#[cfg(unix)]
#[test]
fn gate_process_containment_worker() {
    let Ok(dir) = std::env::var("HOMEBOY_GATE_CONTAINMENT_WORKER_DIR") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let pid_file = dir.join("descendant.pid");
    let pid_temp = dir.join("descendant.pid.tmp");
    let _ = run_gate_command_with_timeout(
        &dir,
        1,
        &format!(
            "sh -c 'trap \"\" TERM; while :; do sleep 1; done' & echo $! > '{tmp}' && mv '{tmp}' '{pid}'; wait",
            tmp = pid_temp.display(),
            pid = pid_file.display(),
        ),
        AgentTaskGateVisibility::Visible,
        AgentTaskGateRevealPolicy::FullEvidence,
        &dir,
        Duration::from_secs(30),
        &AgentTaskGateEnvironmentPolicy::default(),
        &[],
    );
}

/// The #13649 regression: an agent gets killed (operator `kill -9`, OOM,
/// supervisor teardown) while a deterministic gate it launched is still
/// running. Before containment, the gate's `sh -lc` leader and whatever
/// build/test tooling it spawned were reparented to init and kept running
/// — and kept holding the shared cargo build lock — because nothing was
/// left alive to signal them. This drives that exact scenario through a
/// real OS process (not just an in-process drop) so the assertion is that
/// the reported orphan survives or does not, not that a particular type
/// gets constructed.
#[cfg(unix)]
#[test]
fn killing_the_gate_controller_reaps_its_background_descendant() {
    let temp = tempfile::tempdir().expect("tempdir");
    let pid_file = temp.path().join("descendant.pid");
    // The worker is killed on purpose; the parent must own its scratch roots.
    let context = HermeticTestContext::new();
    let mut worker = context
        .command(TestBinary::CurrentTest)
        .args([
            "--exact",
            "agent_task_gate::containment_tests::gate_process_containment_worker",
        ])
        .env(
            "HOMEBOY_GATE_CONTAINMENT_WORKER_DIR",
            temp.path().as_os_str(),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start gate containment worker");

    let start_deadline = Instant::now() + Duration::from_secs(10);
    let descendant_pid = loop {
        if let Ok(contents) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = contents.trim().parse::<libc::pid_t>() {
                break pid;
            }
        }
        assert!(
            Instant::now() < start_deadline,
            "gate containment worker never started its background descendant"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(
        homeboy_engine_primitives::command::process_is_running(descendant_pid as u32),
        "descendant must still be running for this test to prove anything"
    );

    // The kill an operator or OOM issues: it lands on the agent process
    // (here, the worker), not on the gate's descendants. The worker gets
    // no chance to run its own cleanup — that is the entire point.
    worker.kill().expect("kill gate containment worker");
    worker.wait().expect("reap gate containment worker");

    let reaped_deadline = Instant::now() + Duration::from_secs(10);
    while homeboy_engine_primitives::command::process_is_running(descendant_pid as u32) {
        assert!(
            Instant::now() < reaped_deadline,
            "descendant {descendant_pid} survived its controller being killed"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}
