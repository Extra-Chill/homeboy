//! Homeboy's own data-root bytes for reconstructable-artifact admission
//! (Extra-Chill/homeboy#20404).
//!
//! Admission refused small builds while Homeboy itself held more than the
//! shortfall under its data root, and never reclaimed any of it because its
//! only retention pass ran over Git repositories. This module owns the bounded
//! data-root pass admission runs before refusing, and the per-category
//! inventory a refusal reports alongside the command that reclaims it.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use crate::defaults::RetentionConfig;
use crate::observation::runs_service::{retain_terminal_runs, TerminalRunRetentionOptions};
use crate::observation::TerminalRunAgePolicy;

/// Data-root cleanup categories the refusal's prune command applies. Each is
/// already part of the unattended `cleanup automatic-retention` sweep.
pub(crate) const DATA_ROOT_PRUNE_CATEGORIES: &str =
    "runtime-tmp,terminal-runs,persisted-run-artifacts,orphaned-artifact-bytes";

/// Upper bound on the inventory walk a refusal performs. A data root holding
/// tens of gigabytes must not turn a refusal into a long stall; partial totals
/// are reported as lower bounds.
const HOLDINGS_WALK_BUDGET: Duration = Duration::from_secs(3);

/// Arguments of the exact command that reclaims the reported holdings.
pub(crate) fn data_root_prune_args() -> [&'static str; 6] {
    [
        "--placement",
        "local",
        "cleanup",
        "--include",
        DATA_ROOT_PRUNE_CATEGORIES,
        "--apply",
    ]
}

/// One bounded retention pass over Homeboy's own data root: reconstructable
/// runtime temp, then terminal runs (and their artifacts) past retention.
/// Each owner keeps its own safety checks; a busy or failing owner only means
/// less was reclaimed, which the caller observes by remeasuring.
pub(crate) fn reclaim_data_root(retention: &RetentionConfig, deadline: Option<SystemTime>) {
    let _ = super::run_automatic_runtime_temp_retention(deadline);
    if deadline.is_some_and(|deadline| SystemTime::now() >= deadline) {
        return;
    }
    let _ = retain_terminal_runs(
        TerminalRunRetentionOptions {
            apply: true,
            age_policy: TerminalRunAgePolicy::configured(retention.terminal_run_days),
            limit: retention.limit.clamp(1, 1000),
            cursor: None,
            deadline,
        },
        |_| {},
    );
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DataRootCategory {
    pub name: String,
    pub bytes: u64,
}

/// Allocated bytes under the data root, by top-level entry, largest first.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct DataRootHoldings {
    pub data_root: String,
    pub total_bytes: u64,
    /// False when the walk budget ran out; totals are then lower bounds.
    pub complete: bool,
    pub categories: Vec<DataRootCategory>,
}

impl DataRootHoldings {
    pub(crate) fn measure(data_root: &Path) -> Self {
        use super::path_usage::{measure_path, PathUsageOptions};

        let deadline = Instant::now() + HOLDINGS_WALK_BUDGET;
        let mut complete = true;
        let mut categories = Vec::new();
        for entry in fs::read_dir(data_root).into_iter().flatten().flatten() {
            let measured = measure_path(
                &entry.path(),
                PathUsageOptions {
                    deadline: Some(deadline),
                    ignore_errors: true,
                    dedupe_hard_links: true,
                    ..Default::default()
                },
            );
            let Ok(measured) = measured else {
                complete = false;
                continue;
            };
            complete &= measured.pending.is_empty() && measured.errors == 0;
            categories.push(DataRootCategory {
                name: entry.file_name().to_string_lossy().into_owned(),
                bytes: measured.usage.allocated_bytes,
            });
        }
        categories.sort_by(|left, right| {
            right
                .bytes
                .cmp(&left.bytes)
                .then_with(|| left.name.cmp(&right.name))
        });
        Self {
            data_root: data_root.display().to_string(),
            total_bytes: categories.iter().map(|category| category.bytes).sum(),
            complete,
            categories,
        }
    }

    /// One-line operator summary, e.g. `runtime 18 GiB, artifacts 14 GiB`.
    pub(crate) fn hint(&self) -> String {
        const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
        let bound = if self.complete { "" } else { "at least " };
        let by_category = self
            .categories
            .iter()
            .filter(|category| category.bytes > 0)
            .take(8)
            .map(|category| format!("{} {} bytes", category.name, category.bytes))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "Homeboy itself holds {bound}{} bytes ({:.1} GiB) under its data root {}{}. Reclaim its reconstructable runtime temp, terminal runs and run artifacts past retention with `homeboy {}`.",
            self.total_bytes,
            self.total_bytes as f64 / GIB,
            self.data_root,
            if by_category.is_empty() {
                String::new()
            } else {
                format!(": {by_category}")
            },
            data_root_prune_args().join(" "),
        )
    }
}
