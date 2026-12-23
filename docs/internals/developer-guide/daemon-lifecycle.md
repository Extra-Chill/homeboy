# Daemon Lifecycle

A maintainer's map of how the local daemon decides it is alive, who owns which
jobs, and how a stale daemon hands over to its replacement. Operator behavior
(lifetimes, service managers, recovery commands) is documented in
[`homeboy daemon`](../../commands/daemon.md); this page names the code that
owns each decision.

## Files in the state directory

One daemon serves one state directory (`HOMEBOY_DAEMON_STATE_DIR`, normally
`~/.config/homeboy/daemon/`):

| File | Written by | Meaning |
| --- | --- | --- |
| `owner.lock` | the serving daemon | Held for the daemon's whole life. Records the holder's PID, process start identity, and startup token. |
| `state.json` | the serving daemon, while holding `owner.lock` | The lease: lease ID, PID, build identity, endpoint, service manager. |
| `admission.lock` | admissions and lifecycle commands | Fences admission while a lifecycle change runs. |
| `termination.json` | `serve` and `daemon stop` | The last termination evidence. |

At startup, `serve` holds `owner.lock` and sweeps superseded job-store and
legacy generation files before publishing its lease. This also clears abandoned
lease-write temporaries and the retired `state.drain` marker without racing the
lease write. That startup write is the only one; requests read the lease and
never write it. The sweep skips the old
layout if its registry lock or a nested generation's owner lock is held.

## Decisions and their owners

Each question below has one owner. Change the behavior there, and have callers
ask it rather than re-deriving the answer.

| Question | Owner |
| --- | --- |
| Is the daemon alive, fresh, reachable? | `read_status_at_paths` (`daemon/mod.rs`) builds the one `DaemonStatus`. |
| Is the lease's daemon really alive? | The owner lock. A lease its holder did not publish is dead, even if its PID was reused. |
| Which ledger jobs does this daemon answer for? | `JobStore::answers_for` and `active_daemon_job_recovery_evidence` (`api_jobs/store/reconciliation.rs`). |
| What happens to a ledger job across restart? | `JobStore::restart_disposition` (`api_jobs/store/restart_disposition.rs`) supplies startup recovery and status evidence from the same ownership rules. |
| Can it admit new root work? | `DaemonStatus::admits_work`. |
| Does a live daemon need replacement? | `stale_daemon_action` (`daemon/control.rs`), independent of the active job count. |
| Did it outlive its macOS login session? | `login_session.rs`, read by `read_status_at_paths` as `login_session_lost`. |
| Is it shutting down? | The `serve` shutdown flag (SIGINT/SIGTERM or a requested stop). Once set, the daemon stops accepting connections, marks its lease stopping (`replacement_stop`), and workflow drivers yield at the next step boundary for the successor. A step launch that began before the stop records its child before the daemon exits; a later one is refused and left waiting for the successor (`begin_step_spawn`). |
| What should recovery do next? | `recovery_actions::plan_recovery`, named on the wire as a `lifecycle_plan::Plan`. |
| Which recovery commands exist? | `recovery_actions`, which defines each `homeboy daemon *` invocation once, as argv. |
| When does an idle daemon stop itself? | `lifetime.rs`. |
| How are HTTP requests routed? | `router::dispatch` (`daemon/router.rs`). |

## Liveness

Liveness comes from `owner.lock`, not from the lease PID. Only `serve` writes
the lease, and only while it holds the lock. So a free lock with a present
`state.json` proves the lease writer is dead, and a lock held without a live
lease blocks replacement. Homeboy never scans the process table for daemon
candidates.

## Job ownership in a shared ledger

Every daemon run by one Unix user shares one job ledger, whatever its state
directory. A daemon answers for a job in its own daemon scope that carries its
lease, or that carries no lease (no proven owner). A state directory with no
lease answers only for jobs with no lease. A dead generation's in-scope job
awaiting attestation is always reported, because only this scope can attest
it. Those answered-for jobs, and nothing else, count against capacity.

## Replacement

Upgrade restarts the exact stale lease without waiting for work to finish.
There is no drain mode: the old daemon stops through the same shutdown path
SIGTERM uses, and the successor uses the ledger's restart verdict to re-adopt
verified runner children, resume controller checkpoints, re-admit unstarted
work held for admission when it has the durable request, and fail work it
cannot continue. A service manager, when one owns the daemon, starts the
replacement instead of Homeboy spawning another daemon.

In-place runner refresh uses the same ledger evidence for startup handoff.

A daemon whose executable an upgrade replaced stops itself once idle. On that
self-stop it releases its lease and owner lock, then launches `daemon
ensure-running` from the installed binary if admissions or workflows are
waiting and no service manager owns the daemon.

A macOS logout can leave the daemon running without a login session: it and
its children can no longer look up their own user, so every `ssh` fails.
Children inherit the dead session, so the daemon cannot start a working
successor. The next command that ensures a daemon, and can look up its own
user, sees it as stale and restarts it through the path above. Until then steps
waiting for a runner report `controller_login_session_lost`, which does not
count against the runner eligibility budget.

## Recovery

`plan_recovery` reads one `DaemonStatus` and returns both the executable
repair steps and the next lifecycle action: `Blocked`, `Wait`,
`NeedsAttestation`, `Transition`, or `Converged`. `daemon plan`, `daemon
recover`, and status repair text use that verdict. Startup recovery does not
wait for operator attestation: jobs without a recoverable owner, checkpoint,
or retained result fail with a durable cause.
