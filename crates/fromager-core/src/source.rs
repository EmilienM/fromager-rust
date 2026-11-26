//! Source-resolver profiles: how a package's source is acquired.
//!
//! Resolution and download may run in different commands, so only a version
//! and a self-contained download URL cross between them. [`ResolvedSource`]
//! carries that pair; [`DownloadedSource`] is what a download produces on disk.
//! The profile shapes mirror fromager's `SourceResolver` union, with one
//! divergence: the git tag matcher is a regular-expression string instead of a
//! Python import string (see `docs/adr/0007-source-providers.md`).

use std::path::PathBuf;

use anyhow::{Result, bail};
use pep440_rs::Version;
use serde::{Deserialize, Serialize};

use crate::config::PackageSettings;

/// Default index consulted by the PyPI profiles.
pub const DEFAULT_INDEX_URL: &str = "https://pypi.org/simple/";
/// Default pattern matching a tag name that looks like a PEP 440 version.
pub const DEFAULT_MATCHER: &str = r"^(v?\d.*)$";

/// Archive extensions treated as source distributions.
const ARCHIVE_EXTENSIONS: [&str; 4] = [".tar.gz", ".tgz", ".tar", ".zip"];

/// How a source tree is turned into an sdist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildSdist {
    /// Build the sdist through the PEP 517 `build_sdist` hook.
    Pep517,
    /// Repack the prepared tree as a tarball.
    Tarball,
}

/// The kind of artifact a URL-template download yields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadKind {
    /// An installable source distribution.
    Sdist,
    /// A plain tarball, not installable as an sdist downstream.
    Tarball,
}

/// The kind of content a downloaded source holds.
///
/// This is fromager's `DownloadKind`; it tells prepare how to stage the
/// download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// An installable source distribution, unpacked and built from.
    Sdist,
    /// A source tarball that is unpacked and built from, not installable
    /// downstream as an sdist.
    Tarball,
    /// A pre-built wheel adopted instead of built.
    PrebuiltWheel,
    /// A git repository cloned and checked out.
    GitCheckout,
}

impl SourceKind {
    /// Classify a self-contained download URL.
    ///
    /// A `git+` scheme is a checkout, a `.whl` is a prebuilt wheel, and an
    /// archive extension is an sdist. The `tarball` vs `sdist` distinction
    /// cannot be recovered from a URL; a resolver that knows it wins over this
    /// fallback.
    pub fn from_url(url: &str) -> Result<Self> {
        if url.starts_with("git+") {
            return Ok(Self::GitCheckout);
        }
        let path = url
            .split(['?', '#'])
            .next()
            .unwrap_or(url)
            .to_ascii_lowercase();
        if path.ends_with(".whl") {
            return Ok(Self::PrebuiltWheel);
        }
        if ARCHIVE_EXTENSIONS
            .iter()
            .any(|extension| path.ends_with(extension))
        {
            return Ok(Self::Sdist);
        }
        bail!("cannot determine the source kind of {url}")
    }
}

/// A source resolved in one command and downloaded in another.
///
/// Only the version and a self-contained URL survive between the resolve and
/// download steps (fromager's `AbstractResolver` contract), so the URL must be
/// enough to fetch the source on its own, for example
/// `git+https://host/repo@{tag}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSource {
    /// Version the provider resolved.
    pub version: Version,
    /// Self-contained URL to download.
    pub url: String,
}

/// A source downloaded to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedSource {
    /// Local artifact path.
    pub path: PathBuf,
    /// How prepare should stage the artifact.
    pub kind: SourceKind,
}

/// A source-resolver profile, discriminated on `provider:`.
///
/// Unknown fields are rejected so a typo in a settings file fails loudly.
/// Package- and variant-level exclusivity with the legacy source fields
/// (`download_source`, `resolver_dist`) lands with those fields.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "provider", rename_all = "kebab-case", deny_unknown_fields)]
pub enum SourceResolver {
    /// Build from the source distribution published on an index.
    PypiSdist {
        /// Sdist build strategy; tarball repacking is the safe default.
        #[serde(default = "default_tarball")]
        build_sdist: Option<BuildSdist>,
        /// Release-age override; `None` inherits the global value.
        #[serde(default)]
        min_release_age: Option<u32>,
        /// Index whose simple API is consulted.
        #[serde(default = "default_index_url")]
        index_url: String,
    },
    /// Adopt a prebuilt wheel published on an index.
    PypiPrebuilt {
        /// Prebuilt wheels are never rebuilt from source.
        #[serde(default)]
        build_sdist: Option<BuildSdist>,
        /// Release-age override; `None` inherits the global value.
        #[serde(default)]
        min_release_age: Option<u32>,
        /// Index whose simple API is consulted.
        #[serde(default = "default_index_url")]
        index_url: String,
    },
    /// Resolve on an index and download from a URL template.
    PypiDownload {
        /// Sdist build strategy; tarball repacking is the safe default.
        #[serde(default = "default_tarball")]
        build_sdist: Option<BuildSdist>,
        /// Release-age override; `None` inherits the global value.
        #[serde(default)]
        min_release_age: Option<u32>,
        /// Index whose simple API is consulted for the version.
        #[serde(default = "default_index_url")]
        index_url: String,
        /// Download template; it must contain `{version}`.
        download_url: String,
        /// Whether the template yields an sdist or a plain tarball.
        download_kind: DownloadKind,
    },
    /// Resolve a GitHub tag and build from a git checkout.
    GithubTagGit {
        /// Sdist build strategy.
        #[serde(default = "default_pep517")]
        build_sdist: Option<BuildSdist>,
        /// Release-age override; `None` inherits the global value.
        #[serde(default)]
        min_release_age: Option<u32>,
        /// Project URL, `https://github.com/org/repo`.
        project_url: String,
        /// Tag matcher with exactly one capture group.
        #[serde(default = "default_matcher")]
        matcher: String,
    },
    /// Resolve a GitHub tag and build from its source archive.
    GithubTagDownload {
        /// Sdist build strategy.
        #[serde(default = "default_pep517")]
        build_sdist: Option<BuildSdist>,
        /// Release-age override; `None` inherits the global value.
        #[serde(default)]
        min_release_age: Option<u32>,
        /// Project URL, `https://github.com/org/repo`.
        project_url: String,
        /// Tag matcher with exactly one capture group.
        #[serde(default = "default_matcher")]
        matcher: String,
    },
    /// Resolve a GitLab tag and build from a git checkout.
    GitlabTagGit {
        /// Sdist build strategy.
        #[serde(default = "default_pep517")]
        build_sdist: Option<BuildSdist>,
        /// Release-age override; `None` inherits the global value.
        #[serde(default)]
        min_release_age: Option<u32>,
        /// Project URL; the path may be nested under groups.
        project_url: String,
        /// Tag matcher with exactly one capture group.
        #[serde(default = "default_matcher")]
        matcher: String,
    },
    /// Resolve a GitLab tag and build from its source archive.
    GitlabTagDownload {
        /// Sdist build strategy.
        #[serde(default = "default_pep517")]
        build_sdist: Option<BuildSdist>,
        /// Release-age override; `None` inherits the global value.
        #[serde(default)]
        min_release_age: Option<u32>,
        /// Project URL; the path may be nested under groups.
        project_url: String,
        /// Tag matcher with exactly one capture group.
        #[serde(default = "default_matcher")]
        matcher: String,
    },
    /// The package has no source available; resolving or downloading fails.
    ///
    /// Declared with empty fields rather than as a unit variant so
    /// `deny_unknown_fields` also rejects stray fields for this profile.
    NotAvailable {},
}

impl Default for SourceResolver {
    fn default() -> Self {
        Self::PypiSdist {
            build_sdist: Some(BuildSdist::Tarball),
            min_release_age: None,
            index_url: DEFAULT_INDEX_URL.to_owned(),
        }
    }
}

impl SourceResolver {
    /// The provider name as written in a settings file.
    pub fn provider(&self) -> &'static str {
        match self {
            Self::PypiSdist { .. } => "pypi-sdist",
            Self::PypiPrebuilt { .. } => "pypi-prebuilt",
            Self::PypiDownload { .. } => "pypi-download",
            Self::GithubTagGit { .. } => "github-tag-git",
            Self::GithubTagDownload { .. } => "github-tag-download",
            Self::GitlabTagGit { .. } => "gitlab-tag-git",
            Self::GitlabTagDownload { .. } => "gitlab-tag-download",
            Self::NotAvailable {} => "not-available",
        }
    }

    /// The effective sdist build strategy, or `None` when the profile does not
    /// build from source.
    pub fn build_sdist(&self) -> Option<BuildSdist> {
        match self {
            Self::PypiSdist { build_sdist, .. }
            | Self::PypiPrebuilt { build_sdist, .. }
            | Self::PypiDownload { build_sdist, .. }
            | Self::GithubTagGit { build_sdist, .. }
            | Self::GithubTagDownload { build_sdist, .. }
            | Self::GitlabTagGit { build_sdist, .. }
            | Self::GitlabTagDownload { build_sdist, .. } => *build_sdist,
            Self::NotAvailable {} => None,
        }
    }

    /// The release-age override in days. `None` inherits the global value and
    /// `0` disables the cooldown for this package.
    pub fn min_release_age(&self) -> Option<u32> {
        match self {
            Self::PypiSdist {
                min_release_age, ..
            }
            | Self::PypiPrebuilt {
                min_release_age, ..
            }
            | Self::PypiDownload {
                min_release_age, ..
            }
            | Self::GithubTagGit {
                min_release_age, ..
            }
            | Self::GithubTagDownload {
                min_release_age, ..
            }
            | Self::GitlabTagGit {
                min_release_age, ..
            }
            | Self::GitlabTagDownload {
                min_release_age, ..
            } => *min_release_age,
            Self::NotAvailable {} => None,
        }
    }

    /// The kind of source this profile produces, or `None` for
    /// `not-available`.
    pub fn source_kind(&self) -> Option<SourceKind> {
        match self {
            Self::PypiSdist { .. } => Some(SourceKind::Sdist),
            Self::PypiPrebuilt { .. } => Some(SourceKind::PrebuiltWheel),
            Self::PypiDownload { download_kind, .. } => Some(match download_kind {
                DownloadKind::Sdist => SourceKind::Sdist,
                DownloadKind::Tarball => SourceKind::Tarball,
            }),
            Self::GithubTagGit { .. } | Self::GitlabTagGit { .. } => Some(SourceKind::GitCheckout),
            Self::GithubTagDownload { .. } | Self::GitlabTagDownload { .. } => {
                Some(SourceKind::Tarball)
            }
            Self::NotAvailable {} => None,
        }
    }

    /// Validate the profile against the fields it requires.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::PypiSdist { .. } | Self::PypiPrebuilt { .. } => Ok(()),
            Self::PypiDownload { download_url, .. } => {
                if !download_url.contains("{version}") {
                    bail!(
                        "download_url `{download_url}` must contain the `{{version}}` placeholder"
                    );
                }
                Ok(())
            }
            Self::GithubTagGit {
                project_url,
                matcher,
                ..
            }
            | Self::GithubTagDownload {
                project_url,
                matcher,
                ..
            } => {
                validate_project_url(project_url, ProjectHost::Github)?;
                validate_matcher(matcher)
            }
            Self::GitlabTagGit {
                project_url,
                matcher,
                ..
            }
            | Self::GitlabTagDownload {
                project_url,
                matcher,
                ..
            } => {
                validate_project_url(project_url, ProjectHost::Gitlab)?;
                validate_matcher(matcher)
            }
            Self::NotAvailable {} => Ok(()),
        }
    }
}

/// Which host rules a git project URL must follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectHost {
    /// `github.com` with exactly `org/repo`.
    Github,
    /// Any host, with any path depth.
    Gitlab,
}

/// Validate a git profile's `project_url`.
///
/// The URL must use https, name a host and a path, and not end in `.git`.
/// GitHub projects must be exactly `org/repo`.
fn validate_project_url(project_url: &str, rules: ProjectHost) -> Result<()> {
    let Some(rest) = project_url.strip_prefix("https://") else {
        bail!("project_url `{project_url}` must use the https scheme");
    };
    if rest.contains('?') || rest.contains('#') {
        bail!("project_url `{project_url}` must not carry a query or fragment");
    }
    let mut segments = rest.split('/');
    let host = segments.next().unwrap_or_default();
    if host.is_empty() || host.contains('@') || host.contains(char::is_whitespace) {
        bail!("project_url `{project_url}` must name a host");
    }
    let path: Vec<&str> = segments.collect();
    if path.is_empty() || path.iter().any(|segment| segment.is_empty()) {
        bail!("project_url `{project_url}` must name a project path");
    }
    if path.last().is_some_and(|segment| segment.ends_with(".git")) {
        bail!("project_url `{project_url}` must not end with .git");
    }
    match rules {
        ProjectHost::Github => {
            if !host.eq_ignore_ascii_case("github.com") {
                bail!("github project_url `{project_url}` must be on github.com");
            }
            if path.len() != 2 {
                bail!("github project_url `{project_url}` must name exactly org/repo");
            }
        }
        ProjectHost::Gitlab => {}
    }
    Ok(())
}

/// Validate that `matcher` is a pattern with exactly one capture group.
///
/// The pattern is not compiled here; the count follows Python's rules:
/// `(?:...)`, lookaheads, and lookbehinds do not capture, while `(...)`,
/// `(?P<name>...)`, and `(?<name>...)` do.
fn validate_matcher(matcher: &str) -> Result<()> {
    let groups = capture_group_count(matcher);
    if groups != 1 {
        bail!("matcher `{matcher}` must have exactly one capture group, found {groups}");
    }
    Ok(())
}

/// Count capturing groups in a regular-expression pattern.
fn capture_group_count(pattern: &str) -> usize {
    let characters: Vec<char> = pattern.chars().collect();
    let mut count = 0;
    let mut index = 0;
    let mut in_class = false;
    while index < characters.len() {
        match characters[index] {
            '\\' => {
                index += 2;
                continue;
            }
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '(' if !in_class => {
                if characters.get(index + 1) == Some(&'?') {
                    match characters.get(index + 2) {
                        Some('P') => count += 1,
                        Some('<')
                            if !matches!(characters.get(index + 3), Some('=') | Some('!')) =>
                        {
                            count += 1;
                        }
                        _ => {}
                    }
                } else {
                    count += 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    count
}

/// The source resolver for `package` under `variant`.
///
/// A variant-level `source:` wins over the package-level one, matching
/// fromager's precedence. `None` means the default `pypi-sdist` behavior.
pub fn configured_source<'a>(
    package: &'a PackageSettings,
    variant: &str,
) -> Option<&'a SourceResolver> {
    package
        .variants
        .get(variant)
        .and_then(|variant| variant.source.as_ref())
        .or(package.source.as_ref())
}

/// The effective source resolver for `package` under `variant`, falling back to
/// the default `pypi-sdist` profile.
pub fn effective_source(package: &PackageSettings, variant: &str) -> SourceResolver {
    configured_source(package, variant)
        .cloned()
        .unwrap_or_default()
}

fn default_tarball() -> Option<BuildSdist> {
    Some(BuildSdist::Tarball)
}

fn default_pep517() -> Option<BuildSdist> {
    Some(BuildSdist::Pep517)
}

fn default_index_url() -> String {
    DEFAULT_INDEX_URL.to_owned()
}

fn default_matcher() -> String {
    DEFAULT_MATCHER.to_owned()
}
