# Recorded gate verdicts

## Cook gate execution

For directly declared `cargo test`, Vitest, and Jest suite commands, Cook
measures the pinned base before dispatch when it has a controller checkout.
It reuses measurements for the same repository, commit, command, and gate
environment. A partially failing base is comparable only when the report
names all its failures. A compile or setup failure, missing identities, or an
all-red suite stops admission as `baseline_red` with the reason and the failing
tests, or the stored gate output when no test can be named. If the filter
matched no tests, the reason says so and names the command. If storage runs out
during the measurement, Cook stops as `blocked_environment` instead and records
nothing about the base.

On the candidate, shared failures are recorded as `pre_existing`. A new
failure gets one bounded rerun; if it clears, Cook records it as `flaky`.
Remaining new failures block delivery. Opaque commands, changed-since gates,
and linked-component gates still require a clean candidate run.

Explicit repro gates are different: `--repro` and `--repro-file` must fail on
the pinned base and pass on the candidate. A repro that passes on base stops
Cook before the provider starts.

## Local host admission

Local Cook provider attempts and gates (including batch members and recovery
regates) share one durable admission queue across processes using the same
Homeboy data root. `HOMEBOY_LOCAL_GATE_SLOTS` sets the positive total slot limit
(default: one slot per four available CPUs, rounded down, with a minimum of one
and a maximum of four). Set the same value in all controller processes.
A Cook releases its provider slot before its gates request their own slots.
`HOMEBOY_LOCAL_GATE_MAX_LOAD` sets a positive one-minute load threshold (default:
available CPUs). Heavy work waits while every slot is held, or while host load
is at the threshold and another heavy request already holds a slot.
Each gate also reserves its CPU weight, the same measured, declared, or default
weight that Lab admission uses (see [Lab capacity](lab-capacity.md#weighted-gate-admission)).
A gate waits (`cpu_weight`) while the weight of the running gates plus its own
would exceed the host's CPUs. Light gates (measured weight 1, p90 wall time
under 60 s) bypass load and the heavy queue but still consume global slots.
`HOMEBOY_GATE_LIGHT_SLOTS` (default 2) also bounds the light lane. `agent-task capacity` reports
`reserved_cpu_weight`, `light_lane`, and each holder's and waiter's
`cpu_weight`, `weight_source`, `light`, and current `hold`.
Hosts without load telemetry still enforce slots; capacity reports the missing
load. Waiters rank like the Lab step queue: `HOMEBOY_LAB_PRIORITY` lane, then the
least-occupied owner (the `HOMEBOY_WORKFLOW_INSTANCE` when set, else the Cook),
then arrival, with the `HOMEBOY_LAB_OWNER_MAX_SHARE` cap while another owner
waits. `HOMEBOY_LAB_BUDGET_SECONDS` feeds the upper-bound ETA.

Queue wait is recorded as `environment.admission_wait_ms` and excluded from gate
execution and no-progress budgets. A Cook cancelled while queued records a
`cancelled` non-execution gate, never candidate blame. Dead processes release
their slots through OS file locks, reaped on the next admission or capacity read.

On a Lab host, the daemon charges local gate holders against both of its
admission pools. Step admission counts local gates as occupied slots against
`HOMEBOY_LAB_CONCURRENCY_LIMIT` (or one per CPU); the reported effective budget
stays unchanged. Runner-child capacity retains its existing local-holder
accounting. Load does not reduce the step budget. A Cook the daemon already
supervises (a workflow step or runner
child) holds a daemon slot, so its gates queue for host slots but are not charged
again. Runner-admitted Lab gates keep the daemon gate lane and never enter the
local queue. Charging requires the daemon and the local Cooks to share one
Homeboy data root.

`agent-task capacity` reports `local_capacity` without daemon transport: slots,
holders (Cook, gate index, elapsed), pressure, `lab_charged_holders`, and ranked
`waiting` entries with `queue_position`, `priority`, `waited_seconds` and
`eta_seconds`. Cook summaries, `status`, and `diagnose` use the same queue
view to name the binding constraint, holders and their elapsed times, position,
and the estimate from declared budgets. Estimates assume no higher-ranked work
arrives; missing or exhausted budgets can prevent an estimate. Private command text is never
published in these views.

## Candidate verdict reuse

`homeboy agent-task gate <cook-id> gate-1` runs the first public shell gate
from the Cook's persisted policy in the current directory. Use the candidate
workspace, not the promotion destination. Private gates remain controller-owned.
The command uses the recorded environment, package requirements and deadlines.

The shared process executor stores verdicts below Homeboy's data directory in
`controller-state/gate-verdicts/<key>/`. The key hashes the candidate working-tree
content (including untracked, non-ignored files), argv, declared test plan,
environment policy, resolved process environment and recorded input provenance.
Environment values are hashed, not stored in the key. Isolated scratch locations
are normalized; explicitly preserved host locations are not.

A matching successful verdict avoids launching the gate process. Its report and
normalized gate evidence include `verdict.reused`, `original_run` (the original
durable JSON result), `elapsed_ms`, and `saved_ms`. Failures are recorded but
never satisfy a gate. Changed inputs miss. Mutating gates cannot publish passes.
Unfingerprinted linked extension inputs deliberately disable reuse. Non-Git
workspaces continue executing gates without content-addressed reuse.

The cache lives on the execution host. Lab gates still perform admission,
materialization and setup; their process verdict can be reused only where the
same Homeboy data root and exact input identity are available. Ephemeral runner
data roots do not share verdicts. There is no controller-side Lab receipt cache.

Deleting `controller-state/gate-verdicts` forces execution again. This feature
does not make arbitrary shell commands hermetic: gates must declare inputs and
must not rely on undeclared mutable network or filesystem state.
