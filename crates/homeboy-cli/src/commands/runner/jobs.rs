use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use homeboy::core::api_jobs::{JobEvent, JobEventKind, JobStatus};
use homeboy::runner::runners::{self as runner, runner_job_log_snapshot};

use super::super::CmdResult;
use super::cli::RunnerJobCommand;
use super::types::{
    RunnerJobListEntry, RunnerJobListOutput, RunnerJobOutput, RunnerJobShowOutput,
    RunnerJobShowTimings,
};

pub(super) enum RunnerJobCommandOutput {
    List(Box<RunnerJobListOutput>),
    Show(Box<RunnerJobShowOutput>),
    Daemon(Box<RunnerJobOutput>),
}

pub(super) fn compact_list_command_run(
    stdout_result: homeboy::core::Result<serde_json::Value>,
    exit_code: i32,
) -> super::super::output_runtime::CommandRun {
    let output_file_result = stdout_result.clone();
    let table = stdout_result
        .as_ref()
        .map(render_compact_job_table)
        .map_err(Clone::clone);
    super::super::output_runtime::CommandRun::from_raw_stdout(
        "runner",
        table,
        exit_code,
        Some(output_file_result),
    )
}

fn render_compact_job_table(payload: &serde_json::Value) -> String {
    let live = payload
        .get("live_daemon_job_count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let text = |job: &serde_json::Value, key: &str| {
        job.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("-")
            .to_string()
    };
    let mut rows = vec![["JOB ID", "STATE", "RUN ID", "COMMAND"].map(str::to_string)];
    if let Some(jobs) = payload.get("jobs").and_then(serde_json::Value::as_array) {
        rows.extend(jobs.iter().filter_map(|job| {
            Some([
                job.get("job_id")?.as_str()?.to_string(),
                text(job, "state"),
                text(job, "run_id"),
                text(job, "command").chars().take(60).collect(),
            ])
        }));
    }
    let widths = (0..3)
        .map(|column| rows.iter().map(|row| row[column].len()).max().unwrap_or(0))
        .collect::<Vec<_>>();
    let mut output = format!("Live: {live}\n");
    for (index, row) in rows.iter().enumerate() {
        output.push_str(&format!(
            "{:<width0$}  {:<width1$}  {:<width2$}  {}\n",
            row[0],
            row[1],
            row[2],
            row[3],
            width0 = widths[0],
            width1 = widths[1],
            width2 = widths[2],
        ));
        if index == 0 {
            let command_width = rows.iter().map(|row| row[3].len()).max().unwrap_or(0);
            output.push_str(&format!(
                "{:-<width0$}  {:-<width1$}  {:-<width2$}  {:-<width3$}\n",
                "",
                "",
                "",
                "",
                width0 = widths[0],
                width1 = widths[1],
                width2 = widths[2],
                width3 = command_width,
            ));
        }
    }
    output
}

pub(super) fn job(command: RunnerJobCommand) -> CmdResult<RunnerJobCommandOutput> {
    match command {
        RunnerJobCommand::List {
            runner_id,
            active,
            queued,
            terminal,
            all,
            correlation,
            ..
        } => Ok((
            RunnerJobCommandOutput::List(Box::new(job_list(
                &runner_id,
                JobListFilter {
                    active,
                    queued,
                    terminal,
                    all,
                    correlation,
                },
            )?)),
            0,
        )),
        RunnerJobCommand::Show {
            runner_id,
            job_id,
            events,
        } => Ok((
            RunnerJobCommandOutput::Show(Box::new(job_show(&runner_id, &job_id, events)?)),
            0,
        )),
        RunnerJobCommand::Logs {
            runner_id,
            job_id,
            follow,
            poll_ms,
            cursor,
            json,
            verbose,
            compact,
            tail_kb,
        } => map_daemon_job(job_logs(
            &runner_id, &job_id, follow, poll_ms, cursor, json, verbose, compact, tail_kb,
        )),
        RunnerJobCommand::Cancel { runner_id, job_id } => {
            map_daemon_job(job_cancel(&runner_id, &job_id))
        }
    }
}

#[derive(Default)]
struct JobListFilter {
    active: bool,
    queued: bool,
    terminal: bool,
    all: bool,
    correlation: Option<String>,
}

fn job_list(runner_id: &str, filter: JobListFilter) -> homeboy::core::Result<RunnerJobListOutput> {
    let report = runner::status(runner_id)?;
    let jobs = project_job_list(
        runner_id,
        &report.active_runner_jobs,
        &report.stale_runner_jobs,
        &filter,
    );
    Ok(RunnerJobListOutput {
        variant: "job_list",
        command: "runner.job.list",
        runner_id: runner_id.to_string(),
        live_daemon_job_count: report.active_runner_jobs.len(),
        jobs,
    })
}

fn project_job_list(
    runner_id: &str,
    active: &[runner::RunnerJob],
    terminal: &[runner::RunnerJob],
    filter: &JobListFilter,
) -> Vec<RunnerJobListEntry> {
    let mut jobs: Vec<_> = active
        .iter()
        .chain(
            (filter.all || filter.terminal)
                .then_some(terminal)
                .into_iter()
                .flatten(),
        )
        .map(|job| {
            let unknown_owner = job.job_id.starts_with("unknown-daemon-owner-");
            RunnerJobListEntry {
                job_id: job.job_id.clone(),
                source: if unknown_owner {
                    "unknown_daemon_owner"
                } else {
                    "live_daemon"
                },
                daemon_source: Some(job.source.clone()),
                state: Some(job.status),
                command: Some(job.command.clone()),
                owner: job.claim.claimed_by_runner_id.clone(),
                correlation: job.durable_run_id.clone(),
                run_id: job.durable_run_id.clone().or_else(|| {
                    homeboy::core::observation::runs_service::command_run_id_label(&job.command)
                        .map(str::to_string)
                }),
                started_at_ms: job.started_at_ms,
                logs_command: (!unknown_owner).then(|| {
                    format!(
                        "homeboy runner job logs {runner_id} {} --follow",
                        job.job_id
                    )
                }),
                cancel_command: (!unknown_owner && !job.status.is_terminal())
                    .then(|| format!("homeboy runner job cancel {runner_id} {}", job.job_id)),
            }
        })
        .collect();
    jobs.retain(|job| job_matches_filter(job, filter));
    jobs.sort_by(|left, right| left.job_id.cmp(&right.job_id));
    jobs
}

fn job_matches_filter(job: &RunnerJobListEntry, filter: &JobListFilter) -> bool {
    let state_matches = (!filter.active || job.state == Some(JobStatus::Running))
        && (!filter.queued || job.state == Some(JobStatus::Queued))
        && (!filter.terminal || job.state.is_some_and(JobStatus::is_terminal));
    let correlation_matches = filter.correlation.as_ref().is_none_or(|correlation| {
        [
            Some(job.job_id.as_str()),
            job.correlation.as_deref(),
            job.command.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.contains(correlation))
    });
    state_matches && correlation_matches
}

fn map_daemon_job(result: CmdResult<RunnerJobOutput>) -> CmdResult<RunnerJobCommandOutput> {
    result.map(|(output, exit_code)| (RunnerJobCommandOutput::Daemon(Box::new(output)), exit_code))
}

fn job_show(
    runner_id: &str,
    job_id: &str,
    event_limit: usize,
) -> homeboy::core::Result<RunnerJobShowOutput> {
    reject_unknown_daemon_owner(job_id)?;
    let snapshot = match runner_job_log_snapshot(runner_id, job_id) {
        Ok(snapshot) => snapshot,
        Err(_) => {
            let session =
                runner::ensure_transport(runner_id, runner::TransportLifetime::Temporary)?;
            let result = runner::runner_job_log_snapshot_for_session(&session, job_id);
            runner::close_transport(&session);
            result?
        }
    };
    Ok(project_job_show(runner_id, job_id, snapshot, event_limit))
}

/// Project one job-log snapshot into the `runner job show` summary: identity,
/// full command, timings, exit code, and only the trailing lifecycle events.
fn project_job_show(
    runner_id: &str,
    job_id: &str,
    snapshot: homeboy::runner::RunnerJobLogSnapshot,
    event_limit: usize,
) -> RunnerJobShowOutput {
    let job = snapshot.job;
    let projection = super::log_projection::project_job_log(snapshot.events, true, Some(0), None);
    let skip = projection.events.len().saturating_sub(event_limit);
    let last_events = projection.events.into_iter().skip(skip).collect();
    let projected = job.runner_job_projection.as_ref();
    let elapsed_ms = job.started_at_ms.map(|started| {
        job.finished_at_ms
            .unwrap_or(job.updated_at_ms)
            .saturating_sub(started)
    });
    RunnerJobShowOutput {
        variant: "job_show",
        command: "runner.job.show",
        runner_id: runner_id.to_string(),
        job_id: job_id.to_string(),
        status: job.status,
        operation: job.operation.clone(),
        run_id: projected
            .and_then(|projection| projection.lifecycle.as_ref())
            .and_then(|lifecycle| lifecycle.durable_run_id.clone()),
        job_command: projected.map(|projection| projection.command.clone()),
        cwd: projected.and_then(|projection| projection.cwd.clone()),
        timings: RunnerJobShowTimings {
            created_at_ms: job.created_at_ms,
            started_at_ms: job.started_at_ms,
            finished_at_ms: job.finished_at_ms,
            updated_at_ms: job.updated_at_ms,
            elapsed_ms,
        },
        exit_code: projection.exit_code,
        stale_reason: job.stale_reason.clone(),
        event_count: job.event_count,
        last_events,
        logs_command: format!("homeboy runner job logs {runner_id} {job_id} --follow"),
        cancel_command: (!job.status.is_terminal())
            .then(|| format!("homeboy runner job cancel {runner_id} {job_id}")),
    }
}

fn job_cancel(runner_id: &str, job_id: &str) -> CmdResult<RunnerJobOutput> {
    reject_unknown_daemon_owner(job_id)?;
    const CAUSE: &str = "operator `homeboy runner job cancel`";
    let (job, events) = match runner::runner_job_cancel(runner_id, job_id, CAUSE) {
        Ok(result) => result,
        Err(_) => {
            let session =
                runner::ensure_transport(runner_id, runner::TransportLifetime::Temporary)?;
            let result = runner::runner_job_cancel_for_session(&session, job_id, CAUSE);
            runner::close_transport(&session);
            result?
        }
    };
    let next_cursor = events.iter().map(|event| event.sequence).max().unwrap_or(0);
    let runner_job = homeboy::runner::runners::RunnerJob::from_recorded_job(
        runner_id,
        "runner.job.cancel",
        &job,
    );

    Ok((
        RunnerJobOutput {
            variant: "job_cancel",
            command: "runner.job.cancel",
            runner_id: runner_id.to_string(),
            job_id: job_id.to_string(),
            follow: false,
            compact: false,
            job,
            runner_job,
            events,
            exit_code: None,
            orchestration_provenance: None,
            stdout: None,
            stderr: None,
            events_note: None,
            next_cursor,
            resume_command: None,
        },
        0,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Mirrors the runner job logs options."
)]
fn job_logs(
    runner_id: &str,
    job_id: &str,
    follow: bool,
    poll_ms: u64,
    cursor: Option<u64>,
    json: bool,
    verbose: bool,
    compact: bool,
    tail_kb: Option<usize>,
) -> CmdResult<RunnerJobOutput> {
    reject_unknown_daemon_owner(job_id)?;
    let poll_interval = Duration::from_millis(poll_ms.max(100));
    let requested_cursor = cursor.unwrap_or(0);
    let mut emitted_sequence = requested_cursor;
    let mut reconnects = 0;
    let mut recovery_session = None;
    let mut snapshot = match runner_job_log_snapshot(runner_id, job_id) {
        Ok(snapshot) => snapshot,
        Err(_) => recover_job_log_snapshot(
            runner_id,
            job_id,
            emitted_sequence,
            poll_ms,
            &mut reconnects,
            &mut recovery_session,
        )?,
    };

    let setup_step = (!verbose)
        .then(|| job_setup_step(&snapshot.job))
        .flatten()
        .map(str::to_string);
    let summarize_setup = setup_step.is_some();
    let stream_human_events = follow && !json && !compact && tail_kb.is_none() && !summarize_setup;
    if let Some(projection) = snapshot
        .job
        .runner_job_projection
        .as_ref()
        .filter(|_| verbose && !json)
    {
        eprintln!("Command: {}", projection.command);
    }
    let mut streamed = [false; 2];
    emit_new_job_events(
        &snapshot.events,
        &mut emitted_sequence,
        stream_human_events,
        &mut streamed,
    );
    let stop = Arc::new(AtomicBool::new(false));
    if follow {
        // The handler only requests a cooperative exit; it never cancels the
        // remote job. The printed cursor is sufficient to resume exactly once.
        homeboy::core::process::install_shutdown_handler(stop.clone(), "runner job log follow")?;
    }
    while follow && !runner_job_terminal(snapshot.job.status) {
        std::thread::sleep(poll_interval);
        if stop.load(Ordering::SeqCst) {
            eprintln!(
                "follow interrupted; resume with `{}`",
                resume_command(runner_id, job_id, emitted_sequence, poll_ms)
            );
            break;
        }
        let snapshot_result = match recovery_session.as_ref() {
            Some(session) => runner::runner_job_log_snapshot_for_session(session, job_id),
            None => runner_job_log_snapshot(runner_id, job_id),
        };
        snapshot = match snapshot_result {
            Ok(snapshot) => snapshot,
            Err(_error) if reconnects < MAX_RECONNECTS => recover_job_log_snapshot(
                runner_id,
                job_id,
                emitted_sequence,
                poll_ms,
                &mut reconnects,
                &mut recovery_session,
            )?,
            Err(error) => {
                if let Some(session) = recovery_session.take() {
                    runner::close_transport(&session);
                }
                return Err(follow_recovery_error(
                    runner_id,
                    job_id,
                    emitted_sequence,
                    poll_ms,
                    error,
                ));
            }
        };
        emit_new_job_events(
            &snapshot.events,
            &mut emitted_sequence,
            stream_human_events,
            &mut streamed,
        );
    }

    // Prefer the captured result at terminality. For a running job the daemon
    // serves a live tail. Older daemons can still answer with recorded events.
    let live_output = (!summarize_setup && !runner_job_terminal(snapshot.job.status))
        .then(|| {
            runner::runner_job_live_output(runner_id, job_id)
                .ok()
                .flatten()
        })
        .flatten();

    let tail_bytes = tail_kb.map(|kb| kb.saturating_mul(1024));
    let recorded_event_count = snapshot.events.len();
    // A setup summary describes the job, not just the events after a cursor.
    let events = job_events_after_cursor(
        snapshot.events,
        if summarize_setup { 0 } else { requested_cursor },
    );
    let human_events =
        (!json && !summarize_setup && !stream_human_events && !compact && tail_bytes.is_none())
            .then(|| events.clone());
    let mut projection =
        super::log_projection::project_job_log(events, compact, tail_bytes, live_output.as_ref());
    let setup_summary = setup_step
        .as_deref()
        .map(|step| summarize_setup_log(&mut snapshot.job, &mut projection, step));
    let runner_job = homeboy::runner::runners::RunnerJob::from_recorded_job(
        runner_id,
        "runner.job.logs",
        &snapshot.job,
    );
    let events_note = if summarize_setup {
        Some("internal setup job; pass --verbose for the command and events".to_string())
    } else {
        job_log_events_note(
            &snapshot.job,
            recorded_event_count,
            requested_cursor,
            json,
            projection.events.len(),
        )
    };
    if !json {
        if let Some(summary) = setup_summary {
            eprintln!("{summary}");
        } else if !stream_human_events {
            eprint!(
                "{}",
                render_human_job_events(human_events.as_deref(), &projection, verbose)
            );
        }
        let exit = projection
            .exit_code
            .map(|code| format!(" exit {code}"))
            .unwrap_or_default();
        if !summarize_setup || follow {
            eprintln!(
                "job {job_id} {}{exit} through cursor {emitted_sequence}",
                snapshot.job.status.as_str()
            );
        }
    }
    if let Some(session) = recovery_session.take() {
        runner::close_transport(&session);
    }

    Ok((
        RunnerJobOutput {
            variant: "job_logs",
            command: "runner.job.logs",
            runner_id: runner_id.to_string(),
            job_id: job_id.to_string(),
            follow,
            compact,
            job: snapshot.job,
            runner_job,
            // Human mode rendered this page already. Keep its terminal envelope
            // concise; --json retains the structured page for machine callers.
            events: job_log_payload_events(json, projection.events),
            exit_code: projection.exit_code,
            orchestration_provenance: projection.orchestration_provenance,
            // The output tail is part of every payload, except where the
            // structured event page already carries the full output.
            stdout: (!(json && projection.streams_in_events))
                .then_some(projection.stdout)
                .flatten(),
            stderr: (!(json && projection.streams_in_events))
                .then_some(projection.stderr)
                .flatten(),
            events_note,
            next_cursor: emitted_sequence,
            resume_command: Some(resume_command(runner_id, job_id, emitted_sequence, poll_ms)),
        },
        0,
    ))
}

fn job_setup_step(job: &homeboy::core::api_jobs::Job) -> Option<&str> {
    job.runner_job_projection
        .as_ref()?
        .lifecycle
        .as_ref()?
        .setup_step
        .as_deref()
}

fn summarize_setup_log(
    job: &mut homeboy::core::api_jobs::Job,
    log: &mut super::log_projection::JobLogProjection,
    step: &str,
) -> String {
    if let Some(projection) = &mut job.runner_job_projection {
        projection.command = step.to_string();
    }
    log.events.clear();
    log.stdout = None;
    log.stderr = None;
    log.orchestration_provenance = None;
    let exit = log
        .exit_code
        .map(|code| format!(" (exit {code})"))
        .unwrap_or_default();
    format!("Setup step {step}: {}{exit}", job.status.as_str())
}

const MAX_RECONNECTS: u8 = 3;

/// Replace a dropped log transport with a fresh temporary transport to the
/// job-owning daemon and read the snapshot through it. The prior temporary
/// transport is closed first; a transport whose read fails is closed before
/// the classified error is returned.
fn recover_job_log_snapshot(
    runner_id: &str,
    job_id: &str,
    emitted_sequence: u64,
    poll_ms: u64,
    reconnects: &mut u8,
    recovery_session: &mut Option<runner::RunnerSession>,
) -> homeboy::core::Result<homeboy::runner::RunnerJobLogSnapshot> {
    *reconnects += 1;
    eprintln!("runner log transport lost; reconnecting to the job-owning daemon ({reconnects}/{MAX_RECONNECTS})");
    if let Some(session) = recovery_session.take() {
        runner::close_transport(&session);
    }
    let session = runner::ensure_transport(runner_id, runner::TransportLifetime::Temporary)
        .map_err(|error| {
            follow_recovery_error(runner_id, job_id, emitted_sequence, poll_ms, error)
        })?;
    match runner::runner_job_log_snapshot_for_session(&session, job_id) {
        Ok(snapshot) => {
            *recovery_session = Some(session);
            Ok(snapshot)
        }
        Err(error) => {
            runner::close_transport(&session);
            Err(classify_follow_error(
                runner_id,
                job_id,
                emitted_sequence,
                poll_ms,
                error,
            ))
        }
    }
}

fn reject_unknown_daemon_owner(job_id: &str) -> homeboy::core::Result<()> {
    if job_id.starts_with("unknown-daemon-owner-") {
        return Err(homeboy::core::Error::validation_invalid_argument(
            "job_id",
            "the daemon counted active work but has not provided a typed job owner; logs, artifacts, and cancellation are unavailable until reconciliation",
            Some(job_id.to_string()),
            Some(vec!["homeboy runner reconcile <runner-id>".to_string()]),
        ));
    }
    Ok(())
}

fn command_output_chunk(event: &JobEvent) -> Option<(usize, &str)> {
    let data = event.data.as_ref()?;
    if event.kind != JobEventKind::Progress || data["phase"] != "command_output" {
        return None;
    }
    Some((
        usize::from(data["stderr"].as_bool().unwrap_or(false)),
        data["text"].as_str()?,
    ))
}

fn emit_new_job_events(
    events: &[JobEvent],
    emitted_sequence: &mut u64,
    render: bool,
    streamed: &mut [bool; 2],
) {
    let has_stdout = events
        .iter()
        .any(|event| event.kind == JobEventKind::Stdout);
    let has_stderr = events
        .iter()
        .any(|event| event.kind == JobEventKind::Stderr);
    for event in new_job_events(events, emitted_sequence) {
        if !render {
            continue;
        }
        if let Some((stream, text)) = command_output_chunk(event) {
            eprint!("{text}");
            streamed[stream] |= !text.is_empty();
        } else if !(event.kind == JobEventKind::Stdout && streamed[0]
            || event.kind == JobEventKind::Stderr && streamed[1])
        {
            eprintln!(
                "{}",
                format_job_event_with_streams(
                    event,
                    !has_stdout && !streamed[0],
                    !has_stderr && !streamed[1],
                )
            );
        }
    }
}

fn render_human_job_events(
    events: Option<&[JobEvent]>,
    projection: &super::log_projection::JobLogProjection,
    verbose: bool,
) -> String {
    let events = events.unwrap_or(&projection.events);
    let has_stdout = events
        .iter()
        .any(|event| event.kind == JobEventKind::Stdout);
    let has_stderr = events
        .iter()
        .any(|event| event.kind == JobEventKind::Stderr);
    let mut rendered = events
        .iter()
        .filter(|event| verbose || command_output_chunk(event).is_none())
        .map(|event| format_job_event_with_streams(event, !has_stdout, !has_stderr))
        .collect::<Vec<_>>()
        .join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    // Rendered events that carry the output already printed it in full.
    if projection.streams_in_events {
        return rendered;
    }
    for (label, stream) in [
        ("stdout", projection.stdout.as_ref()),
        ("stderr", projection.stderr.as_ref()),
    ] {
        let Some(stream) = stream else {
            continue;
        };
        if stream.truncated {
            rendered.push_str(&format!(
                "[{label} tail: {} of {} bytes]\n",
                stream.returned_bytes, stream.total_bytes
            ));
        } else {
            rendered.push_str(&format!("[{label}]\n"));
        }
        rendered.push_str(&stream.tail);
        if !stream.tail.ends_with('\n') {
            rendered.push('\n');
        }
    }
    rendered
}

/// Why the payload's event page is empty, so an empty `events` array is never
/// mistaken for a job that recorded nothing.
fn job_log_events_note(
    job: &homeboy::core::api_jobs::Job,
    recorded_event_count: usize,
    cursor: u64,
    json: bool,
    page_len: usize,
) -> Option<String> {
    if recorded_event_count == 0 {
        return Some(match job.status {
            JobStatus::Queued => "the job has not started; it has recorded no events yet".to_string(),
            JobStatus::Running => {
                "the job is running and has recorded no events yet; output appears in stdout/stderr while the daemon supervises it".to_string()
            }
            _ if job.event_count > 0 => format!(
                "the daemon recorded {} event(s) for this job but no longer retains them (event retention expired)",
                job.event_count
            ),
            _ => "the daemon holds no events for this job: they were not retained, or the job's events live on another daemon store".to_string(),
        });
    }
    if page_len == 0 && cursor > 0 {
        return Some(format!(
            "no events after cursor {cursor}; {recorded_event_count} earlier event(s) are recorded"
        ));
    }
    (!json).then(|| {
        format!(
            "{recorded_event_count} event(s) rendered to stderr; pass --json for the structured event page"
        )
    })
}

fn job_log_payload_events(json: bool, events: Vec<JobEvent>) -> Vec<JobEvent> {
    if json {
        events
    } else {
        Vec::new()
    }
}

/// Return unseen events in sequence order and advance the durable follow cursor.
/// Replayed snapshots may overlap, duplicate, or arrive out of order after a
/// tunnel recovery; sequence is the daemon's monotonic event identity.
fn new_job_events<'a>(events: &'a [JobEvent], emitted_sequence: &mut u64) -> Vec<&'a JobEvent> {
    let mut ordered = events.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|event| event.sequence);
    let mut new_events = Vec::new();
    for event in ordered {
        if event.sequence <= *emitted_sequence {
            continue;
        }
        *emitted_sequence = event.sequence;
        new_events.push(event);
    }
    new_events
}

fn job_events_after_cursor(events: Vec<JobEvent>, cursor: u64) -> Vec<JobEvent> {
    let mut cursor = cursor;
    new_job_events(&events, &mut cursor)
        .into_iter()
        .cloned()
        .collect()
}

fn resume_command(runner_id: &str, job_id: &str, cursor: u64, poll_ms: u64) -> String {
    format!("homeboy runner job logs {runner_id} {job_id} --follow --cursor {cursor} --poll-ms {poll_ms}")
}

fn follow_recovery_error(
    runner_id: &str,
    job_id: &str,
    cursor: u64,
    poll_ms: u64,
    error: homeboy::core::Error,
) -> homeboy::core::Error {
    let resume = resume_command(runner_id, job_id, cursor, poll_ms);
    homeboy::core::Error::validation_invalid_argument(
        "runner",
        format!(
            "runner log follow recovery was exhausted: {}. Resume with `{resume}`",
            error.message
        ),
        Some(runner_id.to_string()),
        None,
    )
}

fn classify_follow_error(
    runner_id: &str,
    job_id: &str,
    cursor: u64,
    poll_ms: u64,
    error: homeboy::core::Error,
) -> homeboy::core::Error {
    let message = error.message.to_ascii_lowercase();
    if message.contains("404") || message.contains("not found") {
        return homeboy::core::Error::validation_invalid_argument(
            "job_id",
            format!("runner job `{job_id}` evidence is unavailable after authoritative daemon recovery: the exact job was not retained by its job-owning daemon. No terminal status is inferred and no unrelated runner run was selected. Resume evidence is unavailable after cursor {cursor}"),
            Some(job_id.to_string()),
            Some(vec![
                "Inspect the controller record for the exact durable run before retrying: homeboy runs show <run-id>.".to_string(),
            ]),
        );
    }
    follow_recovery_error(runner_id, job_id, cursor, poll_ms, error)
}

#[cfg(test)]
pub(super) fn format_job_event(event: &JobEvent) -> String {
    format_job_event_with_streams(event, true, true)
}

fn format_job_event_with_streams(
    event: &JobEvent,
    include_result_stdout: bool,
    include_result_stderr: bool,
) -> String {
    let kind = format!("{:?}", event.kind).to_ascii_lowercase();
    let message = event.message.as_deref().unwrap_or("");
    let data = event
        .data
        .as_ref()
        .map(|data| {
            let mut data = data.clone();
            if event.kind == JobEventKind::Result {
                if let Some(data) = data.as_object_mut() {
                    data.remove("command");
                    data.remove("stdout");
                    data.remove("stderr");
                }
            }
            serde_json::to_string(&data).unwrap_or_else(|_| "null".to_string())
        })
        .unwrap_or_default();
    let mut rendered = match (message.is_empty(), data.is_empty()) {
        (true, true) => format!("#{:04} {}", event.sequence, kind),
        (false, true) => format!("#{:04} {} {}", event.sequence, kind, message),
        (true, false) => format!("#{:04} {} {}", event.sequence, kind, data),
        (false, false) => format!("#{:04} {} {} {}", event.sequence, kind, message, data),
    };
    if event.kind == JobEventKind::Result {
        for (label, include) in [
            ("stdout", include_result_stdout),
            ("stderr", include_result_stderr),
        ] {
            if let Some(text) = event
                .data
                .as_ref()
                .and_then(|data| data[label].as_str())
                .filter(|text| include && !text.is_empty())
            {
                rendered.push_str(&format!("\n[{label}]\n{text}"));
                // Leave the final line delimiter to the caller.
                if rendered.ends_with('\n') {
                    rendered.pop();
                }
            }
        }
    }
    rendered
}

fn runner_job_terminal(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Cancelled
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use homeboy::core::api_jobs::JobClaimMetadata;
    use homeboy::runner::runners::{RunnerJob, RunnerLifecycleOwner};
    use homeboy::runner::{
        runners::{RunnerSession, RunnerSessionRole, RunnerTunnelMode},
        RunnerTunnelProcessStartIdentity,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::Command;
    use uuid::Uuid;

    fn event(sequence: u64) -> JobEvent {
        JobEvent {
            sequence,
            job_id: Uuid::nil(),
            kind: JobEventKind::Progress,
            timestamp_ms: sequence,
            message: None,
            data: None,
        }
    }

    fn runner_job(job_id: &str, status: JobStatus, command: &str) -> RunnerJob {
        RunnerJob {
            runner_id: "lab".to_string(),
            job_id: job_id.to_string(),
            operation: "runner.exec".to_string(),
            status,
            command: command.to_string(),
            cwd: None,
            source: "daemon".to_string(),
            lifecycle_owner: RunnerLifecycleOwner::Controller,
            lifecycle: None,
            started_at_ms: Some(1000),
            updated_at_ms: Some(1500),
            elapsed_ms: Some(500),
            heartbeat_age_ms: Some(0),
            claim: JobClaimMetadata {
                claim_id: Some("claim-1".to_string()),
                claimed_by_runner_id: Some("operator-a".to_string()),
                claimed_at_ms: Some(1000),
                claim_expires_at_ms: None,
            },
            claim_expires_in_ms: None,
            durable_run_id: Some("run-11770".to_string()),
            stale_reason: None,
            artifact_refs: Vec::new(),
        }
    }

    #[test]
    fn job_list_projects_live_jobs_and_filters() {
        let active = vec![runner_job("job-running", JobStatus::Running, "cargo test")];
        let terminal = vec![runner_job(
            "job-finished",
            JobStatus::Succeeded,
            "cargo fmt",
        )];
        let jobs = project_job_list("lab", &active, &terminal, &JobListFilter::default());

        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].source, "live_daemon");

        let all = project_job_list(
            "lab",
            &active,
            &terminal,
            &JobListFilter {
                all: true,
                ..JobListFilter::default()
            },
        );
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].job_id, "job-finished");
        assert_eq!(all[0].state, Some(JobStatus::Succeeded));
        assert_eq!(
            all[0].logs_command.as_deref(),
            Some("homeboy runner job logs lab job-finished --follow")
        );
        assert_eq!(all[0].cancel_command, None);

        let running = project_job_list(
            "lab",
            &active,
            &terminal,
            &JobListFilter {
                active: true,
                ..JobListFilter::default()
            },
        );
        assert_eq!(
            running
                .iter()
                .map(|job| job.job_id.as_str())
                .collect::<Vec<_>>(),
            vec!["job-running"]
        );

        let correlated = project_job_list(
            "lab",
            &active,
            &terminal,
            &JobListFilter {
                all: true,
                correlation: Some("11770".to_string()),
                ..JobListFilter::default()
            },
        );
        assert_eq!(correlated.len(), 2);
        assert!(correlated.iter().all(|job| job.source == "live_daemon"));
    }

    #[test]
    fn compact_job_list_table_reports_the_live_count() {
        let table = render_compact_job_table(&serde_json::json!({
            "live_daemon_job_count": 1,
            "jobs": [{
                "job_id": "job-running",
                "state": "running",
                "command": "cargo test"
            }]
        }));

        assert!(table.starts_with("Live: 1\n"));
        assert!(table.contains("JOB ID"));
        assert!(table.contains("job-running"));
    }

    #[test]
    fn job_list_names_the_run_each_job_executes() {
        let mut cook = runner_job(
            "job-cook",
            JobStatus::Running,
            &format!(
                "homeboy agent-task run {} --run-id agent-task-f2420e50-1111",
                "x".repeat(80)
            ),
        );
        // A job without a durable correlation still names its run.
        cook.durable_run_id = None;
        let jobs = project_job_list("lab", &[cook], &[], &JobListFilter::default());
        assert_eq!(jobs[0].run_id.as_deref(), Some("agent-task-f2420e50-1111"));

        let table = render_compact_job_table(&serde_json::json!({
            "live_daemon_job_count": 1,
            "jobs": [serde_json::to_value(&jobs[0]).expect("job entry")],
        }));
        let row = table
            .lines()
            .find(|line| line.starts_with("job-cook"))
            .expect("row");
        assert!(row.contains("agent-task-f2420e50-1111"), "{table}");
        assert!(table.contains("RUN ID"));
    }

    #[test]
    fn unknown_daemon_owner_is_inspect_only() {
        let unknown = runner_job(
            "unknown-daemon-owner-lease-live-1",
            JobStatus::Running,
            "unprojected daemon child",
        );
        let jobs = project_job_list("homeboy-lab", &[unknown], &[], &JobListFilter::default());

        assert_eq!(jobs[0].source, "unknown_daemon_owner");
        assert_eq!(jobs[0].logs_command, None);
        assert_eq!(jobs[0].cancel_command, None);
        assert!(reject_unknown_daemon_owner(&jobs[0].job_id).is_err());
    }

    fn job(status: JobStatus, event_count: usize) -> homeboy::core::api_jobs::Job {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::nil(),
            "operation": "runner.exec",
            "status": status,
            "created_at_ms": 1,
            "updated_at_ms": event_count,
            "event_count": event_count,
        }))
        .expect("test job")
    }

    #[test]
    fn job_show_projects_run_id_command_timings_and_last_events() {
        let mut running: homeboy::core::api_jobs::Job = serde_json::from_value(serde_json::json!({
            "id": Uuid::nil(),
            "operation": "runner.exec",
            "status": "running",
            "created_at_ms": 100,
            "started_at_ms": 150,
            "updated_at_ms": 450,
            "event_count": 12,
            "runner_job_projection": {
                "runner_id": "lab",
                "command": "homeboy agent-task run run-7 --json",
                "cwd": "/srv/work",
                "source": "daemon",
                "kind": "agent_task",
                "lifecycle": { "durable_run_id": "cook-run-7" },
            },
        }))
        .expect("running job");
        let events = (1..=12).map(event).collect::<Vec<_>>();

        let shown = project_job_show(
            "lab",
            "job-7",
            homeboy::runner::RunnerJobLogSnapshot {
                job: running.clone(),
                events: events.clone(),
            },
            3,
        );

        assert_eq!(shown.status, JobStatus::Running);
        assert_eq!(shown.run_id.as_deref(), Some("cook-run-7"));
        assert_eq!(
            shown.job_command.as_deref(),
            Some("homeboy agent-task run run-7 --json")
        );
        assert_eq!(shown.cwd.as_deref(), Some("/srv/work"));
        assert_eq!(shown.timings.elapsed_ms, Some(300));
        assert_eq!(shown.event_count, 12);
        assert_eq!(
            shown
                .last_events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![10, 11, 12]
        );
        assert_eq!(
            shown.cancel_command.as_deref(),
            Some("homeboy runner job cancel lab job-7")
        );
        assert_eq!(
            shown.logs_command,
            "homeboy runner job logs lab job-7 --follow"
        );

        running.status = JobStatus::Succeeded;
        running.finished_at_ms = Some(400);
        let finished = project_job_show(
            "lab",
            "job-7",
            homeboy::runner::RunnerJobLogSnapshot {
                job: running,
                events,
            },
            3,
        );
        assert_eq!(finished.timings.elapsed_ms, Some(250));
        assert_eq!(finished.cancel_command, None);
    }

    fn session(url: String, tunnel_pid: Option<u32>) -> RunnerSession {
        RunnerSession {
            runner_id: "lab".to_string(),
            mode: RunnerTunnelMode::DirectSsh,
            role: RunnerSessionRole::Controller,
            server_id: Some("lab".to_string()),
            controller_id: None,
            broker_url: None,
            remote_daemon_address: Some("127.0.0.1:44000".to_string()),
            local_port: None,
            local_url: Some(url),
            tunnel_pid,
            tunnel_process_start_identity: None,
            proxy_forward: None,
            remote_daemon_pid: Some(4242),
            remote_daemon_lease_id: Some("lease-authoritative".to_string()),
            homeboy_version: "test".to_string(),
            homeboy_build_identity: Some("homeboy test+authoritative".to_string()),
            machine_id: None,
            connected_at: "2026-01-01T00:00:00Z".to_string(),
            worker_identity: None,
            worker_pid: None,
            last_seen_at: None,
        }
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut request = [0; 4096];
        let length = stream.read(&mut request).expect("read daemon request");
        String::from_utf8(request[..length].to_vec()).expect("daemon request text")
    }

    fn write_daemon_response(stream: &mut std::net::TcpStream, body: serde_json::Value) {
        let body = serde_json::json!({ "success": true, "data": { "body": body } }).to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .expect("write daemon response");
    }

    fn serve_dropped_daemon_request() -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind dropped daemon");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("dropped daemon address")
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept dropped daemon request");
            assert!(read_request(&mut stream).starts_with("GET /jobs/"));
            // A tunnel loss closes the transport before the daemon response.
        });
        (url, handle)
    }

    fn serve_authoritative_daemon(
        snapshots: Vec<(homeboy::core::api_jobs::Job, Vec<JobEvent>)>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind authoritative daemon");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("authoritative daemon address")
        );
        let handle = std::thread::spawn(move || {
            for (job, events) in snapshots {
                let (mut job_stream, _) = listener.accept().expect("accept job request");
                assert!(read_request(&mut job_stream).starts_with("GET /jobs/"));
                write_daemon_response(&mut job_stream, serde_json::json!({ "job": job }));

                let (mut event_stream, _) = listener.accept().expect("accept event request");
                assert!(read_request(&mut event_stream).starts_with("GET /jobs/"));
                write_daemon_response(&mut event_stream, serde_json::json!({ "events": events }));
            }
        });
        (url, handle)
    }

    #[test]
    fn reconnect_replay_is_exactly_once_despite_duplicate_out_of_order_events() {
        let mut cursor = 2;
        let replay = vec![event(4), event(2), event(3), event(3)];

        let emitted = new_job_events(&replay, &mut cursor);

        assert_eq!(
            emitted
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert_eq!(cursor, 4);
    }

    #[test]
    fn failed_job_human_and_json_views_each_render_child_stdout_once() {
        let blob = "unique-failure-output".repeat(200);
        let events = vec![
            JobEvent {
                data: Some(
                    serde_json::json!({"phase": "command_output", "text": "duplicate progress chunk"}),
                ),
                ..event(1)
            },
            JobEvent {
                kind: JobEventKind::Stdout,
                message: Some(blob.clone()),
                ..event(2)
            },
            JobEvent {
                kind: JobEventKind::Result,
                data: Some(serde_json::json!({
                    "exit_code": 1,
                    "stdout": blob,
                    "stderr": "terminal diagnostic\nsecond diagnostic\n"
                })),
                ..event(3)
            },
        ];
        let projection =
            super::super::log_projection::project_job_log(events.clone(), false, None, None);

        let human = render_human_job_events(Some(&events), &projection, false);
        assert_eq!(human.matches("unique-failure-output").count(), 200);
        assert!(human.contains("terminal diagnostic\nsecond diagnostic\n"));
        assert!(!human.contains("duplicate progress chunk"));

        let json = serde_json::to_string(&projection.events).expect("serialize JSON event page");
        assert_eq!(json.matches("unique-failure-output").count(), 200);
        assert!(job_log_payload_events(false, projection.events.clone()).is_empty());
        assert_eq!(
            job_log_payload_events(true, projection.events.clone()).len(),
            projection.events.len()
        );
    }

    #[test]
    fn setup_log_summary_does_not_disclose_script_from_metadata_or_events() {
        let script = "bash -lc set -eu\nln -s extension-runtime target";
        let mut job = job(JobStatus::Succeeded, 1);
        job.runner_job_projection = Some(
            serde_json::from_value(serde_json::json!({
                "runner_id": "lab", "source": "daemon", "kind": "runner.exec",
                "command": script,
                "lifecycle": { "setup_step": "extension-runtime-overlay" }
            }))
            .unwrap(),
        );
        let events = vec![JobEvent {
            kind: JobEventKind::Result,
            data: Some(
                serde_json::json!({ "command": script, "exit_code": 0, "stdout": "setup output" }),
            ),
            ..event(1)
        }];
        let mut log = super::super::log_projection::project_job_log(events, false, None, None);
        // The verbose path keeps the original command and event data.
        assert!(serde_json::to_string(&job).unwrap().contains("ln -s"));
        assert!(serde_json::to_string(&log.events)
            .unwrap()
            .contains("ln -s"));
        let step = job_setup_step(&job).unwrap().to_string();
        assert_eq!(
            summarize_setup_log(&mut job, &mut log, &step),
            "Setup step extension-runtime-overlay: succeeded (exit 0)"
        );
        assert!(!serde_json::to_string(&job).unwrap().contains("ln -s"));
        assert!(log.events.is_empty());
        assert!(log.stdout.is_none());
        assert_eq!(log.exit_code, Some(0));
    }

    #[test]
    fn empty_event_page_states_why() {
        let note = |status, event_count, recorded, cursor, json, page| {
            job_log_events_note(&job(status, event_count), recorded, cursor, json, page)
                .unwrap_or_default()
        };

        assert!(note(JobStatus::Queued, 0, 0, 0, true, 0).contains("has not started"));
        assert!(note(JobStatus::Running, 0, 0, 0, true, 0).contains("recorded no events yet"));
        assert!(note(JobStatus::Succeeded, 7, 0, 0, true, 0).contains("retention expired"));
        assert!(note(JobStatus::Succeeded, 0, 0, 0, true, 0).contains("another daemon store"));
        assert!(note(JobStatus::Succeeded, 3, 3, 3, true, 0).contains("after cursor 3"));
        assert!(note(JobStatus::Succeeded, 3, 3, 0, false, 3).contains("--json"));
        assert_eq!(
            job_log_events_note(&job(JobStatus::Succeeded, 3), 3, 0, true, 3),
            None
        );
    }

    #[test]
    fn compact_human_presentation_is_bounded_and_keeps_terminal_diagnostics() {
        let blob = "x".repeat(20_000);
        let events = vec![
            JobEvent {
                kind: JobEventKind::Stdout,
                message: Some(blob.clone()),
                ..event(1)
            },
            JobEvent {
                kind: JobEventKind::Result,
                data: Some(serde_json::json!({
                    "exit_code": 17,
                    "stdout": blob,
                    "stderr": "bounded failure cause"
                })),
                ..event(2)
            },
        ];
        let projection = super::super::log_projection::project_job_log(events, true, None, None);

        let human = render_human_job_events(None, &projection, false);

        assert!(
            human.len() < 5_000,
            "compact presentation was {} bytes",
            human.len()
        );
        assert!(human.contains("4096 of 20000 bytes"));
        assert!(human.contains("bounded failure cause"));
    }

    #[test]
    fn exhausted_recovery_preserves_the_requested_poll_interval() {
        let error = homeboy::core::Error::validation_invalid_argument(
            "runner",
            "tunnel closed",
            None,
            None,
        );

        let recovered = follow_recovery_error("lab", "job-42", 9, 250, error);

        assert!(recovered
            .message
            .contains("homeboy runner job logs lab job-42 --follow --cursor 9 --poll-ms 250"));
    }

    #[cfg(unix)]
    #[test]
    fn dropped_transport_reconnects_to_the_job_owning_daemon_without_replaying_events() {
        let (dropped_url, dropped_server) = serve_dropped_daemon_request();
        let dropped = session(dropped_url, None);
        assert!(runner::runner_job_log_snapshot_for_session(&dropped, "job-42").is_err());
        dropped_server.join().expect("dropped daemon joins");

        let (authoritative_url, authoritative_server) = serve_authoritative_daemon(vec![
            (job(JobStatus::Queued, 1), vec![event(1)]),
            (job(JobStatus::Running, 2), vec![event(1), event(2)]),
            (
                job(JobStatus::Succeeded, 3),
                vec![event(1), event(2), event(3)],
            ),
        ]);
        let mut tunnel = Command::new("sh")
            .args(["-c", "sleep 60"])
            .spawn()
            .expect("recovery tunnel process");
        let mut authoritative = session(authoritative_url, Some(tunnel.id()));
        authoritative.tunnel_process_start_identity =
            homeboy_core::process::process_start_identity(tunnel.id())
                .expect("inspect recovery tunnel")
                .map(|identity| match identity {
                    homeboy_core::process::ProcessStartIdentity::Linux { starttime_ticks } => {
                        RunnerTunnelProcessStartIdentity::Linux { starttime_ticks }
                    }
                    homeboy_core::process::ProcessStartIdentity::Macos {
                        start_seconds,
                        start_microseconds,
                    } => RunnerTunnelProcessStartIdentity::Macos {
                        start_seconds,
                        start_microseconds,
                    },
                });
        let mut cursor = 0;
        let mut rendered = Vec::new();

        for expected_status in [JobStatus::Queued, JobStatus::Running, JobStatus::Succeeded] {
            let snapshot = runner::runner_job_log_snapshot_for_session(&authoritative, "job-42")
                .expect("authoritative daemon snapshot");
            assert_eq!(snapshot.job.status, expected_status);
            rendered.extend(
                new_job_events(&snapshot.events, &mut cursor)
                    .into_iter()
                    .map(|event| event.sequence),
            );
        }

        assert_eq!(rendered, vec![1, 2, 3]);
        assert_eq!(cursor, 3);
        runner::close_transport(&authoritative);
        assert!(!tunnel.wait().expect("recovery tunnel exits").success());
        authoritative_server
            .join()
            .expect("authoritative daemon joins");
    }

    #[test]
    fn missing_job_after_recovery_reports_explicit_evidence_unavailability() {
        let error = homeboy::core::Error::validation_invalid_argument(
            "job_id",
            "daemon request returned HTTP 404",
            None,
            None,
        );
        let classified = classify_follow_error("lab", "job-42", 9, 250, error);

        assert!(classified.message.contains("evidence is unavailable"));
        assert!(classified
            .message
            .contains("No terminal status is inferred"));
        assert!(classified
            .message
            .contains("no unrelated runner run was selected"));
        assert!(!classified.message.contains("evicted"));
        assert!(classified.message.contains("cursor 9"));
    }
}
