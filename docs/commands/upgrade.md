# `homeboy upgrade`

## Synopsis

```sh
homeboy upgrade [OPTIONS]
```

## Description

Upgrades Homeboy to the latest version. The command auto-detects the installation method (Homebrew, source build, or downloaded release binary) and runs the appropriate upgrade process.

When a controller upgrade finds multiple distinct executable `homeboy` binaries on `PATH`, it warns on stderr and names the first match and the paths it shadows. The warning does not change which controller is selected for upgrade or the exit status. Use the intended binary's full path or adjust `PATH` order.

By default, `homeboy upgrade` upgrades the controller and converges all configured, connected runners, even if the controller is already current. Repeat `--upgrade-runner <runner-id>` to limit convergence to a subset. Convergence can restart a runner's shared daemon while its jobs are running.

### GitHub authentication

Upgrade resolves credentials once per process: nonempty `GH_TOKEN`, then
`GITHUB_TOKEN`, then `gh auth token --hostname github.com` (up to five seconds).
If the CLI is missing, logged out, or fails, requests remain anonymous. Tokens
are sent only to `https://api.github.com`. Check and upgrade JSON report
`token_source` as `env`, `gh_cli`, or `none`. Rate-limit errors name the reset
time in RFC 3339 and recommend `gh auth login` or setting `GH_TOKEN`.

For binaries older than v0.448.2 affected by authenticated release selection,
use `GH_TOKEN= homeboy upgrade` (also unset `GITHUB_TOKEN` if set), or reinstall
with the install script. This historical escape hatch does not disable the
`gh` fallback in current binaries.

### Extension refresh

After promotion, the newly installed controller refreshes extensions with
`extension update --all --placement local`, so the refresh uses the installed
build's manifest support. Upgrade reports that refresh's skip reasons and
recovery commands without repeating it. If the installed controller cannot
return a result with skip details, upgrade logs why and refreshes in the
invoking process. When the controller is already current, the refresh runs in
process as usual.

### Runner convergence

Each selected SSH runner goes through the same runner-binary convergence as `homeboy runner connect` (see [runner connection](../architecture/runner-connection.md#binary-convergence)). The target is the controller identity the upgrade just installed, not the build of the process running the upgrade. Convergence compares the runner's configured `homeboy_path` (its `self identity`) with that target and installs the target's exact release tag through `refresh-homeboy`'s verified release path only when the runner is older. It never downgrades. SSH maintenance runs outside the workload queue, so workload admission, reservations, and pressure holds do not block it. Busy and idle runners use the same in-place refresh; the restarted daemon re-adopts active jobs. The upgrade reports the version transition and the number of jobs observed across the handoff.

Outside an upgrade, `homeboy runner connect <runner>` runs this same convergence against the current controller, so it is the normal way to bring a single runner up to date. `homeboy runner refresh-homeboy` is for explicit refs (`--ref`), selecting an existing binary (`--select`), downgrades (`--allow-downgrade`), dev builds (`runner dev-sync`), and the manual fallback below when convergence failed.

Runners without a configured `homeboy_path` are left out of binary convergence. A configured local runner's pin is repointed only after the controller executable on disk matches the upgrade target's build identity. The discovered `host-daemon` gets its path from its live lease, so its executable is handled by the controller's resident-daemon lifecycle, not by runner config. If the local pin cannot be repointed, upgrade logs the reason and skips it without marking runner convergence partial.

Each SSH convergence outcome maps onto the runner's upgrade entry like this:

| Convergence status | Entry |
| --- | --- |
| `converged` | `success: true`, `upgraded: true`, `new_version` is the target version |
| `already_current` | `success: true`, `upgraded: false`; nothing is installed |
| `failed`, `skipped_unverifiable` | `success: false`; `detail` keeps the attributed cause; recover with `homeboy runner refresh-homeboy <runner> --ref v<target>` |
| `skipped_remote_newer`, `skipped_dev_build` | `success: false`, with no recovery command (the runner is never downgraded, and a dev build has no published release) |

Both outcomes report connected-daemon drift (`stale_daemon`) and the observed runner-service binaries (`service_binaries`). Only `converged` syncs extensions with portable source metadata (`source_url` plus `source_revision`) and attempts the in-place handoff for a stale runner service. `already_current` skips release acquisition, extension sync, and service refresh. If a service still runs an older binary, the entry reports the drift and the `homeboy runner refresh-homeboy … --select …` recovery command.

If runner binary convergence fails, there is no follow-up service restart. A zero exit from `refresh-homeboy` is not sufficient: the refresh must verify the daemon, and after service handoff the same unit must be observed active and running the target version. A selected runner that does not converge makes the command exit nonzero even if `upgraded: true` records a successful controller replacement.

If runner preflight stops a controller upgrade, the summary and persisted
failure name the runner and its reason. The controller is left unchanged. Fix
the reported problem on the runner, then run `homeboy upgrade` again.

Controller upgrades install the verified binary and replace a stale resident
daemon under its exact lease in the same state directory. If a service manager
owns that daemon, it starts the replacement. If no daemon is running in this
state directory after a binary swap, the upgrade starts the installed daemon
unless a service-managed daemon already serves the store from another directory.
In that case, it starts nothing and reports any stale host runner service as
pending restart instead of restarting it.
Startup recovery resumes in-flight work; upgrades do not drain, cancel, or
block new Cook admission. A candidate with a different observation-store schema
is refused while non-terminal work exists, naming that work and leaving all
binaries unchanged.

## Options

- `status [ID]`: Inspect a persisted upgrade operation. Reports whether binary promotion and optional extension/runner refresh completed. Omit `ID` to read the latest upgrade run. Also available as `homeboy runs show <id>`.
- `--check`: Check for updates without installing. Returns version information without making changes.
- `--force`: Force upgrade even if already at the latest version; does not cancel active work.
- `--skip-extensions`: Skip automatic extension updates.
- `--upgrade-runner`: Select configured runners to converge with the controller upgrade. Repeat to target multiple runners.
- `--runner-only`: Preserve the controller and refresh only runners: those selected with `--upgrade-runner`, or connected SSH runners and configured local pins when none is selected. The response explicitly reports this partial scope and the exact controller-plus-runner convergence command. A controller upgrade hands its runner phase to the newly installed binary this way, so runner convergence follows the installed release's policy rather than the replaced binary's.
- `--method`: Override install method detection (`homebrew|source|binary`).
- `--version <TAG>`: Pin the published release to install (`v0.332.0` or `0.332.0`). When `--method` is omitted, this infers `--method binary` and reports that choice before mutation. An explicit incompatible method is rejected. A pin also implies `--force` at the release gate so a deliberate downgrade is not discarded as "already at latest".

## Release selection for binary installs

Binary installs download a release asset named `homeboy-<target triple>.tar.xz`, plus its `.sha256` sidecar. A release published without this platform's pair cannot be installed here, so `upgrade` does not simply resolve the newest tag:

- **`--check` verifies an installable artifact**, not just a newer version string. `latest_version` is the newest release carrying an artifact for the running target, and `update_available` is keyed off it. A release this platform cannot install is never reported as available.
- **Selection falls back** to the newest release that does have this target's asset, and says so: `v0.333.0 has no x86_64-unknown-linux-gnu asset; upgrading to v0.332.0 instead.`
- **`--version <TAG>` pins deliberately.** With no explicit `--method`, a pin selects the binary install method even when the current controller was installed by Cargo. A pin to a release with no asset for this target is refused before any binary mutation, naming the asset it looked for and the releases that would work.
- **The target triple is detected honestly.** An OS/architecture pair Homeboy publishes no assets for is reported as undetermined; asset availability is then explicitly *not verified* rather than guessed.
- **A 404 names the resolved asset URL and the target triple** it looked for, so diagnosing a missing asset does not require listing release assets by hand.

Binary upgrades run the same `homeboy-installer.sh` that is published as a release asset, with `HOMEBOY_INSTALL_STAGE_ONLY=1` and `HOMEBOY_INSTALL_PATH` pointing into an isolated stage. In that mode the installer only downloads, checksum- and version-verifies, and places the candidate in the stage; Homeboy then verifies the staged candidate, queries its observation-store schema before replacement, and atomically promotes it over the active binary. The installer honors `HOMEBOY_UPGRADE_RELEASE_TAG` to download from a specific tag instead of `releases/latest/download`; `upgrade` sets it from the release it selected.

Controllers released before the bootstrap admission contract can recover without
running their legacy `upgrade` command by invoking the pinned release installer:

```sh
curl -fsSL https://github.com/Extra-Chill/homeboy/releases/download/v<fixed-version>/homeboy-installer.sh | sh
```

The installer stages the candidate, has that candidate read durable ownership
with the legacy controller identity, and only replaces the installed binary when
the candidate admission succeeds.

## Installation Method Detection

Homeboy detects how it was installed and uses the appropriate upgrade method:

| Method | Detection | Upgrade Command |
|--------|-----------|-----------------|
| Homebrew | Binary path contains `/Cellar/` or `/homebrew/`, or `brew list homeboy` succeeds | `brew update && brew upgrade homeboy` |
| Source | The version carries `+<sha>` without the official release build marker, or the executable is in `.cargo/bin`, `target/release`, or `target/debug` | Builds and promotes from a source checkout; never downloads a release binary |
| Binary | Executable matches a binary install path such as `~/.local/bin/homeboy` or `/usr/local/bin/homeboy` and does not match a source or Homebrew install | Runs `homeboy-installer.sh` in stage-only mode, then verifies, admits, and promotes the staged release over the current binary |

Source upgrades prefer the primary registered `homeboy` checkout. Keep that
checkout on its default branch, or pass `--source-path <PATH>` to build an
explicit checkout at its current revision. Homeboy refuses dirty Git checkouts
and fast-forwards an implicitly selected checkout with an upstream before
recording the revision to build. If Git cannot fast-forward, the build does not
start. Detached checkouts and branches without an upstream are built as-is.
The source install's check notice prints `cargo install --locked --path
<checkout>` for a manual rebuild.

If the installation method cannot be detected, an error is returned with manual upgrade instructions. You can also override detection:

```sh
homeboy upgrade --method binary
```

## Examples

Check for updates:

```sh
homeboy upgrade --check
```

Upgrade to the latest version:

```sh
homeboy upgrade
```

Force reinstall:

```sh
homeboy upgrade --force
```

Pin a specific published release (infers a binary install):

```sh
homeboy upgrade --version v0.332.0
```

Upgrade the controller and converge an explicitly selected runner:

```sh
homeboy upgrade --upgrade-runner lab
```

## JSON output

> Note: all command output is wrapped in the global JSON envelope described in the [JSON output contract](../architecture/output-system.md).

`homeboy upgrade --check` data payload:

- `command`: `upgrade.check`
- `current_version`: Current installed version
- `latest_version`: The release an upgrade would install. For asset-installed methods this is the newest release carrying an artifact for `target`. Null when the network check failed, or when no published release ships this target's artifact
- `update_available`: Boolean indicating if an installable update is available
- `install_method`: Detected installation method (`homebrew`, `binary`, `source`, or `unknown`)
- `target`: Running target triple. Omitted when the OS/architecture pair could not be identified, which means asset availability was *not verified*
- `newest_version`: Newest published release, whatever its asset inventory. Equal to `latest_version` on a healthy release train
- `uninstallable_versions`: Releases newer than `latest_version` passed over for want of a `target` asset, newest first
- `notice`: Includes the manual rebuild command for a registered source checkout, or explains release selection and target availability for binary installs

`homeboy self status <ID>` returns the operation directly. Without an ID, `homeboy self status` includes the latest operation under `upgrade` when present. Operation fields:

- `command`: `self.status`
- `operation_id`: Persisted observation-run id
- `status`: Observation run status (`running`, `pass`, `error`, ...)
- `phase`: Current or terminal upgrade phase
- `elapsed_seconds`: Bounded elapsed time for the recorded phase
- `controller` / `extensions` / `runners`: Independent component statuses
- `note`: Present when a running record's owner process is no longer alive

Status reads reconcile an upgrade record whose owner has exited to
a non-success interrupted terminal state, projecting any pending binary
replacement from its durable checkpoint. A proven controller replacement
remains visible independently from incomplete extension or runner refresh.
Controller replacement does not wait for live runtime-generation pins.
Upgrades run in the foreground through binary promotion and daemon restart
resumption. A queued worker is not reported as successful completion. Only the
controller admission window is fenced while existing Cooks finish. Runner jobs
keep running and later complete through the upgraded controller. After the
controller upgrade, each selected runner converges on the installed release:
busy and idle runners refresh in place, with active jobs re-adopted by the
restarted daemon. No separate refresh command is needed.

`homeboy upgrade` data payload:

- `command`: `upgrade`
- `operation_id`: Durable observation-run id persisted before mutation. Inspect later with `homeboy self status <id>`
- `install_method`: Installation method used for upgrade
- `previous_version`: Version before upgrade
- `new_version`: Version after upgrade (may be null)
- `upgraded`: Whether the controller binary was upgraded, independent of runner success
- `runner_convergence`: `skipped` when no runner convergence was requested; otherwise reports the convergence disposition
- `partial`: Present and true when a selected runner did not converge with the controller
- `message`: Human-readable status message
- `restart_required`: Boolean indicating if a restart is needed (true only for source installs)
- `extensions_updated`: Extension upgrade entries when installed extensions were checked
- `extensions_skipped`: Extension IDs that could not be updated
- `projects_migrated`: Project config migration entries
- `runners_updated`: Runner upgrade entries for configured runners that completed successfully
- `runners_skipped`: Runner upgrade entries for configured runners that failed or could not verify a version

Runner upgrade entries include the configured `homeboy_path`, observed configured executable version, optional bare `homeboy` version, optional path drift detail, per-extension sync successes/failures, and optional stale-daemon remediation commands.

## Exit code

- `0`: Completed upgrade; any selected runners converged and restored admission.
- Non-zero: Schema-change refusal, preflight failure, partial upgrade, failed component, interrupted operation, pending service restart, or admission-readiness failure.

## Notes

- Version checking queries the GitHub Releases API. Network failures are handled gracefully.
- On Unix platforms, successful source installs automatically restart into the new binary. Binary and package-manager installs do not require a restart.
- Upgrade persists a durable operation before controller mutation. Long extension refresh emits bounded `[upgrade] phase=... elapsed=Ns` heartbeats. `homeboy self status <ID>` reconciles dead foreground owners and reports whether the destination hash matches the selected release's durably recorded sha256; optional refresh is marked interrupted when its owner exits.

## Related

- [release](release.md)
- [extension](extension.md)
