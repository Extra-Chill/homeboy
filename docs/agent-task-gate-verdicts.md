# Recorded gate verdicts

## Cook gate execution

Ordinary test gates do not delay provider dispatch. During promotion, Cook
runs directly declared `cargo test`, Vitest, and Jest suite commands on the
candidate first. A completed, comparable run with at least one passing test
and no failures passes without consulting the base. With a pinned base and a
controller checkout, Cook measures the base only if the candidate has failures
or its result cannot be compared, including when no tests match.

Cook reuses measurements for the same repository, commit, command, and gate
environment. A partially failing base is comparable only when the report
names all its failures. An all-red base, or a refusal showing failures or a
suite build or load failure, stops promotion as `baseline_red`. If no tests
match on the measured base, Cook caches the empty measurement and records
`base_no_tests_matched` in the gate evidence. If neither side matches any tests,
Cook rejects the gate even if the runner exits successfully.

Without evidence that the base is broken, a refused check is unmeasured:
Cook stops as `gate_environment_unavailable`. This includes gates that never
ran or finished, dependency setup failures, storage exhaustion, and
inconclusive output. Both this verdict and `baseline_red` retain the applied
candidate so `agent-task recover` can judge it without restarting the agent.

The error and `agent-task diagnose` report the reason, exit code, and failing
test names or a short redacted output tail when none were named. They include
the stored gate output reference when available and honor private gate reveal
policies. Refusals are not cached as base measurements.

On the candidate, shared failures are recorded as `pre_existing`. A new
failure gets one bounded rerun; if it clears, Cook records it as `flaky`.
Remaining new failures block delivery. Opaque commands, changed-since gates,
and linked-component gates still require a clean candidate run.

Explicit repro gates are different: `--repro` and `--repro-file` must fail on
the pinned base and pass on the candidate. Cook runs the base check alongside
its first agent attempt and waits for the result before gating. A repro that
passes on base stops Cook and cancels any in-flight agent attempt. Candidate
adoption checks the base without starting an agent.

## Local host admission

Local Cook provider attempts and gates (including batch members and recovery
regates) share one durable admission queue across processes using the same
Homeboy data root. Agents (provider attempts) and gates have separate slot
limits, both positive integers:

| Work | Override | Default |
| --- | --- | --- |
| Agents | `HOMEBOY_LOCAL_AGENT_SLOTS` | one slot per four available CPUs, at least one |
| Gates | `HOMEBOY_LOCAL_GATE_SLOTS` | one slot per four available CPUs, at least one and at most four |

Set the same values in all controller processes. An agent never takes a gate
slot, a gate never takes an agent slot, and a waiter of one kind does not hold
back the other. The gate limit also sizes each heavy gate's CPU slice; an agent
gets a [CPU share](lab-capacity.md#cpu-demand-and-cpu-shares) instead. A Cook
releases its agent slot before its gates request theirs.
`HOMEBOY_LOCAL_GATE_MAX_LOAD` sets a positive threshold for the host's
[CPU demand](lab-capacity.md#cpu-demand-and-cpu-shares) (default: the host's
CPUs). Agents and heavy gates wait while every slot of their own kind is held
(`agent_slots`, `gate_slots`), or while CPU demand is at the threshold and
another agent or heavy gate is running (`pressure`).
Each agent reserves one CPU. Each gate reserves its CPU weight, the same
measured, declared, or default weight that Lab admission uses
(see [Lab capacity](lab-capacity.md#weighted-gate-admission)).
An agent or heavy gate waits (`cpu_weight`) while the weight of the running
agents and heavy gates plus its own would exceed the host's CPUs. Light gates
(measured weight 1, p90 wall time under 60 s) bypass CPU demand and the heavy queue but still consume gate slots.
`HOMEBOY_GATE_LIGHT_SLOTS` (default 2) also bounds the light lane. `agent-task capacity` reports
`reserved_cpu_weight`, `light_lane`, and each holder's and waiter's
`cpu_weight`, `weight_source`, `light`, and current `hold`.
Hosts without CPU demand or load telemetry still enforce slots; capacity reports
the missing value. Waiters rank like the Lab step queue: `HOMEBOY_LAB_PRIORITY` lane, then the
least-occupied owner (the `HOMEBOY_WORKFLOW_INSTANCE` when set, else the Cook),
then arrival, with the `HOMEBOY_LAB_OWNER_MAX_SHARE` cap while another owner
waits. `HOMEBOY_LAB_BUDGET_SECONDS` feeds the upper-bound ETA.

Queue wait is recorded as `environment.admission_wait_ms` and excluded from gate
execution and no-progress budgets. A Cook cancelled while queued records a
`cancelled` non-execution gate, never candidate blame. Dead processes release
their slots through OS file locks, reaped on the next admission or capacity read.

On a Lab host, the daemon charges local holders, agents and gates alike, against
both of its admission pools. Step admission counts them as occupied slots against
`HOMEBOY_LAB_CONCURRENCY_LIMIT` (or one per CPU); the reported effective budget
stays unchanged. Runner-child capacity retains its existing local-holder
accounting. Load does not reduce the step budget. A Cook the daemon already
supervises (a workflow step or runner
child) holds a daemon slot, so its agents and gates queue for host slots but are
not charged again. Runner-admitted Lab gates keep the daemon gate lane and never enter the
local queue. Charging requires the daemon and the local Cooks to share one
Homeboy data root.

`agent-task capacity` reports `local_capacity` without daemon transport:
`agents` and `gates`, each with `active_slots`, `free_slots`, `slot_limit`,
`admissible`, `hold` and `owner_slot_cap`; holders (Cook, `kind`, gate index,
elapsed), pressure, `lab_charged_holders`, and ranked `waiting` entries with
`kind`, `queue_position` within that kind and lane, `priority`, `waited_seconds` and
`eta_seconds`. Cook summaries, `status`, and `diagnose` use the same queue
view to name the binding constraint, the holders of that constraint and their
elapsed times, position, both `slot_limits`, and the estimate from those
holders' declared budgets. Estimates assume no higher-ranked work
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
