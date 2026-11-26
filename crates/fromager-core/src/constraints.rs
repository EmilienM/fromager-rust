//! Pip-compatible constraints file generation for the install closure.
//!
//! [`write_constraints_file`] mirrors fromager's `write_constraints_file()`:
//! one `name==version` pin per install dependency, sorted by name. Only
//! top-level and install edges contribute, which is fromager's
//! `get_install_dependency_versions()` semantics; build requirements never
//! appear.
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
//! Multi-version mode will skip generation entirely; that wiring lands later.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use pep440_rs::{Version, VersionSpecifiers};
use pep508_rs::{Requirement, VerbatimUrl, VersionOrUrl};

use crate::graph::BuildGraph;

/// Name of the constraints file inside the work directory.
pub const CONSTRAINTS_FILE: &str = "constraints.txt";

/// A consumer requirement of a package: the requirement as written and its
/// parsed specifier.
type Consumer<'a> = (&'a str, VersionSpecifiers);

/// Write a pip-compatible constraints file for the install dependencies of
/// `graph` to `path`.
///
/// A package with a single version in the graph is pinned directly. A package
/// with several versions is pinned to the highest version satisfying every
/// consumer requirement, preceded by a `# NOTE:` line naming the candidates.
/// A package that no single version can satisfy is left out and reported on
/// stderr; the resolvable subset is still written, and the function returns
/// `false` so the caller can exit non-zero.
pub fn write_constraints_file(graph: &BuildGraph, path: &Path) -> Result<bool> {
    // Candidate versions per package, sorted by version, and every consumer
    // requirement that targets one of those versions.
    let mut candidates: BTreeMap<&str, BTreeMap<Version, &str>> = BTreeMap::new();
    let mut consumers: BTreeMap<&str, Vec<Consumer<'_>>> = BTreeMap::new();
    for node in graph.all_nodes() {
        for edge in &node.edges {
            if !edge.req_type.is_install() {
                continue;
            }
            let target = graph
                .node(&edge.key)
                .with_context(|| format!("edge {} targets a missing node", edge.key))?;
            let version: Version = target.version.parse().with_context(|| {
                format!(
                    "parsing the version of {} from the graph",
                    target.canonicalized_name
                )
            })?;
            candidates
                .entry(target.canonicalized_name.as_str())
                .or_default()
                .insert(version, target.version.as_str());
            let requirement: Requirement<VerbatimUrl> = edge.req.parse().with_context(|| {
                format!("parsing the requirement `{}` of {}", edge.req, edge.key)
            })?;
            let specifier = match requirement.version_or_url {
                Some(VersionOrUrl::VersionSpecifier(specifier)) => specifier,
                // A bare name or a direct URL requirement accepts any version.
                _ => VersionSpecifiers::empty(),
            };
            consumers
                .entry(target.canonicalized_name.as_str())
                .or_default()
                .push((edge.req.as_str(), specifier));
        }
    }

    // Resolve each package to one version, or record it as a conflict.
    let mut resolved: BTreeMap<&str, &Version> = BTreeMap::new();
    let mut conflicts: Vec<&str> = Vec::new();
    for (name, versions) in &candidates {
        if versions.len() == 1 {
            // A single candidate needs no consumer check, as in fromager.
            let version = versions.keys().next().expect("one candidate version");
            resolved.insert(name, version);
            continue;
        }
        let requirements = consumers.get(name).map(Vec::as_slice).unwrap_or(&[]);
        let selected = versions.keys().rev().find(|candidate| {
            requirements
                .iter()
                .all(|(_, specifier)| specifier.contains(candidate))
        });
        match selected {
            Some(version) => {
                resolved.insert(name, version);
            }
            None => conflicts.push(name),
        }
    }

    let mut contents = String::new();
    for (name, versions) in &candidates {
        let Some(selected) = resolved.get(name) else {
            continue;
        };
        if versions.len() > 1 {
            let listed = versions
                .keys()
                .map(|version| format!("'{version}'"))
                .collect::<Vec<_>>()
                .join(", ");
            contents.push_str(&format!(
                "# NOTE: fromager selected {name}=={selected} from: [{listed}]\n"
            ));
        }
        contents.push_str(&format!("{name}=={selected}\n"));
    }
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))?;

    for name in &conflicts {
        let mut requirements: Vec<&str> = consumers
            .get(name)
            .map(|entries| entries.iter().map(|(req, _)| *req).collect())
            .unwrap_or_default();
        requirements.sort_unstable();
        requirements.dedup();
        eprintln!(
            "{name}: no single version meets all requirements (required by {})",
            requirements.join(", ")
        );
    }
    Ok(conflicts.is_empty())
}
