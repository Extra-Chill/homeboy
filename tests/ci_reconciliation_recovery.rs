#[test]
fn reconciliation_timeout_can_be_recovered_from_an_empty_checkout() {
    let status = std::process::Command::new("bash")
        .args([
            "action/scripts/core/test-reconcile-differential-phases.sh",
            "--timeout-recovery-only",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env(
            "HOMEBOY_RECOVERY_TEST_BINARY",
            env!("CARGO_BIN_EXE_homeboy"),
        )
        .status()
        .expect("start the CI reconciliation recovery fixture");
    assert!(
        status.success(),
        "CI reconciliation recovery fixture failed"
    );
}
