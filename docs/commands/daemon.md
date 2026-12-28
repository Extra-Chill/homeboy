# `homeboy daemon`

Run and inspect the local-only Homeboy HTTP API daemon.

## Synopsis

```sh
homeboy daemon <COMMAND>
```

## Subcommands

- `ensure-running` — return the live, fresh daemon, or start or replace one in the background
- `serve` — run the daemon in this process (what a service manager's unit runs)
- `stop` — gracefully stop the background daemon recorded in the state file
- `restart` — stop the daemon and start its replacement, failing unless the replacement re-adopted every job left in flight (listed as `readopted_job_ids`). Work in flight survives a plain `stop` too, but nothing drives it until a command starts a new daemon; read-only commands such as `status` and `runs list` do not.
- `status` — show bounded daemon health, active jobs, blockers, and recovery actions; use `--full` for complete evidence
- `recover` — resolve and run the right recovery from the current status report
- `plan` — print the one next lifecycle action (read-only; schema `homeboy/daemon-lifecycle-plan/v1`)

## Daemon lifetime

Automatically started daemons (`ensure-running`, including managed WorkJob
launches) stop after **300 seconds with no active durable jobs**. The daemon
enforces this itself: a `serve` launched with a startup token and not run by a
service manager polls its own lease about once a second, and while it has no
active jobs in its scope and its launcher has exited, the idle window runs.
When it lapses, the daemon takes the lifecycle lock and admission fence that
`daemon stop` takes, re-checks that the lease is still its own and still idle,
and drains through the same path as SIGTERM. If a lifecycle command holds the
lock, it retries after another idle window. A daemon whose binary was
replaced stops promptly even with jobs in flight. Its successor uses the same
ledger to recover those jobs; a CLI-launched daemon arranges the handoff if
work is outstanding. A daemon whose state directory was removed stops at once.

`serve` is an explicitly resident launch, appropriate for services. Set
`HOMEBOY_DAEMON_IDLE_TIMEOUT_SECS` to a positive number to select another idle
window for a CLI-launched daemon, or `0` for a resident launch (for example
`HOMEBOY_DAEMON_IDLE_TIMEOUT_SECS=0 homeboy daemon ensure-running` for
workflow cadences). A
`serve` started directly by a service manager lives as long as that manager
keeps it, and runs none of the self-stop checks above. A `serve` started by
hand with no startup token stays resident too.

Every `serve` drains on SIGINT and SIGTERM: it finishes the responses it owns,
releases its lease, and records a `clean_stop` termination.

## One process, `daemon.log`, and termination evidence

A daemon is one process. The CLI launches `homeboy daemon serve` directly,
detached, with a startup token in argv and environment; the launched PID is
the lease PID, and nothing else waits on it. Stopping signals that exact PID
after revalidating its lease and startup token, escalating from SIGTERM to
SIGKILL.

The daemon's stdout and stderr are appended to `<state-dir>/daemon.log`, which
the launching CLI opens. A launch truncates the file first once it has grown
past 4 MiB; it is never rotated. When a launch fails, the startup error's
`daemon_log` detail carries a bounded, redacted tail of what that launch wrote.

Storage maintenance runs independently of the orchestration tick. It follows
up after a short pause when a bounded category has work left after reclaiming
storage or making more than token progress inside an admitted dependency tree.
A pass that only pages through retained inventory or advances a tree by one
entry saves its cursors and waits the usual minute.

The daemon also logs its own cost there:

- Every five minutes, a `usage` line for that interval: CPU as a percentage of
  one core, current RSS, storage bytes read and written, requests served, and
  live jobs. Reaped children are not counted, and a value the platform does not
  report is left out. On Linux the line ends with the same CPU split by thread
  group: `request_cpu_percent` (accepting and answering requests),
  `job_cpu_percent` (job supervisors and workers), `orchestration_cpu_percent`
  (the orchestration tick, work intent delivery, and storage maintenance), and `other_cpu_percent`
  for the rest, including helper threads that a group's threads start.
- A `slow request` line for a request that took more than one second, with ids
  replaced by `:id` and the query dropped. Job watches and artifact downloads
  are excluded, and each route is logged at most once every five minutes.
- A `storage` line one minute after start and then once a day, for the
  filesystem that holds the Homeboy data directory: total and free bytes and
  inodes, then `<category>_bytes` and `<category>_age_s` (seconds since it was
  measured) for each cleanup category with a recorded size, and
  `remainder_bytes`, the used bytes no category accounts for. The line never
  measures anything itself. The sizes are what the last complete automatic
  retention pass left in place for `shared_cargo_targets`, `runtime_tmp`
  (managed runs only), `leaked_test_homes`, and `release_artifacts`. A category
  that has no recorded size, or is on another filesystem, is left out and any
  bytes it holds here stay in the remainder. Compare lines from different days
  to see what grew.

`termination.json` holds the last termination evidence: `classification`
(`clean_stop` or `unexpected_exit`), `observed_at`, `lease_id`, `pid`,
`binary_identity`, `active_jobs`, `resource_evidence`, `os_evidence`, and
`stop_requested`. `serve` records its own clean stop and `daemon stop` records
the stop it requested. An unexpected exit is a dead PID behind a stale lease;
no exit status or output is recorded, so look in `daemon.log`.

## After a macOS logout

A daemon that outlives the login session it started in cannot look up its own
user, so its `ssh` connections fail. `daemon status` reports it as
`login_session_lost`. The next `homeboy` command that needs the daemon, such as
`daemon ensure-running`, replaces it and running work is re-adopted. Until then,
steps waiting for a runner report `controller_login_session_lost` and keep their
eligibility budget. Processes the old daemon already started stay in the ended
session.

## Service-managed daemons

A `serve` whose parent is systemd with `INVOCATION_ID` set, or launchd with
`XPC_SERVICE_NAME` set, records that manager in its lease (`service_manager`:
`systemd` or `launchd`). No configuration is involved. Leases written before
this field existed read as unmanaged.

Only the manager starts or replaces a service-managed daemon. Homeboy never
spawns another daemon beside it:

- `daemon ensure-running` returns a fresh managed daemon as it is.
- `daemon ensure-running` and `homeboy upgrade` restart a stale managed daemon
  in place. They send SIGTERM to the exact leased process and wait for the
  manager's replacement lease to report the expected build. If no replacement
  appears, the command fails instead of starting one. The unit must restart on
  exit (for example `Restart=always`).
- A process still running the build from before an upgrade does not restart a
  compatible daemon over the build difference, managed or not. A command that
  needs the daemon to run its exact build fails with `daemon.stale_capability`
  and leaves the daemon running; run it again to use the installed build.
- `daemon status` and `daemon plan` name the owning manager. If another
  `daemon serve` lost the owner lock to the current holder, status reports it
  as `competing_serve` (the contender, its manager, and the holder that
  refused it) for as long as that holder is current.

Ownership is also retained in `<state-dir>/service-manager-owner`, independently
of the lease and lock. During a manager's restart delay (even with a missing
lease and free lock), CLI auto-start refuses to take over. If intentionally
switching to CLI-managed operation, first disable the service and stop its
daemon, then remove only this ownership marker; do not delete the job store.

CLI-spawned daemons use an allowlisted environment: user/home and executable
search paths, temporary and XDG directories, locale/timezone, Homeboy root
overrides, and the explicit `HOMEBOY_SESSION_SEND_COMMAND` service contract.
Startup token, idle timeout, and launcher identity are set by Homeboy itself.
Caller context, thread/run/requester identity, service-manager identity, and
arbitrary ambient variables are not inherited. Credentials needed by a sender
must be configured by the sender rather than borrowed from a launching session.

On any host, while a live or starting daemon holds `owner.lock`, every start
path refuses to spawn another daemon. The serving daemon records its holder
identity (PID, process start identity, startup token) in `owner.lock`, and
`daemon status` derives liveness from it as `owner_lock`: a free lock with a
present `state.json` proves the lease writer is dead; a held lock names the
live owner. Holding the lock without a live lease blocks replacement. A process
table entry alone never establishes ownership of a daemon state directory.

## One daemon store

Homeboy runs one local daemon per state directory, with one durable SQLite job
store. The state directory is `HOMEBOY_DAEMON_STATE_DIR` when set, otherwise
`<config root>/daemon` (normally `~/.config/homeboy/daemon/`). It must be an
absolute path; a relative one is refused rather than resolved against the
current directory. The lease (`state.json`), `owner.lock`, and `admission.lock`
live in that directory; daemons for the same Homeboy store share the SQLite job
ledger.

On Linux, local clients such as `homeboy runs list --kind workflow` and
`homeboy workflow cancel` don't need to export `HOMEBOY_DAEMON_STATE_DIR` when
there is no daemon in the default directory and exactly one service-managed
peer on the same store has a known state directory and a live, usable lease.
The client connects to that daemon without starting another one. If it cannot
select a usable peer, a read-only lookup checks the default lease, and a
command that would start another daemon is still refused while a managed peer
serves the store. Set `HOMEBOY_DAEMON_STATE_DIR` to the intended service's
absolute state directory to select it explicitly. An explicit directory is
never redirected.

Daemon lifecycle commands such as `daemon ensure-running`, `daemon stop`, and
`daemon recover` still act only on their configured state directory.

The main continuity mechanism is restart-resume: a replacement daemon in the
same directory recovers its scope's controller jobs at startup and re-adopts
still-running step-job children.

While a service-managed daemon serves the store, Homeboy refuses to spawn
another daemon on it, so a stopped daemon in a different state directory gets
no replacement. The managed daemon recovers that scope's active jobs instead,
at startup and on its periodic maintenance: it moves them into its own scope
and runs the same [startup recovery](#startup-recovers-its-dead-predecessor).
It does so only when the other daemon is proven gone: its `owner.lock` file
exists and is free, no live daemon on the store serves that directory, and no
service manager owns its restart. A live, starting or unverifiable scope is
left alone. The live-daemon check reads Linux `/proc`, so other platforms never
adopt another scope.

## Controller completion custody

Controller drivers execute once; result persistence is a separate operation.
A terminal winner is immutable: a delayed success, failure, or cancellation
writer observes that winner without rewriting the queue or appending events.

Before publishing a terminal queue snapshot, the store durably records the
public completion and exact execution claim in its existing SQLite index. If
the snapshot write fails, this completion ledger owns the result and the
finished worker exits. Startup and periodic maintenance retry bounded batches
of terminal projections rather than resuming completed driver side effects.
Blocked entries rotate behind other completions. The retained-owner resource
report includes the ledger's pending count and payload bytes.

Cancellation recorded before completion retains priority. Once completion
custody is durable, a new cancellation request reports that terminal
persistence is pending instead of reopening finished execution.

If storage cannot record either the terminal projection or completion custody,
the one existing worker remains fail-closed with backoff capped at 30 seconds.
Permanent transition/ownership rejections exit immediately. This bounds retry
rate without pretending that unavailable storage durably recorded an outcome.

## Recovery dispatch

`homeboy daemon status` is a bounded operator projection by default. It reports
daemon liveness, reachability, build freshness, active-job summaries,
replacement blockers, and exact authorized recovery commands. It includes only
ownership-relevant coordinates. Use `homeboy daemon status --full` to inspect
the complete state, runtime-path, termination, and job-recovery evidence.

`homeboy daemon status` already computes the repair its own evidence
authorizes and reports it as `freshness.repair_plan`. `homeboy daemon recover`
is the dispatcher for that plan: the status resolves the store, lease, and
protected jobs. Before mutation, recovery re-reads that same authority identity
and refuses with `stale_daemon_recovery_plan` and a dry-run handoff if the
authority or protected job set changed. A restartable stale daemon is replaced
in place through `daemon ensure-running`. After `--yes` applies every
step, a final authoritative status read must prove the selected daemon fresh
before the command succeeds. Nothing is transcribed by hand between commands.

```sh
homeboy daemon recover            # resolve and print the plan (default)
homeboy daemon recover --yes      # resolve and run it
```

Dry run is the default because recovery mutates the daemon that owns the
caller's durable jobs. The output carries the resolved `plan` (each step with
its code, its rendered command, and its argv), the `stale_reason_code` it
matched, the `store_path` and `lease_id` that own that plan, and `next_command`.
A preview, blocked recovery, stale plan, stale postcondition, or unavailable
postcondition read returns a nonzero structured outcome while preserving the
plan and any applied-step evidence.

A report the evidence authorizes nothing for does not produce an empty plan. It
produces the read-only `daemon_diagnose` step and `blocked_on`, stating in the
evidence's own words why no mutation was resolved.

One planner decides both the executable steps and the single next lifecycle
action. `recover` reports that action as `lifecycle_plan`, and `homeboy daemon
plan` prints it: `converged`, `transition` (the authorized repair),
`needs_attestation` (the exact dead-generation jobs startup recovery could not
prove gone before a successor starts), `wait`, or `blocked`. `recover` is the only
recovery verb. When a service-managed daemon on the same store would refuse the
start, the plan is `blocked` and names that daemon's service and pid instead of
`ensure-running`.

### Startup recovers its dead predecessor

Only the daemon holding `owner.lock` writes `state.json`. So while a `serve`
holds the lock, every other lease stamped on a job in its scope belongs to a
generation that is gone, whether or not that generation's `state.json`
survived. Right after it publishes its own lease, and before it resumes
controller jobs, a starting daemon reconciles every active job in its scope
whose lease is not its own:

- staged direct `runner.exec` jobs are requeued under the new lease;
- runner children with a verified start identity are re-adopted without
  restarting the child. Progress, command output, and heartbeats resume while
  it runs, and retained results are settled. Without the redaction record,
  only heartbeats resume. The saved heartbeat-only stall timeout and sampled
  resource limits resume without using the replacement daemon's settings.
  The stall window starts over at takeover, and caught-up progress counts.
  If the saved policy is missing or unreadable, the job records that neither
  protection resumed; existing kernel cgroup limits still apply if present;
- resumable controller jobs resume through their drivers;
- jobs the successor cannot continue fail with a durable cause. Failure to
  verify a process does not authorize signaling it.

Jobs of another daemon scope in the shared ledger are not touched, except a
proven-dead scope's jobs by a [service-managed daemon](#one-daemon-store). The
ledger accepts unrecognized child start discriminator kinds but cannot use
those records to re-adopt or signal a child. New Linux children use the same
start-tick format as older daemons. If an already-installed older daemon
rejects a stored `process_start_identity`, update the daemon binary before
retrying recovery; do not delete the ledger.

A dead daemon is therefore repaired by starting its successor: the next
daemon-backed command does it, `homeboy daemon recover --yes` does it at once
(its plan is `ensure-running`, or a restart of a stale daemon), and on a
controller `homeboy runner connect <runner>` does it for the remote runner.

### `--attest-absent`: jobs with no live process

Before a successor starts, `daemon plan` can identify active jobs of a dead
generation that recovery could not prove gone. To terminalize those jobs without
starting a successor, inspect the host and attest that the workload is gone:

```sh
homeboy daemon recover --attest-absent <job-id> [<job-id>...]
```

This terminalizes exactly the named jobs and nothing else. Each must be
active, in this daemon scope, owned by a dead generation, and have no recorded
process that is live or unverifiable; a process proven gone is accepted. If any
named job fails a check, the whole set is refused and nothing changes. A refusal
over a process names its pid and state. The attestation is written into every affected job's durable
event data as `operator_confirmed_workload_processes_absent`, together with any
linked durable run.

It works with or without a live daemon. With the owner lock free, no
generation serves the scope and the command holds the lock for the mutation.
With the lock held, the holder must have published its lease in `state.json`;
that lease is the live generation and its jobs are refused. A holder that has
not published yet is still running its own startup recovery, so the
attestation is refused until it finishes. The attestation is never supplied
automatically: it is unverifiable in process by construction.

## Local HTTP API

The daemon binds to loopback only. `homeboy daemon ensure-running` writes the selected
address and PID to the daemon state file so headless clients can discover it via
`homeboy daemon status`.

Always treat the API as a local UI contract. It is not a hosted or remote
multi-user service.

## Dead-Lease Recovery

When a recorded daemon is stale or unreachable but its PID is still live, an
operator can use a lease-bound local force stop. It never uses the daemon HTTP
endpoint, revalidates the exact persisted lease and zero-job state before every
signal, and refuses while durable jobs are active. It uses Linux `/proc` token
evidence on Linux and the explicit startup-token command argument on other Unix
controllers, with bounded SIGTERM-to-SIGKILL escalation for the exact daemon
PID:

```sh
homeboy daemon stop --force --lease-id <exact-live-lease>
```

When `status` reports a dead lease, `active_job_recovery_evidence` lists each
active job's exact ID, lease, timestamps, terminal evidence, child identity,
and `linked_durable_run_id` plus `linked_durable_run_state` (`terminal`,
`active`, or `unresolved`). Active and unresolved linked runs are reported as
blocking evidence. Status is read-only: it never reconciles or changes durable
jobs.

A dead lease's jobs are reconciled by the next daemon's startup recovery; see
[Startup recovers its dead predecessor](#startup-recovers-its-dead-predecessor)
and [`--attest-absent`](#--attest-absent-jobs-with-no-live-process).

## Endpoints

Restart behavior: queued staged jobs survive daemon restart; running jobs are
marked failed as stale when the durable store is reopened unless a recorded
terminal result can be recovered. The job store has bounded per-job event
retention and is not a long-term audit archive. Persist important evidence
through Homeboy observations/artifacts.

Ordinary terminal results are protected from automatic eviction for 24 hours
so callers can collect them. The retention targets (1,000 jobs and 1 MiB of
payloads) rise to fit that protected history when necessary. Maintenance evicts
older results first, leaving at least one ordinary terminal result. Workflow
instances follow their separate retention policy. Eviction preserves replay
tombstones so a retry cannot start the same accepted submission again.

### Built-in Endpoints

- `GET /health` — daemon health and Homeboy version
- `GET /version` — Homeboy version
- `GET /config/paths` — local Homeboy config paths

### Completed Read-Only Contract Endpoints

These endpoints dispatch through Homeboy's transport-free read-only HTTP API
contract and return the same JSON envelope shape as other daemon responses.

- `GET /components`
- `GET /components/:id`
- `GET /components/:id/status`
- `GET /components/:id/changes`
- `GET /rigs`
- `GET /rigs/:id`
- `POST /rigs/:id/check`
- `GET /runs?kind=bench&component=<id>&rig=<id>&status=<status>&limit=<n>`
- `GET /runs/find?q=<query>&limit=<n>` (the `runs find` resolver over the daemon's run index)
- `GET /runs/:id`
- `GET /runs/:id/artifacts`
- `GET /runs/:id/artifacts/sync`
- `GET /runs/:id/artifacts/:artifact_id`
- `GET /runs/:id/artifacts/:artifact_id/content`
- `GET /runs/:id/findings?tool=<tool>&file=<path>&fingerprint=<id>&limit=<n>`
- `GET /bench/runs?component=<id>&rig=<id>&status=<status>&limit=<n>`
- `GET /jobs`
- `GET /jobs/:id`
- `GET /jobs/:id/events`
- `GET /jobs/:id/output` (redacted, bounded stdout/stderr tails while a runner exec child is still running; `live_output` is `null` otherwise)
- `GET /jobs/:id/watch?after_sequence=<n>&limit=<n>`
- `POST /jobs/:id/cancel`
- `GET /tools`
- `GET /tools/:id`
- `POST /tools/:id/run`
- `POST /runner/staging/capabilities` (broker `submit` scope)
- `POST /runner/staging/direct` (broker `submit` scope)

The run readers expose persisted observation-store evidence from previous
analysis runs. They do not start lint, test, bench, or rig work.
Run summaries include `status_note` when a running record appears stale or
cannot be verified with owner metadata, matching the CLI run-history output.

Artifact list/sync responses include a byte-retrieval contract for each record:
`content_available`, `content_url`, `fetch_command`, and `retrieval.mode`.
`retrieval.mode: direct_download` means the daemon route can serve bytes and the
CLI command can fetch them. `retrieval.mode: metadata_only` means orchestrators
must treat the record as evidence metadata only; no byte endpoint is expected to
work for that artifact. Daemon artifact byte routes stream the file response;
the transport-free API handler reports inline byte payloads as
`retrieval.mode: inline_base64` with `content_field: content_base64`.

`homeboy runs compare --format=json` remains CLI-only for now. A daemon compare
endpoint should reuse that implementation rather than duplicating comparison
logic in the HTTP API contract.

The analysis entry points `POST /lint`, `POST /test`, and
`POST /bench` enqueue daemon jobs. Clients inspect those jobs through
`GET /jobs/:id` and `GET /jobs/:id/events` instead of parsing terminal output.

Sandbox agents should prefer the typed tool surface over command-shaped routes:

- `GET /tools` returns the bounded Homeboy tool allowlist.
- Each tool declares its required capability, risk category, job behavior, and
  accepted JSON request fields.
- `POST /tools/homeboy.lint/run`, `POST /tools/homeboy.test/run`,
  `POST /tools/homeboy.bench/run`, `POST /tools/homeboy.build/run`, and `POST /tools/homeboy.review/run` enqueue
  jobs through the same job/event/result contract.
- Tool IDs that are not in the allowlist, including deploy, release, SSH, auth,
  keychain, and DB operations, are rejected before execution.

Mutating operations such as deploy, release, rig up/down, git
writes, and SSH execution are not exposed by this daemon slice.

See [Headless Daemon API Contract](../architecture/headless-daemon-api.md) for
the headless client contract, job/event shape, mutating capability model, and
preview/apply rules for future write endpoints.

## Related

- [self](self.md)
- [project status](project.md#status-dashboard)

## Workflow cadences

A running daemon admits due [workflow cadences](workflow.md#cadence-every) without an external timer. The admitting daemon's orchestration tick (every 60 seconds by default, `HOMEBOY_DAEMON_ORCHESTRATION_TICK_SECS`) admits one instance per due slot; `0` disables the tick and with it every cadence. Registrations live in the observation store beside the job ledger, so they survive daemon restarts and the in-place v32-to-v33 upgrade. At start the daemon registers the built-in `homeboy.retention` cadence unless the operator cancelled it.

## Interrupted runner execs

A running daemon finishes `runner exec` runs that no local process is waiting for; see [detached workloads](runner.md#long-running-detached-workloads). It does this on its own thread every 30 seconds, so a slow runner does not delay the orchestration tick.
