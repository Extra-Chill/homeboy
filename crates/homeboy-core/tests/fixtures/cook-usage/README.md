# Recorded Cook usage fixtures

These reports are from `run.phase_spans` events in the observation ledger.
They retain the recorded IDs, status, timestamps, durations and CPU/wall
measurements. Unused metadata (build version, job IDs, phase attributes and
non-CPU resource counters) is omitted. Neither run attached attempt tags to
these spans; the run IDs distinguish the two attempts.

- `recorded-attempt.json`: `wf-import-findings-loop-921979769850-cook-i2-n0-a1-attempt-1-84769c69` (baseline, repro and destination gates, review lint, promotion, publication and overlapping generic controller spans).
- `recorded-lab-attempt.json`: `wf-cook-batch-89181e4cf872-cook-i1-n1-a1-attempt-4-6597c724` (runner execution, cache transfer and provider work).
