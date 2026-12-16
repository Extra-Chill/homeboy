# Cook a change

A Cook takes a tracker issue through agent execution, verification, and pull
request publication. The controller owns the durable record and can continue
a stopped Cook without starting a new one. This guide uses a registered
`homeboy` component and GitHub; substitute your component and issue URLs.
Use the controller that owns the Cook for the follow-up commands.

The examples use shell variables for IDs and URLs. Read fields from `data` in
Homeboy's JSON response, except where a field is marked top-level.

## 1. Start from the issue

Choose a deterministic gate that checks the change. Use `--preview` on the
same command to inspect the `resolved` plan without admitting work. For work
that must not run locally, set `--placement lab`; see [Lab placement and
admission](../commands/agent-task.md#lab-placement).

```sh
issue_url=https://github.com/Extra-Chill/homeboy/issues/123
homeboy agent-task cook --repo homeboy --task-url "$issue_url" \
  --verify 'cargo fmt --all -- --check' --draft-pr
```

Pass `--publish ready` (or set the host default with
`homeboy config set /agent_task/publish_mode ready`) to have a green Cook mark
its draft PR ready for review itself. Finalization pushes the candidate head,
confirms the remote branch and the PR head are that commit, and only then
marks the PR ready, so CI starts once on the current head. A red, unproven, or
partial Cook stays a draft. `finalize-pr --publish ready` behaves the same, and
`recover` replays the Cook's recorded mode.

A formatting gate is not evidence that tests ran. Add
project-specific gates or use [CI-deferred verification](../cook-ci-verification.md).
Save the handoff's top-level `cook_id` to follow the whole Cook; `run_id`
identifies the attempt. `handoff.state: accepted` means work was admitted,
not that the change passed. Add global `--wait` if the caller needs to wait for
a terminal result instead of the handoff.

A live submission writes a compact
`{"task_id":"<cook-id>","status_command":"homeboy agent-task status <cook-id>"}`
line to stdout before admission, followed by the usual handoff or terminal
output; it names the submission, not a successful admission. For automation
that needs only the durable ID, pass `agent-task cook --detach`: it writes that
single receipt (also to `--output`) once the controller takes ownership,
without waiting for placement, runner capacity, or an executable attempt. With
`--human`, stdout carries the same ID and status command as one line of text,
whether or not stdout is a terminal, and `--output` keeps the JSON receipt.
`--detach` cannot be combined with `--wait` or `--preview`.

Preview and the submission receipt warn when the base branch on `origin` is
more than 50 commits behind the same branch on `upstream` or the GitHub fork
parent. Set `--base-behind-threshold <commits>` to change the threshold. The
JSON warning (`base_behind_upstream` in `warnings[]`) and `--human` output
include the commit count and a command to sync the fork from the component
checkout. Cook does not sync the fork or block submission: if the comparison
is unavailable, Cook continues without a freshness warning. If you sync the
fork after preview, run preview again before replaying a pinned base.

## 2. Follow the Cook and inspect the attempt

```sh
homeboy agent-task status "$cook_id"
homeboy agent-task status "$cook_id" --watch
```

Read `state`, `phase`, and `blocker` to tell progress from a hold. `run` names
the current attempt: save it as `attempt_id` when you want to inspect that
specific attempt rather than follow the Cook to its next one. Watch emits
changes on stderr; read `latest` and `timed_out` in its final JSON payload.

```sh
homeboy runs show "$attempt_id" --format json
```

`runs show` reads the recorded observation for that attempt. Read
`payload.run.id` and `payload.run.status` to confirm the run and verdict. Use
Cook status for live ownership and progress.

## 3. Verify the candidate and read the review dossier

```sh
homeboy agent-task status "$attempt_id" --exact
homeboy runs evidence "$attempt_id" --dossier --format json
```

- **Candidate:** status reports `candidate`; `runs show` reports `payload.run.candidate_sha`
  when recorded. Review the candidate from the attempt that was actually gated,
  not a patch still in the provider's isolated checkout.
- **Gates:** read status `gates` and, on rejection, `failure` (gate, exit code,
  bounded output and retained artifact). `inherited_failures` counts accepted
  baseline failures, not passing tests. A deferred gate isn't a pass. The run
  dossier's `payload.failure` and `payload.artifacts` point to retained evidence.
- **PR review dossier:** after publication, read
  `payload.run.metadata.agent_task_run.metadata.cook_delivery.artifacts.finalization.review_dossier`
  in the recorded attempt from `runs show`. This is the structured reviewer
  record used for the PR body, not the inspection report from `runs evidence
  --dossier`. Compare `summary` and `what_changed` with `verified_commands`
  and `evidence`. A passing command isn't confirmation that tests executed.

## 4. Recover a stopped Cook or send review feedback

```sh
homeboy agent-task diagnose "$cook_id"
homeboy agent-task recover "$cook_id" --preflight
```

Read `root_cause` and the envelope's top-level `next_actions` from diagnosis. Read
`step.kind` in recovery preflight before applying the action. Follow the
reported command if it asks for runner repair, a candidate ref, or a specific
regate; do not resubmit the issue just because an attempt stopped.

```sh
homeboy agent-task recover "$cook_id"
```

Recovery admits the selected step. Check status again for `recovery_step`
while that work runs; admission is not proof that a gate or publication passed.
For an open PR needing a code change, put the finding in `feedback.md` and bind
it to the reviewed PR head (save the full SHA as `reviewed_sha`):

```sh
homeboy agent-task cook-feedback "$cook_id" --candidate "$reviewed_sha" --file feedback.md
homeboy agent-task cook-feedback "$cook_id" --status
```

Match the submission's `feedback.idempotency_key` in the ledger's `feedback[]`.
The entry's `consumed_by_attempt_id` identifies the attempt that received it;
check its `state` as well, since a pending finding may still owe publication.
A stored finding does not prove that the new attempt has run. Follow the Cook
again and verify the replacement head and its gates before approving it.

## 5. Finalize and merge the reviewed head

Normal Cook publication commits, pushes and opens or updates the PR. If a
stopped Cook needs publication, use its `recover` action, not `finalize-pr`,
which serves [manual finalization](../commands/agent-task.md#finalize-pr).

Read `publication.state` and `publication.id` from the exact attempt's status,
then check its finalization receipt for `pr_number`, `pr_url`, and
`publication_proof.binding.remote_sha`. With `pr_url` set from that receipt,
check GitHub before review:

```sh
gh pr view "$pr_url" --json number,isDraft,headRefOid
```

Confirm `headRefOid` matches the published SHA. After review and acceptance,
set `pr_number` from `number` and `reviewed_sha` to the head you actually
reviewed. If `isDraft` is true, mark it ready before merging:

```sh
homeboy git pr ready homeboy --number "$pr_number"
homeboy git pr merge-when-green --repo Extra-Chill/homeboy \
  --number "$pr_number" --sha "$reviewed_sha"
```

Check `success` in the ready response. The merge result's `merged` confirms
whether the merge happened. If it is false, read `hold.reason`; a moved head
needs fresh review, not a blind retry with a new SHA.

## 6. Fan out independent issues

Use one batch when each issue should get its own branch, gates, and PR. Omit
`--run-plan` to inspect the compiled `workflow` without admission.

```sh
homeboy agent-task fanout cook-batch --repo homeboy \
  --verify 'cargo fmt --all -- --check' --max-concurrency 2 --join all --run-plan \
  https://github.com/Extra-Chill/homeboy/issues/123 \
  https://github.com/Extra-Chill/homeboy/issues/124
homeboy agent-task status --batch "$instance"
```

Save `instance` and `batch_status_command` from admission. `status --batch`
prints one row per child: Cook ID, state, PR URL, gate counts, and elapsed time.
`runs show "$instance"` keeps the full per-child record.
Follow a stopped child by its `child_id` using the same diagnose/recover loop.
A successful batch join is not proof the pull requests have merged.

For input options, gate policies, and wire contracts, see the
[`agent-task` command reference](../commands/agent-task.md).
