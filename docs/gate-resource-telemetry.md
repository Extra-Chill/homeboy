# Agent-task gate resource telemetry

Gate reports (including Lab receipts) retain `environment.resources` with
`cpu_user_ms`, `cpu_system_ms`, and `peak_rss_bytes`. CPU is the delta of
`getrusage(RUSAGE_CHILDREN)` across gate execution, including waited-for child
process trees. RSS is the child high-water mark, not summed concurrent tree RSS
and not a delta. Gate-execute runs in a dedicated process; in an in-process
caller the RSS high-water mark can include earlier children, and concurrent
children can contribute to CPU deltas. Unsupported platforms omit resources.

`environment.cargo_target` records `acquire_ms` (including seeding), `seed_ms`,
`seed_bytes`, and nonnegative `growth_bytes` (after minus before). Sizing excludes
Homeboy lifecycle sidecars. `seeded` means the target started with bytes, **not**
that Cargo reused fingerprints or avoided compilation; `empty` means zero bytes.
These replace the misleading `hit`/`miss` labels. Acquisition and seed timings
overlap and must not be added together. Host pressure snapshots retain Linux
`/proc/loadavg` and CPU/memory/IO PSI at start and end; unavailable files are null.

After dispatch the controller persists a small `agent_task_gate_resources`
artifact with the receipt metrics as JSON and metadata. It contains no command
output or Lab filesystem paths. Thus Lab Cooks need no remote artifact download
to contribute to `homeboy runs hotspots --kind agent-task`. Historical gates
without CPU measurements are omitted rather than counted as zero; growth has a
separate sample count because gates need not acquire a Cargo target.

## Example and cohort comparison

Illustrative output (synthetic values, not a measured performance claim):

```text
Cook wall time (submission-to-PR ms): count=1 p50=1500 p95=1500 mean=1500
  gate.cargo-test: samples=1 CPU total=48ms p50=48.0ms peak RSS=4096B growth=50B (samples=1)
```

To compare two telemetry-enabled Cook cohorts:

```sh
homeboy runs hotspots --kind agent-task --component homeboy --baseline-version BEFORE --candidate-version AFTER --last 100
```

Use comparable Cooks (same gates, candidate workload and host capacity). Each
`gate_resources` row includes baseline and candidate measurements for that
phase and candidate-minus-baseline deltas when both sides have evidence.
Compare p50 CPU and peak RSS directly; use each side's sample counts to interpret
CPU and growth totals. Inspect host pressure and seed/acquire evidence before
attributing a difference to compile-once behavior. Gate resources do not affect
the phase and reliability regression verdict.
