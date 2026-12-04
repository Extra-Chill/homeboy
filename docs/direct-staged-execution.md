# Direct Staged Execution

## Contract

Direct sessions negotiate `direct-runner-staged-execution/v1` before submitting
the unchanged sealed staging request to `POST /runner/staging/direct`. A daemon
without that capability remains refused. Reverse transport continues to use
`POST /runner/staging` and its existing worker-claim lifecycle.

The direct handler persists or replays the original staging receipt, then selects
that exact queued job for direct execution. The selection is durable and excludes
reverse claims before source preparation. Direct replay preparation is serialized
under the existing staging lock. Atomic adoption preserves the job UUID,
submission-key index, event history, and source provenance while transferring
execution into the normal daemon-local capacity and child lifecycle.

The runner driver verifies the staged source before execution. It retains a
directory descriptor during preparation and capacity waiting, rechecks ownership
before execution, and uses that descriptor as the child working directory. Public
environment overrides, declared secret names, and the durable run identity are
carried into the execution envelope; secret values remain runner-resolved.

Terminal and concurrent receipt replays do not launch a second command or restore
source files over a running command's mutations. The original runner-job cancel
endpoint remains valid after adoption and uses the local child's cancellation
and reap path. Nonzero exit status, stdout, and stderr remain result evidence on
the original job.

## Interrupted Adoption

A new daemon lease alone does not authorize takeover. Startup captures the exact
previous `PidDead` lease verdict under the daemon-owner lock, excludes conflicting
foreground owners, and limits recovery to adopted queued jobs without a child
reservation. The shared driver prepares the retained sealed source, and recovery
transfers the exact original job to the new worker under the proven-dead lease.
Old workers are fenced at child reservation. Preparation failure becomes terminal diagnostic evidence for the normal
retry lifecycle instead of another apparently accepted queue entry.

This is same-store recovery and receipt replay. It does not forcibly replace a
live daemon, migrate arbitrary stores between daemons, cancel live
jobs, or authorize a runtime rollout.
