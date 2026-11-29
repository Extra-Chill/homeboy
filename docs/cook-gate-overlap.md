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
Each slot has one writer; when both slots are busy, a gate starts with a cold
private target rather than waiting. Switching candidate trees invalidates
workspace fingerprints while leaving dependency artifacts available to Cargo.
Cargo can still invalidate units when build scripts watch absolute paths in an
older checkout. The pool is subject to the usual shared Cargo target retention
policy. Provider and other managed builds retain their separate cache policy.

`cargo_target.seed` records target preparation on the Cook timeline, including
for gates dispatched to Lab. Its write-byte field counts artifact bytes copied
into the target, not filesystem metadata writes, Rust download-cache setup, or
bytes written by the gate command itself. Linux Lab receipts separately report
process write bytes across gate environment setup and command execution.
