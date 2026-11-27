//! Hermetic tests for `fromager settings migrate`.
//!
//! Every test runs the binary against a temporary settings tree, so no network
//! is used and the real corpus is never touched.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

/// A cupy-style settings file with both legacy source settings.
const CUPY: &str = "\
changelog:
  \"14.1.1\":
    - built from source
download_source:
  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/cupy/cupy/-/archive/v${version}/cupy-v${version}.tar.gz
  destination_filename: cupy_cuda12x-${version}.tar.gz
resolver_dist:
  include_sdists: false
  include_wheels: true
";

/// Write `contents` under `dir/name`, creating parent directories.
fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, contents).unwrap();
    path
}

/// Run the binary with `args` from `cwd`.
fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fromager"))
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("running the fromager binary")
}

/// A settings tree with one convertible package and a plugins directory.
fn setup() -> (TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let settings = root.path().join("overrides/settings");
    let plugins = root.path().join("package_plugins");
    fs::create_dir_all(&settings).unwrap();
    fs::create_dir_all(&plugins).unwrap();
    let path = write(&settings, "cupy_cuda12x.yaml", CUPY);
    (root, settings, path)
}

#[test]
fn test_dry_run_is_the_default_and_writes_nothing() {
    // Arrange
    let (_root, settings, path) = setup();

    // Act
    let output = run(
        &settings,
        &["settings", "migrate", settings.to_str().unwrap()],
    );

    // Assert
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("settings migration (dry run)"),
        "got: {stdout}"
    );
    assert!(stdout.contains("converted: 1"), "got: {stdout}");
    assert!(stdout.contains("cupy_cuda12x"), "got: {stdout}");
    assert_eq!(fs::read_to_string(&path).unwrap(), CUPY);
}

#[test]
fn test_dry_run_reports_dropped_destination_filenames() {
    // Arrange: the cupy fixture renames its archive.
    let (_root, settings, _path) = setup();

    // Act
    let output = run(
        &settings,
        &["settings", "migrate", settings.to_str().unwrap()],
    );

    // Assert: the report names the package and the dropped template.
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("dropped destination filenames"),
        "got: {stdout}"
    );
    assert!(stdout.contains("cupy_cuda12x"), "got: {stdout}");
    assert!(
        stdout.contains("cupy_cuda12x-${version}.tar.gz"),
        "got: {stdout}"
    );
}

#[test]
fn test_no_dropped_heading_without_a_destination_filename() {
    // Arrange: a download source that does not rename its archive.
    let root = tempfile::tempdir().unwrap();
    let settings = root.path().join("overrides/settings");
    fs::create_dir_all(&settings).unwrap();
    fs::create_dir_all(root.path().join("package_plugins")).unwrap();
    write(
        &settings,
        "url_only.yaml",
        "download_source:\n  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/x/y/-/archive/v${version}/y-v${version}.tar.gz\n",
    );

    // Act
    let output = run(
        &settings,
        &["settings", "migrate", settings.to_str().unwrap()],
    );

    // Assert: the heading only appears when a template is dropped.
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("dropped destination filenames"),
        "got: {stdout}"
    );
}

#[test]
fn test_missing_plugins_directory_warns() {
    // Arrange: a tree without the fondue package_plugins directory.
    let root = tempfile::tempdir().unwrap();
    let settings = root.path().join("overrides/settings");
    fs::create_dir_all(&settings).unwrap();
    write(&settings, "cupy_cuda12x.yaml", CUPY);

    // Act
    let output = run(
        &settings,
        &["settings", "migrate", settings.to_str().unwrap()],
    );

    // Assert: the run succeeds but warns that hook detection is off.
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("package plugins directory"),
        "got: {stderr}"
    );
}

#[test]
fn test_write_converts_and_a_second_run_is_a_no_op() {
    // Arrange
    let (root, settings, path) = setup();
    let plugins = root.path().join("package_plugins");

    // Act: the first write converts the file.
    let output = run(
        &settings,
        &[
            "settings",
            "migrate",
            "--write",
            "--plugins-dir",
            plugins.to_str().unwrap(),
            settings.to_str().unwrap(),
        ],
    );

    // Assert
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let converted = fs::read_to_string(&path).unwrap();
    assert!(
        converted.contains("provider: gitlab-tag-download"),
        "got: {converted}"
    );
    assert!(!converted.contains("download_source"), "got: {converted}");

    // Act: the second write changes nothing.
    let output = run(
        &settings,
        &[
            "settings",
            "migrate",
            "--write",
            "--plugins-dir",
            plugins.to_str().unwrap(),
            settings.to_str().unwrap(),
        ],
    );

    // Assert
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("converted: 0"), "got: {stdout}");
    assert_eq!(fs::read_to_string(&path).unwrap(), converted);
}

#[test]
fn test_partial_conversion_fails_and_names_both_packages() {
    // Arrange: a convertible file and a hooked file that would convert only
    // partially.
    let (root, settings, convertible) = setup();
    let plugins = root.path().join("package_plugins");
    write(
        &plugins,
        "hook_retained.py",
        "def resolve_source(ctx, req):\n    pass\n",
    );
    let hooked = write(
        &settings,
        "hook_retained.yaml",
        "download_source:\n  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/x/y/-/archive/v${version}/y-v${version}.tar.gz\nvariants:\n  cpu:\n    pre_built: true\n",
    );

    // Act
    let output = run(
        &settings,
        &[
            "settings",
            "migrate",
            "--write",
            "--plugins-dir",
            plugins.to_str().unwrap(),
            settings.to_str().unwrap(),
        ],
    );

    // Assert: the run fails, names both packages, and writes nothing.
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("hook_retained"), "got: {stderr}");
    assert!(stderr.contains("convertible"), "got: {stderr}");
    assert_eq!(fs::read_to_string(&convertible).unwrap(), CUPY);
    assert!(
        fs::read_to_string(&hooked)
            .unwrap()
            .contains("download_source:")
    );
}

#[test]
fn test_dry_run_and_write_conflict() {
    // Arrange
    let (_root, settings, _path) = setup();

    // Act
    let output = run(
        &settings,
        &[
            "settings",
            "migrate",
            "--dry-run",
            "--write",
            settings.to_str().unwrap(),
        ],
    );

    // Assert: clap rejects the mutually exclusive flags with a usage error.
    assert_eq!(output.status.code(), Some(2));
}
