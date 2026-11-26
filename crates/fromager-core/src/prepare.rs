//! Prepare stage: download and verify source distributions, unpack them,
//! read their build system, and create a build virtual environment.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::config::Settings;
use crate::graph::{BuildGraph, GRAPH_FILE, ReqType, read_graph};
use crate::plan::{Plan, PlanPackage, read_plan, resolved_versions, verify_uv};
use crate::requirements::canonicalize;
use crate::source::{DownloadedSource, SourceKind};
use crate::unpack::unpack_archive;
use crate::uv::{
    UV_CACHE_DIR, filtered_parent_env, index_args_with_cache, installed_versions, uv_env,
};
use crate::vendor::vendor_rust;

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
    let client = reqwest::Client::new();
    match download_and_hash(&client, url, dest).await {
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
async fn download_and_hash(client: &reqwest::Client, url: &str, dest: &Path) -> Result<String> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    let mut response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("requesting {url}"))?
        .error_for_status()
        .with_context(|| format!("requesting {url}"))?;
    let mut file = tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("creating {}", dest.display()))?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("downloading {url}"))?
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
/// When `patches_dir` is given, the patches of each package are applied to its
/// unpacked source tree before its build system is read. Rust packages have
/// their cargo dependencies vendored after patches and before the build system
/// is read.
pub async fn prepare(
    work_dir: &Path,
    settings: &Settings,
    patches_dir: Option<&Path>,
) -> Result<()> {
    prepare_with_cache(work_dir, settings, patches_dir, None).await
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
    patches_dir: Option<&Path>,
    cache_url: Option<&str>,
) -> Result<()> {
    let work_dir = std::path::absolute(work_dir)
        .with_context(|| format!("resolving work directory {}", work_dir.display()))?;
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
    for package in &plan.packages {
        prepare_package(
            &work_dir,
            package,
            &plan,
            settings,
            patches_dir.as_deref(),
            cache_url,
            &mut graph,
        )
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
pub fn apply_patches(
    patches_dir: Option<&Path>,
    source_dir: &Path,
    canonical_name: &str,
    version: &Version,
) -> Result<()> {
    let Some(patches_dir) = patches_dir else {
        return Ok(());
    };
    let version = version.clone().without_local();
    let directories = [
        patches_dir.join(canonical_name),
        patches_dir.join(format!("{canonical_name}-{version}")),
    ];
    for directory in directories {
        for patch in patch_files(&directory)? {
            apply_patch(&patch, source_dir, canonical_name, &version)?;
        }
    }
    Ok(())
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
/// The download kind comes from the self-contained URL produced by resolution,
/// so the resolve and download steps can run in separate commands. Archive
/// kinds reuse the digest-verified unpack path. Git checkouts and prebuilt
/// wheels are staged by later tasks and currently fail with an actionable
/// error instead of silently downloading something unusable.
pub async fn stage_source(
    work_dir: &Path,
    package: &PlanPackage,
    source_dir: &Path,
) -> Result<DownloadedSource> {
    let kind = SourceKind::from_url(&package.sdist_url)?;
    match kind {
        SourceKind::Sdist | SourceKind::Tarball => {
            stage_archive(work_dir, package, source_dir, kind).await
        }
        SourceKind::GitCheckout => bail!(
            "git checkout sources are not implemented yet: cannot stage {} {}",
            package.name,
            package.version
        ),
        SourceKind::PrebuiltWheel => bail!(
            "prebuilt wheel sources are not implemented yet: cannot stage {} {}",
            package.name,
            package.version
        ),
    }
}

/// Download, verify, and unpack an archive source into `source_dir`.
async fn stage_archive(
    work_dir: &Path,
    package: &PlanPackage,
    source_dir: &Path,
    kind: SourceKind,
) -> Result<DownloadedSource> {
    let id = format!("{}-{}", package.name, package.version);
    let extension = sdist_extension(&package.sdist_url)?;
    let archive = work_dir.join(SDISTS_DIR).join(format!("{id}{extension}"));
    download_with_digest(&package.sdist_url, &package.sdist_sha256, &archive).await?;

    let staging = work_dir.join(format!(".unpack-{id}"));
    if staging.exists() {
        fs::remove_dir_all(&staging).with_context(|| format!("removing {}", staging.display()))?;
    }
    let unpacked = unpack_archive(&archive, &staging)?;
    if source_dir.exists() {
        fs::remove_dir_all(source_dir)
            .with_context(|| format!("removing {}", source_dir.display()))?;
    }
    fs::rename(&unpacked, source_dir)
        .with_context(|| format!("moving {} to {}", unpacked.display(), source_dir.display()))?;
    fs::remove_dir(&staging).with_context(|| format!("removing {}", staging.display()))?;
    Ok(DownloadedSource {
        path: archive,
        kind,
    })
}

/// Download, unpack, and prepare the build environment of one package.
///
/// When the build system declares requirements, they are installed and recorded
/// as `build-system` edges of `graph`.
async fn prepare_package(
    work_dir: &Path,
    package: &PlanPackage,
    plan: &Plan,
    settings: &Settings,
    patches_dir: Option<&Path>,
    cache_url: Option<&str>,
    graph: &mut BuildGraph,
) -> Result<()> {
    let id = format!("{}-{}", package.name, package.version);
    let source_dir = work_dir.join(SOURCES_DIR).join(&id);
    stage_source(work_dir, package, &source_dir).await?;

    apply_patches(patches_dir, &source_dir, &package.name, &package.version)?;

    vendor_rust(&source_dir)?;

    let build_system = read_build_system(&source_dir)?;

    let venv = work_dir.join(VENVS_DIR).join(&id);
    create_venv(&venv, work_dir, settings).await?;
    if !build_system.requires.is_empty() {
        install_build_requires(&venv, &build_system.requires, work_dir, settings, cache_url)
            .await?;
        record_build_system_edges(
            graph,
            plan,
            package,
            &build_system,
            &venv,
            work_dir,
            settings,
        )
        .await?;
    }

    let metadata = BuildMetadata {
        name: package.name.clone(),
        version: package.version.to_string(),
        sdist_url: package.sdist_url.clone(),
        sdist_sha256: package.sdist_sha256.clone(),
        build_system,
    };
    let path = work_dir.join(BUILD_META_DIR).join(format!("{id}.json"));
    let contents = serde_json::to_string_pretty(&metadata).context("serializing build metadata")?;
    fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))
}

/// Record the package's `[build-system] requires` as `build-system` edges.
///
/// A planned requirement resolves to the plan's version. An unplanned one
/// resolves to the version the install produced, read back from the venv with a
/// single `uv pip list` query, so its node never carries an empty version.
async fn record_build_system_edges(
    graph: &mut BuildGraph,
    plan: &Plan,
    package: &PlanPackage,
    build_system: &BuildSystem,
    venv: &Path,
    work_dir: &Path,
    settings: &Settings,
) -> Result<()> {
    let mut resolved = resolved_versions(plan);
    let installed = installed_versions(&venv.join("bin/python"), work_dir, settings).await?;
    for (name, version) in installed {
        resolved.entry(name).or_insert(version);
    }
    let parent_key = format!("{}=={}", canonicalize(&package.name), package.version);
    graph.record_requirements(
        &parent_key,
        ReqType::BuildSystem,
        &build_system.requires,
        &resolved,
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
    /// Build system declared by the source tree.
    pub build_system: BuildSystem,
}

/// Read the build metadata recorded by [`prepare`] for package `id`
/// (`{name}-{version}`).
///
/// The build stage uses it for the build-system requirement set it embeds in
/// the wheel.
pub fn read_build_metadata(work_dir: &Path, id: &str) -> Result<BuildMetadata> {
    let path = work_dir.join(BUILD_META_DIR).join(format!("{id}.json"));
    let contents =
        fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&contents).with_context(|| format!("parsing {}", path.display()))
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

/// Create the build virtual environment for `venv`.
async fn create_venv(venv: &Path, work_dir: &Path, settings: &Settings) -> Result<()> {
    let output = tokio::process::Command::new("uv")
        .arg("venv")
        .arg("--clear")
        .arg("--python")
        .arg(&settings.python)
        .arg(venv)
        .current_dir(work_dir)
        .env_clear()
        .envs(uv_env(work_dir, settings, false))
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

/// Install the build-system requirements into `venv`.
async fn install_build_requires(
    venv: &Path,
    requires: &[String],
    work_dir: &Path,
    settings: &Settings,
    cache_url: Option<&str>,
) -> Result<()> {
    let mut command = pip_install_command(venv, requires, work_dir, settings, cache_url);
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
/// URL is given, in which case the cache is the only index.
fn pip_install_command(
    venv: &Path,
    requires: &[String],
    work_dir: &Path,
    settings: &Settings,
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
        .envs(uv_env(work_dir, settings, false));
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IndexConfig;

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
}
