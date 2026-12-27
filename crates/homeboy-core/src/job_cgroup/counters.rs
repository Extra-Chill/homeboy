/// Kernel counters of one job cgroup.
#[derive(Debug, Default, Clone, Copy)]
pub struct JobCgroupCounters {
    pub memory_limit: Option<u64>,
    pub memory_current: Option<u64>,
    pub memory_peak: Option<u64>,
    pub oom_kill: Option<u64>,
    pub pids_limit: Option<u64>,
    pub pids_current: Option<u64>,
    pub pids_peak: Option<u64>,
    pub pids_max_events: Option<u64>,
    /// `cpu.stat`: kept for every cgroup, whatever its enabled controllers.
    pub cpu_usage_usec: Option<u64>,
    pub cpu_user_usec: Option<u64>,
    pub cpu_system_usec: Option<u64>,
    pub cpu_nr_throttled: Option<u64>,
    pub cpu_throttled_usec: Option<u64>,
    /// `io.stat`, summed over devices; present when `io` is enabled.
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
}

impl JobCgroupCounters {
    /// The job's usage block from its kernel counters, read before the
    /// cgroup is removed.
    pub fn usage(
        &self,
        wall_ms: u64,
    ) -> Option<homeboy_engine_primitives::resource_usage::ResourceUsage> {
        Some(homeboy_engine_primitives::resource_usage::ResourceUsage {
            cpu_usage_usec: self.cpu_usage_usec?,
            cpu_user_usec: self.cpu_user_usec.unwrap_or(0),
            cpu_system_usec: self.cpu_system_usec.unwrap_or(0),
            homeboy_cpu_usec: 0,
            wall_ms,
            memory_peak_bytes: self.memory_peak,
            io_read_bytes: self.io_read_bytes,
            io_write_bytes: self.io_write_bytes,
            source: homeboy_engine_primitives::resource_usage::USAGE_SOURCE_JOB_CGROUP.to_string(),
            estimated: false,
            ..Default::default()
        })
    }
}
