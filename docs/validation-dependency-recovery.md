# Validation Dependency Recovery

## Behavior

An explicit `validation_dependencies` setting replaces the manifest's list
for hygiene and Lab source selection, including an explicit empty array. Values
must be arrays of nonempty strings; malformed overrides fail rather than
silently disabling dependency validation. Without an override, manifest
selection is unchanged.

Local extension runs take `validation_dependencies` from the `homeboy.json`
of the checkout being validated, so a worktree or PR branch can prove a new
declaration before it merges.
An extension-scoped declaration (`extensions.<id>` or
`extensions.<id>.settings`) wins over the top-level key. Either one replaces
the registered component's extension setting. `--setting` / `--setting-json`
overrides still win over both.

CLI settings-file, string-setting, and JSON-setting precedence is resolved
before Lab materialization. The profile snapshot is shared with portable
argument construction. The selected sources flow through workspace sync and
controller-to-runner path remapping. Internal selection metadata is removed
before constructing the remote command.

Native worktree reuse checks active registration, cleanliness, containment,
and linked Git/branch identity independently from destructive cleanup safety.
A clean committed task branch is reusable even when its commits are unpushed.
Cleanup still refuses unpushed work, and promotion's existing authorized dirty
candidate path is preserved.

Direct-SSH sessions use sealed staging only when the daemon negotiates the
direct staged-execution capability; see
[direct staged execution](direct-staged-execution.md). Reverse-worker staging
uses its own worker-claim lifecycle.
