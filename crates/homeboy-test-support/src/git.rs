//! Git fixtures shared by tests; repository topology stays at the call site.

use std::path::Path;
use std::process::{Command, Output};

pub struct GitFixture<'a> {
    repo: &'a Path,
    identity: Option<(&'static str, &'static str)>,
}

impl<'a> GitFixture<'a> {
    /// Use the caller's environment and repository configuration unchanged.
    pub fn new(repo: &'a Path) -> Self {
        Self {
            repo,
            identity: None,
        }
    }

    pub fn with_identity(repo: &'a Path, name: &'static str, email: &'static str) -> Self {
        Self {
            repo,
            identity: Some((name, email)),
        }
    }

    pub fn execute(&self, args: &[&str]) -> Output {
        self.try_execute(args).expect("git fixture command")
    }

    pub fn succeeds(&self, args: &[&str]) -> bool {
        self.try_execute(args)
            .is_ok_and(|output| output.status.success())
    }

    pub fn optional_output(&self, args: &[&str]) -> Option<String> {
        let output = self.try_execute(args).ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    pub fn output(&self, args: &[&str]) -> String {
        let output = self.execute(args);
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    pub fn run(&self, args: &[&str]) {
        self.output(args);
    }

    pub fn execute_with_env(
        &self,
        args: &[&str],
        env: &[(&str, impl AsRef<std::ffi::OsStr>)],
    ) -> Output {
        self.try_execute_with_env(args, env)
            .expect("git fixture command")
    }

    pub fn try_execute(&self, args: &[&str]) -> std::io::Result<Output> {
        self.try_execute_with_env(args, &[] as &[(&str, &str)])
    }

    fn try_execute_with_env(
        &self,
        args: &[&str],
        env: &[(&str, impl AsRef<std::ffi::OsStr>)],
    ) -> std::io::Result<Output> {
        let mut command = Command::new("git");
        command.current_dir(self.repo);
        // A leading `-c` identity is a default: repository config is outranked,
        // but a caller's own later `-c user.*` (e.g. a Cook author) still wins.
        if let Some((name, email)) = self.identity {
            command
                .arg("-c")
                .arg(format!("user.name={name}"))
                .arg("-c")
                .arg(format!("user.email={email}"));
        }
        command.args(args);
        command
            .envs(env.iter().map(|(key, value)| (key, value.as_ref())))
            .output()
    }
}

/// Initialize a main-branch repository with a deterministic local identity.
pub fn init(repo: impl AsRef<Path>) {
    let repo = repo.as_ref();
    std::fs::create_dir_all(repo).expect("git fixture directory");
    run(repo, &["init", "-q", "-b", "main"]);
    run(repo, &["config", "user.name", "Homeboy Test"]);
    run(repo, &["config", "user.email", "homeboy@example.com"]);
}

/// Create an empty temporary main-branch repository.
pub fn repo() -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("git fixture tempdir");
    init(temp.path());
    temp
}

/// Run git without overriding caller configuration, panicking with failure evidence.
pub fn output(repo: impl AsRef<Path>, args: &[&str]) -> String {
    let output = GitFixture::new(repo.as_ref()).execute(args);
    assert!(
        output.status.success(),
        "git {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

pub fn run(repo: impl AsRef<Path>, args: &[&str]) {
    output(repo, args);
}

pub fn head(repo: impl AsRef<Path>) -> String {
    output(repo, &["rev-parse", "HEAD"])
}

pub fn commit_all(repo: impl AsRef<Path>, message: &str) {
    run(&repo, &["add", "."]);
    run(repo, &["commit", "-q", "-m", message]);
}

/// Write and stage only the named file, preserving other staged changes.
pub fn commit_file(repo: impl AsRef<Path>, name: &str, contents: &str, message: &str) {
    let repo = repo.as_ref();
    let file = repo.join(name);
    std::fs::create_dir_all(file.parent().expect("fixture parent")).expect("fixture directory");
    std::fs::write(file, contents).expect("fixture file");
    run(repo, &["add", name]);
    run(repo, &["commit", "-q", "-m", message]);
}
