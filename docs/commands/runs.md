# Runs Command

Inspect and maintain persisted observation-store runs and artifacts.

## Operator interventions

`homeboy runs interventions [--since 24h] [--limit 100]` reads durable operator
mutation events, newest first (maximum 1000). Each entry includes an RFC 3339
time, actor, canonical command, target, and optional reason. An untouched store
returns `[]` without creating a database.

Pass `--reason <text>` to cancel, recover (including `--regate`), reconcile,
workflow cancel/re-admission, or runner connect/disconnect/restart/doctor repair.
The actor is `HOMEBOY_ACTOR`, falling back to `$USER@hostname`. No-ops and
validation failures do not produce events; automatic reconciliation and daemon
recovery never call the operator audit primitive. Host actions outside Homeboy
are not observable. Workflow events target the instance id; runner events target `runner:<id>`.

## Friction

`homeboy runs friction --last 7d` ranks refusal codes, immediate same-command
reruns within caller sessions, highest-intervention Cooks, and gate-green but
unpublished candidates. `--last N` selects recent invocations (maximum 1000);
duration windows are also capped at 1000 and report `truncated` when bounded.
`--component` selects invocations targeting Cooks in that component.

The best-effort ledger stores terminal `cli-invocation` rows in the existing run
store, with normal terminal-run retention. It records subcommand names, exit and
structured error codes/fields, elapsed milliseconds, build version, bounded caller
session identity, and an explicitly named run/Cook id—not argv or error messages.
Store-free startup probes/help fast paths are excluded. Recording failures do not affect command output or exit status.

Cook intervention counts cover commands after submission within the selected
ledger window. Submission-to-PR timing uses the existing successful `publish`
span and is null when that evidence is unavailable. Delivery facts, rather than
inferred command success, determine stranded green candidates. Version-comparison
notifications remain on `runs hotspots`; friction leaves that comparator/outbox
integration separate rather than duplicating notification behavior.

## Synopsis

```bash
homeboy runs list [--runner <runner-id>] [--kind bench|rig|trace|agent-task] [--component <id>] [--rig <id>] [--scenario <id>] [--status <status>] [--limit 20] [--include-active-runner-jobs]
homeboy runs distribution --field <metadata.path> [--kind bench] [--component <id>] [--rig <id>] [--scenario <id>] [--status <status>] [--limit 20]
homeboy runs latest-run [--kind bench|rig|trace|agent-task] [--component <id>] [--rig <id>] [--status <status>]
homeboy runs find <query> [--limit 20] [--runner <runner-id>] [--json]
homeboy runs compare [--kind bench] [--component <id>] [--rig <id>] [--scenario <id>] [--metric <name>] [--limit 20] [--format table|json]
homeboy runs compare --kind bench --from-run <run-id> --to-run <run-id> [--metric <name>]
homeboy runs compare --kind fuzz --from-run <run-id> --to-run <run-id>
homeboy runs friction [--last <duration|N>] [--component <id>]
homeboy runs hotspots <run-id>... [--limit <count>]
homeboy runs hotspots --coverage <run-id>... [--limit <count>]
homeboy runs hotspots --baseline-run <run-id> --candidate-run <run-id> [--limit <count>]
homeboy runs logs <run-id> [--from-start | --cursor <cursor>] [--include-heartbeats]
homeboy runs show <run-id> [--human | --format json | --json]
homeboy runs profile [--since 24h] [--workflow <id>] [--component <id>] [--limit 30]
homeboy runs evidence <run-id> [--proof|--dossier] [--full] [--kind <kind>] [--task <task-id>] [--failure-only] [--format json|--json] [-q <jsonpath>...]
homeboy runs artifacts <run-id> [--runner <runner-id>] [--pull] [--pull-dir <dir>] [--limit <count>] [--offset <count>] [--full]
homeboy runs refs [--kind bench] [--component <id>] [--rig <id>] [--status <status>] [--since 24h] [--artifact-kind <kind>] [--aggregate-artifact-kind <kind>]
homeboy runs artifact attach <run-id> --runner <runner-id> --path <runner-path> --name <artifact-name>
homeboy runs artifact register --kind <kind> --path <file-or-directory> [--schema <format-id>]
homeboy runs artifact get <run-id> <artifact-id-or-name> [--runner <runner-id>] [--to <path>]
homeboy runs artifact get <homeboy://run/<run-id>/artifact/<artifact-id>> [--to <path>]
homeboy runs artifact list <run-or-cook-id> [--human]
homeboy runs artifact show <run-id> <artifact-id-or-name> [--tail N | --grep PATTERN]
homeboy runs artifact get-handle <opaque-handle-or-artifact-uri> [--to <path>]
homeboy runs artifact preview-handle <opaque-handle> [--port <port>]
homeboy runs artifact postprocess [OPTIONS] <PLAN>
homeboy runs artifact cleanup-downloads [--runner <runner-id>] [--run-id <run-id>] [--apply]
homeboy runs artifact cleanup-persisted [--older-than-days <days>] [--run-id <run-id>] [--apply]
homeboy runs findings <run-id> [--tool <tool>] [--file <path>] [--fingerprint <fingerprint>] [--limit 100]
homeboy runs export --run <run-id> --output <dir>
homeboy runs export --since <duration> --output <dir>
homeboy runs import <dir>
homeboy runs resources [--actionable] [--cleanup-plan] [--apply --cleanup-root <dir>]
homeboy runs resources --release-lock <rig-id> [--force]
homeboy runs import --from-gh-actions --component <id> --repo <owner/repo> --workflow <workflow.yml> --artifact-glob <glob>
homeboy runs import --from-gh-actions --component <id> --repo <owner/repo> --run-id <gh-run-id> --artifact-glob <glob>
homeboy runs report failure-digest --output-dir <dir> --results <json>
```

## Description

`homeboy runs` is the inspection and maintenance surface for Homeboy's local observation store. Producers such as `bench`, `rig`, and `trace` write run and artifact records; this command lets humans and agents inspect that evidence without opening SQLite directly, export/import portable bundles, render typed report projections, and run explicit cleanup or reconciliation tasks.

### CPU and Cook usage

`runs show` adds the CPU measured for each workflow step to Homeboy's own
exclusive CPU. `runs profile` aggregates the same exclusive phase figures
across runs. Totals cover all measured phases even when the row limit hides
some of them. The profile reports how many runs had CPU data and how many of
those included estimates.

Steps and runner jobs prefer their own cgroup measurements, which include
CPU used by descendants that detach. Without a cgroup, step wrapper and
runner process-tree estimates remain labelled. Homeboy's own measurements
use thread CPU; waiting for a workload does not charge that workload to the
waiter. Model and tool timing projected from provider metadata is wall time
only.

Old `rusage` spans are kept in storage and still contribute wall time, but
are excluded from CPU reports because their child usage cannot be attributed
reliably. With no usable CPU measurement, the total is unrecorded, not zero.

`runs show` groups recorded Cook usage into setup, agent, verify, finalize,
and other. A workflow instance includes the usage of the Cooks it launched.
For admitted Cooks, `runs profile` and `runs hotspots` show `cook.startup.*`
phases on the run linked to the controller step, even if startup fails.
Lab source-copy steps appear as `stage.lab.source_materialization.*`, including
failed steps. Profile wall time and hotspot self time do not count a child
step again in its enclosing Lab source-copy span.
Workspace provisioning here covers destination preparation before execution;
deferred worktree creation remains part of the attempt's `cook.execution`.
For each attempt, the `other` breakdown (`resources.cooks[].attempts[].other_spans`
in JSON) shows the union of the top five unclassified span IDs by wall time
and the top five by CPU. Repeated IDs are grouped within an attempt. Wall time
is exclusive: intervals already owned by known work or another span ID are
not counted again. Cook breakdowns are drill-downs, not additional CPU to
add to a workflow total. For large workflows, use
`runs show <run-id> --output <path>` to save the full report.

### Finding runs by handle

`homeboy runs find <query>` resolves the handle you already hold to persisted
runs, so you never need to grep artifact or workspace trees for it. The query
can be:

- a task or PR URL (`https://github.com/<owner>/<repo>/pull/<n>`, or `/issues/<n>`),
  `<owner>/<repo>#<n>`, `<repo>#<n>`, or a bare PR/issue number;
- a commit SHA prefix of at least four hex characters, matched against the
  recorded base, head (candidate), and published SHAs and the run's `git_sha`;
- a branch name, its worktree slug, or a `<repo>@<branch-slug>` worktree handle;
- a fragment of a run, agent-task, Cook, plan, workflow, or runner job id.

Matching reads only the observation store's run records, newest first, and
stops after `--limit` matches (default 20, at most 200) or after scanning the
newest 5,000 rows. Each match reports `id`, `kind`, `status`, `repo`,
`task_url`, `head_sha`, `placement`, `created_at`, which readings of the query
it `matched_by`, and the follow-up `commands.show` / `commands.artifacts`.
`truncated: true` means more runs matched than the limit returned;
`search.complete: false` means the row limit stopped the scan, so a miss is not
proof of absence.

`--runner <runner-id>` asks a connected runner daemon to run the same resolver
over its own run index (`GET /runs/find`); its matches carry
`placement: runner:<runner-id>` and runner-scoped follow-up commands. `--json`
prints the full envelope instead of the compact summary.

### Writer contention diagnostics

For Linux runner jobs with resource evidence, `runs show <run-id>` lists
`resources.runner_jobs` in descending order of storage bytes written, including
CPU time, peak RSS, and peak process count where available. Use
`runs hotspots --kind runner_execution` to rank jobs across runner exec runs in
`phase_hotspots.runner_jobs_by_bytes_written`. Process-tree peaks are sampled;
cgroup counters are preferred when available.

`runs hotspots` includes `store_write_health`: the latest 256 slow writers
(holding a transaction for at least one second) and exhausted writer admissions.
Records name the operation and PID, completion time, duration or waited
milliseconds, and, for holders, changed rows and SQLite flushed bytes. They are
store-wide, not filtered by the selected run cohort. The bounded SQLite sidecar
`<store>.write-health` is separate from the observation writer lock, so a losing
writer can persist its diagnostic even while that lock is held. Recording is
best-effort and never changes the outcome of the original write.

Terminal retention deletes runs and their child rows in short transactions and
reclaims at most 32 free pages per pass on incremental auto-vacuum stores. It
also externalizes up to 32 oversized terminal legacy metadata rows per pass
with deletions, with payload IO outside the writer transaction. Active rows
are untouched by retention. Older stores that do not reclaim free pages can be
converted with
[`cleanup compact-store`](cleanup.md#homeboy-cleanup-compact-store).

The `persisted-run-artifacts` category in aggregate and automatic retention,
and the operator command `runs artifact cleanup-persisted` without narrowing
filters, collect content-addressed blobs in `artifacts/metadata-payloads`
after their references are gone. It keeps blobs referenced by any surviving run
or control-plane action terminal record, including transitive references, and
shares a lock with payload writers. Running only the `terminal-runs` category
deletes the rows, not those shared blobs; run the `persisted-run-artifacts`
category to collect them.

### Durable logs

`homeboy runs logs <run-id>` returns the latest page of retained events for a run or Cook. Routine runner and gate heartbeats are hidden unless you pass `--include-heartbeats`; runner phase changes are still shown. To read from the oldest retained event, pass `--from-start`, then pass the returned `next_cursor` to `--cursor` while `has_more` is true, keeping the same heartbeat option. Retention is bounded: early controller events such as staging transitions are preserved separately from recent events, but payloads already pruned from older runs cannot be recovered.

### Failure digest

`homeboy runs report failure-digest --output-dir <dir> --results <json>` renders a Markdown failure digest from Homeboy command output JSON files and prints it directly.

`homeboy runs artifacts` and `homeboy runs evidence` also accept durable agent-task mission and attempt IDs. Mission IDs select the current Cook candidate using the lifecycle resolver. These reads use lifecycle-owned artifacts and evidence (not observation-store copies), preserve the Cook payload schemas, and include `source: "agent_task_lifecycle"`. Use `artifacts --show <artifact-id> [--tail <lines>]` for artifact contents; `evidence --kind <kind>`, `--task <task-id>`, and `--failure-only` select Cook evidence. `--full` disables the bounded collection preview. Non-agent-task run projections are unchanged.

`homeboy runs list` reads only the local observation store by default. Pass `--include-active-runner-jobs` to also append active jobs from connected runner daemons, which may inspect runner sessions. `homeboy runs list --runner <runner-id>` queries a connected runner daemon instead of the local observation store, preserving the normal `runs.list` JSON payload while returning evidence from the runner machine. For benchmark records, `--scenario <id>` filters to runs whose stored metadata includes that scenario.

Use `homeboy runs list --running` for in-flight observation runs, `homeboy runs list --kind agent-task` for durable cooks and attempts, and `homeboy runner status` for runner-resident work.

The JSON output includes stable run fields: run id, kind, status, timestamps, component id, rig id, git SHA, command, cwd, metadata, and artifact records where relevant.

Workflow instance ids (`wf-…`) are a controller-local run kind: `runs show <wf-id>` returns JSON read from the durable job store (it never starts or waits on the daemon). Add `--human` for the instance status, iteration, and one line per step with its status, elapsed time when known, and any active child run or job ids. Fanout lines also count settled items out of the total, with separate done and failed counts. Large `inputs` or `inputs.previous` values (over 8 KiB of compact JSON) are replaced with a byte count, pointer and `-q` command for retrieving the original value; for example, `homeboy runs show <wf-id> -q '$.inputs.previous'`. `runs watch <wf-id>` streams step progress to stderr and follows chain successors. Watch honors `--interval`, `--timeout` (default `5m`), and `--forever`; workflow notifications via `--notify` are not supported. `runs list --kind workflow` returns the daemon's workflow instances; observation/Cook discovery filters are rejected. Use `workflow list` for registered definitions and daemon cadences, and keep mutations under `workflow`.

For cook-batch instances, `runs show <wf-cook-batch-id>` and `agent-task status <wf-cook-batch-id>` include `counts` by phase and one `children` row per declared issue. Rows include `phase`, `elapsed_ms` (null when unavailable), PR URL, recorded merged state (null when unknown), and recovery/diagnose commands. A declared child without a durable Cook record is `pending_admission`, including when addressed directly with `agent-task status <child-id>`. Workflow chain successors are retained as `workflow_children`. `runs watch <batch-id>` streams changed counts and child phases until `all-terminal=true`, using the same timeout controls as other workflows.

For observation runs, `homeboy runs show <run-id>` provides a bounded, action-first human summary: terminal status, failure digest, recorded recovery commands, run identity, key case artifacts, and up to eight primary artifact locators with concise `homeboy runs artifact get <run-id> <artifact-id>` commands. Its default command-result data is bounded too: it retains phase/state, root cause, the authoritative runner terminal projection, legal recovery, artifact refs, and explicit detail refs instead of embedding handoff, event, source-snapshot, transcript, or runtime payloads. Cleanup-inventory artifacts are omitted whenever primary evidence exists, and every omission is declared with the `runs artifacts` command for the complete inventory. The summary always ends with explicit refs for the full run JSON, failure/evidence detail, and full artifacts. This makes failures and their recovery path visible without spelunking temp directories while preserving all persisted evidence behind explicit detail commands. Coverage rendering is schema-blind and only uses generic metadata fields such as `coverage_summary`, `coverage_gaps`, `surface_count`, `operation_count`, `exercised_count`, `skipped_count`, `failed_count`, `declared_count`, `executable_count`, `proven_count`, `skipped_reason_counts`, and `skipped_reasons`; key case artifact detection uses generic artifact id/kind/name markers such as `key_case`, `fuzz_case`, `failing_case`, `case_artifact`, and `repro_case`. Pass `--format json` (or the equivalent legacy `--json`) for the full structured payload on stdout; it is also always written to `--output <file>`.

`homeboy runs evidence <run-id> --dossier` aggregates the existing read-only run inspection surfaces into one actionable report. It includes status and stale/failure category, failure/gate data when recorded, run/job/handoff/result refs when present in generic metadata, redacted environment provenance counts, artifact/evidence refs with reviewer-visible versus operator-local hints, inspection commands, and repair/next commands only when existing data supports them. The command reads the observation store and artifact registry; it does not mutate runs, artifacts, or external systems. Pass `--format json` (or the equivalent legacy `--json`) for the full structured payload.

`runs show`, `runs evidence <id> --proof`, and `runs evidence <id> --dossier` share the canonical presentation vocabulary (`--format {auto,json,markdown,text}` and `--detail {summary,full}`). `--format json` and the legacy `--json` bool are exactly equivalent; either alone is enough and passing both agrees. `--detail` is accepted for symmetry with the rest of the CLI: these commands render their documented default at both levels, so the compact human summary stays the default and the full payload stays behind `--format json`.

`homeboy runs evidence <run-id> --proof` projects compact verdict, gate-failure, and declared proof/scorecard signals. `--proof` and `--dossier` are mutually exclusive and retain their distinct JSON schemas and human summaries. Without either flag, evidence keeps its bounded report by default and its complete registry report with `--full`.

For full-coverage claims, prefer persisted evidence that distinguishes declared, executable, and proven states. A declared surface/workload is inventory, an executable surface/workload has a runnable command or manifest path, and a proven surface/workload has a persisted run plus reviewer-visible coverage/case artifacts or fetch commands. `runs show`, `runs artifacts`, and `runs evidence` surface those cues generically; missing proven counts or missing artifacts should be treated as incomplete proof.

`homeboy runs refs` emits a compact machine-readable ref index for matching runs. It is intended for matrix orchestration scripts and agents that need stable run refs and aggregate artifact refs without scraping human stdout. The output includes `homeboy://run/<id>` refs, `homeboy://run/<id>/artifact/<artifact-id>` refs, evidence/artifact follow-up commands, and detected aggregate artifact refs. Aggregate detection is schema-blind by default (`aggregate` in artifact id/kind/path); pass `--aggregate-artifact-kind <kind>` to mark additional artifact kinds as aggregate outputs.

```bash
homeboy --output json runs refs --kind bench --component studio --rig studio-bfb --since 24h
homeboy --output json runs refs --kind trace --component gutenberg --aggregate-artifact-kind trace_summary
```

`homeboy runs evidence <run-id>` emits a byte- and cardinality-bounded operator projection: run status, failure summary, selected `failure.diagnostic`, its exact continuation, artifact totals, and returned/omitted counts. The complete pretty-serialized `homeboy/command-result/v3` envelope is capped at 16,384 bytes for both stdout and `--output`; when necessary, optional artifact rows and guidance are omitted deterministically while schema, status, counts, and the selected diagnostic handle remain available. Standard bounded run IDs remain exact in `run_id`, `complete_command`, and `full_report_command`; an abnormal persisted ID that exceeds the public budget causes those optional locator fields to be omitted rather than truncated. Each returned artifact carries a stable opaque `ah_...` handle derived from durable ownership identity; `homeboy runs artifact get-handle <opaque-handle>` resolves file artifacts and `homeboy runs artifact preview-handle <opaque-handle>` safely serves directory artifacts without a run id, ordinal, name token, or shell interpolation. The selected diagnostic is first in the bounded artifact list; strings are deterministically shortened with an omitted-byte marker. The output is explicitly versioned as `homeboy/runs-evidence-summary/v1` under the `evidence_summary` variant. Consumers that require the established lossless `evidence` variant must use `--full`; this preserves the prior report schema unchanged. Use `runs artifacts <run-id>` for the full artifact inventory, or `-q/--field` with JSONPath selectors such as `-q '$.failure.diagnostic'` for a narrow machine-readable projection. Lab sibling artifacts sharing the runner job are included in both views. Local operator files are represented as non-reviewer-visible handles with a fetch command instead of absolute machine paths. Directory diagnostics continue with `runs artifact preview-handle`, and URL diagnostics continue with their validated URL. Lab-specific publication or mirroring policy belongs in runner/extension enrichment, not in the generic evidence serializer.

### Evidence manifest

Every `runs evidence` report carries an `evidence_manifest`: the run's
interpretation contract (`homeboy/evidence-manifest/v1`). It answers *what does
this evidence mean* and *what is blocking* in one place, so an orchestrator does
not have to re-derive that from status strings, gate failures, and artifact
addresses.

`evidence_manifest.source` says where the interpretation came from and is stamped
by Homeboy, not by the producer:

| `source` | Meaning |
| --- | --- |
| `run_metadata` | A producer attached a manifest at `metadata.evidence_manifest`. |
| `artifact` | A producer attached a manifest as an artifact of kind `evidence_manifest`. |
| `derived` | No producer attached one; Homeboy composed it from the run record. |

An attached manifest always wins and is surfaced verbatim — Homeboy never
overwrites a producer's judgement. A manifest that fails to parse or fails
contract validation is reported in `evidence_manifest_errors` and a derived
manifest is used instead, so a producer bug is visible rather than silent.

A derived manifest is a mechanical reading, not a judgement. Treat it as such:
gate it on `source == "derived"` if a decision needs an independent assertion.
It maps run status to `status.state` conservatively — a status label Homeboy does
not own becomes `unknown` rather than a guess, and a run recorded as passing that
also recorded a critical blocker is reported as `blocked`. `interpretation.confidence`
grades reviewability: `low` for a non-terminal run or one with no artifacts,
`medium` when every artifact is operator-local, `high` when at least one
reviewer-visible evidence link exists.

Producers can validate a candidate manifest before attaching it:

```bash
homeboy extension contract show evidence-manifest
homeboy extension contract validate homeboy/evidence-manifest/v1 --file manifest.json
```

When a run passed but `runs evidence` has zero artifacts, the command completed
but did not produce reviewable evidence. Preserve the run id and output directory,
then promote or attach artifacts through the command-specific surface when it is
available. See
[Artifact loop for runner and matrix workflows](../operations/artifact-loop-runner-matrix.md)
for generic runner, static HTML, and matrix examples.

`homeboy runs artifacts <run-id> --pull` retrieves every retrievable artifact's bytes for a run to the operator-local artifact root in one pass, so a completed run is self-contained instead of pointing only at runner-resident paths or non-resolving tunnel URLs. The retrieval is best-effort and per-artifact: the listing still prints, and the JSON output gains a `pull` summary where each artifact reports `already_local` (file/directory already on the controller), `pulled` (bytes copied from a runner/remote store), `skipped` (metadata-only or non-file artifacts), or `failed` (with the error message) — so it is clear exactly which diagnostics are unreachable and why. Pass `--pull-dir <dir>` to write pulled bytes into a chosen directory instead of the default run-scoped path under the artifact root. `--pull` operates on the local mirrored observation store and is mutually exclusive with `--runner`.

`homeboy runs artifact get` accepts storage IDs, producer artifact IDs, and unique
artifact names through the same resolver. `--to <path>` (also `-o`)
selects the destination file. Without it, the file goes under Homeboy's download
cache (`<artifact-root>/runner/<runner-id>/<run-id>`, with `controller` for local
and public artifacts), not in the current directory. These operator pulls are
retained by `cleanup-downloads`. JSON reports the absolute `output_path`.
The same destination flags apply to `get-handle`. Both `get` and `get-handle`
also accept the `homeboy://run/<run-id>/artifact/<artifact-id>` URI that failure
messages print as their diagnostic; the artifact must belong to the run the URI
names.
`--output <file>` is reserved for the global structured JSON result, not artifact
bytes; replace the former artifact `--output` spelling with `--to` or `-o`.
Both files can be requested together, but an explicit artifact destination must
be different from the JSON output path. For example:
`homeboy runs artifact get-handle <handle> -o ./artifact.txt --output ./result.json`.

`homeboy runs artifact list <run-or-cook-id>` lists artifacts recorded in the local
observation store. A Cook ID includes its indexed attempts. The JSON envelope
lists each artifact's owning run, ID, handle, kind, recorded step or gate, size,
and a copyable `show_command`. Pass `--human` for a table. Failed workflow
`exec` steps retain separate redacted stdout and stderr artifacts (up to 1 MiB
per stream). Visible Cook gates retain both streams in the existing redacted
gate log (up to 1 MiB combined). Logs from gates stopped at a wall-clock or
no-progress limit preserve the start of each stream as well as its tail, with a
marker where output was omitted. Failure diagnostics reference these artifacts,
and the artifact metadata records whether output was truncated.

`homeboy runs artifact show <run-id> <artifact-id-or-name>` prints a UTF-8 text
excerpt directly to stdout without saving a download. It prints the last 40
lines by default. Use `--tail N` for up to 200 lines, or `--grep PATTERN` for
up to 200 case-sensitive literal matches, in source order. It rejects inputs
over 1 MiB and shortens output lines to 300 characters.

`homeboy runs artifacts <run-id> --runner <runner-id>` queries a connected runner daemon for the run's artifact records from the controller machine. `homeboy runs artifact get <run-id> <artifact-id> --runner <runner-id>` pulls selected runner-side artifact bytes through that connection into a named local file, or into `--to` when provided, and reports the runner id plus source content path in JSON output. The Lab-oriented wrapper form `homeboy --runner <runner-id> runs artifact get <run-id> <artifact-id>` is accepted for the same fetch path. Use these commands when a controller-side agent has a run id and artifact id but should not SSH into the runner or know runner filesystem paths.

`homeboy runs artifacts` requests a 50-record page by default and returns `page.total`, `page.offset`, and `page.next_offset`; use `--limit` and `--offset` to traverse a larger inventory. `--full` explicitly requests the exhaustive legacy listing and derived summaries. The daemon HTTP route remains mixed-version compatible: `GET /runs/<run-id>/artifacts` without pagination parameters keeps its original exhaustive response, while callers that send `limit` or `offset` receive the paginated response.

`homeboy runs artifact attach <run-id> --runner <runner-id> --path <runner-path> --name <artifact-name>` copies an existing runner-side file into the local persisted artifact store and records it against an existing run. The runner path must be absolute and under the runner's configured `workspace_root`, `policy.workspace_roots`, or `HOMEBOY_ARTIFACT_ROOT` output root. Use this for post-run evidence files that already exist on the runner; it does not promote runner exec output or infer changed files.

`homeboy runs artifact cleanup-downloads` plans cleanup for local runner artifact downloads under Homeboy's artifact root (`<artifact-root>/runner`). By default it is a dry run; pass `--apply` to remove the planned cache directories. Removal is per `<runner-id>/<run-id>` cache directory, never whole-root, and a cache is reclaimable only when its *newest* byte is at least 24 hours old and no non-terminal run claims it. That floor is fixed and deliberately not exposed as a flag: this cache holds bytes an operator asked for. Anything else under the root — a loose file, a symlink, an entry that is not the canonical `<runner-id>/<run-id>` shape — is reported and never removed, and an unreadable modification time or an unavailable observation store retains rather than releases. Use `--runner` and `--run-id` to narrow *which* caches are considered; they never waive the predicate. A cache directory is only reclaimable at all when the writer tagged it `internal_fetch` in its `.homeboy-download.json` marker; an operator pull, an unreadable marker, and an absent marker all retain, and each row reports which case it was in its `intent` field. This category is excluded from a bare `homeboy cleanup --apply` and requires `homeboy cleanup --include runner-downloads`. See [cleanup](cleanup.md#why-runner-downloads-is-opt-in-only).

`homeboy runs artifact cleanup-persisted` plans cleanup for persisted local run artifacts and their database records. By default it is a dry run; pass `--apply` to delete planned artifact files/directories and remove their database rows. This specialist uses the same [effective run age](cleanup.md#one-retention-policy-many-entry-points) as `homeboy cleanup --include terminal-runs`, measured from the owning run's finish time. `--older-than-days` replaces the configured age rules, and `--limit` defaults to `retention.limit`. The resolved policy is echoed as `retention` in the JSON output. No age override bypasses lifecycle or ownership protections.

In aggregate and automatic cleanup, `terminal-runs` removes run-owned artifacts
with the run; `persisted-run-artifacts` only sweeps unreferenced metadata
payloads and expired executor evidence.

Use `homeboy cleanup --include terminal-runs [--older-than-days <days>] [--limit <n>] [--apply]` for terminal observation-record retention. See [Cleanup Retention Scope](../cleanup-retention.md).

`homeboy runs artifact postprocess <PLAN>` runs a generic artifact postprocess plan over declared persisted artifact roots and emits the artifact-postprocess result contract. The plan can be a JSON file, `@file` spec, or `-` for stdin. Use `--artifact-root-id` and `--input-root-id` to select named roots from the plan, `--result <path>` to write the bare result contract, and `--run-id <id>` when a Lab invocation must persist produced artifacts as resolvable run evidence.

`homeboy runs reconcile` marks orphaned `running` observation records stale. Treat it as a mutating maintenance command, not a reader.

`homeboy runs distribution` aggregates categorical values from dot-separated JSON metadata paths. Scalar string, number, and boolean values are counted directly; arrays are flattened and counted by scalar element. The output reports inspected runs, matched/missing runs per field, total and unique value counts, value percentages, and repeated values.

`homeboy runs latest-run` selects the newest run that matches the provided filters. `latest-run` is useful when automation
starts from component/kind/status context instead of a known run id.

`homeboy runs findings` lists recorded findings for a run.

## Compare Metrics Across History

`homeboy runs compare` compares selected persisted metrics across recent observation runs. It defaults to benchmark history and the `total_elapsed_ms` metric:

```bash
homeboy runs compare --kind bench --component studio --metric total_elapsed_ms --limit 20
homeboy runs compare --kind bench --component studio --rig studio-bfb --scenario studio-agent-site-build --metric total_elapsed_ms --metric p95_ms
```

The default output is a Markdown table with run id, status, start time, git SHA, rig id, artifact count, scenario, and selected metric columns. Use `--format=json` for structured output, or pair it with global `--output <file>` to write command JSON to disk:

```bash
homeboy runs compare --kind bench --component studio --metric total_elapsed_ms --format=json --output runs-compare.json
```

Metric lookup supports top-level run metadata such as `results.total_elapsed_ms`, direct dotted paths, and benchmark scenario metrics recorded under `scenario_metrics[].metrics` or `metric_groups`.

With `--from-run <baseline-run-id> --to-run <candidate-run-id>`, `runs compare` compares two exact runs through the kind's adapter on the shared compare engine (the same engine behind `--baseline`/`--ratchet` and `homeboy workload compare --kind fuzz`). Run-to-run output is always JSON.

- `--kind bench` compares the numeric metrics recorded in two benchmark runs. It refuses runs with a different shared benchmark context (settings, scenarios, workloads, iterations, runs, concurrency) and reports both run IDs, component state, the shared context, metric deltas (every metric either run recorded, or those selected with `--metric`), missing metrics, and a Markdown table under `reports.markdown`.
- Extension-declared kinds compare persisted workload results with the candidate run’s declared metrics and findings policy. See [workload compare](workload.md).

### Version regression checks

```bash
homeboy runs hotspots --kind agent-task --baseline-version previous --candidate-version current --coverage
```

`--homeboy-version VERSION` selects one version; `--baseline-version` and
`--candidate-version` select two for comparison. All sections use the same
selected runs. Versions come from the stored run, not from individual span
recorders. `section_cohorts` reports each included section's `run_count` and
`versions` (run counts keyed by version). Metric sample counts can be lower:
for example, only published Cooks have submission-to-PR timing, and reliability
counts one selected attempt per mission.

With `--coverage`, the same cohort also supplies timeline coverage and largest
gaps. A version-scoped run can use timeline evidence from linked runs of its
own version, not from other versions. In a comparison, coverage totals and
per-gate resources include `baseline`, `candidate`, and `delta` where there is
matching evidence. Deltas are candidate minus baseline; coverage percentage
deltas are percentage points.

Phase cohorts include `comparison.verdict` (`regressed`, `clean`, or
`insufficient_samples`) and `regressions[]` with metric names, both values and
sample counts. Only `regressed` gives a non-zero comparison exit. A phase p50
or p95 must increase by both 25% and 5000 ms, with 10 samples per side.
Reliability needs 20 missions per side and flags a Homeboy infrastructure
or unclassified failure-rate increase of 5 percentage points. Any eligible metric can establish a clean comparison;
undersampled metrics are not evidence of regression. No eligible metric means
`insufficient_samples`.

Override policy with `--phase-regression-relative` (fraction),
`--phase-regression-floor-ms`, `--min-phase-samples`, `--failure-rate-increase`
(fraction), and `--min-missions`.
`current` is the running product version. `previous` chooses the highest semantic
version below the candidate with enough phase samples or missions for the selected kind
and component; non-semantic versions fall back to most recently observed.
Selection and comparison share the recent `--last` window (default 100, maximum
1000). If no baseline qualifies, the verdict is `insufficient_samples`.
The query is read-only and skips malformed rows with a status log.

Phase percentiles remain inclusive. Self time excludes the part of a linked
wait covered by child spans selected in the same cohort, including Cook
attempts linked to the child mission. That interval is excluded from enclosing
parent phases too, so it cannot reappear as controller overhead. Time before
and after the child, or not covered by selected child spans, remains attributable
to the parent. Omit `--kind` when using a version filter to compare workflow and
agent-task runs together; a child excluded by the cohort filter does not reduce
parent self time.

For a quiet daily check, save this as `regression-check.json`, replace the
transport and route with an installed transport's destination, then register
it with `homeboy workflow run regression-check.json`:

```json
{
  "schema": "homeboy/workflow/v1",
  "id": "homeboy.regression-check",
  "every": { "interval": "24h", "overlap": "skip" },
  "steps": [
    {
      "id": "compare",
      "homeboy": [
        "runs", "hotspots", "--kind", "agent-task",
        "--baseline-version", "previous", "--candidate-version", "current",
        "--notify-regressions",
        "--notification-transport", "installed.transport",
        "--notification-route", "destination"
      ]
    }
  ]
}
```

A `homeboy` step's exit status settles its outcome; a regression fails the
step and workflow. Generic workflow completion does not itself send a
notification. `--notify-regressions` opts this command into the existing
notification transport/outbox, only on `regressed`. A persistent atomic claim
outside the observation store deduplicates resolved (baseline, candidate)
pairs across cadence slots and restarts. Clean and undersampled checks stay
silent. A queued delivery owns retries; dropped delivery releases the claim.
Without this flag the comparison writes no notification state.

`homeboy runs hotspots --coverage <run-id>...` reads durable `run.phase_spans`
events and reports wall time (`wall_ms`), union-covered time (`covered_ms`),
`covered_percentage`, and the largest unattributed `gaps`, with preceding and
following span ids. Intervals are clipped to the run window and overlaps count
only once. For active runs the window ends now; completed runs use `finished_at`.
Spans carry absolute RFC 3339 millisecond `started_at` timestamps, including
across processes. Coverage
requires newly recorded spans, not event creation times. Cook traces distinguish
`controller.queue.wait` from `admit.runner.wait` and `admit.runtime.wait`.
Wait spans can carry a `blocking_reason` such as `capacity`, `pressure:io`,
or `lease`. `promote.wait` is the delay before candidate pickup, not the
acquisition work measured by `promote.acquire`.

## Related Readers

```bash
homeboy runs list --kind bench --component <component> [--scenario <id>] [--rig <id>] [--limit 20]
homeboy runs evidence <run-id> --dossier
homeboy runs distribution --kind bench --component <component> --field <metadata.path> [--scenario <id>] [--rig <id>] [--status <status>] [--limit 20]
homeboy runs compare --kind bench --from-run <run-id> --to-run <run-id>
```

## Portable Bundles

`homeboy runs export` writes an inspectable directory bundle for moving observation evidence between machines without copying raw SQLite:

```text
homeboy-observations/
  manifest.json
  runs.json
  artifacts.json
  trace_spans.json
  findings.json
  test_failures.json
```

The v1 bundle is metadata-only: artifact records are exported, but artifact file bytes are not copied. Imported local file and directory artifacts are stored as `metadata-only` records with portable labels rather than source-machine paths. `homeboy runs artifact get` explains that bytes are unavailable. `findings.json` contains normalized observation findings, and `test_failures.json` is an additive subset of findings where test commands recorded individual failures. Zip output is intentionally out of scope for v1; pass a directory path to `--output`.

`homeboy runs import` is idempotent. Existing identical records are accepted, while conflicting records with the same primary key fail clearly.

`homeboy runs export` writes a directory bundle. `homeboy runs import` mutates the local observation store by inserting the bundle's records when they are new or identical.

## GitHub Actions Artifacts

`homeboy runs import --from-gh-actions` imports JSON files from matching GitHub Actions artifacts into the local observation store. Use `--workflow` to scan recent workflow runs, or `--run-id` when triage starts from an exact GitHub Actions run URL or ID and the workflow filename is irrelevant.

The structured output includes stable Homeboy run/artifact IDs and persisted local artifact paths under `artifacts[]`, so agents can read the copied JSON directly without searching temporary download directories.

## Mutating Subcommands

Most `homeboy runs` subcommands are readers. These subcommands write files,
delete files, or update the local observation store:

- `artifact get`: copies a recorded or selected runner-side file artifact to a local destination.
- `artifact attach`: copies an existing runner-side file into the persisted local artifact store and inserts an artifact record.
- `artifact register`: from inside an observed rig command step, records an existing local file or directory in the enclosing run's artifact manifest; Homeboy retains it when the run completes, including failed runs.
- `resources --release-lock <rig-id>`: releases a rig's active-run lease when its holder is provably gone or past its TTL; `--force` reclaims a live holder's guardrail without stopping the holder.
- `artifact cleanup-downloads --apply`: deletes locally cached runner artifact download directories that are past the fixed 24h floor and unclaimed by a non-terminal run.
- `artifact cleanup-persisted --apply`: deletes persisted local artifact files/directories and their database records.
- `export`: writes an observation bundle directory.
- `import`: inserts observation bundle or GitHub Actions artifact records into the local observation store.
- `reconcile`: marks orphaned running records stale.

```bash
homeboy runs import --from-gh-actions \
  --component wp-site-generator \
  --repo example-org/wp-site-generator \
  --run-id 26731420339 \
  --artifact-glob 'php-transformer-iterator-transcript-*'
```

### Durable Cook discovery

`homeboy runs list --kind agent-task` returns the lifecycle discovery payload unchanged (not observation run records). `--kind cook` is an alias. `--active` adds liveness triage buckets, record health, and per-record reconciliation guidance. Record health counts readable and invalid lifecycle snapshots and samples why invalid rows were excluded. It does not repair those rows; inspect them with `homeboy runs show <run-id>`.

Both modes default to 20 newest rows; `--limit 1` selects the newest match. Bounded pages inspect at most 100 physical rows and return at most 100 matches. `requested_limit` preserves a supplied limit above 100; `limit` reports the effective ceiling. Continue incomplete searches using `--cursor <next_cursor>` and the same filters. `--full` opts out of bounded pagination and conflicts with `--limit` and `--cursor`.

Cook list filters: `--repo`, `--task-url`, `--run-placement`, `--parent-id`, `--branch`, `--workspace`, `--status` (queued/running/succeeded/failed/cancelled), and `--since` (RFC3339 or relative age). `--repo`, `--task-url`, `--run-placement`, `--parent-id`, `--branch`, `--cursor`, and `--full` imply `--kind agent-task` when `--kind` is omitted and cannot be combined with other kinds. For example, `homeboy runs list --repo example-org/my-repo` lists durable Cook records for that repository. Active mode accepts only `--limit`, `--cursor`, `--branch`, and `--full`; with `--active` alone, specify `--kind agent-task` or `--kind cook`. Observation-only filters are rejected for Cook discovery.

Fleet repair is `homeboy agent-task reconcile --all`: preview by default, mutation only with `--apply`. Use `agent-task reconcile <run-id>` for one run/group.
