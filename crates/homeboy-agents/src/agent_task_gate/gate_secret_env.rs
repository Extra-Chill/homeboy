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
    admitted_component_id: Option<&str>,
    cwd: &Path,
    gate_argvs: impl IntoIterator<Item = &'a [String]>,
) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut add = |component: Option<Component>| {
        if let Some(component) = component {
            names.extend(
                homeboy_core::extension::test::declared_secret_env_names(&component)
                    .unwrap_or_default(),
            );
        }
    };
    add(homeboy_core::component::resolve_effective(
        admitted_component_id,
        Some(&cwd.to_string_lossy()),
        None,
    )
    .ok());
    for argv in gate_argvs {
        for target in gate_test_targets(cwd, argv) {
            add(target.resolve(cwd));
        }
    }
    names.into_iter().collect()
}

/// A component a gate's `homeboy test` invocation addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GateTestTarget {
    /// `homeboy review test <id>` (resolved from the gate tree, then registry).
    Id(String),
    /// The component at a directory (`cd <dir> && homeboy review test`, or
    /// `--path <dir>`).
    Directory(PathBuf),
}

impl GateTestTarget {
    fn resolve(&self, cwd: &Path) -> Option<Component> {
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

/// The `homeboy test` targets one gate argv names.
pub(crate) fn gate_test_targets(cwd: &Path, argv: &[String]) -> Vec<GateTestTarget> {
    let mut targets = Vec::new();
    visit_gate_commands(cwd, argv, &mut |dir, words| {
        command_targets(cwd, dir, words, &mut targets)
    });
    targets
}

/// Whether a shell gate invokes `homeboy review test`, including inside a
/// generated changed-path guard.
pub(crate) fn is_component_review_test(program: &str) -> bool {
    let mut found = false;
    scan_script(Path::new("."), program, &mut |_, words| {
        found |= test_subcommand(words).is_some_and(|(_, review)| review);
    });
    found
}

/// Extensions explicitly selected by a test gate, including replayed gates.
pub fn gate_test_extension_ids<'a>(programs: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut ids = BTreeSet::new();
    for program in programs {
        scan_script(Path::new("."), program, &mut |_, words| {
            let Some(args) = test_command_args(words) else {
                return;
            };
            for (index, word) in args.iter().take_while(|word| *word != "--").enumerate() {
                let id = word.strip_prefix("--extension=").or_else(|| {
                    (word == "--extension")
                        .then(|| args.get(index + 1).map(String::as_str))
                        .flatten()
                });
                if let Some(id) = id.filter(|id| {
                    !id.is_empty()
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                }) {
                    ids.insert(id.to_string());
                }
            }
        });
    }
    ids.into_iter().collect()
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
        Some(script) => scan_script(cwd, script, visit),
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

/// Recognize explicit and older unmarked differential review gates. A compound
/// shell program might do other work, so only accept a single invocation.
pub(super) fn is_cook_base_diff_review(program: &str, base_sha: Option<&str>) -> bool {
    let tokens = tokenize(program.trim());
    let Some(words) = tokens
        .iter()
        .map(|token| match token {
            Token::Word(word) => Some(word.as_str()),
            Token::Op(_) => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let assignments = words
        .iter()
        .take_while(|word| {
            word.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty()
                    && !name.starts_with(|c: char| c.is_ascii_digit())
                    && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            })
        })
        .count();
    let [executable, args @ ..] = &words[assignments..] else {
        return false;
    };
    if program_name(executable) != "homeboy" || program.contains(['<', '>', '$', '`']) {
        return false;
    }
    let args = match args {
        ["--placement", _, rest @ ..] => rest,
        _ => args,
    };
    let ["review", "lint" | "test", args @ ..] = args else {
        return false;
    };
    let is_base = |value: &str| {
        value == super::lint_scope::COOK_BASE_SHA_PLACEHOLDER || base_sha == Some(value)
    };
    let args = args.split(|word| *word == "--").next().unwrap_or_default();
    args.windows(2)
        .any(|pair| pair[0] == "--changed-since" && is_base(pair[1]))
        || args
            .iter()
            .any(|arg| arg.strip_prefix("--changed-since=").is_some_and(is_base))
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
    let words: Vec<String> = words
        .iter()
        .skip_while(|word| {
            matches!(word.as_str(), "exec" | "env" | "command" | "time")
                || (word.contains('=') && !word.starts_with('-') && !word.starts_with('='))
        })
        .cloned()
        .collect();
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
    visit(dir, &words);
}

/// Targets of one `homeboy [global flags] [review] test [<id>] [--path <dir>]`
/// argv run from `dir`.
fn command_targets(cwd: &Path, dir: &Path, words: &[String], targets: &mut Vec<GateTestTarget>) {
    let Some(args) = test_command_args(words) else {
        return;
    };
    let path = args.iter().enumerate().find_map(|(index, arg)| {
        arg.strip_prefix("--path=").map(str::to_string).or_else(|| {
            (arg == "--path")
                .then(|| args.get(index + 1).cloned())
                .flatten()
        })
    });
    let id = args.first().filter(|arg| !arg.starts_with('-')).cloned();
    let in_tree = |path: PathBuf| contained(cwd, &path).then_some(path);
    let target = match (path, id) {
        (Some(path), _) => in_tree(normalize(&dir.join(path))).map(GateTestTarget::Directory),
        (None, Some(id)) => Some(GateTestTarget::Id(id)),
        (None, None) => in_tree(dir.to_path_buf()).map(GateTestTarget::Directory),
    };
    if let Some(target) = target.filter(|target| !targets.contains(target)) {
        targets.push(target);
    }
}

fn test_command_args(words: &[String]) -> Option<&[String]> {
    let (args_start, _) = test_subcommand(words)?;
    Some(&words[args_start..])
}

/// Return the arguments' start and whether the command is `review test`.
fn test_subcommand(words: &[String]) -> Option<(usize, bool)> {
    if program_name(words.first()?) != "homeboy" {
        return None;
    }
    let mut previous_flag = false;
    for (index, word) in words.iter().enumerate().skip(1) {
        if word == "review" && words.get(index + 1).is_some_and(|next| next == "test") {
            return Some((index + 2, true));
        }
        if word == "test" {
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
