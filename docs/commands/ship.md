# Ship

`homeboy agent-task ship` is an opt-in, workflow-callable landing step
for one or more already-published child Cooks. Existing `fanout cook-batch` behavior is
unchanged. Supply each child's published PR URL. A bare URL binds to the newest
Cook that published to that PR; `COOK_ID=PR_URL` pins a specific Cook:

```sh
homeboy agent-task ship \
  --child https://github.com/OWNER/REPO/pull/1 \
  --child cook-two=https://github.com/OWNER/REPO/pull/2 \
  --required-check test --method squash --max-reruns 1 --max-updates 1
```

The same argument vector can be used as a workflow `homeboy` step after
publication. `--admin` explicitly permits administrator merges; it is off by
default. All reported checks must finish successfully (including neutral or
skipped conclusions); named required checks must exist. Empty rollups never
merge. Merges are pinned to the checked head SHA. Landing deletes only the remote
head branch, so a local worktree holding the branch cannot fail a merge. Landing uses the selected
Cook's verified remote publication SHA, not its pre-publication candidate.
A recreated commit with the same tree and parents is equivalent. Subsequent
first-parent commits must be merges whose other parents are ancestors of the
current base, or full SHAs explicitly trusted with repeatable
`--allow-operator-commit SHA`. Author names and commit messages never grant trust.
Unapproved commits, missing publication receipts and unrelated heads produce a
`blocked` event naming the mismatch instead of polling until the deadline.

Every observation that waits records a durable `waiting` event with its reason,
including pending checks, missing required checks and previously queued repairs.
New publication proofs record `publication_sha` from the post-push remote read-back;
older receipts use their verified remote tracking or binding SHA.

A failed test check is eligible for a flake rerun only when the same named check
passed on main and CI-exported `homeboy-observations-*-review-test-*` bundles
account for every failing test on the candidate SHA. Classification uses structured
test identities and test files, with explicit Rust panic sites as a fallback for
sidecars whose test file is empty. GitHub wrapper annotations are not evidence.
Missing, stale or incomplete evidence, non-test failures and touched test files
go to Cook feedback instead. Actions check the
configured lifetime budgets retained in the original child Cook's
`metadata.landing_events`; repeated invocations reuse those budgets.

Conflicts and non-flaky failures submit idempotent candidate feedback and admit
`agent-task recover` on the same Cook. No independent replacement Cook is created.
The command observes the PR while recovery runs. Unsupported repair admission,
remote command failures and exhausted budgets block the child with an explicit
`operator_reason`. Any unmerged child, including one still waiting at the
deadline, makes the exit nonzero.

`complete` and `all_merged` are true only when every child merged. Each child
reports `state` and an `operator_reason` naming why it is not merged:

| `state` | Meaning |
|---|---|
| `merged` | The PR merged. |
| `waiting` | Waiting on GitHub: pending or missing checks, a rerun, a base update or a merge. |
| `repair_requested` | Repair feedback is queued on the child's Cook. |
| `blocked` | A real block: exhausted budget, head mismatch, missing Cook publication, closed PR or a failed remote command. |

When the observation deadline expires, unfinished children keep their last
observed `waiting` or `repair_requested` state and report `timed_out: true`;
the deadline never turns a child `blocked`. Each child also carries its durable
events so reruns and merges can be quoted. Invalid child arguments
and non-unique Cook candidates return `validation_invalid_argument`.

The JSON result includes every child outcome and a cross-PR `flake_ledger` with
test identity, occurrence count and PR URLs, reconstructed from durable events.
Actions are recorded before their remote effects. A crash in that window consumes
a budget rather than risking unbounded repeated mutations; inspect the recorded
intent and GitHub state before retrying a blocked child.

## Acceptance evidence

The operator-requested live run landing 2–3 real PRs, including an untouched-file
flake, has **not** been performed in this checkout. The regression fixture is
reduced from exported observations in run `46074521986`; it is not a landing run
and does not demonstrate reruns or merges. Local classifier tests do not substitute
for live acceptance. Provisioned, merge-approved child PRs and their runnable Cook
records are needed before quoting reruns, merges and `flake_ledger` as acceptance
evidence.
