//! Build stage: drive PEP 517 hooks through the shim for every planned
//! package, in dependency order, and publish the wheels to the flat index.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::config::{PackageSettings, Settings, load_package_settings};
use crate::graph::BuildGraph;
use crate::plan::{PlanPackage, read_plan, verify_uv};
use crate::requirements::canonicalize;

/// Name of the plan file read by the stage.
const PLAN_FILE: &str = "plan.lock";
/// Directory holding unpacked source trees.
const SOURCES_DIR: &str = "sources";
/// Directory holding build virtual environments.
const VENVS_DIR: &str = "venvs";
/// Directory receiving source distributions built by the backend.
const SDISTS_DIR: &str = "sdists";
/// Flat directory of locally built wheels used as `--find-links`.
const INDEX_DIR: &str = "index";
/// Staging directory receiving wheels before they are published.
const WHEELS_BUILD_DIR: &str = "wheels-build";
/// Directory holding uv's cache.
const UV_CACHE_DIR: &str = "uv-cache";
/// Incremental record of every built package.
const BUILD_ORDER_FILE: &str = "build-order.json";
/// Environment variable overriding the location of the PEP 517 shim.
const SHIM_PATH_ENV: &str = "FROMAGE_SHIM_PATH";
/// Source provider recorded for packages built from their PyPI sdist.
const SOURCE_PROVIDER: &str = "pypi-sdist";

/// A PEP 517 hook invoked through the shim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShimHook {
    /// Build-time requirements of the wheel hook.
    GetRequiresWheel,
    /// Build-time requirements of the sdist hook.
    GetRequiresSdist,
    /// Build a source distribution.
    BuildSdist,
    /// Build a wheel.
    BuildWheel,
}

impl ShimHook {
    /// The shim command name for this hook.
    fn command(self) -> &'static str {
        match self {
            ShimHook::GetRequiresWheel => "get-requires-for-build-wheel",
            ShimHook::GetRequiresSdist => "get-requires-for-build-sdist",
            ShimHook::BuildSdist => "build-sdist",
            ShimHook::BuildWheel => "build-wheel",
        }
    }

    /// Whether the hook writes an artifact to an output directory.
    fn produces_artifact(self) -> bool {
        matches!(self, ShimHook::BuildSdist | ShimHook::BuildWheel)
    }
}

/// What a shim invocation returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShimOutput {
    /// Requirements needed by the hook.
    Requires(Vec<String>),
    /// Absolute path of the artifact written by the hook.
    Artifact(PathBuf),
}

/// Run one PEP 517 hook through the shim.
///
/// The subprocess inherits only the filtered parent environment; [`build`] adds
/// the per-package environment on top through its internal helper.
pub fn run_shim(
    venv_python: &Path,
    source_dir: &Path,
    hook: ShimHook,
    outdir: Option<&Path>,
) -> Result<ShimOutput> {
    run_shim_with_env(venv_python, source_dir, hook, outdir, &BTreeMap::new())
}

/// Run one PEP 517 hook with `extra_env` layered over the filtered environment.
fn run_shim_with_env(
    venv_python: &Path,
    source_dir: &Path,
    hook: ShimHook,
    outdir: Option<&Path>,
    extra_env: &BTreeMap<String, String>,
) -> Result<ShimOutput> {
    let shim = shim_path()?;
    ensure!(
        venv_python.is_file(),
        "missing build virtual environment at {}; run prepare first",
        venv_python.display()
    );
    ensure!(
        source_dir.is_dir(),
        "missing source directory {}; run prepare first",
        source_dir.display()
    );
    if hook.produces_artifact() {
        ensure!(
            outdir.is_some(),
            "the {} hook requires an output directory",
            hook.command()
        );
    }

    let mut command = Command::new(venv_python);
    command.arg(&shim).arg(hook.command()).arg(source_dir);
    if let Some(outdir) = outdir {
        command.arg(outdir);
    }
    let env = subprocess_env(extra_env);
    command.env_clear();
    command.envs(&env);
    let output = command
        .output()
        .with_context(|| format!("running the PEP 517 shim for {}", source_dir.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if let Some(error) = shim_error(&output.stdout) {
            bail!("the shim reported an error: {error}");
        }
        bail!(
            "the shim exited with {:?}: {}",
            output.status.code(),
            stderr.trim()
        );
    }

    let payload: serde_json::Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("parsing the output of the {} hook", hook.command()))?;
    if hook.produces_artifact() {
        let path = payload
            .get("path")
            .and_then(serde_json::Value::as_str)
            .with_context(|| format!("the {} hook returned no artifact path", hook.command()))?;
        Ok(ShimOutput::Artifact(PathBuf::from(path)))
    } else {
        let requires = payload
            .get("requires")
            .and_then(serde_json::Value::as_array)
            .with_context(|| format!("the {} hook returned no requirements", hook.command()))?;
        let requires = requires
            .iter()
            .map(|requirement| {
                requirement
                    .as_str()
                    .map(ToOwned::to_owned)
                    .context("a requirement returned by the shim is not a string")
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(ShimOutput::Requires(requires))
    }
}

/// Extract the shim's `{"error": ...}` payload from its stdout.
fn shim_error(stdout: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(stdout)
        .ok()?
        .get("error")?
        .as_str()
        .map(ToOwned::to_owned)
}

/// Resolve the shim script: `FROMAGE_SHIM_PATH` first, then locations relative
/// to the running executable and to the crate source tree.
///
/// Packaged binaries must set `FROMAGE_SHIM_PATH`, because the compile-time
/// crate path does not exist on the target machine.
fn shim_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(SHIM_PATH_ENV) {
        return Ok(PathBuf::from(path));
    }
    let mut candidates = Vec::new();
    if let Ok(executable) = std::env::current_exe()
        && let Some(dir) = executable.parent()
    {
        // A normal binary lives in `target/<profile>/`, a test harness in
        // `target/<profile>/deps/`.
        candidates.push(dir.join("../../shim/pep517_shim.py"));
        candidates.push(dir.join("../../../shim/pep517_shim.py"));
    }
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shim/pep517_shim.py"));
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }
    bail!("cannot locate shim/pep517_shim.py; set {SHIM_PATH_ENV} to its path")
}

/// The parent environment reduced to the variables the M0 build needs.
///
/// `UV_*` variables are deliberately not inherited: the stage sets the ones it
/// needs, so a caller's `UV_OFFLINE` cannot leak into an online run.
fn filtered_parent_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let value = value.into_string().ok()?;
            let keep = matches!(key.as_str(), "PATH" | "HOME" | "LANG" | "TMPDIR")
                || key.starts_with("LC_");
            keep.then_some((key, value))
        })
        .collect()
}

/// The filtered parent environment with `extra_env` layered on top.
fn subprocess_env(extra_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = filtered_parent_env();
    env.extend(
        extra_env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    env
}

/// Build every package of `work_dir/plan.lock`, dependencies first.
///
/// The loop is sequential in M0; a scheduler comes in M2. One failure stops the
/// run. Wheels are published to `work/index/` and each package is appended to
/// `work/build-order.json` as soon as it is built.
pub async fn build(
    work_dir: &Path,
    settings: &Settings,
    settings_dir: Option<&Path>,
    offline: bool,
) -> Result<()> {
    let work_dir = std::path::absolute(work_dir)
        .with_context(|| format!("resolving work directory {}", work_dir.display()))?;
    verify_uv().await?;
    let plan = read_plan(&work_dir.join(PLAN_FILE))?;
    let graph = BuildGraph::from_plan(&plan)?;
    let order = graph.build_order()?;
    for directory in [SDISTS_DIR, INDEX_DIR, WHEELS_BUILD_DIR, UV_CACHE_DIR] {
        let directory = work_dir.join(directory);
        fs::create_dir_all(&directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }

    let build_order_path = work_dir.join(BUILD_ORDER_FILE);
    write_build_order(&build_order_path, &[])?;

    let packages: BTreeMap<String, &PlanPackage> = plan
        .packages
        .iter()
        .map(|package| (canonicalize(&package.name), package))
        .collect();
    for name in order {
        let package = packages
            .get(&name)
            .with_context(|| format!("package {name} is missing from the plan"))?;
        build_package(
            &work_dir,
            package,
            settings,
            settings_dir,
            &graph,
            &build_order_path,
            offline,
        )
        .await
        .with_context(|| format!("building {} {}", package.name, package.version))?;
    }
    Ok(())
}

/// Build one package: discover requirements, install them, build the sdist and
/// wheel, publish the wheel, and record the package in the build order.
async fn build_package(
    work_dir: &Path,
    package: &PlanPackage,
    settings: &Settings,
    settings_dir: Option<&Path>,
    graph: &BuildGraph,
    build_order_path: &Path,
    offline: bool,
) -> Result<()> {
    let canonical = canonicalize(&package.name);
    let id = format!("{}-{}", package.name, package.version);
    let source_dir = work_dir.join(SOURCES_DIR).join(&id);
    let venv_python = work_dir.join(VENVS_DIR).join(&id).join("bin/python");
    let package_settings = match settings_dir {
        Some(dir) => load_package_settings(dir, &canonical)?,
        None => PackageSettings::default(),
    };
    let env = package_env(work_dir, settings, &package_settings, offline);

    let requires = match run_shim_with_env(
        &venv_python,
        &source_dir,
        ShimHook::GetRequiresWheel,
        None,
        &env,
    )? {
        ShimOutput::Requires(requires) => requires,
        ShimOutput::Artifact(_) => bail!("the get-requires hook returned an artifact"),
    };
    if !requires.is_empty() {
        install_requires(&venv_python, &requires, work_dir, settings, &env).await?;
    }

    let sdist_dir = work_dir.join(SDISTS_DIR);
    run_shim_with_env(
        &venv_python,
        &source_dir,
        ShimHook::BuildSdist,
        Some(&sdist_dir),
        &env,
    )
    .context("building the source distribution")?;

    let staging = work_dir.join(WHEELS_BUILD_DIR);
    let artifact = match run_shim_with_env(
        &venv_python,
        &source_dir,
        ShimHook::BuildWheel,
        Some(&staging),
        &env,
    )
    .context("building the wheel")?
    {
        ShimOutput::Artifact(path) => path,
        ShimOutput::Requires(_) => bail!("the build-wheel hook returned requirements"),
    };
    publish_wheel(&artifact, &canonical, &work_dir.join(INDEX_DIR))?;

    let entry = BuildOrderEntry {
        req: format!("{canonical}=={}", package.version),
        constraint: String::new(),
        version: package.version.to_string(),
        prebuilt: false,
        source_url: package.sdist_url.clone(),
        source_provider: SOURCE_PROVIDER.to_owned(),
        why: why(graph, &canonical),
    };
    append_build_order(build_order_path, entry)
}

/// The environment of every subprocess run for a package.
///
/// Per-package settings are applied last so an explicit customization can
/// override the defaults the stage sets.
fn package_env(
    work_dir: &Path,
    settings: &Settings,
    package: &PackageSettings,
    offline: bool,
) -> BTreeMap<String, String> {
    let mut env = filtered_parent_env();
    env.insert(
        "UV_CACHE_DIR".to_owned(),
        work_dir.join(UV_CACHE_DIR).to_string_lossy().into_owned(),
    );
    env.insert("UV_PYTHON".to_owned(), settings.python.clone());
    if offline {
        env.insert("UV_OFFLINE".to_owned(), "1".to_owned());
    }
    env.extend(
        package
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    env
}

/// Install `requires` into the build venv, from the flat index first and then
/// the configured indexes.
async fn install_requires(
    venv_python: &Path,
    requires: &[String],
    work_dir: &Path,
    settings: &Settings,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let mut command = tokio::process::Command::new("uv");
    command
        .arg("pip")
        .arg("install")
        .arg("--python")
        .arg(venv_python);
    let mut indexes = settings.indexes.iter();
    if let Some(default_index) = indexes.next() {
        command.arg("--default-index").arg(&default_index.url);
        for index in indexes {
            command.arg("--index").arg(&index.url);
        }
    } else {
        command.arg("--no-index");
    }
    command
        .arg("--find-links")
        .arg(work_dir.join(INDEX_DIR))
        .args(requires)
        .current_dir(work_dir)
        .env_clear()
        .envs(env);
    let output = command
        .output()
        .await
        .context("running `uv pip install`; uv must be installed and on PATH")?;
    ensure!(
        output.status.success(),
        "installing the build requirements failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Move a built wheel into the flat index after checking its name.
///
/// Wheel filenames normalize the distribution name to lowercase with `-`, `.`,
/// and `_` collapsed to `_`, so the canonical name is compared in that form.
fn publish_wheel(artifact: &Path, canonical: &str, index: &Path) -> Result<()> {
    let file_name = artifact
        .file_name()
        .and_then(OsStr::to_str)
        .with_context(|| format!("built artifact {} has no filename", artifact.display()))?;
    let expected = format!("{}-", canonical.replace('-', "_"));
    ensure!(
        file_name.starts_with(&expected),
        "built wheel {file_name} does not start with the canonical package name {expected}"
    );
    let destination = index.join(file_name);
    if destination.exists() {
        fs::remove_file(&destination)
            .with_context(|| format!("removing stale wheel {}", destination.display()))?;
    }
    fs::rename(artifact, &destination)
        .with_context(|| format!("moving {} to {}", artifact.display(), destination.display()))
}

/// Explain why `name` is in the build order, using the graph's edges.
fn why(graph: &BuildGraph, name: &str) -> String {
    let parents = graph.parents_of(name);
    if parents.is_empty() {
        "top-level".to_owned()
    } else {
        format!("dependency of {}", parents.join(", "))
    }
}

/// One entry of `build-order.json`.
#[derive(Debug, Serialize, Deserialize)]
struct BuildOrderEntry {
    /// Requirement string recorded for the package.
    req: String,
    /// Active version constraint; empty in M0, which has no constraints here.
    constraint: String,
    /// Resolved version.
    version: String,
    /// Whether the wheel was taken from a prebuilt cache.
    prebuilt: bool,
    /// URL of the source distribution.
    source_url: String,
    /// Provider that produced the source.
    source_provider: String,
    /// Why the package is in the order.
    why: String,
}

/// Replace the build order file with `entries`.
fn write_build_order(path: &Path, entries: &[BuildOrderEntry]) -> Result<()> {
    let contents = serde_json::to_string_pretty(entries).context("serializing the build order")?;
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}

/// Append one entry to the build order file, keeping earlier entries.
fn append_build_order(path: &Path, entry: BuildOrderEntry) -> Result<()> {
    let mut entries: Vec<BuildOrderEntry> = if path.exists() {
        let contents =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&contents).with_context(|| format!("parsing {}", path.display()))?
    } else {
        Vec::new()
    };
    entries.push(entry);
    write_build_order(path, &entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_package_env_enables_offline_only_for_offline_builds() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();

        // Act
        let offline = package_env(
            dir.path(),
            &Settings::default(),
            &PackageSettings::default(),
            true,
        );
        let online = package_env(
            dir.path(),
            &Settings::default(),
            &PackageSettings::default(),
            false,
        );

        // Assert: the offline flag reaches uv, and the shared uv variables are
        // scoped to the work dir.
        assert_eq!(offline.get("UV_OFFLINE").map(String::as_str), Some("1"));
        assert!(!online.contains_key("UV_OFFLINE"));
        assert_eq!(offline["UV_PYTHON"], "3.12");
        assert_eq!(
            offline["UV_CACHE_DIR"],
            dir.path().join("uv-cache").display().to_string()
        );
    }
}
