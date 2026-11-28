//! Loading of global and per-package build settings.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use serde::Deserialize;
use serde::Deserializer;
use serde::de::{DeserializeOwned, Error as DeError};

use crate::patchops::{PatchOp, ProjectOverride};
use crate::pytarget::PyTarget;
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
    ///
    /// This is the legacy single-target knob. When [`Settings::targets`] is
    /// declared, the targets are authoritative and this value is left as it
    /// was loaded; when only `python` is declared, it derives the default
    /// target (`3.12` becomes `cp312`).
    pub python: String,
    /// Python targets to build for, primary first.
    ///
    /// Each entry is a CPython tag such as `cp312` or `cp314t`, optionally
    /// followed by `:required` or `:optional`. The first target is primary and
    /// always required; later targets default to optional. An absent list is
    /// derived from [`Settings::python`], so a legacy settings file keeps
    /// building a single target.
    pub targets: Vec<String>,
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
    /// SBOM generation settings.
    ///
    /// Fondue's global settings file carries an `sbom` section. When present,
    /// the build stage writes `.dist-info/sboms/<sbom.filename>` (default
    /// `fromager.spdx.json`); when absent, no SBOM is generated.
    pub sbom: Option<crate::sbom::SbomSettings>,
    /// Subprocess environment filtering accepted for fondue compatibility;
    /// consumed in M3.
    pub external_commands: Option<serde_yaml_ng::Value>,
    /// Global release-age cooldown in days; `0` disables it.
    ///
    /// This is the `--min-release-age` CLI flag, not a settings-file field, so
    /// it is skipped when a settings file is deserialized and set after
    /// loading. It lives here so every stage receives it with the rest of the
    /// run configuration.
    #[serde(skip)]
    pub min_release_age: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            variant: "cpu".to_owned(),
            python: "3.12".to_owned(),
            targets: vec!["cp312".to_owned()],
            indexes: vec![IndexConfig {
                name: "pypi".to_owned(),
                url: "https://pypi.org/simple/".to_owned(),
            }],
            cache_indexes: Vec::new(),
            wheels: WheelSettings::default(),
            changelog: BTreeMap::new(),
            sbom: None,
            external_commands: None,
            min_release_age: 0,
        }
    }
}

/// Per-variant overrides for a package.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VariantSettings {
    /// Free-form metadata accepted for corpus compatibility.
    ///
    /// fromager stores it but never consumes it, so it is kept untyped and
    /// ignored; [`PackageSettings::unused_settings_warnings`] reports it once.
    pub annotations: Option<serde_yaml_ng::Value>,
    /// Source resolver override for this variant.
    ///
    /// It wins over the package-level `source:`, matching fromager's
    /// precedence. It is mutually exclusive with the legacy variant settings
    /// [`VariantSettings::pre_built`] and [`VariantSettings::wheel_server_url`];
    /// see [`PackageSettings::validate`].
    pub source: Option<SourceResolver>,
    /// Extra environment variables for this variant.
    ///
    /// They are layered over the package-level [`PackageSettings::env`], so a
    /// variant value wins when both set the same variable.
    #[serde(default, deserialize_with = "deserialize_env")]
    pub env: BTreeMap<String, String>,
    /// Legacy switch selecting a prebuilt wheel from an index.
    ///
    /// `None` is the default and behaves like `false`. The option keeps the
    /// difference between an absent field and an explicit `false`, which the
    /// exclusivity check needs: a settings file that writes `pre_built: false`
    /// next to `source:` is still a conflict, as in fromager.
    pub pre_built: Option<bool>,
    /// Legacy alternative index serving the prebuilt wheel.
    ///
    /// Setting it alone also selects prebuilt resolution, matching fromager.
    pub wheel_server_url: Option<String>,
}

impl VariantSettings {
    /// The legacy variant settings explicitly present in the file.
    fn legacy_source_fields(&self) -> Vec<&'static str> {
        let mut fields = Vec::new();
        if self.pre_built.is_some() {
            fields.push("pre_built");
        }
        if self.wheel_server_url.is_some() {
            fields.push("wheel_server_url");
        }
        fields
    }
}

/// Legacy `download_source` settings: download a resolved version from a URL
/// template instead of the index sdist.
///
/// The template placeholders `${version}` and `{version}` are both understood.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DownloadSource {
    /// Download URL template.
    pub url: Option<String>,
    /// File name template overriding the default `{name}-{version}{ext}`.
    ///
    /// It must be a plain file name: a path separator would let a settings
    /// file write outside the sdists directory.
    pub destination_filename: Option<String>,
}

impl DownloadSource {
    /// Validate the fields a download path uses.
    ///
    /// The URL must carry the version placeholder the legacy-to-provider
    /// mapping relies on, so every resolved version downloads a distinct
    /// artifact instead of silently reusing one URL.
    fn validate(&self) -> Result<()> {
        if let Some(url) = &self.url {
            ensure!(
                url.contains("{version}"),
                "download_source.url `{url}` must contain the `${{version}}` or `{{version}}` placeholder"
            );
        }
        if let Some(filename) = &self.destination_filename {
            ensure!(
                is_plain_file_name(filename),
                "destination_filename `{filename}` must be a plain file name without a path"
            );
        }
        Ok(())
    }
}

/// Legacy `resolver_dist` settings controlling which index versions resolve
/// from.
///
/// The inclusion and platform flags decide which index files are candidates
/// when plan-time provider resolution selects a version; `uv`-resolved
/// versions (the default `pypi-sdist` and `pypi-prebuilt`) are not filtered by
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResolverDist {
    /// Index whose simple API resolves the version; `None` means PyPI.
    pub sdist_server_url: Option<String>,
    /// Whether source distributions are candidates. Defaults to true.
    pub include_sdists: bool,
    /// Whether wheels are candidates. Defaults to false.
    pub include_wheels: bool,
    /// Whether wheels from another platform are candidates.
    pub ignore_platform: bool,
    /// Per-package release-age override in days.
    pub min_release_age: Option<u32>,
}

impl Default for ResolverDist {
    fn default() -> Self {
        Self {
            sdist_server_url: None,
            include_sdists: true,
            include_wheels: false,
            ignore_platform: false,
            min_release_age: None,
        }
    }
}

impl ResolverDist {
    /// Validate the cross-field rules fromager enforces.
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.ignore_platform || self.include_wheels,
            "resolver_dist.ignore_platform has no effect without include_wheels"
        );
        Ok(())
    }
}

/// Whether `name` is a single, ordinary path component.
///
/// A destination filename derived from a template must stay a file name: an
/// absolute path, a `..` component, or a directory separator would let the
/// download escape the sdists directory.
pub(crate) fn is_plain_file_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    !name.is_empty()
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
}

/// Deserialize an `env:` mapping, coercing scalar values to strings.
///
/// fromager accepts a YAML boolean or number as an environment variable value
/// and stringifies it at load time (`true` becomes `1`, `false` becomes `0`).
/// The corpus relies on that, so the typed model accepts the same shapes;
/// a non-scalar value is still an error.
fn deserialize_env<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = BTreeMap::<String, serde_yaml_ng::Value>::deserialize(deserializer)?;
    values
        .into_iter()
        .map(|(key, value)| Ok((key, env_value(value).map_err(DeError::custom)?)))
        .collect()
}

/// Stringify one `env:` value the way fromager does.
fn env_value(value: serde_yaml_ng::Value) -> std::result::Result<String, String> {
    match value {
        serde_yaml_ng::Value::String(text) => Ok(text),
        serde_yaml_ng::Value::Bool(flag) => Ok(if flag { "1" } else { "0" }.to_owned()),
        serde_yaml_ng::Value::Number(number) => Ok(number.to_string()),
        other => Err(format!(
            "environment variable values must be scalars, found {other:?}"
        )),
    }
}

/// Validate the legacy `build_dir` setting.
///
/// The directory must be relative and stay inside the unpacked source tree: an
/// absolute path or a `..` component would let a settings file run the build
/// backend outside its source. `build_dir` may name nested subdirectories.
fn validate_build_dir(build_dir: &str) -> Result<()> {
    ensure!(!build_dir.is_empty(), "`build_dir` must not be empty");
    let path = Path::new(build_dir);
    ensure!(
        !path.is_absolute(),
        "`build_dir` `{build_dir}` must be relative to the unpacked source tree"
    );
    ensure!(
        path.components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir)),
        "`build_dir` `{build_dir}` must not escape the unpacked source tree with `..`"
    );
    Ok(())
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
    /// Legacy switch asking for a build exclusive of every other package.
    ///
    /// The scheduler approximates it with the heavy lane: at most one such
    /// build runs at a time, but ordinary builds may still run alongside. The
    /// approximation is reported by
    /// [`PackageSettings::unused_settings_warnings`].
    pub exclusive_build: bool,
    /// Legacy build-ext parallel switch accepted for corpus compatibility.
    ///
    /// fromager deprecated and ignores it; the value is kept untyped so a
    /// corpus file still loads.
    pub build_ext_parallel: Option<serde_yaml_ng::Value>,
    /// Legacy per-job core count accepted for corpus compatibility.
    ///
    /// The Rust scheduler sizes concurrency differently and never consumes it;
    /// the value is kept untyped and ignored. The build environment's
    /// parallel-job defaults assume one core per job, so set `env` entries
    /// (`MAKEFLAGS`, `CMAKE_BUILD_PARALLEL_LEVEL`, `MAX_JOBS`) to throttle a
    /// package instead.
    pub cpu_cores_per_job: Option<serde_yaml_ng::Value>,
    /// Legacy per-job memory budget accepted for corpus compatibility.
    ///
    /// The Rust scheduler sizes concurrency differently and never consumes it;
    /// the value is kept untyped and ignored. The build environment's
    /// parallel-job defaults assume one GiB of memory per job, so set `env`
    /// entries (`MAKEFLAGS`, `CMAKE_BUILD_PARALLEL_LEVEL`, `MAX_JOBS`) to
    /// throttle a package instead.
    pub memory_per_job_gb: Option<serde_yaml_ng::Value>,
}

/// Per-package settings loaded from `<canonical_name>.yaml`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackageSettings {
    /// Free-form metadata accepted for corpus compatibility.
    ///
    /// fromager stores it but never consumes it, so it is kept untyped and
    /// ignored; [`PackageSettings::unused_settings_warnings`] reports it once.
    /// A variant-level `annotations` is accepted the same way.
    pub annotations: Option<serde_yaml_ng::Value>,
    /// Subdirectory of the unpacked source tree holding `pyproject.toml`.
    ///
    /// The value must stay inside the source tree. When set, prepare reads the
    /// build system, applies `pyproject` patch operations, and vendors there,
    /// and the build hooks run there, matching fromager's `pbi.build_dir`.
    pub build_dir: Option<String>,
    /// Package-level source resolver.
    ///
    /// `None` keeps the default `pypi-sdist` behavior. The resolved profile is
    /// invalid when it names a provider without its required fields; see
    /// [`PackageSettings::validate`].
    pub source: Option<SourceResolver>,
    /// Legacy alternative download source, mapped onto `pypi-download`.
    ///
    /// It is mutually exclusive with [`PackageSettings::source`].
    pub download_source: Option<DownloadSource>,
    /// Legacy resolver settings, mapped onto the default provider.
    ///
    /// It is mutually exclusive with [`PackageSettings::source`].
    pub resolver_dist: Option<ResolverDist>,
    /// Per-variant overrides, keyed by variant name.
    pub variants: BTreeMap<String, VariantSettings>,
    /// Scheduling options for the package's build.
    pub build_options: PackageBuildOptions,
    /// Extra environment variables set when building the package.
    #[serde(default, deserialize_with = "deserialize_env")]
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
    /// Declarative patch operations.
    ///
    /// `sdist` operations run in prepare between the patch files and cargo
    /// vendoring; `dist-info-metadata` operations run while the wheel is
    /// assembled. See [`PatchOp`].
    pub patch: Vec<PatchOp>,
    /// Legacy `pyproject.toml` `[build-system]` overrides.
    ///
    /// Mapped onto a [`PatchOp::PyprojectBuildSystem`] operation, since the
    /// declarative `patch:` list succeeds this field.
    pub project_override: Option<ProjectOverride>,
}

impl PackageSettings {
    /// The legacy package settings explicitly present in the file.
    fn legacy_source_fields(&self) -> Vec<&'static str> {
        let mut fields = Vec::new();
        if self.download_source.is_some() {
            fields.push("download_source");
        }
        if self.resolver_dist.is_some() {
            fields.push("resolver_dist");
        }
        fields
    }

    /// The effective patch operations of the package.
    ///
    /// The legacy [`PackageSettings::project_override`] field becomes a
    /// `pyproject-build-system` operation placed before the declared `patch:`
    /// list, so an old settings file gets the behavior instead of a warning.
    pub fn patch_ops(&self) -> Vec<PatchOp> {
        let mut ops = Vec::new();
        if let Some(project_override) = &self.project_override
            && !project_override.is_empty()
        {
            ops.push(project_override.to_patch_op());
        }
        ops.extend(self.patch.iter().cloned());
        ops
    }

    /// The root the build backend and `pyproject.toml` operations run in.
    ///
    /// The legacy `build_dir` setting names a subdirectory of the unpacked
    /// source tree, as fromager's `pbi.build_dir` does. Without it the whole
    /// source tree is the root.
    pub fn build_root(&self, source_dir: &Path) -> PathBuf {
        match &self.build_dir {
            Some(build_dir) => source_dir.join(build_dir),
            None => source_dir.to_path_buf(),
        }
    }

    /// Warnings for corpus fields that cannot be honored exactly.
    ///
    /// `annotations` is stored but never consumed, and `exclusive_build` is
    /// approximated by the scheduler's heavy lane. Both are accepted so a
    /// legacy settings file loads; neither changes behavior beyond that.
    pub fn unused_settings_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.annotations.is_some()
            || self
                .variants
                .values()
                .any(|variant| variant.annotations.is_some())
        {
            warnings.push(
                "`annotations` is accepted for corpus compatibility but is never consumed"
                    .to_owned(),
            );
        }
        if self.build_options.exclusive_build {
            warnings.push(
                "`build_options.exclusive_build` is approximated by the heavy build lane: at most one such build runs at a time, but ordinary builds may still run alongside"
                    .to_owned(),
            );
        }
        if self.build_options.build_ext_parallel.is_some()
            || self.build_options.cpu_cores_per_job.is_some()
            || self.build_options.memory_per_job_gb.is_some()
        {
            warnings.push(
                "`build_options.build_ext_parallel`, `cpu_cores_per_job`, and `memory_per_job_gb` are accepted for corpus compatibility but are never consumed; the build environment's parallel-job defaults are fixed at one core and one GiB per job, overridable per package through `env`"
                    .to_owned(),
            );
        }
        warnings
    }

    /// Validate the source profiles and the legacy source settings.
    ///
    /// Profile validation runs after deserialization because the checks span
    /// fields whose required-ness depends on the provider. The legacy surface
    /// then follows fromager's exclusivity rules: an explicit `source:` at
    /// either level cannot be combined with the legacy source settings at
    /// either level.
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
        if let Some(download) = &self.download_source {
            download.validate()?;
        }
        if let Some(resolver) = &self.resolver_dist {
            resolver.validate()?;
        }
        for (index, op) in self.patch.iter().enumerate() {
            op.validate()
                .with_context(|| format!("validating patch operation #{}", index + 1))?;
        }
        if let Some(project_override) = &self.project_override {
            project_override
                .validate()
                .context("validating project_override")?;
        }
        if let Some(build_dir) = &self.build_dir {
            validate_build_dir(build_dir)?;
        }

        let package_legacy = self.legacy_source_fields();
        if self.source.is_some() && !package_legacy.is_empty() {
            bail!(
                "`source:` is mutually exclusive with the legacy package settings: {}; use `source:` alone or remove it and use the legacy settings",
                package_legacy.join(", ")
            );
        }

        let mut cross_level = Vec::new();
        for (name, variant) in &self.variants {
            let variant_legacy = variant.legacy_source_fields();
            if variant.source.is_some() && !variant_legacy.is_empty() {
                bail!(
                    "the `source:` of variant `{name}` is mutually exclusive with the legacy variant settings: {}; use `source:` alone or remove it and use the legacy settings",
                    variant_legacy.join(", ")
                );
            }
            if self.source.is_some() {
                for field in &variant_legacy {
                    cross_level.push(format!("variants.{name}.{field}"));
                }
            }
            if variant.source.is_some() {
                for field in &package_legacy {
                    cross_level.push(format!("variants.{name}.source and {field}"));
                }
            }
        }
        if !cross_level.is_empty() {
            bail!(
                "`source:` is mutually exclusive with the legacy settings across package and variant levels: {}",
                cross_level.join("; ")
            );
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
/// An empty file yields the defaults. When the file declares Python targets,
/// they are kept verbatim; otherwise the legacy `python` value derives a
/// single default target, so existing settings files keep working.
pub fn load_settings(path: &Path) -> Result<Settings> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("reading settings file {}", path.display()))?;
    if contents.trim().is_empty() {
        return Ok(Settings::default());
    }
    let mut settings: Settings = serde_yaml_ng::from_str(&contents)
        .with_context(|| format!("parsing settings file {}", path.display()))?;
    if !declares_targets(&contents) {
        settings.targets = vec![default_target_tag(&settings.python)];
    }
    Ok(settings)
}

/// Whether a settings document carries an explicit `targets:` list.
fn declares_targets(contents: &str) -> bool {
    let Ok(serde_yaml_ng::Value::Mapping(mapping)) = serde_yaml_ng::from_str(contents) else {
        return false;
    };
    mapping.contains_key("targets")
}

/// The single default target tag derived from a legacy Python version.
///
/// `3.12` and `3.12.1` both become `cp312`; a malformed value yields a tag
/// that the target parser rejects with a clear message.
fn default_target_tag(python: &str) -> String {
    let compact: String = python.split('.').take(2).collect();
    format!("cp{compact}")
}

/// A declared Python target and whether its build is required.
///
/// The first declared target is primary and always required; later targets
/// default to optional, matching fromager's multi-target semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeclaredTarget {
    /// The parsed CPython target.
    pub target: PyTarget,
    /// Whether a build failure for this target is a hard failure.
    pub required: bool,
}

/// Parse the target declarations of a settings file or `--target` flags.
///
/// Each declaration is a CPython tag such as `cp312` or `cp314t`, optionally
/// suffixed with `:required` or `:optional`. The first declaration is primary
/// and cannot be optional; later declarations default to optional. A target
/// declared twice is rejected, since one interpreter cannot fill two slots.
pub fn parse_targets(specs: &[String]) -> Result<Vec<DeclaredTarget>> {
    ensure!(!specs.is_empty(), "at least one Python target is required");
    let declared: Vec<DeclaredTarget> = specs
        .iter()
        .enumerate()
        .map(|(index, spec)| parse_target_declaration(spec, index == 0))
        .collect::<Result<_>>()?;
    let mut seen = std::collections::BTreeSet::new();
    for declaration in &declared {
        ensure!(
            seen.insert(declaration.target),
            "duplicate Python target {}: declare each target once",
            declaration.target
        );
    }
    Ok(declared)
}

/// Parse one target declaration.
fn parse_target_declaration(spec: &str, primary: bool) -> Result<DeclaredTarget> {
    let mut parts = spec.split(':');
    let tag = parts.next().unwrap_or_default();
    let explicit = match parts.next() {
        None => None,
        Some("required") => Some(true),
        Some("optional") => Some(false),
        Some(other) => {
            bail!("invalid target {spec:?}: suffix `{other}` must be `required` or `optional`")
        }
    };
    ensure!(
        parts.next().is_none(),
        "invalid target {spec:?}: expected `cpXY[t]` with an optional `:required` or `:optional` suffix"
    );
    if primary {
        ensure!(
            explicit != Some(false),
            "the first target is primary and must be required; remove `:optional` from {spec:?}"
        );
    }
    let target = PyTarget::parse(tag).with_context(|| format!("parsing Python target {spec:?}"))?;
    Ok(DeclaredTarget {
        target,
        required: primary || explicit.unwrap_or(false),
    })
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
    for warning in settings.unused_settings_warnings() {
        warn_once(&path, &warning);
    }
    Ok(settings)
}

/// Emit `warning` for `path` at most once per process.
///
/// A settings file is loaded by every stage, but each corpus warning is about
/// the file rather than the run, so repeating it once per stage would be noise.
fn warn_once(path: &Path, warning: &str) {
    static WARNED: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(BTreeSet::new()));
    let key = format!("{}|{warning}", path.display());
    let mut warned = warned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if warned.insert(key) {
        eprintln!("warning: {}: {warning}", path.display());
    }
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

    #[test]
    fn test_env_coerces_scalar_values_like_fromager() {
        // Arrange: the corpus uses booleans and numbers as env values.
        let yaml = "\
env:
  FLAG: true
  OFF: false
  COUNT: 0
  RATIO: 1.5
  NAME: plain
variants:
  cpu:
    env:
      NESTED: 2
";

        // Act
        let settings: PackageSettings = serde_yaml_ng::from_str(yaml).unwrap();

        // Assert
        assert_eq!(settings.env["FLAG"], "1");
        assert_eq!(settings.env["OFF"], "0");
        assert_eq!(settings.env["COUNT"], "0");
        assert_eq!(settings.env["RATIO"], "1.5");
        assert_eq!(settings.env["NAME"], "plain");
        assert_eq!(settings.variants["cpu"].env["NESTED"], "2");
    }

    #[test]
    fn test_non_scalar_env_value_is_rejected() {
        let err = serde_yaml_ng::from_str::<PackageSettings>("env:\n  LIST: [a, b]\n").unwrap_err();
        assert!(format!("{err}").contains("scalars"), "got: {err}");
    }

    #[test]
    fn test_legacy_build_options_fields_are_accepted() {
        // Arrange: the corpus carries the pre-M4 scheduler knobs.
        let yaml = "\
build_options:
  exclusive_build: true
  build_ext_parallel: true
  cpu_cores_per_job: 4
  memory_per_job_gb: 8
";

        // Act
        let settings: PackageSettings = serde_yaml_ng::from_str(yaml).unwrap();

        // Assert
        assert!(settings.build_options.exclusive_build);
        assert!(settings.build_options.build_ext_parallel.is_some());
        assert!(settings.build_options.cpu_cores_per_job.is_some());
        assert!(settings.build_options.memory_per_job_gb.is_some());
        let warnings = settings.unused_settings_warnings();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("build_ext_parallel")),
            "got: {warnings:?}"
        );
    }
}
