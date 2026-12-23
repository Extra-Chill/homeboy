//! Canonical read-only Runner API service.

use homeboy_core::{error::ErrorCode, Result};
use homeboy_runner_contract::{
    RunnerApiCapabilitiesRequest, RunnerApiCapabilitiesResponse, RunnerApiListRequest,
    RunnerApiListResponse, RunnerApiOperationFailure, RunnerApiOperationFailureCode,
    RunnerApiReadinessRequest, RunnerApiReadinessResponse, RunnerApiVersion, RunnerCapabilities,
    RunnerDescriptor, RunnerKind, RunnerReadiness, RUNNER_API_CAPABILITIES_REQUEST_SCHEMA,
    RUNNER_API_CAPABILITIES_RESPONSE_SCHEMA, RUNNER_API_LIST_REQUEST_SCHEMA,
    RUNNER_API_LIST_RESPONSE_SCHEMA, RUNNER_API_READINESS_REQUEST_SCHEMA,
    RUNNER_API_READINESS_RESPONSE_SCHEMA, RUNNER_API_V1, RUNNER_CAPABILITIES_SCHEMA,
    RUNNER_DESCRIPTOR_SCHEMA, RUNNER_READINESS_SCHEMA,
};

use crate::{Runner, RunnerAdmissionSnapshot};

pub struct RunnerDiscoveryService;

impl RunnerDiscoveryService {
    pub fn list() -> Result<Vec<RunnerDescriptor>> {
        crate::list().map(|runners| runners.iter().map(descriptor).collect())
    }

    pub fn environment(runner_id: &str) -> Result<homeboy_runner_contract::RunnerEnvironment> {
        let runner = crate::load(runner_id)?;
        let mut environment = if runner.kind == RunnerKind::Local {
            homeboy_core::daemon::observed_runner_environment()?
        } else {
            crate::connection::observed_environment(runner_id)?
        };
        environment.execution_kind = runner.settings.execution_kind;
        Ok(environment)
    }

    pub fn readiness(runner_id: &str) -> Result<RunnerReadiness> {
        let runner = crate::load(runner_id)?;
        if runner.kind == RunnerKind::Local {
            return Ok(RunnerReadiness {
                schema: RUNNER_READINESS_SCHEMA.to_string(),
                runner_id: runner.id,
                connected: true,
                accepting_jobs: true,
                active_job_count: None,
                capacity: runner.settings.concurrency_limit,
                reasons: Vec::new(),
            });
        }
        // Capabilities are served by their own Runner API endpoint.
        let policy = crate::RunnerAdmissionPolicy {
            capacity: runner.settings.concurrency_limit,
            capabilities_ready: true,
            exact_version: crate::lab::offload::metadata::require_exact_runner_version(
                &runner.settings,
            ),
        };
        Ok(readiness(
            &runner,
            crate::runner_admission_snapshot(
                runner_id,
                None,
                crate::RunnerAdmissionReadiness::Policy(policy),
            )?,
        ))
    }

    pub fn capabilities(runner_id: &str) -> Result<RunnerCapabilities> {
        let inventory = crate::runner_capability_inventory(runner_id)?;
        Ok(RunnerCapabilities {
            schema: RUNNER_CAPABILITIES_SCHEMA.to_string(),
            runner_id: runner_id.to_string(),
            runtime_ids: inventory.runtime_ids,
            capabilities: inventory.capabilities,
        })
    }

    pub fn list_api(request: &RunnerApiListRequest) -> Result<RunnerApiListResponse> {
        if let Some(failure) = validate_operation_request(
            &request.schema,
            RUNNER_API_LIST_REQUEST_SCHEMA,
            request.api_version,
        ) {
            return Ok(list_failure(failure));
        }

        Ok(RunnerApiListResponse {
            schema: RUNNER_API_LIST_RESPONSE_SCHEMA.to_string(),
            api_version: RUNNER_API_V1,
            descriptors: Self::list()?,
            failure: None,
        })
    }

    pub fn capabilities_api(
        request: &RunnerApiCapabilitiesRequest,
    ) -> Result<RunnerApiCapabilitiesResponse> {
        if let Some(failure) = validate_operation_request(
            &request.schema,
            RUNNER_API_CAPABILITIES_REQUEST_SCHEMA,
            request.api_version,
        ) {
            return Ok(capabilities_failure(request, failure));
        }

        match Self::capabilities(&request.runner_id) {
            Ok(capabilities) => Ok(RunnerApiCapabilitiesResponse {
                schema: RUNNER_API_CAPABILITIES_RESPONSE_SCHEMA.to_string(),
                api_version: RUNNER_API_V1,
                runner_id: request.runner_id.clone(),
                capabilities: Some(capabilities),
                failure: None,
            }),
            Err(error) if error.code == ErrorCode::RunnerNotFound => Ok(capabilities_failure(
                request,
                operation_failure(RunnerApiOperationFailureCode::RunnerNotFound, error.message),
            )),
            Err(error) => Err(error),
        }
    }

    pub fn readiness_api(
        request: &RunnerApiReadinessRequest,
    ) -> Result<RunnerApiReadinessResponse> {
        if let Some(failure) = validate_operation_request(
            &request.schema,
            RUNNER_API_READINESS_REQUEST_SCHEMA,
            request.api_version,
        ) {
            return Ok(readiness_failure(request, failure));
        }

        match Self::readiness(&request.runner_id) {
            Ok(readiness) => Ok(RunnerApiReadinessResponse {
                schema: RUNNER_API_READINESS_RESPONSE_SCHEMA.to_string(),
                api_version: RUNNER_API_V1,
                runner_id: request.runner_id.clone(),
                readiness: Some(readiness),
                failure: None,
            }),
            Err(error) if error.code == ErrorCode::RunnerNotFound => Ok(readiness_failure(
                request,
                operation_failure(RunnerApiOperationFailureCode::RunnerNotFound, error.message),
            )),
            Err(error) => Err(error),
        }
    }
}

fn validate_operation_request(
    actual_schema: &str,
    expected_schema: &str,
    api_version: RunnerApiVersion,
) -> Option<RunnerApiOperationFailure> {
    if actual_schema != expected_schema {
        return Some(operation_failure(
            RunnerApiOperationFailureCode::InvalidRequestSchema,
            format!("Unsupported request schema '{actual_schema}'; expected '{expected_schema}'"),
        ));
    }
    (api_version != RUNNER_API_V1).then(|| {
        operation_failure(
            RunnerApiOperationFailureCode::UnsupportedApiVersion,
            format!(
                "Runner API major {} is not supported; Homeboy supports major {}",
                api_version.major, RUNNER_API_V1.major
            ),
        )
    })
}

fn list_failure(failure: RunnerApiOperationFailure) -> RunnerApiListResponse {
    RunnerApiListResponse {
        schema: RUNNER_API_LIST_RESPONSE_SCHEMA.to_string(),
        api_version: RUNNER_API_V1,
        descriptors: Vec::new(),
        failure: Some(failure),
    }
}

fn capabilities_failure(
    request: &RunnerApiCapabilitiesRequest,
    failure: RunnerApiOperationFailure,
) -> RunnerApiCapabilitiesResponse {
    RunnerApiCapabilitiesResponse {
        schema: RUNNER_API_CAPABILITIES_RESPONSE_SCHEMA.to_string(),
        api_version: RUNNER_API_V1,
        runner_id: request.runner_id.clone(),
        capabilities: None,
        failure: Some(failure),
    }
}

fn readiness_failure(
    request: &RunnerApiReadinessRequest,
    failure: RunnerApiOperationFailure,
) -> RunnerApiReadinessResponse {
    RunnerApiReadinessResponse {
        schema: RUNNER_API_READINESS_RESPONSE_SCHEMA.to_string(),
        api_version: RUNNER_API_V1,
        runner_id: request.runner_id.clone(),
        readiness: None,
        failure: Some(failure),
    }
}

fn operation_failure(
    code: RunnerApiOperationFailureCode,
    message: String,
) -> RunnerApiOperationFailure {
    RunnerApiOperationFailure { code, message }
}

fn descriptor(runner: &Runner) -> RunnerDescriptor {
    RunnerDescriptor {
        schema: RUNNER_DESCRIPTOR_SCHEMA.to_string(),
        runner_id: runner.id.clone(),
        kind: runner.kind.clone(),
        server_id: runner.server_id.clone(),
        workspace_root: runner.workspace_root.clone(),
        concurrency_limit: runner.settings.concurrency_limit,
    }
}

fn readiness(runner: &Runner, snapshot: RunnerAdmissionSnapshot) -> RunnerReadiness {
    let mut reasons = snapshot.summary.reasons;
    if !snapshot.summary.daemon_compatible {
        reasons.push("daemon_incompatible".to_string());
    }
    if !snapshot.summary.daemon_fresh {
        reasons.push("daemon_not_fresh".to_string());
    }
    if snapshot.summary.stale_job_count > 0 {
        reasons.push("stale_jobs".to_string());
    }
    if !snapshot.summary.accepting_jobs && reasons.is_empty() {
        reasons.push("admission_blocked".to_string());
    }
    reasons.sort();
    reasons.dedup();

    RunnerReadiness {
        schema: RUNNER_READINESS_SCHEMA.to_string(),
        runner_id: snapshot.summary.runner_id,
        connected: snapshot.summary.connected,
        accepting_jobs: snapshot.summary.accepting_jobs,
        active_job_count: snapshot.summary.active_job_count,
        capacity: runner.settings.concurrency_limit,
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_api_returns_canonical_descriptors() {
        let response = RunnerDiscoveryService::list_api(&RunnerApiListRequest {
            schema: RUNNER_API_LIST_REQUEST_SCHEMA.to_string(),
            api_version: RUNNER_API_V1,
        })
        .expect("list Runner API");

        assert_eq!(response.api_version, RUNNER_API_V1);
        assert!(response.failure.is_none());
        assert!(response
            .descriptors
            .iter()
            .any(|descriptor| descriptor.runner_id == "local"));
    }

    /// Each request is validated (schema, then API version) before the runner
    /// is looked up; an unknown runner is a typed failure, and the canonical
    /// local runner resolves.
    fn operation_cases(
        request_schema: &'static str,
        invalid_schema: &'static str,
    ) -> [(
        &'static str,
        RunnerApiVersion,
        &'static str,
        Option<RunnerApiOperationFailureCode>,
    ); 4] {
        let missing = "runner-that-does-not-exist";
        [
            (
                invalid_schema,
                RUNNER_API_V1,
                missing,
                Some(RunnerApiOperationFailureCode::InvalidRequestSchema),
            ),
            (
                request_schema,
                RunnerApiVersion { major: 99 },
                missing,
                Some(RunnerApiOperationFailureCode::UnsupportedApiVersion),
            ),
            (
                request_schema,
                RUNNER_API_V1,
                missing,
                Some(RunnerApiOperationFailureCode::RunnerNotFound),
            ),
            (request_schema, RUNNER_API_V1, "local", None),
        ]
    }

    #[test]
    fn capabilities_api_validates_then_resolves_the_runner() {
        for (schema, api_version, runner_id, expected_failure) in operation_cases(
            RUNNER_API_CAPABILITIES_REQUEST_SCHEMA,
            "homeboy/runner-api-capabilities-request/v99",
        ) {
            let response =
                RunnerDiscoveryService::capabilities_api(&RunnerApiCapabilitiesRequest {
                    schema: schema.to_string(),
                    api_version,
                    runner_id: runner_id.to_string(),
                })
                .expect("capabilities response");

            assert_eq!(
                response.failure.map(|failure| failure.code),
                expected_failure
            );
            assert_eq!(
                response
                    .capabilities
                    .map(|capabilities| capabilities.runner_id),
                expected_failure.is_none().then(|| runner_id.to_string())
            );
        }
    }

    #[test]
    fn readiness_api_validates_then_resolves_the_runner() {
        for (schema, api_version, runner_id, expected_failure) in operation_cases(
            RUNNER_API_READINESS_REQUEST_SCHEMA,
            "homeboy/runner-api-readiness-request/v99",
        ) {
            let response = RunnerDiscoveryService::readiness_api(&RunnerApiReadinessRequest {
                schema: schema.to_string(),
                api_version,
                runner_id: runner_id.to_string(),
            })
            .expect("readiness response");

            assert_eq!(
                response.failure.map(|failure| failure.code),
                expected_failure
            );
            assert_eq!(
                response
                    .readiness
                    .map(|readiness| (readiness.runner_id, readiness.accepting_jobs)),
                expected_failure
                    .is_none()
                    .then(|| (runner_id.to_string(), true))
            );
        }
    }
}
