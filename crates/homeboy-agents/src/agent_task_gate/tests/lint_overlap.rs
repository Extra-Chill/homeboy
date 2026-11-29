use super::*;

#[test]
fn lint_overlap_warns_only_for_visible_lint_gates() {
    for (command, warns) in [
        ("cargo fmt --all -- --check", false),
        ("echo review-lint", false),
        ("homeboy review lint homeboy", true),
        (
            "HOMEBOY_LINT_BASE=abc homeboy --placement local review lint homeboy --path .",
            true,
        ),
    ] {
        let gates = VerifyGateOptions {
            verify: vec![
                "cargo check --workspace --all-targets --locked".into(),
                command.into(),
            ],
            private_verify: vec!["homeboy review lint private-component".into()],
            ..Default::default()
        };
        assert_eq!(gates.lint_overlap_warning().is_some(), warns, "{command}");
    }
}
