//! Build graph derived from a plan: nodes, dependency edges, and a
//! dependency-first build order.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use pep508_rs::{Requirement, VerbatimUrl};

use crate::plan::{Plan, marker_environment};
use crate::requirements::canonicalize;

/// Python version assumed when re-evaluating markers on a plan that was not
/// produced by [`crate::plan::resolve`].
const DEFAULT_TARGET_PYTHON: &str = "3.12";

/// A dependency graph over the packages of a plan.
#[derive(Debug)]
pub struct BuildGraph {
    /// Canonical package name and version.
    nodes: Vec<(String, Version)>,
    /// Parent, child, and the PEP 508 requirement linking them.
    edges: Vec<(String, String, String)>,
}

impl BuildGraph {
    /// Build a graph from `plan`, re-parsing each package's requirements.
    ///
    /// Requirements whose markers do not apply to the M0 target are dropped.
    pub fn from_plan(plan: &Plan) -> Result<BuildGraph> {
        let environment = marker_environment(DEFAULT_TARGET_PYTHON)?;
        let mut nodes = Vec::with_capacity(plan.packages.len());
        let mut names = BTreeSet::new();
        for package in &plan.packages {
            let name = canonicalize(&package.name);
            ensure!(
                names.insert(name.clone()),
                "package {name} appears more than once in the plan"
            );
            nodes.push((name, package.version.clone()));
        }

        let mut edges = Vec::new();
        for package in &plan.packages {
            let parent = canonicalize(&package.name);
            for spec in &package.requires {
                let requirement: Requirement<VerbatimUrl> = spec
                    .parse()
                    .with_context(|| format!("parsing requirement `{spec}` of package {parent}"))?;
                if !requirement.evaluate_markers(&environment, &[]) {
                    continue;
                }
                let child = canonicalize(requirement.name.as_ref());
                ensure!(
                    names.contains(&child),
                    "package {parent} requires {child}, which is missing from the plan"
                );
                edges.push((parent.clone(), child, spec.clone()));
            }
        }
        Ok(BuildGraph { nodes, edges })
    }

    /// Return package names ordered so every dependency precedes its
    /// dependents.
    ///
    /// Fails when the graph contains a cycle, naming the cycle's packages.
    pub fn build_order(&self) -> Result<Vec<String>> {
        let mut dependents: BTreeMap<String, BTreeSet<String>> = self
            .nodes
            .iter()
            .map(|(name, _)| (name.clone(), BTreeSet::new()))
            .collect();
        for (parent, child, _) in &self.edges {
            dependents
                .entry(parent.clone())
                .or_default()
                .insert(child.clone());
        }
        let mut dependents_of: BTreeMap<String, BTreeSet<String>> = self
            .nodes
            .iter()
            .map(|(name, _)| (name.clone(), BTreeSet::new()))
            .collect();
        for (parent, children) in &dependents {
            for child in children {
                dependents_of
                    .entry(child.clone())
                    .or_default()
                    .insert(parent.clone());
            }
        }

        let mut remaining: BTreeMap<String, usize> = dependents
            .iter()
            .map(|(name, children)| (name.clone(), children.len()))
            .collect();
        let mut ready: BTreeSet<String> = remaining
            .iter()
            .filter(|(_, count)| **count == 0)
            .map(|(name, _)| name.clone())
            .collect();
        let mut order = Vec::with_capacity(self.nodes.len());
        while let Some(name) = ready.pop_first() {
            order.push(name.clone());
            for parent in dependents_of.get(&name).into_iter().flatten() {
                if let Some(count) = remaining.get_mut(parent) {
                    *count -= 1;
                    if *count == 0 {
                        ready.insert(parent.clone());
                    }
                }
            }
        }

        if order.len() != self.nodes.len() {
            let cycle = find_cycle(&dependents).unwrap_or_default();
            bail!("dependency cycle detected: {cycle}");
        }
        Ok(order)
    }

    /// Return the canonical names of the packages that depend on `name`.
    ///
    /// Names are sorted and deduplicated. An empty result means the package has
    /// no dependents in the plan, i.e. it is a top-level package.
    pub fn parents_of(&self, name: &str) -> Vec<String> {
        let mut parents: Vec<String> = self
            .edges
            .iter()
            .filter(|(_, child, _)| child == name)
            .map(|(parent, _, _)| parent.clone())
            .collect();
        parents.sort();
        parents.dedup();
        parents
    }

    /// Write the graph to `path` as the M0 internal JSON shape.
    pub fn write_json(&self, path: &Path) -> Result<()> {
        let nodes: Vec<serde_json::Value> = self
            .nodes
            .iter()
            .map(
                |(name, version)| serde_json::json!({"name": name, "version": version.to_string()}),
            )
            .collect();
        let edges: Vec<serde_json::Value> = self
            .edges
            .iter()
            .map(|(parent, child, requirement)| {
                serde_json::json!({"parent": parent, "child": child, "req": requirement})
            })
            .collect();
        let graph = serde_json::json!({"nodes": nodes, "edges": edges});
        let contents = serde_json::to_string_pretty(&graph).context("serializing graph")?;
        fs::write(path, contents).with_context(|| format!("writing graph {}", path.display()))
    }
}

/// Find one cycle in `dependents`, as a `parent -> child ... -> parent` path.
fn find_cycle(dependents: &BTreeMap<String, BTreeSet<String>>) -> Option<String> {
    fn walk(
        node: &str,
        dependents: &BTreeMap<String, BTreeSet<String>>,
        path: &mut Vec<String>,
        done: &mut BTreeSet<String>,
    ) -> Option<Vec<String>> {
        if let Some(start) = path.iter().position(|entry| entry == node) {
            let mut cycle = path[start..].to_vec();
            cycle.push(node.to_owned());
            return Some(cycle);
        }
        if done.contains(node) {
            return None;
        }
        path.push(node.to_owned());
        if let Some(children) = dependents.get(node) {
            for child in children {
                if let Some(cycle) = walk(child, dependents, path, done) {
                    return Some(cycle);
                }
            }
        }
        path.pop();
        done.insert(node.to_owned());
        None
    }

    let mut done = BTreeSet::new();
    for name in dependents.keys() {
        let mut path = Vec::new();
        if let Some(cycle) = walk(name, dependents, &mut path, &mut done) {
            return Some(cycle.join(" -> "));
        }
    }
    None
}
