//! Tests for Rust build-backend detection, cargo vendoring, and the shrink of
//! vendored crates.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use fromager_core::vendor::{detect_rust_backend, shrink_vendor_dir, vendor_rust};
use tempfile::TempDir;

/// The test fixtures directory.
fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Recursively copy `from` into `to`.
fn copy_dir_all(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir_all(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Copy the fixture package named `name` into a fresh temporary directory.
fn fixture_copy(name: &str) -> (TempDir, PathBuf) {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join(name);
    copy_dir_all(&fixtures().join(name), &source);
    (temp, source)
}

fn pyproject(text: &str) -> toml::Table {
    text.parse().unwrap()
}

#[test]
fn test_detect_rust_backend() {
    // Arrange: a maturin backend, a setuptools-rust build requirement, and a
    // plain Python backend.
    let maturin = pyproject("[build-system]\nrequires = []\nbuild-backend = \"maturin\"\n");
    let setuptools_rust = pyproject(
        "[build-system]\nrequires = [\"setuptools>=64\", \"setuptools-rust>=1.5\"]\nbuild-backend = \"setuptools.build_meta\"\n",
    );
    let python = pyproject(
        "[build-system]\nrequires = [\"setuptools>=64\"]\nbuild-backend = \"setuptools.build_meta\"\n",
    );

    // Act / Assert
    assert!(
        detect_rust_backend(&maturin),
        "a maturin build backend must be detected"
    );
    assert!(
        detect_rust_backend(&setuptools_rust),
        "a setuptools-rust requirement must be detected"
    );
    assert!(
        !detect_rust_backend(&python),
        "a Python-only build backend must not be detected"
    );
}

#[test]
fn test_vendor_no_dep_crate() {
    // Arrange
    let (_temp, source) = fixture_copy("rust-pkg");

    // Act
    let vendored = vendor_rust(&source).unwrap();

    // Assert: cargo ran, the vendor directory exists, and the cargo config
    // redirects crates.io to it.
    assert!(vendored, "the fixture declares the maturin backend");
    assert!(
        source.join("vendor").is_dir(),
        "the vendor directory must exist after vendoring"
    );
    let config_path = source.join(".cargo/config.toml");
    let config: toml::Table = fs::read_to_string(&config_path).unwrap().parse().unwrap();
    assert_eq!(
        config["source"]["crates-io"]["replace-with"].as_str(),
        Some("vendored-sources")
    );
    assert_eq!(
        config["source"]["vendored-sources"]["directory"].as_str(),
        Some("vendor")
    );
}

#[test]
fn test_vendor_src_layout_roots_under_rust() {
    // Arrange: maturin's alternate src layout, with the crate in rust/.
    let (_temp, source) = fixture_copy("rust-src-layout");

    // Act
    let vendored = vendor_rust(&source).unwrap();

    // Assert: the vendor directory and cargo config land beside the manifest,
    // so cargo finds them relative to rust/Cargo.toml.
    assert!(vendored, "the fixture declares the maturin backend");
    assert!(
        source.join("rust/vendor").is_dir(),
        "the vendor directory must land in rust/"
    );
    assert!(
        !source.join("vendor").exists(),
        "the vendor directory must not land at the source root"
    );
    let config_path = source.join("rust/.cargo/config.toml");
    let config: toml::Table = fs::read_to_string(&config_path).unwrap().parse().unwrap();
    assert_eq!(
        config["source"]["vendored-sources"]["directory"].as_str(),
        Some("vendor")
    );
}

#[test]
fn test_shrink_updates_checksums() {
    // Arrange: a vendored crate holding precompiled archives with checksum
    // entries, next to a source file that must survive.
    let temp = TempDir::new().unwrap();
    let vendor = temp.path().join("vendor");
    let crate_dir = vendor.join("fake-crate-0.1.0");
    fs::create_dir_all(crate_dir.join("nested")).unwrap();
    fs::write(crate_dir.join("lib.rs"), "// stub").unwrap();
    fs::write(crate_dir.join("libfake.a"), "archive bytes").unwrap();
    fs::write(crate_dir.join("nested/fake.lib"), "archive bytes").unwrap();
    fs::write(
        crate_dir.join(".cargo-checksum.json"),
        r#"{"files":{"lib.rs":"aaa","libfake.a":"bbb","nested/fake.lib":"ccc"},"package":"ddd"}"#,
    )
    .unwrap();

    // Act
    shrink_vendor_dir(&vendor).unwrap();

    // Assert: the archives are empty placeholders and their checksum entries
    // are gone, while every other file and the package checksum survive.
    assert_eq!(fs::read(crate_dir.join("libfake.a")).unwrap(), b"");
    assert_eq!(fs::read(crate_dir.join("nested/fake.lib")).unwrap(), b"");
    assert_eq!(
        fs::read_to_string(crate_dir.join("lib.rs")).unwrap(),
        "// stub"
    );
    let checksums: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(crate_dir.join(".cargo-checksum.json")).unwrap())
            .unwrap();
    let files = checksums["files"].as_object().unwrap();
    assert!(
        !files.contains_key("libfake.a"),
        "the .a checksum entry must be removed"
    );
    assert!(
        !files.contains_key("nested/fake.lib"),
        "the .lib checksum entry must be removed"
    );
    assert!(
        files.contains_key("lib.rs"),
        "unrelated checksum entries must survive"
    );
    assert_eq!(checksums["package"], "ddd");
}

#[test]
fn test_offline_build_of_vendored_fixture() {
    // Arrange: vendor the fixture package's crates.
    let (_temp, source) = fixture_copy("rust-pkg");
    assert!(vendor_rust(&source).unwrap());

    // Act: build the fixture with networking disabled.
    let output = Command::new("cargo")
        .arg("build")
        .arg("--offline")
        .current_dir(&source)
        .output()
        .expect("cargo must be installed and on PATH");

    // Assert: the offline build succeeds purely from the vendored sources.
    assert!(
        output.status.success(),
        "offline cargo build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
