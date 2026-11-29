use std::collections::BTreeMap;

use homeboy::core::redaction::RedactionPolicy;
use homeboy::core::server::RunnerSecretEnvRef;
use homeboy::runner::runners::{self as runner, RunnerSpec};

use super::super::CmdResult;
use super::types::{
    RunnerEnvDiagnostics, RunnerEnvOutput, RunnerSecretEnvReferenceOutput, REDACTED_ENV_VALUE,
};

pub(super) fn env(runner_id: &str, keys: &[String]) -> CmdResult<RunnerEnvOutput> {
    let runner = runner::load(runner_id)?;
    let selected = |key: &String| keys.is_empty() || keys.contains(key);
    let policy = RedactionPolicy::default().with_replacement(REDACTED_ENV_VALUE);
    let secret_names = runner.configured_secret_env_names();
    let mut env = BTreeMap::new();
    let mut env_sources = BTreeMap::new();
    let mut values_redacted = false;
    for (key, (value, sources)) in RunnerSpec::from_runner(&runner).effective_env_with_sources() {
        if !selected(&key) {
            continue;
        }
        let secret = secret_names.contains(key.as_str()) || policy.is_sensitive_key(&key);
        let display = if secret {
            REDACTED_ENV_VALUE.to_string()
        } else {
            policy.redact_env_value(&value)
        };
        values_redacted |= secret || display != value;
        env_sources.insert(key.clone(), sources);
        env.insert(key, display);
    }
    let secret_env: BTreeMap<_, _> = runner
        .secret_env
        .into_iter()
        .filter(|(key, _)| selected(key))
        .map(|(key, reference)| (key, secret_env_reference_output(reference)))
        .collect();

    Ok((
        RunnerEnvOutput {
            variant: "env",
            command: "runner.env".to_string(),
            runner_id: runner_id.to_string(),
            source: "runner_job_env".to_string(),
            values_redacted: values_redacted || !secret_env.is_empty(),
            env,
            env_sources,
            secret_env,
            diagnostics: RunnerEnvDiagnostics {
                server_shell_env: "Use `homeboy ssh <server> -- printenv NAME` to inspect the server login shell; it does not include runner job env by default.".to_string(),
                runner_job_env: "This is the runner-wide job baseline, not a live job or a shell dump. Secret references are never resolved here.".to_string(),
                precedence: "Job-specific env overrides runner.env. When a job requires a secret, its reference supplies the value if not already provided. For the baseline, runner.env.PATH replaces the local tool PATH default; an absolute runner.homeboy_path adds its directory to local PATH if absent and supplies HOMEBOY_COMMAND only if unset. Remote PATH defaults and daemon command selection are determined at dispatch.",
            },
        },
        0,
    ))
}

fn secret_env_reference_output(reference: RunnerSecretEnvRef) -> RunnerSecretEnvReferenceOutput {
    RunnerSecretEnvReferenceOutput {
        env: reference.env,
        file: reference.file,
        secret: reference.secret,
        values_redacted: true,
    }
}
