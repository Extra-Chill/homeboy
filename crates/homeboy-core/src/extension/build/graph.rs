//! Build a resolved dependency graph with a bounded, completion-driven ready queue.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::mpsc;

use super::{cache, execute_build_node, BuildOutput, Component, Error, Result};
use homeboy_core::paths::canonical_or_normalized_local_path;

#[derive(Default)]
struct Graph {
    nodes: BTreeMap<PathBuf, Component>,
    remaining: BTreeMap<PathBuf, usize>,
    dependents: BTreeMap<PathBuf, Vec<PathBuf>>,
    ready: BTreeSet<PathBuf>,
}

impl Graph {
    // One node per canonical path, even when no content key is available.
    fn visit(&mut self, component: &Component) -> Result<()> {
        let path = canonical_or_normalized_local_path(&component.local_path);
        if self.nodes.contains_key(&path) {
            return Ok(());
        }
        self.nodes.insert(path.clone(), component.clone());
        let dependencies = cache::dependencies(component)?;
        self.remaining.insert(path.clone(), dependencies.len());
        if dependencies.is_empty() {
            self.ready.insert(path.clone());
        }
        for dependency in dependencies {
            self.dependents
                .entry(canonical_or_normalized_local_path(&dependency.local_path))
                .or_default()
                .push(path.clone());
            self.visit(&dependency)?;
        }
        Ok(())
    }

    fn complete(&mut self, path: &PathBuf) {
        for dependent in self.dependents.remove(path).into_iter().flatten() {
            let remaining = self.remaining.get_mut(&dependent).expect("graph node");
            *remaining -= 1;
            if *remaining == 0 {
                self.ready.insert(dependent);
            }
        }
    }
}

type GraphOutcome = std::result::Result<BTreeMap<PathBuf, BuildOutput>, (Box<BuildOutput>, i32)>;

pub(super) fn build(components: &[Component], changed_since: Option<&str>) -> Result<GraphOutcome> {
    // Resolve and validate the entire DAG before running any recipe.
    let mut graph = Graph::default();
    for component in components {
        cache::validate_graph(component)?;
        graph.visit(component)?;
    }
    let lanes = std::env::var("HOMEBOY_BUILD_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(3)
        .clamp(1, 32);

    std::thread::scope(|scope| {
        let (send, receive) = mpsc::channel();
        let mut running = 0;
        let mut outputs = BTreeMap::new();
        loop {
            // Process already-reported completions before assigning more work.
            // On failure, leaving the scope joins in-flight work without dispatching more.
            let completion = if running > 0 {
                receive.try_recv().ok()
            } else {
                None
            };
            let (path, result) = if let Some(completion) = completion {
                completion
            } else if let Some(path) = (running < lanes).then(|| graph.ready.pop_first()).flatten()
            {
                let component = graph.nodes.remove(&path).expect("ready graph node");
                let send = send.clone();
                scope.spawn(move || {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        execute_build_node(&component, changed_since, false)
                    }))
                    .unwrap_or_else(|_| {
                        Err(Error::validation_invalid_argument(
                            "build",
                            "Build worker panicked",
                            None,
                            None,
                        ))
                    });
                    let _ = send.send((path, result));
                });
                running += 1;
                continue;
            } else if running > 0 {
                receive.recv().expect("running build reports completion")
            } else if graph.nodes.is_empty() {
                return Ok(Ok(outputs));
            } else {
                return Err(Error::validation_invalid_argument(
                    "build.dependencies",
                    "Dependency cycle",
                    None,
                    None,
                ));
            };
            running -= 1;
            let (output, code) = result?;
            if !output.success {
                return Ok(Err((Box::new(output), code)));
            }
            graph.complete(&path);
            outputs.insert(path, output);
        }
    })
}
