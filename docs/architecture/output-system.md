# JSON output contract

Homeboy prints JSON to stdout for most commands.

Exceptions:

- `homeboy self docs` prints raw markdown (or newline-delimited topic names for `homeboy self docs list`).
- `homeboy review --report pr-comment` prints a raw markdown PR-comment report.
- `homeboy trace --report markdown` prints a raw markdown trace report.
- `homeboy runs compare` prints raw markdown unless `--output` is provided.
- `homeboy runs report failure-digest` prints raw markdown because markdown is currently the only report format.
- `homeboy ssh` connect mode uses interactive passthrough output.

For raw markdown commands, `--output <path>` still writes a JSON file when the
command supports output artifacts. The generic output-file shape is the normal
success envelope with `data` set to the rendered markdown string. Commands with
special output artifacts keep their documented artifact contract: `review`
writes the stable review artifact, and `trace --json-summary` writes the trace
summary artifact.

## Top-level envelope

In JSON mode, Homeboy prints a `homeboy/command-result/v3` envelope around the
**command-specific output struct**.

Success:

```json
{
  "schema": "homeboy/command-result/v3",
  "command": "runs.show",
  "success": true,
  "exit_code": 0,
  "status": "succeeded",
  "run": {
    "id": "bench-run-42",
    "kind": "bench",
    "source": "homeboy-observation-store",
    "status_command": "homeboy runs show bench-run-42",
    "watch_command": "homeboy runs watch bench-run-42"
  },
  "refs": {
    "runs": [
      {
        "id": "bench-run-42",
        "kind": "bench",
        "source": "homeboy-observation-store",
        "status_command": "homeboy runs show bench-run-42",
        "watch_command": "homeboy runs watch bench-run-42"
      }
    ]
  },
  "next_actions": [
    {
      "label": "show run",
      "command": "homeboy runs show bench-run-42",
      "kind": "show"
    }
  ],
  "artifacts": [
    {
      "id": "bench_artifact",
      "kind": "bench_artifact",
      "uri": "/tmp/bench-result.json",
      "semantic_key": "file"
    }
  ],
  "data": { "...": "..." }
}
```

For `homeboy agent-task status`, `success` and `exit_code` describe whether the
read completed, while `status` reports the inspected run's lifecycle state, so
a Cook still queued or waiting on admission reads `queued` or `running`, never
`succeeded`. The same value is exposed as `subject_state` (for example
`queued`, `running`, `failed`, or `succeeded`), and the human summary renders
its headline and `Phase:` from the same projection.
Status reads exit zero even when the subject needs action; use
`--strict-subject-exit` to preserve the legacy nonzero exit behavior. A payload
that planned work without executing it (cook-batch without `--run-plan`, or
`--dry-run`) reports envelope status `planned` rather than `succeeded`.

Failure:

```json
{
  "success": false,
  "error": {
    "code": "internal.unexpected",
    "message": "Human-readable message",
    "details": {}
  }
}
```

Notes:

- `data` is omitted on failure.
- `error` is omitted on success.
- `error.hints`/`error.retryable` are omitted when not set.
- JSON serialization errors return `internal.json_error` (no silent fallback).
- `next_actions`, `refs`, `artifacts`, and `evidence` are populated only from
  typed command-output metadata. The envelope does not infer them from incidental
  payload keys such as `run_id`, `hints`, or `artifact_path`.
- `subject_state` is currently emitted only by `agent-task status`; it is
  omitted for unrelated payloads that happen to contain a `state` field.

## Actionable result metadata

Command handlers that have actionable follow-ups attach a reserved
`_homeboy_actionable` field to their serializable output at the point they build
the payload. The response layer consumes that reserved field, removes it from
`data`, and copies the typed values into the envelope.

The reserved metadata shape is:

```json
{
  "run": { "id": "run-id", "kind": "bench", "source": "...", "status_command": "...", "watch_command": "..." },
  "refs": {
    "runs": [],
    "jobs": [],
    "agent_tasks": []
  },
  "next_actions": [
    { "label": "review run", "command": "homeboy agent-task review run-id", "kind": "show" }
  ],
  "artifacts": [],
  "evidence": []
}
```

`next_actions[].kind` is optional and currently uses `watch`, `show`,
`artifacts`, or `repair`. Commands not migrated to this metadata contract emit
empty actionable envelope fields rather than guessed actions.

### Declared-but-broken metadata

Lifting `_homeboy_actionable` removes it from `data` whether or not it parses.
When it does not parse, dropping it silently would leave the consumer with a
well-formed envelope asserting there is no run — indistinguishable from a
command that never declared one. So the failure is reported in-band on
`contract_warnings`:

```json
{
  "contract_warnings": [
    {
      "code": "actionable_metadata_unparsable",
      "message": "actionable metadata at `/_homeboy_actionable` does not match the command-result contract and could not be lifted into the envelope: missing field `watch_command`",
      "pointer": "/stages/1/_homeboy_actionable"
    }
  ]
}
```

`pointer` is an RFC 6901 JSON pointer into the payload that became `data`.
`contract_warnings` is additive and omitted when empty, so the serialized shape
of a healthy result is unchanged and pre-existing v3 consumers keep parsing it.
An orchestrator that wants to fail loudly on contract regressions can treat a
non-empty `contract_warnings` as a producer bug.

## Full status report output

The `homeboy project status --full` command returns actionable intelligence about the current context.

### Status section

The `status` object surfaces what needs attention:

```json
{
  "status": {
    "ready_to_deploy": ["component-a", "component-b"],
    "needs_release": ["component-c"],
    "has_uncommitted": ["component-d"],
    "config_gaps": 5
  }
}
```

Fields (all arrays/counts skip serialization when empty/zero):
- `ready_to_deploy`: Components in a clean release state — no uncommitted changes
  and no commits since the last version tag. **Git/workspace state only**: it
  means "has a release tag that *could* be deployed", NOT "the deploy target is
  behind the latest release". For a target-accurate diff, run
  `homeboy project status <project>` and inspect the `outdated` components. See #4588.
- `ready_to_deploy_note`: Present only when `ready_to_deploy` is non-empty.
  A clarifying string warning that the list is git-state-only and pointing at
  `homeboy project status <project>` for the target-accurate deploy diff.
- `needs_release`: Components with releasable code commits since the current version baseline
- `has_uncommitted`: Components with uncommitted changes in working directory
- `config_gaps`: Total count of configuration gaps across all components

### Summary section

The `summary` object provides counts for quick overview:

```json
{
  "summary": {
    "total_components": 24,
    "by_extension": { "wordpress": 21, "rust": 2, "swift": 1 },
    "by_status": { "clean": 5, "uncommitted": 8, "needs_release": 11 }
  }
}
```

### Components section

Components are returned in compact `ComponentSummary` format:

```json
{
  "components": [
    {
      "id": "extra-chill-blog",
      "path": "extrachill-plugins/extrachill-blog",
      "extension": "wordpress",
      "status": "needs_release",
      "commits_since_version": 2
    }
  ]
}
```

For full component details, use `homeboy component show <id>`.

### Next steps

The `next_steps` array contains context-aware actionable guidance based on the current status:

```json
{
  "next_steps": [
    "8 components have uncommitted changes. Review with `homeboy release changes <id>`.",
    "11 components have unreleased commits. Release with `homeboy release <id>`."
  ]
}
```

## Error fields

`error` is a `CliError`.

- `code` (string): stable error code (see `homeboy::error::ErrorCode::as_str()`).
- `message` (string): human-readable message.
- `details` (JSON value): structured error details (may be `{}`).
- `hints` (optional array): additional guidance.
- `retryable` (optional bool): when present, indicates whether retry may succeed.

## Exit codes

- Each subcommand returns `Result<(T, i32)>` where `T` is the success payload and `i32` is the intended process exit code.
- On success, the process exit code is the returned `i32`.
- On error, Homeboy maps error codes to exit codes:

| Exit code | Meaning (by error code group) |
|---:|---|
| 1 | internal errors (`internal.*`) |
| 2 | config/validation errors (`config.*`, `validation.*`), removed commands (`command.removed`) |
| 4 | not found / missing state (`project.not_found`, `server.not_found`, `component.not_found`, `extension.not_found`, `project.no_active`) |
| 5 | release skipped — no tag/package/GitHub Release produced (`release` when the plan reports `status: "skipped"`; the data payload still carries `skipped_reason` + an actionable force hint) |
| 10 | SSH errors (`ssh.*`) |
| 20 | remote/deploy/git errors (`remote.*`, `deploy.*`, `git.*`) |

Note: `0` means success and `3` means a release completed with post-release warnings. A non-zero exit code makes the JSON envelope report `success: false`, even when `data` is present (e.g. a skipped release returns its full result payload alongside `success: false`).

## Success payload

On success, `data` is the command-specific output struct (varies by command).

## Output Contract Coverage

Automation-facing JSON surfaces should keep behavior-level coverage for routing,
envelope semantics, and public variant discrimination. Prefer command execution or
focused contract assertions over golden fixtures that only serialize hand-built
payload structs and compare them with checked-in JSON produced from the same code.

## Progressive Disclosure Budgets

Agent-facing readers use one finite output contract from `homeboy-core`'s
`output` module:

- `compact_summary` returns fixed summary fields only.
- `bounded_collection` defaults to 20 items and 64 KiB of serialized items.
- `bounded_stream` defaults to 200 events, 64 KiB, and five minutes.
- `lossless_export` is explicit through a command's `--full --output <path>`
  pair or a command-specific export artifact.

Bounded payloads add `output_budget` with stable `total_items`,
`returned_items`, `omitted_items`, `total_bytes`, `returned_bytes`,
`omitted_bytes`, `total_bytes_known`, `truncated`, `continue_command`, and
`export_command` fields. Byte totals are marked incomplete rather than forcing a
reader to serialize an unbounded source merely to calculate metadata. The item payload schema remains unchanged. Continuations are focused commands;
exports are the explicit lossless path rather than an unbounded stdout default.

## Observation-backed payloads

`--output` remains the per-invocation command-result artifact. It must continue
to work for CI wrappers, scripts, and environments where the local observation
SQLite database is unavailable.

Observation-backed commands may add an optional `observation` field using the
`homeboy/observation-pointer/v1` shape:

```json
{
  "observation": {
    "schema": "homeboy/observation-pointer/v1",
    "run_id": "abc123",
    "kind": "review",
    "details": {
      "query": "homeboy runs show abc123",
      "artifacts": "homeboy runs artifacts abc123",
      "export_bundle": "homeboy runs export --run abc123 --output ~/.local/share/homeboy/exports/abc123"
    }
  }
}
```

Rules:

- The field is additive and optional; absence means the best-effort observation
  write was unavailable or the command is not observation-backed.
- Existing command payload fields stay intact for backward compatibility.
- Heavy evidence should live in observation records when available; command
  output should keep summary/counts/status and include exact drill-down commands.
- Export examples should point outside the source checkout. CI wrappers should
  stage observation bundles under runner temp storage before uploading them as
  the `homeboy-observations` artifact.
- Observation store failures must not fail an otherwise successful command.

## Command payload conventions

Many command outputs include a `command` string field:

- Values follow a dotted namespace (for example: `project.show`, `server.key.generate`).

## Captured Output

Commands that execute external processes include captured output in their response
when running in non-interactive mode.

The `CapturedOutput` primitive (`crates/homeboy-engine-primitives/src/command.rs`, re-exported as `crate::core::engine::command`) provides:
- `stdout`: Captured standard output (omitted if empty)
- `stderr`: Captured standard error (omitted if empty)

Commands using this primitive:
- `extension run` (captured mode only)
- `lint`
- `test`
- `build`

## Related

- [CI result JSON contract](ci-results-contract.md)
- [Self docs command JSON](../commands/self.md)
