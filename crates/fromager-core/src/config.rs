//! Loading of global and per-package build settings.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use pep440_rs::Version;
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// A package index: a short name and the URL of its simple API.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexConfig {
    /// Short name used to refer to the index.
    pub name: String,
    /// Base URL of the index's simple API.
    pub url: String,
}

/// Wheel build settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WheelSettings {
    /// Segments appended to the changelog-derived build tag.
    pub build_tag_suffix: Vec<String>,
}

/// Global build settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Build variant, such as `cpu` or `cuda`.
    pub variant: String,
    /// Python version to build for, such as `3.12`.
    pub python: String,
    /// Indexes consulted when resolving packages.
    pub indexes: Vec<IndexConfig>,
    /// Ordered indexes consulted before upstream, serving cached wheels.
    pub cache_indexes: Vec<IndexConfig>,
    /// Wheel build settings.
    pub wheels: WheelSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            variant: "cpu".to_owned(),
            python: "3.12".to_owned(),
            indexes: vec![IndexConfig {
                name: "pypi".to_owned(),
                url: "https://pypi.org/simple/".to_owned(),
            }],
            cache_indexes: Vec::new(),
            wheels: WheelSettings::default(),
        }
    }
}

/// Where a package's source distribution comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceProvider {
    /// Build from the source distribution published on PyPI.
    #[default]
    PypiSdist,
}

/// Source configuration for a package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceConfig {
    /// Provider used to obtain the source distribution.
    pub provider: SourceProvider,
}

/// Per-package settings loaded from `<canonical_name>.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackageSettings {
    /// Source configuration for the package.
    pub source: SourceConfig,
    /// Extra environment variables set when building the package.
    pub env: BTreeMap<String, String>,
    /// Changelog entries keyed by the public version string.
    ///
    /// Each entry bumps the package's build tag; the key ignores a local
    /// version suffix, so `1.0.0` covers `1.0.0+local.1`.
    pub changelog: BTreeMap<String, Vec<String>>,
}

/// Compute the build tag for `version`.
///
/// The numeric part is the number of changelog entries recorded for the public
/// version, so a package without entries gets `0`. A local version suffix is
/// ignored: `1.0.0+local.1` counts the entries for `1.0.0`.
///
/// Each configured suffix segment must match `^[a-zA-Z0-9.]+$`; the validated
/// segments are joined with `_` and appended to the number, yielding a tag such
/// as `2_el9.6`. An invalid segment is an error naming that segment.
///
/// Fromager also counts the variant changelog held by the global settings; the
/// M1 settings schema carries only the per-package changelog.
pub fn build_tag(
    settings: &Settings,
    package_settings: &PackageSettings,
    version: &Version,
) -> Result<String> {
    let public = version.clone().without_local().to_string();
    let changes = package_settings.changelog.get(&public).map_or(0, Vec::len);
    let mut tag = changes.to_string();

    let segments = &settings.wheels.build_tag_suffix;
    if !segments.is_empty() {
        for segment in segments {
            if !is_valid_build_tag_segment(segment) {
                bail!(
                    "invalid build tag suffix segment `{segment}`: each segment must match [a-zA-Z0-9.]"
                );
            }
        }
        tag.push('_');
        tag.push_str(&segments.join("_"));
    }
    Ok(tag)
}

/// Whether a build tag suffix segment matches `^[a-zA-Z0-9.]+$`.
fn is_valid_build_tag_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '.')
}

/// Load global settings from `path`.
///
/// An empty file yields the defaults.
pub fn load_settings(path: &Path) -> Result<Settings> {
    load_yaml_or_default(path)
}

/// Load per-package settings from `<dir>/<canonical_name>.yaml`.
///
/// Returns the defaults when the file does not exist, since a package
/// without customization is the normal case.
pub fn load_package_settings(dir: &Path, canonical_name: &str) -> Result<PackageSettings> {
    let path = dir.join(format!("{canonical_name}.yaml"));
    if !path.exists() {
        return Ok(PackageSettings::default());
    }
    load_yaml_or_default(&path)
}

/// Read `path` as YAML, falling back to `T::default()` for an empty file.
fn load_yaml_or_default<T>(path: &Path) -> Result<T>
where
    T: DeserializeOwned + Default,
{
    let contents = fs::read_to_string(path)
        .with_context(|| format!("reading settings file {}", path.display()))?;
    if contents.trim().is_empty() {
        return Ok(T::default());
    }
    serde_yaml_ng::from_str(&contents)
        .with_context(|| format!("parsing settings file {}", path.display()))
}
