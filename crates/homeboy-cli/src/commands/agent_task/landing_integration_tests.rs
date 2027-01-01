use crate::cli_surface::{Cli, Commands};
use clap::Parser;
use homeboy::agents::{
    agent_task::{AgentTaskCandidate, AgentTaskOutcome, AgentTaskOutcomeStatus},
    agent_task_lifecycle as lifecycle,
    agent_task_schedule::{
        AgentTaskAggregate, AgentTaskAggregateTotals, AGENT_TASK_AGGREGATE_SCHEMA,
    },
};
use serde_json::{json, Value};

use super::super::{cook_batch, tests::support::test_plan};

fn pr(number: usize) -> String {
    format!("https://github.com/o/r/pull/{number}")
}

fn publish(cook: &str, number: usize) {
    let plan = test_plan();
    let store = lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
    lifecycle::submit_plan(&plan, Some(cook)).unwrap();
    lifecycle::record_cook_attempt_in_store(&store, cook, 1, cook).unwrap();
    lifecycle::rewrite_record_for_test(cook, |record| {
        record.set_cook_membership_for_test(cook, 1);
        homeboy_agents::agent_task_service::set_cook_delivery_artifact_for_test(
            record.cook_delivery_for_test(),
            "/finalization",
            json!({"status": "draft_published", "pr_url": pr(number),
                "publication_proof": {"publication_sha": format!("pub-{number}")}}),
        );
    })
    .unwrap();
    let aggregate = AgentTaskAggregate {
        schema: AGENT_TASK_AGGREGATE_SCHEMA.into(),
        plan_id: plan.plan_id.clone(),
        totals: AgentTaskAggregateTotals {
            queued: 1,
            succeeded: 1,
            ..Default::default()
        },
        outcomes: vec![AgentTaskOutcome {
            task_id: "task-a".into(),
            status: AgentTaskOutcomeStatus::Succeeded,
            candidate: Some(AgentTaskCandidate {
                excluded_dependency_paths: 0,
                base_sha: "base-0".into(),
                candidate_sha: format!("pub-{number}"),
                tree_sha: "candidate-tree".into(),
            }),
            ..Default::default()
        }],
        events: Vec::new(),
        artifact_lineage: Vec::new(),
        child_runs: Vec::new(),
        artifact_bindings: Vec::new(),
        queue: Default::default(),
    };
    lifecycle::record_run_aggregate_in_store(&store, cook, &plan, &aggregate).unwrap();
}

/// A published Cook whose candidate passed its gates, so it can be repaired.
#[cfg(unix)]
fn publish_gated(cook: &str, number: usize) {
    publish(cook, number);
    lifecycle::rewrite_record_for_test(cook, |record| {
        let proof = json!({"publication_sha": format!("pub-{number}")});
        record.set_cook_delivery_for_test(super::tests::gated_cook(proof));
    })
    .unwrap();
}

#[test]
fn ship_batch_resolves_published_cooks_in_instance_order() {
    crate::test_support::with_isolated_home(|_| {
        let instance = "wf-cook-batch-ship";
        let cooks = ["cook-z", "cook-a", "cook-m"];
        let mut snapshot = json!({
            "instance": instance, "workflow": "cook-batch", "status": "succeeded",
            "steps": {"cook": {"items": cooks.iter().enumerate().map(|(index, cook)|
                json!({"index": index, "run_id": cook, "phase": "done", "outcome": "succeeded"})
            ).collect::<Vec<_>>()}}
        });
        for (cook, number) in cooks.into_iter().zip([8, 4, 6]) {
            assert!(cook_batch::ship_children(&snapshot).is_err());
            assert!(cook_batch::batch_status_view(&snapshot)
                .get("ship_command")
                .is_none());
            publish(cook, number);
        }
        assert_eq!(
            cook_batch::ship_children(&snapshot).unwrap(),
            [
                format!("cook-z={}", pr(8)),
                format!("cook-a={}", pr(4)),
                format!("cook-m={}", pr(6)),
            ]
        );
        assert_eq!(
            cook_batch::batch_status_view(&snapshot)["ship_command"],
            format!("homeboy agent-task ship --batch {instance}")
        );
        assert!(
            Cli::try_parse_from(["homeboy", "agent-task", "ship", "--batch", instance]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "homeboy",
            "agent-task",
            "ship",
            "--batch",
            instance,
            "--child",
            &pr(8)
        ])
        .is_err());
        snapshot["workflow"] = json!("other");
        assert!(cook_batch::ship_children(&snapshot).is_err());
    });
}

#[test]
fn fanout_help_names_ship_batch_input() {
    let error = Cli::try_parse_from(["homeboy", "agent-task", "fanout", "--help"])
        .err()
        .expect("help output");
    assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
    assert!(error
        .to_string()
        .contains("homeboy agent-task ship --batch <instance>"));
}

/// Run Ship against a fake forge. `files` toggle forge behavior, `merged_before`
/// advances the base tip before Ship starts, and `children` are PRs 1..=n.
/// Returned actions hold each update, ready and merge, and `wait` where Ship sat out a
/// poll interval; the interval itself does not pass, since only Ship's own
/// reads and actions change the fake forge.
#[cfg(unix)]
fn run_ship(
    flags: &[&str],
    files: &[&str],
    merged_before: usize,
    children: usize,
) -> (Value, i32, Vec<String>) {
    use super::super::{AgentTaskArgs, AgentTaskCommand};
    use homeboy::core::test_support::EnvVarGuard;
    use std::io::Write;

    // Model a base that changes with each merge. A branch update creates a
    // real-looking merge lineage, so Ship must authenticate each updated head.
    const FORGE: &str = r#"#!/bin/sh
set -eu
cd "${SHIP_FORGE_DIR:?}"
# With a `cut-NAME` file, the first $2 calls that reach this point lose GitHub.
cut() {
  [ -f "cut-$1" ] || return 0
  echo x >> "cut-$1"
  [ "$(wc -l < "cut-$1")" -le "$2" ] || return 0
  printf 'error connecting to api.github.com\ncheck your internet connection or https://githubstatus.com\n' >&2
  exit 1
}
# The client makes 4 calls per poll: 16 calls are 4 polls.
cut all 16
base=$(wc -l < merges | tr -d ' ')
case "$1 $2" in
  'pr view')
    n=${3##*/}
    state=OPEN status=CLEAN name=test check=SUCCESS head=pub-$n
    if [ -f "head-$n" ]; then head=$(cat "head-$n"); fi
    if grep -qx "$n" merges; then
      state=MERGED
    elif [ "$n" = 1 ] && [ -f closed ]; then
      state=CLOSED
    elif [ "$n" = 1 ] && [ -f red ] && [ "$head" = pub-1 ]; then
      check=FAILURE
    elif [ "$head" = update-1-1 ] && { [ -f red-again ] || [ -f red-other ]; }; then
      # The updated head fails too, and the base has moved again.
      echo 0 >> merges
      check=FAILURE
      if [ -f red-other ]; then name=lint; fi
    elif [ -f pending-twice ] && [ "$(grep -c '^wait$' actions || true)" -lt 2 ]; then
      touch seen-1
      check=PENDING
    elif [ "$n" = 1 ] && [ -f busy ] && [ "$base" -lt 4 ]; then
      # The base moves again on every look at a pending head.
      echo 0 >> merges
      check=PENDING
    elif [ "$n" = 1 ] && [ ! -f seen-1 ]; then
      touch seen-1
      check=PENDING
    fi
    draft=false
    if [ -f draft ]; then draft=true; fi
    if [ -f staged ] && [ "$state" = OPEN ]; then
      # The test job is listed only after the job it needs has finished.
      echo look >> "looks-$head"
      case $(wc -l < "looks-$head" | tr -d ' ') in
        1) name=detect; if [ "$check" = PENDING ]; then check=SUCCESS; fi ;;
        2) check=PENDING ;;
      esac
    fi
    printf '%s %s' "$name" "$check" > "listed-$head"
    # No strict branch protection: both cached baseRefOid and CLEAN can lag.
    printf '{"state":"%s","isDraft":%s,"baseRefName":"main","baseRefOid":"base-0","headRefOid":"%s","mergeStateStatus":"%s","statusCheckRollup":[{"name":"%s","detailsUrl":"https://github.com/o/r/actions/runs/5/job/7","state":"%s"}]}' "$state" "$draft" "$head" "$status" "$name" "$check"
    ;;
  'pr update-branch')
    n=${3##*/}
    cut update 4
    if ! grep -qx "update-$n-$base" "head-$n" 2>/dev/null; then
      printf 'update %s base-%s\n' "$n" "$base" >> actions
      printf 'update-%s-%s\n' "$n" "$base" > "head-$n"
    fi
    cut update-reply 4
    ;;
  'pr ready')
    cut ready 4
    if [ -f draft ]; then rm draft; echo "ready ${3##*/}" >> actions; fi
    cut ready-reply 4
    ;;
  'pr diff') echo src/lib.rs ;;
  'run view') [ "$4" = 7 ] && echo 'assertion failed in the branch' ;;
  'pr merge')
    n=${3##*/}
    cut merge 4
    if [ -f base-race ]; then
      rm base-race
      if [ -f base-race-behind ]; then echo 0 >> merges; fi
      echo "base race $n" >> actions
      echo 'GraphQL: Base branch was modified. Review and try the merge again. (mergePullRequest)' >&2
      exit 1
    fi
    if [ -f merge-refused ]; then
      echo "merge refused $n" >> actions
      echo 'GraphQL: Pull request is not mergeable (mergePullRequest)' >&2
      exit 1
    fi
    if ! grep -qx "$n" merges; then
      printf 'merge %s\n' "$n" >> actions
      printf '%s\n' "$n" >> merges
    fi
    cut merge-reply 4
    ;;
  'api repos/o/r/'*)
    case "$2" in
      */actions/runs\?head_sha=*)
        head=${2#*head_sha=}
        head=${head%%&*}
        run=completed
        case $(cat "listed-$head") in
          # The listed check already holds Ship; this call would be wasted.
          *PENDING) exit 2 ;;
          detect*) run=in_progress ;;
        esac
        printf '{"workflow_runs":[{"name":"CI","status":"%s"},{"name":"Lint","status":"completed"}]}' "$run"
        ;;
      */commits/main/check-runs*) printf '{"check_runs":[]}' ;;
      */commits/update-*/check-runs*) printf '{"check_runs":[{"id":7,"name":"test","details_url":"https://github.com/o/r/actions/runs/5/job/7"}]}' ;;
      */commits/pub-*) printf '{"commit":{"tree":{"sha":"publication-tree"}}}' ;;
      */commits/update-*)
        head=${2##*/}
        rest=${head#update-}
        printf '{"parents":[{"sha":"pub-%s"},{"sha":"base-%s"}]}' "${rest%-*}" "${rest#*-}"
        ;;
      */compare/main...*)
        head=${2#*...}
        head=${head%%\?*}
        case "$head" in pub-*) at=0 ;; update-*) at=${head##*-} ;; *) exit 2 ;; esac
        printf '{"base_commit":{"sha":"base-%s"},"behind_by":%s}' "$base" "$((base - at))"
        ;;
      */compare/base-*) printf '{"status":"identical"}' ;;
      *) exit 2 ;;
    esac
    ;;
  *) printf 'unexpected forge command: %s\n' "$*" >&2; exit 2 ;;
esac
"#;

    crate::test_support::with_isolated_home(|home| {
        let root = home.path();
        homeboy_test_support::write_executable(&root.join("gh"), FORGE, 0o755).unwrap();
        // PR 0 never exists; each line only advances the base tip.
        std::fs::write(root.join("merges"), "0\n".repeat(merged_before)).unwrap();
        std::fs::write(root.join("actions"), "").unwrap();
        for file in files {
            std::fs::write(root.join(file), "").unwrap();
        }
        let _forge = EnvVarGuard::set("SHIP_FORGE_DIR", root.display().to_string());
        let _path = EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", root.display()));
        let mut argv = [
            "homeboy",
            "agent-task",
            "ship",
            "--poll-seconds",
            "1",
            "--timeout-seconds",
            "20",
        ]
        .map(str::to_string)
        .to_vec();
        argv.extend(flags.iter().map(|flag| flag.to_string()));
        for number in 1..=children {
            let cook = format!("cook-{number}");
            publish_gated(&cook, number);
            argv.extend(["--child".to_string(), format!("{cook}={}", pr(number))]);
        }
        let Commands::AgentTask(AgentTaskArgs {
            command: AgentTaskCommand::Ship(args),
        }) = Cli::try_parse_from(argv).unwrap().command
        else {
            unreachable!()
        };
        use homeboy_core::observation::{run_owner_pid, ObservationStore, RunListFilter};
        let ship_runs = || {
            let store = ObservationStore::open_initialized().unwrap();
            let runs = store
                .list_runs(RunListFilter {
                    kind: Some("ship".into()),
                    ..Default::default()
                })
                .unwrap();
            (store, runs)
        };
        let (result, code) = super::land_with(args, |_| {
            if files.contains(&"pending-twice") {
                let (_, runs) = ship_runs();
                assert_eq!(runs.len(), 1);
                assert_eq!(runs[0].status, "running");
                assert_eq!(run_owner_pid(&runs[0]), Some(std::process::id()));
            }
            let mut actions = std::fs::OpenOptions::new()
                .append(true)
                .open(root.join("actions"))
                .unwrap();
            writeln!(actions, "wait").unwrap();
        })
        .unwrap();
        if files.contains(&"pending-twice") {
            let (store, runs) = ship_runs();
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].status, "pass");
            let report = store.phase_spans(&runs[0].id).unwrap();
            assert_eq!(
                report
                    .spans
                    .iter()
                    .filter(|s| s.id == "wait_for_checks")
                    .count(),
                1
            );
            assert!(report.span("merge").is_some());
            assert!(report.span("verify_merge").is_some());
        }
        let actions = std::fs::read_to_string(root.join("actions")).unwrap();
        (result, code, actions.lines().map(str::to_string).collect())
    })
}

#[cfg(unix)]
#[test]
fn ship_records_one_wait_across_multiple_pending_polls() {
    let (_, code, actions) = run_ship(&[], &["pending-twice"], 0, 1);
    assert_eq!(code, 0);
    assert_eq!(actions, ["wait", "wait", "merge 1", "wait"]);
}

#[cfg(unix)]
#[test]
fn ordered_ship_stops_on_a_block_unless_skipping_is_explicit() {
    for skip in [false, true] {
        let mut flags = vec!["--ordered"];
        if skip {
            flags.push("--skip-blocked");
        }
        let (result, code, actions) = run_ship(&flags, &["closed"], 0, 3);
        assert_eq!(code, 1);
        let blocked = &result["children"][0];
        assert_eq!(blocked["state"], "blocked");
        assert_eq!(blocked["operator_reason"], "PR is closed without merging");
        if skip {
            assert_eq!(
                actions,
                [
                    "merge 2",
                    "wait",
                    "update 3 base-1",
                    "wait",
                    "merge 3",
                    "wait"
                ]
            );
        } else {
            assert!(actions.is_empty(), "{actions:?}");
            assert_eq!(result["children"][1]["timed_out"], false);
        }
    }
}

#[cfg(unix)]
#[test]
fn ship_updates_a_stale_head_only_once_its_checks_finish_on_its_turn() {
    // The base moved after publication; CLEAN is stale. Each base in `actions`
    // is the tip when the update was requested, so an early one would show.
    // The fake forge's protection is unreadable, so a green head must update.
    let green = "base protection requires up-to-date branches";
    let failed = "a check failed and the head is behind its base";
    // Each head first lists one finished check, then the pending test job.
    let staged = &[
        "wait",
        "wait",
        "update 1 base-1",
        "wait",
        "wait",
        "wait",
        "merge 1",
        "wait",
    ];
    let rows: [(&str, &[&str], &[&str], usize, &[&str], &str); 9] = [
        (
            "pending while the base moves",
            &[],
            &["busy"],
            1,
            &[
                "wait",
                "wait",
                "wait",
                "wait",
                "update 1 base-4",
                "wait",
                "merge 1",
                "wait",
            ],
            green,
        ),
        (
            "green, not its turn",
            &["--ordered"],
            &[],
            2,
            &[
                "wait",
                "update 1 base-1",
                "wait",
                "merge 1",
                "wait",
                "update 2 base-2",
                "wait",
                "merge 2",
                "wait",
            ],
            green,
        ),
        (
            "green, its turn",
            &[],
            &[],
            1,
            &["wait", "update 1 base-1", "wait", "merge 1", "wait"],
            green,
        ),
        (
            "failed",
            &[],
            &["red"],
            1,
            // The updated head's checks start pending.
            &["update 1 base-1", "wait", "wait", "merge 1", "wait"],
            failed,
        ),
        (
            "failed again after the update",
            &["--max-updates", "2"],
            &["red", "red-again"],
            1,
            // Repaired, not updated a second time.
            &["update 1 base-1", "wait"],
            failed,
        ),
        (
            "failed again after an update whose reply was lost",
            &["--max-updates", "2"],
            &["red", "red-again", "cut-update-reply"],
            1,
            &["update 1 base-1", "wait"],
            failed,
        ),
        (
            "another check failed after the update",
            &["--max-updates", "2"],
            &["red", "red-other"],
            1,
            &[
                "update 1 base-1",
                "wait",
                "update 1 base-2",
                "wait",
                "wait",
                "merge 1",
                "wait",
            ],
            failed,
        ),
        (
            "green while the workflow has jobs to come",
            &[],
            &["staged"],
            1,
            staged,
            green,
        ),
        (
            "failed while the workflow has jobs to come",
            &[],
            &["staged", "red"],
            1,
            staged,
            failed,
        ),
    ];
    for (row, flags, files, children, expected, reason) in rows {
        let (result, code, actions) = run_ship(flags, files, 1, children);
        assert_eq!(actions, expected, "{row}: {result}");
        let repaired = files.contains(&"red-again");
        assert_eq!(code, i32::from(repaired), "{row}: {result}");
        for child in result["children"].as_array().unwrap() {
            assert_eq!(child["state"] == "merged", !repaired, "{row}: {child}");
        }
        if flags.contains(&"--ordered") {
            // The green second child was seen, and held for the first.
            let queued = result["children"][1]["events"].as_array().unwrap();
            let held = "checks green; awaiting earlier children in the ordered queue";
            assert!(
                queued.iter().any(|e| e["detail"]["reason"] == held),
                "{row}: {queued:?}"
            );
        }
        let events = result["children"][0]["events"].as_array().unwrap();
        let update = events.iter().position(|e| e["action"] == "update").unwrap();
        assert_eq!(events[update]["detail"]["reason"], reason, "{row}");
        if files.contains(&"red") {
            assert_eq!(events[update]["detail"]["checks"], json!(["test"]), "{row}");
        }
        if !files.contains(&"red") || files.contains(&"staged") {
            assert!(update > 0, "{row}: pending checks are observed first");
        }
        let repair = events.iter().find(|e| e["action"] == "repair");
        assert_eq!(repair.is_some(), repaired, "{row}");
        if let Some(repair) = repair {
            assert_eq!(repair["detail"]["failure"], "check:test", "{row}");
            assert_eq!(repair["detail"]["sha"], "update-1-1", "{row}");
            let feedback = repair["detail"]["feedback"].as_str().unwrap();
            assert!(
                feedback.contains("assertion failed in the branch"),
                "{row}: {feedback}"
            );
        }
        for (at, wait) in events[..update].iter().enumerate() {
            let held_by = match (files.contains(&"staged"), at) {
                (true, 0) => "checks pending: workflow CI",
                _ => "checks pending: test",
            };
            assert_eq!(wait["detail"]["reason"], held_by, "{row}");
        }
    }

    // Without an update budget the stale head is blocked, never merged.
    let (result, code, actions) = run_ship(&["--max-updates", "0"], &[], 1, 1);
    assert_eq!(code, 1);
    assert_eq!(actions, ["wait"]);
    let child = &result["children"][0];
    assert_eq!(child["state"], "blocked");
    assert!(child["operator_reason"]
        .as_str()
        .unwrap()
        .starts_with("stale_base:"));
    assert!(result["failure"]["summary"]
        .as_str()
        .unwrap()
        .contains("stale_base"));
}

/// Losing GitHub is a wait, whether it lasts for many polls or cuts a write
/// off before or after it landed: each write takes effect once and stays
/// within the default budget of one update. A merge refused after a base
/// change waits for another poll; other refusals and closed PRs block.
#[cfg(unix)]
#[test]
fn ship_waits_out_a_github_outage_and_still_blocks_on_a_closed_pr() {
    let writes = ["update 1 base-1", "ready 1", "merge 1"];
    let cut_off = ["update", "ready", "merge"];
    let closed = Some("PR is closed without merging");
    // Rows are (forge files, forge writes, writes cut off, blocked reason).
    let rows: [(&[&str], &[&str], &[&str], Option<&str>); 8] = [
        (&["draft", "cut-all"], &writes, &[], None),
        (
            &["draft", "cut-update", "cut-ready", "cut-merge"],
            &writes,
            &cut_off,
            None,
        ),
        (
            &[
                "draft",
                "cut-update-reply",
                "cut-ready-reply",
                "cut-merge-reply",
            ],
            &writes,
            &cut_off,
            None,
        ),
        (
            &["base-race"],
            &["base race 1", "merge 1"],
            &["merge"],
            None,
        ),
        (
            &["base-race", "base-race-behind"],
            &["base race 1", "update 1 base-1", "merge 1"],
            &["merge"],
            None,
        ),
        (
            &["merge-refused"],
            &["merge refused 1"],
            &[],
            Some("gh pr failed: GraphQL: Pull request is not mergeable (mergePullRequest)"),
        ),
        (&["closed"], &[], &[], closed),
        (&["closed", "cut-all"], &[], &[], closed),
    ];
    for (files, expected, cut_off, blocked) in rows {
        let base_race = files.contains(&"base-race");
        let up_to_date = base_race || files.contains(&"merge-refused");
        let (result, code, mut actions) = run_ship(&[], files, usize::from(!up_to_date), 1);
        let child = &result["children"][0];
        assert_eq!(code, i32::from(blocked.is_some()), "{files:?}: {result}");
        if base_race {
            let refused = actions
                .iter()
                .position(|action| action == "base race 1")
                .unwrap();
            assert_eq!(actions[refused + 1], "wait", "{files:?}: {actions:?}");
        }
        // How often Ship waited is not the contract; what it wrote is.
        actions.retain(|action| action != "wait");
        assert_eq!(actions, expected, "{files:?}: {child}");
        assert_eq!(child["operator_reason"].as_str(), blocked, "{files:?}");
        assert_eq!(
            child["state"],
            if blocked.is_some() {
                "blocked"
            } else {
                "merged"
            },
            "{files:?}: {child}"
        );
        let events = child["events"].as_array().unwrap();
        let unconfirmed = events
            .iter()
            .filter(|event| event["action"] == "unconfirmed")
            .map(|event| event["detail"]["action"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(unconfirmed, cut_off, "{files:?}: {child}");
        let lost = |event: &Value| {
            event["action"] == "waiting"
                && event["detail"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("error connecting to api.github.com")
        };
        let outage = files.iter().any(|file| file.starts_with("cut-"));
        assert_eq!(events.iter().any(lost), outage, "{files:?}: {child}");
        if files.contains(&"closed") {
            // Only the outage delays the block.
            let (last, before) = events.split_last().unwrap();
            assert_eq!(last["action"], "blocked", "{files:?}: {child}");
            assert!(before.iter().all(lost), "{files:?}: {child}");
        }
    }
}

/// A red child's repair retry that ends without publishing never sends ship to
/// GitHub for its workspace SHA. Each unpublished retry is a typed
/// `retry_failed` that spends `--max-updates`: within budget ship requests the
/// repair again, past it the child blocks naming the retry's `why_no_pr`.
#[cfg(unix)]
#[test]
fn unpublished_repair_retry_follows_the_live_head_and_never_polls_its_workspace_sha() {
    use super::{advance, tests::gated_cook, Child, ShipArgs};
    use clap::{Args, FromArgMatches};
    use homeboy::core::test_support::EnvVarGuard;
    use homeboy_lifecycle_contract::RunExecutionState;

    // Every forge call is logged. The live head is either the publication or a base merge of it.
    const FORGE: &str = r#"#!/bin/sh
set -eu
cd "${SHIP_FORGE_DIR:?}"
echo "$*" >> calls
case "$1 $2" in
  'pr view')
    if [ -f merged ]; then printf '{"state":"MERGED"}'; exit 0; fi
    head=pub status=COMPLETED conclusion=FAILURE
    if [ -f moved ]; then head=base-merge status=IN_PROGRESS conclusion=; fi
    if [ -f green ]; then status=COMPLETED conclusion=SUCCESS; fi
    printf '{"state":"OPEN","isDraft":false,"headRefName":"cook","headRefOid":"%s","baseRefName":"main","mergeStateStatus":"CLEAN","statusCheckRollup":[{"name":"php","detailsUrl":"https://github.com/o/r/actions/runs/55/job/77","status":"%s","conclusion":"%s"}]}' "$head" "$status" "$conclusion" ;;
  'pr merge') [ "$5" = --match-head-commit ] && [ "$6" = "$(if [ -f moved ]; then echo base-merge; else echo pub; fi)" ] && touch merged ;;
  'api -X') [ "$3" = DELETE ] ;;
  'pr diff') echo src/lib.php ;;
  'run view') printf 'php\ttest\tfailed\n' ;;
  'api repos/o/r/compare/main...pub?per_page=1'|'api repos/o/r/compare/main...base-merge?per_page=1') printf '{"base_commit":{"sha":"base"},"behind_by":0}' ;;
  'api repos/o/r/commits/pub') printf '{"commit":{"tree":{"sha":"pub-tree"}},"parents":[{"sha":"p0"}]}' ;;
  'api repos/o/r/commits/base-merge') printf '{"commit":{"tree":{"sha":"merged-tree"}},"parents":[{"sha":"pub"},{"sha":"base"}]}' ;;
  'api repos/o/r/compare/base...base') printf '{"status":"identical"}' ;;
  'api repos/o/r/actions/runs?head_sha='*) printf '{"total_count":0,"workflow_runs":[]}' ;;
  'api repos/o/r/commits/main/check-runs?per_page=100') printf '{"total_count":0,"check_runs":[]}' ;;
  'api repos/o/r/commits/pub/check-runs?per_page=100') printf '{"total_count":1,"check_runs":[{"id":77,"name":"php","details_url":"https://github.com/o/r/actions/runs/55/job/77"}]}' ;;
  *) echo "No commit found for SHA: $*" >&2; exit 1 ;;
esac
"#;

    for moved in [true, false] {
        crate::test_support::with_isolated_home(|home| {
            let root = home.path();
            homeboy_test_support::write_executable(root.join("gh"), FORGE, 0o755).unwrap();
            let _forge = EnvVarGuard::set("SHIP_FORGE_DIR", root.display().to_string());
            let _path = EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", root.display()));
            let store = lifecycle::AgentTaskLifecycleStore::from_environment().unwrap();
            let url = pr(1);
            let plan = test_plan();
            lifecycle::submit_plan(&plan, Some("run-1")).unwrap();
            lifecycle::record_cook_attempt_in_store(&store, "cook", 1, "run-1").unwrap();
            lifecycle::rewrite_record_for_test("run-1", |record| {
                let mut delivery = gated_cook(json!({"publication_sha": "pub"}));
                delivery["delivery"]["publication"] = json!({
                    "status": "published", "published": true, "draft": false, "pr_url": url,
                });
                record.set_cook_delivery_for_test(delivery);
            })
            .unwrap();
            // A gateless retry that finished in its workspace and never published.
            let retry = |attempt: u32, run: &str, previous: &str| {
                lifecycle::submit_plan(&plan, Some(run)).unwrap();
                lifecycle::record_cook_attempt_in_store(&store, "cook", attempt, run).unwrap();
                lifecycle::rewrite_record_for_test(previous, |record| {
                    record
                        .cook_workspace_binding_for_test()
                        .superseded_by_run_id = Some(run.into());
                })
                .unwrap();
                lifecycle::rewrite_record_for_test(run, |record| {
                record.set_state_for_test(RunExecutionState::Succeeded);
                let local = format!("local-{run}");
                record.set_cook_delivery_for_test(json!({
                    "delivery": {"state": "verified", "gates": [], "candidate": {
                        "promotion": "applied", "target_applied": true,
                        "candidate": {"base_sha": "b", "candidate_sha": local, "tree_sha": "t"},
                    }},
                    "artifacts": {"finalization": {"publication_proof": {"publication_sha": local}}},
                }));
            })
            .unwrap();
            };
            let args = ShipArgs::from_arg_matches(
                &ShipArgs::augment_args(clap::Command::new("ship"))
                    .try_get_matches_from(["ship", "--child", &url, "--max-updates", "1"])
                    .unwrap(),
            )
            .unwrap();
            let max_updates = args.max_updates.unwrap();
            let mut child = Child {
                cook: "cook".into(),
                ship_intent: None,
                url: url.clone(),
                repo: "o/r".into(),
                run: "run-1".into(),
                events: Vec::new(),
                bound_at: 0,
                reason: None,
                merged: false,
                observed: ("waiting", String::new()),
                timed_out: false,
                wait_phase: None,
                queue_feedback: |_| Ok(()),
            };

            advance(&mut child, &args, true, max_updates).unwrap();
            assert_eq!(child.count("repair"), 1);

            if moved {
                // The head moves before the repair fails to publish. Its own CI is still running.
                std::fs::write(root.join("moved"), "").unwrap();
                retry(2, "run-2", "run-1");
                advance(&mut child, &args, true, max_updates).unwrap();
                assert_eq!(child.count("repair"), 1);
                assert_eq!(child.updates_spent(), 0);
                assert_eq!(child.state(), ("waiting", Some("checks pending: php")));
                std::fs::write(root.join("green"), "").unwrap();
                advance(&mut child, &args, true, max_updates).unwrap();
                advance(&mut child, &args, true, max_updates).unwrap();
                assert_eq!(child.state(), ("merged", None));
                assert_eq!(child.count("repair"), 1);
                let calls = std::fs::read_to_string(root.join("calls")).unwrap();
                assert!(!calls.contains("local-"), "{calls}");
                return;
            }

            // For an unchanged head, the failed retry spends the update and the
            // repair is requested again from the retry's candidate.
            retry(2, "run-2", "run-1");
            advance(&mut child, &args, true, max_updates).unwrap();
            assert_eq!(child.run, "run-2");
            assert_eq!(child.count("retry_failed"), 1);
            assert_eq!(child.count("repair"), 2);
            let failed = child
                .events
                .iter()
                .find(|event| event["action"] == "retry_failed")
                .unwrap();
            assert_eq!(failed["detail"]["run"], "run-2");
            let why = failed["detail"]["why_no_pr"].as_str().unwrap();
            assert!(why.contains("no publication recorded"), "{why}");
            assert_eq!(
                child.events.last().unwrap()["detail"]["candidate"],
                "local-run-2"
            );

            // Past the budget: the next unpublished retry blocks, typed.
            retry(3, "run-3", "run-2");
            let blocker = advance(&mut child, &args, true, max_updates)
                .unwrap_err()
                .message;
            assert!(
                blocker.starts_with("retry_failed: repair retry run-3 ended without publishing"),
                "{blocker}"
            );
            assert!(blocker.contains("no publication recorded"), "{blocker}");
            assert!(
                blocker.contains("update budget (1) is exhausted"),
                "{blocker}"
            );
            assert_eq!(child.count("retry_failed"), 2);
            assert_eq!(child.count("repair"), 2);

            let calls = std::fs::read_to_string(root.join("calls")).unwrap();
            assert!(!calls.contains("local-"), "{calls}");
        });
    }
}

/// Each check is judged by its latest run, whatever the rollup still lists: a
/// blocking row must also name the run that decided it, not an older one or
/// another workflow's job of the same name.
#[cfg(unix)]
#[test]
fn ship_judges_each_check_by_its_latest_run() {
    use super::{advance, Child, ShipArgs};
    use clap::{Args, FromArgMatches};
    use homeboy::core::test_support::EnvVarGuard;

    const FORGE: &str = r#"#!/bin/sh
set -eu
cd "${SHIP_FORGE_DIR:?}"
case "$1 $2" in
  'pr view')
    if [ -f merge-attempted ]; then printf '{"state":"MERGED"}'; else cat pr.json; fi ;;
  'pr merge') touch merge-attempted ;;
  'api repos/o/r/rules/branches/main') cat rules.json ;;
  'pr diff') echo src/lib.php ;;
  'run view')
    if grep -q Offline pr.json; then echo 'error connecting to api.github.com' >&2; exit 1; fi
    echo "log of job $4" ;;
  'api -X') ;;
  'api repos/o/r/compare/main...pub-'*) printf '{"base_commit":{"sha":"base"},"behind_by":0}' ;;
  'api repos/o/r/actions/runs?head_sha=pub-'*) cat workflow-runs.json ;;
  'api repos/o/r/commits/main/check-runs?per_page=100') printf '{"total_count":0,"check_runs":[]}' ;;
  'api repos/o/r/commits/pub-'*'/check-runs?per_page=100') cat runs.json ;;
  *) echo "unexpected forge command: $*" >&2; exit 1 ;;
esac
"#;
    // Runs are (workflow, conclusion) in start order; "" is still running, and
    // "UNLISTED" is still running with no job in the rollup yet.
    // The outcome is the last event's action and what its text must name.
    type Row = (
        &'static str,
        &'static [(&'static str, &'static str)],
        &'static str,
        &'static str,
    );
    let rows: [Row; 9] = [
        (
            "cancelled then passed",
            &[("CI", "CANCELLED"), ("CI", "SUCCESS")],
            "merge",
            "",
        ),
        ("cancelled only", &[("CI", "CANCELLED")], "repair", "/job/1"),
        (
            "passed then failed",
            &[("CI", "SUCCESS"), ("CI", "FAILURE")],
            "repair",
            "/job/2",
        ),
        (
            "passed then pending",
            &[("CI", "SUCCESS"), ("CI", "")],
            "waiting",
            "checks pending: test",
        ),
        (
            "passed while another workflow lists no job",
            &[("CI", "SUCCESS"), ("Nightly", "UNLISTED")],
            "waiting",
            "checks pending: workflow Nightly",
        ),
        (
            "failed while another workflow lists no job",
            &[("CI", "FAILURE"), ("Nightly", "UNLISTED")],
            "waiting",
            "checks pending: workflow Nightly",
        ),
        (
            "two workflows share a job name",
            &[("CI", "FAILURE"), ("Nightly", "SUCCESS")],
            "repair",
            "/job/1",
        ),
        (
            "failed, but GitHub is lost before its log is read",
            &[("Offline", "FAILURE")],
            "waiting",
            "error connecting to api.github.com",
        ),
        (
            "passed before a ruleset check is listed",
            &[("CI", "SUCCESS")],
            "waiting",
            "required check missing: CI required",
        ),
    ];
    crate::test_support::with_isolated_home(|home| {
        let root = home.path();
        homeboy_test_support::write_executable(root.join("gh"), FORGE, 0o755).unwrap();
        let _forge = EnvVarGuard::set("SHIP_FORGE_DIR", root.display().to_string());
        let _path = EnvVarGuard::set("PATH", format!("{}:/usr/bin:/bin", root.display()));
        for (index, (row, runs, action, names)) in rows.into_iter().enumerate() {
            let number = index + 1;
            let cook = format!("cook-{number}");
            publish_gated(&cook, number);
            let job = |id: usize| format!("https://github.com/o/r/actions/runs/{id}/job/{id}");
            let mut rollup = Vec::new();
            let mut check_runs = Vec::new();
            let mut workflow_runs = Vec::new();
            for (at, (workflow, conclusion)) in runs.iter().enumerate() {
                let id = at + 1;
                let running = matches!(*conclusion, "" | "UNLISTED");
                let run_status = if running { "in_progress" } else { "completed" };
                workflow_runs.push(json!({"name": workflow, "status": run_status}));
                if *conclusion == "UNLISTED" {
                    continue;
                }
                let status = if conclusion.is_empty() {
                    "IN_PROGRESS"
                } else {
                    "COMPLETED"
                };
                rollup.push(
                    json!({"workflowName": workflow, "name": "test", "status": status,
                    "conclusion": conclusion, "startedAt": format!("2026-01-01T10:0{at}:00Z"),
                    "detailsUrl": job(id)}),
                );
                check_runs.push(json!({"id": id, "name": "test", "details_url": job(id)}));
            }
            let ruleset_check =
                (row == "passed before a ruleset check is listed").then_some("CI required");
            let rules = ruleset_check.map_or_else(
                || json!([]),
                |context| {
                    json!([{"type": "required_status_checks", "parameters": {
                        "required_status_checks": [{"context": context}]
                    }}])
                },
            );
            std::fs::write(root.join("rules.json"), rules.to_string()).unwrap();
            let merge_attempted = root.join("merge-attempted");
            if merge_attempted.exists() {
                std::fs::remove_file(&merge_attempted).unwrap();
            }
            let mut view = json!({"state": "OPEN", "isDraft": false, "headRefName": "cook",
                "headRefOid": format!("pub-{number}"), "baseRefName": "main",
                "mergeStateStatus": "CLEAN", "statusCheckRollup": rollup});
            std::fs::write(root.join("pr.json"), view.to_string()).unwrap();
            let runs = json!({"total_count": check_runs.len(), "check_runs": check_runs});
            std::fs::write(root.join("runs.json"), runs.to_string()).unwrap();
            let runs = json!({"workflow_runs": workflow_runs});
            std::fs::write(root.join("workflow-runs.json"), runs.to_string()).unwrap();
            let args = ShipArgs::from_arg_matches(
                &ShipArgs::augment_args(clap::Command::new("ship"))
                    .try_get_matches_from(["ship", "--child", &pr(number)])
                    .unwrap(),
            )
            .unwrap();
            let mut child = Child {
                cook: cook.clone(),
                ship_intent: None,
                url: pr(number),
                repo: "o/r".into(),
                run: cook,
                events: Vec::new(),
                bound_at: 0,
                reason: None,
                merged: false,
                observed: ("waiting", String::new()),
                timed_out: false,
                wait_phase: None,
                queue_feedback: |_| Ok(()),
            };
            advance(&mut child, &args, true, 1).unwrap();
            if action == "waiting" {
                // Another poll of the same outstanding checks adds nothing.
                advance(&mut child, &args, true, 1).unwrap();
            }
            assert_eq!(child.events.len(), 1, "{row}: {:?}", child.events);
            assert_eq!(child.events[0]["action"], action, "{row}");
            assert!(
                child.observed.1.contains(names),
                "{row}: {:?}",
                child.observed
            );
            if let Some(name) = ruleset_check {
                assert_eq!(child.state(), ("waiting", Some(names)));
                assert!(!merge_attempted.exists());

                view["statusCheckRollup"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": name, "status": "COMPLETED", "conclusion": "SUCCESS"}));
                std::fs::write(root.join("pr.json"), view.to_string()).unwrap();
                advance(&mut child, &args, true, 1).unwrap();
                assert_eq!(child.events.last().unwrap()["action"], "merge");
                assert!(merge_attempted.exists());
                advance(&mut child, &args, true, 1).unwrap();
                assert_eq!(child.state(), ("merged", None));
            }
        }
    });
}
