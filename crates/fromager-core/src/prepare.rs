//! Prepare stage: download and verify source distributions, unpack them,
//! read their build system, and create a build virtual environment.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use reqwest::header::LOCATION;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::config::{PackageSettings, Settings, is_plain_file_name, load_package_settings};
use crate::git;
use crate::graph::{BuildGraph, GRAPH_FILE, ReqType, read_graph};
use crate::index::{IndexClient, select_prebuilt_wheel_for_target_with_cooldown};
use crate::netrc::Netrc;
use crate::patchops::apply_sdist_patches_in;
use crate::plan::{
    Plan, PlanPackage, TargetSet, graph_key, read_plan, resolved_versions, verify_uv,
};
use crate::provenance::{self, UpstreamIdentity};
use crate::pytarget::PyTarget;
use crate::requirements::canonicalize;
use crate::source::{
    DownloadedSource, SourceKind, SourceRequest, effective_source, index_supports_upload_time,
    is_localhost_index,
};
use crate::tag::{GITHUB_API_VERSION, GITHUB_API_VERSION_HEADER, github_token};
use crate::unpack::unpack_archive;
use crate::uv::{
    UV_CACHE_DIR, filtered_parent_env, index_args_with_cache, installed_versions, uv_env_for_python,
};
use crate::vendor::vendor_rust;
use crate::wheel::{remove_stale_wheels_for_target, validate_wheel_metadata};

/// Name of the plan file read by the stage.
const PLAN_FILE: &str = "plan.lock";
/// Directory holding downloaded source archives.
const SDISTS_DIR: &str = "sdists";
/// Directory holding unpacked source trees.
const SOURCES_DIR: &str = "sources";
/// Directory holding build virtual environments.
const VENVS_DIR: &str = "venvs";
/// Directory holding per-package build metadata.
const BUILD_META_DIR: &str = "build-meta";
/// Flat directory of locally built wheels used as `--find-links`.
const INDEX_DIR: &str = "index";
/// Archive extensions understood by the unpack stage.
const SDIST_EXTENSIONS: [&str; 4] = [".tar.gz", ".tgz", ".tar", ".zip"];
/// Build requirements assumed when a source tree has no PEP 518 table.
const LEGACY_REQUIRES: &str = "setuptools>=40.8.0";
/// Build backend assumed when a source tree has no PEP 518 table.
const LEGACY_BACKEND: &str = "setuptools.build_meta:__legacy__";

/// The PEP 517 build system declared by a source tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildSystem {
    /// Requirements needed to run the build backend.
    pub requires: Vec<String>,
    /// Dotted path of the build backend implementation.
    pub backend: String,
}

/// Why a digest-verified download failed.
///
/// A caller that can fall back to another source must distinguish an integrity
/// failure from a transport failure, so a digest mismatch is never downgraded
/// to a retry.
#[derive(Debug)]
pub enum DownloadFailure {
    /// The content's digest did not match the expected digest.
    DigestMismatch {
        /// Digest the caller expected.
        expected: String,
        /// Digest the downloaded content produced.
        actual: String,
    },
    /// A request, status, or I/O failure.
    Transport(anyhow::Error),
}

impl std::fmt::Display for DownloadFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownloadFailure::DigestMismatch { expected, actual } => {
                write!(
                    formatter,
                    "sha256 mismatch: expected {expected}, actual {actual}"
                )
            }
            DownloadFailure::Transport(error) => write!(formatter, "{error:#}"),
        }
    }
}

impl std::error::Error for DownloadFailure {}

/// Build the HTTP client artifact downloads share.
///
/// Redirects are followed by [`download_and_hash`] rather than the client, so
/// a credential is re-evaluated per host and never forwarded to a redirect
/// target on another host.
fn download_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(crate::USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("building a download HTTP client cannot fail")
}

/// Hard cap on redirects for one download.
const MAX_DOWNLOAD_REDIRECTS: usize = 5;

/// Authentication bound to a download request's own URL host.
///
/// Every credential is scoped to the host it belongs to: the GitHub token goes
/// only to the configured API host, and each netrc entry only to its own
/// `machine` host. Because redirects are followed one hop at a time, a
/// credential is never forwarded to a target on another host.
#[derive(Clone, Default)]
pub(crate) struct DownloadAuth {
    /// GitHub API host allowed to receive `github_token`.
    github_api_host: Option<String>,
    /// Token sent to `github_api_host`.
    github_token: Option<String>,
    /// Netrc credentials, matched to each request URL's own host.
    netrc: Option<Netrc>,
}

/// Print the configuration without the token.
///
/// The derived `Debug` would print the token in a panic payload or a log line,
/// so it is always redacted.
impl std::fmt::Debug for DownloadAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DownloadAuth")
            .field("github_api_host", &self.github_api_host)
            .field("github_token", &self.github_token.as_ref().map(|_| "***"))
            .field("netrc", &self.netrc)
            .finish()
    }
}

impl DownloadAuth {
    /// No authentication.
    pub(crate) fn none() -> Self {
        Self::default()
    }

    /// The GitHub token from the environment, bound to `api_host`.
    pub(crate) fn github_from_env(api_host: String) -> Self {
        Self {
            github_api_host: Some(api_host),
            github_token: github_token(),
            netrc: None,
        }
    }

    /// An explicit GitHub token bound to `api_host`, for tests.
    #[cfg(test)]
    pub(crate) fn github(api_host: String, token: String) -> Self {
        Self {
            github_api_host: Some(api_host),
            github_token: Some(token),
            netrc: None,
        }
    }

    /// Netrc credentials, scoped to each request URL's own host.
    pub(crate) fn netrc(netrc: Netrc) -> Self {
        Self {
            netrc: Some(netrc),
            ..Self::default()
        }
    }
}

/// Attach the credentials `auth` allows for `url`'s host.
///
/// The GitHub token is attached only over https, so a redirect that downgrades
/// a same-host request to plain http never receives it. Netrc basic auth is
/// also https-only, with one exception: plain http is allowed for loopback
/// hosts (`localhost`, 127.0.0.0/8, ::1), which never leave the machine and
/// are how local cache/index servers authenticate in development and test
/// setups.
fn attach_auth(
    mut request: reqwest::RequestBuilder,
    url: &str,
    auth: &DownloadAuth,
) -> reqwest::RequestBuilder {
    let Some(parsed) = reqwest::Url::parse(url).ok() else {
        return request;
    };
    let https = parsed.scheme() == "https";
    let loopback = url_host_is_loopback(&parsed);
    if !https && !loopback {
        return request;
    }
    let Some(host) = parsed.host_str().map(str::to_owned) else {
        return request;
    };
    if https
        && let (Some(api_host), Some(token)) = (
            auth.github_api_host.as_deref(),
            auth.github_token.as_deref(),
        )
        && host.eq_ignore_ascii_case(api_host)
    {
        request = request
            .bearer_auth(token)
            .header(GITHUB_API_VERSION_HEADER, GITHUB_API_VERSION);
    }
    if let Some((login, password)) = auth
        .netrc
        .as_ref()
        .and_then(|netrc| netrc.credentials(&host))
    {
        request = request.basic_auth(login, Some(password));
    }
    request
}

/// True when `url`'s host is a loopback address (`localhost`, an IP in
/// 127.0.0.0/8, or ::1). Requests to such hosts never leave the machine.
pub(crate) fn url_host_is_loopback(url: &reqwest::Url) -> bool {
    match url.host_str() {
        Some(host) => {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        None => false,
    }
}

/// Download `url` to `dest`, verifying its SHA-256 digest.
///
/// The digest is computed while streaming. A mismatch removes the partially
/// written file and fails with both the expected and actual digests.
pub async fn download_with_digest(
    url: &str,
    expected_sha256: &str,
    dest: &Path,
) -> Result<PathBuf> {
    match download_checked(url, expected_sha256, dest).await {
        Ok(path) => Ok(path),
        Err(DownloadFailure::DigestMismatch { expected, actual }) => {
            bail!("sha256 mismatch for {url}: expected {expected}, actual {actual}");
        }
        Err(DownloadFailure::Transport(error)) => Err(error),
    }
}

/// Download `url` to `dest` without a known digest.
///
/// Used by a URL-template source, whose artifact is not the index sdist and so
/// has no published digest to verify against. The observed SHA-256 is logged
/// so the download can still be audited.
pub async fn download_unverified(url: &str, dest: &Path) -> Result<PathBuf> {
    download_unverified_with_auth(url, dest, &DownloadAuth::none()).await
}

/// [`download_unverified`] with an explicit, host-scoped authentication policy.
async fn download_unverified_with_auth(
    url: &str,
    dest: &Path,
    auth: &DownloadAuth,
) -> Result<PathBuf> {
    let client = download_client();
    let digest = download_and_hash(&client, url, dest, auth).await?;
    eprintln!("downloaded {url} (sha256 {digest})");
    Ok(dest.to_path_buf())
}

/// Download `url` to `dest`, verifying its SHA-256 digest and keeping an
/// integrity mismatch distinct from a transport failure.
///
/// A caller that can fall back to another source uses this instead of
/// [`download_with_digest`], so a downloaded digest mismatch stays fatal while
/// a network or status failure can become a rebuild.
pub async fn download_checked(
    url: &str,
    expected_sha256: &str,
    dest: &Path,
) -> std::result::Result<PathBuf, DownloadFailure> {
    download_checked_with_auth(url, expected_sha256, dest, &DownloadAuth::none()).await
}

/// [`download_checked`] with an explicit, host-scoped authentication policy.
pub(crate) async fn download_checked_with_auth(
    url: &str,
    expected_sha256: &str,
    dest: &Path,
    auth: &DownloadAuth,
) -> std::result::Result<PathBuf, DownloadFailure> {
    let client = download_client();
    match download_and_hash(&client, url, dest, auth).await {
        Ok(actual) if actual.eq_ignore_ascii_case(expected_sha256) => Ok(dest.to_path_buf()),
        Ok(actual) => {
            remove_partial(dest).await;
            Err(DownloadFailure::DigestMismatch {
                expected: expected_sha256.to_owned(),
                actual,
            })
        }
        Err(error) => {
            remove_partial(dest).await;
            Err(DownloadFailure::Transport(error))
        }
    }
}

/// Stream `url` into `dest` and return the hex-encoded digest of its content.
///
/// Redirects are followed one hop at a time so [`attach_auth`] re-evaluates
/// the host on every request and a credential never crosses to another host.
async fn download_and_hash(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    auth: &DownloadAuth,
) -> Result<String> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let mut current = url.to_owned();
    let mut redirects = 0;
    let mut response = loop {
        let request = attach_auth(client.get(&current), &current, auth);
        let response = request
            .send()
            .await
            .with_context(|| format!("requesting {current}"))?;
        if response.status().is_redirection() {
            ensure!(
                redirects < MAX_DOWNLOAD_REDIRECTS,
                "downloading {url} exceeded {MAX_DOWNLOAD_REDIRECTS} redirects"
            );
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .with_context(|| {
                    format!("the redirect from {current} carries no usable Location header")
                })?;
            current = reqwest::Url::parse(&current)
                .with_context(|| format!("parsing {current}"))?
                .join(location)
                .with_context(|| format!("resolving the redirect location `{location}`"))?
                .to_string();
            redirects += 1;
            continue;
        }
        break response
            .error_for_status()
            .with_context(|| format!("requesting {current}"))?;
    };
    let mut file = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("creating {}", dest.display()))?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("downloading {current}"))?
    {
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .with_context(|| format!("writing {}", dest.display()))?;
    }
    file.flush()
        .await
        .with_context(|| format!("writing {}", dest.display()))?;
    Ok(hex(&hasher.finalize()))
}

/// Remove a partially downloaded file, ignoring a missing file.
async fn remove_partial(dest: &Path) {
    let _ = tokio::fs::remove_file(dest).await;
}

/// Render bytes as lowercase hexadecimal.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Read the PEP 517 build system from `source_dir`.
///
/// A source tree without a `pyproject.toml` or without a `[build-system]`
/// table falls back to the legacy setuptools assumption.
pub fn read_build_system(source_dir: &Path) -> Result<BuildSystem> {
    let pyproject = source_dir.join("pyproject.toml");
    if !pyproject.exists() {
        return Ok(legacy_build_system());
    }
    let contents = fs::read_to_string(&pyproject)
        .with_context(|| format!("reading {}", pyproject.display()))?;
    let project: PyProject =
        toml::from_str(&contents).with_context(|| format!("parsing {}", pyproject.display()))?;
    let Some(table) = project.build_system else {
        return Ok(legacy_build_system());
    };
    Ok(BuildSystem {
        requires: table
            .requires
            .unwrap_or_else(|| vec![LEGACY_REQUIRES.to_owned()]),
        backend: table
            .build_backend
            .unwrap_or_else(|| LEGACY_BACKEND.to_owned()),
    })
}

/// The legacy setuptools build system assumed for plain source trees.
fn legacy_build_system() -> BuildSystem {
    BuildSystem {
        requires: vec![LEGACY_REQUIRES.to_owned()],
        backend: LEGACY_BACKEND.to_owned(),
    }
}

/// The `[build-system]` table of a `pyproject.toml`.
#[derive(Debug, Deserialize)]
struct PyProject {
    #[serde(default, rename = "build-system")]
    build_system: Option<BuildSystemTable>,
}

#[derive(Debug, Deserialize)]
struct BuildSystemTable {
    #[serde(default)]
    requires: Option<Vec<String>>,
    #[serde(default, rename = "build-backend")]
    build_backend: Option<String>,
}

/// Prepare every package of `work_dir/plan.lock`, in plan order.
///
/// When `settings_dir` is given, each package's settings select its source
/// profile and the legacy surface. When `patches_dir` is given, the patches of
/// each package are applied to its unpacked source tree before its build system
/// is read. Rust packages have their cargo dependencies vendored after patches
/// and before the build system is read.
pub async fn prepare(
    work_dir: &Path,
    settings: &Settings,
    settings_dir: Option<&Path>,
    patches_dir: Option<&Path>,
) -> Result<()> {
    prepare_with_cache(work_dir, settings, settings_dir, patches_dir, None).await
}

/// Prepare every package, with the remote wheel cache as an extra index for
/// build-requirement installs.
///
/// `cache_url` is the simple index rooted at the cache. It lets a build
/// requirement resolve from the cache before upstream, matching how the build
/// stage serves its own flat index first.
pub async fn prepare_with_cache(
    work_dir: &Path,
    settings: &Settings,
    settings_dir: Option<&Path>,
    patches_dir: Option<&Path>,
    cache_url: Option<&str>,
) -> Result<()> {
    let work_dir = std::path::absolute(work_dir)
        .with_context(|| format!("resolving work directory {}", work_dir.display()))?;
    let settings_dir = match settings_dir {
        Some(dir) => Some(
            std::path::absolute(dir)
                .with_context(|| format!("resolving settings directory {}", dir.display()))?,
        ),
        None => None,
    };
    let patches_dir = match patches_dir {
        Some(dir) => Some(
            std::path::absolute(dir)
                .with_context(|| format!("resolving patches directory {}", dir.display()))?,
        ),
        None => None,
    };
    verify_uv().await?;
    if patches_dir.is_some() {
        verify_patch().await?;
    }
    let plan = read_plan(&work_dir.join(PLAN_FILE))?;
    let targets = TargetSet::from_plan(&plan);
    for directory in [
        SDISTS_DIR,
        SOURCES_DIR,
        VENVS_DIR,
        BUILD_META_DIR,
        UV_CACHE_DIR,
        INDEX_DIR,
    ] {
        let directory = work_dir.join(directory);
        fs::create_dir_all(&directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    let graph_path = work_dir.join(GRAPH_FILE);
    let mut graph = if graph_path.exists() {
        read_graph(&graph_path)?
    } else {
        BuildGraph::from_plan(&plan)?
    };
    // `graph.json` does not serialize the planned set, so a resumed prepare
    // must restore it: the target-aware build-dependency variant selection in
    // `record_requirements` depends on it, exactly as in the build stage.
    graph.set_planned_from_plan(&plan);
    let context = PrepareContext {
        plan: &plan,
        targets,
        settings,
        settings_dir: settings_dir.as_deref(),
        patches_dir: patches_dir.as_deref(),
        cache_url,
    };
    for package in &plan.packages {
        prepare_package(&work_dir, package, &context, &mut graph)
            .await
            .with_context(|| format!("preparing {} {}", package.name, package.version))?;
        // Persist after every package so an interrupted prepare keeps the
        // build-system edges of the packages it already completed.
        graph.write_graph(&graph_path)?;
    }
    Ok(())
}

/// Verify the `patch` binary is available on PATH.
async fn verify_patch() -> Result<()> {
    let output = tokio::process::Command::new("patch")
        .arg("--version")
        .env_clear()
        .envs(filtered_parent_env())
        .output()
        .await
        .context("`patch` is required but was not found on PATH")?;
    ensure!(
        output.status.success(),
        "`patch --version` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Apply the patches of a package to `source_dir`.
///
/// Patches under `patches_dir/<canonical_name>/` apply to every version and
/// those under `patches_dir/<canonical_name>-<version>/` only to that version.
/// Each directory applies its `*.patch` files in sorted file-name order, and
/// name-scoped patches apply before version-scoped ones. A missing patches
/// directory is a no-op; a patch that fails to apply is an error naming the
/// patch file and the package. A local version is ignored when locating the
/// version-scoped directory, matching fromager.
///
/// Returns the number of patch files applied, which provenance records as the
/// count of the `patches:<n>` transformation.
pub fn apply_patches(
    patches_dir: Option<&Path>,
    source_dir: &Path,
    canonical_name: &str,
    version: &Version,
) -> Result<usize> {
    let Some(patches_dir) = patches_dir else {
        return Ok(0);
    };
    let version = version.clone().without_local();
    let directories = [
        patches_dir.join(canonical_name),
        patches_dir.join(format!("{canonical_name}-{version}")),
    ];
    let mut applied = 0;
    for directory in directories {
        for patch in patch_files(&directory)? {
            apply_patch(&patch, source_dir, canonical_name, &version)?;
            applied += 1;
        }
    }
    Ok(applied)
}

/// The `*.patch` files of `directory`, sorted by file name.
fn patch_files(directory: &Path) -> Result<Vec<PathBuf>> {
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let mut patches = Vec::new();
    for entry in
        fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))?
    {
        let path = entry
            .with_context(|| format!("reading {}", directory.display()))?
            .path();
        if path.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension == "patch")
        {
            patches.push(path);
        }
    }
    patches.sort();
    Ok(patches)
}

/// Apply one patch file to `source_dir` with `patch -p1 -f`.
fn apply_patch(patch: &Path, source_dir: &Path, package: &str, version: &Version) -> Result<()> {
    let output = std::process::Command::new("patch")
        .arg("-p1")
        .arg("-f")
        .arg("--input")
        .arg(patch)
        .current_dir(source_dir)
        .env_clear()
        .envs(filtered_parent_env())
        .output()
        .with_context(|| {
            format!(
                "running `patch` for {}; patch must be installed and on PATH",
                patch.display()
            )
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        output.status.success(),
        "applying patch {} to {package} {version} failed\nstdout: {}\nstderr: {}",
        patch.display(),
        stdout.trim(),
        stderr.trim()
    );
    Ok(())
}

/// Download and stage a planned package's source into `source_dir`.
///
/// The request carries the effective resolver's kind, so the kind is
/// authoritative instead of being inferred from the URL: a
/// `github-tag-download` archive stays a tarball even though its URL looks like
/// an sdist. A URL-template source downloads from its substituted template; an
/// index source reuses the digest-verified plan archive; a git tag source is
/// either cloned at its tag or downloaded as an archive with no published
/// digest. Prebuilt wheels are staged by [`stage_prebuilt_wheel`].
pub async fn stage_source(
    work_dir: &Path,
    package: &PlanPackage,
    source_dir: &Path,
    source: &SourceRequest,
) -> Result<DownloadedSource> {
    let id = stage_id(package);
    match source.kind {
        SourceKind::Sdist | SourceKind::Tarball => {
            if source.download_url.is_some() {
                stage_download(work_dir, package, source_dir, source, &id).await
            } else if source.unverified_download {
                // A tag archive has no published digest; the observed one is
                // logged by `download_unverified`. The flag comes from the
                // settings-derived profile, never from the plan's hash.
                stage_tag_archive(work_dir, package, source_dir, source, &id).await
            } else {
                stage_archive(work_dir, package, source_dir, source.kind, &id).await
            }
        }
        SourceKind::GitCheckout => {
            let (project_url, tag) = git::parse_git_url(&package.sdist_url)?;
            let expected = source.git_project_url.as_deref().with_context(|| {
                format!(
                    "the git source of {} {} carries no configured project_url",
                    package.name, package.version
                )
            })?;
            ensure!(
                project_url == expected,
                "the git source URL names {project_url}, but the configured project_url is {expected}"
            );
            git::stage_checkout(project_url, tag, source_dir).await?;
            let git_commit = git::head_commit(source_dir).await?;
            Ok(DownloadedSource {
                path: source_dir.to_path_buf(),
                kind: SourceKind::GitCheckout,
                observed_sha256: None,
                git_commit: Some(git_commit),
            })
        }
        SourceKind::PrebuiltWheel => bail!(
            "prebuilt wheels are staged by stage_prebuilt_wheel, not stage_source: cannot stage {} {}",
            package.name,
            package.version
        ),
    }
}

/// The staging id a standalone [`stage_source`] call uses for `package`.
///
/// A target-specific entry carries its target tag, so the two variants of a
/// divergent distribution never share an archive or unpack staging directory.
/// A shared entry keeps the plain id. `merge_targets` can emit a shared entry,
/// but `expand_shared_packages` turns every entry of a multi-target plan into a
/// per-target entry, so a shared entry survives only in a single-target plan.
/// There the plain id matches `TargetSet::work_id`, which suffixes only
/// multi-target or target-specific packages.
fn stage_id(package: &PlanPackage) -> String {
    match package.target {
        Some(target) => format!("{}-{}-{target}", package.name, package.version),
        None => format!("{}-{}", package.name, package.version),
    }
}

/// Download a git tag archive and unpack it into `source_dir`.
///
/// GitHub's `tarball_url` and GitLab's archive URL publish no digest, so the
/// download is unverified and its observed sha256 is logged. The plan URL must
/// name the configured provider host, so a tampered `plan.lock` cannot redirect
/// an unverified download. The file is always named
/// `{canonical_name}-{version}.tar.gz` (with the target suffix for a
/// target-specific entry); the URL's own filename is never trusted, because
/// GitHub's tarball URL does not even carry one.
async fn stage_tag_archive(
    work_dir: &Path,
    package: &PlanPackage,
    source_dir: &Path,
    source: &SourceRequest,
    id: &str,
) -> Result<DownloadedSource> {
    let expected_host = source.download_host.as_deref().with_context(|| {
        format!(
            "the unverified source of {} {} carries no configured provider host",
            package.name, package.version
        )
    })?;
    let host = crate::source::http_host(&package.sdist_url)?;
    ensure!(
        host.eq_ignore_ascii_case(expected_host),
        "the tag archive URL names host {host}, but the configured provider host is {expected_host}"
    );
    let file_name = format!("{id}.tar.gz");
    ensure!(
        is_plain_file_name(&file_name),
        "the tag archive destination `{file_name}` must be a plain file name"
    );
    let archive = work_dir.join(SDISTS_DIR).join(&file_name);
    // A GitHub tag archive comes from the API host and may need the token. The
    // auth policy is bound to that host, so a redirect to codeload or anywhere
    // else is fetched without it. GitLab archives carry no token.
    let auth = source
        .github_api_host
        .as_deref()
        .map_or_else(DownloadAuth::none, |api_host| {
            DownloadAuth::github_from_env(api_host.to_owned())
        });
    download_unverified_with_auth(&package.sdist_url, &archive, &auth).await?;
    let observed_sha256 = provenance::hash_file(&archive)?;
    unpack_into_source(work_dir, &archive, source_dir, id)?;
    Ok(DownloadedSource {
        path: archive,
        kind: SourceKind::Tarball,
        observed_sha256: Some(observed_sha256),
        git_commit: None,
    })
}

/// Download, verify, and unpack an archive source into `source_dir`.
async fn stage_archive(
    work_dir: &Path,
    package: &PlanPackage,
    source_dir: &Path,
    kind: SourceKind,
    id: &str,
) -> Result<DownloadedSource> {
    let extension = sdist_extension(&package.sdist_url)?;
    let archive = work_dir.join(SDISTS_DIR).join(format!("{id}{extension}"));
    download_with_digest(&package.sdist_url, &package.sdist_sha256, &archive).await?;
    let observed_sha256 = provenance::hash_file(&archive)?;
    unpack_into_source(work_dir, &archive, source_dir, id)?;
    Ok(DownloadedSource {
        path: archive,
        kind,
        observed_sha256: Some(observed_sha256),
        git_commit: None,
    })
}

/// Download a URL template's artifact and unpack it into `source_dir`.
///
/// The template download is not the index sdist, so it has no published digest
/// to verify; [`download_unverified`] streams it to disk and the safeness of
/// the extraction is enforced by [`unpack_archive`]. The settings-derived
/// template is the trust anchor for this digest-less download, so the plan's
/// URL must equal it exactly: a tampered `plan.lock` cannot redirect the
/// download to another host or path.
async fn stage_download(
    work_dir: &Path,
    package: &PlanPackage,
    source_dir: &Path,
    source: &SourceRequest,
    id: &str,
) -> Result<DownloadedSource> {
    let url = source
        .download_url
        .as_deref()
        .expect("a download request carries its URL");
    ensure!(
        package.sdist_url.as_str() == url,
        "the download of {} {} is configured as {url}, but the plan records {}",
        package.name,
        package.version,
        package.sdist_url
    );
    let file_name = match &source.destination_filename {
        Some(name) => name.clone(),
        None => format!("{id}{}", sdist_extension(url)?),
    };
    ensure!(
        is_plain_file_name(&file_name),
        "the download destination `{file_name}` must be a plain file name"
    );
    // The destination template decides the archive format, matching fromager
    // (which derives it from the final file name, not the URL).
    sdist_extension(&file_name)?;
    let archive = work_dir.join(SDISTS_DIR).join(&file_name);
    download_unverified(url, &archive).await?;
    let observed_sha256 = provenance::hash_file(&archive)?;
    unpack_into_source(work_dir, &archive, source_dir, id)?;
    Ok(DownloadedSource {
        path: archive,
        kind: source.kind,
        observed_sha256: Some(observed_sha256),
        git_commit: None,
    })
}

/// Unpack `archive` into `source_dir` through a fresh staging directory.
fn unpack_into_source(work_dir: &Path, archive: &Path, source_dir: &Path, id: &str) -> Result<()> {
    let staging = work_dir.join(format!(".unpack-{id}"));
    if staging.exists() {
        fs::remove_dir_all(&staging).with_context(|| format!("removing {}", staging.display()))?;
    }
    let unpacked = unpack_archive(archive, &staging)?;
    if source_dir.exists() {
        fs::remove_dir_all(source_dir)
            .with_context(|| format!("removing {}", source_dir.display()))?;
    }
    fs::rename(&unpacked, source_dir)
        .with_context(|| format!("moving {} to {}", unpacked.display(), source_dir.display()))?;
    fs::remove_dir(&staging).with_context(|| format!("removing {}", staging.display()))?;
    Ok(())
}

/// A prebuilt wheel staged into the flat index.
struct StagedPrebuilt {
    /// Path of the wheel in `work_dir/index`.
    path: PathBuf,
    /// URL the wheel was downloaded from.
    source_url: String,
}

/// Resolve, download, verify, and stage a prebuilt wheel.
///
/// Resolution queries the index's PEP 691 page for the package and selects the
/// wheel matching the canonical name, the exact version, and `target`'s accepted
/// tags. The download is digest-verified against the index's published
/// `sha256`, the wheel's `.dist-info/METADATA` entry is validated, and only then
/// does the wheel enter the flat index. A wheel that fails validation is
/// removed again.
async fn stage_prebuilt_wheel(
    work_dir: &Path,
    package: &PlanPackage,
    source: &SourceRequest,
    target: PyTarget,
) -> Result<StagedPrebuilt> {
    let canonical = canonicalize(&package.name);
    let index_url = source
        .index_url
        .as_deref()
        .with_context(|| format!("a prebuilt source needs an index URL for {canonical}"))?;
    let client = IndexClient::new(Vec::new());
    let body = client
        .fetch_project_page(index_url, &canonical)
        .await?
        .with_context(|| format!("project {canonical} was not found on {index_url}"))?;
    // The plan's version comes from the user's top-level exact pins, so the
    // plan-time pin exemption applies and no cooldown is passed here. The
    // cooldown-aware selector keeps one selection path, so a future non-exempt
    // requirement would enforce the policy without a second call site.
    let wheel = select_prebuilt_wheel_for_target_with_cooldown(
        &body,
        &canonical,
        &package.version,
        target,
        None,
        index_supports_upload_time(index_url),
        is_localhost_index(index_url),
    )
    .with_context(|| format!("selecting a prebuilt wheel from {index_url}"))?;
    ensure!(
        is_plain_file_name(&wheel.filename),
        "the index returned an unsafe wheel file name `{}`",
        wheel.filename
    );

    let index = work_dir.join(INDEX_DIR);
    fs::create_dir_all(&index).with_context(|| format!("creating {}", index.display()))?;
    // Download and validate under the wheel's real file name in a staging
    // directory first, so a failed refresh never removes a usable wheel that an
    // earlier run staged, and METADATA validation sees the final name.
    let staging_dir = work_dir.join(format!(".prebuilt-{}-{}", canonical, package.version));
    if staging_dir.exists() {
        fs::remove_dir_all(&staging_dir)
            .with_context(|| format!("removing {}", staging_dir.display()))?;
    }
    fs::create_dir_all(&staging_dir)
        .with_context(|| format!("creating {}", staging_dir.display()))?;
    let staged = staging_dir.join(&wheel.filename);
    if let Err(err) = download_with_digest(&wheel.url, &wheel.sha256, &staged).await {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err);
    }
    if let Err(err) = validate_wheel_metadata(&staged) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(err).with_context(|| {
            format!(
                "validating the prebuilt wheel {} for {canonical} {}",
                wheel.filename, package.version
            )
        });
    }
    // Keep another target's staged prebuilt wheel: only this target's earlier
    // wheel is stale.
    remove_stale_wheels_for_target(&index, &canonical, &package.version, target)?;
    let destination = index.join(&wheel.filename);
    fs::rename(&staged, &destination)
        .with_context(|| format!("moving {} to {}", staged.display(), destination.display()))?;
    fs::remove_dir_all(&staging_dir)
        .with_context(|| format!("removing {}", staging_dir.display()))?;
    Ok(StagedPrebuilt {
        path: destination,
        source_url: wheel.url,
    })
}

/// The per-run inputs shared by every package of one prepare invocation.
struct PrepareContext<'a> {
    /// Plan being prepared.
    plan: &'a Plan,
    /// Per-target build environments selected from the plan.
    targets: TargetSet,
    /// Global settings.
    settings: &'a Settings,
    /// Per-package settings directory, if configured.
    settings_dir: Option<&'a Path>,
    /// Patches directory, if configured.
    patches_dir: Option<&'a Path>,
    /// Remote wheel cache used as an extra index for build-requirement
    /// installs, if configured.
    cache_url: Option<&'a str>,
}

/// Download, unpack, and prepare the build environment of one package.
///
/// When the build system declares requirements, they are installed and recorded
/// as `build-system` edges of `graph`. A prebuilt package skips the whole build
/// path: its verified wheel is staged into the flat index and the graph node is
/// marked prebuilt.
async fn prepare_package(
    work_dir: &Path,
    package: &PlanPackage,
    context: &PrepareContext<'_>,
    graph: &mut BuildGraph,
) -> Result<()> {
    let targets = &context.targets;
    let target = targets.target_for(package);
    let id = targets.work_id(package);
    let canonical = canonicalize(&package.name);
    let package_settings = match context.settings_dir {
        Some(dir) => load_package_settings(dir, &canonical)?,
        None => PackageSettings::default(),
    };
    let resolver = effective_source(&package_settings, &context.settings.variant);
    resolver
        .ensure_available(&canonical)
        .with_context(|| format!("resolving the source of {canonical}"))?;
    let source = SourceRequest::for_package(
        &package_settings,
        &context.settings.variant,
        &package.version,
    )
    .with_context(|| format!("resolving the source of {canonical}"))?;
    let key = graph_key(package);

    if source.kind == SourceKind::PrebuiltWheel {
        let staged = stage_prebuilt_wheel(work_dir, package, &source, target)
            .await
            .with_context(|| format!("staging the prebuilt wheel for {canonical}"))?;
        graph.mark_prebuilt(&key, Some(&staged.source_url))?;
        println!(
            "found prebuilt wheel for {} {} at {}",
            canonical,
            package.version,
            staged.path.display()
        );
        return Ok(());
    }

    // A URL-template source downloads from a different URL than the plan
    // recorded; the graph keeps the URL actually used, as fromager does.
    if let Some(url) = &source.download_url {
        graph.set_download_url(&key, url)?;
    }

    let source_dir = work_dir.join(SOURCES_DIR).join(&id);
    let downloaded = stage_source(work_dir, package, &source_dir, &source).await?;

    // The legacy `build_dir` setting moves the root the backend and
    // `pyproject.toml` operations see, matching fromager's `pbi.build_dir`.
    let build_root = package_settings.build_root(&source_dir);
    ensure!(
        build_root.is_dir(),
        "the build_dir of {canonical} does not exist in the unpacked source tree: {}",
        build_root.display()
    );

    let patch_files = apply_patches(
        context.patches_dir,
        &source_dir,
        &package.name,
        &package.version,
    )?;

    // Declarative `sdist` patch operations run between the patch files and
    // cargo vendoring, so a pyproject edit is visible to the build-system read.
    // File operations stay rooted at the source tree; the pyproject edit
    // follows `build_dir`.
    let patch_ops = package_settings.patch_ops();
    let sdist_patch_ops = apply_sdist_patches_in(
        &patch_ops,
        &source_dir,
        &build_root,
        &package.name,
        &package.version,
    )
    .with_context(|| format!("applying the patch operations of {canonical}"))?;

    let vendored = vendor_rust(&build_root)?;

    let build_system = read_build_system(&build_root)?;

    let venv = work_dir.join(VENVS_DIR).join(&id);
    let python = target.uv_selector();
    create_venv(&venv, work_dir, &python).await?;
    if !build_system.requires.is_empty() {
        install_build_requires(
            &venv,
            &build_system.requires,
            work_dir,
            context.settings,
            &python,
            context.cache_url,
        )
        .await?;
        record_build_system_edges(
            graph,
            context.plan,
            package,
            &build_system,
            &venv,
            work_dir,
            target,
        )
        .await?;
    }

    let upstream = upstream_identity(package, &source, &downloaded);
    let sdist_filename = (source.kind != SourceKind::GitCheckout)
        .then(|| downloaded.path.file_name())
        .flatten()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    let metadata = BuildMetadata {
        name: package.name.clone(),
        version: package.version.to_string(),
        sdist_url: package.sdist_url.clone(),
        sdist_sha256: package.sdist_sha256.clone(),
        sdist_filename,
        build_system,
        upstream: Some(upstream),
        prepared_tree_sha256: Some(provenance::hash_tree(&source_dir)?),
        transformations: prepare_transformations(
            source.kind,
            patch_files,
            sdist_patch_ops,
            vendored,
        ),
    };
    let path = work_dir.join(BUILD_META_DIR).join(format!("{id}.json"));
    let contents = serde_json::to_string_pretty(&metadata).context("serializing build metadata")?;
    fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))
}

/// The upstream identity prepare records for a staged source.
///
/// The expected digest is present only when the provider published one for the
/// bytes prepare fetched; a URL-template download and a tag archive publish
/// none. A git checkout records its commit instead of a digest.
fn upstream_identity(
    package: &PlanPackage,
    source: &SourceRequest,
    downloaded: &DownloadedSource,
) -> UpstreamIdentity {
    let url = source
        .download_url
        .clone()
        .unwrap_or_else(|| package.sdist_url.clone());
    let expected_sha256 = if source.kind != SourceKind::GitCheckout
        && source.download_url.is_none()
        && !source.unverified_download
    {
        Some(package.sdist_sha256.clone()).filter(|digest| !digest.is_empty())
    } else {
        None
    };
    UpstreamIdentity {
        url,
        expected_sha256,
        observed_sha256: downloaded.observed_sha256.clone(),
        git_commit: downloaded.git_commit.clone(),
    }
}

/// The ordered transformation labels of the steps prepare ran.
///
/// The labels follow the plan: `unpack`, `patch:<n>`, `patch-ops:<n>`, and
/// `vendor`. A git checkout is not an unpack step, and a patch or
/// patch-operation count is omitted when no step of that kind applied.
fn prepare_transformations(
    source_kind: SourceKind,
    patch_files: usize,
    patch_ops: usize,
    vendored: bool,
) -> Vec<String> {
    let mut transformations = Vec::new();
    if source_kind != SourceKind::GitCheckout {
        transformations.push("unpack".to_owned());
    }
    if patch_files > 0 {
        transformations.push(format!("patch:{patch_files}"));
    }
    if patch_ops > 0 {
        transformations.push(format!("patch-ops:{patch_ops}"));
    }
    if vendored {
        transformations.push("vendor".to_owned());
    }
    transformations
}

/// Record the package's `[build-system] requires` as `build-system` edges.
///
/// A planned requirement resolves to the plan's version. An unplanned one
/// resolves to the version the install produced, read back from the venv with a
/// single `uv pip list` query, so its node never carries an empty version.
/// `target` selects the marker environment, so a target's `python_version`
/// marker never leaks into another target's build closure.
#[allow(clippy::too_many_arguments)]
async fn record_build_system_edges(
    graph: &mut BuildGraph,
    plan: &Plan,
    package: &PlanPackage,
    build_system: &BuildSystem,
    venv: &Path,
    work_dir: &Path,
    target: PyTarget,
) -> Result<()> {
    let mut resolved = resolved_versions(plan);
    let installed =
        installed_versions(&venv.join("bin/python"), work_dir, &target.uv_selector()).await?;
    for (name, version) in installed {
        resolved.entry(name).or_insert(version);
    }
    let parent_key = graph_key(package);
    graph.record_requirements(
        &parent_key,
        ReqType::BuildSystem,
        &build_system.requires,
        &resolved,
        target,
    )
}

/// Build metadata persisted for later stages.
#[derive(Debug, Serialize, Deserialize)]
pub struct BuildMetadata {
    /// Package name as it appears in the plan.
    pub name: String,
    /// Resolved version.
    pub version: String,
    /// URL of the downloaded source distribution.
    pub sdist_url: String,
    /// Hex-encoded SHA-256 digest of the source distribution.
    pub sdist_sha256: String,
    /// Actual file name of the archive prepare downloaded.
    ///
    /// A `destination_filename` template may name the archive after another
    /// distribution (the tensorflow/`tensorflow_cpu` shape), so finish cannot
    /// find it by the planned name alone. Absent for a git checkout and in
    /// metadata written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdist_filename: Option<String>,
    /// Build system declared by the source tree.
    pub build_system: BuildSystem,
    /// Upstream identity of the staged source.
    ///
    /// Absent in metadata written before provenance capture existed.
    #[serde(default)]
    pub upstream: Option<UpstreamIdentity>,
    /// Deterministic digest of the prepared source tree.
    #[serde(default)]
    pub prepared_tree_sha256: Option<String>,
    /// Ordered transformation labels of the steps prepare ran.
    #[serde(default)]
    pub transformations: Vec<String>,
}

/// Read the build metadata recorded by [`prepare`] for package `id`
/// (`{name}-{version}`).
///
/// The build stage uses it for the build-system requirement set it embeds in
/// the wheel and for the provenance lineage it records.
pub fn read_build_metadata(work_dir: &Path, id: &str) -> Result<BuildMetadata> {
    read_existing_build_metadata(work_dir, id)?
        .with_context(|| format!("missing build metadata for {id}; run prepare first"))
}

/// Read the build metadata recorded by [`prepare`], or `None` when prepare did
/// not run for this package.
///
/// The build stage's cache-reuse paths have no prepared source to read, so they
/// tolerate a missing file and fall back to the plan's upstream identity.
pub fn read_existing_build_metadata(work_dir: &Path, id: &str) -> Result<Option<BuildMetadata>> {
    let path = work_dir.join(BUILD_META_DIR).join(format!("{id}.json"));
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let metadata =
        serde_json::from_str(&contents).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(metadata))
}

/// Determine the archive extension from an sdist URL.
fn sdist_extension(url: &str) -> Result<&'static str> {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    SDIST_EXTENSIONS
        .iter()
        .find(|extension| path.ends_with(**extension))
        .copied()
        .with_context(|| format!("cannot determine the archive format of {url}"))
}

/// Create the build virtual environment for `venv` with the interpreter
/// `python` (a target selector such as `3.14` or `3.14t`).
///
/// `uv venv --python <selector>` resolves the selector to a system or uv-managed
/// interpreter. When neither exists and downloads are disabled, uv exits
/// immediately with "No interpreter found for Python X.Y in search path or
/// managed installations"; its stderr is surfaced here. With downloads enabled
/// uv installs a managed interpreter first, which needs network access.
async fn create_venv(venv: &Path, work_dir: &Path, python: &str) -> Result<()> {
    let output = venv_command(venv, work_dir, python)
        .output()
        .await
        .context("running `uv venv`; uv must be installed and on PATH")?;
    ensure!(
        output.status.success(),
        "`uv venv` for {} failed: {}",
        venv.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// The `uv venv` command with the target interpreter and the work-dir uv cache.
fn venv_command(venv: &Path, work_dir: &Path, python: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("uv");
    command
        .arg("venv")
        .arg("--clear")
        .arg("--python")
        .arg(python)
        .arg(venv)
        .current_dir(work_dir)
        .env_clear()
        .envs(uv_env_for_python(work_dir, false, python));
    command
}

/// Install the build-system requirements into `venv`.
async fn install_build_requires(
    venv: &Path,
    requires: &[String],
    work_dir: &Path,
    settings: &Settings,
    python: &str,
    cache_url: Option<&str>,
) -> Result<()> {
    let mut command = pip_install_command(venv, requires, work_dir, settings, python, cache_url);
    let output = command
        .output()
        .await
        .context("running `uv pip install`; uv must be installed and on PATH")?;
    ensure!(
        output.status.success(),
        "installing the build requirements of {} failed: {}",
        venv.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Build the `uv pip install` command for the build requirements.
///
/// The first configured index is uv's default index and the remaining ones are
/// extra indexes, so no unconfigured PyPI fallback is layered underneath. With
/// no indexes configured, index lookups are disabled entirely, unless a cache
/// URL is given, in which case the cache is the only index. `python` is the
/// target selector uv sees through `UV_PYTHON`.
#[allow(clippy::too_many_arguments)]
fn pip_install_command(
    venv: &Path,
    requires: &[String],
    work_dir: &Path,
    settings: &Settings,
    python: &str,
    cache_url: Option<&str>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("uv");
    command
        .arg("pip")
        .arg("install")
        .arg("--python")
        .arg(venv.join("bin/python"))
        .args(index_args_with_cache(settings, cache_url))
        .arg("--find-links")
        .arg(work_dir.join(INDEX_DIR))
        .args(requires)
        .current_dir(work_dir)
        .env_clear()
        .envs(uv_env_for_python(work_dir, false, python));
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IndexConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serve one canned response on `bind`, returning the base URL and the
    /// captured request head.
    async fn serve_once_response(
        bind: &str,
        status: &'static str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                match socket.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        request.extend_from_slice(&buffer[..read]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
            let mut head = format!("HTTP/1.1 {status}\r\n");
            for (name, value) in headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            ));
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.shutdown().await;
        });
        (format!("http://{address}"), receiver)
    }

    /// Whether the request head carries `name: value` (name case-insensitive).
    fn has_header(head: &str, name: &str, value: &str) -> bool {
        head.lines().any(|line| {
            let Some((key, rest)) = line.split_once(':') else {
                return false;
            };
            key.eq_ignore_ascii_case(name) && rest.trim() == value
        })
    }

    #[test]
    fn test_attach_auth_sends_credentials_only_over_https_to_the_bound_host() {
        // Arrange: a GitHub token bound to api.test and netrc credentials for
        // the same host.
        let client = download_client();
        let github = DownloadAuth::github("api.test".to_owned(), "gh-secret".to_owned());
        let netrc = DownloadAuth::netrc(Netrc::parse(
            "machine api.test login alice password s3cret\n",
        ));

        // Act: build the requests without sending them.
        let https_token = attach_auth(
            client.get("https://api.test/tarball"),
            "https://api.test/tarball",
            &github,
        )
        .build()
        .unwrap();
        let http_token = attach_auth(
            client.get("http://api.test/tarball"),
            "http://api.test/tarball",
            &github,
        )
        .build()
        .unwrap();
        let foreign_token = attach_auth(
            client.get("https://files.test/tarball"),
            "https://files.test/tarball",
            &github,
        )
        .build()
        .unwrap();
        let https_basic = attach_auth(
            client.get("https://api.test/tarball"),
            "https://api.test/tarball",
            &netrc,
        )
        .build()
        .unwrap();
        let http_basic = attach_auth(
            client.get("http://api.test/tarball"),
            "http://api.test/tarball",
            &netrc,
        )
        .build()
        .unwrap();
        let loopback_netrc = DownloadAuth::netrc(Netrc::parse(
            "machine 127.0.0.2 login blobuser password blobpass\n",
        ));
        let http_loopback_basic = attach_auth(
            client.get("http://127.0.0.2:8080/files/wheel"),
            "http://127.0.0.2:8080/files/wheel",
            &loopback_netrc,
        )
        .build()
        .unwrap();
        let http_loopback_token = attach_auth(
            client.get("http://127.0.0.1/tarball"),
            "http://127.0.0.1/tarball",
            &github,
        )
        .build()
        .unwrap();

        // Assert: credentials ride only on an https request to the bound host,
        // so a same-host scheme downgrade to plain http gets none. Netrc basic
        // auth is the one exception: plain http to a loopback host still
        // authenticates (local cache/index servers), while the GitHub token
        // never leaves https regardless of the host.
        assert_eq!(
            https_token.headers().get("authorization").unwrap(),
            "Bearer gh-secret"
        );
        assert!(http_token.headers().get("authorization").is_none());
        assert!(foreign_token.headers().get("authorization").is_none());
        assert_eq!(
            https_basic.headers().get("authorization").unwrap(),
            "Basic YWxpY2U6czNjcmV0"
        );
        assert!(http_basic.headers().get("authorization").is_none());
        assert_eq!(
            http_loopback_basic.headers().get("authorization").unwrap(),
            "Basic YmxvYnVzZXI6YmxvYnBhc3M="
        );
        assert!(http_loopback_token.headers().get("authorization").is_none());
    }

    #[tokio::test]
    async fn test_plain_http_redirect_never_receives_credentials() {
        // Arrange: the API host redirects the tarball download to a different
        // local host. Both are plain http, so the token must never be attached;
        // the redirect must still be followed. A full https mock is impractical
        // here, so `attach_auth` is exercised directly above for the scheme and
        // host guards.
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("archive.tar.gz");
        let body = b"archive bytes".to_vec();
        let (target, target_request) =
            serve_once_response("127.0.0.2:0", "200 OK", Vec::new(), body.clone()).await;
        let (redirect, redirect_request) = serve_once_response(
            "127.0.0.1:0",
            "302 Found",
            vec![("Location".to_owned(), format!("{target}/archive.tar.gz"))],
            Vec::new(),
        )
        .await;
        let api_host = reqwest::Url::parse(&redirect)
            .unwrap()
            .host_str()
            .unwrap()
            .to_owned();
        let auth = DownloadAuth::github(api_host, "gh-secret".to_owned());

        // Act
        download_unverified_with_auth(&format!("{redirect}/tarball"), &dest, &auth)
            .await
            .unwrap();

        // Assert: the redirect followed, and neither request saw the token.
        assert_eq!(tokio::fs::read(&dest).await.unwrap(), body);
        let first = redirect_request.await.unwrap();
        let second = target_request.await.unwrap();
        assert!(
            !has_header(&first, "authorization", "Bearer gh-secret"),
            "a plain http request must never receive the token, got:\n{first}"
        );
        assert!(
            !has_header(&second, "authorization", "Bearer gh-secret"),
            "a plain http redirect target must never receive the token, got:\n{second}"
        );
    }

    fn arguments(command: &tokio::process::Command) -> Vec<String> {
        command
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect()
    }

    fn settings_with_indexes(urls: &[&str]) -> Settings {
        Settings {
            indexes: urls
                .iter()
                .enumerate()
                .map(|(position, url)| IndexConfig {
                    name: format!("index{position}"),
                    url: (*url).to_owned(),
                })
                .collect(),
            ..Settings::default()
        }
    }

    #[test]
    fn test_git_source_records_the_commit_without_an_unpack_step() {
        // Arrange: a git checkout whose identity is its commit, with no
        // artifact digest and no unpack step.
        let package = PlanPackage {
            name: "demo".to_owned(),
            version: "1.0.0".parse().unwrap(),
            sdist_url: "git+https://github.com/org/repo@v1.0.0".to_owned(),
            sdist_sha256: String::new(),
            requires: Vec::new(),
            target: None,
        };
        let source = SourceRequest {
            kind: SourceKind::GitCheckout,
            index_url: None,
            download_url: None,
            destination_filename: None,
            git_project_url: Some("https://github.com/org/repo".to_owned()),
            unverified_download: false,
            download_host: None,
            github_api_host: None,
        };
        let downloaded = DownloadedSource {
            path: PathBuf::from("/work/sources/demo-1.0.0"),
            kind: SourceKind::GitCheckout,
            observed_sha256: None,
            git_commit: Some("abc123".to_owned()),
        };

        // Act
        let upstream = upstream_identity(&package, &source, &downloaded);
        let transformations = prepare_transformations(SourceKind::GitCheckout, 0, 0, false);

        // Assert: the commit is the identity, no digest is recorded, and the
        // transformations hold no unpack step.
        assert_eq!(upstream.url, "git+https://github.com/org/repo@v1.0.0");
        assert_eq!(upstream.git_commit.as_deref(), Some("abc123"));
        assert!(upstream.observed_sha256.is_none());
        assert!(upstream.expected_sha256.is_none());
        assert!(
            transformations.is_empty(),
            "a git checkout is not an unpack step, got {transformations:?}"
        );
    }

    #[test]
    fn test_pip_install_uses_first_index_as_default() {
        // Arrange
        let settings =
            settings_with_indexes(&["https://primary.test/simple/", "https://extra.test/simple/"]);

        // Act
        let command = pip_install_command(
            Path::new("/work/venvs/pkg-1.0"),
            &["setuptools>=61".to_owned()],
            Path::new("/work"),
            &settings,
            "3.12",
            None,
        );
        let arguments = arguments(&command);

        // Assert: the first index is the default, the second is extra, and
        // PyPI is not used implicitly.
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair[0] == "--default-index"
                    && pair[1] == "https://primary.test/simple/"),
            "the first configured index must be uv's default, got: {arguments:?}"
        );
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair[0] == "--index" && pair[1] == "https://extra.test/simple/"),
            "later configured indexes must be extra indexes, got: {arguments:?}"
        );
        assert!(
            !arguments
                .iter()
                .any(|argument| argument.contains("pypi.org")),
            "no implicit PyPI index may be used, got: {arguments:?}"
        );
    }

    #[test]
    fn test_pip_install_without_indexes_disables_index_lookup() {
        // Arrange
        let settings = settings_with_indexes(&[]);

        // Act
        let command = pip_install_command(
            Path::new("/work/venvs/pkg-1.0"),
            &["setuptools>=61".to_owned()],
            Path::new("/work"),
            &settings,
            "3.12",
            None,
        );
        let arguments = arguments(&command);

        // Assert
        assert!(
            arguments.iter().any(|argument| argument == "--no-index"),
            "an empty index list must disable index lookups, got: {arguments:?}"
        );
        assert!(
            !arguments
                .iter()
                .any(|argument| argument == "--default-index")
        );
    }

    #[test]
    fn test_venv_command_uses_the_target_interpreter_selector() {
        // Act: uv's version-only spelling for a free-threaded target.
        let command = venv_command(
            Path::new("/work/venvs/pkg-1.0-cp314t"),
            Path::new("/work"),
            "3.14t",
        );
        let arguments = arguments(&command);

        // Assert: `--python` names the target interpreter, not the ambient one.
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair[0] == "--python" && pair[1] == "3.14t"),
            "expected `--python 3.14t`, got: {arguments:?}"
        );
    }
}
