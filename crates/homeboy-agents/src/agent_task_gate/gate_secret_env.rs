//! Declared test secret names for the components a gate actually tests.
//!
//! A Cook admits one component, but on a monorepo its gate may test a
//! different, nested component (`homeboy review test extrachill-events`, or
//! `( cd plugins/extrachill-events && homeboy review test )`). The runner only
//! materializes, and the gate child only receives, the secret names this
//! function returns, so it must cover every tested component (#19187).
//!
//! Only names some relevant component's test extension declares are produced;
//! values are never read here.
//!
//! The same command scan also reports the directories the gates operate in,
//! so Lab dependency hydration installs only what the gates need (#19774).

use std::collections::BTreeSet;
use std::path::{Component as PathPart, Path, PathBuf};

use homeboy_core::component::Component;

/// Union of the declared `test.secret_env` names of the admitted component and
/// every component the gate commands target.
///
/// Each gate command is an argv: either a direct `homeboy ... test [<id>]`
/// invocation or a shell program (`sh -c '<script>'`). Shell programs are
/// scanned for simple `homeboy [review] test` commands, honouring `cd <dir>`
/// (scoped to `( ... )` subshells) so a component addressed by directory
/// resolves at that directory. Directories outside `cwd` are ignored.
/// Unresolvable components contribute no names; the gate reports its own
/// error as before.
pub fn gate_test_secret_env_names<'a>(
    admitted: Option<&Component>,
    cwd: &Path,
    gate_argvs: impl IntoIterator<Item = &'a [String]>,
) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut add = |component: Option<&Component>| {
        if let Some(component) = component {
            names.extend(
                homeboy_core::extension::test::declared_secret_env_names(component)
                    .unwrap_or_default(),
            );
        }
    };
    add(admitted);
    for argv in gate_argvs {
        for target in gate_review_targets(cwd, argv, false) {
            add(target.resolve(cwd).as_ref());
        }
    }
    names.into_iter().collect()
}

/// A component a gate's `homeboy test` invocation addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GateReviewTarget {
    /// `homeboy review test <id>` (resolved from the gate tree, then registry).
    Id(String),
    /// The component at a directory (`cd <dir> && homeboy review test`, or
    /// `--path <dir>`).
    Directory(PathBuf),
}

impl GateReviewTarget {
    pub(super) fn resolve(&self, cwd: &Path) -> Option<Component> {
        match self {
            Self::Directory(dir) => resolve_at(dir),
            Self::Id(id) => {
                let candidate = cwd.join(id);
                if contained(cwd, &candidate) && candidate.join("homeboy.json").is_file() {
                    return resolve_at(&candidate);
                }
                std::iter::once(cwd.to_path_buf())
                    .chain(homeboy_core::component::nested_portable_directories(cwd))
                    .find_map(|dir| {
                        homeboy_core::component::try_discover_from_portable(&dir)
                            .ok()
                            .flatten()
                            .filter(|component| &component.id == id)
                    })
                    .or_else(|| {
                        homeboy_core::component::resolve_effective(Some(id), None, None).ok()
                    })
            }
        }
    }
}

fn resolve_at(dir: &Path) -> Option<Component> {
    homeboy_core::component::resolve_effective(None, Some(&dir.to_string_lossy()), None).ok()
}

/// The components a gate tests, optionally including lint targets.
pub(super) fn gate_review_targets(
    cwd: &Path,
    argv: &[String],
    include_lint: bool,
) -> Vec<GateReviewTarget> {
    let mut targets = Vec::new();
    visit_gate_commands(cwd, argv, &mut |dir, words| {
        let Some((start, _)) = review_subcommand(words, include_lint) else {
            return;
        };
        if let Some(target) = command_target(cwd, dir, &words[start..]) {
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    });
    targets
}

/// Whether a shell gate invokes `homeboy review test`, including inside a
/// generated changed-path guard.
pub(crate) fn is_component_review_test(program: &str) -> bool {
    let mut found = false;
    scan_script(Path::new("."), program, &mut |_, words| {
        found |= review_subcommand(words, false).is_some_and(|(_, review)| review);
    });
    found
}

/// Extension overrides named in this gate, not in the rest of the gate batch.
pub(super) fn command_extension_ids(argv: &[String]) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    visit_gate_commands(Path::new("."), argv, &mut |_, words| {
        if words
            .first()
            .is_none_or(|word| program_name(word) != "homeboy")
        {
            return;
        }
        let mut args = words[1..]
            .iter()
            .map(String::as_str)
            .take_while(|arg| *arg != "--");
        while let Some(arg) = args.next() {
            if let Some(id) = match arg {
                "--extension" => args.next(),
                _ => arg.strip_prefix("--extension="),
            } {
                ids.insert(id.to_owned());
            }
        }
    });
    ids
}

/// Flags whose value is the directory a command operates in
/// (`composer --working-dir=<dir>`, `pnpm --dir <dir>`, `make -C <dir>`).
const DIRECTORY_FLAGS: [&str; 6] = [
    "--working-dir",
    "--dir",
    "--cwd",
    "--prefix",
    "--path",
    "-C",
];

/// The directories the gate commands operate in, relative to the
/// `workspace_root` they run from, with the programs each runs there.
/// `cd <dir>` and directory flags move a command below the root. A directory
/// this cannot resolve (an expansion, `cd` with no operand, a path outside the
/// workspace) is the workspace root, which scopes nothing out.
///
/// `None` when no command leaves the root: the gates give no path signal, so
/// the caller keeps its unscoped behavior.
pub fn gate_dependency_scopes<'a>(
    workspace_root: &Path,
    gate_argvs: impl IntoIterator<Item = &'a [String]>,
) -> Option<Vec<homeboy_core::deps::DependencyScope>> {
    let workspace_root = normalize(workspace_root);
    let mut scopes = std::collections::BTreeMap::<PathBuf, BTreeSet<String>>::new();
    let mut path_signal = false;
    for argv in gate_argvs {
        visit_gate_commands(&workspace_root, argv, &mut |dir, words| {
            let Some(program) = words.first() else {
                return;
            };
            let dir = directory_flag(words)
                .map(|flag| normalize(&dir.join(flag)))
                .unwrap_or_else(|| dir.to_path_buf());
            path_signal |= dir != workspace_root;
            let resolved =
                !dir.to_string_lossy().contains(['$', '`']) && contained(&workspace_root, &dir);
            let relative = dir
                .strip_prefix(&workspace_root)
                .ok()
                .filter(|_| resolved)
                .map(Path::to_path_buf)
                .unwrap_or_default();
            scopes
                .entry(relative)
                .or_default()
                .insert(program_name(program).to_string());
        });
    }
    path_signal.then(|| {
        scopes
            .into_iter()
            .map(
                |(relative_dir, programs)| homeboy_core::deps::DependencyScope {
                    relative_dir,
                    programs,
                },
            )
            .collect()
    })
}

fn directory_flag(words: &[String]) -> Option<&str> {
    words.iter().enumerate().skip(1).find_map(|(index, word)| {
        DIRECTORY_FLAGS.iter().find_map(|flag| {
            word.strip_prefix(flag)
                .and_then(|rest| rest.strip_prefix('='))
                .or_else(|| {
                    (word == flag)
                        .then(|| words.get(index + 1).map(String::as_str))
                        .flatten()
                })
        })
    })
}

/// Visit each simple command a gate argv runs with the directory it runs in.
/// Shell programs (`sh -c '<script>'`) are split into simple commands,
/// honouring `cd <dir>` scoped to `( ... )` subshells; any other argv is one
/// command run from `cwd`.
fn visit_gate_commands(cwd: &Path, argv: &[String], visit: &mut dyn FnMut(&Path, &[String])) {
    match shell_script(argv) {
        Some(script) => {
            let (script, _) = crate::shell_heredoc::split_heredocs(script);
            scan_script(cwd, &script, visit);
        }
        None => visit(cwd, argv),
    }
}

fn shell_script(argv: &[String]) -> Option<&str> {
    let program = program_name(argv.first()?);
    if !matches!(program, "sh" | "bash" | "dash" | "zsh") {
        return None;
    }
    let flag = argv
        .iter()
        .skip(1)
        .position(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('c'))?;
    argv.get(flag + 2).map(String::as_str)
}

fn program_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Op(&'static str),
}

/// Tokenize a shell program into words and the control operators that
/// separate simple commands. Expansions are kept literal; anything this does
/// not understand only yields fewer targets.
fn tokenize(script: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = script.chars().peekable();
    let flush = |tokens: &mut Vec<Token>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            tokens.push(Token::Word(std::mem::take(word)));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => {
                            if let Some(next) = chars.next() {
                                word.push(next);
                            }
                        }
                        c => word.push(c),
                    }
                }
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    if next != '\n' {
                        in_word = true;
                        word.push(next);
                    }
                }
            }
            '#' if !in_word => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
                tokens.push(Token::Op(";"));
            }
            c if c.is_whitespace() && c != '\n' => flush(&mut tokens, &mut word, &mut in_word),
            '\n' | ';' | '(' | ')' | '&' | '|' => {
                flush(&mut tokens, &mut word, &mut in_word);
                let op = match c {
                    '(' => "(",
                    ')' => ")",
                    '&' if chars.peek() == Some(&'&') => {
                        chars.next();
                        "&&"
                    }
                    '|' if chars.peek() == Some(&'|') => {
                        chars.next();
                        "||"
                    }
                    '|' => "|",
                    _ => ";",
                };
                tokens.push(Token::Op(op));
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    flush(&mut tokens, &mut word, &mut in_word);
    tokens
}

/// Project the commands that need eager hydration from Cook's generated
/// changed-component loop. Only review lint/test can hydrate themselves if a
/// previous branch changes their scope after this probe. Fall back to the
/// original program for arbitrary branches (e.g. component-owned defaults).
pub(super) fn changed_component_hydration_commands(cwd: &Path, argv: &[String]) -> Option<String> {
    use Token::{Op, Word};
    let tokens = tokenize(shell_script(argv)?);
    let mut remaining = tokens.strip_prefix(&[Op("(")])?.strip_suffix(&[Op(")")])?;
    let mut commands = Vec::new();
    let failure_guard =
        tokenize("then :; else changed=$?; if [ \"$changed\" -gt 1 ]; then exit \"$changed\"; fi;");
    let branch_end = tokenize("|| exit $?; fi");
    while !remaining.is_empty() {
        let [Word(if_word), Word(git), diff_args @ ..] = remaining else {
            return None;
        };
        let diff_args = diff_args
            .strip_prefix(&[Word("--no-optional-locks".into())])
            .unwrap_or(diff_args);
        let [Word(diff), Word(quiet), Word(no_renames), Word(base), Word(separator), Word(pathspec), Op(";"), rest @ ..] =
            diff_args
        else {
            return None;
        };
        if [if_word, git, diff, quiet, no_renames, separator].map(String::as_str)
            != ["if", "git", "diff", "--quiet", "--no-renames", "--"]
            || !matches!(base.len(), 40 | 64)
            || !base.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let path = pathspec.strip_prefix(":(literal)")?;
        if path.is_empty()
            || !Path::new(path)
                .components()
                .all(|part| matches!(part, PathPart::Normal(_) | PathPart::CurDir))
        {
            return None;
        }
        let branch = rest.strip_prefix(failure_guard.as_slice())?;
        let end = branch
            .windows(branch_end.len())
            .position(|tokens| tokens == branch_end)?;
        let body = &branch[..end];
        let review = matches!(body,
            [Word(command), Word(placement), Word(local), Word(review), Word(check), args @ ..]
            if command == "homeboy" && placement == "--placement" && local == "local"
                && review == "review" && matches!(check.as_str(), "lint" | "test")
                && args.iter().all(|token| matches!(token, Word(_))))
            || matches!(body,
            [Word(assignment), Word(command), Word(placement), Word(local), Word(review), Word(check), args @ ..]
            if assignment.strip_prefix("HOMEBOY_LINT_BASE=") == Some(base.as_str())
                && command == "homeboy" && placement == "--placement" && local == "local"
                && review == "review" && check == "lint"
                && args.iter().all(|token| matches!(token, Word(_))));
        let scoped_review = review && body.windows(2).any(|pair| {
            matches!(pair, [Word(flag), Word(value)] if flag == "--path" && value == path)
        });
        if !scoped_review {
            return None;
        }
        if !homeboy_core::git::run_git_output(
            cwd,
            &[
                "--no-optional-locks",
                "diff",
                "--quiet",
                "--no-renames",
                base,
                "--",
                pathspec,
            ],
            "scope Cook gate dependency hydration",
        )
        .is_ok_and(|output| output.status.success())
        {
            commands.push(path);
            commands.extend(body.iter().filter_map(|token| match token {
                Word(word) => Some(word.as_str()),
                Op(_) => None,
            }));
        }
        remaining = &branch[end + branch_end.len()..];
        if !remaining.is_empty() {
            remaining = remaining.strip_prefix(&[Op(";")])?;
        }
    }
    Some(commands.join(" "))
}

fn scan_script(cwd: &Path, script: &str, visit: &mut dyn FnMut(&Path, &[String])) {
    let mut dir = cwd.to_path_buf();
    let mut subshells = Vec::new();
    let mut words = Vec::new();
    for token in tokenize(script) {
        match token {
            Token::Word(word) => words.push(word),
            Token::Op(op) => {
                simple_command(&mut dir, &std::mem::take(&mut words), visit);
                match op {
                    "(" => subshells.push(dir.clone()),
                    ")" => {
                        if let Some(outer) = subshells.pop() {
                            dir = outer;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    simple_command(&mut dir, &words, visit);
}

fn simple_command(dir: &mut PathBuf, words: &[String], visit: &mut dyn FnMut(&Path, &[String])) {
    let mut words = words;
    loop {
        let Some(start) = super::gate_runtime::command_word_index(words) else {
            return;
        };
        words = &words[start..];
        if !matches!(words[0].as_str(), "exec" | "env" | "command" | "time") {
            break;
        }
        words = &words[1..];
    }
    let Some(program) = words.first() else {
        return;
    };
    if program == "cd" || program == "pushd" {
        // `cd` with no operand (or `-`) leaves the gate tree; stop resolving
        // directory-addressed targets until the subshell ends.
        match words.get(1).filter(|arg| !arg.starts_with('-')) {
            Some(target) => *dir = normalize(&dir.join(target)),
            None => *dir = PathBuf::new(),
        }
        return;
    }
    visit(dir, words);
}

/// Target of one test or lint command, excluding runner passthrough arguments.
fn command_target(cwd: &Path, dir: &Path, args: &[String]) -> Option<GateReviewTarget> {
    let args = args.split(|arg| arg == "--").next()?;
    let path = args.iter().enumerate().find_map(|(index, arg)| {
        arg.strip_prefix("--path=").map(str::to_string).or_else(|| {
            (arg == "--path")
                .then(|| args.get(index + 1).cloned())
                .flatten()
        })
    });
    let id = args.first().filter(|arg| !arg.starts_with('-')).cloned();
    let in_tree = |path: PathBuf| contained(cwd, &path).then_some(path);
    match (path, id) {
        (Some(path), _) => in_tree(normalize(&dir.join(path))).map(GateReviewTarget::Directory),
        (None, Some(id)) => Some(GateReviewTarget::Id(id)),
        (None, None) => in_tree(dir.to_path_buf()).map(GateReviewTarget::Directory),
    }
}

/// Return the arguments' start and whether the command uses `review`.
fn review_subcommand(words: &[String], include_lint: bool) -> Option<(usize, bool)> {
    if program_name(words.first()?) != "homeboy" {
        return None;
    }
    let matches_check = |word: &String| word == "test" || (include_lint && word == "lint");
    let mut previous_flag = false;
    for (index, word) in words.iter().enumerate().skip(1) {
        if word == "review" && words.get(index + 1).is_some_and(matches_check) {
            return Some((index + 2, true));
        }
        if matches_check(word) {
            return Some((index + 1, false));
        }
        if word.starts_with('-') {
            previous_flag = !word.contains('=');
        } else if previous_flag {
            previous_flag = false;
        } else {
            break;
        }
    }
    None
}

/// Lexical normalization; no filesystem access, so `..` cannot escape `cwd`
/// through containment checks.
fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            PathPart::CurDir => {}
            PathPart::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized
}

fn contained(cwd: &Path, path: &Path) -> bool {
    !path.as_os_str().is_empty() && normalize(path).starts_with(normalize(cwd))
}

#[cfg(test)]
#[path = "gate_secret_env_tests.rs"]
mod tests;
