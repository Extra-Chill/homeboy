//! Replacement execution fencing belongs at command start, not gate admission.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use homeboy_core::Result;

type Start = Box<dyn FnOnce() -> Result<()>>;
type Submitted = Rc<dyn Fn(&str, &str, &serde_json::Value) -> Result<()>>;
type OwnedSubmitted = Rc<dyn Fn(&str, &str, &str) -> Result<()>>;

thread_local! {
    static FRESH_DISPATCH_GUARD: RefCell<Option<homeboy_core::Error>> = RefCell::new(None);
    static BEFORE_COMMAND: RefCell<Option<Start>> = RefCell::new(None);
    static ON_JOB_SUBMITTED: RefCell<Option<Submitted>> = RefCell::new(None);
    static ON_OWNED_JOB_SUBMITTED: RefCell<Option<OwnedSubmitted>> = RefCell::new(None);
    static BASE_REPLAY: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn with_command_start<T>(start: Start, operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<Start>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BEFORE_COMMAND.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(BEFORE_COMMAND.with(|slot| slot.replace(Some(start))));
    operation()
}

/// A finished gate receipt may be adopted, but never start a fresh candidate
/// gate when interrupted execution still requires operator authorization.
pub(crate) fn with_fresh_dispatch_guard<T>(
    error: Option<homeboy_core::Error>,
    operation: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<homeboy_core::Error>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FRESH_DISPATCH_GUARD.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(FRESH_DISPATCH_GUARD.with(|slot| slot.replace(error)));
    operation()
}

pub(super) fn check_fresh_dispatch() -> Result<()> {
    if base_replay_active() {
        return Ok(());
    }
    FRESH_DISPATCH_GUARD.with(|slot| slot.borrow().clone().map_or(Ok(()), Err))
}

/// Called only after refusable local preflight, immediately before spawning a
/// gate (or handing it off to a remote execution owner). At most once per round.
pub fn before_command_start() -> Result<()> {
    let start = BEFORE_COMMAND.with(|slot| slot.borrow_mut().take());
    if let Some(start) = start {
        start()?;
    }
    Ok(())
}

/// Differential probes are not candidate verification jobs. In an ordered
/// round they must not start or update a replacement gate's recovery fence.
pub(crate) fn without_candidate_tracking<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<Start>, Option<Submitted>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BEFORE_COMMAND.with(|slot| *slot.borrow_mut() = self.0.take());
            ON_JOB_SUBMITTED.with(|slot| *slot.borrow_mut() = self.1.take());
        }
    }
    let _restore = Restore(
        BEFORE_COMMAND.with(|slot| slot.take()),
        ON_JOB_SUBMITTED.with(|slot| slot.take()),
    );
    with_fresh_dispatch_guard(None, operation)
}

/// Run `operation` as a base replay: every gate it starts replays a failed
/// gate on the immutable base, and its durable progress says so (#19676).
pub(crate) fn with_base_replay<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            BASE_REPLAY.with(|replay| replay.set(self.0));
        }
    }
    let _restore = Restore(BASE_REPLAY.with(|replay| replay.replace(true)));
    operation()
}

/// Whether the gate starting on this thread is a base replay rather than
/// candidate verification.
pub(crate) fn base_replay_active() -> bool {
    BASE_REPLAY.with(Cell::get)
}

/// Run `operation` with `submitted` recording each runner job a gate hands
/// to a remote daemon, so recovery can find the job after a controller that
/// died before it saw the job start (#18709).
pub(crate) fn with_job_submission<T>(submitted: Submitted, operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<Submitted>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ON_JOB_SUBMITTED.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(ON_JOB_SUBMITTED.with(|slot| slot.replace(Some(submitted))));
    operation()
}

/// Track process ownership independently of candidate recovery, including
/// jobs for base replays and preflight.
pub(crate) fn with_owned_job_submission<T>(
    submitted: OwnedSubmitted,
    operation: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<OwnedSubmitted>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ON_OWNED_JOB_SUBMITTED.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(ON_OWNED_JOB_SUBMITTED.with(|slot| slot.replace(Some(submitted))));
    operation()
}

pub fn owned_job_submitted(runner_id: &str, job_id: &str, controller_run_id: &str) -> Result<()> {
    let submitted = ON_OWNED_JOB_SUBMITTED.with(|slot| slot.borrow().clone());
    if let Some(submitted) = submitted {
        submitted(runner_id, job_id, controller_run_id)?;
    }
    Ok(())
}

/// Called once a remote daemon has accepted a gate job, before the controller
/// waits for it to leave the daemon's queue. The daemon records the job's
/// start itself; this durable job id is how recovery reads that record.
/// `submission` is what the transport needs to read the finished job's
/// receipt back, so recovery can adopt its verdict (#18727).
pub fn job_submitted(runner_id: &str, job_id: &str, submission: &serde_json::Value) -> Result<()> {
    let submitted = ON_JOB_SUBMITTED.with(|slot| slot.borrow().clone());
    match submitted {
        Some(submitted) => submitted(runner_id, job_id, submission),
        None => Ok(()),
    }
}
