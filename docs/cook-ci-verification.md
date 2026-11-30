# CI-deferred Cook verification

For local gate overlap warnings and queue-versus-execution timing, see
[Cook gate overlap and timing](cook-gate-overlap.md).

Use `homeboy agent-task cook ... --verify 'cargo fmt --all --check' --verify-ci`.
The explicit local gates still have to pass; no full-suite gate needs to be
supplied. CI mode requires PR publication (not `--no-finalize`).

After publication the Cook reports `awaiting_ci`. The Cook driver re-polls
GitHub, starting at one minute between polls and backing off to five. It keeps
polling while required checks are queued or running, for up to six hours, and
stops after 30 minutes in which no required check is queued or running. When it
stops on a pending receipt, the receipt stays `awaiting_ci`, its `wait_stopped`
field and `reason` say why, and `next_actions` offers `recover`.
`agent-task status COOK_ID` reads the
durable CI receipt without network access and reports its `reason` and
`next_actions`. `agent-task recover COOK_ID` polls once on demand. A `recover`
poll that finds CI still pending keeps `wait_stopped`, because nothing polls
after it, so `recover` stays the next action. Recovery preflight does not poll.

Review feedback does not wait for CI. While the driver waits on CI,
`agent-task cook-feedback` records the feedback instead of refusing it, and the
driver checks for pending feedback before every poll. When it finds some, it
stops waiting, the receipt becomes `ci_retrying` with `retry_cause:
review_feedback`, and the next attempt is dispatched with the feedback on the
published PR branch. Feedback is still refused while the Cook is doing provider
or gate work.

Required check names come from branch protection and branch rules when those
are readable. Otherwise every reported check matters. Missing required checks
and an empty check set count as pending. Evidence is bound to the PR head SHA,
and a poll is refused if the head changes while it runs.

How each outcome settles:

- **Green checks** settle the receipt as `completed` with verified evidence,
  and the Cook is `review_ready`.
- **Red checks** are recorded as `ci_gate_failed`, with names and log URLs in
  `evidence.feedback` and a bounded failure excerpt on each failing check
  (`log_excerpt`). The excerpt keeps the lines that identify the failure, each
  with a little context. It fills its budget by priority: the test summary,
  then failed tests and their captured output, then panics, stack overflows and
  compiler errors, then `::error` / `##[error]` annotations at the start of a
  line (workflow script source that echoes one is not an annotation). Repeated
  lines are kept once. A log with none of these yields its tail. The failing
  checks are handed back to the agent as Cook
  feedback. The receipt becomes `ci_retrying`, and the next attempt is
  dispatched through the recovery planner on the published PR branch.
  - This happens only while the attempt budget allows. When no further
    attempt is admitted, the receipt stays `ci_gate_failed`, `retry_refusal`
    says why, and the Cook is `gate_failed`.
- **Cancellation, timeout and startup failure** are infrastructure outcomes,
  not candidate feedback, so they never consume an attempt. The affected checks
  are re-run and polled again, up to two re-runs per head. After that the
  receipt is `ci_infrastructure` and the Cook is `failed`.
- **Transport failures** leave the last receipt untouched.

A settled receipt fires the normal Cook terminal notification. A CI retry
announces the next attempt the same way any Cook retry does.

The receipt does not replace pre-publication local gate evidence. CI supplies
the baseline/candidate attribution; Homeboy does not infer it from job names.
