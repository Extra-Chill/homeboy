//! Remote gate-input publication through a co-located runner transfer: an
//! interrupted or concurrent upload is never visible under the final path.
use super::*;
use homeboy_agents::agent_task_gate::data_inputs::{self, GateInput};
use homeboy_agents::agent_task_gate::AgentTaskGateEnvironmentPolicy;
use std::fs;
use std::path::PathBuf;

fn admitted_tree(source: &Path, files: usize) -> GateInput {
    fs::create_dir_all(source.join("media")).unwrap();
    for index in 0..files {
        fs::write(
            source.join("media").join(format!("frame-{index}.webp")),
            format!("frame {index}").repeat(64),
        )
        .unwrap();
    }
    fs::write(source.join("manifest.json"), "{}").unwrap();
    let mut policy = AgentTaskGateEnvironmentPolicy {
        data_inputs: vec![serde_json::from_value(
            serde_json::json!({"id":"capture", "env":"CAPTURE", "source":source}),
        )
        .unwrap()],
        ..Default::default()
    };
    data_inputs::admit(&mut policy, &data_inputs::store_root().unwrap()).unwrap();
    policy.data_inputs.remove(0)
}

fn co_located_transfer() -> crate::transport::RunnerFileTransfer {
    let mut host: crate::Runner =
        serde_json::from_value(serde_json::json!({"kind": "local"})).unwrap();
    host.id = crate::host_runner::ID.to_string();
    crate::transport::RunnerFileTransfer::for_runner(&host).unwrap()
}

/// Everything beside the published snapshot except its completion marker.
fn strays(destination: &Path) -> Vec<String> {
    fs::read_dir(destination.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "input" && name != "input.complete")
        .collect()
}

fn unseal(path: &Path) {
    assert!(std::process::Command::new("chmod")
        .args(["-R", "u+w"])
        .arg(path)
        .status()
        .unwrap()
        .success());
}

const FILES: usize = 16;

#[test]
fn concurrent_uploads_of_one_input_each_see_only_a_verified_tree() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().unwrap();
        let input = admitted_tree(source.path(), FILES);
        let local = input.path_in(&data_inputs::store_root().unwrap()).unwrap();
        let runner_root = tempfile::tempdir().unwrap();
        let root = runner_root.path().join("_homeboy_gate_inputs");
        let destination = input.path_in(&root).unwrap();
        let barrier = std::sync::Barrier::new(6);
        std::thread::scope(|scope| {
            for uploader in 0..6u64 {
                let (barrier, input, local, root, destination) =
                    (&barrier, &input, &local, &root, &destination);
                scope.spawn(move || {
                    let transfer = co_located_transfer();
                    barrier.wait();
                    // Stagger the uploads so each later one is still writing
                    // when an earlier one publishes.
                    std::thread::sleep(std::time::Duration::from_millis(40 * uploader));
                    materialize_remote_gate_input(&transfer, input, local, root)
                        .expect("every concurrent uploader publishes or reuses the input");
                    // Once any uploader returns, the final path holds the
                    // complete, verified tree, never another's partial upload.
                    input.verify(destination).unwrap();
                    assert!(Path::new(&format!("{}.complete", destination.display())).exists());
                });
            }
        });
        assert_eq!(strays(&destination), Vec::<String>::new());
        // The probe must finish before the gate releases its shared lease.
        let (_, lease) = input.open(&root).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let remote = destination.to_str().unwrap();
                let hit = co_located_transfer().gate_input_store_hit(remote, &input.digest, true);
                let _ = send.send(hit);
            });
            let result = receive.recv_timeout(std::time::Duration::from_secs(15));
            drop(lease);
            assert!(result.unwrap());
        });
        unseal(runner_root.path());
        unseal(&local);
    });
}

#[test]
fn interrupted_upload_left_at_the_final_path_is_discarded_and_reuploaded() {
    homeboy_core::test_support::with_isolated_home(|_| {
        let source = tempfile::tempdir().unwrap();
        let input = admitted_tree(source.path(), 2);
        let local = input.path_in(&data_inputs::store_root().unwrap()).unwrap();
        let runner_root = tempfile::tempdir().unwrap();
        let root = runner_root.path().join("_homeboy_gate_inputs");
        let destination = input.path_in(&root).unwrap();
        let marker = PathBuf::from(format!("{}.complete", destination.display()));
        let transfer = co_located_transfer();

        // A killed upload: a stray per-file temporary inside the tree, and an
        // abandoned staging directory beside it.
        let interrupted = |marked: bool| {
            fs::create_dir_all(destination.join("media")).unwrap();
            // The store directory an earlier upload created privately.
            fs::set_permissions(
                destination.parent().unwrap(),
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )
            .unwrap();
            fs::copy(
                local.join("manifest.json"),
                destination.join("manifest.json"),
            )
            .unwrap();
            fs::write(
                destination.join("media/frame-0.webp.6e7de7b8.tmp"),
                "partial",
            )
            .unwrap();
            fs::create_dir_all(destination.parent().unwrap().join(".staging-killed")).unwrap();
            if marked {
                fs::write(&marker, "").unwrap();
            }
        };

        // Interrupted after an old build marked it complete: the store hit
        // fails verification, so it is discarded and re-uploaded.
        interrupted(true);
        assert!(input.verify(&destination).is_err());
        assert!(!materialize_remote_gate_input(&transfer, &input, &local, &root).unwrap());
        input.verify(&destination).unwrap();
        assert!(marker.exists());

        // Interrupted before the marker: the staged upload replaces the bad
        // copy instead of reusing or merging into it.
        unseal(runner_root.path());
        fs::remove_dir_all(&destination).unwrap();
        fs::remove_file(&marker).unwrap();
        interrupted(false);
        assert!(!materialize_remote_gate_input(&transfer, &input, &local, &root).unwrap());
        input.verify(&destination).unwrap();
        assert!(marker.exists());
        assert_eq!(strays(&destination), vec![".staging-killed".to_string()]);

        assert!(materialize_remote_gate_input(&transfer, &input, &local, &root).unwrap());
        unseal(runner_root.path());
        unseal(&local);
    });
}
