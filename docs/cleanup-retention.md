# Cleanup Retention Scope

`homeboy cleanup --include terminal-runs` is the lifecycle owner for terminal
observation records. Its dry-run output lists candidate runs and reports one
aggregate artifact plan with counts, estimated bytes, and a bounded sample of
unsafe paths. Apply revalidates local paths, removes eligible artifact bytes
and lifecycle directories, then deletes the terminal database records. Unsafe
local paths and active task worktree ownership keep the run. When a run is
removed, the same database transaction removes its control-plane event
payloads and replay receipts, and its action claims and terminal results.
These records stay available for active runs and terminal runs still within
retention.

The existing cleanup inventory remains the only planner. This change does not
add a second cleanup engine.

## Run process release

On Linux and macOS, terminal Cook/agent-task records trigger best-effort release
of same-user orphan process trees carrying the exact inherited `HOMEBOY_RUN_ID`.
Release sends SIGTERM, waits 200 ms, then SIGKILL, rechecking start time before
each signal. The current process, its ancestors, all Homeboy commands and their
live descendants, and daemon-state PIDs are protected. Unknown ancestry or
unreadable process data is skipped. Live provider/gate trees are conservatively
left alone; background leftovers become eligible after reparenting.

This does not add a live-process cleanup category or orphan sweep, retain/pin
semantics, Studio site ownership, or Chrome scoped-temp-directory cleanup.

## Durable Aggregate Apply

`homeboy cleanup --apply` submits the existing aggregate inventory to the local
controller's durable job queue and returns a compact receipt immediately. The
daemon continues the apply if the submitting terminal disconnects. Use
`homeboy cleanup status <job-id>` for compact progress,
`homeboy cleanup status <job-id> --full` for the durable job evidence, and
`homeboy cleanup resume <job-id>` to start a queued recovered job. The durable
controller job retains the full category evidence; normal submission and status
responses deliberately report only totals and retrieval commands. The
`runner-downloads` category remains explicit opt-in in durable applies.

## Cleanup without free inodes

`runtime-tmp` and `controller-scratch` cleanup delete eligible entries on a
filesystem that cannot create a file, from both `homeboy cleanup --apply` and
the daemon maintenance pass.

- **Submission.** When a durable job cannot be submitted because storage is
  exhausted, the requested categories run synchronously in the calling process.
  The output's `execution.durable` is `false`. If the observation store cannot
  open either, only the store-free categories run.
- **Runtime temp lock.** The lock is the directory `.cleanup.lock`. When it
  cannot be created, the first entry due for deletion is renamed onto that path,
  which takes the lock before anything is removed and never replaces a held one.
  Older builds see the same directory and wait. The owner record is written once
  a removal frees an inode. A lock left without one by a crash is reclaimed after
  the 300-second lease; a recorded owner that has exited is reclaimed at once.
  This needs a no-replace rename, available on Linux and macOS.
- **Controller-scratch index.** A missing lock file is hard-linked from the
  index. Index updates that no deletion relies on are skipped with a log line,
  so the next pass repeats part of the walk.
- **Guards.** A deletion whose safety depends on a write or a store read keeps
  the entry and reports why: scratch whose workspace recovery could not be
  recorded, and runtime temp that names a run the store cannot confirm has ended.

The observation store keeps its `-wal` and `-shm` files after the last
connection closes, because reopening it would otherwise need two free inodes. A
store last closed by an older build has neither file; until an inode is free it
cannot open, and `controller-scratch` cleanup cannot run.

## Terminal-run pages and recovery

Each page selects at most 1,000 terminal runs and fetches their dependent
artifact records in one query. If the artifact budget is reached, the page
stops before a run with an incomplete artifact plan. A run too large to fit
on its own is reported and kept; clean up its artifacts separately before
retrying it in a fresh sweep.

The page emits phase and item progress on stderr. Before deleting bytes, apply
saves the current cursor in `terminal-run-retention.json` under the controller
data root. The file is updated after a completed page with its results and the
new cursor. After interruption, `homeboy --placement local cleanup --include
terminal-runs --apply --cursor @latest` replays the latest checkpoint on that
controller. This is the latest apply checkpoint, so use it before starting a
new terminal-run apply. Existing paths are checked again; missing bytes are not
counted as newly reclaimed. Status and cleanup job inspection do not run the
artifact planner or take its apply lock.

When more candidates remain, follow the returned `continuation_command`. Its
cursor carries the original cutoff, age policy, page size, and last processed
run, so it advances even across pages containing only blockers. A fresh sweep
reconsiders blocked runs. `removed_run_count` measures record compaction;
`estimated_bytes` and `reclaimed_bytes` measure logical artifact and lifecycle
bytes, not space released by SQLite or physical filesystem blocks.

## Released run and Cook directories

Once the rows are exhausted, the same pass walks the file-backed state of runs
it has already released, in name order, within the page size and deadline:

- `agent-task-runs/<run>/` is removed when the store has no row for it, no
  active task worktree claims it, and the directory is older than the
  agent-task retention window.
- `agent-task-cooks/<cook>/` is removed when the directory is older than that
  window and the Cook layer reports it settled: its recipe is readable, every
  attempt it declares is gone from the store, it owns no live run or
  continuation, and no controller holds its driver lock. Unreadable recipes
  keep the directory.
- `agent-task/executor-artifacts/<run>/` and `agent-task/candidate-bundles/<run>/`
  under the configured artifact root are walked next. They use the same age
  and worktree checks as run state. Any run row whose ID sanitizes to that
  directory name keeps it, including runs still needed by a Cook. Finalized
  executor snapshots and their digest blobs are stored under the run's
  `executor-artifacts/<run>/.finalized/` and expire with it.

The walk position is part of the same cursor, so an existing backlog drains
over successive passes. `file_state` in the output reports the planned and
removed directory counts and bytes. The daemon storage pass runs this category
on its maintenance cadence; a pass whose budget is already spent still removes
one item and saves its cursor.

The legacy `artifacts/executor-finalized/` store is no longer written. Imports
can still read `blobs/<sha256>` directly, but do not search old aliases. If
neither the lookup nor the normal artifact recovery path finds the bytes,
the projection stays unavailable. Retention leaves the legacy store untouched;
operators can remove it when no retained runs need its bytes.

## Orphaned Artifact Bytes

```bash
homeboy cleanup --include orphaned-artifact-bytes
homeboy cleanup --include orphaned-artifact-bytes --apply
```

Every other artifact-root cleanup surface is driven by `artifacts` rows, so
bytes written before their row existed are structurally invisible to all of
them. This category reclaims the two artifact-root path families that are
created outside any durable journal and are otherwise only reclaimed by an
in-process cleanup branch, which SIGKILL and OOM skip:

- `<artifact_root>/<run_id>/.artifact-<uuid>.staging` — the staging sibling
  written before a file artifact is hard-linked into place.
- `<artifact_root>/_scratch/patch-<label>-<uuid>/` — daemon patch-capture
  scratch space: temporary indexes and Git objects for checkouts, or filtered
  directory copies for non-Git workspaces. Normally reclaimed when capture ends.

It is deliberately **not** a generic "filesystem path with no database row"
reaper. The artifact root is a shared namespace: `runner/`, `runner-attach/`,
`runner-exec-attach/`, `agent-task/`, `workflows/`,
`controller-scratch-recovery/`, `recovered-runner-artifacts/`,
`preview-consumer/`, and `_scratch/` are all owned by other subsystems and
carry no artifact row at those paths. Artifact bytes are
also written *before* their row is inserted by design, so row absence is the
normal state of a publication that is currently succeeding. Row absence
therefore proves nothing, and the database is not consulted.

New `runner exec` transfers discard their scratch on completion, timeout, or
handled cancellation. Old copies under `runner-exec-attach/` are not removed
by this reaper; inspect and prune them manually when no transfer or promotion
is using them.

Ownership is instead proven by name shape — both families come from a single
private constructor whose format no other writer emits — plus a fixed 24-hour
age floor covering the in-flight window. The floor is not operator-overridable.
Anything else at those paths, including a lookalike name without a parseable
UUID, a staging-shaped directory, a scratch-shaped file, or a symlink, is
reported and kept.

Reported sizes are advisory. Removal is a pure function of name shape, entry
type, age, symlink-freedom, and root containment; a failed size measurement
reports `size_measured: false` and does not change the verdict in either
direction.

## Runner Download Cache Retention

```bash
homeboy cleanup --include runner-downloads
homeboy cleanup --include runner-downloads --apply
```

This category is **opt-in only**: a bare `homeboy cleanup --apply` does not
sweep it.

`<artifact-root>/runner` is produced by exactly one writer — the default output
path of `homeboy_lab_runner::evidence::download::download_remote_artifact`,
which lays bytes down as `<artifact-root>/runner/<runner-id>/<run-id>/<file>`.
Every reachable caller of it is a fetch someone asked for (`runs artifact get`,
`runs artifacts <run-id> --pull`, `lab apply`, evidence mirroring, the HTTP
artifact endpoint), and `runs artifact get` reports that path back as the
location of the operator's file. So this is not scratch; it is the operator's
copy.

Path-containment checks alone cannot protect this cache. Checks such as
`--run-id` requiring `--runner`, each filter being a single normal path
component, and the root being a real directory prove a deletion stays *inside*
the cache and prove nothing about whether the bytes are dead; on their own they
would let a bare sweep delete artifacts pulled seconds earlier.

The predicate now requires all of:

- **Ownership by name shape.** A candidate must be a real directory at exactly
  `runner/<a>/<b>` with no symlink at either level — the only shape the single
  writer emits. Loose files, symlinks, and non-canonical depths are reported and
  never removed. As with orphaned artifact bytes, the database is deliberately
  not joined: bytes here are written before, and usually without, any local
  `artifacts` row, so row absence is the normal state of a download that is
  succeeding.
- **Age floor over the newest byte.** The newest modification time anywhere in
  the cache directory must be at least 24 hours old (the shared
  `cleanup::RUNNER_MIN_AGE_HOURS`). Taking the newest, not the oldest, is what
  makes one fresh pull re-arm the whole cache directory. The floor is not
  operator-overridable.
- **Non-terminal-run veto.** The observation store is consulted only in the
  *retain* direction. A running run matching the `<run-id>` component retains the
  cache; a missing row never authorizes removal.
- **Fail closed.** An unreadable or future-dated mtime, an unwalkable subtree, a
  path that does not resolve inside the artifact root, an observation store that
  cannot be opened, or a running-run scan that hit its bound all retain.

Removal is per cache directory, so a stale cache and a fresh one under the same
runner are decided independently; the cache root itself is never removed, and an
emptied `<runner-id>` directory is pruned only by a non-recursive `remove_dir`
that refuses a non-empty directory. Sizes are advisory: a failed measurement
reports `size_measured: false` and moves the verdict in neither direction.
`--runner` and `--run-id` narrow which candidates are considered; they never
waive a check.

The remaining gap, and the reason for opt-in: the writer emits the same name
shape for an operator's deliberate pull and for an internal auto-fetch, so
"reclaimable transient" and "the operator's copy" are not distinguishable by
name. Making them distinguishable requires the writer to tag its output.

## Lab Failure Retention

Lab offloads retain failed or cancelled run-scoped workspaces by default:
a failed cook is the evidence for its own failure, so it survives through the
bounded `lab.runner_workspace_ttl` (default `P7D`) runner workspace lifecycle
instead of being deleted the moment the run ends. `--delete-workspace-on-failure`
is the explicit opt-in that reaps every known terminal outcome immediately,
including failures. The terminal report identifies the policy, outcome,
lifecycle owner, retained location, and `homeboy runner workspace prune
<runner> --apply --min-age-hours 0` reclaim command.

Staging recipes use only `delete_workspace_on_failure`, defaulting to `false`
when omitted. The retired `preserve_workspace_on_failure` field is rejected;
staging stores do not invert, migrate, or rewrite that old format.

Detached, in-flight, and otherwise uncertain daemon ownership always
relinquishes the local cleanup handle. Those paths remain fail-closed and are
never treated as terminal deletion or debug-retention outcomes.

## Lab Dependency Cache Retention

Lab dependency hydration restores completed, lockfile-keyed installs into private
workspaces. Runner archives expire after seven idle days, including interrupted
archive publications; hydration sweeps them without deleting entries in use.
The gate output cache and prepared-source cache also expire idle trees after
seven days and have entry-count bounds. The gate output cache keeps up to 256
installs, shared by every component on the host, and drops to the 8 most recently
used while less than a quarter of its volume is free. Manager download caches are
separate and remain warm across lockfile changes.

Workspace copies of `node_modules` and `vendor` are removed with their owning
workspaces, not independently while a Cook or a gate might still use them. The
Lab workspace lifecycle above handles failed or abandoned workspaces.

## Runner Binary Cache Retention

`homeboy cleanup --include runner-binary-caches` composes the runner-owned
binary cache lifecycle into the aggregate planner. Each configured runner is
inventoried independently through direct local or SSH execution; an unavailable
runner becomes a scoped skipped category and does not abort healthy runners.

Only canonical refresh (`homeboy-*`) and dev-sync (`dev/<16-hex>`) slots with a
regular expected binary are eligible after the fixed 24-hour age floor. The
configured `homeboy_path`, slots with open files or process working directories,
symlinks, malformed or partial layouts, and candidates that change identity are
retained. Apply revalidates selection, inode identity, layout, symlink state,
and process ownership immediately before removal.

## Runtime Temp Root Relocation

The runtime temp root is what Homeboy exports as `TMPDIR`, `TMP`, and `TEMP` to
every child process it launches, so it absorbs build intermediates from
workloads such as `cargo build`. It defaults to `<data root>/runtime/tmp`,
matching the remote-shell protocol's `$HOMEBOY_DATA_DIR/runtime/tmp`, so an
operator who moves storage to a large volume also moves the bytes that grow.
`HOMEBOY_RUNTIME_TMPDIR` is the highest-precedence override; see [Configuration Reference](reference/configuration.md#storage-locations).

The real path of an exported `TMPDIR` must leave room for a Unix socket name.
When the runtime temp root is too deep for that, as it is inside an isolated
gate home, the entry goes to the host's runtime temp root, which the isolating
process passes in `HOMEBOY_HOST_RUNTIME_TMPDIR`. Only when no such root fits
does the entry go under the short invocation runtime root (`/tmp/hb-<uid>` by
default), which is often memory-backed. The entry's owner record names either
fallback in `placement`.

Normal teardown removes the temp tree for local invocations and process-scoped
workload owners, regardless of placement. It records completion and releases
the pin before deleting the contents, keeping the owner record until those
contents are gone. The existing runtime-temp sweep can reclaim leftovers from
interrupted removal.

Bounded applying passes reclaim expired managed entries and old unmanaged
entries before measuring failed-run evidence for byte retention. They do not
measure protected trees; dry runs still report sizes. A pass can stop inside a
large tree and resume it on the next pass. It leaves the owner record until
last and rechecks protections before resuming. Removal errors are reported and
retried on the next full sweep, so one blocked entry cannot stall other work.
The daemon retries promptly only if the pass unlinked entries and more work
remains. Automatic retention reports reclaimed bytes, not totals for retained
or reclaimable runtime-temp trees; use a dry run for planned sizes.

The invocation runtime root also holds each invocation's state and artifact
directories. Teardown removes them. If the process was killed first, the
daemon's maintenance pass removes them once they expire and the invocation has
no live lease or temp owner.

Entries an older binary left under the config root are not orphaned. They are
tracked by owner metadata and are only ever reclaimed by the runtime-temp sweep,
so `homeboy cleanup --include runtime-tmp` — and the aggregate `homeboy cleanup`
— drains the superseded root as part of its normal pass. There is no flag and no
separate command. The drain reuses the full ownership protocol rather than
deleting blindly: active pins, live owner PIDs, active invocation leases, running
persisted runs, and the corrupt-metadata quarantine grace all protect a
superseded entry exactly as they protect an active one, and the configured
retention window still applies. The sweep shares one bounded row budget across
roots, restarts the superseded root from the beginning each invocation (nothing
allocates there, so it needs no cursor), and removes the superseded root
directory once it is empty. It never creates that directory: a root that was
never used is left alone.

The drain is scoped to default resolution. If `HOMEBOY_RUNTIME_TMPDIR` is set,
that root is the only one swept, because the old resolver honored the same
override and there is no superseded default in play. Residue under the config
root from before an override was adopted is reported by
`homeboy cleanup retained-storage`.

## Leaked Test Homes and the `$TMPDIR` Blind Spot

The runtime temp root is not the only temp root on the host, and `runtime-tmp`
is scoped to the one it owns. Homeboy's own test isolation allocates through
`tempfile`, which resolves the process `TMPDIR`. When an operator points
`TMPDIR` at a dedicated volume — the exact move the relocation above encourages
— the two are different directories, and a `TempDir` that never got to run
`Drop` because its process was killed leaks into the one `runtime-tmp` does not
scan, so `runtime-tmp` alone can report zero reclaimable bytes on a host full
of that residue.

`leaked-test-homes` closes it. It scans `$TMPDIR` first, then `/tmp`,
`/var/tmp`, and `/dev/shm`, and reports every root it considered — an
unreadable root carries its reason instead of contributing a silent zero.
Ownership is a `hb-test-<pid>-` marker on the directory name plus a liveness
probe on that PID, so nothing here needs the observation store and the category
runs in a degraded sweep alongside `orphaned-artifact-bytes`.

The delete predicate is deliberately narrower than the report. A directory is
reclaimed only when its owning PID is recorded, is not this process, and is not
running — *and* the entry is at least an hour old. A live owner is unreachable
by every path, including the byte ceiling: crossing 2 GiB of retained leak
relaxes the age floor for the oldest already-abandoned entries and nothing else.
A name carrying no PID means unknown, never unowned, so it leaves only on the
age floor.

The byte ceiling exists because a day count cannot bound this directory. Each
abandoned home can carry a private copy of a debug binary, and they arrive at
whatever rate the host kills test processes. `runtime_run_max_bytes` set the
precedent that high-churn reconstructable storage is bounded by bytes; this is
the same shape for the same reason.

## Retained Storage Accounting

`homeboy cleanup retained-storage` explains where disk went without deleting
anything. It accumulates read-only plans from the controller-runtime,
shared-Cargo-target, controller-scratch, and runtime-temp categories, from the
SQLite observation index, and from the artifact root itself through the operator's `runs artifact
cleanup-persisted` planner and the `runner-downloads` and
`orphaned-artifact-bytes` planners. This read-only accounting is separate from
aggregate and automatic cleanup: `terminal-runs` removes run rows and their
stored artifacts, while `persisted-run-artifacts` sweeps only unreferenced
metadata payloads and expired executor evidence.

Records carry a `liveness`, and `reclaimable` is reported separately from the
retained totals. "Cleanup cannot free this" and "cleanup has not freed this yet"
are different answers, so `retained_bytes` and `reclaimable_bytes` are never
summed together. `safe_next_commands` names a reclaim command for every category
the report can produce a record for. `--limit` caps displayed detail, not these
totals: owner and other dimensional roll-ups fold lower-ranked keys into an
`other` row. Use the lifecycle example cursor or `--verbose` to see individual
rows that did not fit.

The SQLite row is explicitly scoped to the index, not the artifact bytes it
indexes; the artifact payloads are accounted for by the artifact-root categories
and dwarf the database.

Protected persisted artifacts are summarized as one counted record rather than
one zero-byte row each: only rows classified for removal carry a measured size,
and an unmeasured size is reported as zero and never inferred.

The additive `filesystem` object is the root-accounting contract. It inventories
every top-level data-root entry, including `artifacts`, `cargo-targets`,
`controller-scratch`, and the SQLite store, and labels
unrecognized entries `unknown/unmanaged`. It also includes configured artifact
roots outside the data root as `managed/external`. `apparent_bytes` is the sum
of file lengths; `physical_bytes` is allocated filesystem blocks. Sparse files,
hard links shared across top-level stores, directory metadata, and allocation
granularity can make the top-level sum differ from root physical usage; the
report states the direction and byte difference rather than hiding it. The
reconciliation sums all inspected stores, even when `top_level` only displays
the largest ones.

The **config root** (`~/.config/homeboy`) is probed as a fourth
root, exposed as `filesystem.config_root` and eligible for a `config_root`
entry in `top_level`. It is usually a different volume from the data root and holds
`rigs/{id}.state/logs/` (unbounded append), `rig-packages/`, `backups/`,
`agent-runtimes/`, `runner-sessions/`, `runner-lease-evidence/`,
`runner-job-execution-context/`, and `preview-ingress/routes/`. Like the artifact and Cargo roots,
it is classified `managed/external` and excluded from the data-root
reconciliation totals, because it is not part of the walk those totals balance
against. Double-counting is prevented by the same `starts_with` containment test
the other external roots use, applied in both directions: two roots that merely
share a filesystem occupy disjoint inodes and are not double-counted, but a
config root nested in the data root (or a data root nested in the config root)
is listed once.

The config root does not hold `runtime/tmp`, so it should be small. It is
still probed: an unprobed volume is an invisible one, and everything in the
list above lives there.

## Remaining Scope

Terminal-run retention does not cover the following; each remains independently
owned:

- Crash-orphaned `/tmp/hb-<uid>` invocation-root inventory and age-pruning.
- Reverse reconciliation for the subsystem-owned artifact-root subtrees listed
  above. Each needs its own lifecycle owner; none of them can be reclaimed by a
  row join.
- Controller-scratch index compaction for missing or deleted terminal tombstones.
- Aging removed task-worktree records out of workspace registries.
- Re-evaluating whether `runner-downloads` can rejoin the bare sweep now that
  the writer tags its output. The tag exists and cleanup reads it, but
  every untagged cache directory and therefore retained, so
  the default-sweep decision needs its own evidence after a backfill window.
- Detecting collisions between task-worktree and adopted-workspace registry handles.
