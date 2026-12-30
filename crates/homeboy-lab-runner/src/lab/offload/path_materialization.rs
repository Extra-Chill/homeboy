//! Controller-side discovery of every Lab path materialization input.
//!
//! The planner is deliberately evaluated before workspace mutation.  Staging
//! consumes its resolved argv and workspace list rather than rediscovering
//! inputs after individual argument transforms.

use super::*;

pub(crate) struct PathMaterializationPlanner {
    pub(crate) args: Vec<String>,
    pub(crate) extra_workspaces: Vec<ExtraLabWorkspace>,
    pub(crate) primary_pins: Vec<String>,
    pub(crate) validation_dependency_ids: Option<Vec<String>>,
}

impl PathMaterializationPlanner {
    pub(crate) fn plan(
        args: &[String],
        workload: Option<&homeboy_core::lab_contract::LabRigWorkloadArguments>,
        source_path: &Path,
        allow_dirty_lab_workspace: bool,
    ) -> Result<Self> {
        let (args, validation_dependency_settings) =
            crate::lab_workspaces_deps::take_validation_dependency_settings(args)?;
        let (args, workspace_ref_resolutions) = resolve_path_setting_workspace_refs_in_args(&args)?;
        let validation_dependency_ids = validation_dependency_settings
            .as_ref()
            .map(|settings| {
                homeboy_core::hygiene::effective_validation_dependency_ids(source_path, settings)
            })
            .transpose()?;
        let mut extra_workspaces = lab_extra_workspaces(
            source_path,
            validation_dependency_settings.as_deref().unwrap_or(&[]),
        )?;
        extra_workspaces.extend(provider_config_extra_workspaces(&args, source_path)?);
        let plan_inputs =
            crate::lab_workspaces::agent_task_plan_workspace_inputs(&args, source_path)?;
        extra_workspaces.extend(plan_inputs.extras);
        extra_workspaces.extend(workspace_ref_extra_workspaces(
            &workspace_ref_resolutions,
            source_path,
        )?);
        extra_workspaces.extend(setting_input_extra_workspaces(
            &args,
            workload,
            source_path,
        )?);
        extra_workspaces.extend(runtime_refresh_source_extra_workspaces(
            &args,
            source_path,
            allow_dirty_lab_workspace,
        )?);
        extra_workspaces.extend(extension_source_extra_workspaces(
            &args,
            source_path,
            allow_dirty_lab_workspace,
        )?);
        extra_workspaces.extend(rig_component_path_env_extra_workspaces(source_path)?);

        Ok(Self {
            args,
            extra_workspaces,
            primary_pins: plan_inputs.primary_pins,
            validation_dependency_ids,
        })
    }
}

fn setting_input_extra_workspaces(
    args: &[String],
    workload: Option<&homeboy_core::lab_contract::LabRigWorkloadArguments>,
    primary_source_path: &Path,
) -> Result<Vec<ExtraLabWorkspace>> {
    let mut path_inputs = std::collections::BTreeSet::new();
    if let Some(workload) = workload.filter(|workload| {
        matches!(
            workload.kind,
            homeboy_core::lab_contract::LabRigWorkloadKind::Bench
        )
    }) {
        for rig_id in &workload.rig_ids {
            let Some(spec) = load_selected_rig_spec(primary_source_path, rig_id)? else {
                continue;
            };
            if let Some(bench) = spec.bench.as_ref() {
                path_inputs.extend(bench.path_inputs.iter().cloned());
            }
        }
    }

    // Resolve declared and inferred inputs independently, then deduplicate by
    // containing checkout. A sibling scalar (such as a pinned Git SHA) has
    // no bearing on whether the declared paths need to be staged.
    let declared = declared_path_input_values(args, &path_inputs.into_iter().collect::<Vec<_>>());
    path_values_extra_workspaces(
        declared
            .into_iter()
            .map(|value| (value, "rig_path_input"))
            .chain(
                path_setting_values(args)
                    .into_iter()
                    .map(|value| (value, "path_setting")),
            ),
        primary_source_path,
    )
}

pub(super) fn load_selected_rig_spec(
    primary_source_path: &Path,
    rig_id: &str,
) -> Result<Option<homeboy_rig::RigSpec>> {
    let config_root = homeboy_core::paths::homeboy()?;
    if homeboy_rig::install::selected_source_metadata(&config_root, rig_id)?.is_some() {
        return homeboy_rig::load(&config_root, rig_id).map(Some);
    }
    if !rig_materialization::primary_source_has_rig(primary_source_path, rig_id)? {
        return Ok(None);
    }
    homeboy_rig::load_local_source(&primary_source_path.to_string_lossy(), Some(rig_id)).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_stages_and_strips_the_controller_selected_dependency() {
        let root = tempfile::tempdir().expect("workspace root");
        let source = root.path().join("source");
        let selected = root.path().join("selected");
        std::fs::create_dir_all(&source).expect("source");
        std::fs::create_dir_all(&selected).expect("selected");
        std::fs::write(
            source.join("homeboy.json"),
            r#"{"validation_dependencies":["missing-manifest-dependency"]}"#,
        )
        .expect("manifest");
        let args = vec![
            "homeboy".to_string(),
            "review".to_string(),
            "test".to_string(),
            "--homeboy-validation-dependencies-json".to_string(),
            serde_json::json!([selected.clone()]).to_string(),
        ];

        let plan = PathMaterializationPlanner::plan(&args, None, &source, false)
            .expect("plan selected dependency");

        assert_eq!(
            plan.validation_dependency_ids.as_deref(),
            Some(&[selected.display().to_string()][..])
        );
        assert!(plan
            .args
            .iter()
            .all(|arg| arg != "--homeboy-validation-dependencies-json"));
        assert!(plan
            .extra_workspaces
            .iter()
            .any(|workspace| workspace.path == selected.canonicalize().unwrap()));
    }

    #[test]
    fn planner_combines_provider_settings_and_rig_passthrough_inputs_before_staging() {
        let root = tempfile::tempdir().expect("workspace root");
        let primary = root.path().join("primary");
        let provider = root.path().join("provider");
        let fixture = root.path().join("fixture");
        std::fs::create_dir_all(primary.join("rigs/fixture-matrix")).expect("rig dir");
        std::fs::create_dir_all(&provider).expect("provider dir");
        std::fs::create_dir_all(&fixture).expect("fixture dir");
        std::fs::write(
            primary.join("rigs/fixture-matrix/rig.json"),
            r#"{"bench":{"path_inputs":["--fixture-root"]}}"#,
        )
        .expect("rig spec");

        let args = vec![
            "homeboy".to_string(),
            "bench".to_string(),
            "--rig".to_string(),
            "fixture-matrix".to_string(),
            "--provider-config".to_string(),
            serde_json::json!({"provider_root": provider}).to_string(),
            "--setting".to_string(),
            format!("fixture_path={}", fixture.display()),
            "--".to_string(),
            "--fixture-root".to_string(),
            fixture.display().to_string(),
        ];
        let mut contract = LabOffloadCommand {
            required_extensions: Vec::new(),
            required_capabilities: Vec::new(),
            workload: None,
            ..homeboy_core::lab_routing::lab_offload_command_from_contract(
                homeboy_core::lab_contract::LabCommandContract::portable("bench", None, false, &[]),
                Vec::new(),
            )
        };
        contract.workload = Some(homeboy_core::lab_contract::LabRigWorkloadArguments {
            kind: homeboy_core::lab_contract::LabRigWorkloadKind::Bench,
            rig_ids: vec!["fixture-matrix".to_string()],
            component: None,
            extension_overrides: Vec::new(),
        });

        let planner =
            PathMaterializationPlanner::plan(&args, contract.workload.as_ref(), &primary, false)
                .expect("materialization plan");
        let paths = planner
            .extra_workspaces
            .iter()
            .map(|workspace| workspace.path.clone())
            .collect::<Vec<_>>();

        assert!(paths.contains(&provider.canonicalize().expect("provider path")));
        assert!(paths.contains(&fixture.canonicalize().expect("fixture path")));
    }
}
