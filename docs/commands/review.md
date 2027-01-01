# Review Command

Run scoped lint + test in a single invocation against PR-style changes.
`review` also owns the individual quality gates: `review lint`, `review test`,
`review build`, and `review ci`.

Before lint or test starts, review persists its observation and writes a
newline-delimited `homeboy/review-lifecycle/v1` JSON event to stderr. The event
contains the canonical `run_id` and exact `runs show`, `runs watch`, and `runs
cancel` commands. If the foreground client is interrupted, attach without
starting duplicate work:

```bash
homeboy review --run-id <run-id>
homeboy runs watch <run-id>
```

## Synopsis

```bash
homeboy review [component] --changed-since=<ref>
homeboy review [component] --changed-since=<ref> --ci-profile=<profile>
homeboy review [component] --changed-only
homeboy review [component]
homeboy review batch [component] --prs 18,7,42 [--target main] [--remote origin]
homeboy review lint [component]
homeboy review test [component]
homeboy review build [component]
homeboy review ci <list|plan|run|autofix|scope|differential-gate|triage> ...
homeboy review ai [component] --changed-since=<ref>
homeboy review [component] --changed-since=<ref> --ai
```

## Description

`homeboy review` is a thin umbrella that fans out the existing scoped runs of
`lint` and `test` against the same set of changed files, then prints a
single consolidated report. It answers the question:

> *"What would a reviewer see if I ran homeboy on just my PR diff?"*

The umbrella resolves the changed-file list once and passes it to both stages.
Stages run **sequentially** in the order **lint → test**, matching the canonical
verification order.
Output is deterministic and matches each command's per-stage output.

`homeboy review --changed-since=<base>` is the **canonical release-gate proof
command** for agents. Run it through normal/Lab routing — never with
`--placement local` or a source/`cargo` invocation, which are
debugging aids, not proof. See
[Release-gate proof: canonical non-local command path](../operations/release-gate-proof-path.md).

Use `homeboy review <component> --changed-since <ref> --runner <lab>` to
select a Lab runner explicitly. Lab resolves the ref in the controller
checkout and stages the base commit with the candidate for both gates.
`--changed-only` stays local because it scopes to uncommitted working-tree
changes. `--ai` and `--ratchet` also stay local.

## Combined PR gate

`homeboy review batch --prs 18,7,42` fetches the target and the numbered PR
heads from one Git remote (`origin` by default). It targets the remote's default
branch unless you name a branch with `--target`. Homeboy pins those commits for
the whole run, then merges the heads in the order listed into a disposable
checkout. It never lands the PRs or changes the source checkout.

Use `--runner <lab>` to run the whole batch on Lab, including the fetch, merges,
and gate probes. The Git remote must be available and readable from the runner's
checkout; a controller-only remote or credentials are not forwarded.

Homeboy runs the component's `default_verify_gates` from its directory in the
combined checkout, binding `__HOMEBOY_COOK_BASE_SHA__` to the target SHA. If no
commands are declared, it uses the standard full `review` lint and test run.
Run this only for PRs and gate commands you trust to execute on the selected host.

A passing batch runs the gate set once. After a failure, Homeboy checks the
unmodified target and bisects ordered prefixes to find a passing prefix followed
by a failing one. A merge conflict identifies the PR and files without running
gates on the conflicted checkout. The JSON report records each probe and the
pinned input SHAs. `suspect_pr` identifies the PR at the passing/failing
boundary; `drop_pr` is set only when the remaining batch has passed in the
original order. If the target itself fails, the report says `base_failed` and
recommends no omission. The command exits nonzero whenever the requested batch
does not pass, even if the report recommends a PR to drop.

## Individual Quality Gates

`review lint` and `review test` wait for the final result when stdout is a
terminal. Use `--no-wait` to opt out. With piped or redirected stdout, eligible
runs hand off durably by default; pass `--wait` to get the terminal result and
exit status. Placement and eligibility for durable handoff are unchanged.

A run handoff includes `watch_command` and `logs_command` for the existing run,
and `wait_command` to repeat the invocation in waiting mode. Use watch or logs
to inspect the original run without starting another one. For a detached local
review, `runs logs` shows the latest persisted progress and any stage results or
terminal error, not a stream of the worker's output.

Review lint rejects manual changes to configured version fields unless authorized
by release provenance or `release.manual_version_targets`. Dependency and lockfile
changes are allowed when configured versions remain unchanged, including derived
and extension-declared lockfiles. `release.manual_release_lockfiles` is
accepted but has no effect; lockfile edits need no exemption.

### Independent AI review

`review ai` invokes an **operator-installed extension**, independently of lint
and tests. `review --ai` adds that same service after deterministic checks.
Both require `--changed-since` and a clean committed checkout. The review is bound
to the merge-base of that ref and `HEAD`, and the exact candidate SHA. Working-tree
review is unsupported. Candidate changes during execution invalidate the result.

AI findings and a model `block` verdict are **advisory**: a completed review exits
zero. A skipped/incomplete review, timeout, invalid response or tool failure exits
two and is explicitly labelled; an exit-zero provider skip never means reviewed.
Existing deterministic checks retain their exit behavior. Results, normalized
findings, raw bounded streams, usage and candidate provenance are retained in the
review observation and artifact. `runs show <run-id>` inspects that evidence.

Install a private local package using the existing extension lifecycle:

```bash
homeboy extension install /operator/private-reviewer --id=my-reviewer
homeboy review ai my-component --extension=my-reviewer --changed-since=origin/main
# One-off provider settings; component extension settings are used by --ai too.
homeboy review ai my-component --extension=my-reviewer --changed-since=origin/main \
  --setting model=chosen-model --ai-timeout-seconds=300
# Markdown renderer: parent option precedes the action.
homeboy review --report=pr-comment ai my-component \
  --extension=my-reviewer --changed-since=origin/main
```

Link the reviewer alongside the component's lint/test extensions for umbrella
`--ai` use. Exactly one linked contract producer must declare this result schema;
ambiguous or malformed declarations fail before invocation. Local installation
does not require a public registry, repository or provider implementation in core.

The extension uses the existing `contract_producers` manifest contract:

```json
{
  "name": "Private reviewer", "version": "1.0.0",
  "contract_producers": [{
    "id": "review", "phase": "result",
    "invocation": {
      "script": "review", "args": [], "env": ["PATH", "HOME", "REVIEW_TOKEN"],
      "input_schema": "homeboy/ai-review-request/v1",
      "output_schema": "homeboy/ai-review-response/v1"
    },
    "produces": [{"kind": "evidence", "schema": "homeboy/ai-review-response/v1"}]
  }]
}
```

The executable must resolve inside the installed package. It receives one JSON
request on stdin: `schema`, `component`, absolute `checkout`, `base_sha`, `head_sha`
and merged `settings` (manifest defaults → component → CLI). It may also carry an
optional `rubric` with `repository_rules` (the candidate's root `AGENTS.md`) and
`task` (the task text supplied by a caller such as Cook). It emits JSON on
stdout with the response schema, matching `base_sha`/`head_sha`, `execution`
(`completed|skipped|failed`), `verdict` (`pass|findings|block|inconclusive`),
`findings` (standard `HomeboyFinding` records), optional `reason`, `provenance`
and `usage`. Progress belongs on stderr. Providers own authentication and model
selection. Environment is restricted to the declared names; secret values belong
in environment/auth stores rather than settings and are redacted before retention.
Each stream is bounded to 4 MiB. The shared process owner enforces the timeout
and drains descendants. Review-only execution currently uses the host where the
private package is installed; invoke it on a managed runner after installing and
authenticating the package there. Automatic private-package offload is not implied.

The reusable service is `homeboy_review::review::ai::run`. Cook uses it for
opt-in self-review before publication (`agent-task cook --self-review`), running
`review ai` as a gate command at the Cook's gate placement. `--task <text>`
fills the rubric's `task`. `--preflight-only` resolves the reviewer without a
candidate and exits non-zero when none can run on this host.

Use `homeboy review lint`, `homeboy review test`, `homeboy review build`, and
`homeboy review ci` for standalone quality checks.

### Placement of `review lint` and `review test`

Under the default `--placement auto`, `review lint` and `review test` with a
`--changed-since` scope of at most 25 changed files run locally: a quick check
on a small diff finishes faster than a Lab round-trip. Only a `hot` controller
still promotes them to Lab. Larger changed sets and portable full-component
runs prefer a ready Lab runner even when the controller is cool. With no ready
runner, local execution is still subject to controller admission.
`--placement lab` (or `--runner <id>`) requires Lab; `--placement local` keeps
the primary run local. Terminal results identify the execution location and
reason in `placement`. Automatic offloads also explain the routing decision on
stderr.

### `review lint`

Runs the lint workflow. Common flags: `--summary`, `--file`, `--glob`,
`--changed-only`, `--changed-since`, `--ci-job`, `--category`, `--fix`,
`--force`, `--json-summary`, and baseline flags.

With `--changed-since`, review lint uses the committed Git diff for its file
scope and checks the configured changelog against that same list. The GitHub
Action supplies the PR head for the diff, even when lint runs on a synthetic
merge checkout. To check uncommitted edits, use `--changed-only` instead.

When Lab is unavailable (no ready runner, or a Lab-routed run fails on
infrastructure), run the same scoped check on this host:

```sh
homeboy --placement local review lint <component> --changed-since <ref>
```

This runs the component's linked lint extension locally against the files
changed since `<ref>` (for example `origin/main`).

Use `homeboy review lint <component> --baseline` to record the current lint
findings. A complete `homeboy review lint <component> --ratchet` run can then
shrink the matching saved baseline in `homeboy.json`, but only if at least one
known fingerprint disappears and no new fingerprint is found. A matching
baseline must already exist for the same lint population, including its producer
set. Incomplete measurements (for example, missing structured findings or a
skipped producer) do not write a baseline. Ratchet invocations run locally so
any update lands in the source checkout.

File, glob, changed-file, and finding-filtered runs do not write with
`--ratchet`. CI-job and ad hoc settings or extension overrides are also
comparison-only in ratchet mode. In particular, `--changed-since` compares
against the Git base, not against the full saved population; it never removes
out-of-scope fingerprints. To persist an improvement found by a scoped run,
rerun without the scope or overrides. `--ignore-baseline` disables comparison
and ratcheting; `--baseline` explicitly records the current run instead.

`review lint` exits `1` only for findings. When the lint phase fails on
infrastructure (a tool crash, a config error, or a runner that found nothing to
analyse), it exits `2` with `failure.category: "infrastructure"`, even if the
underlying runner exited `1`. Cook gates read that as an environment failure, so
the candidate stays recoverable with `recover --regate` instead of being
rejected. An analyzer that cannot start is never a finding, so no baseline can
absorb it; `producer_summaries` names it with `status: "error"` and the cause in
`metadata.reason`.

With `--changed-since`, a candidate that passes with no findings skips the Git
base measurement. Its `baseline_provenance` reports `resolution: "not_needed"`
and `compared: false`, with no `baseline_comparison` or hint about a failed base
measurement. `--ratchet` still measures the base to report resolved findings.

When comparison is needed, the base can be unmeasurable, for example when its
analyzer config is broken. `baseline_provenance.resolution` is then
`"baseline_invalid"`, and `baseline_provenance.base_failure` holds the cause, the
config path, and the tail of the base's output. If the base cannot establish
whether the candidate's findings are inherited, the candidate exits `2` with
`failure.category: "baseline_invalid"`.

### `review test`

Runs the test workflow. Common flags: `--skip-lint`, `--coverage`,
`--coverage-min`, `--analyze`, `--changed-since`, `--ci-job`, `--differential`, `--json-summary`, and trailing
test-runner args after `--`.

For an unmodified Rust suite run on a clean Git checkout, a local failure
with exact test IDs can trigger a comparison on a ready remote Lab runner.
Homeboy reruns only those IDs at the same commit. Tests confirmed to pass
there are listed under `host_only`; `environment_diagnosis` records observed
OS, architecture, and toolchain differences, not a proven root cause.
Reproduced failures remain blocking in `candidate_failed_tests`. If all
failures are classified `host_only`, the command exits successfully and keeps
the original local evidence for inspection. Without a comparable terminal
result (for example, if the runner is unavailable or skips a test), the
original failure remains unchanged.

Use `homeboy review test <component> --preview` to inspect the test plan
without running it. If the component has no test script or test extension,
Homeboy derives local gates from `.github/workflows/*.yml` and `*.yaml` that
trigger on `pull_request`. It matches `paths` and `paths-ignore` against the
checkout's changes since `--changed-since` or the default branch. Without a
known default branch it compares against the parent commit, if available.
Use `--path .` for an unregistered checkout.

The JSON plan shows each command's workflow, job, step, working directory,
and any skipped items with reasons. Supported shell steps run in job order
on the local machine, using its installed tools; this does not provision a
GitHub runner or reproduce matrices, services, expression contexts, or
third-party actions. A plan with no selected commands runs no tests. Only
run workflow-derived gates from a checkout whose scripts you trust.

For supported `Extra-Chill/homeboy-action` steps and its reusable `ci.yml`,
Homeboy uses the workflow's literal test command options, shared `args`,
component directory, and scope even if the component already has test
configuration. This reproduces the test invocation, not CI provisioning,
sharding, or differential orchestration. Passing explicit test-runner options
such as `--ci-job` or trailing runner arguments keeps the native component
invocation instead.

With `--path` pointing to a package inside a repository, dependency setup
hydrates that package rather than installing dependencies at ancestor workspace
roots. Lab still stages the whole repository so package-relative references to
sibling directories work. Use `--skip-deps-hydration` to skip dependency setup
locally and on Lab; it does not disable the test runner's own runtime setup.

`--differential` classifies a failed candidate against a SHA-keyed local
measurement of `--differential-base` (default `origin/main`). A cache miss is a
blocking `no_baseline` verdict unless `--populate-differential-baseline` is
used to run the base commit in a temporary worktree and record it. Cache keys
include the repository, component configuration, settings, CI job, lint mode,
and exact trailing argument vector, so only like-for-like invocations reuse a
measurement. Coverage, changed-scope, analysis, and source-owned
baseline modes must be run separately until they have equivalent differential
measurement contracts.

When a portable `review test` runs with `auto` or `lab-or-local` placement,
controller resource pressure refuses local execution, and no Lab runner is
ready, Homeboy queues the command as a daemon `step` job instead of running it.
The step waits until the preferred Lab runner (or the only configured one)
accepts jobs, then runs the same command with `--runner <id> --wait` from the
source workspace. It prints `homeboy/runner-wait-step/v1` with `status:
"deferred"` and the `job_id`; inspect it with `homeboy daemon jobs show <id>
--full`. An identical deferral of unchanged workspace content converges on the
same step. When waiting (by default on a terminal, or with `--wait`), the
command fails instead, because a queued step is not a test result.

### `review build`

Runs the build quality gate for one component or all project components.

Accepts the shared scope selectors — `--component`, `--project`, `--rig`,
`--workspace` — in addition to the positional target forms
(`<component-id>`, `<project-id> --all`, `<project-id> <component-id>...`).
`--path` keeps its build-specific meaning: it overrides `local_path` for the
positional or auto-discovered target rather than selecting an entity.

### `review ci`

Owns CI reproduction profile and action-support utilities:
`list`, `plan`, `run`, `autofix`, `scope`, `differential-gate`, and `triage`.

For a failed Homeboy Action reconciliation, copy `homeboy review ci triage
<PR URL>` from the failed job or PR comment. Triage reports the retained
terminal status, phase, timeout budget when known, and what to retry. If the
job retained an artifact, use the accompanying `homeboy runs import
--from-gh-actions` command to import its JSON into your local observation
store. These commands need GitHub read access but do not need a registered
local component.

## Arguments

- `[component]`: Component ID. Optional — auto-discovered from the current
  working directory via `homeboy.json`, just like `lint` and `test`.

## Scope flags

- `--changed-since <REF>`: Scope lint and test to changes since this git ref
  (branch, tag, or SHA). Triple-dot diff against `HEAD` that handles shallow
  CI clones automatically. Mutually exclusive with `--changed-only`. Lint skips
  deleted files and files renamed without edits. Test scope counts a deleted file
  and both paths of a rename as changed, so a deleted script runs the full suite,
  and deleted source that no selected test covers does too. A deleted test is
  never selected to run.
  Rust test-support files such as `src/test_support.rs` select the owning crate's
  tests. When changed source maps to no tests, `review test` runs the full suite
  instead. A non-documentation change in a direct or transitive in-repository
  validation dependency also runs the full suite, even if the component's own
  changes selected tests. The widening message names the dependency and files.
  Documentation-only changes do not widen the scope; if no changed file belongs
  to the component or its dependencies, the test step reports that and skips
  execution. Documentation includes Markdown and similar documents, license and
  readme files, and images or text files under `docs/`.
  Any other file, such as a script, a build manifest, or CI configuration, runs
  the full suite, even beside selected tests, because nothing says which tests
  depend on it. The receipt lists these files in `widening_files`. A component
  whose extension declares no `test.drift` patterns cannot tell a script from its
  source, so there a script beside selected tests keeps the changed scope;
  configuration files such as JSON, YAML, and TOML still run the full suite.
- `--changed-only`: Run against files modified in the working tree (staged,
  unstaged, untracked). **Only the lint stage scopes natively** — test
  does not currently accept working-tree-only scoping, so they run against the
  full component when this flag is passed. The consolidated summary surfaces
  this limitation as a hint. Use `--changed-since` for full umbrella scoping.

If neither flag is passed, both stages run against the entire component —
equivalent to running `lint` and `test` back-to-back without scope.

## CI profile gate

- `--ci-profile <ID>`: Run an extension-declared CI profile as an additional
  review gate after lint and test. The profile resolves through the
  same explicit `ci.profiles` / `ci.jobs` manifest contract used by
  `homeboy review ci run --profile <ID>`.

`review --ci-profile` does not parse arbitrary provider YAML. Discovered CI
files remain inventory-only; runnable review parity comes from extension-owned
profile declarations.

## Component Requirements

`review` delegates to `lint` and `test`. Lint and test stages require linked extensions that provide those capabilities; review does not run arbitrary component shell commands.

Useful remediation paths when review reports missing extensions:

- Link the relevant extension: `homeboy component set <id> --extension <extension_id>`
- Inspect installed extensions: `homeboy extension list`
- Use a rig `command` step for one-off checks that do not belong in an extension.

## Other flags

- `--summary`: Forward the per-stage summary flag to each command (`--summary`
  on lint, `--json-summary` on test).
- `--ci-profile <ID>`: Add the declared CI profile as a third review stage.
- `--baseline` / `--ignore-baseline` / `--ratchet`: Forwarded to every stage
  that participates in the baseline engine.

## Examples

```bash
# CI pattern: review a feature branch against trunk
homeboy review --changed-since=trunk

# Review a specific component against a release tag
homeboy review my-plugin --changed-since=v1.2.0

# Review a branch and run the extension-declared PR CI profile
homeboy review my-plugin --changed-since=main --ci-profile=pr

# Quick local check of working-tree edits (lint only scopes)
homeboy review --changed-only

# Full sweep — equivalent to running lint + test back-to-back
homeboy review my-plugin

# Render a PR-comment markdown section directly to a file, then post it
homeboy review my-plugin --changed-since=main --report=pr-comment > /tmp/section.md
homeboy git pr comment my-plugin --number 42 --comment-key ci:my-plugin \
  --section-key review --body-file /tmp/section.md \
  --header "## Homeboy Results — \`my-plugin\`"
```

## Empty-changeset short-circuit

When `--changed-since=<ref>` or `--changed-only` produces an empty file list,
review prints a single line and exits cleanly:

```text
No files changed since trunk — skipping review
```

Both stages are reported as `ran: false` with `skipped_reason: "no files
changed"` in the JSON envelope. No extension setup is performed.

## Output

Returns the standard CLI envelope `{success, data}`. The `data` payload
consolidates both stages:

```json
{
  "success": true,
  "data": {
    "command": "review",
    "summary": {
      "passed": true,
      "status": "passed",
      "component": "my-plugin",
      "scope": "changed-since",
      "changed_since": "trunk",
      "total_findings": 0,
      "changed_file_count": 7,
      "hints": []
    },
    "lint": { "...": "full LintCommandOutput" },
    "test": { "...": "full TestCommandOutput" }
  }
}
```

Each stage's `output` field carries the same structured payload that running
`homeboy review <stage>` directly would produce, so downstream consumers (the sectioned
PR-comment primitive, CI wrappers) can render per-stage detail without needing
a separate invocation.

For CI artifact consumers and PR review agents, prefer writing this envelope to a
file with the global `--output` flag:

```bash
homeboy --output "$RUNNER_TEMP/homeboy-ci-results/review.json" \
  review my-plugin --path "$GITHUB_WORKSPACE" --changed-since=origin/main --summary
```

See [CI result JSON contract](../architecture/ci-results-contract.md) for the
recommended `homeboy-ci-results` artifact layout and consumer rules. Evidence
always lives outside the checkout; there is no in-tree `homeboy-ci-results/`
directory.

## Output formats

`review` supports two output shapes, selected via `--report`.

### Default — JSON envelope

The default output is the structured `{success, data: ReviewCommandOutput}`
envelope shown above. Suitable for programmatic consumers, CI wrappers, and
the agent surface. Every field that a per-stage command would emit is
preserved under `data.lint.output` and `data.test.output`.

### `--report=pr-comment` — markdown PR-comment section

Renders the same envelope into a markdown PR-comment section, ready to pipe
into `homeboy git pr comment --body-file`. The renderer emits **only the
section body** — the consumer (`homeboy git pr comment --header`) owns the
wrapping `### Title` heading.

Per-stage shape:

- Header line per stage: `:white_check_mark: **<stage>**` for pass,
  `:x: **<stage>**` for fail, `:fast_forward: **<stage>** — skipped (<reason>)`
  when the stage was skipped (e.g. empty changeset).
- Lint body: top sniff codes (by `category`) with counts, capped at 10
  categories with a `… N more` overflow line.
- Test body: failure summary line (`**N failed** out of M total`) plus pass
  and skip counts. Per-test failure names are not surfaced — that data isn't
  on `TestCommandOutput`.
- Each ran stage ends with a `> Deep dive: homeboy <cmd> ...` blockquote
  pointing the reviewer at the per-stage command for full detail.

Above the stages, the renderer emits a scope banner
(`:zap: Scope: **changed files only** (since \`<ref>\`)` or
`:information_source: Scope: **full**`) and a total-findings line
(`**N** finding(s) across M stage(s)`).

**Out of scope for this renderer.** Action-level signals — autofix banners,
fallback-binary warnings, tooling-version footers, and scope-mode resolution
notes — are not present in `ReviewCommandOutput` and are not rendered. The
GitHub Action layer emits those as separate sections.

Example:

```bash
homeboy review my-plugin --changed-since=main --report=pr-comment
```

```markdown
:zap: Scope: **changed files only** (since `main`)

**2** finding(s) across 2 stage(s)

:x: **lint**
- **WordPress.Security.EscapeOutput** — 2 finding(s)
- _Total: 2 finding(s)_
> Deep dive: homeboy review lint my-plugin --changed-since=main

:white_check_mark: **test**
- 87 passed
- 2 skipped
> Deep dive: homeboy review test my-plugin --changed-since=main
```

## Exit codes

- `0`: Every stage that ran exited 0.
- `1`: At least one stage reported findings or test failures (`exit_code == 1`).
- `2`: At least one stage hit an infrastructure failure (`exit_code >= 2`).

## Related

- `homeboy review lint <component> --fix` — apply the extension's lint fixers after review identifies fixable findings
