//! Daemon lifecycle chaos suite (#15553, slice #15555).
//!
//! Each case replays a real incident against the real binary in a hermetic
//! HOME. A case passes only if Homeboy converges on its own: no hand-edited
//! state files and no signals beyond the scenario's own fault.
//!
//! | # | Incident | Where it is covered |
//! |---|----------|---------------------|
//! | 1 | SIGKILL mid checkpointed in-daemon job resumes (#15420) | in-process: `checkpointed_in_daemon_staging_dispatch_is_preserved_for_resume_after_dead_lease` |
//! | 2 | SIGKILL mid uncheckpointed job records a startup failure | in-process: `uncheckpointed_in_daemon_staging_dispatch_fails_at_startup` |
//! | 3 | Binary replaced under an idle daemon converges (#15403) | `replaced_binary_under_an_idle_daemon_converges` |
//! | 4 | Binary replaced under a busy daemon re-adopts its Cook | `binary_replacement_readopts_in_flight_workflow_cook` |
//! | 5 | Foreground `daemon serve`: SIGTERM and stop-by-lease (#15436) | `daemon_serve_lifecycle.rs` |
//! | 6 | Accepted stop with a helper mid-pass exits in bound (#15443) | in-process: `helper_drain_tests` |
//! | 7 | Restart in place over a dead admission owner (#15456) | `restart_in_place_takes_admission_from_a_dead_generation` |
//! | 8 | Dead remote generation with a stale job reconciles (#15556, #17429) | in-process: `connection_dead_lease_attestation` tests (`runner reconcile --attest-absent`) |
//! | 9 | Host-service teardown (whole process group SIGKILL) recovers | `whole_daemon_process_group_killed_recovers_without_edits` |
//! | 10 | Stop and restart in place mid-workflow, twice; exec and Cook children resume (#15936, #17440) | `stop_and_restart_in_place_resumes_in_flight_work_every_time` and `stop_and_restart_in_place_readopts_in_flight_workflow_cook` |
//! | 11 | Cook intent committed, daemon SIGKILL before delivery (#15804) | `execution_step_chaos::committed_execution_intent_survives_daemon_sigkill_before_delivery` (fixture binary target) |
//! | 12 | Cook execution-step child SIGKILL before publication; one recovery | `execution_step_chaos::killed_execution_step_child_recovers_once` |
//! | 13 | Daemon process-group SIGKILL with Cook step held; adopt once | `execution_step_chaos::execution_step_survives_daemon_process_group_sigkill` |
//! | 14 | Daemon stop/start with Cook step held; resume once | `execution_step_chaos::execution_step_survives_daemon_stop_start` |
//! | 15 | Host reboot kills the daemon; `workflow status` reads without starting one (#20091) | `workflow_status_after_a_killed_daemon_reads_without_starting_one` |
//! | 16 | Binary replaced under a chain that never goes idle (#20827) | `binary_replacement_under_a_self_admitting_workflow_chain` |
//! | 17 | Daemon stopped, or killed, between starting a step's child and recording it (#21071) | `stop_mid_step_spawn_hands_over_the_child` and `kill_mid_step_spawn_never_spawns_again` |
//! | 18 | Serving path wedged with the process alive; the self-health watchdog ends it (#21072) | `wedged_serving_path_ends_the_daemon` |

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn workflow_show_renders_live_fanout_progress_and_links_large_inputs() {
    use serde_json::{json, Value};

    let home = tempfile::tempdir().expect("home");
    let bin = homeboy_bin();
    let mut reaper = Reaper::default();
    start_on_demand(&bin, home.path(), &mut reaper);

    let large_input = "payload".repeat(2048);
    let file = home.path().join("progress.json");
    let held_pid = home.path().join("held.pid");
    std::fs::write(
        &file,
        json!({
            "schema": "homeboy/workflow/v1",
            "id": "progress",
            "inputs": {"large": {"default": large_input}},
            "steps": [
                {"id": "prepare", "exec": {"program": "true"}},
                {"id": "fanout", "needs": ["prepare"], "always": true,
                 "foreach": ["done", "done", "failed", "hold", "pending", "pending"],
                 "max_parallel": 1, "exec": {"program": "sh", "args": ["-c",
                    "case \"$1\" in failed) exit 1;; hold) echo $$ > \"$2\"; exec sleep 120;; esac",
                    "fanout", "{{item}}", held_pid.to_str().unwrap()
                 ]}},
                {"id": "finish", "needs": ["fanout"], "exec": {"program": "true"}}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let admitted = json_output(
        &bin,
        home.path(),
        &["workflow", "run", file.to_str().unwrap()],
    );
    let instance = admitted["data"]["instance"].as_str().expect("instance id");
    let show = |flags: &[&str]| {
        let output = homeboy_at(&bin, home.path())
            .args(["runs", "show", instance])
            .args(flags)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };

    let deadline = Instant::now() + Duration::from_secs(60);
    let snapshot = loop {
        let stdout = show(&[]);
        let snapshot: Value = serde_json::from_str(&stdout).unwrap();
        let active = &snapshot["data"]["steps"]["fanout"]["items"][3];
        if active["phase"] == "running"
            && active["job"]["job_id"].is_string()
            && std::fs::read_to_string(&held_pid).is_ok_and(|pid| pid.ends_with('\n'))
        {
            assert!(!stdout.contains(&large_input));
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "fanout did not reach its held item: {snapshot}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let steps = &snapshot["data"]["steps"];
    for (step, status) in [
        ("prepare", "succeeded"),
        ("fanout", "running"),
        ("finish", "pending"),
    ] {
        assert_eq!(steps[step]["status"], status);
        assert!(steps[step].get("phase").is_none());
    }
    let child_id = steps["fanout"]["items"][3]["job"]["job_id"]
        .as_str()
        .unwrap();
    let human = show(&["--human"]);
    assert!(
        human.starts_with(&format!("{instance}  running  iteration 1\n")),
        "{human}"
    );
    for (step, status) in [("prepare", "succeeded"), ("fanout", "running")] {
        let elapsed = human
            .lines()
            .find_map(|line| {
                line.trim_start()
                    .strip_prefix(&format!("{step}  {status}  "))
            })
            .and_then(|line| line.split_whitespace().next())
            .and_then(|elapsed| elapsed.strip_suffix('s'));
        assert!(
            elapsed.is_some_and(|seconds| seconds.parse::<f64>().is_ok()),
            "{human}"
        );
    }
    assert!(
        human.contains(&format!(
            "3/6 items, 2 done, 1 failed  children: {child_id}"
        )),
        "{human}"
    );
    assert!(human.contains("finish  pending  —"), "{human}");

    assert_eq!(snapshot["data"]["inputs"]["pointer"], "/inputs");
    let selection = show(&["-q", "$.inputs.large", "--format", "json"]);
    let selected: Value = serde_json::from_str(&selection).unwrap();
    assert_eq!(
        selected["data"]["payload"]["fields"][0]["value"],
        large_input
    );
    let cancelled = json_output(&bin, home.path(), &["workflow", "cancel", instance]);
    assert_eq!(cancelled["success"], true, "{cancelled}");
    // The daemon ends the held step. Killing the daemon first would leave the
    // step's process running after this test.
    let held: i64 = std::fs::read_to_string(&held_pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let settled = json_output(&bin, home.path(), &["runs", "show", instance]);
        if settled["data"]["status"] == "cancelled" && !pid_alive(held) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cancelling must end held process {held}: {settled}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn homeboy_bin() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_BIN_EXE_homeboy").expect("CARGO_BIN_EXE_homeboy"))
}

fn homeboy_at(bin: &Path, home: &Path) -> Command {
    let mut command = Command::new(bin);
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOMEBOY_NO_UPDATE_CHECK", "1");
    command
}

fn json_output(bin: &Path, home: &Path, args: &[&str]) -> serde_json::Value {
    let output_path = home.join(format!("chaos-{}.json", uuid::Uuid::new_v4()));
    let _ = homeboy_at(bin, home)
        .args(args)
        .arg("--output")
        .arg(&output_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let value = std::fs::read(&output_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(serde_json::Value::Null);
    let _ = std::fs::remove_file(&output_path);
    value
}

fn status(bin: &Path, home: &Path) -> serde_json::Value {
    json_output(bin, home, &["daemon", "status"])
}

fn pid_alive(pid: i64) -> bool {
    // The test binary is a child subreaper, so killed daemons linger as
    // zombies until it reaps them. The production probe reads those as exited.
    pid > 0 && homeboy_engine_primitives::command::process_is_running(pid as u32)
}

/// Wait until `predicate` holds for the daemon status, or panic with the last
/// status seen.
fn wait_status(
    bin: &Path,
    home: &Path,
    bound: Duration,
    what: &str,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + bound;
    loop {
        let current = status(bin, home);
        if predicate(&current["data"]) {
            return current;
        }
        assert!(Instant::now() < deadline, "{what}; last status: {current}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn serving_and_admitting(data: &serde_json::Value) -> bool {
    data["running"] == true && data["admits_work"] == true && data["fresh"] == true
}

/// Kills every daemon process a test started, even when an assertion fails.
#[derive(Default)]
struct Reaper {
    pids: Vec<i64>,
    children: Vec<Child>,
}

impl Reaper {
    fn track(&mut self, pid: i64) {
        if pid > 0 {
            self.pids.push(pid);
        }
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        for pid in &self.pids {
            // SAFETY: best-effort cleanup of processes this test spawned.
            unsafe {
                libc::kill(*pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

/// Reap these exact PIDs if this process is their (sub)reaper. Never waits on
/// arbitrary children: other tests in the same process own theirs.
fn reap_exact(pids: &[i64]) {
    let deadline = Instant::now() + Duration::from_secs(5);
    for pid in pids.iter().copied().filter(|pid| *pid > 1) {
        loop {
            let mut status = 0;
            // SAFETY: waitpid on a specific PID; ECHILD when not our child.
            let reaped = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
            if reaped != 0 || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn daemon_pid(data: &serde_json::Value) -> i64 {
    data["daemon"]["pid"].as_i64().unwrap_or_default()
}

/// Copy a binary this test will run. A child does the writing: a write handle
/// in this process could be inherited by another test's concurrent fork, and
/// running the copy would then fail with "Text file busy".
fn copy_executable(source: &Path, target: &Path) {
    let copied = Command::new("cp").arg(source).arg(target).status();
    assert!(copied.expect("run cp").success(), "copy to {target:?}");
}

fn start_on_demand(bin: &Path, home: &Path, reaper: &mut Reaper) -> serde_json::Value {
    let started = homeboy_at(bin, home)
        .args(["daemon", "ensure-running"])
        .output()
        .expect("daemon ensure-running");
    // Keep the refusal evidence: a bare "daemon ensure-running failed" left the CI
    // failure in #15756 undiagnosable.
    assert!(
        started.status.success(),
        "daemon ensure-running failed: stdout={} stderr={}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
    let current = wait_status(
        bin,
        home,
        Duration::from_secs(60),
        "daemon ensure-running",
        serving_and_admitting,
    );
    reaper.track(daemon_pid(&current["data"]));
    current
}

/// Case 3 (#15403, #15427): an upgrade replaces the binary under an idle
/// daemon. The daemon must notice and stop itself; it may not keep serving the
/// deleted image until someone kills it.
#[cfg(target_os = "linux")]
#[test]
fn replaced_binary_under_an_idle_daemon_converges() {
    let home = tempfile::tempdir().expect("home");
    let bin_dir = tempfile::tempdir().expect("bin dir");
    let installed = bin_dir.path().join("homeboy");
    copy_executable(homeboy_bin().as_ref(), &installed);
    let mut reaper = Reaper::default();

    let current = start_on_demand(&installed, home.path(), &mut reaper);
    let old_pid = daemon_pid(&current["data"]);
    assert!(pid_alive(old_pid));

    // Installers stage a new file and rename it over the path.
    let staged = bin_dir.path().join(".homeboy.new");
    copy_executable(homeboy_bin().as_ref(), &staged);
    std::fs::rename(&staged, &installed).expect("replace binary");

    // The lifetime monitor notices the swap without waiting for idle.
    let deadline = Instant::now() + Duration::from_secs(15);
    while pid_alive(old_pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(
        !pid_alive(old_pid),
        "daemon kept serving a replaced binary for 15s"
    );

    // The next command gets a daemon on the installed binary.
    start_on_demand(&installed, home.path(), &mut reaper);
    let _ = homeboy_at(&installed, home.path())
        .args(["daemon", "stop"])
        .status();
}

/// Case 7 (#15456, #15460): a daemon restarted in place (service manager after
/// a crash) must take admission from the dead daemon instead of leaving every
/// status probe following the dead lease. Since #15936 there is one in-place
/// daemon per state dir, so status reporting the new pid admitting under a new
/// lease is the whole invariant.
#[cfg(unix)]
#[test]
fn restart_in_place_takes_admission_from_a_dead_generation() {
    let home = tempfile::tempdir().expect("home");
    let bin = homeboy_bin();
    let mut reaper = Reaper::default();

    let serve = |reaper: &mut Reaper| {
        let child = homeboy_at(&bin, home.path())
            .args(["daemon", "serve", "--addr", "127.0.0.1:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("daemon serve");
        let pid = child.id() as i64;
        reaper.children.push(child);
        pid
    };

    let first_pid = serve(&mut reaper);
    let first = wait_status(
        &bin,
        home.path(),
        Duration::from_secs(60),
        "first serve",
        |data| serving_and_admitting(data) && daemon_pid(data) == first_pid,
    );
    let first_lease = first["data"]["daemon"]["lease_id"]
        .as_str()
        .unwrap()
        .to_string();

    // The crash: no clean stop, no lease release.
    // SAFETY: killing the daemon this test spawned.
    unsafe {
        libc::kill(first_pid as libc::pid_t, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while pid_alive(first_pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }

    // The supervisor restarts it in place.
    let second_pid = serve(&mut reaper);
    let second = wait_status(
        &bin,
        home.path(),
        Duration::from_secs(60),
        "restarted daemon must admit work without manual registry edits",
        |data| serving_and_admitting(data) && daemon_pid(data) == second_pid,
    );
    let second_lease = second["data"]["daemon"]["lease_id"].as_str().unwrap();
    assert_ne!(
        second_lease, first_lease,
        "the restarted daemon must admit work under its own lease"
    );
}

/// Case 9 (wp-coding-agents#659): the host service is stopped with
/// `KillMode=control-group`, so the daemon's whole process group dies with
/// SIGKILL. The next recovery must converge without hand-edited state.
#[cfg(unix)]
#[test]
fn whole_daemon_process_group_killed_recovers_without_edits() {
    let home = tempfile::tempdir().expect("home");
    let bin = homeboy_bin();
    let mut reaper = Reaper::default();

    let current = start_on_demand(&bin, home.path(), &mut reaper);
    let pid = daemon_pid(&current["data"]);
    // SAFETY: getpgid/kill on the daemon this test started.
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    assert!(
        pgid > 1 && pgid != unsafe { libc::getpgrp() },
        "isolated daemon group: {pgid}"
    );
    assert_eq!(unsafe { libc::kill(-pgid, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(60);
    while pid_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "waiting for daemon {pid} (pgid {pgid}) to exit after SIGKILL; observed: {:?}",
            std::fs::read_to_string(format!("/proc/{pid}/status"))
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    // In production the init system reaps the killed processes at once. The
    // test binary can be their subreaper (nextest runs each test as its own
    // process), so reap exactly what was killed; otherwise the zombie PIDs
    // still read as live to the liveness assertion below.
    reap_exact(&[pid]);
    assert!(
        !pid_alive(pid),
        "daemon {pid} (pgid {pgid}) survived group SIGKILL: {}",
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("State") || line.starts_with("PPid"))
            .collect::<Vec<_>>()
            .join(" ")
    );

    // A dead leader is not proof that the kernel has released every copy of
    // the owner lock. Recovery correctly refuses to start while it is held.
    wait_status(
        &bin,
        home.path(),
        Duration::from_secs(60),
        "owner lock released after group SIGKILL",
        |data| data["owner_lock"]["state"] == "free",
    );

    let recovered = homeboy_at(&bin, home.path())
        .args(["daemon", "recover", "--yes"])
        .output()
        .expect("daemon recover");
    assert!(
        recovered.status.success(),
        "recover must converge a killed idle daemon: {}",
        String::from_utf8_lossy(&recovered.stdout)
    );
    let after = wait_status(
        &bin,
        home.path(),
        Duration::from_secs(60),
        "a fresh daemon after recovery",
        serving_and_admitting,
    );
    reaper.track(daemon_pid(&after["data"]));
    assert_ne!(
        after["data"]["daemon"]["lease_id"], current["data"]["daemon"]["lease_id"],
        "recovered daemon must publish a new lease"
    );
    let _ = homeboy_at(&bin, home.path())
        .args(["daemon", "stop"])
        .status();
}

/// Case 15 (#20091): the host reboots, so the daemon dies without a stop and
/// leaves its lease behind. `workflow status` answers from the instance's
/// durable projection within a bound, and reading it never starts or restarts
/// a daemon.
#[cfg(unix)]
#[test]
fn workflow_status_after_a_killed_daemon_reads_without_starting_one() {
    let home = tempfile::tempdir().expect("home");
    let bin = homeboy_bin();
    let mut reaper = Reaper::default();
    let current = start_on_demand(&bin, home.path(), &mut reaper);

    let definition = home.path().join("reboot-proof.json");
    std::fs::write(
        &definition,
        serde_json::to_vec(&serde_json::json!({
            "schema": "homeboy/workflow/v1",
            "id": "reboot-proof",
            "steps": [{"id": "a", "exec": {"program": "true"}}]
        }))
        .unwrap(),
    )
    .unwrap();
    let run = json_output(
        &bin,
        home.path(),
        &["workflow", "run", definition.to_str().unwrap()],
    );
    let instance = run["data"]["instance"]
        .as_str()
        .unwrap_or_else(|| panic!("workflow admitted: {run}"))
        .to_string();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let shown = json_output(&bin, home.path(), &["runs", "show", &instance]);
        if shown["data"]["status"] == "succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "workflow settles: {shown}");
        std::thread::sleep(Duration::from_millis(100));
    }

    let pid = daemon_pid(&current["data"]);
    // SAFETY: kill the daemon process group this test started.
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    assert!(
        pgid > 1 && pgid != unsafe { libc::getpgrp() },
        "pgid {pgid}"
    );
    assert_eq!(unsafe { libc::kill(-pgid, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(60);
    while pid_alive(pid) {
        reap_exact(&[pid]);
        assert!(
            Instant::now() < deadline,
            "daemon {pid} exits after SIGKILL"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let started = Instant::now();
    let viewed = json_output(&bin, home.path(), &["workflow", "status", &instance]);
    let elapsed = started.elapsed();
    let after = status(&bin, home.path());
    reaper.track(daemon_pid(&after["data"]));
    assert_eq!(viewed["success"], true, "workflow status: {viewed}");
    assert_eq!(viewed["data"]["instance"], instance, "{viewed}");
    assert_eq!(viewed["data"]["status"], "succeeded", "{viewed}");
    assert!(
        elapsed < Duration::from_secs(15),
        "workflow status is bounded: {elapsed:?}"
    );
    assert_ne!(
        after["data"]["running"], true,
        "reading workflow status must not start a daemon: {after}"
    );
}

/// Case 10 (#15936): stopping a daemon with work in flight interrupts it
/// instead of refusing, and `ensure-running` restarts it in place. A workflow
/// (an in-daemon driver) and its step children resume after every restart, not
/// just the first, and all of it stays in the one store.
#[cfg(unix)]
#[test]
fn stop_and_restart_in_place_resumes_in_flight_work_every_time() {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;

    let home = tempfile::tempdir().expect("home");
    let bin = homeboy_bin();
    let mut reaper = Reaper::default();
    start_on_demand(&bin, home.path(), &mut reaper);

    // Keep each step held until its restart has completed. Opening both ends
    // here makes release independent of when the shell reaches `read`; dropping
    // these handles on failure also gives the child's read EOF.
    let mut gates = Vec::new();
    let mut steps = Vec::new();
    for id in ["a", "b"] {
        let gate = home.path().join(format!("{id}.fifo"));
        let ready = home.path().join(format!("{id}.ready"));
        let path = std::ffi::CString::new(gate.as_os_str().as_bytes()).unwrap();
        // SAFETY: path is a valid NUL-terminated path in this test's HOME.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        gates.push(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&gate)
                .unwrap(),
        );
        steps.push(serde_json::json!({
            "id": id,
            "needs": if id == "b" { vec!["a"] } else { vec![] },
            "exec": { "program": "sh", "args": [
                "-c", ": > \"$2\"; IFS= read -r token < \"$1\"; echo \"$3\"",
                "restart-proof", gate.to_str().unwrap(), ready.to_str().unwrap(), id
            ] }
        }));
    }
    let definition = home.path().join("restart-proof.json");
    std::fs::write(
        &definition,
        serde_json::to_vec(&serde_json::json!({
            "schema": "homeboy/workflow/v1",
            "id": "restart-proof",
            "steps": steps
        }))
        .unwrap(),
    )
    .unwrap();
    let run = json_output(
        &bin,
        home.path(),
        &["workflow", "run", definition.to_str().unwrap()],
    );
    let instance = run["data"]["instance"]
        .as_str()
        .unwrap_or_else(|| panic!("workflow admitted: {run}"))
        .to_string();

    // Stop mid step a, then mid step b: every stop interrupts, every restart
    // resumes in the same store. `daemon restart` is the same pair in one
    // verb and reports the jobs its replacement re-adopted.
    let wait_step = |id: &str| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let current = json_output(&bin, home.path(), &["runs", "show", &instance]);
            if home.path().join(format!("{id}.ready")).exists()
                && current["data"]["steps"][id]["status"] == "running"
                && current["data"]["steps"][id]["job"]["status"] == "running"
            {
                return current["data"]["steps"][id].clone();
            }
            assert!(Instant::now() < deadline, "step {id} held: {current}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let assert_readopted = |id: &str, before: &serde_json::Value| {
        let after = wait_step(id);
        assert_eq!(after["job"]["job_id"], before["job"]["job_id"]);
        assert_eq!(after["attempt"], 1);
    };
    let first = wait_step("a");
    let restarted = json_output(&bin, home.path(), &["daemon", "restart"]);
    assert_eq!(restarted["success"], true, "daemon restart: {restarted}");
    assert!(
        !restarted["data"]["readopted_job_ids"]
            .as_array()
            .expect("re-adopted jobs")
            .is_empty(),
        "restart mid step re-adopts the running workflow: {restarted}"
    );
    reaper.track(
        restarted["data"]["started"]["pid"]
            .as_i64()
            .unwrap_or_default(),
    );
    assert_readopted("a", &first);
    gates[0].write_all(b"release\n").unwrap();
    let second = wait_step("b");
    {
        // Upgrade uses this exact requested-stop primitive, even while busy.
        let resident = status(&bin, home.path());
        let lease = resident["data"]["daemon"]["lease_id"]
            .as_str()
            .expect("resident exact lease");
        let stopped = json_output(&bin, home.path(), &["daemon", "stop", "--lease-id", lease]);
        assert_eq!(
            stopped["success"], true,
            "stop with work in flight: {stopped}"
        );
        let restarted = json_output(&bin, home.path(), &["daemon", "ensure-running"]);
        assert_eq!(restarted["success"], true, "restart in place: {restarted}");
        reaper.track(restarted["data"]["pid"].as_i64().unwrap_or_default());
    }
    assert_readopted("b", &second);
    gates[1].write_all(b"release\n").unwrap();

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = serde_json::Value::Null;
    while Instant::now() < deadline {
        last = json_output(&bin, home.path(), &["runs", "show", &instance]);
        if last["data"]["status"] == "succeeded" {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(
        last["data"]["status"], "succeeded",
        "workflow must resume after every restart: {last}"
    );

    let mut stores = Vec::new();
    let mut dirs = vec![home.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path
                .file_name()
                .is_some_and(|name| name == homeboy_core::paths::OBSERVATION_DB_FILENAME)
            {
                stores.push(path);
            }
        }
    }
    assert_eq!(
        stores.len(),
        1,
        "restart in place keeps one store: {stores:?}"
    );

    let _ = homeboy_at(&bin, home.path())
        .args(["daemon", "stop"])
        .status();
}

/// Case 10, Cook variant (#17440): the workflow's `cook --wait` observer
/// and its provider must both survive requested stops in place, including
/// result harvesting after the provider subprocess exits (#18179).
#[cfg(unix)]
#[test]
fn stop_and_restart_in_place_readopts_in_flight_workflow_cook() {
    workflow_cook_restart_case(0, false);
    workflow_cook_restart_case(2, false);
}

#[cfg(unix)]
#[test]
fn binary_replacement_readopts_in_flight_workflow_cook() {
    workflow_cook_restart_case(1, true);
}

/// `command`'s environment, run from the installed copy a case can replace.
#[cfg(unix)]
fn at_installed_path(command: &Command, installed: &Path) -> Command {
    let mut at_path = Command::new(installed);
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => at_path.env(key, value),
            None => at_path.env_remove(key),
        };
    }
    at_path
}

/// Installers stage a new file and rename it over the path.
#[cfg(unix)]
fn replace_installed_binary(source: &Path, installed: &Path) {
    let staged = installed.with_extension("new");
    copy_executable(source, &staged);
    std::fs::rename(staged, installed).unwrap();
}

/// The replaced daemon handed its live work over and exited by itself. One that
/// waits for that work is still replaced in the end, because its own shutdown
/// deadline or the stopping client's SIGKILL ends it, and each leaves a record.
#[cfg(unix)]
fn assert_exited_unforced(daemon_dir: &Path) {
    let evidence = std::fs::read_to_string(daemon_dir.join("termination.json")).unwrap();
    assert!(
        !evidence.contains("SIGKILL"),
        "the replaced daemon had to be killed: {evidence}"
    );
    let log = std::fs::read_to_string(daemon_dir.join("daemon.log")).unwrap();
    assert!(
        !log.contains("exiting at the shutdown deadline"),
        "the replaced daemon only exited at its shutdown deadline: {log}"
    );
}

#[cfg(unix)]
fn workflow_cook_restart_case(restarts: usize, swap_binary: bool) {
    use homeboy::agents::agent_task_lifecycle::{AgentTaskLifecycleStore, RunOwnerRole};
    use homeboy_core::test_support::{HermeticTestContext, TestBinary};
    use serde_json::{json, Value};

    let context = HermeticTestContext::new();
    let (_repo_guard, checkout) =
        homeboy_core::test_support::shared_committed_git_repo_fixture("workflow-chaos");
    std::fs::create_dir_all(checkout.join("docs")).unwrap();
    std::fs::write(checkout.join("docs/agent-task-smoke.md"), "before\n").unwrap();
    homeboy_core::test_support::run_git_fixture_command(&checkout, &["add", "."]);
    homeboy_core::test_support::run_git_fixture_command(&checkout, &["commit", "-m", "seed patch"]);
    homeboy_core::test_support::run_git_fixture_command(
        &checkout,
        &["remote", "add", "origin", checkout.to_str().unwrap()],
    );
    let gate = context.root().join("provider.sock");
    let listener = std::os::unix::net::UnixListener::bind(&gate).unwrap();
    listener.set_nonblocking(true).unwrap();
    let ledger = context.root().join("provider-executions");
    let fixture = context.binary_path(TestBinary::HomeboyFixture);
    let installed = context.root().join("homeboy");
    if swap_binary {
        copy_executable(&fixture, &installed);
    }
    let command = || {
        let fixture_command = context.command(TestBinary::HomeboyFixture);
        let mut cmd = if swap_binary {
            at_installed_path(&fixture_command, &installed)
        } else {
            fixture_command
        };
        cmd.env("HOMEBOY_FIXTURE_PROVIDER_RELEASE_SOCKET", &gate)
            .env("HOMEBOY_FIXTURE_PROVIDER_EXECUTIONS_FILE", &ledger)
            .env("HOMEBOY_FIXTURE_PROVIDER_EXITED_PROCESS", "1");
        cmd
    };
    let run = |args: &[&str]| -> Value {
        let output = command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    // Stop the daemon on assertion failure too; dropping the socket releases
    // the held provider if the test cannot send its normal release token.
    struct Cleanup<'a>(&'a HermeticTestContext);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self
                .0
                .command(TestBinary::HomeboyFixture)
                .args(["daemon", "stop"])
                .output();
        }
    }
    let _cleanup = Cleanup(&context);
    run(&[
        "component",
        "create",
        "--local-path",
        checkout.to_str().unwrap(),
    ]);
    run(&[
        "worktree",
        "create",
        "workflow-chaos",
        "--branch",
        "task",
        "--from",
        "HEAD",
    ]);
    let worktree = checkout.parent().unwrap().join("workflow-chaos@task");
    std::fs::write(
        context.config_dir().join("homeboy.json"),
        r#"{"retention":{"reconstructable_artifact_reserve_bytes":0}}"#,
    )
    .unwrap();
    run(&["daemon", "ensure-running"]);
    let definition = context.root().join("cook-workflow.json");
    std::fs::write(&definition, serde_json::to_vec(&json!({
        "schema": "homeboy/workflow/v1", "id": "cook-restart-proof",
        "env": {"public": ["HOMEBOY_FIXTURE_PROVIDER_RELEASE_SOCKET", "HOMEBOY_FIXTURE_PROVIDER_EXECUTIONS_FILE", "HOMEBOY_FIXTURE_PROVIDER_EXITED_PROCESS"]},
        "steps": [{"id": "cook", "cook": {
            "repo": "workflow-chaos", "base": "main", "backend": "fixture", "placement": "local",
            "model": "fixture-model", "prompt": "make the deterministic fixture patch",
            "cwd": worktree, "to-worktree": worktree, "verify": "true",
            "max-attempts": 1, "no-finalize": true
        }}]
    })).unwrap()).unwrap();
    let admitted = run(&["workflow", "run", definition.to_str().unwrap()]);
    let instance = admitted["data"]["instance"].as_str().unwrap();
    let wait = |what: &str, predicate: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(65);
        while !predicate() {
            assert!(
                Instant::now() < deadline,
                "{what}: {}",
                run(&["runs", "show", instance])
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let mut provider = None;
    wait("Cook provider held", &mut || {
        provider = listener.accept().ok().map(|(stream, _)| stream);
        provider.is_some()
    });
    let before = run(&["runs", "show", instance]);
    let step = before["data"]["steps"]["cook"].clone();
    let cook_id = step["run_id"].as_str().unwrap();
    let store = AgentTaskLifecycleStore::new(context.path_roots());
    let run_id = store.read_cook_index(cook_id).unwrap().latest_run_id;
    let held = store.read_record(&run_id).unwrap();
    assert!(!held.state().is_terminal());
    let owner = held
        .run_owner(RunOwnerRole::Provider)
        .expect("held run must record the provider subprocess owner");
    assert!(
        !pid_alive(i64::from(owner.pid().unwrap())),
        "provider subprocess must have exited: {owner:?}"
    );
    for _ in 0..restarts {
        if swap_binary {
            let old_pid = daemon_pid(&run(&["daemon", "status"])["data"]);
            replace_installed_binary(&fixture, &installed);
            let successor = run(&["daemon", "ensure-running"]);
            let new_pid = successor["data"]["pid"].as_i64().expect("successor PID");
            assert_ne!(
                new_pid, old_pid,
                "a daemon with a live Cook must be replaced"
            );
            // The provider is released only after this loop, so a daemon that
            // waits for the Cook cannot get here by finishing it.
            wait(
                "the successor serves and the old daemon is gone",
                &mut || {
                    let current = run(&["daemon", "status"]);
                    serving_and_admitting(&current["data"])
                        && daemon_pid(&current["data"]) == new_pid
                        && !pid_alive(old_pid)
                },
            );
            assert_exited_unforced(&context.daemon_dir());
        } else {
            run(&["daemon", "stop"]);
            run(&["daemon", "ensure-running"]);
        }
        // Public lifecycle reconciliation must preserve the surviving Cook
        // worker even though its provider subprocess has already exited.
        homeboy::agents::agent_task_lifecycle::reconcile_status_in_store(
            &store,
            &run_id,
            Default::default(),
            true,
        )
        .unwrap();
        let after = run(&["runs", "show", instance]);
        assert_eq!(after["data"]["steps"]["cook"]["run_id"], step["run_id"]);
        assert_eq!(
            after["data"]["steps"]["cook"]["job"]["job_id"],
            step["job"]["job_id"]
        );
        assert_eq!(after["data"]["steps"]["cook"]["attempt"], 1);
        assert_eq!(
            store.read_cook_index(cook_id).unwrap().latest_run_id,
            run_id
        );
        assert!(!store.read_record(&run_id).unwrap().state().is_terminal());
        assert_eq!(std::fs::read_to_string(&ledger).unwrap().lines().count(), 1);
    }
    use std::io::Write;
    provider.unwrap().write_all(&[1]).unwrap();
    wait("workflow records Cook's real terminal outcome", &mut || {
        run(&["runs", "show", instance])["data"]["status"] == "succeeded"
    });
    let finished = run(&["runs", "show", instance]);
    assert_eq!(finished["data"]["steps"]["cook"]["attempt"], 1);
    assert_eq!(finished["data"]["steps"]["cook"]["outcome"], "succeeded");
    assert_eq!(finished["data"]["steps"]["cook"]["run_id"], cook_id);
    assert_eq!(
        store.read_cook_index(cook_id).unwrap().latest_run_id,
        run_id
    );
    assert_eq!(
        serde_json::to_value(store.read_record(&run_id).unwrap().state()).unwrap(),
        "succeeded"
    );
    assert_eq!(std::fs::read_to_string(ledger).unwrap().lines().count(), 1);
    // Do not mistake `runs show`'s own successful exit for the workload's.
    let key = step["key"].as_str().unwrap().replace('/', "__");
    let output: Value = serde_json::from_slice(
        &std::fs::read(
            context
                .artifact_dir()
                .join("workflows")
                .join(instance)
                .join(key)
                .join("output.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        output["exit_code"], 0,
        "Cook's actual command result: {output}"
    );
}

/// Case 16 (#17723, #20827): every pass of the chain admits the next from its
/// own step, so the daemon always has live work and never goes idle. The chain
/// only ends once the test releases it, after the replacement is serving.
#[cfg(target_os = "linux")]
#[test]
fn binary_replacement_under_a_self_admitting_workflow_chain() {
    use homeboy_core::test_support::{
        HermeticDaemonGuard, HermeticTestContext, TestBinary, TEST_KEEP_DAEMON_IN_PROCESS_GROUP_ENV,
    };
    use serde_json::{json, Value};

    let context = HermeticTestContext::new();
    let fixture = context.binary_path(TestBinary::HomeboyFixture);
    let installed = context.root().join("homeboy");
    copy_executable(&fixture, &installed);
    let fixture_command = context.command(TestBinary::HomeboyFixture);
    let run = |args: &[&str]| -> Value {
        let output = at_installed_path(&fixture_command, &installed)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };

    // Each admitting step records `<pass> <exit code>`, then the release file
    // ends the chain. Failure releases it too, before the daemon is stopped, so
    // no step revives the daemon after teardown.
    let ledger = context.root().join("admissions");
    let release = context.root().join("release");
    struct Release<'a>(&'a Path);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            let _ = std::fs::write(self.0, "");
        }
    }
    let _daemon = HermeticDaemonGuard::new(&context, TestBinary::HomeboyFixture);
    let _release = Release(&release);

    // Steps start from an empty environment; admit the hermetic one so a
    // step's `workflow run` reaches this test's daemon.
    let public: Vec<_> = fixture_command
        .get_envs()
        .filter(|(_, value)| value.is_some())
        .map(|(key, _)| key.to_str().unwrap())
        // A step runs in its own session, so a daemon it starts cannot join
        // the test runner's process group.
        .filter(|key| *key != TEST_KEEP_DAEMON_IN_PROCESS_GROUP_ENV)
        .chain(["PATH"])
        .collect();
    let definition = context.root().join("chain.json");
    let admit_next = r#"
        if [ -e "$2" ]; then exit 0; fi
        "$3" workflow run "$4" --input pass=$(($1 + 1)) >"$5.$1.log" 2>&1
        code=$?
        echo "$1 $code" >>"$5"
        exit $code"#;
    std::fs::write(
        &definition,
        json!({
            "schema": "homeboy/workflow/v1", "id": "self-admitting-chain",
            "inputs": {"pass": {"default": "1"}},
            "env": {"public": public},
            "steps": [
                {"id": "work", "exec": {"program": "sleep", "args": ["0.2"]}},
                {"id": "admit", "needs": ["work"], "exec": {"program": "sh", "args": [
                    "-c", admit_next, "admit", "{{inputs.pass}}",
                    release, installed, definition, ledger
                ]}}
            ]
        })
        .to_string(),
    )
    .unwrap();
    // Every admission so far, each of which must have been accepted.
    let admissions = || -> usize {
        let recorded = std::fs::read_to_string(&ledger).unwrap_or_default();
        for (index, line) in recorded.lines().enumerate() {
            let pass = index + 1;
            assert_eq!(
                line,
                format!("{pass} 0"),
                "pass {pass}'s step must admit the next pass once: {}",
                std::fs::read_to_string(format!("{}.{pass}.log", ledger.display()))
                    .unwrap_or_default()
            );
        }
        recorded.lines().count()
    };
    let wait_admissions = |what: &str, count: usize| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while admissions() < count {
            assert!(
                Instant::now() < deadline,
                "{what}: {} of {count} admissions; daemon: {}",
                admissions(),
                run(&["daemon", "status"])
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    run(&["daemon", "ensure-running"]);
    let admitted = run(&["workflow", "run", definition.to_str().unwrap()]);
    let first = admitted["data"]["instance"].as_str().unwrap().to_string();
    wait_admissions("the chain runs before the swap", 2);

    // Only observe: the daemon and the chain converge without the test
    // starting a replacement. The chain is released only after this loop, so a
    // daemon that waits for idle is never replaced; the deadline stops that hang.
    let old_pid = daemon_pid(&run(&["daemon", "status"])["data"]);
    assert!(pid_alive(old_pid));
    replace_installed_binary(&fixture, &installed);
    let deadline = Instant::now() + Duration::from_secs(60);
    let new_pid = loop {
        let current = run(&["daemon", "status"]);
        let pid = daemon_pid(&current["data"]);
        if serving_and_admitting(&current["data"]) && pid != old_pid && !pid_alive(old_pid) {
            break pid;
        }
        admissions();
        assert!(
            Instant::now() < deadline,
            "daemon {old_pid} not replaced under the unreleased chain: {current}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_exited_unforced(&context.daemon_dir());

    // The successor drives the chain on, then to its end.
    wait_admissions("the chain continues after the swap", admissions() + 2);
    std::fs::write(&release, "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut instance = first;
    let mut passes = 1;
    loop {
        let shown = run(&["runs", "show", &instance]);
        let data = &shown["data"];
        if data["status"] != "succeeded" {
            assert!(
                data["status"] == "running" && Instant::now() < deadline,
                "pass {passes} completes: {shown}"
            );
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        for step in ["work", "admit"] {
            assert_eq!(data["steps"][step]["attempt"], 1, "pass {passes}: {shown}");
        }
        let children = data["children"].as_array().cloned().unwrap_or_default();
        assert!(children.len() <= 1, "one next pass per pass: {shown}");
        let Some(child) = children.first() else { break };
        instance = child.as_str().unwrap().to_string();
        passes += 1;
    }
    assert_eq!(passes, admissions() + 1, "the chain lost a pass");
    assert_eq!(
        daemon_pid(&run(&["daemon", "status"])["data"]),
        new_pid,
        "one replacement finishes the chain"
    );
}

/// Case 17 (#21071): a requested stop lets a starting step record its child,
/// and the next daemon adopts it.
#[cfg(unix)]
#[test]
fn stop_mid_step_spawn_hands_over_the_child() {
    interrupted_step_spawn_case(libc::SIGTERM);
}

/// Case 17, crash: the child's identity died with the daemon, so the next one
/// fails the step rather than start a second process.
#[cfg(unix)]
#[test]
fn kill_mid_step_spawn_never_spawns_again() {
    interrupted_step_spawn_case(libc::SIGKILL);
}

#[cfg(unix)]
fn interrupted_step_spawn_case(signal: libc::c_int) {
    use homeboy_core::test_support::{HermeticDaemonGuard, HermeticTestContext, TestBinary};
    use serde_json::{json, Value};

    let context = HermeticTestContext::new();
    let run = |args: &[&str]| -> Value {
        let output = context
            .command(TestBinary::HomeboyFixture)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let wait = |what: &str, predicate: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !predicate() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    // Only the first daemon holds a started child at the gate.
    let gate = context.root().join("spawn");
    let stderr = context.root().join("daemon.stderr");
    let _daemon = HermeticDaemonGuard::new(&context, TestBinary::HomeboyFixture);
    let mut reaper = Reaper::default();
    reaper.children.push(
        context
            .command(TestBinary::HomeboyFixture)
            .args(["daemon", "serve", "--addr", "127.0.0.1:0"])
            .env("HOMEBOY_TEST_STEP_SPAWN_GATE", &gate)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let pid = i64::from(reaper.children[0].id());
    wait("the first daemon serves", &mut || {
        let current = run(&["daemon", "status"]);
        serving_and_admitting(&current["data"]) && daemon_pid(&current["data"]) == pid
    });

    let spawns = context.root().join("spawns");
    let finish = context.root().join("finish");
    let definition = context.root().join("spawn.json");
    std::fs::write(
        &definition,
        json!({
            "schema": "homeboy/workflow/v1", "id": "interrupted-spawn",
            "steps": [{"id": "work", "exec": {"program": "sh", "args": [
                "-c", "echo $$ >> \"$1\"; while [ -e \"$1\" ] && [ ! -e \"$2\" ]; do sleep 0.05; done",
                "work", spawns, finish
            ]}}]
        })
        .to_string(),
    )
    .unwrap();
    let admitted = run(&["workflow", "run", definition.to_str().unwrap()]);
    let instance = admitted["data"]["instance"].as_str().unwrap();
    let spawned = || std::fs::read_to_string(&spawns).unwrap_or_default();
    wait("the step's child starts unrecorded", &mut || {
        gate.exists() && spawned().ends_with('\n')
    });
    let child = spawned();

    // SAFETY: signalling the daemon this test spawned and has not reaped.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, signal) }, 0);
    if signal == libc::SIGTERM {
        // Record the child only once the stop is seen waiting for it.
        wait("the stop waits for the starting step", &mut || {
            assert!(
                reaper.children[0].try_wait().unwrap().is_none(),
                "the daemon exited before its starting step recorded a child"
            );
            std::fs::read_to_string(&stderr)
                .unwrap()
                .contains("waiting for a starting step")
        });
        std::fs::write(gate.with_extension("release"), "").unwrap();
    }
    wait("the first daemon exits", &mut || {
        reaper.children[0].try_wait().unwrap().is_some()
    });

    run(&["daemon", "ensure-running"]);
    if signal == libc::SIGTERM {
        std::fs::write(&finish, "").unwrap();
    }
    let expected = if signal == libc::SIGTERM {
        "succeeded"
    } else {
        "failed"
    };
    wait("the workflow settles under the next daemon", &mut || {
        // `runs show` exits nonzero for a failed run, so read its output as is.
        let output = context
            .command(TestBinary::HomeboyFixture)
            .args(["runs", "show", instance])
            .output()
            .unwrap();
        let shown: Value = serde_json::from_slice(&output.stdout).unwrap();
        let status = shown["data"]["status"].as_str().unwrap();
        assert!(
            status == "running" || status == expected,
            "expected {expected}: {shown}"
        );
        status == expected
    });
    std::fs::write(&finish, "").unwrap();
    assert_eq!(spawned(), child, "the step's process started once");
}

/// Case 18: a daemon whose connection workers are all held stops answering
/// `/health`, and its own watchdog ends it for restart.
#[test]
fn wedged_serving_path_ends_the_daemon() {
    let home = tempfile::tempdir().expect("home");
    let stderr = home.path().join("daemon.stderr");
    let mut reaper = Reaper::default();
    reaper.children.push(
        homeboy_at(&homeboy_bin(), home.path())
            .args(["daemon", "serve", "--addr", "127.0.0.1:0"])
            .env("HOMEBOY_TEST_DAEMON_SELF_HEALTH_PROBE_MS", "200")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let serving = wait_status(
        &homeboy_bin(),
        home.path(),
        Duration::from_secs(60),
        "daemon serving",
        serving_and_admitting,
    );
    let address = serving["data"]["daemon"]["address"]
        .as_str()
        .expect("address");

    // Clients that never send a request hold every connection worker.
    let _stalled: Vec<_> = (0..32)
        .map(|_| std::net::TcpStream::connect(address).expect("stalled client"))
        .collect();

    let deadline = Instant::now() + Duration::from_secs(60);
    let exit = loop {
        if let Some(exit) = reaper.children[0].try_wait().unwrap() {
            break exit;
        }
        assert!(
            Instant::now() < deadline,
            "the watchdog left a wedged daemon running"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let stderr = std::fs::read_to_string(&stderr).unwrap();
    assert_eq!(exit.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("fatal daemon self-health watchdog"),
        "{stderr}"
    );
}
