//! Tests for sdist selection from PEP 691 simple index responses.

use std::fs;
use std::path::Path;

use fromager_core::index::select_sdist;
use fromager_core::requirements::canonicalize;
use pep440_rs::Version;

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pypi")
        .join(name);
    fs::read_to_string(path).unwrap()
}

#[test]
fn test_select_sdist_picks_tar_gz() {
    // Arrange
    let body = fixture("flit_core.json");

    // Act
    let file = select_sdist(&body, &canonicalize("flit_core"), &version("3.9.0")).unwrap();

    // Assert
    assert_eq!(file.filename, "flit_core-3.9.0.tar.gz");
    assert_eq!(
        file.sha256,
        "72ad266176c4a3fcfab5f2930d76896059851240570ce9a98733b658cb786eba"
    );
    assert_eq!(
        file.url,
        "https://files.pythonhosted.org/packages/c4/e6/c1ac50fe3eebb38a155155711e6e864e254ce4b6e17fe2429b4c4d5b9e80/flit_core-3.9.0.tar.gz"
    );
}

#[test]
fn test_select_sdist_exact_version() {
    // Arrange
    let body = fixture("flit_core.json");

    // Act
    let file = select_sdist(&body, &canonicalize("flit_core"), &version("3.9.0")).unwrap();

    // Assert: neither the 3.9.0rc1 nor the 3.19.0 entry may match 3.9.0.
    assert_eq!(file.filename, "flit_core-3.9.0.tar.gz");

    let rc = select_sdist(&body, &canonicalize("flit_core"), &version("3.9.0rc1")).unwrap();
    assert_eq!(rc.filename, "flit_core-3.9.0rc1.tar.gz");

    let many = select_sdist(&body, &canonicalize("flit_core"), &version("3.19.0")).unwrap();
    assert_eq!(many.filename, "flit_core-3.19.0.tar.gz");
}

#[test]
fn test_select_sdist_missing_version_errors() {
    // Arrange
    let body = fixture("flit_core.json");

    // Act
    let err = select_sdist(&body, &canonicalize("flit_core"), &version("9.9.9")).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("flit-core"),
        "error must name the package, got: {message}"
    );
    assert!(
        message.contains("9.9.9"),
        "error must name the version, got: {message}"
    );
}

#[test]
fn test_select_sdist_no_sdist_errors() {
    // Arrange
    let body = fixture("flit_core_wheels_only.json");

    // Act
    let err = select_sdist(&body, &canonicalize("flit_core"), &version("3.9.0")).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("flit-core"),
        "error must name the package, got: {message}"
    );
    assert!(
        message.contains("3.9.0"),
        "error must name the version, got: {message}"
    );
}
