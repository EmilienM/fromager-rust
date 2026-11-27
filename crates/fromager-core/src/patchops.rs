//! Declarative patch operations from the `patch:` package setting.
//!
//! A patch list replaces per-package Python plugins for the common
//! customizations: replacing or deleting source lines, editing a
//! `pyproject.toml` `[build-system]` table, fixing `PKG-INFO`, and pinning
//! `Requires-Dist` entries to the active constraints.
//!
//! Every operation carries a `title`, an optional `when_version` specifier set,
//! and an `ignore_missing` flag. The operation name is the `op` discriminator.
//! An operation that finds nothing to change is an error unless
//! `ignore_missing: true`; a file that cannot be read is always an error.
//!
//! Two steps exist. [`PatchStep::Sdist`] operations run in prepare between the
//! patch files and cargo vendoring. [`PatchStep::DistInfoMetadata`] operations
//! run while the wheel is assembled, before it is repacked.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::{Operator, Version, VersionSpecifiers};
use pep508_rs::{Requirement, VerbatimUrl, VersionOrUrl};
use regex::Regex;
use serde::Deserialize;

use crate::requirements::{Constraints, canonicalize};

/// The default core metadata version written by `fix-pkg-info`.
pub const DEFAULT_METADATA_VERSION: &str = "2.4";

/// The stage that runs a patch operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchStep {
    /// Runs in prepare, after the patch files and before cargo vendoring.
    Sdist,
    /// Runs while the wheel is assembled.
    DistInfoMetadata,
}

/// Fields shared by every patch operation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PatchCommon {
    /// Human-readable description of the operation.
    pub title: String,
    /// Apply the operation only when the package version is contained in this
    /// specifier set.
    #[serde(default)]
    pub when_version: Option<VersionSpecifiers>,
    /// Allow the operation to change nothing instead of failing.
    #[serde(default)]
    pub ignore_missing: bool,
}

/// One entry of the `patch:` list.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum PatchOp {
    /// Replace the matching part of every matching line in one or more files.
    ReplaceLine {
        /// Common operation fields.
        #[serde(flatten)]
        common: PatchCommon,
        /// Files relative to the source root; at least one.
        files: Vec<String>,
        /// Regular expression matched against each line.
        search: String,
        /// Replacement text; `$1` and `${1}` reference capture groups, and the
        /// Python-style `\1` form is accepted too.
        replace: String,
    },
    /// Delete every line matching a regular expression.
    DeleteLine {
        /// Common operation fields.
        #[serde(flatten)]
        common: PatchCommon,
        /// Files relative to the source root; at least one.
        files: Vec<String>,
        /// Regular expression matched against each line.
        search: String,
    },
    /// Edit the `[build-system]` table of `pyproject.toml`.
    PyprojectBuildSystem {
        /// Common operation fields.
        #[serde(flatten)]
        common: PatchCommon,
        /// Requirements added to or replacing entries in `requires`.
        #[serde(default)]
        update_build_requires: Vec<String>,
        /// Package names removed from `requires`.
        #[serde(default)]
        remove_build_requires: Vec<String>,
        /// `Requires-External` entries recorded in the embedded
        /// `fromager-build-settings` metadata, as fromager does.
        #[serde(default)]
        requires_external: Vec<String>,
    },
    /// Set `PKG-INFO`'s `Metadata-Version` and ensure the basic fields.
    FixPkgInfo {
        /// Common operation fields.
        #[serde(flatten)]
        common: PatchCommon,
        /// Core metadata version to write.
        #[serde(default = "default_metadata_version")]
        metadata_version: String,
    },
    /// Pin `Requires-Dist` entries to the active constraints.
    PinRequiresDistToConstraint {
        /// Common operation fields.
        #[serde(flatten)]
        common: PatchCommon,
        /// Package names to pin; at least one.
        requirements: Vec<String>,
    },
}

/// The default `fix-pkg-info` metadata version.
fn default_metadata_version() -> String {
    DEFAULT_METADATA_VERSION.to_owned()
}

impl PatchOp {
    /// The stage that runs this operation.
    pub fn step(&self) -> PatchStep {
        match self {
            PatchOp::ReplaceLine { .. }
            | PatchOp::DeleteLine { .. }
            | PatchOp::PyprojectBuildSystem { .. }
            | PatchOp::FixPkgInfo { .. } => PatchStep::Sdist,
            PatchOp::PinRequiresDistToConstraint { .. } => PatchStep::DistInfoMetadata,
        }
    }

    /// The common fields of the operation.
    pub fn common(&self) -> &PatchCommon {
        match self {
            PatchOp::ReplaceLine { common, .. }
            | PatchOp::DeleteLine { common, .. }
            | PatchOp::PyprojectBuildSystem { common, .. }
            | PatchOp::FixPkgInfo { common, .. }
            | PatchOp::PinRequiresDistToConstraint { common, .. } => common,
        }
    }

    /// The operation name, as written in the `op` field.
    pub fn kind(&self) -> &'static str {
        match self {
            PatchOp::ReplaceLine { .. } => "replace-line",
            PatchOp::DeleteLine { .. } => "delete-line",
            PatchOp::PyprojectBuildSystem { .. } => "pyproject-build-system",
            PatchOp::FixPkgInfo { .. } => "fix-pkg-info",
            PatchOp::PinRequiresDistToConstraint { .. } => "pin-requires-dist-to-constraint",
        }
    }

    /// Whether the operation applies to `version`.
    pub fn applies_to(&self, version: &Version) -> bool {
        self.common()
            .when_version
            .as_ref()
            .is_none_or(|specifiers| specifiers.contains(version))
    }

    /// Validate the operation before it is used.
    ///
    /// The checks span fields whose required-ness the type cannot express:
    /// non-empty file and requirement lists, compilable regular expressions,
    /// parseable requirements, and file paths that stay inside the source root.
    pub fn validate(&self) -> Result<()> {
        match self {
            PatchOp::ReplaceLine {
                files,
                search,
                replace,
                ..
            } => {
                validate_files(files)?;
                Regex::new(search)
                    .with_context(|| format!("compiling the search regex `{search}`"))?;
                let _ = replace;
            }
            PatchOp::DeleteLine { files, search, .. } => {
                validate_files(files)?;
                Regex::new(search)
                    .with_context(|| format!("compiling the search regex `{search}`"))?;
            }
            PatchOp::PyprojectBuildSystem {
                update_build_requires,
                remove_build_requires,
                ..
            } => {
                for requirement in update_build_requires {
                    requirement
                        .parse::<Requirement<VerbatimUrl>>()
                        .with_context(|| {
                            format!("parsing the build requirement `{requirement}`")
                        })?;
                }
                for name in remove_build_requires {
                    requirement_name(name)?;
                }
            }
            PatchOp::FixPkgInfo {
                metadata_version, ..
            } => {
                ensure!(
                    !metadata_version.trim().is_empty(),
                    "metadata_version must not be empty"
                );
            }
            PatchOp::PinRequiresDistToConstraint { requirements, .. } => {
                ensure!(
                    !requirements.is_empty(),
                    "requirements must list at least one package"
                );
                for name in requirements {
                    requirement_name(name)?;
                }
            }
        }
        Ok(())
    }
}

/// Legacy `project_override` settings, mapped onto the declarative patch list.
///
/// fromager predates the `patch:` list and exposed its `pyproject.toml`
/// `[build-system]` edits through this field. A settings file using it still
/// gets the behavior, through a synthesized
/// [`PatchOp::PyprojectBuildSystem`] operation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectOverride {
    /// Requirements added to or replacing entries in `requires`.
    pub update_build_requires: Vec<String>,
    /// Package names removed from `requires`.
    pub remove_build_requires: Vec<String>,
    /// `Requires-External` entries recorded in the embedded build settings.
    pub requires_external: Vec<String>,
}

impl ProjectOverride {
    /// Whether the field carries no settings at all.
    pub fn is_empty(&self) -> bool {
        self.update_build_requires.is_empty()
            && self.remove_build_requires.is_empty()
            && self.requires_external.is_empty()
    }

    /// Validate the legacy field.
    pub fn validate(&self) -> Result<()> {
        for requirement in &self.update_build_requires {
            requirement
                .parse::<Requirement<VerbatimUrl>>()
                .with_context(|| format!("parsing the build requirement `{requirement}`"))?;
        }
        for name in &self.remove_build_requires {
            requirement_name(name)?;
        }
        Ok(())
    }

    /// Map the legacy field onto a `pyproject-build-system` operation.
    ///
    /// The synthesized operation sets `ignore_missing`, because the legacy
    /// setting never failed when it changed nothing.
    pub fn to_patch_op(&self) -> PatchOp {
        PatchOp::PyprojectBuildSystem {
            common: PatchCommon {
                title: "project_override (legacy)".to_owned(),
                when_version: None,
                ignore_missing: true,
            },
            update_build_requires: self.update_build_requires.clone(),
            remove_build_requires: self.remove_build_requires.clone(),
            requires_external: self.requires_external.clone(),
        }
    }
}

/// Run every sdist-step operation that applies to `version`.
///
/// `source_root` is the unpacked source tree and the root every file path is
/// resolved against. Returns the number of operations run, which provenance
/// records as the count of the `patch-ops:<n>` transformation.
pub fn apply_sdist_patches(
    ops: &[PatchOp],
    source_root: &Path,
    package_name: &str,
    version: &Version,
) -> Result<usize> {
    apply_sdist_patches_in(ops, source_root, source_root, package_name, version)
}

/// Run every sdist-step operation, editing `pyproject.toml` under
/// `pyproject_root`.
///
/// `source_root` is the unpacked source tree that every file path is confined
/// to. `pyproject_root` differs from it when the legacy `build_dir` setting
/// moves the `pyproject.toml` into a subdirectory, matching fromager, which
/// applies `project_override` at `pbi.build_dir`.
pub fn apply_sdist_patches_in(
    ops: &[PatchOp],
    source_root: &Path,
    pyproject_root: &Path,
    package_name: &str,
    version: &Version,
) -> Result<usize> {
    let mut applied = 0;
    for op in ops {
        if op.step() != PatchStep::Sdist || !op.applies_to(version) {
            continue;
        }
        let effect = run_sdist_op(op, source_root, pyproject_root, package_name, version)
            .with_context(|| format!("applying patch operation `{}`", op.common().title))?;
        ensure_effect(op, effect)?;
        applied += 1;
    }
    Ok(applied)
}

/// Run every dist-info-metadata operation that applies to `version`.
pub fn apply_dist_info_patches(
    ops: &[PatchOp],
    dist_info_dir: &Path,
    version: &Version,
    constraints: &Constraints,
) -> Result<()> {
    for op in ops {
        if op.step() != PatchStep::DistInfoMetadata || !op.applies_to(version) {
            continue;
        }
        let effect = run_dist_info_op(op, dist_info_dir, constraints)
            .with_context(|| format!("applying patch operation `{}`", op.common().title))?;
        ensure_effect(op, effect)?;
    }
    Ok(())
}

/// Fail a no-effect operation unless it allows missing targets.
fn ensure_effect(op: &PatchOp, effect: bool) -> Result<()> {
    if effect || op.common().ignore_missing {
        return Ok(());
    }
    bail!(
        "patch operation `{}` ({}) had no effect; set `ignore_missing: true` to allow it",
        op.common().title,
        op.kind()
    )
}

/// Run one sdist-step operation, returning whether it changed anything.
fn run_sdist_op(
    op: &PatchOp,
    source_root: &Path,
    pyproject_root: &Path,
    package_name: &str,
    version: &Version,
) -> Result<bool> {
    match op {
        PatchOp::ReplaceLine {
            files,
            search,
            replace,
            ..
        } => apply_replace_line(files, search, replace, source_root),
        PatchOp::DeleteLine { files, search, .. } => apply_delete_line(files, search, source_root),
        PatchOp::PyprojectBuildSystem {
            update_build_requires,
            remove_build_requires,
            requires_external,
            ..
        } => {
            // `requires_external` is recorded by the embedded
            // `fromager-build-settings` file, matching fromager, which does not
            // modify METADATA for it. Fromager only edits pyproject.toml when an
            // update or removal is configured, so a `requires_external`-only
            // operation leaves the file untouched.
            let has_external = !requires_external.is_empty();
            if update_build_requires.is_empty() && remove_build_requires.is_empty() {
                return Ok(has_external);
            }
            let edited = edit_build_system(
                &pyproject_root.join("pyproject.toml"),
                update_build_requires,
                remove_build_requires,
            )?;
            Ok(edited || has_external)
        }
        PatchOp::FixPkgInfo {
            metadata_version, ..
        } => apply_fix_pkg_info(source_root, package_name, version, metadata_version),
        PatchOp::PinRequiresDistToConstraint { .. } => Ok(false),
    }
}

/// Run one dist-info-metadata operation, returning whether it changed anything.
fn run_dist_info_op(op: &PatchOp, dist_info_dir: &Path, constraints: &Constraints) -> Result<bool> {
    match op {
        PatchOp::PinRequiresDistToConstraint {
            requirements,
            common,
            ..
        } => apply_pin_requires_dist(
            dist_info_dir,
            requirements,
            constraints,
            common.ignore_missing,
        ),
        _ => Ok(false),
    }
}

/// Replace the matching part of every matching line in `files`.
fn apply_replace_line(
    files: &[String],
    search: &str,
    replace: &str,
    source_root: &Path,
) -> Result<bool> {
    let regex =
        Regex::new(search).with_context(|| format!("compiling the search regex `{search}`"))?;
    let replacement = normalize_replacement(replace);
    let mut changed = false;
    for file in files {
        let path = confined_path(source_root, file)?;
        let contents =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut rewritten = String::with_capacity(contents.len());
        for line in contents.split_inclusive('\n') {
            let body = line.trim_end_matches(['\r', '\n']);
            let ending = &line[body.len()..];
            if regex.is_match(body) {
                rewritten.push_str(&regex.replace_all(body, replacement.as_str()));
                rewritten.push_str(ending);
            } else {
                rewritten.push_str(line);
            }
        }
        if rewritten != contents {
            fs::write(&path, rewritten).with_context(|| format!("writing {}", path.display()))?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Delete every line matching `search` from `files`.
fn apply_delete_line(files: &[String], search: &str, source_root: &Path) -> Result<bool> {
    let regex =
        Regex::new(search).with_context(|| format!("compiling the search regex `{search}`"))?;
    let mut changed = false;
    for file in files {
        let path = confined_path(source_root, file)?;
        let contents =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut rewritten = String::with_capacity(contents.len());
        for line in contents.split_inclusive('\n') {
            let body = line.trim_end_matches(['\r', '\n']);
            if !regex.is_match(body) {
                rewritten.push_str(line);
            }
        }
        if rewritten != contents {
            fs::write(&path, rewritten).with_context(|| format!("writing {}", path.display()))?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Edit the `[build-system] requires` list of `pyproject`.
///
/// The semantics follow fromager's `project_override`:
///
/// - `setuptools` is always part of the result unless removed;
/// - `remove_build_requires` drops every entry whose canonical name matches;
/// - `update_build_requires` replaces every entry whose canonical name matches;
/// - the result is sorted, so the file is deterministic.
///
/// A missing `pyproject.toml` is created, as fromager does. The `toml` crate
/// round-trip preserves the document's values but not its comments or original
/// key order; that divergence from Python's `tomlkit` is accepted.
fn edit_build_system(pyproject: &Path, update: &[String], remove: &[String]) -> Result<bool> {
    let original = match fs::read_to_string(pyproject) {
        Ok(contents) => Some(contents),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", pyproject.display()));
        }
    };
    let mut document: toml::Table = match &original {
        Some(contents) => {
            toml::from_str(contents).with_context(|| format!("parsing {}", pyproject.display()))?
        }
        None => toml::Table::new(),
    };
    let build_system = document
        .entry("build-system")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let table = build_system.as_table_mut().with_context(|| {
        format!(
            "`[build-system]` in {} must be a table",
            pyproject.display()
        )
    })?;
    let old_requires = match table.get("requires") {
        Some(value) => value
            .as_array()
            .with_context(|| {
                format!(
                    "`[build-system] requires` in {} must be an array",
                    pyproject.display()
                )
            })?
            .iter()
            .map(|value| {
                value.as_str().map(str::to_owned).with_context(|| {
                    format!(
                        "`[build-system] requires` in {} must hold strings",
                        pyproject.display()
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?,
        None => Vec::new(),
    };

    // Start with setuptools as fromager's default, then layer the existing
    // requirements, removals, and updates by canonical name.
    let mut requirements: BTreeMap<String, Vec<String>> =
        BTreeMap::from([("setuptools".to_owned(), vec!["setuptools".to_owned()])]);
    for requirement in &old_requires {
        let name = requirement_name(requirement)?;
        requirements
            .entry(canonicalize(&name))
            .or_default()
            .push(requirement.clone());
    }
    for name in remove {
        requirements.remove(&canonicalize(&requirement_name(name)?));
    }
    for requirement in update {
        let name = requirement_name(requirement)?;
        requirements.insert(canonicalize(&name), vec![requirement.clone()]);
    }
    let mut new_requires: Vec<String> = requirements.into_values().flatten().collect();
    new_requires.sort();
    new_requires.dedup();

    let old_set: BTreeSet<&String> = old_requires.iter().collect();
    let new_set: BTreeSet<&String> = new_requires.iter().collect();
    if old_set == new_set && original.is_some() {
        return Ok(false);
    }

    table.insert(
        "requires".to_owned(),
        toml::Value::Array(new_requires.into_iter().map(toml::Value::String).collect()),
    );
    let serialized = toml::to_string(&document)
        .with_context(|| format!("serializing {}", pyproject.display()))?;
    fs::write(pyproject, serialized).with_context(|| format!("writing {}", pyproject.display()))?;
    Ok(true)
}

/// The canonical package name of a requirement string.
fn requirement_name(requirement: &str) -> Result<String> {
    let parsed: Requirement<VerbatimUrl> = requirement
        .parse()
        .with_context(|| format!("parsing the requirement `{requirement}`"))?;
    Ok(parsed.name.as_ref().to_owned())
}

/// Set `PKG-INFO`'s metadata version and ensure its basic fields.
///
/// A missing `PKG-INFO` is created, since that is the defect the operation
/// fixes; an unreadable file is an error.
fn apply_fix_pkg_info(
    source_root: &Path,
    package_name: &str,
    version: &Version,
    metadata_version: &str,
) -> Result<bool> {
    let path = source_root.join("PKG-INFO");
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let created = format!(
                "Metadata-Version: {metadata_version}\nName: {package_name}\n\
                 Version: {version}\nSummary: Fromage stub PKG-INFO\n"
            );
            fs::write(&path, created).with_context(|| format!("writing {}", path.display()))?;
            return Ok(true);
        }
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", path.display()));
        }
    };
    let mut blocks = parse_metadata_blocks(&contents);
    let mut changed = set_metadata_header(&mut blocks, "Metadata-Version", metadata_version);
    changed |= ensure_metadata_header(&mut blocks, "Name", package_name);
    changed |= ensure_metadata_header(&mut blocks, "Version", &version.to_string());
    if changed {
        fs::write(&path, render_metadata_blocks(&blocks))
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(changed)
}

/// Pin `Requires-Dist` entries to the active constraints.
///
/// Each listed package must have an exact `==` constraint; the entry's extras
/// and marker are preserved. The operation reports an effect only when the
/// metadata actually changes, so an entry already pinned to the constraint is
/// a no-effect operation.
///
/// A listed package with no matching `Requires-Dist` entry is an error unless
/// `ignore_missing` is set. A missing or non-exact constraint is always an
/// error: that is a configuration defect, not a missing target, so
/// `ignore_missing` does not cover it.
fn apply_pin_requires_dist(
    dist_info_dir: &Path,
    requirements: &[String],
    constraints: &Constraints,
    ignore_missing: bool,
) -> Result<bool> {
    let path = dist_info_dir.join("METADATA");
    ensure!(
        dist_info_dir.is_dir(),
        "missing dist-info directory {}",
        dist_info_dir.display()
    );
    let contents =
        fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut blocks = parse_metadata_blocks(&contents);
    for name in requirements {
        let canonical = canonicalize(&requirement_name(name)?);
        let version = constraint_version(constraints, &canonical)?.with_context(|| {
            format!(
                "no exact `==` constraint for `{name}` in the active constraints, \
                 required by pin-requires-dist-to-constraint"
            )
        })?;
        let mut found = false;
        for block in blocks.iter_mut() {
            if !block.is_header || !block.name.eq_ignore_ascii_case("Requires-Dist") {
                continue;
            }
            let requirement = parse_metadata_requirement(&block.value)?;
            if canonicalize(requirement.name.as_ref()) != canonical {
                continue;
            }
            found = true;
            let mut pinned = requirement;
            pinned.version_or_url = Some(VersionOrUrl::VersionSpecifier(
                VersionSpecifiers::from_str(&format!("=={version}"))
                    .with_context(|| format!("building the pin for `{name}`"))?,
            ));
            let pinned = pinned.to_string();
            if block.value != pinned {
                block.value = pinned.clone();
                block.lines = vec![format!("Requires-Dist: {pinned}\n")];
            }
        }
        if !found && !ignore_missing {
            bail!(
                "no Requires-Dist entry for `{name}` in {}; set `ignore_missing: true` to allow it",
                path.display()
            );
        }
    }
    let rendered = render_metadata_blocks(&blocks);
    if rendered == contents {
        return Ok(false);
    }
    fs::write(&path, rendered).with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

/// The exact `==` version constraint on `name`, if any.
///
/// Accumulated constraint entries must all agree on one exact version. A range
/// cannot be turned into a pin and is an error.
fn constraint_version(constraints: &Constraints, name: &str) -> Result<Option<Version>> {
    let mut found: Option<Version> = None;
    for (candidate, sets) in constraints.iter() {
        if candidate != name {
            continue;
        }
        for set in sets {
            if set.is_empty() {
                continue;
            }
            ensure!(
                set.len() == 1,
                "the constraint on `{name}` must be a single exact `==` pin to pin requires-dist"
            );
            let specifier = &set[0];
            ensure!(
                *specifier.operator() == Operator::Equal,
                "the constraint on `{name}` must be an exact `==` pin to pin requires-dist"
            );
            let version = specifier.version();
            if let Some(existing) = &found {
                ensure!(
                    existing == version,
                    "the constraints on `{name}` disagree; cannot pin requires-dist"
                );
            } else {
                found = Some(version.clone());
            }
        }
    }
    Ok(found)
}

/// Parse a `Requires-Dist` value, accepting the PEP 345 `name (specifier)` form.
fn parse_metadata_requirement(value: &str) -> Result<Requirement<VerbatimUrl>> {
    if let Ok(requirement) = value.parse() {
        return Ok(requirement);
    }
    let (requirement_part, marker_part) = match value.split_once(';') {
        Some((requirement, marker)) => (requirement, Some(marker)),
        None => (value, None),
    };
    let without_parentheses = requirement_part.replace(['(', ')'], " ");
    let rebuilt = match marker_part {
        Some(marker) => format!("{};{marker}", without_parentheses.trim()),
        None => without_parentheses.trim().to_owned(),
    };
    rebuilt
        .parse()
        .with_context(|| format!("parsing the metadata requirement `{value}`"))
}

/// Ensure `files` is a non-empty list of confined relative paths.
fn validate_files(files: &[String]) -> Result<()> {
    ensure!(!files.is_empty(), "files must list at least one file");
    for file in files {
        relative_components(file)?;
    }
    Ok(())
}

/// Split a patch file path into confined path components.
///
/// A patch file must be relative to the source root and may not climb out of
/// it with a `..` component or an absolute path.
fn relative_components(relative: &str) -> Result<Vec<String>> {
    ensure!(
        !relative.trim().is_empty(),
        "patch file paths must not be empty"
    );
    let path = Path::new(relative);
    ensure!(
        path.is_relative(),
        "patch file `{relative}` must be relative to the source root"
    );
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("patch file `{relative}` escapes the source root")
            }
        }
    }
    ensure!(
        !parts.is_empty(),
        "patch file `{relative}` must name a file"
    );
    Ok(parts)
}

/// Join a patch file path onto `root`, refusing to leave it.
fn confined_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for part in relative_components(relative)? {
        path.push(part);
    }
    Ok(path)
}

/// A logical header or raw line of an RFC 822-style metadata file.
pub(crate) struct MetadataBlock {
    /// Header name; empty for a raw line.
    pub(crate) name: String,
    /// Unfolded header value; empty for a raw line.
    pub(crate) value: String,
    /// Physical lines, including their line endings.
    lines: Vec<String>,
    /// Whether the block is a header rather than a raw line.
    pub(crate) is_header: bool,
}

/// Parse an RFC 822-style metadata file into logical headers and raw lines.
///
/// The first blank line ends the header section; everything after it is kept
/// verbatim, so a description containing colons is never mistaken for a header.
pub(crate) fn parse_metadata_blocks(contents: &str) -> Vec<MetadataBlock> {
    let mut blocks: Vec<MetadataBlock> = Vec::new();
    let mut in_body = false;
    for physical in contents.split_inclusive('\n') {
        let body = physical.trim_end_matches(['\r', '\n']);
        let continuation = physical.starts_with(' ') || physical.starts_with('\t');
        if !in_body
            && continuation
            && let Some(block) = blocks.last_mut()
            && block.is_header
        {
            block.value.push(' ');
            block.value.push_str(body.trim());
            block.lines.push(physical.to_owned());
            continue;
        }
        let is_header =
            !in_body && !body.is_empty() && !body.starts_with([' ', '\t']) && body.contains(':');
        if is_header {
            let (name, value) = body.split_once(':').expect("the colon was checked above");
            blocks.push(MetadataBlock {
                name: name.trim().to_owned(),
                value: value.trim().to_owned(),
                lines: vec![physical.to_owned()],
                is_header: true,
            });
        } else {
            if body.is_empty() {
                in_body = true;
            }
            blocks.push(MetadataBlock {
                name: String::new(),
                value: String::new(),
                lines: vec![physical.to_owned()],
                is_header: false,
            });
        }
    }
    blocks
}

/// Render parsed blocks back to a metadata document.
fn render_metadata_blocks(blocks: &[MetadataBlock]) -> String {
    let mut rendered = String::new();
    for block in blocks {
        for line in &block.lines {
            rendered.push_str(line);
        }
    }
    rendered
}

/// Set an existing header or add it at the front.
fn set_metadata_header(blocks: &mut Vec<MetadataBlock>, name: &str, value: &str) -> bool {
    for block in blocks.iter_mut() {
        if block.is_header && block.name.eq_ignore_ascii_case(name) {
            if block.value == value {
                return false;
            }
            block.value = value.to_owned();
            block.lines = vec![format!("{name}: {value}\n")];
            return true;
        }
    }
    blocks.insert(
        0,
        MetadataBlock {
            name: name.to_owned(),
            value: value.to_owned(),
            lines: vec![format!("{name}: {value}\n")],
            is_header: true,
        },
    );
    true
}

/// Add a header at the end of the header section when it is absent.
fn ensure_metadata_header(blocks: &mut Vec<MetadataBlock>, name: &str, value: &str) -> bool {
    if blocks
        .iter()
        .any(|block| block.is_header && block.name.eq_ignore_ascii_case(name))
    {
        return false;
    }
    let index = blocks
        .iter()
        .position(|block| !block.is_header)
        .unwrap_or(blocks.len());
    blocks.insert(
        index,
        MetadataBlock {
            name: name.to_owned(),
            value: value.to_owned(),
            lines: vec![format!("{name}: {value}\n")],
            is_header: true,
        },
    );
    true
}

/// Translate Python-style `\1` group references to the regex crate's `$1`.
///
/// Because the regex crate treats `$` as a group reference, a replacement that
/// needs a literal dollar sign must write `$$`. Python's `re.sub` treats `$`
/// literally, so a replacement copied from Python has to be adjusted.
fn normalize_replacement(replace: &str) -> String {
    let mut normalized = String::with_capacity(replace.len());
    let mut characters = replace.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' && characters.peek().is_some_and(char::is_ascii_digit) {
            normalized.push('$');
        } else {
            normalized.push(character);
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    fn op(yaml: &str) -> PatchOp {
        serde_yaml_ng::from_str(yaml).unwrap()
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn constraints_fixture() -> Constraints {
        crate::requirements::load_constraints(&[fixture("constraints/torch.txt")]).unwrap()
    }

    #[test]
    fn test_replace_line_uses_capture_groups() {
        // Arrange: a file with one matching and one other line.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "foo==1\nbar==2\n").unwrap();
        let ops = [op(
            "op: replace-line\ntitle: comment foo\nfiles: [requirements.txt]\n\
             search: '^(foo.*)$'\nreplace: '# $1'\n",
        )];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert: the matching line is commented out and the other is untouched.
        assert_eq!(
            fs::read_to_string(dir.path().join("requirements.txt")).unwrap(),
            "# foo==1\nbar==2\n"
        );
    }

    #[test]
    fn test_replace_line_accepts_python_style_group_references() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "foo==1\n").unwrap();
        let ops = [op(
            "op: replace-line\ntitle: comment foo\nfiles: [requirements.txt]\n\
             search: '^(foo.*)$'\nreplace: '# \\1'\n",
        )];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert
        assert_eq!(
            fs::read_to_string(dir.path().join("requirements.txt")).unwrap(),
            "# foo==1\n"
        );
    }

    #[test]
    fn test_delete_line_removes_matching_lines() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("constraints.txt"),
            "keep==1\nremove-me==2\n",
        )
        .unwrap();
        let ops = [op(
            "op: delete-line\ntitle: remove bar\nfiles: [constraints.txt]\n\
             search: '^remove-me'\n",
        )];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert
        assert_eq!(
            fs::read_to_string(dir.path().join("constraints.txt")).unwrap(),
            "keep==1\n"
        );
    }

    #[test]
    fn test_pyproject_build_system_updates_and_removes() {
        // Arrange: an existing build-system table and another table that must
        // survive the round-trip.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[build-system]\nrequires = [\"ninja\", \"setuptools\", \"wheel\"]\n\
             build-backend = \"setuptools.build_meta\"\n\n\
             [project]\nname = \"demo\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        let ops = [op("op: pyproject-build-system\ntitle: fix build system\n\
             update_build_requires: ['setuptools>=68']\n\
             remove_build_requires: [ninja]\n")];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert: ninja is gone, setuptools is replaced, and the rest of the
        // document is preserved.
        let document: toml::Value =
            toml::from_str(&fs::read_to_string(dir.path().join("pyproject.toml")).unwrap())
                .unwrap();
        let requires: Vec<&str> = document["build-system"]["requires"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(requires, vec!["setuptools>=68", "wheel"]);
        assert_eq!(
            document["build-system"]["build-backend"].as_str(),
            Some("setuptools.build_meta")
        );
        assert_eq!(document["project"]["name"].as_str(), Some("demo"));
    }

    #[test]
    fn test_fix_pkg_info_sets_metadata_version_and_basic_fields() {
        // Arrange: a PKG-INFO with the wrong metadata version and no Version.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("PKG-INFO"),
            "Metadata-Version: 1.0\nName: demo\n",
        )
        .unwrap();
        let ops = [op(
            "op: fix-pkg-info\ntitle: fix pkg info\nmetadata_version: '2.4'\n",
        )];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.2.3")).unwrap();

        // Assert
        let contents = fs::read_to_string(dir.path().join("PKG-INFO")).unwrap();
        assert!(
            contents.contains("Metadata-Version: 2.4"),
            "got: {contents}"
        );
        assert!(contents.contains("Name: demo"), "got: {contents}");
        assert!(contents.contains("Version: 1.2.3"), "got: {contents}");
    }

    #[test]
    fn test_fix_pkg_info_adds_headers_before_the_body() {
        // Arrange: a PKG-INFO whose description contains a colon-bearing line
        // that must not be mistaken for a Name header.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("PKG-INFO"),
            "Metadata-Version: 1.0\n\nBody\nName: not-a-header\n",
        )
        .unwrap();
        let ops = [op("op: fix-pkg-info\ntitle: fix pkg info\n")];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert: the basic headers are added in the header section and the
        // body is preserved verbatim.
        let contents = fs::read_to_string(dir.path().join("PKG-INFO")).unwrap();
        assert_eq!(
            contents,
            "Metadata-Version: 2.4\nName: demo\nVersion: 1.0.0\n\nBody\nName: not-a-header\n"
        );
    }

    #[test]
    fn test_pin_requires_dist_to_constraint() {
        // Arrange: a dist-info METADATA with a ranged torch requirement that
        // carries a marker, and an unrelated numpy requirement.
        let dir = tempfile::tempdir().unwrap();
        let dist_info = dir.path().join("demo-1.0.0.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(
            dist_info.join("METADATA"),
            "Metadata-Version: 2.1\nName: demo\nVersion: 1.0.0\n\
             Requires-Dist: torch (>=2.0) ; extra == \"cuda\"\n\
             Requires-Dist: numpy>=1\n",
        )
        .unwrap();
        let ops = [op(
            "op: pin-requires-dist-to-constraint\ntitle: pin torch\n\
             requirements: [torch]\n",
        )];

        // Act
        apply_dist_info_patches(&ops, &dist_info, &version("1.0.0"), &constraints_fixture())
            .unwrap();

        // Assert: torch is pinned to the fixture version and its marker is
        // preserved (pep508 normalizes the marker's quotes), while numpy is
        // untouched.
        let metadata = fs::read_to_string(dist_info.join("METADATA")).unwrap();
        assert!(
            metadata.contains("Requires-Dist: torch==2.10.0 ; extra == 'cuda'"),
            "got: {metadata}"
        );
        assert!(
            metadata.contains("Requires-Dist: numpy>=1"),
            "got: {metadata}"
        );
    }

    #[test]
    fn test_no_effect_fails_without_ignore_missing() {
        // Arrange: a search that matches nothing.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "bar==2\n").unwrap();
        let ops = [op(
            "op: replace-line\ntitle: comment foo\nfiles: [requirements.txt]\n\
             search: '^foo'\nreplace: '# foo'\n",
        )];

        // Act
        let err = apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap_err();

        // Assert: the error names the title and the flag.
        let message = format!("{err:#}");
        assert!(message.contains("comment foo"), "got: {message}");
        assert!(message.contains("ignore_missing"), "got: {message}");
    }

    #[test]
    fn test_no_effect_is_allowed_with_ignore_missing() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "bar==2\n").unwrap();
        let ops = [op(
            "op: replace-line\ntitle: comment foo\nfiles: [requirements.txt]\n\
             search: '^foo'\nreplace: '# foo'\nignore_missing: true\n",
        )];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert: the file is unchanged.
        assert_eq!(
            fs::read_to_string(dir.path().join("requirements.txt")).unwrap(),
            "bar==2\n"
        );
    }

    #[test]
    fn test_missing_file_is_an_error_even_with_ignore_missing() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let ops = [op(
            "op: replace-line\ntitle: comment foo\nfiles: [missing.txt]\n\
             search: '^foo'\nreplace: '# foo'\nignore_missing: true\n",
        )];

        // Act
        let err = apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap_err();

        // Assert: reading the missing file fails regardless of ignore_missing.
        let message = format!("{err:#}");
        assert!(message.contains("missing.txt"), "got: {message}");
    }

    #[test]
    fn test_when_version_skips_out_of_range_versions() {
        // Arrange: an operation limited to 2.x.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "foo==1\n").unwrap();
        let ops = [op(
            "op: replace-line\ntitle: comment foo\nfiles: [requirements.txt]\n\
             search: '^foo'\nreplace: '# foo'\nwhen_version: '>=2.0'\n",
        )];

        // Act: version 1.0 is excluded, so the operation is skipped.
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert
        assert_eq!(
            fs::read_to_string(dir.path().join("requirements.txt")).unwrap(),
            "foo==1\n"
        );

        // Act: version 2.5 is included.
        apply_sdist_patches(&ops, dir.path(), "demo", &version("2.5.0")).unwrap();

        // Assert
        assert_eq!(
            fs::read_to_string(dir.path().join("requirements.txt")).unwrap(),
            "# foo==1\n"
        );
    }

    #[test]
    fn test_step_routing_keeps_sdist_ops_out_of_the_dist_info_step() {
        // Arrange: a dist-info operation in the list and an sdist file that a
        // mistakenly executed replace-line would touch.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("METADATA"), "Requires-Dist: torch>=1\n").unwrap();
        let ops = [op(
            "op: replace-line\ntitle: comment foo\nfiles: [METADATA]\n\
             search: 'torch'\nreplace: '# torch'\n",
        )];

        // Act
        apply_dist_info_patches(&ops, dir.path(), &version("1.0.0"), &constraints_fixture())
            .unwrap();

        // Assert: the sdist operation did not run at the dist-info step.
        assert_eq!(
            fs::read_to_string(dir.path().join("METADATA")).unwrap(),
            "Requires-Dist: torch>=1\n"
        );
    }

    #[test]
    fn test_step_routing_keeps_dist_info_ops_out_of_the_sdist_step() {
        // Arrange: a dist-info operation in the list, at the sdist step where it
        // has no constraints and no METADATA to read.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "foo==1\n").unwrap();
        let ops = [op(
            "op: pin-requires-dist-to-constraint\ntitle: pin torch\n\
             requirements: [torch]\n",
        )];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert
        assert_eq!(
            fs::read_to_string(dir.path().join("requirements.txt")).unwrap(),
            "foo==1\n"
        );
    }

    #[test]
    fn test_path_outside_the_source_root_is_rejected() {
        // Arrange: a file that exists outside the source root.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(dir.path().join("outside.txt"), "foo\n").unwrap();
        let ops = [op(
            "op: replace-line\ntitle: escape\nfiles: [../outside.txt]\n\
             search: 'foo'\nreplace: 'bar'\n",
        )];

        // Act
        let err = apply_sdist_patches(&ops, &root, "demo", &version("1.0.0")).unwrap_err();

        // Assert
        let message = format!("{err:#}");
        assert!(
            message.contains("escapes the source root"),
            "got: {message}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("outside.txt")).unwrap(),
            "foo\n"
        );
    }

    #[test]
    fn test_absolute_file_path_is_rejected() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let ops = [op(
            "op: delete-line\ntitle: absolute\nfiles: [/etc/passwd]\nsearch: root\n",
        )];

        // Act
        let err = apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap_err();

        // Assert
        assert!(
            format!("{err:#}").contains("relative to the source root"),
            "got: {err:#}"
        );
    }

    #[test]
    fn test_pin_without_a_matching_requires_dist_entry_fails() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let dist_info = dir.path().join("demo-1.0.0.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(
            dist_info.join("METADATA"),
            "Metadata-Version: 2.1\nName: demo\nVersion: 1.0.0\n",
        )
        .unwrap();
        let ops = [op(
            "op: pin-requires-dist-to-constraint\ntitle: pin torch\n\
             requirements: [torch]\n",
        )];

        // Act
        let err =
            apply_dist_info_patches(&ops, &dist_info, &version("1.0.0"), &constraints_fixture())
                .unwrap_err();

        // Assert
        assert!(format!("{err:#}").contains("torch"), "got: {err:#}");
    }

    #[test]
    fn test_pin_without_a_constraint_is_an_error() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let dist_info = dir.path().join("demo-1.0.0.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(
            dist_info.join("METADATA"),
            "Metadata-Version: 2.1\nName: demo\nVersion: 1.0.0\nRequires-Dist: torch>=1\n",
        )
        .unwrap();
        let ops = [op(
            "op: pin-requires-dist-to-constraint\ntitle: pin torch\n\
             requirements: [torch]\n",
        )];

        // Act
        let err =
            apply_dist_info_patches(&ops, &dist_info, &version("1.0.0"), &Constraints::default())
                .unwrap_err();

        // Assert
        assert!(format!("{err:#}").contains("constraint"), "got: {err:#}");
    }

    #[test]
    fn test_replace_line_match_without_change_is_no_effect() {
        // Arrange: the replacement reproduces the matched text, so the file is
        // unchanged even though the pattern matches.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("requirements.txt"), "foo==1\n").unwrap();
        let ops = [op(
            "op: replace-line\ntitle: identity replace\nfiles: [requirements.txt]\n\
             search: '^(foo.*)$'\nreplace: '$1'\n",
        )];

        // Act
        let err = apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap_err();

        // Assert: a match that changes nothing is a no-effect operation.
        assert!(format!("{err:#}").contains("had no effect"), "got: {err:#}");

        // Act: ignore_missing allows it.
        let ops = [op(
            "op: replace-line\ntitle: identity replace\nfiles: [requirements.txt]\n\
             search: '^(foo.*)$'\nreplace: '$1'\nignore_missing: true\n",
        )];
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert
        assert_eq!(
            fs::read_to_string(dir.path().join("requirements.txt")).unwrap(),
            "foo==1\n"
        );
    }

    #[test]
    fn test_pin_already_satisfied_is_no_effect() {
        // Arrange: the requirement is already pinned to the constraint version.
        let dir = tempfile::tempdir().unwrap();
        let dist_info = dir.path().join("demo-1.0.0.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(
            dist_info.join("METADATA"),
            "Metadata-Version: 2.1\nName: demo\nVersion: 1.0.0\n\
             Requires-Dist: torch==2.10.0\n",
        )
        .unwrap();
        let ops = [op(
            "op: pin-requires-dist-to-constraint\ntitle: pin torch\n\
             requirements: [torch]\n",
        )];

        // Act
        let err =
            apply_dist_info_patches(&ops, &dist_info, &version("1.0.0"), &constraints_fixture())
                .unwrap_err();

        // Assert: an already-satisfied pin changes nothing.
        assert!(format!("{err:#}").contains("had no effect"), "got: {err:#}");

        // Act: ignore_missing allows it, leaving the file unchanged.
        let ops = [op(
            "op: pin-requires-dist-to-constraint\ntitle: pin torch\n\
             requirements: [torch]\nignore_missing: true\n",
        )];
        apply_dist_info_patches(&ops, &dist_info, &version("1.0.0"), &constraints_fixture())
            .unwrap();
        assert_eq!(
            fs::read_to_string(dist_info.join("METADATA")).unwrap(),
            "Metadata-Version: 2.1\nName: demo\nVersion: 1.0.0\n\
             Requires-Dist: torch==2.10.0\n"
        );
    }

    #[test]
    fn test_requires_external_only_does_not_touch_pyproject() {
        // Arrange: an existing pyproject.toml that must not be rewritten, and
        // an operation carrying only `requires_external`.
        let dir = tempfile::tempdir().unwrap();
        let pyproject = dir.path().join("pyproject.toml");
        let original = "# keep this comment\n[build-system]\nrequires = [\"hatchling\"]\n";
        fs::write(&pyproject, original).unwrap();
        let ops = [op("op: pyproject-build-system\ntitle: record external\n\
             requires_external: [openssl-libs]\n")];

        // Act
        apply_sdist_patches(&ops, dir.path(), "demo", &version("1.0.0")).unwrap();

        // Assert: the file is byte-identical, even though the operation is not
        // a no-op (it recorded the external requirement).
        assert_eq!(fs::read_to_string(&pyproject).unwrap(), original);
    }

    #[test]
    fn test_unknown_field_in_patch_op_is_rejected() {
        // Arrange: a typo in a common field. Applying it silently would make
        // the operation run for every version.
        let yaml = "op: replace-line\ntitle: comment foo\nfiles: [requirements.txt]\n\
                    search: '^foo'\nreplace: '# foo'\nwhen_verion: '>=1.2'\n";

        // Act
        let err = serde_yaml_ng::from_str::<PatchOp>(yaml).unwrap_err();

        // Assert
        assert!(format!("{err}").contains("when_verion"), "got: {err}");
    }
}
