use crate::{run, DeployConfig};
use homeboy_core::project::{self, Project, ProjectComponentAttachment};
use homeboy_core::server::{self, Server};
use homeboy_core::test_support::with_isolated_home;

#[test]
fn remote_path_ownership_is_enforced_by_deploy() {
    with_isolated_home(|home| {
        let base = home.path().join("target");
        std::fs::create_dir(&base).unwrap();
        for id in ["local", "other-server"] {
            server::save(&Server {
                id: id.into(),
                host: "localhost".into(),
                user: "test".into(),
                port: 22,
                identity_file: None,
                aliases: vec![],
                kind: None,
                auth: None,
                env: Default::default(),
                runner: None,
            })
            .unwrap();
        }
        let attachment = |id: &str, path: String| {
            let source = home.path().join(id);
            std::fs::create_dir(&source).unwrap();
            std::fs::write(
                source.join("homeboy.json"),
                serde_json::json!({ "id": id, "remote_path": path, "build_artifact": "package.zip" }).to_string(),
            ).unwrap();
            ProjectComponentAttachment {
                id: id.into(),
                local_path: source.display().to_string(),
                ..Default::default()
            }
        };
        let mut project = Project {
            id: "fixture".into(),
            server_id: Some("local".into()),
            base_path: Some(base.display().to_string()),
            components: vec![
                attachment("canonical", "packages/example".into()),
                attachment("exact", "packages/example".into()),
                ProjectComponentAttachment {
                    remote_path: Some(format!("{}//packages/./example/", base.display())),
                    ..attachment("normalized", "portable-default".into())
                },
                attachment("independent", "packages/other".into()),
            ],
            ..Default::default()
        };
        project::save(&project).unwrap();
        let check = DeployConfig {
            check: true,
            ..Default::default()
        };
        let report = run(&project.id, &check).unwrap();
        assert_eq!(report.results.len(), 2);
        assert_eq!(report.summary.failed, 1);
        let conflict = report
            .results
            .iter()
            .find_map(|row| row.remote_path_conflict.as_ref())
            .unwrap();
        assert_eq!(conflict.server_id, "local");
        assert_eq!(
            conflict.remote_path,
            base.join("packages/example").display().to_string()
        );
        assert_eq!(
            conflict
                .components
                .iter()
                .map(|claim| claim.id.as_str())
                .collect::<Vec<_>>(),
            ["canonical", "exact", "normalized"]
        );
        for claim in &conflict.components {
            assert_eq!(
                claim.local_path,
                home.path().join(&claim.id).display().to_string()
            );
        }
        let readiness = project::calculate_deploy_readiness(&project);
        for claim in &conflict.components {
            assert!(!readiness[&claim.id].deploy_ready);
            assert!(readiness[&claim.id]
                .deploy_blockers
                .contains(&conflict.to_string()));
        }

        let targeted = |id: &str| DeployConfig {
            component_ids: vec![id.into()],
            ..check.clone()
        };
        let scoped = run(&project.id, &targeted("independent")).unwrap();
        assert_eq!(scoped.results.len(), 1);
        assert_eq!(scoped.results[0].id, "independent");
        let scoped = run(&project.id, &targeted("normalized")).unwrap();
        assert_eq!(scoped.results.len(), 1);
        assert_eq!(
            scoped.results[0].remote_path_conflict.as_ref(),
            Some(conflict)
        );

        let all = DeployConfig {
            all: true,
            ..Default::default()
        };
        for selector in [
            all.clone(),
            DeployConfig {
                outdated: true,
                ..Default::default()
            },
        ] {
            let error = run(&project.id, &selector)
                .expect_err("must fail before attempting a source build");
            assert_eq!(
                error.details["remote_path_conflicts"][0],
                serde_json::to_value(conflict).unwrap()
            );
        }
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);

        let mut other_project = project.clone();
        other_project.id = "other-project".into();
        other_project.server_id = Some("other-server".into());
        other_project.components = vec![project.components.remove(1)];
        project.components.remove(1);
        project::save(&other_project).unwrap();
        project::save(&project).unwrap();
        for id in [&project.id, &other_project.id] {
            assert_eq!(run(id, &check).unwrap().summary.failed, 0);
        }

        project.components.extend(other_project.components);
        project
            .remote_path_aliases
            .insert("exact".into(), "canonical".into());
        project::save(&project).unwrap();
        let report = run(&project.id, &check).unwrap();
        assert_eq!(report.summary.failed, 0);
        assert_eq!(report.results.len(), 2);
        let preview = DeployConfig {
            dry_run: true,
            head: true,
            skip_build: true,
            ..all
        };
        let planned = run(&project.id, &preview).unwrap();
        assert_eq!(planned.summary.failed, 0);
        assert_eq!(
            planned
                .results
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            ["canonical", "independent"]
        );
        let scoped = run(&project.id, &targeted("exact")).unwrap();
        assert_eq!(scoped.results.len(), 1);
        assert_eq!(scoped.results[0].id, "canonical");
        let mutation = DeployConfig {
            check: false,
            ..targeted("exact")
        };
        assert!(run(&project.id, &mutation)
            .unwrap_err()
            .message
            .contains("read-only remote path alias"));
    });
}
