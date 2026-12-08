//! Execution time that starts at execution, not at enqueue (#19213, #20227).
//!
//! Provider, scheduler, and gate budgets and their reported `elapsed` read
//! this clock. It runs only while the observed work is executing and pauses
//! while the work waits in an admission queue, so time spent waiting for Lab
//! capacity or pressure never spends an execution deadline.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ExecutionClock {
    running_since: Option<Instant>,
    accumulated: Duration,
}

impl ExecutionClock {
    /// A clock for work that has not started executing yet: it reads zero
    /// until the first non-queued observation.
    pub fn queued() -> Self {
        Self {
            running_since: None,
            accumulated: Duration::ZERO,
        }
    }

    /// A clock for work whose state is not observed yet. Unobserved time
    /// counts, so a runner that never answers still reaches its deadline.
    pub fn running() -> Self {
        Self {
            running_since: Some(Instant::now()),
            accumulated: Duration::ZERO,
        }
    }

    /// Record the latest observation: queued work pauses the clock, any
    /// other state runs it.
    pub fn observe(&mut self, queued: bool) {
        match (queued, self.running_since) {
            (true, Some(since)) => {
                self.accumulated += since.elapsed();
                self.running_since = None;
            }
            (false, None) => self.running_since = Some(Instant::now()),
            _ => {}
        }
    }

    /// Execution time so far, excluding every queued interval.
    pub fn elapsed(&self) -> Duration {
        self.accumulated
            + self
                .running_since
                .map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// Whether the clock is running (the last observation was not queued).
    pub fn is_running(&self) -> bool {
        self.running_since.is_some()
    }

    /// Execution budget left, or `None` once it is spent.
    pub fn remaining(&self, budget: Duration) -> Option<Duration> {
        budget
            .checked_sub(self.elapsed())
            .filter(|left| !left.is_zero())
    }
}

/// [`ExecutionClock`] for work observed across processes, persisted with
/// the record that observes it. Same boundary: an interval counts as
/// execution unless the observation that opened it was queued for admission,
/// so a durable deadline read from it never spends admission-queue time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedExecutionClock {
    /// Closed queued intervals.
    #[serde(default)]
    pub queued_seconds: u64,
    /// RFC 3339 start of the open queued interval, while queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_since: Option<String>,
}

impl RecordedExecutionClock {
    /// Record the observation at `at`: queued work pauses the clock, any
    /// other state runs it.
    pub fn observe(&mut self, queued: bool, at: DateTime<Utc>) {
        match (queued, self.queued_since.is_some()) {
            (true, false) => self.queued_since = Some(at.to_rfc3339()),
            (false, true) => {
                self.queued_seconds += self.open_queued_seconds(at);
                self.queued_since = None;
            }
            _ => {}
        }
    }

    /// Execution seconds between `started` and `now`, excluding every
    /// queued interval, the open one included.
    pub fn elapsed_seconds(&self, started: DateTime<Utc>, now: DateTime<Utc>) -> u64 {
        let wall = (now - started).num_seconds().max(0) as u64;
        wall.saturating_sub(self.queued_seconds + self.open_queued_seconds(now))
    }

    fn open_queued_seconds(&self, now: DateTime<Utc>) -> u64 {
        self.queued_since
            .as_deref()
            .and_then(|since| DateTime::parse_from_rfc3339(since).ok())
            .map_or(0, |since| {
                (now - since.with_timezone(&Utc)).num_seconds().max(0) as u64
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_time_never_counts_as_execution_capacity_wait() {
        let mut clock = ExecutionClock::queued();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(clock.elapsed(), Duration::ZERO);
        clock.observe(false);
        std::thread::sleep(Duration::from_millis(5));
        clock.observe(true);
        let ran = clock.elapsed();
        assert!(ran >= Duration::from_millis(5) && ran < Duration::from_millis(30));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(clock.elapsed(), ran);
        assert!(clock.remaining(Duration::from_millis(25)).is_some());
    }

    #[test]
    fn recorded_clock_excludes_queued_intervals_from_the_deadline() {
        let start = Utc::now();
        let at = |seconds: i64| start + chrono::Duration::seconds(seconds);
        let mut clock = RecordedExecutionClock::default();
        clock.observe(true, at(0));
        assert_eq!(clock.elapsed_seconds(start, at(100)), 0);
        clock.observe(false, at(100));
        assert_eq!(clock.elapsed_seconds(start, at(130)), 30);
        clock.observe(true, at(130));
        assert_eq!(clock.elapsed_seconds(start, at(200)), 30);
    }
}
