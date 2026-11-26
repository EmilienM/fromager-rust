//! Tests for uv.lock parsing, plan.lock I/O, and resolution guards.

use std::fs;
use std::path::{Path, PathBuf};

use fromager_core::config::Settings;
use fromager_core::plan::{
    Plan, PlanMode, PlanPackage, parse_uv_lock, read_plan, resolve, write_plan,
};
use fromager_core::requirements::{load_constraints, parse_pin};
use pep440_rs::Version;

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn uv_lock_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/uvlock/uv.lock")
}

fn constraints_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/constraints")
        .join(name)
}

fn sample_plan() -> Plan {
    Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![PlanPackage {
            name: "flit-core".to_owned(),
            version: version("4.2.0"),
            sdist_url: "https://files.test/flit_core-4.2.0.tar.gz".to_owned(),
            sdist_sha256: "84e4e4d8fdd45ba2613800a3ebc6834de26d47ec9746efc3719f94181137b460"
                .to_owned(),
            requires: vec!["packaging>=20".to_owned()],
        }],
    }
}

#[test]
fn test_parse_uv_lock_fixture() {
    // Arrange
    let text = fs::read_to_string(uv_lock_fixture()).unwrap();

    // Act
    let packages = parse_uv_lock(&text).unwrap();

    // Assert
    let flit = packages
        .iter()
        .find(|package| package.name == "flit-core")
        .expect("flit-core must be in the fixture plan");
    assert_eq!(flit.version, version("4.2.0"));
    assert_eq!(
        flit.sdist_url,
        "https://files.pythonhosted.org/packages/d3/8b/0370578a456986d6995344967a479dd5c9d4e064681550c2a9594bb58b4a/flit_core-4.2.0.tar.gz"
    );
    assert_eq!(
        flit.sdist_sha256,
        "84e4e4d8fdd45ba2613800a3ebc6834de26d47ec9746efc3719f94181137b460"
    );
    assert!(
        flit.requires.is_empty(),
        "flit-core has no runtime dependencies, got {:?}",
        flit.requires
    );
    assert!(
        !packages.iter().any(|package| package.name == "frm-solver"),
        "the virtual solver project must not become a plan package"
    );
}

#[test]
fn test_parse_uv_lock_version_drift() {
    // Arrange: bump only the top-level lock format version.
    let text = fs::read_to_string(uv_lock_fixture()).unwrap();
    let bumped = text.replacen("version = 1", "version = 2", 1);

    // Act
    let err = parse_uv_lock(&bumped).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("version 2"),
        "error must name the found version, got: {message}"
    );
    assert!(
        message.contains("supported version: 1"),
        "error must name the supported version, got: {message}"
    );
}

#[test]
fn test_parse_uv_lock_serializes_dependencies() {
    // Arrange: a hand-written lock with the dependency shapes uv emits.
    let text = r#"
version = 1

[[package]]
name = "alpha"
version = "1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://files.test/alpha-1.0.tar.gz", hash = "sha256:aa" }
dependencies = [
    { name = "Beta_Pkg", version = "2.0", marker = "sys_platform == 'linux'" },
    { name = "gamma", extra = ["fast"] },
    { name = "delta", marker = "sys_platform == 'win32'" },
]
"#;

    // Act
    let packages = parse_uv_lock(text).unwrap();

    // Assert
    assert_eq!(packages.len(), 1);
    assert_eq!(
        packages[0].requires,
        vec![
            "beta-pkg==2.0; sys_platform == 'linux'".to_owned(),
            "gamma[fast]".to_owned(),
            "delta; sys_platform == 'win32'".to_owned(),
        ]
    );
}

#[test]
fn test_parse_uv_lock_pins_bare_dependencies() {
    // Arrange: uv omitted the version of a dependency whose target has a
    // single candidate, as a `uv.lock` dependency entry may do.
    let text = r#"
version = 1

[[package]]
name = "bar"
version = "2.0.0"
source = { registry = "https://pypi.test/simple" }
sdist = { url = "https://files.test/bar-2.0.0.tar.gz", hash = "sha256:aa" }

[[package]]
name = "foo"
version = "1.0.0"
source = { registry = "https://pypi.test/simple" }
sdist = { url = "https://files.test/foo-1.0.0.tar.gz", hash = "sha256:bb" }
dependencies = [
    { name = "bar" },
]
"#;

    // Act
    let packages = parse_uv_lock(text).unwrap();

    // Assert: the bare dependency is pinned to the lock's own version, so it
    // cannot become ambiguous after a multi-pin merge.
    let foo = packages
        .iter()
        .find(|package| package.name == "foo")
        .expect("foo must be in the plan");
    assert_eq!(foo.requires, vec!["bar==2.0.0".to_owned()]);
}

#[test]
fn test_parse_uv_lock_missing_sdist_errors() {
    // Arrange: a registry package that only publishes wheels.
    let text = r#"
version = 1

[[package]]
name = "wheel-only"
version = "1.0"
source = { registry = "https://pypi.org/simple" }
wheels = [
    { url = "https://files.test/wheel_only-1.0-py3-none-any.whl", hash = "sha256:bb" },
]
"#;

    // Act
    let err = parse_uv_lock(text).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("wheel-only"),
        "error must name the package, got: {message}"
    );
}

#[test]
fn test_plan_roundtrip() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plan.lock");
    let plan = sample_plan();

    // Act
    write_plan(&plan, &path).unwrap();
    let read = read_plan(&path).unwrap();

    // Assert
    assert_eq!(read, plan);
}

#[tokio::test]
async fn test_resolve_rejects_pin_violating_constraints() {
    // Arrange
    let constraints = load_constraints(&[constraints_fixture("flit-core.txt")]).unwrap();
    let pins = vec![parse_pin("flit_core==3.12.0").unwrap()];
    let work = tempfile::tempdir().unwrap();

    // Act
    let err = resolve(&pins, &constraints, &Settings::default(), work.path())
        .await
        .unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("flit-core"),
        "error must name the package, got: {message}"
    );
    assert!(
        message.contains("3.12.0"),
        "error must name the version, got: {message}"
    );
    assert!(
        !work.path().join("uv-src").exists(),
        "pins must be validated against constraints before uv runs"
    );
}
