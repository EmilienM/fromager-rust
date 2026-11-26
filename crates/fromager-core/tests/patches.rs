//! Tests for applying per-package patches during prepare.

use std::fs;
use std::path::{Path, PathBuf};

use fromager_core::prepare::apply_patches;
use pep440_rs::Version;
use tempfile::TempDir;

/// The fixture tree holding a sample source tree and patch layouts.
fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/patches")
}

/// Copy the fixture source tree into a fresh temporary directory, returning
/// the temp guard and the source root.
fn source_copy() -> (TempDir, PathBuf) {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::copy(
        fixtures().join("source/hello.txt"),
        source.join("hello.txt"),
    )
    .unwrap();
    (temp, source)
}

fn hello(source: &Path) -> String {
    fs::read_to_string(source.join("hello.txt")).unwrap()
}

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

#[test]
fn test_patch_applied() {
    // Arrange
    let (_temp, source) = source_copy();
    let patches = fixtures();

    // Act
    apply_patches(
        Some(patches.as_path()),
        &source,
        "stub-pkg",
        &version("1.0.0"),
    )
    .unwrap();

    // Assert: both name-scoped patches and the version-scoped patch applied,
    // each in sorted file-name order and name-scoped before version-scoped
    // (every patch expects the previous patch's result).
    assert_eq!(hello(&source), "line one\nversion-scoped\nline three\n");
}

#[test]
fn test_patch_wrong_version_not_applied() {
    // Arrange
    let (_temp, source) = source_copy();
    let patches = fixtures().join("wrong-version");

    // Act
    apply_patches(
        Some(patches.as_path()),
        &source,
        "stub-pkg",
        &version("1.0.0"),
    )
    .unwrap();

    // Assert: the patch for 9.9.9 never applies to 1.0.0.
    assert_eq!(hello(&source), "line one\noriginal\nline three\n");
}

#[test]
fn test_patch_failure_errors() {
    // Arrange
    let (_temp, source) = source_copy();
    let patches = fixtures().join("failing");

    // Act
    let error = apply_patches(
        Some(patches.as_path()),
        &source,
        "stub-pkg",
        &version("1.0.0"),
    )
    .unwrap_err();

    // Assert: the error names both the patch file and the package, and keeps
    // patch's hunk failure text, which it reports on stdout.
    let message = error.to_string();
    assert!(
        message.contains("10-broken.patch"),
        "error must name the patch file, got: {message}"
    );
    assert!(
        message.contains("stub-pkg"),
        "error must name the package, got: {message}"
    );
    assert!(
        message.contains("hunk FAILED"),
        "error must keep patch's hunk failure text, got: {message}"
    );
}

#[test]
fn test_no_patches_dir_noop() {
    // Arrange
    let (_temp, source) = source_copy();

    // Act
    apply_patches(None, &source, "stub-pkg", &version("1.0.0")).unwrap();

    // Assert
    assert_eq!(hello(&source), "line one\noriginal\nline three\n");
}
