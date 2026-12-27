mod implementation;

#[cfg(unix)]
pub use implementation::shared_cache::SharedRuntimeCache;

pub use implementation::scratch::{
    allocate_scratch, list_scratch, pin_scratch, release_scratch, unpin_scratch, ScratchAllocation,
    ScratchLease, WorkloadScratch, SCRATCH_PRODUCER,
};
pub(crate) use implementation::{
    bind_run_dir_owner, managed_run_temp_dir, mark_run_dir_succeeded, pin_runtime_temp_dir,
    reap_invocation_temp_dirs, retain_failed_run_dir, socket_safe_run_temp_dir,
    teardown_runtime_temp, RuntimeTempPin, TempPlacement,
};
pub use implementation::{
    cleanup_runtime_tmp_bounded, host_runtime_tmp_root, is_workload_scoped_temp_dir,
    process_temp_dir, runtime_temp_dir, runtime_tmp_root, unique_name, CleanupSizeTotals,
    RuntimeTempCleanupOptions, RuntimeTempCleanupOutput, RuntimeTempCleanupRow, RuntimeTempOwner,
    HOST_RUNTIME_TMPDIR_ENV,
};

// Keep implementation references scoped to the engine-owned sibling modules.
#[cfg(test)]
pub(super) use super::{invocation, run_dir};
