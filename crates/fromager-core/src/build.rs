//! Build stage: drive PEP 517 hooks through the shim for every planned
//! package, in dependency order, and publish the wheels to the flat index.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use serde::{Deserialize, Serialize};

use crate::config::{
    PackageSettings, Settings, build_tag, load_package_settings, serialize_package_settings,
};
use crate::graph::{BuildGraph, GRAPH_FILE, ReqType, read_graph};
use crate::plan::{PlanPackage, read_plan, resolved_versions, verify_uv};
use crate::prepare::read_build_metadata;
use crate::requirements::canonicalize;
use crate::uv::{UV_CACHE_DIR, index_args, installed_versions, subprocess_env, uv_env};
use crate::wheel::{add_dist_info_file, parse_wheel_filename, repack_wheel, unpack_wheel};

/// Name of the plan file read by the stage.
const PLAN_FILE: &str = "plan.lock";
/// Directory holding unpacked source trees.
const SOURCES_DIR: &str = "sources";
/// Directory holding build virtual environments.
const VENVS_DIR: &str = "venvs";
/// Directory receiving source distributions built by the backend.
///
/// Kept separate from the prepare stage's downloaded archives: a backend names
/// its sdist with an underscored name, which collides with the downloaded,
/// digest-verified archive for names without separators.
const BUILT_SDISTS_DIR: &str = "sdists-built";
/// Flat directory of locally built wheels used as `--find-links`.
const INDEX_DIR: &str = "index";
/// Staging directory receiving wheels before they are published.
const WHEELS_BUILD_DIR: &str = "wheels-build";
/// Directory receiving wheels unpacked for repacking.
const WHEEL_UNPACK_DIR: &str = "wheels-unpacked";
/// Incremental record of every built package.
const BUILD_ORDER_FILE: &str = "build-order.json";
/// Environment variable overriding the location of the PEP 517 shim.
const SHIM_PATH_ENV: &str = "FROMAGER_SHIM_PATH";
/// Embedded settings metadata file inside `.dist-info`.
const BUILD_SETTINGS_FILE: &str = "fromager-build-settings";
/// Embedded build-system requirements file inside `.dist-info`.
const BUILD_SYSTEM_REQUIREMENTS_FILE: &str = "fromager-build-system-requirements.txt";
/// Embedded build-backend requirements file inside `.dist-info`.
const BUILD_BACKEND_REQUIREMENTS_FILE: &str = "fromager-build-backend-requirements.txt";
/// Embedded sdist requirements file inside `.dist-info`.
const BUILD_SDIST_REQUIREMENTS_FILE: &str = "fromager-build-sdist-requirements.txt";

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
///
/// `config_settings` entries are forwarded as `--config-setting KEY=VALUE`
/// flags on the build hooks. The get-requires hooks never receive them, and an
/// empty or absent map adds no flags.
pub fn run_shim(
    venv_python: &Path,
    source_dir: &Path,
    hook: ShimHook,
    outdir: Option<&Path>,
    config_settings: Option<&BTreeMap<String, String>>,
) -> Result<ShimOutput> {
    run_shim_with_env(
        venv_python,
        source_dir,
        hook,
        outdir,
        &BTreeMap::new(),
        config_settings,
    )
}

/// Run one PEP 517 hook with `extra_env` layered over the filtered environment.
fn run_shim_with_env(
    venv_python: &Path,
    source_dir: &Path,
    hook: ShimHook,
    outdir: Option<&Path>,
    extra_env: &BTreeMap<String, String>,
    config_settings: Option<&BTreeMap<String, String>>,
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
    if let Some(settings) = config_settings.filter(|settings| !settings.is_empty()) {
        for (key, value) in settings {
            command
                .arg("--config-setting")
                .arg(format!("{key}={value}"));
        }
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

/// Resolve the shim script: `FROMAGER_SHIM_PATH` first, then locations relative
/// to the running executable and to the crate source tree.
///
/// Packaged binaries must set `FROMAGER_SHIM_PATH`, because the compile-time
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
    let graph_path = work_dir.join(GRAPH_FILE);
    let mut graph = if graph_path.exists() {
        read_graph(&graph_path)?
    } else {
        BuildGraph::from_plan(&plan)?
    };
    // Only the planned packages are built; the graph may also carry the
    // unplanned build dependencies recorded by prepare.
    graph.set_planned_from_plan(&plan);
    let order = graph.build_order()?;
    for directory in [BUILT_SDISTS_DIR, INDEX_DIR, WHEELS_BUILD_DIR, UV_CACHE_DIR] {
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
    let plan_versions = resolved_versions(&plan);
    for name in order {
        let package = packages
            .get(&name)
            .with_context(|| format!("package {name} is missing from the plan"))?;
        build_package(
            &work_dir,
            package,
            settings,
            settings_dir,
            &mut graph,
            &plan_versions,
            &build_order_path,
            offline,
        )
        .await
        .with_context(|| format!("building {} {}", package.name, package.version))?;
        // Persist after every package: a failure later in the run must not
        // discard the edges of the packages already built, because a re-run
        // reuses their wheels and would never re-record them.
        graph.write_graph(&graph_path)?;
    }
    Ok(())
}

/// Build one package: discover requirements, install them, build the sdist and
/// wheel, publish the wheel, and record the package in the build order.
///
/// The build-backend and build-sdist hook requirements are recorded as edges of
/// `graph`, with their versions read back from the build venv.
#[allow(clippy::too_many_arguments)]
async fn build_package(
    work_dir: &Path,
    package: &PlanPackage,
    settings: &Settings,
    settings_dir: Option<&Path>,
    graph: &mut BuildGraph,
    plan_versions: &BTreeMap<String, String>,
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

    // The flat-index cache gate: a wheel already carrying the tag this build
    // would produce needs no rebuild.
    let index = work_dir.join(INDEX_DIR);
    let expected_tag = build_tag(settings, &package_settings, &package.version)
        .with_context(|| format!("computing the build tag for {canonical}"))?;
    if reusable_wheel(&index, &canonical, &package.version, &expected_tag)? {
        println!(
            "found existing wheel for {} {} with build tag {}",
            canonical, package.version, expected_tag
        );
        return append_build_order(build_order_path, build_order_entry(package, graph, true));
    }

    let env = package_env(work_dir, settings, &package_settings, offline);

    let build_metadata = read_build_metadata(work_dir, &id)
        .with_context(|| format!("reading the build metadata of {canonical}"))?;

    let backend_requires = match run_shim_with_env(
        &venv_python,
        &source_dir,
        ShimHook::GetRequiresWheel,
        None,
        &env,
        None,
    )? {
        ShimOutput::Requires(requires) => requires,
        ShimOutput::Artifact(_) => bail!("the get-requires hook returned an artifact"),
    };
    if !backend_requires.is_empty() {
        install_requires(&venv_python, &backend_requires, work_dir, settings, &env).await?;
    }

    // The sdist hook's requirements must be installed before build-sdist runs.
    let sdist_requires = match run_shim_with_env(
        &venv_python,
        &source_dir,
        ShimHook::GetRequiresSdist,
        None,
        &env,
        None,
    )? {
        ShimOutput::Requires(requires) => requires,
        ShimOutput::Artifact(_) => bail!("the get-requires hook returned an artifact"),
    };
    if !sdist_requires.is_empty() {
        install_requires(&venv_python, &sdist_requires, work_dir, settings, &env).await?;
    }
    if !backend_requires.is_empty() || !sdist_requires.is_empty() {
        // The versions the install resolved are the real targets of these
        // edges; planned packages are a fallback for anything not listed.
        let mut resolved = installed_versions(&venv_python, work_dir, settings).await?;
        for (name, version) in plan_versions {
            resolved
                .entry(name.clone())
                .or_insert_with(|| version.clone());
        }
        let parent_key = format!("{canonical}=={}", package.version);
        graph.record_requirements(
            &parent_key,
            ReqType::BuildBackend,
            &backend_requires,
            &resolved,
        )?;
        graph.record_requirements(&parent_key, ReqType::BuildSdist, &sdist_requires, &resolved)?;
    }

    let sdist_dir = work_dir.join(BUILT_SDISTS_DIR);
    run_shim_with_env(
        &venv_python,
        &source_dir,
        ShimHook::BuildSdist,
        Some(&sdist_dir),
        &env,
        Some(&package_settings.config_settings),
    )
    .context("building the source distribution")?;

    let staging = work_dir.join(WHEELS_BUILD_DIR);
    let artifact = match run_shim_with_env(
        &venv_python,
        &source_dir,
        ShimHook::BuildWheel,
        Some(&staging),
        &env,
        Some(&package_settings.config_settings),
    )
    .context("building the wheel")?
    {
        ShimOutput::Artifact(path) => path,
        ShimOutput::Requires(_) => bail!("the build-wheel hook returned requirements"),
    };

    // Repack under the computed build tag and publish only the tagged wheel, so
    // a stale wheel is replaced only after the new build has succeeded.
    let unpack_dir = work_dir.join(WHEEL_UNPACK_DIR).join(&id);
    if unpack_dir.exists() {
        fs::remove_dir_all(&unpack_dir)
            .with_context(|| format!("removing {}", unpack_dir.display()))?;
    }
    let (root, _) = unpack_wheel(&artifact, &unpack_dir)
        .with_context(|| format!("unpacking {}", artifact.display()))?;
    embed_metadata(
        &root,
        &canonical,
        settings_dir,
        &build_metadata.build_system.requires,
        &backend_requires,
        &sdist_requires,
    )
    .context("embedding the build metadata")?;
    let tagged = repack_wheel(&root, &staging, &expected_tag)
        .with_context(|| format!("repacking {}", artifact.display()))?;
    fs::remove_dir_all(&unpack_dir)
        .with_context(|| format!("removing {}", unpack_dir.display()))?;
    fs::remove_file(&artifact)
        .with_context(|| format!("removing the untagged wheel {}", artifact.display()))?;
    publish_wheel(&tagged, &canonical, &package.version, &index)?;

    append_build_order(build_order_path, build_order_entry(package, graph, false))
}

/// Write the fromager-compatible metadata files into the unpacked wheel's
/// `.dist-info` directory.
///
/// `root` is the unpacked wheel root, named `{dist_name}-{version}` exactly as
/// the wheel's `.dist-info` directory, so appending `.dist-info` finds it.
fn embed_metadata(
    root: &Path,
    canonical: &str,
    settings_dir: Option<&Path>,
    system_requires: &[String],
    backend_requires: &[String],
    sdist_requires: &[String],
) -> Result<()> {
    let root_name = root
        .file_name()
        .and_then(OsStr::to_str)
        .with_context(|| format!("unpacked wheel root {} has no file name", root.display()))?;
    let dist_info = format!("{root_name}.dist-info");
    let dist_info = Path::new(&dist_info);

    let settings = serialize_package_settings(settings_dir, canonical)
        .with_context(|| format!("serializing the settings of {canonical}"))?;
    add_dist_info_file(root, dist_info, BUILD_SETTINGS_FILE, settings.as_bytes())?;
    for (name, requires) in [
        (BUILD_SYSTEM_REQUIREMENTS_FILE, system_requires),
        (BUILD_BACKEND_REQUIREMENTS_FILE, backend_requires),
        (BUILD_SDIST_REQUIREMENTS_FILE, sdist_requires),
    ] {
        let contents = render_requirements(requires);
        add_dist_info_file(root, dist_info, name, contents.as_bytes())?;
    }
    Ok(())
}

/// Render requirement sets as sorted, deduplicated, one-per-line content.
fn render_requirements(requirements: &[String]) -> String {
    let mut rendered = String::new();
    for requirement in requirements
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>()
    {
        rendered.push_str(requirement);
        rendered.push('\n');
    }
    rendered
}

/// Build the `build-order.json` entry of `package`, marking whether its wheel
/// was reused from the flat index.
fn build_order_entry(package: &PlanPackage, graph: &BuildGraph, reused: bool) -> BuildOrderEntry {
    let canonical = canonicalize(&package.name);
    BuildOrderEntry {
        req: format!("{canonical}=={}", package.version),
        constraint: String::new(),
        dist: canonical.clone(),
        version: package.version.to_string(),
        prebuilt: false,
        source_url: package.sdist_url.clone(),
        source_url_type: SourceUrlType::Sdist,
        source_provider: None,
        why: why(graph, &canonical),
        reused,
    }
}

/// Whether the flat index already holds a wheel of `canonical` at `version`
/// whose parsed build tag equals `expected_tag`.
fn reusable_wheel(
    index: &Path,
    canonical: &str,
    version: &Version,
    expected_tag: &str,
) -> Result<bool> {
    for path in matching_wheels(index, canonical, version)? {
        if parse_wheel_filename(&path)?.build_tag.as_deref() == Some(expected_tag) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the wheel at `path` belongs to `canonical` at `version`.
///
/// The distribution name in the file name is canonicalized before comparison,
/// because backends may preserve the project's case (for example `PyYAML`).
fn wheel_matches(path: &Path, canonical: &str, version: &Version) -> Result<bool> {
    let parsed = parse_wheel_filename(path)?;
    Ok(canonicalize(&parsed.dist_name) == canonical && parsed.version == *version)
}

/// List the wheels in `index` belonging to `canonical` at `version`.
///
/// A missing index yields no wheels, so the first build has nothing to reuse.
fn matching_wheels(index: &Path, canonical: &str, version: &Version) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(index) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", index.display()));
        }
    };
    let mut wheels = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("reading {}", index.display()))?
            .path();
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if path.is_file() && name.ends_with(".whl") && wheel_matches(&path, canonical, version)? {
            wheels.push(path);
        }
    }
    wheels.sort();
    Ok(wheels)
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
    let mut env = uv_env(work_dir, settings, offline);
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
        .arg(venv_python)
        .args(index_args(settings))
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

/// Move a tagged wheel into the flat index after checking its name.
///
/// The distribution name is compared in canonical form, because a backend may
/// preserve the project's case in the wheel file name. Wheels of the same
/// package and version carrying an older build tag are removed now that the new
/// build has succeeded.
fn publish_wheel(artifact: &Path, canonical: &str, version: &Version, index: &Path) -> Result<()> {
    let file_name = artifact
        .file_name()
        .and_then(OsStr::to_str)
        .with_context(|| format!("built artifact {} has no filename", artifact.display()))?;
    let parsed = parse_wheel_filename(artifact)
        .with_context(|| format!("parsing the built wheel {}", artifact.display()))?;
    ensure!(
        canonicalize(&parsed.dist_name) == canonical,
        "built wheel {file_name} is for {}, not the canonical package name {canonical}",
        parsed.dist_name
    );
    remove_stale_wheels(index, canonical, version)?;
    let destination = index.join(file_name);
    fs::rename(artifact, &destination)
        .with_context(|| format!("moving {} to {}", artifact.display(), destination.display()))
}

/// Remove every wheel in `index` belonging to `canonical` at `version`.
///
/// The match covers any build tag or distribution-name casing, so it removes
/// the wheels of every earlier build of this package version.
fn remove_stale_wheels(index: &Path, canonical: &str, version: &Version) -> Result<()> {
    for path in matching_wheels(index, canonical, version)? {
        fs::remove_file(&path)
            .with_context(|| format!("removing stale wheel {}", path.display()))?;
    }
    Ok(())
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

/// How the source behind a build-order entry was obtained.
///
/// fromager records this legacy classification next to the source URL. M2 has
/// no prebuilt or override sources, so every entry is [`SourceUrlType::Sdist`],
/// but the full set is modeled for parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SourceUrlType {
    /// A source distribution built from source.
    Sdist,
    /// A wheel taken from a prebuilt cache.
    Prebuilt,
    /// A source supplied by an override.
    Override,
}

/// One entry of `build-order.json`.
#[derive(Debug, Serialize, Deserialize)]
struct BuildOrderEntry {
    /// Requirement string recorded for the package.
    req: String,
    /// Active version constraint; always present, empty when unconstrained.
    constraint: String,
    /// Canonical distribution name.
    dist: String,
    /// Resolved version.
    version: String,
    /// Whether the wheel was taken from a prebuilt cache.
    prebuilt: bool,
    /// URL of the source distribution.
    source_url: String,
    /// How the source was obtained.
    source_url_type: SourceUrlType,
    /// Provider that produced the source; only written when a source resolver
    /// is configured, which M2 does not support.
    #[serde(skip_serializing_if = "Option::is_none")]
    source_provider: Option<String>,
    /// Why the package is in the order.
    why: String,
    /// Whether the wheel was reused from the flat index instead of built.
    reused: bool,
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
