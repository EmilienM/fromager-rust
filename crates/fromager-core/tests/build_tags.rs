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
            target: None,
        }],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    write_source(&work, project_name);
    create_venv(&work);
    write_build_meta(&work);
    write_stub_dep_wheel(&work.join("index"));
    Fixture { _root: root, work }
}

/// Record the build metadata `prepare` would have written, so the build stage
/// can read its build-system requirements.
fn write_build_meta(work: &Path) {
    let directory = work.join("build-meta");
    fs::create_dir_all(&directory).unwrap();
    let metadata = serde_json::json!({
        "name": NAME,
        "version": VERSION,
        "sdist_url": format!("https://files.test/{NAME}-{VERSION}.tar.gz"),
        "sdist_sha256": "0".repeat(64),
        "build_system": {"requires": [], "backend": "stub_backend"},
    });
    fs::write(
        directory.join(format!("{NAME}-{VERSION}.json")),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();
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
fn test_build_tag_counts_variant_changelog_for_active_variant() {
    // Arrange: the global settings seed one cpu entry and two cuda entries.
    let settings = load_settings(&build_tags_fixtures().join("settings_changelog.yaml")).unwrap();
    assert_eq!(settings.variant, "cpu");

    // Act: only the active variant's entries count.
    let cpu = build_tag(&settings, &PackageSettings::default(), &version(VERSION)).unwrap();

    // Assert
    assert_eq!(cpu, "1");

    // Arrange: switching the active variant to cuda counts its two entries.
    let settings = Settings {
        variant: "cuda".to_owned(),
        ..settings
    };

    // Act
    let cuda = build_tag(&settings, &PackageSettings::default(), &version(VERSION)).unwrap();

    // Assert: the cpu entry does not leak into the cuda tag.
    assert_eq!(cuda, "2");
}

#[test]
fn test_build_tag_ignores_variant_changelog_of_other_variants() {
    // Arrange: the settings seed cpu and cuda entries only.
    let settings = load_settings(&build_tags_fixtures().join("settings_changelog.yaml")).unwrap();
    let settings = Settings {
        variant: "rocm".to_owned(),
        ..settings
    };

    // Act
    let tag = build_tag(&settings, &PackageSettings::default(), &version(VERSION)).unwrap();

    // Assert: a variant without entries counts nothing.
    assert_eq!(tag, "0");
}

#[test]
fn test_build_tag_variant_mismatch_counts_nothing() {
    // Arrange: fondue's global settings key their changelog by `cpu-ubi9`,
    // while the configured variant keeps the `cpu` default.
    let settings = load_settings(&fixtures().join("config/settings_fondue.yaml")).unwrap();
    assert_eq!(settings.variant, "cpu");

    // Act
    let tag = build_tag(&settings, &PackageSettings::default(), &version(VERSION)).unwrap();

    // Assert: the configured variant has no entries, so nothing counts.
    assert_eq!(tag, "0");
}

#[test]
fn test_build_tag_counts_fondue_variant_entry_when_active() {
    // Arrange: fondue's global settings file, with the active variant set to
    // one of its keys. cpu-ubi9 carries exactly one entry.
    let settings = load_settings(&fixtures().join("config/settings_fondue.yaml")).unwrap();
    let settings = Settings {
        variant: "cpu-ubi9".to_owned(),
        ..settings
    };

    // Act
    let tag = build_tag(&settings, &PackageSettings::default(), &version(VERSION)).unwrap();

    // Assert: the entry counts for any package version, yielding tag 1.
    assert_eq!(tag, "1");
}

#[test]
fn test_build_tag_adds_variant_and_package_changelog() {
    // Arrange: one cpu-variant entry and one package entry for the version.
    let settings = load_settings(&build_tags_fixtures().join("settings_changelog.yaml")).unwrap();
    let package_settings =
        load_package_settings(&build_tags_fixtures().join("packages"), NAME).unwrap();

    // Act
    let tag = build_tag(&settings, &package_settings, &version(VERSION)).unwrap();

    // Assert: both sources count, yielding tag 2.
    assert_eq!(tag, "2");
}

#[test]
fn test_build_tag_variant_changelog_counts_for_any_version() {
    // Arrange: the cpu variant's global changelog entry is not keyed by version.
    let settings = load_settings(&build_tags_fixtures().join("settings_changelog.yaml")).unwrap();

    // Act: the entry counts for the version, a local-suffix variant, and a
    // version the package never mentions.
    let plain = build_tag(&settings, &PackageSettings::default(), &version(VERSION)).unwrap();
    let local = build_tag(
        &settings,
        &PackageSettings::default(),
        &version("1.0.0+local.1"),
    )
    .unwrap();
    let other = build_tag(&settings, &PackageSettings::default(), &version("2.0.0")).unwrap();

    // Assert: every version gets tag 1.
    assert_eq!(plain, "1");
    assert_eq!(local, "1");
    assert_eq!(other, "1");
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
