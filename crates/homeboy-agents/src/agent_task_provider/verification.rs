use std::path::Path;
use std::sync::LazyLock;

use serde_json::Value;

use crate::agent_task::AgentTaskRequest;
use crate::agent_task_gate::data_inputs::snapshot_environment_path;

/// Bind fixtures on the host that actually launches the provider. A missing
/// fixture is a local-check limitation, not a reason to fail provider dispatch.
pub(super) fn prepare(
    request: &mut AgentTaskRequest,
    env: &[(String, String)],
    launch: &mut super::AgentTaskProviderLaunchContext,
) -> Vec<std::fs::File> {
    let mut leases = Vec::new();
    let sources = request.inputs.pointer("/homeboy/gates/fixture_sources");
    let mut unavailable = Vec::new();
    for (name, source) in sources.and_then(Value::as_object).into_iter().flatten() {
        let bound = source.as_str().and_then(|source| {
            // Do not let a gate declaration replace the provider's own
            // launch configuration or supply values for its secret env.
            if reserved_fixture_name(name)
                || launch.inherited_env_names.contains(name)
                || launch.public_env.contains_key(name)
                || env.iter().any(|(key, _)| key == name)
            {
                return None;
            }
            let path = Path::new(source);
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                Path::new(launch.execution_cwd.as_deref()?).join(path)
            };
            let (path, lease) = snapshot_environment_path(name, &path).ok()?;
            let path = path.into_os_string().into_string().ok()?;
            leases.push(lease);
            Some(path)
        });
        if let Some(path) = bound {
            launch.public_env.insert(name.clone(), path);
        } else {
            unavailable.push(name.clone());
        }
    }
    describe(request, &unavailable);
    leases
}

fn reserved_fixture_name(name: &str) -> bool {
    static ENV_NAME: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z_0-9]*$").unwrap());
    !ENV_NAME.is_match(name)
        || ["HOMEBOY_", "LD_", "DYLD_", "GIT_", "PI_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || matches!(
            name,
            "PATH" | "HOME" | "BASH_ENV" | "ENV" | "NODE_OPTIONS" | "NODE_PATH"
        )
        || homeboy_core::server::is_likely_secret_env_key(name)
}

pub(super) fn gates(request: &Value) -> Vec<&str> {
    request
        .pointer("/inputs/homeboy/gates/verify")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// How an agent ends a task that needs no change, instead of finishing with an
/// unchanged checkout that Homeboy can only retry.
const NO_CHANGE_INSTRUCTIONS: &str = r#"

If the task needs no change, leave the checkout exactly as you found it (no edits, untracked files or commits) and add `no_change` to your `review_form` output, next to its required fields:
"no_change": { "verdict": "already_satisfied", "next_action": "what should happen next" }
`verdict` is `already_satisfied` (the workspace already does what the task asks), `blocked` (something outside this workspace must change first) or `investigation_only` (the task asked only for findings). Homeboy records the inspected revision and verifies the checkout itself. An attempt that changes nothing and does not declare this is retried."#;

fn describe(request: &mut AgentTaskRequest, unavailable: &[String]) {
    request.instructions.push_str("\n\nSearch and read only the workspace, its declared inputs and installed toolchains: the host's disk is terabytes shared with other work, and a recursive search of `/` or the home directory uses up the time budget.");
    request.instructions.push_str("\n\nWhen you wait for background work, keep its process id and wait with `wait \"$pid\"` in the shell that started it or by checking `kill -0 \"$pid\"`, always with an upper limit. Do not poll `pgrep -f`: it matches the waiting shell itself, so the wait never ends.");
    if request.output_declarations.iter().any(|declaration| {
        declaration.name == crate::agent_task_review_dossier::AI_REVIEW_FORM_OUTPUT_KEY
    }) && !crate::agent_task_cook_loop::starts_from_candidate(request)
    {
        request.instructions.push_str(NO_CHANGE_INSTRUCTIONS);
    }
    let value = serde_json::to_value(&*request).expect("serializable request");
    if value.pointer("/inputs/homeboy/gates").is_none() {
        return;
    }
    request.instructions.push_str("\n\nHomeboy verification contract: Homeboy runs the following declared gates after this attempt. Do not repeat full verification in the provider session; keep your own checks narrow (for example, cargo check -p <crate> or one targeted test). Hand off the candidate for Homeboy's deterministic verification: these gates are Homeboy's to run after you finish, so their pending result never makes the task incomplete. Declare it complete when your change is ready and your narrow checks pass. Your session is not the gate environment: the gates run later in a fresh Homeboy checkout of your candidate, with their own environment and fixtures. Gate fixtures available here are bound read-only under their declared environment names. Report your own runs as local checks, and leave gate pass/fail to Homeboy's gate result. Public gate commands (exact):\n");
    request
        .instructions
        .push_str(&serde_json::to_string(&gates(&value)).expect("serializable gates"));
    static ENV_REFERENCE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\$\{?!?([a-zA-Z_][a-zA-Z_0-9]*)").unwrap());
    for gate in gates(&value) {
        let missing: std::collections::BTreeSet<_> = ENV_REFERENCE
            .captures_iter(gate)
            .map(|capture| capture.get(1).expect("variable name").as_str())
            .filter(|name| unavailable.iter().any(|missing| missing == name))
            .collect();
        if !missing.is_empty() {
            request.instructions.push_str(&format!(
                "\nNot runnable in this session (unavailable gate env: {}): {}. Skip this local check; it is not a blocker.",
                missing.into_iter().collect::<Vec<_>>().join(", "),
                serde_json::to_string(gate).expect("serializable gate"),
            ));
        }
    }
    if let Some(count) = value
        .pointer("/inputs/homeboy/gates/private_verify_count")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
    {
        request.instructions.push_str(&format!(
            "\nHomeboy also runs {count} private gates; their commands are not disclosed."
        ));
    }
}

/// Classify shell command segments, not mentions in prose such as `echo cargo test`.
/// Compound commands are attributed once, with declared gates taking precedence.
pub(super) fn command_class(command: Option<&str>, gates: &[&str]) -> &'static str {
    let Some(command) = command else {
        return "unknown";
    };
    let normalize = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let segments: Vec<_> = command
        .split([';', '&', '|', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if gates.iter().any(|gate| {
        normalize(command) == normalize(gate)
            || segments
                .iter()
                .any(|segment| normalize(segment) == normalize(gate))
    }) {
        return "declared_gate";
    }
    if segments.iter().any(|segment| {
        let mut words = segment
            .split_whitespace()
            .skip_while(|word| *word == "env" || word.contains('='));
        let program = words
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let action = words.find(|word| !word.starts_with('-'));
        matches!(
            (program, action),
            (
                "cargo",
                Some("build" | "check" | "test" | "clippy" | "bench" | "nextest")
            ) | ("npm" | "pnpm" | "yarn", Some("test" | "build"))
                | ("pytest" | "make", _)
        )
    }) {
        "build_test"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_contract_delivers_exact_public_gates_and_narrow_check_guidance() {
        let mut request: crate::agent_task::AgentTaskRequest = serde_json::from_value(serde_json::json!({
            "task_id": "contract", "executor": {"backend": "pi"}, "instructions": "Implement it.",
            "inputs": {"homeboy": {"gates": {"verify": ["custom-verify --exact 'a b'"], "private_verify_count": 1}}}
        })).unwrap();
        describe(&mut request, &[]);
        assert!(request.instructions.starts_with("Implement it."));
        assert!(request.instructions.contains("after this attempt"));
        assert!(request.instructions.contains("cargo check -p <crate>"));
        assert!(request
            .instructions
            .contains("never makes the task incomplete"));
        assert!(request
            .instructions
            .contains("Your session is not the gate environment"));
        assert!(request.instructions.contains("custom-verify --exact 'a b'"));
        assert!(request.instructions.contains("1 private gates"));
    }

    #[test]
    fn every_attempt_is_told_the_execution_rules_once() {
        for (case, instructions, inputs) in [
            ("no gates", "Implement it.", serde_json::json!({})),
            (
                "first attempt",
                "Implement it.",
                serde_json::json!({"homeboy": {"gates": {"verify": ["check"]}}}),
            ),
            (
                "retry after feedback",
                "Implement it.\n\nFix the failed gate.",
                serde_json::json!({
                    "homeboy": {"gates": {"verify": ["check"]}},
                    "cook_loop": {"attempt": 1, "next_attempt": 2},
                }),
            ),
        ] {
            let mut request: AgentTaskRequest = serde_json::from_value(serde_json::json!({
                "task_id": "scope", "executor": {"backend": "pi"},
                "instructions": instructions, "inputs": inputs,
            }))
            .unwrap();
            describe(&mut request, &[]);
            assert!(request.instructions.starts_with(instructions), "{case}");
            for rule in [
                "Search and read only the workspace",
                "`wait \"$pid\"`",
                "`kill -0 \"$pid\"`, always with an upper limit",
                "Do not poll `pgrep -f`",
            ] {
                assert_eq!(
                    request.instructions.matches(rule).count(),
                    1,
                    "{case}: {rule}"
                );
            }
        }

        // Only an agent that returns a review form, on a workspace without an
        // earlier candidate, can declare that no change is needed.
        for (declares_form, cook_loop, told) in [
            (true, serde_json::json!({"no_change_feedback": true}), 1),
            (
                true,
                serde_json::json!({"candidate": {"candidate_sha": "abc"}}),
                0,
            ),
            (false, Value::Null, 0),
        ] {
            let mut request: AgentTaskRequest = serde_json::from_value(serde_json::json!({
                "task_id": "scope", "executor": {"backend": "pi"},
                "instructions": "Implement it.", "inputs": {"cook_loop": cook_loop},
            }))
            .unwrap();
            if declares_form {
                request.output_declarations = vec![
                    crate::agent_task_review_dossier::review_form_output_declaration(
                        crate::agent_task_review_dossier::PrTitlePolicy::Plain,
                    ),
                ];
            }
            describe(&mut request, &[]);
            assert_eq!(
                request
                    .instructions
                    .matches(r#""no_change": { "verdict": "#)
                    .count(),
                told,
                "{cook_loop}"
            );
        }
    }
}
