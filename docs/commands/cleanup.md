# cleanup

Remove or inspect reconstructable artifacts that Homeboy can safely recreate.

This is the canonical artifact cleanup path. Worktree lifecycle cleanup is handled by `homeboy worktree cleanup`; artifact removal stays dry-run here until `--apply` is passed.

Aggregate `--apply` submits a durable asynchronous controller job by default. For a bounded, controller-owned cleanup when the daemon is unavailable, explicitly select the existing local execution contract: `homeboy --placement local cleanup --include shared-cargo-targets --apply`. This executes synchronously through the same category safety checks, locks, and apply-time revalidation, and reports `execution.placement: "local"` with `durable: false`. Remote cleanup categories retain their normal remote runner behavior.

In aggregate cleanup, `--limit N` lowers the shared JSON detail budget to at most `N` rows per category detail array. The shared budget already caps each array at 20 rows and 64 KiB of serialized rows. This output cap is separate from category-specific inspection or reclaim limits. `--full` bypasses the output cap, not the category's work limit.

## `homeboy cleanup compact-store`

Space freed by observation-store upgrades and retention stays on SQLite's
freelist until reclaimed. Stop the Homeboy daemon and pause other Homeboy
processes that use the same store, then run:

```bash
homeboy --placement local cleanup compact-store
```

This is explicit, synchronous maintenance, not part of store open or any
automatic sweep. It enables incremental auto-vacuum and runs a full SQLite
`VACUUM` if the store has free pages or needs an auto-vacuum page map. That
rewrite can take time, block other writers, and require up to twice the
database size in additional free disk space. The command reports
`auto_vacuum: "incremental"`; `converted` reports whether the auto-vacuum
mode changed, not whether the file was rewritten. Restart the daemon afterward.
Subsequent terminal retention
passes reclaim at most 32 pages each, even when no runs expire in that pass.

## `homeboy cleanup artifacts`

Scans the current checkout for built-in and declared artifact paths. The command defaults to dry-run output and only removes files when `--apply` is passed. `--path` always resolves to that exact checkout, including under `--apply`; it cannot select artifacts from sibling worktrees. Use `--all-worktrees` to explicitly discover every Git worktree in the selected repository. The JSON `scope` field reports `exact_checkout` or `repository_worktrees` in both dry-run and apply output.

Homeboy always treats Rust `target` directories as rebuildable artifacts. Projects can add repo-relative cleanup paths with `artifact_cleanup_paths` in `homeboy.json`.

```bash
homeboy cleanup artifacts
homeboy cleanup artifacts --path /path/to/checkout
homeboy cleanup artifacts --path /path/to/checkout --all-worktrees
homeboy cleanup artifacts --sort size --limit 10
homeboy cleanup artifacts --merged-only --sort size --limit 10
homeboy cleanup artifacts --min-age-days 7
homeboy cleanup artifacts --apply
```

Use `--sort size` to rank the inspected artifacts by size and `--merged-only` to preserve artifacts from worktrees whose branch is not merged into its upstream. With `--all-worktrees`, `--limit N` bounds declaration inspections for either sort order and returns a filter-bound cursor when more inventory remains; resume it with `--cursor` and the same eligibility filters. A deadline interrupted while measuring one large directory records an opaque, checksummed reference to its repository-bound durable frontier, so the next pass continues measuring the declaration without putting every pending path in the command line. A continuation pass whose budget is already spent still advances that frontier by at least one entry before yielding, and applies a candidate as soon as its measurement completes, so repeatedly following the cursor converges even when no single pass can measure the whole subtree. Size order is therefore largest-first within that bounded page, not a claim about uninspected worktrees. A dry-run continuation remains a dry run; add `--apply` explicitly when ready to remove candidates.

The JSON output includes worktree identity, candidate paths, estimated bytes, skipped reasons, applied rows, a per-worktree `worktrees` roll-up, and a `summary` object. By default, `--limit N` caps each JSON detail array at `N` rows within the shared output budget. Separately, for an exact checkout, it caps the number of candidates reported or removed after sorting. Use `--verbose --output ./cleanup.json` to save all detail rows from the resulting page. `--verbose` also expands stdout, but does not change the candidate or declaration-inspection limit. `summary.invocation_reclaimed_bytes` reports bytes reclaimed by the current command, `summary.remaining_candidate_bytes` reports cleanup candidates still present after the command, and `summary.cumulative_session_reclaimed_bytes` carries the local cumulative total for repeated `--apply` runs against the same repository. Cleanup refuses unsafe path declarations and skips artifact paths that contain tracked or staged source changes, files Git tracks at all (a repository that commits its generated output keeps it), or untracked work that Git does not ignore.

Every candidate reports both `size_bytes` (apparent content size) and `allocated_bytes` (disk actually charged to the tree). Large trees of small files diverge sharply between the two; `allocated_bytes` is what free space reflects after `--apply`.

### Extension-declared artifacts

Installed extensions declare the reconstructable install/build trees they own through `artifact_cleanup` in their manifest. Homeboy resolves those declarations against every managed worktree and applies the same safety policy it applies to built-in paths — nothing about a toolchain is hardcoded in Homeboy.

- Declarations resolve only beside install scopes the extension supports. A scope is a directory carrying the manifest files the declaration names, so an artifact path is a candidate only where that ecosystem actually installs. Nested discovery is depth-bounded and never descends into a declared artifact tree.
- Candidates report `declared_by` (the owning extension), `category`, `readiness`, `liveness`, and `rehydrate_command`. The per-worktree roll-up lists the deduplicated commands that restore each checkout.
- Declarations in category `release_asset` are inventoried and never removed, so packaged output needed for deployment stays distinguishable from development output.
- Checkouts registered as active task worktrees are protected from extension-declared removal by default, because losing an install tree leaves a live checkout unusable until it is rehydrated. Pass `--include-active-worktrees` to reclaim them anyway. Built-in and `homeboy.json` declarations keep their existing behavior.
- A task worktree stops being active once its lifecycle owner records a `terminal_disposition` and no live run lease or reconciliation claim owns it. The record moves to `state: terminal` when the owner finalizes it, and applied `repo-artifacts` and `task-worktrees` cleanup settle records finished earlier the same way. A record its owner never finalized takes the disposition of its run's recorded outcome once that run has ended and nothing live still carries its Cook; applied `terminal-runs` retention, which the daemon runs unattended, does this too. A record whose run is live, unknown or missing stays active. Settling changes only the record, never the checkout or branch. Its build output is then reclaimable, and `task-worktrees` removes the checkout itself when its `cleanup_policy` is `remove_when_safe` and safety is clean. A later run that takes a lease on a terminal checkout protects it again.
- `--min-age-days N` requires an artifact to be untouched for N days. A declaration can set its own floor; the stricter of the two applies.

Aggregate cleanup gives every selected category its own isolated process group and bounded turn: `retention.cleanup_category_max_seconds` (default 30 seconds) in a multi-category sweep, and the larger of that and `retention.cleanup_aggregate_max_seconds` (default 120 seconds) for a single `--include` category. The sweep has no shared deadline, so a category that spends its whole turn never shortens or defers the categories after it: every included category runs on every pass. A category that reaches its deadline is terminated with its descendants, keeps the progress it made, and returns a typed `cleanup.category_timeout` row containing `timeout_ms`, `last_progress`, `inventory_completeness: "partial"`, and an exact `continuation_command`; the sweep then moves on to the next category. Excluded categories are not spawned, so excluding `task-worktrees` bypasses its registry discovery, locks, and safety probes rather than merely hiding its output. Durable aggregate apply records the active category in `cleanup status`, retains complete partial evidence in `cleanup status <job-id> --full`, and finishes the durable job as failed rather than reporting a category failure as job success.

A category reports `outcome: "no_effect"` when an `--apply` identified candidates and reclaimed none of them. That is a reporting distinction rather than a fault: it carries no `failure`, does not change the exit code, and never counts toward the scheduler's failure total. A dry run applies nothing by definition, so it always reports `completed`. Candidate counts and `estimated_bytes` describe reclaim an apply can actually achieve — a resource the configured retention window, an active reference, or this pass's removal limit still protects is excluded from both, so advertised reclaim never exceeds achievable reclaim.

A synchronous invocation (no daemon-owned job or `homeboy.retention` cadence behind it) that times out with `continuation_required: true` still reports success when every affected category found zero candidates, left zero reconciliation blockers, and none of them failed — there was no retention work pending for it to fail at. The aggregate's `status: "partial"`, `continuation_required: true`, and each category's own `outcome`/`inventory_completeness` stay in the output as truthful evidence of the incomplete coverage; only a pass that leaves reclaimable candidates or reconciliation blockers un-inventoried, or that records an actual category failure, exits non-zero as `partial_failure`. A repeating workflow step that wraps a synchronous `--placement local --apply` command therefore does not fail on an idle, timed-out sweep. A sweep that includes a cursor-paginated category such as `repo-artifacts` and leaves candidates un-inventoried still exits `partial_failure` on every pass, because a one-shot command never follows its continuation cursor; use `cleanup automatic-retention`, which persists its cursors across passes, for repeating retention.

`homeboy cleanup retained-storage` uses the same 30-second process-group boundary around its read-only source inventories and filesystem reconciliation. Its progress identifies the active source; a deadline returns typed partial evidence and `homeboy cleanup retained-storage --limit <N>` as the safe continuation instead of blocking on a recursive walk.

`retained-storage --limit N` caps the JSON detail rows, not the inventory: up to `N` rows in `largest_examples`, up to `N` rows in each `by_*` breakdown, and up to `N` stores in `filesystem.top_level`. The returned stores share a single budget of `N` child example rows in total. Totals still cover every inspected resource. Aggregate keys rank by bytes, then count, then key; when keys do not fit, the last slot counts toward `N` and holds an `other` row with the omitted keys' combined bytes and count. Follow `continuation` for more lifecycle examples or use `retained-storage --verbose --output ./retained.json` to capture all inspected rows in one report. `--verbose` bypasses these row caps in both file and stdout output, but does not remove source scan budgets.

Regular `homeboy cleanup` includes `cook-baselines`. A Cook releases its baseline at terminal settlement with `git worktree remove --force` followed by `git worktree prune`; this does not remove `refs/homeboy/candidates/*`. To inspect or recover leftovers separately, use `homeboy cleanup --include cook-baselines`. The plan reports estimated bytes per checkout. Apply removes each eligible checkout as it goes; follow the continuation command to resume after the last processed path. The sweep recognizes `baseline-*`, `gate-baseline-*/base`, and `gate-repro-*/base` checkouts and removes a nested checkout's holder only if it is empty. Repository-wide artifact scans leave baseline checkouts to this category. Unattended retention (`homeboy cleanup automatic-retention`, run hourly by `homeboy.retention`) also sweeps it within the pass budget. If the first checkout consumes the page budget, the next pass moves on to later checkouts. The slow checkout is retried after the walk wraps around.

Regular `homeboy cleanup` includes `repo-artifacts` inventory. It starts from the task-worktree registry and supplements it from local Git registration files. A configured component root that is not inside a git checkout (a deployed plugin directory, or a worktree that no longer exists) owns no repository artifacts: it is reported as a root with `skip_reason: "not_a_git_checkout"`, and the category continues through its other roots and can complete. A `repo-artifacts --apply` pass removes each worktree's candidates as soon as that worktree is measured, so a pass that reaches its deadline keeps the bytes it freed, and its `--cursor` resumes after the last processed worktree and root. After an agent-task provider exits, Homeboy also cleans declared rebuildable artifacts from that exact detached attempt worktree before applying its existing source-state and commit safety guard. Active sibling worktrees are not scanned by this lifecycle step.

## Controller Scratch

```bash
homeboy cleanup --include controller-scratch --limit 5
# Run the returned next_command to inspect the next page.
```

For controller scratch, `--limit N` also caps admitted reclaim candidates,
not the number of leases inspected. The sweep can walk past retained leases
until the deadline, so `skipped_count`, retained byte estimates, and reason
counts summarize the inspected page rather than just the JSON detail rows.
A partial page carries `next_cursor` and an exact `next_command`.

Before removing each whole lease, apply refreshes its index row, rechecks its
lifecycle, and checks for workspace use. The removal phase takes a fresh
process and live Cook observation after the walk, then reuses it for up to one
second after the read completes. Unreadable evidence still retains the lease.

The recovery window keeps recoverable code, so dependency and build trees inside
a retained workspace go earlier: once the owning run is terminal and its owner
process is dead, a pass removes them even when the checkout is dirty or
unpushed. Source, `.git`, untracked work, and recovery evidence stay for the
full window.

- The `repo-artifacts` declarations decide what is reconstructable, including
  nested install scopes. Declared minimum ages still apply to ordinary checkout
  cleanup, not to finished attempt workspaces. A tree that contains tracked files,
  untracked files Git does not ignore, or a nested Git checkout stays, and so does
  a tree that is a symlink or is reached through one.
- A workspace stays untouched while a process works in it or names it, or while a
  live Cook, a waiting continuation, or a gate can use it. This is checked again
  immediately before each tree is removed. Unreadable evidence also retains it.
- `dependency_trees` in the category output reports these trees, their bytes and
  inodes, and retention reasons apart from the whole-workspace counts. The
  category's byte and inode totals include both.
- The pass walks whole-lease candidates first, then inspects trees only in
  retained workspaces. If the budget runs out, the next apply resumes from the
  saved position. A settled workspace is not scanned again.

When the scratch volume is below its free-byte or free-inode reserve
(`retention.shared_store_reserve_bytes`, `retention.shared_store_reserve_inodes`),
the recovery window of released workspaces shortens to one day, once they have no
removable trees left. The shortened window applies on the next whole-lease
walk after tree reclamation settles the workspace. `dependency_trees.recovery_window` reports it. Only the
window changes: run, owner, dirty/unpushed, and recovery-evidence checks still
apply, and `--older-than-days` still takes precedence.

Use `--full` (alias `--verbose`) on the original invocation to capture all detail rows for that
page without expanding the scan. For a synchronous apply, pair
it with `--output ./cleanup.json` to keep the evidence from that pass. For a
durable apply, request `--full` when submitting, then retrieve the saved rows
with `cleanup status <job-id> --full`. Replaying an apply observes a new pass,
not the original results.

Each apply first drops index rows nothing needs any more: the lease is finalized
and past its default retention window, and its directory, Git worktree
registration, and recovery artifacts are all gone. This covers the whole index
whatever the cursor or `--limit`, and `--older-than-days` does not affect it.
Rows whose directories are gone lose tree progress and unused recovery details
on the same pass; recorded recovery artifact paths still pin those rows.

The cursor walks leases oldest first and names a place in creation order,
so deleting earlier candidates or index rows does not shift the next page. Cursorless apply
(including the daemon's maintenance passes and hourly retention workflow) shares a saved cursor; dry runs do not advance it.
Follow an explicit continuation until it is absent, then begin a fresh sweep to
reconsider retained resources and newly registered identities. Each apply
still revalidates ownership, running processes, Git state, and retention at the
destructive boundary. Per-resource probes remain subject to the category's
existing process-group deadline.

Sizing is best-effort, not a deletion guard. A candidate that cannot be measured
within budget reports `size_bytes: null`. Byte totals exclude unknown sizes;
cleanup reports `unknown_candidate_size_count` and `unknown_reclaimed_size_count`.
`estimated_inodes` and `reclaimed_inodes` count measured objects in candidate
and removed trees; `unknown_reclaimed_inode_count` counts removed trees that
could not be measured. These are estimates, not filesystem-wide free-space deltas.
`retained-storage` likewise marks totals incomplete and reports
`controller_scratch_unknown_size_count` when scratch byte estimates are missing.

## Orphaned Artifact Bytes

```bash
homeboy cleanup --include orphaned-artifact-bytes
homeboy cleanup --include orphaned-artifact-bytes --apply
```

Reclaims crash residue under the artifact root that no `artifacts` row can
describe: staging siblings left behind when a publish is SIGKILLed, and
patch-capture baseline copies whose `Drop` never ran. It is name-scoped rather
than row-scoped on purpose — the artifact root is a shared namespace and
artifact bytes are written before their row exists, so row absence is not
evidence of an orphan. See `docs/cleanup-retention.md` for the full safety
model.

## Shared Cargo Targets

Homeboy-managed Cargo builds use shared stores below its local data directory. Inspect them through the normal cleanup inventory:

```bash
homeboy cleanup --include shared-cargo-targets
homeboy cleanup --include shared-cargo-targets --apply
```

`retention.shared_store_days` defaults to `30`, `retention.shared_store_max_bytes` defaults to `21474836480` (20 GiB), and `retention.shared_store_lease_seconds` defaults to `21600` (6 hours). The age and size budgets select rebuildable stores; the lease window independently protects active workloads. The output's `storage` object records the resolved root, backing filesystem, free bytes/inodes, reserves, managed bytes, protected bytes, and cleanup command. Configure a dedicated root with `cargo_target_root` or `HOMEBOY_CARGO_TARGET_ROOT`. Cleanup only inventories the resolved root; stores left under a previous root are not discovered after the root moves. Inventory output is bounded by `retention.limit`; when `next_command` is present, run it to continue from `next_cursor`.

Managed runs with an explicit `CARGO_TARGET_DIR` appear in this inventory at their actual path with a caller-owned retention reason and active lease state. Homeboy keeps that lifecycle state under its managed root and never deletes the explicit path, including source-tree targets. A registration directory is lifecycle-only: when Cargo output is found inside it, those bytes are reported at the registration path and reclaimed like any managed store, and a registration whose recorded target no longer exists is reported as `orphaned_explicit_registration` and reclaimed. The recorded explicit path itself is never deleted. Raw Cargo commands run outside Homeboy are not intercepted; use a managed component capability run when lifecycle visibility is required.

Shared-store recency comes from Homeboy's last-used lifecycle metadata. For a
store without that record, cleanup uses the newest modification time in the
store and requires the full `retention.shared_store_days` idle window, even
under size or reserve pressure. Held Homeboy or Cargo build locks and fresh
leases protect these stores, and apply rechecks liveness and recency before
removal. Direct-child symlinks and invalid lifecycle records are not reclaimed.

## Caller-Created Cargo Targets

Builds run with `CARGO_TARGET_DIR=<path>` outside Homeboy (triage, comparisons,
candidate checks) leave Cargo target directories that carry no Homeboy
lifecycle metadata and sit outside any Git worktree. They are their own
category, `caller-cargo-targets`, when outside Homeboy's shared target root.
The shared root belongs to `shared-cargo-targets` even when its targets have
no lifecycle metadata.

```bash
homeboy cleanup --include caller-cargo-targets
homeboy cleanup --include caller-cargo-targets --apply
```

A directory qualifies when it holds Cargo's `CACHEDIR.TAG` signature and a
Cargo layout (`debug/`, `release/`, or `.rustc_info.json`). Discovery is bounded
to four levels below each root and does not descend into Git worktrees or
Homeboy-managed stores. The XDG cache dir (`$XDG_CACHE_HOME`, else `~/.cache`)
and `$HOME` are also searched, but only two levels deep, skipping hidden
entries, and only for dirs with both `CACHEDIR.TAG` and `.rustc_info.json`
(for example `~/.cache/hb-verify-target` or `~/cal/target`). A target is reclaimable once it has been idle for 24
hours and no running process uses it, either as `CARGO_TARGET_DIR` or through a
held `.cargo-lock`. The build lock is checked again just before removal. Each
target is measured, then removed before the next one is inspected. A pass that
hits its deadline or `retention.limit` keeps the bytes it freed and reports
`next_cursor`/`next_command` to resume after the last target it processed.
A bare `homeboy cleanup` includes this category.

## Runtime Temp

Runtime temp cleanup defaults to `retention.runtime_tmp_days`. Under disk
pressure, an operator can narrow the age floor for entries carrying Homeboy's
owner metadata without making unknown temp directories eligible:

```bash
homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 1
homeboy cleanup --include runtime-tmp --runtime-tmp-managed-older-than-days 1 --apply
```

The managed override composes with the existing process identity, pin,
quarantine, path, count, byte, lock, and apply-time revalidation checks.
Unmanaged entries continue to use `retention.runtime_tmp_days`. Structured
output reports these effective floors separately as `runtime_tmp_days` and
`runtime_tmp_managed_days`.

For shared runtime caches, the managed age floor measures time since the
last acquisition, not time since creation. They do not count toward failed-run
retention. If their combined size exceeds `retention.shared_store_max_bytes`,
cleanup reclaims the least recently used caches first. An active lease always
protects a cache; an explicit zero-day cleanup can still reclaim idle caches.

## Leaked Test Homes

Homeboy's test isolation builds each test a private `HOME` from a `TempDir`.
`TempDir` reclaims on `Drop`, and `Drop` cannot run when the process is *killed*
rather than unwound — OOM kill, harness timeout, `SIGKILL` from a supervisor. A
home that materialized a controller runtime keeps a private copy of the debug
binary, so one abandoned entry is hundreds of megabytes.

```bash
homeboy cleanup --include leaked-test-homes
homeboy cleanup --include leaked-test-homes --apply
```

`runtime-tmp` does not see these. It scans `HOMEBOY_RUNTIME_TMPDIR`; the leak
lands wherever `tempfile` resolves `TMPDIR`. On a host that moved `TMPDIR` to a
dedicated volume those are different directories, and `runtime-tmp` truthfully
reports zero while gigabytes sit unreclaimed. This category scans `$TMPDIR`
first, then `/tmp`, `/var/tmp`, and `/dev/shm`, and **reports every root it
considered** — including the ones it could not read, with the reason. A zero is
always attributable to a directory rather than to an assumption.

Reclaim requires three independent proofs, and a live test's home fails the
second one:

1. The directory name starts with `hb-test-` and sits directly under a scanned
   root. The scan never recurses, never follows a symlink, never touches a file.
2. The PID stamped into the name is not this process and is not running. An
   entry whose owner is alive is classified `owner_alive` and is unreachable by
   every reclaim path here — no age, no budget, no flag. PID reuse fails safe: a
   recycled PID makes an abandoned entry look alive, so it survives to a later
   pass. A name carrying *no* PID means unknown, never unowned.
3. The entry is at least an hour old.

The byte ceiling (2 GiB retained) relaxes step 3, and only step 3, for the
oldest entries that already passed step 2. An age window alone cannot bound a
directory accumulating hundreds of megabytes per kill at an unbounded rate.

## Release Artifacts

`homeboy release` copies every published asset into
`<artifact-root>/release/<repo>/<version>/` so a retry, a repair command, or a
deploy reaches the exact published bytes without a rebuild.

```bash
homeboy cleanup --include release-artifacts
homeboy cleanup --include release-artifacts --apply
```

`orphaned-artifact-bytes` cannot reach this store and never will. These
directories are referenced by durable release records, so that category
correctly inventories **zero** candidates against them. They are live, not
orphaned, which is why bounding them needs a policy of its own.

Deleting them is safe because every entry is a local copy of bytes already
published to a GitHub Release under an immutable tag. The remote copy is the
source of truth; the local one is a cache that avoids a rebuild. Losing an old
entry costs a download, not a release.

Two budgets apply, both **per repository**, and the stricter one wins:

- `retention.release_artifact_max_count` — versions retained per repository
  (default: 5).
- `retention.release_artifact_max_bytes` — retained bytes per repository
  (default: 2 GiB).

Both exist because per-release payloads span two orders of magnitude across
repositories. A count that preserves a small repository's whole history lets a
large one hold gigabytes; a byte ceiling that bounds the large one would
needlessly truncate the small one's history. Whichever limit a repository's own
payload size makes binding is the one that governs it.

Three rules constrain every removal:

1. **The newest release is never pruned.** Rank 0 for a repository always
   carries a retention reason, whatever the budgets say. A bound cannot empty a
   repository's directory — not even a `retention.release_artifact_max_count`
   of `0`.
2. **A release published within the last hour is never pruned.** The fixed floor
   covers an in-flight publication. Rank alone does not cover this: two releases
   cut back to back put the second at rank 1, past a tight count budget, while
   its publication is still running.
3. **Retention is monotone in age.** Once a repository's byte budget is
   exhausted every *older* entry is eligible too, so pruning a newer entry while
   keeping an older one is unreachable.

Reported bytes are **hardlink-corrected**. Each version directory holds its
payload under two names — a numbered durable copy and the canonical upload name
GitHub derives an asset name from — and those are the same inode, because
staging hardlinks first and only copies if the link fails. Summing `st_size`
across directory entries reports roughly **twice** the disk a removal returns.
Each version reports `size_bytes` (what a removal actually frees), the naive
`logical_bytes`, and the `hardlink_duplicate_bytes` difference, so the
correction is visible rather than something to trust.

`candidate_count` and `estimated_bytes` count genuinely removable versions only.
Each version's `eligible` is computed as `retention_reasons.is_empty()` and is
never assigned any other way, so a populated reason forces `eligible: false`
structurally and cleanup cannot advertise reclaim the apply path will not
perform.

## Automatic Retention

Starting the Homeboy daemon installs the bounded retention pass by default:

```bash
homeboy daemon ensure-running
```

The daemon registers the built-in `homeboy.retention` [workflow](workflow.md) cadence: every hour it admits one workflow instance whose single step runs `homeboy cleanup automatic-retention`, and it skips a slot while the previous instance is still running. No external timer is needed. Each pass is a workflow instance in the daemon job ledger (`homeboy runs list --kind workflow`); `homeboy workflow list` shows the cadence and its next due time. Cancel the cadence to opt out:

```bash
homeboy workflow cancel homeboy.retention
```

To change its cadence, register your own definition with the id `homeboy.retention` (for example a copy with `"every": {"interval": "6h"}`) through `homeboy workflow run <file>`. The daemon never replaces an operator's registration or opt-out when it starts. Each pass first reconciles stale agent-task records, then applies the existing terminal-run, unreferenced metadata-payload, executor-evidence, orphaned-byte, runtime-temp, leaked-test-home, Cook-baseline, controller-scratch, controller-runtime, shared-Cargo, and reconstructable repo-artifact cleanup policies. Leaked test homes are unattended for the reason they exist: the process that would have cleaned up after itself was killed, so nothing reclaims them by hand.

Repo-artifact retention uses the manual sweep's registry-first discovery across controller-accessible registered workspace roots, without running `git worktree list` in each repository. It only reclaims artifacts from Homeboy-owned checkouts, in worktree path order as they are measured, subject to `retention.limit` and the phase deadline. It keeps the `retention.reconstructable_artifact_days` floor unless available space falls below the configured `retention.reconstructable_artifact_reserve_bytes`. The `repo_artifacts` output reports `inspected_count` (artifact paths), `inspected_worktree_count`, reclaimed bytes, and `next_cursor` when there is more to scan. The controller saves that cursor with its coordination record and clears it at the end of the inventory so the next pass starts a fresh sweep.

Automatic retention also prunes remote lab workspaces and runner binary caches: both accumulate on hosts an operator rarely inspects, and both are cursor-paginated and age-floored, so they fit the pass's wall-clock budget. A disconnected or failing runner degrades only its own category. Runner downloads and task worktrees remain outside unattended scope, because both can hold inputs or uncommitted work that is still live. Cargo retains its configured aggregate byte budget and active-lease predicate. The controller, the shared-Cargo pass, and the runtime-temp pass each admit one pass at a time through an exclusive lease in the observation store (namespace `automatic-retention`, keyed `controller`, `cargo-target`, and `runtime-temp`); a pass whose process died is reaped by its recorded process identity. Each keeps its last-run status and resume cursor as a coordination record under the same key, reported as `state_key`. The controller returns `homeboy cleanup automatic-retention` as the exact resume command.

Every reclaiming phase of a pass — repo-artifact retention, each aggregate category, the shared-Cargo owner, and the runtime-temp owner — is one slot in a single rotation that shares the one `retention.automatic_retention_max_run_seconds` budget, measured from the first phase. A phase starts only while the remaining budget covers the minimum it needs; once one phase is deferred, every later phase is deferred too. Each started phase is capped at `retention.cleanup_category_max_seconds`, and a phase that finishes early returns its unused time to the phases after it. The controller record's cursor names the first deferred phase, and the next pass starts there, so a phase that drains its share cannot starve the phases after it on every pass. The output's `rotation` object lists the phases that `ran`, the phases that were `deferred`, and `next_phase`. A category the budget did not start is reported with `outcome: "deferred"` and the reason, never as a 0 ms timeout; a deferred phase leaves the pass `partial`, not failed.

If another cleanup holds the controller-scratch, terminal-run, or runtime-temp cleanup lock, the category reports `deferred` with the reason and a continuation command. Other categories still get their turns under the existing pass budget. A pass with only lock deferrals is `partial`, not a workflow failure; other errors still fail the affected category.

Automatic passes resume each category from its last saved position. A complete walk clears that position; a failed or deferred category keeps it. The hourly and daemon storage passes keep separate positions. Terminal-run retention starts a fresh walk if its saved cursor is invalid or was created under a different age policy. This does not change manual `--cursor` continuations. Controller scratch still checkpoints in its own index, and remote Lab workspaces, repo artifacts, shared Cargo targets, and the dedicated runtime-temp pass keep their existing cursors.

`cleanup automatic-retention` returns a summary sized for the workflow's 256 KiB step-output limit. Counts, byte totals, phase outcomes, and progress describe the pass, not just the displayed rows. Detail arrays use the shared cleanup budget (up to 20 rows or 64 KiB per array), with `omitted_items` in each applicable `<field>_truncation` object. Large combined results may show fewer examples. A `partial_failure` summary names the first cause, with the operation, path, and OS error when available for an I/O failure. Runtime-temp entries that vanish before inspection are skipped, not counted as removals. Open `detail_file` on the controller for the complete evidence from that pass, without rerunning cleanup. In the built-in workflow this file is next to the step output; standalone runs save it under the artifact root's `automatic-retention` directory.

Terminal agent-task convergence also runs bounded reconstructable artifact retention over controller-accessible task workspace roots. It is best-effort: inaccessible roots and retention failures are retained as terminal evidence while aggregate persistence continues. Later scheduled retention reevaluates registered roots after the age floor expires.

## Runner Binary Caches

Runner refresh and dev-sync create managed Homeboy binary slots below each runner workspace root. Inventory or reclaim stale slots through the aggregate cleanup surface:

```bash
homeboy cleanup --include runner-binary-caches
homeboy cleanup --include runner-binary-caches --apply
```

The aggregate emits one category per configured runner and uses direct local or SSH execution, so a disconnected runner daemon does not block cleanup. The specialist command is `homeboy runner cache-prune <runner> [--apply]`. Slots must be at least 24 hours old. Any slot targeted by the configured binary, a runner-service controller link, or `~/.local/bin/homeboy` is preserved, as are process-owned slots, symlinks, malformed or interrupted layouts, unrecognized names, and entries that change between inventory and apply. See [`runner cache-prune`](runner.md#cache-prune) for the recognized layouts.

## One retention policy, many entry points

Cleanup is reachable through the aggregate planner (`homeboy cleanup --include
<category>`) and through a set of category specialists. Every one of them is a
delete path, so every one of them resolves its retention window through a single
policy — `homeboy_core::cleanup::resolve_cleanup_policy`. The resolved policy is
echoed as `retention` in the JSON output of the aggregate and of each specialist
that has one, so a report can never describe a window the deletion did not
apply.

| Category | Specialist | What it deletes | Ownership proof | Age / liveness rule |
| --- | --- | --- | --- | --- |
| `repo-artifacts` | `homeboy cleanup artifacts` | Declared reconstructable build/install trees in repo worktrees | Built-in path table plus repo/extension declarations, resolved only beside a matching install scope | `--min-age-days` composed with any declaration floor (stricter wins); Git-tracked or dirty trees and active task worktrees preserved |
| `cook-baselines` | — (aggregate only) | Linked worktrees under `artifacts/cook-baseline/` | Cook-owned layout, Git registration, and no live Cook or run using the checkout | Fixed 24h `HEAD`/reflog idle floor. The sweep can finish an interrupted removal if the only Git status entries are unstaged deletions of tracked files; it keeps worktrees with any other changes or a stash. Terminal release still requires a clean worktree. The sweep reports `unpreserved_human_commit` for commits not on a remote-tracking ref or preserved by a candidate ref, except known Homeboy-authored snapshots and candidate commits. Part of unattended retention |
| `task-worktrees` | `homeboy worktree cleanup --cleanup-branches` | Registered task worktrees and their branches, plus linked worktrees with no record found by `git worktree list` in each configured component checkout | Worktree registry membership; for unrecorded worktrees, Git proof that nothing would be lost | Unmerged branches preserved unless explicitly allowed; an unrecorded worktree must be clean, have no untracked non-ignored files, no unpushed commits, and no stash, and its `HEAD` must be idle past the fixed 24h floor. Apply runs `git worktree remove` (never forced), then `git worktree prune`. Every candidate, recorded or unrecorded, is measured, so `estimated_bytes` and `reclaimed_bytes` report what removal frees; a measurement the deadline cut short is a lower bound |
| `gate-inputs` | `homeboy cleanup --include gate-inputs` | Stored gate inputs, provider fixtures, provider evidence, and abandoned staging copies | Uses `retention.terminal_run_days` (or `--older-than-days`), with a one-day minimum. Publishing or reusing provider evidence refreshes its last use; older unstamped evidence ages from its entry mtime. Evidence staging is swept only when no copy is in progress. The daemon runs the same sweep. |
| `terminal-runs` | — (aggregate only) | Terminal observation records, their artifact bytes, and lifecycle directories; run directories with no row and Cook directories whose attempts are all gone | Durable run row in a terminal state; for directories, no row (runs) or a settled Cook with no live run, continuation, or driver lock | Uses the effective run age below; unsafe local artifact paths keep the run |
| `persisted-run-artifacts` | — (aggregate only) | Unreferenced metadata-payload files and agent-task executor evidence | No surviving store reference to the payload, or a directory in the executor-evidence root | Payloads are swept by reference, not age. Executor evidence uses the separate P30D policy below |
| `orphaned-artifact-bytes` | — (aggregate only) | Two crash-residue name families under the artifact root | Name shape from a single private constructor plus a parsed UUID; the database is deliberately **not** consulted | Fixed 24h floor, not operator-overridable; a failed size measurement changes the verdict in neither direction |
| `runner-downloads` (opt-in only) | `homeboy runs artifact cleanup-downloads` | Cache directories under `<artifact-root>/runner` | Canonical `<runner-id>/<run-id>` shape emitted by the single writer, **plus an explicit `internal_fetch` intent marker** (or no marker at all, under `--include-untagged`); the database is deliberately **not** joined | Fixed 24h floor over the *newest* byte in the cache directory, plus a non-terminal-run veto; an unreadable or `operator_pull` marker always retains, and an absent marker retains unless `--include-untagged` is passed. Narrowed by `--runner`/`--run-id`, which never waive the predicate |
| `runner-binary-caches` | `homeboy runner cache-prune <runner>` | Unselected managed Homeboy binary slots on a runner | Content-addressed `homeboy-<sha256>`, refresh checkout `homeboy-<ref>`, or `dev/<16-hex>` slot with a regular expected binary | 24h floor; slots targeted by the configured binary, any runner-service link, or `~/.local/bin/homeboy`, process-owned slots, symlinks, and malformed layouts preserved; protections revalidated immediately before removal |
| `remote-lab-workspaces` | `homeboy runner workspace prune <runner>` | Orphaned Lab workspaces and abandoned source-transfer stages | Workspaces are scoped to `_lab_workspaces`; an exact terminal owner run and `delete_on_success` lease can make a workspace reclaimable even if its controller-side source still exists. Transfer stages are scoped to reserved names under `.homeboy-tmp` and checked separately for liveness. | 24h floor; pending apply-back, unexpired TTL, or unproven workspace liveness retains. Legacy transfer stages have an additional seven-day floor and require process and open-file checks. Each Lab workspace root this host materialized into, or ran a daemon job in, is also inventoried as a local `lab-host-<id>` runner, with no runner config needed, whichever controller dispatched the work. There, a workspace that records a job or run is reclaimed once that job is terminal in this host's own records and past the age floor, whether it succeeded or failed; active jobs, live claims, and jobs this host does not know keep it, with the reason. Apply does not measure those trees first, so it reports no reclaimed size for them. Candidates name their `owner`, and the category reports `estimated_inodes` and `reclaimed_inodes` next to bytes. `homeboy runner lifecycle <runner> --workspace <path>` reports one workspace's owner, its state (`reclaimable`, `retained`, or `unknown`), and the reason. See [workspace prune](runner.md#workspace-prune). |
| `runtime-tmp` | `homeboy self cleanup-runtime-tmp` | Orphaned Homeboy runtime temp entries | Owner id recorded in the entry | `retention.runtime_tmp_days` plus byte/count budgets; entries whose owner process is running are preserved |
| `leaked-test-homes` | — (aggregate only) | Isolated test homes abandoned by killed test processes, under `$TMPDIR`, `/tmp`, `/var/tmp`, `/dev/shm` | `hb-test-<pid>-` filename marker directly under a scanned root, plus a liveness probe on that PID; the database is deliberately **not** consulted | Fixed 1h floor, not operator-overridable, plus a 2 GiB retained-byte ceiling that relaxes the floor for the oldest *abandoned* entries only. A running owner, an unrecorded owner, a symlink, and a non-directory are all unreachable |
| `release-artifacts` | — (aggregate only) | Superseded durable release copies under `<artifact-root>/release/<repo>/<version>/` | Version directory under a repository directory in the release store; the database is deliberately **not** consulted. `orphaned-artifact-bytes` cannot reach these — they are referenced by durable release records and correctly inventory as zero orphans | `retention.release_artifact_max_count` (default 5) and `retention.release_artifact_max_bytes` (default 2 GiB), both per repository, stricter wins. The newest release of every repository is structurally unreachable, a fixed 1h floor covers an in-flight publication, and retention is monotone in age. Sizes are hardlink-corrected, so the numbered and canonical copies of one payload are billed once |
| `controller-scratch` | — (aggregate only) | Released controller scratch resources, including ephemeral attempt Git worktrees | Scratch index ownership with pid liveness; a linked worktree is proved by Git's own two-way `.git`/`gitdir` pointers, never by a database join | Released leases use `retention.controller_scratch_recovery_days` (14); interrupted and orphaned leases retain their separate safety window. `--older-than-days` overrides lease age, not recovery artifact age. A linked attempt worktree is additionally retained unless every commit reachable from its HEAD is already reachable from a branch, tag, or remote-tracking ref in its source repository. Removal goes through `git worktree remove`; a worktree that cannot be unregistered is reported and retained, never deleted behind Git. A terminal attempt's checkout is preserved before removal as `commits.patch` plus tracked changes and untracked files up to 4 MiB in total (smallest first); untracked files over that bound are listed (paths and bytes) in the recovery record as `omitted_untracked`, the record and the `preserved_workspaces` entry are marked `partial`, and `partially_preserved_workspace_count` counts them. Once a run's last lease is removed, its empty `attempts/<run>/` directory is removed too Also owns `<artifact_root>/controller-scratch-recovery/<run>`: reclaimed once the run is terminal, none of its leases remain on disk, and it is older than `retention.controller_scratch_recovery_days` (14); `--older-than-days` does not apply to it. Dependency and build trees inside a retained workspace do not wait for that window; see [Controller Scratch](#controller-scratch) |
| `shared-cargo-targets` | — (aggregate only) | Shared Cargo target stores | Directories under the resolved shared Cargo target root | `retention.shared_store_days` and byte budget for lifecycle-backed stores; stores without a last-used record must pass the mtime idle floor. Active leases and locks protect stores |
| `caller-cargo-targets` | — (aggregate only) | Cargo target directories Homeboy did not create, under the OS temp dir, the runtime temp root, controller scratch, and the parent directories of registered component checkouts (at most 4 levels deep), plus the XDG cache dir and `$HOME` (at most 2 levels deep, hidden entries skipped, `.rustc_info.json` required) | Cargo's `CACHEDIR.TAG` signature plus a Cargo layout (`debug/`, `release/`, or `.rustc_info.json`); targets inside a Git worktree (owned by `repo-artifacts`) and Homeboy-managed stores (owned by `shared-cargo-targets`) are never candidates | Fixed 24h idle floor over the newest top-level entry and `.fingerprint` mtime. A running process whose `CARGO_TARGET_DIR` names the target, a held `.cargo-lock`, and a registered caller-owned explicit target all retain. Not part of unattended retention |

`terminal-runs` and the operator command `homeboy runs artifact cleanup-persisted` measure age from when the run finished. Passed runs age out after 7 days; high-volume internal kinds (`cli-invocation`, `cleanup`, `cleanup.artifacts`, `daemon-pass`) still age out after 2 days. Failed, cancelled, and interrupted runs otherwise use the configured window. The shortest matching window wins and never exceeds `retention.terminal_run_days`. `--older-than-days` replaces all age rules without bypassing ownership protections for active worktrees, open Cooks, pending recovery, open PRs, or candidates no PR carries. A run whose PR merged or closed is released, unless it holds a candidate that PR was not shown to carry; a PR whose state GitHub does not confirm keeps its run. Each pass asks GitHub about a PR at most once.

In aggregate and automatic cleanup, `terminal-runs` owns run rows and their
stored artifacts. `persisted-run-artifacts` does not scan artifact rows. It
sweeps unreferenced metadata payloads and applies the fixed `P30D` TTL to directories
under `artifacts/agent-task/executor-evidence`, measured from each run directory's
modification time. Only terminal or orphaned evidence is eligible; a run with a
non-terminal or unrecognized status keeps its evidence regardless of age. This
applies to both `cleanup --apply` and `cleanup automatic-retention`;
`--older-than-days` does not override this TTL. The category counts both
payload files and evidence directories and reports their logical file bytes
in `estimated_bytes` for the plan and `reclaimed_bytes` for successful
removals, without following symlinks.

### Why the specialists still exist

A specialist survives only when it accepts a *narrowing* argument the aggregate
cannot express, or when it is the operator escape hatch for a policy the
aggregate deliberately never applies:

- `cleanup compact-store` — explicitly reclaim free pages and enable incremental vacuum while offline.
- `cleanup artifacts` — `--path`, `--all-worktrees`, `--self`, `--temp-root`, `--sort`,
  `--merged-only`, `--min-age-days`, `--include-active-worktrees`.
- `runs artifact cleanup-persisted` — `--run-id`, `--kind`, `--type`,
  `--run-kind`, `--component`.
- `runs artifact cleanup-downloads` — `--runner`, `--run-id`.
- `runner workspace prune` / `runner cache-prune` — per-runner targeting plus
  `--passes`/`--cursor` pagination against a single remote host.
- `self cleanup-runtime-tmp` — `--prefix`.

`homeboy cleanup --include terminal-runs` is the only surface for
terminal observation-record retention.

What is *not* a reason for a specialist to exist is a retention window. Those all
resolve through the shared policy now.

### Fail-closed rules

- An unset flag means "use the configured value", never a command-local literal.
- `--runtime-tmp-managed-older-than-days` narrows only metadata-backed runtime
  temp entries. Unmanaged entries keep `retention.runtime_tmp_days`, so an age
  override never turns unknown ownership into deletion authority.
- A negative window or non-positive limit is rejected on every entry point,
  including when it arrives from configuration rather than from an argument.
- A record budget that cannot be represented resolves to zero inspected records,
  never to an unbounded sweep.
- Sizes and liveness probes are advisory. They rank and explain; they never
  prove ownership, and a failed measurement moves a verdict in neither
  direction.
- `terminal_only` on persisted-artifact cleanup is not operator-overridable:
  releasing evidence for a run that is still executing, or whose state cannot be
  read, is data loss rather than a retention preference.
- The `runner-downloads` age floor is likewise not operator-overridable, and the
  category is excluded from the bare sweep (below).

## Why `runner-downloads` is opt-in only

A bare `homeboy cleanup --apply` sweeps every category *except*
`runner-downloads`. Pass `--include runner-downloads` to reach it.

Every other category reclaims bytes Homeboy produced as a byproduct of its own
work: build targets, scratch, temp trees, crash residue, remote workspaces.
`<artifact-root>/runner` is different in kind. One writer produces the whole
tree — the default output path of
`homeboy_lab_runner::evidence::download::download_remote_artifact` — and every
caller of it is a fetch someone asked for: `homeboy runs artifact get`, `homeboy
runs artifacts <run-id> --pull`, `lab apply`, evidence mirroring, and the HTTP
artifact endpoint. `runs artifact get` then hands that exact path back as the
location of the operator's file.

The predicate above keeps a bare sweep from deleting artifacts an operator
pulled seconds earlier.

The writer also records *why* each cache directory exists. It
writes a `.homeboy-download.json` sidecar inside the cache directory holding the
strongest claim made on it, and cleanup reads it:

| marker | verdict |
| --- | --- |
| absent | retain — untagged bytes are treated as operator-owned |
| unreadable or unparseable | retain |
| `operator_pull` | retain |
| `internal_fetch` | eligible; the age floor and the liveness veto still decide |

Only an explicit `internal_fetch` relaxes anything, and operator ownership is
sticky: a cache directory that has served one operator pull never downgrades. In
practice this means **every untagged cache directory is retained**, because
none of them carries a marker. That is deliberate — the
alternative is inferring intent from bytes that never recorded it — and it means
`--include runner-downloads` reclaims nothing until internal fetches have been
re-run against the tagging writer. The bytes stay visible in
`cleanup retained-storage` and in the per-row `intent` field the whole time.

### Draining the untagged backlog: `--include-untagged`

Retaining untagged bytes forever is the right default and the wrong terminal
state — the untagged backlog only grows, and nothing else will ever reach it.
`--include-untagged` is the explicit operator opt-in that makes the
`absent` row above eligible:

```sh
homeboy cleanup --include runner-downloads --include-untagged
homeboy cleanup --include runner-downloads --include-untagged --apply
```

It widens *what* is eligible, and nothing else:

- The **default is unchanged.** Without the flag, untagged still fails closed,
  and its retain reason now names the flag that would release it.
- The **age floor still applies.** `--include-untagged` never lowers the fixed
  24h floor; a stale untagged cache beside a fresh one is still decided per
  directory, on the newest byte in each.
- **`operator_pull` is still never reclaimable.** The flag is about *unrecorded*
  intent, not about overriding a recorded operator claim.
- An **unreadable marker still retains.** A marker that exists but will not parse
  may be an `operator_pull` whose bytes on disk went bad, so uncertainty about a
  *present* marker is not what this widens.
- The **liveness veto is still honoured.** A non-terminal run claiming the
  `<run-id>` retains its cache, flag or no flag.

The plan says so: the sweep reports `include_untagged: true`, and every row it
releases under the opt-in carries a reason naming it rather than the
internal-fetch reason. The flag is off in the unattended retention pass and in
the degraded (store-shut) sweep — widening a delete predicate is a decision an
operator makes at a terminal, and there is nobody there to make it.

The category stays out of the bare sweep for now. Re-evaluating that is a
separate decision with its own evidence, once the backfill window has passed;
being absent from a default sweep is cheap and reversible, and a wrong delete is
neither.

The bytes stay fully visible: `homeboy cleanup retained-storage` accounts for
them in two halves (what a sweep would reclaim, and what it is holding on to)
and names `homeboy cleanup --include runner-downloads` as the reclaim command.
