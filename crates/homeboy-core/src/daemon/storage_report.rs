//! What fills the daemon's disk, written to its log soon after start and then
//! once a day. Category sizes are the ones automatic retention recorded; this
//! module never walks a directory.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use crate::cleanup::measured_category_sizes;
use crate::observation::disk_budget::disk_budget;
use crate::observation::ObservationStore;
use crate::{Error, Result};

const FIRST_REPORT: Duration = Duration::from_secs(60);
const REPORT_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) fn spawn(stop: mpsc::Receiver<()>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut wait = FIRST_REPORT;
        while stop.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout) {
            let line = storage_line(SystemTime::now()).unwrap_or_else(|error| {
                format!("homeboy daemon: storage unavailable: {}", error.message)
            });
            eprintln!("{} {line}", chrono::Utc::now().to_rfc3339());
            wait = REPORT_INTERVAL;
        }
    })
}

/// Usage of the filesystem holding the data directory. A value that was not
/// measured is left out, never shown as zero.
pub(super) fn storage_line(now: SystemTime) -> Result<String> {
    let data = crate::paths::homeboy_data()?;
    let budget = disk_budget(
        &data,
        "Homeboy data",
        "filesystem capacity is not available on this platform",
    );
    let (Some(total), Some(free)) = (budget.total_bytes, budget.available_bytes) else {
        return Err(Error::internal_unexpected(
            budget.warning.unwrap_or_default(),
        ));
    };
    let mut line = format!("homeboy daemon: storage total_bytes={total} free_bytes={free}");
    if let (Some(total), Some(free)) = (budget.total_inodes, budget.available_inodes) {
        line += &format!(" total_inodes={total} free_inodes={free}");
    }

    let now_ms = homeboy_engine_primitives::clock::unix_ms(now);
    let mut remainder = total.saturating_sub(free);
    for (category, size) in measured_category_sizes(&ObservationStore::open_readonly()?)? {
        let mut on_this_filesystem = size
            .bytes_by_root
            .iter()
            .filter(|(root, _)| same_filesystem(Path::new(root), &data))
            .map(|(_, bytes)| *bytes)
            .peekable();
        if on_this_filesystem.peek().is_none() {
            continue;
        }
        let bytes: u64 = on_this_filesystem.sum();
        let age = now_ms.saturating_sub(size.measured_unix_ms) / 1000;
        line += &format!(" {category}_bytes={bytes} {category}_age_s={age}");
        remainder = remainder.saturating_sub(bytes);
    }
    Ok(line + &format!(" remainder_bytes={remainder}"))
}

#[cfg(unix)]
fn same_filesystem(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(left), std::fs::metadata(right)) {
        (Ok(left), Ok(right)) => left.dev() == right.dev(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_filesystem(left: &Path, _right: &Path) -> bool {
    left.exists()
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::cleanup::{
        begin_automatic_retention_pass, run_automatic_cargo_retention, AutomaticRetentionKind,
    };
    use crate::observation::disk_budget::{
        test_seam::override_disk_capacity_for_test, FilesystemCapacity,
    };
    use crate::test_support::{with_isolated_home, EnvVarGuard};

    #[test]
    fn storage_line_reports_recorded_sizes_their_age_and_the_remainder() {
        with_isolated_home(|home| {
            const TOTAL: u64 = 4 << 40;
            const FREE: u64 = 3 << 40;
            let data = crate::paths::homeboy_data().unwrap();
            let cargo = data.join("cargo-fixture");
            let _cargo_root = EnvVarGuard::set("HOMEBOY_CARGO_TARGET_ROOT", &cargo);
            let _capacity = override_disk_capacity_for_test(
                home.path(),
                FilesystemCapacity {
                    total_bytes: Some(TOTAL),
                    available_bytes: Some(FREE),
                    total_inodes: 1_000_000,
                    available_inodes: 900_000,
                },
            );
            let lease =
                crate::cleanup::acquire_isolated_cargo_target("repo", home.path(), None).unwrap();
            std::fs::write(lease.target_dir().join("artifact"), vec![b'x'; 5000]).unwrap();

            // Runtime temp and leaked test homes are never measured here.
            run_automatic_cargo_retention(None).unwrap();
            let mut pass = begin_automatic_retention_pass(
                ObservationStore::open_initialized().unwrap(),
                AutomaticRetentionKind::Controller,
                SystemTime::now(),
            )
            .unwrap()
            .unwrap();
            // Bytes on another filesystem are not part of this one's usage.
            pass.set_category_size(
                "release_artifacts",
                BTreeMap::from([
                    (data.display().to_string(), 3000),
                    ("/proc".to_string(), 99),
                ]),
            );
            pass.finish("completed", None).unwrap();

            let later = SystemTime::now() + Duration::from_secs(7200);
            let line = storage_line(later).unwrap();
            let fields: BTreeMap<&str, u64> = line
                .strip_prefix("homeboy daemon: storage ")
                .unwrap()
                .split(' ')
                .map(|field| field.split_once('=').unwrap())
                .map(|(name, value)| (name, value.parse().unwrap()))
                .collect();
            let cargo_age = fields["shared_cargo_targets_age_s"];
            let release_age = fields["release_artifacts_age_s"];
            assert!((7200..7260).contains(&cargo_age), "{line}");
            assert!((7200..7260).contains(&release_age), "{line}");
            assert_eq!(
                fields,
                BTreeMap::from([
                    ("total_bytes", TOTAL),
                    ("free_bytes", FREE),
                    ("total_inodes", 1_000_000),
                    ("free_inodes", 900_000),
                    ("shared_cargo_targets_bytes", 5000),
                    ("shared_cargo_targets_age_s", cargo_age),
                    ("release_artifacts_bytes", 3000),
                    ("release_artifacts_age_s", release_age),
                    ("remainder_bytes", TOTAL - FREE - 8000),
                ])
            );
        });
    }
}
