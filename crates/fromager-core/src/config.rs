//! Loading of global and per-package build settings.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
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
