# Cook Recovery

A maintainer's map of how Homeboy decides what to do with a stopped Cook. Operator
usage lives in [`homeboy agent-task`](../../commands/agent-task.md); this page
names the code that owns each decision.

## One decider

Code: `crates/homeboy-agents/src/agent_task_service/cook_recovery.rs`.

Every surface that names a stopped Cook's next step asks one function,
`cook_recovery_step`, through `plan_cook_recovery`:

- `agent-task status` and `diagnose` render it as the `Next:` action.
- The Cook verdict and `review` project it (`orchestration.rs`).
- `agent-task recover <cook> --preflight` reports it.
- `agent-task recover <cook>` performs it.

Because they share one answer, status can never advertise a step that
`recover` would not perform. Legal-action classification in
`cook_promotion.rs` derives its mutating action from the same step instead of
classifying separately. When you add a recovery path, add it to
`decide_cook_recovery_step`. Don't add a second check in a caller.

## Durable Cook state

A Cook root's stored execution state is its outcome. Transferring custody to
an attempt does not complete the root. When a retained candidate enters
promotion, the root stays nonterminal until delivery settles or the Cook
reports another terminal outcome. Publication passes the Cook; a rejected
candidate or stopped delivery fails it without discarding the attempt's
recovery evidence. A superseded attempt cannot settle the root, and a
cancelled root stays cancelled. Observation rows use their own stored state.

`CookRunState::of(record)` uses the stored state and adds continuation phase,
liveness and action eligibility. Delivery receipts and terminal labels can
explain the result but do not override the stored state on reads. Normal
scoped reconciliation can settle a stale root from its latest attempt's
publication receipt without rerunning gates, the agent, or publication. If
promotion stops while delivery is still pending, reconciliation leaves the
root alone while a Cook driver holds it. Once the driver is gone, it restores
the attempt's execution outcome and reason without changing the delivery
checkpoint used by recovery.

It also decides the state and phase of the public run resource, for Cook and
other runs. `orchestration.rs` maps that answer to its output types.

## Task URL admission reservations

A reservation makes a Cook visible to admission, status, and history before
its lifecycle row exists. Detached handoff roots record the task and slice
identity up front, so duplicate submissions can still follow the Cook before
its recipe is available. The reconcile sweep checks lifecycle row existence
without reading payload files and removes recorded reservations under the
admission lock. If a launcher died before writing a row, the sweep records the
abandoned admission before removing its reservation.

## Steps

`CookRecoveryStep` is the whole vocabulary:

| Step | When | What `recover` does |
| --- | --- | --- |
| `Continue { rearm }` | A continuation is admitted (also a disconnected runner); `rearm` is true when the terminal continuation failed or was cancelled. | Re-enters the Cook spine from the durable recipe, rearming the continuation first when `rearm` is set. Cancellation never triggers automatic rearm, even after verification. |
| `Regate` | The candidate is ready to re-verify. | Re-runs the recorded gates on the existing candidate, then publishes. With operator gates (`--regate --verify …`) it re-verifies an applied candidate whose gates failed, deferred or timed out, recording the commands as the proof's operator authorization; with `--promotion` and `--reason` it records external candidate-bound proof instead. Rerunning interrupted gates also requires `--reason`; adopting a matching finished receipt does not. |
| `Repair` | A retained deterministic gate verdict rejects the candidate code. | Submits candidate-bound, provider-visible failure evidence through the same path as `cook-feedback`, subject to its admission and attempt budget. |
| `Retry { replaces_checkpoint }` | Retry admission accepts a fresh attempt; `replaces_checkpoint` is true when the exact checkpoint no longer matches its destination. | Reserves and runs a successor attempt. A checkpoint replacement keeps the evidence and refuses continuation overrides. |
| `Reconcile` | A promotion claim is still held, the attempt's runner was removed, or its controller job is orphaned. | Reconciles the claim first. A removed-runner or orphaned attempt is settled as retryable work loss and planned again in the same call, normally into `Retry`. |
| `Publish` | A verified candidate is unpublished. | Publishes it from the durable record (as a draft without a usable review form). |
| `Adopt` | `no_changes`, but the destination branch has commits ahead of base; or a finished attempt was written with a retired workspace layout. | Adopts that revision as the candidate. |
| `Blocked` | The previous `recover` performed this same step from this same state with no change. | Nothing; names the blocker so recovery cannot loop. |
| `None` | Nothing is legal (in flight, live driver, settled, incomplete review form, ...). | Nothing; `reason` says what is required. |

Explicit delivery recovery supersedes a cancelled continuation once it starts
work or adopts a gate result. A refusal before work starts leaves the
cancellation in place. The old continuation stays settled, and the mission
fence still prevents automatic work from restarting the Cook.

## Pruned Lab jobs

A Lab daemon can prune its transport job before the controller sees the result.
Reconciliation then reads the exact attempt from that runner's run history. A
verified terminal result follows the normal candidate and continuation path. If
both lookups confirm absence, the controller records lost runner evidence, not
a pre-execution failure. An unavailable lookup leaves the attempt unsettled.

## Orphaned controller jobs

A Cook attempt in a controller-owned phase (such as `source_materialization`)
is driven by a staging job inside the daemon. When the daemon generation that
owns that job stops with it active, nothing advances the attempt, whatever
heartbeat it last wrote. `DaemonStatus::job_ownership` decides this once, from
the job's lease and the serving lease: a job stamped with any lease other than
the serving one, or with no daemon serving at all, is `Orphaned`. A daemon that
holds the owner lock but has not published its lease yet is still starting, so
its jobs are `Unknown`, never orphaned.

`CookRunState::of_in_store` carries the orphan on the run state. Liveness reads
`stale`, `status` and `diagnose` report `agent_task.orphaned_controller_job` with
the stopped daemon's lease, pid and stop time from `termination.json`, and
`recover` settles the orphan through scoped reconciliation and then retries the
attempt instead of reporting the Cook as still in flight.

## Reworking a published Cook

Ship repair, review feedback, and recovery retries share retry admission. If the
recorded checkout has been removed, admission uses the native Cook worktree
provider to rebuild it from the PR head, falling back to the recorded candidate
commit. The successor binds the rebuilt checkout without changing the original
recipe. If the source cannot be recovered, planning and admission report
`published_workspace_missing` instead of reserving an attempt that cannot start.

## Partial publication

For a green candidate whose agent declared `completion: incomplete`, run:

```sh
homeboy agent-task recover <attempt> --evidence @operator-acceptance.txt
# Or retain incomplete status and track genuinely remaining work:
homeboy agent-task recover <attempt> --publish-partial
```

This keeps the recorded agent form unchanged. The PR is a partial-delivery draft,
quotes `incomplete_reason`, and links the source GitHub issue. That issue receives
one comment with the PR and the remaining scope, which the next Cook on it reads.
Status and batch summaries use the existing `succeeded_partial` contract and
retain the undelivered remaining scope. The PR references the source issue and
never closes it, even when the task contains a closing directive.

The command refuses candidates without passing gates, an incomplete agent form,
or a GitHub issue source. `--preflight` validates these requirements without
commenting or publishing. A durable receipt and a remote marker keep interrupted
recovery from commenting twice.

## Candidate symlink portability

Promotion checks a committed candidate's symlinks against its recorded base
commit, not against the checkout's `HEAD`. Only links the candidate adds,
retargets, or moves are validated. A non-portable link that is unchanged from
the base does not block, and a candidate that deletes one is admissible.

## Terminal notifications

Only the Cook lifecycle announces a Cook's terminal outcome. When a detached
Cook launcher's runner job exits successfully, that only confirms the handoff,
so the runner sends no notification for agent-task Cook workloads. A run that
ends `candidate_recoverable` without a PR reports as needing attention, not
succeeded.

## Attempts from a retired layout

A controller upgrade can retire the metadata an in-flight attempt was written
with. No step interprets those values. When such an attempt finished with a
candidate, the refusal names the commit and `recover <run>` plans `Adopt`:
adoption takes the candidate and its base from the outcome, resolves the
declared base branch again, and runs the recorded gates and publication. Red
gates remediate in a fresh attempt written with the current layout. An attempt
without a finished candidate stays not recoverable. Use this path when retiring
a layout; do not add a reader for the old one.

## Inputs

`CookRecoveryInputs` holds every fact the decision reads: the Cook status,
whether a lifecycle record exists, whether a driver is live, held claims,
retry and continuation admission, the recorded review form's incomplete
reason, an adoptable candidate ref, and the no-progress record. If a new
decision needs a new fact, add it to the inputs and read it in the decider.
Don't re-read it in a caller.

## Order matters

`decide_cook_recovery_step` checks in a fixed order: no lifecycle record, then
live driver, disconnected runner, in-flight status, held claim, agent-declared
incomplete, publishable candidate, regate, checkpoint mismatch, adoption, and
finally retry or continuation by status. Earlier checks protect later ones;
for example, a live driver owns every transition, so nothing after it may race
that driver.

## No-progress guard

`recover` records the step it performed and the durable state it started
from. If the next `recover` would perform the same step from an unchanged
state, `cook_recovery_step` returns `Blocked` instead. Any real progress clears
the record.

## Verifying a change

The decider's unit tests (`cook_recovery.rs`, `mod tests`) build
`CookRecoveryInputs` directly, one row per case. For a change that could shift
real outcomes, compare `recover --preflight` against status `Next:` across a
sample of real Cooks: a mutating step must match a plain `recover <cook>` or
`adopt` action, and a `None` step must match no mutating action.
Cancellation is final for the attempt's outcome, but a cancelled attempt's Cook
may still hand its remaining phases to a continuation owner
(`ContinuationClaimed` moves `cancelled` to `continuing`, and a released
continuation settles back to the recorded outcome).
