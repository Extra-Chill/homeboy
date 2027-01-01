//! Read-once Git facts for a synchronous operation. The outermost scope owns
//! the answers; nested helpers participate without extending their lifetime.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Output;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Fact {
    Checkout,
    Remote,
    Peel,
    Ancestry,
}

type Key = (Fact, PathBuf, Vec<String>);
type Answers = HashMap<Key, Output>;

thread_local! {
    static ANSWERS: RefCell<Option<Answers>> = const { RefCell::new(None) };
}

/// Reuse fixed Git answers on this thread until this operation exits. This
/// guard should not span waits between operations or be sent to other threads.
#[must_use]
pub fn fixed_read_scope() -> impl Drop {
    struct Scope(bool, std::marker::PhantomData<std::rc::Rc<()>>);
    impl Drop for Scope {
        fn drop(&mut self) {
            if self.0 {
                ANSWERS.with(|slot| *slot.borrow_mut() = None);
            }
        }
    }
    let owns_scope = ANSWERS.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_some() {
            false
        } else {
            *slot = Some(HashMap::new());
            true
        }
    });
    Scope(owns_scope, std::marker::PhantomData)
}

/// Forget remote URLs at a boundary where another process could change Git
/// configuration, without discarding the fixed facts of a claimed checkout.
pub fn forget_remote_urls() {
    ANSWERS.with(|slot| {
        if let Some(answers) = slot.borrow_mut().as_mut() {
            answers.retain(|(fact, _, _), _| *fact != Fact::Remote);
        }
    });
}

fn full_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn peel(value: &str) -> bool {
    value
        .strip_suffix("^{commit}^{tree}")
        .or_else(|| value.strip_suffix("^{tree}"))
        .or_else(|| value.strip_suffix("^{commit}"))
        .is_some_and(full_oid)
}

fn fact(args: &[&str]) -> Option<Fact> {
    match args {
        ["rev-parse", "--absolute-git-dir" | "--git-dir" | "--show-toplevel" | "--is-inside-work-tree"]
        | ["rev-parse", "--path-format=absolute", "--git-path", "index"]
        | ["rev-parse", "--git-path", "index"] => Some(Fact::Checkout),
        ["remote", "get-url", ..] => Some(Fact::Remote),
        ["rev-parse", value]
        | ["rev-parse", "--verify", value]
        | ["rev-parse", "--verify", "--end-of-options", value]
            if peel(value) =>
        {
            Some(Fact::Peel)
        }
        ["merge-base", "--is-ancestor", a, b] | ["merge-base", "--is-ancestor", "--", a, b]
            if full_oid(a) && full_oid(b) =>
        {
            Some(Fact::Ancestry)
        }
        _ => None,
    }
}

pub(super) fn read(
    path: &Path,
    args: &[impl AsRef<std::ffi::OsStr>],
    env: &[(String, String)],
    run: impl FnOnce() -> crate::error::Result<Output>,
) -> crate::error::Result<Output> {
    if !ANSWERS.with(|slot| slot.borrow().is_some()) {
        return run();
    }
    let Some(args) = args
        .iter()
        .map(|arg| arg.as_ref().to_str())
        .collect::<Option<Vec<_>>>()
    else {
        return run();
    };
    // A private index, object directory, or transport override is a different
    // Git context. Leave explicitly overridden reads alone.
    let Some(fact) = fact(&args).filter(|_| env.is_empty()) else {
        return run();
    };
    let key = (
        fact,
        path.to_owned(),
        args.into_iter().map(str::to_owned).collect(),
    );
    if let Some(output) = ANSWERS.with(|slot| slot.borrow().as_ref()?.get(&key).cloned()) {
        return Ok(output);
    }
    let output = run()?;
    // Missing repositories or objects can appear later. Git's ordinary exit 1
    // for a negative ancestry/remote answer is not an execution error.
    if output.status.success()
        || (fact == Fact::Ancestry && output.status.code() == Some(1))
        || (fact == Fact::Remote && output.status.code() == Some(2))
    {
        ANSWERS.with(|slot| {
            if let Some(answers) = slot.borrow_mut().as_mut() {
                answers.insert(key, output.clone());
            }
        });
    }
    Ok(output)
}

pub(super) fn invalidate(args: &[&str]) {
    let clear = matches!(
        args,
        [
            "worktree",
            "add" | "move" | "remove" | "repair" | "prune",
            ..
        ] | ["init" | "clone" | "replace", ..]
    );
    let remotes = matches!(
        args,
        ["remote", "add" | "remove" | "rm" | "rename" | "set-url", ..]
    ) || matches!(args, ["config", arg, ..] if !matches!(*arg, "--get" | "--get-all" | "--get-regexp" | "--list"));
    let shallow = matches!(args, ["fetch" | "pull", ..])
        && args.iter().any(|arg| {
            matches!(*arg, "--unshallow" | "--update-shallow")
                || [
                    "--deepen",
                    "--depth",
                    "--shallow-since",
                    "--shallow-exclude",
                ]
                .iter()
                .any(|flag| {
                    arg == flag
                        || arg
                            .strip_prefix(flag)
                            .is_some_and(|rest| rest.starts_with('='))
                })
        });
    if clear || remotes || shallow {
        ANSWERS.with(|slot| {
            if let Some(answers) = slot.borrow_mut().as_mut() {
                answers.retain(|(fact, _, _), _| {
                    !(clear
                        || remotes && *fact == Fact::Remote
                        || shallow && *fact == Fact::Ancestry)
                });
            }
        });
    }
}
