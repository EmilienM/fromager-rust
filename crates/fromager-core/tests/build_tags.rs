//! Tests for changelog-driven build tags and flat-index cache gating.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use fromager_core::build::build;
use fromager_core::config::{
    PackageSettings, Settings, WheelSettings, build_tag, load_package_settings, load_settings,
};
use fromager_core::plan::{Plan, PlanMode, PlanPackage, write_plan};
use pep440_rs::Version;
use tempfile::TempDir;

/// Canonical name of the single package staged by the build tests.
const NAME: &str = "stub-pkg";
/// Version of the staged package.
const VERSION: &str = "1.0.0";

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

fn build_tags_fixtures() -> PathBuf {
    fixtures().join("build_tags")
}

/// Settings with no indexes, so only the flat index can serve requirements.
fn hermetic_settings() -> Settings {
    Settings {
        indexes: Vec::new(),
        ..Settings::default()
    }
}

/// Stage `work/` as `prepare` would have, without downloading anything.
fn setup(project_name: &str) -> Fixture {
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
        }],
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    write_source(&work, project_name);
    create_venv(&work);
    write_stub_dep_wheel(&work.join("index"));
    Fixture { _root: root, work }
}

/// Write an unpacked source tree whose test backend lives in `sources/backend`.
fn write_source(work: &Path, project_name: &str) {
    let source = work.join("sources").join(format!("{NAME}-{VERSION}"));
    fs::create_dir_all(source.join("src/stub_pkg")).unwrap();
    fs::write(
        source.join("pyproject.toml"),
        format!(
            "[project]\nname = \"{project_name}\"\nversion = \"{VERSION}\"\n\n\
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

/// Add the wheel satisfying the stub backend's build requirement to the flat
/// index, so the build requirement install stays hermetic.
fn write_stub_dep_wheel(index: &Path) {
    fs::create_dir_all(index).unwrap();
    let file = fs::File::create(index.join("stub_dep-1.0.0-py3-none-any.whl")).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    let mut add = |name: &str, contents: &str| {
        writer.start_file(name, options).unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    };
    add("stub_dep/__init__.py", "");
    add(
        "stub_dep-1.0.0.dist-info/METADATA",
        "Metadata-Version: 2.1\nName: stub-dep\nVersion: 1.0.0\n",
    );
    add(
        "stub_dep-1.0.0.dist-info/WHEEL",
        "Wheel-Version: 1.0\nGenerator: stub\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
    );
    add("stub_dep-1.0.0.dist-info/RECORD", "");
    writer.finish().unwrap();
}

fn read_build_order(work: &Path) -> Vec<serde_json::Value> {
    let path = work.join("build-order.json");
    serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
}

#[test]
fn test_build_tag_zero_without_changelog() {
    // Act
    let tag = build_tag(
        &Settings::default(),
        &PackageSettings::default(),
        &version(VERSION),
    )
    .expect("a package without changelog entries must get tag 0");

    // Assert
    assert_eq!(tag, "0");
}

#[test]
fn test_build_tag_counts_changelog() {
    // Arrange: the fixture package settings hold one changelog entry.
    let package_settings =
        load_package_settings(&build_tags_fixtures().join("packages"), NAME).unwrap();
    assert_eq!(package_settings.changelog[VERSION].len(), 1);
    let settings = Settings::default();

    // Act: one entry yields tag 1.
    let one = build_tag(&settings, &package_settings, &version(VERSION)).unwrap();

    // Assert
    assert_eq!(one, "1");

    // Act: a second entry for the same version yields tag 2.
    let mut two = package_settings;
    two.changelog
        .get_mut(VERSION)
        .unwrap()
        .push("second change".to_owned());
    let two = build_tag(&settings, &two, &version(VERSION)).unwrap();

    // Assert
    assert_eq!(two, "2");
}

#[test]
fn test_build_tag_ignores_local_version_suffix() {
    // Arrange
    let package_settings =
        load_package_settings(&build_tags_fixtures().join("packages"), NAME).unwrap();

    // Act: the local suffix is ignored, so the 1.0.0 entry is counted.
    let tag = build_tag(
        &Settings::default(),
        &package_settings,
        &version("1.0.0+local.1"),
    )
    .unwrap();

    // Assert
    assert_eq!(tag, "1");
}

#[test]
fn test_build_tag_suffix_segments() {
    // Arrange: one valid suffix segment loaded from a settings file.
    let settings = load_settings(&build_tags_fixtures().join("settings_suffix.yaml")).unwrap();
    assert_eq!(settings.wheels.build_tag_suffix, ["el9.6"]);

    // Act
    let tag = build_tag(&settings, &PackageSettings::default(), &version(VERSION)).unwrap();

    // Assert: the segment follows the numeric tag.
    assert_eq!(tag, "0_el9.6");

    // Arrange: two segments join with `_`.
    let settings = Settings {
        wheels: WheelSettings {
            build_tag_suffix: vec!["el9.6".to_owned(), "gcc".to_owned()],
        },
        ..Settings::default()
    };

    // Act
    let tag = build_tag(&settings, &PackageSettings::default(), &version(VERSION)).unwrap();

    // Assert
    assert_eq!(tag, "0_el9.6_gcc");

    // Arrange: an invalid segment.
    let settings = load_settings(&build_tags_fixtures().join("settings_bad_suffix.yaml")).unwrap();

    // Act
    let err = build_tag(&settings, &PackageSettings::default(), &version(VERSION))
        .expect_err("an invalid suffix segment must be rejected");

    // Assert: the error names the offending segment.
    assert!(
        format!("{err:#}").contains("bad-suffix!"),
        "error must name the invalid segment, got: {err:#}"
    );
}

#[tokio::test]
async fn test_build_skips_when_tag_matches() {
    // Arrange: a tag-0 wheel is already in the flat index, and the staged
    // source and venv are removed so a build attempt would fail.
    let fixture = setup("Stub_Pkg");
    let work = fixture.work();
    let cached = b"cached wheel\n";
    fs::write(work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl"), cached).unwrap();
    fs::remove_dir_all(work.join("sources/stub-pkg-1.0.0")).unwrap();
    fs::remove_dir_all(work.join("venvs/stub-pkg-1.0.0")).unwrap();

    // Act
    build(work, &hermetic_settings(), None, false)
        .await
        .expect("a matching cached wheel must skip the build");

    // Assert: the cached wheel is untouched and the package is recorded as
    // reused rather than built.
    assert_eq!(
        fs::read(work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")).unwrap(),
        cached
    );
    let entries = read_build_order(work);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["req"], "stub-pkg==1.0.0");
    assert_eq!(entries[0]["why"], "top-level");
    assert_eq!(entries[0]["reused"], true);
}

#[tokio::test]
async fn test_build_rebuilds_when_tag_differs() {
    // Arrange: a tag-0 wheel is in the flat index, but the package now has a
    // changelog entry, so the expected tag is 1.
    let fixture = setup(NAME);
    let work = fixture.work();
    fs::write(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl"),
        b"stale wheel\n",
    )
    .unwrap();
    let settings_dir = build_tags_fixtures().join("packages");

    // Act
    build(work, &hermetic_settings(), Some(&settings_dir), false)
        .await
        .unwrap();

    // Assert: the rebuilt tag-1 wheel replaced the stale tag-0 wheel.
    assert!(
        work.join("index/stub_pkg-1.0.0-1-py3-none-any.whl")
            .is_file(),
        "the rebuild must publish a tag-1 wheel"
    );
    assert!(
        !work
            .join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .exists(),
        "the stale tag-0 wheel must be replaced"
    );
    let entries = read_build_order(work);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["reused"], false);
}
