# Lab capacity admission

A runner's `effective_budget` is its configured `concurrency_limit`. When unset,
it defaults to one slot per logical CPU (`available_parallelism`, or one if
unavailable). Capacity observations and the step queue report the same budget.
CPU demand does not change the budget: the runner's own jobs already occupy
slots and must not subtract from capacity a second time. It does hold heavy
gates; see [CPU demand and CPU shares](#cpu-demand-and-cpu-shares). Host
overload refusal uses the existing PSI pressure thresholds (`admission_reason:
pressure`), independently of slot capacity. Existing work is never preempted.

On Linux, when the runner has a delegated job cgroup with `io.pressure`, admission uses that subtree's `full avg60` IO PSI. Daemon maintenance is outside that subtree; job IO still counts. Without workload PSI, admission falls back to host `/proc/pressure/io`. The pressure observation names the source it used.

`homeboy runner doctor` warns when multiple Linux daemons have the same SQLite store open and identifies the runner service and competing PIDs. A Lab-local CLI refuses to auto-spawn a daemon beside a live runner service on the same store; use the Lab runner connection instead.

Heavy execution and workflow steps take a slot before launching. A step's owner
is its workflow instance (`root_durable_run_id`), else its linked run. Waiters are
ordered by lane, then by the owner with the fewest active slots, then by earliest
arrival.
A waiting step polls actively and releases its ticket on cancellation. Launcher
steps do not hold a slot while waiting for children. By default, direct runner job
reservations keep their configured concurrency limit unchanged.

### Priority lanes

A step declares its lane with `HOMEBOY_LAB_PRIORITY=high|normal` in its public
environment (default `normal`). `homeboy agent-task cook --priority high` sets it
for every step the Cook admits; `agent-task fanout cook-batch --priority high`
passes it to every child Cook. Any `HOMEBOY_*` value in the caller environment
travels the same way. When a slot frees, `high` waiters are admitted before
`normal` waiters. Within a lane, the existing least-occupied-owner then FIFO
order applies. A Cook waiting on the controller for a runner (`capacity_reached`)
is ranked the same way against other waiters for that runner on the same
controller. A free runner slot goes to a `high` waiter first. `high` waiters
re-probe at most every 5 seconds.

### Owner share cap

While another owner is waiting, one owner (for example a single workflow
fan-out) cannot be admitted beyond `HOMEBOY_LAB_OWNER_MAX_SHARE` percent of the
effective budget. Set this in the executing daemon environment (1-100, default
50, never below one slot). An over-share owner is deferred behind every other
waiter, even a higher-lane one. With nobody else waiting it can still fill idle
slots. Running work is never preempted. Cooks waiting on other controllers count
too, through their waiter reservations (below).

Direct runner jobs count toward the share as well. A Lab gate a Cook sends to the
runner and a Cook placed on the Lab carry `HOMEBOY_LAB_OWNER` (the workflow
instance, else the Cook), their lane, and a declared budget in their job
environment: the gate timeout for a gate, the Cook's declared budget for a Cook.
The daemon charges each one holding a child to that owner.
A gate also carries `HOMEBOY_LAB_PARENT_JOB_ID`, the daemon job its Cook runs in.
When that job is a current holder on the same Lab for the same owner, the gate
uses the Cook's slot and is not charged again; its budget still counts toward ETAs.

### Cooks waiting on other controllers

A remote Cook waiting on a Lab runner (`capacity_reached`) registers a waiter
reservation on the Lab daemon with `POST /capacity/waiters`
(`{waiter_id, owner, priority, first_waited_at}`; `release: true` leaves). It renews the
reservation on every eligibility probe, at most 30 seconds apart. A reservation
not renewed within 120 seconds expires, so a lost controller cannot leak queue
entries. `first_waited_at` is when the Cook first started waiting. It sets the
waiter's arrival when it registers, including after an expiry or a controller
restart, and a renewal keeps the registered arrival. A time ahead of the Lab's
clock counts as now. The Lab ranks remote waiters with its own step waiters as one
queue: lane, owner share, then earliest arrival. It replies with the waiter's
Lab-wide position, whether it may proceed, the effective budget, load, and
holders.

At equal lane, a waiter that arrived earlier holds back a later one, on this Lab
or on any controller. The Lab never idles on a remote waiter: it holds back local
steps only while some step holder runs. Once the Lab tells a waiter it may
proceed, the controller re-probes within 5 seconds. A waiter still registered
30 seconds after that (`remote_claim_grace_seconds`) is blocked for another
reason and stops holding others back until it is outranked again. A waiter that
stops heartbeating expires. Older daemons without the route keep the
controller-local ranking.

### Queue position and ETA

Waiting progress reports `waiting_for: lab_capacity`, `queue_position`,
`waiters_ahead`, `active_slots`, `priority`, `owner_slot_cap`,
`cpu_demand`, `effective_budget`, and `eta_seconds` with
`eta_kind: upper_bound_from_declared_budgets`. A step declares its expected run
time with `HOMEBOY_LAB_BUDGET_SECONDS`. When that is unset, `agent-task cook`
declares one attempt's existing limits: the provider wall-clock ceiling
(`--timeout-ms`, extended up to 3x) plus `--gate-timeout-seconds` for each gate
command. `eta_seconds` is the time until enough
holders reach their declared budgets to free a slot for this position. It is an
estimate and an upper bound: it assumes the budget stays fixed and no
higher-ranked waiter arrives. It is null when too few holders declared a budget.
The daemon `/capacity` response includes `step_queue`, with holders (owner, lane,
`kind` (`step` or `runner_job`), `started_at`, elapsed, budget; no commands or
environment) and ranked waiters
(position, owner, lane, `remote`, wait, ETA). `agent-task capacity` lists those
waiters and marks remote ones. A Cook waiting on runner eligibility reports
`queue_position`, `waiters_ahead`, `queue_scope` (`lab` or `controller`), and
`priority`. The controller computes `eta_seconds` and `estimated_start_at`
from the holder budgets in the Lab's reply, and records the Lab's
`effective_budget`, `active_slots`, and `cpu_demand`. `agent-task status`
and `diagnose` show all of them in the wait message.

`homeboy agent-task capacity` includes Lab observations alongside provider
account capacity. `homeboy runner doctor` includes a `lab_capacity` check.
Observations come from the execution daemon, not the controller's CPU/load.
Disconnected or older daemons without the endpoint cannot supply observations.

## Per-job resource evidence

Managed Lab jobs use the same runner-side collector over direct SSH and
loopback. The active daemon advertises the capability before command submission.
If it cannot provide it, use a Linux runner with readable `/proc` and reconnect
with a newer Homeboy build.

Look for `lab_host_telemetry` in the job's structured logs and in compact JSON
`agent-task status` after the runner result has been synchronized. The record
separates the controller and dispatched command builds from the active daemon,
which is also the collector. `wall_ms` describes the runner command window,
not controller setup. Memory, free swap, load, host process count, and collector
RSS are sampled before and after the command. Job RSS and child count are peaks
from the existing process monitor; the final process-group sample counts live
members remaining in the original group. Artifact growth covers the daemon's
capture directory and the Lab artifact directory (a sibling of a materialized
checkout, or `.homeboy-artifacts` in a runner-resident workspace).
A null value means no observation was possible (for example, the bounded scan
ran out of budget); it is not a zero or evidence of cleanup. Host values are
shared with other jobs, not attributed to this job alone.

## Weighted gate admission

A Lab gate reserves CPU weight on its runner, not just one child slot. The controller declares the gate's weight in
`HOMEBOY_LAB_GATE_CPU_WEIGHT` on each submission, with its source in
`HOMEBOY_LAB_GATE_WEIGHT_SOURCE` and, for light gates, `HOMEBOY_LAB_GATE_LIGHT=1`.
The weight comes from one model that local admission also uses:

- **Declared**: `--verify-weight CPUS=COMMAND` on the Cook names the CPUs one
  gate reserves. It overrides any measurement.
- **Measured**: each gate run records its CPU time (user + system) over its wall
  time. The record key is the gate's invocation identity and its component, the
  same identity the gate baseline uses, without the base. A gate's weight is
  the p90 of its last 20 runs, rounded up and clamped to `[1, cpus]`.
- **Default**: a gate never measured reserves `HOMEBOY_LAB_GATE_CPU_WEIGHT` from
  the controller's environment, or 3 CPUs (the measured p90 of unseen gates,
  rounded up) when that is unset. The CPU demand and pressure holds guard against an
  unseen gate that turns out to be heavier.

The runner clamps every weight to its CPU count. Direct jobs that declare no
weight hold only their child slot.

The daemon holds a new gate while gates already running would reserve more than
the runner's CPUs with it (`pending_admission_reason: gate_cpu_weight`), or while
the measured CPU demand exceeds the CPU count (`gate_load`). An idle gate
lane always admits one gate. Held gates start by `HOMEBOY_LAB_PRIORITY` lane
(`high` before `normal`), then in arrival order. A gate behind a higher-ranked
waiting gate reports `gate_queue`, and `queue_position` uses the same order. The
check runs again inside the child reservation transaction, so admitted weight
never exceeds the CPU count.

A light gate is one with a measured weight of 1 and a p90 wall time under 60
seconds, such as a JSON check or a lint of a few files. Light gates ride their
own lane. They skip the heavy queue, the weight pool, and CPU demand holds, and they
are bounded only by `HOMEBOY_GATE_LIGHT_SLOTS` concurrent light gates (default
2). A light gate held by that cap reports `gate_light_lane`. Light gates never
hold heavy gates.

The daemon `/capacity` response reports `gate_reserve.cpu_weight` with `cpus`,
`cpu_demand`, the `reserved` heavy weight, `light_lane` (`active`, `slots`),
and each gate's `cpu_weight`, `weight_source`, and `light`. A held job's
admission report carries the same fields under `gate_weight`. A Cook waiting on
admission records `cpu_weight` and `weight_source` in its gate's
`admission_wait`.

## CPU demand and CPU shares

`cpu_demand` is the number of CPUs the host's work asks for. Lab gate
admission, local gate admission, and `/capacity` all read the same measurement.
It is the sum of:

- for each job in the runner's job tree, the CPU time it uses, from its
  cgroup's `cpu.stat` over at most the last 10 seconds, scaled up by the part of
  that time it waited for a CPU (`cpu.pressure`). A job counts for at most its
  CPU share, however many processes it runs.
- the CPU time used outside the job tree.

One job therefore cannot hold other jobs' gates by itself, while several
saturating jobs still do. Hosts without cgroup v2 CPU accounting and a job tree,
such as macOS, use the one-minute load average instead.

Agents (on a Lab or with local placement) and Lab gates are pinned to one CPU
share, so `nproc` and tools that size themselves by CPU count see the share
instead of the whole host. The default share is the CPUs of one default local
gate slot: 8 on a 32-CPU host. `runner exec --cpus` sets the share, and a larger
declared gate weight widens it. Shares may overlap when more jobs run than
shares fit; the kernel then divides those CPUs between the jobs. Workflow steps
and plain `runner exec` commands are not pinned to a share.

## Readiness lane

Preflight-only gate jobs (Cook toolchain and gate-environment readiness probes)
never run the gate command. The controller submits them with
`HOMEBOY_RUNNER_ADMISSION_CLASS=readiness` and no CPU weight. The daemon admits
them outside full gate admission: they ignore the runner concurrency limit, gate CPU weight, and bulk CPU/IO pressure, and they do not
count against any of these. They keep the memory pressure check. At most two
readiness jobs hold a child at once; others wait with
`pending_admission_reason: readiness_slot`.

When a preflight only needs to resolve bare executable names on the runner's
unmodified gate PATH, the controller first asks the admitted daemon to confirm
all the names without staging a workspace or submitting a job. If it cannot
confirm every name, the readiness job still supplies the verdict and diagnostics.
Named extensions and recorded extension sources do not change this lookup;
regular gate execution still links or provisions them as needed. Command probes
and preflights with explicit extension inputs, data inputs, or package artifacts
still use the readiness lane.

## Controller execution steps

A daemon job is admitted against the resource where its heavy work runs. A
Cook's execution step (`agent-task execution-step`) records that resource in
its `execution_placement`: `lab` when the step waits for a Lab runner or a
recovery step's gates run on the Lab, otherwise `local`. A Lab-placed step only
orchestrates work the Lab admits, so controller CPU/load pressure never holds
it; only the controller's memory guard applies. A locally placed step (for
example a regate whose gates run on the controller) is admitted against the
controller daemon's own host pressure.

A held step's `pending_resource_admission` event names that host: `host:
controller`, `host_role: controller`, `observed_load_per_cpu`,
`load_per_cpu_threshold`, and a message such as `queued: held by controller
pressure (observed load 1.19/CPU ≥ budget 1.00/CPU)`. Direct runner jobs name
their runner (`host_role: runner`) in the same message shape. `agent-task
status`, `diagnose` and `recover` report a held step as `queued` with that
message as the Cook's current blocker, never as in flight.

A client that waits on a queued job heartbeats it with `POST /jobs/:id/observe`
about once a minute, or opts in at submission with the envelope metadata flag
`queued_owner_heartbeat: true`. If an opted-in job is still queued after
`queued_owner_deadline_ms` (30 minutes) without a heartbeat, the client is gone.
The daemon cancels the job with reason `queued_owner_abandoned`, which frees its
queue position and `queued_work` entry. `/capacity` reports each opted-in
job's silence in `queued_owner_heartbeat_age_ms`. Detached handoffs and older
clients never opt in, and their queued jobs keep the no-deadline policy.

Detached child handles retain wait ownership on early supervisor returns;
reapers wait only their own child PID and do not steal other command statuses.
This does not stop attempt servers or change provider error classification.
