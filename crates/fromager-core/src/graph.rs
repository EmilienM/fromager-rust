//! Build graph derived from a plan: nodes, dependency edges, and a
//! dependency-first build order.
//!
//! The serialized shape mirrors fromager's `graph.json`: a JSON object keyed by
//! `""` for the root node and `"<canonical_name>==<version>"` for every other
//! node. Edges record why a node is present: top-level pins, install
//! requirements, and the three build requirement kinds.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use pep508_rs::{Requirement, VerbatimUrl};
use serde::{Deserialize, Serialize};

use crate::plan::{
    Plan, TargetSet, graph_key, marker_environment_for_target, planned_versions,
    requirement_target_version,
};
use crate::pytarget::PyTarget;
use crate::requirements::{Pin, canonicalize};

/// Key of the synthetic root node in `graph.json`.
const ROOT_KEY: &str = "";

/// File name of the serialized graph inside the work directory.
pub const GRAPH_FILE: &str = "graph.json";

/// Why an edge exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReqType {
    /// A top-level pin.
    Toplevel,
    /// An installation requirement of another package.
    Install,
    /// A requirement declared in `[build-system] requires`.
    BuildSystem,
    /// A requirement returned by `get_requires_for_build_wheel`.
    BuildBackend,
    /// A requirement returned by `get_requires_for_build_sdist`.
    BuildSdist,
}

impl ReqType {
    /// Whether the edge is part of the install (rather than build) closure.
    pub fn is_install(self) -> bool {
        matches!(self, ReqType::Toplevel | ReqType::Install)
    }
}

/// One node of the build graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    /// Download URL of the source distribution, empty for unplanned nodes.
    pub download_url: String,
    /// Whether the node came from a prebuilt wheel.
    pub pre_built: bool,
    /// Resolved version.
    pub version: String,
    /// PEP 503 canonical package name; empty for the root node.
    pub canonicalized_name: String,
    /// Active version constraint, if any.
    #[serde(default)]
    pub constraint: Option<String>,
    /// Target the node is specific to, as a tag such as `cp314`.
    ///
    /// A multi-target plan gives every package a per-target node keyed
    /// `name==version@cp314`, the additive extension of the fromager key shape;
    /// `None` is a node shared across targets, which only a single-target plan
    /// produces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Outgoing edges, in insertion order.
    pub edges: Vec<GraphEdge>,
}

impl GraphNode {
    /// The node's key: `""` for the root, `"<name>==<version>"` otherwise.
    ///
    /// A target-specific node appends `@<target>`.
    pub fn key(&self) -> String {
        if self.canonicalized_name.is_empty() {
            ROOT_KEY.to_owned()
        } else {
            node_key(
                &self.canonicalized_name,
                &self.version,
                self.target.as_deref(),
            )
        }
    }

    /// The synthetic root node.
    fn root() -> GraphNode {
        GraphNode {
            download_url: String::new(),
            pre_built: false,
            version: "0".to_owned(),
            canonicalized_name: String::new(),
            constraint: None,
            target: None,
            edges: Vec::new(),
        }
    }

    /// A node created for a build dependency that is not a planned package.
    fn build_dependency(name: String, version: String) -> GraphNode {
        GraphNode {
            download_url: String::new(),
            pre_built: false,
            version,
            canonicalized_name: name,
            constraint: None,
            target: None,
            edges: Vec::new(),
        }
    }
}

/// Build a graph key from its parts, appending the target when present.
fn node_key(name: &str, version: &str, target: Option<&str>) -> String {
    match target {
        Some(target) => format!("{name}=={version}@{target}"),
        None => format!("{name}=={version}"),
    }
}

/// The graph key of a planned package.
fn plan_package_key(package: &crate::plan::PlanPackage) -> String {
    graph_key(package)
}

/// The graph keys of a `(name, version)` pair, each with its target.
type PlannedVariants = BTreeMap<(String, Version), Vec<(String, Option<String>)>>;

/// Select the graph key(s) a requirement from a parent targets.
///
/// A target-specific parent links to the variant of its own target, falling
/// back to a shared variant. A shared parent links to a shared child, or to
/// every target variant when the child itself diverges, so no requirement is
/// dropped from the graph.
fn resolve_child_keys(
    candidates: Option<&Vec<(String, Option<String>)>>,
    parent_target: Option<&str>,
    spec: &str,
    parent_name: &str,
    child_name: &str,
    child_version: &Version,
) -> Result<Vec<String>> {
    let Some(candidates) = candidates else {
        bail!(
            "package {parent_name} requires {child_name} {child_version}, which is missing from the plan"
        );
    };
    let matching = |target: Option<&str>| {
        candidates
            .iter()
            .find(|(_, candidate_target)| candidate_target.as_deref() == target)
            .map(|(key, _)| key.clone())
    };
    if let Some(parent_target) = parent_target
        && let Some(key) = matching(Some(parent_target))
    {
        return Ok(vec![key]);
    }
    if let Some(key) = matching(None) {
        return Ok(vec![key]);
    }
    let keys: Vec<String> = candidates.iter().map(|(key, _)| key.clone()).collect();
    ensure!(
        !keys.is_empty(),
        "requirement `{spec}` of package {parent_name} targets a package missing from the plan"
    );
    Ok(keys)
}

/// The planned graph keys a requirement resolves to after planning.
///
/// This mirrors [`resolve_child_keys`] for requirements discovered later, in
/// the build hooks: a target-specific parent prefers the variant of its own
/// target, then the shared variant; a shared parent prefers the shared
/// variant; otherwise every planned variant of the `(name, version)` pair is
/// returned. An empty result means the requirement is not planned.
fn planned_child_keys(
    planned: &BTreeSet<String>,
    name: &str,
    version: &str,
    parent_target: Option<&str>,
) -> Vec<String> {
    let shared = format!("{name}=={version}");
    if let Some(target) = parent_target {
        let variant = format!("{shared}@{target}");
        if planned.contains(&variant) {
            return vec![variant];
        }
    }
    if planned.contains(&shared) {
        return vec![shared];
    }
    let prefix = format!("{shared}@");
    planned
        .iter()
        .filter(|key| key.starts_with(&prefix))
        .cloned()
        .collect()
}

/// Expand a graph edge key to the planned keys that realize it.
///
/// A graph built by [`BuildGraph::from_plan`] already keys target-specific
/// edges exactly, so this returns the key unchanged. It also maps a shared
/// `name==version` edge onto the planned variant matching the parent's target
/// (or onto every variant when the parent is shared), so a build edge recorded
/// without the target suffix still gates dispatch instead of being dropped.
pub(crate) fn planned_edge_keys(
    planned: &BTreeSet<String>,
    edge_key: &str,
    parent_target: Option<&str>,
) -> Vec<String> {
    if planned.contains(edge_key) {
        return vec![edge_key.to_owned()];
    }
    let Some((name, version)) = edge_key.split_once("==") else {
        return Vec::new();
    };
    // An `@target` edge that is not planned is exact: do not reinterpret it.
    if version.contains('@') {
        return Vec::new();
    }
    planned_child_keys(planned, name, version, parent_target)
}

/// One outgoing edge of a [`GraphNode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEdge {
    /// Key of the destination node, `"<canonical_name>==<version>"`.
    pub key: String,
    /// Why the edge exists.
    pub req_type: ReqType,
    /// The requirement string that produced the edge.
    pub req: String,
}

/// A dependency graph over the packages of a plan, keyed as fromager's
/// `graph.json`.
#[derive(Debug)]
pub struct BuildGraph {
    /// Keyed nodes, including the root node under [`ROOT_KEY`].
    nodes: BTreeMap<String, GraphNode>,
    /// Keys of the packages the plan builds. Not serialized; recomputed from a
    /// plan after reading a graph file.
    planned: BTreeSet<String>,
}

impl Default for BuildGraph {
    fn default() -> Self {
        Self::new()
    }
}

impl BuildGraph {
    /// Create a graph holding only the root node.
    pub fn new() -> BuildGraph {
        let mut nodes = BTreeMap::new();
        nodes.insert(ROOT_KEY.to_owned(), GraphNode::root());
        BuildGraph {
            nodes,
            planned: BTreeSet::new(),
        }
    }

    /// Insert `node`, keyed by [`GraphNode::key`].
    pub fn add_node(&mut self, node: GraphNode) {
        self.nodes.insert(node.key(), node);
    }

    /// Mark the node keyed `key` as prebuilt, optionally replacing its
    /// download URL.
    ///
    /// Prepare records the URL of the wheel it staged; build calls this again
    /// without a URL so the node is prebuilt even when the graph was rebuilt
    /// from the plan.
    pub fn mark_prebuilt(&mut self, key: &str, download_url: Option<&str>) -> Result<()> {
        let node = self
            .nodes
            .get_mut(key)
            .with_context(|| format!("node {key} is missing from the graph"))?;
        node.pre_built = true;
        if let Some(url) = download_url {
            node.download_url = url.to_owned();
        }
        Ok(())
    }

    /// Replace the node keyed `key`'s download URL.
    ///
    /// Prepare uses it for a URL-template download, whose real source URL is
    /// not the one the plan recorded.
    pub fn set_download_url(&mut self, key: &str, url: &str) -> Result<()> {
        let node = self
            .nodes
            .get_mut(key)
            .with_context(|| format!("node {key} is missing from the graph"))?;
        node.download_url = url.to_owned();
        Ok(())
    }

    /// Append `edge` to the node keyed `parent_key`.
    ///
    /// An identical edge is not appended twice, so recording the same
    /// requirement again is idempotent.
    pub fn add_edge(&mut self, parent_key: &str, edge: GraphEdge) -> Result<()> {
        let parent = self
            .nodes
            .get_mut(parent_key)
            .with_context(|| format!("node {parent_key} is missing from the graph"))?;
        if !parent.edges.contains(&edge) {
            parent.edges.push(edge);
        }
        Ok(())
    }

    /// Return the node keyed `key`.
    pub fn node(&self, key: &str) -> Option<&GraphNode> {
        self.nodes.get(key)
    }

    /// Iterate over every node except the root.
    pub fn nodes(&self) -> impl Iterator<Item = &GraphNode> {
        self.nodes
            .values()
            .filter(|node| !node.canonicalized_name.is_empty())
    }

    /// Iterate over every node, including the synthetic root.
    ///
    /// Consumers that also need the root's top-level edges, such as the
    /// constraints writer, use this instead of [`BuildGraph::nodes`].
    pub fn all_nodes(&self) -> impl Iterator<Item = &GraphNode> {
        self.nodes.values()
    }

    /// The number of package nodes, excluding the root (fromager's `__len__`).
    pub fn node_count(&self) -> usize {
        self.nodes.len() - usize::from(self.nodes.contains_key(ROOT_KEY))
    }

    /// Record the packages of `plan` as the ones this graph builds.
    ///
    /// [`BuildGraph::build_order`] orders only these nodes, so a graph read
    /// from disk does not try to build the unplanned build dependencies it
    /// carries.
    pub fn set_planned_from_plan(&mut self, plan: &Plan) {
        self.planned = plan.packages.iter().map(plan_package_key).collect();
    }

    /// Build a graph from `plan`, inferring the top-level pins.
    ///
    /// A package no other planned package requires is treated as a pin.
    pub fn from_plan(plan: &Plan) -> Result<BuildGraph> {
        Self::from_plan_inner(plan, None)
    }

    /// Build a graph from `plan` with the exact `pins` as top-level edges.
    pub fn from_plan_with_pins(plan: &Plan, pins: &[Pin]) -> Result<BuildGraph> {
        Self::from_plan_inner(plan, Some(pins))
    }

    /// Build a graph from `plan`.
    ///
    /// Requirements whose markers do not apply to the M0 target are dropped.
    /// Install edges are recorded for every planned requirement and top-level
    /// edges either from `pins` or, when absent, inferred. A target-specific
    /// package is keyed with its `@target` suffix, and a requirement from a
    /// target-specific package links to the variant of its own target (or the
    /// shared variant) rather than to another target's entry.
    fn from_plan_inner(plan: &Plan, pins: Option<&[Pin]>) -> Result<BuildGraph> {
        let targets = TargetSet::from_plan(plan);
        let mut graph = BuildGraph::new();
        let mut keys: BTreeSet<String> = BTreeSet::new();
        // Planned keys grouped by `(name, version)`, with their target, so a
        // requirement can select the variant matching its parent's target.
        let mut variants: PlannedVariants = BTreeMap::new();
        for package in &plan.packages {
            let name = canonicalize(&package.name);
            let version = package.version.to_string();
            let target = package.target.as_ref().map(ToString::to_string);
            let key = node_key(&name, &version, target.as_deref());
            ensure!(
                keys.insert(key.clone()),
                "package {key} appears more than once in the plan"
            );
            graph.add_node(GraphNode {
                download_url: package.sdist_url.clone(),
                pre_built: false,
                version,
                canonicalized_name: name.clone(),
                constraint: None,
                target: target.clone(),
                edges: Vec::new(),
            });
            variants
                .entry((name, package.version.clone()))
                .or_default()
                .push((key, target));
        }

        let planned = planned_versions(&plan.packages);
        let mut required: BTreeSet<String> = BTreeSet::new();
        for package in &plan.packages {
            let parent_name = canonicalize(&package.name);
            let parent_target = package.target.as_ref().map(ToString::to_string);
            let parent_key = node_key(
                &parent_name,
                &package.version.to_string(),
                parent_target.as_deref(),
            );
            // Requirements are re-evaluated for the parent's own target, so a
            // `python_version` marker never leaks another target's branch.
            let environment = marker_environment_for_target(targets.target_for(package))?;
            for spec in &package.requires {
                let requirement: Requirement<VerbatimUrl> = spec.parse().with_context(|| {
                    format!("parsing requirement `{spec}` of package {parent_name}")
                })?;
                if !requirement.evaluate_markers(&environment, &[]) {
                    continue;
                }
                let child_name = canonicalize(requirement.name.as_ref());
                let child_version =
                    requirement_target_version(spec, &requirement, &child_name, &planned)
                        .with_context(|| {
                            format!("resolving requirement `{spec}` of package {parent_name}")
                        })?;
                let child_keys = resolve_child_keys(
                    variants.get(&(child_name.clone(), child_version.clone())),
                    parent_target.as_deref(),
                    spec,
                    &parent_name,
                    &child_name,
                    &child_version,
                )?;
                for child_key in child_keys {
                    required.insert(child_key.clone());
                    graph.add_edge(
                        &parent_key,
                        GraphEdge {
                            key: child_key,
                            req_type: ReqType::Install,
                            req: spec.clone(),
                        },
                    )?;
                }
            }
        }

        let top_level: Vec<String> = match pins {
            Some(pins) => {
                let mut keys = Vec::new();
                for pin in pins {
                    let pin_name = canonicalize(&pin.name);
                    let Some(matches) = variants.get(&(pin_name.clone(), pin.version.clone()))
                    else {
                        bail!(
                            "top-level pin {}=={} is missing from the plan",
                            pin.name,
                            pin.version
                        );
                    };
                    keys.extend(matches.iter().map(|(key, _)| key.clone()));
                }
                keys
            }
            None => plan
                .packages
                .iter()
                .map(plan_package_key)
                .filter(|key| !required.contains(key))
                .collect(),
        };
        for key in top_level {
            ensure!(
                graph.nodes.contains_key(&key),
                "top-level pin {key} is missing from the plan"
            );
            graph.add_edge(
                ROOT_KEY,
                GraphEdge {
                    key: key.clone(),
                    req_type: ReqType::Toplevel,
                    req: key,
                },
            )?;
        }

        graph.set_planned_from_plan(plan);
        Ok(graph)
    }

    /// Record `requirements` as edges of `req_type` from `parent_key`.
    ///
    /// Every requirement must resolve to a version in `resolved` (canonical
    /// name to version). A target that is not yet a node becomes one with an
    /// empty download URL, marking it as an unplanned build dependency. A
    /// requirement whose marker does not apply to `target` is skipped, so the
    /// build-dependency closure matches the target the parent builds for. A
    /// planned requirement links to the variant matching the parent's target,
    /// falling back to the shared variant or to every variant, mirroring the
    /// install edges built by [`BuildGraph::from_plan`].
    pub fn record_requirements(
        &mut self,
        parent_key: &str,
        req_type: ReqType,
        requirements: &[String],
        resolved: &BTreeMap<String, String>,
        target: PyTarget,
    ) -> Result<()> {
        ensure!(
            self.nodes.contains_key(parent_key),
            "node {parent_key} is missing from the graph"
        );
        let environment = marker_environment_for_target(target)?;
        let parent_target = self
            .nodes
            .get(parent_key)
            .and_then(|node| node.target.clone());
        for spec in requirements {
            let requirement: Requirement<VerbatimUrl> = spec
                .parse()
                .with_context(|| format!("parsing build requirement `{spec}`"))?;
            if !requirement.evaluate_markers(&environment, &[]) {
                continue;
            }
            let name = canonicalize(requirement.name.as_ref());
            let version = resolved.get(&name).with_context(|| {
                format!("cannot resolve the version of build requirement `{spec}` for {parent_key}")
            })?;
            let mut keys =
                planned_child_keys(&self.planned, &name, version, parent_target.as_deref());
            if keys.is_empty() {
                keys.push(format!("{name}=={version}"));
            }
            for key in keys {
                self.nodes
                    .entry(key.clone())
                    .or_insert_with(|| GraphNode::build_dependency(name.clone(), version.clone()));
                self.add_edge(
                    parent_key,
                    GraphEdge {
                        key,
                        req_type,
                        req: spec.clone(),
                    },
                )?;
            }
        }
        Ok(())
    }

    /// Return package names ordered so every dependency precedes its
    /// dependents.
    ///
    /// Only install edges between planned packages constrain the order; build
    /// dependencies are not built by this stage. Fails when the graph contains
    /// a cycle, naming the cycle's packages.
    pub fn build_order(&self) -> Result<Vec<String>> {
        self.build_order_keys().map(|keys| {
            keys.into_iter()
                .map(|key| {
                    self.nodes
                        .get(&key)
                        .map_or_else(|| key.clone(), |node| node.canonicalized_name.clone())
                })
                .collect()
        })
    }

    /// Return node keys ordered so every dependency precedes its dependents.
    ///
    /// This is the version-preserving form of [`BuildGraph::build_order`]: two
    /// versions of one distribution stay separate entries.
    pub fn build_order_keys(&self) -> Result<Vec<String>> {
        let planned: BTreeSet<&String> = if self.planned.is_empty() {
            self.nodes
                .keys()
                .filter(|key| key.as_str() != ROOT_KEY)
                .collect()
        } else {
            self.planned.iter().collect()
        };
        let mut dependents: BTreeMap<&str, BTreeSet<&str>> = planned
            .iter()
            .map(|key| (key.as_str(), BTreeSet::new()))
            .collect();
        for key in &planned {
            let Some(node) = self.nodes.get(*key) else {
                continue;
            };
            for edge in &node.edges {
                if edge.req_type != ReqType::Install || !planned.contains(&edge.key) {
                    continue;
                }
                dependents
                    .entry(key.as_str())
                    .or_default()
                    .insert(edge.key.as_str());
            }
        }
        let mut dependents_of: BTreeMap<&str, BTreeSet<&str>> = planned
            .iter()
            .map(|key| (key.as_str(), BTreeSet::new()))
            .collect();
        for (parent, children) in &dependents {
            for child in children {
                dependents_of.entry(child).or_default().insert(parent);
            }
        }

        let mut remaining: BTreeMap<&str, usize> = dependents
            .iter()
            .map(|(name, children)| (*name, children.len()))
            .collect();
        let mut ready: BTreeSet<&str> = remaining
            .iter()
            .filter(|(_, count)| **count == 0)
            .map(|(name, _)| *name)
            .collect();
        let mut order = Vec::with_capacity(planned.len());
        while let Some(name) = ready.pop_first() {
            order.push(name);
            for parent in dependents_of.get(name).into_iter().flatten() {
                if let Some(count) = remaining.get_mut(parent) {
                    *count -= 1;
                    if *count == 0 {
                        ready.insert(parent);
                    }
                }
            }
        }

        if order.len() != planned.len() {
            let string_map: BTreeMap<String, BTreeSet<String>> = dependents
                .iter()
                .map(|(parent, children)| {
                    (
                        (*parent).to_owned(),
                        children.iter().map(|child| (*child).to_owned()).collect(),
                    )
                })
                .collect();
            let cycle = find_cycle(&string_map).unwrap_or_default();
            bail!("dependency cycle detected: {cycle}");
        }
        Ok(order.into_iter().map(ToOwned::to_owned).collect())
    }

    /// Return the canonical names of the packages that install-depend on the
    /// node keyed `key`.
    ///
    /// Names are sorted and deduplicated. An empty result means the node has no
    /// install dependents in the plan, i.e. it is a top-level package.
    pub fn parents_of(&self, key: &str) -> Vec<String> {
        let mut parents = Vec::new();
        for node in self.nodes.values() {
            if node.canonicalized_name.is_empty() {
                continue;
            }
            for edge in &node.edges {
                if edge.req_type == ReqType::Install && edge.key == key {
                    parents.push(node.canonicalized_name.clone());
                }
            }
        }
        parents.sort();
        parents.dedup();
        parents
    }

    /// Write the graph to `path` in fromager's `graph.json` shape.
    ///
    /// The file is written to a temporary sibling and renamed into place, so a
    /// concurrent reader never sees a partial graph.
    pub fn write_graph(&self, path: &Path) -> Result<()> {
        let contents = serde_json::to_string_pretty(&self.nodes).context("serializing graph")?;
        write_atomic(path, contents.as_bytes())
    }
}

/// Read a graph file.
///
/// The file may be fromager's keyed map or a bare array of node objects, and a
/// node's `constraint` may be absent (older files). The root node is required.
pub fn read_graph(path: &Path) -> Result<BuildGraph> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading graph {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&contents)
        .with_context(|| format!("parsing graph {}", path.display()))?;
    let mut graph = BuildGraph {
        nodes: BTreeMap::new(),
        planned: BTreeSet::new(),
    };
    match value {
        serde_json::Value::Object(nodes) => {
            for (key, raw) in nodes {
                let node: GraphNode = serde_json::from_value(raw)
                    .with_context(|| format!("parsing graph node {key}"))?;
                graph.nodes.insert(key, node);
            }
        }
        serde_json::Value::Array(nodes) => {
            for (index, raw) in nodes.into_iter().enumerate() {
                let node: GraphNode = serde_json::from_value(raw)
                    .with_context(|| format!("parsing graph node {index}"))?;
                graph.nodes.insert(node.key(), node);
            }
        }
        _ => bail!(
            "graph {} must be a JSON object or an array of nodes",
            path.display()
        ),
    }
    ensure!(
        graph.nodes.contains_key(ROOT_KEY),
        "graph {} is missing the root node",
        path.display()
    );
    Ok(graph)
}

/// Write `contents` to `path` through a temporary sibling and a rename.
fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(GRAPH_FILE);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{file_name}.{}.{nanos}.{unique}.tmp",
        std::process::id()
    ));
    fs::write(&temp, contents).with_context(|| format!("writing {}", temp.display()))?;
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(err).with_context(|| format!("replacing graph {}", path.display()));
    }
    Ok(())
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
