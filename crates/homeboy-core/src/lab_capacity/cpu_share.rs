//! The CPU share one job gets, whoever started it (#21172).
//!
//! Agents and Lab gates are pinned to a share of the host the way local gates
//! are pinned to their slot, so tools that size themselves by CPU count
//! (`nproc`, test runners, `make -j`) fit it. Shares may overlap once more
//! jobs run than shares exist: the kernel divides contended CPUs between job
//! cgroups, and the share only bounds how wide one job makes itself.
use std::fs::{self, File, OpenOptions};

/// How many equal shares a `cpus`-CPU host is divided into by default: the
/// default local slot count, one per four CPUs up to four.
pub fn default_cpu_shares(cpus: usize) -> usize {
    (cpus / 4).clamp(1, 4)
}

/// CPUs in one default share of a `cpus`-CPU host.
pub fn default_cpu_share(cpus: usize) -> usize {
    (cpus / default_cpu_shares(cpus)).max(1)
}

const SHARES_DIR: &str = "cpu-shares";

/// The CPUs one agent or Lab gate may use, held until dropped.
#[derive(Debug)]
pub struct CpuShare {
    cpus: Vec<usize>,
    /// The lock that keeps concurrent shares on different CPUs while it can.
    /// The OS releases it when its process dies.
    _place: File,
}

impl CpuShare {
    /// Take a share for work this process is about to start. It is as wide as
    /// this job's `--cpus` grant, else the default share, and at least the
    /// gate weight the job declares. `None` when the share would cover every
    /// CPU this process may use, or the host cannot pin processes.
    pub fn acquire() -> Option<Self> {
        let allowed = super::allowed_cpus();
        let default = default_cpu_share(crate::host_load::host_cpu_count());
        let weight = super::parse_gate_cpu_weight(
            std::env::var(super::LAB_GATE_CPU_WEIGHT_ENV)
                .ok()
                .as_deref(),
        );
        let width = crate::job_cgroup::own_cpu_grant()
            .unwrap_or(default)
            .max(weight.unwrap_or(0));
        share_cpus(&allowed, default, width, 0)?;
        let dir = crate::paths::homeboy_data().ok()?.join(SHARES_DIR);
        fs::create_dir_all(&dir).ok()?;
        for place in 0.. {
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(format!("{place}.lock")))
                .ok()?;
            match lock.try_lock() {
                Ok(()) => {
                    return Some(Self {
                        cpus: share_cpus(&allowed, default, width, place)?,
                        _place: lock,
                    })
                }
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(_)) => return None,
            }
        }
        None
    }

    pub fn cpus(&self) -> &[usize] {
        &self.cpus
    }
}

/// `width` CPUs of `allowed`, starting `place` default shares in and wrapping
/// around. `None` when that is every CPU.
fn share_cpus(allowed: &[usize], default: usize, width: usize, place: usize) -> Option<Vec<usize>> {
    if width >= allowed.len() {
        return None;
    }
    let start = place * default % allowed.len();
    let mut cpus: Vec<_> = allowed
        .iter()
        .cycle()
        .skip(start)
        .take(width)
        .copied()
        .collect();
    cpus.sort_unstable();
    Some(cpus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_spread_over_the_host_then_overlap_and_a_declaration_widens_them() {
        for (cpus, share) in [(1, 1), (4, 4), (8, 4), (18, 4), (32, 8), (128, 32)] {
            assert_eq!(default_cpu_share(cpus), share, "{cpus} CPUs");
        }
        let cpus = (0..32).collect::<Vec<_>>();
        for (width, place, expected) in [
            (8, 0, Some((0..8).collect::<Vec<_>>())),
            (8, 3, Some((24..32).collect())),
            (8, 4, Some((0..8).collect())),
            (16, 1, Some((8..24).collect())),
            (16, 3, Some((0..8).chain(24..32).collect())),
            (32, 0, None),
        ] {
            assert_eq!(share_cpus(&cpus, 8, width, place), expected);
        }
        assert_eq!(share_cpus(&[], 8, 8, 0), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn concurrent_shares_use_different_cpus_and_free_their_place() {
        crate::test_support::with_isolated_home(|_| {
            let Some(first) = CpuShare::acquire() else {
                eprintln!("skipping: one share covers every CPU of this host");
                return;
            };
            let second = CpuShare::acquire().expect("second share");
            assert_ne!(first.cpus(), second.cpus());
            let freed = first.cpus().to_vec();
            drop(first);
            assert_eq!(CpuShare::acquire().expect("freed share").cpus(), freed);
        });
    }
}
