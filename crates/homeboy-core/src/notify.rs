//! Transport-neutral lifecycle notifications delivered by core or installed extensions.
//!
//! An event has two halves. The prose half (`title`/`body`) is the stable argv
//! contract every installed transport already implements. The structured half
//! ([`NotifyPayload`]) is what lets a consumer *act* on an event rather than
//! only display it, and it is delivered out-of-band through the transport
//! child's environment — see [`crate::notification_payload`] for why argv is
//! not extended.

use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::notification_payload::{
    NotifyEventKind, NotifyPayload, NOTIFICATION_PAYLOAD_SCHEMA, NOTIFY_KIND_ENV,
    NOTIFY_PAYLOAD_ENV, NOTIFY_PAYLOAD_SCHEMA_ENV, NOTIFY_PAYLOAD_TRUNCATED_ENV,
};
use crate::notification_route::NotificationRoute;

/// Bound on transport output homeboy will hold in memory and inspect.
const TRANSPORT_OUTPUT_INSPECTION_LIMIT: usize = 256 * 1024;
/// Bound on the transport diagnostic text folded into `NotifyOutcome::error`.
const TRANSPORT_ERROR_TAIL_CHARS: usize = 800;
/// How long one transport attempt may run before it is killed. It must stay
/// below the outbox's in-flight reclaim lease: an attempt that outlives the
/// lease is reclaimed and re-sent by another drainer while it is still live,
/// and both copies arrive once the transport unblocks.
pub(crate) const TRANSPORT_DEADLINE: Duration = Duration::from_secs(120);
/// Output beyond this is not a transport result envelope.
const TRANSPORT_CAPTURE_LIMIT: usize = 4 * 1024 * 1024;

/// Schema emitted by transports that return structured delivery results.
pub const NOTIFICATION_TRANSPORT_RESULT_SCHEMA: &str = "homeboy/notification-transport-result/v1";
/// Schema of an explicit terminal transport rejection.
pub const NOTIFICATION_TRANSPORT_REJECTION_SCHEMA: &str =
    "homeboy/notification-transport-rejection/v1";

/// A transport-neutral, non-secret reason a transport declined delivery before
/// making a delivery attempt. This is deliberately distinct from `retryable`:
/// arbitrary transport output cannot change durable outbox state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyTerminalRejection {
    pub schema: String,
    pub reason_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_field: Option<String>,
}

/// Read only the explicit, versioned pre-attempt rejection envelope.
pub fn terminal_rejection_result(
    result: Option<&serde_json::Value>,
) -> Option<NotifyTerminalRejection> {
    let result = result?.as_object()?;
    if result.get("schema")?.as_str()? != NOTIFICATION_TRANSPORT_RESULT_SCHEMA
        || result.get("status")?.as_str()? != "rejected"
        || result.get("attempts")?.as_u64()? != 0
    {
        return None;
    }
    let rejection: NotifyTerminalRejection =
        serde_json::from_value(result.get("terminal_rejection")?.clone()).ok()?;
    (rejection.schema == NOTIFICATION_TRANSPORT_REJECTION_SCHEMA
        && !rejection.reason_code.is_empty()
        && rejection.reason_code.len() <= 128
        && rejection
            .validation_code
            .as_ref()
            .is_none_or(|value| value.len() <= 128)
        && rejection
            .validation_field
            .as_ref()
            .is_none_or(|value| value.len() <= 128))
    .then_some(rejection)
}

/// A lifecycle event passed to extension transports as typed argv values.
///
/// Deserializable so [`crate::notify_outbox`] can persist an undelivered event
/// and rehydrate it in a later process. Deliberately not `deny_unknown_fields`:
/// an outbox entry written by a newer homeboy must still parse after a
/// downgrade rather than becoming an unreadable, undeliverable file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyEvent {
    pub run_id: String,
    pub status: String,
    pub title: String,
    pub body: String,
    /// Where this event sits in its subject's lifecycle. Terminal by default so
    /// producers written before lifecycle events existed keep their meaning.
    #[serde(default)]
    pub kind: NotifyEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// The machine-readable half. Absent for producers that only have prose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<NotifyPayload>,
}

impl NotifyEvent {
    pub fn run_completed(run_id: &str, status: &str) -> Self {
        Self {
            run_id: run_id.to_string(),
            status: status.to_string(),
            title: format!("homeboy run {status}"),
            body: format!("Run {run_id} finished with status {status}"),
            kind: NotifyEventKind::Completed,
            transport: None,
            route: None,
            payload: None,
        }
    }

    pub fn run_completed_with_route(
        run_id: &str,
        status: &str,
        route: Option<&NotificationRoute>,
    ) -> Self {
        Self::run_completed(run_id, status).with_route(route)
    }

    /// A lifecycle event for a subject that is not an observation run.
    ///
    /// `run_id` remains the argv field name every installed transport already
    /// reads, so a non-run subject identifies itself there rather than through
    /// a new flag. Producers should attach a payload whose subject carries the
    /// real class.
    pub fn lifecycle(kind: NotifyEventKind, subject_id: &str, status: &str) -> Self {
        Self {
            run_id: subject_id.to_string(),
            status: status.to_string(),
            title: format!("homeboy {} {status}", kind.as_str()),
            body: format!("{subject_id} is {status}"),
            kind,
            transport: None,
            route: None,
            payload: None,
        }
    }

    /// Bind an explicit destination. A `None` route without a caller-selected
    /// transport leaves the event fully route-less, so it resolves through
    /// the configured operations default instead. A caller can also select a
    /// transport that ends up with no route (no declared resolver, or an
    /// unmatched one); that selection is not "no context" and must not be
    /// silently replaced by an unrelated default, so it is read back from the
    /// resolution evidence the runtime already binds alongside the route.
    pub fn with_route(mut self, route: Option<&NotificationRoute>) -> Self {
        match route {
            Some(route) => {
                self.transport = Some(route.transport.clone());
                self.route = Some(route.route.clone());
            }
            None => {
                self.transport = crate::notification_route::current_resolution()
                    .filter(|resolution| resolution.classification != "session")
                    .and_then(|resolution| resolution.transport);
            }
        }
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Attach the structured half and derive the prose from it.
    ///
    /// Rendering the body from the payload is what keeps this change additive:
    /// an already-installed text-only transport receives the component, phase,
    /// facts, links, next actions, and attachment handles immediately, with no
    /// coordinated extension release — and the prose can never drift from the
    /// structure because there is only one source for both.
    pub fn with_payload(mut self, payload: NotifyPayload) -> Self {
        self.kind = payload.kind;
        let rendered = payload.render_body();
        if !rendered.trim().is_empty() {
            self.body = rendered;
        }
        self.payload = Some(payload);
        self
    }

    /// The frozen argv contract.
    ///
    /// Do not add flags here. An installed transport validates its own argv and
    /// rejects unknown flags, so a new flag turns every notification into an
    /// input error until every installed extension — in every repo, at every
    /// pinned version — has shipped support for it. Structured additions travel
    /// through `payload_env` instead, which an unaware transport ignores.
    fn argv(&self) -> Vec<String> {
        let mut argv = vec![
            "--run-id".to_string(),
            self.run_id.clone(),
            "--status".to_string(),
            self.status.clone(),
            "--title".to_string(),
            self.title.clone(),
            "--body".to_string(),
            self.body.clone(),
        ];
        if let Some(transport) = &self.transport {
            argv.extend(["--transport".to_string(), transport.clone()]);
        }
        if let Some(route) = &self.route {
            argv.extend(["--route".to_string(), route.clone()]);
        }
        argv
    }

    /// Environment handed to the transport child alongside the argv contract.
    ///
    /// Always carries the lifecycle kind, and the serialized payload when the
    /// producer supplied one. A transport that knows nothing about these names
    /// is unaffected: unread environment variables cost it nothing, where an
    /// unknown flag would fail it outright.
    fn payload_env(&self) -> Vec<(&'static str, String)> {
        let mut env = vec![(NOTIFY_KIND_ENV, self.kind.as_str().to_string())];
        let Some(payload) = &self.payload else {
            return env;
        };
        let Some((json, truncated)) = payload.serialize_bounded() else {
            return env;
        };
        env.push((
            NOTIFY_PAYLOAD_SCHEMA_ENV,
            NOTIFICATION_PAYLOAD_SCHEMA.to_string(),
        ));
        env.push((NOTIFY_PAYLOAD_ENV, json));
        if truncated {
            env.push((NOTIFY_PAYLOAD_TRUNCATED_ENV, "1".to_string()));
        }
        env
    }
}

/// Whether a finished run still needs a human decision.
///
/// Resolved through the owned [`crate::observation::RunStatus`] vocabulary
/// rather than a private string list, so a new status classifies itself here.
/// An unowned label is conservatively treated as needing attention: silently
/// reporting an unrecognized outcome as a clean completion is the worse error.
fn run_status_needs_attention(status: &str) -> bool {
    use crate::observation::RunStatus;
    !matches!(
        RunStatus::from_label(status),
        Some(RunStatus::Pass | RunStatus::Skipped | RunStatus::Running)
    )
}

/// The structured half of a run-completion notification, built from the run
/// record every completion site already holds.
///
/// Shared by the controller's completion notifier, `runs watch --notify`, and
/// the runner's direct delivery so all three describe a finished run the same
/// way rather than each fabricating its own sentence.
pub fn run_completed_payload(run: &crate::observation::RunRecord) -> NotifyPayload {
    let kind = if run_status_needs_attention(&run.status) {
        NotifyEventKind::NeedsAttention
    } else {
        NotifyEventKind::Completed
    };
    let mut subject =
        crate::notification_payload::NotifySubject::new(run.kind.clone(), run.id.clone());
    subject.component = run.component_id.clone();
    // What stopped a workflow chain, recorded by the instance at its terminal.
    let stop = run
        .metadata_json
        .get(crate::daemon::workflow_job::WORKFLOW_STOP_METADATA_KEY);
    let stop_fact = |field: &str| {
        stop.and_then(|stop| stop.get(field))
            .filter(|value| !value.is_null())
            .map(|value| {
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_string)
            })
    };
    let payload = NotifyPayload::new(kind, subject)
        .with_fact("Status", run.status.clone())
        .with_optional_fact("Workflow", stop_fact("workflow"))
        .with_optional_fact("Stopped as", stop_fact("status"))
        .with_optional_fact("Failed step", stop_fact("step"))
        .with_optional_fact("Attempts", stop_fact("attempts"))
        .with_optional_fact("Error", stop_fact("error"));
    with_workflow_members(payload, run)
        .with_optional_fact("Command", run.command.clone())
        .with_optional_fact("Component", run.component_id.clone())
        .with_optional_fact("Finished", run.finished_at.clone())
        .with_optional_fact("Version", run.homeboy_version.clone())
        .with_optional_fact("Commit", run.git_sha.clone())
        .with_action(
            crate::notification_payload::NotifyAction::new(
                "show run",
                format!("homeboy runs show {}", run.id),
            )
            .with_kind("show"),
        )
        .with_action(
            crate::notification_payload::NotifyAction::new(
                "show evidence",
                format!("homeboy runs evidence {}", run.id),
            )
            .with_kind("show"),
        )
        .with_action(
            crate::notification_payload::NotifyAction::new(
                "list artifacts",
                format!("homeboy runs artifacts {}", run.id),
            )
            .with_kind("artifacts"),
        )
}

/// Add the settled Cooks of a workflow `run`, each with its recovery command:
/// their instance announces for them, since they stay silent.
pub(crate) fn with_workflow_members(
    mut payload: NotifyPayload,
    run: &crate::observation::RunRecord,
) -> NotifyPayload {
    let members = run
        .metadata_json
        .get(crate::daemon::workflow_job::WORKFLOW_MEMBERS_METADATA_KEY)
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let member_line = |member: &serde_json::Value| {
        let mut line = format!(
            "{} {}",
            member["run_id"].as_str().unwrap_or("?"),
            member["outcome"].as_str().unwrap_or("unknown")
        );
        if let Some(task_url) = member["task_url"].as_str().filter(|url| !url.is_empty()) {
            line.push_str(&format!(" ({task_url})"));
        }
        if let Some(error) = member["error"].as_str() {
            line.push_str(&format!(": {error}"));
        }
        if let Some(recovery) = member["recovery"].as_str() {
            line.push_str(&format!(" (next: {recovery})"));
        }
        line
    };
    payload = payload.with_optional_fact(
        "Members",
        Some(
            members
                .iter()
                .map(member_line)
                .collect::<Vec<_>>()
                .join("; "),
        ),
    );
    for member in members {
        if let (Some(run_id), Some(recovery)) =
            (member["run_id"].as_str(), member["recovery"].as_str())
        {
            payload = payload.with_action(
                crate::notification_payload::NotifyAction::new(
                    format!("recover {run_id}"),
                    recovery,
                )
                .with_kind("repair"),
            );
        }
    }
    payload
}

/// How many run ids a stale-run summary lists before eliding the rest.
const STALE_SUMMARY_RUN_ID_LIMIT: usize = 10;

/// One notification for every run a single completion pass found reconciled
/// to `stale` (#15853).
///
/// A sweep that reaps a wave's orphaned `gate-execute`/`run-plan` records
/// moves them all to `stale` within milliseconds. Announcing each one repeats
/// its full command line and buries the attention notifications of the live
/// wave, while the operator needs only the size of the sweep, its time window,
/// the owning runs, and one place to inspect it.
///
/// The route is the first one any member run persisted: the sweep's runs
/// belong to the waves that recorded it.
pub fn stale_runs_summary(runs: &[&crate::observation::RunRecord]) -> NotifyEvent {
    let count = runs.len();
    let mut finished: Vec<&str> = runs
        .iter()
        .filter_map(|run| run.finished_at.as_deref())
        .collect();
    finished.sort_unstable();
    let mut owners: Vec<&str> = runs
        .iter()
        .filter_map(|run| run.metadata_json["parent_run_id"].as_str())
        .filter(|owner| !owner.is_empty())
        .collect();
    owners.sort_unstable();
    owners.dedup();
    let mut run_ids: Vec<&str> = runs.iter().map(|run| run.id.as_str()).collect();
    run_ids.sort_unstable();
    let elided = count.saturating_sub(STALE_SUMMARY_RUN_ID_LIMIT);
    run_ids.truncate(STALE_SUMMARY_RUN_ID_LIMIT);
    let mut listed = run_ids.join(", ");
    if elided > 0 {
        listed.push_str(&format!(" … and {elided} more"));
    }

    let subject_id = format!("stale-runs-{count}");
    let mut payload = NotifyPayload::new(
        NotifyEventKind::NeedsAttention,
        crate::notification_payload::NotifySubject::new("run", subject_id.clone()),
    )
    .with_fact("Status", "stale")
    .with_fact("Runs", count.to_string());
    if let (Some(oldest), Some(newest)) = (finished.first(), finished.last()) {
        payload = payload
            .with_fact("Oldest finished", (*oldest).to_string())
            .with_fact("Newest finished", (*newest).to_string());
    }
    if !owners.is_empty() {
        payload = payload.with_fact("Owners", owners.join(", "));
    }
    let mut inspect = "homeboy runs list --status stale".to_string();
    if let Some(oldest) = runs.iter().map(|run| run.started_at.as_str()).min() {
        inspect.push_str(&format!(" --since {oldest}"));
    }
    let payload = payload.with_fact("Run ids", listed).with_action(
        crate::notification_payload::NotifyAction::new("inspect", inspect).with_kind("show"),
    );

    let route = runs
        .iter()
        .find_map(|run| NotificationRoute::from_metadata(&run.metadata_json));
    NotifyEvent::run_completed_with_route(&subject_id, "stale", route.as_ref())
        .with_title(format!("homeboy {count} runs stale"))
        .with_payload(payload)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotifyDelivery {
    Transport {
        extension_id: String,
        transport_id: String,
        command: Vec<String>,
        exit_code: Option<i32>,
        /// Environment variable names carrying the structured payload. Recorded
        /// so the delivery record stays a complete reproduction of the child
        /// invocation now that not everything travels through argv.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        payload_env: Vec<String>,
    },
    NotConfigured,
}

#[derive(Debug, Clone, Serialize)]
pub struct NotifyOutcome {
    /// The transport confirmed the event: it exited 0 and printed a result
    /// envelope whose `status` is `delivered` (`dry_run` for a dry run).
    pub delivered: bool,
    /// The lifecycle position of the event this outcome describes.
    pub event_kind: NotifyEventKind,
    pub delivery: NotifyDelivery,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The transport's own structured result envelope, when it emitted one.
    ///
    /// Transports classify their failures, count their retries, and report
    /// truncation on stdout; homeboy keeps that envelope instead of reading
    /// only the exit code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
}

impl NotifyOutcome {
    /// The transport exited 0 without confirming the event: no result
    /// envelope, prose only, or an envelope whose status is not the expected
    /// confirmation. A silent success is not a delivery.
    pub fn unconfirmed(&self) -> bool {
        self.exited_zero_undelivered() && !self.skipped()
    }

    /// The transport exited 0 and reported `status: skipped`: it deliberately
    /// declined this event (for example progress on a host with no post
    /// destination). A skip is final and successful non-delivery — never
    /// retried, never dead-lettered, and never a confirmed delivery.
    pub fn skipped(&self) -> bool {
        self.exited_zero_undelivered()
            && self
                .result
                .as_ref()
                .is_some_and(|result| result["status"] == SKIPPED_STATUS)
    }

    /// The transport's `delivery.reason` for a skipped event.
    pub fn skip_reason(&self) -> Option<&str> {
        self.skipped()
            .then(|| self.result.as_ref()?["delivery"]["reason"].as_str())
            .flatten()
    }

    fn exited_zero_undelivered(&self) -> bool {
        !self.delivered
            && matches!(
                self.delivery,
                NotifyDelivery::Transport {
                    exit_code: Some(0),
                    ..
                }
            )
    }
}

/// The result `status` a transport prints to confirm a real delivery.
const DELIVERED_STATUS: &str = "delivered";
/// The result `status` a transport prints to confirm a dry run would deliver.
const DRY_RUN_STATUS: &str = "dry_run";
/// The result `status` a transport prints when it intentionally skips an event.
const SKIPPED_STATUS: &str = "skipped";

/// Find the unique installed declaration, shared by admission and delivery.
pub(crate) fn declared_transport<'a>(
    extensions: &'a [homeboy_extension_contract::ExtensionManifest],
    id: &str,
) -> crate::Result<(
    &'a homeboy_extension_contract::ExtensionManifest,
    &'a homeboy_extension_contract::NotificationTransportConfig,
)> {
    let transports: Vec<_> = extensions
        .iter()
        .flat_map(|extension| {
            extension
                .notification_transports
                .iter()
                .map(move |transport| (extension, transport))
        })
        .collect();
    // An exact id wins; otherwise accept the unambiguous short alias, the
    // id prefix before its first `.` (for example `sample`).
    let exact: Vec<_> = transports
        .iter()
        .filter(|(_, transport)| transport.id == id)
        .collect();
    let matches = if exact.is_empty() && !id.contains('.') {
        transports
            .iter()
            .filter(|(_, transport)| transport.id.split('.').next() == Some(id))
            .collect()
    } else {
        exact
    };
    if let [declared] = matches.as_slice() {
        return Ok(**declared);
    }
    let mut installed: Vec<_> = transports
        .iter()
        .map(|(_, transport)| transport.id.as_str())
        .collect();
    installed.sort_unstable();
    installed.dedup();
    Err(crate::Error::validation_invalid_argument("notification_transport", format!(
        "notification transport `{id}` must name exactly one installed transport id or unambiguous short alias; installed transport ids: {}", installed.join(", ")
    ), None, None))
}

/// Deliver an event through the route's transport. Route-less
/// events use only the configured operations default and otherwise do nothing.
pub fn dispatch(event: &NotifyEvent) -> NotifyOutcome {
    let outcome = run_transport(event, &[], DELIVERED_STATUS);
    warn_not_configured(event, &outcome);
    outcome
}

/// A real delivery this process could not make for lack of transport
/// configuration warns once per transport and field. A dry run does not: it
/// validates the route's form, and credentials or senders belong to whichever
/// process later delivers, such as a daemon with its own environment.
fn warn_not_configured(event: &NotifyEvent, outcome: &NotifyOutcome) {
    static WARNED: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashSet<(String, Option<String>)>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let (NotifyDelivery::NotConfigured, Some(rejection)) = (
        &outcome.delivery,
        terminal_rejection_result(outcome.result.as_ref()),
    ) else {
        return;
    };
    if rejection.reason_code != "not_configured" {
        return;
    }
    let transport_id = event.transport.as_deref().unwrap_or("default").to_string();
    if let Ok(mut warned) = WARNED.lock() {
        if warned.insert((transport_id.clone(), rejection.validation_field.clone())) {
            eprintln!(
                "Warning: notification transport `{transport_id}` is not configured ({}): {}",
                rejection
                    .validation_field
                    .as_deref()
                    .unwrap_or("configuration"),
                outcome.error.as_deref().unwrap_or("no detail")
            );
        }
    }
}

/// Ask `event`'s transport to validate it without sending, through the
/// transport's `--dry-run` flag. A transport that does not know the flag
/// rejects it as an unknown argument, so this never delivers. The outcome is
/// `delivered` only when the transport confirms with `status: dry_run`;
/// nothing is sent either way.
pub fn dry_run(event: &NotifyEvent) -> NotifyOutcome {
    run_transport(event, &["--dry-run"], DRY_RUN_STATUS)
}

fn run_transport(event: &NotifyEvent, extra_args: &[&str], confirmation: &str) -> NotifyOutcome {
    run_transport_within(event, extra_args, confirmation, TRANSPORT_DEADLINE)
}

fn run_transport_within(
    event: &NotifyEvent,
    extra_args: &[&str],
    confirmation: &str,
    deadline: Duration,
) -> NotifyOutcome {
    let config = crate::defaults::load_config().notifications;
    let transport_id = event
        .transport
        .clone()
        .or_else(|| config.default_transport.clone());
    let Some(transport_id) = transport_id else {
        return NotifyOutcome {
            delivered: false,
            event_kind: event.kind,
            delivery: NotifyDelivery::NotConfigured,
            error: None,
            result: None,
        };
    };

    if transport_id == crate::notify_session::TRANSPORT {
        return crate::notify_session::deliver(
            event,
            &config,
            confirmation == DRY_RUN_STATUS,
            deadline,
        );
    }

    let catalog = match crate::extension::catalog::load_notification_catalog() {
        Ok(catalog) => catalog,
        Err(err) => return missing_transport(event.kind, &transport_id, err.message),
    };
    let (extension, transport) = match catalog.declared_transport(&transport_id) {
        Ok(declared) => declared,
        Err(err) => return missing_transport(event.kind, &transport_id, err.message),
    };

    let extension_path = extension.extension_path.clone().unwrap_or_default();
    let mut argv: Vec<String> = transport
        .command
        .iter()
        .map(|arg| arg.replace("{extension_path}", &extension_path))
        .collect();
    argv.extend(event.argv());
    argv.extend(extra_args.iter().map(|arg| arg.to_string()));
    let program = argv.first().expect("validated transport command").clone();
    let payload_env = event.payload_env();
    let payload_env_names = payload_env
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect();

    let mut command = Command::new(&program);
    command.args(&argv[1..]);
    command.current_dir(transport_working_dir());
    for (name, value) in &config.transport_env {
        if std::env::var_os(name).is_none() {
            command.env(name, value);
        }
    }
    for (name, value) in payload_env {
        command.env(name, value);
    }

    // Capture structured delivery results, not just the exit code.
    match crate::extension::invoke::deadline_process::execute_deadline_process(
        command,
        &[],
        Instant::now() + deadline,
        Duration::from_secs(5),
        TRANSPORT_CAPTURE_LIMIT,
        "notification transport",
    ) {
        Ok(output) => {
            let output = std::process::Output {
                status: output.status,
                stdout: output.stdout,
                stderr: output.stderr,
            };
            let result = parse_transport_result(&output.stdout);
            // Only the transport's own envelope confirms the event; an exit 0
            // with no envelope or prose only is unconfirmed, not delivered.
            let delivered = output.status.success()
                && result
                    .as_ref()
                    .is_some_and(|result| result["status"] == confirmation);
            // Missing transport configuration is not an undeliverable event.
            // Keep the result/error for configuration diagnostics, but give all
            // producers the same disposition as an undeclared transport.
            let not_configured = !delivered
                && terminal_rejection_result(result.as_ref())
                    .is_some_and(|rejection| rejection.reason_code == "not_configured");
            let mut outcome = NotifyOutcome {
                delivered,
                event_kind: event.kind,
                delivery: if not_configured {
                    NotifyDelivery::NotConfigured
                } else {
                    NotifyDelivery::Transport {
                        extension_id: extension.id.clone(),
                        transport_id,
                        command: argv,
                        exit_code: output.status.code(),
                        payload_env: payload_env_names,
                    }
                },
                error: None,
                result,
            };
            // An intentional skip is a final answer, not a failure to explain.
            if !outcome.delivered && !outcome.skipped() {
                outcome.error = Some(if output.status.success() {
                    unconfirmed_message(confirmation, outcome.result.as_ref(), &output)
                } else {
                    transport_failure_message(&output)
                });
            }
            outcome
        }
        Err(err) => NotifyOutcome {
            delivered: false,
            event_kind: event.kind,
            delivery: NotifyDelivery::Transport {
                extension_id: extension.id.clone(),
                transport_id,
                command: argv,
                exit_code: None,
                payload_env: payload_env_names,
            },
            error: Some(format!(
                "failed to run notification transport `{program}`: {}",
                err.message
            )),
            result: None,
        },
    }
}

/// Parse a transport's structured result envelope. A transport that prints
/// nothing, prints prose, or prints oversized output is not an error — it just
/// contributes no structured result.
/// The directory every transport runs from. A Cook continuation or daemon can
/// outlive the worktree it started in, and a transport inheriting that deleted
/// cwd crashes before it sends (Node's `process.cwd()` throws ENOENT), so
/// transports never inherit the caller's cwd. They run from the Homeboy config
/// root that holds the notify outbox, created if needed; the system temp dir
/// is the fallback when no config root is reachable.
pub(crate) fn transport_working_dir() -> std::path::PathBuf {
    crate::paths::homeboy()
        .ok()
        .filter(|root| std::fs::create_dir_all(root).is_ok())
        .unwrap_or_else(std::env::temp_dir)
}

fn parse_transport_result(stdout: &[u8]) -> Option<serde_json::Value> {
    if stdout.is_empty() || stdout.len() > TRANSPORT_OUTPUT_INSPECTION_LIMIT {
        return None;
    }
    let text = std::str::from_utf8(stdout).ok()?.trim();
    // Transports emit one JSON line; take the last so leading log lines from a
    // chatty runtime do not defeat the parse.
    let line = text.lines().rev().find(|line| !line.trim().is_empty())?;
    serde_json::from_str::<serde_json::Value>(line.trim())
        .ok()
        .filter(serde_json::Value::is_object)
}

fn unconfirmed_message(
    confirmation: &str,
    result: Option<&serde_json::Value>,
    output: &std::process::Output,
) -> String {
    let got = match result.map(|result| result.get("status").and_then(|s| s.as_str())) {
        None => "no result envelope".to_string(),
        Some(None) => "a result envelope without a status".to_string(),
        Some(Some(status)) => format!("result status `{status}`"),
    };
    format!(
        "notification transport returned no delivery confirmation: it exited 0 with {got}, expected a result envelope with status `{confirmation}`{}",
        transport_diagnostic(output)
    )
}

fn transport_failure_message(output: &std::process::Output) -> String {
    format!(
        "notification transport exited with {}{}",
        output.status,
        transport_diagnostic(output)
    )
}

/// The tail of the transport's own stderr (else stdout), as `: <text>`.
fn transport_diagnostic(output: &std::process::Output) -> String {
    [&output.stderr, &output.stdout]
        .into_iter()
        .filter(|stream| stream.len() <= TRANSPORT_OUTPUT_INSPECTION_LIMIT)
        .filter_map(|stream| std::str::from_utf8(stream).ok())
        .map(str::trim)
        .find(|text| !text.is_empty())
        .map(|text| {
            let tail: String = text
                .chars()
                .rev()
                .take(TRANSPORT_ERROR_TAIL_CHARS)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!(": {tail}")
        })
        .unwrap_or_default()
}

fn missing_transport(
    event_kind: NotifyEventKind,
    transport_id: &str,
    detail: String,
) -> NotifyOutcome {
    NotifyOutcome {
        delivered: false,
        event_kind,
        delivery: NotifyDelivery::NotConfigured,
        error: Some(format!(
            "notification transport `{transport_id}` {detail}; install or configure an extension that declares it"
        )),
        result: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install_transport(id: &str, command: Vec<&str>) {
        let mut manifest: homeboy_extension_contract::ExtensionManifest =
            serde_json::from_value(serde_json::json!({
                "name": "Test transport",
                "version": "1.0.0",
                "notification_transports": [{
                    "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                    "id": id,
                    "command": command,
                }]
            }))
            .unwrap();
        manifest.id = "test-transport".to_string();
        crate::config::save(&manifest).unwrap();
    }

    #[test]
    fn notification_transport_resolves_unambiguous_short_alias() {
        let manifest = |ids: &[&str]| -> homeboy_extension_contract::ExtensionManifest {
            let transports: Vec<_> = ids
                .iter()
                .map(|id| serde_json::json!({
                    "schema": homeboy_extension_contract::notification_transport_config::NOTIFICATION_TRANSPORT_SCHEMA,
                    "id": id,
                    "command": ["true"],
                }))
                .collect();
            serde_json::from_value(serde_json::json!({
                "name": "Test transport",
                "version": "1.0.0",
                "notification_transports": transports,
            }))
            .unwrap()
        };
        let extensions = vec![manifest(&[
            "sample.run-completion",
            "secondary.post",
            "secondary.thread",
        ])];

        let (_, exact) = declared_transport(&extensions, "sample.run-completion").unwrap();
        assert_eq!(exact.id, "sample.run-completion");
        let (_, alias) = declared_transport(&extensions, "sample").unwrap();
        assert_eq!(alias.id, "sample.run-completion");

        for rejected in ["secondary", "unknown"] {
            let error = declared_transport(&extensions, rejected).unwrap_err();
            assert!(
                error.message.contains(
                    "installed transport ids: sample.run-completion, secondary.post, secondary.thread"
                ),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn event_argv_keeps_opaque_route_as_one_value() {
        let route = NotificationRoute::new("sample.run-completion", "thread 42; opaque").unwrap();
        let event = NotifyEvent::run_completed_with_route("run-123", "pass", Some(&route));
        assert_eq!(
            event.argv(),
            [
                "--run-id",
                "run-123",
                "--status",
                "pass",
                "--title",
                "homeboy run pass",
                "--body",
                "Run run-123 finished with status pass",
                "--transport",
                "sample.run-completion",
                "--route",
                "thread 42; opaque"
            ]
        );
    }

    #[test]
    fn route_less_event_without_operations_policy_is_not_delivered() {
        crate::test_support::with_isolated_home(|_| {
            let outcome = dispatch(&NotifyEvent::run_completed("run-123", "pass"));
            assert!(!outcome.delivered);
            assert_eq!(outcome.delivery, NotifyDelivery::NotConfigured);
            assert!(outcome.error.is_none());
        });
    }

    #[test]
    fn installed_transport_receives_typed_event_argv_with_resolved_extension_path() {
        crate::test_support::with_isolated_home(|_| {
            install_transport(
                "test.run-completion",
                vec![
                    "sh",
                    "-c",
                    "printf '{\"status\":\"delivered\"}'",
                    "{extension_path}/scripts/notify.mjs",
                ],
            );
            let route = NotificationRoute::new("test.run-completion", "route-42").unwrap();
            let outcome = dispatch(&NotifyEvent::run_completed_with_route(
                "run-123",
                "pass",
                Some(&route),
            ));
            assert!(outcome.delivered);
            let NotifyDelivery::Transport { command, .. } = outcome.delivery else {
                panic!("expected transport delivery");
            };
            assert_eq!(command[0], "sh");
            assert!(command
                .windows(2)
                .any(|pair| pair == ["--route", "route-42"]));
            // The `{extension_path}` placeholder must be replaced with the
            // installed extension directory and never delivered literally.
            assert!(
                command
                    .iter()
                    .any(|arg| arg.ends_with("/scripts/notify.mjs") && arg.starts_with('/')),
                "expected an absolute resolved script path in {command:?}"
            );
            assert!(
                !command.iter().any(|arg| arg.contains("{extension_path}")),
                "unresolved placeholder in {command:?}"
            );
        });
    }

    #[test]
    fn missing_selected_transport_reports_diagnostic() {
        crate::test_support::with_isolated_home(|_| {
            let route = NotificationRoute::new("missing.transport", "route-42").unwrap();
            let outcome = dispatch(&NotifyEvent::run_completed_with_route(
                "run-123",
                "pass",
                Some(&route),
            ));
            assert!(!outcome.delivered);
            assert!(outcome.error.unwrap().contains("missing.transport"));
        });
    }

    /// A caller-selected transport that resolved with no route (no declared
    /// resolver, or an unmatched one) is not "no context supplied": it must
    /// still receive the event, rather than being silently replaced by
    /// whatever operations default happens to be configured.
    #[test]
    fn route_less_transport_selection_is_not_overridden_by_operations_default() {
        use crate::notification_route::{with_current_resolution, NotificationRouteResolution};

        crate::test_support::with_isolated_home(|_| {
            install_transport(
                "chosen.transport",
                crate::test_support::confirming_transport_command(),
            );
            crate::defaults::save_config(&crate::defaults::HomeboyConfig {
                notifications: crate::defaults::NotificationConfig {
                    default_transport: Some("other.default".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
            let mut evidence = NotificationRouteResolution::new("route_less");
            evidence.transport = Some("chosen.transport".to_string());
            let outcome = with_current_resolution(Some(evidence), || {
                dispatch(&NotifyEvent::run_completed_with_route(
                    "run-123", "pass", None,
                ))
            });
            assert!(outcome.delivered);
            let NotifyDelivery::Transport { transport_id, .. } = outcome.delivery else {
                panic!("expected transport delivery");
            };
            assert_eq!(transport_id, "chosen.transport");
        });
    }

    #[test]
    fn route_less_event_uses_explicit_operations_default_transport() {
        crate::test_support::with_isolated_home(|_| {
            install_transport(
                "test.run-completion",
                crate::test_support::confirming_transport_command(),
            );
            crate::defaults::save_config(&crate::defaults::HomeboyConfig {
                notifications: crate::defaults::NotificationConfig {
                    default_transport: Some("test.run-completion".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
            assert!(dispatch(&NotifyEvent::run_completed("run-123", "pass")).delivered);
        });
    }

    /// Host-wide `notifications.transport_env` reaches every transport
    /// invocation, whichever process delivers, so a sender configured once on
    /// a host is not lost to a daemon spawned without it. A variable the
    /// delivering process sets itself wins, and a secret-looking key is
    /// refused at `config set`.
    #[test]
    fn host_transport_env_reaches_the_transport_and_process_env_wins() {
        crate::test_support::with_isolated_home(|home| {
            let seen = home.path().join("seen");
            install_transport(
                "env.test",
                vec![
                    "sh",
                    "-c",
                    &format!(
                        "printf '%s|%s' \"$HOMEBOY_TRANSPORT_ENV_TEST_URL\" \"$HOME\" > '{}'; printf '{{\"status\":\"delivered\"}}'",
                        seen.display()
                    ),
                ],
            );
            let config: crate::defaults::HomeboyConfig =
                serde_json::from_value(serde_json::json!({
                    "notifications": {"transport_env": {
                        "HOMEBOY_TRANSPORT_ENV_TEST_URL": "http://sender.test/send",
                        "HOME": "/config-home",
                    }}
                }))
                .unwrap();
            crate::defaults::save_config(&config).unwrap();
            let mut event = NotifyEvent::run_completed("run-123", "pass");
            event.transport = Some("env.test".to_string());
            assert!(dispatch(&event).delivered);
            let home_env = std::env::var("HOME").unwrap();
            assert_eq!(
                std::fs::read_to_string(&seen).unwrap(),
                format!("http://sender.test/send|{home_env}")
            );

            let secret = serde_json::from_value::<crate::defaults::HomeboyConfig>(
                serde_json::json!({"notifications": {"transport_env": {"HOMEBOY_SESSION_SEND_TOKEN": "x"}}}),
            )
            .unwrap_err();
            assert!(secret.to_string().contains("HOMEBOY_SESSION_SEND_TOKEN"));
            assert!(
                serde_json::from_value::<crate::defaults::HomeboyConfig>(serde_json::json!({
                    "notifications": {"transport_env": {"HOMEBOY_SESSION_SEND_TOKEN_FILE": "/t"}}
                }))
                .is_ok()
            );
        });
    }

    fn cook_payload() -> NotifyPayload {
        let mut subject =
            crate::notification_payload::NotifySubject::new("agent_task_cook", "cook-abc");
        subject.component = Some("homeboy".to_string());
        subject.attempt = Some(2);
        NotifyPayload::new(NotifyEventKind::NeedsAttention, subject)
            .with_fact("Stop reason", "gate_failed")
            .with_action(
                crate::notification_payload::NotifyAction::new(
                    "diagnose",
                    "homeboy agent-task diagnose cook-abc",
                )
                .with_kind("repair"),
            )
    }

    #[test]
    fn structured_payload_does_not_change_the_argv_contract() {
        // The whole compatibility argument rests on this: an installed
        // transport at its current version must see exactly the argv it
        // already validates, with or without a payload.
        let plain = NotifyEvent::run_completed("run-123", "pass");
        let enriched = NotifyEvent::run_completed("run-123", "pass").with_payload(cook_payload());
        let flags = |event: &NotifyEvent| {
            event
                .argv()
                .into_iter()
                .filter(|arg| arg.starts_with("--"))
                .collect::<Vec<_>>()
        };
        assert_eq!(flags(&plain), flags(&enriched));
    }

    #[test]
    fn payload_replaces_the_fabricated_body_so_text_transports_gain_detail() {
        let event = NotifyEvent::run_completed("run-123", "pass").with_payload(cook_payload());
        // The old body was derived entirely from run id and status.
        assert_ne!(event.body, "Run run-123 finished with status pass");
        assert!(event.body.contains("Component: homeboy"), "{}", event.body);
        assert!(
            event.body.contains("Stop reason: gate_failed"),
            "{}",
            event.body
        );
        assert!(
            event.body.contains("homeboy agent-task diagnose cook-abc"),
            "{}",
            event.body
        );
        // Prose is still present and still delivered through argv.
        assert!(event.argv().contains(&event.body));
        assert_eq!(event.kind, NotifyEventKind::NeedsAttention);
    }

    #[test]
    fn payload_env_carries_kind_schema_and_serialized_payload() {
        let env = NotifyEvent::run_completed("run-123", "pass").payload_env();
        assert_eq!(env, vec![(NOTIFY_KIND_ENV, "completed".to_string())]);

        let event = NotifyEvent::run_completed("run-123", "fail").with_payload(cook_payload());
        let env = event.payload_env();
        let by_name = |name: &str| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(by_name(NOTIFY_KIND_ENV).as_deref(), Some("needs_attention"));
        assert_eq!(
            by_name(NOTIFY_PAYLOAD_SCHEMA_ENV).as_deref(),
            Some(NOTIFICATION_PAYLOAD_SCHEMA)
        );
        let payload: NotifyPayload =
            serde_json::from_str(&by_name(NOTIFY_PAYLOAD_ENV).expect("payload env")).unwrap();
        assert_eq!(payload.subject.unwrap().id, "cook-abc");
        assert!(by_name(NOTIFY_PAYLOAD_TRUNCATED_ENV).is_none());
    }

    #[cfg(unix)]
    fn install_recording_transport(
        id: &str,
        home: &std::path::Path,
        stdout_line: &str,
        exit_code: i32,
    ) -> std::path::PathBuf {
        let record = home.join("notify-observed.txt");
        let script = home.join("notify-transport.sh");
        homeboy_test_support::write_executable(
            &script,
            format!(
                "#!/bin/sh\n\
                 {{\n\
                 echo \"kind=$HOMEBOY_NOTIFY_KIND\"\n\
                 echo \"schema=$HOMEBOY_NOTIFY_PAYLOAD_SCHEMA\"\n\
                 echo \"payload=$HOMEBOY_NOTIFY_PAYLOAD\"\n\
                 }} > {record}\n\
                 echo '{stdout_line}'\n\
                 exit {exit_code}\n",
                record = record.display(),
            ),
            0o755,
        )
        .unwrap();

        install_transport(id, vec![script.to_str().unwrap()]);
        record
    }

    #[cfg(unix)]
    #[test]
    fn transport_child_receives_the_payload_env_and_its_result_is_retained() {
        crate::test_support::with_isolated_home(|home| {
            let record = install_recording_transport(
                "test.run-completion",
                home.path(),
                "{\"schema\":\"test/notification-result/v1\",\"status\":\"delivered\",\"attempts\":2}",
                0,
            );
            let route = NotificationRoute::new("test.run-completion", "route-42").unwrap();
            let event = NotifyEvent::run_completed("run-123", "fail")
                .with_route(Some(&route))
                .with_payload(cook_payload());
            let outcome = dispatch(&event);
            assert!(outcome.delivered, "{:?}", outcome.error);

            let observed = std::fs::read_to_string(&record).unwrap();
            assert!(observed.contains("kind=needs_attention"), "{observed}");
            assert!(
                observed.contains(&format!("schema={NOTIFICATION_PAYLOAD_SCHEMA}")),
                "{observed}"
            );
            assert!(observed.contains("cook-abc"), "{observed}");

            let NotifyDelivery::Transport { payload_env, .. } = &outcome.delivery else {
                panic!("expected transport delivery");
            };
            assert!(payload_env.iter().any(|name| name == NOTIFY_PAYLOAD_ENV));
            assert_eq!(outcome.event_kind, NotifyEventKind::NeedsAttention);
            // The transport's structured result is retained, not discarded.
            let result = outcome.result.expect("transport result envelope");
            assert_eq!(result["status"], "delivered");
            assert_eq!(result["attempts"], 2);
        });
    }

    #[cfg(unix)]
    #[test]
    fn failed_transport_reports_its_own_diagnostic_not_just_an_exit_code() {
        crate::test_support::with_isolated_home(|home| {
            install_recording_transport(
                "test.run-completion",
                home.path(),
                "{\"schema\":\"test/notification-result/v1\",\"status\":\"failed\",\"error\":{\"kind\":\"auth_error\"}}",
                0,
            );
            let route = NotificationRoute::new("test.run-completion", "route-42").unwrap();
            let outcome = dispatch(&NotifyEvent::run_completed_with_route(
                "run-123",
                "fail",
                Some(&route),
            ));
            assert!(!outcome.delivered);
            let error = outcome.error.expect("failure diagnostic");
            assert!(error.contains("auth_error"), "{error}");
            assert_eq!(outcome.result.expect("result")["status"], "failed");
        });
    }

    /// A transport that hangs (a session sender waiting on a restarting bot)
    /// is killed at the deadline and reported undelivered, so the outbox
    /// retries it instead of a second drainer reclaiming a live attempt.
    #[cfg(unix)]
    #[test]
    fn hung_transport_is_killed_at_the_deadline() {
        crate::test_support::with_isolated_home(|_| {
            install_transport("hung.transport", vec!["sh", "-c", "sleep 30"]);
            let route = NotificationRoute::new("hung.transport", "thread:42").unwrap();
            let event = NotifyEvent::run_completed_with_route("run-1", "fail", Some(&route));
            let started = Instant::now();
            let outcome =
                run_transport_within(&event, &[], DELIVERED_STATUS, Duration::from_secs(1));
            assert!(started.elapsed() < Duration::from_secs(10));
            assert!(!outcome.delivered);
            assert!(outcome.error.unwrap().contains("timed out"));
            assert!(matches!(outcome.delivery, NotifyDelivery::Transport { .. }));
        });
    }

    /// #19751: a transport whose entry point never ran exited 0 with empty
    /// stdout and was recorded as delivered, and admission accepted its route.
    /// A silent exit 0 confirms nothing: it is not a delivery, it is queued
    /// for retry like any other unconfirmed transport outcome, and an
    /// explicit route on it is refused at admission and in `--preview`.
    #[cfg(unix)]
    #[test]
    fn silent_exit_zero_transport_is_not_delivered_and_its_route_is_refused() {
        crate::test_support::with_isolated_home(|_| {
            install_transport("silent.transport", vec!["sh", "-c", "exit 0"]);
            let route = NotificationRoute::new("silent.transport", "thread:42").unwrap();
            let event = NotifyEvent::run_completed_with_route("run-123", "pass", Some(&route));

            let dispatched = crate::notify_outbox::dispatch_with_outbox(&event, None);
            let outcome = dispatched.outcome;
            assert!(!outcome.delivered);
            assert!(outcome.unconfirmed());
            assert!(outcome.result.is_none());
            let error = outcome.error.expect("unconfirmed diagnostic");
            assert!(
                error.contains("returned no delivery confirmation"),
                "{error}"
            );
            assert!(matches!(
                dispatched.disposition,
                crate::notify_outbox::NotifyOutboxDisposition::Queued { .. }
            ));

            let refused =
                crate::notification_route_resolver::resolve_from_cli_or_env_with_evidence(
                    Some("silent.transport"),
                    Some("thread:42"),
                )
                .unwrap_err();
            assert!(
                refused.message.contains("did not validate this route")
                    && refused
                        .message
                        .contains("returned no delivery confirmation"),
                "{}",
                refused.message
            );
        });
    }

    /// #20318: a Cook continuation outlived its worktree, so the transport
    /// inherited a deleted cwd, crashed at startup, and every retry failed the
    /// same way. Transports run from the config root instead.
    #[cfg(unix)]
    #[test]
    fn transport_runs_from_the_config_root_when_the_caller_cwd_was_deleted() {
        crate::test_support::with_isolated_home(|home| {
            install_transport(
                "cwd.transport",
                vec![
                    "sh",
                    "-c",
                    "cd . && printf '{\"status\":\"delivered\",\"cwd\":\"%s\"}' \"$(pwd -P)\"",
                ],
            );
            let route = NotificationRoute::new("cwd.transport", "thread:42").unwrap();
            let event = NotifyEvent::run_completed_with_route("run-1", "fail", Some(&route));

            let deleted = home.path().join("deleted-worktree");
            std::fs::create_dir_all(&deleted).unwrap();
            let prior = std::env::current_dir().unwrap();
            std::env::set_current_dir(&deleted).unwrap();
            std::fs::remove_dir(&deleted).unwrap();
            let outcome = dispatch(&event);
            std::env::set_current_dir(prior).unwrap();

            assert!(outcome.delivered, "{:?}", outcome.error);
            let config_root = crate::paths::homeboy().unwrap().canonicalize().unwrap();
            assert_eq!(
                outcome.result.expect("transport result")["cwd"],
                config_root.to_string_lossy().as_ref()
            );
        });
    }

    #[test]
    fn non_json_transport_output_is_not_reported_as_a_structured_result() {
        assert!(parse_transport_result(b"").is_none());
        assert!(parse_transport_result(b"delivered\n").is_none());
        // A bare JSON scalar is not a result envelope.
        assert!(parse_transport_result(b"42\n").is_none());
        assert!(parse_transport_result(b"warm-up log line\n{\"status\":\"ok\"}\n").is_some());
    }
}
