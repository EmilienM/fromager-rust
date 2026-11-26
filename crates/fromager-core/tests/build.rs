//! Tests for the build stage: shim invocation, package environments, offline
//! mode, and the incremental `build-order.json` output.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fromager_core::build::{
    BuildOptions, BuildOutcome, ShimHook, ShimOutput, build, build_with_options, run_shim,
};
use fromager_core::config::Settings;
use fromager_core::finish::finish;
use fromager_core::graph::{BuildGraph, ReqType, read_graph};
use fromager_core::plan::{Plan, PlanMode, PlanPackage, read_plan, resolved_versions, write_plan};
use pep440_rs::Version;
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

/// Record the build metadata `prepare` would have written for `name`, so the
/// build stage can read its build-system requirements.
fn write_build_meta(work: &Path, name: &str) {
    write_build_meta_at(work, name, "1.0.0");
}

/// Record the build metadata for `name` at `package_version`.
fn write_build_meta_at(work: &Path, name: &str, package_version: &str) {
    let directory = work.join("build-meta");
    fs::create_dir_all(&directory).unwrap();
    let metadata = serde_json::json!({
        "name": name,
        "version": package_version,
        "sdist_url": format!("https://files.test/{name}-{package_version}.tar.gz"),
        "sdist_sha256": "0".repeat(64),
        "build_system": {"requires": [], "backend": "stub_backend"},
    });
    fs::write(
        directory.join(format!("{name}-{package_version}.json")),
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
    let source = work
        .join("sources")
        .join(format!("{name}-{package_version}"));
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
    let venv = work.join("venvs").join(format!("{name}-{package_version}"));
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
    for (parent, dependency) in edges {
        graph
            .record_requirements(
                &format!("{parent}==1.0.0"),
                ReqType::BuildSystem,
                &[format!("{dependency}==1.0.0")],
                &resolved,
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
        "config_settings:\n  maturin.build-args: \"--locked\"\n  probe.value: \"left=right\"\n",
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
    // Arrange: no settings file, so the package has no config settings.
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
    for directory in ["wheels-build", "sdists-built"] {
        let recorded = read_config_settings(&work.join(directory));
        assert!(
            recorded["config_settings"].is_null(),
            "the {directory} hook must receive no config settings, got {recorded}"
        );
    }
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

    // Assert: the canonical wheel landed in the flat index and the sdist was
    // built into work/sdists-built/.
    assert!(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .is_file(),
        "the built wheel must land in the flat index under its canonical name"
    );
    assert!(
        work.join("sdists-built/stub_pkg-1.0.0.tar.gz").is_file(),
        "build-sdist must write into work/sdists-built/"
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

    // Assert: the sdist hook also works through `run_shim` directly.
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
    // went to its own directory instead.
    assert_eq!(
        fs::read(work.join("sdists/six-1.0.0.tar.gz")).unwrap(),
        downloaded,
        "build-sdist must not overwrite the downloaded sdist"
    );
    assert_eq!(
        fs::read(work.join("sdists-built/six-1.0.0.tar.gz")).unwrap(),
        b"stub sdist\n",
        "build-sdist must write the rebuilt archive into work/sdists-built/"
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

    // Assert: finish collects the case-preserved wheel and sdist.
    assert!(
        artifact
            .join("Stub_Case-1.0.0-1-py3-none-any.whl")
            .is_file()
    );
    assert!(artifact.join("Stub_Case-1.0.0.tar.gz").is_file());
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
