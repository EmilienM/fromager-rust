use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fromager_core::config::{
    IndexConfig, PackageSettings, Settings, load_package_settings, load_settings,
};
use fromager_core::source::{SourceResolver, effective_source};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config")
}

fn fixture(name: &str) -> PathBuf {
    fixture_dir().join(name)
}

#[test]
fn test_settings_defaults() {
    // Arrange
    let empty = fixture("settings_empty.yaml");

    // Act
    let settings = load_settings(&empty).expect("an empty settings file must load");

    // Assert
    assert_eq!(settings, Settings::default());
    assert_eq!(settings.variant, "cpu");
    assert_eq!(settings.python, "3.12");
    assert_eq!(
        settings.indexes,
        vec![IndexConfig {
            name: "pypi".to_owned(),
            url: "https://pypi.org/simple/".to_owned(),
        }]
    );
    assert!(settings.cache_indexes.is_empty());
}

#[test]
fn test_settings_full() {
    // Arrange
    let full = fixture("settings_full.yaml");

    // Act
    let settings = load_settings(&full).expect("a full settings file must load");

    // Assert
    assert_eq!(settings.variant, "cuda");
    assert_eq!(settings.python, "3.13");
    let indexes: Vec<(&str, &str)> = settings
        .indexes
        .iter()
        .map(|index| (index.name.as_str(), index.url.as_str()))
        .collect();
    assert_eq!(
        indexes,
        vec![
            ("pypi", "https://pypi.org/simple/"),
            ("internal", "https://pypi.test/simple/"),
        ]
    );
    let cache_indexes: Vec<(&str, &str)> = settings
        .cache_indexes
        .iter()
        .map(|index| (index.name.as_str(), index.url.as_str()))
        .collect();
    assert_eq!(cache_indexes, vec![("cache", "https://cache.test/simple/")]);
}

#[test]
fn test_settings_fondue_global_file() {
    // Arrange: fondue's global settings file carries an `sbom` section, an
    // `external_commands` section, and a global changelog keyed by variant
    // with a flat entry list.
    let fondue = fixture("settings_fondue.yaml");

    // Act
    let settings = load_settings(&fondue).expect("fondue's global settings must load");

    // Assert: the accepted-but-unconsumed sections parse, the variant keeps
    // its default, and the variant entries are a flat list.
    assert!(settings.sbom.is_some());
    assert!(settings.external_commands.is_some());
    assert_eq!(settings.variant, "cpu");
    assert_eq!(settings.changelog["cpu-ubi9"].len(), 1);
}

#[test]
fn test_settings_unknown_field_rejected() {
    // Arrange
    let unknown = fixture("settings_unknown_field.yaml");

    // Act
    let err = load_settings(&unknown).expect_err("an unknown field must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("indxes"),
        "error must name the unknown field, got: {err:#}"
    );
}

#[test]
fn test_package_settings_default_when_missing() {
    // Arrange
    let missing_dir = Path::new("/nonexistent/fromage-rust/test-dir");

    // Act
    let settings =
        load_package_settings(missing_dir, "missing-package").expect("missing file must default");

    // Assert
    assert_eq!(settings, PackageSettings::default());
    assert!(settings.source.is_none());
    assert_eq!(effective_source(&settings, "cpu").provider(), "pypi-sdist");
    assert!(settings.env.is_empty());
}

#[test]
fn test_package_settings_env_and_source() {
    // Arrange
    let dir = fixture_dir();

    // Act
    let settings = load_package_settings(&dir, "demo").expect("package settings must load");

    // Assert
    assert!(matches!(
        settings.source,
        Some(SourceResolver::PypiSdist { .. })
    ));
    assert_eq!(
        settings.env,
        BTreeMap::from([("FOO".to_owned(), "bar".to_owned())])
    );
}

#[test]
fn test_package_settings_build_options_heavy() {
    // Arrange: one file marks its package heavy, the other leaves the field out.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("heavy.yaml"),
        "build_options:\n  heavy: true\n",
    )
    .unwrap();
    fs::write(dir.path().join("plain.yaml"), "env:\n  FOO: bar\n").unwrap();

    // Act
    let heavy = load_package_settings(dir.path(), "heavy").expect("heavy settings must load");
    let plain = load_package_settings(dir.path(), "plain").expect("plain settings must load");

    // Assert: heavy is opt-in, and the default is an ordinary build.
    assert!(heavy.build_options.heavy);
    assert!(!plain.build_options.heavy);
}

#[test]
fn test_package_settings_unknown_field_rejected() {
    // Arrange
    let dir = fixture_dir();

    // Act
    let err =
        load_package_settings(&dir, "demo_unknown").expect_err("an unknown field must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("environment"),
        "error must name the unknown field, got: {err:#}"
    );
}
