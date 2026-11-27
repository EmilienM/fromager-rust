//! Source-resolver profiles: how a package's source is acquired.
//!
//! Resolution and download may run in different commands, so only a version
//! and a self-contained download URL cross between them. [`ResolvedSource`]
//! carries that pair; [`DownloadedSource`] is what a download produces on disk.
//! The profile shapes mirror fromager's `SourceResolver` union, with one
//! divergence: the git tag matcher is a regular-expression string instead of a
//! Python import string (see `docs/adr/0007-source-providers.md`).

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use pep440_rs::Version;
use serde::{Deserialize, Serialize};

use crate::config::PackageSettings;
use crate::tag::{DEFAULT_GITHUB_API, percent_encode};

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
    ///
    /// The `build_sdist` hook does not run. Sdist requirements are still
    /// discovered, installed, and embedded, matching fromager, which gates
    /// only the build hook on the strategy.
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
    /// Observed SHA-256 digest of the downloaded artifact.
    ///
    /// Present for an archive or a prebuilt wheel; absent for a git checkout,
    /// whose identity is the checked-out commit instead.
    pub observed_sha256: Option<String>,
    /// Commit SHA of a git checkout, absent for an artifact download.
    pub git_commit: Option<String>,
}

/// A source-resolver profile, discriminated on `provider:`.
///
/// Unknown fields are rejected so a typo in a settings file fails loudly. An
/// explicit profile is mutually exclusive with the legacy source settings at
/// both levels; `PackageSettings::validate` enforces it.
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
        /// GitHub API base URL; defaults to `https://api.github.com`.
        ///
        /// The override exists for GitHub Enterprise and hermetic tests. The
        /// default is used when the field is absent.
        #[serde(default)]
        api_url: Option<String>,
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
        /// GitHub API base URL; defaults to `https://api.github.com`.
        #[serde(default)]
        api_url: Option<String>,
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
        /// GitLab API base URL; defaults to the project URL's scheme and host.
        ///
        /// The override exists for reverse-proxy deployments and hermetic
        /// tests.
        #[serde(default)]
        api_url: Option<String>,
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
        /// GitLab API base URL; defaults to the project URL's scheme and host.
        #[serde(default)]
        api_url: Option<String>,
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

    /// The index a PyPI profile consults, if it consults one.
    pub fn index_url(&self) -> Option<&str> {
        match self {
            Self::PypiSdist { index_url, .. }
            | Self::PypiPrebuilt { index_url, .. }
            | Self::PypiDownload { index_url, .. } => Some(index_url),
            _ => None,
        }
    }

    /// The download URL template of a `pypi-download` profile.
    pub fn download_url(&self) -> Option<&str> {
        match self {
            Self::PypiDownload { download_url, .. } => Some(download_url),
            _ => None,
        }
    }

    /// The concrete URL a `pypi-download` template produces for `version`.
    ///
    /// The substituted version is URL-encoded, so a local version such as
    /// `1.0+cu118` cannot change the URL's meaning.
    pub fn substituted_download_url(&self, version: &Version) -> Option<String> {
        self.download_url()
            .map(|template| substitute_url_version(template, version))
    }

    /// Fail when the profile declares the package unavailable.
    ///
    /// The message names `package`, so a `not-available` package fails clearly
    /// at both plan and prepare time, matching fromager's resolver.
    pub fn ensure_available(&self, package: &str) -> Result<()> {
        if matches!(self, Self::NotAvailable {}) {
            bail!("package {package} is not available");
        }
        Ok(())
    }

    /// The git project URL of a git tag profile.
    pub fn project_url(&self) -> Option<&str> {
        match self {
            Self::GithubTagGit { project_url, .. }
            | Self::GithubTagDownload { project_url, .. }
            | Self::GitlabTagGit { project_url, .. }
            | Self::GitlabTagDownload { project_url, .. } => Some(project_url),
            _ => None,
        }
    }

    /// Whether the provider can report candidate upload times.
    ///
    /// GitLab tags carry both tag and commit timestamps and the GitHub tags API
    /// carries no date. A PEP 691 index reports `upload-time` only when its
    /// server chooses to, so only the `pypi.org` host is trusted to report it;
    /// mirrors and caches are not.
    pub fn supports_upload_time(&self) -> bool {
        match self {
            Self::GithubTagGit { .. } | Self::GithubTagDownload { .. } => false,
            Self::GitlabTagGit { .. } | Self::GitlabTagDownload { .. } => true,
            Self::PypiSdist { index_url, .. }
            | Self::PypiPrebuilt { index_url, .. }
            | Self::PypiDownload { index_url, .. } => index_supports_upload_time(index_url),
            Self::NotAvailable {} => false,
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
                api_url,
                matcher,
                ..
            }
            | Self::GithubTagDownload {
                project_url,
                api_url,
                matcher,
                ..
            } => {
                validate_project_url(project_url, ProjectHost::Github)?;
                if let Some(api_url) = api_url {
                    validate_api_url(api_url)?;
                }
                validate_matcher(matcher)
            }
            Self::GitlabTagGit {
                project_url,
                api_url,
                matcher,
                ..
            }
            | Self::GitlabTagDownload {
                project_url,
                api_url,
                matcher,
                ..
            } => {
                validate_project_url(project_url, ProjectHost::Gitlab)?;
                if let Some(api_url) = api_url {
                    validate_api_url(api_url)?;
                }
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
    /// Any host with at least two path segments.
    Gitlab,
}

/// A parsed, validated https git project URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectUrl {
    /// Scheme and host, such as `https://gitlab.example`.
    server: String,
    /// Host without the scheme.
    host: String,
    /// Path segments, such as `["group", "repo"]`.
    segments: Vec<String>,
}

impl ProjectUrl {
    /// Parse a project URL that uses https with a host and a project path.
    ///
    /// A query, fragment, empty segment, `.`/`..` segment, or `.git` suffix is
    /// rejected, so the URL is safe to turn into API and archive URLs.
    pub fn parse(project_url: &str) -> Result<Self> {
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
        if path.iter().any(|segment| matches!(*segment, "." | "..")) {
            bail!("project_url `{project_url}` must not contain `.` or `..` segments");
        }
        Ok(Self {
            server: format!("https://{host}"),
            host: host.to_owned(),
            segments: path.into_iter().map(ToOwned::to_owned).collect(),
        })
    }

    /// Scheme and host, such as `https://gitlab.example`.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// Host without the scheme.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Path segments, such as `["group", "repo"]`.
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// The path joined with `/`, such as `group/repo`.
    pub fn path(&self) -> String {
        self.segments.join("/")
    }

    /// The last path segment, which names the repository.
    pub fn repo_name(&self) -> &str {
        self.segments.last().map(String::as_str).unwrap_or_default()
    }

    /// How many path segments the project path has.
    pub fn depth(&self) -> usize {
        self.segments.len()
    }
}

/// Validate a git profile's `project_url`.
///
/// The URL must use https, name a host and a project path, and not end in
/// `.git`. GitHub projects must be exactly `org/repo`; GitLab projects must be
/// nested under at least one group (`group/repo`), matching GitLab's project
/// namespace model.
fn validate_project_url(project_url: &str, rules: ProjectHost) -> Result<()> {
    let parsed = ProjectUrl::parse(project_url)?;
    match rules {
        ProjectHost::Github => {
            if !parsed.host().eq_ignore_ascii_case("github.com") {
                bail!("github project_url `{project_url}` must be on github.com");
            }
            if parsed.depth() != 2 {
                bail!("github project_url `{project_url}` must name exactly org/repo");
            }
        }
        ProjectHost::Gitlab => {
            if parsed.depth() < 2 {
                bail!(
                    "gitlab project_url `{project_url}` must name at least two path segments, such as group/repo"
                );
            }
        }
    }
    Ok(())
}

/// Validate a GitHub API base URL.
///
/// http is accepted alongside https so a local mock can stand in for the API in
/// hermetic tests; production deployments use `https://api.github.com`.
fn validate_api_url(api_url: &str) -> Result<()> {
    let rest = api_url
        .strip_prefix("https://")
        .or_else(|| api_url.strip_prefix("http://"));
    let Some(rest) = rest else {
        bail!("api_url `{api_url}` must use the http or https scheme");
    };
    if rest.is_empty() || rest.contains(char::is_whitespace) {
        bail!("api_url `{api_url}` must name a host");
    }
    if api_url.contains('?') || api_url.contains('#') {
        bail!("api_url `{api_url}` must not carry a query or fragment");
    }
    Ok(())
}

/// Host (including any port) of an absolute http(s) URL.
///
/// Userinfo is stripped, so `https://user@host/path` names `host`. The helper
/// is used to bind a plan's archive URL to the configured provider host.
pub(crate) fn http_host(url: &str) -> Result<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .with_context(|| format!("URL `{url}` must use the http or https scheme"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() {
        bail!("URL `{url}` must name a host");
    }
    Ok(host)
}

/// Host whose PEP 691 API reliably reports upload timestamps.
const PYPI_HOST: &str = "pypi.org";
/// Hostnames treated as a trusted local index.
const LOCALHOST_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// Whether `index_url` names the `pypi.org` host, the only index assumed to
/// report PEP 691 upload timestamps.
pub fn index_supports_upload_time(index_url: &str) -> bool {
    http_host(index_url)
        .map(|host| host_without_port(host).eq_ignore_ascii_case(PYPI_HOST))
        .unwrap_or(false)
}

/// Whether `index_url` names a trusted localhost index.
///
/// A local index serves packages built earlier in the same run and never
/// reports timestamps, so the cooldown treats it as trusted.
pub fn is_localhost_index(index_url: &str) -> bool {
    http_host(index_url)
        .map(|host| {
            let host = host_without_port(host);
            LOCALHOST_HOSTS
                .iter()
                .any(|name| host.eq_ignore_ascii_case(name))
        })
        .unwrap_or(false)
}

/// The host part of a URL authority, without a port or IPv6 brackets.
fn host_without_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    host.split(':').next().unwrap_or(host)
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
/// fromager's precedence. `None` means the legacy settings or the default
/// `pypi-sdist` behavior.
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

/// The effective source resolver for `package` under `variant`.
///
/// Precedence: an explicit variant-level `source:`, then the package-level
/// `source:`, then the legacy settings (mapped onto the equivalent provider),
/// then the default `pypi-sdist` profile.
pub fn effective_source(package: &PackageSettings, variant: &str) -> SourceResolver {
    if let Some(source) = configured_source(package, variant) {
        return source.clone();
    }
    legacy_source(package, variant).unwrap_or_default()
}

/// Map the legacy settings onto a provider profile.
///
/// The legacy surface the fondue corpus uses is:
///
/// - a variant with `pre_built: true` or a `wheel_server_url` resolves a
///   prebuilt wheel from that index, which becomes `pypi-prebuilt`;
/// - a `download_source.url` template becomes `pypi-download`, resolving the
///   version from `resolver_dist.sdist_server_url` (or PyPI) and downloading
///   the template;
/// - a `resolver_dist` that only overrides the index or the cooldown becomes
///   the default `pypi-sdist` with those overrides.
///
/// `include_sdists`, `include_wheels`, and `ignore_platform` do not select a
/// provider here; plan-time provider resolution reads them from the package's
/// `resolver_dist` to decide which index files are candidates.
fn legacy_source(package: &PackageSettings, variant: &str) -> Option<SourceResolver> {
    let variant_settings = package.variants.get(variant);
    let pre_built = variant_settings
        .and_then(|settings| settings.pre_built)
        .unwrap_or(false);
    let wheel_server_url =
        variant_settings.and_then(|settings| settings.wheel_server_url.as_deref());
    let resolver_dist = package.resolver_dist.as_ref();
    let min_release_age = resolver_dist.and_then(|resolver| resolver.min_release_age);

    if pre_built || wheel_server_url.is_some() {
        return Some(SourceResolver::PypiPrebuilt {
            build_sdist: None,
            min_release_age,
            index_url: wheel_server_url.unwrap_or(DEFAULT_INDEX_URL).to_owned(),
        });
    }

    let index_url = resolver_dist
        .and_then(|resolver| resolver.sdist_server_url.clone())
        .unwrap_or_else(|| DEFAULT_INDEX_URL.to_owned());

    if let Some(template) = package
        .download_source
        .as_ref()
        .and_then(|download| download.url.as_deref())
    {
        return Some(SourceResolver::PypiDownload {
            build_sdist: Some(BuildSdist::Tarball),
            min_release_age,
            index_url,
            download_url: normalize_template(template),
            download_kind: DownloadKind::Sdist,
        });
    }

    if resolver_dist.is_some_and(|resolver| {
        resolver.sdist_server_url.is_some() || resolver.min_release_age.is_some()
    }) {
        return Some(SourceResolver::PypiSdist {
            build_sdist: Some(BuildSdist::Tarball),
            min_release_age,
            index_url,
        });
    }
    None
}

/// Normalize a legacy URL template to the provider's `{version}` form.
fn normalize_template(template: &str) -> String {
    template.replace("${version}", "{version}")
}

/// Substitute the resolved version into a URL or file-name template.
///
/// Both the legacy `${version}` form and the provider `{version}` form are
/// understood, along with the f-string component forms `{version.major}`,
/// `{version.minor}`, and `{version.patch}` (and `{version.micro}`, Python
/// packaging's name for the patch component). A missing release component
/// substitutes as `0`, matching packaging. The substituted text is not
/// URL-encoded; use [`substitute_url_version`] for a URL template.
pub fn substitute_version(template: &str, version: &Version) -> String {
    substitute(template, version, false)
}

/// Substitute the resolved version into a URL template, percent-encoding the
/// substituted values.
///
/// A PEP 440 version can contain characters that are unsafe or ambiguous in a
/// URL path, such as `+` in a local version (`1.0+cu118`) and `!` in an epoch
/// (`1!2.0`). Those characters are percent-encoded so the server receives the
/// literal version; unreserved characters (letters, digits, `.`, `-`, `_`, `~`)
/// are left as-is.
pub fn substitute_url_version(template: &str, version: &Version) -> String {
    substitute(template, version, true)
}

/// Replace every supported version placeholder in `template`.
fn substitute(template: &str, version: &Version, encode: bool) -> String {
    let release = version.release();
    let component = |index: usize| release.get(index).copied().unwrap_or(0).to_string();
    let full = version.to_string();
    let substitutions = [
        ("{version.major}", component(0)),
        ("{version.minor}", component(1)),
        ("{version.patch}", component(2)),
        ("{version.micro}", component(2)),
        ("${version}", full.clone()),
        ("{version}", full),
    ];
    let mut result = template.to_owned();
    // Attribute forms come first: `{version}` is a prefix of
    // `{version.major}`, so replacing the plain form first would leave a
    // dangling `.major}` behind. `${version}` precedes `{version}` for the
    // same reason.
    for (placeholder, value) in substitutions {
        let value = if encode {
            percent_encode(&value)
        } else {
            value
        };
        result = result.replace(placeholder, &value);
    }
    result
}

/// What the prepare stage needs to know about a package's effective source.
///
/// The kind comes from the effective [`SourceResolver`] and is authoritative,
/// rather than re-derived from the download URL: a `github-tag-download`
/// archive is a tarball even though its URL looks like an sdist, and a
/// `pypi-prebuilt` package has a wheel URL even when the plan recorded an
/// sdist. Passing this value into the stage keeps the graph and build-order
/// parity files free of a new field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceRequest {
    /// How prepare should stage the source.
    pub kind: SourceKind,
    /// Index a PyPI profile consults.
    pub index_url: Option<String>,
    /// Concrete download URL of a URL-template source, version substituted.
    pub download_url: Option<String>,
    /// Concrete destination file name of a URL-template download.
    pub destination_filename: Option<String>,
    /// Project URL a git-checkout source must name.
    ///
    /// The plan carries `git+{project_url}@{tag}`; prepare checks the parsed
    /// project against this configured value so a tampered plan cannot
    /// redirect the clone.
    pub git_project_url: Option<String>,
    /// Whether the provider publishes no digest for its artifact.
    ///
    /// A git tag archive has no digest in either API, and a `pypi-download`
    /// template names an arbitrary artifact rather than the index sdist, so
    /// neither has a published digest. The flag comes from the
    /// settings-derived profile, never from an empty hash in the plan, so a
    /// tampered `plan.lock` cannot opt an ordinary source into the unverified
    /// path.
    pub unverified_download: bool,
    /// Host an unverified archive URL must name.
    ///
    /// It binds the plan URL to the configured provider: GitHub's API host for
    /// `github-tag-download`, or the project server for `gitlab-tag-download`.
    /// A mismatched host is rejected before downloading. A `pypi-download`
    /// template names an arbitrary host chosen in settings, so it is bound by
    /// exact URL instead (see [`download_url`](Self::download_url)); this field
    /// stays `None` there.
    pub download_host: Option<String>,
    /// GitHub API host whose tarball download may carry the GitHub token.
    ///
    /// Set only for `github-tag-download`. The token is sent to this exact host
    /// and never to a redirect target on another host. Every other provider
    /// leaves it `None`, so a GitLab or URL-template download never sees it.
    pub github_api_host: Option<String>,
}

impl SourceRequest {
    /// Build the request for `package` under `variant` at `version`.
    pub fn for_package(
        package: &PackageSettings,
        variant: &str,
        version: &Version,
    ) -> Result<Self> {
        let source = effective_source(package, variant);
        // Explicit profiles are validated at load time; this also covers a
        // profile produced by the legacy mapping.
        source.validate().with_context(|| {
            format!("validating the effective source under variant `{variant}`")
        })?;
        let kind = source.source_kind().with_context(|| {
            format!(
                "the package has no available source under variant `{variant}` (provider `{}`)",
                source.provider()
            )
        })?;
        let download_url = source.substituted_download_url(version);
        let destination_filename = match &source {
            SourceResolver::PypiDownload { .. } => package
                .download_source
                .as_ref()
                .and_then(|download| download.destination_filename.as_deref())
                .map(|template| substitute_version(template, version)),
            _ => None,
        };
        let unverified_download = matches!(
            source,
            SourceResolver::PypiDownload { .. }
                | SourceResolver::GithubTagDownload { .. }
                | SourceResolver::GitlabTagDownload { .. }
        );
        let github_api_host = match &source {
            SourceResolver::GithubTagDownload { api_url, .. } => {
                Some(http_host(api_url.as_deref().unwrap_or(DEFAULT_GITHUB_API))?.to_owned())
            }
            _ => None,
        };
        let download_host = match &source {
            SourceResolver::GithubTagDownload { .. } => github_api_host.clone(),
            SourceResolver::GitlabTagDownload { project_url, .. } => {
                Some(ProjectUrl::parse(project_url)?.host().to_owned())
            }
            _ => None,
        };
        Ok(Self {
            kind,
            index_url: source.index_url().map(str::to_owned),
            download_url,
            destination_filename,
            git_project_url: source.project_url().map(str::to_owned),
            unverified_download,
            download_host,
            github_api_host,
        })
    }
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
