//! Plan stage: resolve pins with `uv lock`, parse `uv.lock`, and read and
//! write `plan.lock`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use pep508_rs::{
    MarkerEnvironment, MarkerEnvironmentBuilder, MarkerTree, Requirement, VerbatimUrl,
};
use serde::{Deserialize, Serialize};

use crate::config::Settings;
use crate::requirements::{Constraints, Pin, canonicalize};
use crate::uv::{UV_CACHE_DIR, filtered_parent_env, uv_env};

/// uv.lock format version this build understands.
const SUPPORTED_UV_LOCK_VERSION: u32 = 1;
/// Name of the ephemeral project handed to uv.
const SOLVER_PROJECT_NAME: &str = "frm-solver";
/// Directory under the work dir holding the ephemeral project.
const UV_SRC_DIR: &str = "uv-src";
/// Log file for the `uv lock` invocation.
const UV_LOG_FILE: &str = "uv.log";

/// One package in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanPackage {
    /// Canonical package name.
    pub name: String,
    /// Resolved version.
    pub version: Version,
    /// Download URL of the source distribution.
    pub sdist_url: String,
    /// Hex-encoded SHA-256 digest of the source distribution.
    pub sdist_sha256: String,
    /// Marker-evaluated PEP 508 requirements of the package.
    pub requires: Vec<String>,
}

/// How the plan was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanMode {
    /// One sub-plan per pin, sharing a work dir.
    PerPackage,
    /// One resolution for the whole pin set.
    Bulk,
}

/// A resolved build plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// Build variant the plan targets.
    pub variant: String,
    /// Resolution mode.
    pub mode: PlanMode,
    /// Planned packages, in resolution order.
    pub packages: Vec<PlanPackage>,
}

/// Map the canonical name of every planned package to its resolved version.
///
/// The graph stage uses it to resolve requirement targets that are planned
/// packages.
pub fn resolved_versions(plan: &Plan) -> BTreeMap<String, String> {
    plan.packages
        .iter()
        .map(|package| (canonicalize(&package.name), package.version.to_string()))
        .collect()
}

/// Write `plan` to `path` as TOML.
pub fn write_plan(plan: &Plan, path: &Path) -> Result<()> {
    let contents = toml::to_string_pretty(plan).context("serializing plan")?;
    fs::write(path, contents).with_context(|| format!("writing plan {}", path.display()))
}

/// Read a TOML plan from `path`.
pub fn read_plan(path: &Path) -> Result<Plan> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading plan {}", path.display()))?;
    toml::from_str(&contents).with_context(|| format!("parsing plan {}", path.display()))
}

/// Resolve `pins` into a plan by running `uv lock` in `work_dir`.
///
/// Pins are checked against `constraints` before uv is invoked. The solver
/// sees the same constraints through `[tool.uv] constraint-dependencies`.
pub async fn resolve(
    pins: &[Pin],
    constraints: &Constraints,
    settings: &Settings,
    work_dir: &Path,
) -> Result<Plan> {
    let work_dir = std::path::absolute(work_dir)
        .with_context(|| format!("resolving work directory {}", work_dir.display()))?;
    for pin in pins {
        ensure!(
            constraints.allows(&pin.name, &pin.version),
            "pin {}=={} violates the configured constraints",
            pin.name,
            pin.version
        );
    }
    verify_uv().await?;

    let uv_src = work_dir.join(UV_SRC_DIR);
    let cache_dir = work_dir.join(UV_CACHE_DIR);
    fs::create_dir_all(&uv_src)
        .with_context(|| format!("creating solver directory {}", uv_src.display()))?;
    fs::create_dir_all(&cache_dir)
        .with_context(|| format!("creating uv cache directory {}", cache_dir.display()))?;
    write_solver_project(&uv_src.join("pyproject.toml"), pins, constraints, settings)?;
    run_uv_lock(&uv_src, &work_dir, settings).await?;

    let lock_path = uv_src.join("uv.lock");
    let lock_text = fs::read_to_string(&lock_path)
        .with_context(|| format!("reading {}", lock_path.display()))?;
    let mut packages = parse_uv_lock(&lock_text)?;

    let environment = marker_environment(&settings.python)?;
    for package in &mut packages {
        let mut requires = Vec::with_capacity(package.requires.len());
        for spec in &package.requires {
            if let Some(kept) = evaluate_requirement(spec, &environment)? {
                requires.push(kept);
            }
        }
        package.requires = requires;
    }
    let packages = retain_reachable(packages, pins)?;

    Ok(Plan {
        variant: settings.variant.clone(),
        mode: PlanMode::PerPackage,
        packages,
    })
}

/// Keep only packages reachable from `pins` through their requirements.
///
/// `uv.lock` is universal: it also lists packages that apply only to other
/// platforms (for example, a Windows-only dependency). Such packages must not
/// enter a plan for this target.
fn retain_reachable(packages: Vec<PlanPackage>, pins: &[Pin]) -> Result<Vec<PlanPackage>> {
    let by_name: BTreeMap<&str, &PlanPackage> = packages
        .iter()
        .map(|package| (package.name.as_str(), package))
        .collect();
    let mut reachable = BTreeSet::new();
    let mut pending: Vec<String> = pins.iter().map(|pin| pin.name.clone()).collect();
    while let Some(name) = pending.pop() {
        if !reachable.insert(name.clone()) {
            continue;
        }
        let Some(package) = by_name.get(name.as_str()) else {
            bail!("package {name} is missing from uv.lock");
        };
        for spec in &package.requires {
            let requirement: Requirement<VerbatimUrl> = spec
                .parse()
                .with_context(|| format!("parsing requirement `{spec}` of package {name}"))?;
            pending.push(canonicalize(requirement.name.as_ref()));
        }
    }
    Ok(packages
        .into_iter()
        .filter(|package| reachable.contains(&package.name))
        .collect())
}

/// Check that `uv` is installed and runnable.
pub async fn verify_uv() -> Result<()> {
    let output = tokio::process::Command::new("uv")
        .arg("--version")
        .env_clear()
        .envs(filtered_parent_env())
        .output()
        .await
        .context("`uv` is required but was not found on PATH")?;
    ensure!(
        output.status.success(),
        "`uv --version` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Build the marker environment for the M0 target: Linux, CPython, `python`.
pub(crate) fn marker_environment(python: &str) -> Result<MarkerEnvironment> {
    let python_full_version = if python.split('.').count() >= 3 {
        python.to_owned()
    } else {
        format!("{python}.0")
    };
    MarkerEnvironmentBuilder {
        implementation_name: "cpython",
        implementation_version: &python_full_version,
        os_name: "posix",
        platform_machine: "x86_64",
        platform_python_implementation: "CPython",
        platform_release: "",
        platform_system: "Linux",
        platform_version: "",
        python_full_version: &python_full_version,
        python_version: python,
        sys_platform: "linux",
    }
    .try_into()
    .with_context(|| format!("building a marker environment for Python {python}"))
}

/// Evaluate `spec` for `environment`, returning it without its marker when
/// the marker applies.
pub(crate) fn evaluate_requirement(
    spec: &str,
    environment: &MarkerEnvironment,
) -> Result<Option<String>> {
    let mut requirement: Requirement<VerbatimUrl> = spec
        .parse()
        .with_context(|| format!("parsing requirement `{spec}`"))?;
    if !requirement.evaluate_markers(environment, &[]) {
        return Ok(None);
    }
    requirement.marker = MarkerTree::TRUE;
    Ok(Some(requirement.to_string()))
}

/// Write the ephemeral solver project to `path`.
fn write_solver_project(
    path: &Path,
    pins: &[Pin],
    constraints: &Constraints,
    settings: &Settings,
) -> Result<()> {
    let project = SolverProject {
        project: SolverMetadata {
            name: SOLVER_PROJECT_NAME,
            version: "0",
            requires_python: format!("=={}.*", settings.python),
            dependencies: pins
                .iter()
                .map(|pin| format!("{}=={}", pin.name, pin.version))
                .collect(),
        },
        tool: SolverTool {
            uv: SolverUv {
                constraint_dependencies: constraint_dependencies(constraints),
                index: settings
                    .indexes
                    .iter()
                    .enumerate()
                    .map(|(position, index)| SolverIndex {
                        name: &index.name,
                        url: &index.url,
                        explicit: false,
                        // The first index replaces uv's built-in PyPI default;
                        // the rest are extra indexes layered on top.
                        default: position == 0,
                    })
                    .collect(),
                no_index: settings.indexes.is_empty(),
            },
        },
    };
    let contents = toml::to_string(&project).context("serializing the solver pyproject")?;
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}

/// Render the accumulated constraints as PEP 508 `constraint-dependencies`.
fn constraint_dependencies(constraints: &Constraints) -> Vec<String> {
    constraints
        .iter()
        .map(|(name, sets)| {
            let specifiers: Vec<String> = sets
                .iter()
                .flat_map(|set| set.iter())
                .map(ToString::to_string)
                .collect();
            if specifiers.is_empty() {
                name.to_owned()
            } else {
                format!("{name}{}", specifiers.join(","))
            }
        })
        .collect()
}

/// Run `uv lock` in `uv_src`, logging stdout and stderr.
async fn run_uv_lock(uv_src: &Path, work_dir: &Path, settings: &Settings) -> Result<()> {
    let output = tokio::process::Command::new("uv")
        .arg("lock")
        .current_dir(uv_src)
        .env_clear()
        .envs(uv_env(work_dir, settings, false))
        .output()
        .await
        .context("running `uv lock`; uv must be installed and on PATH")?;
    let log = format!(
        "$ uv lock\n--- stdout ---\n{}--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    fs::write(uv_src.join(UV_LOG_FILE), log)
        .with_context(|| format!("writing {}", uv_src.join(UV_LOG_FILE).display()))?;
    ensure!(
        output.status.success(),
        "`uv lock` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Convert the contents of a `uv.lock` file into plan packages.
///
/// The lock format version is checked first so a future format fails with a
/// clear error instead of being mis-parsed. Virtual and editable project
/// packages are skipped; any other package without a source distribution is
/// an error. Dependencies are re-serialized as PEP 508 strings with their
/// markers intact; [`resolve`] evaluates those markers for the target.
pub fn parse_uv_lock(text: &str) -> Result<Vec<PlanPackage>> {
    let lock: UvLock = toml::from_str(text).context("parsing uv.lock")?;
    ensure!(
        lock.version == SUPPORTED_UV_LOCK_VERSION,
        "unsupported uv.lock version {}; supported version: {}",
        lock.version,
        SUPPORTED_UV_LOCK_VERSION
    );

    let mut packages = Vec::with_capacity(lock.package.len());
    for package in lock.package {
        let name = canonicalize(&package.name);
        let Some(sdist) = package.sdist else {
            if package
                .source
                .as_ref()
                .is_some_and(UvSource::is_local_project)
            {
                continue;
            }
            bail!("package {name} has no sdist in uv.lock");
        };
        let version_text = package
            .version
            .with_context(|| format!("package {name} has no version in uv.lock"))?;
        let version = version_text
            .parse::<Version>()
            .with_context(|| format!("parsing version of package {name}"))?;
        let requires = package
            .dependencies
            .iter()
            .map(serialize_dependency)
            .collect::<Result<Vec<_>>>()?;
        let sdist_sha256 = sdist_sha256(&name, &sdist.hash)?;
        packages.push(PlanPackage {
            name,
            version,
            sdist_url: sdist.url,
            sdist_sha256,
            requires,
        });
    }
    Ok(packages)
}

/// Strip the algorithm prefix uv writes around sdist digests.
///
/// uv.lock stores `hash = "sha256:<hex>"`; the plan keeps the bare hex digest
/// that downstream stages verify against.
fn sdist_sha256(name: &str, hash: &str) -> Result<String> {
    hash.strip_prefix("sha256:")
        .map(ToOwned::to_owned)
        .with_context(|| {
            format!("sdist of package {name} has hash `{hash}`; only sha256 is supported")
        })
}

/// Re-serialize one uv dependency entry as a PEP 508 requirement.
fn serialize_dependency(dependency: &UvDependency) -> Result<String> {
    let mut spec = canonicalize(&dependency.name);
    if !dependency.extra.is_empty() {
        spec.push('[');
        spec.push_str(&dependency.extra.join(","));
        spec.push(']');
    }
    if let Some(version) = &dependency.version {
        spec.push_str("==");
        spec.push_str(version);
    }
    if let Some(marker) = &dependency.marker {
        spec.push_str("; ");
        spec.push_str(marker);
    }
    spec.parse::<Requirement<VerbatimUrl>>()
        .with_context(|| format!("invalid dependency `{spec}` in uv.lock"))?;
    Ok(spec)
}

/// The subset of the root solver project serialized to `pyproject.toml`.
#[derive(Serialize)]
struct SolverProject<'a> {
    project: SolverMetadata<'a>,
    tool: SolverTool<'a>,
}

#[derive(Serialize)]
struct SolverMetadata<'a> {
    name: &'a str,
    version: &'a str,
    #[serde(rename = "requires-python")]
    requires_python: String,
    dependencies: Vec<String>,
}

#[derive(Serialize)]
struct SolverTool<'a> {
    uv: SolverUv<'a>,
}

#[derive(Serialize)]
struct SolverUv<'a> {
    #[serde(rename = "constraint-dependencies")]
    constraint_dependencies: Vec<String>,
    index: Vec<SolverIndex<'a>>,
    #[serde(rename = "no-index")]
    no_index: bool,
}

#[derive(Serialize)]
struct SolverIndex<'a> {
    name: &'a str,
    url: &'a str,
    explicit: bool,
    default: bool,
}

/// The subset of `uv.lock` the plan stage reads.
#[derive(Debug, Deserialize)]
struct UvLock {
    version: u32,
    #[serde(default)]
    package: Vec<UvPackage>,
}

#[derive(Debug, Deserialize)]
struct UvPackage {
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    source: Option<UvSource>,
    #[serde(default)]
    sdist: Option<UvSdist>,
    #[serde(default)]
    dependencies: Vec<UvDependency>,
}

#[derive(Debug, Default, Deserialize)]
struct UvSource {
    #[serde(default, rename = "virtual")]
    virtual_project: Option<String>,
    #[serde(default)]
    editable: Option<String>,
    #[serde(default)]
    directory: Option<String>,
}

impl UvSource {
    /// Whether the source is a local project rather than a distribution.
    fn is_local_project(&self) -> bool {
        self.virtual_project.is_some() || self.editable.is_some() || self.directory.is_some()
    }
}

#[derive(Debug, Deserialize)]
struct UvSdist {
    url: String,
    hash: String,
}

#[derive(Debug, Deserialize)]
struct UvDependency {
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    extra: Vec<String>,
    #[serde(default)]
    marker: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IndexConfig;

    fn package(name: &str, requires: &[&str]) -> PlanPackage {
        PlanPackage {
            name: name.to_owned(),
            version: "1.0".parse().unwrap(),
            sdist_url: format!("https://files.test/{name}-1.0.tar.gz"),
            sdist_sha256: "0".repeat(64),
            requires: requires.iter().map(|spec| (*spec).to_owned()).collect(),
        }
    }

    #[test]
    fn test_retain_reachable_drops_unrelated_packages() {
        // Arrange: a Windows-only package is present in the universal lock.
        let packages = vec![
            package("root", &["dep"]),
            package("dep", &[]),
            package("windows-only", &[]),
        ];
        let pins = vec![Pin {
            name: "root".to_owned(),
            version: "1.0".parse().unwrap(),
        }];

        // Act
        let kept: Vec<String> = retain_reachable(packages, &pins)
            .unwrap()
            .into_iter()
            .map(|package| package.name)
            .collect();

        // Assert: plan order is preserved.
        assert_eq!(kept, vec!["root", "dep"]);
    }

    #[test]
    fn test_retain_reachable_missing_pin_errors() {
        // Arrange
        let pins = vec![Pin {
            name: "absent".to_owned(),
            version: "1.0".parse().unwrap(),
        }];

        // Act
        let err = retain_reachable(Vec::new(), &pins).unwrap_err();

        // Assert
        assert!(format!("{err:#}").contains("absent"));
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

    fn wrote_solver_project(settings: &Settings) -> toml::Value {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyproject.toml");
        write_solver_project(&path, &[], &Constraints::default(), settings).unwrap();
        toml::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn test_solver_project_marks_first_index_default() {
        // Arrange: two configured indexes.
        let settings =
            settings_with_indexes(&["https://primary.test/simple/", "https://extra.test/simple/"]);

        // Act
        let project = wrote_solver_project(&settings);

        // Assert: the first index is uv's default, the second is extra, and
        // PyPI is not layered underneath.
        let indexes = project["tool"]["uv"]["index"].as_array().unwrap();
        assert_eq!(indexes.len(), 2);
        assert_eq!(
            indexes[0]["url"].as_str(),
            Some("https://primary.test/simple/")
        );
        assert_eq!(indexes[0]["default"].as_bool(), Some(true));
        assert_eq!(
            indexes[1]["url"].as_str(),
            Some("https://extra.test/simple/")
        );
        assert_eq!(indexes[1]["default"].as_bool(), Some(false));
        assert_eq!(project["tool"]["uv"]["no-index"].as_bool(), Some(false));
        assert!(
            !project.to_string().contains("pypi.org"),
            "no implicit PyPI index may be written"
        );
    }

    #[test]
    fn test_solver_project_disables_indexes_when_none_configured() {
        // Arrange
        let settings = settings_with_indexes(&[]);

        // Act
        let project = wrote_solver_project(&settings);

        // Assert
        assert_eq!(project["tool"]["uv"]["no-index"].as_bool(), Some(true));
        assert!(
            project["tool"]["uv"]["index"]
                .as_array()
                .unwrap()
                .is_empty(),
            "no index entries may be written when none are configured"
        );
    }
}
