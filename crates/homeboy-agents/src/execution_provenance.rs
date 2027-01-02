use crate::agent_task_lifecycle::AgentTaskRunRecord;

/// Homeboy-owned dispatch identity. Missing model receipts are valid provenance.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExecutionProvenance {
    pub tool: String,
    pub route: String,
    pub served_models: Vec<String>,
}

/// Tool and route come from the provider runtime Homeboy dispatched; served
/// models are the runtime's `responseModel` receipt recorded on the run.
pub fn execution_provenance(record: &AgentTaskRunRecord) -> ExecutionProvenance {
    let Some(runtime) = record.provider_runtime().pop() else {
        return ExecutionProvenance::default();
    };
    ExecutionProvenance {
        tool: runtime.backend.clone(),
        route: runtime.metadata["route"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        served_models: record.served_models.clone(),
    }
}

impl ExecutionProvenance {
    pub(crate) fn runtime(&self) -> &str {
        if self.tool.eq_ignore_ascii_case("pi") {
            "Pi"
        } else {
            &self.tool
        }
    }

    pub(crate) fn model_disclosure(&self) -> String {
        match (self.served_models.is_empty(), self.route.is_empty()) {
            (false, false) => format!("{} (route {})", self.served_models.join(", "), self.route),
            (false, true) => self.served_models.join(", "),
            (true, false) => format!("route {}", self.route),
            (true, true) if self.tool.is_empty() => {
                "operator-finalized; no Homeboy provider execution".into()
            }
            (true, true) => "not recorded".into(),
        }
    }
}
