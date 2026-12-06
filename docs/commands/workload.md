# `homeboy workload`

Run, compare, replay and inspect **extension-declared workload kinds**. The
design discussion is open in
[#15840](https://github.com/Extra-Chill/homeboy/issues/15840).

A workload kind (`fuzz`, `bench`, `db-perf`, ...) is not built into Homeboy. An
extension declares it under `workloads.<kind>` in its manifest, and
`homeboy workload run --kind <kind>` runs whatever is declared. Core reads one
generic result envelope and compares runs by the metrics and findings key the
kind declares. Everything kind-specific stays in the extension and in the
envelope's opaque `payload`.

## Subcommands

- `list --kind <k> [component] [--rig <id>]` lists the kind's workloads:
  static `workloads`, JSON-pointer probes over the component, and the runner's
  own listing when the kind declares a `script` probe (`--no-script-probe`
  skips it). It also reports the kind's capabilities.
- `run --kind <k> [component] [--rig <id>] [--workload <id>]` runs one
  workload through the shared extension runner, persists it as a run of kind
  `<k>` with the envelope as its `workload_result` artifact, and records the
  envelope's findings in the shared findings store (`homeboy runs findings`).
  `--baseline`, `--ignore-baseline` and `--ratchet` gate the run against the
  baseline stored under `baselines."workload.<k>"` in the component's
  `homeboy.json`. `run` is Lab-portable: with `--runner <id>` or
  `--placement lab` it executes on the Lab runner.
- `compare --kind <k> --from-run <a> --to-run <b>` compares two persisted
  runs. Exits 1 when the candidate regressed.
- `replay --kind <k> --run-id <id> --case-id <case>` and `minimize ...` run the
  kind's declared `replay_command` / `minimize_command` with the case env.
  `--dry-run` prints the command and env without executing. By default they
  run against the component and checkout the source run used.
- `inspect <run-id> [--kind <k>] [--full]` shows a persisted run: status,
  cases, metrics, findings and artifacts; `--full` adds the whole envelope.
- `validate --kind <k> [--result-schema <schema>] <result-file>` checks a
  standalone result envelope without running a workload or writing a run.
  A valid envelope can report a failed workload; the validation exit status
  describes the envelope, not the workload verdict.

`campaign` is a declared capability (`workloads.<k>.campaign`) but has no
generic command yet.

## Manifest: `workloads.<kind>`

```json
"workloads": {
  "fuzz": {
    "script": "scripts/workload/fuzz-workload.sh",
    "env": ["HOMEBOY_NODE_FUZZ_SCRIPT"],
    "runtime_helpers": [{ "id": "runtime-settings" }],
    "workloads": [{ "id": "parser", "label": "Parser" }],
    "list_probes": [
      { "type": "json_pointer", "path": "package.json", "pointer": "/scripts/fuzz", "id": "package-script-fuzz" },
      { "type": "script" }
    ],
    "result_schema": "homeboy/fuzz-campaign/v1",
    "replay_command": "bash \"$HOMEBOY_EXTENSION_PATH/scripts/workload/fuzz-replay.sh\"",
    "minimize_command": "bash \"$HOMEBOY_EXTENSION_PATH/scripts/workload/fuzz-minimize.sh\"",
    "campaign": false,
    "compare": {
      "metrics": [
        { "name": "cases_failed", "direction": "lower_is_better" },
        { "name": "p95_ms", "direction": "lower_is_better", "regression_threshold": 10 }
      ],
      "findings_key": "fingerprint"
    },
    "safety_class": "read_only"
  }
}
```

The kind id is a lowercase slug and is published as the Extension API
capability `workload.<kind>`. When several linked extensions declare the same
kind, ownership follows the usual rule:
`capability_extensions."workload.<kind>"`, then `composition.includes`.
Unknown keys are refused.

## Rig workloads

A rig can own out-of-tree workload files for any declared kind, keyed by kind
slug and then by extension id:

```jsonc
{
  "workloads": {
    "wordpress-fuzz": {
      "wordpress": [{ "path": "fuzz/checkout-create-order.json" }]
    }
  }
}
```

The three legacy rig fields keep working unchanged and read as the kinds
`bench`, `trace`, and `fuzz`: `bench_workloads`, `trace_workloads`, and
`fuzz_workloads`. A kind's entries are the legacy field's entries merged with
`workloads.<kind>`'s. Entries support the same path expansion as every rig
path field (`~`, `${env.NAME}`, `${components.<id>.path}`, `${package.root}`);
see the rig spec reference's [`workloads`](rig-spec.md#workloads).

With `--rig <id>`:

- `list --kind <k>` includes each rig workload file for the kind's owning
  extension, id = file stem, source `rig:<rig-id>`; duplicate ids across
  sources are reported as diagnostics as usual.
- `run --kind <k> --workload <id>` exports the selected file's absolute path
  as `HOMEBOY_WORKLOAD_PATH` and every rig workload path for the kind as
  `HOMEBOY_WORKLOAD_EXTRA_PATHS` (a manifest workload exports neither).
  `replay` and `minimize` reuse the source run's recorded workload path.
- The run metadata records the workload path and the effective safety class
  (see below), so replay/minimize inherit both.

## Runner environment

| Variable | Meaning |
|---|---|
| `HOMEBOY_WORKLOAD_KIND` | The kind being executed. |
| `HOMEBOY_WORKLOAD_RESULTS_FILE` | Where the runner writes its envelope (or, in list-only mode, `{"workloads": [...]}`). |
| `HOMEBOY_WORKLOAD_ARTIFACT_DIR` | Where the runner writes artifacts; envelope artifact paths are relative to it. |
| `HOMEBOY_WORKLOAD_LIST_ONLY` | `1` for the script list probe, else `0`. |
| `HOMEBOY_WORKLOAD_ID` | Selected workload id. |
| `HOMEBOY_WORKLOAD_PATH` | Absolute path of the selected rig-owned workload file, when the selected workload is one. |
| `HOMEBOY_WORKLOAD_EXTRA_PATHS` | Every rig-owned workload path declared for the kind, joined like `HOMEBOY_BENCH_EXTRA_WORKLOADS`. |
| `HOMEBOY_WORKLOAD_RUN_ID` | This run's id; for replay/minimize, the source run's id. |
| `HOMEBOY_WORKLOAD_SEED` | Requested seed, or the replayed case's seed. |
| `HOMEBOY_WORKLOAD_CASE_ID` | Replayed or minimized case. |
| `HOMEBOY_WORKLOAD_CASE_MODE` | `replay` or `minimize`. |
| `HOMEBOY_WORKLOAD_CASE_ARTIFACT_REF` | The case's `artifact_ref`, as declared. |
| `HOMEBOY_WORKLOAD_CASE_ARTIFACT_FILE` | The persisted file it resolved to, when it did. |
| `HOMEBOY_WORKLOAD_SOURCE_RESULTS_FILE` | The source run's persisted envelope. |
| `HOMEBOY_WORKLOAD_ALLOW_DESTRUCTIVE` | `1` only for an authorized destructive run. |
| `HOMEBOY_WORKLOAD_ISOLATION_PROOF_FILE` | The verified isolation proof, when authorized. |

## Result envelope (`homeboy/workload-result/v1`)

```json
{
  "schema": "homeboy/workload-result/v1",
  "kind": "fuzz",
  "workload_id": "parser",
  "status": "pass | fail | error | skipped",
  "findings": [{ "tool": "fuzz", "rule": "parse", "severity": "high", "message": "...", "fingerprint": "throw:parse:empty" }],
  "cases": [{ "case_id": "c2", "seed": "42", "artifact_ref": "c2-input", "status": "fail" }],
  "metrics": { "cases_failed": 1 },
  "artifacts": [{ "name": "c2-input", "path": "cases/c2.json", "mime": "application/json" }],
  "payload": { "schema": "homeboy/fuzz-campaign/v1" }
}
```

Findings use the shared `HomeboyFinding` shape. Unknown envelope keys are
refused, and so is an envelope whose `kind` differs from the executed kind.
Every listed artifact must exist, and every case `artifact_ref` must name a
listed artifact or a file in the artifact directory. When the kind declares
`result_schema`, `payload.schema` must match it.

A run passes only when the runner exits 0 and the envelope says `pass` (or
`skipped`). An envelope that claims `pass` from a failing runner is an error.

## Compare and gate

The single generic adapter compares two envelopes:

- **Metrics.** Only declared metrics gate. A declared metric regresses when it
  moves in the wrong `direction` by more than `regression_threshold` percent
  of the baseline value (any move when no threshold is declared), or when the
  candidate stops reporting it. Undeclared metrics are reported, never judged.
- **Findings** are matched by `fingerprint` (falling back to
  `tool|rule|message`). A new finding regresses; a resolved finding improves.
- **Status.** Going from pass to not passing regresses.
- **Cases** that newly fail are advisories.

`--ratchet` re-saves the baseline when the candidate improved without
regressing.

## Destructive kinds

A kind declaring `"safety_class": "destructive"` is refused by `run`, `replay`
and `minimize` unless the operator passes both `--allow-destructive` and
`--isolation-proof <path>` with a valid `homeboy/isolation-proof/v1`. The
proof must declare a disposable runtime that is torn down, a mutation boundary,
who verified it, and at least one proof artifact. Nothing is generated on the
operator's behalf. The proof is recorded as the run's `isolation_proof`
artifact.

### Per-workload escalation

A selected rig workload file can raise the kind's safety class, never lower
it. When the selected `--workload <id>` names a rig workload file whose JSON
has a top-level `"safety_class": "destructive"`, the run is destructive even
if the kind declares `read_only`: `run`, `replay` and `minimize` then require
`--allow-destructive` and `--isolation-proof` exactly as for a destructive
kind. A destructive kind stays destructive no matter what the file declares,
and files that are missing, not JSON, or declare no known class keep the
kind's class. The run metadata records the effective class under
`safety_class` and where it came from under `safety_class_source`
(`kind` or `workload_file`).

## Benchmarks

The Node.js, Rust, and WordPress extensions declare `workloads.bench`. Use
`workload list --kind bench` to discover cases, `workload run --kind bench`
to record measurements, and `workload inspect --kind bench` to inspect a run.
`--workload <id>` selects one case; `--baseline` and `--ratchet` use the
shared baseline engine. The bundled manifests gate p95 latency per case at a
five percent regression threshold. A `compare.metrics` entry with `per_case`
matches `<case-id>/<name>` without aggregating unrelated cases together.
The manifest threshold is the only regression threshold; there is no
per-invocation override.

Bench controls are workload settings, read by the shared bench adapter
(`extensions/scripts/lib/bench-workload.sh`):

| Setting | Effect |
|---------|--------|
| `iterations` | Measured iterations per case (`--setting iterations=5`). Defaults to the producer's own count. |
| `warmup` | Discarded warmup iterations per case, where the producer supports warmups. |
| `shared_state` | Directory workloads may use to persist state across runs. |
| `progress` | `true` streams per-case progress lines to stderr. |

Script arguments after `--` reach workloads as their `args`. Repeated runs
and parallel instances are not bench controls: run the command again and
compare the recorded runs with `--baseline` or `workload compare`.

## Traces

The Node.js and WordPress extensions declare `workloads.trace`. Each trace
scenario is a workload: `workload list --kind trace <component>` lists the
project-owned scenarios, and `workload run --kind trace <component>
--workload <scenario>` runs one. The adapter
(`scripts/workload/trace-workload.sh`) maps the generic runner environment
onto the extension's trace runner and publishes its trace results as the
envelope `payload`, with one case per scenario, numeric `metrics` plus
`span/<id>/duration_ms` timings, and the files left in the artifact
directory. Rig-owned scenarios come from `trace_workloads` (see
[Rig workloads](#rig-workloads)). `runs report browser-evidence-compare`
reads browser evidence from trace runs through the adapters a kind declares
under `workloads.<kind>.browser_evidence`.

## Base-vs-head corpus compare

`homeboy workload compare --kind bench` evaluates a component change by running the same
corpus workload against two revisions and diffing what each side published.

```bash
homeboy workload compare --kind bench --component blocks-engine --base <sha> --head <sha> --corpus ./captures
```

- **Materialization.** Each committed revision is checked out as a detached
  git worktree owned by the run and removed afterwards. `--head WORKTREE`
  (the default) uses the checkout on disk, uncommitted changes included.
- **Workload declaration.** Core never hardcodes how a corpus is imported or
  evaluated. Commands come from `--workload-command` (or the spec's `runner`),
  then the component's `scripts.bench_compare` in `homeboy.json`, then the
  `workloads.<kind>.corpus_script` declared by a linked extension. Each command
  runs once per side inside that side's checkout with
  `HOMEBOY_BENCH_COMPARE_{SIDE,REF,SHA,CORPUS,RESULTS,ARTIFACT_DIR,SOURCE,COMPONENT,ID}`
  and writes a `homeboy/bench-compare-side/v1` document to
  `$HOMEBOY_BENCH_COMPARE_RESULTS`:

  ```json
  {"routes": [{"route": "/about", "content": "...", "block_markup_sha256": "...",
               "css": "...", "blockers": ["missing-block"], "findings": [{"id": "f1"}]}]}
  ```
- **Lifecycle.** Every command runs in a run-owned process containment
  boundary. Servers, sites and browsers it backgrounds are torn down when the
  command exits, fails, times out (`--timeout-seconds`, per side) or the
  compare is cancelled. A process that survives teardown always fails the
  compare (`lifecycle.leftover_process_scopes` must be `0`).
- **Artifact.** `bench-compare.json` (schema `homeboy/bench-compare/v1`) is
  written to `--output-dir` or `<homeboy data>/bench-compare/<compare-id>`,
  with per-route content / block markup / CSS deltas, evaluator blocker and
  finding deltas, an aggregate summary (routes improved / regressed /
  unchanged / added / missing), per-step lifecycle evidence, and the policy
  result. Per-side runner logs and results sit beside it.
- **Policy.** `--fail-on new-blockers` (default) fails on new evaluator
  blockers or routes missing on head; `regressions` fails on any regressed
  route; `never` only reports. `--spec <file>` supplies any of these fields
  as JSON; flags override it.

Compare currently runs locally. Lab placement is a follow-up.

### As a Cook gate

`homeboy agent-task cook --verify-bench <spec.json>` attaches a compare to a
Cook as a visible gate. The spec declares `component`, `path` (relative to the
candidate checkout, default `.`), `corpus`, `runner`, `fail_on` and
`timeout_seconds`; it must not set `base` or `head`. The Cook owns both sides:
base is its immutable base and head is the candidate checkout the gate runs in
(`WORKTREE`). The spec's `fail_on` is the gate's regression policy.

- The gate passes when the compare's policy passes and fails otherwise, so it
  passes when head matches base and fails when head introduces a regression
  the policy names.
- The compare runs both sides itself, so Cook never replays a bench gate on
  the base and a red bench gate never counts as an inherited failure. A base
  without the feature is just the base side of the comparison.
- The gate's result carries `bench_compare` (schema
  `homeboy/workload-compare-gate/v1`): the policy verdict, violations, the
  aggregate summary and the artifact path. The Cook summary
  (`cook_summary.gates[].bench_compare`) and the terminal notification
  (`Bench compare` fact) link the same artifact.

## Settings matrix

`workload matrix --kind <kind> --setting-matrix key=a,b` runs the Cartesian
product of the declared axes locally. Each cell persists a workload run;
the matrix output records the cell's settings, run ID, status, and metrics.
