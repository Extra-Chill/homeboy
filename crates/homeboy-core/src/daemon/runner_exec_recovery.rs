//! Daemon-driven finishing of interrupted runner execs (#21277).
//!
//! A detached `runner exec`, or one whose controller process ended first, has
//! no local process left to record its result. The runner layer owns reading
//! the job and saving the result; the daemon supplies the cadence and a thread
//! of its own, so a slow runner cannot delay another daemon pass.

use std::cell::Cell;
use std::sync::mpsc;
use std::time::Duration;

use crate::error::Result;

const RECOVERY_INTERVAL: Duration = Duration::from_secs(30);

pub trait RunnerExecRecoveryProvider: Send + Sync {
    /// Save the result of every interrupted runner exec whose job has ended.
    /// `stopping` turns true once the daemon shuts down; the pass then returns
    /// before its next read or promotion.
    fn finish_interrupted(&self, stopping: &dyn Fn() -> bool) -> Result<()>;
}

struct NoopProvider;

impl RunnerExecRecoveryProvider for NoopProvider {
    fn finish_interrupted(&self, _stopping: &dyn Fn() -> bool) -> Result<()> {
        Ok(())
    }
}

homeboy_engine_primitives::provider_registry! {
    provider: dyn RunnerExecRecoveryProvider,
    noop: NoopProvider,
    register: pub fn register_runner_exec_recovery_provider,
    with: fn with_provider,
}

pub(super) fn spawn(shutdown: mpsc::Receiver<()>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // The stop message arrives once, so remember having seen it.
        let stopped = Cell::new(false);
        let stopping = || {
            if shutdown.try_recv() != Err(mpsc::TryRecvError::Empty) {
                stopped.set(true);
            }
            stopped.get()
        };
        while !stopping() {
            super::observed_daemon_pass("runner_exec_recovery", || {
                with_provider(|provider| provider.finish_interrupted(&stopping))
            });
            if stopped.get()
                || shutdown.recv_timeout(RECOVERY_INTERVAL) != Err(mpsc::RecvTimeoutError::Timeout)
            {
                return;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct WaitsForStop(mpsc::SyncSender<()>);

    impl RunnerExecRecoveryProvider for WaitsForStop {
        fn finish_interrupted(&self, stopping: &dyn Fn() -> bool) -> Result<()> {
            self.0.send(()).unwrap();
            while !stopping() {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(stopping(), "a stop stays observed after its one message");
            Ok(())
        }
    }

    /// Nothing else in this crate runs the helper, so replacing the
    /// process-wide provider here affects no other test.
    #[test]
    fn shutdown_ends_a_running_pass_and_its_thread() {
        crate::test_support::with_isolated_home(|_| {
            let (started, running) = mpsc::sync_channel(1);
            register_runner_exec_recovery_provider(Box::new(WaitsForStop(started)));
            let (stop, stopped) = mpsc::channel();
            let helper = spawn(stopped);
            running.recv().expect("the pass runs at startup");
            stop.send(()).unwrap();
            helper.join().expect("helper ends");
            register_runner_exec_recovery_provider(Box::new(NoopProvider));
        });
    }
}
