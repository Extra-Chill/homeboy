//! Linux storage I/O counters (not the bytes passed to read/write syscalls),
//! and this process's own CPU time and resident memory.

use std::time::Duration;

#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessIo {
    pub read_bytes: u64,
    pub write_bytes: u64,
}

impl ProcessIo {
    /// Linux procfs totals include children that this process has waited for.
    pub fn read(pid: u32) -> Option<Self> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
        let field = |name: &str| {
            raw.lines()
                .find_map(|line| line.strip_prefix(name))?
                .trim()
                .parse::<u64>()
                .ok()
        };
        Some(Self {
            read_bytes: field("read_bytes:")?,
            write_bytes: field("write_bytes:")?,
        })
    }

    /// Current process only, including its threads but not reaped children.
    /// Only Linux reports these counters in a known unit.
    pub(crate) fn read_self() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let usage = usage_self()?;
        // Linux reports these storage counters in 512-byte units.
        Some(Self {
            read_bytes: u64::try_from(usage.ru_inblock).ok()?.saturating_mul(512),
            write_bytes: u64::try_from(usage.ru_oublock).ok()?.saturating_mul(512),
        })
    }

    pub fn since(self, previous: Self) -> Self {
        Self {
            read_bytes: self.read_bytes.saturating_sub(previous.read_bytes),
            write_bytes: self.write_bytes.saturating_sub(previous.write_bytes),
        }
    }

    pub fn plus(self, other: Self) -> Self {
        Self {
            read_bytes: self.read_bytes.saturating_add(other.read_bytes),
            write_bytes: self.write_bytes.saturating_add(other.write_bytes),
        }
    }

    pub fn max(self, other: Self) -> Self {
        Self {
            read_bytes: self.read_bytes.max(other.read_bytes),
            write_bytes: self.write_bytes.max(other.write_bytes),
        }
    }
}

/// `RUSAGE_SELF`: this process and its threads, not reaped children.
fn usage_self() -> Option<libc::rusage> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes usage on success.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: initialized by the successful call above.
    Some(unsafe { usage.assume_init() })
}

/// User and system CPU time of this process, not of reaped children.
pub(crate) fn cpu_time_self() -> Option<Duration> {
    let usage = usage_self()?;
    let time = |value: libc::timeval| {
        Duration::from_secs(value.tv_sec as u64) + Duration::from_micros(value.tv_usec as u64)
    };
    Some(time(usage.ru_utime) + time(usage.ru_stime))
}

/// Current resident memory, where procfs reports it.
pub(crate) fn rss_bytes_self() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kib = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .trim()
        .strip_suffix(" kB")?;
    Some(kib.parse::<u64>().ok()?.saturating_mul(1024))
}
