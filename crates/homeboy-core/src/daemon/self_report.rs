//! The daemon's own cost, written to its log: resource use every five minutes,
//! and any request that took longer than a second.

use crate::api_jobs::JobStore;
use crate::process_io::{self, ProcessIo};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How often usage is reported, and how long a slow route stays quiet after
/// it is logged.
const REPORT_INTERVAL: Duration = Duration::from_secs(5 * 60);
const SLOW_REQUEST: Duration = Duration::from_secs(1);

static REQUESTS: AtomicU64 = AtomicU64::new(0);
static SLOW_REQUESTS: LazyLock<Mutex<SlowRequests>> = LazyLock::new(Default::default);

pub(super) fn count_request() {
    REQUESTS.fetch_add(1, Ordering::Relaxed);
}

/// Counters at the start of the interval being reported.
pub(super) struct UsageReporter {
    started: Instant,
    cpu: Option<Duration>,
    io: Option<ProcessIo>,
    requests: u64,
}

impl UsageReporter {
    pub(super) fn start() -> Self {
        Self {
            started: Instant::now(),
            cpu: process_io::cpu_time_self(),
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
        let mut line = format!("homeboy daemon: usage interval_s={interval:.0}");
        if let (Some(before), Some(after)) = (self.cpu, now.cpu) {
            let percent = after.saturating_sub(before).as_secs_f64() / interval * 100.0;
            line += &format!(" cpu_percent={percent:.1}");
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
        line + &format!(" requests={requests} live_jobs={live_jobs}")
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
            io: Some(io(100, 200)),
            requests: 5,
        };
        let mut after = UsageReporter {
            started: before.started + REPORT_INTERVAL,
            cpu: Some(Duration::from_secs(40)),
            io: Some(io(150, 1_200)),
            requests: 12,
        };
        assert_eq!(
            before.line(&after, Some(4_096), 3),
            "homeboy daemon: usage interval_s=300 cpu_percent=10.0 rss_bytes=4096 \
             read_bytes=50 write_bytes=1000 requests=7 live_jobs=3"
        );
        (before.io, after.cpu) = (None, None);
        assert_eq!(
            before.line(&after, None, 3),
            "homeboy daemon: usage interval_s=300 requests=7 live_jobs=3"
        );
    }
}
