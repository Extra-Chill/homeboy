//! Cook usage grouped by recorded attempt identity and phase vocabulary.
use std::collections::BTreeMap;

use homeboy_engine_primitives::phase_timing::{PhaseSpan, PhaseStatus};
use serde::Serialize;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BucketUsage {
    pub bucket: &'static str,
    pub cpu_seconds: f64,
    pub homeboy_cpu_seconds: f64,
    /// Total minus Homeboy CPU, only when usage was recorded.
    pub child_cpu_seconds: Option<f64>,
    /// Elapsed time this bucket owned: overlapping spans count once, and time
    /// two buckets share is attributed by [`SpanClass`] precedence, so the
    /// buckets of one attempt never sum past its wall time.
    pub wall_ms: f64,
    pub estimated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AttemptUsage {
    /// `None` means the spans did not carry an attempt identity.
    pub attempt_id: Option<String>,
    pub buckets: Vec<BucketUsage>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CookUsage {
    pub run_id: String,
    pub attempts: Vec<AttemptUsage>,
}

/// The Cook usage buckets, in report order.
pub const USAGE_BUCKETS: [&str; 5] = ["setup", "agent", "verify", "finalize", "other"];

/// Which usage bucket a span belongs to, and how strongly it claims elapsed
/// time it shares with other spans. Ordering is precedence: when spans
/// overlap, the smallest class owns the shared time, so specific work wins
/// over the waits that enclose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SpanClass {
    precedence: u8,
    /// Index into [`USAGE_BUCKETS`].
    pub bucket: usize,
}

/// Classify a recorded span id. Lab observation, runner-job waits and the
/// detached remote run window enclose the remote agent run, so they are agent time, not setup, and only own what
/// no more specific span claims (#19671).
pub fn span_class(id: &str) -> SpanClass {
    let is = |name: &str| id == name || id.starts_with(&format!("{name}."));
    let (precedence, bucket) = if id.starts_with("gate.") {
        (0, 2)
    } else if id.starts_with("publish.") || id.starts_with("terminal.") {
        (1, 3)
    } else if id.starts_with("provider.") {
        (2, 1)
    } else if is("stage.lab.observe")
        || is("stage.lab.wait_for_runner_job")
        || is("stage.lab.remote_run")
        || id == "cook.execution"
    {
        (4, 1)
    } else if id.starts_with("stage.") || id.starts_with("admit.") || id == "schedule" {
        (3, 0)
    } else {
        (5, 4)
    };
    SpanClass { precedence, bucket }
}

/// Elapsed milliseconds each key owned across `spans`. Overlapping spans
/// with one key count once; time spans with different keys share goes to the
/// smallest key. Skipped spans own nothing, and a span whose start cannot be
/// parsed contributes its duration without overlap information.
pub fn exclusive_wall_ms<'a, K: Ord + Copy>(
    spans: &'a [PhaseSpan],
    key: impl Fn(&'a PhaseSpan) -> K,
) -> BTreeMap<K, f64> {
    let mut owned = BTreeMap::new();
    let mut events = Vec::new();
    for span in spans
        .iter()
        .filter(|span| span.status != PhaseStatus::Skipped)
    {
        let duration = span_wall_ms(span);
        if duration <= 0.0 {
            continue;
        }
        let key = key(span);
        match chrono::DateTime::parse_from_rfc3339(&span.started_at) {
            Ok(start) => {
                let start = start.timestamp_micros() as f64 / 1_000.0;
                events.push((start, true, key));
                events.push((start + duration, false, key));
            }
            Err(_) => *owned.entry(key).or_insert(0.0) += duration,
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut active = BTreeMap::<K, usize>::new();
    let mut previous = None;
    for (at, opens, key) in events {
        if let (Some(previous), Some((&owner, _))) = (previous, active.first_key_value()) {
            *owned.entry(owner).or_insert(0.0) += at - previous;
        }
        previous = Some(at);
        if opens {
            *active.entry(key).or_insert(0) += 1;
        } else if let Some(count) = active.get_mut(&key) {
            *count -= 1;
            if *count == 0 {
                active.remove(&key);
            }
        }
    }
    owned
}

fn span_wall_ms(span: &PhaseSpan) -> f64 {
    span.duration_ms.unwrap_or_else(|| {
        span.usage
            .as_ref()
            .map_or(0.0, |usage| usage.wall_ms as f64)
    })
}

/// Partition all non-skipped spans without inventing attempt identities or
/// measurements. Every span belongs to exactly one bucket. CPU totals are
/// inclusive span sums; wall time is elapsed time per [`exclusive_wall_ms`].
pub fn usage_buckets(spans: &[PhaseSpan]) -> Vec<AttemptUsage> {
    let mut attempts = BTreeMap::<Option<String>, Vec<PhaseSpan>>::new();
    for span in spans
        .iter()
        .filter(|span| span.status != PhaseStatus::Skipped)
    {
        attempts
            .entry(span.attempt_id.clone())
            .or_default()
            .push(span.clone());
    }
    attempts
        .into_iter()
        .map(|(attempt_id, spans)| {
            let mut buckets = USAGE_BUCKETS.map(|bucket| BucketUsage {
                bucket,
                ..Default::default()
            });
            for span in &spans {
                let bucket = &mut buckets[span_class(&span.id).bucket];
                if let Some(usage) = &span.usage {
                    bucket.cpu_seconds += usage.cpu_usage_usec as f64 / 1_000_000.0;
                    bucket.homeboy_cpu_seconds += usage.homeboy_cpu_usec as f64 / 1_000_000.0;
                    *bucket.child_cpu_seconds.get_or_insert(0.0) +=
                        usage.cpu_usage_usec.saturating_sub(usage.homeboy_cpu_usec) as f64
                            / 1_000_000.0;
                    bucket.estimated |= usage.estimated;
                }
            }
            for (class, ms) in exclusive_wall_ms(&spans, |span| span_class(&span.id)) {
                buckets[class.bucket].wall_ms += ms;
            }
            AttemptUsage {
                attempt_id,
                buckets: buckets.into(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn span(id: &str, attempt: Option<&str>, start_ms: u64, duration_ms: f64) -> PhaseSpan {
        let started_at =
            chrono::DateTime::from_timestamp_millis(1_795_000_000_000 + start_ms as i64)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        serde_json::from_value(json!({
            "id": id, "attempt_id": attempt, "status": "failed",
            "started_at": started_at, "duration_ms": duration_ms,
            "usage": {"cpu_usage_usec": 10, "cpu_user_usec": 8,
                "cpu_system_usec": 2, "homeboy_cpu_usec": 4,
                "wall_ms": 2, "source": "rusage", "estimated": true}
        }))
        .unwrap()
    }

    #[test]
    fn partitions_spans_by_bucket_and_recorded_attempt() {
        let cases = [
            ("stage.workspace", 0),
            ("admit.policy", 0),
            ("schedule", 0),
            ("provider.command", 1),
            ("provider.poll", 1),
            ("cook.execution", 1),
            ("stage.lab.observe", 1),
            ("stage.lab.wait_for_runner_job", 1),
            ("gate.test", 2),
            ("publish.result", 3),
            ("terminal.decision", 3),
            ("unknown", 4),
            ("stagecoach", 4),
            ("gate", 4),
        ];
        let mut spans = Vec::new();
        for attempt in [None, Some("attempt-1"), Some("attempt-2")] {
            // Sequential, non-overlapping spans: wall time is their sum.
            for (index, (id, _)) in cases.iter().enumerate() {
                spans.push(span(id, attempt, index as u64 * 10, 2.5));
            }
        }
        let result = usage_buckets(&spans);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].attempt_id, None);
        assert_eq!(result[1].attempt_id.as_deref(), Some("attempt-1"));
        for attempt in result {
            for (index, bucket) in attempt.buckets.iter().enumerate() {
                let count = cases.iter().filter(|(_, bucket)| *bucket == index).count() as f64;
                assert!((bucket.cpu_seconds - count * 0.000010).abs() < 1e-12);
                assert!((bucket.homeboy_cpu_seconds - count * 0.000004).abs() < 1e-12);
                assert!((bucket.child_cpu_seconds.unwrap() - count * 0.000006).abs() < 1e-12);
                assert_eq!(bucket.wall_ms, count * 2.5);
                assert!(bucket.estimated);
            }
            assert_eq!(attempt.buckets.iter().map(|b| b.wall_ms).sum::<f64>(), 35.0);
        }
        let unmeasured: PhaseSpan = serde_json::from_value(json!({
            "id": "gate.test", "status": "ok", "started_at": "2026-11-19T00:00:00Z",
            "duration_ms": 7.0
        }))
        .unwrap();
        let mut skipped = unmeasured.clone();
        skipped.status = PhaseStatus::Skipped;
        let rows = usage_buckets(&[unmeasured, skipped]);
        assert_eq!(rows[0].buckets[2].wall_ms, 7.0);
        assert_eq!(rows[0].buckets[2].child_cpu_seconds, None);
        assert!(usage_buckets(&[]).is_empty());
    }

    #[test]
    fn enclosing_lab_waits_are_agent_time_and_buckets_respect_wall_time() {
        const MIN: f64 = 60_000.0;
        let min = |m: u64| m * 60_000;
        // (case, spans as (id, start minute, minutes), wall minutes,
        //  expected [setup, agent, verify, finalize, other] minutes)
        type Case = (&'static str, Vec<(&'static str, u64, u64)>, u64, [f64; 5]);
        let cases: [Case; 4] = [
            (
                // #19671: two concurrent 60 m Lab waits enclose the remote
                // agent run; setup is only the real staging before them.
                "concurrent lab waits around the agent run",
                vec![
                    ("stage.workspace", 0, 10),
                    ("stage.lab.materializing", 10, 20),
                    ("stage.lab.observe", 30, 60),
                    ("stage.lab.wait_for_runner_job", 30, 60),
                    ("provider.command", 35, 30),
                    ("publish.aggregate", 90, 5),
                ],
                95,
                [30.0, 60.0, 0.0, 5.0, 0.0],
            ),
            (
                "nested lab spans inside an observe window",
                vec![
                    ("stage.lab.observe", 0, 60),
                    ("stage.lab.observe.runner.execute", 5, 50),
                    ("stage.lab.hydrate", 5, 10),
                    ("provider.command", 15, 30),
                    ("gate.test", 45, 10),
                ],
                60,
                [10.0, 40.0, 10.0, 0.0, 0.0],
            ),
            (
                "overlapping setup spans count once",
                vec![
                    ("stage.lab.preflight", 0, 20),
                    ("stage.baseline_gate_admission", 10, 20),
                    ("admit.runner.wait", 5, 5),
                    ("provider.command", 30, 10),
                ],
                40,
                [30.0, 10.0, 0.0, 0.0, 0.0],
            ),
            (
                "an enclosing span keeps only what nothing else claims",
                vec![
                    ("promote", 0, 20),
                    ("gate.test", 0, 15),
                    ("cook.execution", 0, 30),
                ],
                30,
                [0.0, 15.0, 15.0, 0.0, 0.0],
            ),
        ];
        for (case, spans, wall, expected) in cases {
            let spans: Vec<PhaseSpan> = spans
                .iter()
                .map(|(id, start, minutes)| span(id, None, min(*start), min(*minutes) as f64))
                .collect();
            let attempts = usage_buckets(&spans);
            assert_eq!(attempts.len(), 1, "{case}");
            let minutes: Vec<f64> = attempts[0]
                .buckets
                .iter()
                .map(|bucket| bucket.wall_ms / MIN)
                .collect();
            assert_eq!(minutes, expected, "{case}");
            assert!(minutes.iter().sum::<f64>() <= wall as f64, "{case}");
        }
    }
}
