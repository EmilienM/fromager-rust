//! Tests for the build stage: shim invocation, package environments, offline
//! mode, and the incremental `build-order.json` output.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use fromager_core::build::{ShimHook, ShimOutput, build, run_shim};
use fromager_core::config::Settings;
use fromager_core::finish::finish;
use fromager_core::plan::{Plan, PlanMode, PlanPackage, write_plan};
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
    PlanPackage {
        name: spec.name.to_owned(),
        version: version("1.0.0"),
        sdist_url: format!("https://files.test/{}-1.0.0.tar.gz", spec.name),
        sdist_sha256: "0".repeat(64),
        requires: spec
            .requires
            .iter()
            .map(|spec| (*spec).to_owned())
            .collect(),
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

/// Record the build metadata `prepare` would have written for `name`, so the
/// build stage can read its build-system requirements.
fn write_build_meta(work: &Path, name: &str) {
    let directory = work.join("build-meta");
    fs::create_dir_all(&directory).unwrap();
    let metadata = serde_json::json!({
        "name": name,
        "version": "1.0.0",
        "sdist_url": format!("https://files.test/{name}-1.0.0.tar.gz"),
        "sdist_sha256": "0".repeat(64),
        "build_system": {"requires": [], "backend": "stub_backend"},
    });
    fs::write(
        directory.join(format!("{name}-1.0.0.json")),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();
}

/// Write an unpacked source tree whose test backend lives in `sources/backend`.
fn write_source(work: &Path, name: &str, project_name: &str) {
    let source = work.join("sources").join(format!("{name}-1.0.0"));
    fs::create_dir_all(source.join("src/stub_pkg")).unwrap();
    fs::write(
        source.join("pyproject.toml"),
        format!(
            "[project]\nname = \"{project_name}\"\nversion = \"1.0.0\"\n\n\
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
    let venv = work.join("venvs").join(format!("{name}-1.0.0"));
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

    // Act
    build(work, &hermetic_settings(), None, false)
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
