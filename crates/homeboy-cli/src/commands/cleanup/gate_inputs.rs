use super::*;
use homeboy::agents::agent_task_gate::data_inputs;
use std::path::PathBuf;

pub(super) fn gate_inputs_category(
    policy: CleanupPolicy,
    args: &CleanupArgs,
    deadline: Option<SystemTime>,
) -> homeboy::core::Result<Vec<CleanupInventoryCategory>> {
    let mut roots = vec![data_inputs::store_root()?];
    let evidence_root =
        homeboy::core::paths::homeboy_data_store(data_inputs::PROVIDER_EVIDENCE_STORE)?;
    roots.extend(
        homeboy::runner::lab_host_workspace_roots()?
            .into_iter()
            .map(|root| PathBuf::from(root).join("_homeboy_gate_inputs")),
    );
    roots.extend(homeboy::runner::list()?.into_iter().filter_map(|runner| {
        (runner.kind == homeboy_runner_contract::RunnerKind::Local)
            .then_some(runner.workspace_root)
            .flatten()
            .map(|root| PathBuf::from(root).join("_homeboy_gate_inputs"))
    }));
    let page = data_inputs::sweep(
        &roots,
        Some(&evidence_root),
        policy.terminal_run_days,
        args.apply,
        policy.scan_limit(),
        args.cursor.as_deref(),
        deadline,
    )?;
    let next = page.next_cursor.clone();
    let mut row = category_from_output(
        GATE_INPUTS_METADATA,
        args.apply,
        CleanupCategoryMetrics {
            candidate_count: page.candidate_count,
            applied_count: page.applied_count,
            skipped_count: page.skipped_count,
            estimated_bytes: 0,
            reclaimed_bytes: 0,
        },
        page,
    )?;
    if let Some(cursor) = next {
        row.inventory_completeness = "partial".into();
        row.continuation_command = cleanup_category_replay_command(
            GATE_INPUTS_METADATA,
            &CleanupArgs {
                cursor: Some(cursor),
                include: vec![CleanupCategoryArg::GateInputs],
                exclude: Vec::new(),
                apply: args.apply,
                older_than_days: args.older_than_days,
                limit: args.limit,
                full: args.full,
                include_untagged: false,
                runtime_tmp_managed_older_than_days: None,
                command: None,
            },
        );
    }
    Ok(vec![row])
}
