//! Bounded resource evidence from the daemon that owns the Lab command.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use homeboy_lab_contract::LabHostTelemetryRequest;
use serde_json::{json, Value};

use super::runner_exec_driver::RunnerChildIdentity;

const ENTRY_LIMIT: usize = 16_384;
const SCAN_BUDGET: Duration = Duration::from_millis(250);

pub(super) fn capability_version() -> u32 {
    u32::from(
        cfg!(target_os = "linux")
            && fs::File::open("/proc/meminfo").is_ok()
            && fs::File::open("/proc/loadavg").is_ok()
            && fs::File::open("/proc/self/status").is_ok()
            && fs::read_dir("/proc").is_ok(),
    )
}

pub(super) struct Capture {
    request: LabHostTelemetryRequest,
    artifact_roots: Vec<PathBuf>,
    before: Snapshot,
}

impl Capture {
    pub(super) fn start(request: LabHostTelemetryRequest, cwd: &str, custody: &Path) -> Self {
        let mut artifact_roots = vec![custody.to_path_buf()];
        if request.has_workspace_artifacts {
            artifact_roots.push(PathBuf::from(
                homeboy_lab_contract::lab_workspace_artifact_dir(cwd),
            ));
        } else {
            artifact_roots.push(Path::new(cwd).join(".homeboy-artifacts"));
        }
        let before = Snapshot::read(&artifact_roots, None);
        Self {
            request,
            artifact_roots,
            before,
        }
    }

    pub(super) fn finish(
        self,
        child: Option<RunnerChildIdentity>,
        executable: Option<&str>,
        wall_ms: u128,
        metrics: Option<&Value>,
    ) -> Value {
        let after = Snapshot::read(
            &self.artifact_roots,
            child.as_ref().and_then(|child| child.process_group_id),
        );
        let daemon = crate::build_identity::current();
        let pair =
            |before: Option<u64>, after: Option<u64>| json!({"before": before, "after": after});
        json!({
            "schema": "homeboy/lab-host-telemetry/v1",
            "transport": self.request.transport,
            "identity": {
                "controller": self.request.controller,
                "command": {"path": executable, "build": self.request.command_build},
                "active_daemon": daemon.display,
                "collector": {"role": "active_daemon", "build": daemon.display},
            },
            "runner_machine": {"hostname": fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|name| name.trim().to_owned())},
            "wall_ms": wall_ms,
            "controller_setup_ms": self.request.controller_setup_ms,
            "memory_available_bytes": pair(self.before.memory_available, after.memory_available),
            "swap_available_bytes": pair(self.before.swap_available, after.swap_available),
            "load_average_1m": {"before": self.before.load, "after": after.load},
            "host_process_count": pair(self.before.process_count, after.process_count),
            "collector_rss_bytes": pair(self.before.rss, after.rss),
            "peak_job_rss_bytes": metrics.and_then(|m| m.get("peak_rss_bytes")),
            "peak_job_child_process_count": metrics.and_then(|m| m.get("child_process_count_peak")),
            "process_group": child.map(|child| json!({"root_pid": child.pid, "id": child.process_group_id, "starttime_ticks": child.starttime_ticks(), "live_members_after": after.group_members})),
            "stale_child_process_count": after.group_members,
            "artifact_dir_bytes": pair(self.before.artifact_bytes, after.artifact_bytes),
            "artifact_dir_growth_bytes": self.before.artifact_bytes.zip(after.artifact_bytes).map(|(before, after)| i128::from(after) - i128::from(before)),
        })
    }
}

struct Snapshot {
    memory_available: Option<u64>,
    swap_available: Option<u64>,
    load: Option<f64>,
    process_count: Option<u64>,
    group_members: Option<u64>,
    rss: Option<u64>,
    artifact_bytes: Option<u64>,
}

impl Snapshot {
    fn read(artifact_roots: &[PathBuf], group: Option<u32>) -> Self {
        let memory = fs::read_to_string("/proc/meminfo").ok();
        let (process_count, group_members) = process_counts(group).unzip();
        Self {
            memory_available: memory
                .as_deref()
                .and_then(|raw| field_bytes(raw, "MemAvailable:")),
            swap_available: memory
                .as_deref()
                .and_then(|raw| field_bytes(raw, "SwapFree:")),
            load: homeboy_engine_primitives::host_telemetry::load_average().map(|load| load.one),
            process_count,
            group_members: group_members.flatten(),
            rss: fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|raw| field_bytes(&raw, "VmRSS:")),
            artifact_bytes: artifact_bytes(artifact_roots, ENTRY_LIMIT),
        }
    }
}

fn field_bytes(raw: &str, field: &str) -> Option<u64> {
    raw.lines()
        .find_map(|line| line.strip_prefix(field))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

fn process_counts(group: Option<u32>) -> Option<(u64, Option<u64>)> {
    let deadline = Instant::now() + SCAN_BUDGET;
    let mut count = 0;
    let mut members = group.map(|_| 0);
    for (index, entry) in fs::read_dir("/proc").ok()?.enumerate() {
        if index >= ENTRY_LIMIT || Instant::now() >= deadline {
            return None;
        }
        let entry = entry.ok()?;
        if entry
            .file_name()
            .to_str()
            .is_none_or(|name| name.parse::<u32>().is_err())
        {
            continue;
        }
        count += 1;
        if let (Some(group), Some(live_members)) = (group, members.as_mut()) {
            match fs::read_to_string(entry.path().join("stat")) {
                Ok(stat) => {
                    let mut fields = stat.rsplit_once(") ")?.1.split_whitespace();
                    let state = fields.next()?;
                    let pgid = fields.nth(1)?.parse::<u32>().ok()?;
                    if group == pgid && !matches!(state, "Z" | "X") {
                        *live_members += 1;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => members = None,
            }
        }
    }
    Some((count, members))
}

// Don't follow symlinks, and don't return a misleading partial total when
// the entry budget is exhausted or a directory can't be read.
fn artifact_bytes(roots: &[PathBuf], mut remaining: usize) -> Option<u64> {
    let deadline = Instant::now() + SCAN_BUDGET;
    let mut pending = roots.to_vec();
    let mut bytes = 0u64;
    while let Some(path) = pending.pop() {
        if Instant::now() >= deadline {
            return None;
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if metadata.is_dir() {
            for entry in fs::read_dir(path).ok()? {
                remaining = remaining.checked_sub(1)?;
                if Instant::now() >= deadline {
                    return None;
                }
                pending.push(entry.ok()?.path());
            }
        } else if metadata.is_file() {
            bytes = bytes.checked_add(metadata.len())?;
        }
    }
    Some(bytes)
}
