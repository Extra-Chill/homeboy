//! Installed runner command, distinct from the image serving this daemon.

#[cfg(unix)]
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

#[cfg(unix)]
use serde_json::json;
use serde_json::Value;

/// The runner unit and its configured executable share this stable link.
pub const RUNNER_SERVICE_BINARY_LINK: &str = ".local/share/homeboy/runner-service/host/homeboy";
pub const RUNNER_DAEMON_STATE_DIR: &str = ".config/homeboy/runner-daemons/host";

#[cfg(unix)]
pub(super) fn observation() -> Option<Value> {
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    #[derive(PartialEq, Eq)]
    struct FileStamp {
        dev: u64,
        ino: u64,
        modified: (i64, i64),
        changed: (i64, i64),
    }

    fn stamp(path: &Path) -> Option<FileStamp> {
        let file = fs::metadata(path).ok()?;
        file.is_file().then(|| FileStamp {
            dev: file.dev(),
            ino: file.ino(),
            modified: (file.mtime(), file.mtime_nsec()),
            changed: (file.ctime(), file.ctime_nsec()),
        })
    }

    struct Observation {
        path: PathBuf,
        stamp: FileStamp,
        identity: Option<Value>,
    }
    static INSTALLED: Mutex<Option<Observation>> = Mutex::new(None);

    let home = PathBuf::from(std::env::var_os("HOME")?);
    if super::paths::daemon_state_dir().ok()? != home.join(RUNNER_DAEMON_STATE_DIR) {
        return None;
    }
    let mut cached = INSTALLED.lock().ok()?;
    let link = home.join(RUNNER_SERVICE_BINARY_LINK);
    let path = fs::read_link(&link).ok()?;
    // The unit uses an absolute runner-side command. Never run a path supplied
    // by an HTTP caller or resolve a bare command through the daemon's PATH.
    if !path.is_absolute() {
        return None;
    }
    let Some(current) = stamp(&path) else {
        *cached = None;
        return Some(json!({"path": path, "identity": null}));
    };
    if let Some(previous) = cached.as_ref() {
        if previous.path == path && previous.stamp == current {
            return Some(json!({"path": path, "identity": previous.identity}));
        }
    }
    let identity = read_identity(&path);
    // A replacement during the observation must not be cached under the
    // wrong generation. The next request observes the new file.
    if stamp(&path).as_ref() != Some(&current) || fs::read_link(&link).ok().as_ref() != Some(&path)
    {
        return None;
    }
    let body = json!({"path": path, "identity": identity});
    *cached = Some(Observation {
        path,
        stamp: current,
        identity,
    });
    Some(body)
}

#[cfg(not(unix))]
pub(super) fn observation() -> Option<Value> {
    None
}

#[cfg(unix)]
fn read_identity(path: &Path) -> Option<Value> {
    use std::os::unix::process::CommandExt;

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut child = Command::new(path)
        .args(["self", "identity"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let output = crate::engine::command::wait_with_bounded_output_until_cancelled(
        &mut child,
        64 * 1024,
        || Instant::now() >= deadline,
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let body: Value = serde_json::from_slice(&output.stdout).ok()?;
    let identity = body.get("data").unwrap_or(&body);
    identity.get("version")?.as_str()?;
    Some(identity.clone())
}
