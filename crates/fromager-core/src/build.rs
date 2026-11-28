//! Build stage: drive PEP 517 hooks through the shim for every planned package
//! and publish the wheels to the flat index.
//!
//! Packages are dispatched by [`crate::scheduler`] as soon as every planned
//! package they need at build time is complete. Each package's own hooks run
//! sequentially; only different packages overlap.
//!
//! The source distribution is produced by the strategy the effective source
//! selects: [`BuildSdist::Pep517`] calls the backend's `build_sdist` hook,
//! while [`BuildSdist::Tarball`] repacks the prepared source tree with
//! [`default_build_sdist`] and calls no `build_sdist` hook. Both strategies
//! still discover and embed the sdist requirements.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use flate2::Compression;
use flate2::write::GzEncoder;
use pep440_rs::Version;
use serde::{Deserialize, Serialize};
use tar::{Builder, EntryType, Header};

use crate::config::{
    PackageSettings, Settings, build_tag, load_package_settings, serialize_package_settings,
};
use crate::elfdeps::ElfDependencies;
use crate::fndcompat::WheelCache;
use crate::graph::{BuildGraph, GRAPH_FILE, ReqType, read_graph};
use crate::patchops::apply_dist_info_patches;
use crate::plan::{PlanPackage, TargetSet, graph_key, read_plan, resolved_versions, verify_uv};
use crate::prepare::{
    BuildMetadata, DownloadFailure, read_build_metadata, read_existing_build_metadata,
};
use crate::provenance::{
    CACHE_REUSE, Lineage, PROVENANCE_FILE, ProvenanceIndex, UpstreamIdentity, hash_file,
};
use crate::pytarget::{PyTarget, serves, wheel_tags_from_filename};
use crate::requirements::{Constraints, canonicalize};
use crate::source::{BuildSdist, SourceKind, effective_source};
use crate::uv::{
    DEFAULT_UV_TIMEOUT, UV_CACHE_DIR, index_args_with_cache, installed_versions, subprocess_env,
    uv_env_for_python,
};
use crate::wheel::{
    add_dist_info_file, matching_wheels_in, parse_wheel_filename, remove_stale_wheels_for_target,
    repack_wheel, unpack_wheel,
};

/// Name of the machine-readable failure report inside the work directory.
pub const PARTIAL_FAILURES_FILE: &str = "partial-failures.json";

/// Failure classification of an optional target resolution skipped.
///
/// A resolution-level skip contributes no packages, so every planned package
/// still has a wheel and the run can be collected. A build-level skip uses
/// `skipped-optional-target-build` instead and leaves an incomplete tree.
pub const ERROR_SKIPPED_TARGET: &str = "skipped-optional-target";

/// Default timeout of one PEP 517 hook subprocess: 30 minutes.
///
/// A hook that hangs would otherwise pin a worker forever. Tests shrink it
/// through [`BuildOptions::shim_timeout`].
pub const DEFAULT_SHIM_TIMEOUT: Duration = Duration::from_secs(30 * 60);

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
/// The subprocess inherits the filtered parent environment with the build
/// venv's script directory prepended to `PATH`; [`build`] adds the per-package
/// environment on top through its internal helper. The hook is bounded by
/// [`DEFAULT_SHIM_TIMEOUT`].
///
/// `config_settings` entries are forwarded as `--config-setting KEY=VALUE`
/// flags on the build hooks. The get-requires hooks never receive them, and an
/// empty or absent map adds no flags.
pub async fn run_shim(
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
        DEFAULT_SHIM_TIMEOUT,
    )
    .await
}

/// The filtered parent environment with `extra_env` layered on top, the build
/// venv's script directory prepended to `PATH`, and `VIRTUAL_ENV` pointing at
/// the venv root.
///
/// PEP 517 backends shell out to console scripts installed as build
/// requirements (`ninja`, `meson`, `cython`), which they expect on `PATH` the
/// way an activated venv provides it, and some look for `VIRTUAL_ENV` to find
/// the environment (maturin). The venv bin leads whatever `PATH` the layering
/// produced, matching fromager's build environment.
fn shim_env(extra_env: &BTreeMap<String, String>, venv_python: &Path) -> BTreeMap<String, String> {
    let mut env = subprocess_env(extra_env);
    if let Some(venv_bin) = venv_python.parent() {
        match env.get_mut("PATH") {
            Some(path) => {
                path.insert_str(0, &format!("{}:", venv_bin.display()));
            }
            None => {
                env.insert(
                    "PATH".to_owned(),
                    format!("{}:/usr/bin", venv_bin.display()),
                );
            }
        }
        if let Some(venv_root) = venv_bin.parent() {
            env.insert("VIRTUAL_ENV".to_owned(), venv_root.display().to_string());
        }
    }
    env
}

/// Run one PEP 517 hook with `extra_env` layered over the filtered environment.
///
/// The hook process is killed if it outlives `timeout`, and the error names the
/// hook, the source tree, the timeout, and the command.
async fn run_shim_with_env(
    venv_python: &Path,
    source_dir: &Path,
    hook: ShimHook,
    outdir: Option<&Path>,
    extra_env: &BTreeMap<String, String>,
    config_settings: Option<&BTreeMap<String, String>>,
    timeout: Duration,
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

    let mut command = tokio::process::Command::new(venv_python);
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
    let env = shim_env(extra_env, venv_python);
    command
        .env_clear()
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let command_line = format!(
        "{} {} {} {}",
        venv_python.display(),
        shim.display(),
        hook.command(),
        source_dir.display()
    );
    let child = command
        .spawn()
        .with_context(|| format!("running the PEP 517 shim for {}", source_dir.display()))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "the {} hook for {} timed out after {timeout:?} (command: {command_line})",
                hook.command(),
                source_dir.display()
            )
        })?
        .with_context(|| format!("waiting for the PEP 517 shim for {}", source_dir.display()))?;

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

/// One row of `work-dir/partial-failures.json`, in fromager's shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRecord {
    /// `name==version`, or the bare name when the version is unknown.
    pub name: String,
    /// Resolved version, `None` when unresolved.
    pub version: Option<String>,
    /// Pipeline phase that recorded the failure, such as `build`.
    pub phase: String,
    /// Short classification, such as `build-failed` or
    /// `skipped-runtime-dependent`.
    pub error_type: String,
    /// Human-readable error message.
    pub message: String,
}

/// The document written to `work-dir/partial-failures.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureReport {
    /// Recorded failures, sorted by [`FailureRecord::name`].
    pub failures: Vec<FailureRecord>,
}

/// How a build run ended.
///
/// A `Result<BuildOutcome>` keeps the three CLI cases distinct instead of
/// collapsing them into `Result<()>`: [`BuildOutcome::Complete`] maps to exit
/// 0, [`BuildOutcome::PartialFailures`] to exit 3, and an `Err` is a hard
/// failure (exit 1). The CLI owns the numeric mapping; the scheduler decides
/// the roles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildOutcome {
    /// Every planned package built successfully.
    Complete,
    /// A best-effort run finished with recorded failures, sorted by name.
    PartialFailures(Vec<FailureRecord>),
}

impl BuildOutcome {
    /// Whether the artifact collection step can run on this outcome.
    ///
    /// A best-effort run is collectable when its only failures are
    /// resolution-level optional-target skips: those targets contributed no
    /// packages, so the remaining targets' wheels are complete. Any build-level
    /// failure, including `skipped-optional-target-build`, leaves a half-built
    /// dependency tree that must not be collected.
    pub fn is_collectable(&self) -> bool {
        match self {
            BuildOutcome::Complete => true,
            BuildOutcome::PartialFailures(failures) => failures
                .iter()
                .all(|failure| failure.error_type == ERROR_SKIPPED_TARGET),
        }
    }
}

/// Options controlling how the build stage runs.
#[derive(Debug, Clone)]
pub struct BuildOptions {
    /// Maximum number of packages built concurrently.
    ///
    /// Must be at least one. [`BuildOptions::default`] uses the number of
    /// available CPUs.
    pub max_workers: usize,
    /// Timeout applied to each PEP 517 hook subprocess.
    ///
    /// Defaults to [`DEFAULT_SHIM_TIMEOUT`]. Tests shrink it to exercise the
    /// timeout path without waiting.
    pub shim_timeout: Duration,
    /// Whether runtime-only dependents of a failed package are skipped and
    /// recorded instead of hard-stopping the run.
    ///
    /// Build-time dependents of a failed package hard-stop the run in both
    /// modes, because they cannot build without the failed package's wheel.
    pub best_effort: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            max_workers: default_max_workers(),
            shim_timeout: DEFAULT_SHIM_TIMEOUT,
            best_effort: false,
        }
    }
}

/// The number of available CPUs, or one when the count is unknown.
fn cpu_count() -> usize {
    std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
}

/// The scheduler's default worker count: one worker per CPU.
fn default_max_workers() -> usize {
    cpu_count()
}

/// Immutable inputs shared by every package build of one run.
pub(crate) struct BuildContext {
    /// Absolute work directory shared by all stages.
    pub(crate) work_dir: PathBuf,
    /// Global settings.
    pub(crate) settings: Settings,
    /// Per-target build environments selected from the plan.
    pub(crate) targets: TargetSet,
    /// Per-package settings directory, if configured.
    pub(crate) settings_dir: Option<PathBuf>,
    /// Planned versions by canonical package name.
    pub(crate) plan_versions: BTreeMap<String, String>,
    /// Scheduler and subprocess options.
    pub(crate) options: BuildOptions,
    /// Whether uv may use only the warmed cache and the flat index.
    pub(crate) offline: bool,
    /// Remote wheel cache consulted before a package is built, when configured.
    pub(crate) cache: Option<WheelCache>,
    /// Active constraints, used by the dist-info-metadata patch operations.
    pub(crate) constraints: Constraints,
}

/// State shared by the concurrent package tasks.
///
/// The graph, the completion-ordered build order, and their files live behind
/// one mutex. A package finalizes under that mutex, so concurrent completions
/// serialize their index publish and state-file writes and a reader never sees
/// a half-written file.
pub(crate) struct SharedState {
    /// Graph updated with the build edges discovered while building.
    pub(crate) graph: BuildGraph,
    /// Build-order entries in completion order.
    build_order: Vec<BuildOrderEntry>,
    /// Digest lineage of every package built in this work dir.
    provenance: ProvenanceIndex,
    /// Path of `graph.json`.
    graph_path: PathBuf,
    /// Path of `build-order.json`.
    build_order_path: PathBuf,
    /// Path of `provenance-index.json`.
    provenance_path: PathBuf,
    /// Flat index receiving the built wheels.
    index_dir: PathBuf,
}

impl SharedState {
    /// Write the graph, the build order, and the provenance index, each
    /// atomically.
    fn persist(&self) -> Result<()> {
        self.graph.write_graph(&self.graph_path)?;
        write_build_order(&self.build_order_path, &self.build_order)?;
        self.provenance.write(&self.provenance_path)
    }
}

/// Run `action` with the shared state locked.
///
/// `action` must not await: the lock is a `std::sync::Mutex` and every state
/// update is short, synchronous file or in-memory work.
fn with_state<T>(
    state: &Mutex<SharedState>,
    action: impl FnOnce(&mut SharedState) -> Result<T>,
) -> Result<T> {
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    action(&mut guard)
}

/// Build every package of `work_dir/plan.lock` with the default options.
///
/// Uses one worker per available CPU; see [`build_with_options`].
pub async fn build(
    work_dir: &Path,
    settings: &Settings,
    settings_dir: Option<&Path>,
    offline: bool,
) -> Result<BuildOutcome> {
    build_with_options(
        work_dir,
        settings,
        settings_dir,
        offline,
        &BuildOptions::default(),
    )
    .await
}

/// Build every package of `work_dir/plan.lock`.
///
/// [`crate::scheduler`] dispatches a package as soon as every planned package
/// it needs at build time is complete, up to `options.max_workers` at once.
/// Wheels are published to `work/index/`, each package is appended to
/// `work/build-order.json` in completion order, and `graph.json` is rewritten
/// with the build edges discovered while building.
pub async fn build_with_options(
    work_dir: &Path,
    settings: &Settings,
    settings_dir: Option<&Path>,
    offline: bool,
    options: &BuildOptions,
) -> Result<BuildOutcome> {
    build_with_cache(
        work_dir,
        settings,
        settings_dir,
        offline,
        options,
        None,
        &Constraints::default(),
    )
    .await
}

/// Build every package of `work_dir/plan.lock`, consulting a remote wheel
/// cache first.
///
/// Behaves like [`build_with_options`]. Before a package is built, the cache
/// gate looks for a wheel of the same canonical name and exact version under
/// the build tag this build would produce; a hit is downloaded with its
/// published digest into the flat index and the build is skipped. The cache is
/// also layered onto build-requirement installs as an extra index, so a cached
/// dependency serves the build.
///
/// `constraints` are the active constraint files. The
/// `pin-requires-dist-to-constraint` patch operation pins wheel metadata to
/// their exact `==` entries.
pub async fn build_with_cache(
    work_dir: &Path,
    settings: &Settings,
    settings_dir: Option<&Path>,
    offline: bool,
    options: &BuildOptions,
    cache: Option<WheelCache>,
    constraints: &Constraints,
) -> Result<BuildOutcome> {
    ensure!(
        options.max_workers >= 1,
        "the number of build workers must be at least 1"
    );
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
    for directory in [BUILT_SDISTS_DIR, INDEX_DIR, WHEELS_BUILD_DIR, UV_CACHE_DIR] {
        let directory = work_dir.join(directory);
        fs::create_dir_all(&directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }

    let build_order_path = work_dir.join(BUILD_ORDER_FILE);
    write_build_order(&build_order_path, &[])?;

    let context = Arc::new(BuildContext {
        work_dir: work_dir.clone(),
        settings: settings.clone(),
        targets: TargetSet::from_plan(&plan),
        settings_dir: settings_dir.map(Path::to_path_buf),
        plan_versions: resolved_versions(&plan),
        options: options.clone(),
        offline,
        cache,
        constraints: constraints.clone(),
    });
    let provenance_path = work_dir.join(PROVENANCE_FILE);
    let state = Arc::new(Mutex::new(SharedState {
        graph,
        build_order: Vec::new(),
        // A work dir reused by a later run keeps the lineages recorded by the
        // earlier one, so each build appends to the existing index.
        provenance: ProvenanceIndex::read(&provenance_path)?,
        graph_path,
        build_order_path,
        provenance_path,
        index_dir: work_dir.join(INDEX_DIR),
    }));
    crate::scheduler::run(state, &plan, context).await
}

/// Planned packages a build environment installed at another version.
///
/// The install resolves against the flat index and the configured indexes, so
/// on a first run a planned dependency whose wheel is not in the flat index yet
/// can resolve to a version an index publishes. Each tuple is the canonical
/// name, the planned version, and the installed version.
fn version_skews<'a>(
    installed: &'a BTreeMap<String, String>,
    planned: &'a BTreeMap<String, String>,
) -> Vec<(&'a str, &'a str, &'a str)> {
    installed
        .iter()
        .filter_map(|(name, installed)| {
            planned
                .get(name)
                .filter(|planned| *planned != installed)
                .map(|planned| (name.as_str(), planned.as_str(), installed.as_str()))
        })
        .collect()
}

/// Build one package: discover requirements, install them, build the sdist and
/// wheel, publish the wheel, and record the package in the build order.
///
/// The build-backend and build-sdist hook requirements are recorded as edges of
/// the shared graph, with their versions read back from the build venv. The
/// final publish and state-file writes run under the shared lock.
pub(crate) async fn build_package(
    package: &PlanPackage,
    context: &BuildContext,
    state: &Mutex<SharedState>,
) -> Result<()> {
    let work_dir = &context.work_dir;
    let settings = &context.settings;
    let canonical = canonicalize(&package.name);
    // The staging id and the graph key carry the package's target, so two
    // target variants of one distribution never share a build environment and
    // stay distinct in the graph, provenance, and build order.
    let target = context.targets.target_for(package);
    let python = target.uv_selector();
    let id = context.targets.work_id(package);
    let key = graph_key(package);
    let source_dir = work_dir.join(SOURCES_DIR).join(&id);
    let venv_python = work_dir.join(VENVS_DIR).join(&id).join("bin/python");
    let package_settings = match context.settings_dir.as_deref() {
        Some(dir) => load_package_settings(dir, &canonical)?,
        None => PackageSettings::default(),
    };
    // The legacy `build_dir` setting moves the root every backend hook runs in,
    // matching fromager's `pbi.build_dir`.
    let build_root = package_settings.build_root(&source_dir);

    // The flat-index cache gate: a wheel already carrying the tag this build
    // would produce needs no rebuild.
    let index = work_dir.join(INDEX_DIR);

    // A prebuilt package never builds: prepare staged the verified wheel, and
    // this stage only records it. The graph and build-order parity fields say
    // so, and the wheel is already in the flat index finish collects from.
    let source = effective_source(&package_settings, &settings.variant);
    if source.source_kind() == Some(SourceKind::PrebuiltWheel) {
        // Several targets may have staged a wheel for one distribution/version;
        // adopt the one whose tags serve this package's target.
        let staged = matching_wheels_in(&index, &canonical, &package.version)?
            .into_iter()
            .find(|path| wheel_tags_from_filename(path).is_ok_and(|tags| serves(target, &tags)));
        let wheel = staged.with_context(|| {
            format!(
                "no prebuilt wheel for {canonical} {} serving {target} in {}; run prepare first",
                package.version,
                index.display()
            )
        })?;
        let wheel_sha256 = hash_file(&wheel)?;
        with_state(state, |state| {
            state.graph.mark_prebuilt(&key, None)?;
            // A prebuilt wheel is adopted, never built: its own digest is both
            // the upstream identity and the wheel digest.
            state.provenance.record(
                &key,
                Lineage {
                    upstream: UpstreamIdentity {
                        url: graph_download_url(&state.graph, package),
                        expected_sha256: None,
                        observed_sha256: Some(wheel_sha256.clone()),
                        git_commit: None,
                    },
                    prepared_tree_sha256: None,
                    sdist_sha256: None,
                    wheel_sha256: wheel_sha256.clone(),
                    target: Some(target.to_string()),
                    transformations: vec![CACHE_REUSE.to_owned()],
                },
            );
            state.build_order.push(build_order_entry(
                package,
                &state.graph,
                true,
                true,
                wheel_sha256,
            ));
            state.persist()
        })?;
        return Ok(());
    }

    let expected_tag = build_tag(settings, &package_settings, &package.version)
        .with_context(|| format!("computing the build tag for {canonical}"))?;
    if let Some(wheel) =
        reusable_wheel(&index, &canonical, &package.version, &expected_tag, target)?
    {
        println!(
            "found existing wheel for {} {} with build tag {} serving {}",
            canonical, package.version, expected_tag, target
        );
        let wheel_sha256 = hash_file(&wheel)?;
        let metadata = read_existing_build_metadata(work_dir, &id)?;
        with_state(state, |state| {
            let (upstream, prepared_tree_sha256) =
                reused_identity(metadata.as_ref(), package, &state.graph);
            state.provenance.record(
                &key,
                Lineage {
                    upstream,
                    prepared_tree_sha256,
                    sdist_sha256: None,
                    wheel_sha256: wheel_sha256.clone(),
                    target: Some(target.to_string()),
                    transformations: vec![CACHE_REUSE.to_owned()],
                },
            );
            state.build_order.push(build_order_entry(
                package,
                &state.graph,
                true,
                false,
                wheel_sha256,
            ));
            state.persist()
        })?;
        return Ok(());
    }

    // The remote cache gate: a wheel published under this exact name, version,
    // and build tag whose tags serve this target is adopted instead of rebuilt.
    // Build tags are target-independent, so the tag check alone would adopt a
    // cached cp312 wheel for a cp314 build. A digest mismatch is fatal; a
    // transport failure falls through to a real build, so a cache outage only
    // costs build time.
    if let Some(cache) = &context.cache
        && let Some(cached) = cache
            .find(&canonical, &package.version, &expected_tag, target)
            .await?
    {
        remove_stale_wheels_for_target(&index, &canonical, &package.version, target)?;
        // The cache publishes bare file names; joining only the file name keeps
        // a hostile entry from writing outside the flat index.
        let cached_name = Path::new(&cached.filename)
            .file_name()
            .with_context(|| format!("cached wheel {} has no file name", cached.filename))?;
        let destination = index.join(cached_name);
        match cache.download(&cached, &destination).await {
            Ok(_) => {
                println!(
                    "found cached wheel for {} {} with build tag {} serving {}",
                    canonical, package.version, expected_tag, target
                );
                let wheel_sha256 = hash_file(&destination)?;
                let metadata = read_existing_build_metadata(work_dir, &id)?;
                with_state(state, |state| {
                    let (upstream, prepared_tree_sha256) =
                        reused_identity(metadata.as_ref(), package, &state.graph);
                    state.provenance.record(
                        &key,
                        Lineage {
                            upstream,
                            prepared_tree_sha256,
                            sdist_sha256: None,
                            wheel_sha256: wheel_sha256.clone(),
                            target: Some(target.to_string()),
                            transformations: vec![CACHE_REUSE.to_owned()],
                        },
                    );
                    state.build_order.push(build_order_entry(
                        package,
                        &state.graph,
                        true,
                        false,
                        wheel_sha256,
                    ));
                    state.persist()
                })?;
                return Ok(());
            }
            Err(DownloadFailure::DigestMismatch { expected, actual }) => {
                bail!(
                    "sha256 mismatch for cached wheel {} of {canonical} {}: expected {expected}, actual {actual}",
                    cached.filename,
                    package.version
                );
            }
            Err(DownloadFailure::Transport(error)) => {
                eprintln!(
                    "warning: cannot download the cached wheel {} for {canonical} {}: {error:#}; rebuilding from source",
                    cached.filename, package.version
                );
            }
        }
    }

    let env = package_env(
        work_dir,
        settings,
        &package_settings,
        context.offline,
        &python,
    );
    let cache_url = context.cache.as_ref().map(WheelCache::base_url);

    // The sdist strategy comes from the effective source, so a variant-level
    // `source:` overrides a package-level one with the usual precedence.
    let strategy = source.build_sdist().with_context(|| {
        format!(
            "the package has no build-sdist strategy under variant `{}` (provider `{}`)",
            settings.variant,
            source.provider()
        )
    })?;

    let build_metadata = read_build_metadata(work_dir, &id)
        .with_context(|| format!("reading the build metadata of {canonical}"))?;

    let backend_requires = match run_shim_with_env(
        &venv_python,
        &build_root,
        ShimHook::GetRequiresWheel,
        None,
        &env,
        None,
        context.options.shim_timeout,
    )
    .await?
    {
        ShimOutput::Requires(requires) => requires,
        ShimOutput::Artifact(_) => bail!("the get-requires hook returned an artifact"),
    };
    if !backend_requires.is_empty() {
        install_requires(
            &venv_python,
            &backend_requires,
            work_dir,
            settings,
            &env,
            cache_url,
        )
        .await?;
    }

    // The sdist requirements are always discovered and installed, whatever the
    // strategy: fromager records and embeds them regardless of `build_sdist`,
    // and only the build-sdist hook itself is gated on pep517. The tarball
    // path therefore still reports its sdist requirements.
    let sdist_requires = match run_shim_with_env(
        &venv_python,
        &build_root,
        ShimHook::GetRequiresSdist,
        None,
        &env,
        None,
        context.options.shim_timeout,
    )
    .await?
    {
        ShimOutput::Requires(requires) => requires,
        ShimOutput::Artifact(_) => bail!("the get-requires hook returned an artifact"),
    };
    if !sdist_requires.is_empty() {
        install_requires(
            &venv_python,
            &sdist_requires,
            work_dir,
            settings,
            &env,
            cache_url,
        )
        .await?;
    }
    let resolved = if backend_requires.is_empty() && sdist_requires.is_empty() {
        None
    } else {
        // The versions the install resolved are the real targets of these
        // edges; planned packages are a fallback for anything not listed.
        let mut resolved = installed_versions(&venv_python, work_dir, &python).await?;
        for (name, planned, installed) in version_skews(&resolved, &context.plan_versions) {
            eprintln!(
                "warning: the build environment for {canonical} {} installed {name} {installed}, but the plan pins {name} {planned}; on a first run the planned wheel may not be in the flat index yet",
                package.version
            );
        }
        for (name, version) in &context.plan_versions {
            resolved
                .entry(name.clone())
                .or_insert_with(|| version.clone());
        }
        Some(resolved)
    };

    let sdist_dir = work_dir.join(BUILT_SDISTS_DIR);
    let sdist_artifact = match strategy {
        BuildSdist::Pep517 => match run_shim_with_env(
            &venv_python,
            &build_root,
            ShimHook::BuildSdist,
            Some(&sdist_dir),
            &env,
            Some(&package_settings.config_settings),
            context.options.shim_timeout,
        )
        .await
        .context("building the source distribution")?
        {
            ShimOutput::Artifact(path) => path,
            ShimOutput::Requires(_) => bail!("the build-sdist hook returned requirements"),
        },
        BuildSdist::Tarball => {
            default_build_sdist(&build_root, &package.name, &package.version, &sdist_dir)
                .context("repacking the source distribution")?
        }
    };
    let sdist_sha256 = hash_file(&sdist_artifact)?;

    let staging = work_dir.join(WHEELS_BUILD_DIR);
    let artifact = match run_shim_with_env(
        &venv_python,
        &build_root,
        ShimHook::BuildWheel,
        Some(&staging),
        &env,
        Some(&package_settings.config_settings),
        context.options.shim_timeout,
    )
    .await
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
    let (root, wheel_file) = unpack_wheel(&artifact, &unpack_dir)
        .with_context(|| format!("unpacking {}", artifact.display()))?;
    let dist_info = unpacked_dist_info(&root)?;
    // Dist-info-metadata patch operations run on the assembled wheel, before
    // the fromager metadata files are embedded and the wheel is repacked.
    let patch_ops = package_settings.patch_ops();
    apply_dist_info_patches(
        &patch_ops,
        &dist_info,
        &package.version,
        &context.constraints,
    )
    .with_context(|| format!("applying the patch operations of {canonical}"))?;
    embed_metadata(
        &root,
        &canonical,
        context.settings_dir.as_deref(),
        &build_metadata.build_system.requires,
        &backend_requires,
        &sdist_requires,
        is_platform_tagged(&wheel_file.tags),
    )
    .context("embedding the build metadata")?;
    // The SBOM is generated after the patches, so it reads the METADATA the
    // wheel actually ships, and before the repack, so it lands in the wheel.
    crate::sbom::write_sbom(
        &dist_info,
        settings,
        &canonical,
        &package.version,
        &wheel_file.version,
        &target.to_string(),
    )
    .with_context(|| format!("writing the SBOM of {canonical}"))?;
    let tagged = repack_wheel(&root, &staging, &expected_tag)
        .with_context(|| format!("repacking {}", artifact.display()))?;
    fs::remove_dir_all(&unpack_dir)
        .with_context(|| format!("removing {}", unpack_dir.display()))?;
    fs::remove_file(&artifact)
        .with_context(|| format!("removing the untagged wheel {}", artifact.display()))?;
    let wheel_sha256 = hash_file(&tagged)?;
    // The build appends the steps it ran to the ones prepare recorded, in the
    // order they ran: repack the sdist, then assemble and embed the wheel
    // metadata.
    let mut transformations = build_metadata.transformations.clone();
    if strategy == BuildSdist::Tarball {
        transformations.push("sdist-repack".to_owned());
    }
    transformations.push("metadata-embed".to_owned());

    with_state(state, |state| {
        if let Some(resolved) = &resolved {
            state.graph.record_requirements(
                &key,
                ReqType::BuildBackend,
                &backend_requires,
                resolved,
                target,
            )?;
            state.graph.record_requirements(
                &key,
                ReqType::BuildSdist,
                &sdist_requires,
                resolved,
                target,
            )?;
        }
        publish_wheel(
            &tagged,
            &canonical,
            &package.version,
            &state.index_dir,
            target,
        )?;
        let (upstream, prepared_tree_sha256) =
            reused_identity(Some(&build_metadata), package, &state.graph);
        state.provenance.record(
            &key,
            Lineage {
                upstream,
                prepared_tree_sha256,
                sdist_sha256: Some(sdist_sha256),
                wheel_sha256: wheel_sha256.clone(),
                target: Some(target.to_string()),
                transformations,
            },
        );
        state.build_order.push(build_order_entry(
            package,
            &state.graph,
            false,
            false,
            wheel_sha256,
        ));
        state.persist()
    })
}

/// Repack `source_dir` as a reproducible `{dist_name}-{version}.tar.gz` sdist.
///
/// `dist_name` is the canonical package name with hyphens replaced by
/// underscores, as fromager names its built sdists. The underscore keeps the
/// rebuilt archive distinct from the downloaded, digest-verified archive that
/// prepare saves as `{name}-{version}.tar.gz`, so `finish` collects both.
///
/// This mirrors fromager's `default_build_sdist` rules:
///
/// - a `PKG-INFO` stub is written when the tree has none, so the sdist is
///   installable;
/// - entries are added in sorted order, with the top-level directory first;
/// - the owner and group are `root`/`0` and the modification time is the
///   epoch;
/// - the mode is normalized to `0755` for directories and executables and
///   `0644` for everything else;
/// - the gzip header carries no timestamp.
///
/// The prepared tree is what prepare left on disk (patched and vendored), so
/// two repacks of the same tree are byte-identical. The archive is written to
/// `outdir` through a temporary sibling and renamed into place, so a failure
/// mid-walk never leaves a partial `.tar.gz`.
///
/// The tarball strategy calls no `build_sdist` hook and takes no
/// `config_settings`; its sdist requirements are discovered separately, as in
/// fromager.
pub fn default_build_sdist(
    source_dir: &Path,
    package_name: &str,
    version: &Version,
    outdir: &Path,
) -> Result<PathBuf> {
    ensure!(
        source_dir.is_dir(),
        "missing source directory {}; run prepare first",
        source_dir.display()
    );
    ensure_pkg_info(source_dir, package_name, version)?;
    let stem = format!("{}-{version}", canonicalize(package_name).replace('-', "_"));
    fs::create_dir_all(outdir).with_context(|| format!("creating {}", outdir.display()))?;
    let destination = outdir.join(format!("{stem}.tar.gz"));
    let temporary = outdir.join(format!(".{stem}.tar.gz.tmp"));
    if let Err(err) = write_reproducible_tarball(source_dir, &stem, &temporary) {
        let _ = fs::remove_file(&temporary);
        return Err(err);
    }
    fs::rename(&temporary, &destination).with_context(|| {
        format!(
            "moving {} to {}",
            temporary.display(),
            destination.display()
        )
    })?;
    Ok(destination)
}

/// Write the reproducible tar.gz of `source_dir` to `destination`.
fn write_reproducible_tarball(source_dir: &Path, stem: &str, destination: &Path) -> Result<()> {
    let file = fs::File::create(destination)
        .with_context(|| format!("creating {}", destination.display()))?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    for relative in sorted_source_entries(source_dir)? {
        append_reproducible(&mut builder, source_dir, &relative, stem).with_context(|| {
            format!("adding {} to {}", relative.display(), destination.display())
        })?;
    }
    let encoder = builder
        .into_inner()
        .with_context(|| format!("finishing {}", destination.display()))?;
    encoder
        .finish()
        .with_context(|| format!("finishing {}", destination.display()))?;
    Ok(())
}

/// Write fromager's deterministic `PKG-INFO` stub when the tree has none.
///
/// An sdist without `PKG-INFO` is not installable. An existing file is left
/// untouched, so a backend-produced `PKG-INFO` is preserved.
fn ensure_pkg_info(source_dir: &Path, package_name: &str, version: &Version) -> Result<()> {
    let pkg_info = source_dir.join("PKG-INFO");
    if pkg_info.is_file() {
        return Ok(());
    }
    let contents = format!(
        "Metadata-Version: 1.0\nName: {package_name}\nVersion: {version}\n\
         Summary: Fromage stub PKG-INFO\n"
    );
    fs::write(&pkg_info, contents).with_context(|| format!("writing {}", pkg_info.display()))?;
    Ok(())
}

/// The source tree's relative paths, with `.` (the tree root) first.
///
/// The remaining paths are sorted lexicographically, matching fromager's
/// sorted walk of absolute paths: every path shares the tree prefix, so the
/// relative order is the same. Symlinked directories are recorded but not
/// descended into, as `os.walk` does by default.
fn sorted_source_entries(source_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    collect_source_entries(source_dir, Path::new(""), &mut entries)?;
    entries.sort();
    entries.insert(0, PathBuf::from("."));
    Ok(entries)
}

/// Recursively collect the relative paths under `root/relative`.
fn collect_source_entries(root: &Path, relative: &Path, entries: &mut Vec<PathBuf>) -> Result<()> {
    let directory = root.join(relative);
    let children =
        fs::read_dir(&directory).with_context(|| format!("reading {}", directory.display()))?;
    for child in children {
        let child = child.with_context(|| format!("reading {}", directory.display()))?;
        let child_relative = relative.join(child.file_name());
        let is_dir = child
            .file_type()
            .with_context(|| format!("reading the file type of {}", child.path().display()))?
            .is_dir();
        entries.push(child_relative.clone());
        if is_dir {
            collect_source_entries(root, &child_relative, entries)?;
        }
    }
    Ok(())
}

/// Append one source-tree entry to `builder` with reproducible metadata.
fn append_reproducible<W: std::io::Write>(
    builder: &mut Builder<W>,
    source_dir: &Path,
    relative: &Path,
    stem: &str,
) -> Result<()> {
    let path = source_dir.join(relative);
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("reading the metadata of {}", path.display()))?;
    let file_type = metadata.file_type();
    // fromager's `_tar_reset`: a directory or an owner-executable entry keeps
    // 0755; everything else becomes 0644.
    let executable = metadata.permissions().mode() & 0o100 != 0;
    let mode = if file_type.is_dir() || executable {
        0o755
    } else {
        0o644
    };
    let arcname = if relative == Path::new(".") {
        PathBuf::from(stem)
    } else {
        Path::new(stem).join(relative)
    };

    let mut header = Header::new_gnu();
    header.set_uid(0);
    header.set_gid(0);
    header.set_username("root")?;
    header.set_groupname("root")?;
    header.set_mtime(0);
    header.set_mode(mode);
    let data: Box<dyn std::io::Read> = if file_type.is_dir() {
        header.set_entry_type(EntryType::Directory);
        header.set_size(0);
        Box::new(std::io::empty())
    } else if file_type.is_symlink() {
        header.set_entry_type(EntryType::Symlink);
        header.set_size(0);
        // `set_link_name` cannot emit a GNU long-link entry, so a target
        // longer than the 100-byte header field is rejected rather than
        // silently truncated. Prepared trees use short relative targets.
        header.set_link_name(
            fs::read_link(&path)
                .with_context(|| format!("reading the symlink target of {}", path.display()))?,
        )?;
        Box::new(std::io::empty())
    } else {
        ensure!(
            file_type.is_file(),
            "unsupported file type in the source tree: {}",
            path.display()
        );
        header.set_entry_type(EntryType::Regular);
        header.set_size(metadata.len());
        Box::new(fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?)
    };
    builder
        .append_data(&mut header, &arcname, data)
        .with_context(|| format!("adding {}", arcname.display()))?;
    Ok(())
}

/// The `.dist-info` directory inside an unpacked wheel root.
///
/// The unpacked root is named `{dist_name}-{version}` exactly as the wheel's
/// `.dist-info` directory's stem, so appending the suffix finds it.
fn unpacked_dist_info(root: &Path) -> Result<PathBuf> {
    let root_name = root
        .file_name()
        .and_then(OsStr::to_str)
        .with_context(|| format!("unpacked wheel root {} has no file name", root.display()))?;
    Ok(root.join(format!("{root_name}.dist-info")))
}

/// Whether the wheel carries a platform tag other than `any`.
///
/// Fromager analyzes ELF dependencies only for platform wheels; a pure
/// `py3-none-any` wheel has no compiled objects to inspect. fromager's
/// `wheels.py` spells the check as `tag.platform != "all"`, which is always
/// true for wheel tags, but the intent is to skip purelib wheels.
fn is_platform_tagged(tags: &[String]) -> bool {
    tags.get(2).is_some_and(|platform| platform != "any")
}

/// Write the fromager-compatible metadata files into the unpacked wheel's
/// `.dist-info` directory.
///
/// `root` is the unpacked wheel root, named `{dist_name}-{version}` exactly as
/// the wheel's `.dist-info` directory, so appending `.dist-info` finds it.
/// ELF dependency files are written only for platform wheels on Linux, and
/// only when the analysis found something to report.
fn embed_metadata(
    root: &Path,
    canonical: &str,
    settings_dir: Option<&Path>,
    system_requires: &[String],
    backend_requires: &[String],
    sdist_requires: &[String],
    platform_tagged: bool,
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

    // Mirrors `_extra_metadata_elfdeps()`: shared library analysis runs for
    // platform wheels on Linux and creates each file only when non-empty.
    if cfg!(target_os = "linux") && platform_tagged {
        let dependencies = ElfDependencies::from_dirtree(root);
        dependencies
            .write(root, dist_info)
            .with_context(|| format!("writing the ELF dependencies of {canonical}"))?;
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

/// The source URL of `package` as the graph records it.
///
/// Prepare updates the node to the URL it actually downloaded from, so a
/// URL-template source reports its real URL and a prebuilt wheel reports the
/// wheel URL. A node with no URL falls back to the plan's sdist URL.
fn graph_download_url(graph: &BuildGraph, package: &PlanPackage) -> String {
    let key = graph_key(package);
    graph
        .node(&key)
        .map(|node| node.download_url.clone())
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| package.sdist_url.clone())
}

/// The upstream identity and prepared-tree digest for an adopted wheel.
///
/// The identity comes from the metadata prepare recorded, so a reused wheel
/// reports the same upstream as the build that produced it. Without metadata,
/// the plan's URL and published digest stand in and the tree digest is absent.
fn reused_identity(
    metadata: Option<&BuildMetadata>,
    package: &PlanPackage,
    graph: &BuildGraph,
) -> (UpstreamIdentity, Option<String>) {
    let url = graph_download_url(graph, package);
    let upstream = metadata
        .and_then(|metadata| metadata.upstream.clone())
        .unwrap_or_else(|| UpstreamIdentity {
            url,
            expected_sha256: Some(package.sdist_sha256.clone()).filter(|digest| !digest.is_empty()),
            observed_sha256: None,
            git_commit: None,
        });
    let prepared_tree_sha256 = metadata.and_then(|metadata| metadata.prepared_tree_sha256.clone());
    (upstream, prepared_tree_sha256)
}

/// Build the `build-order.json` entry of `package`, marking whether its wheel
/// was reused from the flat index and whether it came from a prebuilt source.
///
/// The source URL comes from the graph node, which prepare updates to the URL
/// actually downloaded; a source build's node already carries the plan sdist
/// URL. `artifact_sha256` is the digest of the wheel the entry records.
fn build_order_entry(
    package: &PlanPackage,
    graph: &BuildGraph,
    reused: bool,
    prebuilt: bool,
    artifact_sha256: String,
) -> BuildOrderEntry {
    let canonical = canonicalize(&package.name);
    let key = graph_key(package);
    BuildOrderEntry {
        req: key,
        constraint: String::new(),
        dist: canonical.clone(),
        version: package.version.to_string(),
        prebuilt,
        source_url: graph_download_url(graph, package),
        source_url_type: if prebuilt {
            SourceUrlType::Prebuilt
        } else {
            SourceUrlType::Sdist
        },
        source_provider: None,
        why: why(graph, package),
        reused,
        target: package.target.map(|target| target.to_string()),
        artifact_sha256,
    }
}

/// The wheel of `canonical` at `version` in the flat index whose parsed build
/// tag equals `expected_tag` and whose tags serve `target`, if any.
///
/// A wheel built for another target is never reused: a `cp312`-specific wheel
/// does not serve `cp314`. A pure or `abi3` wheel does, so an additional
/// target reuses a compatible wheel instead of rebuilding it.
fn reusable_wheel(
    index: &Path,
    canonical: &str,
    version: &Version,
    expected_tag: &str,
    target: PyTarget,
) -> Result<Option<PathBuf>> {
    for path in matching_wheels_in(index, canonical, version)? {
        if parse_wheel_filename(&path)?.build_tag.as_deref() != Some(expected_tag) {
            continue;
        }
        let tags = wheel_tags_from_filename(&path)?;
        if serves(target, &tags) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The environment of every subprocess run for a package.
///
/// Per-package settings are applied last so an explicit customization can
/// override the defaults the stage sets, and the active variant's environment
/// is applied after the package one so it wins, as in fromager. `python` is the
/// package's target selector, so `UV_PYTHON` never carries another target's
/// interpreter into the hooks.
///
/// The parallel-job defaults (`MAKEFLAGS`, `CMAKE_BUILD_PARALLEL_LEVEL`,
/// `MAX_JOBS`) are injected first, so a package or variant env entry still
/// overrides them, as in fromager. Each package gets the full
/// [`parallel_jobs`] budget regardless of how many packages the scheduler
/// builds concurrently, so a run with several heavy packages ready at once can
/// oversubscribe the machine the same way fromager's parallel mode does.
fn package_env(
    work_dir: &Path,
    settings: &Settings,
    package: &PackageSettings,
    offline: bool,
    python: &str,
) -> BTreeMap<String, String> {
    let mut env = uv_env_for_python(work_dir, offline, python);
    let jobs = parallel_jobs().to_string();
    env.insert("MAKEFLAGS".to_owned(), format!("-j{jobs}"));
    env.insert("CMAKE_BUILD_PARALLEL_LEVEL".to_owned(), jobs.clone());
    env.insert("MAX_JOBS".to_owned(), jobs);
    env.extend(
        package
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    if let Some(variant) = package.variants.get(&settings.variant) {
        env.extend(
            variant
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    env
}

/// The number of parallel build jobs one package may use, mirroring fromager's
/// default build options: one core and one GiB of memory per job, so the
/// smaller of the CPU count and the available memory wins. When the available
/// memory is unknown, the CPU count stands on its own.
fn parallel_jobs() -> usize {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    parallel_jobs_from(cpu_count(), &meminfo)
}

/// The job count of [`parallel_jobs`] as a pure function of the CPU count and
/// the contents of `/proc/meminfo`, floored at one.
fn parallel_jobs_from(cpus: usize, meminfo: &str) -> usize {
    let memory = available_memory_gib(meminfo).unwrap_or(usize::MAX);
    cpus.min(memory).max(1)
}

/// The `MemAvailable` line of `/proc/meminfo`, converted to whole GiB.
fn available_memory_gib(meminfo: &str) -> Option<usize> {
    let line = meminfo
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))?;
    let kib: usize = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / (1024 * 1024))
}

/// Install `requires` into the build venv, from the flat index first and then
/// the configured indexes.
///
/// The install is bounded by [`DEFAULT_UV_TIMEOUT`]; a hung uv process would
/// otherwise stall a worker forever.
async fn install_requires(
    venv_python: &Path,
    requires: &[String],
    work_dir: &Path,
    settings: &Settings,
    env: &BTreeMap<String, String>,
    cache_url: Option<&str>,
) -> Result<()> {
    let mut command = tokio::process::Command::new("uv");
    command
        .arg("pip")
        .arg("install")
        .arg("--python")
        .arg(venv_python)
        .args(index_args_with_cache(settings, cache_url))
        .arg("--find-links")
        .arg(work_dir.join(INDEX_DIR))
        .args(requires)
        .current_dir(work_dir)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let command_line = format!(
        "uv pip install --python {} {}",
        venv_python.display(),
        requires.join(" ")
    );
    let child = command
        .spawn()
        .context("running `uv pip install`; uv must be installed and on PATH")?;
    let output = tokio::time::timeout(DEFAULT_UV_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("`{command_line}` timed out after {DEFAULT_UV_TIMEOUT:?}"))?
        .context("waiting for `uv pip install`")?;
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
/// package and version that serve this target but carry an older build tag are
/// removed now that the new build has succeeded; wheels serving another target
/// stay, so a multi-target run keeps one wheel per target.
fn publish_wheel(
    artifact: &Path,
    canonical: &str,
    version: &Version,
    index: &Path,
    target: PyTarget,
) -> Result<()> {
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
    remove_stale_wheels_for_target(index, canonical, version, target)?;
    let destination = index.join(file_name);
    fs::rename(artifact, &destination)
        .with_context(|| format!("moving {} to {}", artifact.display(), destination.display()))
}

/// Explain why `package` is in the build order, using the graph's edges to that
/// exact target-aware node.
fn why(graph: &BuildGraph, package: &PlanPackage) -> String {
    let parents = graph.parents_of(&graph_key(package));
    if parents.is_empty() {
        "top-level".to_owned()
    } else {
        format!("dependency of {}", parents.join(", "))
    }
}

/// How the source behind a build-order entry was obtained.
///
/// fromager records this legacy classification next to the source URL. A
/// prebuilt entry records [`SourceUrlType::Prebuilt`]; every other entry is
/// [`SourceUrlType::Sdist`]. [`SourceUrlType::Override`] is modeled for parity
/// and unused until a source resolver populates it.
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
    /// Provider that produced the source.
    ///
    /// M3 configures source providers but leaves this unpopulated: the field
    /// is reserved for a source resolver that records its provider here.
    /// `SourceUrlType::Override` is likewise unused until such a resolver
    /// populates it.
    #[serde(skip_serializing_if = "Option::is_none")]
    source_provider: Option<String>,
    /// Why the package is in the order.
    why: String,
    /// Whether the wheel was reused from the flat index instead of built.
    reused: bool,
    /// Target the build or reuse served, as a tag such as `cp314`.
    ///
    /// The effective target of the entry's `req` key. A multi-target plan keys
    /// every package `name==version@target`, so this is always present there; a
    /// single-target plan keeps the unsuffixed `name==version` key and leaves
    /// this `None` because one wheel serves the only target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    /// Hex-encoded SHA-256 of the wheel this entry records.
    artifact_sha256: String,
}

/// Replace the build order file with `entries`.
///
/// The file is written to a temporary sibling and renamed into place, so a
/// concurrent reader never sees a partial document.
fn write_build_order(path: &Path, entries: &[BuildOrderEntry]) -> Result<()> {
    let contents = serde_json::to_string_pretty(entries).context("serializing the build order")?;
    write_atomic(path, contents.as_bytes())
}

/// Write `contents` to `path` through a temporary sibling and a rename.
///
/// Shared with the scheduler, which writes the failure report the same way.
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(BUILD_ORDER_FILE);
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
        return Err(err).with_context(|| format!("replacing {}", path.display()));
    }
    Ok(())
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
            "3.12",
        );
        let online = package_env(
            dir.path(),
            &Settings::default(),
            &PackageSettings::default(),
            false,
            "3.12",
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

    #[test]
    fn test_shim_env_puts_the_venv_bin_first_on_path() {
        // Arrange: a PATH override layered over the parent environment, and
        // the interpreter of a package build venv.
        let extra = BTreeMap::from([("PATH".to_owned(), "/usr/bin".to_owned())]);

        // Act
        let env = shim_env(&extra, Path::new("/work/venvs/pkg-1.0/bin/python"));

        // Assert: the venv's script directory leads PATH, ahead of every
        // other entry, and the venv root is announced to backends.
        assert!(env["PATH"].starts_with("/work/venvs/pkg-1.0/bin:"));
        assert!(env["PATH"].ends_with(":/usr/bin"));
        assert_eq!(env["VIRTUAL_ENV"], "/work/venvs/pkg-1.0");
    }

    #[test]
    fn test_package_env_injects_default_parallel_jobs() {
        // Arrange: a package that overrides one of the job variables.
        let dir = tempfile::tempdir().unwrap();
        let package = PackageSettings {
            env: BTreeMap::from([("MAX_JOBS".to_owned(), "2".to_owned())]),
            ..PackageSettings::default()
        };

        // Act
        let env = package_env(dir.path(), &Settings::default(), &package, false, "3.12");

        // Assert: the variables the package does not override agree on one
        // job count, and the package env still wins over the one it does. The
        // count itself is machine-dependent, so only the internal consistency
        // is asserted here; the sizing rules are covered by
        // test_parallel_jobs_from.
        let jobs: usize = env["CMAKE_BUILD_PARALLEL_LEVEL"].parse().unwrap();
        assert!(jobs >= 1);
        assert_eq!(env["MAKEFLAGS"], format!("-j{jobs}"));
        assert_eq!(env["MAX_JOBS"], "2");
    }

    #[test]
    fn test_parallel_jobs_from_sizes_by_the_smaller_budget() {
        // Arrange: ample memory, tight memory, and no memory line at all.
        let ample = "MemAvailable: 64000000 kB\n"; // about 61 GiB
        let tight = "MemAvailable: 3145728 kB\n"; // exactly 3 GiB

        // Act and assert: the CPU count, the memory, and the floor of one.
        assert_eq!(parallel_jobs_from(16, ample), 16);
        assert_eq!(parallel_jobs_from(16, tight), 3);
        assert_eq!(parallel_jobs_from(16, ""), 16);
        assert_eq!(parallel_jobs_from(16, "MemAvailable: 500000 kB\n"), 1);
    }

    #[test]
    fn test_available_memory_gib_parses_memavailable() {
        // Arrange: a trimmed /proc/meminfo with 8000000 kB available.
        let meminfo = "MemTotal:       16000000 kB\nMemAvailable:    8000000 kB\n";

        // Act and assert: the value converts to whole GiB, floor division,
        // and anything unparsable yields no cap.
        assert_eq!(available_memory_gib(meminfo), Some(7));
        assert_eq!(available_memory_gib(""), None);
        assert_eq!(available_memory_gib("MemTotal: 1 kB\n"), None);
        assert_eq!(available_memory_gib("MemAvailable: junk kB\n"), None);
    }

    #[test]
    fn test_shim_env_leads_path_without_overrides() {
        // Arrange: no overrides, so the parent PATH survives underneath.
        let env = shim_env(
            &BTreeMap::new(),
            Path::new("/work/venvs/pkg-1.0/bin/python"),
        );

        // Assert: the venv bin still leads whatever the parent provided.
        assert!(env["PATH"].starts_with("/work/venvs/pkg-1.0/bin:"));
    }

    #[test]
    fn test_package_env_lets_variant_env_override_package_env() {
        // Arrange: a package env and a variant env that share a key.
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            variant: "cuda".to_owned(),
            ..Settings::default()
        };
        let package = PackageSettings {
            env: BTreeMap::from([
                ("SHARED".to_owned(), "package".to_owned()),
                ("PACKAGE_ONLY".to_owned(), "package".to_owned()),
            ]),
            variants: BTreeMap::from([(
                "cuda".to_owned(),
                crate::config::VariantSettings {
                    env: BTreeMap::from([
                        ("SHARED".to_owned(), "variant".to_owned()),
                        ("VARIANT_ONLY".to_owned(), "variant".to_owned()),
                    ]),
                    ..crate::config::VariantSettings::default()
                },
            )]),
            ..PackageSettings::default()
        };

        // Act
        let env = package_env(dir.path(), &settings, &package, false, "3.12");

        // Assert: the variant value wins, and both sets are present.
        assert_eq!(env["SHARED"], "variant");
        assert_eq!(env["PACKAGE_ONLY"], "package");
        assert_eq!(env["VARIANT_ONLY"], "variant");
    }

    #[test]
    fn test_version_skews_names_planned_packages_resolved_elsewhere() {
        // Arrange: one planned package installed at another version, one
        // installed as planned, one planned but absent, and one unplanned.
        let planned = BTreeMap::from([
            ("stub-dep".to_owned(), "2.0.0".to_owned()),
            ("stub-pkg".to_owned(), "1.0.0".to_owned()),
            ("unbuilt".to_owned(), "3.0.0".to_owned()),
        ]);
        let installed = BTreeMap::from([
            ("stub-dep".to_owned(), "1.0.0".to_owned()),
            ("stub-pkg".to_owned(), "1.0.0".to_owned()),
            ("requests".to_owned(), "2.0.0".to_owned()),
        ]);

        // Act
        let skews = version_skews(&installed, &planned);

        // Assert: only the divergence is named, with the planned and installed
        // versions.
        assert_eq!(skews, vec![("stub-dep", "2.0.0", "1.0.0")]);
    }

    #[test]
    fn test_is_platform_tagged_rejects_only_any_platform() {
        // Arrange: pure, compressed pure, and platform tag sets.
        let pure = ["py3".to_owned(), "none".to_owned(), "any".to_owned()];
        let compressed = ["py2.py3".to_owned(), "none".to_owned(), "any".to_owned()];
        let platform = [
            "cp312".to_owned(),
            "cp312".to_owned(),
            "manylinux_2_17_x86_64".to_owned(),
        ];
        let abi3 = [
            "cp312".to_owned(),
            "abi3".to_owned(),
            "linux_x86_64".to_owned(),
        ];

        // Act / Assert
        assert!(!is_platform_tagged(&pure));
        assert!(!is_platform_tagged(&compressed));
        assert!(is_platform_tagged(&platform));
        assert!(is_platform_tagged(&abi3));
    }

    /// Stage an unpacked platform wheel with one versioned shared library.
    #[cfg(target_os = "linux")]
    fn elf_wheel_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("stub-pkg-1.0.0");
        fs::create_dir_all(root.join("stub-pkg-1.0.0.dist-info")).unwrap();
        fs::create_dir_all(root.join("stub_pkg")).unwrap();
        fs::write(
            root.join("stub_pkg/libfoo.so.1"),
            crate::elfdeps::fixtures::ElfBuilder::new()
                .soname("libfoo.so.1")
                .needed("libc.so.6")
                .verneed("libc.so.6", &["GLIBC_2.17", "GLIBC_2.34"])
                .verdef("libfoo.so.1", &["VER_1"])
                .build(),
        )
        .unwrap();
        (dir, root)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_embed_metadata_writes_elf_files_for_platform_wheels() {
        // Arrange: the shared library carries GNU version need and definition
        // sections, so the pinned output includes its symbol versions.
        let (_dir, root) = elf_wheel_root();
        let dist_info = root.join("stub-pkg-1.0.0.dist-info");

        // Act
        embed_metadata(&root, "stub-pkg", None, &[], &[], &[], true).unwrap();

        // Assert
        assert_eq!(
            fs::read_to_string(dist_info.join("fromager-elf-requires.txt")).unwrap(),
            "libc.so.6()(64bit)\nlibc.so.6(GLIBC_2.17)(64bit)\nlibc.so.6(GLIBC_2.34)(64bit)\n"
        );
        assert_eq!(
            fs::read_to_string(dist_info.join("fromager-elf-provides.txt")).unwrap(),
            "libfoo.so.1()(64bit)\nlibfoo.so.1(VER_1)(64bit)\n"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_embed_metadata_keeps_unversioned_elf_entries() {
        // Arrange: a shared library without version sections keeps the plain
        // `name()(64bit)` entries.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("stub-pkg-1.0.0");
        fs::create_dir_all(root.join("stub-pkg-1.0.0.dist-info")).unwrap();
        fs::create_dir_all(root.join("stub_pkg")).unwrap();
        fs::write(
            root.join("stub_pkg/libfoo.so.1"),
            crate::elfdeps::fixtures::ElfBuilder::new()
                .soname("libfoo.so.1")
                .needed("libc.so.6")
                .build(),
        )
        .unwrap();
        let dist_info = root.join("stub-pkg-1.0.0.dist-info");

        // Act
        embed_metadata(&root, "stub-pkg", None, &[], &[], &[], true).unwrap();

        // Assert
        assert_eq!(
            fs::read_to_string(dist_info.join("fromager-elf-requires.txt")).unwrap(),
            "libc.so.6()(64bit)\n"
        );
        assert_eq!(
            fs::read_to_string(dist_info.join("fromager-elf-provides.txt")).unwrap(),
            "libfoo.so.1()(64bit)\n"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_embed_metadata_skips_elf_files_for_pure_wheels() {
        // Arrange: a wheel tagged `none-any` never gets the ELF files.
        let (_dir, root) = elf_wheel_root();
        let dist_info = root.join("stub-pkg-1.0.0.dist-info");

        // Act
        embed_metadata(&root, "stub-pkg", None, &[], &[], &[], false).unwrap();

        // Assert
        assert!(!dist_info.join("fromager-elf-requires.txt").exists());
        assert!(!dist_info.join("fromager-elf-provides.txt").exists());
    }
}
