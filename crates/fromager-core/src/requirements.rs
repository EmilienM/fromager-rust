//! Parsing of strict pins and pip-style constraint files.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::{Operator, Version, VersionSpecifiers};
use pep508_rs::{Requirement, VerbatimUrl, VersionOrUrl};

/// Canonicalize a package name as defined by PEP 503.
///
/// Lowercases the name and collapses every run of `-`, `_`, and `.` into a
/// single `-`. This is the only name-normalization helper in fromage-rust.
pub fn canonicalize(name: &str) -> String {
    let mut canonical = String::with_capacity(name.len());
    let mut previous_was_separator = false;
    for character in name.chars() {
        if matches!(character, '-' | '_' | '.') {
            if !previous_was_separator {
                canonical.push('-');
                previous_was_separator = true;
            }
        } else {
            canonical.extend(character.to_lowercase());
            previous_was_separator = false;
        }
    }
    canonical
}

/// A strict `name==version` pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// Canonical package name.
    pub name: String,
    /// Pinned version.
    pub version: Version,
}

/// Whether a requirement string carries a marker.
///
/// pep508_rs normalizes markers that always evaluate to true, such as
/// `"a" == "a"`, into the same tree as an absent marker, so the marker
/// separator has to be detected in the raw text. Names, extras, and version
/// specifiers cannot contain `;`.
fn has_marker(spec: &str) -> bool {
    spec.contains(';')
}

/// Parse a strict `name==version` pin.
///
/// Ranges, extras, markers, and URLs are rejected.
pub fn parse_pin(spec: &str) -> Result<Pin> {
    let requirement: Requirement<VerbatimUrl> = spec
        .parse()
        .with_context(|| format!("parsing pin `{spec}`"))?;
    ensure!(
        requirement.extras.is_empty(),
        "pin `{spec}` must not have extras"
    );
    ensure!(!has_marker(spec), "pin `{spec}` must not have markers");
    let Some(VersionOrUrl::VersionSpecifier(specifiers)) = requirement.version_or_url else {
        bail!("pin `{spec}` must be a version specifier");
    };
    ensure!(
        specifiers.len() == 1,
        "pin `{spec}` must have exactly one specifier"
    );
    let specifier = &specifiers[0];
    ensure!(
        *specifier.operator() == Operator::Equal,
        "pin `{spec}` must use `==` with an exact version"
    );
    Ok(Pin {
        name: canonicalize(requirement.name.as_ref()),
        version: specifier.version().clone(),
    })
}

/// Version constraints loaded from pip-format constraint files.
///
/// Several entries for one package accumulate: a version is allowed only if
/// every entry allows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Constraints(BTreeMap<String, Vec<VersionSpecifiers>>);

impl Constraints {
    /// Whether every constraint on `canonical_name` allows `version`.
    ///
    /// `canonical_name` must already be canonicalized; packages without
    /// constraints allow every version.
    pub fn allows(&self, canonical_name: &str, version: &Version) -> bool {
        self.0
            .get(canonical_name)
            .is_none_or(|specifiers| specifiers.iter().all(|set| set.contains(version)))
    }

    /// Iterate over the accumulated constraints per canonical package name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &[VersionSpecifiers])> {
        self.0
            .iter()
            .map(|(name, specifiers)| (name.as_str(), specifiers.as_slice()))
    }

    /// Parse and add constraints from the contents of one file.
    fn add_from_str(&mut self, contents: &str) -> Result<()> {
        for (index, line) in contents.lines().enumerate() {
            let line_number = index + 1;
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            let requirement: Requirement<VerbatimUrl> = line
                .parse()
                .with_context(|| format!("line {line_number}: invalid requirement"))?;
            ensure!(
                requirement.extras.is_empty(),
                "line {line_number}: constraints must not have extras"
            );
            ensure!(
                !has_marker(line),
                "line {line_number}: constraints must not have markers"
            );
            let specifiers = match requirement.version_or_url {
                None => VersionSpecifiers::empty(),
                Some(VersionOrUrl::VersionSpecifier(specifiers)) => specifiers,
                Some(VersionOrUrl::Url(_)) => {
                    bail!("line {line_number}: constraints must not use URLs")
                }
            };
            self.0
                .entry(canonicalize(requirement.name.as_ref()))
                .or_default()
                .push(specifiers);
        }
        Ok(())
    }
}

/// Load pip-format constraint files.
///
/// Each non-blank line is `name<specifier>`; `#` starts a comment. Entries for
/// the same package accumulate across lines and files.
pub fn load_constraints(paths: &[PathBuf]) -> Result<Constraints> {
    let mut constraints = Constraints::default();
    for path in paths {
        let contents = fs::read_to_string(path)
            .with_context(|| format!("reading constraints file {}", path.display()))?;
        constraints
            .add_from_str(&contents)
            .with_context(|| format!("parsing constraints file {}", path.display()))?;
    }
    Ok(constraints)
}
