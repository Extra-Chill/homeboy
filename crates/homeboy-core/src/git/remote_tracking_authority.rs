use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use fs4::fs_std::FileExt;
use homeboy_error::{Error, Result};

use super::git_common_dir;

const WAIT_INTERVAL: Duration = Duration::from_millis(50);
const LOCK_FILE: &str = "homeboy-remote-tracking.lock";

static AUTHORITIES: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

/// Serialize operations that update remote-tracking refs for one repository.
/// Linked worktrees share a Git common directory; unrelated repositories do not.
pub fn with_remote_tracking_authority_until<T>(
    repository: &Path,
    operation: &str,
    deadline: Instant,
    action: impl FnOnce(Duration) -> Result<T>,
) -> Result<T> {
    report_authority_attempt();
    let common_dir = git_common_dir(repository, Some(deadline))?;
    let authority = {
        let mut authorities = AUTHORITIES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        authorities
            .entry(common_dir.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    let _process_guard = acquire_process_guard(&authority, &common_dir, operation, deadline)?;
    let lock_path = common_dir.join(LOCK_FILE);
    let mut lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        // Preserve the prior owner diagnostic until the exclusive lock is held.
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| authority_error(operation, &common_dir, &lock_path, None, error))?;
    acquire_file_guard(&mut lock, &common_dir, &lock_path, operation, deadline)?;
    action(remaining(
        deadline,
        operation,
        &common_dir,
        &lock_path,
        None,
    )?)
}

fn acquire_process_guard<'a>(
    authority: &'a Mutex<()>,
    common_dir: &Path,
    operation: &str,
    deadline: Instant,
) -> Result<std::sync::MutexGuard<'a, ()>> {
    loop {
        match authority.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(WAIT_INTERVAL)
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(authority_error(
                    operation,
                    common_dir,
                    &common_dir.join(LOCK_FILE),
                    Some("another Homeboy operation in this process".to_string()),
                    timed_out_error(),
                ))
            }
        }
    }
}

fn acquire_file_guard(
    lock: &mut File,
    common_dir: &Path,
    lock_path: &Path,
    operation: &str,
    deadline: Instant,
) -> Result<()> {
    loop {
        match lock.try_lock_exclusive() {
            Ok(true) => {
                let owner = format!("pid={} operation={}\n", std::process::id(), operation);
                lock.set_len(0)
                    .and_then(|()| lock.write_all(owner.as_bytes()))
                    .and_then(|()| lock.sync_data())
                    .map_err(|error| {
                        authority_error(operation, common_dir, lock_path, None, error)
                    })?;
                return Ok(());
            }
            Ok(false) | Err(_) if Instant::now() < deadline => {
                report_authority_attempt();
                thread::sleep(WAIT_INTERVAL);
            }
            Ok(false) => {
                return Err(authority_error(
                    operation,
                    common_dir,
                    lock_path,
                    lock_owner(lock_path),
                    timed_out_error(),
                ))
            }
            Err(error) => {
                return Err(authority_error(
                    operation,
                    common_dir,
                    lock_path,
                    lock_owner(lock_path),
                    error,
                ))
            }
        }
    }
}

fn lock_owner(lock_path: &Path) -> Option<String> {
    fs::read_to_string(lock_path)
        .ok()
        .map(|value| value.trim().to_string())
}

fn remaining(
    deadline: Instant,
    operation: &str,
    common_dir: &Path,
    lock_path: &Path,
    owner: Option<String>,
) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| authority_error(operation, common_dir, lock_path, owner, timed_out_error()))
}

fn timed_out_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "authority deadline exhausted")
}

fn authority_error(
    operation: &str,
    common_dir: &Path,
    lock_path: &Path,
    owner: Option<String>,
    error: std::io::Error,
) -> Error {
    let owner = owner
        .filter(|owner| !owner.is_empty())
        .unwrap_or_else(|| "unknown owner".to_string());
    // An exhausted wait means a live owner still holds the lock (the OS drops
    // a dead owner's lock): contention, which a later attempt can clear.
    let contended = error.kind() == std::io::ErrorKind::TimedOut;
    let error = Error::git_command_failed(format!("{operation} exhausted its caller deadline waiting for remote-tracking authority at {} (owner: {}; lock: {}): {error}", common_dir.display(), owner, lock_path.display()));
    if contended {
        error.with_retryable(true)
    } else {
        error
    }
}

fn report_authority_attempt() {
    if let Some(path) = std::env::var_os("HOMEB0Y_REMOTE_TRACKING_FETCH_LOCK_ATTEMPTED") {
        let _ = std::fs::write(path, "attempted\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use homeboy_test_support::git::run as git;

    #[test]
    fn authority_timeout_preserves_existing_lock_owner_diagnostic() {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        let lock_path = git_common_dir(dir.path(), None).unwrap().join(LOCK_FILE);
        fs::write(&lock_path, "pid=foreign operation=holder\n").expect("owner diagnostic");
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("lock file");
        assert!(holder.try_lock_exclusive().expect("lock owner"));

        let error = with_remote_tracking_authority_until(
            dir.path(),
            "contender",
            Instant::now() + Duration::from_millis(100),
            |_| Ok(()),
        )
        .expect_err("held authority must time out");
        assert!(error.message.contains("pid=foreign operation=holder"));
        assert_eq!(error.retryable, Some(true), "contention is transient");
    }

    fn repository(path: &Path) {
        git(path, &["init", "-q"]);
        git(path, &["config", "user.email", "homeboy@example.test"]);
        git(path, &["config", "user.name", "Homeboy Test"]);
        std::fs::write(path.join("README"), "fixture\n").expect("write fixture");
        git(path, &["add", "."]);
        git(path, &["commit", "-qm", "fixture"]);
    }

    #[test]
    fn two_process_sibling_worktrees_serialize_fetch_paths() {
        const CHILD: &str = "HOMEB0Y_REMOTE_TRACKING_FETCH_CHILD";
        if let Some(path) = std::env::var_os(CHILD) {
            let path = Path::new(&path);
            match std::env::var("HOMEB0Y_REMOTE_TRACKING_FETCH_OPERATION").as_deref() {
                Ok("behind") => {
                    crate::git::fetch_and_get_behind_count(path.to_str().expect("path"))
                        .expect("child behind fetch");
                }
                Ok("origin") => {
                    crate::git::fetch_origin(path.to_str().expect("path"))
                        .expect("child origin fetch");
                }
                Ok("tags") => {
                    crate::git::fetch_tags(path.to_str().expect("path")).expect("child tag fetch");
                }
                operation => panic!("unexpected child fetch operation: {operation:?}"),
            }
            if let Some(done) = std::env::var_os("HOMEB0Y_REMOTE_TRACKING_FETCH_DONE") {
                std::fs::write(done, "done\n").expect("write child completion");
            }
            return;
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let remote = temp.path().join("remote.git");
        git(
            temp.path(),
            &["init", "--bare", "-q", remote.to_str().expect("path")],
        );
        let source = temp.path().join("source");
        std::fs::create_dir(&source).expect("source");
        repository(&source);
        git(
            &source,
            &["remote", "add", "origin", remote.to_str().expect("path")],
        );
        git(&source, &["push", "-q", "origin", "HEAD:main"]);
        let sibling = temp.path().join("sibling");
        git(
            &source,
            &[
                "worktree",
                "add",
                "--detach",
                "-q",
                sibling.to_str().expect("path"),
            ],
        );

        let executable = std::env::current_exe().expect("test executable");
        let test_name =
            "git::remote_tracking_authority::tests::two_process_sibling_worktrees_serialize_fetch_paths";
        let wrapper_dir = temp.path().join("bin");
        std::fs::create_dir(&wrapper_dir).expect("wrapper directory");
        let started = temp.path().join("first-fetch-started");
        let release = temp.path().join("release-first-fetch");
        let upload_pack = wrapper_dir.join("git-upload-pack");
        homeboy_test_support::write_executable(&upload_pack, "#!/bin/sh\nif [ -n \"$HOMEB0Y_REMOTE_TRACKING_FETCH_REACHED\" ]; then\n  touch \"$HOMEB0Y_REMOTE_TRACKING_FETCH_REACHED\"\nfi\nif [ -n \"$HOMEB0Y_REMOTE_TRACKING_FETCH_STARTED\" ]; then\n  touch \"$HOMEB0Y_REMOTE_TRACKING_FETCH_STARTED\"\n  while ! test -e \"$HOMEB0Y_REMOTE_TRACKING_FETCH_RELEASE\"; do sleep 0.01; done\nfi\nexec \"$HOMEB0Y_REMOTE_TRACKING_REAL_GIT\" upload-pack \"$@\"\n", 0o755)
        .expect("write upload-pack wrapper");

        git(
            &source,
            &[
                "config",
                "remote.origin.uploadpack",
                upload_pack.to_str().expect("upload-pack path"),
            ],
        );
        let real_git = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
            .map(|directory| directory.join("git"))
            .find_map(|candidate| candidate.canonicalize().ok())
            .expect("real git executable");
        let path_env = format!(
            "{}:{}",
            wrapper_dir.display(),
            std::env::var("PATH").expect("PATH")
        );
        let spawn = |path: &Path,
                     operation: &str,
                     hold_fetch: bool,
                     attempted: Option<&Path>,
                     reached: Option<&Path>,
                     done: Option<&Path>| {
            let mut command = Command::new(&executable);
            command
                .args(["--exact", test_name, "--nocapture"])
                .env(CHILD, path)
                .env("HOMEB0Y_REMOTE_TRACKING_FETCH_OPERATION", operation)
                .env("PATH", &path_env)
                .env("HOMEB0Y_REMOTE_TRACKING_REAL_GIT", &real_git);
            if hold_fetch {
                command
                    .env("HOMEB0Y_REMOTE_TRACKING_FETCH_STARTED", &started)
                    .env("HOMEB0Y_REMOTE_TRACKING_FETCH_RELEASE", &release);
            }
            if let Some(attempted) = attempted {
                command.env("HOMEB0Y_REMOTE_TRACKING_FETCH_LOCK_ATTEMPTED", attempted);
            }
            if let Some(reached) = reached {
                command.env("HOMEB0Y_REMOTE_TRACKING_FETCH_REACHED", reached);
            }
            if let Some(done) = done {
                command.env("HOMEB0Y_REMOTE_TRACKING_FETCH_DONE", done);
            }
            command.spawn().expect("spawn fetch child")
        };
        let mut first = spawn(&source, "behind", true, None, None, None);
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !started.exists() && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists(), "first fetch did not reach upload-pack");
        let second_attempted = temp.path().join("second-fetch-attempted");
        let second_reached = temp.path().join("second-fetch-reached-upload-pack");
        let second_done = temp.path().join("second-fetch-done");
        let mut second = spawn(
            &sibling,
            "origin",
            false,
            Some(&second_attempted),
            Some(&second_reached),
            Some(&second_done),
        );
        let attempt_deadline = Instant::now() + Duration::from_secs(2);
        while !second_attempted.exists() && Instant::now() < attempt_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            second_attempted.exists(),
            "second fetch did not contend for remote-tracking authority"
        );
        let contention_deadline = Instant::now() + Duration::from_millis(500);
        while !second_reached.exists() && Instant::now() < contention_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !second_reached.exists(),
            "sibling fetch reached transport while the first fetch held remote-tracking authority"
        );
        std::fs::write(&release, "release\n").expect("release first fetch");
        assert!(first.wait().expect("wait first").success());
        assert!(second.wait().expect("wait second").success());
        assert!(second_done.exists(), "sibling fetch did not complete");
        let mut tags = spawn(&sibling, "tags", false, None, None, None);
        assert!(tags.wait().expect("wait tag fetch").success());
    }

    #[test]
    fn sibling_worktrees_serialize_remote_tracking_operations() {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("source");
        std::fs::create_dir(&source).expect("source");
        repository(&source);
        let sibling = temp.path().join("sibling");
        git(
            &source,
            &[
                "worktree",
                "add",
                "--detach",
                sibling.to_str().expect("path"),
            ],
        );

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let source_for_thread = source.clone();
        let first = thread::spawn(move || {
            with_remote_tracking_authority_until(
                &source_for_thread,
                "first fetch",
                Instant::now() + Duration::from_secs(5),
                |_| {
                    entered_tx.send(()).expect("entered");
                    release_rx.recv().expect("release");
                    git(
                        &source_for_thread,
                        &["update-ref", "refs/remotes/origin/concurrent", "HEAD"],
                    );
                    Ok(())
                },
            )
        });
        entered_rx.recv().expect("first entered");

        let (second_tx, second_rx) = mpsc::channel();
        let second = thread::spawn(move || {
            with_remote_tracking_authority_until(
                &sibling,
                "second fetch",
                Instant::now() + Duration::from_secs(5),
                |_| {
                    git(
                        &sibling,
                        &["update-ref", "refs/remotes/origin/concurrent", "HEAD"],
                    );
                    second_tx.send(()).expect("second entered");
                    Ok(())
                },
            )
        });
        assert!(second_rx.recv_timeout(Duration::from_millis(150)).is_err());
        release_tx.send(()).expect("release first");
        first
            .join()
            .expect("first thread")
            .expect("first authority");
        second_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("second entered after release");
        second
            .join()
            .expect("second thread")
            .expect("second authority");
        git(
            &source,
            &["rev-parse", "--verify", "refs/remotes/origin/concurrent"],
        );
    }

    #[test]
    fn unrelated_repositories_keep_remote_tracking_concurrency() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first_repo = temp.path().join("first");
        let second_repo = temp.path().join("second");
        std::fs::create_dir(&first_repo).expect("first repo");
        std::fs::create_dir(&second_repo).expect("second repo");
        repository(&first_repo);
        repository(&second_repo);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first = thread::spawn(move || {
            with_remote_tracking_authority_until(
                &first_repo,
                "first fetch",
                Instant::now() + Duration::from_secs(5),
                |_| {
                    entered_tx.send(()).expect("first entered");
                    release_rx.recv().expect("release");
                    Ok(())
                },
            )
        });
        entered_rx.recv().expect("first entered");
        with_remote_tracking_authority_until(
            &second_repo,
            "second fetch",
            Instant::now() + Duration::from_secs(5),
            |_| Ok(()),
        )
        .expect("unrelated authority");
        release_tx.send(()).expect("release first");
        first
            .join()
            .expect("first thread")
            .expect("first authority");
    }
}
