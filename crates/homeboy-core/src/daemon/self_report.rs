//! The daemon's own cost, written to its log: resource use every five minutes,
//! and any request that took longer than a second.

use crate::api_jobs::JobStore;
use crate::process_io::{self, ProcessIo};
use std::collections::HashMap;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often usage is reported, and how long a slow route stays quiet after
/// it is logged.
const REPORT_INTERVAL: Duration = Duration::from_secs(5 * 60);
const SLOW_REQUEST: Duration = Duration::from_secs(1);

static REQUESTS: AtomicU64 = AtomicU64::new(0);
static SLOW_REQUESTS: LazyLock<Mutex<SlowRequests>> = LazyLock::new(Default::default);

/// The parts of the daemon whose CPU is reported on its own. Threads in no
/// group, and any helper threads a group's threads start, are the remainder.
#[derive(Clone, Copy)]
pub(crate) enum ThreadGroup {
    Requests,
    Jobs,
    Orchestration,
}

/// Usage-line fields, in [`ThreadGroup`] order.
const GROUP_FIELDS: [&str; 3] = [
    "request_cpu_percent",
    "job_cpu_percent",
    "orchestration_cpu_percent",
];

type GroupCpu = [Duration; GROUP_FIELDS.len()];

static THREAD_CPU: LazyLock<Mutex<ThreadCpu>> = LazyLock::new(Default::default);

/// CPU time by group: a total for threads that have left, and the clocks of
/// those still running, which only the reporter reads.
#[derive(Default)]
struct ThreadCpu {
    left: GroupCpu,
    running: HashMap<libc::clockid_t, RunningThread>,
}

struct RunningThread {
    group: ThreadGroup,
    cpu_at_entry: Duration,
}

impl ThreadGroup {
    /// Count the calling thread's CPU in this group until the guard drops.
    /// Called once, at the top of a thread's body.
    pub(crate) fn enter(self) -> ThreadGroupGuard {
        let clock = process_io::thread_cpu_clock();
        if let Some((clock, cpu_at_entry)) =
            clock.and_then(|clock| Some((clock, process_io::thread_cpu_time(clock)?)))
        {
            let thread = RunningThread {
                group: self,
                cpu_at_entry,
            };
            thread_cpu().running.insert(clock, thread);
        }
        ThreadGroupGuard {
            clock,
            _not_send: PhantomData,
        }
    }
}

/// Stays on the thread that entered, so its clock is valid while registered.
pub(crate) struct ThreadGroupGuard {
    clock: Option<libc::clockid_t>,
    _not_send: PhantomData<*const ()>,
}

impl Drop for ThreadGroupGuard {
    fn drop(&mut self) {
        let Some(clock) = self.clock else { return };
        let mut cpu = thread_cpu();
        if let Some(thread) = cpu.running.remove(&clock) {
            let used = thread.used(clock).unwrap_or_default();
            cpu.left[thread.group as usize] += used;
        }
    }
}

impl RunningThread {
    fn used(&self, clock: libc::clockid_t) -> Option<Duration> {
        Some(process_io::thread_cpu_time(clock)?.saturating_sub(self.cpu_at_entry))
    }
}

fn thread_cpu() -> MutexGuard<'static, ThreadCpu> {
    THREAD_CPU
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// CPU time each group has used so far, where thread clocks are available.
fn group_cpu() -> Option<GroupCpu> {
    process_io::thread_cpu_clock()?;
    // A thread leaves under this lock, so every registered clock is live.
    let cpu = thread_cpu();
    let mut groups = cpu.left;
    for (clock, thread) in &cpu.running {
        groups[thread.group as usize] += thread.used(*clock)?;
    }
    Some(groups)
}

pub(super) fn count_request() {
    REQUESTS.fetch_add(1, Ordering::Relaxed);
}

/// Counters at the start of the interval being reported.
pub(super) struct UsageReporter {
    started: Instant,
    cpu: Option<Duration>,
    group_cpu: Option<GroupCpu>,
    io: Option<ProcessIo>,
    requests: u64,
}

impl UsageReporter {
    pub(super) fn start() -> Self {
        Self {
            started: Instant::now(),
            cpu: process_io::cpu_time_self(),
            group_cpu: group_cpu(),
            io: ProcessIo::read_self(),
            requests: REQUESTS.load(Ordering::Relaxed),
        }
    }

    /// Log the interval once it is over, and start the next one.
    pub(super) fn tick(&mut self, job_store: &JobStore) {
        if self.started.elapsed() < REPORT_INTERVAL {
            return;
        }
        let now = Self::start();
        let line = self.line(
            &now,
            process_io::rss_bytes_self(),
            job_store.active_job_ids().len(),
        );
        eprintln!("{} {line}", chrono::Utc::now().to_rfc3339());
        *self = now;
    }

    /// A value this platform cannot report is left out, never shown as zero.
    fn line(&self, now: &Self, rss_bytes: Option<u64>, live_jobs: usize) -> String {
        let interval = now.started.duration_since(self.started).as_secs_f64();
        let percent = |cpu: Duration| cpu.as_secs_f64() / interval * 100.0;
        let cpu = self
            .cpu
            .zip(now.cpu)
            .map(|(before, after)| after.saturating_sub(before));
        let mut line = format!("homeboy daemon: usage interval_s={interval:.0}");
        if let Some(cpu) = cpu {
            line += &format!(" cpu_percent={:.1}", percent(cpu));
        }
        if let Some(rss) = rss_bytes {
            line += &format!(" rss_bytes={rss}");
        }
        if let (Some(before), Some(after)) = (self.io, now.io) {
            let io = after.since(before);
            line += &format!(
                " read_bytes={} write_bytes={}",
                io.read_bytes, io.write_bytes
            );
        }
        let requests = now.requests - self.requests;
        line += &format!(" requests={requests} live_jobs={live_jobs}");
        if let (Some(before), Some(after)) = (self.group_cpu, now.group_cpu) {
            let mut grouped = Duration::ZERO;
            for (field, (before, after)) in GROUP_FIELDS.iter().zip(before.iter().zip(after)) {
                let used = after.saturating_sub(*before);
                grouped += used;
                line += &format!(" {field}={:.1}", percent(used));
            }
            if let Some(cpu) = cpu {
                let other = cpu.saturating_sub(grouped);
                line += &format!(" other_cpu_percent={:.1}", percent(other));
            }
        }
        line
    }
}

/// One answered request. `response_bytes` is absent when the client left
/// before the response was written.
pub(super) struct ServedRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub status: u16,
    pub streamed: bool,
    pub elapsed: Duration,
    pub response_bytes: Option<u64>,
}

pub(super) fn report_request(request: &ServedRequest) {
    let line = SLOW_REQUESTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .line(request, Instant::now());
    if let Some(line) = line {
        eprintln!("{} {line}", chrono::Utc::now().to_rfc3339());
    }
}

/// When each slow route was last logged.
#[derive(Default)]
struct SlowRequests(HashMap<String, Instant>);

impl SlowRequests {
    fn line(&mut self, request: &ServedRequest, now: Instant) -> Option<String> {
        if request.elapsed <= SLOW_REQUEST || request.streamed {
            return None;
        }
        let method = match request.method {
            method @ ("GET" | "POST") => method,
            _ => "other",
        };
        let route = format!("{method} {}", route_template(request.path));
        // The job watch is the daemon's long-poll surface.
        if route == "GET /jobs/:id/watch" {
            return None;
        }
        self.0
            .retain(|_, logged| now.duration_since(*logged) < REPORT_INTERVAL);
        if self.0.contains_key(&route) {
            return None;
        }
        let mut line = format!(
            "homeboy daemon: slow request {route} status={} duration_ms={}",
            request.status,
            request.elapsed.as_millis()
        );
        if let Some(bytes) = request.response_bytes {
            line += &format!(" response_bytes={bytes}");
        }
        self.0.insert(route, now);
        Some(line)
    }
}

/// The path with its query dropped and every segment that is not a fixed route
/// word replaced, so an unlisted word is hidden rather than an id shown.
fn route_template(path: &str) -> String {
    path.split('?')
        .next()
        .unwrap_or_default()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            if ROUTE_WORDS.contains(&segment) {
                format!("/{segment}")
            } else {
                "/:id".to_string()
            }
        })
        .collect()
}

#[rustfmt::skip]
const ROUTE_WORDS: &[&str] = &[
    "acquire", "actions", "admissions", "aliases", "approvals", "artifacts", "attempts",
    "authority", "bench", "cadences", "cancel", "cancel-projection", "capabilities", "capacity",
    "changes", "check", "components", "config", "content", "control-plane", "controller",
    "describe", "direct", "events", "evidence", "exec", "exec-owners", "executions",
    "external-references", "find", "findings", "health", "identity", "jobs", "lifecycle", "lint",
    "missions", "observe", "output", "paths", "provider-effects", "provider-input", "reconcile",
    "reconcile-terminal", "register", "release", "renew", "reservation", "retention", "review",
    "rigs", "run", "runner", "runner-inventory", "runs", "staging", "start", "status", "stop",
    "store", "store-peers", "sync", "task-history", "tasks", "test", "tools", "upgrade", "v1",
    "validate", "version", "waiters", "watch", "workflows", "workspace-claims",
    "workspace-owners",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn slow(path: &str) -> ServedRequest<'_> {
        ServedRequest {
            method: "GET",
            path,
            status: 200,
            streamed: false,
            elapsed: Duration::from_millis(1_500),
            response_bytes: Some(42),
        }
    }

    #[test]
    fn slow_request_is_logged_once_without_ids_query_values_or_secrets() {
        let mut slow_requests = SlowRequests::default();
        let now = Instant::now();
        let request = slow("/runs/run-7f3a/artifacts?token=hunter2");
        let fast = ServedRequest {
            elapsed: SLOW_REQUEST,
            ..slow(request.path)
        };
        assert_eq!(slow_requests.line(&fast, now), None);
        assert_eq!(
            slow_requests.line(&request, now).as_deref(),
            Some(
                "homeboy daemon: slow request GET /runs/:id/artifacts \
                 status=200 duration_ms=1500 response_bytes=42"
            )
        );
        // Another run is the same route, so it is a repeat until the window ends.
        let repeat = slow("/runs/run-91bc/artifacts");
        assert_eq!(slow_requests.line(&repeat, now), None);
        assert!(slow_requests.line(&repeat, now + REPORT_INTERVAL).is_some());
    }

    #[test]
    fn long_poll_is_not_logged_as_slow() {
        let mut slow_requests = SlowRequests::default();
        let now = Instant::now();
        let watch = slow("/jobs/7f3a/watch?after_sequence=3");
        assert_eq!(slow_requests.line(&watch, now), None);
        assert!(slow_requests.line(&slow("/jobs/7f3a"), now).is_some());
    }

    #[test]
    fn usage_line_covers_the_interval_and_omits_unavailable_values() {
        let io = |read_bytes, write_bytes| ProcessIo {
            read_bytes,
            write_bytes,
        };
        let mut before = UsageReporter {
            started: Instant::now(),
            cpu: Some(Duration::from_secs(10)),
            group_cpu: Some([1, 2, 3].map(Duration::from_secs)),
            io: Some(io(100, 200)),
            requests: 5,
        };
        let mut after = UsageReporter {
            started: before.started + REPORT_INTERVAL,
            cpu: Some(Duration::from_secs(40)),
            group_cpu: Some([10, 8, 6].map(Duration::from_secs)),
            io: Some(io(150, 1_200)),
            requests: 12,
        };
        assert_eq!(
            before.line(&after, Some(4_096), 3),
            "homeboy daemon: usage interval_s=300 cpu_percent=10.0 rss_bytes=4096 \
             read_bytes=50 write_bytes=1000 requests=7 live_jobs=3 \
             request_cpu_percent=3.0 job_cpu_percent=2.0 orchestration_cpu_percent=1.0 \
             other_cpu_percent=4.0"
        );
        (before.io, after.cpu, after.group_cpu) = (None, None, None);
        assert_eq!(
            before.line(&after, None, 3),
            "homeboy daemon: usage interval_s=300 requests=7 live_jobs=3"
        );
    }

    /// Lower bounds only: other tests in this process may run grouped threads.
    #[cfg(target_os = "linux")]
    #[test]
    fn usage_line_counts_group_threads_that_exit_or_keep_running() {
        fn burn_cpu() {
            let clock = process_io::thread_cpu_clock().unwrap();
            let start = process_io::thread_cpu_time(clock).unwrap();
            while process_io::thread_cpu_time(clock).unwrap() - start < Duration::from_millis(200) {
                std::hint::spin_loop();
            }
        }
        let before = UsageReporter::start();
        std::thread::spawn(|| {
            let _cpu = ThreadGroup::Jobs.enter();
            burn_cpu();
        })
        .join()
        .unwrap();
        let (burned, wait_burned) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let running = std::thread::spawn(move || {
            let _cpu = ThreadGroup::Requests.enter();
            burn_cpu();
            burned.send(()).unwrap();
            let _ = released.recv();
        });
        wait_burned.recv().unwrap();
        let mut after = UsageReporter::start();
        // 200 ms of CPU in a one-second interval is 20 percent of a core.
        after.started = before.started + Duration::from_secs(1);
        let line = before.line(&after, None, 0);
        drop(release);
        running.join().unwrap();

        for field in ["job_cpu_percent=", "request_cpu_percent="] {
            let percent: f64 = line
                .split(' ')
                .find_map(|value| value.strip_prefix(field))
                .unwrap_or_else(|| panic!("{field} missing: {line}"))
                .parse()
                .unwrap();
            assert!(percent >= 20.0, "{line}");
        }
    }
}
