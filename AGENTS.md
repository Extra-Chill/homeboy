# Working on Homeboy

- `crates/` and `src/` contain the CLI and orchestration core.
- `extensions/` contains independently installable project, deployment, and integration extensions and their shared helpers.
- `action/` contains the GitHub Action wrapper for CI.
- `desktop/` contains the macOS client.

Versions are owned by `homeboy release`, which updates each component’s declared version targets and changelog. Never hand-edit version fields or release-generated `CHANGELOG.md` entries.

See the [engineering rules](docs/internals/developer-guide/engineering-rules.md) for the crate layout and maintainer guides.

## Rules

These come from the bugs that cost the most to find. Most of them were one
question answered in two places that drifted apart.

1. **One owner per decision.** Each question has exactly one function that
   answers it, and every caller asks that function. Status, notifications, and
   the command that acts all read the same answer, so they cannot disagree.
   Before adding a predicate, search for an existing one that answers the same
   question.
2. **Put a rule in the layer that owns the data.** A caller that filters or
   reinterprets what an owner returns is a second copy of the rule. Move the
   rule into the owner instead.
3. **Delete; don't wrap.** Remove superseded code paths, compatibility
   readers, aliases, unused arguments, and wrapper chains in the same change
   that supersedes them. Old builds that no longer run do not need a reader.
4. **Split by responsibility.** When a function grows past a few hundred lines,
   give each responsibility its own module with one entry point, and give a
   repeated shape one helper.
5. **Generic core.** Homeboy core stays product-agnostic. Ecosystem behavior
   belongs in extensions, manifests, and hooks.
6. **Stay in scope.** Change only what the task needs. Leave unrelated
   rewording, refactors, renamed helpers, and formatting changes in untouched
   code for their own change, and keep existing flag and field names.

## Current pause: new features

No new features anywhere in Homeboy until the deletion wave
([#21059](https://github.com/Extra-Chill/homeboy/issues/21059)) lands. Fixes,
refactors, deletions, tests, and performance work continue. A fix should remove
the code it replaces, and the state that allowed the failure, before it adds
another recovery path. File feature ideas as issues. Remove this section when #21059 closes.

## Proving a change

- A fix comes with a test that fails before the fix and passes after it,
  through the public interface. Extend an existing table or test that covers
  the same behavior; add a new test function only when none fits, and say why
  in the PR. Pure refactors show the same test results before and after.
- When you break code on purpose to see a test fail, do it in a scratch copy,
  never in the worktree you will deliver. If your time runs out mid-check, that
  worktree is what gets published.
- Cover each behavior once. Prefer one end-to-end check over many unit tests
  that restate the implementation. Wait on observed state, not a fixed sleep,
  and do not assert a tight wall-clock limit. When a change removes a behavior,
  delete its tests in the same change. To delete or merge a test otherwise, the
  PR names one of: (1) the production path deleted with it; (2) the surviving
  test, seen failing with the behavior deliberately broken; or (3) the type that
  makes the state impossible. Tests for data loss, process ownership,
  publishing, and merging need (2) or (3).
- Run the tests CI runs for what you touched before publishing, not just
  `cargo check`: the affected crates' tests (`cargo test -p <crate>`), the
  `tests/` binaries that exercise the command, ratchets such as
  `metadata_key_ratchet`, and an extension's self-checks
  (`extensions/<name>/scripts/...`) when you change that extension. When you
  change an output shape or remove a field, find and update every test that
  reads it.
- Run `cargo fmt --all` before pushing.
- PR descriptions state the problem, the change, and the evidence. Work done
  with AI assistance says so in the PR.
