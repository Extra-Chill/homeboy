use crate::Runner;

/// Re-run the verified release install pinned to `target`'s exact tag.
pub(crate) fn runner_binary_refresh_recovery_commands(
    runner_id: &str,
    target: &homeboy_product_identity::BuildIdentity,
) -> Vec<String> {
    vec![format!(
        "homeboy runner refresh-homeboy {} --ref {}",
        shell_arg(runner_id),
        shell_arg(&crate::homeboy_refresh::release_ref(&target.version))
    )]
}

pub fn runner_exec_recovery_commands(runner: &Runner, command: &[String]) -> Vec<String> {
    let mut args = vec![
        "homeboy".to_string(),
        "runner".to_string(),
        "exec".to_string(),
        "--ssh".to_string(),
        runner.id.clone(),
        "--".to_string(),
    ];
    args.extend(command.iter().cloned());
    vec![args
        .iter()
        .map(|arg| shell_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")]
}

pub use homeboy_engine_primitives::shell::shell_arg;
