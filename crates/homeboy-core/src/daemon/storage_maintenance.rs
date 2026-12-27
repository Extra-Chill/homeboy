//! Per-attempt storage the daemon reclaims on its maintenance cadence.
//!
//! Core cannot depend on the cleanup command that owns the per-attempt
//! categories and their retention policy, so that owner registers one bounded
//! reclamation pass here (#18420).

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::error::Result;

pub trait StorageMaintenanceProvider: Send + Sync {
    /// Run one bounded pass. Return true if there is work to resume promptly.
    fn reclaim(&self, deadline: Instant) -> Result<bool>;
}

struct NoopProvider;

impl StorageMaintenanceProvider for NoopProvider {
    fn reclaim(&self, _deadline: Instant) -> Result<bool> {
        Ok(false)
    }
}

homeboy_engine_primitives::provider_registry! {
    provider: dyn StorageMaintenanceProvider,
    noop: NoopProvider,
    register: pub fn register_storage_maintenance_provider,
    with: pub fn with_provider,
}

const PASS_BUDGET: Duration = Duration::from_secs(10);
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
                    backlog =
                        with_provider(|provider| provider.reclaim(Instant::now() + PASS_BUDGET))?;
                    Ok(())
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
            fn reclaim(&self, deadline: Instant) -> Result<bool> {
                let _ = self.0.send(deadline);
                Ok(self.1.swap(false, std::sync::atomic::Ordering::Relaxed))
            }
        }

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
        assert_eq!(
            observed.recv_timeout(BACKLOG_PAUSE * 2),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        drop(stop);
        worker.join().expect("maintenance stops during idle wait");
        register_storage_maintenance_provider(Box::new(NoopProvider));
    }
}
