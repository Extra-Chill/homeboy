# Ship

Use `homeboy agent-task cook --ship` (or `ship: true` on a workflow Cook step)
to start landing automatically after successful PR publication. Automatic landing
uses the standalone Ship policy's defaults and the Cook's notification route.
`agent-task cook-feedback` carries the opt-in forward: when a continuation
publishes, it arms landing for that publication. `agent-task status` reports the
landing state, including waiting on CI, merged, or failed with a reason.
Publishing without this opt-in does not start landing.

`homeboy agent-task ship` is the standalone, workflow-callable landing step
for already-published Cooks, including Cooks from `fanout cook-batch`. Supply each
child's published PR URL. A bare URL binds to the newest Cook that published to
that PR; `COOK_ID=PR_URL` pins a specific Cook:

```sh
homeboy agent-task ship \
  --child https://github.com/OWNER/REPO/pull/1 \
  --child cook-two=https://github.com/OWNER/REPO/pull/2 \
  --required-check test --method squash --max-reruns 1 --max-updates 1
```

Or use a `fanout cook-batch` workflow instance instead of explicit children:

```sh
homeboy agent-task ship --batch wf-cook-batch-EXAMPLE --ordered
```

`--batch` resolves each Cook ID and published PR URL in instance child order.
It cannot be combined with `--child`. If any child has not published, Ship
refuses the batch rather than silently dropping that child; use `--child` to
ship a subset. The `cook-batch --run-plan` result includes a `ship_command` for
when publication is complete. `workflow status <instance>` includes the same
command once every child has a published PR.

By default, whichever child goes green first can merge. With `--ordered`, only
the first unmerged child in input order can merge. Later children still get
repair feedback while waiting their turn. Once Ship reads back a merge, or
skips a blocked child, the next child's turn starts at once, with fresh reads,
not after another `--poll-seconds`.

In both modes Ship compares each PR head to the current base tip. Updating a
head restarts its CI, so what happens to a head that is behind and has no
conflict depends on its checks:

| Checks on the current head | Action |
|---|---|
| pending (including an unfinished workflow run), or a required check not reported yet | Wait, without spending the update budget. |
| green, not its turn to merge | Wait. |
| green, its turn | Merge as is when the base does not require up-to-date branches, the merge is clean and the base changed none of the head's files. Otherwise update and wait for checks on the new head. |
| failed, none pending | Update, since the base may hold the fix. A check that fails again after that update goes to repair instead, even if the base moved again. |

A head that needs an update with no update budget left is blocked with a reason
starting `stale_base:`. A required check from a workflow the base gained after
the branch point does not run until the head is updated; while it is missing,
Ship waits with the reason `required check missing: <name>`, so update such a branch
yourself.

The lifetime `--max-updates` budget defaults to the
number of children in ordered
mode (one otherwise); set it explicitly to override that limit. A blocked child
stops the ordered queue with its reason. With `--skip-blocked`, the queue can
continue past blocked children, but the command still exits nonzero if any
child did not merge.

The same argument vector can be used as a workflow `homeboy` step after
publication. `--admin` explicitly permits administrator merges; it is off by
default. Every check must finish successfully (including neutral or skipped
conclusions). A check, identified by workflow and name or by status context, is
judged by its latest run on the head: a cancelled run that a newer run replaced
is ignored, and a newer failing or pending run overrides an older pass.

GitHub lists a job with `needs:` only once the jobs before it finish, so a head
can show nothing but finished checks while its workflow has jobs to come. Before
Ship acts on finished checks, green or failed, it reads the workflow runs for
that exact head SHA. Each run that is not completed counts as a pending check
named `workflow <name>`, so Ship waits without spending a budget. Only workflow
runs count: a check suite from an app that never reports does not hold Ship.

Named required checks must exist, whether they come from `--required-check`,
classic protection on the PR's base branch, or an active ruleset for that branch.
An unreadable policy source adds no required names; explicit requirements still
apply. Empty rollups never merge. Merges are pinned to the checked head SHA.
Landing deletes only the remote
head branch, so a local worktree holding the branch cannot fail a merge. Landing uses the selected
Cook's verified remote publication SHA, not its pre-publication candidate.
When the Cook has no publication proof because an operator published its
candidate (for example a `candidate_recoverable` Cook stalled after its gates
passed), landing uses the Cook's gated candidate SHA (`gated_sha`) instead.
A recreated commit with the same tree and parents is equivalent. Subsequent
first-parent commits must be merges whose other parents are ancestors of the
current base, or full SHAs explicitly trusted with repeatable
`--allow-operator-commit SHA`. Author names and commit messages never grant trust.
After rebinding to an in-flight repair attempt, Ship waits under the same
observation deadline for its publication and for GitHub to report the matching
head. Once the attempt is terminal, a missing publication and gated candidate,
or a head that fails the lineage rules above, blocks the child.

A wait records a durable `waiting` event with its reason, including pending
checks, missing required checks and previously queued repairs. While Ship waits
on GitHub it also prints the reason, naming the outstanding checks, to stderr.
Both happen once per change, not on every poll.

Losing GitHub (a network outage or a GitHub server fault) is a wait, not a
block: Ship keeps polling at the normal interval until its own deadline. When
the connection drops during an update, rerun, ready or merge, the write may or
may not have landed. Ship records it as `unconfirmed`, which spends no budget,
and the next poll reads the PR again before acting.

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
remote commands GitHub rejects and exhausted budgets block the child with an explicit
`operator_reason`. Any unmerged child, including one still waiting at the
deadline, makes the exit nonzero.

`complete` and `all_merged` are true only when every child merged. Each child
reports `state` and an `operator_reason` naming why it is not merged:

| `state` | Meaning |
|---|---|
| `merged` | The PR merged. |
| `waiting` | Waiting on GitHub (checks, a rerun, a base update or a merge) or on an earlier child in the ordered queue. |
| `repair_requested` | Repair feedback is queued on the child's Cook, or Ship is waiting for the in-flight attempt's publication to match the PR head. |
| `blocked` | A real block: exhausted budget, head mismatch, missing Cook publication, closed PR or a remote command GitHub rejected. |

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
