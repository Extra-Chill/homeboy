# Scratch

Owned scratch space for jobs, verification, replay, proof, and recovery. Use it
instead of an ad hoc path such as `~/Developer/artifacts` or `~/.nr` so Homeboy
can track and reclaim the bytes.

Cook provider attempts, deterministic gates, and runner jobs automatically get
private scratch on the runtime data volume, exposed as `TMPDIR`, `TMP`, and
`TEMP`. Homeboy releases it when the execution ends normally. If the supervisor
is gone, runtime retention can reclaim the scratch one day after allocation.
Scratch transferred to durable job custody instead gets a seven-day lease.
Write files that must outlive the job to a declared artifact location instead.

```sh
dir=$(homeboy scratch allocate --owner 'issue-123' --purpose 'paired proof' --ttl 2d | jq -r .data.allocation.path)
homeboy scratch list
homeboy scratch pin <id> --reason 'evidence linked from issue-123'
homeboy scratch unpin <id>
homeboy scratch release <id>
```

- `allocate` creates a directory under the runtime-temp root. Before the path is
  returned, its owner record holds the lease: `owner` (the issue, run or
  session), `purpose`, and `expires_at` (now plus `--ttl`, which defaults to
  `3d`).
- `list` reports every allocation on this host, with its size and whether
  cleanup may remove it now.
- `pin` keeps an allocation past its TTL while a tracker or run still references
  it. `unpin` returns it to its TTL.
- `release` deletes an allocation immediately, whether or not it is pinned.

Allocations are runtime-temp owners with producer `scratch`.
`homeboy cleanup retained-storage` reports them under `runtime_tmp`.
Runtime-temp cleanup, including `homeboy cleanup automatic-retention`, keeps an
allocation while it is unexpired or pinned. It also keeps process-owned
workload scratch past its TTL if the original supervisor is still running or
its identity cannot be verified.

Scratch is local to the host that runs the command. On a runner, run it there:
`homeboy runner exec <runner> -- homeboy scratch allocate ...`.
