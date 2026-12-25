//! Cadence slot math, registration semantics, and the tick against a real job
//! store with real `step` children: a slot fires once, a running previous
//! instance skips the slot, and re-firing a slot after a crash converges on
//! the instance it already admitted.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;
use crate::api_jobs::JobStore;
use crate::daemon::workflow_job::{register_workflow_job_driver, WORKFLOW_JOB_REQUEST_SCHEMA};
use crate::env_materialization_plan::EnvMaterializationPlan;
use crate::test_support::with_isolated_home;

thread_local! {
    static WRITE_HELD_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs once on this thread while the next registration write holds the
/// SQLite writer.
fn on_write_held(hook: impl FnOnce() + 'static) {
    WRITE_HELD_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

pub(super) fn run_write_held_hook() {
    if let Some(hook) = WRITE_HELD_HOOK.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
}

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;

fn template(every: Value, script: &str, cwd: &Path) -> WorkflowJobRequest {
    let definition = WorkflowDefinition::from_value(json!({
        "schema": "homeboy/workflow/v1",
        "id": "tick",
        "every": every,
        "steps": [{"id": "run", "exec": {"program": "sh", "args": ["-c", script]}}]
    }))
    .unwrap();
    definition.validate(&|_| true).unwrap();
    let inputs = definition.resolve_inputs(&BTreeMap::new()).unwrap();
    let mut env = EnvMaterializationPlan::default();
    env.public_env
        .insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    WorkflowJobRequest {
        schema: WORKFLOW_JOB_REQUEST_SCHEMA.to_string(),
        instance: definition.instance_id(&inputs, None),
        instance_name: None,
        resumed_from: None,
        definition_source: None,
        definition_digest: definition.digest(),
        definition,
        upgraded: None,
        inputs,
        homeboy_program: "/bin/sh".to_string(),
        cwd: cwd.display().to_string(),
        parent: None,
        notification_route: None,
        cadence_slot: false,
        env,
        homeboy_env: EnvMaterializationPlan::default(),
        programs: BTreeMap::from([("sh".to_string(), "/bin/sh".to_string())]),
    }
}

fn cadence(anchor_ms: u64, interval_ms: u64, next_due_ms: u64) -> Cadence {
    with_isolated_home(|home| {
        let request = template(json!({"interval": "1h"}), "true", home.path());
        Cadence {
            schema: CADENCE_SCHEMA.to_string(),
            workflow: "tick".to_string(),
            request,
            builtin: false,
            registered_at_ms: anchor_ms,
            anchor_ms,
            interval_ms,
            next_due_ms,
            cancelled_at_ms: None,
            last_instance: None,
            pending: None,
            last_fired_at_ms: None,
            fired: 0,
            skipped: 0,
            last_skipped_at_ms: None,
            last_error: None,
            failing: None,
            recorded_instance: None,
            announcement: None,
            watch: None,
        }
    })
}

#[test]
fn an_at_anchor_puts_slots_on_the_utc_clock() {
    let definition = WorkflowDefinition::from_value(json!({
        "schema": "homeboy/workflow/v1", "id": "nightly",
        "every": {"interval": "24h", "at": "03:00Z"},
        "steps": [{"id": "a", "exec": {"program": "true"}}]
    }))
    .unwrap();
    // 2026-10-13T15:20:00Z
    let now = 1_791_904_800_000;
    let (anchor, interval) = grid(&definition, now).unwrap();
    assert_eq!((anchor, interval), (3 * HOUR, 24 * HOUR));
    let due = first_due(anchor, interval, now);
    assert_eq!(slot_instance_name(due), "every-2026-10-14T03:00:00Z");
}

#[test]
fn without_an_anchor_the_first_slot_is_registration() {
    assert_eq!(first_due(1_000, HOUR, 1_000), 1_000);
    assert_eq!(first_due(1_000, HOUR, 1_001), 1_000 + HOUR);
}

#[test]
fn decide_fires_once_per_slot_coalesces_missed_slots_and_skips_overlap() {
    let base = 1_791_900_000_000;
    let due = cadence(base, 2 * MINUTE, base);
    assert_eq!(decide(&due, base - 1, false), Decision::NotDue);
    assert_eq!(
        decide(&due, base + 30_000, false),
        Decision::Fire {
            slot_ms: base,
            instance_name: slot_instance_name(base),
            next_due_ms: base + 2 * MINUTE,
        }
    );
    // Three slots passed while the daemon was down: one instance, for the latest.
    assert_eq!(
        decide(&due, base + 7 * MINUTE, false),
        Decision::Fire {
            slot_ms: base + 6 * MINUTE,
            instance_name: slot_instance_name(base + 6 * MINUTE),
            next_due_ms: base + 8 * MINUTE,
        }
    );
    assert_eq!(
        decide(&due, base + 30_000, true),
        Decision::Skip {
            slot_ms: base,
            next_due_ms: base + 2 * MINUTE
        }
    );
    let mut cancelled = due;
    cancelled.cancelled_at_ms = Some(base);
    assert_eq!(decide(&cancelled, base + HOUR, false), Decision::NotDue);
}

#[test]
fn a_slot_names_a_deterministic_instance() {
    with_isolated_home(|home| {
        let template = template(json!({"interval": "1h"}), "true", home.path());
        let first = slot_request(&template, "every-2026-10-13T15:00:00Z");
        let again = slot_request(&template, "every-2026-10-13T15:00:00Z");
        let next = slot_request(&template, "every-2026-10-13T16:00:00Z");
        assert_eq!(first.instance, again.instance);
        assert_ne!(first.instance, next.instance);
        assert!(first.instance.starts_with("wf-tick-"));
        WorkflowJobRequest::parse(&serde_json::to_value(&first).unwrap()).unwrap();
    });
}

#[test]
fn a_builtin_first_fires_one_interval_after_the_daemon_installs_it() {
    with_isolated_home(|home| {
        let hourly = template(json!({"interval": "1h"}), "true", home.path());
        let (installed, disposition) = register(hourly, true, 1_000).unwrap();
        assert_eq!(disposition, "registered");
        assert_eq!(installed.next_due_ms, 1_000 + HOUR);
    });
}

#[test]
fn registration_keeps_its_grid_and_a_builtin_never_overrides_the_operator() {
    with_isolated_home(|home| {
        let hourly = template(json!({"interval": "1h"}), "true", home.path());
        let (registered, disposition) = register(hourly.clone(), false, 1_000).unwrap();
        assert_eq!(disposition, "registered");
        assert_eq!(registered.next_due_ms, 1_000);

        let (same, disposition) = register(hourly.clone(), false, 5_000).unwrap();
        assert_eq!(disposition, "unchanged");
        assert_eq!(same.anchor_ms, 1_000);

        let two_hourly = template(json!({"interval": "2h"}), "true", home.path());
        let (changed, disposition) = register(two_hourly, false, 9_000).unwrap();
        assert_eq!(disposition, "updated");
        assert_eq!((changed.anchor_ms, changed.interval_ms), (9_000, 2 * HOUR));

        // A built-in with the same id keeps the operator's registration.
        let (kept, disposition) = register(hourly.clone(), true, 10_000).unwrap();
        assert_eq!(disposition, "kept");
        assert_eq!(kept.interval_ms, 2 * HOUR);

        // An opt-out survives the daemon's built-in registration.
        let cancelled = cancel("tick", 11_000).unwrap();
        assert_eq!(cancelled.cancelled_at_ms, Some(11_000));
        let (kept, disposition) = register(hourly.clone(), true, 12_000).unwrap();
        assert_eq!(disposition, "kept");
        assert!(kept.cancelled_at_ms.is_some());

        // The operator re-registering resumes it.
        let (resumed, disposition) = register(hourly, false, 13_000).unwrap();
        assert_eq!(disposition, "updated");
        assert_eq!(resumed.cancelled_at_ms, None);
        assert_eq!(list().unwrap().len(), 1);
        assert!(cancel("missing", 0).is_err());
    });
}

fn wait_terminal(store: &JobStore, instance: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(job) = store
            .controller_job_for_key(instance)
            .filter(|job| job.status.is_terminal())
        {
            // A terminal instance that never ran its step would otherwise show
            // up only as a short runs.log (#17410).
            assert_eq!(
                job.status,
                crate::api_jobs::JobStatus::Succeeded,
                "instance {instance} finished without succeeding: {job:?}\nevents: {:?}",
                store.events(job.id)
            );
            return;
        }
        assert!(
            Instant::now() < deadline,
            "instance {instance} did not finish"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_finished(store: &JobStore, instance: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !store
        .controller_job_for_key(instance)
        .is_some_and(|job| job.status.is_terminal())
    {
        assert!(
            Instant::now() < deadline,
            "instance {instance} did not finish"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A cadence whose instance failed reports it in the list, even though the
/// slot was admitted and `last_error` is clear (#17234).
#[test]
fn the_list_reports_a_failed_last_instance() {
    with_isolated_home(|home| {
        register_workflow_job_driver();
        let store = JobStore::open_without_reconciliation(crate::paths::observation_db().unwrap())
            .unwrap()
            .with_daemon_lease("cadence-test".to_string());
        let base = 1_791_900_000_000;
        register(
            template(json!({"interval": "1h"}), "exit 3", home.path()),
            false,
            base,
        )
        .unwrap();
        assert_eq!(admit_due(&store, base + 1_000).len(), 1);
        let instance = list().unwrap()[0].last_instance.clone().unwrap();
        wait_finished(&store, &instance);

        let listed = http_list(&store).unwrap()["entities"][0].clone();
        assert_eq!(listed["last_error"], Value::Null);
        assert_eq!(listed["last_outcome"]["instance"], instance);
        assert_eq!(listed["last_outcome"]["status"], "failed", "{listed}");
        assert!(
            listed["last_outcome"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("step `run` did not succeed")),
            "{listed}"
        );

        // The next tick records the failure durably, where `status` reads it
        // without the daemon.
        assert!(admit_due(&store, base + 2_000).is_empty(), "not due again");
        let failing = failing().unwrap();
        assert_eq!(failing.len(), 1);
        let failure = failing[0].failing.clone().unwrap();
        assert_eq!(failure.instance, instance);
        assert_eq!(Some(failure.since_slot_ms), failing[0].last_fired_at_ms);
        assert_eq!(
            failure.reason.as_deref(),
            listed["last_outcome"]["reason"].as_str()
        );
    });
}

/// The tick against a real store: slot 1 fires, slot 2 is skipped while slot
/// 1's instance runs, slot 3 fires after it finishes, and re-firing slot 3
/// (a crash before the registration advanced) reuses its instance.
#[test]
fn the_tick_fires_skips_overlap_and_never_fires_a_slot_twice() {
    with_isolated_home(|home| {
        register_workflow_job_driver();
        let gate = home.path().join("release");
        let runs = home.path().join("runs.log");
        let script = format!(
            "echo run >> {runs}; n=0; while [ ! -f {gate} ] && [ $n -lt 2400 ]; do sleep 0.05; n=$((n+1)); done",
            runs = runs.display(),
            gate = gate.display()
        );
        let store = JobStore::open_without_reconciliation(crate::paths::observation_db().unwrap())
            .unwrap()
            .with_daemon_lease("cadence-test".to_string());
        let base = 1_791_900_000_000;
        register(
            template(json!({"interval": "2m"}), &script, home.path()),
            false,
            base,
        )
        .unwrap();

        let fired = admit_due(&store, base + 1_000);
        assert_eq!(fired.len(), 1, "{fired:?}");
        let first = list().unwrap()[0].last_instance.clone().unwrap();
        assert!(admit_due(&store, base + 2_000).is_empty(), "not due again");

        // Slot 2 comes due while slot 1's instance is still running.
        let skipped = admit_due(&store, base + 2 * MINUTE + 1_000);
        assert_eq!(skipped[0]["skipped"], base + 2 * MINUTE);
        let after_skip = list().unwrap().remove(0);
        assert_eq!((after_skip.fired, after_skip.skipped), (1, 1));
        assert_eq!(after_skip.next_due_ms, base + 4 * MINUTE);

        std::fs::write(&gate, "").unwrap();
        wait_terminal(&store, &first);

        let third = admit_due(&store, base + 4 * MINUTE + 1_000);
        assert_eq!(third.len(), 1);
        let registration = list().unwrap().remove(0);
        let second = registration.last_instance.clone().unwrap();
        assert_ne!(first, second);
        wait_terminal(&store, &second);

        // Crash after admission, before the registration advanced: the slot
        // is still pending and is completed, not admitted again.
        let mut rewound = registration.clone();
        rewound.next_due_ms = base + 4 * MINUTE;
        rewound.pending = Some(PendingSlot {
            slot_ms: base + 4 * MINUTE,
            instance_name: slot_instance_name(base + 4 * MINUTE),
            instance: second.clone(),
            next_due_ms: base + 6 * MINUTE,
        });
        write(&open().unwrap(), &rewound).unwrap();
        let replayed = admit_due(&store, base + 4 * MINUTE + 2_000);
        assert_eq!(replayed[0]["instance"], second);
        assert_eq!(replayed[0]["admitted"], "existing");
        let completed = list().unwrap().remove(0);
        assert_eq!(completed.pending, None);
        assert_eq!(completed.next_due_ms, base + 6 * MINUTE);
        assert_eq!(
            store.controller_jobs_of_type("workflow", &[]).len(),
            2,
            "two slots fired, one skipped, none twice"
        );
        let lines = std::fs::read_to_string(&runs).unwrap();
        assert_eq!(lines.lines().count(), 2);
    });
}

/// A job-store write holds the store's lock while it waits for the SQLite
/// writer. A skipped slot's registration write must not read the job store
/// while it holds that writer, or the two wait on each other until the busy
/// budget fails the job-store write (#17645).
#[test]
fn a_skipped_slot_never_reads_the_job_store_while_holding_the_writer() {
    with_isolated_home(|home| {
        register_workflow_job_driver();
        let store = JobStore::open_without_reconciliation(crate::paths::observation_db().unwrap())
            .unwrap()
            .with_daemon_lease("cadence-test".to_string());
        let base = 1_791_900_000_000;
        let request = template(json!({"interval": "2m"}), "true", home.path());
        let (mut cadence, _) = register(request.clone(), false, base).unwrap();
        // A previous instance that is still running, without a driver thread.
        let running = slot_request(&request, &slot_instance_name(base));
        let envelope = serde_json::from_value(running.submission().unwrap()).unwrap();
        let job_id = super::super::admit_controller_job(envelope, &store)
            .unwrap()
            .job
            .id;
        store.start_controller_execution(job_id).unwrap();
        cadence.last_instance = Some(running.instance.clone());
        cadence.next_due_ms = base + 2 * MINUTE;
        write(&open().unwrap(), &cadence).unwrap();

        let writer = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (hook_store, hook_writer) = (store.clone(), writer.clone());
        on_write_held(move || {
            let job_store = hook_store.clone();
            let handle = std::thread::spawn(move || {
                job_store.append_event(job_id, crate::api_jobs::JobEventKind::Progress, None, None)
            });
            // The job-store writer now holds the store lock and queues for
            // the SQLite writer this registration write holds.
            while !hook_store.state_lock_held() {
                assert!(!handle.is_finished(), "job-store write did not queue");
                std::thread::sleep(Duration::from_millis(1));
            }
            *hook_writer.lock().unwrap() = Some(handle);
        });

        let skipped = admit_due(&store, base + 2 * MINUTE + 1_000);
        assert_eq!(skipped[0]["skipped"], base + 2 * MINUTE, "{skipped:?}");
        let handle = writer.lock().unwrap().take().expect("hook ran");
        handle
            .join()
            .unwrap()
            .expect("the job-store write commits after the registration write");
        let after = list().unwrap().remove(0);
        assert_eq!((after.skipped, after.next_due_ms), (1, base + 4 * MINUTE));
    });
}

/// A watch registered through `POST /workflows/cadences` starts nothing while
/// its branch is unchanged, and exactly one instance once a new commit has
/// waited out the debounce (#18452).
#[test]
fn a_branch_change_starts_exactly_one_instance_after_the_debounce() {
    with_isolated_home(|home| {
        register_workflow_job_driver();
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        homeboy_test_support::git::init(&repo);
        homeboy_test_support::git::run(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let runs = home.path().join("runs.log");
        let mut request = template(
            Value::Null,
            &format!("echo run >> {}", runs.display()),
            home.path(),
        );
        request.definition.every = None;
        request.definition.watch = Some(
            serde_json::from_value(json!({"refs": [{"branch": "repo@main"}], "debounce": "2m"}))
                .unwrap(),
        );
        request.definition_digest = request.definition.digest();
        request.instance = request.definition.instance_id(&request.inputs, None);
        let registered = http_register(Some(serde_json::to_value(&request).unwrap())).unwrap();
        assert_eq!(registered["disposition"], "registered", "{registered}");

        let store = JobStore::open_without_reconciliation(crate::paths::observation_db().unwrap())
            .unwrap()
            .with_daemon_lease("watch-test".to_string());
        let base = now_ms();
        for tick in [base, base + HOUR, base + 24 * HOUR] {
            assert!(admit_due(&store, tick).is_empty(), "unchanged ref fired");
        }

        homeboy_test_support::git::run(&repo, &["commit", "-q", "--allow-empty", "-m", "two"]);
        // Refs are polled at most once a minute, not on every tick.
        assert!(
            admit_due(&store, base + 24 * HOUR + 1_000).is_empty(),
            "polled within the poll interval"
        );
        let changed_at = base + 25 * HOUR;
        let changed = admit_due(&store, changed_at);
        assert_eq!(changed[0]["changed"], json!(["branch:repo@main"]));
        assert!(
            admit_due(&store, changed_at + MINUTE).is_empty(),
            "debouncing"
        );

        let fired = admit_due(&store, changed_at + 2 * MINUTE);
        assert_eq!(fired.len(), 1, "{fired:?}");
        let instance = fired[0]["instance"].as_str().unwrap().to_string();
        assert!(admit_due(&store, changed_at + 3 * MINUTE).is_empty());
        wait_terminal(&store, &instance);
        assert!(admit_due(&store, changed_at + HOUR).is_empty());

        assert_eq!(store.controller_jobs_of_type("workflow", &[]).len(), 1);
        assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1);
        let listed = http_list(&store).unwrap()["entities"][0].clone();
        assert_eq!(listed["last_instance"], instance);
        assert_eq!(listed["changed_at"], Value::Null);
    });
}

/// The failing streak is what a cadence announces: its start, a changed failed
/// step, and its end (#21258). Each slot runs steps `a` then `b`, and fails at
/// the named one, passes, or cannot be admitted. After every slot the store is
/// reopened with the announcement put back, as a crash after sending leaves
/// it, and nothing is sent twice.
#[test]
fn a_cadence_announces_its_failing_streak_not_each_slot() {
    const FAILING_A: &str = "Workflow cadence tick is failing at step a";
    const FAILING_B: &str = "Workflow cadence tick is failing at step b";
    const BLOCKED: &str = "Workflow cadence tick cannot start its runs";
    const RECOVERED: &str = "Workflow cadence tick recovered";
    // (has a route, slots, announcements as [title, failed for, failed runs])
    type Case = (bool, &'static [&'static str], &'static [[&'static str; 3]]);
    let cases: &[Case] = &[
        (
            true,
            &["a", "a", "a", "pass", "pass"],
            &[[FAILING_A, "", ""], [RECOVERED, "6m", "3"]],
        ),
        (
            true,
            &["a", "b", "b", "pass"],
            &[
                [FAILING_A, "", ""],
                [FAILING_B, "", ""],
                [RECOVERED, "6m", "3"],
            ],
        ),
        (false, &["a", "a", "blocked", "pass"], &[]),
        (
            true,
            &["pass", "blocked", "blocked", "pass"],
            &[[BLOCKED, "", ""], [RECOVERED, "4m", "2"]],
        ),
        // A streak recorded by an older release has no count and no step.
        (
            true,
            &["a", "older release", "a", "a", "pass"],
            &[
                [FAILING_A, "", ""],
                [FAILING_A, "", ""],
                [RECOVERED, "6m", ""],
            ],
        ),
    ];
    for (routed, slots, expected) in cases {
        with_isolated_home(|home| {
            register_workflow_job_driver();
            let delivered = home.path().join("delivered.jsonl");
            let mut manifest: homeboy_extension_contract::ExtensionManifest =
                serde_json::from_value(json!({
                    "name": "Streak transport", "version": "1.0.0",
                    "notification_transports": [{
                        "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                        "id": "streak.test",
                        "command": ["sh", "-c", format!(
                            "printf '%s\\n' \"$HOMEBOY_NOTIFY_PAYLOAD\" >> '{}'; echo '{{\"status\":\"delivered\"}}'",
                            delivered.display()
                        )]
                    }]
                }))
                .unwrap();
            manifest.id = "streak-test".into();
            crate::config::save(&manifest).unwrap();
            // A route-less cadence must stay silent even with a default.
            crate::defaults::save_config(&crate::defaults::HomeboyConfig {
                notifications: crate::defaults::NotificationConfig {
                    default_transport: Some("streak.test".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
            let sent = || -> Vec<Value> {
                std::fs::read_to_string(&delivered)
                    .unwrap_or_default()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect()
            };
            let open_store = || {
                JobStore::open_without_reconciliation(crate::paths::observation_db().unwrap())
                    .unwrap()
                    .with_daemon_lease("cadence-test".to_string())
            };

            let mode = home.path().join("mode");
            let fail_at =
                |step: &str| format!("[ \"$(cat '{}')\" != {step} ] || exit 3", mode.display());
            let mut request = template(json!({"interval": "2m"}), &fail_at("a"), home.path());
            let mut definition = serde_json::to_value(&request.definition).unwrap();
            definition["steps"] = json!([
                {"id": "a", "exec": {"program": "sh", "args": ["-c", fail_at("a")]}},
                {"id": "b", "needs": ["a"], "exec": {"program": "sh", "args": ["-c", fail_at("b")]}}
            ]);
            request.definition = WorkflowDefinition::from_value(definition).unwrap();
            request.definition_digest = request.definition.digest();
            request.instance = request.definition.instance_id(&request.inputs, None);
            request.notification_route = routed.then(|| {
                crate::notification_route::NotificationRoute::new("streak.test", "thread").unwrap()
            });
            let base = 1_791_900_000_000;
            register(request, false, base).unwrap();

            let mut due = base;
            for slot in *slots {
                let mut row = list().unwrap().remove(0);
                if *slot == "older release" {
                    let mut body = serde_json::to_value(&row).unwrap();
                    body.as_object_mut().unwrap().remove("recorded_instance");
                    let failing = body["failing"].as_object_mut().unwrap();
                    failing.retain(|key, _| {
                        ["since_slot_ms", "instance", "reason"].contains(&key.as_str())
                    });
                    write(&open().unwrap(), &decode(&body.to_string()).unwrap()).unwrap();
                    continue;
                }
                let store = open_store();
                std::fs::write(&mode, slot).unwrap();
                // Admission refuses a request without an absolute directory.
                let cwd = std::mem::replace(&mut row.request.cwd, "relative".into());
                if *slot == "blocked" {
                    write(&open().unwrap(), &row).unwrap();
                }
                let admitted = admit_due(&store, due + 1_000).remove(0);
                assert_eq!(admitted["error"].is_string(), *slot == "blocked");
                if *slot == "blocked" {
                    let mut row = list().unwrap().remove(0);
                    row.request.cwd = cwd;
                    write(&open().unwrap(), &row).unwrap();
                } else {
                    let instance = admitted["instance"].as_str().unwrap();
                    wait_finished(&store, instance);
                    let run = crate::observation::ObservationStore::open_initialized()
                        .unwrap()
                        .get_run(instance)
                        .unwrap();
                    let claimed = vec![(instance.to_string(), run)];
                    assert!(crate::daemon::completion_notifications(claimed).is_empty());
                }
                admit_due(&store, due + 2_000);

                let before = sent().len();
                let mut row = list().unwrap().remove(0);
                assert_eq!(row.announcement, None, "delivered news is cleared");
                assert_eq!(row.failing.is_some(), *slot != "pass");
                if let Some(failure) = row.failing.clone().filter(|failure| failure.announced) {
                    if before > 0 && sent()[before - 1]["subject"]["id"] == failure.instance {
                        row.announcement = Some(CadenceAnnouncement {
                            failure,
                            recovery: None,
                        });
                        write(&open().unwrap(), &row).unwrap();
                    }
                }
                admit_due(&open_store(), due + 3_000);
                assert_eq!(sent().len(), before, "a replay sends nothing");
                assert_eq!(list().unwrap()[0].announcement, None);
                due += 2 * MINUTE;
            }

            let sent = sent();
            let fact = |payload: &Value, label: &str| {
                payload["facts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|fact| fact["label"] == label)
                    .map_or(String::new(), |fact| {
                        fact["value"].as_str().unwrap().to_string()
                    })
            };
            let announced: Vec<_> = sent
                .iter()
                .map(|payload| {
                    assert_eq!(fact(payload, "Workflow"), "tick");
                    let title = payload["title"].as_str().unwrap();
                    let shown = payload["actions"][0]["command"].as_str().unwrap();
                    if title == BLOCKED {
                        assert!(fact(payload, "Reason").contains("must be an absolute path"));
                        assert_eq!(shown, "homeboy workflow list");
                    } else {
                        let instance = payload["subject"]["id"].as_str().unwrap();
                        assert_eq!(shown, format!("homeboy runs show {instance}"));
                    }
                    if title == FAILING_A {
                        assert_eq!(fact(payload, "Failed step"), "a");
                        assert!(fact(payload, "Reason").starts_with("step `a` did not succeed"));
                    }
                    [
                        title.to_string(),
                        fact(payload, "Failed for"),
                        fact(payload, "Failed runs"),
                    ]
                })
                .collect();
            assert_eq!(announced, *expected, "{slots:?}");
        });
    }
}
