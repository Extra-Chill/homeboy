//! Read-only discovery of release cascade edges from inventory declarations.

use std::collections::{BTreeMap, BTreeSet};

use homeboy_core::component::{self, Component, DependencyStackEdge};
use homeboy_core::deps::{self, DependencyDeclaration};
use homeboy_core::error::{Error, Result};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub(super) struct CascadeEdge {
    pub(super) declaration: DependencyStackEdge,
    pub(super) pins: Vec<DependencyDeclaration>,
    pub(super) upstream_candidates: BTreeSet<String>,
    pub(super) conflicting_declarations: bool,
}

pub(super) struct CascadeGraph {
    pub(super) components: BTreeMap<String, Component>,
    pub(super) nodes: Vec<(String, Vec<CascadeEdge>)>,
}

pub(super) fn discover(root: Component) -> Result<CascadeGraph> {
    let root_id = root.id.clone();
    let mut components: BTreeMap<_, _> = component::list()?
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect();
    components.insert(root_id.clone(), root);

    let mut snapshots = BTreeMap::new();
    let mut owners: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (id, component) in &components {
        let snapshot = deps::dependency_declarations(component)?;
        for identity in &snapshot.identities {
            owners
                .entry(identity.clone())
                .or_default()
                .insert(id.clone());
        }
        snapshots.insert(id.clone(), snapshot);
    }

    let mut edges = BTreeMap::new();
    let mut explicit_pins: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for edge in components
        .values()
        .flat_map(|component| &component.dependency_stack)
    {
        explicit_pins
            .entry((edge.downstream.clone(), edge.package.clone()))
            .or_default()
            .insert(edge.upstream.clone());
    }
    for component in components.values() {
        for edge in &component.dependency_stack {
            let candidates =
                explicit_pins[&(edge.downstream.clone(), edge.package.clone())].clone();
            let pins = snapshots
                .get(&edge.downstream)
                .into_iter()
                .flat_map(|s| &s.packages)
                .filter(|pin| pin.package.name == edge.package)
                .cloned()
                .collect();
            insert_edge(&mut edges, edge.clone(), pins, candidates);
        }
    }
    for (downstream, snapshot) in &snapshots {
        for pin in &snapshot.packages {
            if pin.package.constraint.is_none()
                || explicit_pins.contains_key(&(downstream.clone(), pin.package.name.clone()))
            {
                continue;
            }
            let Some(candidates) = owners.get(&pin.package.name) else {
                continue;
            };
            for upstream in candidates.iter().filter(|id| *id != downstream) {
                insert_edge(
                    &mut edges,
                    DependencyStackEdge {
                        upstream: upstream.clone(),
                        downstream: downstream.clone(),
                        package: pin.package.name.clone(),
                        ..Default::default()
                    },
                    vec![pin.clone()],
                    candidates.clone(),
                );
            }
        }
    }
    let nodes = ordered_nodes(&root_id, edges.into_values().collect())?;
    Ok(CascadeGraph { components, nodes })
}

fn insert_edge(
    edges: &mut BTreeMap<(String, String, String), CascadeEdge>,
    declaration: DependencyStackEdge,
    pins: Vec<DependencyDeclaration>,
    upstream_candidates: BTreeSet<String>,
) {
    let key = (
        declaration.upstream.clone(),
        declaration.downstream.clone(),
        declaration.package.clone(),
    );
    match edges.entry(key) {
        std::collections::btree_map::Entry::Occupied(mut entry) => {
            let edge = entry.get_mut();
            edge.conflicting_declarations |= edge.declaration != declaration;
            for pin in pins {
                if !edge.pins.contains(&pin) {
                    edge.pins.push(pin);
                }
            }
        }
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(CascadeEdge {
                declaration,
                pins,
                upstream_candidates,
                conflicting_declarations: false,
            });
        }
    }
}

fn ordered_nodes(root: &str, edges: Vec<CascadeEdge>) -> Result<Vec<(String, Vec<CascadeEdge>)>> {
    let mut reachable = BTreeSet::from([root.to_string()]);
    loop {
        let before = reachable.len();
        for edge in &edges {
            if reachable.contains(&edge.declaration.upstream) {
                reachable.insert(edge.declaration.downstream.clone());
            }
        }
        if reachable.len() == before {
            break;
        }
    }
    let mut incoming: BTreeMap<_, Vec<_>> =
        reachable.into_iter().map(|id| (id, Vec::new())).collect();
    for edge in edges {
        if incoming.contains_key(&edge.declaration.upstream) {
            incoming
                .get_mut(&edge.declaration.downstream)
                .expect("reachable downstream")
                .push(edge);
        }
    }
    let mut ordered = Vec::new();
    let mut emitted = BTreeSet::new();
    while !incoming.is_empty() {
        let Some((id, _)) = incoming.iter().find(|(_, edges)| {
            edges
                .iter()
                .all(|edge| emitted.contains(&edge.declaration.upstream))
        }) else {
            return Err(Error::invalid_argument(
                "cascade",
                format!(
                    "Dependency cycle prevents ordering: {}",
                    incoming.keys().cloned().collect::<Vec<_>>().join(", ")
                ),
            ));
        };
        let id = id.clone();
        let edges = incoming.remove(&id).expect("selected node");
        emitted.insert(id.clone());
        ordered.push((id, edges));
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(upstream: &str, downstream: &str) -> CascadeEdge {
        CascadeEdge {
            declaration: DependencyStackEdge {
                upstream: upstream.into(),
                downstream: downstream.into(),
                ..Default::default()
            },
            pins: Vec::new(),
            upstream_candidates: BTreeSet::new(),
            conflicting_declarations: false,
        }
    }

    #[test]
    fn orders_uneven_diamond_and_rejects_reachable_cycle() {
        let edges = vec![
            edge("root", "a"),
            edge("root", "z"),
            edge("a", "b"),
            edge("z", "b"),
            edge("b", "leaf"),
            edge("other", "leaf"),
        ];
        let nodes = ordered_nodes("root", edges.clone()).unwrap();
        assert_eq!(
            nodes.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            ["root", "a", "z", "b", "leaf"]
        );
        assert_eq!(nodes[3].1.len(), 2);
        assert_eq!(nodes[4].1.len(), 1);
        assert!(ordered_nodes("root", [edges, vec![edge("leaf", "root")]].concat()).is_err());
    }
}
