//! Trace span post-processing over shared observation timeline primitives.

use super::parsing::{TraceResults, TraceSpanDefinition};
use homeboy_core::observation::timeline;

pub type TracePhaseMilestone = timeline::ObservationPhaseMilestone;
pub use timeline::parse_phase_milestone;
pub use timeline::parse_span_definition;
pub use timeline::phase_span_definitions;

pub(crate) fn apply_span_definitions(
    results: &mut TraceResults,
    cli_definitions: &[TraceSpanDefinition],
) {
    let definitions = timeline::merge_span_definitions(&results.span_definitions, cli_definitions);
    if definitions.is_empty() {
        return;
    }
    results.span_definitions = definitions.clone();
    let reporting_timeline = timeline::reporting_timeline(&results.timeline);
    results.span_results = timeline::summarize_spans(&reporting_timeline, &definitions);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension::trace::parsing::{TraceAssertion, TraceEvent, TraceStatus};

    fn event(t_ms: u64, source: &str, event: &str) -> TraceEvent {
        TraceEvent {
            t_ms,
            source: source.to_string(),
            event: event.to_string(),
            data: Default::default(),
        }
    }

    #[test]
    fn test_apply_span_definitions() {
        let mut results = TraceResults {
            component_id: "component".to_string(),
            scenario_id: "scenario".to_string(),
            status: TraceStatus::Pass,
            summary: None,
            failure: None,
            rig: None,
            evidence: None,
            timeline: vec![event(10, "runner", "start"), event(35, "runner", "done")],
            span_definitions: Vec::new(),
            span_results: Vec::new(),
            assertions: Vec::<TraceAssertion>::new(),
            temporal_assertions: Vec::new(),
            artifacts: Vec::new(),
            metrics: Default::default(),
            toolchain: None,
            components: None,
            dependencies: Vec::new(),
            preview: None,
        };

        apply_span_definitions(
            &mut results,
            &[TraceSpanDefinition {
                id: "total".to_string(),
                from: "runner.start".to_string(),
                to: "runner.done".to_string(),
            }],
        );

        assert_eq!(results.span_definitions.len(), 1);
        assert_eq!(results.span_results.len(), 1);
        assert_eq!(results.span_results[0].duration_ms, Some(25));
    }
}
