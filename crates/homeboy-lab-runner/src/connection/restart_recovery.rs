//! Restart safety for the runner's one daemon.
//!
//! A refresh restarts the daemon in place: the same state directory under a
//! new lease. Pollers that lost the stopped lease's tunnel must not reattach
//! it while the restart is in flight, and must find the restarted daemon once
//! it is published. Both sides serialize through one runner-scoped recovery
//! lock, and every job, run and artifact routes through the runner's one
//! current session, so publishing the restarted session is the whole rebind.

use super::*;

const RESTART_BUDGET: Duration = Duration::from_secs(5 * 60);

#[derive(serde::Serialize, serde::Deserialize)]
struct RestartState {
    holder_pid: u32,
    phase: String,
    started_at: i64,
    budget_ms: u64,
    previous_lease: String,
}

impl RestartState {
    fn refusal(&self, runner_id: &str) -> Error {
        let mut error = Error::new(
            homeboy_core::error::ErrorCode::InternalUnexpected,
            format!(
                "runner {runner_id} restart {} (holder pid {})",
                self.phase, self.holder_pid
            ),
            serde_json::json!({
                "kind": "runner_restarting",
                "substrate_wait": "runner_restarting",
                "runner_id": runner_id,
                "restart": self,
            }),
        );
        error.retryable = Some(true);
        error
    }

    fn check(&self, runner_id: &str) -> Result<bool> {
        if chrono::Utc::now().timestamp_millis() - self.started_at >= self.budget_ms as i64 {
            return Err(self.refusal(runner_id));
        }
        Ok(true)
    }

    /// Whether a poller still waits on this restart: only while its holder is alive.
    fn in_progress(&self) -> bool {
        self.phase == "restarting"
            && homeboy_engine_primitives::command::process_is_running(self.holder_pid)
    }

    /// An unpublished restart stopped `previous_lease`; only that lease is refused.
    /// A session republished since (for example by `runner connect`) names a
    /// different lease and proceeds, so a failed or abandoned restart never
    /// wedges the runner.
    fn stopped(&self, current_lease: Option<&str>) -> bool {
        self.phase != "published" && current_lease.is_none_or(|lease| lease == self.previous_lease)
    }
}

/// Whether `error` refuses a lease that a finished restart stopped: the restart
/// failed or its holder died, so the recorded daemon is gone and nothing will
/// publish its replacement. The runner's one recovery is a full `connect`,
/// exactly as for an unreachable daemon (#17717).
pub(crate) fn is_abandoned_restart_refusal(error: &Error) -> bool {
    error
        .details
        .get("kind")
        .and_then(serde_json::Value::as_str)
        == Some("runner_restarting")
        && error
            .details
            .get("restart")
            .cloned()
            .and_then(|restart| serde_json::from_value::<RestartState>(restart).ok())
            .is_some_and(|state| state.phase != "published" && !state.in_progress())
}

/// Publish the restart lifecycle under the recovery lock, never runner-state.lock.
/// Failed state remains visible so pollers cannot revive a stopped lease.
pub(crate) fn with_restart<T>(
    runner_id: &str,
    previous_lease: &str,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let root = paths::homeboy()?;
    let directory = crate::runner_state_lock::runner_state_dir_in_root(&root, runner_id);
    let state_path = directory.join("restart-state");
    crate::runner_state_lock::with_observed_lock(
        directory.join("restart-recovery.lock"),
        runner_id,
        "restart_recovery",
        crate::runner_state_lock::LOCK_TIMEOUT,
        || {
            if let Some(state) =
                crate::runner_state_lock::read_durable_json::<RestartState>(&state_path)?
            {
                if state.phase == "restarting" {
                    return state.check(runner_id);
                }
            }
            Ok(false)
        },
        || {
            let mut state = RestartState {
                holder_pid: std::process::id(),
                phase: "restarting".into(),
                started_at: chrono::Utc::now().timestamp_millis(),
                budget_ms: RESTART_BUDGET.as_millis() as u64,
                previous_lease: previous_lease.into(),
            };
            crate::runner_state_lock::write_durable_json(&state_path, &state)?;
            let result = operation().and_then(|value| state.check(runner_id).map(|_| value));
            state.phase = if result.is_ok() {
                "published"
            } else {
                "failed"
            }
            .into();
            crate::runner_state_lock::write_durable_json(&state_path, &state)?;
            match result {
                Ok(value) => Ok(value),
                Err(cause) => {
                    let mut error = state.refusal(runner_id);
                    error.message = format!("{}: {}", error.message, cause.message);
                    error.details["cause"] =
                        serde_json::json!({"message": cause.message, "details": cause.details});
                    Err(error)
                }
            }
        },
    )
}

/// Serialize daemon restart with poller reattachment for one runner.
///
/// `restart_daemon_in_place` holds this lock from the stop of the previous
/// lease until the restarted session is published. A poller that lost its
/// tunnel takes the same lock before reattaching, so it waits for the
/// restarted session instead of reattaching the stopped lease and reporting
/// its job lost. The key is the runner, never a lease: the lease is exactly
/// what changes across the restart.
///
/// Lock order is always this lock, then the runner state lock. Nothing that
/// holds the runner state lock takes this one.
pub(crate) fn with_restart_recovery_lock<T>(
    runner_id: &str,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let config_root = paths::homeboy()?;
    let directory = crate::runner_state_lock::runner_state_dir_in_root(&config_root, runner_id);
    let state_path = directory.join("restart-state");
    crate::runner_state_lock::with_observed_lock(
        directory.join("restart-recovery.lock"),
        runner_id,
        "restart_recovery",
        RESTART_BUDGET,
        || {
            let state = crate::runner_state_lock::read_durable_json::<RestartState>(&state_path)?;
            if let Some(state) = state.filter(RestartState::in_progress) {
                let active = state.check(runner_id)?;
                return Ok(active);
            }
            Ok(false)
        },
        || {
            if let Some(state) =
                crate::runner_state_lock::read_durable_json::<RestartState>(&state_path)?
            {
                // A failed restart must never let a poller reattach the stopped lease.
                let current = read_session(runner_id)?;
                if state.stopped(
                    current
                        .as_ref()
                        .and_then(|s| s.remote_daemon_lease_id.as_deref()),
                ) {
                    return Err(state.refusal(runner_id));
                }
            }
            operation()
        },
    )
}

/// Publish the restarted daemon as the runner's one current session after an
/// in-place restart of `previous_lease`.
///
/// The restarted daemon re-adopted every job, run and artifact from its state
/// directory, and those route through the current session, so nothing is
/// moved: the session the restart connected is the new owner of all of it.
/// Republishing an already-published session is a no-op, so a retried rebind
/// is idempotent. A current session that names neither the stopped lease nor
/// the restarted one belongs to a different daemon, and is never overwritten.
pub(crate) fn rebind_restarted_lease(
    runner_id: &str,
    previous_lease: &str,
    restarted: &RunnerSession,
) -> Result<()> {
    let restarted_lease = restarted
        .remote_daemon_lease_id
        .clone()
        .filter(|lease_id| !lease_id.is_empty())
        .ok_or_else(|| Error::internal_unexpected("restarted daemon session has no lease ID"))?;
    // Remote I/O must stay outside runner-state.lock: only local session
    // validation and publication belong in this critical section.
    crate::runner_state_lock::with_runner_registry_lock(runner_id, || {
        let current = read_session(runner_id)?;
        if current.as_ref() == Some(restarted) {
            return Ok(());
        }
        let current_lease = current
            .as_ref()
            .and_then(|session| session.remote_daemon_lease_id.as_deref());
        if current_lease.is_some_and(|lease| lease != previous_lease && lease != restarted_lease) {
            return Err(Error::validation_invalid_argument(
                "runner",
                format!(
                    "runner session moved to another daemon while lease `{previous_lease}` was restarting; refusing to publish the restarted lease"
                ),
                Some(runner_id.to_string()),
                None,
            ));
        }
        write_session(restarted)
    })
}

/// Persist a freshly reattached tunnel as the runner's current session and
/// return the session it replaced, whose stale tunnel the caller closes.
///
/// A reattachment only refreshes the local tunnel to the daemon the current
/// session already names. It never changes which daemon that is, so a lease
/// that no longer matches the current session is refused.
pub(super) fn persist_reconnected_session(
    runner_id: &str,
    reconnected: &RunnerSession,
) -> Result<RunnerSession> {
    crate::runner_state_lock::with_runner_registry_lock(runner_id, || {
        let current = read_session(runner_id)?.ok_or_else(|| {
            Error::validation_invalid_argument(
                "runner",
                "runner has no current daemon session to reattach",
                Some(runner_id.to_string()),
                None,
            )
        })?;
        if current.remote_daemon_lease_id.is_none()
            || current.remote_daemon_lease_id != reconnected.remote_daemon_lease_id
        {
            return Err(Error::validation_invalid_argument(
                "runner",
                "reattached daemon lease does not match the current daemon session",
                Some(runner_id.to_string()),
                None,
            ));
        }
        if !replace_session_if_matches(&current, reconnected)? {
            return Err(Error::validation_invalid_argument(
                "runner",
                "runner session changed while its tunnel was being reattached",
                Some(runner_id.to_string()),
                None,
            ));
        }
        Ok(current)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn session(lease: &str, tunnel_pid: Option<u32>) -> RunnerSession {
        let mut session = crate::test_support::direct_ssh_session(lease);
        session.runner_id = "runner-a".to_string();
        session.tunnel_pid = tunnel_pid;
        session
    }

    #[test]
    fn rebind_closes_replaced_real_ssh_forward() {
        use std::os::unix::fs::PermissionsExt;
        crate::test_support::with_isolated_home(|root| {
            let bin = root.path().join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let ssh = bin.join("ssh");
            std::fs::write(&ssh, "#!/bin/sh\nexec /bin/sleep 300\n").unwrap();
            std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let old_path = std::env::var_os("PATH").unwrap();
            let path =
                std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old_path)))
                    .unwrap();
            // Command-local PATH avoids affecting concurrently running tests.
            let spawn = || {
                let mut command = std::process::Command::new("ssh");
                command
                    .env("PATH", &path)
                    .args(["-N", "-L", "127.0.0.1:1234:127.0.0.1:5678"]);
                let mut child =
                    super::super::remote_daemon::spawn_tunnel_process(&mut command).unwrap();
                let identity =
                    super::super::remote_daemon::capture_tunnel_identity(&mut child).unwrap();
                (child, identity)
            };
            let (mut old, old_identity) = spawn();
            let (mut new, new_identity) = spawn();
            let mut previous = session("lease-old", Some(old.id()));
            previous.tunnel_process_start_identity = Some(old_identity);
            let mut current = session("lease-new", Some(new.id()));
            current.tunnel_process_start_identity = Some(new_identity);
            write_session(&previous).unwrap();
            rebind_restarted_lease("runner-a", "lease-old", &current).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let exited = loop {
                if old.try_wait().unwrap().is_some() {
                    break true;
                }
                if std::time::Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let current_running = new.try_wait().unwrap().is_none();
            let published = read_session("runner-a").unwrap();
            let _ = old.kill();
            let _ = old.wait();
            let _ = new.kill();
            let _ = new.wait();
            assert!(exited, "rebind leaked the replaced session's SSH forward");
            assert!(current_running, "rebind closed the current forward");
            assert_eq!(published, Some(current));
        });
    }

    /// Lab admission during `runner refresh-homeboy` observes the restarted
    /// session, never the stopped one mid-restart.
    #[test]
    fn lab_admission_observes_the_runner_after_its_restart_publishes() {
        crate::test_support::with_isolated_home(|_| {
            write_session(&session("lease-old", None)).expect("connected session");
            let started = std::sync::Arc::new(std::sync::Barrier::new(2));
            let restarting = started.clone();
            let restart = std::thread::spawn(move || {
                with_restart("runner-a", "lease-old", || {
                    restarting.wait();
                    std::thread::sleep(Duration::from_millis(300));
                    rebind_restarted_lease("runner-a", "lease-old", &session("lease-new", None))
                })
            });
            started.wait();

            // The runner is not registered here, so the observation itself
            // errors; what matters is which session it ran against.
            let _ = crate::lab_selection::status_after_daemon_restart("runner-a");
            let observed = read_session("runner-a").expect("read").expect("session");

            assert_eq!(
                observed.remote_daemon_lease_id.as_deref(),
                Some("lease-new")
            );
            restart
                .join()
                .expect("restart thread")
                .expect("restart publishes");
        });
    }

    /// A finished restart that stopped the recorded lease leaves nothing to
    /// wait for, so admission reconnects like for an unreachable daemon instead
    /// of failing until an operator runs `runner connect` (#17717). A restart
    /// whose holder is still alive keeps its own outcome.
    #[test]
    fn admission_reconnects_past_an_abandoned_restart_of_the_recorded_lease() {
        let dead_pid = {
            let mut child = std::process::Command::new("true").spawn().unwrap();
            let pid = child.id();
            child.wait().unwrap();
            pid
        };
        for (phase, holder_pid, budget_elapsed, reconnects) in [
            ("failed", std::process::id(), false, true),
            ("restarting", dead_pid, false, true),
            ("restarting", std::process::id(), true, false),
        ] {
            crate::test_support::with_isolated_home(|_| {
                write_session(&session("lease-old", None)).expect("connected session");
                let state_path = crate::runner_state_lock::runner_state_dir_in_root(
                    &paths::homeboy().expect("root"),
                    "runner-a",
                )
                .join("restart-state");
                let budget = RESTART_BUDGET.as_millis() as i64;
                let now = chrono::Utc::now().timestamp_millis();
                crate::runner_state_lock::write_durable_json(
                    &state_path,
                    &RestartState {
                        holder_pid,
                        phase: phase.into(),
                        started_at: if budget_elapsed { now - budget } else { now },
                        budget_ms: budget as u64,
                        previous_lease: "lease-old".into(),
                    },
                )
                .expect("restart state");

                let connected = std::cell::Cell::new(false);
                let result = crate::connection::reach_runner_with(
                    "runner-a",
                    |_| Ok(true),
                    |runner_id| with_restart_recovery_lock(runner_id, || Ok(())),
                    |_| {
                        connected.set(true);
                        Ok(())
                    },
                );

                assert_eq!(connected.get(), reconnects, "{phase} by {holder_pid}");
                assert_eq!(result.is_ok(), reconnects, "{phase} by {holder_pid}");
            });
        }
    }

    /// Exercise the same recovery entry point used by transport pollers.
    #[test]
    fn pollers_follow_the_restart_budget_and_outcome() {
        crate::test_support::with_isolated_home(|_| {
            for outcome in ["published", "failed", "timeout"] {
                write_session(&session("lease-old", None)).expect("connected session");
                let failure = outcome != "published";
                let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
                let ready = barrier.clone();
                let (release, released) = std::sync::mpsc::channel();
                let restart = std::thread::spawn(move || {
                    with_restart("runner-a", "lease-old", || {
                        if outcome == "timeout" {
                            let path = crate::runner_state_lock::runner_state_dir_in_root(
                                &paths::homeboy()?,
                                "runner-a",
                            )
                            .join("restart-state");
                            let mut state: RestartState =
                                crate::runner_state_lock::read_durable_json(&path)?
                                    .expect("published restart state");
                            state.started_at -= RESTART_BUDGET.as_millis() as i64;
                            crate::runner_state_lock::write_durable_json(&path, &state)?;
                        }
                        ready.wait();
                        released
                            .recv_timeout(Duration::from_secs(10))
                            .expect("an overdue restart is refused while it holds the lock");
                        // Keep holding the lock while the poller contends for it.
                        std::thread::sleep(Duration::from_millis(100));
                        if failure {
                            return Err(Error::internal_unexpected("simulated restart failure"));
                        }
                        rebind_restarted_lease("runner-a", "lease-old", &session("lease-new", None))
                    })
                });
                barrier.wait();
                let state_path = crate::runner_state_lock::runner_state_dir_in_root(
                    &paths::homeboy().expect("root"),
                    "runner-a",
                )
                .join("restart-state");
                let state: RestartState = crate::runner_state_lock::read_durable_json(&state_path)
                    .expect("restart state")
                    .expect("observable restart");
                assert_eq!(state.phase, "restarting");
                assert_eq!(state.holder_pid, std::process::id());
                assert_eq!(state.previous_lease, "lease-old");
                assert!(state.started_at > 0);
                assert_eq!(state.budget_ms, RESTART_BUDGET.as_millis() as u64);
                // This answer is what keeps a poller waiting past the lock timeout.
                assert_eq!(
                    state.in_progress() && state.check("runner-a").unwrap_or(false),
                    outcome != "timeout"
                );
                if outcome != "timeout" {
                    release.send(()).expect("release restart");
                }
                let observed = with_restart_recovery_lock("runner-a", || read_session("runner-a"));
                let _ = release.send(());
                if failure {
                    let error = observed.expect_err("restart failure refuses old lease");
                    assert_eq!(error.details["kind"], "runner_restarting");
                    assert_eq!(error.retryable, Some(true));
                    assert!(
                        homeboy_core::admission_verdict::AdmissionVerdict::for_error(&error)
                            .is_wait()
                    );
                } else {
                    assert_eq!(
                        observed
                            .expect("wait succeeds")
                            .expect("session")
                            .remote_daemon_lease_id
                            .as_deref(),
                        Some("lease-new")
                    );
                }
                assert_eq!(restart.join().expect("restart thread").is_err(), failure);
            }

            // After the failed restart, a session republished under a new lease
            // (for example by `runner connect`) is not wedged by the stale state.
            write_session(&session("lease-connected", None)).expect("republished session");
            let observed = with_restart_recovery_lock("runner-a", || read_session("runner-a"))
                .expect("republished session proceeds")
                .expect("session");
            assert_eq!(
                observed.remote_daemon_lease_id.as_deref(),
                Some("lease-connected")
            );
        });
    }

    /// The recovery lock is keyed by runner: another runner's restart never
    /// blocks this runner's pollers.
    #[test]
    fn restart_recovery_lock_is_scoped_to_one_runner() {
        crate::test_support::with_isolated_home(|_| {
            with_restart_recovery_lock("runner-a", || {
                with_restart_recovery_lock("runner-b", || Ok(()))
            })
            .expect("independent runners do not contend");
        });
    }

    #[test]
    fn rebinding_a_restarted_lease_publishes_it_once_and_is_idempotent() {
        crate::test_support::with_isolated_home(|_| {
            write_session(&session("lease-old", None)).expect("connected session");
            let restarted = session("lease-new", Some(202));

            rebind_restarted_lease("runner-a", "lease-old", &restarted).expect("rebind");
            rebind_restarted_lease("runner-a", "lease-old", &restarted).expect("rebind again");

            assert_eq!(read_session("runner-a").expect("read"), Some(restarted));
        });
    }

    #[test]
    fn a_rebind_is_refused_over_another_daemon_or_without_a_restarted_lease() {
        crate::test_support::with_isolated_home(|_| {
            let mut leaseless = session("lease-new", None);
            leaseless.remote_daemon_lease_id = None;
            assert!(rebind_restarted_lease("runner-a", "lease-old", &leaseless).is_err());

            let other = session("lease-other", Some(101));
            write_session(&other).expect("another daemon's session");
            let restarted = session("lease-new", Some(202));
            assert!(rebind_restarted_lease("runner-a", "lease-old", &restarted).is_err());
            assert_eq!(read_session("runner-a").expect("read"), Some(other));
        });
    }

    #[test]
    fn a_reattached_tunnel_replaces_only_the_current_session_of_the_same_lease() {
        crate::test_support::with_isolated_home(|_| {
            let current = session("lease-a", Some(101));
            write_session(&current).expect("current session");

            let mut reattached = current.clone();
            reattached.tunnel_pid = Some(202);
            let replaced =
                persist_reconnected_session("runner-a", &reattached).expect("persist reattach");
            assert_eq!(replaced, current);
            assert_eq!(read_session("runner-a").expect("read"), Some(reattached));

            let other = session("lease-b", Some(303));
            assert!(persist_reconnected_session("runner-a", &other).is_err());
            assert_eq!(
                read_session("runner-a")
                    .expect("read")
                    .and_then(|session| session.tunnel_pid),
                Some(202),
                "a different lease never replaces the current session"
            );
        });
    }
}
