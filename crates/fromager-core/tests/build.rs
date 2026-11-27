//! Tests for the build stage: shim invocation, package environments, offline
//! mode, and the incremental `build-order.json` output.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fromager_core::build::{
    BuildOptions, BuildOutcome, ERROR_SKIPPED_TARGET, FailureRecord, ShimHook, ShimOutput, build,
    build_with_cache, build_with_options, default_build_sdist, run_shim,
};
use fromager_core::config::Settings;
use fromager_core::finish::finish;
use fromager_core::fndcompat::WheelCache;
use fromager_core::graph::{BuildGraph, ReqType, read_graph};
use fromager_core::netrc::Netrc;
use fromager_core::plan::{
    Plan, PlanMode, PlanPackage, PlanTarget, read_plan, resolved_versions, write_plan,
};
use fromager_core::pytarget::{PyTarget, default_platforms};
use fromager_core::requirements::{Constraints, load_constraints};
use fromager_core::sbom::SbomSettings;
use pep440_rs::Version;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// A package to stage by hand, as `prepare` would have left it on disk.
struct PackageSpec<'a> {
    /// Canonical name used in the plan and the work dir layout.
    name: &'a str,
    /// Project name written to the source tree's `pyproject.toml`.
    project_name: &'a str,
    /// Plan requirements of the package.
    requires: &'a [&'a str],
}

/// A work dir staged with prepare-equivalent outputs for every package.
struct Fixture {
    _root: TempDir,
    work: PathBuf,
}

impl Fixture {
    fn work(&self) -> &Path {
        &self.work
    }
}

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Settings with no indexes, so only the flat index can serve requirements.
fn hermetic_settings() -> Settings {
    Settings {
        indexes: Vec::new(),
        ..Settings::default()
    }
}

fn plan_package(spec: &PackageSpec<'_>) -> PlanPackage {
    plan_package_at(spec.name, "1.0.0", spec.requires)
}

fn plan_package_at(name: &str, package_version: &str, requires: &[&str]) -> PlanPackage {
    PlanPackage {
        name: name.to_owned(),
        version: version(package_version),
        sdist_url: format!("https://files.test/{name}-{package_version}.tar.gz"),
        sdist_sha256: "0".repeat(64),
        requires: requires.iter().map(|spec| (*spec).to_owned()).collect(),
        target: None,
    }
}

/// Stage `work/` as `prepare` would have, without downloading anything.
fn setup(specs: &[PackageSpec<'_>]) -> Fixture {
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: specs.iter().map(plan_package).collect(),
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    for spec in specs {
        write_source(&work, spec.name, spec.project_name);
        create_venv(&work, spec.name);
        write_build_meta(&work, spec.name);
    }
    write_stub_dep_wheel(&work.join("index"));
    Fixture { _root: root, work }
}

/// Stage `work/` for packages that may share a name at different versions.
///
/// Each tuple is `(canonical name, version, install requirements)`. This mirrors
/// [`setup`] but keys every staged file by `name-version`, so a plan can hold
/// two versions of one distribution.
fn setup_versioned(specs: &[(&str, &str, &[&str])]) -> Fixture {
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: specs
            .iter()
            .map(|(name, package_version, requires)| {
                plan_package_at(name, package_version, requires)
            })
            .collect(),
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    for (name, package_version, _) in specs {
        write_source_at(&work, name, name, package_version);
        create_venv_at(&work, name, package_version);
        write_build_meta_at(&work, name, package_version);
    }
    write_stub_dep_wheel(&work.join("index"));
    Fixture { _root: root, work }
}

/// One package of a multi-target fixture.
struct TargetedSpec<'a> {
    /// Canonical name used in the plan and the work dir layout.
    name: &'a str,
    /// Package-specific target, or `None` for a target-shared package.
    target: Option<&'a str>,
    /// Plan requirements of the package.
    requires: &'a [&'a str],
}

/// The staging id of a package in a multi-target fixture.
///
/// It mirrors the build stage's rule: a single-target plan keeps the plain
/// `name-version` id, while a multi-target plan appends the effective target
/// tag (the package's own, or the primary target for a shared package).
fn staged_id(name: &str, target: Option<&str>, targets: &[&str]) -> String {
    let suffix = if targets.len() > 1 || target.is_some() {
        format!("-{}", target.unwrap_or(targets[0]))
    } else {
        String::new()
    };
    format!("{name}-1.0.0{suffix}")
}

/// Stage `work/` for a multi-target plan, without downloading anything.
///
/// Each package's source tree, venv, and build metadata are keyed by
/// [`staged_id`], matching what prepare writes for a per-target build.
fn setup_targeted(targets: &[&str], specs: &[TargetedSpec<'_>]) -> Fixture {
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: specs
            .iter()
            .map(|spec| {
                let mut package = plan_package_at(spec.name, "1.0.0", spec.requires);
                package.target = spec.target.map(|tag| PyTarget::parse(tag).unwrap());
                package
            })
            .collect(),
        targets: targets
            .iter()
            .enumerate()
            .map(|(index, tag)| {
                let tag = PyTarget::parse(tag).unwrap();
                if index == 0 {
                    PlanTarget::required(tag)
                } else {
                    PlanTarget::optional(tag)
                }
            })
            .collect(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    for spec in specs {
        let id = staged_id(spec.name, spec.target, targets);
        write_source_id(&work, &id, spec.name, "1.0.0");
        create_venv_id(&work, &id);
        write_build_meta_id(&work, spec.name, &id, "1.0.0");
    }
    write_stub_dep_wheel(&work.join("index"));
    Fixture { _root: root, work }
}

/// Settings declaring `targets` and no indexes, so only the flat index serves
/// requirements.
fn multi_target_settings(targets: &[&str]) -> Settings {
    Settings {
        indexes: Vec::new(),
        targets: targets.iter().map(|tag| (*tag).to_owned()).collect(),
        ..Settings::default()
    }
}

/// Pre-create the marker the stub backend overwrites with the interpreter path
/// it was launched with.
fn write_python_path_marker(work: &Path, id: &str) {
    fs::write(work.join("sources").join(id).join("python_path.txt"), "").unwrap();
}

/// Read the interpreter path the stub backend was launched with for `id`.
fn read_python_path(work: &Path, id: &str) -> String {
    fs::read_to_string(work.join("sources").join(id).join("python_path.txt"))
        .unwrap()
        .trim()
        .to_owned()
}

/// Make the stub backend emit the wheel tag `tag` for the staging `id`.
fn write_wheel_tag(work: &Path, id: &str, tag: &str) {
    fs::write(work.join("sources").join(id).join("wheel_tag.txt"), tag).unwrap();
}

/// Make the stub backend sleep for `seconds` while building the staging `id`.
fn write_sleep_id(work: &Path, id: &str, seconds: f64) {
    fs::write(
        work.join("sources").join(id).join("sleep.txt"),
        seconds.to_string(),
    )
    .unwrap();
}

/// Rewrite the plan so the target at `index` is required.
fn require_plan_target(work: &Path, index: usize) {
    let path = work.join("plan.lock");
    let mut plan = read_plan(&path).unwrap();
    plan.targets[index].required = true;
    write_plan(&plan, &path).unwrap();
}

/// Rewrite the plan so the target at `index` is a skipped optional target.
fn skip_plan_target(work: &Path, index: usize, reason: &str) {
    let path = work.join("plan.lock");
    let mut plan = read_plan(&path).unwrap();
    plan.targets[index].skipped = Some(reason.to_owned());
    write_plan(&plan, &path).unwrap();
}

/// The file names in `index` whose name starts with `prefix`, sorted.
fn wheel_names(work: &Path, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(work.join("index"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(prefix) && name.ends_with(".whl"))
        .collect();
    names.sort();
    names
}

/// The expected per-target venv interpreter path of the staging `id`.
fn venv_python_path(work: &Path, id: &str) -> String {
    work.join("venvs")
        .join(id)
        .join("bin/python")
        .display()
        .to_string()
}

/// Record the build metadata `prepare` would have written for `name`, so the
/// build stage can read its build-system requirements.
fn write_build_meta(work: &Path, name: &str) {
    write_build_meta_at(work, name, "1.0.0");
}

/// Record the build metadata for `name` at `package_version`.
fn write_build_meta_at(work: &Path, name: &str, package_version: &str) {
    write_build_meta_id(
        work,
        name,
        &format!("{name}-{package_version}"),
        package_version,
    );
}

/// Record the build metadata for the staging `id` of `name` at `package_version`.
///
/// The staging id carries the target tag for a per-target build, so the
/// metadata file name follows the same suffix as the source and venv dirs.
fn write_build_meta_id(work: &Path, name: &str, id: &str, package_version: &str) {
    let directory = work.join("build-meta");
    fs::create_dir_all(&directory).unwrap();
    let source = work.join("sources").join(id);
    let prepared_tree_sha256 = fromager_core::provenance::hash_tree(&source).unwrap();
    let metadata = serde_json::json!({
        "name": name,
        "version": package_version,
        "sdist_url": format!("https://files.test/{name}-{package_version}.tar.gz"),
        "sdist_sha256": "0".repeat(64),
        "build_system": {"requires": [], "backend": "stub_backend"},
        "upstream": {
            "url": format!("https://files.test/{name}-{package_version}.tar.gz"),
            "expected_sha256": "0".repeat(64),
            "observed_sha256": sha256_hex(UPSTREAM_BYTES),
        },
        "prepared_tree_sha256": prepared_tree_sha256,
        "transformations": ["unpack"],
    });
    fs::write(
        directory.join(format!("{id}.json")),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();
}

/// Write an unpacked source tree whose test backend lives in `sources/backend`.
fn write_source(work: &Path, name: &str, project_name: &str) {
    write_source_at(work, name, project_name, "1.0.0");
}

/// Write an unpacked source tree for `name` at `package_version`.
fn write_source_at(work: &Path, name: &str, project_name: &str, package_version: &str) {
    write_source_id(
        work,
        &format!("{name}-{package_version}"),
        project_name,
        package_version,
    );
}

/// Write an unpacked source tree for the staging `id` at `package_version`.
fn write_source_id(work: &Path, id: &str, project_name: &str, package_version: &str) {
    let source = work.join("sources").join(id);
    fs::create_dir_all(source.join("src/stub_pkg")).unwrap();
    fs::write(
        source.join("pyproject.toml"),
        format!(
            "[project]\nname = \"{project_name}\"\nversion = \"{package_version}\"\n\n\
             [build-system]\nrequires = []\nbuild-backend = \"stub_backend\"\n\
             backend-path = [\"../backend\"]\n"
        ),
    )
    .unwrap();
    fs::write(source.join("src/stub_pkg/__init__.py"), "").unwrap();

    let backend = work.join("sources/backend");
    fs::create_dir_all(&backend).unwrap();
    fs::copy(
        fixtures().join("backend/stub_backend.py"),
        backend.join("stub_backend.py"),
    )
    .unwrap();
}

/// Create the build virtual environment for `name`.
fn create_venv(work: &Path, name: &str) {
    create_venv_at(work, name, "1.0.0");
}

/// Create the build virtual environment for `name` at `package_version`.
fn create_venv_at(work: &Path, name: &str, package_version: &str) {
    create_venv_id(work, &format!("{name}-{package_version}"));
}

/// Create the build virtual environment for the staging `id`.
fn create_venv_id(work: &Path, id: &str) {
    let venv = work.join("venvs").join(id);
    fs::create_dir_all(venv.parent().unwrap()).unwrap();
    let output = Command::new("uv")
        .arg("venv")
        .arg(&venv)
        .env("UV_PYTHON_DOWNLOADS", "never")
        .output()
        .expect("uv must be on PATH");
    assert!(
        output.status.success(),
        "uv venv failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(venv.join("bin/python").exists());
}

/// Add the wheels satisfying the stub backend's build and sdist requirements to
/// the flat index, so the build requirement installs stay hermetic.
fn write_stub_dep_wheel(index: &Path) {
    write_wheel(index, "stub_dep", "stub-dep", "1.0.0");
    write_wheel(index, "stub_sdep", "stub-sdep", "2.0.0");
}

/// Write a minimal wheel into `index` for the module `module`.
fn write_wheel(index: &Path, module: &str, dist: &str, version: &str) {
    fs::create_dir_all(index).unwrap();
    let file =
        fs::File::create(index.join(format!("{module}-{version}-py3-none-any.whl"))).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    let mut add = |name: &str, contents: &str| {
        writer.start_file(name, options).unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    };
    add(&format!("{module}/__init__.py"), "");
    add(
        &format!("{module}-{version}.dist-info/METADATA"),
        &format!("Metadata-Version: 2.1\nName: {dist}\nVersion: {version}\n"),
    );
    add(
        &format!("{module}-{version}.dist-info/WHEEL"),
        "Wheel-Version: 1.0\nGenerator: stub\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
    );
    add(&format!("{module}-{version}.dist-info/RECORD"), "");
    writer.finish().unwrap();
}

fn read_build_order(work: &Path) -> Vec<serde_json::Value> {
    let path = work.join("build-order.json");
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

/// Bytes whose digest the staged build metadata records as the observed
/// upstream digest.
const UPSTREAM_BYTES: &[u8] = b"upstream source bytes\n";

/// The hex-encoded SHA-256 digest of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Read the provenance index written by the build stage.
fn read_provenance(work: &Path) -> serde_json::Value {
    let path = work.join("provenance-index.json");
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

/// Read one entry of the wheel at `wheel` as text.
fn read_wheel_text(wheel: &Path, name: &str) -> String {
    let file = fs::File::open(wheel).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    let mut entry = archive
        .by_name(name)
        .unwrap_or_else(|_| panic!("{name} is missing from {}", wheel.display()));
    let mut contents = String::new();
    entry.read_to_string(&mut contents).unwrap();
    contents
}

/// Read the entry names of the tar.gz at `archive` in archive order.
fn tarball_names(archive: &Path) -> Vec<String> {
    let file = fs::File::open(archive).unwrap();
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    tar.entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().display().to_string())
        .collect()
}

/// Read one entry of the tar.gz at `archive` as text.
fn tarball_text(archive: &Path, name: &str) -> String {
    let file = fs::File::open(archive).unwrap();
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    for entry in tar.entries().unwrap() {
        let mut entry = entry.unwrap();
        if entry.path().unwrap() == Path::new(name) {
            let mut contents = String::new();
            entry.read_to_string(&mut contents).unwrap();
            return contents;
        }
    }
    panic!("{name} is missing from {}", archive.display());
}

/// Set `path`'s modification time to `seconds` after the epoch.
fn set_mtime(path: &Path, seconds: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

/// Settings directory selecting the PEP 517 sdist strategy for `name`.
fn pep517_settings(name: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join(format!("{name}.yaml")),
        "source:\n  provider: pypi-sdist\n  build_sdist: pep517\n",
    )
    .unwrap();
    dir
}

/// Create a source tree with a nested directory, an executable, and a symlink.
///
/// The entries exercise every reproducible-header rule: directory, regular
/// file, executable file, and symlink.
fn write_tarball_tree(root: &Path) -> PathBuf {
    let source = root.join("stub-pkg-1.0.0");
    fs::create_dir_all(source.join("src/stub_pkg")).unwrap();
    fs::write(
        source.join("pyproject.toml"),
        "[project]\nname = \"stub-pkg\"\n",
    )
    .unwrap();
    fs::write(source.join("src/stub_pkg/__init__.py"), "").unwrap();
    fs::write(source.join("run.sh"), "#!/bin/sh\n").unwrap();
    let mut permissions = fs::metadata(source.join("run.sh")).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(source.join("run.sh"), permissions).unwrap();
    std::os::unix::fs::symlink("pyproject.toml", source.join("pyproject-link.toml")).unwrap();
    source
}

/// Read the config settings the stub backend recorded for a hook output dir.
fn read_config_settings(directory: &Path) -> serde_json::Value {
    let path = directory.join("config_settings.json");
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

/// Build options with a fixed worker count and the default shim timeout.
fn options(max_workers: usize) -> BuildOptions {
    BuildOptions {
        max_workers,
        ..BuildOptions::default()
    }
}

/// Build options with a fixed worker count and best-effort mode.
fn options_with_mode(max_workers: usize, best_effort: bool) -> BuildOptions {
    BuildOptions {
        max_workers,
        best_effort,
        ..BuildOptions::default()
    }
}

/// Settings directory whose file makes `name`'s stub backend fail with
/// `message`.
fn fail_settings(name: &str, message: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join(format!("{name}.yaml")),
        format!("env:\n  STUB_BACKEND_FAIL: \"{message}\"\n"),
    )
    .unwrap();
    dir
}

/// Pre-create the empty marker the stub backend appends to when a hook starts,
/// so a package that never starts keeps it empty.
fn write_started_marker(work: &Path, name: &str) {
    let path = work
        .join("sources")
        .join(format!("{name}-1.0.0"))
        .join("started.txt");
    fs::write(path, "").unwrap();
}

/// Read the hooks the stub backend recorded as started for `name`.
fn read_started_marker(work: &Path, name: &str) -> String {
    let path = work
        .join("sources")
        .join(format!("{name}-1.0.0"))
        .join("started.txt");
    fs::read_to_string(path).unwrap()
}

/// Read `work/partial-failures.json` as JSON.
fn read_failure_report(work: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(work.join("partial-failures.json")).unwrap()).unwrap()
}

/// Make the stub backend sleep `seconds` while building `name`'s wheel.
fn write_sleep(work: &Path, name: &str, seconds: f64) {
    let path = work
        .join("sources")
        .join(format!("{name}-1.0.0"))
        .join("sleep.txt");
    fs::write(path, seconds.to_string()).unwrap();
}

/// Settings directory marking every named package as a heavy build.
fn heavy_settings(names: &[&str]) -> TempDir {
    let dir = TempDir::new().unwrap();
    for name in names {
        fs::write(
            dir.path().join(format!("{name}.yaml")),
            "build_options:\n  heavy: true\n",
        )
        .unwrap();
    }
    dir
}

/// Pre-create the marker the stub backend overwrites with the wheel hook's
/// start and end timestamps.
fn write_interval_marker(work: &Path, name: &str) {
    let path = work
        .join("sources")
        .join(format!("{name}-1.0.0"))
        .join("interval.txt");
    fs::write(path, "").unwrap();
}

/// Read the wheel hook interval `(start, end)` recorded for `name`.
///
/// The values use a system-wide monotonic clock, so intervals recorded by
/// different build subprocesses compare directly.
fn read_interval(work: &Path, name: &str) -> (f64, f64) {
    let path = work
        .join("sources")
        .join(format!("{name}-1.0.0"))
        .join("interval.txt");
    let contents =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("reading {}: {err}", path.display()));
    let mut lines = contents.lines();
    let start = lines.next().unwrap().parse().unwrap();
    let end = lines.next().unwrap().parse().unwrap();
    (start, end)
}

/// Make `name`'s backend fail unless `artifact` already exists.
fn write_require_index(work: &Path, name: &str, artifact: &Path) {
    let path = work
        .join("sources")
        .join(format!("{name}-1.0.0"))
        .join("require_index.txt");
    fs::write(path, artifact.display().to_string()).unwrap();
}

/// Write a `graph.json` that records each `(parent, dependency)` pair as a
/// `build-system` edge, so the scheduler treats `dependency` as a build-time
/// requirement of `parent`.
fn write_graph_with_build_edges(work: &Path, edges: &[(&str, &str)]) {
    let plan = read_plan(&work.join("plan.lock")).unwrap();
    let mut graph = BuildGraph::from_plan(&plan).unwrap();
    let resolved = resolved_versions(&plan);
    let target = plan
        .targets
        .first()
        .map(|target| target.tag)
        .unwrap_or_else(|| PyTarget::parse("cp312").unwrap());
    for (parent, dependency) in edges {
        graph
            .record_requirements(
                &format!("{parent}==1.0.0"),
                ReqType::BuildSystem,
                &[format!("{dependency}==1.0.0")],
                &resolved,
                target,
            )
            .unwrap();
    }
    graph.write_graph(&work.join("graph.json")).unwrap();
}

/// Like [`write_graph_with_build_edges`], but the pairs are full graph keys.
fn write_graph_with_build_edges_keys(work: &Path, edges: &[(&str, &str)]) {
    let plan = read_plan(&work.join("plan.lock")).unwrap();
    let mut graph = BuildGraph::from_plan(&plan).unwrap();
    let resolved = resolved_versions(&plan);
    let primary = plan
        .targets
        .first()
        .map(|target| target.tag)
        .unwrap_or_else(|| PyTarget::parse("cp312").unwrap());
    for (parent_key, dependency_key) in edges {
        let target = parent_key
            .split_once('@')
            .map(|(_, tag)| PyTarget::parse(tag).unwrap())
            .unwrap_or(primary);
        let (dependency, version) = dependency_key
            .split_once("==")
            .unwrap_or_else(|| panic!("dependency key {dependency_key} is not name==version"));
        graph
            .record_requirements(
                parent_key,
                ReqType::BuildSystem,
                &[format!("{dependency}=={version}")],
                &resolved,
                target,
            )
            .unwrap();
    }
    graph.write_graph(&work.join("graph.json")).unwrap();
}

/// Poll `graph.json` and `build-order.json`, returning the first read or parse
/// failure observed. A missing file is fine: it has not been written yet.
fn watch_state_files(work: &Path, stop: &AtomicBool) -> Option<String> {
    while !stop.load(Ordering::Relaxed) {
        for name in ["graph.json", "build-order.json"] {
            let path = work.join(name);
            let contents = match fs::read_to_string(&path) {
                Ok(contents) => contents,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Some(format!("reading {}: {err}", path.display())),
            };
            if let Err(err) = serde_json::from_str::<serde_json::Value>(&contents) {
                return Some(format!(
                    "{} held invalid JSON: {err}: {}",
                    path.display(),
                    &contents[..contents.len().min(200)]
                ));
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

#[tokio::test]
async fn test_config_settings_reach_backend() {
    // Arrange: settings carry a maturin build argument and a value containing
    // `=`, which the shim must split only on the first separator.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("stub-pkg.yaml"),
        "source:\n  provider: pypi-sdist\n  build_sdist: pep517\nconfig_settings:\n  maturin.build-args: \"--locked\"\n  probe.value: \"left=right\"\n",
    )
    .unwrap();

    // Act
    build(work, &hermetic_settings(), Some(settings_dir.path()), false)
        .await
        .unwrap();

    // Assert: both build hooks received the settings unchanged.
    for directory in ["wheels-build", "sdists-built"] {
        let recorded = read_config_settings(&work.join(directory));
        assert_eq!(
            recorded["config_settings"]["maturin.build-args"], "--locked",
            "{directory} did not receive maturin.build-args"
        );
        assert_eq!(
            recorded["config_settings"]["probe.value"], "left=right",
            "{directory} did not preserve the value's `=`"
        );
    }
}

#[tokio::test]
async fn test_no_config_settings_no_flag() {
    // Arrange: no settings file, so the package has no config settings. The
    // default tarball strategy calls no sdist hook, so only the wheel hook can
    // record the absence of settings.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert: the backend received `None`, proving the shim passed no flags.
    let recorded = read_config_settings(&work.join("wheels-build"));
    assert!(
        recorded["config_settings"].is_null(),
        "the build-wheel hook must receive no config settings, got {recorded}"
    );
}

#[tokio::test]
async fn test_build_stub_package_hermetic() {
    // Arrange: one package whose project name differs in case and separators
    // from its canonical name.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "Stub_Pkg",
        requires: &[],
    }]);
    let work = fixture.work();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert: the canonical wheel landed in the flat index and the default
    // tarball strategy repacked the prepared tree into work/sdists-built/.
    assert!(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .is_file(),
        "the built wheel must land in the flat index under its canonical name"
    );
    assert!(
        work.join("sdists-built/stub_pkg-1.0.0.tar.gz").is_file(),
        "the tarball strategy must write into work/sdists-built/"
    );
    assert!(
        tarball_names(&work.join("sdists-built/stub_pkg-1.0.0.tar.gz"))
            .contains(&"stub_pkg-1.0.0/pyproject.toml".to_owned()),
        "the repacked sdist must hold the prepared tree under a top-level directory"
    );
    let entries = read_build_order(work);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["req"], "stub-pkg==1.0.0");
    assert_eq!(entries[0]["constraint"], "");
    assert_eq!(entries[0]["dist"], "stub-pkg");
    assert_eq!(entries[0]["source_url_type"], "sdist");
    assert!(
        entries[0].get("source_provider").is_none(),
        "source_provider is only written when a source resolver is configured"
    );
    assert_eq!(
        entries[0]["source_url"],
        "https://files.test/stub-pkg-1.0.0.tar.gz"
    );
    assert_eq!(entries[0]["why"], "top-level");

    // Assert: the discovered build requirement was installed into the venv.
    let output = Command::new(work.join("venvs/stub-pkg-1.0.0/bin/python"))
        .args(["-c", "import stub_dep"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "the build requirement stub-dep must be installed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn test_build_offline_uses_cache() {
    // Arrange: warm the uv cache and the build venv with an online build.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    let settings = hermetic_settings();
    build(work, &settings, None, false).await.unwrap();

    // Act: drop the built wheel so the next run rebuilds, then build offline.
    fs::remove_file(work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")).unwrap();
    build(work, &settings, None, true).await.unwrap();

    // Assert: the offline run still produced the wheel and one order entry.
    assert!(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .is_file()
    );
    assert_eq!(read_build_order(work).len(), 1);
}

#[tokio::test]
async fn test_build_env_applied() {
    // Arrange: the source tree requires STUB_MARKER=1 in the build
    // environment, supplied only through per-package settings.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    fs::write(
        work.join("sources/stub-pkg-1.0.0/require_env.txt"),
        "STUB_MARKER=1\n",
    )
    .unwrap();
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("stub-pkg.yaml"),
        "env:\n  STUB_MARKER: \"1\"\n",
    )
    .unwrap();

    // Act
    build(work, &hermetic_settings(), Some(settings_dir.path()), false)
        .await
        .unwrap();

    // Assert
    assert!(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .is_file()
    );
}

#[tokio::test]
async fn test_build_separator_free_sdist_keeps_downloaded_archive() {
    // Arrange: a package name without separators, whose downloaded archive and
    // rebuilt sdist share the same file name.
    let fixture = setup(&[PackageSpec {
        name: "six",
        project_name: "six",
        requires: &[],
    }]);
    let work = fixture.work();
    let downloaded = b"downloaded sdist\n";
    fs::create_dir_all(work.join("sdists")).unwrap();
    fs::write(work.join("sdists/six-1.0.0.tar.gz"), downloaded).unwrap();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert: the digest-verified download is untouched and the rebuilt archive
    // went to its own directory instead. The tarball strategy names the rebuild
    // after the canonical package, so the archive is a real tar.gz of the tree.
    assert_eq!(
        fs::read(work.join("sdists/six-1.0.0.tar.gz")).unwrap(),
        downloaded,
        "the tarball strategy must not overwrite the downloaded sdist"
    );
    assert!(
        tarball_names(&work.join("sdists-built/six-1.0.0.tar.gz"))
            .contains(&"six-1.0.0/pyproject.toml".to_owned()),
        "the tarball strategy must write the repacked archive into work/sdists-built/"
    );

    // Act: collect the artifacts.
    let artifact = fixture._root.path().join("artifact");
    finish(work, &artifact).await.unwrap();

    // Assert: the artifact keeps the verified download, so the collected
    // source distribution still matches plan.lock.
    assert_eq!(
        fs::read(artifact.join("six-1.0.0.tar.gz")).unwrap(),
        downloaded,
        "the artifact must not let the rebuilt sdist shadow the verified download"
    );
    assert!(artifact.join("six-1.0.0-0-py3-none-any.whl").is_file());
}

#[test]
fn test_tarball_strategy_is_reproducible() {
    // Arrange: one prepared tree, repacked into two separate directories. The
    // file mtimes change between the runs, so an mtime leak into the archive
    // or the gzip header would break byte equality.
    let root = TempDir::new().unwrap();
    let source = write_tarball_tree(root.path());
    let version = version("1.0.0");
    let mtime_files = [source.join("pyproject.toml"), source.join("run.sh")];
    for (index, path) in mtime_files.iter().enumerate() {
        set_mtime(path, 1_000_000 + index as u64);
    }

    // Act: repack, change every file's mtime, then repack again.
    let first =
        default_build_sdist(&source, "stub-pkg", &version, &root.path().join("first")).unwrap();
    for (index, path) in mtime_files.iter().enumerate() {
        set_mtime(path, 2_000_000 + index as u64);
    }
    let second =
        default_build_sdist(&source, "stub-pkg", &version, &root.path().join("second")).unwrap();

    // Assert: the archive is named with fromager's underscored dist name.
    assert_eq!(first.file_name().unwrap(), "stub_pkg-1.0.0.tar.gz");

    // Assert: the gzip header carries no timestamp (bytes 4..8 are zero).
    let first_bytes = fs::read(&first).unwrap();
    assert_eq!(&first_bytes[0..2], &[0x1f, 0x8b], "not a gzip stream");
    assert_eq!(
        &first_bytes[4..8],
        &[0, 0, 0, 0],
        "the gzip header mtime must be zero"
    );

    // Assert: two repacks of the same tree are byte-identical despite the
    // changed mtimes.
    assert_eq!(
        first_bytes,
        fs::read(&second).unwrap(),
        "two repacks of the same prepared tree must be byte-identical"
    );
}

#[test]
fn test_tarball_strategy_normalizes_headers() {
    // Arrange
    let root = TempDir::new().unwrap();
    let source = write_tarball_tree(root.path());
    let version = version("1.0.0");

    // Act
    let archive =
        default_build_sdist(&source, "stub-pkg", &version, &root.path().join("out")).unwrap();

    // Assert: every entry carries fromager's reproducible metadata and the
    // entries are sorted with the top-level directory first.
    let file = fs::File::open(&archive).unwrap();
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let mut names = Vec::new();
    for entry in tar.entries().unwrap() {
        let entry = entry.unwrap();
        let header = entry.header();
        let name = entry.path().unwrap().display().to_string();
        assert_eq!(
            header.mtime().unwrap(),
            0,
            "{name}: mtime must be the epoch"
        );
        assert_eq!(header.uid().unwrap(), 0, "{name}: uid must be 0");
        assert_eq!(header.gid().unwrap(), 0, "{name}: gid must be 0");
        assert_eq!(header.username().unwrap(), Some("root"), "{name}: uname");
        assert_eq!(header.groupname().unwrap(), Some("root"), "{name}: gname");
        let entry_type = header.entry_type();
        if entry_type.is_dir() {
            assert_eq!(header.mode().unwrap(), 0o755, "{name}: directory mode");
        } else if entry_type.is_symlink() {
            let target = entry.link_name().unwrap();
            assert_eq!(
                target.as_deref(),
                Some(Path::new("pyproject.toml")),
                "{name}: symlink target"
            );
        } else if name.ends_with("run.sh") {
            assert_eq!(header.mode().unwrap(), 0o755, "{name}: executable mode");
        } else {
            assert_eq!(header.mode().unwrap(), 0o644, "{name}: regular mode");
        }
        names.push(name);
    }
    assert_eq!(
        names.first().map(String::as_str),
        Some("stub_pkg-1.0.0"),
        "the top-level directory must come first"
    );
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "entries must be sorted");
    assert!(names.contains(&"stub_pkg-1.0.0/src/stub_pkg/__init__.py".to_owned()));
    assert!(names.contains(&"stub_pkg-1.0.0/pyproject-link.toml".to_owned()));
}

#[test]
fn test_tarball_strategy_adds_pkg_info_stub() {
    // Arrange: a tree with no PKG-INFO, as an exploded source archive has.
    let root = TempDir::new().unwrap();
    let source = write_tarball_tree(root.path());
    let version = version("1.0.0");

    // Act
    let archive =
        default_build_sdist(&source, "stub-pkg", &version, &root.path().join("out")).unwrap();

    // Assert: fromager's deterministic stub is archived and readable.
    assert_eq!(
        tarball_text(&archive, "stub_pkg-1.0.0/PKG-INFO"),
        "Metadata-Version: 1.0\nName: stub-pkg\nVersion: 1.0.0\n\
         Summary: Fromage stub PKG-INFO\n"
    );
}

#[test]
fn test_tarball_strategy_keeps_existing_pkg_info() {
    // Arrange: a tree whose backend already produced a PKG-INFO.
    let root = TempDir::new().unwrap();
    let source = write_tarball_tree(root.path());
    let marker = "Metadata-Version: 2.1\nName: stub-pkg\nVersion: 1.0.0\n";
    fs::write(source.join("PKG-INFO"), marker).unwrap();
    let version = version("1.0.0");

    // Act
    let archive =
        default_build_sdist(&source, "stub-pkg", &version, &root.path().join("out")).unwrap();

    // Assert: the existing file is neither replaced on disk nor in the archive.
    assert_eq!(fs::read_to_string(source.join("PKG-INFO")).unwrap(), marker);
    assert_eq!(tarball_text(&archive, "stub_pkg-1.0.0/PKG-INFO"), marker);
}

#[tokio::test]
async fn test_tarball_strategy_build_and_finish() {
    // Arrange: no source settings, so the default pypi-sdist profile selects
    // the tarball strategy.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    write_started_marker(work, "stub-pkg");

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert: the sdist requirements are still discovered, but the
    // build_sdist hook itself does not run.
    let started = read_started_marker(work, "stub-pkg");
    let hooks: Vec<&str> = started.lines().collect();
    assert!(
        hooks.contains(&"get-requires-for-build-wheel"),
        "got: {started}"
    );
    assert!(
        hooks.contains(&"get-requires-for-build-sdist"),
        "the sdist requirements must be discovered for both strategies, got: {started}"
    );
    assert!(hooks.contains(&"build-wheel"), "got: {started}");
    assert!(
        !hooks.contains(&"build-sdist"),
        "the tarball strategy must not call the build_sdist hook, got: {started}"
    );

    // Assert: the prepared tree was repacked under fromager's underscored name
    // and carries a PKG-INFO stub.
    let archive = work.join("sdists-built/stub_pkg-1.0.0.tar.gz");
    assert!(archive.is_file(), "missing {}", archive.display());
    let names = tarball_names(&archive);
    assert!(
        names.contains(&"stub_pkg-1.0.0/pyproject.toml".to_owned()),
        "got: {names:?}"
    );
    assert!(
        names.contains(&"stub_pkg-1.0.0/PKG-INFO".to_owned()),
        "the repacked sdist must be installable, got: {names:?}"
    );

    // Assert: the discovered sdist requirements are installed and embedded.
    let wheel = work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl");
    assert_eq!(
        read_wheel_text(
            &wheel,
            "stub_pkg-1.0.0.dist-info/fromager-build-sdist-requirements.txt"
        ),
        "stub-sdep>=2\n"
    );

    // Act: collect the artifacts.
    let artifact = fixture._root.path().join("artifact");
    finish(work, &artifact).await.unwrap();

    // Assert: finish collects the repacked archive.
    assert!(
        artifact.join("stub_pkg-1.0.0.tar.gz").is_file(),
        "finish must collect the repacked sdist"
    );
}

#[tokio::test]
async fn test_tarball_strategy_does_not_shadow_downloaded_sdist() {
    // Arrange: a default (tarball) build whose prepare stage also left the
    // downloaded, digest-verified archive in work/sdists/.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    let downloaded = b"downloaded sdist\n";
    fs::create_dir_all(work.join("sdists")).unwrap();
    fs::write(work.join("sdists/stub-pkg-1.0.0.tar.gz"), downloaded).unwrap();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();
    let artifact = fixture._root.path().join("artifact");
    finish(work, &artifact).await.unwrap();

    // Assert: the rebuilt archive kept fromager's underscored name, so it did
    // not collide with the hyphenated download.
    assert!(
        work.join("sdists-built/stub_pkg-1.0.0.tar.gz").is_file(),
        "the tarball strategy must write the underscored rebuild"
    );

    // Assert: finish collected both the verified download and the rebuild.
    assert_eq!(
        fs::read(artifact.join("stub-pkg-1.0.0.tar.gz")).unwrap(),
        downloaded,
        "the verified download must keep its hyphenated name and bytes"
    );
    assert!(
        tarball_names(&artifact.join("stub_pkg-1.0.0.tar.gz"))
            .contains(&"stub_pkg-1.0.0/pyproject.toml".to_owned()),
        "the rebuilt sdist must not be shadowed by the download"
    );
}

#[tokio::test]
async fn test_pep517_strategy_runs_sdist_hooks() {
    // Arrange: an explicit pep517 strategy for the pypi-sdist profile.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    write_started_marker(work, "stub-pkg");
    let settings_dir = pep517_settings("stub-pkg");

    // Act
    build(work, &hermetic_settings(), Some(settings_dir.path()), false)
        .await
        .unwrap();

    // Assert: both sdist hooks ran and the backend produced the archive.
    let started = read_started_marker(work, "stub-pkg");
    let hooks: Vec<&str> = started.lines().collect();
    assert!(
        hooks.contains(&"get-requires-for-build-sdist"),
        "got: {started}"
    );
    assert!(hooks.contains(&"build-sdist"), "got: {started}");
    assert_eq!(
        fs::read(work.join("sdists-built/stub_pkg-1.0.0.tar.gz")).unwrap(),
        b"stub sdist\n"
    );

    // Assert: the sdist requirement was installed and embedded.
    let wheel = work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl");
    assert_eq!(
        read_wheel_text(
            &wheel,
            "stub_pkg-1.0.0.dist-info/fromager-build-sdist-requirements.txt"
        ),
        "stub-sdep>=2\n"
    );
    let output = Command::new(work.join("venvs/stub-pkg-1.0.0/bin/python"))
        .args(["-c", "import stub_sdep"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "the sdist requirement must be installed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Assert: the sdist hook received no config settings and works through
    // `run_shim` directly.
    let recorded = read_config_settings(&work.join("sdists-built"));
    assert!(
        recorded["config_settings"].is_null(),
        "the build-sdist hook must receive no config settings, got {recorded}"
    );
    let outdir = TempDir::new().unwrap();
    let result = run_shim(
        &work.join("venvs/stub-pkg-1.0.0/bin/python"),
        &work.join("sources/stub-pkg-1.0.0"),
        ShimHook::BuildSdist,
        Some(outdir.path()),
        None,
    )
    .await
    .unwrap();
    let ShimOutput::Artifact(path) = result else {
        panic!("build-sdist must return an artifact");
    };
    assert_eq!(path.file_name().unwrap(), "stub_pkg-1.0.0.tar.gz");
    assert!(path.is_file());
}

#[tokio::test]
async fn test_build_order_dependency_first() {
    // Arrange: stub-a depends on stub-b, declared in that order.
    let fixture = setup(&[
        PackageSpec {
            name: "stub-a",
            project_name: "stub-a",
            requires: &["stub-b==1.0.0"],
        },
        PackageSpec {
            name: "stub-b",
            project_name: "stub-b",
            requires: &[],
        },
    ]);
    let work = fixture.work();

    // Act: build sequentially, which is the max-workers=1 case and keeps the
    // install-order output deterministic.
    build_with_options(work, &hermetic_settings(), None, false, &options(1))
        .await
        .unwrap();

    // Assert: the dependency is built first and explained as such.
    let entries = read_build_order(work);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["req"], "stub-b==1.0.0");
    assert_eq!(entries[0]["why"], "dependency of stub-a");
    assert_eq!(entries[1]["req"], "stub-a==1.0.0");
    assert_eq!(entries[1]["why"], "top-level");
    assert!(work.join("index/stub_a-1.0.0-0-py3-none-any.whl").is_file());
    assert!(work.join("index/stub_b-1.0.0-0-py3-none-any.whl").is_file());
}

#[tokio::test]
async fn test_two_versions_of_one_package() {
    // Arrange: two versions of stub-pkg share one dependency, all staged by
    // hand as prepare would have left them. A multi-pin plan holds both
    // versions of the distribution.
    let fixture = setup_versioned(&[
        ("stub-pkg", "1.0.0", &["stub-dep==1.0.0"]),
        ("stub-pkg", "1.1.0", &["stub-dep==1.0.0"]),
        ("stub-dep", "1.0.0", &[]),
    ]);
    let work = fixture.work();

    // Act
    build_with_options(work, &hermetic_settings(), None, false, &options(1))
        .await
        .unwrap();

    // Assert: both versions were built into the shared flat index.
    assert!(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .is_file(),
        "version 1.0.0 must be built"
    );
    assert!(
        work.join("index/stub_pkg-1.1.0-0-py3-none-any.whl")
            .is_file(),
        "version 1.1.0 must be built"
    );

    // Assert: the shared dependency was planned once and built once.
    assert!(
        work.join("index/stub_dep-1.0.0-0-py3-none-any.whl")
            .is_file()
    );
    let entries = read_build_order(work);
    assert_eq!(entries.len(), 3, "got build order: {entries:#?}");
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["req"] == "stub-dep==1.0.0")
            .count(),
        1,
        "the shared dependency must be built once, got: {entries:#?}"
    );

    // Assert: the graph keys each version separately and both depend on the
    // shared dependency; the root pins both versions.
    let graph = read_graph(&work.join("graph.json")).unwrap();
    for key in ["stub-pkg==1.0.0", "stub-pkg==1.1.0"] {
        let node = graph.node(key).unwrap_or_else(|| panic!("{key} missing"));
        assert!(
            node.edges
                .iter()
                .any(|edge| { edge.req_type == ReqType::Install && edge.key == "stub-dep==1.0.0" }),
            "{key} must install-depend on stub-dep==1.0.0, got {:?}",
            node.edges
        );
    }
    let mut toplevel: Vec<&str> = graph
        .node("")
        .unwrap()
        .edges
        .iter()
        .filter(|edge| edge.req_type == ReqType::Toplevel)
        .map(|edge| edge.key.as_str())
        .collect();
    toplevel.sort_unstable();
    assert_eq!(toplevel, vec!["stub-pkg==1.0.0", "stub-pkg==1.1.0"]);
}

#[tokio::test]
async fn test_multi_target_build_uses_each_packages_target_venv() {
    // Arrange: two target-specific packages, one per declared target. The
    // fixture stages each package's source, venv, and metadata under its
    // per-target staging id.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "stub-a",
                target: Some("cp312"),
                requires: &[],
            },
            TargetedSpec {
                name: "stub-b",
                target: Some("cp314"),
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    write_python_path_marker(work, "stub-a-1.0.0-cp312");
    write_python_path_marker(work, "stub-b-1.0.0-cp314");

    // Act
    build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: each package's hooks ran under its own target's venv, so no
    // target's interpreter serves another target's build.
    assert_eq!(
        read_python_path(work, "stub-a-1.0.0-cp312"),
        venv_python_path(work, "stub-a-1.0.0-cp312")
    );
    assert_eq!(
        read_python_path(work, "stub-b-1.0.0-cp314"),
        venv_python_path(work, "stub-b-1.0.0-cp314")
    );

    // Assert: both wheels were built and the build order keys carry the
    // target suffix.
    let entries = read_build_order(work);
    let reqs: Vec<&str> = entries
        .iter()
        .map(|entry| entry["req"].as_str().unwrap())
        .collect();
    assert_eq!(reqs, vec!["stub-a==1.0.0@cp312", "stub-b==1.0.0@cp314"]);
}

#[tokio::test]
async fn test_multi_target_shared_package_builds_in_the_primary_target_venv() {
    // Arrange: a target-shared package in a two-target plan. Its resolution is
    // identical for every target, so it builds once in the primary's venv.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[TargetedSpec {
            name: "stub-shared",
            target: None,
            requires: &[],
        }],
    );
    let work = fixture.work();
    write_python_path_marker(work, "stub-shared-1.0.0-cp312");

    // Act
    build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: the primary target's venv ran the build, and the package keeps
    // its unsuffixed build-order key.
    assert_eq!(
        read_python_path(work, "stub-shared-1.0.0-cp312"),
        venv_python_path(work, "stub-shared-1.0.0-cp312")
    );
    assert_eq!(read_build_order(work)[0]["req"], "stub-shared==1.0.0");
}

#[tokio::test]
async fn test_scheduler_builds_both_target_variants_of_one_package() {
    // Arrange: the same distribution resolved differently per target, so the
    // plan holds two entries with the same name and version.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp312"),
                requires: &[],
            },
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp314"),
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    write_python_path_marker(work, "stub-pkg-1.0.0-cp312");

    // Act
    build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: the scheduler kept the variants distinct. Both are settled and
    // recorded under their own graph keys; the second is served by the flat
    // index's existing wheel (the stub wheel is pure), which is a reuse
    // decision the cache gate makes, not a lost package.
    let entries = read_build_order(work);
    let reqs: Vec<&str> = entries
        .iter()
        .map(|entry| entry["req"].as_str().unwrap())
        .collect();
    assert_eq!(
        reqs,
        vec!["stub-pkg==1.0.0@cp312", "stub-pkg==1.0.0@cp314"],
        "both target variants must be settled under distinct keys"
    );
    assert!(
        read_python_path(work, "stub-pkg-1.0.0-cp312")
            == venv_python_path(work, "stub-pkg-1.0.0-cp312"),
        "the built variant must run in its own target venv"
    );
}

#[tokio::test]
async fn test_scheduler_orders_a_target_specific_build_dependency_first() {
    // Arrange: a target-specific parent listed first depends, at build time,
    // on a shared dependency listed second. The build edge must survive the
    // target suffix or the parent starts first.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "z-parent",
                target: Some("cp314"),
                requires: &[],
            },
            TargetedSpec {
                name: "a-dep",
                target: None,
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    write_graph_with_build_edges_keys(work, &[("z-parent==1.0.0@cp314", "a-dep==1.0.0")]);

    // Act
    build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: the dependency precedes its target-specific dependent.
    let entries = read_build_order(work);
    let reqs: Vec<&str> = entries
        .iter()
        .map(|entry| entry["req"].as_str().unwrap())
        .collect();
    assert_eq!(
        reqs,
        vec!["a-dep==1.0.0", "z-parent==1.0.0@cp314"],
        "the target-specific build edge must order the dependency first"
    );
}

#[tokio::test]
async fn test_shared_parent_orders_both_variants_of_a_divergent_dependency() {
    // Arrange: a shared parent requires a dependency that resolves differently
    // per target, so the graph links the parent to both variants.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "parent",
                target: None,
                requires: &["child==1.0.0"],
            },
            TargetedSpec {
                name: "child",
                target: Some("cp312"),
                requires: &[],
            },
            TargetedSpec {
                name: "child",
                target: Some("cp314"),
                requires: &[],
            },
        ],
    );
    let work = fixture.work();

    // Act
    build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: both child variants precede the shared parent.
    let entries = read_build_order(work);
    let reqs: Vec<&str> = entries
        .iter()
        .map(|entry| entry["req"].as_str().unwrap())
        .collect();
    let position = |key: &str| {
        reqs.iter()
            .position(|req| *req == key)
            .unwrap_or_else(|| panic!("missing build-order key {key}, got {reqs:?}"))
    };
    assert!(position("child==1.0.0@cp312") < position("parent==1.0.0"));
    assert!(position("child==1.0.0@cp314") < position("parent==1.0.0"));
}

/// The build-order entry whose `req` key is `key`.
fn build_order_entry<'a>(entries: &'a [serde_json::Value], key: &str) -> &'a serde_json::Value {
    entries
        .iter()
        .find(|entry| entry["req"] == key)
        .unwrap_or_else(|| panic!("missing build-order entry {key}"))
}

/// The `fromager.spdx.json` document inside the wheel's `dist_info` directory.
fn read_wheel_sbom(wheel: &Path, dist_info: &str) -> serde_json::Value {
    let contents = read_wheel_text(wheel, &format!("{dist_info}/sboms/fromager.spdx.json"));
    serde_json::from_str(&contents).unwrap()
}

/// Settings for a two-target build that also writes the wheel SBOM.
fn multi_target_sbom_settings() -> Settings {
    Settings {
        indexes: Vec::new(),
        targets: vec!["cp312".to_owned(), "cp314".to_owned()],
        sbom: Some(SbomSettings {
            supplier: "Organization: Test".to_owned(),
            namespace: "https://spdx.test".to_owned(),
            creators: Vec::new(),
            purl_type: "pypi".to_owned(),
            repository_url: None,
            filename: "fromager.spdx.json".to_owned(),
        }),
        ..Settings::default()
    }
}

/// Read the `reused` and `target` fields of each build-order entry, in order.
fn reuse_and_target(work: &Path) -> Vec<(String, bool, Option<String>)> {
    read_build_order(work)
        .iter()
        .map(|entry| {
            (
                entry["req"].as_str().unwrap().to_owned(),
                entry["reused"].as_bool().unwrap(),
                entry["target"].as_str().map(ToOwned::to_owned),
            )
        })
        .collect()
}

#[tokio::test]
async fn test_multi_target_reuses_a_pure_wheel_for_the_second_target() {
    // Arrange: the same distribution resolved per target, with a pure wheel.
    // The primary target builds it; the second target must adopt that wheel
    // rather than run its own build.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp312"),
                requires: &[],
            },
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp314"),
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    write_python_path_marker(work, "stub-pkg-1.0.0-cp312");
    write_python_path_marker(work, "stub-pkg-1.0.0-cp314");

    // Act
    build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: the primary built and the second target reused its wheel.
    assert_eq!(
        read_python_path(work, "stub-pkg-1.0.0-cp312"),
        venv_python_path(work, "stub-pkg-1.0.0-cp312"),
        "the primary target must build"
    );
    assert_eq!(
        read_python_path(work, "stub-pkg-1.0.0-cp314"),
        "",
        "the second target must not rebuild a wheel the primary already serves"
    );
    assert_eq!(
        reuse_and_target(work),
        vec![
            (
                "stub-pkg==1.0.0@cp312".to_owned(),
                false,
                Some("cp312".to_owned())
            ),
            (
                "stub-pkg==1.0.0@cp314".to_owned(),
                true,
                Some("cp314".to_owned())
            ),
        ]
    );
    assert_eq!(
        wheel_names(work, "stub_pkg-1.0.0"),
        vec!["stub_pkg-1.0.0-0-py3-none-any.whl".to_owned()],
        "a reused pure wheel must not be duplicated"
    );
}

#[tokio::test]
async fn test_multi_target_rebuilds_when_the_primary_wheel_does_not_serve() {
    // Arrange: each target's backend emits its own interpreter-specific wheel,
    // so the primary's cp312 wheel cannot serve cp314.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp312"),
                requires: &[],
            },
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp314"),
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    write_wheel_tag(work, "stub-pkg-1.0.0-cp312", "cp312-cp312-linux_x86_64");
    write_wheel_tag(work, "stub-pkg-1.0.0-cp314", "cp314-cp314-linux_x86_64");
    write_python_path_marker(work, "stub-pkg-1.0.0-cp312");
    write_python_path_marker(work, "stub-pkg-1.0.0-cp314");

    // Act
    build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: the cp312 wheel did not serve cp314, so the second target built.
    assert_eq!(
        read_python_path(work, "stub-pkg-1.0.0-cp314"),
        venv_python_path(work, "stub-pkg-1.0.0-cp314"),
        "a cp312-specific wheel must never serve a cp314 build"
    );
    assert_eq!(
        reuse_and_target(work),
        vec![
            (
                "stub-pkg==1.0.0@cp312".to_owned(),
                false,
                Some("cp312".to_owned())
            ),
            (
                "stub-pkg==1.0.0@cp314".to_owned(),
                false,
                Some("cp314".to_owned())
            ),
        ]
    );
    // Both per-target wheels stay in the shared index: publishing the cp314
    // wheel must not delete the cp312 one.
    assert_eq!(
        wheel_names(work, "stub_pkg-1.0.0"),
        vec![
            "stub_pkg-1.0.0-0-cp312-cp312-linux_x86_64.whl".to_owned(),
            "stub_pkg-1.0.0-0-cp314-cp314-linux_x86_64.whl".to_owned(),
        ]
    );
}

#[tokio::test]
async fn test_pipeline_records_each_target_in_artifacts_and_metadata() {
    // Arrange: one distribution built for two targets, each backend emitting
    // its own interpreter-specific wheel.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp312"),
                requires: &[],
            },
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp314"),
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    let platform = &default_platforms()[0];
    let cp312_wheel = format!("stub_pkg-1.0.0-0-cp312-cp312-{platform}.whl");
    let cp314_wheel = format!("stub_pkg-1.0.0-0-cp314-cp314-{platform}.whl");
    write_wheel_tag(
        work,
        "stub-pkg-1.0.0-cp312",
        &format!("cp312-cp312-{platform}"),
    );
    write_wheel_tag(
        work,
        "stub-pkg-1.0.0-cp314",
        &format!("cp314-cp314-{platform}"),
    );
    let artifact = work.parent().unwrap().join("artifact");

    // Act: build both targets, then collect the release artifacts.
    build_with_options(
        work,
        &multi_target_sbom_settings(),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();
    finish(work, &artifact).await.unwrap();

    // Assert: both targets' wheels land in the one artifact directory, told
    // apart by their file-name tags.
    assert!(artifact.join(&cp312_wheel).is_file());
    assert!(artifact.join(&cp314_wheel).is_file());

    // Assert: every build-order wheel entry records the target it served.
    let entries = read_build_order(&artifact);
    assert_eq!(
        build_order_entry(&entries, "stub-pkg==1.0.0@cp312")["target"],
        "cp312"
    );
    assert_eq!(
        build_order_entry(&entries, "stub-pkg==1.0.0@cp314")["target"],
        "cp314"
    );

    // Assert: the shipped provenance index records, per wheel, the target it
    // serves under the target-aware key.
    let provenance: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(artifact.join("provenance-index.json")).unwrap())
            .unwrap();
    assert_eq!(
        provenance["builds"]["stub-pkg==1.0.0@cp312"][0]["target"],
        "cp312"
    );
    assert_eq!(
        provenance["builds"]["stub-pkg==1.0.0@cp314"][0]["target"],
        "cp314"
    );

    // Assert: each wheel's SBOM annotates the wheel package with its target.
    let cp312_sbom = read_wheel_sbom(&artifact.join(&cp312_wheel), "stub_pkg-1.0.0.dist-info");
    let cp314_sbom = read_wheel_sbom(&artifact.join(&cp314_wheel), "stub_pkg-1.0.0.dist-info");
    assert_eq!(
        cp312_sbom["packages"][0]["annotations"][0]["comment"],
        "Python target: cp312"
    );
    assert_eq!(
        cp314_sbom["packages"][0]["annotations"][0]["comment"],
        "Python target: cp314"
    );

    // Assert: constraints still pin the divergent-target plan once (the
    // per-target constraints bookkeeping stays correct).
    assert_eq!(
        fs::read_to_string(work.join("constraints.txt")).unwrap(),
        "stub-pkg==1.0.0\n"
    );
}

#[tokio::test]
async fn test_single_target_run_records_the_target_without_changing_shared_entries() {
    // Arrange: a single declared target, one target-specific package, and one
    // target-shared package.
    let fixture = setup_targeted(
        &["cp312"],
        &[
            TargetedSpec {
                name: "stub-pkg",
                target: Some("cp312"),
                requires: &[],
            },
            TargetedSpec {
                name: "stub-shared",
                target: None,
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    let settings = Settings {
        indexes: Vec::new(),
        targets: vec!["cp312".to_owned()],
        sbom: Some(SbomSettings {
            supplier: "Organization: Test".to_owned(),
            namespace: "https://spdx.test".to_owned(),
            creators: Vec::new(),
            purl_type: "pypi".to_owned(),
            repository_url: None,
            filename: "fromager.spdx.json".to_owned(),
        }),
        ..Settings::default()
    };
    let artifact = work.parent().unwrap().join("artifact");

    // Act.
    build_with_options(work, &settings, None, false, &options(1))
        .await
        .unwrap();
    finish(work, &artifact).await.unwrap();

    // Assert: the target-specific build-order entry records its target, while
    // the target-shared entry keeps its existing shape without one.
    let entries = read_build_order(&artifact);
    assert_eq!(
        build_order_entry(&entries, "stub-pkg==1.0.0@cp312")["target"],
        "cp312"
    );
    assert!(
        build_order_entry(&entries, "stub-shared==1.0.0")
            .get("target")
            .is_none(),
        "a target-shared build-order entry keeps its existing shape"
    );

    // Assert: provenance records the target each wheel serves, including the
    // primary target a shared package is built for.
    let provenance: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(artifact.join("provenance-index.json")).unwrap())
            .unwrap();
    assert_eq!(
        provenance["builds"]["stub-pkg==1.0.0@cp312"][0]["target"],
        "cp312"
    );
    assert_eq!(
        provenance["builds"]["stub-shared==1.0.0"][0]["target"],
        "cp312"
    );

    // Assert: the SBOMs annotate both wheels with the served target.
    let pkg_wheel = artifact.join("stub_pkg-1.0.0-0-py3-none-any.whl");
    let shared_wheel = artifact.join("stub_shared-1.0.0-0-py3-none-any.whl");
    assert_eq!(
        read_wheel_sbom(&pkg_wheel, "stub_pkg-1.0.0.dist-info")["packages"][0]["annotations"][0]["comment"],
        "Python target: cp312"
    );
    assert_eq!(
        read_wheel_sbom(&shared_wheel, "stub_shared-1.0.0.dist-info")["packages"][0]["annotations"]
            [0]["comment"],
        "Python target: cp312"
    );
}

#[tokio::test]
async fn test_multi_target_primary_builds_fully_before_the_next_target() {
    // Arrange: two independent, target-specific packages. The cp312 package's
    // backend sleeps, so without the primary-first barrier the fast cp314
    // package would finish first even with free workers.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "stub-slow",
                target: Some("cp312"),
                requires: &[],
            },
            TargetedSpec {
                name: "stub-fast",
                target: Some("cp314"),
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    write_sleep_id(work, "stub-slow-1.0.0-cp312", 0.3);

    // Act: two workers, so only the barrier keeps the phases apart.
    build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(2),
    )
    .await
    .unwrap();

    // Assert: the primary target finished before the cp314 build started.
    let reqs: Vec<String> = read_build_order(work)
        .iter()
        .map(|entry| entry["req"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        reqs,
        vec!["stub-slow==1.0.0@cp312", "stub-fast==1.0.0@cp314"]
    );
}

#[tokio::test]
async fn test_optional_target_build_failure_skips_dependents_and_exits_three() {
    // Arrange: a cp314 package that fails to build, and a cp314 package that
    // install-depends on it. cp314 is the optional second target.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "stub-bad",
                target: Some("cp314"),
                requires: &[],
            },
            TargetedSpec {
                name: "stub-dep",
                target: Some("cp314"),
                requires: &["stub-bad==1.0.0"],
            },
        ],
    );
    let work = fixture.work();
    write_python_path_marker(work, "stub-dep-1.0.0-cp314");
    let settings = fail_settings("stub-bad", "optional target cannot build");

    // Act
    let outcome = build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        Some(settings.path()),
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: the run completed best-effort with both packages recorded as
    // skipped, and the dependent never started.
    let BuildOutcome::PartialFailures(failures) = outcome else {
        panic!("an optional target failure must exit 3, got {outcome:?}");
    };
    let recorded: Vec<(&str, &str)> = failures
        .iter()
        .map(|failure| (failure.name.as_str(), failure.error_type.as_str()))
        .collect();
    assert!(
        recorded.contains(&("stub-bad==1.0.0@cp314", "skipped-optional-target-build")),
        "got: {recorded:?}"
    );
    assert!(
        recorded.contains(&("stub-dep==1.0.0@cp314", "skipped-optional-target-build")),
        "the dependent of a skipped optional package must skip too, got: {recorded:?}"
    );
    assert_eq!(
        read_python_path(work, "stub-dep-1.0.0-cp314"),
        "",
        "a skipped dependent must not run its build"
    );
}

#[tokio::test]
async fn test_required_target_build_failure_hard_fails() {
    // Arrange: the same failing cp314 package, but cp314 is declared required.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[TargetedSpec {
            name: "stub-bad",
            target: Some("cp314"),
            requires: &[],
        }],
    );
    let work = fixture.work();
    require_plan_target(work, 1);
    let settings = fail_settings("stub-bad", "required target must build");

    // Act
    let err = build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314:required"]),
        Some(settings.path()),
        false,
        &options(1),
    )
    .await
    .unwrap_err();

    // Assert: a required target's failure stops the run.
    assert!(
        format!("{err:#}").contains("required target must build"),
        "got: {err:#}"
    );
}

#[tokio::test]
async fn test_resolution_skipped_optional_target_is_recorded_and_exits_three() {
    // Arrange: the plan records that optional cp314 was skipped at resolution
    // (the Requires-Python exclusion case). A shared primary package exists,
    // and a cp314-specific package is present but must never be dispatched.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[
            TargetedSpec {
                name: "stub-pkg",
                target: None,
                requires: &[],
            },
            TargetedSpec {
                name: "stub-extra",
                target: Some("cp314"),
                requires: &[],
            },
        ],
    );
    let work = fixture.work();
    write_python_path_marker(work, "stub-pkg-1.0.0-cp312");
    write_python_path_marker(work, "stub-extra-1.0.0-cp314");
    skip_plan_target(work, 1, "requires-python >= 3.14 excludes cp314");

    // Act
    let outcome = build_with_options(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
    )
    .await
    .unwrap();

    // Assert: the skipped target is a named best-effort row, and the primary
    // package still built.
    let BuildOutcome::PartialFailures(failures) = outcome else {
        panic!("a skipped optional target must exit 3, got {outcome:?}");
    };
    assert_eq!(failures.len(), 1, "got: {failures:?}");
    assert_eq!(failures[0].name, "cp314");
    assert_eq!(failures[0].error_type, "skipped-optional-target");
    assert!(
        failures[0].message.contains("requires-python >= 3.14"),
        "got: {}",
        failures[0].message
    );
    assert_eq!(
        read_python_path(work, "stub-pkg-1.0.0-cp312"),
        venv_python_path(work, "stub-pkg-1.0.0-cp312")
    );
    // A package present in the plan for the skipped target is never dispatched.
    assert_eq!(
        read_python_path(work, "stub-extra-1.0.0-cp314"),
        "",
        "a skipped target's package must not run its build"
    );
    let built: Vec<String> = read_build_order(work)
        .iter()
        .map(|entry| entry["req"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(built, vec!["stub-pkg==1.0.0"]);
    let report = read_failure_report(work);
    assert_eq!(report["failures"][0]["name"], "cp314");
}

#[tokio::test]
async fn test_build_case_preserved_wheel() {
    // Arrange: a backend that preserves the project's case, as plain
    // setuptools does, so the wheel is named after `Stub_Case` verbatim.
    let fixture = setup(&[PackageSpec {
        name: "stub-case",
        project_name: "Stub_Case",
        requires: &[],
    }]);
    let work = fixture.work();
    fs::write(work.join("sources/stub-case-1.0.0/preserve_case.txt"), "").unwrap();

    // Act: the first build publishes the wheel under its verbatim name.
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert
    let old_wheel = work.join("index/Stub_Case-1.0.0-0-py3-none-any.whl");
    assert!(
        old_wheel.is_file(),
        "the case-preserved wheel must publish to the flat index"
    );
    assert!(
        !work
            .join("index/stub_case-1.0.0-0-py3-none-any.whl")
            .exists(),
        "the wheel file must keep its verbatim name"
    );

    // Act: a second build with the same tag must reuse the case-preserved
    // wheel, proving the cache gate matches it.
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert
    assert_eq!(
        read_build_order(work)[0]["reused"],
        true,
        "the cache gate must reuse the case-preserved wheel"
    );

    // Act: a changelog entry bumps the tag to 1, so the build reruns and the
    // stale tag-0 wheel must be cleaned up.
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("stub-case.yaml"),
        "changelog:\n  \"1.0.0\":\n    - \"first change\"\n",
    )
    .unwrap();
    build(work, &hermetic_settings(), Some(settings_dir.path()), false)
        .await
        .unwrap();

    // Assert
    let new_wheel = work.join("index/Stub_Case-1.0.0-1-py3-none-any.whl");
    assert!(
        new_wheel.is_file(),
        "the rebuild must publish a tag-1 wheel"
    );
    assert!(
        !old_wheel.exists(),
        "the stale case-preserved wheel must be removed"
    );
    assert_eq!(read_build_order(work)[0]["reused"], false);

    // Act: collect the artifacts.
    let artifact = fixture._root.path().join("artifact");
    finish(work, &artifact).await.unwrap();

    // Assert: finish collects the case-preserved wheel and the underscored
    // sdist built from the prepared tree.
    assert!(
        artifact
            .join("Stub_Case-1.0.0-1-py3-none-any.whl")
            .is_file()
    );
    assert!(
        artifact.join("stub_case-1.0.0.tar.gz").is_file(),
        "the tarball strategy names the sdist with fromager's underscored dist name"
    );
}

#[tokio::test]
async fn test_concurrent_builds_overlap() {
    // Arrange: two independent packages whose wheel hook sleeps. Built one at a
    // time they take more than twice the sleep; built concurrently they do not.
    let fixture = setup(&[
        PackageSpec {
            name: "slow-a",
            project_name: "slow-a",
            requires: &[],
        },
        PackageSpec {
            name: "slow-b",
            project_name: "slow-b",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    write_sleep(work, "slow-a", 2.0);
    write_sleep(work, "slow-b", 2.0);

    // Act
    let started = std::time::Instant::now();
    build_with_options(work, &hermetic_settings(), None, false, &options(2))
        .await
        .unwrap();
    let elapsed = started.elapsed();

    // Assert: both wheels exist and the two sleeps overlapped.
    assert!(work.join("index/slow_a-1.0.0-0-py3-none-any.whl").is_file());
    assert!(work.join("index/slow_b-1.0.0-0-py3-none-any.whl").is_file());
    assert!(
        elapsed < Duration::from_millis(3500),
        "two 2s builds must overlap rather than add up, took {elapsed:?}"
    );
}

#[tokio::test]
async fn test_heavy_builds_never_overlap() {
    // Arrange: two heavy packages whose wheel hooks sleep, with two workers so
    // only the heavy lane can keep them apart.
    let fixture = setup(&[
        PackageSpec {
            name: "heavy-a",
            project_name: "heavy-a",
            requires: &[],
        },
        PackageSpec {
            name: "heavy-b",
            project_name: "heavy-b",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    for name in ["heavy-a", "heavy-b"] {
        write_sleep(work, name, 1.0);
        write_interval_marker(work, name);
    }
    let settings_dir = heavy_settings(&["heavy-a", "heavy-b"]);

    // Act
    build_with_options(
        work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
        &options(2),
    )
    .await
    .unwrap();

    // Assert: both wheels exist and the wheel hooks ran one after the other.
    assert!(
        work.join("index/heavy_a-1.0.0-0-py3-none-any.whl")
            .is_file()
    );
    assert!(
        work.join("index/heavy_b-1.0.0-0-py3-none-any.whl")
            .is_file()
    );
    let (a_start, a_end) = read_interval(work, "heavy-a");
    let (b_start, b_end) = read_interval(work, "heavy-b");
    assert!(
        a_end <= b_start || b_end <= a_start,
        "two heavy builds must never overlap: heavy-a=({a_start}, {a_end}) \
         heavy-b=({b_start}, {b_end})"
    );
}

#[tokio::test]
async fn test_ordinary_builds_continue_during_heavy() {
    // Arrange: one heavy package that sleeps well past a small ordinary one,
    // with two workers. Only a heavy lane that leaves ordinary dispatch alone
    // lets the ordinary build finish while the heavy one still runs.
    let fixture = setup(&[
        PackageSpec {
            name: "heavy-a",
            project_name: "heavy-a",
            requires: &[],
        },
        PackageSpec {
            name: "small-b",
            project_name: "small-b",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    write_sleep(work, "heavy-a", 1.5);
    write_sleep(work, "small-b", 0.3);
    write_interval_marker(work, "heavy-a");
    write_interval_marker(work, "small-b");
    let settings_dir = heavy_settings(&["heavy-a"]);

    // Act
    build_with_options(
        work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
        &options(2),
    )
    .await
    .unwrap();

    // Assert: both built, and the ordinary build's window overlaps the heavy
    // one's. A heavy lane that blocked ordinary dispatch would leave the
    // ordinary build starting only after the heavy build finished.
    assert!(
        work.join("index/heavy_a-1.0.0-0-py3-none-any.whl")
            .is_file()
    );
    assert!(
        work.join("index/small_b-1.0.0-0-py3-none-any.whl")
            .is_file()
    );
    let (heavy_start, heavy_end) = read_interval(work, "heavy-a");
    let (small_start, small_end) = read_interval(work, "small-b");
    assert!(
        small_start < heavy_end && heavy_start < small_end,
        "the ordinary build must run while the heavy build holds the lane: \
         heavy=({heavy_start}, {heavy_end}) small=({small_start}, {small_end})"
    );
}

#[tokio::test]
async fn test_dependency_order_preserved() {
    // Arrange: stub-a build-depends on stub-b through a build-system edge, and
    // stub-a's backend fails unless stub-b's wheel is already in the index.
    let fixture = setup(&[
        PackageSpec {
            name: "stub-a",
            project_name: "stub-a",
            requires: &[],
        },
        PackageSpec {
            name: "stub-b",
            project_name: "stub-b",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    write_graph_with_build_edges(work, &[("stub-a", "stub-b")]);
    write_require_index(
        work,
        "stub-a",
        &work.join("index/stub_b-1.0.0-0-py3-none-any.whl"),
    );

    // Act
    build_with_options(work, &hermetic_settings(), None, false, &options(2))
        .await
        .unwrap();

    // Assert: stub-b completed before stub-a was dispatched.
    assert!(work.join("index/stub_a-1.0.0-0-py3-none-any.whl").is_file());
    assert!(work.join("index/stub_b-1.0.0-0-py3-none-any.whl").is_file());
    let entries = read_build_order(work);
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0]["req"], "stub-b==1.0.0",
        "the build dependency must complete first"
    );
}

#[tokio::test]
async fn test_build_dependency_cycle_fails_without_hanging() {
    // Arrange: a build-dependency cycle the install-order sort cannot see.
    let fixture = setup(&[
        PackageSpec {
            name: "stub-a",
            project_name: "stub-a",
            requires: &[],
        },
        PackageSpec {
            name: "stub-b",
            project_name: "stub-b",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    write_graph_with_build_edges(work, &[("stub-a", "stub-b"), ("stub-b", "stub-a")]);

    // Act: building must fail rather than deadlock.
    let err = build_with_options(work, &hermetic_settings(), None, false, &options(2))
        .await
        .unwrap_err();

    // Assert: the error names the cycle and nothing was built.
    assert!(
        format!("{err:#}").contains("cycle"),
        "the error must explain the unschedulable cycle: {err:#}"
    );
    assert!(!work.join("index/stub_a-1.0.0-0-py3-none-any.whl").exists());
}

#[tokio::test]
async fn test_state_files_never_corrupt() {
    // Arrange: several packages finishing at once while a watcher polls the
    // state files for a partial document.
    let fixture = setup(&[
        PackageSpec {
            name: "stress-0",
            project_name: "stress-0",
            requires: &[],
        },
        PackageSpec {
            name: "stress-1",
            project_name: "stress-1",
            requires: &[],
        },
        PackageSpec {
            name: "stress-2",
            project_name: "stress-2",
            requires: &[],
        },
        PackageSpec {
            name: "stress-3",
            project_name: "stress-3",
            requires: &[],
        },
        PackageSpec {
            name: "stress-4",
            project_name: "stress-4",
            requires: &[],
        },
        PackageSpec {
            name: "stress-5",
            project_name: "stress-5",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = {
        let stop = Arc::clone(&stop);
        let work = work.to_path_buf();
        std::thread::spawn(move || watch_state_files(&work, &stop))
    };

    // Act
    let result = build_with_options(work, &hermetic_settings(), None, false, &options(6)).await;
    stop.store(true, Ordering::Relaxed);
    let observed = watcher.join().expect("the state-file watcher panicked");
    result.unwrap();

    // Assert: the watcher never saw invalid JSON and both files are complete.
    if let Some(observed) = observed {
        panic!("a state file was corrupted under concurrency: {observed}");
    }
    assert_eq!(read_build_order(work).len(), 6);
    let graph = read_graph(&work.join("graph.json")).unwrap();
    assert!(graph.nodes().count() >= 6);
}

#[tokio::test]
async fn test_subprocess_timeout_fails_package() {
    // Arrange: a backend whose wheel hook sleeps far past a tiny timeout.
    let fixture = setup(&[PackageSpec {
        name: "slow-pkg",
        project_name: "slow-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    write_sleep(work, "slow-pkg", 5.0);
    let opts = BuildOptions {
        max_workers: 1,
        shim_timeout: Duration::from_millis(300),
        ..BuildOptions::default()
    };

    // Act
    let err = build_with_options(work, &hermetic_settings(), None, false, &opts)
        .await
        .unwrap_err();

    // Assert: the error names the timeout and the hook that exceeded it.
    let message = format!("{err:#}");
    assert!(
        message.contains("timed out"),
        "the error must say the hook timed out: {message}"
    );
    assert!(
        message.contains("300ms"),
        "the error must name the configured timeout: {message}"
    );
    assert!(
        message.contains("build-wheel"),
        "the error must name the timed-out command: {message}"
    );
}

#[tokio::test]
async fn test_failure_drains_in_flight_builds() {
    // Arrange: two independent packages; one fails fast while the other is
    // still building. The failed run must let the in-flight build finish.
    let fixture = setup(&[
        PackageSpec {
            name: "fail-a",
            project_name: "fail-a",
            requires: &[],
        },
        PackageSpec {
            name: "slow-b",
            project_name: "slow-b",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    write_sleep(work, "slow-b", 1.5);
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("fail-a.yaml"),
        "env:\n  STUB_BACKEND_FAIL: \"boom\"\n",
    )
    .unwrap();

    // Act: the first failure stops new dispatch but must not abort slow-b.
    let err = build_with_options(
        work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
        &options(2),
    )
    .await
    .unwrap_err();

    // Assert: the error names the failed package, and the in-flight build's
    // wheel and build-order entry survived the drain.
    assert!(format!("{err:#}").contains("fail-a"), "{err:#}");
    assert!(
        work.join("index/slow_b-1.0.0-0-py3-none-any.whl").is_file(),
        "the in-flight build must complete during the drain, not be aborted"
    );
    let entries = read_build_order(work);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["req"], "slow-b==1.0.0");
}

#[tokio::test]
async fn test_build_dep_failure_hard_stops() {
    // Arrange: a consumer that build-depends on a failing package.
    for best_effort in [false, true] {
        let fixture = setup(&[
            PackageSpec {
                name: "aaa-dep",
                project_name: "aaa-dep",
                requires: &[],
            },
            PackageSpec {
                name: "consumer",
                project_name: "consumer",
                requires: &[],
            },
        ]);
        let work = fixture.work();
        write_graph_with_build_edges(work, &[("consumer", "aaa-dep")]);
        let settings_dir = fail_settings("aaa-dep", "boom");

        // Act: a build-time dependency failure must hard-stop in every mode.
        let err = build_with_options(
            work,
            &hermetic_settings(),
            Some(settings_dir.path()),
            false,
            &options_with_mode(2, best_effort),
        )
        .await
        .unwrap_err();

        // Assert: the run stopped and the build dependent was never attempted.
        assert!(
            format!("{err:#}").contains("aaa-dep"),
            "best_effort={best_effort}: {err:#}"
        );
        assert!(
            !work.join("index/aaa_dep-1.0.0-0-py3-none-any.whl").exists(),
            "best_effort={best_effort}: the failing package must not publish a wheel"
        );
        assert!(
            !work
                .join("index/consumer-1.0.0-0-py3-none-any.whl")
                .exists(),
            "best_effort={best_effort}: a build dependent must not run after its dependency failed"
        );
    }
}

#[tokio::test]
async fn test_runtime_dep_failure_best_effort_exit_three() {
    // Arrange: a failing package that a consumer requires at runtime only, plus
    // an unrelated package that must still build.
    let fixture = setup(&[
        PackageSpec {
            name: "aaa-dep",
            project_name: "aaa-dep",
            requires: &[],
        },
        PackageSpec {
            name: "consumer",
            project_name: "consumer",
            requires: &["aaa-dep==1.0.0"],
        },
        PackageSpec {
            name: "zzz-independent",
            project_name: "zzz-independent",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    let settings_dir = fail_settings("aaa-dep", "boom");

    // Act: one worker keeps the runtime dependent queued behind the failure.
    let outcome = build_with_options(
        work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
        &options_with_mode(1, true),
    )
    .await
    .unwrap();

    // Assert: the outcome carries the recorded failures, which the CLI maps to
    // exit code 3.
    let BuildOutcome::PartialFailures(failures) = outcome else {
        panic!("best-effort must report the recorded failures, got {outcome:?}");
    };
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0].name, "aaa-dep==1.0.0");
    assert_eq!(failures[0].version.as_deref(), Some("1.0.0"));
    assert_eq!(failures[0].phase, "build");
    assert_eq!(failures[0].error_type, "build-failed");
    assert!(
        failures[0].message.contains("boom"),
        "the failure message must carry the backend error: {}",
        failures[0].message
    );
    assert_eq!(failures[1].name, "consumer==1.0.0");
    assert_eq!(failures[1].error_type, "skipped-runtime-dependent");

    // Assert: the report file has the fromager shape, sorted by name, with a
    // trailing newline.
    let text = fs::read_to_string(work.join("partial-failures.json")).unwrap();
    assert!(text.ends_with('\n'), "the report must end with a newline");
    let report = read_failure_report(work);
    let reported = report["failures"].as_array().unwrap();
    assert_eq!(reported.len(), 2);
    assert_eq!(reported[0]["name"], "aaa-dep==1.0.0");
    assert_eq!(reported[0]["version"], "1.0.0");
    assert_eq!(reported[0]["phase"], "build");
    assert_eq!(reported[0]["error_type"], "build-failed");
    assert!(reported[0]["message"].as_str().unwrap().contains("boom"));
    assert_eq!(reported[1]["name"], "consumer==1.0.0");
    assert_eq!(reported[1]["version"], "1.0.0");
    assert_eq!(reported[1]["phase"], "build");
    assert_eq!(reported[1]["error_type"], "skipped-runtime-dependent");

    // Assert: the unrelated package built; the failed and skipped ones did not.
    assert!(
        work.join("index/zzz_independent-1.0.0-0-py3-none-any.whl")
            .is_file(),
        "an unrelated package must still build in best-effort mode"
    );
    assert!(!work.join("index/aaa_dep-1.0.0-0-py3-none-any.whl").exists());
    assert!(
        !work
            .join("index/consumer-1.0.0-0-py3-none-any.whl")
            .exists(),
        "a runtime dependent of a failed package must be skipped"
    );
}

#[tokio::test]
async fn test_runtime_dep_failure_default_hard_stop() {
    // Arrange: a failing package that a consumer requires at runtime only.
    let fixture = setup(&[
        PackageSpec {
            name: "aaa-dep",
            project_name: "aaa-dep",
            requires: &[],
        },
        PackageSpec {
            name: "consumer",
            project_name: "consumer",
            requires: &["aaa-dep==1.0.0"],
        },
    ]);
    let work = fixture.work();
    let settings_dir = fail_settings("aaa-dep", "boom");

    // Act: without --best-effort, a runtime dependency failure hard-stops.
    let err = build_with_options(
        work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
        &options_with_mode(1, false),
    )
    .await
    .unwrap_err();

    // Assert
    assert!(format!("{err:#}").contains("aaa-dep"), "{err:#}");
    assert!(
        !work
            .join("index/consumer-1.0.0-0-py3-none-any.whl")
            .exists(),
        "the run must stop before building the runtime dependent"
    );
}

#[tokio::test]
async fn test_hard_stop_cancels_unstarted() {
    // Arrange: three independent packages. The first fails, the second is slow
    // and in flight, and the third is queued behind the two worker slots.
    let fixture = setup(&[
        PackageSpec {
            name: "aaa-fail",
            project_name: "aaa-fail",
            requires: &[],
        },
        PackageSpec {
            name: "bbb-slow",
            project_name: "bbb-slow",
            requires: &[],
        },
        PackageSpec {
            name: "ccc-queued",
            project_name: "ccc-queued",
            requires: &[],
        },
    ]);
    let work = fixture.work();
    write_sleep(work, "bbb-slow", 1.0);
    for name in ["aaa-fail", "bbb-slow", "ccc-queued"] {
        write_started_marker(work, name);
    }
    let settings_dir = fail_settings("aaa-fail", "boom");

    // Act
    let err = build_with_options(
        work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
        &options_with_mode(2, false),
    )
    .await
    .unwrap_err();

    // Assert: the run failed, and the in-flight build drained to completion, so
    // no process is left running after the stage returns.
    assert!(format!("{err:#}").contains("aaa-fail"), "{err:#}");
    assert!(
        work.join("index/bbb_slow-1.0.0-0-py3-none-any.whl")
            .is_file(),
        "the in-flight build must finish during the drain"
    );
    assert!(
        read_started_marker(work, "aaa-fail").contains("get-requires-for-build-wheel"),
        "the failing package must have started"
    );
    assert!(
        read_started_marker(work, "bbb-slow").contains("build-wheel"),
        "the in-flight package must have reached its wheel hook"
    );

    // Assert: the queued package never started and left no artifacts.
    assert_eq!(
        read_started_marker(work, "ccc-queued"),
        "",
        "a queued package must never start after a hard stop"
    );
    assert!(
        !work
            .join("index/ccc_queued-1.0.0-0-py3-none-any.whl")
            .exists(),
        "the queued package must not produce a wheel"
    );
}

#[tokio::test]
async fn test_build_prebuilt_wheel_skips_the_build() {
    // Arrange: a prebuilt variant whose wheel is already staged in the flat
    // index, with no source tree, venv, or build metadata at all.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![plan_package_at("demo", "1.0.0", &[])],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    write_wheel(&work.join("index"), "demo", "demo", "1.0.0");
    let wheel_url = "https://wheels.test/demo-1.0.0-py3-none-any.whl";
    let key = "demo==1.0.0";
    let mut graph = BuildGraph::from_plan(&plan).unwrap();
    let mut node = graph.node(key).unwrap().clone();
    node.download_url = wheel_url.to_owned();
    graph.add_node(node);
    graph.write_graph(&work.join("graph.json")).unwrap();
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("demo.yaml"),
        "variants:\n  cpu:\n    pre_built: true\n",
    )
    .unwrap();

    // Act
    build(
        &work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
    )
    .await
    .unwrap();

    // Assert: the staged wheel stays in place, nothing is built, and the
    // build-order and graph entries carry the prebuilt parity fields.
    assert!(work.join("index/demo-1.0.0-py3-none-any.whl").is_file());
    assert!(
        !work.join("sources/demo-1.0.0").exists(),
        "a prebuilt package must not have a source tree"
    );
    assert!(
        work.join("sdists-built")
            .read_dir()
            .unwrap()
            .next()
            .is_none(),
        "a prebuilt package must not build an sdist"
    );
    let entries = read_build_order(&work);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["prebuilt"], true);
    assert_eq!(entries[0]["source_url_type"], "prebuilt");
    assert_eq!(entries[0]["source_url"], wheel_url);
    assert_eq!(entries[0]["reused"], true);
    let graph = read_graph(&work.join("graph.json")).unwrap();
    assert!(
        graph.node(key).unwrap().pre_built,
        "the graph node must record the prebuilt wheel"
    );
}

/// Serve a PEP 691 page for `name` and a wheel payload for the cache gate.
///
/// `page` receives the server's base URL so it can publish absolute file URLs
/// that the gate can actually download. The cache URL is also layered onto
/// build-requirement installs as an extra index, so every other path answers
/// 404 with a content type uv accepts.
fn serve_wheel_cache<F>(name: &str, page: F, payload: Vec<u8>) -> String
where
    F: FnOnce(&str) -> String,
{
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let page = page(&base);
    let page_path = format!("/{name}/");
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            loop {
                let mut header = String::new();
                match reader.read_line(&mut header) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if header == "\r\n" => break,
                    Ok(_) => {}
                }
            }
            let target = request_line.split_whitespace().nth(1).unwrap_or("/");
            let path = target.split('?').next().unwrap_or("/");
            let (status, content_type, body): (&str, &str, &[u8]) = if path == page_path {
                (
                    "200 OK",
                    "application/vnd.pypi.simple.v1+json",
                    page.as_bytes(),
                )
            } else if path.starts_with("/files/") {
                ("200 OK", "application/octet-stream", &payload)
            } else {
                ("404 Not Found", "text/plain", b"not found")
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    base
}

#[tokio::test]
async fn test_build_cache_gate_ignores_a_filename_with_a_path() {
    // Arrange: a cache page publishing a wheel under a traversing filename.
    // Adopting it would write the wheel beside the flat index, not inside it.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    let payload = b"cached wheel bytes".to_vec();
    let digest = sha256_hex(&payload);
    let page = format!(
        "{{\"meta\": {{\"api-version\": \"1.0\"}}, \"name\": \"stub-pkg\", \"files\": [{{\"filename\": \"../stub_pkg-1.0.0-0-py3-none-any.whl\", \"url\": \"https://cache.test/files/stub_pkg-1.0.0-0-py3-none-any.whl\", \"hashes\": {{\"sha256\": \"{digest}\"}}}}]}}"
    );
    let cache = WheelCache::with_netrc(
        serve_wheel_cache("stub-pkg", move |_| page, payload),
        Netrc::default(),
    );

    // Act
    let outcome = build_with_cache(
        work,
        &hermetic_settings(),
        None,
        false,
        &options(1),
        Some(cache),
        &Constraints::default(),
    )
    .await
    .unwrap();

    // Assert: the malicious entry is ignored, the build runs from source, and
    // nothing lands outside the flat index.
    assert_eq!(outcome, BuildOutcome::Complete);
    assert!(
        !work.join("stub_pkg-1.0.0-0-py3-none-any.whl").exists(),
        "a cache filename must never place a wheel outside the flat index"
    );
    assert!(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .is_file(),
        "the build must publish the wheel into the flat index"
    );
}

#[tokio::test]
async fn test_build_cache_gate_rejects_a_wheel_that_does_not_serve_the_target() {
    // Arrange: a cp314-specific package and a cache holding only a
    // cp312-specific wheel under the same (target-independent) build tag.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[TargetedSpec {
            name: "stub-pkg",
            target: Some("cp314"),
            requires: &[],
        }],
    );
    let work = fixture.work();
    write_python_path_marker(work, "stub-pkg-1.0.0-cp314");
    let payload = b"cached cp312 wheel".to_vec();
    let digest = sha256_hex(&payload);
    let platform = &default_platforms()[0];
    let cached_filename = format!("stub_pkg-1.0.0-0-cp312-cp312-{platform}.whl");
    let cache = WheelCache::with_netrc(
        serve_wheel_cache(
            "stub-pkg",
            |base| {
                format!(
                    "{{\"meta\": {{\"api-version\": \"1.0\"}}, \"name\": \"stub-pkg\", \"files\": [{{\"filename\": \"{cached_filename}\", \"url\": \"{base}/files/{cached_filename}\", \"hashes\": {{\"sha256\": \"{digest}\"}}}}]}}"
                )
            },
            payload,
        ),
        Netrc::default(),
    );

    // Act
    let outcome = build_with_cache(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
        Some(cache),
        &Constraints::default(),
    )
    .await
    .unwrap();

    // Assert: the cache hit is rejected for cp314, so the build runs and only
    // its own wheel lands in the flat index.
    assert_eq!(outcome, BuildOutcome::Complete);
    assert_eq!(
        read_python_path(work, "stub-pkg-1.0.0-cp314"),
        venv_python_path(work, "stub-pkg-1.0.0-cp314"),
        "a cp312-specific cached wheel must not satisfy a cp314 build"
    );
    assert!(
        !work.join("index").join(&cached_filename).exists(),
        "the non-serving cached wheel must not be adopted"
    );
    assert!(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .is_file(),
        "the cp314 build must publish its own wheel"
    );
}

#[tokio::test]
async fn test_build_cache_gate_adopts_a_pure_wheel_for_the_target() {
    // Arrange: a cp314-specific package and a cache holding a pure wheel under
    // the expected build tag.
    let fixture = setup_targeted(
        &["cp312", "cp314"],
        &[TargetedSpec {
            name: "stub-pkg",
            target: Some("cp314"),
            requires: &[],
        }],
    );
    let work = fixture.work();
    write_python_path_marker(work, "stub-pkg-1.0.0-cp314");
    let payload = b"cached pure wheel".to_vec();
    let digest = sha256_hex(&payload);
    let cached_filename = "stub_pkg-1.0.0-0-py3-none-any.whl";
    let cache = WheelCache::with_netrc(
        serve_wheel_cache(
            "stub-pkg",
            |base| {
                format!(
                    "{{\"meta\": {{\"api-version\": \"1.0\"}}, \"name\": \"stub-pkg\", \"files\": [{{\"filename\": \"{cached_filename}\", \"url\": \"{base}/files/{cached_filename}\", \"hashes\": {{\"sha256\": \"{digest}\"}}}}]}}"
                )
            },
            payload.clone(),
        ),
        Netrc::default(),
    );

    // Act
    let outcome = build_with_cache(
        work,
        &multi_target_settings(&["cp312", "cp314"]),
        None,
        false,
        &options(1),
        Some(cache),
        &Constraints::default(),
    )
    .await
    .unwrap();

    // Assert: a pure wheel serves cp314, so it is adopted without a build.
    assert_eq!(outcome, BuildOutcome::Complete);
    assert_eq!(
        read_python_path(work, "stub-pkg-1.0.0-cp314"),
        "",
        "adopting a cached wheel must skip the build hooks"
    );
    assert_eq!(
        fs::read(work.join("index").join(cached_filename)).unwrap(),
        payload,
        "the adopted wheel must land in the flat index"
    );
    assert_eq!(
        reuse_and_target(work),
        vec![(
            "stub-pkg==1.0.0@cp314".to_owned(),
            true,
            Some("cp314".to_owned())
        )],
        "the reuse must be recorded for the cp314 target"
    );
}

#[tokio::test]
async fn test_build_prebuilt_without_a_staged_wheel_errors() {
    // Arrange: a prebuilt variant with an empty flat index.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(work.join("index")).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![plan_package_at("demo", "1.0.0", &[])],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("demo.yaml"),
        "variants:\n  cpu:\n    pre_built: true\n",
    )
    .unwrap();

    // Act
    let err = build(
        &work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
    )
    .await
    .unwrap_err();

    // Assert: the error says prepare must stage the wheel first.
    let message = format!("{err:#}");
    assert!(
        message.contains("prebuilt wheel") && message.contains("prepare"),
        "got: {message}"
    );
}

#[tokio::test]
async fn test_build_applies_pin_requires_dist_patch() {
    // Arrange: a source tree whose stub wheel depends on torch, a settings file
    // pinning torch to the active constraints, and a constraints fixture.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    fs::write(
        work.join("sources/stub-pkg-1.0.0/requires_dist.txt"),
        "Requires-Dist: torch (>=2.0)\n",
    )
    .unwrap();
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("stub-pkg.yaml"),
        "patch:\n  - op: pin-requires-dist-to-constraint\n    title: pin torch\n    requirements: [torch]\n",
    )
    .unwrap();
    let constraints = load_constraints(&[fixtures().join("constraints/torch.txt")]).unwrap();

    // Act: the dist-info-metadata step runs while the wheel is assembled.
    let outcome = build_with_cache(
        work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
        &options(1),
        None,
        &constraints,
    )
    .await
    .unwrap();

    // Assert: the built wheel's METADATA pins torch to the constraint.
    assert_eq!(outcome, BuildOutcome::Complete);
    let wheel = work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl");
    let metadata = read_wheel_text(&wheel, "stub_pkg-1.0.0.dist-info/METADATA");
    assert!(
        metadata.contains("Requires-Dist: torch==2.10.0"),
        "the build stage must apply the dist-info patch operation, got: {metadata}"
    );
}

#[tokio::test]
async fn test_provenance_records_source_build_digests() {
    // Arrange: one stub package, with the prepared-tree digest captured before
    // the build adds its PKG-INFO stub to the source tree.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    let prepared =
        fromager_core::provenance::hash_tree(&work.join("sources/stub-pkg-1.0.0")).unwrap();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert: the lineages, the sdist, and the wheel digests match the bytes on
    // disk, and the ordered transformations are the steps the build ran.
    let wheel = work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl");
    let sdist = work.join("sdists-built/stub_pkg-1.0.0.tar.gz");
    let wheel_sha256 = sha256_hex(&fs::read(&wheel).unwrap());
    let sdist_sha256 = sha256_hex(&fs::read(&sdist).unwrap());
    let provenance = read_provenance(work);
    assert_eq!(provenance["schema_version"], 1);
    let lineages = provenance["builds"]["stub-pkg==1.0.0"].as_array().unwrap();
    assert_eq!(lineages.len(), 1);
    assert_eq!(
        lineages[0]["upstream"]["url"],
        "https://files.test/stub-pkg-1.0.0.tar.gz"
    );
    assert_eq!(lineages[0]["upstream"]["expected_sha256"], "0".repeat(64));
    assert_eq!(
        lineages[0]["upstream"]["observed_sha256"],
        sha256_hex(UPSTREAM_BYTES)
    );
    assert_eq!(lineages[0]["prepared_tree_sha256"], prepared);
    assert_eq!(lineages[0]["sdist_sha256"], sdist_sha256);
    assert_eq!(lineages[0]["wheel_sha256"], wheel_sha256);
    assert_eq!(
        lineages[0]["transformations"],
        serde_json::json!(["unpack", "sdist-repack", "metadata-embed"])
    );
    assert_eq!(read_build_order(work)[0]["artifact_sha256"], wheel_sha256);
}

#[tokio::test]
async fn test_provenance_records_cache_reuse_for_a_reused_wheel() {
    // Arrange: build the package, then build again so the flat-index gate
    // reuses the wheel the first run published.
    let fixture = setup(&[PackageSpec {
        name: "stub-pkg",
        project_name: "stub-pkg",
        requires: &[],
    }]);
    let work = fixture.work();
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert: the same key keeps a list, and the second lineage records the
    // same upstream identity with the cache-reuse step instead of a build.
    let provenance = read_provenance(work);
    let lineages = provenance["builds"]["stub-pkg==1.0.0"].as_array().unwrap();
    assert_eq!(lineages.len(), 2, "the same key must keep a list");
    assert_eq!(
        lineages[0]["transformations"],
        serde_json::json!(["unpack", "sdist-repack", "metadata-embed"])
    );
    assert_eq!(
        lineages[1]["transformations"],
        serde_json::json!(["cache-reuse"])
    );
    assert_eq!(lineages[1]["upstream"], lineages[0]["upstream"]);
    assert_eq!(
        lineages[1]["prepared_tree_sha256"],
        lineages[0]["prepared_tree_sha256"]
    );
    assert_eq!(lineages[1]["wheel_sha256"], lineages[0]["wheel_sha256"]);
    assert!(
        lineages[1].get("sdist_sha256").is_none(),
        "a reused wheel has no sdist of its own"
    );
}

#[tokio::test]
async fn test_provenance_keeps_two_versions_under_distinct_keys() {
    // Arrange: two versions of one distribution.
    let fixture = setup_versioned(&[("stub-pkg", "1.0.0", &[]), ("stub-pkg", "2.0.0", &[])]);
    let work = fixture.work();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert: each version has its own key and its own wheel digest.
    let provenance = read_provenance(work);
    let one = provenance["builds"]["stub-pkg==1.0.0"].as_array().unwrap();
    let two = provenance["builds"]["stub-pkg==2.0.0"].as_array().unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(two.len(), 1);
    assert_ne!(one[0]["wheel_sha256"], two[0]["wheel_sha256"]);
}

#[tokio::test]
async fn test_provenance_records_prebuilt_wheel_digests() {
    // Arrange: a prebuilt variant whose verified wheel is already staged.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![plan_package_at("demo", "1.0.0", &[])],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    write_wheel(&work.join("index"), "demo", "demo", "1.0.0");
    let wheel = work.join("index/demo-1.0.0-py3-none-any.whl");
    let wheel_sha256 = sha256_hex(&fs::read(&wheel).unwrap());
    let wheel_url = "https://wheels.test/demo-1.0.0-py3-none-any.whl";
    let key = "demo==1.0.0";
    let mut graph = BuildGraph::from_plan(&plan).unwrap();
    let mut node = graph.node(key).unwrap().clone();
    node.download_url = wheel_url.to_owned();
    graph.add_node(node);
    graph.write_graph(&work.join("graph.json")).unwrap();
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("demo.yaml"),
        "variants:\n  cpu:\n    pre_built: true\n",
    )
    .unwrap();

    // Act
    build(
        &work,
        &hermetic_settings(),
        Some(settings_dir.path()),
        false,
    )
    .await
    .unwrap();

    // Assert: the downloaded wheel's digest is both the upstream identity and
    // the wheel digest, with no prepared tree or sdist.
    let provenance = read_provenance(&work);
    let lineages = provenance["builds"]["demo==1.0.0"].as_array().unwrap();
    assert_eq!(lineages.len(), 1);
    let lineage = &lineages[0];
    assert_eq!(lineage["upstream"]["url"], wheel_url);
    assert_eq!(lineage["upstream"]["observed_sha256"], wheel_sha256);
    assert_eq!(lineage["wheel_sha256"], wheel_sha256);
    assert!(lineage.get("prepared_tree_sha256").is_none());
    assert!(lineage.get("sdist_sha256").is_none());
    assert_eq!(
        lineage["transformations"],
        serde_json::json!(["cache-reuse"])
    );
    assert_eq!(read_build_order(&work)[0]["artifact_sha256"], wheel_sha256);
}

/// A failure row carrying `error_type`, for outcome-classification tests.
fn failure(error_type: &str) -> FailureRecord {
    FailureRecord {
        name: "demo==1.0.0".to_owned(),
        version: Some("1.0.0".to_owned()),
        phase: "build".to_owned(),
        error_type: error_type.to_owned(),
        message: String::new(),
    }
}

#[test]
fn test_only_resolution_level_optional_skips_are_collectable() {
    // Arrange and act: a complete run, a resolution-only skip, and a build-level
    // optional skip that leaves a half-built dependency tree.
    let complete = BuildOutcome::Complete;
    let resolution_skip = BuildOutcome::PartialFailures(vec![failure(ERROR_SKIPPED_TARGET)]);
    let build_skip = BuildOutcome::PartialFailures(vec![failure("skipped-optional-target-build")]);
    let build_failure = BuildOutcome::PartialFailures(vec![failure("build-failed")]);
    let mixed = BuildOutcome::PartialFailures(vec![
        failure(ERROR_SKIPPED_TARGET),
        failure("skipped-optional-target-build"),
    ]);

    // Assert: only the complete run and the resolution-only skip can be
    // collected; any build-level failure suppresses finish.
    assert!(complete.is_collectable());
    assert!(resolution_skip.is_collectable());
    assert!(!build_skip.is_collectable());
    assert!(!build_failure.is_collectable());
    assert!(!mixed.is_collectable());
}
