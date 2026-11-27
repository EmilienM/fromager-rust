//! Pip-compatible constraints file generation for the install closure.
//!
//! [`write_constraints_file`] mirrors fromager's `write_constraints_file()`:
//! one `name==version` pin per install dependency, sorted by name. Only
//! top-level and install edges contribute, which is fromager's
//! `get_install_dependency_versions()` semantics; build requirements never
//! appear.
//!
//! The candidate set is the *root-reachable install closure*: the nodes a walk
//! from the root through top-level and install edges reaches. A package that is
//! only a build dependency, and anything reachable from it, is not in the
//! closure and never appears. This matches fromager, whose install-dependency
//! walk starts at the root node.
//!
//! Version selection follows fromager's multi-version algorithm:
//!
//! - A top-level node is a candidate but not a consumer. Its pin identifies a
//!   version; it does not constrain which version serves other packages.
//! - A consumer edge is attached to the exact node it targets. Once its parent
//!   resolves to a different version, the edge is stale and is ignored.
//! - A version is selected only when every applicable consumer accepts it,
//!   using the consumer requirements of the nodes that actually depend on it.
//!
//! Two deliberate divergences from fromager are worth recording:
//!
//! - Top-level edges carry a normalized `name==version` requirement string,
//!   without extras or markers, because the graph stores the pin rather than
//!   the user's original requirement.
//! - Packages are emitted in lexicographic canonical-name order, because the
//!   graph is keyed by name, instead of fromager's insertion order. The
//!   candidate versions in a `# NOTE:` line are sorted by version, as fromager
//!   does.
//!
//! Multi-version plans skip generation entirely; `finish` owns that decision.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use pep440_rs::{Operator, Version, VersionSpecifiers};
use pep508_rs::{Requirement, VerbatimUrl, VersionOrUrl};

use crate::graph::{BuildGraph, ReqType};

/// Name of the constraints file inside the work directory.
pub const CONSTRAINTS_FILE: &str = "constraints.txt";

/// One incoming install requirement of a candidate node.
struct Consumer {
    /// Canonical name of the package that declared the requirement.
    parent_name: String,
    /// Version the parent node resolved to.
    parent_version: Version,
    /// The requirement as written, for diagnostics.
    req: String,
    /// The parsed specifier; empty when the requirement accepts any version.
    specifier: VersionSpecifiers,
}

/// Write a pip-compatible constraints file for the install dependencies of
/// `graph` to `path`.
///
/// A package with a single version in the install closure is pinned directly.
/// A package with several versions is pinned to the highest version satisfying
/// every applicable consumer requirement, preceded by a `# NOTE:` line naming
/// the candidates. A package that no single version can satisfy is left out and
/// reported on stderr; the resolvable subset is still written, and the function
/// returns `false` so the caller can exit non-zero.
pub fn write_constraints_file(graph: &BuildGraph, path: &Path) -> Result<bool> {
    // Candidate versions per package, from the root-reachable install closure.
    let mut candidates: BTreeMap<String, BTreeSet<Version>> = BTreeMap::new();
    for key in install_closure(graph) {
        if key.is_empty() {
            continue;
        }
        let node = graph
            .node(&key)
            .with_context(|| format!("install closure node {key} is missing from the graph"))?;
        let version: Version = node.version.parse().with_context(|| {
            format!(
                "parsing the version of {} from the graph",
                node.canonicalized_name
            )
        })?;
        candidates
            .entry(node.canonicalized_name.clone())
            .or_default()
            .insert(version);
    }

    // Incoming install edges, keyed by the exact node they target. The root
    // carries only top-level edges, which are deliberately excluded: a
    // top-level pin is not a consumer requirement.
    let mut consumers: BTreeMap<String, Vec<Consumer>> = BTreeMap::new();
    for node in graph.all_nodes() {
        if node.canonicalized_name.is_empty() {
            continue;
        }
        let parent_version: Version = node.version.parse().with_context(|| {
            format!(
                "parsing the version of {} from the graph",
                node.canonicalized_name
            )
        })?;
        for edge in &node.edges {
            if edge.req_type != ReqType::Install {
                continue;
            }
            let requirement: Requirement<VerbatimUrl> = edge.req.parse().with_context(|| {
                format!(
                    "parsing the requirement `{}` of {}",
                    edge.req, node.canonicalized_name
                )
            })?;
            let specifier = match requirement.version_or_url {
                Some(VersionOrUrl::VersionSpecifier(specifier)) => specifier,
                // A bare name or a direct URL requirement accepts any version.
                _ => VersionSpecifiers::empty(),
            };
            consumers
                .entry(unsuffixed_key(graph, &edge.key))
                .or_default()
                .push(Consumer {
                    parent_name: node.canonicalized_name.clone(),
                    parent_version: parent_version.clone(),
                    req: edge.req.clone(),
                    specifier,
                });
        }
    }

    // Resolve single-version packages first. fromager uses them to prune stale
    // consumer edges while working on the multi-version packages.
    let mut resolved: BTreeMap<String, Version> = BTreeMap::new();
    let mut multiple: BTreeMap<String, BTreeSet<Version>> = BTreeMap::new();
    for (name, versions) in &candidates {
        if versions.len() == 1 {
            resolved.insert(
                name.clone(),
                versions
                    .iter()
                    .next()
                    .expect("one candidate version")
                    .clone(),
            );
        } else {
            multiple.insert(name.clone(), versions.clone());
        }
    }

    // Resolve the multi-version packages until a full pass makes no progress.
    // A pass can unlock the next one by resolving a parent whose stale edges
    // were skipped.
    let mut unresolved: BTreeSet<String> = multiple.keys().cloned().collect();
    let mut conflicts: BTreeSet<String> = BTreeSet::new();
    let mut resolved_something = true;
    while !unresolved.is_empty() && resolved_something {
        resolved_something = false;
        for name in unresolved.clone() {
            if conflicts.contains(&name) {
                continue;
            }
            let dep_versions: Vec<Version> = candidates[&name].iter().cloned().collect();
            let mut usable: BTreeMap<Version, Vec<Version>> = BTreeMap::new();
            let mut user_counter = 0usize;
            for version in &dep_versions {
                match consumers.get(&format!("{name}=={version}")) {
                    None => {
                        // A top-level node has no install consumers, so it only
                        // vouches for its own version. It is not counted as a
                        // user, which keeps its pin from constraining
                        // selection.
                        usable
                            .entry(version.clone())
                            .or_default()
                            .push(version.clone());
                    }
                    Some(edges) => {
                        for consumer in edges {
                            if let Some(parent_version) = resolved.get(&consumer.parent_name)
                                && *parent_version != consumer.parent_version
                            {
                                // The parent resolved to another version, so
                                // this edge does not describe the plan.
                                continue;
                            }
                            for candidate in &dep_versions {
                                if consumer.specifier.contains(candidate)
                                    && (allows_prereleases(&consumer.specifier)
                                        || !candidate.any_prerelease())
                                {
                                    usable
                                        .entry(candidate.clone())
                                        .or_default()
                                        .push(consumer.parent_version.clone());
                                }
                            }
                            user_counter += 1;
                        }
                    }
                }
            }
            let selected = usable
                .iter()
                .rev()
                .find(|(_, users)| users.len() == user_counter)
                .map(|(version, _)| version.clone());
            match selected {
                Some(version) => {
                    resolved.insert(name.clone(), version);
                    unresolved.remove(&name);
                    resolved_something = true;
                }
                None => {
                    conflicts.insert(name);
                }
            }
        }
    }

    let mut contents = String::new();
    for (name, version) in &resolved {
        if let Some(versions) = multiple.get(name) {
            let listed = versions
                .iter()
                .map(|version| format!("'{version}'"))
                .collect::<Vec<_>>()
                .join(", ");
            contents.push_str(&format!(
                "# NOTE: fromager selected {name}=={version} from: [{listed}]\n"
            ));
        }
        contents.push_str(&format!("{name}=={version}\n"));
    }
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))?;

    for name in &conflicts {
        let mut requirements: Vec<&str> = Vec::new();
        if let Some(versions) = candidates.get(name) {
            for version in versions {
                if let Some(edges) = consumers.get(&format!("{name}=={version}")) {
                    requirements.extend(edges.iter().map(|consumer| consumer.req.as_str()));
                }
            }
        }
        requirements.sort_unstable();
        requirements.dedup();
        eprintln!(
            "{name}: no single version meets all requirements (required by {})",
            requirements.join(", ")
        );
    }
    Ok(conflicts.is_empty())
}

/// The `name==version` key of an edge target, without its target suffix.
///
/// A pip constraints file holds one pin per distribution, so candidates and
/// consumer lookups are keyed by name and version only. A divergent-target
/// graph records the edge as `name==version@cp314`; stripping the target keeps
/// that consumer visible to the unsuffixed lookup instead of making it look
/// like a top-level node with no consumers.
fn unsuffixed_key(graph: &BuildGraph, edge_key: &str) -> String {
    if let Some(node) = graph.node(edge_key) {
        return format!("{}=={}", node.canonicalized_name, node.version);
    }
    edge_key
        .rsplit_once('@')
        .map_or_else(|| edge_key.to_owned(), |(base, _)| base.to_owned())
}

/// Whether a specifier set accepts prerelease candidates.
///
/// Mirrors packaging's `SpecifierSet.prereleases`: a set allows prereleases
/// when one of its specifiers names a prerelease version, except for `!=`
/// (which excludes a version rather than selecting one) and a `==X.*` wildcard
/// (which never selects prereleases). A prerelease candidate is otherwise
/// unusable, so `>=1.0` never pulls in `1.1a1`.
fn allows_prereleases(specifier: &VersionSpecifiers) -> bool {
    specifier.iter().any(|specifier| {
        !matches!(
            specifier.operator(),
            Operator::NotEqual | Operator::NotEqualStar | Operator::EqualStar
        ) && specifier.any_prerelease()
    })
}

/// The node keys reachable from the root through top-level and install edges.
///
/// A top-level edge identifies a pinned node; an install edge continues the
/// closure through that node's runtime requirements. Build edges are skipped,
/// so build-only nodes and their dependencies never enter the closure.
fn install_closure(graph: &BuildGraph) -> BTreeSet<String> {
    let mut visited = BTreeSet::new();
    let mut pending = vec![String::new()];
    while let Some(key) = pending.pop() {
        if !visited.insert(key.clone()) {
            continue;
        }
        let Some(node) = graph.node(&key) else {
            continue;
        };
        for edge in &node.edges {
            if edge.req_type.is_install() {
                pending.push(edge.key.clone());
            }
        }
    }
    visited
}
