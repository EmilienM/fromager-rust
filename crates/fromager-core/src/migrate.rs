//! Migration of the legacy fondue settings corpus to the provider surface.
//!
//! The per-package settings files predate the `source:` provider profiles:
//! they use `download_source`/`resolver_dist` at the package level and
//! `pre_built`/`wheel_server_url` at the variant level. [`migrate`] rewrites
//! those files in place (or reports what it would rewrite) into the equivalent
//! `source:` profiles, converts a legacy `project_override` into a
//! `pyproject-build-system` patch operation, and materializes patch-directory
//! symlinks as real copies.
//!
//! A package whose Python plugin still implements the `download_source` or
//! `resolve_source` provider hook cannot move to a `source:` profile; its file
//! stays on the legacy surface and is reported in the hook-retention list.
//! A file that would be only partially converted is an error: the source
//! surface is mutually exclusive with the legacy settings, so half a
//! conversion is not a valid document. No file is written when any conversion
//! fails, so a failed run never leaves the corpus half-migrated.
//!
//! Conversion is idempotent: the output carries no legacy source settings, so
//! a second run classifies every converted file as a pass-through and leaves
//! it byte-for-byte unchanged. Converted files are re-serialized from the YAML
//! document, so their comments and original key order are not preserved; every
//! other field, including `annotations`, `build_dir`, and `build_options`,
//! passes through unchanged.
//!
//! The provider surface cannot express the legacy
//! `download_source.destination_filename`: a `pypi-download` profile downloads
//! under a provider-chosen name. Converting a renamed archive therefore
//! changes the saved file name. Collection still works because prepare records
//! the archive's actual `sdist_filename` and finish reads it, but every
//! affected package is listed in
//! [`MigrationReport::dropped_destination_filenames`] so the change is visible
//! in both the dry-run and write reports.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde_yaml_ng::{Mapping, Value};

use crate::config::PackageSettings;

/// The result of converting one settings document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conversion {
    /// The document was already migrated and needs no change.
    Unchanged,
    /// The migrated document.
    Converted(String),
    /// The package keeps its provider hook, so the document stays legacy.
    Retained {
        /// Why the package cannot convert.
        reason: String,
    },
}

/// A file the migration changed (or, in a dry run, would change).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMigration {
    /// Settings file path.
    pub path: PathBuf,
    /// Package name, the file stem.
    pub package: String,
}

/// A package left on the legacy surface because a plugin owns its provider hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRetention {
    /// Settings file path.
    pub path: PathBuf,
    /// Package name, the file stem.
    pub package: String,
    /// Why the package cannot convert.
    pub reason: String,
}

/// A renamed archive whose `destination_filename` the conversion dropped.
///
/// The provider profiles have no equivalent field, so the archive is saved
/// under a provider-chosen name after migration. The artifact is still
/// collected through prepare's recorded `sdist_filename`; only the saved name
/// changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedDestinationFilename {
    /// Settings file path.
    pub path: PathBuf,
    /// Package name, the file stem.
    pub package: String,
    /// The legacy `destination_filename` template that was dropped.
    pub template: String,
}

/// A file that cannot be converted safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileError {
    /// Settings file path.
    pub path: PathBuf,
    /// Package name, the file stem.
    pub package: String,
    /// What blocks the conversion.
    pub reason: String,
}

/// Summary of a migration run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Files that were converted, or would be in a dry run.
    pub converted: Vec<FileMigration>,
    /// Files that carried no legacy settings.
    pub pass_through: Vec<PathBuf>,
    /// Files a provider hook keeps on the legacy surface.
    pub hook_retained: Vec<HookRetention>,
    /// Settings files that are symlinks and were left alone.
    pub symlinked_settings: Vec<PathBuf>,
    /// Patch-directory symlinks that were materialized, or would be.
    pub patch_symlinks: Vec<PathBuf>,
    /// Patch-directory symlinks whose target is missing; left alone.
    pub dangling_patch_symlinks: Vec<PathBuf>,
    /// Renamed archives whose `destination_filename` was dropped.
    pub dropped_destination_filenames: Vec<DroppedDestinationFilename>,
    /// Files that cannot be converted safely.
    pub errors: Vec<FileError>,
}

impl MigrationReport {
    /// Whether every file either converted or is legitimately pass-through.
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }

    /// A multi-line summary naming every converted, retained, and failed file.
    ///
    /// The error message lists the convertible files as well, so a run that a
    /// single bad file blocks still shows what the other files would do.
    pub fn error_message(&self) -> String {
        let mut message = format!(
            "settings migration refused: {} file(s) cannot be converted safely\n",
            self.errors.len()
        );
        for error in &self.errors {
            message.push_str(&format!(
                "  {} ({}): {}\n",
                error.path.display(),
                error.package,
                error.reason
            ));
        }
        for converted in &self.converted {
            message.push_str(&format!(
                "  {} ({}): convertible\n",
                converted.path.display(),
                converted.package
            ));
        }
        for retained in &self.hook_retained {
            message.push_str(&format!(
                "  {} ({}): retained ({})\n",
                retained.path.display(),
                retained.package,
                retained.reason
            ));
        }
        message
    }
}

/// Options controlling a migration run.
#[derive(Debug, Clone)]
pub struct MigrateOptions<'a> {
    /// Directory holding the per-package `<name>.yaml` settings files.
    pub settings_dir: &'a Path,
    /// Directory holding per-package patch trees; symlinks there are copied.
    pub patches_dir: Option<&'a Path>,
    /// Directory holding the Python package plugins, one `<name>.py` per package.
    pub plugins_dir: Option<&'a Path>,
    /// Rewrite files in place instead of only reporting.
    pub write: bool,
}

/// Migrate the legacy settings corpus under [`MigrateOptions::settings_dir`].
///
/// Every settings file is classified as converted, pass-through, or
/// hook-retained. A file that cannot be converted safely (a partial
/// conversion) is recorded in [`MigrationReport::errors`] and, when
/// [`MigrateOptions::write`] is set, no file is written at all: the run is
/// all-or-nothing so the corpus never ends up half-migrated. Patch-directory
/// symlinks with a target are materialized when writing; a dangling symlink is
/// reported and left alone, since there is nothing to copy.
///
/// When no plugins directory is supplied, provider hooks cannot be detected and
/// a warning is printed: every hook-carrying package would otherwise convert.
/// A supplied plugins directory that does not exist is an error.
pub fn migrate(options: &MigrateOptions<'_>) -> Result<MigrationReport> {
    let mut report = MigrationReport::default();
    let settings_dir = options.settings_dir;
    ensure!(
        settings_dir.is_dir(),
        "settings directory {} does not exist",
        settings_dir.display()
    );
    match options.plugins_dir {
        Some(plugins_dir) => ensure!(
            plugins_dir.is_dir(),
            "plugins directory {} does not exist",
            plugins_dir.display()
        ),
        None => eprintln!(
            "warning: no package plugins directory found; provider hooks cannot be detected, so a package with a download_source or resolve_source hook would be converted"
        ),
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(settings_dir)
        .with_context(|| format!("reading settings directory {}", settings_dir.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("reading settings directory {}", settings_dir.display()))?;
    entries.sort();

    let mut pending: Vec<(PathBuf, String)> = Vec::new();
    for path in entries {
        if !is_settings_file(&path) {
            continue;
        }
        let package = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        if is_symlink(&path) {
            report.symlinked_settings.push(path);
            continue;
        }
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("reading settings file {}", path.display()))?;
        let hooked = plugin_has_provider_hook(options.plugins_dir, &package)?;
        match convert_document(&package, &contents, hooked) {
            Ok(Conversion::Converted(output)) => {
                if let Some(template) = dropped_destination_filename(&contents) {
                    report
                        .dropped_destination_filenames
                        .push(DroppedDestinationFilename {
                            path: path.clone(),
                            package: package.clone(),
                            template,
                        });
                }
                report.converted.push(FileMigration {
                    path: path.clone(),
                    package,
                });
                pending.push((path, output));
            }
            Ok(Conversion::Unchanged) => report.pass_through.push(path),
            Ok(Conversion::Retained { reason }) => report.hook_retained.push(HookRetention {
                path,
                package,
                reason,
            }),
            Err(err) => report.errors.push(FileError {
                path,
                package,
                reason: format!("{err:#}"),
            }),
        }
    }

    let (patch_symlinks, dangling_patch_symlinks) = if let Some(patches_dir) = options.patches_dir {
        ensure!(
            patches_dir.is_dir(),
            "patches directory {} does not exist",
            patches_dir.display()
        );
        collect_symlinks(patches_dir)?
    } else {
        (Vec::new(), Vec::new())
    };
    report.patch_symlinks = patch_symlinks.clone();
    report.dangling_patch_symlinks = dangling_patch_symlinks;

    if options.write && report.errors.is_empty() {
        for (path, output) in pending {
            write_atomic(&path, output.as_bytes())
                .with_context(|| format!("writing settings file {}", path.display()))?;
        }
        for link in &patch_symlinks {
            materialize_symlink(link)
                .with_context(|| format!("materializing patch symlink {}", link.display()))?;
        }
    }
    Ok(report)
}

/// Whether `path` is a YAML settings file.
fn is_settings_file(path: &Path) -> bool {
    path.is_file()
        && matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("yaml" | "yml")
        )
}

/// Whether `path` is a symbolic link, without following it.
fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

/// Whether the package's plugin implements a provider hook.
///
/// The `download_source` and `resolve_source` hooks own a package's source
/// resolution, which conflicts with a declarative `source:` profile. The scan
/// is textual, matching the plugin module naming fromager uses
/// (`<name>.py`), and only runs when a plugins directory is supplied.
fn plugin_has_provider_hook(plugins_dir: Option<&Path>, package: &str) -> Result<bool> {
    let Some(plugins_dir) = plugins_dir else {
        return Ok(false);
    };
    let path = plugins_dir.join(format!("{package}.py"));
    if !path.exists() {
        return Ok(false);
    }
    let text = fs::read_to_string(&path)
        .with_context(|| format!("reading package plugin {}", path.display()))?;
    let hook = regex::Regex::new(r"(?m)^[ \t]*def[ \t]+(download_source|resolve_source)[ \t]*\(")
        .expect("the provider-hook pattern is valid");
    Ok(hook.is_match(&text))
}

/// The legacy `destination_filename` template a conversion drops, if any.
///
/// A conversion removes the whole `download_source` mapping. Only the
/// destination filename carries information the provider surface cannot
/// express, so it is the one dropped field the report calls out.
fn dropped_destination_filename(contents: &str) -> Option<String> {
    let document: Value = serde_yaml_ng::from_str(contents).ok()?;
    document
        .get("download_source")?
        .get("destination_filename")?
        .as_str()
        .map(str::to_owned)
}

/// Convert one settings document.
///
/// Returns [`Conversion::Unchanged`] when the document is already on the
/// provider surface (including files with an explicit `source:`), and an error
/// when it would be only partially converted.
fn convert_document(package: &str, contents: &str, has_provider_hook: bool) -> Result<Conversion> {
    let mut document: Value = serde_yaml_ng::from_str(contents)
        .with_context(|| format!("parsing settings for {package}"))?;
    let mapping = document
        .as_mapping_mut()
        .with_context(|| format!("settings for {package} must be a mapping"))?;

    let has_download = mapping.contains_key("download_source");
    let has_resolver = mapping.contains_key("resolver_dist");
    let has_override = mapping.contains_key("project_override");
    let package_source = mapping.contains_key("source");
    let variants = variant_legacy_settings(mapping)?;
    let any_variant_source = variants.iter().any(|variant| variant.has_source);
    let legacy_variants: Vec<&VariantLegacy> = variants
        .iter()
        .filter(|variant| variant.pre_built.is_some() || variant.wheel_server_url.is_some())
        .collect();

    // A file that already declares a provider is left entirely alone. That
    // includes the already-migrated corpus files whose `source:` carries
    // upstream-only fields this model does not know.
    if package_source || any_variant_source {
        if has_download || has_resolver || !legacy_variants.is_empty() {
            bail!(
                "`{package}` already declares `source:` together with legacy source settings; resolve the file by hand"
            );
        }
        return Ok(Conversion::Unchanged);
    }

    let source_legacy = has_download || has_resolver || !legacy_variants.is_empty();
    if has_provider_hook && source_legacy {
        let retained_package = has_download || has_resolver;
        let converted_variants = !legacy_variants.is_empty();
        if retained_package && converted_variants {
            bail!(
                "`{package}` is only partially convertible: its plugin defines a source hook, so `download_source`/`resolver_dist` must stay legacy, but its variant prebuilt settings could convert; writing that mix would put `source:` next to legacy settings"
            );
        }
        return Ok(Conversion::Retained {
            reason: "the package plugin defines a download_source or resolve_source hook"
                .to_owned(),
        });
    }

    let download = mapping.get("download_source").cloned();
    let resolver = mapping.get("resolver_dist").cloned();
    let min_release_age = resolver
        .as_ref()
        .and_then(|resolver| resolver.get("min_release_age"))
        .and_then(Value::as_u64)
        .map(|age| u32::try_from(age).unwrap_or(u32::MAX));
    let source = build_package_source(download.as_ref(), resolver.as_ref())?;

    let mut changed = false;
    if has_download {
        mapping.shift_remove("download_source");
        changed = true;
    }
    if has_resolver {
        mapping.shift_remove("resolver_dist");
        changed = true;
    }
    if let Some(source) = source {
        mapping.insert(Value::String("source".to_owned()), source);
        changed = true;
    }

    for legacy in &legacy_variants {
        let Some(variants) = mapping.get_mut("variants").and_then(Value::as_mapping_mut) else {
            continue;
        };
        let Some(variant) = variants
            .get_mut(legacy.name.as_str())
            .and_then(Value::as_mapping_mut)
        else {
            continue;
        };
        variant.shift_remove("pre_built");
        variant.shift_remove("wheel_server_url");
        if legacy.pre_built == Some(false) && legacy.wheel_server_url.is_none() {
            // `pre_built: false` is the default; dropping it loses nothing.
            changed = true;
            continue;
        }
        let source = build_prebuilt_source(legacy.wheel_server_url.as_deref(), min_release_age);
        variant.insert(Value::String("source".to_owned()), source);
        changed = true;
    }

    if has_override {
        let override_value = mapping.shift_remove("project_override");
        if let Some(override_value) = override_value
            && let Some(op) = project_override_patch(&override_value)?
        {
            prepend_patch(mapping, op)?;
        }
        changed = true;
    }

    if !changed {
        return Ok(Conversion::Unchanged);
    }

    let output = serde_yaml_ng::to_string(&document)
        .with_context(|| format!("serializing settings for {package}"))?;
    // The emitted document must load through the settings model, which is the
    // schema-validity guarantee of the whole migration.
    let settings: PackageSettings = serde_yaml_ng::from_str(&output)
        .with_context(|| format!("the migrated settings for {package} do not parse"))?;
    settings
        .validate()
        .with_context(|| format!("the migrated settings for {package} are invalid"))?;
    Ok(Conversion::Converted(output))
}

/// A variant's legacy prebuilt settings.
struct VariantLegacy {
    /// Variant name.
    name: String,
    /// `pre_built` value, if the variant sets it.
    pre_built: Option<bool>,
    /// `wheel_server_url` value, if the variant sets it.
    wheel_server_url: Option<String>,
    /// Whether the variant already declares a `source:` profile.
    has_source: bool,
}

/// Collect the variant-level legacy settings.
fn variant_legacy_settings(mapping: &Mapping) -> Result<Vec<VariantLegacy>> {
    let Some(variants) = mapping.get("variants") else {
        return Ok(Vec::new());
    };
    let Some(variants) = variants.as_mapping() else {
        bail!("`variants` must be a mapping");
    };
    let mut legacy = Vec::new();
    for (name, variant) in variants {
        let Some(name) = name.as_str() else {
            bail!("variant names must be strings");
        };
        let Some(variant) = variant.as_mapping() else {
            bail!("variant `{name}` must be a mapping");
        };
        legacy.push(VariantLegacy {
            name: name.to_owned(),
            pre_built: variant.get("pre_built").and_then(Value::as_bool),
            wheel_server_url: variant
                .get("wheel_server_url")
                .and_then(Value::as_str)
                .map(str::to_owned),
            has_source: variant.contains_key("source"),
        });
    }
    Ok(legacy)
}

/// Build the package-level `source:` profile from the legacy settings.
fn build_package_source(
    download: Option<&Value>,
    resolver: Option<&Value>,
) -> Result<Option<Value>> {
    let url = download
        .and_then(|download| download.get("url"))
        .and_then(Value::as_str)
        .map(normalize_template);
    let index_url = resolver
        .and_then(|resolver| resolver.get("sdist_server_url"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let min_release_age = resolver
        .and_then(|resolver| resolver.get("min_release_age"))
        .and_then(Value::as_u64)
        .map(|age| u32::try_from(age).unwrap_or(u32::MAX));
    let include_sdists = resolver
        .and_then(|resolver| resolver.get("include_sdists"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let include_wheels = resolver
        .and_then(|resolver| resolver.get("include_wheels"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(url) = url {
        ensure!(
            url.contains("{version}"),
            "download_source.url `{url}` has no `{{version}}` placeholder and cannot be expressed as a provider profile"
        );
        if let Some((project_url, tag_template)) = gitlab_archive_project(&url) {
            let mut profile = profile_mapping("gitlab-tag-download");
            profile.insert(Value::String("build_sdist".to_owned()), string("tarball"));
            insert_min_release_age(&mut profile, min_release_age);
            profile.insert(
                Value::String("project_url".to_owned()),
                string(&project_url),
            );
            if let Some(matcher) = derive_matcher(&tag_template) {
                profile.insert(Value::String("matcher".to_owned()), string(&matcher));
            }
            return Ok(Some(Value::Mapping(profile)));
        }
        if let Some((project_url, provider)) = git_project(&url) {
            let mut profile = profile_mapping(provider);
            profile.insert(Value::String("build_sdist".to_owned()), string("tarball"));
            insert_min_release_age(&mut profile, min_release_age);
            profile.insert(
                Value::String("project_url".to_owned()),
                string(&project_url),
            );
            return Ok(Some(Value::Mapping(profile)));
        }
        let mut profile = profile_mapping("pypi-download");
        profile.insert(Value::String("build_sdist".to_owned()), string("tarball"));
        insert_min_release_age(&mut profile, min_release_age);
        if let Some(index_url) = index_url {
            profile.insert(Value::String("index_url".to_owned()), string(&index_url));
        }
        profile.insert(Value::String("download_url".to_owned()), string(&url));
        profile.insert(Value::String("download_kind".to_owned()), string("sdist"));
        return Ok(Some(Value::Mapping(profile)));
    }

    if !include_sdists && include_wheels {
        let mut profile = profile_mapping("pypi-prebuilt");
        insert_min_release_age(&mut profile, min_release_age);
        if let Some(index_url) = index_url {
            profile.insert(Value::String("index_url".to_owned()), string(&index_url));
        }
        return Ok(Some(Value::Mapping(profile)));
    }
    if index_url.is_some() || min_release_age.is_some() {
        let mut profile = profile_mapping("pypi-sdist");
        insert_min_release_age(&mut profile, min_release_age);
        if let Some(index_url) = index_url {
            profile.insert(Value::String("index_url".to_owned()), string(&index_url));
        }
        return Ok(Some(Value::Mapping(profile)));
    }
    // Only the default include flags remain; the default provider covers them.
    Ok(None)
}

/// Build a variant `source:` profile for a prebuilt wheel.
fn build_prebuilt_source(wheel_server_url: Option<&str>, min_release_age: Option<u32>) -> Value {
    let mut profile = profile_mapping("pypi-prebuilt");
    insert_min_release_age(&mut profile, min_release_age);
    if let Some(index_url) = wheel_server_url {
        profile.insert(Value::String("index_url".to_owned()), string(index_url));
    }
    Value::Mapping(profile)
}

/// Start a provider profile with its `provider` discriminator.
fn profile_mapping(provider: &str) -> Mapping {
    let mut profile = Mapping::new();
    profile.insert(Value::String("provider".to_owned()), string(provider));
    profile
}

/// Insert `min_release_age` when the legacy resolver set it.
fn insert_min_release_age(profile: &mut Mapping, min_release_age: Option<u32>) {
    if let Some(min_release_age) = min_release_age {
        profile.insert(
            Value::String("min_release_age".to_owned()),
            Value::Number(min_release_age.into()),
        );
    }
}

/// A YAML string value.
fn string(value: &str) -> Value {
    Value::String(value.to_owned())
}

/// Normalize a legacy download template to the provider `{version}` forms.
fn normalize_template(template: &str) -> String {
    template
        .replace("${version.major}", "{version.major}")
        .replace("${version.minor}", "{version.minor}")
        .replace("${version.patch}", "{version.patch}")
        .replace("${version.micro}", "{version.micro}")
        .replace("${version}", "{version}")
}

/// Split a GitLab archive URL into its project URL and tag template.
///
/// The shape is `<project>/-/archive/<tag-template>/<archive name>`, which the
/// legacy corpus uses to mirror GitHub repositories on GitLab.
fn gitlab_archive_project(url: &str) -> Option<(String, String)> {
    const MARKER: &str = "/-/archive/";
    let index = url.find(MARKER)?;
    let mut project = &url[..index];
    let rest = &url[index + MARKER.len()..];
    let tag_template = rest.split('/').next()?;
    if tag_template.is_empty() {
        return None;
    }
    if let Some(stripped) = project.strip_suffix(".git") {
        project = stripped;
    }
    let parsed = crate::source::ProjectUrl::parse(project).ok()?;
    if !parsed.host().to_ascii_lowercase().contains("gitlab") {
        return None;
    }
    Some((project.to_owned(), tag_template.to_owned()))
}

/// Classify a git checkout URL into its project URL and provider.
fn git_project(url: &str) -> Option<(String, &'static str)> {
    let candidate = url.strip_prefix("git+").unwrap_or(url);
    let project_url = candidate.strip_suffix(".git")?;
    let parsed = crate::source::ProjectUrl::parse(project_url).ok()?;
    let host = parsed.host().to_ascii_lowercase();
    let provider = if host.contains("gitlab") {
        "gitlab-tag-git"
    } else if host == "github.com" {
        "github-tag-git"
    } else {
        return None;
    };
    Some((project_url.to_owned(), provider))
}

/// Derive a tag matcher from an archive URL's tag template.
///
/// Tags such as `jax-v1.2.3` need a matcher that captures only `1.2.3`; the
/// default matcher covers the empty and `v` prefixes, so those emit none.
fn derive_matcher(tag_template: &str) -> Option<String> {
    const PLACEHOLDERS: [&str; 4] = [
        "{version.major}",
        "{version.minor}",
        "{version.patch}",
        "{version}",
    ];
    let (position, placeholder) = PLACEHOLDERS
        .iter()
        .filter_map(|placeholder| {
            tag_template
                .find(placeholder)
                .map(|position| (position, *placeholder))
        })
        .min_by_key(|(position, _)| *position)?;
    let prefix = &tag_template[..position];
    let suffix = &tag_template[position + placeholder.len()..];
    if (prefix.is_empty() || prefix == "v") && suffix.is_empty() {
        return None;
    }
    let prefix = regex::escape(prefix);
    let suffix = regex::escape(suffix);
    Some(if suffix.is_empty() {
        format!("^{prefix}(\\d.*)$")
    } else {
        format!("^{prefix}(\\d.*?){suffix}$")
    })
}

/// Convert a legacy `project_override` into a `pyproject-build-system` op.
fn project_override_patch(override_value: &Value) -> Result<Option<Value>> {
    let Some(override_mapping) = override_value.as_mapping() else {
        bail!("`project_override` must be a mapping");
    };
    const FIELDS: [&str; 3] = [
        "update_build_requires",
        "remove_build_requires",
        "requires_external",
    ];
    for key in override_mapping.keys() {
        let Some(key) = key.as_str() else {
            bail!("`project_override` keys must be strings");
        };
        ensure!(
            FIELDS.contains(&key),
            "`project_override` has an unsupported key `{key}`"
        );
    }
    if override_mapping.values().all(|value| {
        value
            .as_sequence()
            .is_none_or(|sequence| sequence.is_empty())
    }) {
        return Ok(None);
    }
    let mut op = Mapping::new();
    op.insert(
        Value::String("op".to_owned()),
        string("pyproject-build-system"),
    );
    op.insert(
        Value::String("title".to_owned()),
        string("project_override (legacy)"),
    );
    op.insert(
        Value::String("ignore_missing".to_owned()),
        Value::Bool(true),
    );
    for field in FIELDS {
        if let Some(value) = override_mapping.get(field) {
            op.insert(Value::String(field.to_owned()), value.clone());
        }
    }
    Ok(Some(Value::Mapping(op)))
}

/// Insert `op` at the front of the `patch:` list, creating the list if absent.
fn prepend_patch(mapping: &mut Mapping, op: Value) -> Result<()> {
    match mapping.get_mut("patch") {
        Some(Value::Sequence(sequence)) => {
            sequence.insert(0, op);
            Ok(())
        }
        Some(_) => bail!("`patch` must be a list"),
        None => {
            mapping.insert(Value::String("patch".to_owned()), Value::Sequence(vec![op]));
            Ok(())
        }
    }
}

/// Write `contents` to `path` through a temporary sibling and a rename.
fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let temporary = path.with_file_name(format!(
        ".{}.migrate-{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("settings"),
        std::process::id()
    ));
    fs::write(&temporary, contents).with_context(|| format!("writing {}", temporary.display()))?;
    fs::rename(&temporary, path).with_context(|| {
        let _ = fs::remove_file(&temporary);
        format!("renaming {} to {}", temporary.display(), path.display())
    })
}

/// Collect every symlink under `root`, without descending into symlinked dirs.
///
/// Returns the symlinks whose target exists and, separately, the dangling ones.
fn collect_symlinks(root: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut found = Vec::new();
    let mut dangling = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)
            .with_context(|| format!("reading patches directory {}", dir.display()))?
        {
            let path = entry?.path();
            if is_symlink(&path) {
                if fs::metadata(&path).is_ok() {
                    found.push(path);
                } else {
                    dangling.push(path);
                }
            } else if path.is_dir() {
                pending.push(path);
            }
        }
    }
    found.sort();
    dangling.sort();
    Ok((found, dangling))
}

/// Replace a symlink with a real copy of its target.
fn materialize_symlink(link: &Path) -> Result<()> {
    let target =
        fs::read_link(link).with_context(|| format!("reading symlink {}", link.display()))?;
    let resolved = if target.is_absolute() {
        target
    } else {
        link.parent().unwrap_or(Path::new(".")).join(target)
    };
    ensure!(
        resolved.exists(),
        "symlink {} points at missing {}",
        link.display(),
        resolved.display()
    );
    let temporary = link.with_file_name(format!(
        ".{}.migrate-{}",
        link.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("patch"),
        std::process::id()
    ));
    if temporary.exists() {
        remove_path(&temporary)?;
    }
    copy_tree(&resolved, &temporary)?;
    fs::remove_file(link).with_context(|| format!("removing symlink {}", link.display()))?;
    fs::rename(&temporary, link).with_context(|| {
        let _ = remove_path(&temporary);
        format!("renaming {} to {}", temporary.display(), link.display())
    })
}

/// Remove a file, symlink, or directory tree.
fn remove_path(path: &Path) -> Result<()> {
    if path.is_dir() && !is_symlink(path) {
        fs::remove_dir_all(path).with_context(|| format!("removing directory {}", path.display()))
    } else {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
    }
}

/// Copy `source` to `destination`, following symlinks so the copy is real.
fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::metadata(source).with_context(|| format!("reading {}", source.display()))?;
    if metadata.is_dir() {
        fs::create_dir_all(destination)
            .with_context(|| format!("creating directory {}", destination.display()))?;
        for entry in
            fs::read_dir(source).with_context(|| format!("reading {}", source.display()))?
        {
            let entry = entry?;
            copy_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
    } else {
        fs::copy(source, destination).with_context(|| {
            format!("copying {} to {}", source.display(), destination.display())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        path
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn parse_settings(contents: &str) -> PackageSettings {
        let settings: PackageSettings = serde_yaml_ng::from_str(contents).unwrap();
        settings.validate().unwrap();
        settings
    }

    const CUPY: &str = "\
annotations:
  aipcc.component: Accelerator Enablement
changelog:
  \"14.1.1\":
    - built from source
download_source:
  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/cupy/cupy/-/archive/v${version}/cupy-v${version}.tar.gz
  destination_filename: cupy_cuda12x-${version}.tar.gz
env:
  CUDA_PATH: ${CUDA_HOME}
resolver_dist:
  include_sdists: false
  include_wheels: true
";

    #[test]
    fn test_gitlab_archive_becomes_gitlab_tag_download() {
        // Act
        let Conversion::Converted(output) = convert_document("cupy_cuda12x", CUPY, false).unwrap()
        else {
            panic!("the cupy settings must convert");
        };

        // Assert: the provider profile replaces both legacy fields.
        let settings = parse_settings(&output);
        let source = settings.source.expect("a source profile is emitted");
        assert_eq!(source.provider(), "gitlab-tag-download");
        assert_eq!(
            source.project_url(),
            Some("https://gitlab.com/redhat/rhel-ai/core/mirrors/github/cupy/cupy")
        );
        assert!(settings.download_source.is_none());
        assert!(settings.resolver_dist.is_none());
        // The corpus fields survive.
        assert!(settings.annotations.is_some());
        assert_eq!(settings.env["CUDA_PATH"], "${CUDA_HOME}");
    }

    #[test]
    fn test_m3_corpus_fields_survive_conversion() {
        // Arrange: the parse-accept fields the M3 corpus added.
        let yaml = "\
annotations:
  aipcc.component: Development Platform
build_dir: python
build_options:
  exclusive_build: true
download_source:
  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/x/y/-/archive/v${version}/y-v${version}.tar.gz
";

        // Act
        let Conversion::Converted(output) = convert_document("demo", yaml, false).unwrap() else {
            panic!("the file must convert");
        };

        // Assert
        let settings = parse_settings(&output);
        assert!(settings.annotations.is_some());
        assert_eq!(settings.build_dir.as_deref(), Some("python"));
        assert!(settings.build_options.exclusive_build);
        assert_eq!(
            settings.source.expect("a source profile").provider(),
            "gitlab-tag-download"
        );
    }

    #[test]
    fn test_custom_tag_prefix_derives_a_matcher() {
        // Arrange: a mirror whose tags carry a project prefix.
        let yaml = "\
download_source:
  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/jax-ml/jax/-/archive/jax-v${version}/jax-jax-v${version}.tar.gz
";

        // Act
        let Conversion::Converted(output) = convert_document("jax", yaml, false).unwrap() else {
            panic!("the prefixed archive must convert");
        };

        // Assert: the matcher captures the version after the prefix, so the
        // provider can match `jax-v1.2.3`.
        let value: Value = serde_yaml_ng::from_str(&output).unwrap();
        let matcher = value
            .get("source")
            .and_then(|source| source.get("matcher"))
            .and_then(Value::as_str)
            .expect("the custom prefix needs a matcher");
        let matcher = crate::tag::Matcher::new(matcher).unwrap();
        assert_eq!(
            matcher
                .match_version("jax-v1.2.3")
                .map(|version| version.to_string()),
            Some("1.2.3".to_owned())
        );
    }

    #[test]
    fn test_plain_v_tag_prefix_uses_the_default_matcher() {
        // Arrange
        let yaml = "\
download_source:
  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/cupy/cupy/-/archive/v${version}/cupy-v${version}.tar.gz
";

        // Act
        let Conversion::Converted(output) = convert_document("cupy", yaml, false).unwrap() else {
            panic!("the archive must convert");
        };

        // Assert: the default matcher already handles a `v` prefix.
        let value: Value = serde_yaml_ng::from_str(&output).unwrap();
        assert!(
            value
                .get("source")
                .and_then(|source| source.get("matcher"))
                .is_none()
        );
    }

    #[test]
    fn test_prebuilt_variant_becomes_pypi_prebuilt() {
        // Arrange: a habana-style variant using a private wheel index.
        let yaml = "\
variants:
  cuda-el9.8:
    pre_built: true
    wheel_server_url: https://packages.test/api/pypi/rhai/habana/simple/
    env:
      HABANA: '1'
";

        // Act
        let Conversion::Converted(output) = convert_document("habana", yaml, false).unwrap() else {
            panic!("the prebuilt variant must convert");
        };

        // Assert
        let settings = parse_settings(&output);
        let variant = &settings.variants["cuda-el9.8"];
        let source = variant
            .source
            .as_ref()
            .expect("a variant source is emitted");
        assert_eq!(source.provider(), "pypi-prebuilt");
        assert_eq!(
            source.index_url(),
            Some("https://packages.test/api/pypi/rhai/habana/simple/")
        );
        assert!(variant.pre_built.is_none());
        assert!(variant.wheel_server_url.is_none());
        assert_eq!(variant.env["HABANA"], "1");
    }

    #[test]
    fn test_prebuilt_without_index_uses_the_default() {
        // Arrange
        let yaml = "variants:\n  cpu:\n    pre_built: true\n";

        // Act
        let Conversion::Converted(output) = convert_document("demo", yaml, false).unwrap() else {
            panic!("the prebuilt variant must convert");
        };

        // Assert
        let settings = parse_settings(&output);
        let source = settings.variants["cpu"].source.as_ref().unwrap();
        assert_eq!(source.provider(), "pypi-prebuilt");
        assert_eq!(source.index_url(), Some(crate::source::DEFAULT_INDEX_URL));
    }

    #[test]
    fn test_renamed_archive_drops_the_destination_filename() {
        // Arrange: a tensorflow_cpu-style renamed archive.
        let yaml = "\
download_source:
  destination_filename: tensorflow-${version}.tar.gz
  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/tensorflow/tensorflow/-/archive/v${version}/tensorflow-v${version}.tar.gz
";

        // Act
        let Conversion::Converted(output) = convert_document("tensorflow", yaml, false).unwrap()
        else {
            panic!("the renamed archive must convert");
        };

        // Assert: the archive is a GitLab tag download and the destination
        // filename, which the provider surface cannot express, is gone.
        let settings = parse_settings(&output);
        let source = settings.source.expect("a source profile is emitted");
        assert_eq!(source.provider(), "gitlab-tag-download");
        assert_eq!(
            source.project_url(),
            Some("https://gitlab.com/redhat/rhel-ai/core/mirrors/github/tensorflow/tensorflow")
        );
        assert!(settings.download_source.is_none());
    }

    #[test]
    fn test_report_lists_dropped_destination_filenames() {
        // Arrange: one renamed archive and one URL-only download source.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings");
        fs::create_dir_all(&settings).unwrap();
        write(
            &settings,
            "tensorflow.yaml",
            "download_source:\n  destination_filename: tensorflow-${version}.tar.gz\n  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/tensorflow/tensorflow/-/archive/v${version}/tensorflow-v${version}.tar.gz\n",
        );
        write(
            &settings,
            "url_only.yaml",
            "download_source:\n  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/x/y/-/archive/v${version}/y-v${version}.tar.gz\n",
        );

        // Act
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: None,
            plugins_dir: None,
            write: false,
        })
        .unwrap();

        // Assert: only the renamed archive is reported, with its template.
        assert_eq!(report.converted.len(), 2);
        assert_eq!(report.dropped_destination_filenames.len(), 1);
        let dropped = &report.dropped_destination_filenames[0];
        assert_eq!(dropped.package, "tensorflow");
        assert_eq!(dropped.template, "tensorflow-${version}.tar.gz");
    }

    #[test]
    fn test_report_has_no_dropped_filename_without_one() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings");
        fs::create_dir_all(&settings).unwrap();
        write(
            &settings,
            "url_only.yaml",
            "download_source:\n  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/x/y/-/archive/v${version}/y-v${version}.tar.gz\n",
        );

        // Act
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: None,
            plugins_dir: None,
            write: false,
        })
        .unwrap();

        // Assert
        assert_eq!(report.converted.len(), 1);
        assert!(report.dropped_destination_filenames.is_empty());
    }

    #[test]
    fn test_plain_file_is_unchanged() {
        let yaml =
            "annotations:\n  aipcc.component: Platform\nchangelog:\n  \"1.0\":\n    - note\n";
        assert_eq!(
            convert_document("plain", yaml, false).unwrap(),
            Conversion::Unchanged
        );
    }

    #[test]
    fn test_variants_without_legacy_settings_are_unchanged() {
        // A variant carrying only `env` must not become a prebuilt variant.
        let yaml = "variants:\n  cpu:\n    env:\n      A: b\n";
        assert_eq!(
            convert_document("demo", yaml, false).unwrap(),
            Conversion::Unchanged
        );
    }

    #[test]
    fn test_prebuilt_false_is_dropped_without_a_source() {
        // Arrange
        let yaml = "variants:\n  cpu:\n    pre_built: false\n";

        // Act
        let Conversion::Converted(output) = convert_document("demo", yaml, false).unwrap() else {
            panic!("pre_built: false must be dropped");
        };

        // Assert
        let settings = parse_settings(&output);
        assert!(settings.variants["cpu"].source.is_none());
        assert!(settings.variants["cpu"].pre_built.is_none());
    }

    #[test]
    fn test_already_converted_file_is_unchanged() {
        let yaml = "\
source:
  provider: pypi-sdist
  index_url: https://pypi.org/simple/
";
        assert_eq!(
            convert_document("already", yaml, false).unwrap(),
            Conversion::Unchanged
        );
    }

    #[test]
    fn test_project_override_becomes_a_patch_operation() {
        // Arrange
        let yaml = "\
project_override:
  remove_build_requires:
    - jupyterlab
  update_build_requires:
    - setuptools>=68
";

        // Act
        let Conversion::Converted(output) = convert_document("ipytree", yaml, false).unwrap()
        else {
            panic!("the project override must convert");
        };

        // Assert
        let settings = parse_settings(&output);
        assert!(settings.project_override.is_none());
        assert_eq!(settings.patch.len(), 1);
        let op = &settings.patch[0];
        assert_eq!(op.kind(), "pyproject-build-system");
        assert_eq!(op.common().title, "project_override (legacy)");
    }

    #[test]
    fn test_project_override_prepends_to_an_existing_patch_list() {
        // Arrange
        let yaml = "\
project_override:
  remove_build_requires: [ninja]
patch:
  - op: delete-line
    title: remove vendored line
    files: [setup.py]
    search: '^# vendored'
";

        // Act
        let Conversion::Converted(output) = convert_document("demo", yaml, false).unwrap() else {
            panic!("the project override must convert");
        };

        // Assert: the synthesized operation runs first, like `patch_ops()`.
        let settings = parse_settings(&output);
        assert_eq!(settings.patch.len(), 2);
        assert_eq!(settings.patch[0].kind(), "pyproject-build-system");
        assert_eq!(settings.patch[1].kind(), "delete-line");
    }

    #[test]
    fn test_emitted_yaml_round_trips_through_the_model() {
        // Act
        let Conversion::Converted(output) = convert_document("cupy_cuda12x", CUPY, false).unwrap()
        else {
            panic!("the cupy settings must convert");
        };

        // Assert: the emitted document is stable through a reparse and
        // reserialization, and parses back into the settings model.
        let value: Value = serde_yaml_ng::from_str(&output).unwrap();
        assert_eq!(output, serde_yaml_ng::to_string(&value).unwrap());
        parse_settings(&output);
        assert_eq!(
            convert_document("cupy_cuda12x", &output, false).unwrap(),
            Conversion::Unchanged
        );
    }

    #[test]
    fn test_second_run_is_a_byte_level_no_op() {
        // Arrange: one convertible file and one plain file.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings");
        fs::create_dir_all(&settings).unwrap();
        let cupy = write(&settings, "cupy_cuda12x.yaml", CUPY);
        let plain = write(&settings, "plain.yaml", "changelog: {}\n");

        // Act: the first run converts the cupy file.
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: None,
            plugins_dir: None,
            write: true,
        })
        .unwrap();
        assert_eq!(report.converted.len(), 1);
        let converted = read(&cupy);
        assert!(converted.contains("provider: gitlab-tag-download"));

        // Act: the second run is a no-op.
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: None,
            plugins_dir: None,
            write: true,
        })
        .unwrap();

        // Assert
        assert!(report.converted.is_empty());
        assert_eq!(report.pass_through.len(), 2);
        assert_eq!(read(&cupy), converted);
        assert_eq!(read(&plain), "changelog: {}\n");
    }

    #[test]
    fn test_hook_retained_package_is_listed_and_left_alone() {
        // Arrange: a hooked package with a legacy source setting.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings");
        let plugins = dir.path().join("package_plugins");
        fs::create_dir_all(&settings).unwrap();
        fs::create_dir_all(&plugins).unwrap();
        write(
            &plugins,
            "hooked.py",
            "def download_source(ctx, req):\n    pass\n",
        );
        let path = write(&settings, "hooked.yaml", CUPY);

        // Act
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: None,
            plugins_dir: Some(&plugins),
            write: true,
        })
        .unwrap();

        // Assert
        assert!(report.errors.is_empty());
        assert_eq!(report.hook_retained.len(), 1);
        assert_eq!(report.hook_retained[0].package, "hooked");
        assert!(report.hook_retained[0].reason.contains("download_source"));
        assert_eq!(read(&path), CUPY);
    }

    #[test]
    fn test_partial_conversion_is_a_hard_error_naming_both_packages() {
        // Arrange: one convertible package and one hooked package whose
        // variant-level `pre_built` could convert while its package-level
        // `download_source` cannot. Writing that half conversion would put
        // `source:` next to legacy settings, which is invalid.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings");
        let plugins = dir.path().join("package_plugins");
        fs::create_dir_all(&settings).unwrap();
        fs::create_dir_all(&plugins).unwrap();
        write(
            &plugins,
            "hook_retained.py",
            "def resolve_source(ctx, req):\n    pass\n",
        );
        let convertible = write(&settings, "convertible.yaml", CUPY);
        let hooked = write(
            &settings,
            "hook_retained.yaml",
            "download_source:\n  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/x/y/-/archive/v${version}/y-v${version}.tar.gz\nvariants:\n  cpu:\n    pre_built: true\n",
        );

        // Act
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: None,
            plugins_dir: Some(&plugins),
            write: true,
        })
        .unwrap();

        // Assert: the partial file is an error and nothing was written.
        assert_eq!(report.errors.len(), 1);
        assert_eq!(report.errors[0].package, "hook_retained");
        let message = report.error_message();
        assert!(message.contains("hook_retained"), "got: {message}");
        assert!(message.contains("convertible"), "got: {message}");
        assert!(message.contains("download_source"), "got: {message}");
        assert_eq!(read(&convertible), CUPY);
        assert!(read(&hooked).contains("download_source:"));
    }

    #[test]
    fn test_invalid_download_url_is_an_error() {
        let yaml = "download_source:\n  url: https://gitlab.com/redhat/x/y/-/archive/stable/y-stable.tar.gz\n";
        let err = convert_document("demo", yaml, false).unwrap_err();
        assert!(format!("{err:#}").contains("version"), "got: {err:#}");
    }

    #[test]
    fn test_symlinked_settings_file_is_left_alone() {
        // Arrange: a real file and a symlink to it.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings");
        fs::create_dir_all(&settings).unwrap();
        let real = write(&settings, "real.yaml", CUPY);
        let alias = settings.join("alias.yaml");
        symlink(&real, &alias).unwrap();

        // Act
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: None,
            plugins_dir: None,
            write: true,
        })
        .unwrap();

        // Assert: only the real file converts and the alias stays a symlink.
        assert_eq!(report.converted.len(), 1);
        assert_eq!(report.symlinked_settings, vec![alias.clone()]);
        assert!(is_symlink(&alias));
        assert!(read(&real).contains("provider: gitlab-tag-download"));
    }

    #[test]
    fn test_patch_symlinks_are_materialized_as_copies() {
        // Arrange: a directory symlink and a file symlink under patches/.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings");
        let patches = dir.path().join("patches");
        fs::create_dir_all(&settings).unwrap();
        fs::create_dir_all(patches.join("base-1.0")).unwrap();
        write(&patches.join("base-1.0"), "0001.patch", "diff\n");
        symlink("base-1.0", patches.join("alias-1.0")).unwrap();
        symlink("base-1.0/0001.patch", patches.join("copy-1.0.patch")).unwrap();
        let dangling = patches.join("dangling-1.0.patch");
        symlink("missing-1.0/0001.patch", &dangling).unwrap();

        // Act
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: Some(&patches),
            plugins_dir: None,
            write: true,
        })
        .unwrap();

        // Assert: the links are real copies with the target content, and the
        // dangling link is reported and left as a symlink.
        assert_eq!(report.patch_symlinks.len(), 2);
        assert_eq!(report.dangling_patch_symlinks, vec![dangling.clone()]);
        assert!(report.is_clean());
        assert!(!is_symlink(&patches.join("alias-1.0")));
        assert_eq!(read(&patches.join("alias-1.0/0001.patch")), "diff\n");
        assert!(!is_symlink(&patches.join("copy-1.0.patch")));
        assert_eq!(read(&patches.join("copy-1.0.patch")), "diff\n");
        assert!(is_symlink(&dangling));

        // Act: the second run finds no materializable symlinks and reports the
        // dangling one again.
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: Some(&patches),
            plugins_dir: None,
            write: true,
        })
        .unwrap();

        // Assert
        assert!(report.patch_symlinks.is_empty());
        assert_eq!(report.dangling_patch_symlinks, vec![dangling]);
    }

    #[test]
    fn test_resolver_dist_only_prebuilt_and_sdist_profiles() {
        // Arrange
        let prebuilt = "resolver_dist:\n  include_sdists: false\n  include_wheels: true\n";
        let sdist = "resolver_dist:\n  min_release_age: 0\n";

        // Act
        let Conversion::Converted(prebuilt_output) =
            convert_document("prebuilt", prebuilt, false).unwrap()
        else {
            panic!("the resolver_dist must convert");
        };
        let Conversion::Converted(sdist_output) = convert_document("sdist", sdist, false).unwrap()
        else {
            panic!("the resolver_dist must convert");
        };

        // Assert
        let prebuilt_settings = parse_settings(&prebuilt_output);
        assert_eq!(
            prebuilt_settings.source.unwrap().provider(),
            "pypi-prebuilt"
        );
        let sdist_settings = parse_settings(&sdist_output);
        let source = sdist_settings.source.unwrap();
        assert_eq!(source.provider(), "pypi-sdist");
        assert_eq!(source.min_release_age(), Some(0));
    }

    #[test]
    fn test_pypi_download_carries_the_normalized_url() {
        // Arrange: a GitLab mirror URL that is not the archive API, plus a
        // `${version.major}` template that must normalize.
        let yaml = "\
download_source:
  url: https://gitlab.com/redhat/rhel-ai/core/mirrors/github/nvidia-riva/python-clients/archive/refs/tags/r${version.major}.${version.minor}.${version}.tar.gz
resolver_dist:
  sdist_server_url: https://pypi.org/simple
";

        // Act
        let Conversion::Converted(output) = convert_document("nvidia_riva", yaml, false).unwrap()
        else {
            panic!("the plain template must convert");
        };

        // Assert
        let settings = parse_settings(&output);
        let source = settings.source.unwrap();
        assert_eq!(source.provider(), "pypi-download");
        assert_eq!(
            source.download_url(),
            Some(
                "https://gitlab.com/redhat/rhel-ai/core/mirrors/github/nvidia-riva/python-clients/archive/refs/tags/r{version.major}.{version.minor}.{version}.tar.gz"
            )
        );
        assert_eq!(source.index_url(), Some("https://pypi.org/simple"));
    }
}
