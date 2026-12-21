use super::AgentTaskPrFinalizationOptions;
use crate::agent_task_review_dossier::{published_gate_output, AgentTaskReviewVerifiedCommand};
use homeboy_core::gate::HomeboyGateResult;
use homeboy_core::proof::{
    HomeboyProof, HomeboyProofArtifactRef, HomeboyProofEnvironmentDisposition,
    HomeboyProofEnvironmentVariable, HomeboyProofProvenance,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The reviewer admission and candidate binding are not in a normalized gate
/// result. Keep them on the gate that owns the evidence, not in another list.
#[derive(Serialize, Deserialize)]
struct ReviewBinding {
    candidate_commit: String,
    candidate_tree: String,
    // The reviewer form of the invocation; the gate keeps its argv.
    command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

fn verified_command(id: &str, evidence: &Value) -> Option<AgentTaskReviewVerifiedCommand> {
    let binding: ReviewBinding =
        serde_json::from_value(evidence.get("review_binding")?.clone()).ok()?;
    let counts = &evidence["test_counts"];
    Some(AgentTaskReviewVerifiedCommand {
        command: binding.command,
        label: binding.label,
        elapsed_ms: evidence
            .pointer("/verdict/elapsed_ms")
            .and_then(Value::as_u64)
            .map(u128::from),
        status: "succeeded".into(),
        cook_test_delta: serde_json::from_value(evidence["cook_test_delta"].clone()).ok(),
        test_execution_outcome: serde_json::from_value(evidence["test_execution_outcome"].clone())
            .ok(),
        candidate_commit: binding.candidate_commit,
        candidate_tree: binding.candidate_tree,
        evidence_ref: id.to_string(),
        output: published_gate_output(
            evidence["stdout"].as_str().unwrap_or_default(),
            evidence["stderr"].as_str().unwrap_or_default(),
        ),
        total: counts["total"].as_u64(),
        passed: counts["passed"].as_u64(),
        failed: counts["failed"].as_u64(),
        ignored: counts["ignored"].as_u64(),
    })
}

/// The stored form of a finalization report: verified commands are kept once,
/// as a binding on the proof gate they restate. Commands the proof gates cannot
/// reproduce exactly stay as recorded.
pub(crate) fn store_finalization_report(report: &mut Value) {
    if report["schema"] != super::AGENT_TASK_PR_FINALIZATION_SCHEMA {
        return;
    }
    let Ok(commands) = serde_json::from_value::<Vec<AgentTaskReviewVerifiedCommand>>(
        report["review_dossier"]["verified_commands"].clone(),
    ) else {
        return;
    };
    let names: Vec<_> = commands
        .iter()
        .map(|command| command.command.clone())
        .collect();
    if commands.is_empty() || report["verification"]["targeted_checks_run"] != json!(names) {
        return;
    }
    let Some(mut gates) = finalization_gates(report).cloned() else {
        return;
    };
    for command in &commands {
        let Some(gate) = gates
            .iter_mut()
            .find(|gate| gate["id"] == command.evidence_ref.as_str())
        else {
            return;
        };
        if !gate["evidence"].is_object() || gate["evidence"].get("review_binding").is_some() {
            return;
        }
        gate["evidence"]["review_binding"] = json!(ReviewBinding {
            command: command.command.clone(),
            candidate_commit: command.candidate_commit.clone(),
            candidate_tree: command.candidate_tree.clone(),
            label: command.label.clone(),
        });
    }
    if derived_commands(&gates) != commands {
        return;
    }
    report["proof"]["gates"] = Value::Array(gates);
    report["review_dossier"]["verified_commands"] = json!([]);
    report["verification"]["targeted_checks_run"] = json!([]);
}

fn derived_commands(gates: &[Value]) -> Vec<AgentTaskReviewVerifiedCommand> {
    gates
        .iter()
        .filter_map(|gate| verified_command(gate["id"].as_str()?, &gate["evidence"]))
        .collect()
}

/// The canonical gate evidence shared by finalization and publication.
pub(crate) fn finalization_gates(report: &Value) -> Option<&Vec<Value>> {
    report.pointer("/proof/gates")?.as_array()
}

/// Restore the historical command output fields without storing another proof
/// or gate list. Other receipt kinds do not use the finalization proof contract.
pub fn render_finalization_report(report: &mut Value) {
    if report["schema"] != super::AGENT_TASK_PR_FINALIZATION_SCHEMA {
        return;
    }
    let commands = finalization_gates(report)
        .map(|gates| derived_commands(gates.as_slice()))
        .unwrap_or_default();
    if let Some(gates) = report
        .pointer_mut("/proof/gates")
        .and_then(Value::as_array_mut)
    {
        for gate in gates {
            if let Some(evidence) = gate.get_mut("evidence").and_then(Value::as_object_mut) {
                evidence.remove("review_binding");
            }
        }
    }
    if let Some(gates) = finalization_gates(report).filter(|gates| !gates.is_empty()) {
        report["normalized_gate_results"] = Value::Array(gates.clone());
    }
    if !commands.is_empty() {
        report["verification"]["targeted_checks_run"] = json!(commands
            .iter()
            .map(|command| &command.command)
            .collect::<Vec<_>>());
        report["review_dossier"]["verified_commands"] = json!(commands);
    }
    for key in ["publication_intent", "publication_proof"] {
        if report[key].is_object() && report["proof"].is_object() {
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
