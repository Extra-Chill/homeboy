# Capture Evidence

Homeboy commands should leave durable evidence that humans, CI, scheduled jobs, and agents can inspect later. Prefer structured output and persisted run artifacts over copied terminal logs.

## Use This When

- A reviewer needs proof beyond “it passed on my machine.”
- A coding agent needs machine-readable results.
- A benchmark, trace, fuzz run, or matrix job creates artifacts that need to survive the shell session.
- You need to compare candidate behavior with a baseline.

## 1. Start With Command JSON

Most Homeboy commands support the global `--output <path>` flag. Use it for the first layer of durable evidence:

```bash
homeboy --output /tmp/homeboy-results/review.json \
  review my-component --changed-since origin/main

homeboy --output /tmp/homeboy-results/bench.json \
  bench my-component --baseline
```

Use a real path. Bare format names such as `json` are rejected.

## 2. Use Persisted Runs For Artifact-Heavy Work

When a workflow produces observation records, files, screenshots, bundles, or comparisons, inspect it through `homeboy runs`:

```bash
homeboy runs list
homeboy runs show <run-id>
homeboy runs artifacts <run-id>
homeboy runs evidence <run-id>
```

Use `show` for the run summary, `artifacts` for generated files, and `evidence` for reviewer-facing references.

## 3. Capture Benchmark Evidence

Use benchmarks when performance is part of the acceptance criteria:

```bash
homeboy workload run --kind bench my-component --baseline
homeboy workload run --kind bench my-component --ratchet
homeboy workload run --kind bench my-component --output /tmp/homeboy-results/bench.json
```

For comparisons across rigs or histories, keep the run id and inspect it through `homeboy runs` instead of copying stdout.

## 4. Capture Trace Evidence

Use traces for black-box behavior and scenario timing:

```bash
homeboy trace my-component list
homeboy trace my-component checkout-flow --baseline
homeboy trace my-component checkout-flow --repeat 5 --aggregate spans
```

Trace output is most useful when paired with persisted artifacts or a Markdown report that can be attached to a PR or issue.

## 5. Capture Fuzz Evidence

Use fuzzing when you need workload coverage, replayable failures, or campaign artifacts:

```bash
homeboy workload list --kind fuzz my-component
homeboy workload run --kind fuzz my-component --workload <workload-id>
homeboy runs show <run-id>
```

Keep fuzz evidence tied to the workload id, run id, and any failure artifact bundle.

## 6. Publish Reviewer-Safe Evidence

Reviewer-facing evidence should point to a reachable artifact, PR comment, issue, release asset, or exported run bundle. Local paths and localhost URLs are operator notes, not durable review evidence.

For runner, static HTML, and matrix workflows, publish stdout and generated files into persisted artifacts before sharing evidence. See [Artifact loop for runner and matrix workflows](../operations/artifact-loop-runner-matrix.md).

## 7. Host-Local Fixture Evidence

When an evidence command depends on a fixture file that only exists on the controller filesystem, run it intentionally on the controller instead of letting automatic Lab routing move the command to a runner:

```bash
homeboy --placement local --output /tmp/homeboy-results/fixture.json \
  <hot-command> --fixture /absolute/path/to/local.fixture
```

Use this for one-off local fixture proof where the fixture is not committed, not synced as a declared path input, and not materialized by the command's Lab contract. The JSON evidence records `resource_policy.runner_selection.reason`; expect `placement_local_override` for intentional local fixture runs, `default_lab_runner` for automatic Lab routing, and `local_no_default_runner` when no default Lab runner was selected.

For repeatable PR evidence, prefer committing the fixture or declaring the path input so Lab can materialize it generically. Use `--runner <id>` only when the fixture path is portable to that runner or the command contract materializes it.

## Reference

- [bench command](../commands/workload.md)
- [trace command](../commands/trace.md)
- [workload command](../commands/workload.md)
- [runs command](../commands/runs.md)
- [JSON output contract](../architecture/output-system.md)
- [Structured evidence concept](../concepts/structured-evidence.md)
