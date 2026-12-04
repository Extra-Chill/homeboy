# agent-task

Run provider-neutral task plans through Homeboy's durable agent-task lifecycle.

Homeboy owns durable orchestration and provider-neutral outcomes. Runtime
providers own backend-specific execution. For the provider fanout ownership seam,
see [`docs/architecture/provider-fanout-boundary.md`](../architecture/provider-fanout-boundary.md).

## Runner-eligibility waits

Queued Cook execution steps report the controller daemon's live runner wait in
`status`, `diagnose`, and `recover`: runner, refusal reason, elapsed wait, and
next action. `runs show` and `runs watch` include the reason and elapsed wait for
Cook batch children. When pressure is the blocker, the wait identifies the
readings above their applied limits. `recover` probes eligibility again; it does not bypass the step's
spawn gate. Build/freshness refusals recommend
`homeboy runner refresh-homeboy <runner> --reconnect` and include recorded builds
when available. Stale jobs recommend runner reconciliation.

`daemon_incompatible`, `daemon_not_fresh`, `stale_jobs`, and `pressure` waits fail
with a typed `runner_eligibility_timeout` after ten minutes. Configure the
controller daemon's `HOMEBOY_RUNNER_WAIT_BUDGET_SECONDS` to override that budget.
Recorded wait time survives daemon adoption. A pressure timeout does not switch
placement: inspect `homeboy runner status <runner> --full` and recover once
pressure clears, or resubmit with local execution explicitly authorized. Slot
capacity refusals are not subject to this budget.

## Declared gate host inputs

`agent-task cook --gate-requirements '{"host_tools":["asset-cache"],"secrets":["ACCESS_TOKEN"]}'`
requests named host inputs. The matching workflow `cook` key is
`"gate-requirements"`, with the same JSON string value.

Installed extensions own `gate_host_tools` mappings, for example
`{"asset-cache":{"ASSET_CACHE":"HOME/.cache/assets"}}`. Exactly one
extension must declare each requested tool. Missing mappings, relative resource
paths that do not exist, and missing or empty secrets fail gate preflight.
Secret values are read from the executing host environment; policy and gate
evidence record only their names. This does not resolve external secret stores.

The Node.js extension declares `playwright-browsers`, mapping
`PLAYWRIGHT_BROWSERS_PATH` to the host's `HOME/.cache/ms-playwright`. The current
mapping format has no per-platform paths, so this uses the **Linux default**,
not macOS or Windows defaults. The cache must already exist; declaration does
not install browsers. For example:

```sh
homeboy agent-task cook --prompt @task.md \
  --gate-requirements '{"host_tools":["playwright-browsers"]}' \
  --verify 'npx playwright test'
```

### Shared gate-file inputs

Use one repeatable `--gate-file` declaration instead of pairing
`--gate-env ACCEPT_GATE=/absolute/accept-gate.sh` with `--provider-evidence`
for the same file:

```sh
homeboy agent-task cook --prompt @task.md \
  --gate-file '{"id":"accept-gate","env":"ACCEPT_GATE","source":"/absolute/accept-gate.sh"}' \
  --verify 'bash "$ACCEPT_GATE"'
```

The source must be an existing absolute regular file. `env` names the gate
variable containing that host path; `id` names the provider's read-only evidence
projection. Provider evidence admission, size limits, and immutable projection
rules apply as with `--provider-evidence`. The gate reads the declared host file;
this does not snapshot the gate's copy (use `--verify-file` to snapshot an entire
verification program). The provider must use its projected evidence path, not
assume the host path exists in its workspace. Only explicitly declared files are
forwarded. The matching workflow `cook` key is `"gate-file"` (an array of JSON
strings for repeated inputs), derived from the live command tree.

An isolated Cook gate that directly invokes `homeboy` with `--extension ID`
(or `--extension=ID`) receives that controller-installed extension and its
manifest-declared shared assets. Preview lists the selected inputs, and recovery
uses the sources recorded in the Cook recipe. If the extension is not installed
on the controller, install it or supply an explicit `--gate-extension-input`;
an explicit input for the same ID takes precedence. Extension inputs preserve
relative symlinks that resolve within their input tree. Preview and execution
both reject absolute, unresolved, and escaping links. For Lab gates, Cook and
`cook --preview` also require the selected runner to advertise
`extension_inputs.relative_symlinks` before provider work. If it does not, the
error names the runner and the runner-only upgrade command.

`--gate-input-source` records provenance for already-snapshotted verification
programs. Neither flag supplies a shared gate/provider file.

Lab gates always use private HOME and XDG directories. Preview and admission
reject `--isolate-gate-home false` or `--isolate-gate-xdg false` for Lab gates
before starting a provider attempt.

With `--isolate-gate-home` or `--isolate-gate-xdg`, Homeboy puts the isolated
roots under the gate's temporary directory and sets `TMPDIR`, `TMP`, and `TEMP`
to that directory. It uses the invocation's managed scratch when the gate
path leaves room for Unix sockets, and otherwise creates a short, private
scratch directory that it removes when the gate environment is released.

## Tracker notes

A Cook that settles without publishing a pull request comments its final review
form on the GitHub issue its `--task-url` names: summary, what changed, why it
stopped (the form's `incomplete_reason`, else the delivery blocker), and the last
gate's verdict, with an AI-assistance line naming the provider and model. The
comment is keyed by cook id, so a later attempt of the same Cook rewrites it in
place, and the next Cook on that task reads it as issue context. A published
attempt posts nothing: its pull request is the record. `--no-tracker-note`
opts out.

## Incomplete Cook drafts

When the operator has verified the acceptance that an agent could not reach, use `homeboy agent-task recover <attempt> --evidence 'Live acceptance passed with this candidate build: …'` (or `--evidence @evidence.txt`). This requires a valid recorded incomplete form and passing candidate gates. Homeboy retains the original form, binds the operator attestation to the candidate and gate proof, and includes it under `## Evidence` as operator-verified. It publishes as complete without filing a follow-up; the lifecycle state is `succeeded` and the publication summary is `review_ready`. `--preflight` validates without recording an attestation or publishing. This cannot be combined with partial publication, form replacements, or regating.

For a green candidate whose agent explicitly declares `completion: incomplete`, use `homeboy agent-task recover <attempt> --publish-partial`. This preserves the recorded form, quotes its remaining scope in a draft PR, files a follow-up on the source task's GitHub tracker, and links the PR and both tracker entries. Status and batch summaries report `succeeded_partial`; the source task is referenced rather than closed unless the task explicitly requests closure. `--preflight` validates without publishing or filing issues. Both publication
routes record their receipts only after the candidate and PR dossier pass
validation and the body has rendered.

Once deterministic gates pass, a missing or failed review form never blocks publication: Cook publishes the gated candidate SHA as a draft, with deterministic task, diff-stat and gate evidence plus the review failure reason. `--publish-incomplete-draft` remains opt-in preservation for candidates that failed their gates.

`agent-task cook --publish-incomplete-draft` opts into preserving a non-empty
candidate when the attempt budget is exhausted. Cook selects the most recent
non-empty candidate that ran and failed a deterministic gate, ignoring later
timeouts, provider failures, or empty diffs. Without such a candidate, nothing
is published. Cook pushes the candidate branch and requests a **draft** PR
linked to the task URL (source refs). Its body names the source attempt and later
attempt outcomes, names the failed gates, includes
the last 40 lines of their output, and records the review form's
`incomplete_reason`. Cook still reports failure; no failed gate is accepted.
The default is off, including for historical recipes. `--no-finalize` suppresses
publication.

## Boundaries

`agent-task` is split into four operator-facing seams:

- **Lifecycle:** durable run submission, execution, inspection, cancellation, and retry.
- **Cook/review:** workspace task conveniences that compose lifecycle runs with promotion, gates, and PR finalization.
- **Provider:** executor discovery, machine-readable contracts, and redacted auth readiness.
- **Prompt store:** Homeboy-owned markdown prompts for reusable cook input.

## Subcommands

### Lifecycle

Choosing between the commands that act on an existing run:

- `status` is read-only: the run's durable state and the next command to run.
- `diagnose` is read-only: why a failed run failed (root cause, causal chain, next actions).
- `recover` acts: it performs the one next recovery step a stopped Cook's state names.
- `cancel` is a terminal stop: a queued or stale-running run is marked cancelled and nothing resumes it.

The first lifecycle open after an upgrade may repair legacy Cook scheduler
records in the existing v32 store. This does not resume the Cook or change
its candidate. Upgrade any older controller or daemon that writes to the same
store so it cannot write the retired scheduler format again.

| Subcommand | Purpose |
|---|---|
| `run-plan` | Run an `AgentTaskPlan` through the built-in Pi executor. |
| `run <run-id>` | Execute one exact durable run id, bypassing older queued work. |
| `status <run-id\|cook-id\|pr-url> [--exact] [--watch]` | Read durable run status. A GitHub PR URL resolves to its recorded publishing Cook; `--exact` requires a concrete run ID and bypasses alias resolution. `--watch` emits changed snapshots and exits when terminal or timed out. |
| `reconcile <run-id>\|--all [--dry-run\|--apply]` | Preview one durable run/group or the active fleet; mutate only with `--apply`. |
| `artifacts <run-id>` | List artifacts and evidence refs recorded for a completed run. |
| `cancel <run-id>` | Mark a queued or stale-running durable run as cancelled. Retains the writing process's PID and redacted argv in `metadata.cancellation_actor`, visible through status and independent of daemon job retention. |
| `retry <run-id>` | Submit a fresh durable run from an existing run's plan. A stopped Cook is recovered with `recover <cook-or-attempt-id>`, which owns the Cook's next-attempt provider-route overrides; `retry <cook-id> --run` performs the Cook's recovery step through `recover`. Any other retry of a Cook ID, or of a superseded attempt ID, resolves to the Cook's latest durable attempt and names it; a non-retryable latest attempt is refused with its state. |
| `prompts save\|list\|show\|remove` | Manage markdown prompts in Homeboy-owned storage. |
| `history --task-url <url> [--limit N] [--cursor C]` | Attempt history as data: every Cook and attempt for the task URL, newest first, read from the durable run store (`homeboy/agent-task-history/v1`). Without `--task-url` the error points to `list --active`. |
| `list --active [--repo R] [--task-url U]` | In-flight Cooks across repos, one row per Cook (`homeboy/agent-task-cook-list/v1`). |

`agent-task list --active` reads the same indexed active set as `runs list --kind agent-task --active` in one pass, without recomputing per-Cook status. Attempt records fold into the Cook named by their `cook_id`, so each row under `data.entities` is one Cook: `cook_id`, `repo`, `task_url`, the Cook `phase` (for example `gating`, `publishing`, or a controller setup phase such as `workspace_base_capture`) rather than the lifecycle state, `waiting_for` and `waiting_detail` when the Cook is held, `liveness`, the folded `attempts`, `age_seconds` since admission, and `last_update_age_seconds`. Rows are newest first. `--human` renders the rows as a compact table.

`agent-task history --task-url <url>` returns one entry per Cook record (`kind: "cook"`) and attempt (`kind: "attempt"`) with `cook_id`, `run_id`, `admitted_at`, `finished_at`, `state`, `outcome` (the terminal outcome kind, else the lifecycle state), `failure_class`, `candidate_head_sha`, `pr_url`, and a `summary` bounded to 280 characters. A PR URL also matches the Cook that published that PR, so `--task-url <pr>` returns the original Cook and every PR-task rework of it; cap rework from this count rather than from tracker comments. Detached Cooks are included, and only matching records count toward the page limit. `next_cursor` is present only when more matches remain; otherwise `search_status` is `complete`. Daemon clients read the same page over `GET /v1/control-plane/task-history?task_url=<url>[&limit=N][&cursor=C]`.

`homeboy runs list --kind agent-task` reads durable Cook discovery directly; `--active` adds the existing liveness buckets and per-record reconcile guidance. Both default to 20 newest rows. Use `--limit 1` for the newest match, `--cursor <next_cursor>` to continue a bounded page, or `--full` for all matching records. `--full` conflicts with `--limit` and `--cursor`.

List filters are `--repo`, `--workspace`, `--task-url`, `--since` (RFC3339 or relative age), `--status` (queued, running, succeeded, failed, cancelled), `--run-placement`, `--parent-id`, and `--branch`. Active mode accepts only `--limit`, `--cursor`, `--branch`, and `--full`; list-only filters conflict with it. Cook-specific flags require `--kind agent-task`. Opaque cursors bind the effective filters, including branch. Older records without a submitted branch do not match branch-scoped discovery.

`agent-task reconcile <run-id>` previews one run/group; `agent-task reconcile --all` previews the active fleet. Exactly one selector is required. Both mutate only with `--apply`; `--dry-run` explicitly selects preview. **Fleet reconciliation is preview-only by default**, unlike the former fleet read/mutation entrypoint. Pagination flags cannot scope fleet mutation. Applied per-run reconciliation returns the canonical control-plane acknowledgement with the workflow report under `result`.

Paged `runs list --kind agent-task` and `runs list --kind agent-task --active` inspect at most 100 physical lifecycle rows per request and return at most 100 matching rows. A supplied `--limit` above 100 is retained as `requested_limit`; `limit` reports the effective 100-row ceiling. `search_status: "complete"` means the scoped history was exhausted. `"matching_limit_reached"` means the matching output cap was reached. `"search_window_exhausted"` means discovery stopped at its bounded physical window, so an empty `runs` array is incomplete rather than proof of no matches; resume with the returned opaque `next_cursor`.

`agent-task status <run-id>` returns the canonical `ControlPlaneRun` resource (`homeboy/control-plane-run/v1`). Human summaries read that resource directly; they do not reconstruct `homeboy/agent-task-status-scope/v1` or wrap the run under `control_plane_run`. It is a non-reconciling read. For `agent-task status <pr-url>`, Homeboy finds the newest admitted run with a matching publication in the durable store and reports its `cook_id`; a rework that merely targeted the PR does not replace the publisher. New Cook PRs also list the Cook ID and attempt run ID in the **Cook run** section. Use `runs logs <run-id> [--cursor <cursor>]` for canonical `ControlPlaneEventPage`s, `agent-task diagnose <run-id> --full` for detailed failure evidence, and `agent-task reconcile <run-id> --apply` for explicit state repair.

Both `agent-task status <run> --json` and `agent-task diagnose <run> --json` include a top-level `failure` object for the first rejecting deterministic gate, or `null` when no gate rejected the candidate. It is projected from the retained gate report, including Lab receipts:

```json
{"failure":{"gate":"verify#1","command":"cargo test","exit_code":1,"termination":"completed","reason":"gate_failed","output_tail":"last 40 lines of combined stdout/stderr","artifact":"homeboy://run/<run>/artifact/<id>"}}
```

`gate` identifies the label and one-based gate index. `termination` is `completed`, `timed_out`, `no_progress`, `cancelled`, or `unavailable`; `reason` is the failure classification. `artifact` is the retained output reference, or `null` if none was recorded. `exit_code` is `null` when unavailable. Command and output are secret-redacted, and both are `null` for private gates whose reveal policy withholds full evidence. Compact status preserves the same failure schema and 40-line tail. Diagnose's summary names the gate, termination, exit code, and artifact.

For a `dependency_step_failed` gate, status and diagnose read the retained setup diagnostic without saving a download. When recorded and visible, `failure.dependency_setup` identifies the adapter, command, install exit code, primary failing `package`, known failing `packages`, a recognizable error line, and a short `stderr_tail`. When Yarn reports a package build failure on stdout and stderr has no error, the tail shows that package's build output instead. This is the dependency command's exit code, not a verdict from the gate, which never ran.

Gate-feedback retries can reuse the recorded candidate and its original base when the source checkout has advanced. This does not relax promotion's destination checks. If retry setup refuses before producing a new candidate, recover the Cook rather than the failed attempt to reach the retained candidate. When the only blocking failures are tests identified as flaky by gate comparison, `recover` selects `regate` without starting a provider attempt.

`status` and `diagnose` use the Cook recovery plan for their next action. For a retained candidate-code verdict, `homeboy agent-task recover <run>` submits the failure as candidate-bound Cook feedback to start a provider repair. Environment failures and unavailable verdicts can re-run gates without a provider attempt. Use `--regate` to re-verify with corrected gate commands or budgets; `--gate-no-progress-timeout-seconds 0` disables the no-progress limit. A Lab gate job cancelled on the runner never judged the candidate: it leaves the Cook `candidate_recoverable` with that gate unavailable (`runner.job_cancelled`), not blocked on Lab transport. Other supervision stops (`no_progress`) and `baseline_red` also suggest `homeboy agent-task recover <run> --regate`.

If the recorded destination for a rebased PR continuation is back at the exact, clean PR head it started from, recovery reapplies the attempt's harvested candidate before running gates. It does not reset a dirty destination or a destination that moved to another branch or commit.

A wall-clock timeout names the effective limit and its source and suggests a higher `--gate-timeout-seconds` value. To re-run the timed-out gate on the preserved candidate, pass that higher limit to `homeboy agent-task recover <run> --regate`; replaying the same or a lower limit is refused. For future Cooks, set `agent_task.gate_timeout_seconds` in the component config.

An admitted recovery (including `--regate`) names its controller daemon step job, not an undecided placement. `status` includes `recovery_step` with the intent, job, step, state and exit code; a failure before any new gates start is shown as the current blocker instead of being hidden behind the candidate's original gates. `diagnose` includes the same execution as `recovery_attempt` and prioritizes its recorded failure. While a step is in flight, `recovery_step.progress` carries the latest lines of the step job's own log (`latest`, `recent_lines`, `log_path`), such as the gate run in flight and the verdicts of finished runs, and `diagnose` summarizes the step with its latest line, so a long regate does not look hung. In-flight steps direct the operator to status/watch; admission is not proof that the gates passed.

While a Cook attempt is still live, `status` and `diagnose` label the observation provisional and point to that attempt’s candidate, if one exists. A terminal provider execution can still have a live Cook continuation; status names the worker, continuation retry count, and active Lab gate job when available. `cancel <cook-or-attempt>` requests that worker to stop. `recover <id> --cancel-step` can stop the continuation without fencing the Cook or discarding its candidate.

Terminal non-success status uses the current delivery/controller blocker, or, when none exists, the first non-success aggregate outcome's recorded `failure_classification` and first diagnostic. The existing `blocker.message` carries that cause and `blocker.reason` carries its matching next action (timeout/route retry, credential repair, or candidate recovery); no parallel reason record is written. Missing diagnostics are reported explicitly rather than presented as a failure cause. Status reads the record and its aggregate from the run's single SQLite row; there is no separate run-directory aggregate file.

A controller publication receipt proving `review_ready`, `draft_published` or `succeeded_partial` takes precedence over older terminal or promotion snapshots. Status reports success, the publication state and PR URL (number when no URL was recorded), with no stale failure blocker. Atomic Lab staging completion receipts and resolved-route credential admission are tracked separately in [#16326](https://github.com/Extra-Chill/homeboy/issues/16326).

Each status `artifacts` entry has a control-plane reference `id`, distinct from an
artifact-store byte ID. A producer-artifact `uri` retains the exact task and artifact,
for example `homeboy://agent-task/run/<run-id>/artifacts#task=<task-id>&artifact=<artifact-id>`.
Use that URI for artifact selection and `runs artifacts <run-id>` to inspect
the producer's recorded artifact. For byte downloads, obtain the storage-owned
ID from `runs artifacts <run-id>` and pass it to `runs artifact get`. Unknown
fragment fields are omitted from status; artifact selection does not preserve
credential-bearing fragments or arbitrary URLs.

`agent-task status <run-id> --watch` polls the same canonical resource. Every material resource change is emitted immediately as one bounded `homeboy/agent-task-status-watch-event/v2` JSONL event on stderr. Stdout is the bounded `homeboy/agent-task-status-watch/v2` final envelope. Polls default to every `5s` and stop after `30m`; `--interval <duration>` and `--timeout <duration>` require `--watch`. A terminal failure exits nonzero; a timeout returns the latest partial status and exits `124`.

### Candidate checkout

`homeboy agent-task candidate checkout <cook|attempt> --into <worktree>` fetches
and checks out the canonical candidate on the Cook's declared head branch. Cook
aliases use the durable candidate selection, not simply the newest attempt.
The command prefers `refs/homeboy/candidates/<cook>` in the promotion target;
otherwise it downloads the candidate git bundle and fetches its recorded
`candidate_sha`. The destination must already be a git worktree with no staged,
unstaged, or untracked changes. Git also refuses a branch held by another worktree.

### Resource Behavior

Resource admission follows command capability rather than command names. Bounded
controller metadata reads (`status`, `runs logs`, metadata-only `runs artifacts`,
`runs list --kind agent-task`, and their loop/controller equivalents) run locally by
default and produce no hot-machine or Lab-routing guidance. This keeps recovery
inspection available when a runner is disconnected, stale, or reports conflicting
readiness. An explicit `--runner` retains runner-resident polling for status,
`runs logs`, `runs artifacts`, `runs list --kind agent-task`, and other state reads when the durable
state lives there. Provider execution, deterministic gates, explicit evidence
hydration, and review remain subject to their admission and
routing contracts. Reconciliation is an explicit workload even when it begins
with an inspection.

Machine-readable `cook`, `recover`, `recover --candidate-ref`, and `status` responses default to bounded summaries: stable ids, states, totals, timestamps when present, artifact/evidence references, and actionable failure reasons are retained while nested provider evidence is projected away. Use `cook --full`, `recover --full`, `recover --candidate-ref <sha> --full`, or the emitted `full_command`; use the emitted `evidence_command` (with `--task` or `--kind`) to retrieve selected durable evidence.

### Cook/Review

The PR's Verification section distinguishes a successful gate command from tests
that ran and passed. An exit-zero prerequisite or skipped test script can still
satisfy a command gate. Cook reports explicit skips and deferrals, leaves
execution unconfirmed when there is no test outcome, and only shows counts
when the runner supplied them. Use the retained gate evidence, not the command's
exit status, to assess runtime coverage. Repository PR templates get the same
gate outcomes. Cook adds a Verification section when the template has no
testing heading, and drops any manual step that repeats a gate command, so its
expected result cannot contradict the recorded outcome.

### File-backed verification gates

Use `--verify-file <path>` or `--private-verify-file <path>` for shell programs
with loops, quotes, newlines, or `$variables`. Each option is repeatable. Homeboy
reads the regular UTF-8 file from the controller invocation directory before it
provisions a worktree or dispatches a provider, then executes and persists that
exact snapshot. Changing the source file afterwards cannot change the Cook.

```sh
homeboy agent-task cook --prompt @task.md --to-worktree project@fix-gate \
  --verify-file ./quality-gate.sh \
  --private-verify-file ./private-gate.sh
```

For example, `quality-gate.sh` can contain this program without shell-argument
interpolation:

```sh
for file in src/*.rs; do
  cargo fmt --check -- "$file"
done
```

Relative paths resolve from the directory where the `homeboy` controller command
starts, not from the destination worktree. Quote inline gates with single quotes
when they are concise, such as `--verify 'cargo fmt --check'`; use a file for
complex programs. Files must be readable, non-empty, regular files no larger than
1 MiB. Durable gate policy records `source_kind`, SHA-256 digest, byte size, and
redaction policy. Public file paths are retained as provenance; private file paths
and private program text are redacted from that provenance. Existing inline
`--verify` and `--private-verify` commands remain supported.

Private gate programs, whether inline or file-backed, use the existing trusted
durable Cook recipe boundary so retries and adoption can replay the declared gate.
They are not protected as secret material at rest. Homeboy excludes private gate
text and paths from preflight summaries, reviewer-facing
evidence, and agent feedback according to `--private-gate-reveal`; operators who
need encrypted secret storage should supply a non-secret command that retrieves
credentials at execution time rather than place credentials in a gate program.

A Cook-batch passes private gates to each child Cook as `--private-verify` flags
in its workflow definition, which the daemon job store retains like any other
admitted workflow; the same `--private-gate-reveal` policy applies to each child.

### Bench compare gates

`--verify-bench <spec.json>` (repeatable) attaches `homeboy bench compare` as a
visible gate that compares the Cook's immutable base with the candidate on a
corpus. The spec's `fail_on` (`new-blockers`, `regressions` or `never`) decides
pass or fail. The compare runs both sides itself, so a red bench gate is never
replayed on the base or accepted as an inherited failure. The compare artifact
and its aggregate summary appear in the gate result, in
`cook_summary.gates[].bench_compare`, and in the notification. See
[`bench compare`](bench.md#as-a-cook-gate) for the spec fields.

### Repro gates

Green gates show only that a candidate did not break them. Declare a repro to
prove the candidate fixes the issue: `--repro <command>` or `--repro-file <path>`
(repeatable, snapshotted like `--verify` / `--verify-file`) names a command that
fails on the base and passes once the issue is fixed.

```sh
homeboy agent-task cook --prompt @task.md --to-worktree project@fix-reload \
  --repro 'cargo test -p project reload_keeps_state' \
  --verify 'cargo test -p project'
```

- Before the provider starts, Cook runs each repro against a detached checkout
  of the pinned base, in the same placement and gate environment as the gates.
  The result is recorded on the Cook's first run as `cook_repro_base`.
- If a repro passes on the base, it does not reproduce the issue. The Cook
  stops before dispatch with the outcome `repro_passes_on_base` and a next
  action: change the repro to a command that fails on this base.
- If every repro fails on the base, the Cook proceeds and each repro also runs
  as a visible gate on the candidate.
- The PR body's Verification section records `repro: verified` (failed on base
  and passed on the candidate), `repro: failed_on_candidate`, or `repro: none`.

Without a repro, `--preview` (`resolved.gates.repro_warning`) and the Cook start
summary warn that the declared gates do not prove the issue, and the review
evidence records `repro: none`. This is a warning, not a refusal. A repro needs a
controller-local source checkout.

### Self-review

`--self-review <extension>` opts a Cook into an AI review of its candidate
before publication. The extension is an installed reviewer that implements the
[`review ai`](review.md) producer contract. Each review is bounded to 600
seconds. The choice is stored with the Cook recipe's gate policy
(`gate_policy.self_review`), so retries and recovery keep it.

```sh
homeboy agent-task cook --issue https://github.com/org/repo/issues/12 \
  --to-worktree project@fix-12 --verify 'cargo test -p project' \
  --self-review my-reviewer
```

- The review runs after every deterministic gate passes and before commit,
  push and PR. It sees the committed candidate in a detached checkout.
- The review runs where the `--verify` gates run, at the same placement and
  through the same runner path (`homeboy review ai` as a gate command, with the
  reviewer extension linked into the gate environment). For a Lab-placed Cook
  the reviewer must be installed and authenticated on the runner.
- Admission and `--preview` probe the reviewer at that placement
  (`review ai --preflight-only`). A reviewer that cannot run there refuses the
  Cook before any work (`self_review_unavailable`).
- The request's `rubric` carries the task text (the task instructions plus any
  operator feedback) and the repository's root `AGENTS.md` at the candidate.
  Homeboy adds no rubric of its own.
- Only a completed review with a `block` verdict blocks. Its findings become
  gate feedback (gate id `self-review`) for the next attempt, within the
  attempt budget. `pass`, `findings` and `inconclusive` verdicts publish.
- When the budget is spent and a blocking review is still open, the candidate
  publishes as a draft. The draft reason and the PR body's `Self-review` section
  list the open findings.
- A reviewer that is skipped, times out, fails or returns an invalid response
  never blocks and never consumes an attempt. The failure is recorded and the
  candidate publishes.
- The reviewer, candidate SHA, verdict, execution and findings are recorded on
  the attempt (`self_review`). They appear in the review dossier and in
  `agent-task diagnose <run-id>`.

### Provider Execution Budgets

Every agent-task plan serializes one `execution_budget` per task: total provider
executions, same-provider retries, and cross-provider rotations. Configured
rotation is funded by default; a total cap that would remove configured
fallbacks is rejected before dispatch.

Explicit budget objects require `version: 1`. Other versions are rejected on
plan admission and readback; reading a plan never upgrades or rewrites it.
Omitting the budget in an authored plan uses the current schedule default.

```bash
# Use configured rotation and derive its execution allowance.
homeboy agent-task cook --prompt @task.md

# Allow one same-provider remediation retry in addition to rotation.
homeboy agent-task cook --prompt @task.md --max-attempts 2

# Explicitly select and confirm a model pin instead of configured rotation.
homeboy agent-task cook --prompt @task.md --model openai/gpt-5.6-terra \
  --acknowledge-model-override
```

Plan and `agent-task status` output show the
resolved defaults before provider execution;
an exhausted run records which budget stopped further execution.

The rotation allowance is derived from the configured
`agent_task.rotation` policy: the rotation chain funds its own reachability, so
`N` effective fallback entries resolve to `N` rotations and `N + 1` total executions
(bounded by the policy's own `max_attempts`). Without a configured rotation the
derived budget is still one execution and no rotation. Same-provider retries
fund gate and required review-form remediation on the same provider identity.
Cook derives their allowance from `--max-attempts`; generic dispatches use
`--max-same-provider-retries`. Their executions are funded in addition to
configured rotation. An explicit model override can pin a run only after
`--acknowledge-model-override` or interactive confirmation, including when the
selected model already belongs to the configured chain. Backend or selector
overrides retain configured rotation.
Cook states the effective rotation on submission, e.g.
`cook: rotation: 2 fallback provider(s), up to 3 provider execution(s)` or
`cook: rotation: disabled (1 provider execution(s))`.

The same submission also states the resolved wall-clock budget of one provider
execution, e.g.
`cook: provider timeout: 1200s per provider execution (override with --timeout-ms)`.
It defaults to 1200000 ms (20 min) and is overridden per run with `--timeout-ms`.
A provider still running at its deadline is cancelled. When the Pi session
records an outstanding tool call, a timeout without a recoverable candidate
reports `provider_timeout_tool_call_in_flight` with the command excerpt and
elapsed time. Long tool calls remain subject to the existing attempt budget;
there is no new per-tool deadline.

Cook's Pi process gets private `HOME` and `TMPDIR` directories under its
controller scratch allocation. Pi, Git, GitHub CLI, and Rust tooling get
explicit configuration paths rather than relying on the original home. This
keeps searches rooted at `~/` out of shared workspaces but does not sandbox
absolute paths. Executor stdout and stderr log captures keep their most recent
16 KiB.

### Command Policy

An execution budget bounds *how long* a provider may run. A command policy
bounds *what it may run*. On a resource-constrained host the two are not
interchangeable: an agent that spends its whole budget compiling produces zero
edits, and prompt text prohibiting the compile is a request the agent is free to
ignore — it has been, twice, escalating (#11481).

```bash
# Refuse the heavy commands for this cook, and say why.
homeboy agent-task cook --prompt @task.md \
  --deny-command 'cargo test' \
  --deny-command 'cargo build' \
  --command-policy-reason 'this host routes builds to CI; make your edits and push'

# Allow-list mode: only these patterns may run.
homeboy agent-task cook --prompt @task.md \
  --allow-command 'cargo fmt' --allow-command 'git *'
```

Set it once for the whole machine so every cook inherits it without a flag:

```bash
homeboy config set /agent_task/command_policy '{
  "deny": [
    { "pattern": "cargo test", "reason": "this host routes builds to CI" },
    { "pattern": "cargo build" }
  ],
  "reason": "shared host; heavy compiles OOM the box"
}' --json
```

Per-cook flags **extend** the host policy rather than replacing it, so a
host-level refusal cannot be dropped by forgetting a flag.

**Pattern matching.** A pattern is a token sequence matched anywhere in the
command line, so `cargo test` also refuses
`timeout 1200 cargo test -q -p homeboy-agents`. Shell operators are token
separators, so `make deps && cargo build` still matches `cargo build`. `*` globs
within a token (`cargo *`); `**` spans whole tokens (`cargo ** test` matches
`cargo --quiet test`). In deny-list mode an `--allow-command` is an explicit
exemption that beats a deny rule; in allow-list mode a deny rule wins.

**What a refusal looks like.** The agent receives an
`homeboy/agent-tool-result/v1` with status `denied`, an
`agent_tool.command_denied` diagnostic carrying the matched pattern, the
operator's reason, and the alternative to take instead. The denial is also
recorded on the `homeboy/agent-tool-dispatch-evidence/v1` record, so "the agent
tried to compile and was refused" is visible in run evidence afterwards rather
than being invisible or indistinguishable from a command that silently failed.

**Where it is enforced — read this before trusting it.** Homeboy structurally
enforces the policy at the boundary it owns: every request reaching
`homeboy agent-task tool dispatch` (and the in-process control-plane dispatcher)
is evaluated and refused before it runs, including for tools whose policy
execution location is `runner`. The policy travels to the provider inside
`request.policy.tools.commands` and via `HOMEBOY_AGENT_TOOL_POLICY_JSON`, and its
`homeboy/agent-command-policy/v1` schema is advertised in the core contract.

A provider runtime that executes shell commands **inside its own process** never
crosses that boundary. For those runtimes — which is most coding-agent runtimes
today — this is a declaration the runtime is expected to honour, plus a hard
constraint restated in the provider prompt. It is not containment. That gap is
deliberate and stated here rather than papered over; closing it requires the
runtime to route its shell tool through the dispatch command Homeboy already
hands it in `HOMEBOY_AGENT_TOOL_DISPATCH_COMMAND`.

### Supervision policy: how much a provider session may consume

The command policy bounds *what* an agent may run. It cannot see an agent that
stays entirely inside its permitted commands and still grows to nine gigabytes
across forty child processes, and neither can an execution budget that counts
attempts. Homeboy used to learn the cost of a session only after the process
boundary closed.

`agent_task.supervision_policy` is the resource half. It is host config, and it
is opt-in: with nothing declared, a cook behaves exactly as it did before.

```bash
homeboy config set /agent_task/supervision_policy '{
  "budgets": [
    { "metric": "rss_mib", "limit": 6144, "action": "warn" },
    { "metric": "rss_mib", "limit": 10240, "action": "stop",
      "reason": "15Gi box with four agents on it" },
    { "metric": "no_progress_seconds", "limit": 1800, "action": "stop" }
  ],
  "backends": {
    "bench": []
  },
  "reason": "shared host"
}' --json
```

**Metrics** are things any host can observe about any provider, so supervision
stays runtime-neutral:

| Metric | Meaning |
|---|---|
| `elapsed_seconds` | Wall-clock time since provider execution began. |
| `rss_mib` | Resident memory across the provider's whole process tree. Summing double-counts shared pages, so it is an upper bound. |
| `child_processes` | Processes observed under the cook. |
| `no_progress_seconds` | Time since the destination worktree last changed. This is the stall detector: a cook burning memory while writing files is working, one that has written nothing for twenty minutes is not. |

**The ladder** is `warn` → `nudge` → `stop`. Several budgets on one metric are
how you say "tell me at 6 GiB, stop it at 10". A breach is announced once and
again only when it climbs a rung, so the heartbeat channel stays worth reading.
A `stop` terminates the provider's process tree (SIGTERM, then SIGKILL for
survivors) and leaves the controller alive to record why.

`nudge` currently records and surfaces an escalation between `warn` and `stop`;
it does **not** yet inject feedback into the running session, because Homeboy
has no channel into a live provider's reasoning (#7451, #7530).

A `backends` entry **replaces** the global budgets for that backend rather than
extending them — unlike the command policy, where extension is the safe default.
An empty list opts a backend out entirely.

**Unobserved is never zero.** Every metric is optional at the sample, and an
absent metric never breaches a budget. A host with no `ps` has no memory or
process reading; a cook with no destination worktree has no progress reading.
Reporting those as `0` would make every budget fire immediately on exactly the
hosts that can least afford a spurious kill.

**Evidence.** Each heartbeat appends to `cook_resource_timeline` (a rolling
window of samples) and every decision appends to `cook_supervision_events`,
which also records whether an ordered termination actually succeeded. The two
are separate arrays so an hour of quiet samples cannot evict the decision that
explains a stop. `agent-task status` projects both under
`liveness.supervision`.

| Subcommand | Purpose |
|---|---|
| `cook` | Run one workspace task through the patch-artifact handoff workflow. |
| `fanout cook-batch <issue-url>... --repo <repo>` | Cook independent issues as one workflow instance: one child Cook per issue, a bounded wave, and a join gate. |
| `batch-prepare <issue-url>... --repo <repo>` | The `prepare` step of a cook-batch: resolve the base once, name each child, and prepare the shared Lab workspace bundle. |
| `recover <id> [--preflight] [--cancel-step \| --replace --reason <TEXT>] [--regate [--gate-timeout-seconds <S>] [--gate-no-progress-timeout-seconds <S>]] [--wait[=DURATION]] [--admission-timeout <DURATION>]` | Resume a queued or stale-running non-Cook durable run, or plan and admit the one recovery step a Cook needs (continue, regate, retry, reconcile, publish, or relaunch; a continue may first rearm a failed continuation, and a retry may replace a stale checkpoint). A Cook whose admission failed before materializing is relaunched from its recorded admission inputs under a fresh run id; the source records `recovered_by`, the relaunch records `recovered_from`, and a repeated `recover` of the source returns that relaunch. Without recorded admission inputs it is refused with guidance to re-run the original `cook` command. Continuation, rearm, and regate are admitted through the durable daemon execution outbox; the command promptly returns the run, selected step, owning job, and `homeboy agent-task status <id> --watch`. A repeated recovery reports `step_in_flight` rather than waiting for the owner; its `next_actions` name status/watch, `--cancel-step` and `--replace --reason <TEXT>`. `recover <id> --cancel-step` stops the in-flight recovery step through its daemon job (the step child receives SIGTERM, withdraws queued or running runner work and releases its operation lease) and waits up to five minutes for it to finish, reporting `step_cancelled`, `cancel_pending` or `no_step_in_flight`; it admits nothing. `--replace --reason <TEXT>` supersedes an in-flight step, a blocked step, or a stale interrupted adoption and then performs the requested recovery. If a stopped step has not finished, it admits nothing and exits nonzero. `--wait[=DURATION]` follows status/watch progress on stderr for up to 30m by default; timing out exits nonzero without cancelling daemon-owned work. A complete candidate blocked only by gates that did not execute selects `regate`: run the recorded gates and publish on green without provider work. An applied candidate that failed its gates with no admissible continuation also selects `regate`, so plain `recover`, `status`, and `diagnose` all name it. With `--regate`, an explicitly passed `--gate-timeout-seconds` or `--gate-no-progress-timeout-seconds` (alias `--gate-no-progress-seconds`; `0` disables it) replaces the recorded per-gate budget for that regate, even at the CLI default, and is recorded as operator authorization in the candidate's gate proof; budget flags without `--regate` or corrected verify commands are refused rather than ignored. A regate's gates run on the Cook's recorded gate placement (a Lab Cook's gates follow its attempt runner) unless the global `--placement` selects another: `--placement local` runs them on this controller and `--placement lab` on the ready Lab runner, and `lab-or-local` is refused. The recover report's `gate_placement` (and the human summary's `Gate placement:` line) names where the regate's gates run. `--regate` explicitly selects the newest candidate-bearing attempt, even when a later attempt was cancelled; an exact attempt ID selects that candidate. Every regate outcome is persisted: a regate whose fresh gates fail or cannot execute becomes the attempt's latest promotion (the earlier one stays in promotion history), so `status` and `diagnose` show the new gate run. After an interrupted gate execution, a fresh rerun requires `--reason <TEXT>` and the original owner must no longer be live. `--preflight` reports the step and its read-only admission without mutation; `--timeout-ms`, `--backend`, `--selector`, and `--model` re-dispatch a continuation with an explicit provider override. `--regate` with `--verify`/`--verify-file`/`--private-verify` re-verifies an applied candidate whose gates failed, deferred or timed out, with those commands recorded as the operator authorization; `--regate --promotion <SPEC> --reason <TEXT>` records external candidate-bound proof instead, and `--regate --reason <TEXT>` records the operator's authorization when the regate reruns gates after an interrupted execution; `--review-form <SPEC>` with top-level `tool`, `model` (a concrete model), and `author` document fields, plus `--review-override`, feed publication. `--title <TITLE>` sets the publication title (PR title and commit subject) ahead of any recorded or review-form title; if the candidate still needs continuation to run its gates, recovery records the title and admits that continuation instead of publishing. The component's title policy is checked at publication, not before the gates. Cook publication reuses the component identity recorded at admission when available. A recovery step waiting for Lab admission or a queued runner gate job reports in its log what it waits for (runner, admission reason such as `capacity_reached`, queue position when known, runner job, elapsed time). Signalling the recovery step, or `--admission-timeout <DURATION>` elapsing during one admission wait, stops the step promptly: queued gate work is withdrawn, the operation lease is released, no start fence is kept, and it exits non-zero (`124` for the timeout, `128+N` for signal N). A gate's start fence is written only once its runner job leaves the daemon queue, so the next `recover --regate` needs no authorization. The controller records each gate job's id as soon as the daemon accepts it, and the daemon stamps the job's start when it admits it; if the controller dies before it sees that start, `recover` (and `--preflight`) reads the daemon record: a gate still running is reported with its `homeboy runner job logs` command instead of a regate, a finished gate becomes the start fence it never wrote (which the regate supersedes on the record), and a job reaped from the queue started nothing, so the regate runs without authorization. The regate adopts a finished gate job's result instead of running the gate again when its receipt is retrievable and bound to the recorded candidate and gate commands (green publishes, red records the gate failure); `--preflight` reports this as `result.gate_job_adoption`. A receipt that cannot be read or names another candidate or command is not adopted: a fresh gate requires `--reason`, and the receipt rejection is recorded in `replacement_gate_job_adoptions`. |
| `review <run-id>` | Build a durable aggregate review envelope from run state, logs, artifacts, and promotion hints. |
| `recover <run-or-cook-id> --candidate-ref <sha>` | Adopt an immutable commit candidate through the recorded cook gates and finalization policy. |
| `finalize-pr` | Finalize a green manual-finalization candidate. A stopped Cook publishes through `recover`. |
| `accept <run-id> --verdict accepted\|rejected --token <token> --evidence-ref <ref>` | Record an independently verified acceptance decision for an applied candidate. |

`recover <id> --candidate-ref <sha>` accepts `--attempt <N>`, `--replace --reason <TEXT>`, and `--adoption-model <MODEL>` (candidate authorship, distinct from the retry-route `--model`). Candidate adoption conflicts with `--preflight`, `--regate`, and route overrides. It accepts only immutable commits from the recorded cook source workspace.
Cook promotes patch-artifact candidates itself through the controller-owned
ingestion and gate path; continue a stopped Cook with `recover <cook>`.

If a first Cook admission finds an already-implemented dirty candidate, it
fails before provider execution and returns the durable Cook/run plus this
recovery sequence: commit the candidate in the named worktree, run `agent-task
review <run-id>`, then run the emitted `agent-task recover <cook-id>
--candidate-ref HEAD --adoption-model <model>` command. Adoption verifies the immutable
commit through the recorded gates and finalization policy; it does not create or
apply provider patch content.

`finalize-pr` is the core-owned publication boundary for external runtimes. Its
`homeboy/agent-task-pr-finalization/v1` report keeps the legacy top-level
`status`, `pr_action`, `pr_number`, and `pr_url` fields, and also emits explicit
structured contracts:

- `publication_intent`: `homeboy/agent-task-publication-intent/v1`, describing
  the requested review publication target, source refs, artifact refs, changed
  files, and Homeboy proof.
- `publication_proof`: `homeboy/agent-task-publication-proof/v1`, describing the
  adapter action/ref that satisfied the intent.
- `finalization_outcome`: `homeboy/agent-task-pr-finalization-outcome/v1`, tying
  the terminal finalization status to publication status/action, branch refs, PR
  refs, changed files, and commit/push/publish booleans.

Extensions and lab runners should delegate PR creation/update and proof assembly
to this command instead of recreating GitHub publication logic locally.

#### Idempotent Admission

`cook --admission-key <key>` (workflow/JSON field `admission-key`) makes
admission idempotent. While a Cook admitted with that key is in flight, another
submission with the same key admits nothing and returns that Cook's `cook_id`,
`latest_run_id` and status. Once the Cook is terminal, the key is free again.
The check and claim run under one durable per-key lock held through admission,
so concurrent submitters admit exactly one Cook.

#### One In-Flight Cook Per Task URL

`cook --task-url <url>` refuses to admit a second Cook while another Cook for
the same task URL is in flight. The validation error's
`details.concurrent_task_cook` names that Cook's `cook_id`, `run_id`, `status`,
`phase`, `status_command` and `cancel_command`. Task URLs match ignoring query,
fragment, trailing slash and case. Terminal Cooks (succeeded, failed, cancelled,
or `candidate_recoverable` with no live owner) do not block a fresh Cook. Cooks
that both name an explicit `--head` and push different heads are separate slices
of one task and run in parallel. A Cook still pending resource admission counts
as in flight, and the check runs at submit, so a refusal exits non-zero before
anything is admitted; a replayed admission is never refused later. A Cook
without `--head` whose prompt differs from every in-flight Cook for an issue URL
runs as its own slice on a derived head, `fix/issue-<n>-<repo>-<prompt hash>`.
The same prompt, or an explicit `--head` matching an in-flight Cook's, is
refused. Pass `--allow-concurrent-task` to admit an intentional second Cook. Fanout workflow
Cook steps own their per-item identity and are not checked.

#### Independent Acceptance

`cook --require-acceptance --acceptance-authority <authority> --acceptance-policy <policy>`
adds an independent acceptance boundary. Homeboy creates its durable `pending`
record only after an applied promotion has recorded the candidate and verified
base, following successful deterministic gates. Provider output and review forms
remain evidence but cannot satisfy this decision.

The runtime must register an `AgentTaskAcceptanceVerifier`. Its attestation must
match the declared authority and policy and include an actor, timestamp, provider
reference, and opaque verifier/configuration provenance. The CLI token is passed
only to that verifier and is never persisted. `accept` requires at least one
evidence reference. Replaying an identical decision is idempotent. A changed
candidate or verified base archives the old decision and creates a new pending
record. A rejection preserves its evidence and permits one repair continuation.
Finalization reports and persisted Cook finalization evidence project the same
authoritative acceptance record.

A stopped Cook publishes through its `publish` recovery step. `recover`
resolves a Cook ID to the attempt `agent-task status` reports, then hydrates the
run, worktree, base snapshot, candidate, changed files, gates, source
references, model/tool disclosure, and accepted review form from the durable
Cook recipe and applied promotion. It fails closed when either record is absent,
malformed, belongs to another attempt, or no longer matches the candidate.
`--preflight` performs the same hydration and complete validation without
commit, push, or pull-request mutation:

```bash
homeboy agent-task recover cook-9750 --preflight
homeboy agent-task recover cook-9750 \
  --review-override 'summary=Guard the reload path.@reviewed issue #9750'
```

An applied candidate whose deterministic gates failed, deferred or timed out is
re-verified with `--regate`. Operator-supplied gates (`--verify`,
`--verify-file`, `--private-verify`) run against the already-applied candidate;
supplying them is the operator authorization, recorded in the replacement
proof's `operator_authorization` with the commands that ran, and a passing
regate publishes in the same recovery. `--promotion` with
`--reason` records externally produced candidate-bound proof
through the same step instead of executing gates:

```bash
homeboy agent-task recover cook-9750 --preflight --regate \
  --verify 'cargo test exact::replacement'
homeboy agent-task recover cook-9750 --regate \
  --verify 'cargo test exact::replacement'
homeboy agent-task recover cook-9750 --regate \
  --promotion @replacement.json \
  --reason 'approved external gate evidence'
```

Manual finalization first reuses every authoritative green gate from the same
run's durable promotion receipt when its base, target worktree, candidate tree
and digest, and exact commands remain bound to the current candidate. The report
labels these gates as `verified_inherited`; any stale, red, or malformed receipt
requires fresh verification instead of silently accepting it.

When multiple registered components share the candidate repository, pass
`--component <component-id>` with `--manual-finalization` to select the component
whose review profile applies. Homeboy verifies that the explicit component is
registered and matches the candidate path. Cook publication through `recover`
derives component identity from its durable record; its `--component` is only a
fallback for a record that names none.

Fresh manual finalization can execute repeated candidate-bound verification
commands and derive separate gate results plus reviewer evidence from them:

```bash
homeboy agent-task finalize-pr --manual-finalization \
  --verify 'homeboy review test homeboy' ...
```

Each `--verify` runs against the same clean committed candidate in an isolated
detached checkout. Homeboy hydrates declared dependencies there, retains structured
setup provenance, and derives one gate result and reviewer test step per command.
Manual finalization writes no lifecycle intent or receipt. To retry, rerun the
same command: the same tree and dates produce the same head SHA, and publication
finds or creates one PR. `recover` also resumes queued or stale-running non-Cook runs. Gate setup, here and before promotion gates, hydrates the checkout
root plus only the descendant dependency roots whose checkout-relative path a
gate command names (for example `cd php-transformer && composer run lint`).
Existing `--gate-result`, `--targeted-check-run`, and `--test-step` remain
the explicit external-proof import path for verification that already occurred;
they cannot be combined with `--verify`.

Strict repeated-value shapes are `--gate-result NAME=STATUS[:DETAIL]`,
`--test-step COMMAND=>EXPECTED`, `--changed-public-contract ID=>SUMMARY`, and
`--review-override TARGET=VALUE@PROVENANCE`. Issue references accept `#NUMBER`,
`OWNER/REPO#NUMBER`, or an HTTPS `github.com/OWNER/REPO/issues/NUMBER` URL.
Declaring a changed public contract requires one complete evidence bundle:

```bash
homeboy agent-task finalize-pr ... \
  --changed-public-contract 'cli.finalize-pr=>Adds durable recovery input' \
  --compatibility-impact 'Additive CLI input; existing manual mode remains supported.' \
  --external-consumer-impact 'External runtimes may replace reconstructed commands.' \
  --external-usage-status completed \
  --external-usage-source 'repository call-site search and CLI integration tests' \
  --external-usage-limitations 'No consumers outside indexed repositories were inspected.' \
  --external-usage-url 'https://github.com/Extra-Chill/homeboy/issues/9750'
```

#### Generated paths

Declare release-owned output in `.gitattributes`, for example
`dist/*.bundle.mjs linguist-generated`. Cook keeps those paths at the base
version in its candidate. If a Lab gate rewrites a tracked path marked generated
in the admitted candidate, Homeboy restores it and lists it in
`workspace_mutation.generated_paths_restored`. Other changes to the candidate
still fail the gate, and restoring generated files does not turn a nonzero
command exit into a pass.

#### Gate runtime admission

Cook checks literal bare executable names in declared gate commands before
provider dispatch. Each must resolve on the selected local gate environment's
PATH or the connected runner's authenticated readiness receipt. Missing tools
report `gate_runtime_unavailable` with the gate, executable, runner, and next
action. Shell builtins, keywords, dynamic expansions, and path-style commands
(such as `./scripts/check.sh`) are not inferred: the candidate may supply those
scripts. This check does not execute gate commands or infer runtimes hidden
behind extension commands.

#### Verification evidence

Cook agents report verification observations in `review_form.evidence` (`summary`
and an optional reviewer-accessible `url`). Homeboy renders those entries under
`## Evidence` in the PR body and retains run evidence outside the checkout.
Do not commit per-issue verification reports, command transcripts, or handoff
notes under `evidence/`, `docs/evidence/`, or another repository directory.
Lasting user or architecture guidance belongs in the relevant documentation page.

At publication (including preflight), Homeboy compares the verified base with the
candidate tree. Added files under `evidence/` or `docs/evidence/` produce a visible
warning in the PR's Evidence section asking for removal before merge; they do
not block publication or discard the agent's reported evidence. Renames into
these directories count as additions. Deletions, including cleanup of old notes,
are not flagged, and untracked worktree files are not candidate evidence.

#### Review Dossier Migration

`finalize-pr` accepts typed reviewer fields without breaking existing invocations.
Explicit `--summary`, repeated `--what-changed`, and `--test-step COMMAND=>EXPECTED`
take precedence. When omitted, Homeboy derives the dossier
from the legacy fields: `--title` supplies Summary, `--attempt-summary` supplies
What changed, each `--targeted-check-run` supplies a `COMMAND=>passes` test step,
and `--manual-reviewer-check` supplies a reviewer command with its expected
observation. `--closes` and
`--relates-to` are the only issue-relationship inputs; source URLs never imply
closure. Use `--review-override TARGET=VALUE@PROVENANCE` only for `summary` or
`what_changed`; override provenance remains in JSON output.
Normal finalization hydrates `--run-id`; `--manual-finalization` is the explicit
migration mode for a manually prepared candidate with no durable run.

#### Single-Issue Cook

With `agent-task cook --task-url <GitHub issue URL>`, Cook reworks the issue's
single open linked PR on that PR's head branch and prints the resolution. Only
an open PR in the issue's own repository that GitHub links as closing the issue
qualifies; a PR that merely mentions the issue, or lives in another repository,
is ignored. With no qualifying PR, it
chooses a fresh issue-derived branch (adding `-2`, `-3`, … when an earlier
attempt occupied the default name), rather than adopting closed or merged work.
Several open linked PRs are refused with their URLs; select one with
`--task-url <PR URL>`. If the PR already has a publishing Cook in this
installation, `cook` refuses before admission and prints the command to submit
feedback to that Cook. Use that command instead of creating a second Cook on
the same branch.

`--repo` accepts a registered component slug (`blocks-engine`), a local
checkout path (`~/Developer/blocks-engine`, or any clone whose remote matches a
registered component), or a GitHub `owner/repo` (`Extra-Chill/blocks-engine`);
all three resolve to the same component. An unmatched value fails with the
accepted forms and the closest registered components.
Output plan metadata `cook_issue_resolution` reports `pr_rework` or
`fresh_branch` and the issue/PR URLs or chosen head. GitHub lookup failures
stop resolution rather than guessing. Callers need not invent per-pass branch
names or route issue URLs to PR URLs themselves.

Use `agent-task cook` for one issue or one workspace task. It is the non-fanout
path: create or reuse one task worktree, dispatch one provider run, promote the
patch artifact into `--to-worktree`, run deterministic gates, retry red gates up
to `--max-attempts`, and finalize the green result into a PR unless
`--no-finalize` is set.

```bash
homeboy worktree create homeboy \
  --branch fix/issue-6453 \
  --from origin/main \
  --task-url https://github.com/Extra-Chill/homeboy/issues/6453

homeboy agent-task cook \
  --repo homeboy \
  --task-url https://github.com/Extra-Chill/homeboy/issues/6453 \
  --workspace homeboy@fix-issue-6453 \
  --to-worktree homeboy@fix-issue-6453 \
  --verify 'homeboy review test homeboy' \
  --backend sandbox \
  --selector wordpress.sandbox-agent-task-executor \
  --prompt @task.txt
```

For a caller-owned existing checkout, `cook` already accepts its path directly
with `--cwd`; it does not re-materialize that checkout. Use
`--prompt @task.md` to snapshot a prompt file and
`--model` together with `--acknowledge-model-override` to confirm a pinned route.
Omit the model override to use configured rotation. The ordinary
Cook durable run is then inspectable with `agent-task status`, `agent-task status --watch`, and
`runs logs`:

```bash
homeboy agent-task cook --cwd /path/to/existing-worktree \
  --prompt @task.md --model openai/gpt-5.6-terra \
  --acknowledge-model-override --no-finalize
```

Cook snapshots the prompt once for the durable plan; provider rotations retry
that same task against the same destination checkout.

Cook applies candidates natively. Omit legacy `--provider-argv` inputs; use
`--backend` or `--selector` to choose the coding executor. If promotion stops
after the executor produces a candidate, the default Cook result names the
failure and retains the attempt. Use `failure_context` for the admitted recovery
action, or run `homeboy agent-task recover <attempt> --preflight` to check what
can be resumed after correcting the failure.

**Completion evidence.** An accepted durable handoff (including a Lab job) means
an owner will carry the Cook forward, not that the change has been delivered.
Neither a zero submission exit code nor provider success proves delivery. For a
patch-producing Cook that requests a draft PR, follow the evidence chain:

- **Provider candidate:** retain the patch/commit identity and its attempt/run
  reference. Provider checks and `outputs.review_form` are supporting evidence,
  not authoritative gate results or publication proof.
- **Controller-owned passing gates:** inspect the durable promotion gate results
  bound to that candidate, verified base, and target worktree. Every declared
  deterministic gate must pass; deferred gates are not passing gates.
- **Authoritative destination:** confirm the promotion receipt records application
  to `--to-worktree`, or the canonical `--cwd` destination when no handle is given.
  Changes present only in the isolated provider/runner checkout are not delivery.
- **Final draft PR receipt:** normal Cook owns commit, push, and PR publication.
  Require durable finalization evidence with `status: draft_published` and a PR
  number or URL, then confirm the draft and its head in GitHub. The nearby
  `publication_proof` and `finalization_outcome` contracts expose those effects;
  `homeboy/agent-task-cook-completion/v1` reports `pr_finalized`, rather than merely
  `candidate_produced` or `candidate_awaiting_finalization`.

For the documentation delivery tracker [Extra-Chill/homeboy#15017](https://github.com/Extra-Chill/homeboy/issues/15017),
reuse the existing-checkout form with normal draft finalization:

```bash
homeboy agent-task cook --cwd /path/to/task-worktree --placement lab \
  --task-url https://github.com/Extra-Chill/homeboy/issues/15017 \
  --prompt @task.md --verify 'git diff --check' --draft-pr
```

Use the existing `status`, `runs logs`, and emitted evidence commands to inspect the
run. `--no-finalize` intentionally stops short of PR delivery. For an untouched
delivery acceptance, the supervisor observes raw worker artifacts, read-only
stores, and GitHub before recording its first verdict; it does not repair,
promote, or publish on Cook's behalf.

Use `agent-task fanout cook-batch` only when there are multiple independent
issues that should each get its own worktree, branch, gates, and PR.

#### Multi-Issue Cook Batch

`agent-task fanout cook-batch` is shorthand for one `homeboy/workflow/v1`
instance (see [`homeboy workflow`](workflow.md)). It compiles the batch into two
steps and admits that workflow on the local daemon:

- **`prepare`** runs `homeboy agent-task batch-prepare`. It resolves the base
  branch and its commit once, names each child's branch
  (`<prefix>/issue-<number>-<repo>`) and worktree, renders each child's prompt
  from `--prompt-template` (the issue URL when no template is given; its
  variables are `{issue_url}`, `{issue_ref}`, `{repo}`, `{branch}`, and
  `{worktree}`; other `{name}` text stays as written, and a `{{...}}` reference is rejected,
  together with the compiled workflow plan, before placement preflight or any
  Lab handoff), and, when
  the children are placed on Lab, transfers the base commit to that runner
  once. Every child at that commit then installs it from the runner's git object
  cache instead of shipping its own bundle (#15677); the step output reports
  that transfer as `workspace_bundle`.
- **`cook`** fans out one ordinary `agent-task cook` per child
  (`foreach` over the prepared children), at most `--max-concurrency` at a time.
  Each child creates its worktree, runs its deterministic gates, and finalizes
  its own PR exactly like a single Cook. `--join` decides the batch outcome:
  `all` (default) needs every child to succeed, `any` one, and a number `N` at
  least `N`.

Every child needs a deterministic gate from `--verify`, `--verify-file`,
`--private-verify`, `--private-verify-file`, `--verify-bench`, `--repro`, or
`--repro-file`.

Cook and cook-batch share the same provider, model, evidence, attempt and gate
options. Batch forwards explicitly supplied options unchanged to each child;
relative verification-file paths are anchored at the operator's working directory.
`--max-attempts` defaults to 3 for both commands.

```bash
homeboy agent-task fanout cook-batch \
  --placement lab \
  --repo homeboy \
  --verify 'homeboy review test homeboy' \
  --max-concurrency 2 --join 2 \
  https://github.com/Extra-Chill/homeboy/issues/6453 \
  https://github.com/Extra-Chill/homeboy/issues/6454 \
  https://github.com/Extra-Chill/homeboy/issues/6455 \
  --run-plan
```

Without `--run-plan` (or with `--preview`) the command validates the batch and
prints the compiled workflow and its instance id without admitting anything or
performing ambient notification discovery.
With `--run-plan` it admits the instance and returns its status plus
`status_command` and `cancel_command`. The instance id is derived from the
compiled definition, so re-running the same command reports the same running or
succeeded instance, and retries a failed or cancelled one as a fresh instance
resumed from it; `--fanout-id NAME` runs the same batch as a separate instance.

Observe the batch through `runs` and control it through `workflow`:

- `homeboy runs show <instance>` (or `homeboy runs watch <instance>`) shows each child's phase,
  outcome, step job, Cook run id, and the live state of its running Cook.
- `homeboy workflow cancel <instance>` cancels the instance and every child step
  it is running; no further child starts.

`--max-duration SECONDS` becomes the workflow's `budget.deadline`: on expiry the
instance ends `budget_exhausted` and cancels running children. `--secret-env`
names become workflow secret references that the daemon resolves when each
child spawns.

## Lab Guardrails

Use global `--placement lab` with long-running or
patch-producing `agent-task cook` waves that must not execute
provider processes on the controller. If Lab routing cannot select or prepare a
runner, Homeboy fails before local execution instead of falling back.

`cook` uses *split placement*: the coordinator always stays on the
controller — it owns target resolution, the durable record, artifact ingestion,
promotion, gates, and finalization — while each provider attempt is dispatched
to the selected Lab runner. `fanout cook-batch` passes the same placement to
each child Cook. `--placement lab` and `--runner <runner-id>` select
the runner for those attempts; neither offloads the coordinator itself, whether
the flag precedes the subcommand (`homeboy --placement lab agent-task fanout
cook-batch …`) or follows it (`homeboy agent-task fanout cook-batch --placement
lab …`). When no
Lab runner is ready, these commands report the runner readiness verdict and its
remediation commands rather than claiming Lab placement is unsupported. Use
`--placement lab-or-local` to authorize controller execution as a fallback.

When Cook selects Lab, it records the placement decision and runs
`lab_preacceptance` before provisioning a managed worktree. If preacceptance
fails, a policy-selected route that permits local execution
switches to local on the same attempt, without submitting or retrying a Lab
job. If the controller stops before provisioning, replay uses the recorded
local route rather than probing Lab again. `--placement lab`, an explicit
`--runner` pin, and policies that forbid local execution fail closed. The run
record separates the placement decision, the typed `lab_preacceptance` receipt
(`state`, `decision`, `runner_id`, `error_code`, `fallback`), effective
placement, and workspace startup phases. The Cook recipe keeps the fallback
receipt in `preacceptance_fallback`, and clears the gate runner on fallback
only when `defaulted_gate_runner` shows it followed the Lab dispatcher rather
than an explicit request.

Concurrent single-cook submissions do not race: controller-generation admission
is a FIFO queue, so parallel cooks wait their turn and re-running an identical
command after a contended attempt queues rather than collides. Admission
diagnostics always name the current holder (PID, verified liveness, and the
owning admission request) or the actionable lock state.

Eligible top-level durable work returns after verified durable controller
handoff by default, with run identity and inspection/watch commands. Acceptance
is not terminal success. Global `--wait` observes until terminal completion and
returns the terminal exit status. Placement and durable ownership are independent
of this wait policy, for both local and Lab execution.

Before a runner job is accepted, deferred source construction remains
controller-owned. Status reports `source_materialization`, with checkpoint
heartbeats during packaging and Git transport, rather than attributing a planned
runner selection to an execution that does not exist yet. Construction honors
the plan's absolute lifecycle deadline; without one it has a 20-minute fallback
budget, separate from the longer budget for observing an accepted runner job.
Cancelling the exact attempt interrupts its owned source processes and fences
handoff. A construction deadline records a typed pre-execution failure so the
attempt does not remain queued waiting for nonexistent runner evidence.

Submit a Lab Cook and return after handoff:

```bash
homeboy --runner homeboy-lab agent-task cook \
  --to-worktree homeboy@fix-issue-6453 --verify 'homeboy review test homeboy' --prompt @task.txt
```

Wait for the completed Cook when the caller owns a synchronous workflow:

```bash
homeboy --wait --runner homeboy-lab agent-task cook \
  --to-worktree homeboy@fix-issue-6453 --verify 'homeboy review test homeboy' --prompt @task.txt
```

Synchronous orchestration should pass `--wait`. Runner-owned attempts and
controller re-executions complete their assigned work without recursively
detaching. Ordinary synchronous commands, including previews and planning-only
fanout commands, retain their synchronous behavior. Reconnect and retrieve durable
state with:

```bash
homeboy agent-task status <run-id>
homeboy runs watch <run-id>
homeboy runs evidence <run-id> --full
```

A live submission writes a compact `{"task_id":"<cook-id>"}` line to stdout
before admission, followed by its usual handoff or terminal output. That first
line identifies the submission, not successful admission. Use `--output` for
just the usual result, or `--wait` to observe until terminal completion.

For automation that needs only the durable ID, pass `agent-task cook --detach`.
It writes a single `{"task_id":"<cook-id>"}` receipt to stdout (and to `--output`
if requested) after the controller takes ownership, without waiting for
placement, runner capacity, or an executable attempt. Inspect admission and
execution with `homeboy agent-task status <cook-id>`. `--detach` cannot be
combined with `--wait` or `--preview`.

#### Provider activity

A locally executed Cook samples what the provider is actually doing and carries
it on both the heartbeat line and `agent-task status`, under
`liveness.provider_activity`:

| Field | Meaning |
|---|---|
| `files_changed` | Uncommitted files in the destination worktree, untracked included. `0` after several minutes is the clearest sign a cook is not producing work. Homeboy keeps all of its run state outside the worktree, so this counts provider edits only. |
| `commits_written` | Commits made in that worktree since the provider started. A provider that commits leaves a clean tree, so this is what distinguishes "finished" from "did nothing". |
| `command` / `command_elapsed_seconds` | The longest-running command the *provider* is running, and its age — `cargo test -p homeboy-agents`, six minutes in. Homeboy's own processes are never reported here: not the cook controller, not the nested controller a `--placement local` cook re-enters through, not a gate, and not a `homeboy …` call the agent made as a tool. |
| `command_unavailable` | Present instead of `command` when the process tree was sampled and no provider process was found. Homeboy states the absence rather than naming its own command, which is what made this signal misleading in #11598. |
| `elapsed_seconds` | Time since provider execution began. |
| `observed_at` | When the sample was taken. A retained sample keeps its own observation time, so a stale reading is visible as stale. |

Each field is absent when it could not be sampled; an unsampled cook reports no
activity rather than a zero that would read as a measurement. Lab-offloaded
attempts run the provider on the runner and therefore report no local activity.

`--placement local` is safe only when local execution on this
controller is intentional. For agent-task waves with concurrency greater than 1
or multiple tasks, Homeboy prints `HOMEBOY_LOCAL_FANOUT_WARNING` before provider
processes start. Compact `agent-task status` includes `execution_location` as
`local` or `runner:<id>`.

### Provider

| Subcommand | Purpose |
|---|---|
| `providers` | List the built-in Pi executor and optional secret/backend readiness. |
| `contract` | Export Homeboy's machine-readable agent-task core contract metadata. |
| `auth` | Configure and inspect provider authentication secrets. |

#### Coding backend: Pi

Pi is Cook's coding backend. Backend selection uses `--backend`, then Homeboy
config `agent_task.default_backend`, then the built-in `pi` backend. Built-in
selection reports `source: builtin`; component settings and extension manifests
do not select the default backend. Use a provider-qualified model listed by
`pi --list-models` in the route's Pi agent directory. Pi reads provider
credentials from that directory, selected by `provider_config.pi_agent_dir`
or `PI_CODING_AGENT_DIR` (default `~/.pi/agent`). For example, replace
`provider/model` below with an available model:

```bash
homeboy config set /agent_task/default_backend pi
homeboy config set /agent_task/rotation \
  '{"entries":[{"backend":"pi","model":"provider/model"}]}' --json
homeboy agent-task providers --validate-readiness
```

Cook ships no second coding runtime (#15932). A `--backend`,
`agent_task.default_backend`, or `agent_task.rotation` entry that names a
backend no installed provider declares fails provider resolution instead of
routing; the error names the missing backend and tells the operator to replace
it with `pi`. `agent-task providers --set-default` puts `pi` first when it is
ready.

`agent-task contract --format=json` includes `agent_runtime_handshake`, the
Homeboy-owned extension-facing protocol registry for runtime capability
manifests, readiness checks, resolved execution contracts, materialization plans,
secret env plans, and result/artifact declarations. The registry is generic by
design: extensions provide runtime-specific declarations and results, while
Homeboy owns schema ids, required wire fields, redaction boundaries, and resolved
handoff vocabulary. See
[`docs/architecture/agent-runtime-contract-handshake.md`](../architecture/agent-runtime-contract-handshake.md).

### Prompt Store

`agent-task prompts` stores markdown prompt files under Homeboy's data directory,
not under the current repo/worktree. Save prompt content with inline text,
`@file`, or `-` for stdin, then reference it from `cook` or workflow `cook`
steps with `prompt:<id>` anywhere a prompt string is accepted.

```bash
homeboy agent-task prompts save issue-123 --input @prompt.md
homeboy agent-task prompts list
homeboy agent-task cook --repo homeboy --prompt prompt:issue-123
```

Cook accepts one source through `--prompt`: `--prompt @file`, `--prompt -`, inline
prompt text, and `prompt:<id>` references all use the same resolution behavior.
Use `agent-task fanout cook-batch` for independent task waves.

Each Cook attempt's framing beyond your prompt (first attempt, gate fix, no-change
retry, review form) comes from `agent_task.prompt_templates`; see
[Agent-task prompt templates](../reference/prompt-templates.md).

### Workflows

Pre-defined multi-step and repeating agent work (a command gate that launches a Cook, then re-checks) is a `homeboy/workflow/v1` definition run by [`homeboy workflow`](workflow.md). `agent-task cook` is one step kind inside it.

## Internal Bridge

`agent-task tool` is a hidden provider-runtime bridge. It remains parseable for
runtime adapters that dispatch tool requests through Homeboy, but it is omitted
from `homeboy agent-task --help` and the visible command surface because it is
not an operator-facing workflow.

## Cook

`agent-task cook` is the one-shot end-to-end PR workflow. It dispatches an agent,
promotes the selected patch into the target worktree, runs deterministic gates,
retries red gates within the configured budget, then commits, pushes, and opens or
updates a PR.

The human-readable result starts with the run id alone on its first line
(for example `agent-task-<uuid>`), and the JSON result carries the same id as a
top-level `run_id` in `data`. To find Cooks for a task later, use
`homeboy runs list --kind agent-task --task-url <url>` or
`homeboy agent-task history --task-url <url>`.

Use `--draft-pr` to retain that verified commit/push/PR workflow while creating a
draft PR. A retry updates an existing PR but preserves its observed draft or ready
state; after acceptance evidence is attached, use `homeboy git pr ready <component>
--number <number>` for the explicit ready-for-review transition.

Finalization never marks an existing draft PR ready, with or without
`--draft-pr`: reworking a draft PR leaves it draft. Draft to ready is an explicit
operator action (`homeboy git pr ready`).

### Verifying against the PR's CI suite (`--verify-ci`)

For a repository whose pull requests run a full CI suite (homeboy is one),
`--verify-ci` is the recommended setup. Keep only fast local gates and let the
PR's required checks decide whether the Cook is done:

```bash
homeboy agent-task cook \
  --repo homeboy \
  --task-url https://github.com/Extra-Chill/homeboy/issues/16691 \
  --verify 'cargo fmt --all -- --check' \
  --verify 'cargo check --workspace --all-targets --locked' \
  --verify-ci \
  --max-attempts 3 \
  --prompt @task.md
```

The Cook then needs no operator:

- After it publishes the PR, the Cook reports `awaiting_ci`, and its driver
  polls the PR's required checks while they are queued or running, backing off
  from one minute to five, for up to six hours.
- **Review feedback** submitted with `agent-task cook-feedback` during the CI
  wait is recorded. The driver stops waiting at its next poll and dispatches
  the next attempt with the feedback.
- **Green checks** settle the Cook as `review_ready`. A merged PR also settles
  it as `review_ready`, and the normal Cook notification fires.
- **A red required check** goes back to the agent. The failing checks are
  recorded as Cook feedback: each check's name, its URL and a bounded excerpt
  of its log. The next attempt is dispatched on the same PR branch, so its
  candidate updates the PR. The receipt reads `ci_retrying` and names the
  successor attempt.
  - This happens only while `--max-attempts` has budget left. Once the budget
    is spent, the Cook settles as `gate_failed`.
- **Cancelled or timed-out checks** do not consume an attempt. They are
  re-run and polled again, up to two re-runs per PR head. If they still don't
  pass, the Cook settles as `failed`.
- **A conflicting PR** settles the Cook as `gate_failed`. **A PR closed
  without merging** settles it as `blocked`.

The CI receipt is visible in three places: `agent-task status`,
`agent-task diagnose` (as `verify_ci`) and `runs dossier` (as
`cook.verify_ci`). Each one advertises only the actions that are legal next:

- While the Cook is `awaiting_ci`, watching it is the only action. Once the
  driver stops waiting on a still-pending receipt, `agent-task recover` polls
  again.
- While it is `ci_retrying`, you follow the successor attempt.
- A settled red receipt offers `agent-task recover`.

See [CI-deferred Cook verification](../cook-ci-verification.md) for how the
receipt is computed.

### Task source snapshot

When `--task-url` names a GitHub issue or pull request, Cook reads it once at
admission and records what it read on every provider task as
`inputs.homeboy.task_source` (schema `homeboy/task-source-snapshot/v1`). The
agent-facing prompt is unchanged; operator prompt templates render the snapshot
(see [prompt templates](../reference/prompt-templates.md)). The snapshot
contains exactly:

- **Issue:** `title`, `body` and every issue comment (`author`, `created_at`,
  `body`, `url`), oldest first.
- **Pull request rework:** `title`, `body`, `head_sha`, and only the issue-style
  comments and review submissions (`author`, `created_at`, `body`, `state`)
  posted after the PR's head commit timestamp (`since`). Earlier comments and
  reviews are counted in `omitted_before_head`, not included. Inline review
  thread comments are not included.
- **Rework resolved from an issue:** the PR snapshot above, plus the issue
  snapshot under `linked_issue`.

Each body, comment and review is bounded to 32,000 characters. The snapshot's
`sha256:` content digest is recorded as the `revision` of the request's `task`
source ref and in plan metadata `cook_task_source`. When GitHub cannot serve the
task, the Cook proceeds on its URL alone and `cook_task_source.error` records
why.

### Cook PR bodies

Cook renders an explicit `Closes`, `Fixes`, or `Resolves` directive from the
operator prompt or task instructions as `Closes #N`. Use `#N` or a GitHub
issue URL for the destination repository. Without a directive, Cook uses
`Refs #N` for a same-repository issue unless it proved the task. A closing
directive changes the wording, not the PR's draft state.

When the destination has a PR template, Cook omits sections it did not fill,
including prompts, HTML comments, and unchecked boxes. The review form can
supply optional `template_checks` entries with an exact `label` and observed
`evidence`. Only matching boxes with evidence render as checked; boxes already
marked in the repository template do not count as the agent's checks.

### Delivery accounting

The review form accepts an optional `delivery` list: one entry per item of the
task's checklist, each with `item`, `status` (`delivered` or `not_delivered`)
and, for `not_delivered`, a required `reason`. The list renders as a
`## Delivery` section in the PR body and is carried as `cook_summary.delivery`
(undelivered items first, bounded to 16 entries of 160 characters). When any
item is `not_delivered`, the Cook settles with status `succeeded_partial`: a new
PR opens as a draft, and an existing PR keeps its current state.

`--goal` is one-line Cook framing metadata, recorded on the durable plan and its
single provider task. Pair explicit work with `--prompt`; `--goal` never creates
an additional task. A goal without explicit work supplies the one provider task.

```bash
homeboy agent-task cook \
  --repo sample-plugin \
  --cwd /path/to/worktree \
  --to-worktree sample-plugin@fix-issue \
  --provider-config @provider-config.json \
  --client-context @client-context.json \
  --verify "npm test" \
  --prompt @task.txt
```

Homeboy core treats `--client-context` as an optional opaque JSON object. Client
adapters may include whatever correlation data they need to reconcile their own
notifications or UI state, but Homeboy does not interpret transport-specific
identifiers in core lifecycle state. Provider-specific execution settings belong
in `--provider-config`; durable lifecycle commands remain headless and can be
inspected later with `agent-task status`, `runs logs`, or `agent-task review`.

To verify that an installed notification resolver receives the current bridge
context without launching provider work, run the normal read-only Cook preview:

```bash
homeboy agent-task cook --preview --repo <repo> --task-url <issue-url> --prompt "verify notification resolver context" --no-finalize
```

Inspect `resolved.notification_resolution`: `resolver` proves the context selected
a route, while `route_less`, `resolver_transport`, and `missing_context` provide
safe remediation without exposing the opaque destination. Detached route-less
submissions emit the same diagnosis before durable handoff, and `agent-task
status <cook-id>` preserves it with the latest notification delivery outcome.

`--backend` selects the generic executor backend, `--selector`
selects a specific provider id for that backend, and
`--model` is only a provider-owned model override. Provider ids come from
`homeboy agent-task providers`; they are not model names or provider families.
Cook AI provenance comes from Homeboy's durable provider-runtime record: executor,
selected route, and any concrete served models resolved at dispatch. A route alone
is valid and never blocks publication. Manual `finalize-pr` accepts no AI disclosure
inputs and renders `operator-finalized; no Homeboy provider execution`.

## Gate Command Contracts

Before Cook provisions a worktree or dispatches a provider, Homeboy validates
each exact simple `homeboy ...` deterministic gate against the installed Clap
contract, including global flags and required arguments. Compound shell gates
remain external and unvalidated during admission. Gate validation is recorded as
`gate_contract_validation` in the Cook plan; gate execution remains separate
promotion evidence.

Repository `homeboy.json` entries under `scripts.lint` and `scripts.test` are
capability identities, not top-level CLI verbs. Use their canonical gate forms:

```sh
homeboy review lint --path .
homeboy review test --path .
```

Other shell gates remain unvalidated during admission. Declare a `--gate-toolchain`
when Homeboy must probe an external executable before provider dispatch.

### Machine-local gate values

Visible `--verify` gates must yield a reviewer-safe command, so a literal
machine-local path such as `bash /tmp/run/accept-gate.sh` is rejected. Give the
gate the path through the gate environment and reference the variable:

```sh
homeboy agent-task cook --prompt @task.md \
  --gate-env ACCEPT_GATE=/tmp/run/accept-gate.sh \
  --verify 'bash "$ACCEPT_GATE"'
```

Every admission path accepts this form, including detached unmaterialized
admission: it snapshots the `--gate-env` value into the recorded admission
inputs the way it snapshots `--verify`, after the same redaction check. Values
that look like secrets (for example `API_TOKEN=...`) are still refused; use
`--secret-env`/`--runner-secret-env` names or `--gate-env-from` for those. The
inline assignment form `ACCEPT_GATE=/tmp/run/accept-gate.sh && bash "$ACCEPT_GATE"`
is also accepted and is shown to reviewers as `ACCEPT_GATE="${ACCEPT_GATE}"`.
## Headless Fleet-Cooking Review

The authoritative non-chat workflow is the durable `agent-task` lifecycle. Chat
clients, Discord threads, GitHub Actions, cron, and terminal operators can all
submit the same run id, inspect it later, and promote selected artifacts without
depending on transport-local state.

```bash
run_id="homeboy-3357-$(date +%s)"

homeboy agent-task cook \
  --repo homeboy \
  --cwd /path/to/homeboy@fix-issue \
  --to-worktree homeboy@fix-issue-3357-agent-task-non-chat-flow \
  --task-url https://github.com/Extra-Chill/homeboy/issues/3357 \
  --concurrency 4 \
  --max-provider-executions 2 \
  --verify "homeboy review test homeboy" \
  --run-id "$run_id" \
  --prompt @task.txt

# One review envelope contains lifecycle state, logs, artifacts, aggregate
# reconciliation, promotion candidates, and next actions.
homeboy agent-task review "$run_id" \
  --to-worktree homeboy@fix-issue-3357-agent-task-non-chat-flow
```

`agent-task review` returns `homeboy/agent-task-review/v1` with:

- `record`: the durable run record from `status`.
- `logs`: scheduler events from queued or completed lifecycle state.
- `artifacts`: artifacts and evidence refs from the completed aggregate.
- `aggregate_review`: apply/retry/issue-report/review candidate reconciliation.
- `promotion_candidates`: candidate metadata for applying verified output to a
  destination worktree.
- `transport.chat_state_required: false`, making Homeboy the source of truth.

This is the terminal/daemon-owned review surface for fleet cooking. A chat UI
should submit, poll, render, and call these commands rather than
owning scheduling, state, artifacts, reconciliation, or promotion.

## Provider Capacity

`agent-task capacity` reports live plan capacity for every configured route:
`agent_task.default_backend` plus each `agent_task.rotation` entry. A bare
default route is skipped when the rotation already names models on its
backend. Narrow the walk with `--backend`, `--model`, or `--selector`.

```bash
homeboy agent-task capacity
```

Desktop and other local daemon clients can read the same capacity service over
`GET /v1/control-plane/capacity` (optional `backend`, `model`, and `selector`
query parameters). The daemon caches snapshots for 15 seconds; repeated reads
return `snapshot_age_seconds`, while a failed refresh returns the last snapshot
with `stale: true` rather than presenting it as current.

Each route's readiness invocation runs with `mode: "capacity"`. Runtimes that
support this mode answer from provider usage lookups only, so the command
spends no inference. For runtimes that don't support it,
the command reports only what the capacity result contains.

- Route probes are bounded. A route that fails is
  reported as `unknown` with its diagnostic, and the other routes still
  return.
- Routes that report the same `capacity.scope` share one account pool, so they
  appear as a single entry that lists all of their models.
- The result schema is `homeboy/agent-task-capacity/v1`:
  - `generated_at`
  - `stale` and `snapshot_age_seconds` on the shared CLI/HTTP service projection.
  - `routes[]`, each with `backend`, `selector`, `models[]`, `scope`, and
    `capacity`. `capacity` carries `state`, `remaining`, `limit`, `unit`,
    `reset_at`, and per-account `accounts[]`.
  - `next_reset`: the soonest reset among exhausted accounts.
- The summary prints one block per pool and one line per account:

```
anthropic (4 plans): 75% remaining
  chris.huber@a8c.com    available  75%  resets 2026-09-25T00:40:00Z
  chubes@chubes.net      exhausted  resets 2026-09-29T16:00:00Z
openai (2 plans): exhausted until 2026-09-27T15:26:10Z
xai/grok-4.7: capacity not published
```

## Provider Contracts

`agent-task providers` returns `capability_contract` with Homeboy-owned schema ids
for executor provider manifests, requests, and outcomes. Extensions should read
that metadata, or import the matching `homeboy::agents::agent_task_provider`
constants, instead of copying schema strings into downstream code. Provider
manifests may omit `schema`, `request_schema`, and `outcome_schema`; Homeboy
defaults them to the current core contract ids.

### Provider discovery is scope-sensitive

Controller and runner carry different extensions, runtime defaults, secrets, and
provider readiness, so a provider catalog only means something alongside *where*
it was read. `agent-task providers` therefore reports an additive
`observed_scope` object naming the observed location (`controller` or `lab` plus
`runner_id`), the Homeboy build identity, the extension/runtime sources behind
the catalog, and the observation timestamp.

Unscoped `homeboy agent-task providers` is always a controller-local read: it is
never relocated to a Lab runner because the controller is under load, since that
would silently answer a different question. Ask for a runner's catalog
explicitly with `homeboy agent-task providers --runner <runner-id>` (or
`--placement lab`). The explicit runner probe is runner-resident — it
materializes no workload workspace — and its dispatch is bounded
(`HOMEBOY_LAB_PROVIDER_DISCOVERY_DISPATCH_TIMEOUT_SECS`, default 90s) so it
returns a labelled timeout with durable runner/job identity instead of hanging.

Pi provider discovery is built in and reads no extension manifests or runtime
checkout revisions. Installing the agent-runtimes extension is not required.

Use `homeboy agent-task providers --backend <backend> --validate-readiness` to
fail fast when the selected backend is registered but its declared runner
readiness is not usable in the current environment. Lab offload runs this check
on the selected runner before `agent-task cook` dispatches work internally, so a
missing provider executable/config blocks the run before a multi-cell task wave
is queued.

Run `homeboy agent-task providers --validate-readiness` with **no** `--backend`
to discover which backend to pass. Without `--backend` the command validates
every declared backend and reports each verdict in
`readiness_validation.backends[]` — one entry per backend, carrying the same
fields as the single-backend `readiness_validation` object plus the `backend` it
describes, with a failed backend's detail in its `reason`. The usable values are
listed directly in `readiness_validation.ready_backends`. A backend that fails
readiness is reported, not propagated, so this sweep answers `agent-task cook`'s
missing-`--backend` error instead of failing with the same precondition (#12569).
A supplied `--backend` still fails fast: that query names one backend and has no
fuller picture to report.

Provider queries pinned to a runner must use the daemon-backed runner command,
which does not require durable workspace staging:

```sh
homeboy runner exec <runner-id> -- homeboy agent-task providers --backend <backend> --validate-readiness
```

The returned provider catalog is observed on that runner. A disconnected or
stale runner fails runner-exec admission; controller-local readiness is never
used as a substitute.

`dispatchability.checks.credentials.status` distinguishes `missing`, `present`,
`unverified`, `verified`, `unusable`, and `not_required`. Readable credential
material is only `present`: a revoked or expired provider-owned credential stays
on disk after revocation. A provider that declares the `provider_owned_auth`
capability is dispatchable only after the bounded built-in Pi probe runs
and passes, producing `verified`. An authentication failure reports `unusable`
and preserves the probe's reason and remediation; static inspection alone
cannot verify credentials.
Cook performs this live admission against the final provider configuration
before scheduler reservation can consume provider-execution budget (#13628).

`agent-task contract --format=json` returns `homeboy/agent-task-core-contract/v1`,
the machine-readable Homeboy-owned contract export for downstream integrations.
It includes schema ids, provider capability metadata, status/failure enum values,
and default redaction policy metadata without naming or depending on any specific
executor provider.

`agent-task status`, `runs logs`, and `runs artifacts` are read-only durable lifecycle
inspection commands. They do not start workloads and are not gated by warm-machine
resource policy; use `homeboy runner exec <runner> -- homeboy agent-task status
<run-id>` when the durable state lives on a Lab runner host. `agent-task review`
hydrates aggregate evidence and remains resource-managed.

### Status never requires the runner

`agent-task status` assembles `ControlPlaneRun` from durable controller state and never contacts or reconciles a runner. This keeps inspection available while a Lab runner is unavailable. Use `agent-task reconcile` when the caller explicitly wants to refresh authoritative provider state.

For a Cook, status also reports `attempts: [{attempt, queued_ms, agent_ms, gate_ms, slowest_gate_phase, finalize_ms, outcome}]`, and the human summary prints one line per attempt, for example `attempt 2: queued 0.4m · agent 3.6m · gate 4.8m (slowest: acceptance 3.6m) · finalize 1.1m → passed`. The values come from each attempt's recorded phase spans, classified by the same setup/agent/verify/finalize buckets `runs show` uses, and from its gate reports (`gate_ms` sums executed gate commands; reused verdicts cost nothing). A field without recorded data is absent, not zero.

## Deterministic Smoke Gate

Issue #3392 is covered by a no-secret fixture plan at
`tests/fixtures/agent_task_smoke_plan.json`. It exercises the operator path
without provider credentials, chat state, or long-running external services.

The plan selects `"backend": "fixture"`. That backend is a **test double, not an
agent runtime**: it has no provider manifest under `_extensions/agent-runtimes/`
and is compiled only behind the `test-support` feature, so a released `homeboy`
binary rejects it with the normal "no selectable provider found for backend"
diagnostic. Run the gate from a source checkout with the feature enabled:

```bash
alias homeboy='cargo run --features test-support --quiet --'
```

Run it from a disposable Homeboy worktree:

```bash
run_id="agent-task-smoke-$(date +%s)"
target_worktree="homeboy@fix-3392-agent-task-smoke"

homeboy agent-task run-plan \
  --plan @tests/fixtures/agent_task_smoke_plan.json \
  --record-run-id "$run_id"

homeboy agent-task status "$run_id"
homeboy runs logs "$run_id"
homeboy runs artifacts "$run_id"
homeboy agent-task review "$run_id" \
  --to-worktree "$target_worktree"
```

The gate passes when:

- `run-plan` exits successfully and writes the aggregate lifecycle record under the recorded run id.
- `status` shows `state: "succeeded"` and `logs` show the fixture cell.
- `artifacts` lists a patch artifact, an agent result artifact, and a transcript evidence ref.
- `review` returns a `homeboy/agent-task-review/v1` envelope with `transport.chat_state_required: false`, aggregate reconciliation, and promotion candidates.

When Cook promotes a patch, Homeboy records the promotion report in
the run's versioned `metadata.cook_delivery` record. That report includes the source run id, source task id,
patch artifact id/path, target worktree, discovered target branch/head when
available, changed files, and an operator notification. `agent-task status
<run-id>` surfaces the latest promotion so callers can tell whether promotion
completed or is blocked without spelunking Lab artifact paths.

During promotion, each `--verify <command>` is treated as
a visible deterministic gate in the promoted worktree. Gates run in declaration
order and, by default, a failure records every remaining gate as `skipped` with
its blocking gate ID without invoking its command. An `unavailable` gate (one
that never ran because of its environment or transport) does not block the
remaining gates, so they still report evidence. Use
`--gate-execution-policy continue-all` for independent or exhaustive suites.
Promotion reports gate results as `deterministic_gates[]` using
`homeboy/agent-task-gate-report/v3`. Failed visible gates set promotion
`status: "gate_failed"`, exit nonzero, and include
`failure_evidence.agent_feedback` plus stdout/stderr tails so the next cook
agent task can receive exact failure context instead of a generic shell error.

Gate stdout and stderr retain only their final 64 KiB. Each report's `capture`
contains per-stream `bytes_seen`, `bytes_retained`, `bytes_truncated`,
`byte_limit`, `truncated`, and full-stream `sha256`, so reviewers can identify
the complete command output without materializing it in the run record. The
report keeps the exact shell argv, `termination` (`completed`, `timed_out`,
`no_progress`, or `cancelled`), and failure tail as resolvable evidence.

Supervised gates persist `gate_output_tail`, `gate_elapsed_ms`, and the age of
their most recent structured progress update in the active adoption record. A
portable gate may emit this ordinary output line on stdout or stderr to mark
forward progress: `HOMEBOY_PROGRESS {"phase":"test","current":"case name"}`.
`phase` is required and `current` is optional. Until the first marker any
output counts as liveness for the configured no-progress deadline; after it
only markers count, so ordinary output remains evidence but cannot mask a
stalled test case. A marker with `"liveness":"output"` hands a delegated phase
(a compiler, an uninstrumented test runner) back to output liveness until the
next marker; `homeboy review` emits one for each lint and test stage. Markers
add durable phase/current context to that liveness signal. It is separate from
the wall-clock gate timeout. A nonzero command exit remains
`termination: "completed"`, while controller deadline outcomes have distinct
termination values.

A gate that chains several stages may report how long each took by printing
`homeboy-gate-phase name=<id> seconds=<n>` lines on stdout (`<id>` is
`[A-Za-z0-9_.-]{1,64}`, `<n>` may be fractional). Homeboy reads them from the
gate's whole stdout stream, not only the retained tail, and records them on the
gate report as `phases: [{name, elapsed_ms}]` in printed order, capped at 64.
Malformed lines stay ordinary output; a gate without markers has no `phases`
field. `agent-task diagnose` lists them under `gate_phases` and names the
slowest phase in its summary.

Use `--private-verify <command>` for orchestrator-only completion gates that
should decide completion without exposing hidden evaluator details to the next
agent attempt. Private gate reports still appear in the promotion report for
human/orchestrator evidence, but the gate-feedback retry applies
`--private-gate-reveal <policy>` before building the follow-up request. Supported
policies are `summary-only` (default), `redacted`, `no-detail`, and
`full-evidence`. Visible gate failures continue to provide full deterministic
evidence to the agent.

`homeboy agent-task cook-feedback <cook> --file feedback.md` saves the finding
and queues its continuation without waiting for Lab or recovery. The receipt
includes the feedback ID, its idempotency key, the state, and a `status --watch`
command. Re-submit the same text with the same author, source and candidate
selection to get the existing record (`created: false`). Use
`cook-feedback <cook> --status` to see which attempt consumed it.

An in-flight attempt can pick up the finding at dispatch. Otherwise the queued
continuation waits for the live owner to finish before planning recovery. For
published work, recovery checks that the PR is still open and reworks its
existing branch, preserving the issue context, destination and publication
recipe. Submitted CI and review findings start an operator-feedback rework,
not a replay of the previous attempt's gate-repair baseline. A feedback attempt
that fails before provider execution can still be replaced in the same budget
slot. Normal gates and publication apply. A queued
receipt confirms storage, not that GitHub accepted the rework or that another
attempt has started. If recovery cannot proceed, the finding remains in the
ledger for inspection.

To verify this flow live, use a published Cook whose PR the operator has
approved for the test. It must be open and the Cook must have attempt budget
left. Put a small, specific change that is not already present in `feedback.md`.
From the controller that owns the Cook, record the PR's branch and head before
submitting the finding. Confirm the selected Cook candidate matches the PR head,
then set `reviewed_head` to that `headRefOid`:

```bash
gh pr view "$pr_url" --json url,state,headRefName,headRefOid
homeboy agent-task status "$cook_id" --full
homeboy agent-task cook-feedback "$cook_id" --candidate "$reviewed_head" \
  --file feedback.md --output ./feedback-receipt.json
```

The receipt can report `queued` before there is a successor run ID. Watch the
Cook while its current attempt is in flight, then use
`homeboy agent-task status "$cook_id" --full` to resolve any new attempt. After
publication, check the ledger and the PR again:

```bash
homeboy agent-task status "$attempt_id" --exact --watch
homeboy agent-task cook-feedback "$cook_id" --status
gh pr view "$pr_url" --json url,state,headRefName,headRefOid
```

Quote the receipt, successor attempt ID and gate verdict, and before/after PR
heads in the review. The finding's `consumed_by_attempt_id` must identify the
successor, the PR URL and branch must be unchanged, and the new commit must
address the finding. A queued receipt or a changed head alone does not prove
this flow worked.

When a promotion's gates fail, Cook converts the promotion report and the
original `AgentTaskRequest` into a provider-neutral feedback decision
(`homeboy/agent-task-cook-feedback-report/v1`) and runs the retry itself. Continue
a stopped Cook with `homeboy agent-task recover <cook>`. Red gates with
remaining budget produce `status: "retry_requested"` and a complete
`follow_up_request` containing the failed command, exit status, log tails,
changed files, patch artifact ref, current diff context, and source run/task
refs. When a gate producer supplies versioned diagnostic records in its
declared versioned sidecar evidence, Homeboy carries their stable identities, bounded
summaries, opaque locations/actions, and resolvable evidence refs without
parsing raw command output. Follow-up attempts retain and compare compact
failure sets, prioritizing new failures and shared unchanged failures without
expanding default output. Red gates with exhausted budget return
`status: "retries_exhausted"`.
Green promotion returns `status: "green_completed"` and no follow-up task.

Queued runs that should not execute can be cancelled without chat/session state:

```bash
homeboy agent-task cancel "$run_id" --reason "not selected by controller"
```

For a Cook, `cancel <attempt-run-id>` cancels only that attempt and reports
`attempt cancelled; mission continues`. Earlier candidates remain available to
`status` and `recover`. Use `cancel <cook-id>` (which `homeboy workflow
cancel` does for each Cook step) to fence the whole mission: queued and
in-flight attempts are cancelled and no new attempt, retry or follow-up is
admitted, but candidates that already exist keep their state
(`candidate_recoverable` or verified) and stay reachable through
`homeboy agent-task recover <run-id> --regate` and publication. Its output
reports `mission fenced`, and `preserved_candidates` lists each kept candidate
with its recover command.

`cancel` marks queued runs and stale-running records as `cancelled` in the
durable lifecycle store. It refuses to claim live provider cancellation for an
active runner process until a provider-owned cancellation channel is available.

Cancellation is only partly synchronous, so `cancel` reports what actually
happened under `cancellation` rather than an unqualified success word. When the
teardown is owned elsewhere — a controller-owned staging job, or a provider tree
that is not reachable from this host — the command waits a bounded 15s for the
durable record to converge and then reports one of:

| `cancellation.outcome` | Meaning | Exit |
| --- | --- | --- |
| `cancelled` | The run is durably cancelled. | `0` |
| `terminal_without_cancellation` | The run reached another terminal state first; that result is authoritative. | `0` |
| `deferred_for_terminal_provider` | A provider had already reserved a terminal result, so cancellation was deliberately not applied and the run stays joinable for that import. | `0` |
| `cancellation_requested` | Cancellation is durably accepted, but the run had not reached a terminal state when the bound expired. | `124` |

`cancellation_requested` carries the run id, the wait accounting, and a
`status_command` to check convergence. The bound means `cancel` always returns:
it never prints a terminal-sounding word and then blocks.

## Component Contracts

Agent-task plans may declare generic top-level `component_contracts`. Homeboy
preserves these objects as executor request inputs and does not attach product,
provider, or sandbox-specific semantics to them:

```json
{
  "schema": "homeboy/agent-task-plan/v1",
  "plan_id": "site-generation-loop",
  "component_contracts": [
    {
      "slug": "domain-component",
      "path": "/workspace/domain-component",
      "loadAs": "plugin",
      "activate": true
    }
  ],
  "tasks": []
}
```

When a plan is Lab-offloaded, controller-local `component_contracts[].path`
values are discovered, synced, and remapped with the same local-to-remote
workspace mapping used for provider configs, runtime component paths, provider
plugin paths, workspace roots, and path-valued settings. Lab offload evidence
records the original and remapped paths in `workspace_mapping.workspaces` using
the `component_contract` role.

When the intended checkout already exists on a Lab runner, cook from that
runner-side checkout through `runner exec` instead of forcing a controller-local
hot run:

```bash
homeboy runner exec --cwd /srv/homeboy/checkouts/homeboy homeboy-lab \
  -- homeboy agent-task cook \
    --repo homeboy \
    --cwd /srv/homeboy/checkouts/homeboy \
    --to-worktree homeboy@remote-cook \
    --verify "homeboy review test homeboy" \
    --prompt @task.txt
```

`runner exec` marks non-local jobs as runner-hosted, so nested `agent-task cook`
commands pass the non-interactive resource preflight without a public placement override.

## Cook Workspaces

`agent-task cook` accepts generic Homeboy workspace inputs and does not
resolve product-specific workspace handles itself.

Use `--cwd <PATH>` when the caller already knows the checkout or worktree path:

```bash
homeboy agent-task cook \
  --repo homeboy \
  --cwd /path/to/homeboy@fix-issue \
  --to-worktree homeboy@fix-issue \
  --verify "homeboy review test homeboy" \
  --prompt @task.txt
```

Use `--workspace <ID_OR_PATH>` for a Homeboy-managed task worktree ID or an
existing workspace path:

```bash
homeboy worktree create homeboy --branch fix/issue-123
homeboy agent-task cook \
  --workspace homeboy@fix-issue-123 \
  --to-worktree homeboy@fix-issue-123 \
  --verify "homeboy review test homeboy" \
  --prompt @task.txt
```

External workspace managers should resolve their own handles to local paths and
call cook with `--cwd <resolved-path>`.

When `agent-task cook` is Lab-offloaded with a
patch-producing provider, `--cwd` must point at a clean git checkout with
`remote.origin.url` configured. Homeboy uses that contract to materialize a real
runner-side git checkout/worktree before provider dispatch so generated files can
come back as patch artifacts. Non-git directories, dirty worktrees, and checkouts
without `origin` fail on the controller before offload with a supported-path
diagnostic; use a Homeboy worktree or another clean checkout
for write-capable agent tasks.

## Provider Runtime Contracts

Agent runtime manifests may declare portable provider contracts that Homeboy uses
before and after execution without learning provider-specific APIs. These fields
belong on each `agent_task_executors[]` entry:

```json
{
  "schema": "homeboy/agent-task-executor-provider/v1",
  "id": "example.default",
  "backend": "example",
  "invocation": {
    "argv": ["example-provider"]
  },
  "request_schema": "homeboy/agent-task-request/v1",
  "outcome_schema": "homeboy/agent-task-outcome/v1",
  "secret_env_requirements": [
    {
      "env": ["EXAMPLE_API_TOKEN"],
      "secret_env_sources": {
        "EXAMPLE_API_TOKEN": { "kind": "env", "name": "EXAMPLE_API_TOKEN" }
      }
    }
  ],
  "pi_readiness": {
    "timeout_ms": 30000,
    "env_allowlist": ["EXAMPLE_API_TOKEN"]
  },
  "workspace_materialization": {
    "cwd": "git_checkout",
    "requires_git": true,
    "write_scope": "workspace",
    "artifact_paths": ["artifacts"]
  }
}
```

Homeboy treats these declarations as generic contracts:

- `secret_env_requirements` describes required secret env names without exposing
  values.
- `pi_readiness.timeout_ms` bounds the complete built-in Pi probe. It defaults
  to 20,000 milliseconds and must be between 1 and 120,000 milliseconds.
  `pi_readiness.env_allowlist` names environment variables passed to that probe
  and included in its cache identity. Readiness commands are not configurable.
- `workspace_materialization` describes the checkout shape a provider needs; it
  does not name any workspace manager or product runtime.
- Provider-specific sessions, APIs, artifact namespaces, and backend payloads stay
  outside Homeboy core and are represented only as artifacts, evidence refs,
  diagnostics, workflow steps, or opaque metadata.

## Fixture Backend

The built-in `fixture` backend is intentionally narrow. It exists for smoke
proofs and unit tests, not production task execution. A successful fixture cell
writes:

- `changes.patch` as a non-empty unified diff.
- `agent-result.json` as a structured `homeboy/agent-task-outcome/v1` artifact.
- `transcript.log` as transcript evidence.

Useful fixture `executor.config` fields:

- `artifact_root`: directory where fixture artifacts are written.
- `changed_file`: diff path recorded in the generated patch.
- `metadata`: optional JSON object copied into the fixture outcome metadata.
- `mode`: omit or set to `success`; set to `empty_patch` or `empty_runtime_bundle` for classification checks.

## Independent Task Plans

`agent-task run-plan` executes independent tasks with the plan's concurrency and
resource limits. Multi-prompt dispatch and bench matrices use this batch shape.
Use `homeboy/workflow/v1` for multi-step orchestration and dependency graphs.

## Failure Classifications

The deterministic smoke and existing provider path expose these failure classes:

| Case | Diagnostic/classification |
| --- | --- |
| no-op or empty patch | `agent_task.fixture_empty_patch` plus promotion rejecting `promotion refuses an empty patch artifact` |
| provider timeout | `agent_task.provider_timeout`, `failure_classification: "timeout"` |
| missing secrets/preflight | `agent_task.secret_env_missing`, `failure_classification: "invalid_input"` |
| empty runtime bundle | `agent_task.fixture_empty_runtime_bundle` |
| stale/non-terminal status | `status` annotates running records with `metadata.stale_running` and `metadata.stale_running_reason` |

### Diagnose derives its next actions from the classification

`agent-task diagnose` computes a root cause, a causal chain, the recorded
failure classification, and the declared artifacts that were not produced. It
projects that diagnosis into the shared `_homeboy_actionable` envelope (`run`,
`refs`, `next_actions`, `artifacts`, `evidence`) instead of returning only
prose. `next_commands` remains the command-only projection.

Diagnosis classifies failures from recorded evidence and never reruns gates.
`gate_failure_outputs` retains the failed command, exit code, and bounded
output tail even when the runner is unavailable. Replay admission has an
independent 500 ms budget; a timeout does not suppress the rest of the diagnosis.

After a failed Lab Cook handoff, `recovery_placement` shows the recorded
placement decision and runner, plus bounded observations of runner readiness
and controller load. Runner readiness and controller load are probed only for
Lab-placed Cooks; other diagnoses report them as `null`. An admitted retry on a
connected runner includes a runner-pinned command; if the connection cannot be
confirmed, diagnose points at runner inspection and repair without proposing
local execution. A retry action reports its placement change once, as
`action.evidence.placement_delta`. Neither a failed handoff nor a hot
controller authorizes an implicit local retry.

The default diagnosis keeps bounded causal excerpts and artifact refs. Use
`--full`, `runs evidence --kind <kind> --full`, or their `--output` forms
to hydrate the complete durable detail explicitly.

`next_action_basis` reports how `next_actions` was produced: `diagnosis` when a
classification or a concrete missing-artifact set mapped to specific commands,
`generic_fallback` when nothing in the diagnosis was specific enough to act on.

| `failure_classification` | Derived next actions |
| --- | --- |
| `provider` | failure evidence for the task, `agent-task providers`, the runner readiness chain when a runner owns the run, then retry |
| `transient` | retry first (documented as safe to retry), then failure evidence |
| `timeout` | failure evidence, `agent-task review` (a timeout can still leave a candidate patch), then retry |
| `stalled` | `agent-task reconcile --dry-run`, `runner status`/`runner doctor --repair` for the owning runner, failure evidence, then retry |
| `rate_limited` | failure evidence (retry-after hint), `agent-task providers` to rotate to, then retry |
| `policy_denied` | failure evidence and the full run record. No retry: an identical request is denied identically |
| `capability_missing` | failure evidence, `agent-task providers --full`, and `agent-task doctor --runner <id>` with its `--repair` form |
| `invalid_input` | failure evidence, which records the rejected input. No retry: the same input fails the same way |
| `execution_failed` | failure evidence for the failing step (gate/verify, harvest, required typed artifacts), `agent-task review`, `runs artifacts --full`, then retry |
| `unknown` | no specific step is substantiable; the generic fallback set is emitted |

Declared-but-missing artifacts add their own actions regardless of
classification: `runs artifacts --full`, plus a task-scoped failure-evidence
command naming the artifacts that were not produced. Repair-class actions carry
`kind: "repair"`; runner-scoped actions are emitted only when the run records a
runner id.
