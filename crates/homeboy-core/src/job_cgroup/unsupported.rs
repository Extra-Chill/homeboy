//! Without Linux cgroup v2 a job never has its own cgroup, so runner jobs keep
//! the sampled process-tree guard and step jobs keep their process-tree stop.

#[path = "counters.rs"]
mod counters;
pub use counters::JobCgroupCounters;

use std::io;

/// Names the delegated sibling unit that holds the job tree.
pub const JOB_TREE_UNIT_ENV: &str = "HOMEBOY_JOB_CGROUP_UNIT";
/// The leaf the job tree unit's own process runs in (`DelegateSubgroup=`).
pub const HOLDER_LEAF: &str = "holder";
/// The parent of every job cgroup in the job tree unit.
pub const JOBS_DIR: &str = "jobs";
use std::path::Path;
use std::process::Command;

pub fn initialize(_jobs_memory_max: u64) -> Result<&'static Path, String> {
    Err("job cgroups require Linux cgroup v2".to_string())
}

pub fn jobs_dir() -> Option<&'static Path> {
    None
}

pub(crate) fn cpu_observation() -> Option<(f64, Vec<crate::host_load::CpuJob>)> {
    None
}

pub fn own_cpu_grant() -> Option<usize> {
    None
}

#[derive(Debug)]
pub struct JobCgroup;

pub enum CpuAdmission {
    Unavailable,
    Waiting,
    Granted(JobCgroup),
}

pub fn try_admit_cpu(_job_id: &str, _requested: Option<u64>) -> io::Result<CpuAdmission> {
    Ok(CpuAdmission::Unavailable)
}

pub(crate) fn admit_runner_job_cpu(
    job_id: &str,
    kind: &str,
    requested: Option<u64>,
    _limit: Option<u64>,
) -> io::Result<CpuAdmission> {
    if kind == "runner.exec" {
        crate::host_load::warn_runner_exec_cpu_policy("requires Linux cgroup v2");
    }
    try_admit_cpu(job_id, requested)
}

pub fn live_cpu_grant(
    _job_id: uuid::Uuid,
) -> Option<homeboy_engine_primitives::resource_usage::CpuGrant> {
    None
}

impl JobCgroup {
    pub fn create(
        _job_id: Option<&str>,
        _process_count_limit: u64,
        _concurrency: u64,
    ) -> io::Result<Option<Self>> {
        Ok(None)
    }

    pub fn create_unlimited(_job_id: &str) -> io::Result<Option<Self>> {
        Ok(None)
    }

    pub fn of_process(_pid: u32) -> io::Result<Option<Self>> {
        Ok(None)
    }

    pub fn for_job(_job_id: &str) -> io::Result<Option<Self>> {
        Ok(None)
    }

    pub fn stop_with_evidence(&self) -> io::Result<Option<String>> {
        Ok(None)
    }

    pub fn join_before_exec(&self, _command: &mut Command) {}

    pub fn kill(&self) {}

    pub fn configure_runner(&self, _process_limit: u64, _concurrency: u64) -> io::Result<()> {
        Ok(())
    }

    pub fn cpu_grant(&self) -> homeboy_engine_primitives::resource_usage::CpuGrant {
        Default::default()
    }

    pub fn members(&self) -> Vec<i32> {
        Vec::new()
    }

    pub fn counters(&self) -> JobCgroupCounters {
        JobCgroupCounters::default()
    }

    pub fn cpu_grant_from(
        &self,
        _counters: &JobCgroupCounters,
    ) -> homeboy_engine_primitives::resource_usage::CpuGrant {
        Default::default()
    }

    pub fn stop(&self) -> io::Result<()> {
        Ok(())
    }
}
