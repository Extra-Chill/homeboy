//! Cook-base scoping for plain `homeboy review lint <component>` gates (#20317).
//!
//! CI lints a change differentially: only findings the change introduces fail.
//! An unscoped `homeboy review lint <component>` gate lints the whole component,
//! so on a component with lint debt it fails on the base as well and stops the
//! Cook as baseline-red even when the candidate added nothing. Cook therefore
//! runs such a gate in the same differential form as its default lint gate.

use sha2::{Digest, Sha256};

use super::{AgentTaskGateInputSource, AgentTaskGateVisibility};

/// The token promotion binds to the harvested candidate's recorded base SHA.
pub const COOK_BASE_SHA_PLACEHOLDER: &str = "__HOMEBOY_COOK_BASE_SHA__";

/// Flags that already choose what a lint run compares against or covers. A
/// gate carrying any of them is the operator's explicit choice.
const SCOPE_FLAGS: &[&str] = &[
    "--changed-since",
    "--changed-only",
    "--baseline",
    "--ignore-baseline",
    "--ratchet",
    "--file",
    "--glob",
];

/// Homeboy global options that take a value and may precede the subcommand.
const GLOBAL_VALUE_FLAGS: &[&str] = &["--placement"];

/// The Cook-base differential form of a plain `homeboy review lint <component>`
/// gate, or `None` when the gate is anything else: a shell program, already
/// scoped, baseline-flagged, or not a Homeboy lint invocation. The rewrite
/// matches the default component lint gate: `HOMEBOY_LINT_BASE` selects the
/// base for the lint baseline and `--changed-since` limits the run to what the
/// candidate changed.
pub fn cook_scoped_lint_gate(program: &str) -> Option<String> {
    let program = program.trim();
    // Shell syntax makes the program opaque; leave it exactly as written.
    if program.contains([
        ';', '&', '|', '<', '>', '(', ')', '$', '`', '\'', '"', '\\', '\n', '#', '*', '?', '=',
    ]) {
        return None;
    }
    let tokens: Vec<&str> = program.split_whitespace().collect();
    if tokens.first() != Some(&"homeboy") {
        return None;
    }
    let mut index = 1;
    while let Some(token) = tokens.get(index) {
        if GLOBAL_VALUE_FLAGS.contains(token) {
            index += 2;
        } else if token.starts_with("--") {
            index += 1;
        } else {
            break;
        }
    }
    if tokens.get(index..index + 2) != Some(&["review", "lint"][..]) {
        return None;
    }
    let component = tokens.get(index + 2)?;
    if component.starts_with('-') {
        return None;
    }
    if tokens
        .iter()
        .any(|token| *token == "--" || SCOPE_FLAGS.contains(token))
    {
        return None;
    }
    Some(format!(
        "HOMEBOY_LINT_BASE={COOK_BASE_SHA_PLACEHOLDER} {program} --changed-since {COOK_BASE_SHA_PLACEHOLDER}"
    ))
}

/// Rewrite every plain lint gate in place to its Cook-base form and re-key the
/// provenance record that described it, so preview, base admission and the
/// recorded recipe all carry the program that actually runs. Returns each
/// `(declared, resolved)` pair for the caller to disclose.
pub fn scope_plain_lint_gates(
    verify: &mut [String],
    private_verify: &mut [String],
    repro: &[String],
    input_sources: &mut [AgentTaskGateInputSource],
) -> Vec<(String, String)> {
    let mut rewrites = Vec::new();
    for (visibility, programs) in [
        (AgentTaskGateVisibility::Visible, verify),
        (AgentTaskGateVisibility::Private, private_verify),
    ] {
        for program in programs.iter_mut() {
            // A repro must run the same check that failed at admission.
            if visibility == AgentTaskGateVisibility::Visible && repro.contains(program) {
                continue;
            }
            let Some(scoped) = cook_scoped_lint_gate(program) else {
                continue;
            };
            let declared = digest(program);
            if let Some(source) = input_sources
                .iter_mut()
                .find(|source| source.visibility == visibility && source.sha256 == declared)
            {
                source.sha256 = digest(&scoped);
                source.size_bytes = scoped.len() as u64;
            }
            rewrites.push((std::mem::replace(program, scoped.clone()), scoped));
        }
    }
    rewrites
}

fn digest(program: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(program.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_lint_gate_is_scoped_and_explicit_scopes_stay_as_written() {
        for (declared, scoped) in [
            (
                "homeboy review lint extrachill-events",
                "HOMEBOY_LINT_BASE=__HOMEBOY_COOK_BASE_SHA__ homeboy review lint extrachill-events --changed-since __HOMEBOY_COOK_BASE_SHA__",
            ),
            (
                " homeboy --placement local review lint c --path plugins/c ",
                "HOMEBOY_LINT_BASE=__HOMEBOY_COOK_BASE_SHA__ homeboy --placement local review lint c --path plugins/c --changed-since __HOMEBOY_COOK_BASE_SHA__",
            ),
        ] {
            assert_eq!(cook_scoped_lint_gate(declared).as_deref(), Some(scoped));
            // The scoped form is a fixed point, so replays never rewrite twice.
            assert_eq!(cook_scoped_lint_gate(scoped), None);
        }
        for unchanged in [
            "homeboy review lint c --changed-since origin/main",
            "homeboy review lint c --changed-only",
            "homeboy review lint c --baseline",
            "homeboy review lint c --ignore-baseline",
            "homeboy review lint c --ratchet",
            "homeboy review lint c --file src/a.php",
            "homeboy review lint c --glob src/x",
            "homeboy review lint c --changed-since=origin/main",
            "homeboy review lint c -- --extra",
            "homeboy review lint",
            "homeboy review lint --summary",
            "homeboy review test c",
            "homeboy lint c",
            "cargo clippy",
            "homeboy review lint c && cargo test",
            "cd plugins/c && homeboy review lint c",
            "HOMEBOY_LINT_BASE=main homeboy review lint c",
        ] {
            assert_eq!(cook_scoped_lint_gate(unchanged), None, "{unchanged}");
        }
    }
}
