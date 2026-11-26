//! Tests for pin parsing, name canonicalization, and constraint files.

use std::path::PathBuf;

use fromager_core::requirements::{canonicalize, load_constraints, parse_pin};
use pep440_rs::Version;

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/constraints")
        .join(name)
}

#[test]
fn test_canonicalize() {
    assert_eq!(canonicalize("Flit_Core"), "flit-core");
    assert_eq!(canonicalize("flit.core"), "flit-core");
}

#[test]
fn test_parse_pin() {
    let pin = parse_pin("flit_core==3.12.0").unwrap();
    assert_eq!(pin.name, "flit-core");
    assert_eq!(pin.version, version("3.12.0"));
}

#[test]
fn test_parse_pin_rejects_ranges() {
    assert!(parse_pin("flit_core>=3").is_err());
}

#[test]
fn test_parse_pin_rejects_markers() {
    // pep508_rs accepts this input and folds the tautological marker into `TRUE`.
    assert!(
        "flit_core==3.12.0; \"a\" == \"a\""
            .parse::<pep508_rs::Requirement>()
            .is_ok()
    );
    assert!(parse_pin("flit_core==3.12.0; \"a\" == \"a\"").is_err());
}

#[test]
fn test_constraints_rejects_markers() {
    assert!(load_constraints(&[fixture("marker.txt")]).is_err());
}

#[test]
fn test_constraints_allows() {
    let constraints = load_constraints(&[fixture("flit-core.txt")]).unwrap();
    assert!(constraints.allows("flit-core", &version("3.11")));
    assert!(!constraints.allows("flit-core", &version("3.12")));
}

#[test]
fn test_constraints_accumulate() {
    let constraints = load_constraints(&[fixture("accumulate.txt")]).unwrap();
    // Both entries apply, so the version must satisfy `>=3.11` and `<3.12`.
    assert!(!constraints.allows("demo", &version("3.10")));
    assert!(constraints.allows("demo", &version("3.11")));
    assert!(!constraints.allows("demo", &version("3.12")));
}

#[test]
fn test_constraints_empty_allows_all() {
    let no_files = load_constraints(&[]).unwrap();
    assert!(no_files.allows("anything", &version("1.0")));

    let empty_file = load_constraints(&[fixture("empty.txt")]).unwrap();
    assert!(empty_file.allows("anything", &version("1.0")));
}
