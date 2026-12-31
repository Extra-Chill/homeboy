# Cook gate overlap and timing

Cook warns at admission when visible gate declarations include both a
`review lint` command and a direct `cargo fmt` or `cargo check` command. The
warning is printed and persisted as `cook_gate_overlap_warning` run metadata.
Private commands are not inspected for this public warning.

The policy is **warn, not dedupe**. Rust lint extensions commonly run fmt and
clippy, but extension versions, package selection, target selection and
`--locked` constraints can differ. Every declared command remains part of the
verification contract. Compare the extension's actual checks with the declared
Cargo command before removing an overlapping gate from a recipe.

Local gate timing records admission under `stage.local_gate_admission` and
execution under `gate.<command>`. `roundtrip.gate.<command>` measures the whole
controller call, including placement, queueing and retries. For local execution
cost use the `gate.*` spans, not roundtrip spans. Remote roundtrip spans likewise
must not be interpreted as process execution cost; remote process telemetry
belongs to the runner's gate report.

A direct `cargo fmt` gate (including a shell gate with an optional `set -e`
prologue) skips managed target setup. Mixed and unrecognized commands keep
managed target handling.

Compiling gates lease reusable targets by repository and Cargo compatibility.
Each slot has one writer. An eligible Homeboy-materialized checkout is
atomically exchanged into the slot's fixed `source` directory beside `target`.
The gate runs there, while its original checkout path remains usable through a
symlink. The exchange is reversed before either lease is released, or recovered
by the next slot holder if the gate process was interrupted. The slot remembers the
content and mtime of each tracked or non-ignored source file from its last
confirmed gate. Identical files recover their saved mtimes; edits and reverts
get a new mtime even if the checkout arrived with older timestamps. A completed
process tree can confirm timestamps regardless of the gate verdict, but only
if input paths, contents, and mtimes are unchanged. Cargo still rebuilds any
crate without a fresh artifact, including a crate that failed to compile.
Interrupted and source-mutating gates do not confirm their timestamps.

Gates use a cold private target at the original working directory if no slot
is safe to reuse, including for linked worktrees, caller-owned checkouts, and
filesystems that cannot exchange the paths. Cleanup excludes the candidate from
cache size and never evicts a slot that still holds a candidate.
Acquisition-time eviction keeps a budget of idle reusable stores sized for the
pool slots plus one warm base cache. Idle single-use targets, including
run-private provider targets, are removed on the next eviction pass without
counting against that budget. A held lock or fresh lease still protects a target.

`cargo_target.seed` records target preparation on the Cook timeline, including
for gates dispatched to Lab. Its write-byte field counts artifact bytes copied
into the target, not filesystem metadata writes, Rust download-cache setup, or
bytes written by the gate command itself. Linux Lab receipts separately report
process write bytes across gate environment setup and command execution.
