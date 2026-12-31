//! Recognition and Cook-base scoping of `homeboy review lint` gates.
//!
//! CI lints a change differentially: only findings the change introduces fail.
//! An unscoped `homeboy review lint <component>` gate lints the whole component,
//! so on a component with lint debt it fails on the base as well and stops the
//! Cook as baseline-red even when the candidate added nothing. Cook therefore
//! runs such a gate in the same differential form as its default lint gate.

use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

use super::{AgentTaskGateInputSource, AgentTaskGateVisibility, VerifyGateOptions};

/// Deduplication, unlike scheduling, also recognizes lint inside shell scripts.
pub fn contains_lint(program: &str) -> bool {
    program.contains("review lint") || program.contains("homeboy lint")
}

/// Find the generated public lint gate via its recorded provenance. Match the
/// source to its command by digest, as reviewer labels do.
pub(crate) fn generated_component_lint(
    gates: &VerifyGateOptions,
) -> Option<(&String, &AgentTaskGateInputSource)> {
    let source = gates.input_sources.iter().find(|source| {
        source.visibility == AgentTaskGateVisibility::Visible
            && source.source_kind == "homeboy-injected"
            && source
                .label
                .as_deref()
                .is_some_and(|label| label.starts_with("changed-component lint ("))
    })?;
    let program = gates
        .verify
        .iter()
        .find(|program| source.describes_program(program))?;
    Some((program, source))
}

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
    if plain_lint_is_scoped(program)? || program.contains('\'') {
        return None;
    }
    Some(format!(
        "HOMEBOY_LINT_BASE={COOK_BASE_SHA_PLACEHOLDER} {program} --changed-since {COOK_BASE_SHA_PLACEHOLDER}"
    ))
}

/// Only a single literal lint invocation or Cook's exact changed-component
/// guard around lint invocations qualifies. Never infer intent from a substring
/// in a caller's shell program.
pub fn is_lint_gate(program: &str) -> bool {
    let program = program.trim();
    plain_lint_is_scoped(program).is_some() || is_changed_component_lint(program)
}

// Literal POSIX shell words, including the single-quote form emitted by
// quote_args. No expansion, globbing, comments, or shell control syntax.
const LITERAL_WORD: &str = r"(?:[a-zA-Z0-9_./:@%,+=-]+|'[^'\n]*'|\\')+";

fn plain_lint_scope(program: &str) -> Option<(bool, &str)> {
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!("^{LITERAL_WORD}")).unwrap());
    let mut rest = program;
    let mut tokens = Vec::new();
    while !rest.is_empty() {
        let word = WORD.find(rest)?;
        tokens.push(word.as_str());
        rest = &rest[word.end()..];
        if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
            return None;
        }
        rest = rest.trim_start_matches([' ', '\t']);
    }
    let scoped_base = tokens.first()?.starts_with("HOMEBOY_LINT_BASE=");
    let tokens = &tokens[usize::from(scoped_base)..];
    if tokens.first() != Some(&"homeboy") {
        return None;
    }
    let mut index = 1;
    while let Some(token) = tokens.get(index) {
        if GLOBAL_VALUE_FLAGS.contains(token) {
            index += 2;
        } else if token.starts_with("--") && *token != "--" {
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
    Some((
        scoped_base
            || tokens.iter().any(|token| {
                let flag = token.split('=').next().unwrap_or(token);
                flag == "--" || SCOPE_FLAGS.contains(&flag)
            }),
        component,
    ))
}

fn plain_lint_is_scoped(program: &str) -> Option<bool> {
    plain_lint_scope(program).map(|(scoped, _)| scoped)
}

fn is_changed_component_lint(program: &str) -> bool {
    guarded_lint_invocations(program).is_some()
}

/// Select just the invocation that emitted the failing report. A generated
/// chain stops at the first failure; running fixers on its other components
/// would widen the scope beyond that verdict.
pub(crate) fn component_lint_fixer(program: &str, component: &str) -> Option<String> {
    let invocations = if plain_lint_is_scoped(program) == Some(true) {
        vec![program]
    } else {
        guarded_lint_invocations(program)?
    };
    let mut matching = invocations.into_iter().filter(|invocation| {
        plain_lint_scope(invocation).is_some_and(|(_, token)| {
            token == component
                || token == homeboy_engine_primitives::shell::quote_args(&[component.to_string()])
        })
    });
    let invocation = matching.next()?;
    matching
        .next()
        .is_none()
        .then(|| format!("{invocation} --fix"))
}

fn guarded_lint_invocations(program: &str) -> Option<Vec<&str>> {
    // Match the guard emitted by changed_path_guarded_gate, not arbitrary
    // compound shell. The literal-word grammar keeps separators inside quoted
    // values from being mistaken for control syntax.
    static GUARD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r#"^if git --no-optional-locks diff --quiet --no-renames {LITERAL_WORD} -- {LITERAL_WORD}; then :; else changed=\$\?; if \[ "\$changed" -gt 1 \]; then exit "\$changed"; fi; (?P<lint>{LITERAL_WORD}(?: {LITERAL_WORD})*) \|\| exit \$\?; fi"#
        )).unwrap()
    });
    let mut rest = program.strip_prefix("( ")?.strip_suffix(" )")?;
    let mut invocations = Vec::new();
    loop {
        let guard = GUARD.captures(rest)?;
        let lint = guard.name("lint")?.as_str();
        if plain_lint_is_scoped(lint) != Some(true) {
            return None;
        }
        invocations.push(lint);
        rest = &rest[guard.get(0)?.end()..];
        if rest.is_empty() {
            return Some(invocations);
        }
        rest = rest.strip_prefix("; ")?;
    }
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
            for source in input_sources
                .iter_mut()
                .filter(|source| source.visibility == visibility && source.sha256 == declared)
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
            assert!(is_lint_gate(declared));
            assert!(is_lint_gate(scoped));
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
            "homeboy review lint c --glob 'src/*.rs'",
            "homeboy review lint c -- --extra",
            "HOMEBOY_LINT_BASE=main homeboy review lint c",
        ] {
            assert!(is_lint_gate(unchanged), "{unchanged}");
            assert_eq!(cook_scoped_lint_gate(unchanged), None, "{unchanged}");
        }
        for opaque in [
            "homeboy review lint",
            "homeboy review lint --summary",
            "homeboy review test c",
            "homeboy lint c",
            "cargo clippy",
            "homeboy review lint c && cargo test",
            "cd plugins/c && homeboy review lint c",
            "homeboy review lint c > report.txt",
            "homeboy review lint c --path $(pwd)",
            "homeboy review lint c --path src/*.rs",
        ] {
            assert!(!is_lint_gate(opaque), "{opaque}");
            assert_eq!(cook_scoped_lint_gate(opaque), None, "{opaque}");
        }
    }
}
