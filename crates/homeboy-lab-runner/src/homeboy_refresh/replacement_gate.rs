//! Whether a refresh may stop the runner's daemon to replace it now (#20228).
//!
//! Replacing a daemon must never cost in-flight work. A connected daemon is
//! restarted in place only when its current job view proves every active job
//! is re-adopted by the restarted daemon (the handoff). A service daemon this
//! controller is not connected to offers no per-job view, so it is replaced
//! only while it holds no active job. Otherwise the restart is deferred and
//! reported pending with the command that performs it later, and nothing is
//! promoted or restarted.

use homeboy_core::api_jobs::ActiveRunnerJobSummary;

/// What the refresh would restart, as observed under its promotion lease.
pub(crate) enum ReplacementTarget<'a> {
    /// The connected daemon, restarted in place on its state directory, with
    /// its active jobs when the current job view was available.
    Connected(Option<&'a [ActiveRunnerJobSummary]>),
    /// The runner host's service daemon, repointed and restarted without a
    /// connected session. Carries the daemon's own active-job count.
    UnconnectedService(std::result::Result<usize, String>),
    /// Nothing running is stopped: the service daemon already runs the selected
    /// binary, or the next start runs the promoted one.
    NoRestart,
}

/// Why the restart must wait, or `None` when it cannot interrupt work.
pub(crate) fn replacement_deferral(target: ReplacementTarget<'_>) -> Option<String> {
    match target {
        ReplacementTarget::NoRestart => None,
        ReplacementTarget::Connected(None) => Some(
            "the daemon's active jobs could not be read, so restarting it could interrupt them"
                .to_string(),
        ),
        ReplacementTarget::Connected(Some(jobs)) => {
            let unadoptable = jobs
                .iter()
                .filter(|job| !job.re_adoptable)
                .map(|job| job.job_id.as_str())
                .collect::<Vec<_>>();
            (!unadoptable.is_empty()).then(|| {
                format!(
                    "{} active job(s) would not be re-adopted by a restarted daemon: {}",
                    unadoptable.len(),
                    unadoptable.join(", ")
                )
            })
        }
        ReplacementTarget::UnconnectedService(Ok(0)) => None,
        ReplacementTarget::UnconnectedService(Ok(active_jobs)) => Some(format!(
            "the runner service daemon holds {active_jobs} active job(s); it is restarted once they finish"
        )),
        ReplacementTarget::UnconnectedService(Err(error)) => Some(format!(
            "the runner service daemon's active jobs could not be read ({error}), so restarting it could interrupt them"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jobs(jobs: serde_json::Value) -> Vec<ActiveRunnerJobSummary> {
        serde_json::from_value(jobs).unwrap()
    }

    fn job(id: &str, status: &str, re_adoptable: bool) -> serde_json::Value {
        serde_json::json!({"runner_id": "lab", "job_id": id, "operation": "runner.exec", "source": "runner-daemon", "kind": "cook", "status": status, "command": "cook", "started_at_ms": 1, "elapsed_ms": 0, "re_adoptable": re_adoptable})
    }

    #[test]
    fn a_busy_daemon_is_replaced_only_when_every_job_is_handed_off() {
        let adoptable = jobs(serde_json::json!([
            job("step", "running", true),
            job("pending", "queued", true),
        ]));
        assert_eq!(
            replacement_deferral(ReplacementTarget::Connected(Some(&adoptable))),
            None
        );

        let cook = jobs(serde_json::json!([
            job("step", "running", true),
            job("pending", "queued", true),
            job("cook-owner", "running", false),
            job("missing-request", "queued", false),
        ]));
        let reason = replacement_deferral(ReplacementTarget::Connected(Some(&cook))).unwrap();
        assert!(
            reason.contains("2 active job(s)") && reason.ends_with("cook-owner, missing-request"),
            "{reason}"
        );

        assert!(replacement_deferral(ReplacementTarget::Connected(None)).is_some());

        assert_eq!(
            replacement_deferral(ReplacementTarget::UnconnectedService(Ok(0))),
            None
        );
        let busy = replacement_deferral(ReplacementTarget::UnconnectedService(Ok(7))).unwrap();
        assert!(busy.contains("7 active job"), "{busy}");
        assert!(
            replacement_deferral(ReplacementTarget::UnconnectedService(Err("ssh".into())))
                .is_some()
        );
        assert_eq!(replacement_deferral(ReplacementTarget::NoRestart), None);
    }
}
