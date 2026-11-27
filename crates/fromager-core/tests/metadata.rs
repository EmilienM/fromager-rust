//! Tests for the fromager-compatible build metadata embedded into wheels.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use fromager_core::build::build;
use fromager_core::config::Settings;
use fromager_core::plan::{Plan, PlanMode, PlanPackage, write_plan};
use pep440_rs::Version;
use tempfile::TempDir;

/// Canonical name of the staged package.
const NAME: &str = "stub-pkg";
/// Project name written to the source tree, differing in case from `NAME`.
const PROJECT: &str = "Stub_Pkg";
/// Version of the staged package.
const VERSION: &str = "1.0.0";
/// `.dist-info` directory produced by the backend's normalized wheel name.
const DIST_INFO: &str = "stub_pkg-1.0.0.dist-info";
/// Tagged wheel published by the build stage.
const WHEEL: &str = "stub_pkg-1.0.0-0-py3-none-any.whl";

/// A work dir staged with prepare-equivalent outputs for one package.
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

/// Stage `work/` as `prepare` would have, without downloading anything.
fn setup() -> Fixture {
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![PlanPackage {
            name: NAME.to_owned(),
            version: version(VERSION),
            sdist_url: format!("https://files.test/{NAME}-{VERSION}.tar.gz"),
            sdist_sha256: "0".repeat(64),
            requires: Vec::new(),
            target: None,
        }],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    write_source(&work);
    create_venv(&work);
    write_build_meta(&work);
    write_dependency_wheels(&work.join("index"));
    Fixture { _root: root, work }
}

/// Write an unpacked source tree whose test backend lives in `sources/backend`.
fn write_source(work: &Path) {
    let source = work.join("sources").join(format!("{NAME}-{VERSION}"));
    fs::create_dir_all(source.join("src/stub_pkg")).unwrap();
    fs::write(
        source.join("pyproject.toml"),
        format!(
            "[project]\nname = \"{PROJECT}\"\nversion = \"{VERSION}\"\n\n\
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

/// Create the build virtual environment for the staged package.
fn create_venv(work: &Path) {
    let venv = work.join("venvs").join(format!("{NAME}-{VERSION}"));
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

/// Record the build metadata `prepare` would have written, with a build-system
/// requirement set whose entries are deliberately not sorted.
fn write_build_meta(work: &Path) {
    let directory = work.join("build-meta");
    fs::create_dir_all(&directory).unwrap();
    let metadata = serde_json::json!({
        "name": NAME,
        "version": VERSION,
        "sdist_url": format!("https://files.test/{NAME}-{VERSION}.tar.gz"),
        "sdist_sha256": "0".repeat(64),
        "build_system": {
            "requires": ["stub-zdep>=1", "stub-adep>=2"],
            "backend": "stub_backend",
        },
    });
    fs::write(
        directory.join(format!("{NAME}-{VERSION}.json")),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();
}

/// Add the wheels satisfying the stub backend's build and sdist requirements to
/// the flat index, so the build requirement installs stay hermetic.
fn write_dependency_wheels(index: &Path) {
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

/// Read one entry of `wheel` as text.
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

#[tokio::test]
async fn test_metadata_files_embedded() {
    // Arrange: a settings file that sets an env value and repeats the default
    // source provider, which must still be embedded because it was set.
    let fixture = setup();
    let work = fixture.work();
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join(format!("{NAME}.yaml")),
        "source:\n  provider: pypi-sdist\nenv:\n  METADATA_MARKER: \"1\"\n",
    )
    .unwrap();

    // Act
    build(work, &hermetic_settings(), Some(settings_dir.path()), false)
        .await
        .unwrap();

    // Assert: the three requirement sets are sorted, one per line, and the
    // files carry their canonical fromager names.
    let wheel = work.join("index").join(WHEEL);
    assert_eq!(
        read_wheel_text(
            &wheel,
            &format!("{DIST_INFO}/fromager-build-system-requirements.txt"),
        ),
        "stub-adep>=2\nstub-zdep>=1\n"
    );
    assert_eq!(
        read_wheel_text(
            &wheel,
            &format!("{DIST_INFO}/fromager-build-backend-requirements.txt"),
        ),
        "stub-dep>=1\n"
    );
    assert_eq!(
        read_wheel_text(
            &wheel,
            &format!("{DIST_INFO}/fromager-build-sdist-requirements.txt"),
        ),
        "stub-sdep>=2\n"
    );

    // Assert: the settings file is TOML carrying the explicitly-set fields,
    // including one set to its default value, and never the package name.
    let settings = read_wheel_text(&wheel, &format!("{DIST_INFO}/fromager-build-settings"));
    let settings: toml::Value = toml::from_str(&settings).expect("settings must parse as TOML");
    assert_eq!(settings["env"]["METADATA_MARKER"].as_str(), Some("1"));
    assert_eq!(settings["source"]["provider"].as_str(), Some("pypi-sdist"));
    assert!(
        settings.get("name").is_none(),
        "the package name must not be embedded, got: {settings}"
    );
}

#[tokio::test]
async fn test_metadata_settings_empty_when_no_settings_file() {
    // Arrange: no settings directory at all.
    let fixture = setup();
    let work = fixture.work();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .unwrap();

    // Assert: the embedded settings payload is the empty object.
    let wheel = work.join("index").join(WHEEL);
    let settings = read_wheel_text(&wheel, &format!("{DIST_INFO}/fromager-build-settings"));
    assert_eq!(settings.trim(), "{}");
}

#[tokio::test]
async fn test_sdist_requires_installed() {
    // Arrange: the stub backend's build_sdist imports its sdist requirement, so
    // the build would fail if the requirement were installed too late. The
    // pep517 strategy selects the hook; the default tarball strategy has none.
    let fixture = setup();
    let work = fixture.work();
    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join(format!("{NAME}.yaml")),
        "source:\n  provider: pypi-sdist\n  build_sdist: pep517\n",
    )
    .unwrap();

    // Act
    build(work, &hermetic_settings(), Some(settings_dir.path()), false)
        .await
        .expect("build-sdist must run after its requirements are installed");

    // Assert: the requirement is importable from the build venv.
    let output = Command::new(
        work.join("venvs")
            .join(format!("{NAME}-{VERSION}"))
            .join("bin/python"),
    )
    .args(["-c", "import stub_sdep"])
    .output()
    .unwrap();
    assert!(
        output.status.success(),
        "the sdist requirement stub-sdep must be installed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
