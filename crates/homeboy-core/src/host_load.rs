//! Platform load averages and CPU-normalized pressure classification.

/// 1-minute load per CPU at or above which the host is hot.
const HOT_LOAD_ONE_PER_CPU: f64 = 1.5;
/// 5-minute load per CPU at or above which the host is hot.
const HOT_LOAD_FIVE_PER_CPU: f64 = 1.25;
/// Load per CPU (either window) at or above which the host is warm.
const WARM_LOAD_PER_CPU: f64 = 0.75;

/// Test-build override for the host load reading, as `one,five,fifteen`.
#[cfg(any(test, feature = "test-support"))]
pub const TEST_LOAD_AVERAGES_ENV: &str = "HOMEBOY_TEST_LOAD_AVERAGES";

#[cfg(any(test, feature = "test-support"))]
fn test_load_averages() -> Option<[f64; 3]> {
    let raw = std::env::var(TEST_LOAD_AVERAGES_ENV).ok()?;
    let mut values = raw.split(',').map(str::parse::<f64>);
    Some([
        values.next()?.ok()?,
        values.next()?.ok()?,
        values.next()?.ok()?,
    ])
}

/// The host's 1/5/15-minute load averages, when the platform reports them.
/// Test builds read [`TEST_LOAD_AVERAGES_ENV`] first.
pub fn host_load_averages() -> Option<[f64; 3]> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(values) = test_load_averages() {
        return Some(values);
    }
    homeboy_engine_primitives::host_telemetry::load_average()
        .map(|load| [load.one, load.five, load.fifteen])
}

/// CPUs the host's work asks for: the one reading Lab and local gate admission
/// judge, and the one `/capacity` reports. A job counts for at most its CPU
/// share. Without a job tree that has cgroup v2 CPU accounting this is the
/// one-minute load average.
pub fn cpu_demand() -> Option<f64> {
    let load = || host_load_averages().map(|load| load[0]);
    #[cfg(any(test, feature = "test-support"))]
    if test_load_averages().is_some() {
        return load();
    }
    crate::job_cgroup::cpu_demand().or_else(load)
}

/// Logical CPUs of this host. A process pinned to a [`CpuShare`] still sees the
/// whole host, so everything it compares with host-wide readings agrees with
/// unpinned processes.
///
/// [`CpuShare`]: crate::lab_capacity::cpu_share::CpuShare
pub fn host_cpu_count() -> usize {
    #[cfg(target_os = "linux")]
    {
        // Init's affinity is the host's, or this container's.
        let host = crate::lab_capacity::process_cpus(1).len();
        if crate::lab_capacity::allowed_cpus().len() < host {
            return host;
        }
    }
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
}

/// Classify CPU-normalized load as `"ok"`, `"warm"`, or `"hot"`. Unknown load
/// is `"ok"`, so a host this cannot measure is never blocked.
pub fn classify_load_severity(averages: Option<[f64; 3]>, cpu_count: usize) -> &'static str {
    let Some([one, five, _]) = averages else {
        return "ok";
    };
    let cpus = cpu_count.max(1) as f64;
    let (one_ratio, five_ratio) = (one / cpus, five / cpus);
    if one_ratio >= HOT_LOAD_ONE_PER_CPU || five_ratio >= HOT_LOAD_FIVE_PER_CPU {
        "hot"
    } else if one_ratio >= WARM_LOAD_PER_CPU || five_ratio >= WARM_LOAD_PER_CPU {
        "warm"
    } else {
        "ok"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_load_by_cpu_normalized_pressure() {
        assert_eq!(classify_load_severity(None, 4), "ok");
        assert_eq!(classify_load_severity(Some([1.0, 1.0, 1.0]), 4), "ok");
        assert_eq!(classify_load_severity(Some([3.1, 2.0, 1.0]), 4), "warm");
        assert_eq!(classify_load_severity(Some([6.0, 4.0, 2.0]), 4), "hot");
        assert_eq!(classify_load_severity(Some([1.0, 5.0, 1.0]), 4), "hot");
    }
}
