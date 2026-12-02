# `homeboy rig`

Manage local dev **rigs**: reproducible multi-component environments that can start services, prepare checkouts, and run health checks.

## Synopsis

```sh
homeboy rig <COMMAND>
```

## Overview

A rig is a named environment spec. Local rig configs live at `~/.config/homeboy/rigs/<id>.json`; package-installed rigs are linked or copied into that same flat config path so every command uses one lookup model.

Use rigs for local environments that otherwise become wiki runbooks: Studio plus Playground, WordPress core plus Gutenberg, a sandbox plus tunnel, or any setup where multiple repositories and services must be moved together.

```text
rig package / local spec
        |
        v
~/.config/homeboy/rigs/<id>.json
        |
        +-- rig up     -> services, git/build/patch/check steps, symlinks
        +-- rig check  -> health/preflight report
        +-- rig down   -> teardown
```

## Command Surface

| Command | Purpose |
|---|---|
| `list` | List declared rigs. |
| `show <id>` | Print one rig spec as JSON; `--resolved <rig.json>` resolves a rig file's inheritance chain. |
| `up <id>` | Run the rig's `up` pipeline. Idempotent: re-running it repairs declared drift. |
| `check <target>` | Run the rig's `check` pipeline and report all failures; `--static` lints without touching the environment. |
| `down <id>` | Run the rig's `down` pipeline and stop managed services. |
| `status <id>` | Show running services and last `up` / `check` state. |
| `install <source>` | Install rigs from a local package path or git URL; `install list`, `install update`, and `install remove` manage installed sources. |

Removed subcommands answer with a typed `command.removed` error naming their replacement:

| Removed | Replacement |
|---|---|
| `rig lint` | `rig check <target> --static` |
| `rig package lint` | `rig check <package> --static --all` |
| `rig repair` | `rig up <id>` |
| `rig materialize` | `rig show <rig.json> --resolved` |
| `rig update` | `rig install update` |
| `rig sources` | `rig install list` / `rig install update --source` / `rig install remove` |
| `rig release-lock` | `homeboy runs resources --release-lock <rig>` |
| `rig artifact register` | `homeboy runs artifact register` |
| `rig app` | None; no rig package declares an app launcher. |

All subcommands support `--output <path>` for structured JSON output in addition to stdout.

## Local Lifecycle

### `list`

```sh
homeboy rig list
```

Lists every rig config currently visible under the Homeboy config directory.

### `show`

```sh
homeboy rig show studio
homeboy rig show ./packages/example/rigs/example/rig.json --resolved
homeboy rig show ./custom/rig.json --resolved --source-root ./custom
```

Prints the resolved rig spec. This is the fastest way to inspect a package-installed rig without opening the linked source file manually.

`--resolved` reads the `rig.json` at the target path instead of an installed rig
ID. It is the public read-only contract for package tooling that needs
Homeboy's canonical inheritance behavior. Its JSON result has this stable shape:

```json
{
  "variant": "materialize",
  "payload": {
    "command": "rig.show.resolved",
    "rig": { "id": "example" }
  }
}
```

`payload.rig` is normalized JSON after recursive `extends`, deep object merge,
`$append`, and `$merge_by` processing. It has no `extends` field or merge
directives. The default source root for the standard `rigs/<id>/rig.json`
package layout is the package root, so package-level templates resolve without
an extra flag. For any other layout, the default is the `rig.json` directory;
pass `--source-root` to select a wider permitted boundary. Inherited templates
must stay inside that source root.

Library consumers can use `homeboy::core::rig::materialize_rig_spec_with_default_source_root`
for the same default-root policy, or `materialize_rig_spec` when their caller
supplies an explicit boundary. The CLI JSON envelope is the public
machine-readable interchange contract.

### `up`

```sh
homeboy rig up studio
```

To run the package in a specific worktree without installing it or changing the
host-wide registration, pass its package root:

```sh
homeboy rig up studio --source ./worktrees/studio-feature
```

The directory must contain `rig.json` or `rigs/studio/rig.json` for the
requested ID. Templates and `${package.root}` resolve from that package, and a
missing or invalid local rig is an error, not a fallback to the installed rig.
Without `--source`, `up` still uses the installed rig. `--source` is local-only
and cannot be combined with `--runner`, `--placement lab`, or `--dry-run`.
It selects the spec for this invocation; rig state and resource leases are not
isolated per worktree.

Run a component at a PR head, branch, or SHA without changing its registered checkout:

```sh
homeboy rig up preview --ref app=https://github.com/owner/repository/pull/42
homeboy rig up preview --ref app=42 --ref api=feature-branch
```

`--ref COMPONENT=REF` is repeatable (one override per declared component). It
wins over the component's `ref`, then `default_ref`; without any ref the existing
path resolution is unchanged. PR URLs and numbers fetch `refs/pull/<n>/head`
from the base repository, so fork PR heads work without adding fork remotes.
Spec-level refs materialize on local `up` too.

Homeboy fetches the current head into a detached Git worktree under its config
root's `worktrees/rig-refs/<repository-key>/<sha>`. An unchanged head reuses the
worktree; a pushed head gets a new path. `${components.<id>.path}` resolves to
that worktree for all pipeline and service expansion in this invocation. The
installed spec and registered checkout are not rewritten. `rig up` JSON and
`rig status` include `component_refs` with the requested/resolved ref, PR number,
head SHA, base repository, GitHub head repository (fork included), and worktree
path. GitHub PR resolution uses the existing `gh` authentication. When the
selected worktree changes, previously supervised rig services are stopped before
the `up` pipeline starts them at the new head.

Retention is explicit: `rig down` stops services but retains these checkouts for
reuse and inspection. After stopping users of a checkout, remove it with
`git -C <registered-checkout> worktree remove <reported-worktree-path>`; Git
refuses dirty removals unless explicitly forced. Homeboy never automatically
prunes checkouts that may hold uncommitted build/test artifacts.

Runs the `up` pipeline. `up` is idempotent, so it is also the repair command:
re-running it re-applies its declared steps, relinks drifted symlinks, and
recreates or relinks shared paths this rig owns. It never replaces a shared-path
symlink, file, or directory this rig did not create. Mutating rig commands acquire a resource lease first when the rig declares `resources`, so two active rig commands cannot mutate the same declared paths, ports, process patterns, or exclusive tokens at once.

`rig up` also participates in resource-policy warnings. If the machine is
already warm or hot, Homeboy warns on stderr before adding more load. The warning
is advisory only; use global `--placement local` when the extra pressure is expected.
Persistent `rig up` is local-only for Lab offload: its services, leases, ports,
and paths cannot be mirrored safely. A rig with `"lifecycle": {"mode": "disposable"}`
can run `rig up` on the Lab; it must not declare services. Disposable pipelines
boot a throwaway environment, write artifacts, and exit.

`rig up` accepts repeatable `--setting KEY=VALUE` (strings) and
`--setting-json KEY=JSON` (typed values). Commands receive their merged object as
`HOMEBOY_SETTINGS_JSON`; JSON overrides take precedence over string settings.

For command-only rigs, agents can ask Homeboy for a portable runner plan instead
of materializing the rig locally:

```sh
homeboy --runner homeboy-lab rig up script-matrix --dry-run
```

The plan emits equivalent `homeboy runner exec <runner-id> ...` commands for each
`kind: "command"` step. It refuses rigs with services, declared resources,
symlinks, shared paths, or typed pipeline steps so local service stacks still stay
on the local `rig up` path.

The pipeline can start services, run typed `git` / `build` / `extension` steps, apply idempotent local patches, create symlinks/shared paths, run declared `lifecycle` phases, and run checks.

A `kind: "lifecycle"` step executes one phase of a declared
`homeboy/lifecycle-contract/v1` — that is how a rig provisions a disposable
workload and gets back a handle to it. Captured handles land in rig state, so a
later step or a `teardown` step in the `down` pipeline can address the
environment the runtime created. See [`lifecycle`](rig-spec.md#lifecycle).

### `check`

```sh
homeboy rig check studio
homeboy rig check studio --static
homeboy rig check ./packages/studio --id studio --static
homeboy rig check ./packages --static --all
homeboy rig check ./packages/studio/rigs/studio/rig.json --static --all
```

Runs the `check` pipeline and reports every failing step instead of stopping at the first failure. Use this as the preflight for a local environment.

`--static` runs env-independent rig package lint only: conflict markers, JSON
validity, and `extends` template materialization, plus materialized rig-spec
contract checks. It does not run requirements, component checkout probes,
services, or live `check` steps, so CI can validate rig packages before a full
environment exists. Add `--all` to lint every rig and package-level manifest
under a local package directory, or under the package that owns a `rig.json`
path.

### `down`

```sh
homeboy rig down studio
```

Runs the `down` pipeline, cleans rig-owned shared paths, and stops declared services. `external` services are adopted rather than spawned, so `down` can recycle stale daemons that were started by another tool.

### `status`

```sh
homeboy rig status studio
```

Reports service PIDs, stale service state, and last recorded `up` / `check` timestamps from the rig state directory.

## Package Lifecycle

### `install`

```sh
homeboy rig install https://github.com/example-org/homeboy-rigs.git//packages/studio --id studio
homeboy rig install ./packages/studio
homeboy rig install ./packages/studio --reinstall
homeboy rig install https://github.com/example-org/homeboy-rigs.git//packages --all
```

Installs rigs from a local directory or git-backed package. Package discovery accepts either a single `rig.json` or a package layout with `rigs/<id>/rig.json`.

Use `--reinstall` when the intent is to explicitly refresh an existing matching rig install from the same package source. `rig install` still refuses user-owned conflicts, such as an existing rig config that declares a different ID. `--placement local` remains a separate global resource-policy choice and does not control install replacement behavior.

Git sources may include a Terraform-style `repo.git//subpath` selector. Homeboy clones the repository, records the selected package and spec paths, and discovers rigs from the selected subpath. Local package sources are linked in place and are updated outside Homeboy.

If multiple packages declare the same rig ID, the last successful install for that ID selects the package for Lab offload, even when the primary checkout declares the same ID. Lab verifies that the selected package still produces the recorded installed spec, and that the runner installed that same spec, before launching the workload. A linked package whose checkout moved, or whose package content changed, outside Homeboy stays selected and is reported as stale package freshness; if its spec no longer matches the recorded install, reinstall it with `homeboy rig install <package-path> --id <rig-id> --reinstall` before offloading. The package content digest covers only the selected package directory; installs recorded with an older whole-source-root digest keep verifying and are re-recorded automatically when the source root is unchanged. If the runner's Homeboy is too old to report the installed spec digest, Lab fails with `runner.capability_missing`; upgrade it with `homeboy runner refresh-homeboy <runner-id>`.

### `install list`, `install update`, `install remove`

```sh
homeboy rig install list
homeboy rig install list --stale
homeboy rig install list --rig studio --json
homeboy rig install list --source /path/to/package --output ./rig-sources.json
homeboy rig install update studio
homeboy rig install update --source example-org-homeboy-rigs
homeboy rig install update --all
homeboy rig install remove example-org-homeboy-rigs
```

`install list` defaults to a compact inventory of up to eight sources, with present sources first and a stale example when available. It reports active and stale source and rig counts for the selection, including rows not displayed. A source is stale if its package path is missing or any installed rig record is stale. Stale rows show a shell-ready cleanup command for the source package; removing a source affects **all** rigs installed from it, even when the listing is filtered to one rig.

Combine `--stale` with `--rig <id>` or `--source <id-or-path>` to narrow the listing. Use `--json` for the full structured selection on stdout or `--output <file>` to save it. The structured result retains package and rig details, including `source_status: "managed"`, `package_present`, and the paths and reasons behind stale records. Invalid source metadata is reported separately under `invalid`; it is excluded from the active/stale counts.

`install update` pulls git-backed package sources, refreshes Homeboy-owned installed rig specs, and reports source, before/after revisions, installed config path, and source spec path. Select exactly one of a rig ID (updates the package that owns it), `--source <id-or-path>`, or `--all`. Local linked sources are skipped by `--all` and error for single-rig updates because the source is already the editable checkout. If the user replaced an installed config file with their own file, update preserves that user-owned config and reports it as skipped instead of overwriting it.

`install remove` removes Homeboy-owned config links and metadata for one source package; it also removes cloned git packages, while linked local package directories are left in place.

## Active-Run Locks

Rig leases are run resources, so their diagnostics and release live under
[`runs resources`](runs.md):

```sh
homeboy runs resources --actionable
homeboy runs resources --release-lock studio
```

`--release-lock` releases a stuck active-run lock for a rig lease so a new local
run can proceed. Without `--force` it only releases a lease whose holder is
provably gone or past its TTL; `--force` reclaims a live but wedged holder's
guardrail and never stops the holder process. Normal `up`, `check`, and `down`
flows release their own locks.

## Command-Step Evidence

An observed rig command step registers local evidence with the enclosing run
through the runs evidence owner:

```sh
homeboy runs artifact register --kind <kind> --path <file-or-directory> [--schema <format-id>]
```

Homeboy collects registrations when it completes the run, including failed runs,
so leave the registered paths in place. The optional `--schema` identifies the
artifact's format and appears in the rig artifact index and `runs artifacts`
metadata.

## Minimal Example

```jsonc
{
  "id": "studio",
  "description": "Studio + Playground dev environment",
  "components": {
    "studio": {
      "path": "~/Developer/studio"
    }
  },
  "resources": {
    "ports": [9724],
    "process_patterns": ["wordpress-server-child.mjs"]
  },
  "services": {
    "tarballs": {
      "kind": "http-static",
      "cwd": "${components.studio.path}/dist/packages-for-self-hosting",
      "port": 9724,
      "health": { "http": "http://127.0.0.1:9724/", "expect_status": 200 }
    },
    "studio-daemon": {
      "kind": "external",
      "discover": { "pattern": "wordpress-server-child.mjs" }
    }
  },
  "pipeline": {
    "up": [
      { "kind": "service", "id": "tarballs", "op": "start" },
      { "kind": "service", "id": "tarballs", "op": "health" }
    ],
    "check": [
      { "kind": "service", "id": "tarballs", "op": "health" },
      {
        "kind": "check",
        "label": "daemon newer than CLI bundle",
        "newer_than": {
          "left": { "process_start": { "pattern": "wordpress-server-child.mjs" } },
          "right": { "file_mtime": "${components.studio.path}/dist/cli/index.js" }
        }
      }
    ],
    "down": [
      { "kind": "service", "id": "studio-daemon", "op": "stop" },
      { "kind": "service", "id": "tarballs", "op": "stop" }
    ]
  }
}
```

## State

Rig runtime state lives at `~/.config/homeboy/rigs/<id>.state/`:

- `state.json` records service PIDs, shared-path ownership markers, and last `up` / `check` timestamps.
- `logs/<service-id>.log` captures stdout/stderr for rig-managed services.

Package source metadata lives next to Homeboy's rig config directory so `rig install update`, `rig install list`, and `rig install remove` can tell which files are Homeboy-owned.

State is ephemeral. Deleting it makes the next command re-probe the environment; it is not the source of truth for the rig spec.

## See Also

- [rig-spec.md](./rig-spec.md) - full spec schema reference.
- [workload.md](./workload.md) - rig-pinned benchmark runs.
- [rig-matrix-axis-composition.md](../architecture/rig-matrix-axis-composition.md) - future design for derived rig variants.
