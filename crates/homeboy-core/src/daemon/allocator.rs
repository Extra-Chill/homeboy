//! Make the long-lived daemon return freed heap memory to the OS (#20320).
//!
//! The daemon uses the system allocator, so on Linux glibc gives each thread
//! that allocates its own malloc arena (up to 8 × cores). Production evidence
//! on 0.535.4: the 32-thread daemon held 345 MB of anonymous memory across 251
//! mappings dominated by 16–35 MB arena-sized regions, several almost entirely
//! swapped out (rss 36 kB, swap 16 MB). RSS+swap grew with uptime and Cook
//! traffic: 311 MB at 2h08m, 370 MB at 2h16m, and 530 MB after about 7.5h.
//! Terminal job history and the controller runtime registry are bounded, so
//! this was freed memory glibc kept per arena, not a logical leak.
//!
//! Two measures fix it: [`cap_malloc_arenas`] at `daemon serve` startup, and
//! [`trim_after_terminal_job`] when a daemon-owned job reaches a terminal
//! state, at most once per [`TRIM_MIN_INTERVAL`]. Both are no-ops off
//! linux-gnu.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The minimum time between two `malloc_trim` calls.
pub(crate) const TRIM_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// Glibc arenas the daemon may use. Call before any thread spawns so every
/// later thread shares these arenas instead of creating its own.
pub fn cap_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `mallopt` only adjusts allocator tuning parameters.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// Return freed heap memory to the OS after a daemon-owned job terminates,
/// at most once per [`TRIM_MIN_INTERVAL`] across the process.
pub(crate) fn trim_after_terminal_job() {
    static LIMITER: TrimLimiter = TrimLimiter::new();
    if LIMITER.admit(Instant::now()) {
        malloc_trim();
    }
}

fn malloc_trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `malloc_trim` only releases free allocator memory.
    unsafe {
        libc::malloc_trim(0);
    }
}

struct TrimLimiter {
    last: Mutex<Option<Instant>>,
}

impl TrimLimiter {
    const fn new() -> Self {
        Self {
            last: Mutex::new(None),
        }
    }

    /// Whether a trim may run at `now`; records it when admitted.
    fn admit(&self, now: Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|previous| now.saturating_duration_since(previous) < TRIM_MIN_INTERVAL)
        {
            return false;
        }
        *last = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_at_most_once_per_interval() {
        let limiter = TrimLimiter::new();
        let start = Instant::now();
        assert!(limiter.admit(start));
        assert!(!limiter.admit(start + Duration::from_secs(1)));
        assert!(!limiter.admit(start + TRIM_MIN_INTERVAL - Duration::from_millis(1)));
        assert!(limiter.admit(start + TRIM_MIN_INTERVAL));
        assert!(!limiter.admit(start + TRIM_MIN_INTERVAL + Duration::from_secs(59)));
    }
}
