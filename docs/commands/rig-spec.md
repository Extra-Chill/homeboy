# Rig Spec Reference

JSON reference for rig specs loaded from `~/.config/homeboy/rigs/<id>.json` or installed from a rig package.

## Package Layout

A rig package can be a local directory or a git repository. Discovery accepts either shape:

```text
single-rig-package/
  rig.json

multi-rig-package/
  rigs/<rig-id>/rig.json
```

Install with:

```sh
homeboy rig install https://github.com/example-org/homeboy-rigs.git//packages/studio --id studio
homeboy rig install ./packages/studio
homeboy rig install ./packages --all
homeboy rig lint ./packages --all
```

For git sources, `repo.git//subpath` clones the repository root but discovers specs from the selected subpath. Installed source metadata records the package root, discovery path, linked/cloned ownership, and git revision so `rig update` and `rig sources` can refresh or remove the right files later.
`rig lint --all` is a safe package validation command: it checks JSON, template
materialization, and materialized rig-spec contracts without installing rigs or
touching component checkouts.

## Top-Level Fields

| Field | Type | Required | Description |
|---|---|---|---|
| `id` | string | No | Rig ID. If absent, the filename stem is used. |
| `extends` | string or array | No | Install-time template parents, resolved relative to the declaring `rig.json` and deep-merged before installation. |
| `description` | string | No | Human-readable description shown in `rig list` / `rig show`. |
| `components` | object | No | Map of component ID to `ComponentSpec`. |
| `services` | object | No | Map of service ID to `ServiceSpec`. |
| `symlinks` | array | No | List of `SymlinkSpec` entries. |
| `shared_paths` | array | No | List of dependency paths the rig may borrow from another checkout. |
| `requirements` | object | No | Typed rig preconditions and setup contracts: `executables`, `filesystem_assertions`, `dependency_materialization`, `broker_targets`, and extension-owned `extensions` entries. See [`requirements`](#requirements). |
| `resources` | object | No | Resource declarations used by active-run leases. |
| `pipeline` | object | No | Map of pipeline name to `PipelineStep[]`. |
| `bench` | object | No | Rig-pinned benchmark component/default-baseline settings. |
| `bench_workloads` | object | No | Rig-owned out-of-tree benchmark workloads keyed by extension ID. |
| `trace_workloads` | object | No | Rig-owned out-of-tree trace workloads keyed by extension ID. |
| `fuzz_workloads` | object | No | Rig-owned out-of-tree fuzz workloads keyed by extension ID. |
| `workloads` | object | No | Rig-owned out-of-tree workloads for any extension-declared workload kind, keyed by kind slug and then by extension ID. See [`workloads`](#workloads). |
| `bench_profiles` | object | No | Named benchmark scenario profiles keyed by profile name. |
| `bench_setting_presets` | object | No | Named bundles of benchmark setting overrides. |
| `app_launcher` | object | No | Optional desktop launcher wrapper config. |

## Disposable Rigs

The optional top-level `lifecycle.mode` is `persistent` by default. Set
`"lifecycle": {"mode": "disposable"}` for a pipeline that boots a throwaway
environment, runs to completion, writes artifacts, and exits. Disposable rigs
must not declare `services` (validation rejects them). Their `rig up` pipeline
can run on a Lab runner, like `rig check`; linked local sources require an
explicit runner. Persistent rigs remain local-only for `rig up`.

`mode` can coexist with the existing `lifecycle.cleanup` resource defaults.
Invocation settings from `rig up --setting KEY=VALUE` and
`--setting-json KEY=JSON` are passed to command steps as `HOMEBOY_SETTINGS_JSON`.

## Workload Lifecycle Contracts

Workload entries in `bench_workloads`, `trace_workloads`, and `fuzz_workloads`
can declare an optional `lifecycle` contract using
`homeboy/lifecycle-contract/v1`. The shared lifecycle vocabulary is `prepare`,
`seed`, `snapshot`, `reset`, `rollback`, and `teardown`; runtime implementations
are extension hooks. See `docs/architecture/lifecycle-contracts.md`.

A workload-declared contract is executed by a [`lifecycle`](#lifecycle) pipeline
step that references it:

```jsonc
{
  "fuzz_workloads": {
    "generic": [{
      "path": "fuzz/sandboxed.workload.json",
      "lifecycle": {
        "phases": [
          { "id": "make", "phase": "prepare", "extension_hook": "sandbox-runtime.create" },
          { "id": "reap", "phase": "teardown", "extension_hook": "sandbox-runtime.destroy" }
        ]
      }
    }]
  },
  "pipeline": {
    "up":   [{ "kind": "lifecycle", "op": "prepare",  "workload": { "kind": "fuzz", "extension": "generic" } }],
    "down": [{ "kind": "lifecycle", "op": "teardown", "workload": { "kind": "fuzz", "extension": "generic" } }]
  }
}
```

One declaration on the workload, every op the rig runs against it. The step can
also carry the contract inline — see [contract source](#lifecycle) — but two
copies of the same contract in `up` and `down` is the drift a reference avoids.

## Workloads

`workloads` is the kind-generic form of `bench_workloads` /
`trace_workloads` / `fuzz_workloads`: out-of-tree rig-owned workload files
for **any** extension-declared workload kind, keyed by kind slug and then by
extension ID:

```jsonc
{
  "workloads": {
    "wordpress-fuzz": {
      "wordpress": [{ "path": "fuzz/checkout-create-order.json" }]
    }
  }
}
```

Kind keys follow the same rule as manifest workload kinds: a lowercase slug of
`[a-z0-9_-]` starting with a letter. Entries are the same `WorkloadSpec`
objects the legacy fields take and support the same path expansion
(`~`, `${env.NAME}`, `${components.<id>.path}`, `${package.root}`).

The three legacy fields keep working unchanged and read as the kinds `bench`,
`trace`, and `fuzz`: a kind's entries are the legacy field's entries merged
with `workloads.<kind>`'s. `homeboy workload list --kind <k> --rig <r>` lists
each file for the kind's owning extension with id = file stem and source
`rig:<rig-id>`; `homeboy workload run --kind <k> --rig <r> --workload <id>`
exports the selected file's absolute path as `HOMEBOY_WORKLOAD_PATH` and all
of them as `HOMEBOY_WORKLOAD_EXTRA_PATHS`. See
[`homeboy workload`](workload.md#rig-workloads).

## Templates And Variants

Rig package specs may declare `extends` to derive a concrete installed rig from one or more JSON templates in the same package source root. Homeboy resolves each parent relative to the declaring file, materializes the merged JSON during `homeboy rig install` / `rig sources update`, and writes the installed rig without the `extends` field. Runtime commands continue to load ordinary rig JSON. Package tools can consume the same canonical result with `homeboy rig materialize <rig.json>`; see [`rig materialize`](rig.md#materialize) for its machine-readable contract and source-root behavior.

Merge rules are intentionally generic:

- Parent files are applied in order; the declaring rig is applied last.
- Objects merge recursively.
- Plain arrays and scalar values replace the inherited value.
- A child field whose inherited value is an array can opt into array merge semantics by using an object directive instead of a plain array:
  - `{ "$append": [...] }` appends entries after the inherited array.
  - `{ "$merge_by": "<key>", "entries": [...] }` merges array objects by a key field such as `id` or `label`; matching entries deep-merge with the same object rules, and new keyed entries append.
- `extends` paths must be non-empty relative paths that stay inside the rig package source root.

Example:

```jsonc
// templates/base.json
{
  "components": {
    "app": { "path": "${env.DEV_ROOT}/app", "branch": "main" }
  },
  "pipeline": {
    "check": [
      { "kind": "check", "label": "app exists", "file": "${components.app.path}" }
    ]
  }
}
```

```jsonc
// rigs/app-branch/rig.json
{
  "extends": "../../templates/base.json",
  "id": "app-branch",
  "components": {
    "app": { "path": "${env.DEV_ROOT}/app-branch" }
  }
}
```

The installed rig keeps the base `pipeline.check` and `components.app.branch`, while replacing `components.app.path`.

Array merge example:

```jsonc
// templates/base.json
{
  "pipeline": {
    "up": [
      { "kind": "check", "label": "base setup complete", "command": "./scripts/base-setup.sh" }
    ],
    "check": [
      { "kind": "check", "label": "npm available", "command": "npm --version" },
      { "kind": "check", "label": "build", "command": "npm run build", "metadata": { "retries": 1 } }
    ]
  }
}
```

```jsonc
// rigs/app/rig.json
{
  "extends": "../../templates/base.json",
  "id": "app",
  "pipeline": {
    "check": {
      "$merge_by": "label",
      "entries": [
        { "kind": "check", "label": "build", "command": "npm run build -- --fast", "metadata": { "timeout": 60 } },
        { "kind": "check", "label": "app checkout exists", "file": "${components.app.path}" }
      ]
    },
    "up": {
      "$append": [
        { "kind": "check", "label": "local setup complete", "command": "./scripts/setup.sh" }
      ]
    }
  }
}
```

The materialized `pipeline.check` keeps `npm available`, deep-merges the `build` step so `metadata.retries` and `metadata.timeout` both survive, and appends `app checkout exists`. Plain array fields still replace inherited arrays unless one of these directives is used.

## `ComponentSpec`

Components are local checkouts used by pipeline steps. Portable package rigs can keep declaring explicit paths. Rigs that run on machines with Homeboy component registrations can instead declare a registry-backed component with `component_id`, keeping env-expanded path settings as a fallback during rollout.

| Field | Type | Description |
|---|---|---|
| `path` | string | Filesystem path to the checkout. Supports `~`, `${env.NAME}`, and use through `${components.<id>.path}`. |
| `component_id` | string | Optional Homeboy component registry ID to resolve when `path` is omitted or expands to an empty value. Defaults to the component map key. |
| `path_setting` | string | Optional environment variable name whose value supplies the path when explicit `path` and registry lookup are unavailable. |
| `remote_url` | string | Optional source repository URL. |
| `lab_stack` | object | Immutable repository stack for Lab materialization without a controller checkout. It declares `repository`, a `base` `{ reference, sha }`, and ordered PR entries with `{ number, head: { reference, sha }, merge_mainline? }`. |
| `branch` | string | Expected branch hint surfaced to humans in status/spec output. |
| `ref` | string | PR URL/number, branch, or SHA to materialize for local `rig up` and Lab dependencies. Local `--ref <component>=<ref>` overrides it for one run. |
| `default_ref` | string | Fallback materialization ref when `ref` is omitted. See [rig up](rig.md#up) for detached-worktree reuse and retention. |
| `extensions` | object | Optional rig-owned scoped extension config, mainly for rig-pinned bench dispatch. |

Example:

```jsonc
{
  "components": {
    "studio": {
      "path": "~/Developer/studio",
      "branch": "dev/combined-fixes"
    }
  }
}
```

Portable Lab stack example:

```jsonc
{
  "components": {
    "app": {
      "lab_stack": {
        "repository": "https://git.example.test/org/app.git",
        "base": { "reference": "refs/heads/main", "sha": "0123456789abcdef0123456789abcdef01234567" },
        "prs": [{
          "number": 42,
          "head": { "reference": "refs/pull/42/head", "sha": "89abcdef0123456789abcdef0123456789abcdef" },
          "merge_mainline": 1
        }]
      }
    }
  }
}
```

Lab materializes `lab_stack` directly on the selected runner and maps
`${components.<id>.path}` to that runner checkout, so no controller-local
component path or registry entry is required. It accepts credential-free HTTPS
or SSH repository URLs, uses only runner-owned Git credentials, and rejects
configured private/proxied hosts that require controller-routed sync. The
materialization proof and durable workspace mapping record the immutable base,
PR heads, merge-mainline selections, stack digest, and resulting revision. A
mutable, unresolved, or ambiguous ref fails closed.

Registry-backed example with an env path fallback:

```jsonc
{
  "components": {
    "studio": {
      "component_id": "studio",
      "default_ref": "origin/main",
      "path_setting": "HOMEBOY_RIG_COMPONENT_PATH__STUDIO_ADMIN_PERF__STUDIO"
    }
  }
}
```

## `ServiceSpec`

Services are background processes the rig can start, stop, adopt, or health-check.

| Field | Type | Description |
|---|---|---|
| `kind` | enum | `http-static`, `command`, or `external`. |
| `cwd` | string | Working directory. Supports variable expansion. |
| `port` | integer | TCP port. Required for `http-static`; shown in status for `command`. |
| `command` | string | Shell command for `kind: "command"`. |
| `env` | object | Environment variables passed to the service. |
| `health` | `CheckSpec` | Optional health probe. Missing means a live PID is healthy. |
| `discover` | object | Required for `external`; contains `pattern` for process discovery. |

### Service Kinds

- **`http-static`** runs `python3 -m http.server <port>` in `cwd`.
- **`command`** runs `sh -c <command>` and tracks the spawned PID.
- **`external`** adopts a process Homeboy did not spawn. It discovers the newest process whose command line contains `discover.pattern`; `service.stop` signals it, while `service.start` intentionally errors.

```jsonc
{
  "services": {
    "tarballs": {
      "kind": "http-static",
      "cwd": "${components.playground.path}/dist/packages-for-self-hosting",
      "port": 9724,
      "health": { "http": "http://127.0.0.1:9724/", "expect_status": 200 }
    },
    "studio-daemon": {
      "kind": "external",
      "discover": { "pattern": "wordpress-server-child.mjs" }
    }
  }
}
```

Managed services are detached, tracked by PID in rig state, and logged under `~/.config/homeboy/rigs/<id>.state/logs/`.

## `resources` And Active-Run Leases

`resources` declares what a mutating rig command may exclusively touch while it is active. `rig up` and `rig down` acquire a local lease before running, prune stale leases, and fail with a resource-conflict error if another active rig command overlaps.

| Field | Type | Description |
|---|---|---|
| `exclusive` | array | Logical tokens that must not overlap with another active rig. Supports variable expansion. |
| `paths` | array | Filesystem paths the rig mutates or requires exclusively. |
| `ports` | array | TCP ports the rig binds or assumes ownership of. |
| `process_patterns` | array | Process command-line substrings the rig may stop or inspect. |
| `lifecycle` | object | Lifecycle retention defaults applied to every class above. Optional. |
| `lifecycle_by_class` | object | Per-class retention overrides keyed by `exclusive`, `paths`, `ports`, `process_patterns`, `lifecycle_snapshots`. Optional. |

```jsonc
{
  "resources": {
    "exclusive": ["studio-dev:${env.STUDIO_BENCH_NAMESPACE}"],
    "paths": ["~/Sites/example/wp-content/plugins"],
    "ports": [9724],
    "process_patterns": ["wordpress-server-child.mjs"]
  }
}
```

Use `${env.NAME}` in `exclusive` tokens when a rig needs a namespace-scoped logical lock for parallel-safe runs. Unset environment variables expand to an empty string, matching other rig string expansion fields, and unknown token families remain literal.

Leases guard concurrent active commands; they are not long-lived ownership records after the command exits.

### Resource Retention (`lifecycle` / `lifecycle_by_class`)

Every rig resource Homeboy records in a run's resource lifecycle index carries a
cleanup policy. Without a declaration that policy is `manual` with no TTL — the
operator reclaims the resource by hand. Declare retention to say otherwise.

| Field | Type | Description |
|---|---|---|
| `ttl` | string | ISO-8601 duration after which the resource is reclaimable, e.g. `PT1H`, `P30D`. |
| `cleanup_policy` | string | One of `preserve`, `manual`, `delete_after_ttl`, `delete_on_success`, `delete_on_terminal`. |

```jsonc
{
  "resources": {
    "paths": ["~/Sites/example/wp-content/plugins"],
    "ports": [9724],
    // Default for every class declared above.
    "lifecycle": { "cleanup_policy": "delete_on_terminal" },
    // This port lease expires after an hour; paths keep the default.
    "lifecycle_by_class": {
      "ports": { "ttl": "PT1H", "cleanup_policy": "delete_after_ttl" }
    }
  }
}
```

Resolution order per class is `lifecycle_by_class.<class>` → `lifecycle` →
`manual` with no TTL. Unset fields in an override inherit from `lifecycle`, so
a class can override the policy while keeping the default TTL.

Both fields are optional. A spec that omits them produces exactly the lifecycle
records it produced before retention was declarable.

`delete_after_ttl` requires a `ttl`. A policy declared without one is reported by
`homeboy rig lint` and recorded as `manual`, so a misdeclaration never silently
deletes anything or drops the run's lifecycle index.

#### The `lifecycle_snapshots` class

`lifecycle_snapshots` is the one class with no corresponding `resources` list.
Its members are the live snapshot handles captured by [`lifecycle`](#lifecycle)
pipeline steps, which exist only at run time. A rig declares retention for them,
never the resources themselves.

Its default also differs. The declared classes default to `manual` because an
operator declared them and can reclaim them by hand. A snapshot handle names a
disposable environment that nothing else will reclaim if the run dies before its
`teardown` phase, so it defaults to `delete_after_ttl` with a `P1D` TTL.

```jsonc
{
  "resources": {
    "lifecycle_by_class": {
      // Reap abandoned environments after 30 minutes instead of a day.
      "lifecycle_snapshots": { "ttl": "PT30M", "cleanup_policy": "delete_after_ttl" }
    }
  }
}
```

Declare `{ "cleanup_policy": "preserve" }` to opt out of reaping entirely. A rig
that never captures a handle emits no `lifecycle_snapshot` records at all.

## `SymlinkSpec`

| Field | Type | Description |
|---|---|---|
| `link` | string | Path where the symlink lives. Supports `~`. |
| `target` | string | Expected symlink target. Supports `~`. |

`symlink ensure` creates or repoints the link. `symlink verify` checks that the link exists and points at the expected target.

## `SharedPathSpec`

Shared paths let worktrees borrow heavy dependency directories from another checkout.

| Field | Type | Description |
|---|---|---|
| `link` | string | Path inside the active checkout. |
| `target` | string | Existing path to borrow. |

Safety contract:

- `ensure` creates a symlink only when `link` is missing.
- Real files or directories at `link` are treated as local dependencies and left alone.
- A symlink at `link` pointing anywhere else is an error.
- `cleanup` removes only symlinks this rig created and recorded in rig state.

## Pipeline Steps

Pipeline steps are a tagged union via the `kind` field. Every step can include:

| Field | Type | Description |
|---|---|---|
| `id` | string | Optional stable step ID. |
| `depends_on` | array | Step IDs that must run first. |
| `label` | string | Optional human-readable status label where the step type supports it. |

Steps are ordered topologically by `depends_on`, then executed in order. Cycles and missing dependency IDs fail before running the pipeline. This gives dependency-aware ordering without making `up` / `check` / `down` parallel.

### `service`

```jsonc
{ "kind": "service", "id": "tarballs", "op": "start" }
{ "kind": "service", "id": "tarballs", "op": "health" }
{ "kind": "service", "id": "tarballs", "op": "stop" }
```

Starts, checks, or stops a declared service. `start` is idempotent for managed services. `stop` sends SIGTERM with a grace period and then SIGKILL if needed.

### `build`

```jsonc
{ "kind": "build", "component": "wordpress-playground", "label": "build tarballs" }
```

Delegates to `homeboy review build` using the component path from the rig spec.

### `extension`

```jsonc
{ "kind": "extension", "component": "studio", "op": "build" }
```

Delegates a supported component lifecycle operation through extension infrastructure. Current rig support is `op: "build"`; use `command` for one-off escape hatches.

### `git`

```jsonc
{
  "kind": "git",
  "component": "studio",
  "op": "rebase",
  "args": ["--autostash", "origin/trunk"],
  "label": "rebase Studio"
}
```

Runs git in the component checkout. Supported operations are `status`, `pull`, `push`, `fetch`, `checkout`, `current-branch`, `rebase`, and `cherry-pick`. `args` are appended after the operation's base arguments and support variable expansion.

### `requirement`

```jsonc
{
  "kind": "requirement",
  "executable": "wp",
  "executable_env": "WP_CLI_BIN",
  "remediation": "install WP-CLI or set WP_CLI_BIN to the executable path"
}
```

Validates a declarative local preflight requirement. A step must declare at least one of `path`, `file`, `dir`, `component_path_contains`, or `executable`.

Filesystem requirements resolve relative paths against `cwd` when set. Component path requirements require both `component` and `component_path_contains`.

Executable requirements are provider-agnostic. If `executable_env` is set and that environment variable has a non-empty value, Homeboy resolves that value first. Otherwise Homeboy searches `PATH` for `executable`. The step `env` map participates in lookup and takes precedence over the process environment, so specs can provide a scoped `PATH` or env-var override without shell shims.

```jsonc
{
  "kind": "requirement",
  "executable": "node",
  "env": { "PATH": "${components.node-toolchain.path}/bin:${env.PATH}" }
}
```

### `patch`

```jsonc
{
  "kind": "patch",
  "component": "wordpress-playground",
  "file": "packages/php-wasm/compile/php/patches/local.h",
  "marker": "TSRMLS_CC fallback",
  "after": "#include <php.h>",
  "content": "/* TSRMLS_CC fallback */\n#ifndef TSRMLS_CC\n#define TSRMLS_CC\n#endif",
  "op": "apply",
  "label": "local TSRMLS fallback"
}
```

Applies or verifies an idempotent local-only patch. `marker` must appear in `content`; when the marker is already present, `apply` is a no-op. If `after` is set and not found, the step fails rather than guessing where to insert. Use `op: "verify"` in `check` pipelines.

### `host-mutation`

```jsonc
{
  "kind": "host-mutation",
  "op": "apply",
  "dry_run": false,
  "lifecycle": {
    "schema": "homeboy/host-mutation-lifecycle/v1",
    "owner": "example-rig",
    "run_id": "example-rig-up",
    "mutations": [
      {
        "id": "link-tool",
        "actor": "rig.pipeline.up",
        "kind": "symlink",
        "link_path": "~/bin/example-tool",
        "target_path": "${components.app.path}/bin/example-tool",
        "status": "declared",
        "revert": { "strategy": "remove_path" }
      }
    ]
  }
}
```

Consumes the generic `homeboy/host-mutation-lifecycle/v1` contract from rig pipelines. `op` defaults to `validate`; supported values are `validate`, `apply`, and `revert`. `validate` is read-only. `dry_run: true` validates and expands the lifecycle without changing files, regardless of `op`.

Supported mutation kinds are the contract kinds: `symlink`, `temp_dir`, `file_backup`, and `package_manifest_rewrite`. Revert runs mutations in reverse order using each record's `revert` plan. Path fields support normal rig expansion (`~`, `${env.NAME}`, `${components.<id>.path}`, `${package.root}`).

Package manifest rewrites operate on JSON package manifests and update common dependency sections (`dependencies`, `devDependencies`, `peerDependencies`, `optionalDependencies`) using each change's `before`/`after` guard. Declare `revert.backup_path` with `strategy: "restore_package_manifest"` so `op: "revert"` can restore the original file.

### `lifecycle`

```jsonc
{
  "kind": "lifecycle",
  "id": "provision",
  "component": "app",
  "op": "snapshot",
  "label": "provision disposable workload",
  "lifecycle": {
    "schema": "homeboy/lifecycle-contract/v1",
    "phases": [
      { "id": "boot", "phase": "prepare", "extension_hook": "runtime.prepare" },
      { "id": "fixture", "phase": "seed", "command": "./bin/seed", "required": false },
      { "id": "capture", "phase": "snapshot", "extension_hook": "runtime.snapshot", "timeout_seconds": 120 },
      { "id": "reap", "phase": "teardown", "extension_hook": "runtime.teardown" }
    ]
  }
}
```

Executes one phase of the generic `homeboy/lifecycle-contract/v1` contract — the
same contract `bench_workloads` / `trace_workloads` / `fuzz_workloads` (and
their generic [`workloads`](#workloads) form) already declare (see
[Workload Lifecycle Contracts](#workload-lifecycle-contracts)).

This is the disposable-workload primitive. Homeboy owns the vocabulary
(`prepare`, `seed`, `snapshot`, `reset`, `rollback`, `teardown`) and the handle
type; the runtime owns everything else. Nothing in the rig layer knows what an
environment is, where it lives, or how it is created — which is the point: a
runtime that can create and reap a throwaway environment becomes declarable
without any orchestrator-side code.

| Field | Type | Description |
|---|---|---|
| `lifecycle` | object | Inline `homeboy/lifecycle-contract/v1` payload. Required unless `workload` is set. |
| `workload` | object | Reference to a contract a rig-owned workload already declares. Required unless `lifecycle` is set. |
| `op` | string | Phase to execute. One of `prepare`, `seed`, `snapshot`, `reset`, `rollback`, `teardown`. Defaults to `prepare`. |
| `component` | string | Optional component ID. Must exist in `components` when set; its resolved path becomes the phase working directory. |

Every contract phase whose `phase` matches `op` runs, in declared order. A step
whose contract declares no phase for its `op` fails before anything executes.

**Contract source.** A step declares its contract inline *or* references a
workload that declares one — exactly one of `lifecycle` / `workload`. Declaring
both, or neither, fails before any phase runs.

```jsonc
{
  "kind": "lifecycle",
  "op": "teardown",
  "workload": {
    "kind": "fuzz",
    "extension": "generic",
    "path": "fuzz/sandboxed.workload.json"
  }
}
```

| Field | Type | Description |
|---|---|---|
| `kind` | string | Which workload map to search: `bench`, `fuzz`, or `trace`. Required. |
| `extension` | string | Extension ID key within that map. Required. |
| `path` | string | The workload's declared `path`, matched verbatim. Required only when more than one workload for that extension declares a `lifecycle`. |

Reference resolution is fail-closed: an unknown `extension`, a `path` matching
no declared workload, an ambiguous selection, or a selected workload that
declares no `lifecycle` all fail before a phase runs. Nothing is guessed.

This is what a workload-declared contract is *for*. Restating the same contract
in an `up` step and a `down` step is two copies that drift; a reference means
one declaration governs every op the rig runs against it.

**Phase invocation.** Each phase declares exactly one of:

- `extension_hook` — an extension ability named `<extension-id>.<action-id>`,
  dispatched through the normal extension action path.
- `command` — a shell command, captured, honouring `timeout_seconds` and
  inheriting the built-in command-step PATH.

`required` defaults to `true`. A `required: false` phase that fails is recorded
as `skipped` and the step continues.

**Handles.** A successful `snapshot` phase produces a `LifecycleSnapshotRef` —
an opaque handle Homeboy stores and never interprets. A runtime can print a full
ref as JSON, return one under a `snapshot` key in an extension action result, or
just print a locator string; all three end up as a handle.

Handles are persisted to rig state (`lifecycle_snapshots`), so a later pipeline
step or `rig down` can address the environment the runtime created. A successful
`teardown` step reaps the handles its own step id owns.

**Phase environment.** Every phase sees:

| Variable | Value |
|---|---|
| `HOMEBOY_RIG_ID` | The rig id. |
| `HOMEBOY_LIFECYCLE_PHASE` | The executing phase kind. |
| `HOMEBOY_LIFECYCLE_PHASE_ID` | The executing phase's `id`. |
| `HOMEBOY_LIFECYCLE_COMPONENT` | The step's `component`, when declared. |
| `HOMEBOY_LIFECYCLE_SNAPSHOT_ID` / `_KIND` / `_LOCATOR` | The most recent handle, when one has been captured. |

Live handles are also recorded in the run's resource lifecycle index as
`lifecycle_snapshot` resources so `homeboy runs resources --cleanup-plan` can
reap an environment whose run died before its `teardown` phase. See
[the `lifecycle_snapshots` class](#the-lifecycle_snapshots-class).

### `command`

```jsonc
{
  "kind": "command",
  "command": "sleep 2",
  "cwd": "${components.wordpress-playground.path}",
  "env": { "NODE_ENV": "development" },
  "label": "wait for tarballs"
}
```

Runs via the platform shell. `cwd`, `command`, and `env` values support variable expansion. Command steps bootstrap common developer-tool PATH entries unless `env.PATH` is set explicitly.

Prefer typed `build`, `git`, `check`, and `service` steps when they fit; generic commands are the escape hatch.

### `command-if-missing`

```jsonc
{
  "kind": "command-if-missing",
  "missing": "node_modules/.bin/wp-env",
  "command": "npm install",
  "cwd": "${components.gutenberg.path}",
  "label": "install dependencies when wp-env is missing"
}
```

Runs the shell command only when `missing` does not exist. Relative `missing` paths resolve against `cwd` when set, otherwise against the current process directory. `cwd`, `missing`, `command`, and `env` values support variable expansion.

Use this for generic idempotent bootstrap guards such as “install dependencies when the expected tool binary is missing” without embedding shell conditionals in rig JSON.

### `symlink`

```jsonc
{ "kind": "symlink", "op": "ensure" }
{ "kind": "symlink", "op": "verify" }
```

Operates on every top-level `symlinks` entry.

### `shared-path`

```jsonc
{ "kind": "shared-path", "op": "ensure" }
{ "kind": "shared-path", "op": "verify" }
{ "kind": "shared-path", "op": "cleanup" }
```

Operates on every top-level `shared_paths` entry.

### `check`

```jsonc
{
  "kind": "check",
  "label": "docker daemon running",
  "groups": ["desktop-app"],
  "command": "docker info",
  "expect_exit": 0
}
```

Embeds a `CheckSpec`. `up` pipelines fail fast on step failures; `check` pipelines run all steps and report every failure. Optional `groups` names let rig-owned workloads run only the check-pipeline steps they require; `homeboy rig check <id>` still runs the full pipeline.

## `CheckSpec`

Exactly one probe field should be set.

### HTTP Probe

```jsonc
{ "http": "http://127.0.0.1:9724/", "expect_status": 200 }
```

Issues a `GET` with a 5s timeout. `expect_status` defaults to `200`.

### File Probe

```jsonc
{ "file": "~/Sites/mysite/wp-content/db.php" }
{ "file": "~/Sites/mysite/wp-content/db.php", "contains": "Markdown Database Integration" }
```

Checks that the file exists and optionally contains a substring.

### Any File Exists Probe

```jsonc
{
  "any_file_exists": [
    "${components.gutenberg.path}/lib/compat/wordpress-7.1/class-wp-http-polling-sync-server.php",
    "${components.gutenberg.path}/lib/compat/wordpress-7.0/class-wp-http-polling-sync-server.php"
  ]
}
```

Passes when at least one candidate path exists. This covers versioned compatibility-file checks without shelling out to `test -f A || test -f B`.

### Command Probe

```jsonc
{ "command": "docker info", "expect_exit": 0 }
```

Runs via the shell. `expect_exit` defaults to `0`.

### Staleness Probe

```jsonc
{
  "newer_than": {
    "left": { "process_start": { "pattern": "wordpress-server-child.mjs" } },
    "right": { "file_mtime": "${components.studio.path}/dist/cli/index.js" }
  }
}
```

Passes when `left` is newer than `right`. Each side chooses one time source: `file_mtime` or `process_start`. If the left side is `process_start` and no matching process exists, the check passes because there is no stale process to flag. Other missing sources are errors.

## Bench Fields

Rig specs can pin benchmark dispatch for `homeboy bench --rig <id>`.

| Field | Type | Description |
|---|---|---|
| `bench.default_component` | string | Component to benchmark when no component is passed. |
| `bench.components` | array | Components to benchmark as a rig-pinned matrix. |
| `bench.default_baseline_rig` | string | Implicit baseline rig for branch-vs-main comparisons. |
| `bench.warmup_iterations` | integer | Warmup iterations forwarded to bench runners. |
| `bench.check_groups` | array | Common check-pipeline groups required before scenario-scoped bench runs. |
| `bench.scenario_check_groups` | object | Additional check-pipeline groups keyed by bench scenario ID. |
| `bench_workloads` | object | Out-of-tree workloads keyed by extension ID. |
| `trace_workloads` | object | Out-of-tree trace workloads keyed by extension ID. |
| `bench_profiles` | object | Named scenario lists used by `homeboy bench --profile <name>`. |
| `bench_setting_presets` | object | Named string setting maps used by `homeboy bench --preset <name>`. |
| `bench.accepted_settings` | array | Setting keys owned by the rig, in addition to keys declared by the benchmark extension. |

When `homeboy bench --scenario <id>` selects scenarios and every selected scenario has a `bench.scenario_check_groups` entry, Homeboy runs `bench.check_groups` plus those scenario-specific groups instead of the full `rig check`. Runs without selected scenarios, or with an unmapped selected scenario, preserve the full rig check.

`bench_workloads` and `trace_workloads` entries must use object form with a `path` field. Optional `check_groups` scope workload preflights; when every workload for the selected extension declares `check_groups`, workload commands run only those grouped check-pipeline steps. Workloads that omit `check_groups` run the full rig check. Trace workload objects can also declare `trace_phase_presets` and `trace_default_phase_preset`.

Workload paths support `~`, `${env.NAME}`, `${components.<id>.path}`, and `${package.root}` for package-installed rigs.

```jsonc
{
  "bench": {
    "components": ["studio", "playground"],
    "default_baseline_rig": "studio-main",
    "warmup_iterations": 2,
    "check_groups": ["common"],
    "scenario_check_groups": {
      "admin-first-load": ["admin-assets"],
      "rest-product-batch-import": ["rest-api"]
    }
  },
  "bench_workloads": {
    "wordpress": [
      { "path": "${package.root}/bench/workloads/studio-cold-start" }
    ],
    "nodejs": [
      {
        "path": "${package.root}/bench/workloads/studio-app.bench.mjs",
        "check_groups": ["desktop-app"]
      }
    ]
  },
  "trace_workloads": {
    "nodejs": [
      {
        "path": "${package.root}/bench/studio-app-create-site.trace.mjs",
        "check_groups": ["desktop-app", "nodejs-trace"],
        "trace_default_phase_preset": "create-site",
        "trace_phase_presets": {
          "create-site": [
            "submit:ui.create_site.submit_clicked",
            "ready:playground.run_cli.ready"
          ]
        }
      }
    ]
  },
  "bench_profiles": {
    "cold-start": ["admin-first-load", "site-editor-first-load"]
  }
}
```

### Bench setting presets

```json
{
  "bench": {
    "default_component": "fixture",
    "accepted_settings": ["bench_env"]
  },
  "bench_setting_presets": {
    "smoke-lane": {
      "bench_env.FIXTURE_ROOT": "${components.fixture.path}/fixtures",
      "bench_env.LANE_FILTER": "smoke"
    }
  }
}
```

Select the bundle with `homeboy bench --rig <id> --preset smoke-lane`. A preset
supplies settings, not scenario IDs; combine it with `--profile` when needed.
Values use the standard rig substitutions, including `${components.<id>.path}`,
`${env.NAME}`, and `${package.root}`. Explicit `--setting` and `--setting-json`
flags override the preset.

For offline `rig lint`, declare preset keys (or their dotted-key roots) in
`bench.accepted_settings` unless the keys already appear in the rig's benchmark
component settings. Lint also reports presets whose values all match the
rig-declared component defaults.

## `app_launcher`

`app_launcher` config powers `homeboy rig app install|update|uninstall`.

| Field | Type | Description |
|---|---|---|
| `platform` | enum | `macos` or `linux`. |
| `wrapper_display_name` | string | Display name for the generated launcher. |
| `wrapper_bundle_id` | string | Bundle identifier written to `Info.plist` on macOS. |
| `target_app` | string | App or executable opened after rig prep succeeds. |
| `install_dir` | string | Optional install directory; defaults to `/Applications` on macOS and `$HOME/.local/share/applications` on Linux. |
| `preflight` | array | Preflight actions; defaults to `rig:check`. |
| `on_preflight_fail` | string | Optional failure behavior for generated launcher scripts. |

```jsonc
{
  "app_launcher": {
    "platform": "macos",
    "wrapper_display_name": "Studio Dev",
    "wrapper_bundle_id": "dev.homeboy.studio",
    "target_app": "${components.studio.path}/dist/mac/Studio.app",
    "preflight": ["rig:check"]
  }
}
```

Linux launchers use the same block with `"platform": "linux"` and write a `.desktop` file that invokes the target executable after preflight and `rig up` succeed.

## `requirements`

Typed rig preconditions. `rig check` evaluates `executables` and
`filesystem_assertions` before the `check` pipeline and reports each as a
`rig-requirement` step.

```jsonc
{
  "requirements": {
    "executables": [
      {
        "executable": "node",
        "env": "HOMEBOY_NODE_BIN",
        "env_aliases": ["NODE_BIN"],
        "label": "Node.js available",
        "remediation": "Install Node.js or set HOMEBOY_NODE_BIN"
      }
    ],
    "filesystem_assertions": [
      { "path": "${components.app.path}/node_modules", "kind": "dir" }
    ]
  }
}
```

Executable requirements try each `env` / `env_aliases` variable in order, then
resolve `executable` from `PATH` (or as a path when it contains a separator).
Filesystem assertions take `kind` `path` (default, anything that exists), `file`,
or `dir`, and resolve relative paths against `cwd` when set.

`bench --rig` runs `requirements.dependency_materialization` once per rig run,
before requirement preparation commands, the `bench_prepare` pipeline, and the
workload. A step uses its declared `cwd` or defaults to its component's
resolved path. Lab uses runner-materialized component paths for both command
execution and output checks. Relative `expected_outputs` are resolved against
the step's working directory.

If a step declares outputs and all of them already match their declared kinds,
Homeboy skips its command or provider. A verified cache restore can also satisfy
the output contract. Missing required outputs or a failed command stop the bench
with a `workspace_setup` error and step-level details. Scenario listing does not
run preparation.

## Variable Expansion

Common path/string fields support:

- `${components.<id>.path}` for component paths from the rig spec.
- `${env.NAME}` for process environment variables; unset values expand to empty strings.
- `~` for the current user's home directory.

Rig-owned benchmark workload paths also support `${package.root}` when the rig was installed from a package source.

Unknown `${...}` patterns are left literal so the eventual command or file check fails loudly.

## Pipeline Semantics

- `up` runs the `up` pipeline with fail-fast behavior.
- `check` runs every step in the `check` pipeline and reports all failures.
- `down` runs the `down` pipeline, then stops declared services and cleans rig-owned shared paths as a safety net.
- Dependency edges from `depends_on` are resolved before execution; the executor still runs one ordered list, not parallel jobs.
- Lifecycle phases are explicit too: a `kind: "lifecycle"` step runs only the phase it declares. `rig down` does not tear down a captured environment unless the spec author adds a `teardown` step to the `down` pipeline.

## Future Work

The shipped rig lifecycle is local/package/source/app capable. The remaining design work is matrix/axis composition and build DAG caching for derived rig variants, tracked separately from the core rig command reference.

## See Also

- [rig.md](./rig.md) - command lifecycle and examples.
- [bench.md](./bench.md) - benchmark command behavior for rig-pinned runs.
- [rig-matrix-axis-composition.md](../architecture/rig-matrix-axis-composition.md) - future matrix/axis design.
