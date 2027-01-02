use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::super::{
    ManagedSshSession, ManagedSshSessionOutput, Server, ServerAuthMode, ServerSessionConfig,
};
use super::delegated::{DELEGATED_RUN_POLL_MS_ENV, DELEGATED_RUN_STATUS_FILE_ENV};
use super::host::{get_local_ips, is_local_host};
use super::local_exec::{
    execute_local_command_in_dir, execute_local_command_passthrough,
    execute_local_command_stderr_passthrough, windows_pipe_error_is_eof, StdinSource,
};
use super::ssh_client::{
    build_secret_env_stdin_block, execute_command_with_stdin_source_timeout,
    execute_command_with_stdin_timeout, execute_command_with_writer_factory, read_stream,
    run_command_with_stdin_source, run_ssh_with_child, wrap_command_with_secret_env_read_loop,
    wrap_owned_remote_command, SECRET_ENV_STDIN_SENTINEL,
};
use super::{CommandObservation, CommandOutput, SshClient};

#[test]
fn secret_env_values_stream_over_stdin_not_command_argv() {
    // OAuth/API tokens that earlier went inline as `export KEY=value` in the
    // SSH command argv (visible in the controller `ps` table and the remote
    // login-shell argv) must now travel over stdin instead.
    let secret_env = std::collections::BTreeMap::from([
        (
            "AI_PROVIDER_OPENAI_CODEX_ACCESS_TOKEN".to_string(),
            "super-secret-access-token".to_string(),
        ),
        (
            "OPENAI_API_KEY".to_string(),
            "sk-do-not-leak-this".to_string(),
        ),
    ]);
    let command_line = "cd /srv/app && node run-headless-loop.cjs";

    let wrapped = wrap_command_with_secret_env_read_loop(command_line);
    let block = String::from_utf8(build_secret_env_stdin_block(&secret_env)).expect("utf8 block");

    // The command argv (what lands in `ps`) must carry neither the secret
    // values nor even the secret env names.
    assert!(
        !wrapped.contains("super-secret-access-token"),
        "argv must not contain the access token: {wrapped}"
    );
    assert!(
        !wrapped.contains("sk-do-not-leak-this"),
        "argv must not contain the api key: {wrapped}"
    );
    assert!(
        !wrapped.contains("AI_PROVIDER_OPENAI_CODEX_ACCESS_TOKEN"),
        "argv must not contain the secret env name: {wrapped}"
    );
    assert!(
        wrapped.contains(command_line),
        "argv must still run the original command: {wrapped}"
    );

    // The stdin block carries the assignments and the terminating sentinel.
    assert!(block.contains("AI_PROVIDER_OPENAI_CODEX_ACCESS_TOKEN=super-secret-access-token"));
    assert!(block.contains("OPENAI_API_KEY=sk-do-not-leak-this"));
    assert!(block.trim_end().ends_with(SECRET_ENV_STDIN_SENTINEL));

    let empty = String::from_utf8(build_secret_env_stdin_block(
        &std::collections::BTreeMap::new(),
    ))
    .expect("utf8 block");
    assert_eq!(empty, format!("{SECRET_ENV_STDIN_SENTINEL}\n"));
}

#[test]
fn secret_env_execution_timeout_terminates_the_blocking_process_group() {
    let client = SshClient {
        host: "localhost".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        auth: None,
        is_local: true,
        env: HashMap::new(),
    };
    let secret_env = std::collections::BTreeMap::from([(
        "OPENAI_API_KEY".to_string(),
        "secret-value-must-not-appear-in-diagnostics".to_string(),
    )]);
    let started = Instant::now();

    let output = client.execute_with_secret_env_and_timeout(
        "sleep 30",
        &secret_env,
        Duration::from_millis(25),
    );

    assert!(output.timed_out);
    assert_eq!(output.exit_code, 124);
    // Linux cleanup scans /proc environments for the owned scope, which takes
    // longer on a loaded parallel test host. The bound only has to prove the
    // deadline returned instead of waiting for the blocked command to finish.
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "timeout returned after {elapsed:?}"
    );
    assert!(!output
        .stderr
        .contains("secret-value-must-not-appear-in-diagnostics"));
}

#[test]
fn large_secret_stdin_payload_times_out_when_child_never_reads() {
    let secret = "secret-payload-must-not-leak".repeat(32 * 1024);
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "sleep 5"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);
    let started = Instant::now();

    let output = execute_command_with_stdin_timeout(
        command,
        Some(secret.as_bytes()),
        Duration::from_millis(75),
    );

    assert!(output.timed_out);
    assert_eq!(output.exit_code, 124);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(!output.stdout.contains("secret-payload-must-not-leak"));
    assert!(!output.stderr.contains("secret-payload-must-not-leak"));
}

#[test]
fn small_secret_stdin_payload_completes_successfully() {
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "cat >/dev/null; printf done"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);

    let output =
        execute_command_with_stdin_timeout(command, Some(b"small-secret"), Duration::from_secs(1));

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.stdout, "done");
}

#[cfg(target_os = "linux")]
#[test]
fn timed_piped_ssh_envelope_preserves_stdin_and_output_while_reaping_descendants() {
    let descendant_pid_path = std::env::temp_dir().join(format!(
        "homeboy-disconnect-descendant-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&descendant_pid_path);
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            &wrap_owned_remote_command(&format!(
                "input=$(cat); sleep 30 & descendant=$!; printf '%s' \"$descendant\" > {}; printf '{{\"success\":true,\"data\":{{\"input\":\"%s\",\"action\":\"stop\",\"stopped\":true}}}}\\n' \"$input\"",
                crate::engine::shell::quote_path(&descendant_pid_path.to_string_lossy())
            )),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);

    let started = Instant::now();
    let input = tempfile::NamedTempFile::new().expect("piped stdin fixture");
    std::fs::write(input.path(), "piped-input").expect("write piped stdin fixture");
    let output = execute_command_with_stdin_source_timeout(
        command,
        StdinSource::Piped(std::fs::File::open(input.path()).expect("open piped stdin fixture")),
        Duration::from_secs(2),
    );

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.exit_code, 0);
    assert_eq!(
        output.stdout,
        "{\"success\":true,\"data\":{\"input\":\"piped-input\",\"action\":\"stop\",\"stopped\":true}}\n"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "remote descendant cleanup must not retain the foreground command"
    );
    let descendant_pid = std::fs::read_to_string(&descendant_pid_path)
        .expect("disconnect shim records its pipe-holding descendant")
        .parse()
        .expect("descendant PID");
    assert!(
        !homeboy_engine_primitives::command::process_is_running(descendant_pid),
        "runner disconnect left its attributed pipe-holding descendant running"
    );
    let _ = std::fs::remove_file(descendant_pid_path);
}

#[cfg(target_os = "linux")]
#[test]
fn timed_and_untimed_paths_preserve_identical_stdin_bytes() {
    let payload = vec![0, 255, 1, b'\n', 0, 42, 128];
    let untimed_target = tempfile::NamedTempFile::new().expect("untimed payload target");
    let timed_target = tempfile::NamedTempFile::new().expect("timed payload target");

    let untimed_output = run_command_with_stdin_source(
        piped_command(&format!(
            "cat > {}",
            crate::engine::shell::quote_path(&untimed_target.path().to_string_lossy())
        )),
        StdinSource::Reader(Box::new(Cursor::new(payload.clone()))),
    );

    let mut timed = Command::new("sh");
    timed
        .args([
            "-c",
            &wrap_owned_remote_command(&format!(
                "cat > {}",
                crate::engine::shell::quote_path(&timed_target.path().to_string_lossy())
            )),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut timed);
    let timed_output = execute_command_with_stdin_source_timeout(
        timed,
        StdinSource::Reader(Box::new(Cursor::new(payload.clone()))),
        Duration::from_secs(5),
    );

    assert!(untimed_output.success, "{}", untimed_output.stderr);
    assert!(timed_output.success, "{}", timed_output.stderr);
    assert_eq!(
        std::fs::read(untimed_target.path()).expect("read untimed payload"),
        payload
    );
    assert_eq!(
        std::fs::read(timed_target.path()).expect("read timed payload"),
        payload
    );
}

#[cfg(target_os = "linux")]
#[test]
fn timed_remote_wrapper_with_idle_pipe_and_fast_exit_is_bounded() {
    let (reader, _producer) = idle_pipe();
    let mut command = Command::new("sh");
    command
        .args(["-c", &wrap_owned_remote_command("exit 0")])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);
    let started = Instant::now();

    let output = execute_command_with_stdin_source_timeout(
        command,
        StdinSource::Piped(reader),
        Duration::from_secs(5),
    );

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.exit_code, 0);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "fast exit with an idle pipe must not wait for the full timeout"
    );
}

/// The wrapper stops its session watcher right after a fast command exits,
/// often before the forked watcher has reset the wrapper's inherited `TERM`
/// trap. A catchable stop signal landing in that window was discarded, so the
/// watcher kept polling and the wrapper hung in `wait` until the controller's
/// deadline (#20352). Many concurrent fast exits hit that window reliably.
#[cfg(unix)]
#[test]
fn concurrent_fast_exiting_owned_wrappers_all_complete() {
    // Each in-flight wrapper holds several pipe descriptors in this shared
    // test process, so the burst stays well under the common 1024-fd limit
    // that every concurrently running test shares.
    const WRAPPERS: usize = 16;
    const ROUNDS: usize = 128;
    // Release each round at once: the burst, not the total count, is what
    // stretches the window between the watcher's fork and its trap reset.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(WRAPPERS));
    let runs: Vec<_> = (0..WRAPPERS)
        .map(|_| {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                let mut failure = None;
                for _ in 0..ROUNDS {
                    let mut command = Command::new("sh");
                    command
                        .args(["-c", &wrap_owned_remote_command("exit 0")])
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);
                    barrier.wait();
                    let output = execute_command_with_stdin_source_timeout(
                        command,
                        StdinSource::Reader(Box::new(Cursor::new(Vec::new()))),
                        Duration::from_secs(10),
                    );
                    if !output.success && failure.is_none() {
                        failure = Some(output);
                    }
                }
                failure
            })
        })
        .collect();

    for run in runs {
        if let Some(output) = run.join().expect("wrapper run") {
            panic!(
                "a fast-exiting wrapper failed (timed_out={}, exit={}): {}",
                output.timed_out, output.exit_code, output.stderr
            );
        }
    }
}

/// Once the wrapper exits, nothing it started may still hold the output pipes:
/// a surviving holder (for example the watcher's in-flight `sleep`) would keep
/// the controller's readers from seeing EOF (#20352).
#[cfg(target_os = "linux")]
#[test]
fn session_watcher_does_not_hold_the_output_pipes_after_exit() {
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::io::AsRawFd;

    let mut command = Command::new("sh");
    command
        // Long enough for the watcher to be inside its `sleep` when stopped.
        .args(["-c", &wrap_owned_remote_command("sleep 0.3; printf done")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);
    let mut child = command.spawn().expect("spawn wrapper");
    let pipe_link = |fd: i32| {
        let inode = std::fs::metadata(format!("/proc/self/fd/{fd}"))
            .expect("pipe metadata")
            .ino();
        format!("pipe:[{inode}]")
    };
    let pipes = [
        pipe_link(child.stdout.as_ref().expect("stdout").as_raw_fd()),
        pipe_link(child.stderr.as_ref().expect("stderr").as_raw_fd()),
    ];
    let status = child.wait().expect("wrapper exits");
    assert!(status.success());

    let own_pid = std::process::id().to_string();
    let mut holders = Vec::new();
    for process in std::fs::read_dir("/proc").expect("procfs").flatten() {
        let pid = process.file_name().to_string_lossy().into_owned();
        if pid == own_pid || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path()) {
                if pipes.iter().any(|pipe| target.as_os_str() == pipe.as_str()) {
                    holders.push(pid.clone());
                }
            }
        }
    }
    let pgid = child.id() as libc::pid_t;
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    assert!(
        holders.is_empty(),
        "processes still hold the wrapper's output pipes after exit: {holders:?}"
    );
}

#[test]
fn piped_stdin_deadline_terminates_the_command_without_ssh() {
    let mut command = Command::new("sh");
    command
        .args(["-c", "sleep 5"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);
    let started = Instant::now();

    let output = execute_command_with_stdin_source_timeout(
        command,
        StdinSource::Reader(Box::new(Cursor::new(b"fixture input".to_vec()))),
        Duration::from_millis(50),
    );

    assert!(output.timed_out);
    assert_eq!(output.exit_code, 124);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(output.stderr.contains("terminated child process group"));
}

#[test]
fn injected_stdin_write_failure_kills_a_term_ignoring_child_without_leaking_secret() {
    let secret = "stdin-failure-secret";
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "exec 0<&-; trap '' TERM; while :; do sleep 1; done"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);
    let started = Instant::now();

    let output = execute_command_with_writer_factory(
        command,
        Some(secret.as_bytes()),
        Duration::from_secs(2),
        Duration::from_millis(25),
        |pipe, _| {
            drop(pipe);
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Err(std::io::ErrorKind::BrokenPipe))
                .expect("inject writer failure");
            (rx, None)
        },
    );

    assert!(!output.success);
    assert!(!output.timed_out);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(output.stderr.contains("stdin delivery failed"));
    assert_eq!(output.observation, CommandObservation::StdinDeliveryFailed);
    assert!(!output.stdout.contains("stdin-failure-secret"));
    assert!(!output.stderr.contains("stdin-failure-secret"));
}

fn piped_command(script: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
fn explicit_ssh_child_collection_preserves_terminal_and_file_stdin_output() {
    let mut terminal = Command::new("sh");
    terminal.args(["-c", "printf terminal; printf diagnostic >&2"]);
    let terminal = run_ssh_with_child(terminal);

    assert!(terminal.success, "{}", terminal.stderr);
    assert_eq!(terminal.stdout, "terminal");
    assert_eq!(terminal.stderr, "diagnostic");
    assert_eq!(terminal.observation, CommandObservation::Complete);

    let input = tempfile::NamedTempFile::new().expect("file stdin");
    std::fs::write(input.path(), "file-input").expect("write file stdin");
    let mut file = Command::new("sh");
    file.args(["-c", "cat"])
        .stdin(std::fs::File::open(input.path()).expect("open file stdin"));
    let file = run_ssh_with_child(file);

    assert!(file.success, "{}", file.stderr);
    assert_eq!(file.stdout, "file-input");
}

#[test]
fn explicit_ssh_child_collection_distinguishes_spawn_failure() {
    let output = run_ssh_with_child(Command::new("/definitely/missing/homeboy-ssh"));

    assert!(!output.success);
    assert_eq!(output.observation, CommandObservation::SpawnFailed);
}

#[test]
fn explicit_ssh_child_collection_drains_verbose_output_before_waiting() {
    let mut command = Command::new("sh");
    command.args(["-c", "yes x | head -c 131072"]);
    let output = run_ssh_with_child(command);

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.stdout.len(), 131072);
}

#[test]
fn piped_stdin_handles_large_payload_with_backpressure() {
    let payload = vec![0xA5; 8 * 1024 * 1024];
    let output = run_command_with_stdin_source(
        piped_command("cat >/dev/null; printf complete"),
        StdinSource::Reader(Box::new(Cursor::new(payload))),
    );

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.stdout, "complete");
}

#[test]
fn closed_remote_stdin_cannot_report_success() {
    let output = run_command_with_stdin_source(
        piped_command("exec 0<&-; exit 0"),
        StdinSource::Reader(Box::new(Cursor::new(vec![0x5A; 1024 * 1024]))),
    );

    assert!(!output.success);
    assert_ne!(output.exit_code, 0);
    assert!(output.stderr.contains("stdin delivery failed"));
    assert_eq!(output.observation, CommandObservation::StdinDeliveryFailed);
}

#[test]
fn empty_piped_stdin_allows_a_zero_exit_no_op() {
    let output = run_command_with_stdin_source(
        piped_command("true"),
        StdinSource::Reader(Box::new(Cursor::new(Vec::new()))),
    );

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.exit_code, 0);
}

#[cfg(unix)]
fn idle_pipe() -> (std::fs::File, std::fs::File) {
    use std::os::fd::FromRawFd;

    let mut descriptors = [0; 2];
    assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
    unsafe {
        (
            std::fs::File::from_raw_fd(descriptors[0]),
            std::fs::File::from_raw_fd(descriptors[1]),
        )
    }
}

#[cfg(unix)]
#[test]
fn idle_piped_stdin_is_cancelled_after_exit_and_preserves_the_exit_code() {
    for exit_code in [0, 42] {
        let (reader, _producer) = idle_pipe();
        let started = Instant::now();

        let output = run_command_with_stdin_source(
            piped_command(&format!("exit {exit_code}")),
            StdinSource::Piped(reader),
        );

        assert_eq!(output.success, exit_code == 0, "{}", output.stderr);
        assert_eq!(output.exit_code, exit_code);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}

struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("producer failed"))
    }
}

#[test]
fn local_producer_failure_cannot_report_success() {
    let output = run_command_with_stdin_source(
        piped_command("cat >/dev/null"),
        StdinSource::Reader(Box::new(FailingReader)),
    );

    assert!(!output.success);
    assert_ne!(output.exit_code, 0);
    assert!(output.stderr.contains("stdin delivery failed"));
}

#[test]
fn windows_closed_pipe_errors_are_eof_only_when_empty() {
    assert!(windows_pipe_error_is_eof(Some(109), 0));
    assert!(windows_pipe_error_is_eof(Some(233), 0));
    assert!(!windows_pipe_error_is_eof(Some(109), 1));
    assert!(!windows_pipe_error_is_eof(Some(5), 0));
    assert!(!windows_pipe_error_is_eof(None, 0));
}

#[cfg(windows)]
fn closed_windows_pipe(bytes: &[u8]) -> std::fs::File {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    let mut reader: HANDLE = std::ptr::null_mut();
    let mut writer: HANDLE = std::ptr::null_mut();
    assert_ne!(
        unsafe { CreatePipe(&mut reader, &mut writer, std::ptr::null(), 0) },
        0
    );
    let reader = unsafe { std::fs::File::from_raw_handle(reader) };
    let mut writer = unsafe { std::fs::File::from_raw_handle(writer) };
    std::io::Write::write_all(&mut writer, bytes).expect("write pipe bytes");
    drop(writer);
    reader
}

#[cfg(windows)]
#[test]
fn windows_empty_redirected_stdin_preserves_no_input_execution() {
    let file = tempfile::tempfile().expect("empty redirected stdin file");
    let output = run_command_with_stdin_source(piped_command("exit 0"), StdinSource::Piped(file));

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.exit_code, 0);
}

#[cfg(windows)]
#[test]
fn windows_closed_empty_pipe_is_eof() {
    let output = run_command_with_stdin_source(
        piped_command("exit 0"),
        StdinSource::Piped(closed_windows_pipe(b"")),
    );

    assert!(output.success, "{}", output.stderr);
}

#[cfg(windows)]
#[test]
fn windows_closed_pipe_delivers_buffered_bytes_before_eof() {
    let target = tempfile::NamedTempFile::new().expect("payload target");
    let output = run_command_with_stdin_source(
        piped_command(&format!(
            "cat > {}",
            crate::engine::shell::quote_path(&target.path().to_string_lossy())
        )),
        StdinSource::Piped(closed_windows_pipe(b"payload")),
    );

    assert!(output.success, "{}", output.stderr);
    assert_eq!(
        std::fs::read(target.path()).expect("read payload"),
        b"payload"
    );
}

#[test]
fn only_this_machines_addresses_are_local_hosts() {
    assert!(!is_local_host("example.com"));
    assert!(!is_local_host("8.8.8.8"));
    for ip in get_local_ips().unwrap_or_default() {
        assert!(
            is_local_host(&ip.to_string()),
            "machine's own IP {ip} should be detected as local"
        );
    }
}

#[test]
fn test_execute_local_command_in_dir() {
    let output = execute_local_command_in_dir("sleep 0.2", None, None);

    assert!(output.success);
    let child = output.child_resource.expect("child resource summary");
    assert!(child.child.root_pid > 0);
    assert_eq!(child.child.command_label, "sleep 0.2");
    assert!(child.duration_ms > 0);
    assert!(
        child.peak.sampled_peak_rss_bytes.is_some() || !child.warnings.is_empty(),
        "resource probes should either sample RSS or explain why they could not"
    );
    if child.peak.sampled_peak_rss_bytes.is_some() {
        assert!(!child.samples.is_empty());
        assert!(child.sampled_peak_at_ms.is_some());
        assert!(child.sampled_peak_child_count.is_some());
    }
}

#[test]
fn delegated_terminal_failure_stops_passthrough_and_captured_wrappers() {
    let executors: [(
        &str,
        fn(&str, Option<&str>, Option<&[(&str, &str)]>) -> CommandOutput,
    ); 2] = [
        ("passthrough", execute_local_command_passthrough),
        ("captured", execute_local_command_in_dir),
    ];
    for (label, execute) in executors {
        let dir = tempfile::tempdir().expect("temp dir");
        let status_file = dir.path().join("delegated-run-status.json");
        let status_file_for_writer = status_file.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            std::fs::write(
                status_file_for_writer,
                r#"{"status":"failed","message":"provider runtime failed before ready"}"#,
            )
            .expect("write delegated status");
        });

        let status_path = status_file.to_string_lossy().to_string();
        let env = [
            (DELEGATED_RUN_STATUS_FILE_ENV, status_path.as_str()),
            (DELEGATED_RUN_POLL_MS_ENV, "25"),
        ];
        let started = Instant::now();
        let output = execute("while true; do sleep 1; done", None, Some(&env));
        writer.join().expect("writer joins");

        assert!(!output.success, "{label}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "delegated terminal failure should stop the {label} wrapper promptly"
        );
        assert!(output
            .stderr
            .contains("Delegated runtime reached terminal failure status `failed`"));
        assert!(output
            .stderr
            .contains("provider runtime failed before ready"));
        assert!(output.child_resource.is_some(), "{label}");
    }
}

/// The poll interval is a minute, so returning in under half of it proves the
/// command's exit was noticed without waiting out an interval.
#[test]
fn a_finished_command_does_not_wait_out_the_poll_interval() {
    let dir = tempfile::tempdir().expect("temp dir");
    let status_path = dir.path().join("status.json").to_string_lossy().to_string();
    let env = [
        (DELEGATED_RUN_STATUS_FILE_ENV, status_path.as_str()),
        (DELEGATED_RUN_POLL_MS_ENV, "60000"),
    ];
    let started = Instant::now();
    let output = execute_local_command_in_dir("sleep 0.1", None, Some(&env));

    assert!(output.success, "{}", output.stderr);
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[test]
fn test_upload_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let source = dir.path().join("source.txt");
    let target = dir.path().join("target with spaces.txt");
    std::fs::write(&source, "uploaded through stdin\n").expect("write source");
    let client = SshClient {
        host: "localhost".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        auth: None,
        is_local: true,
        env: HashMap::new(),
    };

    let output = client.upload_file(&source.to_string_lossy(), &target.to_string_lossy());

    assert!(output.success, "upload failed: {}", output.stderr);
    assert_eq!(
        std::fs::read_to_string(target).expect("read target"),
        "uploaded through stdin\n"
    );
}

#[test]
fn test_download_file_copies_large_local_file_without_stdout_payload() {
    let dir = tempfile::tempdir().expect("temp dir");
    let source = dir.path().join("large-source.json");
    let target = dir.path().join("large-target.json");
    let payload = format!("{{\"result\":\"{}\"}}\n", "x".repeat(5 * 1024 * 1024));
    std::fs::write(&source, &payload).expect("write source");
    let client = SshClient {
        host: "localhost".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        auth: None,
        is_local: true,
        env: HashMap::new(),
    };

    let output = client.download_file(&source.to_string_lossy(), &target.to_string_lossy());

    assert!(output.success, "download failed: {}", output.stderr);
    assert!(output.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(target).expect("read target"),
        payload
    );
}

#[test]
fn managed_session_config_adds_controlmaster_args() {
    for mode in ["key_plus_password_controlmaster", "key_controlmaster"] {
        let server: Server = serde_json::from_value(serde_json::json!({
            "host": "bastion.example.test",
            "user": "deploy",
            "port": 2222,
            "auth": {
                "mode": mode,
                "control_path": "/tmp/homeboy-test-%h-%p-%r",
                "persist": "8h",
            },
        }))
        .expect("managed session server");

        let client = SshClient::from_server(&server, "bastion").expect("client");
        let args = client.build_ssh_args(Some("uptime"), false);

        for pair in [
            ["-o", "ControlPath=/tmp/homeboy-test-%h-%p-%r"],
            ["-o", "ControlMaster=no"],
            ["-o", "BatchMode=yes"],
            ["-p", "2222"],
        ] {
            assert!(
                args.windows(2).any(|window| window == pair),
                "{mode}: {pair:?} missing from {args:?}"
            );
        }
        assert_eq!(args.last().map(String::as_str), Some("uptime"), "{mode}");
        assert_eq!(
            client.auth.as_ref().map(|session| session.persist.as_str()),
            Some("8h"),
            "{mode}"
        );
    }
}

#[cfg(unix)]
fn with_runner_ssh(fixture: impl FnOnce(&SshClient, &std::path::Path)) {
    crate::test_support::with_isolated_home(|home| {
        use crate::engine::shell::quote_path;
        let root = home.path();
        let socket = root.join("control");
        let server: Server = serde_json::from_value(serde_json::json!({
            "host": "runner.example.test", "user": "deploy", "runner": {},
            "auth": { "mode": "key_plus_password_controlmaster", "control_path": socket, "persist": "24h" }
        })).unwrap();
        let path = std::env::join_paths(
            std::iter::once(root.to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let _path = crate::test_support::EnvVarGuard::set("PATH", path);
        let _daemon =
            crate::test_support::EnvVarGuard::set("HOMEBOY_DAEMON_STATE_DIR", root.join("daemon"));
        homeboy_test_support::write_executable(
            &root.join("ssh"),
            &format!(
                r#"#!/bin/sh
cd {}
case " $* " in
  *' -G '*) printf 'controlpath %s/control\n' "$PWD" ;;
  *' -O check '*)
    [ -f control ] && exit 0
    [ ! -S control ] || echo "Control socket connect($PWD/control): Connection refused" >&2
    exit 255 ;;
  *' -O exit '*) rm -f control ;;
  *' -M '*)
    printf '%s\n' "$*" >> masters
    [ ! -S control ] || exit 255
    case " $* " in *' BatchMode=yes '*) [ ! -e needs-prompt ] || exit 255 ;; esac
    touch control ;;
  *)
    case " $* " in *" ControlPath=$PWD/control "*' ControlMaster=no '*) ;; *) exit 1 ;; esac
    if [ -f control ]; then echo shared; else echo single; fi ;;
esac
"#,
                quote_path(&root.to_string_lossy())
            ),
            0o755,
        )
        .unwrap();
        fixture(&SshClient::from_server(&server, "runner").unwrap(), root);
    });
}

#[cfg(unix)]
#[test]
fn a_runner_command_opens_the_configured_session_once() {
    with_runner_ssh(|client, root| {
        // A genuine Unix socket with no listener, as left by a dead master.
        drop(std::os::unix::net::UnixListener::bind(root.join("control")).unwrap());
        for _ in 0..2 {
            assert_eq!(client.execute_without_retry("true").stdout.trim(), "shared");
        }
        let attempts = std::fs::read_to_string(root.join("masters")).unwrap();
        assert_eq!(attempts.lines().count(), 1);
        for option in [
            "-N",
            "-f",
            "ControlMaster=yes",
            "ControlPersist=24h",
            "BatchMode=yes",
            "ConnectTimeout=2",
            "StrictHostKeyChecking=yes",
            "IdentityAgent=none",
            "UseKeychain=no",
        ] {
            assert!(
                attempts.split_whitespace().any(|arg| arg == option),
                "missing {option}: {attempts}"
            );
        }
        assert!(client.check_managed_session().unwrap().live);
    });
}

#[cfg(unix)]
#[test]
fn a_session_that_needs_a_prompt_falls_back_to_single_connections() {
    with_runner_ssh(|client, root| {
        std::fs::write(root.join("needs-prompt"), "").unwrap();
        for _ in 0..2 {
            assert_eq!(client.execute_without_retry("true").stdout.trim(), "single");
        }
        let attempts = std::fs::read_to_string(root.join("masters")).unwrap();
        assert_eq!(attempts.lines().count(), 1);
        assert!(!client.check_managed_session().unwrap().live);
    });
}

#[cfg(unix)]
#[test]
fn an_explicit_disconnect_is_not_undone() {
    with_runner_ssh(|client, root| {
        assert!(client.connect_managed_session().unwrap().live);
        assert_eq!(client.disconnect_managed_session().unwrap().exit_code, 0);
        assert_eq!(client.execute_without_retry("true").stdout.trim(), "single");
        let attempts = std::fs::read_to_string(root.join("masters")).unwrap();
        assert_eq!(attempts.lines().count(), 1);
        assert!(!attempts.contains("BatchMode=yes"));
        assert!(client.connect_managed_session().unwrap().live);
        assert_eq!(client.execute_without_retry("true").stdout.trim(), "shared");
    });
}

#[cfg(unix)]
fn ssh_equivalent_command(fixture: &tempfile::TempDir, remote_command: &str) -> Command {
    let transport = fixture.path().join("ssh");
    homeboy_test_support::write_executable(&transport, "#!/bin/sh\nfor argument do remote_command=$argument; done\nexec /bin/sh -c \"$remote_command\"\n", 0o755)
    .expect("write SSH-equivalent transport");

    let mut command = Command::new(transport);
    command
        .args(["fixture@remote", remote_command])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut command);
    command
}

#[cfg(unix)]
#[test]
fn ssh_equivalent_untimed_execution_reaps_remote_pipe_holder() {
    let piped = |command| {
        run_command_with_stdin_source(
            command,
            StdinSource::Reader(Box::new(Cursor::new(b"piped input".to_vec()))),
        )
    };
    let cases: [(&str, &str, &dyn Fn(Command) -> CommandOutput); 2] = [
        ("inherited stdin", "", &run_ssh_with_child),
        ("piped stdin", "cat >/dev/null; ", &piped),
    ];
    for (case, read_stdin, run) in cases {
        let fixture = tempfile::tempdir().expect("SSH-equivalent fixture");
        let marker = fixture.path().join("descendant.pid");
        let command = ssh_equivalent_command(
            &fixture,
            &wrap_owned_remote_command(&format!(
                "{read_stdin}sleep 5 & printf '%s' \"$!\" > {}; printf snapshot-output",
                crate::engine::shell::quote_path(&marker.to_string_lossy())
            )),
        );
        let started = Instant::now();

        let output = run(command);

        assert!(output.success, "{case}: {}", output.stderr);
        assert_eq!(output.stdout, "snapshot-output", "{case}");
        assert!(
            started.elapsed() < Duration::from_millis(750),
            "{case}: output collection must not wait for a pipe-holding descendant"
        );
        assert_eq!(
            wait_until_gone(&read_pids(&marker), Duration::from_millis(100)),
            Vec::<u32>::new(),
            "{case}: successful SSH child leaked its descendant"
        );
    }
}

#[test]
fn ssh_stream_reader_signals_eof_with_raw_large_output() {
    let output = vec![0xff; 16 * 1024 * 1024];
    let receiver = read_stream(Cursor::new(output.clone()));

    let received = receiver
        .recv_timeout(Duration::from_millis(250))
        .expect("large stream bytes must arrive within the cleanup allowance");

    assert_eq!(received, output);
}

#[cfg(unix)]
#[test]
fn managed_alias_reuses_its_controlpath_and_bounds_mux_control() {
    let fixture = tempfile::tempdir().expect("fixture directory");
    let ssh = fixture.path().join("ssh");
    let args_file = fixture.path().join("args");
    homeboy_test_support::write_executable(&ssh, &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\ncase \"$*\" in *'-O check'*) sleep 5 ;; *) printf reused ;; esac\n",
            crate::engine::shell::quote_path(&args_file.to_string_lossy())
        ), 0o755)
    .expect("fake ssh");

    let client = SshClient {
        host: "sandbox-alias".to_string(),
        user: "deploy".to_string(),
        port: 22,
        identity_file: None,
        auth: Some(ManagedSshSession {
            control_path: "/tmp/homeboy-%h-%p-%r".to_string(),
            persist: "4h".to_string(),
            runner: false,
        }),
        is_local: false,
        env: HashMap::new(),
    };
    let command = client.run_managed_session_command_with_program(
        client.build_ssh_args(Some("true"), false),
        true,
        Duration::from_secs(3),
        &ssh,
    );
    assert!(command.live, "{}", command.stderr);
    assert_eq!(command.stdout, "reused");
    let args = std::fs::read_to_string(&args_file).expect("fake SSH arguments");
    assert!(args.contains("ControlPath=/tmp/homeboy-%h-%p-%r"));
    assert!(args.contains("ControlMaster=no"));
    assert!(args.contains("deploy@sandbox-alias"));

    let started = Instant::now();
    let status = client.run_managed_session_command_with_program(
        client
            .build_session_control_args("check")
            .expect("control arguments"),
        true,
        Duration::from_millis(50),
        &ssh,
    );
    assert!(!status.live);
    assert_eq!(status.exit_code, 124);
    assert!(started.elapsed() < Duration::from_millis(750));
    assert!(status.stderr.contains("mux control"));
}

#[test]
fn test_from_server() {
    let server = Server {
        id: "local".to_string(),
        aliases: Vec::new(),
        host: "localhost".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        kind: Some("local".to_string()),
        auth: Some(super::super::ServerAuth {
            mode: ServerAuthMode::KeyPlusPasswordControlmaster,
            session: ServerSessionConfig {
                control_path: Some("/tmp/homeboy-local-%h-%p-%r".to_string()),
                persist: "5m".to_string(),
            },
        }),
        env: HashMap::new(),
        runner: None,
    };

    let client = SshClient::from_server(&server, "local").expect("client");

    assert!(client.is_local);
    assert_eq!(client.host, "localhost");
    assert_eq!(client.user, "tester");
    assert_eq!(
        client.auth.as_ref().map(|session| session.persist.as_str()),
        Some("5m")
    );
}

#[test]
fn local_managed_session_lifecycle_reports_liveness() {
    let client = local_managed_session_client();

    let connected = client.connect_managed_session().expect("connect");
    assert!(connected.live);
    assert_eq!(connected.session.persist, "10m");
    assert_eq!(connected.exit_code, 0);

    let checked = client.check_managed_session().expect("check");
    assert!(checked.live);
    assert_eq!(checked.session.control_path, "/tmp/homeboy-local-control");
    assert_eq!(checked.exit_code, 0);

    let disconnected = client.disconnect_managed_session().expect("disconnect");
    assert!(!disconnected.live);
    assert_eq!(disconnected.exit_code, 0);
}

#[test]
fn managed_session_connect_reports_per_command_fallback() {
    let client = local_managed_session_client();
    let output = client.with_per_command_connect_fallback(
        ManagedSshSessionOutput {
            session: client.output_session_config(),
            live: false,
            stdout: String::new(),
            stderr: "Connection closed by 192.0.96.181 port 22".to_string(),
            exit_code: 255,
        },
        CommandOutput {
            stdout: String::new(),
            stderr: String::new(),
            success: true,
            exit_code: 0,
            timed_out: false,
            observation: Default::default(),
            child_resource: None,
        },
    );

    assert!(!output.live);
    assert_eq!(output.exit_code, 0);
    assert!(output.stderr.contains("Connection closed"));
    assert!(output.stderr.contains("per-command SSH succeeded"));
}

#[test]
fn test_execute_interactive() {
    let client = SshClient {
        host: "localhost".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        auth: None,
        is_local: true,
        env: HashMap::new(),
    };

    assert_eq!(client.execute_interactive(Some("true")), 0);
}

#[test]
fn test_execute_local_command_passthrough() {
    let output = execute_local_command_passthrough("printf 'passthrough\\n'", None, None);

    assert!(output.success);
    assert_eq!(output.stdout, "passthrough\n");
}

fn local_managed_session_client() -> SshClient {
    SshClient {
        host: "localhost".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        auth: Some(ManagedSshSession {
            control_path: "/tmp/homeboy-local-control".to_string(),
            persist: "10m".to_string(),
            runner: false,
        }),
        is_local: true,
        env: HashMap::new(),
    }
}

#[test]
fn test_execute_local_command_stderr_passthrough() {
    let output = execute_local_command_stderr_passthrough(
        "printf '{\"ok\":true}\n'; printf 'progress turn=1\n' >&2",
        None,
        None,
    );

    assert!(output.success);
    assert_eq!(output.stdout, "{\"ok\":true}\n");
    assert_eq!(output.stderr, "progress turn=1\n");
}

/// An interactive session carrying a remote command needs an explicit tty
/// (#10839).
///
/// `homeboy ssh <project>` sends `cd <base_path> && exec "$SHELL"` so the
/// session lands in the project root. ssh allocates a tty by default only when
/// NO command is given, so without `-t` the exec'd shell comes up
/// non-interactive: no prompt, no job control.
#[test]
fn an_interactive_session_carrying_a_command_requests_a_terminal() {
    let server: Server =
        serde_json::from_str(r#"{"host":"app.example.test","user":"deploy"}"#).expect("server");
    let client = SshClient::from_server(&server, "app").expect("client");

    let interactive = client.build_ssh_args(Some("cd '/srv/app' && exec \"$SHELL\""), true);
    assert!(
        interactive.contains(&"-t".to_string()),
        "an interactive session with a command must request a tty: {interactive:?}"
    );

    // Non-interactive callers capture output and must never be handed a pty:
    // it would merge stderr into stdout and echo input back into the capture.
    let captured = client.build_ssh_args(Some("uptime"), false);
    assert!(
        !captured.contains(&"-t".to_string()),
        "output-capturing callers must not be handed a pty: {captured:?}"
    );

    // A bare interactive session has no command, so ssh allocates the tty
    // itself and the flag is unnecessary.
    let bare = client.build_ssh_args(None, true);
    assert!(
        !bare.contains(&"-t".to_string()),
        "ssh already allocates a tty when no command is given: {bare:?}"
    );
}

/// A remote command is embedded once in the owned-execution wrapper.
///
/// Inlining the payload separately in the wrapper's `setsid` and Perl branches
/// would double every remote command inside one `exec` argv. Large payloads (capability probes composed from runner env plus required
/// tool, command, and capability entries) then failed with `Argument list too
/// long` before either branch ran, which stalled Lab handoff for every Cook.
/// See #14304, and #8855, #8951, #9009, #10492 for the same limit elsewhere.
#[test]
fn owned_remote_wrapper_embeds_its_payload_once_and_executes_it() {
    let filler = "#".repeat(64 * 1024);
    let command = format!("{filler}\nprintf '%s' homeboy-14304-marker");
    let wrapped = wrap_owned_remote_command(&command);

    let occurrences = wrapped.matches(&filler).count();
    assert_eq!(
        occurrences, 1,
        "wrapper must embed the remote payload once, found {occurrences} copies"
    );

    // The exec footprint is what actually hit the limit, so bound it against
    // the payload rather than trusting the copy count alone.
    let overhead = wrapped.len().saturating_sub(command.len());
    assert!(
        overhead < command.len(),
        "wrapper overhead {overhead} must stay below the payload size {}",
        command.len()
    );

    let mut process = Command::new("sh");
    process
        .args(["-c", &wrapped])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::server::process_cleanup::configure_process_group_cleanup(&mut process);
    let output = execute_command_with_stdin_source_timeout(
        process,
        StdinSource::Reader(Box::new(Cursor::new(Vec::new()))),
        Duration::from_secs(30),
    );

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.stdout, "homeboy-14304-marker");
}

#[test]
fn materialized_env_keeps_large_cook_payloads_off_the_probe_command() {
    let prompt = "prompt-14304-".repeat(16 * 1024);
    let plan = "plan-14304-".repeat(16 * 1024);
    let mut client = SshClient {
        host: "localhost".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        auth: None,
        is_local: true,
        env: HashMap::new(),
    };
    client.env.insert("COOK_PROMPT".to_string(), prompt.clone());
    client.env.insert("COOK_PLAN".to_string(), plan.clone());
    client
        .env
        .insert("HOMEBOY_COMMAND".to_string(), "sh".to_string());

    let output = client.execute_with_materialized_env(
        "[ ${#COOK_PROMPT} -gt 128000 ] && [ ${#COOK_PLAN} -gt 128000 ] && \"$HOMEBOY_COMMAND\" -c 'exit 0' && git --version >/dev/null && printf 'homeboy-git-probe-ok'",
    );

    assert!(output.success, "{}", output.stderr);
    assert_eq!(output.stdout, "homeboy-git-probe-ok");
    assert!(
        prompt.len() + plan.len() > 128 * 1024,
        "test payload must exceed argv safety margin"
    );
}

#[cfg(unix)]
fn wait_for_path(path: &std::path::Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(Instant::now() < deadline, "waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn read_pids(path: &std::path::Path) -> Vec<u32> {
    std::fs::read_to_string(path)
        .expect("recorded pids")
        .split_whitespace()
        .map(|pid| pid.parse().expect("numeric pid"))
        .collect()
}

#[cfg(unix)]
fn wait_until_gone(pids: &[u32], within: Duration) -> Vec<u32> {
    let deadline = Instant::now() + within;
    loop {
        let survivors: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|pid| homeboy_engine_primitives::command::process_is_running(*pid))
            .collect();
        if survivors.is_empty() || Instant::now() >= deadline {
            return survivors;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A non-pty SSH session delivers no SIGHUP when the client dies: sshd exits
/// and the wrapper is reparented. The wrapper must notice its session parent
/// is gone and tear down the command group itself (#20343).
#[cfg(unix)]
#[test]
fn owned_remote_wrapper_cleans_up_when_its_session_parent_is_killed() {
    let fixture = tempfile::tempdir().expect("session fixture");
    let wrapper_pid = fixture.path().join("wrapper.pid");
    let payload_pids = fixture.path().join("payload.pids");
    let wrapped = wrap_owned_remote_command(&format!(
        "sleep 60 & printf '%s %s' \"$$\" \"$!\" > {staging}; mv {staging} {target}; wait",
        staging =
            crate::engine::shell::quote_path(&format!("{}.tmp", payload_pids.to_string_lossy())),
        target = crate::engine::shell::quote_path(&payload_pids.to_string_lossy()),
    ));
    // The outer shell stands in for the sshd session that owns the wrapper.
    let mut session = Command::new("sh")
        .args([
            "-c",
            "sh -c \"$1\" & printf '%s' \"$!\" > \"$2\"; wait",
            "sh",
            &wrapped,
            &wrapper_pid.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn session stand-in");

    wait_for_path(&payload_pids, "remote payload readiness");
    wait_for_path(&wrapper_pid, "wrapper pid");
    let mut pids = read_pids(&payload_pids);
    pids.extend(read_pids(&wrapper_pid));

    session.kill().expect("SIGKILL session stand-in");
    session.wait().expect("reap session stand-in");

    let survivors = wait_until_gone(&pids, Duration::from_secs(5));
    for pid in &survivors {
        unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
    }
    assert!(
        survivors.is_empty(),
        "remote command outlived its SSH session: {survivors:?}"
    );
}

/// SIGTERM to `homeboy ssh` (for example from `timeout`) must end the piped
/// stdin execution promptly and reap the ssh child instead of waiting for the
/// remote command to finish (#20343).
#[cfg(unix)]
#[test]
fn sigterm_ends_piped_stdin_ssh_execution_and_reaps_the_child() {
    const FIXTURE: &str = "HOMEBOY_TEST_SSH_PIPED_SIGTERM_DIR";
    let Some(dir) = std::env::var_os(FIXTURE) else {
        // The signal latch is process-wide, so send the real signal only in a
        // fixture process running this test alone, with a fake `ssh` on PATH.
        let fixture = tempfile::tempdir().expect("ssh fixture");
        homeboy_test_support::write_executable(
            &fixture.path().join("ssh"),
            &format!(
                "#!/bin/sh\nfor argument do remote_command=$argument; done\nprintf '%s' \"$$\" > \"${FIXTURE}/ssh.pid\"\nexec /bin/sh -c \"$remote_command\"\n"
            ),
            0o755,
        )
        .expect("write fake ssh");
        let path = format!(
            "{}:{}",
            fixture.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let (_, module) = module_path!().split_once("::").expect("test module path");
        let test = format!("{module}::sigterm_ends_piped_stdin_ssh_execution_and_reaps_the_child");
        let output = Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", &test])
            .env(FIXTURE, fixture.path())
            .env("PATH", path)
            .stdin(Stdio::null())
            .output()
            .expect("run isolated SIGTERM test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "SIGTERM fixture failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let dir = std::path::PathBuf::from(dir);
    let ready = dir.join("ready");
    let ready_wait = ready.clone();
    let foreground_pid = unsafe { libc::getpid() };
    let interrupter = std::thread::spawn(move || {
        wait_for_path(&ready_wait, "remote command readiness");
        assert_eq!(unsafe { libc::kill(foreground_pid, libc::SIGTERM) }, 0);
    });
    let client = SshClient {
        host: "fixture.invalid".to_string(),
        user: "tester".to_string(),
        port: 22,
        identity_file: None,
        auth: None,
        is_local: false,
        env: HashMap::new(),
    };

    let started = Instant::now();
    let output = client.execute_with_piped_stdin(&format!(
        "printf '%s' \"$$\" > \"${FIXTURE}/payload.pid\"; : > \"${FIXTURE}/ready\"; sleep 20"
    ));
    let elapsed = started.elapsed();
    interrupter.join().expect("interrupter");

    assert!(
        elapsed < Duration::from_secs(5),
        "SIGTERM did not end the execution promptly: {elapsed:?}"
    );
    assert_eq!(output.exit_code, 143, "{}", output.stderr);
    assert!(!output.success);
    assert_eq!(output.observation, CommandObservation::Cancelled);
    assert!(output.stderr.contains("interrupted by signal 15"));
    let mut pids = read_pids(&dir.join("ssh.pid"));
    pids.extend(read_pids(&dir.join("payload.pid")));
    assert_eq!(
        wait_until_gone(&pids, Duration::from_secs(2)),
        Vec::<u32>::new(),
        "ssh child or remote command survived SIGTERM"
    );
}
