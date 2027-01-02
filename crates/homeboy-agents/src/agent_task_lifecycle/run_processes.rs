//! Best-effort release of env-inheriting, orphaned run processes (not a sweep).
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

#[derive(Clone, Debug)]
struct Process {
    pid: u32,
    parent: u32,
    uid: u32,
    start: String,
    command: String,
    attributed: bool,
}

#[cfg(any(target_os = "linux", test))]
fn environ_matches(bytes: &[u8], run: &str) -> bool {
    let expected = format!("HOMEBOY_RUN_ID={run}");
    bytes
        .split(|b| *b == 0)
        .any(|entry| entry == expected.as_bytes())
}

#[cfg(target_os = "linux")]
fn environ_attributed(pid: u32, run: &str) -> bool {
    std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|bytes| environ_matches(&bytes, run))
}

/// Check for a run marker without spawning `ps`. An unreadable `/proc`
/// means "maybe".
#[cfg(target_os = "linux")]
fn any_attributed(run: &str) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .any(|pid| environ_attributed(pid, run))
}

fn observed(
    row: homeboy_engine_primitives::process_table::ProcessRow,
    run: &str,
) -> Option<Process> {
    #[cfg(target_os = "linux")]
    let attributed = environ_attributed(row.pid, run);
    #[cfg(not(target_os = "linux"))]
    let attributed = row
        .command
        .split_whitespace()
        .any(|entry| entry == format!("HOMEBOY_RUN_ID={run}"));
    #[cfg(target_os = "linux")]
    let (parent, start, uid) = homeboy_engine_primitives::process_table::linux_identity(row.pid)?;
    #[cfg(not(target_os = "linux"))]
    let (parent, start, uid) = (row.parent_pid, row.start, row.uid);
    // nextest's subreaper adopts the detached fixture instead of init.
    #[cfg(test)]
    let parent = if FIXTURE_ORPHAN_PID.get() == Some(row.pid) {
        1
    } else {
        parent
    };
    Some(Process {
        pid: row.pid,
        parent,
        uid,
        start,
        command: row.command,
        attributed,
    })
}

fn inspect(pid: u32, run: &str) -> Option<Process> {
    let row = homeboy_engine_primitives::process_table::snapshot(cfg!(target_os = "macos"))
        .ok()?
        .into_iter()
        .find(|row| row.pid == pid)?;
    observed(row, run)
}

fn snapshot(run: &str) -> HashMap<u32, Process> {
    homeboy_engine_primitives::process_table::snapshot(cfg!(target_os = "macos"))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| observed(row, run))
        .map(|process| (process.pid, process))
        .collect()
}

fn homeboy(command: &str) -> bool {
    let executable = Path::new(command.split_whitespace().next().unwrap_or(""))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    // All subcommands, including Cook and continuation/execution workers.
    executable == "homeboy" || executable.starts_with("homeboy-")
}

fn excluded(process: &Process, uid: u32, protected: &HashSet<u32>) -> bool {
    process.pid <= 1
        || process.uid != uid
        || protected.contains(&process.pid)
        || homeboy(&process.command)
}

// Conservatively release only orphan trees. A live Homeboy ancestor may be
// finalizing (git push/gh pr create), even when it is a sibling of this caller.
// Unknown ancestry fails closed. Live provider/gate trees are left alone too;
// their background leftovers become eligible once reparented to the system root.
fn orphaned(
    process: &Process,
    mut lookup: impl FnMut(u32) -> Option<Process>,
    protected: &HashSet<u32>,
) -> bool {
    let mut parent = process.parent;
    let mut seen = HashSet::from([process.pid]);
    while parent > 1 {
        if !seen.insert(parent) || protected.contains(&parent) {
            return false;
        }
        let Some(ancestor) = lookup(parent) else {
            return false;
        };
        if homeboy(&ancestor.command) {
            return false;
        }
        parent = ancestor.parent;
    }
    true
}

fn same_process(before: &Process, now: &Process) -> bool {
    before.pid == now.pid && before.start == now.start && before.uid == now.uid
}

pub(super) fn daemon_pids() -> HashSet<u32> {
    let mut pids = HashSet::new();
    if let Ok(path) = homeboy_core::paths::daemon_state_file() {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(state) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(pid) = state.get("pid").and_then(|v| v.as_u64()) {
                    if let Ok(pid) = u32::try_from(pid) {
                        pids.insert(pid);
                    }
                }
            }
        }
    }
    pids
}

fn signal(process: &Process, run: &str, uid: u32, protected: &HashSet<u32>, signal: i32) {
    let Some(now) = inspect(process.pid, run) else {
        return;
    };
    let mut protected = protected.clone();
    protected.extend(daemon_pids());
    if same_process(process, &now)
        && now.attributed
        && !excluded(&now, uid, &protected)
        && orphaned(&now, |pid| inspect(pid, run), &protected)
    {
        // Re-check identity and live ancestry before each signal.
        unsafe {
            libc::kill(now.pid as libc::pid_t, signal);
        }
    }
}

#[cfg(test)]
thread_local! {
    static RELEASE_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FIXTURE_ORPHAN_PID: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn release_checks() -> usize {
    RELEASE_CHECKS.get()
}

/// Missing/unreadable process data fails closed; cleanup must not prevent
/// durable terminalization. Only local env-inheriting orphan trees are released.
pub(crate) fn release(run: &str) {
    if run.is_empty() {
        return;
    }
    #[cfg(test)]
    RELEASE_CHECKS.set(RELEASE_CHECKS.get() + 1);
    #[cfg(target_os = "linux")]
    if !any_attributed(run) {
        return;
    }
    let uid = unsafe { libc::geteuid() };
    let all = snapshot(run);
    let mut protected = daemon_pids();
    let mut pid = std::process::id();
    while protected.insert(pid) {
        let Some(process) = all.get(&pid) else {
            return;
        };
        pid = process.parent;
        if pid <= 1 {
            break;
        }
    }
    let processes: Vec<_> = all
        .values()
        .filter(|p| {
            p.attributed
                && !excluded(p, uid, &protected)
                && orphaned(p, |pid| all.get(&pid).cloned(), &protected)
        })
        .collect();
    for process in &processes {
        signal(process, run, uid, &protected, libc::SIGTERM);
    }
    if !processes.is_empty() {
        std::thread::sleep(Duration::from_millis(200));
    }
    for process in &processes {
        signal(process, run, uid, &protected, libc::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Process {
        Process {
            pid: 42,
            parent: 1,
            uid: 1000,
            start: "Wed Nov 5 12:00:00 2026".into(),
            command: "/usr/bin/sleep 30".into(),
            attributed: true,
        }
    }

    #[test]
    fn environment_and_ps_fixtures() {
        assert!(environ_matches(b"X=1\0HOMEBOY_RUN_ID=run\0", "run"));
        assert!(!environ_matches(b"HOMEBOY_RUN_ID=run-extra\0", "run"));
        assert!(!environ_matches(b"X=HOMEBOY_RUN_ID=run\0", "run"));
    }

    /// The cheap check that lets `release` skip the process table must see
    /// every process the full snapshot attributes to the run.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_marked_process_is_found_without_the_process_table() {
        let run = format!("marked-process-{}", uuid::Uuid::new_v4());
        assert!(!any_attributed(&run));
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .env("HOMEBOY_RUN_ID", &run)
            .spawn()
            .unwrap();
        let found = any_attributed(&run);
        let listed = snapshot(&run)
            .get(&child.id())
            .is_some_and(|process| process.attributed);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(found);
        assert!(listed);
    }

    #[test]
    fn exclusions_and_pid_reuse() {
        let process = fixture();
        assert!(!excluded(&process, 1000, &HashSet::new()));
        assert!(excluded(&process, 1001, &HashSet::new()));
        assert!(excluded(&process, 1000, &HashSet::from([42])));
        for command in [
            "/usr/bin/homeboy daemon serve",
            "homeboy supervise",
            "homeboy runner-service",
            "homeboy-abc serve",
            "homeboy cook",
            "homeboy agent-task execution-step",
        ] {
            assert!(homeboy(command));
        }
        assert!(!homeboy("python serve"));
        assert!(!homeboy("gh pr create"));
        assert!(same_process(&process, &process));
        let mut reused = process.clone();
        reused.start = "new start".into();
        assert!(!same_process(&process, &reused));
        reused = process.clone();
        reused.uid = 1001;
        assert!(!same_process(&process, &reused));
    }

    #[test]
    fn sibling_continuation_worker_and_finalization_children_are_protected() {
        let mut worker = fixture();
        worker.command = "homeboy agent-task terminal-continuation-worker".into();
        let mut git = fixture();
        git.pid = 43;
        git.parent = worker.pid;
        git.command = "git push".into();
        let all = HashMap::from([(worker.pid, worker.clone()), (git.pid, git.clone())]);
        let protected = HashSet::new(); // Neither is this caller or its ancestor.
        assert!(excluded(&worker, 1000, &protected));
        assert!(!orphaned(&git, |pid| all.get(&pid).cloned(), &protected));
        git.command = "gh pr create".into();
        assert!(!orphaned(&git, |pid| all.get(&pid).cloned(), &protected));
        assert!(!orphaned(&git, |_| None, &protected));
        git.parent = 1;
        assert!(orphaned(&git, |_| None, &protected));
        git.parent = worker.pid;
        worker.command = "bash".into();
        assert!(!orphaned(
            &git,
            |_| Some(worker.clone()),
            &HashSet::from([worker.pid])
        ));
    }
}
