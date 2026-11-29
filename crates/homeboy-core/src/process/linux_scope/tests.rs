use super::*;
use crate::process::{scope_cleanup_report, ProcessContainmentCleanupContext, PROCESS_SCOPE_ENV};
use std::os::unix::fs::symlink;
use std::process::{Child, Command, Stdio};

struct TestChild(Child);

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn scope_signal_refuses_reused_pid_without_claiming_replacement() {
    let scope = uuid::Uuid::new_v4().to_string();
    let mut original = TestChild(
        Command::new("sleep")
            .arg("30")
            .env(PROCESS_SCOPE_ENV, &scope)
            .spawn()
            .expect("spawn scope member"),
    );
    let mut replacement = TestChild(
        Command::new("cat")
            .stdin(Stdio::piped())
            .env_remove(PROCESS_SCOPE_ENV)
            .spawn()
            .expect("spawn unrelated replacement"),
    );
    // Simulate reuse of the numeric directory entry, but use real procfs
    // descriptors and kernel signaling. No PID wraparound or timing race.
    let proc_root = tempfile::tempdir().expect("temp proc root");
    let pid = original.0.id();
    let slot = proc_root.path().join(pid.to_string());
    symlink(format!("/proc/{pid}"), &slot).expect("point slot at scope member");
    let mut evidence = ScopeEvidence::default();
    let targets =
        discover_scope_in(proc_root.path(), &scope, &mut evidence).expect("discover member");
    assert_eq!(targets.pids(), [pid]);

    original.0.kill().expect("target exits before signal");
    original.0.wait().expect("reap target");
    fs::remove_file(&slot).expect("remove old slot");
    symlink(format!("/proc/{}", replacement.0.id()), &slot).expect("reuse slot");

    targets
        .signal(libc::SIGKILL, &mut evidence)
        .expect("refuse stale signal");
    let survivors =
        discover_scope_in(proc_root.path(), &scope, &mut evidence).expect("rescan scope");
    assert!(
        survivors.is_empty(),
        "replacement must not be considered run-owned"
    );
    let report = scope_cleanup_report(
        &evidence,
        &survivors.pids(),
        true,
        ProcessContainmentCleanupContext::LeaderMayBeRunning,
    );
    assert!(report.complete);
    assert!(report.detail.is_none());
    assert!(report
        .warning
        .expect("reuse evidence")
        .contains(&format!("refused to signal reused pids: {pid}")));
    // Closing the pipe lets the unrelated child exit normally. This also
    // detects a wrongly queued SIGKILL without racing a liveness poll.
    drop(replacement.0.stdin.take());
    assert!(replacement.0.wait().expect("reap replacement").success());
}

#[test]
fn scope_discovery_ignores_environments_owned_by_other_users() {
    for (errno, same_owner, unreadable) in [
        (libc::ENOENT, true, false),
        (libc::ESRCH, true, false),
        (libc::EACCES, false, false),
        (libc::EACCES, true, true),
        (libc::EIO, false, true),
    ] {
        assert_eq!(
            metadata_unreadable(&io::Error::from_raw_os_error(errno), || same_owner),
            unreadable,
            "errno={errno} same_owner={same_owner}"
        );
    }
}
