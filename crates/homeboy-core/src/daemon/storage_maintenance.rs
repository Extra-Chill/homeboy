//! Per-attempt storage the daemon reclaims on its maintenance cadence.
//!
//! Core cannot depend on the cleanup command that owns the per-attempt
//! categories and their retention policy, so that owner registers one bounded
//! reclamation pass here (#18420).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::error::Result;

pub trait StorageMaintenanceProvider: Send + Sync {
    /// Run one bounded pass and report scheduling and health independently.
    fn reclaim(&self, deadline: Instant) -> StorageMaintenanceOutcome;
}

pub struct StorageMaintenanceOutcome {
    /// Whether there is reclamation work to resume promptly.
    pub backlog: bool,
    pub health: Result<()>,
}

struct NoopProvider;

impl StorageMaintenanceProvider for NoopProvider {
    fn reclaim(&self, _deadline: Instant) -> StorageMaintenanceOutcome {
        StorageMaintenanceOutcome {
            backlog: false,
            health: Ok(()),
        }
    }
}

homeboy_engine_primitives::provider_registry! {
    provider: dyn StorageMaintenanceProvider,
    noop: NoopProvider,
    register: pub fn register_storage_maintenance_provider,
    with: pub fn with_provider,
}

/// Total time allotted to one daemon storage maintenance pass.
pub const PASS_BUDGET: Duration = Duration::from_secs(10);
const BACKLOG_PAUSE: Duration = Duration::from_secs(1);
const IDLE_INTERVAL: Duration = Duration::from_secs(60);

/// Run storage passes independently of reconciliation. Dropping or signaling
/// the stop channel interrupts either wait; the daemon bounds the in-flight drain.
pub fn spawn(stop: mpsc::Receiver<()>) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("storage-maintenance".to_string())
        .spawn(move || {
            let _cpu = super::self_report::ThreadGroup::Orchestration.enter();
            while stop.try_recv() == Err(mpsc::TryRecvError::Empty) {
                let mut backlog = false;
                super::observed_daemon_pass("storage", || {
                    let outcome =
                        with_provider(|provider| provider.reclaim(Instant::now() + PASS_BUDGET));
                    backlog = outcome.backlog;
                    outcome.health
                });
                let delay = if backlog {
                    BACKLOG_PAUSE
                } else {
                    IDLE_INTERVAL
                };
                if stop.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        })
        .expect("spawn storage maintenance")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_maintenance_retries_backlog_then_waits_when_idle() {
        struct Passes(mpsc::Sender<Instant>, std::sync::atomic::AtomicBool);

        impl StorageMaintenanceProvider for Passes {
            fn reclaim(&self, deadline: Instant) -> StorageMaintenanceOutcome {
                let _ = self.0.send(deadline);
                let backlog = self.1.swap(false, std::sync::atomic::Ordering::Relaxed);
                StorageMaintenanceOutcome {
                    backlog,
                    // Failure must not suppress the follow-up for productive work.
                    health: if backlog {
                        Err(crate::Error::internal_unexpected("fixture failure"))
                    } else {
                        Ok(())
                    },
                }
            }
        }

        crate::test_support::with_isolated_home(|_| {
            let (passes, observed) = mpsc::channel();
            register_storage_maintenance_provider(Box::new(Passes(passes, true.into())));
            let (stop, stopped) = mpsc::channel();
            let worker = spawn(stopped);
            let first = observed
                .recv_timeout(Duration::from_secs(5))
                .expect("initial pass");
            let second = observed
                .recv_timeout(Duration::from_secs(5))
                .expect("backlog pass");
            assert!(second.duration_since(first) >= BACKLOG_PAUSE);
            let store = crate::observation::ObservationStore::open_initialized().unwrap();
            let health = store
                .coordination_record(super::super::DAEMON_PASS_HEALTH_NAMESPACE, "storage")
                .unwrap()
                .expect("failure recorded despite backlog");
            assert_eq!(health.payload["failure_count"], 1);
            assert_eq!(
                observed.recv_timeout(BACKLOG_PAUSE * 2),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            drop(stop);
            worker.join().expect("maintenance stops during idle wait");
            register_storage_maintenance_provider(Box::new(NoopProvider));
        });
    }
}
