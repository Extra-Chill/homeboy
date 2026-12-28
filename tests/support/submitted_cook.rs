use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// Ends a Cook submitted without `--wait`, then stops the fixture daemon.
///
/// A stopping daemon leaves running step children to its successor, and a
/// fixture daemon has none. Create this before submitting and after the
/// fixture directories, so it also runs first when an assertion fails.
pub(super) struct SubmittedCook<'a, F: Fn() -> Command> {
    pub(super) cook_id: &'a str,
    /// A path argument on the step that identifies this fixture, even when
    /// the repository is passed as a component ID rather than a path.
    pub(super) scope: (&'a str, &'a Path),
    /// A Homeboy command bound to the fixture's home.
    pub(super) command: F,
}

impl<F: Fn() -> Command> SubmittedCook<'_, F> {
    /// Every process whose argv names this Cook and this fixture, by `ps`: the
    /// step's shell wrapper and the Cook it runs.
    fn step_processes(&self) -> Vec<String> {
        let output = Command::new("ps")
            .args(["-axww", "-o", "pid=,command="])
            .output()
            .expect("list processes");
        assert!(output.status.success(), "{output:?}");
        let (scope_flag, scope_path) = self.scope;
        let scope_path = scope_path.to_str().expect("fixture scope path");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| {
                let argv = line.split_whitespace().collect::<Vec<_>>();
                let names = |flag, value| argv.windows(2).any(|pair| pair == [flag, value]);
                names("--cook-id", self.cook_id) && names(scope_flag, scope_path)
            })
            .map(str::to_owned)
            .collect()
    }

    fn wait_for_step_exit(&self) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let alive = self.step_processes();
            if alive.is_empty() || Instant::now() >= deadline {
                return alive;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl<F: Fn() -> Command> Drop for SubmittedCook<'_, F> {
    fn drop(&mut self) {
        let cancel = (self.command)()
            .args(["agent-task", "cancel", self.cook_id])
            .output();
        let mut alive = self.wait_for_step_exit();
        let stop = (self.command)().args(["daemon", "stop"]).output();
        if alive.is_empty() {
            // A step the daemon was spawning during the cancellation.
            alive = self.wait_for_step_exit();
        }
        if !alive.is_empty() {
            let message = format!(
                "Cook {} outlived its test: {alive:#?}\ncancel: {cancel:?}\nstop: {stop:?}",
                self.cook_id
            );
            // A second panic while unwinding would abort the test binary.
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}
