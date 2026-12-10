use super::AgentTaskPrFinalizationOptions;
use homeboy_core::gate::HomeboyGateResult;
use homeboy_core::proof::{
    HomeboyProof, HomeboyProofArtifactRef, HomeboyProofEnvironmentDisposition,
    HomeboyProofEnvironmentVariable, HomeboyProofProvenance,
};
use serde_json::Value;

/// The canonical gate evidence shared by finalization and publication.
pub(crate) fn finalization_gates(report: &Value) -> Option<&Vec<Value>> {
    report.pointer("/proof/gates")?.as_array()
}

/// Restore the historical command output fields without storing another proof
/// or gate list. Already-expanded reports and other receipt kinds are unchanged.
pub fn render_finalization_report(report: &mut Value) {
    if report["schema"] != super::AGENT_TASK_PR_FINALIZATION_SCHEMA {
        return;
    }
    if report.get("normalized_gate_results").is_none() {
        if let Some(gates) = finalization_gates(report).filter(|gates| !gates.is_empty()) {
            report["normalized_gate_results"] = Value::Array(gates.clone());
        }
    }
    for key in ["publication_intent", "publication_proof"] {
        if report[key].is_object()
            && report[key].get("proof").is_none()
            && report["proof"].is_object()
        {
            report[key]["proof"] = report["proof"].clone();
        }
    }
}

pub(super) fn build_finalization_proof(options: &AgentTaskPrFinalizationOptions) -> HomeboyProof {
    let gates = &options.normalized_gate_results;
    let provenance = HomeboyProofProvenance::homeboy_run(options.run_id.clone())
        .source_refs(options.evidence.source_refs.clone());
    let artifacts = options
        .evidence
        .artifact_refs
        .iter()
        .cloned()
        .map(HomeboyProofArtifactRef::uri);
    let environment = proof_environment_from_gates(gates);

    HomeboyProof::new(
        format!("agent-task-finalization:{}", options.run_id),
        provenance,
    )
    .gates_requiring_ci_equivalent(gates.iter().cloned())
    .artifacts(artifacts)
    .environment(environment)
}

fn proof_environment_from_gates(
    gates: &[HomeboyGateResult],
) -> Vec<HomeboyProofEnvironmentVariable> {
    let mut environment = Vec::new();
    for gate in gates {
        let Some(gate_environment) = gate.evidence.get("environment") else {
            continue;
        };
        environment.extend(proof_environment_variables(
            gate_environment.get("inherited"),
            HomeboyProofEnvironmentDisposition::Inherited,
        ));
        environment.extend(proof_environment_variables(
            gate_environment.get("sanitized"),
            HomeboyProofEnvironmentDisposition::Sanitized,
        ));
    }
    environment.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then(left.value.cmp(&right.value))
            .then(format!("{:?}", left.disposition).cmp(&format!("{:?}", right.disposition)))
    });
    environment.dedup();
    environment
}

fn proof_environment_variables(
    variables: Option<&serde_json::Value>,
    disposition: HomeboyProofEnvironmentDisposition,
) -> Vec<HomeboyProofEnvironmentVariable> {
    variables
        .and_then(|value| value.as_array())
        .into_iter()
        .flatten()
        .filter_map(|variable| {
            let name = variable.get("name")?.as_str()?;
            let value = variable.get("value")?.as_str()?;
            Some(HomeboyProofEnvironmentVariable {
                name: name.to_string(),
                value: value.to_string(),
                disposition,
            })
        })
        .collect()
}
