# Configuration Reference

This page is a field-level reference for Homeboy configuration structures. For
the higher-level system model and core/extension boundary, see
[Architecture Overview](../internals/developer-guide/architecture-overview.md).

## Configuration

### `ScopedExtensionConfig`

- `version` — Version constraint string (e.g., ">=2.0.0", "^1.0").
- `settings` — Settings passed to the extension at runtime.

### `GitDeployConfig`

- `remote`
- `branch`
- `post_pull` — Commands to run after git pull (e.g., "composer install", "npm run build")
- `tag_pattern` — Pull a specific tag instead of branch HEAD (e.g., "v{{version}}")

### `TestConfig`

- `name`
- `description`
- `tags`
- `extensions`

### `HomeboyConfig`

- `defaults` — Built-in install, version-discovery, deploy, and permission defaults.
- `placement` — Whether workloads may run on this host. See [`PlacementConfig`](#placementconfig).
- `lab` — Preferred runner and runner workspace retention policy.
- `agent_task` — Default backend, secret sources, provider rotation policy, and optional independently signed acceptance verification for agent-task dispatch. `acceptance_verifier` uses controller-owned `trust: { kind: hmac_sha256, key_id, key_env }`; Homeboy removes `key_env` from the verifier subprocess, verifies its base64 HMAC-SHA-256 over the canonical verdict binding, and stores the signature plus key ID with the durable run record. `prompt_templates` holds the operator's per-purpose agent prompt templates; see [Agent-task prompt templates](prompt-templates.md).
- `notifications` — Session sender configuration and the default transport for route-less outcomes.
- `github_hosts` — Host-scoped environment for `gh` and remote-capable Git subprocesses, keyed by hostname. Component-level `github.hosts` entries override these global defaults. Git applies matching host proxy/env only to the child process so stored remotes and persistent Git config stay unchanged.
- `settings` — Generic extension and executor settings, addressed through `/settings/...`.
- `artifact_root` — Optional directory where persisted run artifacts are copied. Override per command with `homeboy --artifact-root <dir>` or per process with `HOMEBOY_ARTIFACT_ROOT`.
- `cargo_target_root` — Optional dedicated directory for reconstructable shared Cargo targets. `HOMEBOY_CARGO_TARGET_ROOT` overrides it for one process; the compatibility default is `<HOMEBOY_DATA_DIR>/cargo-targets`.
- `retention` — Bounded cleanup policy shared by terminal-run evidence and runtime resources.
- `update_check` — Enable automatic update check on startup (default: true). Disable with `homeboy config set /update_check false` or set `HOMEBOY_NO_UPDATE_CHECK=1`.
- `resident_services` — Long-running services to restart after `homeboy upgrade` swaps the on-disk binary.

Progress status lines (such as `[deploy] …`) go to stderr only when it is a terminal. Set `HOMEBOY_STATUS=1` to emit them when stderr is redirected, e.g. in CI logs.

Notification caller context can be supplied per process with
`HOMEBOY_NOTIFICATION_TRANSPORT` and `HOMEBOY_NOTIFICATION_ROUTE`. A route
requires a transport; a transport can be selected on its own.

A new run prefers explicit CLI notification context, then propagated
notification context, then a [session route](#session-notifications), then
normal default transport resolution. A run resumed in another process keeps
its persisted route rather than taking that process's ambient session.

Homeboy sets both environment variables on the child processes it spawns when a
route is in scope, so a detached or deferred run inherits its caller's
destination. They are always written as a pair or not at all. The route itself
is an opaque, non-secret value owned by the transport; credentials are never
part of the route.

## Storage Locations

Homeboy writes to two base directories, and three of its largest stores can be
relocated independently. An operator moving Homeboy onto a larger volume needs
all of these, not just the first — see `homeboy cleanup retained-storage`, which
probes every root listed here.

| Root | Default | Override | Holds |
| --- | --- | --- | --- |
| Config root | `~/.config/homeboy` (`%APPDATA%\homeboy` on Windows) | `HOME` / `APPDATA` only | `homeboy.json`, component/project/server/extension declarations, `daemon/`, `rigs/`, `runner-sessions/`, `backups/`, `agent-runtimes/`, `preview-ingress/routes/` |
| Data root | `$XDG_DATA_HOME/homeboy`, else `~/.local/share/homeboy` (`%LOCALAPPDATA%\homeboy` on Windows) | `HOMEBOY_DATA_DIR` | `homeboy-v<schema>.sqlite` (one observation store per schema version; no cross-schema migration), `artifacts/`, `cargo-targets/`, `controller-scratch/`, `runtime/tmp/` |
| Artifact root | `<data root>/artifacts` | `homeboy --artifact-root <dir>`, `HOMEBOY_ARTIFACT_ROOT`, or config `artifact_root` | Persisted run artifacts |
| Shared Cargo target root | `<data root>/cargo-targets` | `HOMEBOY_CARGO_TARGET_ROOT` or config `cargo_target_root` | Reconstructable shared Cargo target directories |
| Runtime temp root | `<data root>/runtime/tmp` | `HOMEBOY_RUNTIME_TMPDIR` | Per-workload scratch, exported to every child process as `TMPDIR`/`TMP`/`TEMP` |

`HOMEBOY_RUNTIME_TMPDIR` is the highest-precedence runtime-temp setting and is
worth knowing about: the runtime temp root is what Homeboy exports as `TMPDIR`,
`TMP`, and `TEMP` to every child process it launches, so it absorbs build
intermediates from workloads such as `cargo build`. It is the fastest-growing
store on a busy controller. Before Homeboy 0.328 this root defaulted under the
**config** root, so `HOMEBOY_DATA_DIR` did not move it; it now defaults under
the data root, matching the resolution Homeboy has always used for remote
shell workloads. A runtime temp root left behind under the config root by an
older binary is drained automatically by `homeboy cleanup --include runtime-tmp`
(and by the aggregate `homeboy cleanup`) using the same ownership and retention
protocol as the active root — no flag required. That automatic drain is scoped
to default resolution: if `HOMEBOY_RUNTIME_TMPDIR` is set, that root is the only
one swept, and any residue under the config root is reported by
`homeboy cleanup retained-storage`.

`HOMEBOY_HOST_RUNTIME_TMPDIR` is set by Homeboy, not operators. An isolated gate
gets its own data root, which is too deep for a Unix-socket-safe `TMPDIR`, so
Homeboy names the host's runtime temp root in this variable. See
[temp placement](../cleanup-retention.md#runtime-temp-root-relocation).

### `PlacementConfig`

- `local` — Whether workloads may run on this host: `allowed` (default) or `denied`.

`/placement/local` is the single owner of local placement. When it is `denied`:

- every workload (lint, test, build, bench, fuzz, trace, workload, review in every shape, agent-task Cook and its gates) resolves to Lab.
- `--placement local` and `--placement lab-or-local` are refused.
- Lab-provenance environment markers do not exempt a process running on this host.
- `agent-task recover` coordinates on this host and is not refused itself. The step it starts places its provider attempt and gates on Lab, or fails where they would run locally.
- `worktree cleanup` without `--runner` or `--placement lab` is maintenance of this host, not a workload, so it runs here and is never refused by this policy.
- if no Lab runner is ready, the command fails before spawning anything with `placement.local_denied_by_host`. The error names the policy source and points to `homeboy runner doctor <runner> --repair` / `homeboy runner connect <runner>`.

Resolution order:

1. The root-owned host policy file `/etc/homeboy/policy.json`, e.g. `{"placement": {"local": "denied"}}`. A file that exists but cannot be read or parsed fails closed to `denied`. `HOMEBOY_HOST_POLICY_PATH` names an additional policy file for tests; it cannot relax `/etc/homeboy/policy.json`.
2. `homeboy.json` (`homeboy config set /placement/local '"denied"'`).
3. The built-in default, `allowed`.

`homeboy config set` and `config remove` refuse keys the host policy manages, and name the file in the error. `homeboy config show` and `homeboy self status` report the effective policy under `placement_policy` with its `source`. Observed runs record `placement: {requested, resolved, policy, policy_source}` in run metadata.

### `LabConfig`

- `preferred_runner` — Default Lab runner ID.
- `runner_workspace_ttl` — Optional workspace retention duration for runner materialization.

### `RetentionConfig`

Every cleanup entry point — the aggregate `homeboy cleanup --include <category>`
and each category specialist — resolves these values through one shared policy
(`homeboy_core::cleanup::resolve_cleanup_policy`). A widened window here applies
everywhere; no command carries its own default. An unset command flag means
"use the configured value", and a negative window or non-positive limit is
rejected on every entry point rather than only on the ones that re-check their
own arguments.

- `terminal_run_days` — Maximum retention window for terminal runs and their persisted artifacts (default: 30). Passed runs and high-volume internal kinds can [age out earlier](../commands/cleanup.md#one-retention-policy-many-entry-points). Active and unknown run states remain protected.
- `workflow_instance_days` — Retain terminal workflow instance records for status and `--resume-from` (default: 7 days from completion). These records are exempt from daemon job count/byte compaction. After the window, status reports the expiry timestamp; subsequent store writes discard the instance payload but retain a small expiry identity marker. Configure with `homeboy config set retention.workflow_instance_days 14`. This does not change artifact retention.
- `runtime_tmp_days` — Age threshold for Homeboy runtime temporary entries (default: 7).
- `runtime_run_max_bytes` — Maximum aggregate failed runtime-run evidence retained (default: 1 GiB).
- `runtime_run_max_count` — Maximum failed runtime-run directories retained (default: 100).
- `limit` — Maximum records inspected per cleanup invocation (default: 1000).
- `controller_scratch_recovery_days` — Minimum age for reclaiming released controller scratch leases and terminal-run recovery directories (`<artifact_root>/controller-scratch-recovery/<run>`, default: 14 days). Cleanup still checks run, owner, and Git safety. A recovery directory stays while the run is active or has a scratch lease on disk. Dependency and build trees inside a finished attempt's workspace are removed without waiting for this age. While the scratch volume is below `shared_store_reserve_bytes` or `shared_store_reserve_inodes`, released leases use at most one day.
- `release_artifact_max_count` — Maximum published versions retained per repository in the durable release artifact store (default: 5). The newest release of every repository is always retained regardless of this value.
- `release_artifact_max_bytes` — Byte budget for retained release artifacts, per repository (default: 2 GiB). Applies alongside `release_artifact_max_count`; the stricter bound wins. A count alone cannot bound this store because per-release payloads span two orders of magnitude across repositories.
- `shared_store_days` — Age threshold for shared Cargo target stores.
- `shared_store_max_bytes` — Byte budget applied separately to shared Cargo target stores and to shared runtime caches.
- `shared_store_lease_seconds` — Lease TTL that keeps an in-use shared Cargo target store alive.
- `shared_store_reserve_bytes` — Free bytes required on the shared Cargo target filesystem before a build starts (default: 5 GiB). Also the floor of the free-byte reserve that shortens controller scratch recovery; that reserve is relative to the volume size.
- `shared_store_reserve_inodes` — Minimum free inodes for the shared Cargo target filesystem and Lab admission (default: 100000). Fewer free inodes also shorten controller scratch recovery. Lab also holds new materializations when fewer than 5% of the filesystem's inodes are available.
- `reconstructable_artifact_days` — Idle age required before automatic retention reclaims reconstructable per-worktree build artifacts (default: 7). Active task worktrees remain protected.
- `reconstructable_artifact_reserve_bytes` — Free-space reserve for reconstructable per-worktree artifacts (default: 20 GiB). This configured value is the reserve admission enforces; it is not scaled to the filesystem size. When an operation's allocation is estimated, admission requires free space minus that estimate to stay at or above the reserve. Before refusing, Homeboy runs its bounded repository-artifact retention (for work roots inside Git) and a bounded pass over its own data root (runtime temp and terminal runs past retention), then remeasures. A refusal reports the bytes Homeboy holds under its data root by top-level directory and the prune command `homeboy --placement local cleanup --include runtime-tmp,terminal-runs,persisted-run-artifacts,orphaned-artifact-bytes --apply`. `0` explicitly disables this pressure admission.
- `automatic_retention_max_run_seconds` — Cooperative wall-clock budget for one automatic pass (default: 60). The executor yields between stores; a category never interrupts an in-progress safe mutation.

Runner-side age floors are deliberately *not* configuration keys. Both the
runner Lab-workspace and managed-binary-cache floors live on a remote host whose
clock and in-flight uploads the controller cannot fully observe, so lowering
them stays an explicit per-invocation `--min-age-hours` argument instead of a
persisted default that would silently apply to every future sweep.

### `AgentTaskConfig`

- `default_backend` — Optional default agent-task backend.
- `secrets` — Secret sources keyed by secret name.
- `rotation` — Global provider rotation policy. Per-plan `options.rotation` and per-task `metadata.provider_rotation` take precedence.

### `AgentTaskSecretSource`

- `source` — Secret source kind; defaults to `env`.
- `env_var`
- `path`
- `scope`
- `name`
- `field`
- `value`

### `NotificationConfig`

- `default_transport` — Optional installed extension transport used for route-less outcomes. Cook and cook-batch also consult its resolver at launch when there is no explicit, propagated, or session route.
- `transport_env` — Non-secret settings for notification transports on this host, whether delivery runs in the CLI, local daemon, or runner service daemon. The delivering process's environment takes precedence. Secret-looking keys are refused; pass secrets as `*_FILE` paths.

#### Session notifications

Homeboy can deliver an outcome as a turn in the agent session that started the
run, without an extension. An explicit transport or route (including propagated
notification context) wins. Otherwise, Homeboy selects the built-in `session`
transport when the caller supplies both a thread ID and a sender, before
falling back to the normal extension/default path.

| Variable | Meaning |
| --- | --- |
| `HOMEBOY_SESSION_THREAD_ID` | The caller's opaque, non-secret thread ID, up to 4096 bytes on a single line with no control characters. Set this in the invoking session's environment. |
| `HOMEBOY_SESSION_SEND_COMMAND` | Sender command, split on whitespace and executed without a shell as `<command...> --thread <thread-id> --prompt <text>`. Exit zero confirms delivery. |
| `HOMEBOY_SESSION_SEND_URL` | HTTP(S) sender endpoint, instead of the command. |
| `HOMEBOY_SESSION_SEND_TOKEN` / `HOMEBOY_SESSION_SEND_TOKEN_FILE` | HTTP bearer token from the delivering process's environment or from a file. Use the file option with `transport_env`. |

The run stores the thread ID, not the sender configuration. A daemon, an outbox
retry, or a recovered run uses that stored ID rather than its own session
context. Configure the sender on the delivering host; for example:

```sh
homeboy config set /notifications/transport_env '{
  "HOMEBOY_SESSION_SEND_URL":"http://127.0.0.1:29989/send",
  "HOMEBOY_SESSION_SEND_TOKEN_FILE":"/path/to/session-send-token"}'
```

The HTTP sender receives a POST with `Authorization: Bearer <token>` and this
JSON body:

```json
{"options":{"thread":"<thread-id>","prompt":"<notification text>"}}
```

A 2xx response confirms delivery unless the last NDJSON `{"exit":<code>}`
reports a non-zero exit. HTTP 401 and 403 are authentication errors. Delivery
diagnostics do not include the token, its file path, or the endpoint. Failures
use the notification outbox's existing retry policy. The prompt is plain
Markdown; queued, started, and progress events do not start turns.

### `ResidentServiceConfig`

- `id` — Stable service identifier used in upgrade result reporting.
- `systemd_unit` — Unit restarted with `systemctl restart <unit>` when no explicit command is set.
- `restart_command` — Explicit restart command, overriding the systemd default.

### `InstallMethodsConfig`

- `homebrew`
- `cargo`
- `source`
- `binary`

### `InstallMethodConfig`

- `path_patterns`
- `upgrade_command`
- `list_command`

### `VersionCandidateConfig`

- `file`
- `pattern`

### `DeployConfig`

- `scp_flags`
- `artifact_prefix`
- `default_ssh_port`

### `PermissionsConfig`

- `local`
- `remote`

### `ProvidesConfig`

- `file_extensions` — File extensions this extension can process (e.g., ["php", "inc"]).
- `capabilities` — Capabilities this extension supports (e.g., ["fingerprint", "refactor"]).

### `ScriptsConfig`

- `fingerprint` — Script that extracts structural fingerprints from source files. Receives file content on stdin, outputs FileFingerprint JSON on stdout.
- `refactor` — Script that applies refactoring edits to source files. Receives edit instructions on stdin, outputs transformed content on stdout.

### `RequirementsConfig`

- `extensions`
- `components`

### `CliHelpConfig`

- `project_id_help`
- `args_help`
- `examples`

### `CliConfig`

- `tool`
- `display_name`
- `command_template`
- `default_cli_path`
- `working_dir_template`
- `settings_flags`
- `help`

### `DiscoveryConfig`

- `find_command`
- `base_path_transform`
- `display_name_command`

### `VersionPatternConfig`

- `extension`
- `pattern`

### `SinceTagConfig`

- `extensions` — File extensions to scan (e.g., [".php"]).
- `placeholder_pattern` — Regex pattern matching placeholder versions in `@since` tags. Default: `0\.0\.0|NEXT|TBD|TODO|UNRELEASED|x\.x\.x`

### `BuildConfig`

- `artifact_extensions`
- `script_names`
- `command_template`
- `extension_script`
- `pre_build_script`
- `artifact_pattern` — Default artifact path pattern with template support. Supports: {component_id}, {local_path}
- `cleanup_paths` — Paths to clean up after successful deploy (e.g., node_modules, vendor, target)

### `ArtifactCleanupConfig`

Extension manifest key: `artifact_cleanup`. Declares the reconstructable
install/build trees the extension owns so canonical `homeboy cleanup artifacts`
can inventory and reclaim them across managed worktrees. The extension declares
what is reconstructable and how to rehydrate it; Homeboy owns dry-run/apply,
path containment, age and liveness gating, Git safety, limits, and byte
accounting.

- `declarations` — List of `ArtifactCleanupDeclaration`.

### `ArtifactCleanupDeclaration`

- `id` — Stable identifier, unique within the extension. Reported as the candidate `kind`.
- `category` — One of `dependencies`, `build_output`, `build_cache`, `release_asset`. Only the first three are removal candidates; `release_asset` is inventoried and always preserved.
- `path` — Artifact path relative to each resolved install scope.
- `scopes` — List of `ArtifactCleanupScope`. Defaults to the worktree root.
- `rehydrate_command` — Operator-facing command that reinstalls or regenerates the artifact. Reported per worktree.
- `min_age_days` — Age floor before removal is allowed. Composes with `--min-age-days`; the stricter one wins.
- `description` — Retention/readiness tradeoff for this declaration.

### `ArtifactCleanupScope`

- `manifest_files` — Files that must all exist in a directory for it to count as an install scope. Empty resolves the worktree root unconditionally.
- `nested` — Resolve nested install scopes below the worktree root, not just the root.
- `max_depth` — Depth bound for nested discovery, relative to the worktree root. Defaults to `6`.

Nested discovery never descends into a directory that is itself a declared
artifact path, so a nested scope rule cannot degrade into a recursive deletion
glob.

### `LintConfig`

- `extension_script`

### `RuntimeConfig`

- `runtime_type` — Legacy UI/runtime hint (python/shell/cli). CLI ignores this field.
- `run_command` — Shell command to execute when running the extension. Template variables: {{entrypoint}}, {{args}}, {{extensionPath}}, plus project context vars.
- `setup_command` — Shell command to set up the extension (e.g., create venv, install deps).
- `ready_check` — Shell command to check if extension is ready. Exit 0 = ready.
- `env` — Environment variables to set when running the extension.
- `entrypoint` — Entry point file (used in template substitution).
- `args` — Default args template (used in template substitution).
- `default_site` — Default site for this extension (used by some CLI extensions).
- `dependencies` — Legacy UI/runtime hint for Python dependencies to install.
- `playwright_browsers` — Legacy UI/runtime hint for Playwright browsers to install.

### `InputConfig`

- `id`
- `input_type`
- `label`
- `placeholder`
- `default`
- `min`
- `max`
- `options`
- `arg`

### `OutputConfig`

- `schema`
- `display`
- `selectable`

### `ActionConfig`

- `id`
- `label`
- `action_type`
- `payload`
- `command`
- `builtin` — Legacy UI action type. CLI parses but does not execute.
- `column` — Column identifier for copy-column builtin action.

### `SettingConfig`

- `id`
- `setting_type`
- `label`
- `placeholder`
- `default`

### `RemoteFileConfig`

- `pinned_files`

## Manifests

### `ExtensionManifest`

- `id`
- `name`
- `version`
- `provides`
- `scripts`
- `icon`
- `description`
- `author`
- `homepage`
- `source_url`
- `deploy`
- `executable`
- `platform`
- `cli`
- `build`
- `lint`
- `test`
- `bench`
- `actions`
- `hooks`
- `settings`
- `requires`
- `extra`
- `extension_path`
# Git transport policy isolation

Git child processes select host policy from the operation's remote URL. Named
remotes use Git's URL resolution, including push URLs for pushes. Worktree
hydration uses configured promisor remotes rather than assuming `origin`.
Process-wide proxy and helper policy is applied only when the resolved targets
share one hostname; ambiguous multi-host operations receive no automatic host
policy. Stored remote URLs, repository identity, and persistent Git configuration
are not rewritten.

Lab bundle hydration applies this policy on the controller, including batched
missing-object fetches and selected-ref repair for partial clones. The controller
seals the complete selected object closure with lazy fetching disabled; the Lab
installs and verifies that bundle without source-remote access or receiving the
controller's proxy or credential-helper policy. Workspace deadlines and
cancellation continue to supervise the controller's Git processes.

Host environment precedence is global host configuration, then component host
configuration, then explicit child environment; inherited environment remains the
fallback. `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_*`, and `GIT_CONFIG_VALUE_*` are one
structured layer: supplying any of them replaces the lower layer's whole slot
set. A layer without a count disables those slots; a count with missing slots
is left for Git to reject rather than borrowing another policy's values.
Credential values remain owned by the configured credential helper.
