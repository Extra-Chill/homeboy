# agent-task

Run provider-neutral task plans through Homeboy's durable agent-task lifecycle.

Homeboy owns durable orchestration and provider-neutral outcomes. Runtime
providers own backend-specific execution. For the provider fanout ownership seam,
see [`docs/architecture/provider-fanout-boundary.md`](../architecture/provider-fanout-boundary.md).

For the issue-to-PR procedure, see [Cook a change](../workflows/cook-a-change.md).
This reference covers command inputs, policies, and output contracts.

## Cook

`agent-task cook` is the one-shot end-to-end PR workflow. It dispatches an agent,
promotes the selected patch into the target worktree, runs deterministic gates,
retries red gates within the configured budget, then commits, pushes, and opens or
updates a PR.

For submission, status, evidence, and publication examples, see the
[Cook workflow](../workflows/cook-a-change.md). Use `--no-finalize` to stop
before publication. A green `--no-finalize` Cook fast-forwards its local destination branch to the verified commit without pushing or opening a PR. If local edits or branch divergence prevent the fast-forward, Cook preserves the candidate and records the refusal. `status` checks current Git ancestry before reporting `Candidate: applied`; a retained candidate ref that is not on the branch is shown with an apply command. Reworking a PR preserves its observed draft or ready state.

`agent-task cook --preview` resolves the component, provider, placement, and
workspace capacity without creating a run. Stdout contains one JSON command
envelope; progress events go to stderr. The preview fields (`resolved.*`,
`replay_argv`) are under `data`. Use `--human` for the text summary or
`--output <path>` to also write the JSON envelope to a file.

When a Lab runner is selected for consideration, preview includes its Git
materialization estimate in `data.resolved.placement.materialization_estimate`.
The plan-only probe checks the runner's object cache and whether origin advertises
the exact base to that runner. The estimated bundle or delta size uses Git's
on-disk object sizes, and the time uses the runner's last observed large-bundle
transfer-and-apply rate (or 1 MB/s until measured). An advertised base is not a
reason to omit the controller upload for a controller-routed checkout. If the
runner inventory cannot be read, preview reports `transfer: "unknown"`, null
`estimated_bytes` and `estimated_seconds`, and a `runner_inventory_unavailable`
reason with the redacted error. This estimate does not refuse the Cook or change
its placement.

For an unpinned `--placement auto` Cook, an estimated upload over 180 seconds
prefers local execution when host policy and capacity permit it. Otherwise Cook
refuses with the estimated cost; pass `--placement lab` to accept the transfer.
Preview never stages a Lab checkout or hydrates dependencies.

`--verify` is not required to preview. If a finalizing Cook would be refused
because it has no qualifying gate, `data.resolved.gates.missing_gate_warning`
explains what to add before running it for real.

Preview does not execute verification gates. A live Cook compares supported
[test gates](../agent-task-gate-verdicts.md#cook-gate-execution) against the
pinned base and runs other ordinary gates only on the candidate. An explicit
repro must fail on the pinned base before Cook gates the candidate, then pass
on the candidate.

### Issue and repository resolution

With `agent-task cook --task-url <GitHub issue URL>`, Cook reworks the issue's
single open linked PR on that PR's head branch and prints the resolution. Only
an open PR in the issue's own repository that GitHub links as closing the issue
qualifies; a PR that merely mentions the issue, or lives in another repository,
is ignored. With no qualifying PR, Cook chooses a fresh issue-derived branch
(adding `-2`, `-3`, … when an earlier attempt occupied the default name). This
also skips an unpushed branch left by an interrupted Cook in the registered
checkout, without deleting or resetting it. If you explicitly select a
branch with local-only commits ahead of base, Cook leaves those commits
intact and asks for a fresh destination instead of a PR URL.
Several open linked PRs are refused with their URLs; select one with
`--task-url <PR URL>`. Cook checks a task PR at admission and again before
provider dispatch. A merged or closed PR stops the Cook with `pr_already_merged`
or `pr_closed`, respectively, without starting the pending provider attempt.
If the PR already has a publishing Cook in this
installation, `cook` refuses before admission and prints the command to submit
feedback to that Cook. Use that command instead of creating a second Cook on
the same branch. A stacked PR (one targeting another slice branch rather than
the default branch) is reworked on its own base: Cook fetches that base from
origin, builds and gates the candidate on it, pushes to the PR head, and leaves
the PR's base unchanged. Preview's route line names it, for example
`Route: rework PR #42 on base slice/foo`. An explicit `--base` or `--head` that
disagrees with the PR is refused, naming both branches.

For a checkout with `origin`, preview and submission check that an explicit
`--base` names a live branch on that remote before admitting any work. Use the
branch name, such as `--base trunk`, rather than a remote-tracking name such as
`upstream/trunk`, unless `upstream/trunk` is itself a branch on `origin`.

When the task worktree for the PR head was already retired, a PR-URL Cook
re-materializes a fresh checkout of the PR's current head on the same handle
and publishes to the same branch and PR; `--preview` reports the destination
action `rematerialize` with the handle, branch and head SHA. A PR head that no
longer exists on the remote, or lives in a deleted repository, is refused with
`reason: pr_head_missing`; a head in another repository this Cook cannot push
to is refused with `reason: pr_head_not_pushable`.

A PR-URL Cook reworks the PR's head branch, so that branch must be free. When
another worktree has it checked out, both preview and launch refuse before a
run is created, naming the URL,
the branch and the path holding it. To work from a PR without reworking it (for
example, splitting a spike PR into smaller ones), pass `--head <branch>` naming
a branch other than the PR head: Cook starts that fresh branch from the
resolved base and keeps the PR as context. The prompt carries the PR, the new
PR body relates to it rather than closing anything, and
`cook_issue_resolution` (and the preview's `Route:` line) reports
`fresh_branch_pr_context`, shown as "fresh branch, PR as context". Omitting
`--head`, or passing the PR's own head, keeps PR rework. If you already have
that branch checked out in a linked worktree, pass `--cwd <worktree>`. Preview
and execution use the merge-base of the checkout's head and the advertised
PR base tip as the Cook base; the agent still starts from the PR head.

`--repo` accepts a registered component slug (`blocks-engine`), a local
checkout path (`~/Developer/blocks-engine`, or any clone whose remote matches a
registered component), or a GitHub `owner/repo` (`Extra-Chill/blocks-engine`);
all three resolve to the same component. An unmatched value fails with the
accepted forms and the closest registered components.

Repeat `--repo` for one task that spans several components, for example
`--repo static-site-importer --repo blocks-engine`. The first `--repo` is the
primary component: the provider runs in its worktree and its PR is the Cook's
own. Each further `--repo` gets one Homeboy-managed worktree on the Cook's
branch. The provider prompt lists these worktrees. Verify gates reach each
candidate as `{workspace:<component>}`, where the primary resolves to the gate
root. A placeholder naming a component the Cook does not declare is refused
before anything is provisioned. On finalization, Cook commits each changed
linked worktree, pushes it, and opens or reuses its PR. Every PR, the primary
included, then gets a linked-PR section listing the others in merge order,
which is the `--repo` order. The finalization evidence records that order
under `linked_pull_requests.merge_order`
(`homeboy/agent-task-linked-publication/v1`). Cook does not merge them in that
order automatically yet (#20277).
Output plan metadata `cook_issue_resolution` reports `pr_rework`,
`fresh_branch` or `fresh_branch_pr_context` and the issue/PR URLs or chosen
head. GitHub lookup failures
stop resolution rather than guessing.

### Idempotent Admission

`cook --admission-key <key>` (workflow/JSON field `admission-key`) makes
admission idempotent. While a Cook admitted with that key is in flight, another
submission with the same key admits nothing and returns that Cook's `cook_id`,
`latest_run_id` and status. Once the Cook is terminal, the key is free again.
An existing claim is checked before runner readiness, and a Cook waiting for
runner eligibility still owns its key. The durable check and claim run under
one per-key lock held through admission, so concurrent submitters admit exactly
one Cook. A duplicate response includes the existing Cook ID on stdout's first
line.

### One In-Flight Cook Per Task URL

`cook --task-url <url>` admits one Cook per task URL and head at a time. Task
URLs match ignoring query, fragment, trailing slash and case. Terminal Cooks
(succeeded, failed, cancelled, or `candidate_recoverable` with no live owner)
do not block a fresh Cook. Cooks that both name an explicit `--head` and push
different heads are separate slices of one task and run in parallel. A Cook
still pending resource admission counts as in flight. Replaying an already
admitted Cook does not repeat the task-slice decision.

The same Cook launched again (same task URL, head, and prompt, and no explicit
`--base` or `--verify`/`--private-verify` gate the in-flight Cook does not
have) is idempotent: it admits nothing, exits 0, and returns the in-flight
Cook's `cook_id`, `run_id`, `status`, `phase`, `status_command`,
`watch_command`, and `cancel_command` with `"deduplicated": true` and the
summary `Cook <id> is already running for this task; following it: homeboy
agent-task status <id>`.

A Cook without `--head` whose prompt differs from every in-flight Cook for an
issue URL runs as its own slice on a derived head,
`fix/issue-<n>-<repo>-<prompt hash>`. Any other launch that differs from the
in-flight Cook is refused before checking runner eligibility, exits non-zero,
and includes the existing Cook ID on stdout's first line. The message names the
differing input (`prompt`, `base`, or `gates`; a prompt the in-flight Cook did
not record counts as different), and the validation error's
`details.concurrent_task_cook` names that Cook's `cook_id`, `run_id`, `status`,
`phase`, `differing_input`, `status_command`, and `cancel_command`. Pass
`--allow-concurrent-task` to admit an intentional concurrent Cook even with the
same prompt. For an issue URL without `--head`, each launch with this flag gets
its own derived slice head. An explicitly supplied head is left unchanged.
Fanout workflow Cook steps own their per-item identity and are not checked.

Admissions for one task URL serialize on a per-task-URL lock under the data
root (`agent-task-task-reservations/`), and each admitted Cook records its head
and prompt identity there before the submitting process returns. A second
launch seconds later therefore sees the first Cook
before it has any history record. A reservation stops counting once its Cook
is terminal, or after 15 minutes if the Cook never wrote a lifecycle record.

### Workspaces

`agent-task cook` accepts generic Homeboy workspace inputs and does not
resolve product-specific workspace handles itself.

Use `--cwd <PATH>` when the caller already knows the linked worktree path:

```bash
homeboy agent-task cook \
  --repo homeboy \
  --cwd /path/to/homeboy@fix-issue \
  --to-worktree homeboy@fix-issue \
  --verify "homeboy review test homeboy" \
  --prompt @task.txt
```

If `--cwd` instead points to a primary checkout whose Git remote maps to a
registered component, pass `--head <branch>` or a GitHub `--task-url`. Cook
uses the checkout to identify the source and derives the same managed linked
worktree as `--repo <component>` would. `--preview` shows the destination
without creating it. If Cook cannot derive a branch, it refuses and shows a
replacement command with a `<branch>` placeholder.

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
requester's instructions as `Closes #N`. Use `Refs #N` to keep an issue open
regardless of the review form or later rework. Both directives accept `#N` or
a GitHub issue URL for the destination repository. If the instructions give
both directives for the same issue, the closing directive wins.
Without a directive, Cook also uses `Closes #N` for a same-repository task issue
when the agent reports the task complete, every gate passed, nothing is listed
as undelivered, and no declared repro failed. Otherwise it uses `Refs #N`. A
missing repro does not prevent `Closes`, but the PR still opens as a draft. A
relationship directive changes the wording, not the PR's draft state.

Relationship phrases in the task issue's body are not directives: prose such
as "PR #10 fixes #7" describes the issue's context and closes nothing. An issue
that should close others when its Cook PR merges (for example an umbrella
issue) lists them on a marker line in its body, such as `Cook-Closes: #7, #8`.
Each `#N` or same-repository issue URL on that line renders as `Closes #N`
unless the requester's instructions say otherwise.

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

### Goal and client context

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

Cook and cook-batch resolve notifications from the caller's environment before
local or Lab placement, including in preview. Explicit or propagated notification
context takes precedence, followed by a [built-in session route](../reference/configuration.md#session-notifications).
If neither is available, Homeboy consults the installed resolver for
`notifications.default_transport` if it declares one, or uses ambient discovery
when no default resolver is installed. Cook-batch preview and admission report
`notification_resolution` without exposing the route itself.

To verify that an installed notification resolver receives the current bridge
context without launching provider work, run the normal read-only Cook preview:

```bash
homeboy --output preview.json agent-task cook --preview --repo <repo> --task-url <issue-url> --prompt "verify notification resolver context" --no-finalize
```

Inspect `resolved.notification_resolution` in `preview.json`: `session` or
`resolver` identifies how the route was selected, while `route_less`,
`resolver_transport`, and `missing_context` provide
safe remediation without exposing the opaque destination. Detached route-less
submissions emit the same diagnosis before durable handoff, and `agent-task
status <cook-id>` preserves it with the latest notification delivery outcome.
A failed delivery is queued and retried with exponential backoff by the
daemon's notification outbox; `cook_summary.notification` names the failure
(HTTP status and transport failure kind) and the attempts made against the
retry budget, and reports `dead_lettered` once the budget is spent.

### CI-deferred verification

`--verify-ci` lets required PR checks supply post-publication verification;
explicit pre-publication gates still apply. See [CI-deferred Cook verification](../cook-ci-verification.md)
for receipt states and retry rules. `agent-task status` shows the CI receipt
(or nests it under `ci` while following a successor attempt). Diagnose includes
it as `verify_ci`.

## Subcommands

### Lifecycle

Choosing between the commands that act on an existing run:

- `status` is read-only: the run's durable state and the next command to run.
- `diagnose` is read-only: why a failed run failed (root cause, causal chain, next actions).
- `recover` acts: it performs the one next recovery step a stopped Cook's state names.
- `cancel` is a terminal stop: a queued or stale-running run is marked cancelled and nothing resumes it.

| Subcommand | Purpose |
|---|---|
| `run-plan` | Run an `AgentTaskPlan` through the built-in Pi executor. |
| `run <run-id>` | Execute one exact durable run id, bypassing older queued work. |
| `status <run-id\|cook-id\|pr-url> [--exact] [--watch]` | Read durable run status. A GitHub PR URL resolves to its recorded publishing Cook; `--exact` requires a concrete run ID and bypasses alias resolution. `--watch` emits changed snapshots and exits when terminal or timed out. |
| `status --batch <workflow-instance>` | Read one compact row per declared child of a cook-batch instance. `status <id> <id> ...` and `status --all` use the same columns. |
| `status <cook-id\|run-id> --summary` | Print one line from the local durable store, without runner probes. Use a full ID; Cook IDs follow the latest recorded attempt. |
| `reconcile <run-id>\|--all [--dry-run\|--apply]` | Preview one durable run/group or the active fleet; mutate only with `--apply`. |
| `artifacts <run-id>` | List artifacts and evidence refs recorded for a completed run. |
| `cancel <run-id>` | Mark a queued or stale-running durable run as cancelled. Retains the writing process's PID and redacted argv in `cancellation.actor`, visible through status and independent of daemon job retention. |
| `retry <run-id>` | Submit a fresh durable run from an existing run's plan. A stopped Cook is recovered with `recover <cook-or-attempt-id>`, which owns the Cook's next-attempt provider-route overrides; `retry <cook-id> --run` performs the Cook's recovery step through `recover`. Any other retry of a Cook ID, or of a superseded attempt ID, resolves to the Cook's latest durable attempt and names it; a non-retryable latest attempt is refused with its state. |
| `prompts save\|list\|show\|remove` | Manage markdown prompts in Homeboy-owned storage. |
| `history --task-url <url> [--limit N] [--cursor C]` | Attempt history as data: every Cook and attempt for the task URL, newest first, read from the durable run store (`homeboy/agent-task-history/v1`). Without `--task-url` the error points to `list --active`. |

Cancellation requests and evidence are stored under `cancellation` on the run record. Legacy metadata is not used to resume an in-flight cancellation; use `homeboy agent-task recover` to recover the affected run.
| `list [--active] [--repo R] [--task-url U] [--limit N] [--json]` | One row per Cook, newest first. Without `--active`, finished Cooks are included. |

On a terminal, or with `--human`, `agent-task status <id>` prints `id state phase placement elapsed pr-url` (`-` when a value is unavailable). A capacity-blocked Cook adds a `waiting:` line with the admission reason, queue position, ETA, and holder when observed. When stdout is piped, status prints the compact JSON envelope instead: `data.state`, `data.phase`, `data.reason`, `data.blocker`, and `data.wait_reason` (the reason the `waiting:` line prints, or `null`). Use `--json` for the full structured report, or `--output` to save a structured report to a file.

`status` and `diagnose` show recorded wall time per attempt for admission, queue, materialization, base gates, agent execution, candidate gates, and publication. Unobserved phases are omitted. Before a Lab job exists, gate progress names the runner condition blocking submission or the workspace preparation step in progress. Preparation counts toward the execution deadline. Gate progress separates `queued` from `ran`; a waiting gate shows `ran=0s` and includes its blocker, queue position, and holders when known. If the current hold outlasts the gate's declared execution budget, `diagnose` identifies that hold as the root cause. This is diagnostic only: queue time does not spend the execution budget.

While a provider is running, `status` shows its last recorded tool and worktree change count. While a tool call is in flight, `status` names the longest-running one and how long it has run, for example `tool running 1832s: bash`; otherwise it shows the age of the last event. `diagnose` reports the live phase rather than looking for a failure on a healthy run. The JSON `provider_activity` block also shows completed turns, tool calls, elapsed time by provider sub-phase, and the age of the last observed activity. File counts describe pending worktree edits, including untracked files.

`agent-task status --summary` prints `state`, `phase`, `stop_reason`, `pr_url`, and `published_sha` (`-` when absent). It is a snapshot, not a live runner check. Use `--output` to save the structured fields as JSON.

`agent-task list --task-url <url>` matches the original task URL or the URL of a PR the Cook published. `--repo` can narrow either search. Attempt records fold into one row per Cook under `data.entities`. Each row uses the same state, phase, and placement projection as `status` for the current attempt, even if that attempt is outside the page. `--active` starts from indexed work candidates and filters out Cooks whose current attempt projects as settled. Listing does not contact runners.

Rows also show the task and repo, the folded `attempts`, `liveness`, `age_seconds` since admission, and `last_update_age_seconds`. Before an attempt starts, `waiting_for` and `waiting_detail` describe a hold. By default, each Cook prints as one status line with any capacity wait appended. `--limit N` bounds the physical page of recent run records (default 50, maximum 100). Filters and Cook folding apply within that window, so a page can have fewer matches or repeat a Cook from an earlier page. When `next_cursor` is present, pass its JSON value to `--cursor` to continue, even after an empty page. Use `--json` for the structured list.

`agent-task history --task-url <url>` returns one entry per Cook record (`kind: "cook"`) and attempt (`kind: "attempt"`) with `cook_id`, `run_id`, `admitted_at`, `finished_at`, `state`, `outcome` (the terminal outcome kind, else the lifecycle state), `failure_class`, `candidate_head_sha`, `pr_url`, and a `summary` bounded to 280 characters. A PR URL also matches the Cook that published that PR, so `--task-url <pr>` returns the original Cook and every PR-task rework of it; cap rework from this count rather than from tracker comments. Detached Cooks are included, and only matching records count toward the page limit. `next_cursor` is present only when more matches remain; otherwise `search_status` is `complete`. Daemon clients read the same page over `GET /v1/control-plane/task-history?task_url=<url>[&limit=N][&cursor=C]`.

`homeboy runs list --kind agent-task` reads durable Cook discovery directly; `--active` adds the existing liveness buckets and per-record reconcile guidance. Both default to 20 newest rows. Use `--limit 1` for the newest match, `--cursor <next_cursor>` to continue a bounded page, or `--full` for all matching records. `--full` conflicts with `--limit` and `--cursor`.

List filters are `--repo`, `--workspace`, `--task-url`, `--since` (RFC3339 or relative age), `--status` (queued, running, succeeded, failed, cancelled), `--run-placement`, `--parent-id`, and `--branch`. Active mode accepts only `--limit`, `--cursor`, `--branch`, and `--full`; list-only filters conflict with it. Cook-only discovery flags select `--kind agent-task` when no kind is given; see [durable Cook discovery](runs.md#durable-cook-discovery) for those flags. `--kind cook` is an alias. Opaque cursors bind the effective filters, including branch. Older records without a submitted branch do not match branch-scoped discovery.

`agent-task reconcile <run-id>` previews one run/group; `agent-task reconcile --all` previews the active fleet. Exactly one selector is required. Both mutate only with `--apply`; `--dry-run` explicitly selects preview. Fleet reconciliation is preview-only by default. Pagination flags cannot scope fleet mutation. Applied per-run reconciliation returns the canonical control-plane acknowledgement with the workflow report under `result`.

Paged `runs list --kind agent-task` and `runs list --kind agent-task --active` inspect at most 100 physical lifecycle rows per request and return at most 100 matching rows. A supplied `--limit` above 100 is retained as `requested_limit`; `limit` reports the effective 100-row ceiling. `search_status: "complete"` means the scoped history was exhausted. `"matching_limit_reached"` means the matching output cap was reached. `"search_window_exhausted"` means discovery stopped at its bounded physical window, so an empty `runs` array is incomplete rather than proof of no matches; resume with the returned opaque `next_cursor`.

`agent-task status` reads the canonical `ControlPlaneRun` resource
(`homeboy/control-plane-run/v1`) without reconciling the runner. A PR URL selects
its recorded publishing Cook, not a later task that merely targets the PR.
See the [Cook workflow](../workflows/cook-a-change.md#2-follow-the-cook-and-inspect-the-attempt)
for inspection commands. `agent-task status --human` prints the artifact list
command and, for failed gates with retained output, a command to open the log.
During setup, `current_phase` can identify source preparation, transfer,
checkout, or dependency setup. A transfer with byte samples shows bytes sent
and total, with an estimated rate and time remaining when available.

When recorded, `attempts[]` includes per-attempt
`queued_ms`, `agent_ms`, `gate_ms`, `slowest_gate_phase`, `finalize_ms`, and
`outcome`. Reused gate verdicts add no execution time; absent timings are not zero.
Each attempt's `phase_steps` groups recorded `{id, wall_ms}` entries by phase
(`admission`, `gates`, `materialize`, `setup`, `agent`, `gate`, `finalize`),
longest first. Overlapping spans count once: a more specific step within a
phase takes precedence over its enclosing span. `status --full --human` names the
largest step of each timed phase, for example
`finalize 2.1m (publish.finalization.push 1.8m)`. The `gate` steps are elapsed
wall time and can include Lab capacity waits that `gate_ms` excludes.

Each status `artifacts` entry has a control-plane reference `id`, distinct from an
artifact-store byte ID. A producer-artifact `uri` retains the exact task and artifact,
for example `homeboy://agent-task/run/<run-id>/artifacts#task=<task-id>&artifact=<artifact-id>`.
Use that URI for artifact selection and `runs artifacts <run-id>` to inspect
the producer's recorded artifact. For byte downloads, obtain the storage-owned
ID from `runs artifacts <run-id>` and pass it to `runs artifact get`. Unknown
fragment fields are omitted from status; artifact selection does not preserve
credential-bearing fragments or arbitrary URLs.

A Cook admitted through the detached Cook queue also reports `replay_argv`, the
`homeboy agent-task cook ...` command it was admitted with, printed as
`Replay:`. It is rebuilt from the recorded admission argv: the binary path,
`--wait`, `--run-id`, and the notification transport/route are dropped; the
prompt is `@<snapshot path>` and file inputs keep their snapshot paths under
`agent-task-cook-admissions/<cook>/inputs/`, so the replay runs as-is. Sensitive
values are redacted as in the preview replay, with `replay_requires` naming what
to restore. A Cook without an admitted argv omits the line and reports why in
`replay_unavailable`. `runs show` on a missing agent-task id suggests
`agent-task status <id>` first.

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

Machine-readable `cook`, `recover`, and `recover --candidate-ref` responses default to bounded summaries: stable ids, states, totals, timestamps when present, artifact/evidence references, and actionable failure reasons are retained while nested provider evidence is projected away. Use `cook --full`, `recover --full`, `recover --candidate-ref <sha> --full`, or the emitted `full_command`; use the emitted `evidence_command` (with `--task` or `--kind`) to retrieve selected durable evidence.

### Cook and review commands

| Subcommand | Purpose |
|---|---|
| `cook` | Run one workspace task through the patch-artifact handoff workflow. |
| `fanout cook-batch <issue-url>... \| --manifest <file> --repo <repo>` | Cook independent tasks as one workflow instance: one child Cook per issue, a bounded wave, and a join gate. |
| `batch-prepare <issue-url>... --repo <repo>` | The `prepare` step of a cook-batch: resolve the base once, name each child, and prepare the shared Lab workspace bundle. |
| `batch-preflight --repo <repo> [gate flags]` | The `preflight` step of a cook-batch: run the single-Cook gate preflight once for the batch. |
| `recover <id>` | Plan or admit the next action. See [Recovery](#recovery). |
| `review <run-id>` | Build a durable aggregate review envelope from run state, logs, artifacts, and promotion hints. |
| `recover <run-or-cook-id> --candidate-ref <sha>` | Adopt an immutable commit candidate through the recorded cook gates and finalization policy. |
| `finalize-pr` | Finalize a green manual-finalization candidate. A stopped Cook publishes through `recover`. |
| [`ship`](ship.md) | Land published Cook PRs. Ship waits without updating the branch while its repair is queued or running. If the repair ends unpublished and the head has moved, Ship follows the live head’s checks instead of repeating the old repair. |
| `accept <run-id> --verdict accepted\|rejected --token <token> --evidence-ref <ref>` | Record an independently verified acceptance decision for an applied candidate. |
| `steer <cook-id> --message <text\|@file\|->` | Amend a waiting Cook, steer live Pi, or queue a continuation. |
| `cook-feedback <cook-id>` | Record review feedback for an existing Cook, or read its feedback ledger with `--status`. |

### Cook batch

`agent-task fanout cook-batch` is shorthand for one `homeboy/workflow/v1`
instance (see [`homeboy workflow`](workflow.md)). It compiles the batch into three
steps. Without `--run-plan` (including with `--preview`), it admits nothing.
The JSON envelope reports `status: "plan_only"` and `admitted: false` and the
CLI prints the same plan-only summary to stderr, even when stdout is piped.
The preview still exits zero when compilation succeeds. Pass `--run-plan`
to admit the workflow on the local daemon. Neither mode runs gate preflight
or a Lab readiness check in the submission command: `--run-plan` persists the
instance and prints its id first, so a caller timeout never loses the submission.

- **`preflight`** runs `homeboy agent-task batch-preflight`: the gate preflight
  a single Cook runs at admission, once for the batch and on the children's Lab
  runner. It does not execute the shared verification gates. Those gates run
  on each child's candidate.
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
  cache; the step output reports
  that transfer as `workspace_bundle`.
- **`cook`** needs `preflight` and `prepare`, then fans out one ordinary
  `agent-task cook` per child (`foreach` over the prepared children), at most `--max-concurrency` at a time.
  Each child creates its worktree, runs its deterministic gates, and finalizes
  its own PR exactly like a single Cook. `--join` decides the batch outcome:
  `all` (default) needs every child to succeed, `any` one, and a number `N` at
  least `N`. A batch that misses its join only on children ending
  `candidate_recoverable` ends `recoverable`, not `failed`: its status lists
  each such child under `recoverable` with its `blocker` and the one
  `next_action` command (for example `homeboy agent-task recover <id>
  --regate`), and `runs watch` exits 3 instead of 1. The batch sends
  one needs-attention notification listing its affected children when the pass closes; children
  do not send their own terminal notifications while the batch owns them.

Every child needs a deterministic gate from `--verify`, `--verify-file`,
`--private-verify`, `--private-verify-file`, `--verify-bench`, `--repro`, or
`--repro-file`.

For work outside GitHub, pass `--manifest tasks.json --repo homeboy` instead
of positional issue URLs. A manifest is a non-empty JSON array, for example:

```json
[
  {"prompt_file":"prompts/github.md", "task_url":"https://github.com/Extra-Chill/homeboy/issues/6453"},
  {"prompt_file":"prompts/linear.md", "task_url":"https://linear.app/example/issue/ENG-12", "slug":"eng-12"},
  {"prompt_file":"prompts/internal.md", "branch":"fix/internal-task"}
]
```

Prompt files are read relative to the manifest and snapshotted in the compiled
workflow. Each child needs a unique destination: `branch` is used verbatim,
`slug` becomes `<prefix>/<slug>`, and a URL alone gets a stable URL-derived
branch. With no `task_url`, supply `branch` or `slug`; the child runs as a plain
prompt Cook. Manifest prompts can appear in preview output and workflow records;
keep credentials out of them. The `prepare` step still resolves and shares the
base, while the manifest supplies the fan-out items directly.

### Prerequisites (`--after`)

`agent-task cook --after <ref>` (repeatable) admits the Cook now and starts it
only once every prerequisite is satisfied:

| Reference | Satisfied when | Blocks the Cook when |
|---|---|---|
| Pull request URL (`https://github.com/o/r/pull/<n>`) | it merges | it closes unmerged |
| Issue URL (`https://github.com/o/r/issues/<n>`) | it closes as completed | it closes as not planned or duplicate |
| Homeboy run or Cook id | it succeeds | it fails, is cancelled, or does not exist |

The Cook keeps its durable id while it waits. It waits before it compiles its
plan, resolves its base, or asks for capacity, so it starts on the base tip that
carries its prerequisites and holds no Lab capacity while waiting. `agent-task
status <id>` reports `state: waiting` and lists the unmet prerequisites under
`prerequisites`. A prerequisite that fails terminally stops the Cook as blocked
with the reason. `--after-timeout <seconds>` also blocks a Cook whose
prerequisites are not all satisfied in time. Checks run every 60 seconds by
default; set `HOMEBOY_COOK_PREREQUISITE_POLL_SECONDS` to change that.

`fanout cook-batch --after <ref>` applies to every child. A manifest item's
`"after": ["<ref>", ...]` adds prerequisites for that child only.

Cook and cook-batch share the same provider, model, evidence, attempt and gate
options. Batch forwards explicitly supplied options unchanged to each child;
relative verification-file paths are anchored at the operator's working directory.
`--max-attempts` defaults to 3 for both commands.

For submission and inspection, see [Fan out independent issues](../workflows/cook-a-change.md#6-fan-out-independent-issues).

The instance id is derived from the compiled definition, so re-running the same command reports the same running or
succeeded instance, and retries a failed or cancelled one as a fresh instance
resumed from it; `--fanout-id NAME` runs the same batch as a separate instance.

- `homeboy agent-task status --batch <instance>` shows one row per declared
  child, including children not yet admitted: Cook ID, state, PR URL,
  passed/failed/pending candidate gate counts, and elapsed time. JSON uses
  `elapsed_ms` for duration and null for unavailable values (shown as `-` in
  the terminal view). `--run-plan` returns it as `batch_status_command`.
- `homeboy workflow cancel <instance>` cancels the instance and every child step
  it is running; no further child starts.

`--max-duration SECONDS` becomes the workflow's `budget.deadline`: on expiry the
instance ends `budget_exhausted` and cancels running children. `--secret-env`
names become workflow secret references that the daemon resolves when each
child spawns.

### Provider

| Subcommand | Purpose |
|---|---|
| `providers` | List the built-in Pi executor and optional secret/backend readiness. |
| `contract` | Export Homeboy's machine-readable agent-task core contract metadata. |
| `auth` | Configure and inspect provider authentication secrets. |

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

### Aggregate review

`agent-task review` returns `homeboy/agent-task-review/v1` with:

- `record`: the durable run record from `status`.
- `logs`: scheduler events from queued or completed lifecycle state.
- `artifacts`: artifacts and evidence refs from the completed aggregate.
- `aggregate_review`: apply/retry/issue-report/review candidate reconciliation.
- `candidate_diff`: changed-file count and diff bytes for the recorded base and
  candidate commits, even when no patch artifact exists. If the Git objects
  are no longer available, the metrics are unknown. Target application is
  reported from recorded promotion evidence, not the current checkout.
- `gate_failures` and `dependency_hydration_steps`: the same recorded output
  tails, artifact handles, and install steps as `agent-task status --full`.
- `promotion_candidates`: candidate metadata for applying verified output to a
  destination worktree.
- `transport.chat_state_required: false`, making Homeboy the source of truth.

Runner evidence links identify individual entries. `homeboy runs evidence`
loads the retained, redacted previews from the content-addressed artifact store
on demand. Older inline previews still render; if no preview was retained,
only the evidence reference and its provenance are available.

This is the terminal/daemon-owned review surface for fleet cooking. A chat UI
should submit, poll, render, and call these commands rather than
owning scheduling, state, artifacts, reconciliation, or promotion.

### Cancellation

`cancel <attempt-run-id>` targets just that attempt. It names the owning Cook
and reports whether the Cook is already stopped. Operator cancellation does
not automatically retry the cancelled attempt.

`cancel <cook-id>` fences the whole mission (also the scope used by workflow
cancellation). It stops active attempts, including controller-side Lab workspace
transfers and accepted runner jobs, and prevents new attempts and automatic
retries. The `cascaded_attempts` list shows the phase and runner/job identity
when known, the final attempt state, and any work not confirmed stopped. Use
`--full` for the complete receipt. Existing candidates keep their state and
remain reachable for re-gating and publication; `preserved_candidates` lists
their recovery commands in the full receipt.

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
| `deferred_for_terminal_provider` | A provider had already reserved a terminal result, so cancelling that one attempt was deliberately not applied and the run stays joinable for that import. | `0` |
| `cancellation_requested` | Cancellation is durably accepted, but the run had not reached a terminal state when the bound expired. | `124` |

`cancellation_requested` carries the run id, the wait accounting, and a
`status_command` to check convergence. The bound means `cancel` always returns:
it never prints a terminal-sounding word and then blocks.

A cancellation that was accepted but has not settled acknowledges
`accepted_pending`, and its message names what is still pending. `failed` (exit
`1`) means the cancellation itself failed, and names the cause. Cancelling a
whole Cook uses the same 15s to let a finished provider's result import, then
stops the worker that imported it; the candidate is kept.

### Independent task plans

`agent-task run-plan` executes independent tasks with the plan's concurrency and
resource limits. Multi-prompt dispatch and bench matrices use this batch shape.
Use `homeboy/workflow/v1` for multi-step orchestration and dependency graphs.

## Gates

### Gate preview

`agent-task cook --preview` lists the resolved candidate gates in execution
order, with their sources. Human output shows one line per gate; JSON exposes
the same list in `resolved.gates.entries` and derives the public and private
counts from it. Public entries show the command or the file path and its first
line. Sources distinguish operator flags, component `default_verify_gates`,
extension-inferred gates, and Homeboy-injected gates such as the lint baseline.
Private entries show their source but omit the command and file path.

Preview also shows dependency setup in `resolved.dependency_setup.steps` and in
`--human` output. Setup is listed once per package manager and install root
across the gates, with its provider, argv, and repository-relative working
directory (`.` means the repository root). Steps disabled by
`--skip-deps-hydration` are marked skipped. Preview reads declarations from the
available checkout and does not invoke dependency-provider scripts. Scripted
extensions opt in to this projection with `deps.preview_installs`. If there is
no source checkout to inspect, setup planning is deferred. A real Cook hydrates
on the selected runner and reuses lockfile-keyed outputs when the provider
can safely cache them; the candidate may declare different dependencies.

### Gate command validation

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

The standard device paths `/dev/null`, `/dev/stdin`, `/dev/stdout`,
`/dev/stderr` and `/dev/fd/<n>` exist on every runner, so they are accepted,
standalone or as a redirect target (`cargo test > /dev/null`). Every
submission applies this check before any handoff.

Every admission path accepts this form, including detached unmaterialized
admission: it snapshots the `--gate-env` value into the recorded admission
inputs the way it snapshots `--verify`, after the same redaction check. Values
that look like secrets (for example `API_TOKEN=...`) are still refused; use
`--secret-env`/`--runner-secret-env` names or `--gate-env-from` for those. The
inline assignment form `ACCEPT_GATE=/tmp/run/accept-gate.sh && bash "$ACCEPT_GATE"`
is also accepted and is shown to reviewers as `ACCEPT_GATE="${ACCEPT_GATE}"`.

For focused local checks, the provider session binds fixture paths under the
same variable names using read-only snapshots. Use an absolute path, or an
explicit workspace-relative path starting with `./` or `../`. If the provider
host cannot snapshot a fixture, or the variable would override the provider's
launch environment, the instructions mark the affected gate as not runnable
in that session. This does not change Homeboy's verification after handoff.

### Declared gate host inputs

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

#### Shared gate-file inputs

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

#### Immutable caller data

Use `--gate-input` to snapshot an absolute local file or directory for gates:

```sh
homeboy agent-task cook --prompt @task.md \
  --gate-input '{"id":"capture","source":"/absolute/site","env":"IMPORT_CAPTURE"}' \
  --verify 'test -d "$IMPORT_CAPTURE"'
```

Each gate input and each `--provider-evidence` file or selected directory
projection is capped at 1 GiB (1073741824 bytes) by default. Set
`agent_task.max_caller_data_bytes` to change the cap for the machine:

```sh
homeboy config set agent_task.max_caller_data_bytes 8589934592
homeboy config get agent_task.max_caller_data_bytes
```

The example raises the limit to 8 GiB. For Lab placement, set the limit on the
controller that stages the inputs and on any runner that admits inputs using
its own config. Lab jobs with a private extension config carry the controller's
limit into that config. Use `homeboy config remove agent_task.max_caller_data_bytes`
to restore the default. Entry, depth, and provider evidence media-selection
rules are unchanged.

`--gate-input-source` only records provenance for already-snapshotted
verification programs; it does not supply a snapshot.

Lab gate commands use private HOME and XDG directories by default. Preview and
admission reject `--isolate-gate-home false` or `--isolate-gate-xdg false` for
Lab gates before starting a provider attempt.

For a recorded extension pin, the gate links the runner's installation when
its recorded revision matches. Otherwise it compares source files and declared
shared assets (including executable bits and symlink targets) against the pin.
On Unix, full commit pins use the host's shared runtime cache: missing pins from
the same source and commit share one checkout, and later gates and resolve-only
toolchain preflights can read the cached source without fetching. A reused
verdict returns without provisioning extensions. Branches, tags, and local
sources without a commit are not cached. An unsuccessful checkout does not
publish source. The extension provisioning span counts current, cached, and
fetched pins. Host-only dependency directories, install metadata,
and the Composer install lock do not count as source changes. A content
match links the runner's installation and shared assets without rerunning
setup. Otherwise, on Unix, Homeboy prepares the pin in a shared runtime cache
on the executing host. Entries are keyed by extension and shared asset content,
platform, and the effective setup environment, not the Git commit. Setup runs at
the final cache path with its own HOME and tool caches. Gates link the prepared
extension, its shared assets, and any declared `isolated_home_paths`, and report
whether the installation was prepared or reused. The gate holds a lease until
it ends; the existing runtime-temp age and size policy controls retention.

Only one gate builds an entry at a time. Both setup and waiting for the builder
are bounded by `executable.runtime.setup_timeout_seconds` (or the
`HOMEBOY_EXTENSION_SETUP_TIMEOUT_SECONDS` override). Failed setup never publishes
a ready entry. A retry refreshes the source but keeps the private HOME so a
partial download can resume. Resolve-only lookups do not prepare installations.

A failed pin stops the gate before the command starts only if the admitted
component, a component the gate tests or lints, or the gate itself declares that
extension. This is an environment failure; Cook keeps the candidate. For an
unrelated sibling, the gate runs and records the extension, cause, and provision
command in its environment report. If a capability error later names the
missing extension, the gate includes the provisioning detail in the diagnosis.

Controller-local install paths are not pins for Lab gates. The runner uses
its own installation, if present, and reports it as unpinned. Local paths
remain valid for gates on the controller, and explicit `--gate-extension-input`
resources still travel as sealed inputs.

Homeboy sets `TMPDIR`, `TMP`, and `TEMP` to a private [scratch lease](scratch.md)
on the runner's runtime data volume and releases it when the gate ends.
`--isolate-gate-home` and `--isolate-gate-xdg` put the isolated roots inside that
lease. If gates bind Unix sockets under `TMPDIR`, configure a short on-disk
`HOMEBOY_RUNTIME_TMPDIR` so the full socket path fits the platform limit.

On Unix, with XDG isolation enabled, dependency setup for an admitted component
reuses that component's `XDG_CACHE_HOME` on the same host. Runtime-temp retention
manages the cache and cannot reclaim it while setup holds its lease. The gate
command still gets a fresh private cache, as does setup without a component ID.
An explicit `XDG_CACHE_HOME` takes precedence for both setup and the command.

When Rust dependency caching is enabled, each gate gets its own Cargo home.
Completed registry archives and extracted sources, and immutable Git database
objects, are hardlinked on the same filesystem and copied across filesystems.
Cargo's locks, registry index, Git refs and checkouts, and other writable state
stay private. Gate scripts should treat shared dependency files as read-only:
replacing or removing an overlay entry is local to the gate, but writing in
place to a hardlinked file changes the shared inode.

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

Every gate checkout carries `refs/remotes/origin/<base>` at the Cook's base
commit (for a reworked PR, its own base). Each gate host writes the ref
locally, without a fetch, whenever the checkout contains that commit. Gates written the way CI writes them, such as
`git diff origin/<base>...HEAD` or `--changed-since origin/<base>`, resolve the
same everywhere; `__HOMEBOY_COOK_BASE_SHA__` names the same commit. A checkout
whose `origin/<base>` already exists keeps it.

Relative paths resolve from the directory where the `homeboy` controller command
starts, not from the destination worktree. Quote inline gates with single quotes
when they are concise, such as `--verify 'cargo fmt --check'`; use a file for
complex programs. Files must be readable, non-empty, regular files no larger than
1 MiB. Durable gate policy records `source_kind`, SHA-256 digest, byte size, and
redaction policy. Public file paths are retained as provenance; private file paths
and private program text are redacted from that provenance. Existing inline
`--verify` and `--private-verify` commands remain supported.

Each public gate carries one reviewer-facing label, used by `--preview` gate
entries, PR bodies, `status`, `diagnose`, and notifications. Name a gate with
`--verify-label LABEL=GATE` (repeatable), where GATE is a declared `--verify`
command or `--verify-file` path, for example
`--verify-label 'lint=npm run lint'`. Without one, a `--verify-file` gate is
labelled with its file name (`verify.sh`), any other gate with its command when
it is a single command (`npm run lint`), and otherwise by its position
(`gate-N`). A PR body lists each gate on its own line under its label.

A terminal notification for a failed candidate gate names
the failing statement of a multi-line program when Homeboy can isolate it (a
flat program of literal commands run locally), otherwise the gate label, and
adds the first error line of its output as a bounded `Error` fact. It never
repeats the whole program.

Private gate programs, whether inline or file-backed, use the existing trusted
durable Cook recipe boundary so retries and adoption can replay the declared gate.
They are not protected as secret material at rest. Homeboy excludes private gate
text and paths from preflight summaries, reviewer-facing
evidence, and agent feedback according to `--private-gate-reveal`; operators who
need encrypted secret storage should supply a non-secret command that retrieves
credentials at execution time rather than place credentials in a gate program.

`--withhold-gate-output` keeps gate output off the forge when the agent still
needs it, for example when gates run against data that must not appear in a pull
request. It covers every gate, `--verify` and `--repro` included. The pull request
still lists gate names, results, durations and run ids, says that output was
withheld, and names the Cook that retains it. The agent's follow-up request,
`status`, `diagnose`, retained logs and notifications are unchanged. The two
options answer different questions:

| | `--private-verify` | `--withhold-gate-output` |
| --- | --- | --- |
| Applies to | the gates declared with it | every gate of the Cook |
| Hides | the gate's command, and its output according to `--private-gate-reveal` | gate output only |
| Hidden from | the agent and reviewers | the forge only |

The choice is stored with the Cook's gate policy, so retries, `recover` (including
`--regate`, `--publish` and `--publish-partial`) and `cook-feedback` apply it
without the flag. A workflow `cook` step sets `"withhold-gate-output": true`, and a
Cook-batch passes the flag to each child. It does not filter text people or the
agent write themselves: gate commands and labels, the review form, and operator
evidence are published as written.

A Cook-batch passes private gates to each child Cook as `--private-verify` flags
in its workflow definition, which the daemon job store retains like any other
admitted workflow; the same `--private-gate-reveal` policy applies to each child.

### Bench compare gates

`--verify-bench <spec.json>` (repeatable) attaches `homeboy workload compare --kind bench` as a
visible gate that compares the Cook's immutable base with the candidate on a
corpus. The spec's `fail_on` (`new-blockers`, `regressions` or `never`) decides
pass or fail. The compare runs both sides itself, so a red bench gate is never
replayed on the base or accepted as an inherited failure. The compare artifact
and its aggregate summary appear in the gate result, in
`cook_summary.gates[].bench_compare`, and in the notification. See
[`bench compare`](workload.md#as-a-cook-gate) for the spec fields.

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

- Cook checks each repro against a detached checkout of the pinned base while
  the first agent attempt runs. It uses the candidate gates' placement and
  environment and records the result as `cook_baseline.repro_base`.
- If a repro passes on the base, Cook stops with `repro_passes_on_base` and
  cancels any in-flight agent attempt. Candidate adoption stops with the same
  outcome without running an agent. Change the repro to a command that fails
  on this base and passes once the issue is fixed.
- Candidate gates wait for a recorded result that reproduces the issue. On
  resume, Cook runs a missing base check and reuses a recorded reproducing result.
- If every repro fails on the base, the Cook proceeds and each repro also runs
  as a visible gate on the candidate.
- The PR body's Verification section records `repro: verified` (failed on base
  and passed on the candidate), `repro: failed_on_candidate`, or `repro: none`.

When no verification gate is supplied and the component is the only one
registered in its checkout, a finalizing Cook uses the component's linked test
extension (`homeboy review test <component> --path <dir>`) as its gate. Without
a linked test extension, Cook checks extension `test_package_markers` against
changed paths from an existing worktree, a local branch, or a same-repository
GitHub PR (including an issue's single open closing PR). For example, a changed
WordPress plugin in a monorepo gets a test gate with `--path` set to the plugin
directory and `--extension wordpress`, without a separate component
registration. Components with `default_verify_gates` keep owning their
verification. Checkouts with several registered components use the
changed-component test gate instead. `--preview` lists inferred gates in
`resolved.gates.entries` with source `extension-inferred`. If no test gate can
be resolved (for example, a fresh monorepo issue with no changed paths), supply
`--verify` or `--verify-file`.
Explicit gates take precedence; `--no-component-test-gate` disables inference.

Cook builds component gates from `homeboy.json` at its resolved base commit,
not from edits in the registered checkout. This applies to the selected
component and its registered siblings. If a base manifest is missing or cannot
be read, Cook keeps the existing component resolution. Preview lists the
commit and manifest path, or the registration's checkout path, for each
component in `resolved.gates.component_sources`.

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
homeboy agent-task cook --task-url https://github.com/org/repo/issues/12 \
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

### Generated paths

Declare release-owned output in `.gitattributes`, for example
`dist/*.bundle.mjs linguist-generated`. Cook keeps those paths at the base
version in its candidate. If a Lab gate rewrites a tracked path marked generated
in the admitted candidate, Homeboy restores it and lists it in
`workspace_mutation.generated_paths_restored`. Other changes to the candidate
still fail the gate, and restoring generated files does not turn a nonzero
command exit into a pass.

### Gate runtime admission

Cook checks literal bare executable names in declared gate commands before
provider dispatch. Each must resolve on the selected local gate environment's
PATH or the connected runner's authenticated readiness receipt. Missing tools
report `gate_runtime_unavailable` with the gate, executable, runner, and next
action. Shell builtins, keywords, dynamic expansions, and path-style commands
(such as `./scripts/check.sh`) are not inferred: the candidate may supply those
scripts. This check does not execute gate commands or infer runtimes hidden
behind extension commands.

An admitted Lab gate rechecks admission within its existing deadline during a
runner outage, when the daemon cannot yet be verified, or when the lease has not
been read. Stale runtime paths and exact-version drift still refuse admission,
as does a connected daemon that reports a stale lease. If the admission deadline
expires, Cook preserves the candidate and reports the runner and the next
command to run. Placement still offers only runners that are ready now.

### Verification evidence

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

Before Cook pushes a PR branch, it checks the target tip. If the tip has moved
since the original gates ran, Cook merges the candidate onto that tip. If the
merged tree exactly matches the gated tree, Cook reuses the passing evidence.
It also reuses that evidence for a clean replay onto a target that only
advanced and changed none of the candidate's paths. A candidate whose own gates
failed is never re-verified: its `--publish-incomplete-draft` PR keeps the
original red gates and reports `re-verified: no`. The merge fetches blobs a
blobless workspace clone lacks from its promisor remote. A target that already
contains the candidate settles the Cook as superseded. A merge conflict or a
non-passing re-verification gate stops publication.

By default (`--moved-target pr-checks`), when a green candidate replays cleanly
onto a target that advanced onto its files, Cook publishes on the live tip
without running its gates again. The receipt, `status` and PR body record that
re-verification was left to the PR's checks. Unlike `--verify-ci`, this policy
does not wait for those checks or determine whether they are required or passing.
Use `--moved-target reverify` for a repository without useful PR checks: Cook
reruns its recorded gates on the replay in an isolated checkout, using the
runner and component environment used for verification. Neither policy changes how Cook handles conflicts,
contained candidates, rewritten targets or red candidates. Retries and `recover`
keep the recipe's policy; a recipe without one uses `pr-checks`. An explicit
`recover --regate` still runs the gates. Set `"moved-target": "reverify"` in a
workflow `cook` step to opt in.

Re-verification gates record their starts, heartbeats and Lab admission waits
on the attempt, so `status` names a queued re-verification instead of calling it
stalled, and `recover`'s signal or admission bound withdraws a queued gate. A
re-verification gate that never executed reached no verdict: publication stops
with `gate_environment_unavailable`, naming each such gate's cause. An
unsettled Lab job or exhausted Lab readmission budget is not retried
automatically. Recovery takes over a stalled continuation before it re-verifies.
Cook pushes the commit on the tip it reconciled; later target
movement is ordinary PR drift that the PR's own checks cover, so an active
target cannot starve publication. The completion reports the original gated
base, the observed target tip, and whether Cook re-verified.

### Gate execution and reports

When a Cook continuation starts, it records an execution budget based on the
provider timeout (`--timeout-ms`) plus `--gate-timeout-seconds` for each
candidate gate run and any explicit repro check on base. A continuation
without a declared budget uses three hours. Admission waits do not spend this
budget, and the separate no-progress watchdog is unchanged. `status` and
`diagnose` show the effective deadline while the continuation is active.

Status and diagnose expose the first rejecting gate as `failure` (or `null`
when none rejected the candidate), including its label, termination, failure
reason, exit code, output tail, and artifact ref when available. The redacted
excerpt keeps up to 20 non-empty lines, preferring test failures, error context,
and a JSON verdict over routine output. If nothing is recognized, it shows the
last non-empty lines. Human status and diagnosis include a `runs artifact
get-handle` command when the full log has a recorded artifact URI. Private gate
policy may withhold both the command and its output. For `dependency_step_failed`, `failure.dependency_setup`
identifies the adapter, install command and exit code, failing package(s), and
bounded error output when visible. The install exit code is not a gate verdict:
the gate command did not run.

When Cook promotes a patch, Homeboy records the promotion report in
the run's `cook_delivery` record. That report includes the source run id, source task id,
patch artifact id/path, target worktree, discovered target branch/head when
available, changed files, and an operator notification. `agent-task status
<run-id>` surfaces the latest promotion so callers can tell whether promotion
completed or is blocked without spelunking Lab artifact paths.

During promotion, each `--verify <command>` is treated as
a visible deterministic gate in the promoted worktree. With the default policy
(`ordered-fail-fast`), Cook puts recognized `homeboy review lint` gates first
within each of `--verify` and `--private-verify`, preserving relative order
among lint gates and among other gates. Opaque shell programs are not classified
as lint. The plan and `--preview` show the effective order; retained gate
contracts and recorded recipes are not reordered.

Under the default policy, lint findings reject the candidate but do not block
later gates. Other failures (including lint environment failures or terminated
lint commands) and `deferred` gates block later non-lint gates, which are marked
`skipped` with the blocking gate ID. Later lint gates can still run. An
`unavailable` gate does not block later gates, nor does a gate accepted as an
inherited failure. This also applies to recorded recipes using that policy.
The repair prompt includes every failed gate, subject to the existing evidence
limits and private-gate reveal policy.
Use `--gate-execution-policy declared-order` to keep the caller's order and stop
at the first failure, or `--gate-execution-policy continue-all` to keep that
order and run every gate. If Cook adds an inferred lint gate, it goes ahead of
the caller's gates under every policy.

If Cook's generated scoped lint gate reports only new, fixable findings, Cook
tries the same lint scope once with `--fix`, without spending an agent attempt.
Cook reruns lint on the formatted tree before the gates that follow it. It
accepts a formatting commit only after every gate passes on that tree.
The commit and PR evidence list the files Homeboy formatted. If the fixer fails,
makes no changes, or verification stays red, Cook keeps the original candidate
and findings. User-declared gates are never invoked with `--fix` by Cook.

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
`homeboy-gate-phase name=<id> seconds=<n>` lines on stdout or stderr (`<id>` is
`[A-Za-z0-9_.-]{1,64}`, `<n>` may be fractional). Homeboy reads both full
streams, not only their retained tails, and records `phases: [{name,
elapsed_ms, read_at}]` in read order, capped at 64 total. Malformed lines stay
ordinary output; a gate without markers has no `phases` field. `agent-task
diagnose` lists them under `gate_phases` and names the slowest phase in its
summary. `homeboy runs hotspots --kind agent-task` can list these as
`<gate phase name>.<id>` spans. Private gates and older reports without
`read_at` do not produce these spans.

Inside a gate, `homeboy review lint --changed-since` reports `lint.candidate`
on stderr, keeping stdout available for JSON. When it lints the base, it also
reports `lint.base`, including the base checkout and dependency setup.

A gate command that completes and fails is run once more in the same workspace,
because one failure under load may be a lost race. If the second run passes, the
gate passes and the report keeps the first failure as `flaky`. A gate that has
already confirmed its own failure can skip that second run by printing the line
`homeboy-gate-verdict final` on stdout or stderr before it exits nonzero.
Homeboy then records the candidate failure at once, with `verdict_final: true`
on the gate report and a note in the failure summary and agent feedback that the
gate was not re-run.

- The marker must be a whole line (surrounding spaces are allowed) within the
  final 64 KiB of either stream, so print it with the verdict. A wrapper that
  captures and re-prints its child's output passes it through.
- It applies only to the run that printed it, on local and Lab gates alike.
  Print it only once the verdict is measured, never at the start of the gate.
- It never changes a result. It has no effect on a run that passes, that Homeboy
  stops or cancels, or whose failure is an environment or gate-declaration fault.
- Homeboy removes the line from the retained output of a completed, failed run.

Use `--private-verify <command>` for orchestrator-only completion gates that
should decide completion without exposing hidden evaluator details to the next
agent attempt. Private gate reports still appear in the promotion report for
human/orchestrator evidence, but the gate-feedback retry applies
`--private-gate-reveal <policy>` before building the follow-up request. Supported
policies are `summary-only` (default), `redacted`, `no-detail`, and
`full-evidence`. Visible gate failures continue to provide full deterministic
evidence to the agent.

### PR verification reporting

The PR's Verification section distinguishes a successful gate command from tests
that ran and passed. An exit-zero prerequisite or skipped test script can still
satisfy a command gate. Cook reports explicit skips and deferrals, leaves
execution unconfirmed when there is no test outcome, and only shows counts
when the runner supplied them. Use the retained gate evidence, not the command's
exit status, to assess runtime coverage. Repository PR templates get the same
gate outcomes. Cook adds a Verification section when the template has no
testing heading, and drops any manual step that repeats a gate command, so its
expected result cannot contradict the recorded outcome.

## Providers and capacity

### Coding backend: Pi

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

A `--backend`,
`agent_task.default_backend`, or `agent_task.rotation` entry that names a
backend no installed provider declares fails provider resolution instead of
routing; the error names the missing backend and tells the operator to replace
it with `pi`. `agent-task providers --set-default` puts `pi` first when it is
ready.

### Provider Execution Budgets

Every agent-task plan serializes one `execution_budget` per task: total provider
executions, same-provider retries, and cross-provider rotations. Configured
rotation is funded by default; a total cap that would remove configured
fallbacks is rejected before dispatch.

Each provider run that starts counts as one execution, including a run stopped
at its deadline. A Cargo admission refused before the provider starts does not
count.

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
A provider still running at its deadline is stopped, then gets one short turn to
settle its candidate. When the Pi session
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
ignore.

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
attempts.

`agent_task.supervision_policy` is the resource half. It is host config, and it
is opt-in.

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
has no channel into a live provider session.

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

### Attempt placement

Run status reports one `placement` when routing is known. `requested` preserves
`auto`, `lab`, `local`, or `lab_or_local`; `decided` is `local` or
`lab:<runner-id>` and `reason` explains that choice. `ran` names the same
location once execution is recorded and is omitted while it is unknown. For
example, an automatic Lab fallback can report `requested: auto`,
`decided: local`, and `ran: local`. The placement no longer exposes separate
`kind`, `selected`, `effective`, or `runner_id` fields.

### Capacity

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
  - `lab_routes` and `lab_capacity` report configured Lab runners only. Each
    `lab_routes[]` entry carries `skew`, comparing controller and daemon
    releases (null when unverified).
  - `local_capacity` reports the controller separately, as `Local` in the summary.
    Its `agents` and `gates` objects each carry their own slot limit; see
    [Local host admission](../agent-task-gate-verdicts.md#local-host-admission).
  - `next_reset`: the soonest reset among exhausted accounts.
- The summary prints one block per pool and one line per account:

```
anthropic (4 plans): 75% remaining
  chris.huber@a8c.com    available  75%  resets 2026-09-25T00:40:00Z
  chubes@chubes.net      exhausted  resets 2026-09-29T16:00:00Z
openai (2 plans): exhausted until 2026-09-27T15:26:10Z
xai/grok-4.7: capacity not published
```

Each `Lab/<runner>` capacity line shows release skew and the command to update
whichever side is behind. Single-Cook `agent-task status` adds one warning
and a `runner_skew` JSON field when its selected Lab runner has verified skew.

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
missing-`--backend` error instead of failing with the same precondition.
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
before scheduler reservation can consume provider-execution budget.

## Lab placement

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

When `--placement auto` resolves a Cook to the controller, Homeboy can still
send an eligible heavy gate to a ready remote Lab runner with free slots. It
checks before local admission and again while the gate is queued. Either the
local CPU demand reaching `HOMEBOY_LOCAL_GATE_MAX_LOAD` (by default, the number of
logical CPUs) or a local queue ETA above five minutes can trigger the move.
The gate report records the runner and `environment.placement_reason`. Without
a trigger or eligible Lab capacity the gate stays local. Explicit local
placement is not moved by this policy.

If the Lab daemon replaces a gate job under the same submission, Cook follows
that job instead of submitting again at the back of the queue. If Cook loses
track of an accepted job that may still be active, it stops automatic retries
and keeps the job and its workspace available for reconciliation.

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

For the default handoff and `--wait`, see the [Cook workflow](../workflows/cook-a-change.md#1-start-from-the-issue).
Runner-owned attempts and controller re-executions do not detach again.

A launch runs the preview checks before creating a run. If validation fails,
it exits nonzero with the preview diagnostic and no launch receipt. A valid
launch returns one queued receipt with `run_id`, `state`, `waiting_for`,
`reason`, and `status_command`. The daemon handles admission and
materialization. `--preview` reports the checks without launching a run.
A Cook that routing queues for Lab admission (for example `--placement lab`
with no ready runner yet) is not rejected for the missing runner: preview and
launch apply the probe-free provider checks, and the launch records the queued
admission, which selects its placement when it replays.

Before a runner job is accepted, deferred source construction remains
controller-owned. Status reports `source_materialization`, with checkpoint
heartbeats during packaging and Git transport, rather than attributing a planned
runner selection to an execution that does not exist yet. Construction honors
the plan's absolute lifecycle deadline; without one it has a 20-minute fallback
budget, separate from the longer budget for observing an accepted runner job.
Cancelling the exact attempt interrupts its owned source processes and fences
handoff. A construction deadline records a typed pre-execution failure so the
attempt does not remain queued waiting for nonexistent runner evidence.

### Runner-eligibility waits

A Cook execution step waiting for runner eligibility reports the controller
daemon's live runner wait in `status`, `diagnose`, and `recover` whatever the
Cook's lifecycle state: a detached Cook is already `running` while its step
waits. Status sets `waiting_for: runner_eligible` and carries the runner,
refusal reason, elapsed wait, and next action. When a newer runner blocks
admission, `waiting_for` instead names both versions and the runner, and directs
the operator to `homeboy upgrade`. `runs show` and `runs watch` include the reason and elapsed wait for
Cook batch children. When pressure is the blocker, the wait identifies the
readings above their applied limits. `recover` probes eligibility again; it does not bypass the step's
spawn gate. Build/freshness refusals recommend
`homeboy runner refresh-homeboy <runner> --reconnect` and include recorded builds
when available. Stale jobs recommend runner reconciliation.

`daemon_incompatible`, `daemon_not_fresh`, `stale_jobs`, and any other refusal
that waiting cannot clear fail with a typed `runner_eligibility_timeout` after ten
minutes. Configure the controller daemon's `HOMEBOY_RUNNER_WAIT_BUDGET_SECONDS`
to override that budget. Recorded wait time survives daemon adoption. Slot
capacity, pressure, and runner outage refusals are not subject to this budget:
the step keeps waiting until the runner admits it.

### Provider activity

A locally executed Cook samples what the provider is actually doing and carries
it on both the heartbeat line and `agent-task status`, under
`liveness.provider_activity`:

| Field | Meaning |
|---|---|
| `files_changed` | Uncommitted files in the destination worktree, untracked included. `0` after several minutes is the clearest sign a cook is not producing work. Homeboy keeps all of its run state outside the worktree, so this counts provider edits only. |
| `commits_written` | Commits made in that worktree since the provider started. A provider that commits leaves a clean tree, so this is what distinguishes "finished" from "did nothing". |
| `command` / `command_elapsed_seconds` | The longest-running command the *provider* is running, and its age — `cargo test -p homeboy-agents`, six minutes in. Homeboy's own processes are never reported here: not the cook controller, not the nested controller a `--placement local` cook re-enters through, not a gate, and not a `homeboy …` call the agent made as a tool. |
| `command_unavailable` | Present instead of `command` when the process tree was sampled and no provider process was found. |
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

### Existing runner checkouts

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

## Recovery

Start with the [stopped Cook workflow](../workflows/cook-a-change.md#4-recover-a-stopped-cook-or-send-review-feedback)
for diagnosis, preflight, and feedback commands.

### Recover

Resume a queued or stale-running non-Cook durable run, or plan and
admit the one recovery step a Cook needs (continue, regate, replay a runner
result, retry, reconcile, publish, or relaunch; a continue may first rearm a
failed continuation, and a retry may replace a stale checkpoint).

For `runner_result_not_projected`, `recover --preflight` reports
`replay_runner_result` without contacting the daemon. Recovery reads the exact
job's log from its owning daemon and projects the aggregate before continuing
the same attempt. If the daemon no longer retains the job or the log has no
usable aggregate, recovery records why and falls back to retry when the Cook
still admits another attempt.

A Cook whose admission failed before materializing is relaunched from
its recorded admission inputs under a fresh run id; the source records
`recovered_by`, the relaunch records `recovered_from`, and a repeated
`recover` of the source returns that relaunch. Without recorded
admission inputs it is refused with guidance to re-run the original
`cook` command.

Continuation, rearm, and regate are admitted through the durable
daemon execution outbox; the command promptly returns the run,
selected step, owning job, and `homeboy agent-task status <id>
--watch`. For recovery, `--detach` makes that the explicit contract: the
receipt also carries the durable `run_id`,
`status_command` and `watch_command` (printed in the human summary),
and it cannot be combined with `--wait`, `--preflight` or
`--cancel-step`. `agent-task status <run_id>` follows the step to its
terminal result.

A repeated recovery reports `step_in_flight` while the owner is still
working; its `next_actions` name status/watch, `--cancel-step` and
`--replace --reason <TEXT>`. If an accepted Lab job is already terminal,
recovery reconciles its result instead. When a live Cook continuation owns
the gate, it collects and verifies the receipt without starting another gate;
recovery reports `runner_job_terminal` and links the receipt once available.
The controller retries a lost Lab transport with backoff while it follows
the accepted job, so no manual `runner connect` is needed when access returns.

`recover <id> --cancel-step` stops the
in-flight recovery step through its daemon job (the step child
receives SIGTERM, withdraws queued or running runner work and releases
its operation lease) and waits up to five minutes for it to finish,
reporting `step_cancelled`, `cancel_pending` or `no_step_in_flight`;
it admits nothing. `--replace --reason <TEXT>` supersedes an in-flight
step, a blocked step, or a stale interrupted adoption and then
performs the requested recovery. If a stopped step has not finished,
it admits nothing and exits nonzero.

A live owner that has only waited for Lab admission for 15 minutes or
more does not block `recover`. Eligibility reports the owner pid and
what it waits on. `recover` sends SIGTERM to the owner, waits up to the
process-tree grace period, records `admission_wait_takeover`, and then
performs the recovery. `diagnose` reports a queued run's admission
queue as root cause `agent_task.admission_wait`, with the queue
position, capacity or pressure against budget, holders, and an ETA
when one can be estimated.

`--wait[=DURATION]` follows status/watch progress on stderr for up to
30m by default; timing out exits nonzero without cancelling
daemon-owned work.

A complete candidate blocked only by gates that did not execute
selects `regate`: run the recorded gates and publish on green without
provider work. An applied candidate that failed its gates with no
admissible continuation also selects `regate`, so plain `recover`,
`status`, and `diagnose` all name it.

With `--regate`, an explicitly passed `--gate-timeout-seconds` or
`--gate-no-progress-timeout-seconds` (alias
`--gate-no-progress-seconds`; `0` disables it) replaces the recorded
per-gate budget for that regate, even at the CLI default, and is
recorded as operator authorization in the candidate's gate proof;
budget flags without `--regate` or corrected verify commands are
refused rather than ignored.

A regate's gates run on the Cook's recorded gate placement (a Lab
Cook's gates follow its attempt runner) unless the global
`--placement` selects another: `--placement local` runs them on this
controller and `--placement lab` on the ready Lab runner, and
`lab-or-local` is refused. The recover report's `gate_placement` (and
the human summary's `Gate placement:` line) names where the regate's
gates run. `--regate` explicitly selects the newest candidate-bearing
attempt, even when a later attempt was cancelled; an exact attempt ID
selects that candidate.

A live Cook driver's gate that is still queued on a Lab runner can be
moved off that runner: `homeboy --placement local agent-task recover
<cook> --regate` (or `--placement lab`) records a `gate_replacement` on
the attempt. The driver withdraws the queued job and runs that gate, and
every later gate in the round, at the new placement on the same attempt.
No new attempt starts and the provider does not run again. The report's
`status` is `gate_replacement_requested`. A gate that already started
cannot be moved. The refusal names the running gate, and its
`next_actions` are `status --watch` and `agent-task cancel <cook>`.
`recover` has no `--stop`: `recover <id> --stop` exits 2 and names
`homeboy agent-task cancel <id>` to stop the Cook, and `recover <id>
--cancel-step` to stop only a recovery step.

If the candidate passed its own gates but infrastructure prevented verification on a moved target, `recover <id> --regate` retries only the target verification, then publishes on success. You can change its placement or budgets without replacing the original passing gate receipt. To publish a clean replay without that retry, use `recover <id> --publish --evidence <TEXT|@FILE>` or `recover <id> --publish --verify-ci` (`--publish` alone is enough if the Cook already uses `--verify-ci`). The PR records the skipped verification and why. Neither option waives a replay conflict or a red target verdict.

Every candidate regate outcome is persisted: a regate whose fresh gates fail or
cannot execute becomes the attempt's latest promotion (the earlier one
stays in promotion history), so `status` and `diagnose` show the new
gate run. If the latest regate reports the same environment failure as the
previous gate run (matching classification and message), `status` and
`diagnose` show the recorded repair advice first and list `recover <id>
--regate` as the step after repair. A first or different failure keeps the
usual recovery guidance. After an interrupted gate execution, a fresh rerun
requires `--reason <TEXT>` and the original owner must no longer be live.

`--preflight` reports the step and its read-only admission without mutation.
After a wall-clock provider timeout without a candidate, bare `recover` starts
a new attempt only if operator feedback is pending and retry admission allows
it. If the retry budget allows, `recover <id> --timeout-ms <MS>` requests a
fresh attempt with a higher limit, with or without pending feedback. Add
`--preflight` to check that increase without reserving an attempt. Provider-route overrides
(`--backend`, `--selector`, and `--model`) cannot be preflighted.
`--regate` with replacement verification flags (including
`--verify` and `--verify-file`) re-verifies an applied
candidate whose gates failed, deferred or timed out, with those commands
recorded as the operator authorization. A public replacement keeps recorded
generated component lint unless the replacement already includes lint or you
pass `--no-component-lint-gate`. It replaces the recorded component tests;
`--no-component-test-gate` opts out of any generated component tests still in
the policy (for example, when replacing only private verification). These flags
do not remove explicitly supplied commands. Both the recovery report and
`--preflight` name the generated component gates kept by the replacement and
the opt-out flags. Preview `--replace --regate --verify '<COMMAND>' --reason
'<TEXT>'` with `--preflight` without cancelling an in-flight step.

`--regate --promotion @REPORT.json --reason <TEXT>` records passing external
proof for the exact retained candidate instead, then publishes without another
provider attempt (an incomplete review form still requires a publication decision).
The receipt and PR evidence name the overridden gate IDs, operator, reason,
report SHA-256, and candidate SHA. Candidate regate hints omit
`--placement` to keep the recorded placement. If this host forbids local gates
and the Cook recorded local placement, the hint uses `--placement lab` when a
runner is configured; otherwise it offers only external proof.
Hints for interrupted gate reruns include `--reason '<TEXT>'` to record the
operator's authorization; `--review-form <SPEC>` with top-level `tool`,
`model` (a concrete model), and `author` document fields, plus
`--review-override`, feed publication. `--title <TITLE>` sets the
publication title (PR title and commit subject) ahead of any recorded
or review-form title; if the candidate still needs continuation to run
its gates, recovery records the title and admits that continuation
instead of publishing.

The component's title policy is checked at publication, not before the
gates. A provider that timed out (for example with a tool call in
flight) gets one more turn of up to five minutes in the same session,
with tools, after the process settles. It checks its diff, restores
anything it broke on purpose, and supplies its declared outputs. If it
supplies no review form, the candidate is unconfirmed: passing gates do
not publish it. The Cook stops with the `review_missing` delivery
blocker, which names the unfinished tool call. After reading the diff,
`recover <ID> --title` publishes it.

When any other session leaves the review form
unavailable after green gates, the Cook runs one review-only
continuation: a provider turn on the gated worktree that can read but
not write. It uses the Cook's remaining provider-rotation budget and
writes only the review form, including the PR title and summary. If
that continuation also fails, publication never falls back to the task
issue or goal title. It stops with the `review_missing` delivery
blocker instead. A flagless `recover <ID>` runs the continuation again,
and `recover <ID> --title` publishes under the operator's title. Cook PR
bodies lead with their closing references. Cook publication reuses the component identity recorded at
admission when available.

A recovery step waiting for Lab admission or a queued runner gate job
reports in its log what it waits for (runner, admission reason such as
`capacity_reached`, queue position when known, runner job, elapsed
time). Signalling the recovery step, or `--admission-timeout
<DURATION>` elapsing during one admission wait, stops the step
promptly: queued gate work is withdrawn, the operation lease is
released, no start fence is kept, and it exits non-zero (`124` for the
timeout, `128+N` for signal N).

A gate's start fence is written only once its runner job leaves the
daemon queue, so the next `recover --regate` needs no authorization.
The controller records each gate job's id as soon as the daemon
accepts it, and the daemon stamps the job's start when it admits it;
if the controller dies before it sees that start, `recover` (and
`--preflight`) reads the daemon record: a gate still running is
reported with its `homeboy runner job logs` command instead of a
regate, a finished gate becomes the start fence it never wrote (which
the regate supersedes on the record), and a job reaped from the queue
started nothing, so the regate runs without authorization.

The regate adopts a finished gate job's result instead of running the
gate again when its receipt is retrievable and bound to the recorded
candidate and gate commands (green publishes, red records the gate
failure); `--preflight` reports this as `result.gate_job_adoption`. A receipt
that cannot be read or names another candidate or command is not
adopted: a fresh gate requires `--reason`, and the receipt rejection
is recorded in the run’s replacement-gate execution history.

Promotion progress and replacement-gate execution state are owned by the
run lifecycle, not by run metadata. After upgrading, use
`homeboy agent-task recover` for interrupted runs; old metadata is not used
as evidence that a gate is safe to repeat.

`status` and `diagnose` use the Cook recovery plan for their next action. For a retained candidate-code verdict, `homeboy agent-task recover <run>` submits the failure as candidate-bound Cook feedback to start a provider repair. A concrete environment failure (such as a missing Playwright browser, rejected credentials, or failed runner workspace materialization) stops Cook as `blocked_environment`, separate from a candidate verdict or a transient runner outage. Repair the environment named in the diagnostic, then run `homeboy agent-task recover <run>` (`--regate` for explicit gate recovery). Gate recovery keeps the same candidate and attempt, reuses passing evidence for the unchanged gate contract, and does not dispatch the agent again. If credentials were rejected before the provider could do work, recovery retries that provider step on the same Cook attempt. Use `--regate` to re-verify with corrected gate commands or budgets; `--gate-no-progress-timeout-seconds 0` disables the no-progress limit. A Lab gate job cancelled on the runner never judged the candidate: it leaves the Cook `candidate_recoverable` with that gate unavailable (`runner.job_cancelled`), not blocked on Lab transport. Other supervision stops (`no_progress`) can also call for re-gating.

If the recorded destination for a rebased PR continuation is back at the exact, clean PR head it started from, recovery reapplies the attempt's harvested candidate before running gates. It does not reset a dirty destination or a destination that moved to another branch or commit.

When automatic delivery records a conflict or a red re-verification on a moved publication target, Cook queues a repair with the retained blocker as feedback. The queued repair keeps the Cook in flight and uses the same attempt budget and gates, and the exact target tip that produced the verdict. A workflow Cook waits without rerunning gates on the blocked attempt, then follows the admitted repair and reports its outcome. If it cannot be queued, Cook keeps the blocker and its next command. `homeboy agent-task recover <attempt>` also queues repairs rather than starting them inline; a harvest replay conflict uses the recorded Cook base. Repair preserves the agent's completion verdict: a complete green repair can publish normally, and an incomplete green repair can be published with `--publish-partial`. If re-verification could not reach a verdict, recovery retries publication, but the no-progress guard stops an unchanged repeat.

Lab Cook stages a clean source baseline and hydrates dependencies in the detached provider workspace on the runner. Capture compares Git-visible content before and after setup, then excludes unchanged setup output while keeping later provider edits, even within a dependency directory. The candidate's `excluded_dependency_paths` count appears in status and PR evidence when nonzero. Homeboy changed-since lint and test gates use the immutable candidate rather than adding gate setup output to their file lists. When dependency inputs and the runner toolchain match, the provider workspace and gates can reuse cached dependency outputs. If dependency setup fails deterministically during a gate, Cook stops automatic re-gating without judging the candidate. To verify the preserved candidate on a different environment, run `homeboy agent-task recover <run> --regate --placement local`.

On Lab, source materialization and dependency hydration each have a one-hour budget, with a 15-minute no-progress limit for their commands. A setup timeout is reported as `dependency_setup_timeout` without a candidate verdict. The declared gate gets its full timeout from command spawn. Fresh gate workspaces can reuse runner-local package downloads and lockfile-keyed install outputs.

A Cook's candidate gate list owns its Lab setup; gates never use the agent stage's workspace. Later gates on the same runner reuse the sealed resource workspace when the extension inputs match. Private request files and receipts remain per gate.

To reuse the candidate checkout, the controller checks the workspace lease, takes an exclusive lock, and verifies the pinned repository-root HEAD and tree, clean worktree, and compatible sync options. Before the gate command starts, the runner stores a manifest outside the checkout of the ignored paths present after hydration. Without hydration, the manifest starts empty.

Reuse preserves those paths, including files outside the declared outputs, and removes ignored paths the gate added. It compares each recorded path's type, permission bits, size, and nanosecond modification time (`mtime_ns`), plus the target for symlinks. For directories it compares only type and permissions, so adding and cleaning up a child does not invalidate reuse. It does not compare `ctime`, inode, or link count, which can change without a content change when a file is hard-linked to a cache. The check does not read file contents, so an overwrite that restores the same size and modification time and leaves the other recorded metadata unchanged goes undetected.

An unavailable manifest or missing setup path requires fresh setup, as does a metadata mismatch (`setup_paths_changed`). A gate that needs dependencies hydrates an unhydrated checkout in place; it skips hydration only if the prior provider plan still matches, its declared inputs are unchanged, and its outputs are present. A controller extension revision change alone does not invalidate shared setup: the controller resolves the plan again, and a change in extension ID, source, or plan still prevents reuse. The runner still verifies the pinned candidate. Hydration and the command already have separate private HOME and XDG directories; reuse does not carry files from one into the other. A nested `homeboy review` does not install dependencies again for the exact install directory and provider pairs prepared by fresh or reused Lab gate setup. Other pairs, including those in a separate lint base worktree, still use normal dependency hydration.

A gate that needs a different candidate, Cook base ref, runner, or dependency plan gets a separate checkout without replacing the shared one. A lint gate and other gates can share setup in either order when the checkout contains the lint comparison commit. A gate without a lint base can reuse a checkout with or without that commit; a lint gate gets a separate checkout if its comparison commit is missing. That separate checkout is released when the gate ends under the same cleanup rules. An unusable shared checkout, failed setup, or unobserved job end requires fresh setup. Candidate workspace decisions appear as `reused` or `rejected` with a reason in `gate.workspace_reuse` and `cook_summary.gate_workspace_reuse`. The list releases its workspaces on exit, including cancellation or error. Existing lease and prune rules still cover interrupted controllers and unsettled jobs; failed installs retain their workspace as evidence. A failed `runner_fetch` during fresh materialization is reported under `cook_summary.materialization_retries` with its cause.

A wall-clock timeout names the effective limit and its source and suggests a higher `--gate-timeout-seconds` value. To re-run the timed-out gate on the preserved candidate, pass that higher limit to `homeboy agent-task recover <run> --regate`; replaying the same or a lower limit is refused. When the host was contended at the timeout, Cook first re-gates the same candidate itself, doubling the limit each time. For future Cooks, set `agent_task.gate_timeout_seconds` in the component config.

Cook's component `review test` gates derive the suite budget and review setup deadline from the effective gate limit, leaving time for setup and reporting. An explicit `HOMEBOY_TEST_TIMEOUT_SECONDS` in the gate environment overrides the derived suite budget, not the outer gate limit. When the suite exhausts its own budget, status and diagnose report that budget.

An admitted recovery (including `--regate`) names its controller daemon step job, not an undecided placement. `status` includes `recovery_step` with the intent, job, step, state and exit code; a failure before any new gates start is shown as the current blocker instead of being hidden behind the candidate's original gates. `diagnose` includes the same execution as `recovery_attempt` and prioritizes its recorded failure. While a step is in flight, `recovery_step.progress` carries the latest lines of the step job's own log (`latest`, `recent_lines`, `log_path`), such as the gate run in flight and the verdicts of finished runs, and `diagnose` summarizes the step with its latest line, so a long regate does not look hung. In-flight steps direct the operator to status/watch; admission is not proof that the gates passed.

While a Cook attempt is still live, `status` and `diagnose` label the observation provisional and point to that attempt’s candidate, if one exists. A terminal provider execution can still have a live Cook continuation; status names the worker, continuation retry count, and active Lab gate job when available. `cancel <cook-or-attempt>` requests that worker to stop. `recover <id> --cancel-step` can stop the continuation without fencing the Cook or discarding its candidate.

A gate-passed candidate whose Cook driver is still alive but has not recorded a publication receipt or refusal is not `publication_not_attempted`: `status` and `diagnose` report it as running with `publication: queued` (or `in_progress` once finalization starts), and `recover` refuses while the driver holds the Cook. Only after the driver exits does an unpublished, gate-passed candidate read as `candidate_recoverable` with `agent_task.publication_not_attempted`.

Publication records the exact commit in the Cook's delivery record before pushing it. If the driver stops after the push but before a pull request is recorded, `recover` finds that commit on the head branch and opens the pull request without another push or gate run. A head branch at any commit the Cook did not record is refused with `publish_refused` and left unchanged, unless it is the head of an open pull request the Cook has no unfinished push to; that head is stacked onto as PR rework.

Terminal non-success status uses the current delivery/controller blocker, or, when none exists, the first non-success aggregate outcome's recorded `failure_classification` and first diagnostic. The existing `blocker.message` carries that cause and `blocker.reason` carries its matching next action (timeout/route retry, credential repair, or candidate recovery); no parallel reason record is written. When gates rejected the candidate, `blocker.message` names the failed gate and, once the Cook has ended, why no attempt follows; an incomplete reason from the agent's review form is kept in `blocker.details.incomplete_reason`. Missing diagnostics are reported explicitly rather than presented as a failure cause. Status reads the record and its aggregate from the run's single SQLite row; there is no separate run-directory aggregate file.

A controller publication receipt proving `review_ready`, `draft_published` or `succeeded_partial` takes precedence over older terminal or promotion snapshots. Status reports success, the publication state and PR URL (number when no URL was recorded), with no stale failure blocker.

### Candidate adoption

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

`--candidate-ref` adopts a source worktree that is clean at the recorded base by
fast-forwarding it onto the candidate. A source that holds the exact candidate
tree uncommitted on that base is adopted with a mixed reset. Any other dirty
source is refused, and the refusal lists the paths that differ from the
candidate tree.

### Publication recovery

When recovery selects `publish`, `recover`
resolves a Cook ID to the attempt `agent-task status` reports, then hydrates the
run, worktree, base snapshot, candidate, changed files, gates, source
references, model/tool disclosure, and accepted review form from the durable
Cook recipe and applied promotion. It fails closed when either record is absent,
malformed, belongs to another attempt, or no longer matches the candidate.
`--preflight` performs the same hydration and complete validation without
commit, push, or pull-request mutation.

### Incomplete Cook drafts

When the operator has verified the acceptance that an agent could not reach, use `homeboy agent-task recover <attempt> --evidence 'Live acceptance passed with this candidate build: …'` (or `--evidence @evidence.txt`). This requires a valid recorded incomplete form and passing candidate gates. Homeboy retains the original form, binds the operator attestation to the candidate and gate proof, and includes it under `## Evidence` as operator-verified. It publishes as complete without filing a follow-up; the lifecycle state is `succeeded` and the publication summary is `review_ready`. `--preflight` validates without recording an attestation or publishing. This cannot be combined with partial publication, form replacements, or regating.

If the candidate's only blocking gates are infrastructure failures (including
Lab transport non-execution), use `homeboy agent-task recover <ID> --publish
--evidence 'Lab verification was unavailable; defer to the PR’s required CI checks'`
to publish it as a draft for CI. The receipt and PR retain the original gate
evidence and identify the operator authorizing publication. This does not mark
the waived gates as passed or start Homeboy's `cook --verify-ci` watcher; use
the PR's required checks to verify it before marking the draft ready. Free-text
evidence cannot waive a code failure or timeout.

By default, a green candidate whose agent explicitly declares `completion: incomplete` is kept for recovery. Use `homeboy agent-task recover <attempt> --publish-partial` to publish it manually. This preserves the recorded form, quotes its remaining scope in a draft PR, and comments the PR and that scope on the source GitHub issue. Status and batch summaries report `succeeded_partial`. The source issue tracks what is left, so the PR references it and never closes it, even when the task contains a closing directive. `--preflight` validates without publishing or commenting. Both publication
routes record their receipts only after the candidate and PR dossier pass
validation and the body has rendered.

If a provider stops before completing and leaves a candidate, Cook starts the
next attempt from that partial work, even if all deterministic gates pass. The
next attempt must complete the original task and address any gate failures; it
is not limited to the files named by the gates. A completed provider attempt
returns to normal gate handling. If no provider completes before the attempt
budget runs out, Cook keeps the candidate for review and recovery without
publishing it, even with `--publish-incomplete-draft`.

When a remediation builds on an earlier Cook candidate, publication follows the recorded candidate lineage. The first contributing attempt with a valid review form supplies the default PR title and commit subject; the Summary, What changed, and Delivery sections include later remediation contributions. A later explicit delivery verdict replaces an earlier verdict for the same item. Completion and verification still come from the final attempt, and explicit operator titles and commit messages still take precedence.

Once deterministic gates pass, a missing or failed review form never blocks publication: Cook opens a draft PR with deterministic task, diff-stat and gate evidence plus the review failure reason.

Cook completion, status and terminal notifications identify the commit observed on the remote after push and the pinned target used for verification: `published <sha> · verified against <branch>@<sha>`. If the target moved before publication, the line also reports the observed target tip and whether Cook re-verified, or the recorded base drift. The `published_revision` JSON object retains the full SHAs; a candidate ref alone is not evidence of publication.

`agent-task cook --publish-incomplete-draft` publishes a non-empty, gate-green
candidate as a draft when the agent reports the task incomplete. The draft
quotes the agent's reason and references the task issue without closing it.
Cook still exits nonzero, even when the draft is published.

The flag also preserves a non-empty candidate when the attempt budget is
exhausted. In that case, Cook selects the most recent
non-empty candidate from a completed provider attempt that ran and failed a
deterministic gate, ignoring later empty diffs or failures without a candidate.
Without such a candidate, nothing is published. The draft links to the task
URL (source refs). Its body names the source attempt, later attempt outcomes,
and the failed gates, includes the last 40 lines of gate output, and records
the review form's `incomplete_reason`. No failed gate is accepted.

Automatic incomplete publication can open a new draft or update a PR that
this Cook opened, including one opened by an earlier attempt. If the Cook
continues someone else's PR, it leaves the branch, body, and draft state
unchanged and keeps the candidate for recovery. The stop reason names the PR
and the command for deliberate publication: `homeboy agent-task recover
<attempt> --publish-partial` for a green incomplete candidate, or `homeboy
agent-task recover <attempt> --regate` to re-verify a gate-failed candidate
before publishing. Verified complete candidates and explicit operator
publication are unaffected. The flag defaults to off; `--no-finalize`
suppresses publication.

### Cook feedback

Use `homeboy agent-task steer <cook-id> --message 'Also update the migration guide'`
while a Cook is in flight. Use `--message @notes.md` to read a file or
`--message -` to read stdin. Before provider start the message is appended to
the prompt without replacing the attempt or moving it in the queue. A running
Pi session accepts the message at a turn boundary. If live input is unavailable
or the attempt has finished while the Cook is still open, `steer` queues the
message through the Cook feedback ledger. Terminal Cooks reject `steer` and
suggest a follow-up command. Use `--json` for the receipt; status, diagnose,
and review evidence show the author, timestamp, state, mode, and SHA-256.

`cook-feedback` records a finding without waiting for Lab or recovery. Resubmit
identical text with the same author, source and candidate selection to retrieve
the existing record (`created: false`).

A pending finding blocks publication of a candidate that no attempt built with
it. When the latest candidate already satisfies the finding, retire it with
`cook-feedback <cook-id> --resolve <feedback-id> --candidate <sha>`, then run
`recover` to publish. Homeboy refuses any commit other than the latest
candidate, and the ledger keeps the finding and who resolved it.

Use `cook-feedback <cook-id> --verify '<command>'` or `--verify-file <path>`
to replace the public gates, with or without a finding. Homeboy validates the
replacement before queuing it. Review evidence shows the old and new commands,
the amendment time, and a redacted one-line reason of at most 240 characters.
The full finding stays in the feedback ledger. With no finding, the feedback worker
re-gates a retained candidate blocked by its gates without starting a new
provider attempt. With a finding, the rework uses the amended gates.

An in-flight attempt can pick up the finding at dispatch. Otherwise the queued
continuation waits with backoff while another attempt owns the Cook. On a
terminal Cook, it requests a fresh feedback attempt rather than replaying the
previous attempt. For
published work, recovery checks that the PR is still open and reworks its
existing branch, preserving the issue context, destination and publication
recipe. Submitted CI and review findings start an operator-feedback rework,
not a replay of the previous attempt's gate-repair baseline. A feedback attempt
that fails before provider execution can still be replaced in the same budget
slot. Normal gates and publication apply. A queued
receipt confirms storage, not that GitHub accepted the rework or that another
attempt has started. If admission is refused, the successor finishes without
consuming the finding, or the 24-hour delivery window expires, the finding
becomes `stale` with a reason. The continuation job fails and its work intent
records the error. `agent-task status` and `agent-task diagnose <cook>` show
that refusal.

If the attempt consumes the finding but ends without publishing, the finding
returns to `pending` and still names that attempt. Status shows it as
undelivered with the attempt's diagnostic. This does not start another
attempt by itself: the next attempt can pick it up, or `recover` can act on
it. If recovery publishes the candidate that already carried the finding,
publication consumes it again.

When a promotion's gates fail, Cook converts the promotion report and the
original `AgentTaskRequest` into a provider-neutral feedback decision
(`homeboy/agent-task-cook-feedback-report/v1`) and runs the retry itself. Red
gates with remaining budget produce `status: "retry_requested"` and a complete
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

### Failure classifications

The deterministic smoke and existing provider path expose these failure classes:

| Case | Diagnostic/classification |
| --- | --- |
| no-op or empty patch | `agent_task.fixture_empty_patch` plus promotion rejecting `promotion refuses an empty patch artifact` |
| provider timeout | `agent_task.provider_timeout`, `failure_classification: "timeout"` |
| missing secrets/preflight | `agent_task.secret_env_missing`, `failure_classification: "invalid_input"` |
| empty runtime bundle | `agent_task.fixture_empty_runtime_bundle` |
| stale/non-terminal status | `status` annotates running records with `metadata.stale_running` and `metadata.stale_running_reason` |

#### Diagnose derives its next actions from the classification

`agent-task diagnose` computes a root cause, a causal chain, the recorded
failure classification, and the declared artifacts that were not produced. It
publishes the actionable fields (`run`, `refs`, `next_actions`, `artifacts`,
`evidence`) on the command-result envelope. `data.next_commands` is the
command-only projection.

When the agent ended the Cook with a verified no-change verdict, the summary and
root cause are the stop reason `agent-task status` reports, and
`next_action.description` is the agent's declared next action. A provider's
completion message is never a root cause.

For a run, `diagnose` shows a plain-text summary, a short causal chain when
available, and runnable `Next:` commands when stdout is a terminal. Use
`--human` to request that report when piping or redirecting stdout. The default
for non-terminal stdout is JSON; `diagnose --json` forces JSON on a terminal,
and `--output ./diagnosis.json` keeps JSON on stdout and writes it to the file.

Diagnosis classifies failures from recorded evidence and never reruns gates.
`gates` lists each failed gate once, rejecting gate first, with its label,
reason, exit code, last error line (`error_line`), bounded output tail, artifact
ref and full command, even when the runner is unavailable. It is the only field
carrying the gate command; `failure` and the prose fields name the gate by its
label. A gate whose command spans several lines is labelled `gate-N#N`, never
by its program. For a gate failure the human summary is one headline, one line
per failed gate (label, exit code, last error line), then the next command:

```
Cook <id>: candidate_recoverable (gate failed)
  gate-1#1  exit 128  fatal: ambiguous argument 'origin/trunk...HEAD': unknown revision
Next: homeboy agent-task recover <id> --regate
```
 Replay admission has an
independent 500 ms budget; a timeout does not suppress the rest of the diagnosis.

When the recorded failure is an unresolvable base, a merged or closed pull
request, a visible gate that cannot produce a reviewer-safe command, or another
Cook already owning the work, `recovery_step.kind` is `not_recoverable`. Its
`reason` explains what blocked the Cook, and its `operator_step` points to
correcting the base, handling the pull request, changing the gate, or following
the owning Cook instead of replaying the same inputs with `recover`.

A `dependency_hydration_failed` Cook has `recovery_step.kind`
`dependency_hydration_failed`. Its `reason` names the failing install stage,
the component (provider), the manifest directory and the cwd. Diagnose's next
actions are `reproduce` (`cd <cwd> && <argv>`, to run the install where it
failed) and `rerun` (`homeboy --skip-deps-hydration agent-task cook
<ORIGINAL-COOK-ARGS>`, a fresh Cook that skips dependency hydration). A retry
replays the recorded hydration policy, so it would run the same install again.
When the failed install ran as Lab gate setup, status and diagnose also show
`dependency_setup`, read from the gate receipt that keeps the install's full
output: the failing package(s), its error line, an output tail, and the
receipt's artifact URI. Diagnose prints `runs artifact get-handle <uri>` for the
full log. The stop reason's `last output` prefers a line an error marker opens
over a closing summary such as `Failed with errors`. The Lab workspace the
install ran in (its `cwd`) is retained under the preserve-on-failure TTL so
`reproduce` can run there; `homeboy runner workspace prune <runner> --apply
--min-age-hours 0` reclaims it early.

A Lab handoff refusal names the check (`refused_by`) and the reason it
refused. The refusal details distinguish the selected placement from any
verified effective placement and include the runner state observed by the
check. Unobserved fields are `null`. A controller-owned Cook stops immediately
on a permanent refusal; a transient refusal can wait, but an exhausted
admission wait does not trigger another automatic transport attempt. For a
recorded `runner.lab_unavailable`
without a concrete cause, diagnose reports `root_cause_unknown` and explains
what evidence was missing instead of treating the refusal itself as the cause.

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

## Contracts

### Provider contracts

`agent-task providers` returns `capability_contract` with Homeboy-owned schema ids
for executor provider manifests, requests, and outcomes. Extensions should read
that metadata, or import the matching `homeboy::agents::agent_task_provider`
constants, instead of copying schema strings into downstream code. Provider
manifests may omit `schema`, `request_schema`, and `outcome_schema`; Homeboy
defaults them to the current core contract ids.

`agent-task contract --format=json` returns `homeboy/agent-task-core-contract/v1`,
the machine-readable Homeboy-owned contract export for downstream integrations.
It includes schema ids, provider capability metadata, status/failure enum values,
and default redaction policy metadata without naming or depending on any specific
executor provider.

`agent-task contract --format=json` includes `agent_runtime_handshake`, the
Homeboy-owned extension-facing protocol registry for runtime capability
manifests, readiness checks, resolved execution contracts, materialization plans,
secret env plans, and result/artifact declarations. The registry is generic by
design: extensions provide runtime-specific declarations and results, while
Homeboy owns schema ids, required wire fields, redaction boundaries, and resolved
handoff vocabulary. See
[`docs/architecture/agent-runtime-contract-handshake.md`](../architecture/agent-runtime-contract-handshake.md).

### Internal bridge

`agent-task tool` is a hidden provider-runtime bridge. It remains parseable for
runtime adapters that dispatch tool requests through Homeboy, but it is omitted
from `homeboy agent-task --help` and the visible command surface because it is
not an operator-facing workflow.

### Component contracts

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

### Provider runtime manifests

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

### Fixture backend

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

### Deterministic smoke gate

The no-secret fixture plan at
`tests/fixtures/agent_task_smoke_plan.json` exercises the operator path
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

The smoke check passes when:

- `run-plan` exits successfully and writes the aggregate lifecycle record under the recorded run id.
- `status` shows `state: "succeeded"` and `logs` show the fixture cell.
- `artifacts` lists a patch artifact, an agent result artifact, and a transcript evidence ref.
- `review` returns a `homeboy/agent-task-review/v1` envelope with `transport.chat_state_required: false`, aggregate reconciliation, and promotion candidates.

### Independent Acceptance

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

### `finalize-pr`

`finalize-pr` is the core-owned publication boundary for external runtimes. Its
`homeboy/agent-task-pr-finalization/v1` report includes `status`, `pr_action`,
`pr_number`, and `pr_url`, plus the following structured contracts:

- `publication_intent`: `homeboy/agent-task-publication-intent/v1`, describing
  the requested review publication target, source refs, artifact refs, changed
  files, and Homeboy proof.
- `publication_proof`: `homeboy/agent-task-publication-proof/v1`, describing the
  adapter action/ref that satisfied the intent.
- `finalization_outcome`: `homeboy/agent-task-pr-finalization-outcome/v1`, tying
  the terminal finalization status to publication status/action, branch refs, PR
  refs, changed files, and commit/push/publish booleans.

Cook attempt records keep one `proof` with gate evidence in `proof.gates`.
Command output still includes the proof under both publication fields and
renders `normalized_gate_results` from `proof.gates` when gates are present.

Extensions and lab runners should delegate PR creation/update and proof assembly
to this command instead of recreating GitHub publication logic locally.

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
