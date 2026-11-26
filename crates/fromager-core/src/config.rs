//! Loading of global and per-package build settings.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use pep440_rs::Version;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::source::SourceResolver;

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
#[derive(Debug, Clone, PartialEq, Deserialize)]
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
    /// Changelog entries keyed by build variant.
    ///
    /// Each entry counts toward every package's build tag for that variant,
    /// regardless of the package version, in addition to that package's own
    /// per-version changelog. This matches fromager's global changelog format.
    pub changelog: BTreeMap<String, Vec<String>>,
    /// SBOM settings accepted for fondue compatibility; consumed in M3.
    ///
    /// Fondue's global settings file carries an `sbom` section. Fromager-rust
    /// does not generate SBOMs yet, so the value is parsed as YAML and kept
    /// unread.
    pub sbom: Option<serde_yaml_ng::Value>,
    /// Subprocess environment filtering accepted for fondue compatibility;
    /// consumed in M3.
    pub external_commands: Option<serde_yaml_ng::Value>,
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
            changelog: BTreeMap::new(),
            sbom: None,
            external_commands: None,
        }
    }
}

/// Per-variant overrides for a package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VariantSettings {
    /// Source resolver override for this variant.
    ///
    /// It wins over the package-level `source:`, matching fromager's
    /// precedence. Legacy variant fields (`env`, `pre_built`, and so on) land
    /// with the legacy settings surface.
    pub source: Option<SourceResolver>,
}

/// Per-package build options.
///
/// Named `PackageBuildOptions` in the settings model because
/// [`crate::build::BuildOptions`] already describes the run-wide scheduler
/// options. This type only carries what one package's settings file can say
/// about how its build is scheduled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackageBuildOptions {
    /// Whether the package is a heavy build.
    ///
    /// At most one heavy build runs at a time. Ordinary builds keep running
    /// next to it, so a heavy package never blocks the other lane and a
    /// waiting heavy package never blocks ordinary dispatch. Off by default.
    pub heavy: bool,
}

/// Per-package settings loaded from `<canonical_name>.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackageSettings {
    /// Package-level source resolver.
    ///
    /// `None` keeps the default `pypi-sdist` behavior. The resolved profile is
    /// invalid when it names a provider without its required fields; see
    /// [`PackageSettings::validate`].
    pub source: Option<SourceResolver>,
    /// Per-variant overrides, keyed by variant name.
    pub variants: BTreeMap<String, VariantSettings>,
    /// Scheduling options for the package's build.
    pub build_options: PackageBuildOptions,
    /// Extra environment variables set when building the package.
    pub env: BTreeMap<String, String>,
    /// PEP 517 config settings forwarded to the build hooks as
    /// `config_settings`.
    ///
    /// Empty by default. `build_sdist` and `build_wheel` receive one
    /// `--config-setting KEY=VALUE` per entry; maturin reads
    /// `maturin.build-args`, for example.
    pub config_settings: BTreeMap<String, String>,
    /// Changelog entries keyed by the public version string.
    ///
    /// Each entry bumps the package's build tag; the key ignores a local
    /// version suffix, so `1.0.0` covers `1.0.0+local.1`.
    pub changelog: BTreeMap<String, Vec<String>>,
}

impl PackageSettings {
    /// Validate the source profiles the settings configure.
    ///
    /// Profile validation runs after deserialization because the checks span
    /// fields whose required-ness depends on the provider. Cross-field
    /// exclusivity between `source:` and the legacy source settings lands with
    /// those settings.
    pub fn validate(&self) -> Result<()> {
        if let Some(source) = &self.source {
            source
                .validate()
                .context("validating the package-level source")?;
        }
        for (name, variant) in &self.variants {
            if let Some(source) = &variant.source {
                source
                    .validate()
                    .with_context(|| format!("validating the source of variant `{name}`"))?;
            }
        }
        Ok(())
    }
}

/// Compute the build tag for `version`.
///
/// The numeric part is the number of entry strings in the active variant's
/// global changelog, which count for every package version, plus the number of
/// package changelog entries recorded for the public version. A version with no
/// entries in either place gets `0`, and a configured variant without a global
/// changelog entry gets `0`. A local version suffix is ignored: `1.0.0+local.1`
/// counts the package entries for `1.0.0`.
///
/// Each configured suffix segment must match `^[a-zA-Z0-9.]+$`; the validated
/// segments are joined with `_` and appended to the number, yielding a tag such
/// as `2_el9.6`. An invalid segment is an error naming that segment.
pub fn build_tag(
    settings: &Settings,
    package_settings: &PackageSettings,
    version: &Version,
) -> Result<String> {
    let public = version.clone().without_local().to_string();
    let variant_changes = settings
        .changelog
        .get(&settings.variant)
        .map_or(0, Vec::len);
    let package_changes = package_settings.changelog.get(&public).map_or(0, Vec::len);
    let mut tag = (variant_changes + package_changes).to_string();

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
    let settings: PackageSettings = load_yaml_or_default(&path)?;
    settings
        .validate()
        .with_context(|| format!("parsing settings file {}", path.display()))?;
    Ok(settings)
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

/// Payload of the `fromager-build-settings` metadata file when nothing is set.
const EMPTY_SETTINGS: &str = "{}";

/// Serialize the explicitly-set fields of `<dir>/<canonical_name>.yaml` as a
/// TOML document for the `fromager-build-settings` wheel metadata file.
///
/// This mirrors fromager's
/// `PackageSettings.serialize(mode="json", exclude_unset=True,
/// exclude={"name", "has_config"})`: only fields present in the settings file
/// appear, with JSON-typed values, so a field explicitly set to its default is
/// still emitted. A package without a settings file serializes to `{}`.
///
/// The raw YAML is read as JSON so the keys the file carries survive; the
/// typed [`PackageSettings`] load in [`load_package_settings`] is the path that
/// validates the file's shape.
pub fn serialize_package_settings(
    settings_dir: Option<&Path>,
    canonical_name: &str,
) -> Result<String> {
    let Some(dir) = settings_dir else {
        return Ok(EMPTY_SETTINGS.to_owned());
    };
    let path = dir.join(format!("{canonical_name}.yaml"));
    if !path.exists() {
        return Ok(EMPTY_SETTINGS.to_owned());
    }
    let contents = fs::read_to_string(&path)
        .with_context(|| format!("reading settings file {}", path.display()))?;
    if contents.trim().is_empty() {
        return Ok(EMPTY_SETTINGS.to_owned());
    }
    let value: serde_json::Value = serde_yaml_ng::from_str(&contents)
        .with_context(|| format!("parsing settings file {}", path.display()))?;
    settings_json_to_toml(&value)
}

/// Convert the JSON-typed settings object to TOML, dropping the excluded
/// `name` field.
///
/// The settings schema holds only scalars, arrays, and tables, which TOML
/// represents directly. A JSON `null` has no TOML equivalent and is an error.
fn settings_json_to_toml(value: &serde_json::Value) -> Result<String> {
    let serde_json::Value::Object(fields) = value else {
        bail!("package settings must be a mapping");
    };
    let mut fields = fields.clone();
    fields.remove("name");
    if fields.is_empty() {
        return Ok(EMPTY_SETTINGS.to_owned());
    }
    toml::to_string(&serde_json::Value::Object(fields))
        .context("serializing package settings as TOML")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_serialize_package_settings_keeps_dotted_keys_and_explicit_defaults() {
        // Arrange: a file setting the default source provider and a changelog
        // key containing dots, which TOML must quote.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("demo.yaml"),
            "source:\n  provider: pypi-sdist\nchangelog:\n  \"1.0.0\":\n    - fixed\n",
        )
        .unwrap();

        // Act
        let contents = serialize_package_settings(Some(dir.path()), "demo").unwrap();

        // Assert: the explicit default survives and the dotted key round-trips.
        let value: toml::Value = toml::from_str(&contents).unwrap();
        assert_eq!(value["source"]["provider"].as_str(), Some("pypi-sdist"));
        assert_eq!(value["changelog"]["1.0.0"][0].as_str(), Some("fixed"));
        assert!(value.get("name").is_none());
    }
}
