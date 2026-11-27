//! Finish stage: collect the built wheels, source distributions, and build
//! order of a completed build into the artifact directory.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::is_plain_file_name;
use crate::constraints::{CONSTRAINTS_FILE, write_constraints_file};
use crate::graph::{BuildGraph, GRAPH_FILE, read_graph};
use crate::plan::{Plan, PlanPackage, TargetSet, read_plan};
use crate::prepare::read_existing_build_metadata;
use crate::provenance::{PROVENANCE_FILE, ProvenanceIndex};
use crate::pytarget::{PyTarget, serves, wheel_tags_from_filename};
use crate::requirements::canonicalize;

/// Name of the plan file read by the stage.
const PLAN_FILE: &str = "plan.lock";
/// Flat directory of locally built wheels.
const INDEX_DIR: &str = "index";
/// Directory holding downloaded source distributions.
const SDISTS_DIR: &str = "sdists";
/// Directory holding source distributions rebuilt by the build stage.
const BUILT_SDISTS_DIR: &str = "sdists-built";
/// Archive extensions collected as source distributions.
const SDIST_EXTENSIONS: [&str; 4] = [".tar.gz", ".tgz", ".tar", ".zip"];
/// Incremental record of every built package.
const BUILD_ORDER_FILE: &str = "build-order.json";

/// Why constraints generation is skipped for `plan`, or `None` when it runs.
///
/// fromager disables constraints generation in multiple-versions mode because a
/// pip constraints file cannot hold two versions of one distribution. The
/// message is the line `finish` logs and names every affected package.
pub fn constraints_skip_reason(plan: &Plan) -> Option<String> {
    let mut versions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for package in &plan.packages {
        versions
            .entry(canonicalize(&package.name))
            .or_default()
            .insert(package.version.to_string());
    }
    let multiple: Vec<String> = versions
        .into_iter()
        .filter(|(_, versions)| versions.len() > 1)
        .map(|(name, _)| name)
        .collect();
    if multiple.is_empty() {
        None
    } else {
        Some(format!(
            "skipping {CONSTRAINTS_FILE} generation: multiple versions planned for {}",
            multiple.join(", ")
        ))
    }
}

/// Collect the artifacts of a completed build into `artifact_dir`.
///
/// For every planned package, the wheels in `work_dir/index/` and the source
/// distributions in `work_dir/sdists/` and `work_dir/sdists-built/` are
/// copied, followed by `work_dir/build-order.json`. A planned package without
/// a wheel is an error naming the package.
///
/// The install dependencies are first written to `work_dir/constraints.txt`.
/// When no single version can satisfy every consumer, the resolvable subset is
/// written and the stage fails so the caller exits non-zero. A plan holding
/// several versions of one distribution skips the file, because a pip
/// constraints file cannot pin two versions; [`constraints_skip_reason`] names
/// the packages in the log line.
pub async fn finish(work_dir: &Path, artifact_dir: &Path) -> Result<()> {
    let work_dir = std::path::absolute(work_dir)
        .with_context(|| format!("resolving work directory {}", work_dir.display()))?;
    let artifact_dir = std::path::absolute(artifact_dir)
        .with_context(|| format!("resolving artifact directory {}", artifact_dir.display()))?;
    finish_into(&work_dir, &artifact_dir, &artifact_dir).await?;

    let build_order = work_dir.join(BUILD_ORDER_FILE);
    let destination = artifact_dir.join(BUILD_ORDER_FILE);
    fs::copy(&build_order, &destination).with_context(|| {
        format!(
            "copying {} to {}",
            build_order.display(),
            destination.display()
        )
    })?;
    copy_provenance(&work_dir, &artifact_dir)?;
    Ok(())
}

/// Copy the lineages of this run's builds into `artifact_dir`.
///
/// The provenance index accumulates across runs on a reused work dir, while
/// `build-order.json` describes only the current run. The artifact therefore
/// receives only the lineages whose keys appear in this run's build order, so
/// its `artifact_sha256` field always has a matching upstream record without
/// the artifact carrying lineage history from earlier runs.
fn copy_provenance(work_dir: &Path, artifact_dir: &Path) -> Result<()> {
    let source = work_dir.join(PROVENANCE_FILE);
    if !source.is_file() {
        return Ok(());
    }
    let index = ProvenanceIndex::read(&source)?;
    let build_order = work_dir.join(BUILD_ORDER_FILE);
    let entries: Vec<serde_json::Value> = serde_json::from_str(
        &fs::read_to_string(&build_order)
            .with_context(|| format!("reading {}", build_order.display()))?,
    )
    .with_context(|| format!("parsing {}", build_order.display()))?;
    let mut filtered = ProvenanceIndex::new();
    for entry in &entries {
        let Some(key) = entry.get("req").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if let Some(lineages) = index.builds.get(key) {
            filtered.builds.insert(key.to_owned(), lineages.clone());
        }
    }
    filtered.write(&artifact_dir.join(PROVENANCE_FILE))
}

/// Collect the artifacts of a completed build into separate directories.
///
/// Built wheels are copied to `wheels_dir` and every source distribution to
/// `sdists_dir`, after the install constraints are written. This is the
/// artifact-collection step shared by [`finish`] and the fromager-compatible
/// layout, which keeps wheels and sdists in different repository directories.
/// The build order is not copied; it stays in the work directory.
pub async fn finish_into(work_dir: &Path, wheels_dir: &Path, sdists_dir: &Path) -> Result<()> {
    let work_dir = std::path::absolute(work_dir)
        .with_context(|| format!("resolving work directory {}", work_dir.display()))?;
    let wheels_dir = std::path::absolute(wheels_dir)
        .with_context(|| format!("resolving wheels directory {}", wheels_dir.display()))?;
    let sdists_dir = std::path::absolute(sdists_dir)
        .with_context(|| format!("resolving sdists directory {}", sdists_dir.display()))?;
    let plan = read_plan(&work_dir.join(PLAN_FILE))?;
    let targets = TargetSet::from_plan(&plan);

    if let Some(reason) = constraints_skip_reason(&plan) {
        eprintln!("{reason}");
    } else {
        // The build stage records install and build edges in the graph; a
        // plan-only work dir still yields the install dependencies.
        let graph_path = work_dir.join(GRAPH_FILE);
        let graph = if graph_path.exists() {
            read_graph(&graph_path)?
        } else {
            BuildGraph::from_plan(&plan)?
        };
        let constraints = work_dir.join(CONSTRAINTS_FILE);
        if !write_constraints_file(&graph, &constraints)? {
            bail!(
                "could not produce a pip compatible constraints file; review {}",
                constraints.display()
            );
        }
    }

    fs::create_dir_all(&wheels_dir)
        .with_context(|| format!("creating {}", wheels_dir.display()))?;
    fs::create_dir_all(&sdists_dir)
        .with_context(|| format!("creating {}", sdists_dir.display()))?;

    let index = work_dir.join(INDEX_DIR);
    let sdists = work_dir.join(SDISTS_DIR);
    let built_sdists = work_dir.join(BUILT_SDISTS_DIR);
    for package in &plan.packages {
        copy_wheels(&index, &wheels_dir, package, targets.target_for(package))?;
        // The rebuilt archive is copied first and the downloaded one last, so
        // a name without separators (whose downloaded and rebuilt file names
        // are identical) keeps the digest-verified download.
        copy_sdists(&built_sdists, &sdists_dir, package, None)?;
        let recorded = recorded_sdist_name(&work_dir, package, &targets)?;
        copy_sdists(&sdists, &sdists_dir, package, recorded.as_deref())?;
    }
    Ok(())
}

/// The archive file name prepare recorded for `package`, if any.
///
/// A `destination_filename` template can name the download after another
/// distribution, so the planned name is not enough to find it. A recorded name
/// that is not a plain file name is ignored rather than trusted. The metadata
/// is read under the package's target-aware staging id, matching prepare.
fn recorded_sdist_name(
    work_dir: &Path,
    package: &PlanPackage,
    targets: &TargetSet,
) -> Result<Option<String>> {
    let id = targets.work_id(package);
    let Some(metadata) = read_existing_build_metadata(work_dir, &id)? else {
        return Ok(None);
    };
    Ok(metadata
        .sdist_filename
        .filter(|name| is_plain_file_name(name)))
}

/// Copy every wheel of `package` serving `target` from `index` into
/// `artifact_dir`.
///
/// A multi-target run keeps one wheel per target in the shared flat index,
/// distinguished by their file-name tags. A package entry collects exactly the
/// wheels whose tags serve its target, so a `cp312` entry never picks up the
/// `cp314` wheel of the same distribution and version; a pure wheel serves
/// every target and is collected by each of them. Fails when the package has no
/// serving wheel, so an incomplete build never produces a partial artifact
/// directory silently.
fn copy_wheels(
    index: &Path,
    artifact_dir: &Path,
    package: &PlanPackage,
    target: PyTarget,
) -> Result<()> {
    let wheels: Vec<PathBuf> = matching_files(index, |name| {
        suffix_after_version(name, package).is_some_and(is_wheel)
    })?
    .into_iter()
    .filter(|wheel| wheel_tags_from_filename(wheel).is_ok_and(|tags| serves(target, &tags)))
    .collect();
    if wheels.is_empty() {
        bail!(
            "no built wheel for {} {} in {}",
            package.name,
            package.version,
            index.display()
        );
    }
    for wheel in wheels {
        copy_into(&wheel, artifact_dir)?;
    }
    Ok(())
}

/// Copy every source distribution of `package` from `sdists` into
/// `artifact_dir`.
///
/// Both the archive downloaded by the prepare stage and the source
/// distribution written by the build stage are collected. `recorded` is the
/// actual download file name prepare recorded, which may not carry the planned
/// distribution's name. A package with no source distribution is not an error:
/// only wheels are required.
fn copy_sdists(
    sdists: &Path,
    artifact_dir: &Path,
    package: &PlanPackage,
    recorded: Option<&str>,
) -> Result<()> {
    let files = matching_files(sdists, |name| {
        recorded.is_some_and(|recorded| name == recorded)
            || suffix_after_version(name, package).is_some_and(is_sdist)
    })?;
    for sdist in files {
        copy_into(&sdist, artifact_dir)?;
    }
    Ok(())
}

/// Whether a filename suffix, after the version, names a wheel.
fn is_wheel(suffix: &str) -> bool {
    suffix.starts_with('-') && suffix.ends_with(".whl")
}

/// Whether a filename suffix, after the version, is a source archive.
///
/// The suffix must be one of the known archive extensions exactly, so a
/// different version whose text begins with this one (for example `1.0.1`
/// when the planned version is `1.0`) is not collected.
fn is_sdist(suffix: &str) -> bool {
    SDIST_EXTENSIONS.contains(&suffix)
}

/// Return the part of `file_name` following the package name and version.
///
/// Distribution file names normalize separators differently from the plan and
/// some backends preserve the project's case, so the segment before the version
/// is compared in PEP 503 canonical form. The returned suffix starts with the
/// character after the version.
fn suffix_after_version<'a>(file_name: &'a str, package: &PlanPackage) -> Option<&'a str> {
    let canonical = canonicalize(&package.name);
    let version = package.version.to_string();
    let marker = format!("-{version}");
    let mut offset = 0;
    while let Some(relative) = file_name[offset..].find(&marker) {
        let start = offset + relative;
        let end = start + marker.len();
        if canonicalize(&file_name[..start]) == canonical {
            return Some(&file_name[end..]);
        }
        offset = start + 1;
    }
    None
}

/// List the files of `directory` whose name satisfies `predicate`.
///
/// A missing directory yields no files, so the caller can report a
/// package-specific error instead of a generic I/O failure.
fn matching_files(directory: &Path, predicate: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", directory.display()));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("reading {}", directory.display()))?
            .path();
        if !path.is_file() {
            continue;
        }
        if path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(&predicate)
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Copy `source` into `artifact_dir`, keeping its file name.
fn copy_into(source: &Path, artifact_dir: &Path) -> Result<()> {
    let file_name = source
        .file_name()
        .with_context(|| format!("{} has no file name", source.display()))?;
    let destination = artifact_dir.join(file_name);
    fs::copy(source, &destination)
        .with_context(|| format!("copying {} to {}", source.display(), destination.display()))?;
    Ok(())
}
