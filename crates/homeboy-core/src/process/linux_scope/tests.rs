use super::*;
use crate::process::{scope_cleanup_report, ProcessContainmentCleanupContext, PROCESS_SCOPE_ENV};
use std::cell::RefCell;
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
fn scope_discovery_finds_just_spawned_members_on_first_scan() {
    let scope = uuid::Uuid::new_v4().to_string();
    // Limit the scan to the child so unrelated procfs entries don't give it
    // extra time to finish exec before discovery reads its environment.
    let proc_root = tempfile::tempdir().expect("temp proc root");
    for attempt in 0..128 {
        let child = TestChild(
            Command::new("sleep")
                .arg("30")
                .env(PROCESS_SCOPE_ENV, &scope)
                .spawn()
                .expect("spawn scope member"),
        );
        let pid = child.0.id();
        let slot = proc_root.path().join(pid.to_string());
        symlink(format!("/proc/{pid}"), &slot).expect("point slot at scope member");
        let mut evidence = ScopeEvidence::default();
        let targets =
            discover_scope_in(proc_root.path(), &scope, &mut evidence).expect("discover member");
        assert_eq!(targets.pids(), [pid], "spawn {attempt}");
        fs::remove_file(&slot).expect("remove member slot");
    }
}

fn fake_stat(state: &str, flags: u32, start_code: u64, env: u64) -> Vec<u8> {
    let mut fields = vec!["0".to_string(); 49];
    fields[0] = state.to_string(); // Field 3.
    fields[6] = flags.to_string(); // Field 9.
    fields[23] = start_code.to_string(); // Field 26.
    fields[47] = env.to_string(); // Field 50.
    fields[48] = env.to_string(); // Field 51 (equal for an empty environment).
    format!("1 (a name ) with spaces) {}", fields.join(" ")).into_bytes()
}

fn fake_proc(pids: &[u32]) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("temp proc root");
    for pid in pids {
        fs::create_dir(root.path().join(pid.to_string())).expect("create process directory");
    }
    root
}

#[test]
fn scope_discovery_retries_after_scanning_other_entries() {
    let root = fake_proc(&[1, 2]);
    let reads = RefCell::new(Vec::new());
    let mut evidence = ScopeEvidence::default();
    let targets = discover_scope_with(
        root.path(),
        "test",
        &mut evidence,
        |target, name| {
            if name == c"stat" {
                return Ok(fake_stat("S", 0, 0, 0));
            }
            let mut reads = reads.borrow_mut();
            let seen = reads.contains(&target.pid);
            reads.push(target.pid);
            if target.pid == 1 && seen {
                Ok(format!("{PROCESS_SCOPE_ENV}=test\0").into_bytes())
            } else if target.pid == 2 {
                Ok(b"OTHER=value\0".to_vec())
            } else {
                Ok(Vec::new())
            }
        },
        Duration::from_secs(1),
    )
    .expect("discover scope");
    assert_eq!(targets.pids(), [1]);
    let reads = reads.into_inner();
    assert!(reads == [1, 2, 1] || reads == [2, 1, 1], "{reads:?}");
    assert!(evidence.marker_observed);
    assert_eq!(evidence.unreadable_environments, 0);
}

#[test]
fn scope_discovery_resolves_empty_reads_without_wait_when_not_mid_exec() {
    // A zero wait budget makes accidental deferral show up as unreadable,
    // without relying on wall-clock timing.
    for (stat, marker_on_reread, expected_reads) in [
        (Ok(fake_stat("S", 0, 1, 123)), false, 2),
        (Ok(fake_stat("S", 0, 1, 123)), true, 2),
        (Ok(fake_stat("Z", 0, 0, 0)), false, 1),
        (Ok(fake_stat("S", 0x0020_0000, 0, 0)), false, 1),
        (Err(libc::ESRCH), false, 1),
    ] {
        let root = fake_proc(&[1]);
        let reads = std::cell::Cell::new(0);
        let mut evidence = ScopeEvidence::default();
        let targets = discover_scope_with(
            root.path(),
            "test",
            &mut evidence,
            |_, name| {
                if name == c"stat" {
                    return stat.clone().map_err(io::Error::from_raw_os_error);
                }
                reads.set(reads.get() + 1);
                Ok(if marker_on_reread && reads.get() == 2 {
                    format!("{PROCESS_SCOPE_ENV}=test\0").into_bytes()
                } else {
                    Vec::new()
                })
            },
            Duration::ZERO,
        )
        .expect("discover scope");
        assert_eq!(reads.get(), expected_reads);
        let expected_pids: &[u32] = if marker_on_reread { &[1] } else { &[] };
        assert_eq!(targets.pids(), expected_pids);
        assert_eq!(evidence.marker_observed, marker_on_reread);
        assert_eq!(evidence.unreadable_environments, 0);
    }
}

#[test]
fn scope_discovery_defers_children_still_using_our_memory() {
    extern "C" fn wait_for_signal(_: *mut libc::c_void) -> libc::c_int {
        loop {
            // SAFETY: pause takes no arguments and only waits for a signal.
            unsafe { libc::pause() };
        }
    }
    let mut stack = vec![0_u128; 4096];
    // SAFETY: the stack outlives the child, which only waits and is killed and
    // reaped below. CLONE_VM without exec holds it in the pre-exec state.
    let pid = unsafe {
        libc::clone(
            wait_for_signal,
            stack.as_mut_ptr_range().end.cast(),
            libc::CLONE_VM | libc::SIGCHLD,
            std::ptr::null_mut(),
        )
    };
    assert!(pid > 0, "{}", io::Error::last_os_error());
    let proc_root = tempfile::tempdir().expect("temp proc root");
    symlink(
        format!("/proc/{pid}"),
        proc_root.path().join(pid.to_string()),
    )
    .expect("point slot at child");
    let mut evidence = ScopeEvidence::default();
    let targets = discover_scope_with(
        proc_root.path(),
        "test",
        &mut evidence,
        ScopeTarget::read_metadata_file,
        Duration::ZERO,
    );
    // SAFETY: pid is our unreaped child.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
    assert!(targets.expect("discover scope").is_empty());
    assert_eq!(evidence.unreadable_environments, 1);

    let executed = TestChild(Command::new("sleep").arg("30").spawn().expect("spawn"));
    std::thread::sleep(Duration::from_millis(50));
    assert!(!shares_our_memory(executed.0.id()));
    assert!(!shares_our_memory(std::process::id()));
}

#[test]
fn scope_discovery_counts_expired_exec_candidates_as_unreadable() {
    let root = fake_proc(&[1, 2]);
    let mut evidence = ScopeEvidence::default();
    let targets = discover_scope_with(
        root.path(),
        "test",
        &mut evidence,
        |target, name| {
            Ok(if name == c"stat" {
                // Exec first has no environment range, then an empty one.
                let env = if target.pid == 1 { 0 } else { 123 };
                fake_stat("S", 0, 0, env)
            } else {
                Vec::new()
            })
        },
        Duration::ZERO,
    )
    .expect("discover scope");
    assert!(targets.is_empty());
    assert!(!evidence.marker_observed);
    assert_eq!(evidence.unreadable_environments, 2);
    assert!(
        !scope_cleanup_report(
            &evidence,
            &targets.pids(),
            false,
            ProcessContainmentCleanupContext::LeaderMayBeRunning,
        )
        .complete
    );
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
