//! Plan stage: resolve pins with `uv lock`, parse `uv.lock`, and read and
//! write `plan.lock`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::{Operator, Version, VersionSpecifiers};
use pep508_rs::{
    MarkerEnvironment, MarkerEnvironmentBuilder, MarkerTree, Requirement, VerbatimUrl, VersionOrUrl,
};
use serde::{Deserialize, Serialize};

use crate::config::{PackageSettings, Settings, load_package_settings, parse_targets};
use crate::cooldown::{
    self, Cooldown, CooldownContext, CooldownWarnings, ProviderKind, effective_cooldown,
};
use crate::index::{CandidateVisibility, IndexClient, UploadTime, parse_files_visible};
use crate::pytarget::PyTarget;
use crate::requirements::{Constraints, Pin, canonicalize};
use crate::source::{
    DEFAULT_INDEX_URL, SourceKind, SourceResolver, effective_source, index_supports_upload_time,
    is_localhost_index,
};
use crate::tag::{TagLister, candidate_for_version, gitlab_archive_url, validate_tag_name};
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
    ///
    /// A prebuilt package that is wheel-only in `uv.lock` carries its wheel
    /// URL here instead; prepare re-selects the wheel from the index anyway.
    pub sdist_url: String,
    /// Hex-encoded SHA-256 digest of the source distribution.
    ///
    /// Empty for a provider-resolved URL template, a tag archive, and a
    /// wheel-only prebuilt package, none of which publishes an sdist digest.
    pub sdist_sha256: String,
    /// Marker-evaluated PEP 508 requirements of the package.
    pub requires: Vec<String>,
    /// Target this entry is built for.
    ///
    /// `None` is an entry with no target axis, as in a single-target plan.
    /// `Some(target)` marks an entry built for one target; a multi-target plan
    /// carries one entry per package and target, and the graph keys it as
    /// `name==version@cp314`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_target"
    )]
    pub target: Option<PyTarget>,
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
    /// Declared Python targets, primary first, with their requiredness.
    ///
    /// Serialized as `{ tag, required }` tables such as
    /// `{ tag = "cp314", required = false }`. A plan written before the
    /// multi-target axis existed has no list and reads as the legacy single
    /// required `cp312` target; a bare tag string in an older list reads with
    /// the first target required and later ones optional. An optional target
    /// that resolution could not satisfy carries a `skipped` reason and
    /// contributes no packages.
    #[serde(default = "legacy_targets", with = "plan_targets")]
    pub targets: Vec<PlanTarget>,
    /// Planned packages, in resolution order.
    pub packages: Vec<PlanPackage>,
}

/// One declared Python target in a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanTarget {
    /// The CPython target, serialized as its tag such as `cp314`.
    #[serde(with = "py_target_string")]
    pub tag: PyTarget,
    /// Whether a build failure for this target hard-fails the run.
    ///
    /// The primary target is always required; a later target defaults to
    /// optional.
    pub required: bool,
    /// Why resolution could not satisfy this optional target, if it could not.
    ///
    /// A skipped target contributes no packages; its resolution failure is a
    /// recorded skip and the build exits 3 instead of failing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

impl PlanTarget {
    /// A required target.
    pub fn required(tag: PyTarget) -> Self {
        Self {
            tag,
            required: true,
            skipped: None,
        }
    }

    /// An optional target.
    pub fn optional(tag: PyTarget) -> Self {
        Self {
            tag,
            required: false,
            skipped: None,
        }
    }
}

/// The target list of a plan written before the multi-target axis existed.
fn legacy_targets() -> Vec<PlanTarget> {
    vec![PlanTarget::required(PyTarget {
        version: (3, 12),
        free_threaded: false,
    })]
}

/// Serialize a [`PyTarget`] as its tag string.
mod py_target_string {
    use super::PyTarget;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(target: &PyTarget, serializer: S) -> Result<S::Ok, S::Error> {
        target.to_string().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PyTarget, D::Error> {
        let tag = String::deserialize(deserializer)?;
        PyTarget::parse(&tag).map_err(serde::de::Error::custom)
    }
}

/// Serialize plan targets as tables and deserialize legacy bare tag strings.
///
/// The write shape is `{ tag, required[, skipped] }`. The read shape also
/// accepts a plain tag string, so a plan written before requiredness was
/// carried still loads: the first entry stays required and later entries
/// default to optional.
mod plan_targets {
    use super::{PlanTarget, PyTarget};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Tag(String),
        Table(Table),
    }

    #[derive(Deserialize)]
    struct Table {
        #[serde(with = "super::py_target_string")]
        tag: PyTarget,
        #[serde(default)]
        required: bool,
        #[serde(default)]
        skipped: Option<String>,
    }

    pub fn serialize<S: Serializer>(
        targets: &[PlanTarget],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        targets.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<PlanTarget>, D::Error> {
        let representations = Vec::<Repr>::deserialize(deserializer)?;
        representations
            .into_iter()
            .enumerate()
            .map(|(index, representation)| match representation {
                Repr::Tag(tag) => Ok(PlanTarget {
                    tag: PyTarget::parse(&tag).map_err(serde::de::Error::custom)?,
                    // A legacy list marks only its primary target required.
                    required: index == 0,
                    skipped: None,
                }),
                Repr::Table(table) => Ok(PlanTarget {
                    tag: table.tag,
                    // The primary target is always required.
                    required: index == 0 || table.required,
                    skipped: table.skipped,
                }),
            })
            .collect()
    }
}

/// Serialize an optional per-package target as its tag string.
mod optional_target {
    use super::PyTarget;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        target: &Option<PyTarget>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        target
            .as_ref()
            .map(ToString::to_string)
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PyTarget>, D::Error> {
        let tag = Option::<String>::deserialize(deserializer)?;
        tag.map(|tag| PyTarget::parse(&tag).map_err(serde::de::Error::custom))
            .transpose()
    }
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
///
/// A plan written before the target axis existed has no `targets` list, and an
/// older fixture may carry an empty one. Both read as the legacy single
/// `cp312` target, so every consumer sees a non-empty, primary-first list.
pub fn read_plan(path: &Path) -> Result<Plan> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading plan {}", path.display()))?;
    let mut plan: Plan =
        toml::from_str(&contents).with_context(|| format!("parsing plan {}", path.display()))?;
    if plan.targets.is_empty() {
        plan.targets = legacy_targets();
    }
    Ok(plan)
}

/// The graph key of a planned package: `name==version`, plus `@target` when
/// the package is target-specific.
///
/// This is the package's identity in the graph and in the scheduler: two
/// target variants of one distribution stay distinct nodes.
pub fn graph_key(package: &PlanPackage) -> String {
    let name = canonicalize(&package.name);
    match package.target {
        Some(target) => format!("{name}=={}@{target}", package.version),
        None => format!("{name}=={}", package.version),
    }
}

/// The Python targets of one run, primary first.
///
/// A package with no target of its own, as in a single-target plan, builds in
/// the primary target's environment. A target-specific package builds in its
/// own target's environment, so one target's venv, marker evaluation, and
/// `Requires-Python` never serve another's build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetSet {
    targets: Vec<PlanTarget>,
}

impl TargetSet {
    /// Snapshot the plan's targets, mapping an empty list to the legacy target.
    pub(crate) fn from_plan(plan: &Plan) -> Self {
        let targets = if plan.targets.is_empty() {
            legacy_targets()
        } else {
            plan.targets.clone()
        };
        Self { targets }
    }

    /// The primary target: the first declared one.
    pub(crate) fn primary(&self) -> PyTarget {
        self.targets
            .first()
            .expect("a target set always has a primary target")
            .tag
    }

    /// Whether the plan declares more than one target.
    pub(crate) fn is_multi_target(&self) -> bool {
        self.targets.len() > 1
    }

    /// The declared targets, primary first.
    pub(crate) fn targets(&self) -> impl Iterator<Item = PyTarget> + '_ {
        self.targets.iter().map(|target| target.tag)
    }

    /// Whether `target` is required (a target absent from the list counts as
    /// required, since only declared optional targets are skippable).
    pub(crate) fn required(&self, target: PyTarget) -> bool {
        self.targets
            .iter()
            .find(|declared| declared.tag == target)
            .is_none_or(|declared| declared.required)
    }

    /// Whether a package's build failure is a skip rather than a hard failure.
    ///
    /// A target-shared package builds in the primary target's environment, and
    /// the primary target is always required, so only a target-specific entry
    /// of an optional target is optional.
    pub(crate) fn is_optional_package(&self, package: &PlanPackage) -> bool {
        package.target.is_some_and(|target| !self.required(target))
    }

    /// The declaration order of a package's target (0 for the primary).
    pub(crate) fn rank(&self, package: &PlanPackage) -> usize {
        let target = self.target_for(package);
        self.targets
            .iter()
            .position(|declared| declared.tag == target)
            .unwrap_or(0)
    }

    /// The optional targets resolution skipped, with their reasons.
    pub(crate) fn skipped_targets(&self) -> impl Iterator<Item = (&PlanTarget, &str)> + '_ {
        self.targets
            .iter()
            .filter_map(|target| target.skipped.as_deref().map(|reason| (target, reason)))
    }

    /// Whether `target` was skipped during resolution.
    pub(crate) fn is_skipped(&self, target: PyTarget) -> bool {
        self.targets
            .iter()
            .any(|declared| declared.tag == target && declared.skipped.is_some())
    }

    /// The target a package builds for: its own target, or the primary target
    /// for a shared package.
    pub(crate) fn target_for(&self, package: &PlanPackage) -> PyTarget {
        package.target.unwrap_or_else(|| self.primary())
    }

    /// The staging suffix for a package, empty when it has no target axis.
    ///
    /// A multi-target run suffixes every staging directory with the effective
    /// target; a package-specific target is suffixed even if the plan declares
    /// only that target.
    pub(crate) fn suffix_for(&self, package: &PlanPackage) -> String {
        if self.is_multi_target() || package.target.is_some() {
            format!("-{}", self.target_for(package))
        } else {
            String::new()
        }
    }

    /// The per-package staging id, `name-version[-target]`.
    ///
    /// Source trees, build metadata, venvs, and wheel staging use it, so two
    /// target variants of one distribution never share a build environment.
    pub(crate) fn work_id(&self, package: &PlanPackage) -> String {
        format!(
            "{}-{}{}",
            package.name,
            package.version,
            self.suffix_for(package)
        )
    }
}

/// Resolve `pins` into a plan by running one `uv lock` per pin in `work_dir`.
///
/// Pins are checked against `constraints` before uv is invoked. The solver
/// sees the same constraints through `[tool.uv] constraint-dependencies`.
///
/// A single `uv.lock` cannot hold two versions of one distribution, so each
/// pin gets its own ephemeral solver project and lock. The sub-plans are then
/// merged: packages are keyed by canonical name and version, so a shared
/// closure package appears once while two pinned versions of one distribution
/// both survive.
///
/// A pin whose effective source is a git tag profile bypasses uv: its version
/// is matched against the provider's tag list and the plan carries the
/// self-contained `git+...@{tag}` or archive URL. Such a package has no
/// resolved requirements of its own; a transitive dependency of a git-sourced
/// package is not planned here.
///
/// A `pypi-download` pin also bypasses uv: its version is looked up on the
/// profile's index, where every release counts regardless of file type
/// (fromager's `include_sdists` + `include_wheels` + `ignore_platform`), and
/// the plan carries the substituted URL template with no digest. Like a git
/// pin, it contributes no resolved requirements of its own. A `not-available`
/// package fails here, naming the package.
///
/// A pin whose effective source names a non-default index (the legacy
/// `wheel_server_url` or `resolver_dist.sdist_server_url`) adds that index to
/// its own solver project only, and a package whose effective variant is
/// prebuilt may be wheel-only in `uv.lock`; see
/// [`parse_uv_lock_with_prebuilt`].
///
/// Every package a target's `uv.lock` closure contains also consults its own
/// per-package settings. A transitive requirement whose package selects its
/// source at plan time (`pypi-download` or a git tag profile) resolves through
/// that provider for the target, so the plan carries the provider's
/// self-contained URL instead of the index sdist; a `not-available` package
/// fails. The legacy `resolver_dist` include flags decide which index files
/// are candidates, so a platform-specific wheel may be visible for one target
/// and not another. The package's `uv`-resolved requirements are kept: the
/// provider chooses the source, not the dependency set. A package that merely
/// overrides its index (`pypi-sdist`, `pypi-prebuilt`) still resolves from the
/// closure, since `uv` continues to own that choice.
///
/// Resolution runs once per `(pin, target)`. The ephemeral solver project pins
/// `requires-python` to the target's `X.Y` version, so uv's universal lock
/// holds only the packages valid for that interpreter range, and `UV_PYTHON`
/// selects a matching interpreter. Each lock's markers are then evaluated
/// against the target's marker environment. A multi-target plan then gives every
/// package one entry per target: identical resolution does not prove a wheel is
/// pure, so a compiled package cannot be shared across targets, and the build
/// stage reuses an earlier target's wheel when its tags serve the later target
/// (see [`expand_shared_packages`]). An entry whose requirements or source
/// differ, or that only some targets resolve, is likewise emitted once per
/// target with `target: Some(..)`, which the graph keys as
/// `name==version@cp314`. Provider-resolved pins do not depend on the target, so
/// they resolve once and are expanded like any other entry.
///
/// A target that cannot satisfy every pin is an error only when it is required.
/// An optional target records the failure in its own [`PlanTarget::skipped`]
/// field and contributes no packages; the build reports the skip and exits 3.
/// The `Requires-Python` exclusion of a pin from a later target is this case,
/// not a hard failure.
///
/// Cooldown and version-listing remain display paths and are target-agnostic.
pub async fn resolve(
    pins: &[Pin],
    constraints: &Constraints,
    settings: &Settings,
    settings_dir: Option<&Path>,
    work_dir: &Path,
) -> Result<Plan> {
    let work_dir = std::path::absolute(work_dir)
        .with_context(|| format!("resolving work directory {}", work_dir.display()))?;
    let settings_dir = match settings_dir {
        Some(dir) => Some(
            std::path::absolute(dir)
                .with_context(|| format!("resolving settings directory {}", dir.display()))?,
        ),
        None => None,
    };
    for pin in pins {
        ensure!(
            constraints.allows(&pin.name, &pin.version),
            "pin {}=={} violates the configured constraints",
            pin.name,
            pin.version
        );
    }
    let declared =
        parse_targets(&settings.targets).context("validating the declared Python targets")?;
    let mut plan_targets: Vec<PlanTarget> = declared
        .iter()
        .map(|declared| PlanTarget {
            tag: declared.target,
            required: declared.required,
            skipped: None,
        })
        .collect();
    let targets: Vec<PyTarget> = plan_targets.iter().map(|target| target.tag).collect();
    let multi_target = targets.len() > 1;

    let cache_dir = work_dir.join(UV_CACHE_DIR);
    fs::create_dir_all(&cache_dir)
        .with_context(|| format!("creating uv cache directory {}", cache_dir.display()))?;
    // The cooldown cutoff is fixed once per run so every pin is judged against
    // the same instant, matching fromager's `Cooldown.bootstrap_time`.
    let bootstrap_time = UploadTime::now();
    let mut warnings = CooldownWarnings::default();
    let mut uv_verified = false;
    // Provider-resolved pins bypass uv and do not depend on the target, so they
    // resolve once and are shared by every target's plan.
    let mut provider_sub_plans: Vec<Vec<PlanPackage>> = Vec::new();
    // uv sub-plans per target, in declaration order.
    let mut uv_sub_plans: Vec<Vec<(SubPlanOrigin, Vec<PlanPackage>)>> =
        targets.iter().map(|_| Vec::new()).collect();
    for (index, pin) in pins.iter().enumerate() {
        let canonical = canonicalize(&pin.name);
        let package_settings = match &settings_dir {
            Some(dir) => load_package_settings(dir, &canonical)?,
            None => PackageSettings::default(),
        };
        let source = effective_source(&package_settings, &settings.variant);
        source
            .ensure_available(&canonical)
            .with_context(|| format!("resolving pin {}=={}", pin.name, pin.version))?;
        // Every CLI pin is a top-level exact `==` pin, so the exemption makes
        // this `None` in M3. The value is still computed and threaded into the
        // provider paths so a non-exempt requirement cannot silently bypass
        // the cooldown once the CLI accepts ranges or transitive resolution
        // reaches a provider.
        let requirement = pin_requirement(pin)?;
        let cooldown = effective_cooldown(
            &requirement,
            true,
            settings.min_release_age,
            bootstrap_time,
            &package_settings,
            &settings.variant,
        );
        // A package whose effective source names a non-default index carries it
        // into its own sub-plan, so a private wheel server (the legacy
        // `wheel_server_url` or `resolver_dist.sdist_server_url`) resolves
        // there without widening the indexes of every other pin.
        let per_package_index = source.index_url().filter(|url| *url != DEFAULT_INDEX_URL);
        let provider = resolve_provider_pin_with(pin, &source, cooldown, &mut warnings)
            .await
            .with_context(|| format!("resolving pin {}=={}", pin.name, pin.version))?;
        if let Some(sub_plan) = provider {
            provider_sub_plans.push(sub_plan);
            continue;
        }
        if !uv_verified {
            verify_uv().await?;
            uv_verified = true;
        }
        for (target_index, target) in targets.iter().enumerate() {
            // A target already recorded as skipped contributes no packages.
            if plan_targets[target_index].skipped.is_some() {
                continue;
            }
            let resolved = resolve_pin(
                pin,
                index,
                *target,
                multi_target,
                constraints,
                settings,
                settings_dir.as_deref(),
                &work_dir,
                per_package_index,
                bootstrap_time,
                &mut warnings,
            )
            .await
            .with_context(|| {
                format!(
                    "resolving pin {}=={} for target {target}",
                    pin.name, pin.version
                )
            });
            match resolve_target_outcome(&mut plan_targets[target_index], resolved) {
                Ok(Some(sub_plan)) => {
                    uv_sub_plans[target_index].push((SubPlanOrigin::Uv, sub_plan));
                }
                Ok(None) => {
                    // An optional target that cannot satisfy every pin is
                    // skipped, not failed: drop whatever its earlier pins
                    // resolved. The build reports the skip and exits 3.
                    uv_sub_plans[target_index].clear();
                }
                Err(err) => return Err(err),
            }
        }
    }

    let mut per_target = Vec::with_capacity(targets.len());
    for ((target, mut sub_plans), declared) in targets.iter().zip(uv_sub_plans).zip(&plan_targets) {
        if declared.skipped.is_some() {
            continue;
        }
        // Provider entries participate in every target's merge so a provider
        // pin outranks a uv-closure entry of the same distribution, exactly as
        // in a single-target plan.
        let mut merged_inputs: Vec<(SubPlanOrigin, Vec<PlanPackage>)> = provider_sub_plans
            .iter()
            .cloned()
            .map(|sub_plan| (SubPlanOrigin::Provider, sub_plan))
            .collect();
        merged_inputs.append(&mut sub_plans);
        per_target.push((*target, merge_packages(merged_inputs)));
    }

    // Only targets resolution actually satisfied contribute packages; a
    // skipped optional target must not gain entries here.
    let effective_targets: Vec<PyTarget> = per_target.iter().map(|(target, _)| *target).collect();
    let packages = merge_targets(per_target);
    // A multi-target plan builds every package for each effective target and
    // lets the build stage reuse a pure or stable-ABI wheel; sharing one entry
    // across targets would silently ship a compiled wheel the later target
    // cannot use.
    let packages = if effective_targets.len() > 1 {
        expand_shared_packages(packages, &effective_targets)
    } else {
        packages
    };

    Ok(Plan {
        variant: settings.variant.clone(),
        mode: PlanMode::PerPackage,
        targets: plan_targets,
        packages,
    })
}

/// Decide what one target's pin resolution contributes to the plan.
///
/// A required target propagates its error, hard-failing resolution. An
/// optional target records the reason it could not be satisfied and is
/// skipped: it contributes no packages, and the build reports the skip and
/// exits 3 instead of failing. This is the Requires-Python exclusion case,
/// where a pin the primary target resolves is rejected for a later target.
fn resolve_target_outcome<T>(declared: &mut PlanTarget, resolved: Result<T>) -> Result<Option<T>> {
    match resolved {
        Ok(value) => Ok(Some(value)),
        Err(err) if declared.required => Err(err),
        Err(err) => {
            declared.skipped = Some(format!("{err:#}"));
            Ok(None)
        }
    }
}

/// Build the PEP 508 requirement a strict pin represents.
///
/// The cooldown's top-level exemption is defined on the requirement's
/// specifier, so a pin is turned back into `name==version` before the policy
/// sees it.
fn pin_requirement(pin: &Pin) -> Result<Requirement<VerbatimUrl>> {
    format!("{}=={}", pin.name, pin.version)
        .parse()
        .with_context(|| {
            format!(
                "building the requirement of pin {}=={}",
                pin.name, pin.version
            )
        })
}

/// Resolve a pin with a source profile that selects versions itself.
///
/// Returns `Ok(None)` for a profile that resolves through `uv` (the default
/// `pypi-sdist` and `pypi-prebuilt` paths), `Some` for a `pypi-download` or git
/// tag profile. [`resolve`] calls this for every pin; it is public so the
/// provider paths can be exercised with a non-exempt cooldown, which the
/// strict top-level pins the CLI accepts never produce.
///
/// The cooldown is applied to the provider's candidate list before a version
/// is accepted, so upload times fetched from an index or a tag API are never
/// discarded on these paths.
pub async fn resolve_provider_pin(
    pin: &Pin,
    source: &SourceResolver,
    cooldown: Option<Cooldown>,
) -> Result<Option<Vec<PlanPackage>>> {
    let mut warnings = CooldownWarnings::default();
    resolve_provider_pin_with(pin, source, cooldown, &mut warnings).await
}

/// Shared implementation of [`resolve_provider_pin`] with run-scoped warnings.
async fn resolve_provider_pin_with(
    pin: &Pin,
    source: &SourceResolver,
    cooldown: Option<Cooldown>,
    warnings: &mut CooldownWarnings,
) -> Result<Option<Vec<PlanPackage>>> {
    let resolved = if matches!(source, SourceResolver::PypiDownload { .. }) {
        resolve_download_pin(pin, source, cooldown, warnings)
            .await
            .map(Some)
            .with_context(|| format!("resolving download pin {}=={}", pin.name, pin.version))?
    } else {
        let lister = TagLister::for_resolver(source).with_context(|| {
            format!("configuring the tag lister for {}", canonicalize(&pin.name))
        })?;
        let Some(lister) = lister else {
            return Ok(None);
        };
        resolve_git_pin(pin, source, &lister, cooldown, warnings)
            .await
            .map(Some)
            .with_context(|| format!("resolving git pin {}=={}", pin.name, pin.version))?
    };
    // A git or URL-template pin resolves one package and never its closure:
    // make the tracked divergence visible in the run log.
    if let Some(sub_plan) = &resolved
        && !sub_plan.is_empty()
    {
        eprintln!("{}", requirements_not_resolved_note(&pin.name));
    }
    Ok(resolved)
}

/// The log line that makes a provider pin's missing closure visible.
///
/// A git or `pypi-download` pin bypasses `uv`, so the package's own transitive
/// requirements are not planned from its source; callers must plan them
/// separately. The name is canonicalized to match the plan's keys.
pub fn requirements_not_resolved_note(name: &str) -> String {
    format!(
        "requirements of {} are not resolved from its source; its dependencies must be planned separately",
        canonicalize(name)
    )
}

/// Resolve a `pypi-download` pin against its configured index.
///
/// Every release on the index is visible, whatever its file type: a version
/// published only as an incompatible wheel still resolves, because the
/// provider downloads from its own URL template rather than from the index.
/// The plan records the substituted template URL and leaves `sdist_sha256`
/// empty, since the template artifact has no published digest.
///
/// When a cooldown applies, the index's upload times are checked before the
/// pin is accepted. A top-level exact pin is exempt, so [`resolve`] passes
/// `None`; the check is kept here so a non-exempt requirement cannot silently
/// discard `upload-time`.
async fn resolve_download_pin(
    pin: &Pin,
    source: &SourceResolver,
    cooldown: Option<Cooldown>,
    warnings: &mut CooldownWarnings,
) -> Result<Vec<PlanPackage>> {
    resolve_download_pin_with_visibility(
        pin,
        source,
        cooldown,
        warnings,
        CandidateVisibility::ALL,
        None,
    )
    .await
}

/// [`resolve_download_pin`] with explicit candidate visibility.
///
/// A plan-time transitive resolution passes the package's legacy
/// `resolver_dist` flags and the Python target, so a version whose files are
/// all invisible (an excluded file type, or a wheel for another platform) is
/// not a candidate. The top-level provider path passes [`CandidateVisibility::ALL`]
/// and no target, keeping its documented "every release visible" behavior.
async fn resolve_download_pin_with_visibility(
    pin: &Pin,
    source: &SourceResolver,
    cooldown: Option<Cooldown>,
    warnings: &mut CooldownWarnings,
    visibility: CandidateVisibility,
    target: Option<PyTarget>,
) -> Result<Vec<PlanPackage>> {
    let index_url = source
        .index_url()
        .expect("a pypi-download profile carries an index_url");
    let canonical = canonicalize(&pin.name);
    let client = IndexClient::new(Vec::new());
    let body = client
        .fetch_project_page(index_url, &canonical)
        .await?
        .with_context(|| format!("project {canonical} was not found on {index_url}"))?;
    let files = parse_files_visible(&body, &canonical, visibility, target)?;
    if !files.iter().any(|file| file.version == pin.version) {
        let mut versions: Vec<Version> = files.iter().map(|file| file.version.clone()).collect();
        versions.sort();
        versions.dedup();
        let available = if versions.is_empty() {
            "none".to_owned()
        } else {
            versions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        bail!(
            "no release of {canonical} on {index_url} matches {}=={}; available versions: {available}",
            pin.name,
            pin.version
        );
    }
    let requirement = format!("{}=={}", pin.name, pin.version);
    let localhost = is_localhost_index(index_url);
    // A localhost index serves packages built earlier in the same run, so the
    // cooldown is skipped entirely rather than only for missing timestamps.
    let cooldown = if localhost { None } else { cooldown };
    let context = CooldownContext {
        requirement: &requirement,
        package: &canonical,
        provider: index_url,
        provider_kind: ProviderKind::Index,
        // Only the pypi.org host is trusted to report PEP 691 timestamps.
        supports_upload_time: index_supports_upload_time(index_url),
        localhost,
    };
    cooldown::check_cooldown(
        &context,
        &cooldown::ages(&files),
        &pin.version,
        cooldown,
        warnings,
    )?;
    let url = source
        .substituted_download_url(&pin.version)
        .expect("a validated pypi-download profile has a template");
    Ok(vec![PlanPackage {
        name: canonical,
        version: pin.version.clone(),
        sdist_url: url,
        sdist_sha256: String::new(),
        requires: Vec::new(),
        target: None,
    }])
}

/// Resolve a pin against a git tag provider's tag list.
///
/// The tag whose matcher-derived version equals the pin is chosen. A
/// `*-tag-git` profile records a self-contained `git+{project_url}@{tag}` URL;
/// a `*-tag-download` profile records the archive URL. Neither has a published
/// digest, so `sdist_sha256` is empty and prepare downloads or clones
/// accordingly.
///
/// When a cooldown applies, the tag candidates are checked first: a GitLab tag
/// without a timestamp fails closed, and a GitHub provider (which reports no
/// timestamps) skips the check with one warning. A top-level exact pin is
/// exempt, so [`resolve`] passes `None`; the check is kept so a non-exempt
/// requirement cannot silently bypass it.
async fn resolve_git_pin(
    pin: &Pin,
    source: &SourceResolver,
    lister: &TagLister,
    cooldown: Option<Cooldown>,
    warnings: &mut CooldownWarnings,
) -> Result<Vec<PlanPackage>> {
    let project = source.project_url().unwrap_or("the project");
    let candidates = lister
        .candidates()
        .await
        .with_context(|| format!("listing tags of {project}"))?;
    let requirement = format!("{}=={}", pin.name, pin.version);
    let canonical = canonicalize(&pin.name);
    let context = CooldownContext {
        requirement: &requirement,
        package: &canonical,
        provider: project,
        provider_kind: ProviderKind::Tag,
        supports_upload_time: lister.supports_upload_time(),
        localhost: false,
    };
    cooldown::check_cooldown(
        &context,
        &cooldown::tag_ages(&candidates),
        &pin.version,
        cooldown,
        warnings,
    )?;
    let Some(candidate) = candidate_for_version(&candidates, &pin.version) else {
        let mut versions: Vec<Version> = candidates
            .iter()
            .map(|candidate| candidate.version.clone())
            .collect();
        versions.sort();
        versions.dedup();
        let available = if versions.is_empty() {
            "none".to_owned()
        } else {
            versions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        bail!(
            "no tag of {project} matches {}=={}; available versions: {available}",
            pin.name,
            pin.version
        );
    };
    validate_tag_name(&candidate.tag)?;
    let url = match source {
        SourceResolver::GithubTagGit { project_url, .. }
        | SourceResolver::GitlabTagGit { project_url, .. } => {
            format!("git+{project_url}@{}", candidate.tag)
        }
        SourceResolver::GithubTagDownload { .. } => {
            candidate.tarball_url.clone().with_context(|| {
                format!(
                    "the GitHub tags response for tag `{}` has no tarball_url",
                    candidate.tag
                )
            })?
        }
        SourceResolver::GitlabTagDownload { project_url, .. } => {
            gitlab_archive_url(project_url, &candidate.tag)?
        }
        _ => bail!(
            "the source provider `{}` is not a git tag provider",
            source.provider()
        ),
    };
    Ok(vec![PlanPackage {
        name: canonicalize(&pin.name),
        // The pin's spelling is authoritative: the plan node must key exactly
        // as the pin does, even when the tag spells the version differently
        // (`v1.0.0` for a `==1.0` pin).
        version: pin.version.clone(),
        sdist_url: url,
        sdist_sha256: String::new(),
        requires: Vec::new(),
        target: None,
    }])
}

/// Resolve one pin for one Python target into its own closure.
///
/// `index` keeps each pin's ephemeral project and lock distinct, even when the
/// same pin is passed twice; a multi-target run also appends the target tag to
/// the directory so one target's lock never overwrites another's. The solver
/// project pins `requires-python` to the target version, which narrows uv's
/// universal lock to that target: a dependency excluded by `Requires-Python`
/// or by a marker for that range is absent from the lock. The lock's markers
/// are then evaluated against the target's marker environment. `index` and
/// `multi_target` only name the solver directory. `settings_dir` and the active
/// variant decide which lock packages are prebuilt and may therefore be
/// wheel-only.
///
/// After the target's reachable closure is known, each package consults its own
/// settings through [`apply_provider_sources_with`], so a transitive package
/// with a plan-time provider adopts that provider's source URL.
#[allow(clippy::too_many_arguments)]
async fn resolve_pin(
    pin: &Pin,
    index: usize,
    target: PyTarget,
    multi_target: bool,
    constraints: &Constraints,
    settings: &Settings,
    settings_dir: Option<&Path>,
    work_dir: &Path,
    per_package_index: Option<&str>,
    bootstrap_time: UploadTime,
    warnings: &mut CooldownWarnings,
) -> Result<Vec<PlanPackage>> {
    let dir_name = if multi_target {
        format!("{index}-{}-{}-{}", pin.name, pin.version, target)
    } else {
        // Keep the single-target directory name stable for existing work dirs.
        format!("{index}-{}-{}", pin.name, pin.version)
    };
    let uv_src = work_dir.join(UV_SRC_DIR).join(dir_name);
    fs::create_dir_all(&uv_src)
        .with_context(|| format!("creating solver directory {}", uv_src.display()))?;
    write_solver_project(
        &uv_src.join("pyproject.toml"),
        std::slice::from_ref(pin),
        constraints,
        settings,
        per_package_index,
        &target_python_version(target),
    )?;
    run_uv_lock(&uv_src, work_dir, settings, target).await?;

    let lock_path = uv_src.join("uv.lock");
    let lock_text = fs::read_to_string(&lock_path)
        .with_context(|| format!("reading {}", lock_path.display()))?;
    let prebuilt = prebuilt_packages(&lock_text, settings_dir, &settings.variant)?;
    let packages = lock_packages_for_target(&lock_text, target, &prebuilt)?;
    let packages = retain_reachable(packages, std::slice::from_ref(pin))?;
    apply_provider_sources_with(
        packages,
        target,
        settings,
        settings_dir,
        bootstrap_time,
        warnings,
    )
    .await
}

/// Resolve the plan-time source provider of every package in `packages`.
///
/// This is the seam [`resolve`] uses after a target's `uv` closure is known,
/// and it is public so the provider paths can be exercised without running
/// `uv`. A package whose effective source selects its own version
/// (`pypi-download` or a git tag profile) adopts the provider's
/// self-contained URL and empty digest; a `not-available` package fails. A
/// package that resolves through `uv` (`pypi-sdist`, `pypi-prebuilt`, or the
/// default) is returned unchanged.
///
/// The version is the one `uv` resolved: `uv` owns version selection in this
/// architecture, so the provider validates that version against its own
/// candidates and supplies the source. The legacy `resolver_dist` include flags
/// decide which index files are candidates for `target`, so the same package
/// can resolve differently per target. The package's `requires` are kept
/// because `uv` resolved them from the closure, not from the provider's tree.
pub async fn apply_provider_sources(
    packages: Vec<PlanPackage>,
    target: PyTarget,
    settings: &Settings,
    settings_dir: Option<&Path>,
    bootstrap_time: UploadTime,
) -> Result<Vec<PlanPackage>> {
    let mut warnings = CooldownWarnings::default();
    apply_provider_sources_with(
        packages,
        target,
        settings,
        settings_dir,
        bootstrap_time,
        &mut warnings,
    )
    .await
}

/// Shared implementation of [`apply_provider_sources`] with run-scoped
/// warnings.
async fn apply_provider_sources_with(
    packages: Vec<PlanPackage>,
    target: PyTarget,
    settings: &Settings,
    settings_dir: Option<&Path>,
    bootstrap_time: UploadTime,
    warnings: &mut CooldownWarnings,
) -> Result<Vec<PlanPackage>> {
    let mut resolved = Vec::with_capacity(packages.len());
    for package in packages {
        let canonical = canonicalize(&package.name);
        let package_settings = match settings_dir {
            Some(dir) => load_package_settings(dir, &canonical)?,
            None => PackageSettings::default(),
        };
        let source = effective_source(&package_settings, &settings.variant);
        source
            .ensure_available(&canonical)
            .with_context(|| format!("resolving the source of {canonical}"))?;
        let provider = match &source {
            SourceResolver::PypiDownload { .. }
            | SourceResolver::GithubTagGit { .. }
            | SourceResolver::GithubTagDownload { .. }
            | SourceResolver::GitlabTagGit { .. }
            | SourceResolver::GitlabTagDownload { .. } => Some(
                resolve_package_provider(
                    &package,
                    &source,
                    &package_settings,
                    target,
                    settings,
                    bootstrap_time,
                    warnings,
                )
                .await
                .with_context(|| {
                    format!("resolving the source of {canonical} for target {target}")
                })?,
            ),
            SourceResolver::PypiSdist { .. }
            | SourceResolver::PypiPrebuilt { .. }
            | SourceResolver::NotAvailable {} => None,
        };
        match provider {
            Some((url, sha256)) => resolved.push(PlanPackage {
                // The plan keeps uv's version and requirements: the provider
                // chose the source, not the dependency set.
                sdist_url: url,
                sdist_sha256: sha256,
                ..package
            }),
            None => resolved.push(package),
        }
    }
    Ok(resolved)
}

/// Resolve one package through its plan-time provider.
///
/// Returns the provider's self-contained download URL and digest (empty for
/// every plan-time provider, since neither a tag API nor a URL template
/// publishes one).
async fn resolve_package_provider(
    package: &PlanPackage,
    source: &SourceResolver,
    package_settings: &PackageSettings,
    target: PyTarget,
    settings: &Settings,
    bootstrap_time: UploadTime,
    warnings: &mut CooldownWarnings,
) -> Result<(String, String)> {
    let canonical = canonicalize(&package.name);
    let pin = Pin {
        name: canonical.clone(),
        version: package.version.clone(),
    };
    // A transitive requirement is never exempt from the cooldown, unlike a
    // top-level exact `==` pin.
    let requirement = pin_requirement(&pin)?;
    let cooldown = effective_cooldown(
        &requirement,
        false,
        settings.min_release_age,
        bootstrap_time,
        package_settings,
        &settings.variant,
    );
    let sub_plan = if matches!(source, SourceResolver::PypiDownload { .. }) {
        let visibility = candidate_visibility(package_settings);
        resolve_download_pin_with_visibility(
            &pin,
            source,
            cooldown,
            warnings,
            visibility,
            Some(target),
        )
        .await?
    } else {
        let lister = TagLister::for_resolver(source)
            .with_context(|| format!("configuring the tag lister for {canonical}"))?
            .with_context(|| format!("provider `{}` is not a tag provider", source.provider()))?;
        resolve_git_pin(&pin, source, &lister, cooldown, warnings).await?
    };
    let resolved = sub_plan
        .into_iter()
        .next()
        .with_context(|| format!("the provider of {canonical} resolved no package"))?;
    Ok((resolved.sdist_url, resolved.sdist_sha256))
}

/// The candidate visibility a package's legacy `resolver_dist` requests.
///
/// An explicit provider profile carries no legacy flags and sees every release,
/// matching the `pypi-download` profile's documented behavior. A package with a
/// `resolver_dist` uses its include flags, so a legacy `download_source` and
/// `resolver_dist` pair resolves the same versions fromager would.
fn candidate_visibility(package: &PackageSettings) -> CandidateVisibility {
    match &package.resolver_dist {
        Some(resolver) => CandidateVisibility::new(
            resolver.include_sdists,
            resolver.include_wheels,
            resolver.ignore_platform,
        ),
        None => CandidateVisibility::ALL,
    }
}

/// Convert a `uv.lock` into plan packages evaluated for one Python target.
///
/// The lock is universal, but `requires-python` narrowed it to the target.
/// Each dependency marker is then evaluated against the target's marker
/// environment, dropping the branches that do not apply, so two targets can
/// produce different closures from the same textual lock.
fn lock_packages_for_target(
    lock_text: &str,
    target: PyTarget,
    prebuilt: &BTreeSet<String>,
) -> Result<Vec<PlanPackage>> {
    let mut packages = parse_uv_lock_with_prebuilt(lock_text, prebuilt)?;
    let environment = marker_environment_for_target(target)?;
    for package in &mut packages {
        let mut requires = Vec::with_capacity(package.requires.len());
        for spec in &package.requires {
            if let Some(kept) = evaluate_requirement(spec, &environment)? {
                requires.push(kept);
            }
        }
        package.requires = requires;
    }
    Ok(packages)
}

/// Merge per-target plans into the final plan.
///
/// A package that every target resolves identically (same sdist, digest, and
/// requirements) becomes one target-shared entry with no target suffix. A
/// package whose resolution differs, or that only some targets resolve, is
/// emitted once per target that has it with `target: Some(target)`, which the
/// graph renders as `name==version@cp314`.
///
/// Output order follows the declared target order and, within a target, its
/// resolution order, so the primary target reads first and any package absent
/// from the primary is appended when its first target reaches it.
fn merge_targets(per_target: Vec<(PyTarget, Vec<PlanPackage>)>) -> Vec<PlanPackage> {
    let targets: Vec<PyTarget> = per_target.iter().map(|(target, _)| *target).collect();
    let maps: Vec<BTreeMap<(String, Version), PlanPackage>> = per_target
        .iter()
        .map(|(_, packages)| {
            packages
                .iter()
                .map(|package| {
                    (
                        (canonicalize(&package.name), package.version.clone()),
                        package.clone(),
                    )
                })
                .collect()
        })
        .collect();

    let mut merged = Vec::new();
    let mut seen: BTreeSet<(String, Version)> = BTreeSet::new();
    for packages in per_target.iter().map(|(_, packages)| packages) {
        for package in packages {
            let key = (canonicalize(&package.name), package.version.clone());
            if !seen.insert(key.clone()) {
                continue;
            }
            let shared = maps.iter().all(|map| {
                map.get(&key)
                    .is_some_and(|entry| same_resolution(entry, package))
            });
            if shared {
                let mut entry = package.clone();
                entry.target = None;
                merged.push(entry);
            } else {
                for (target, map) in targets.iter().zip(&maps) {
                    if let Some(entry) = map.get(&key) {
                        let mut entry = entry.clone();
                        entry.target = Some(*target);
                        merged.push(entry);
                    }
                }
            }
        }
    }
    merged
}

/// Give every package a per-target entry in a multi-target plan.
///
/// `merge_targets` deduplicates a package whose resolution is identical for
/// every target into one shared entry. Identical resolution does not imply a
/// pure wheel: a compiled build backend emits a `cpXY`-specific wheel for each
/// target. The build stage can only learn a wheel's tags after building it, so
/// each target gets its own entry and the build reuses a wheel an earlier
/// target already produced when its tags serve the later target (a pure or
/// stable-ABI wheel). Pure wheels are therefore still built once, while
/// compiled wheels are built once per target.
///
/// Entries stay target-major, so the primary target's closure reads first and
/// the scheduler's primary-first barrier can apply. A divergent entry keeps
/// its own target and is not duplicated.
fn expand_shared_packages(packages: Vec<PlanPackage>, targets: &[PyTarget]) -> Vec<PlanPackage> {
    let mut expanded = Vec::with_capacity(packages.len() * targets.len());
    for target in targets {
        for package in &packages {
            match package.target {
                None => {
                    let mut entry = package.clone();
                    entry.target = Some(*target);
                    expanded.push(entry);
                }
                Some(entry_target) if entry_target == *target => expanded.push(package.clone()),
                Some(_) => {}
            }
        }
    }
    expanded
}

/// Whether two plan entries describe the same resolution, ignoring the target.
fn same_resolution(left: &PlanPackage, right: &PlanPackage) -> bool {
    canonicalize(&left.name) == canonicalize(&right.name)
        && left.version == right.version
        && left.sdist_url == right.sdist_url
        && left.sdist_sha256 == right.sdist_sha256
        && sorted_requirements(&left.requires) == sorted_requirements(&right.requires)
}

/// Sort and deduplicate requirements so order alone never marks divergence.
fn sorted_requirements(requires: &[String]) -> Vec<&str> {
    let mut sorted: Vec<&str> = requires.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    sorted
}

/// The `X.Y` Python version of `target`, e.g. `3.14`.
fn target_python_version(target: PyTarget) -> String {
    target.python_version()
}

/// The interpreter selector uv understands for `target`, e.g. `3.14` or `3.14t`.
fn target_python_selector(target: PyTarget) -> String {
    target.uv_selector()
}

/// Which resolution path produced a per-pin sub-plan.
///
/// [`merge_packages`] uses this to break a `(name, version)` collision: a
/// provider entry outranks a `uv`-closure entry because the provider decides
/// the package's source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubPlanOrigin {
    /// Resolved by a source provider (`pypi-download` or a git tag profile).
    Provider,
    /// Resolved from a `uv.lock` closure.
    Uv,
}

/// Merge per-pin sub-plans into one plan.
///
/// Each sub-plan is paired with its [`SubPlanOrigin`]. The first
/// occurrence of a package keeps its position in plan order; a later duplicate
/// contributes any requirement the first sub-plan did not request, because a
/// second pin may ask for a different extra of the same package. A
/// provider-resolved entry wins a key collision against a `uv`-closure entry,
/// whichever sub-plan merged first: the provider decides the source, so a
/// top-level pin that a second pin's closure also contains must keep the
/// provider URL, or prepare rejects the plan. Two provider entries, or two
/// closure entries, keep first-wins.
/// Each sub-plan's requirements are made exact first, so a bare requirement
/// cannot become ambiguous once the merged plan holds a second version of its
/// target.
fn merge_packages(sub_plans: Vec<(SubPlanOrigin, Vec<PlanPackage>)>) -> Vec<PlanPackage> {
    let mut merged: Vec<(SubPlanOrigin, PlanPackage)> = Vec::new();
    let mut positions: BTreeMap<(String, Version), usize> = BTreeMap::new();
    for (origin, mut sub_plan) in sub_plans {
        pin_requirements(&mut sub_plan);
        for package in sub_plan {
            let key = (canonicalize(&package.name), package.version.clone());
            if let Some(&position) = positions.get(&key) {
                let (existing_origin, existing) = &mut merged[position];
                if origin == SubPlanOrigin::Provider && *existing_origin != SubPlanOrigin::Provider
                {
                    // The provider entry replaces the closure entry's source
                    // fields while keeping the position already assigned. Its
                    // own requirements are empty on the provider paths, so the
                    // closure's requirements are carried over.
                    let mut replacement = package;
                    for requirement in existing.requires.drain(..) {
                        if !replacement.requires.contains(&requirement) {
                            replacement.requires.push(requirement);
                        }
                    }
                    *existing = replacement;
                    *existing_origin = SubPlanOrigin::Provider;
                } else {
                    for requirement in package.requires {
                        if !existing.requires.contains(&requirement) {
                            existing.requires.push(requirement);
                        }
                    }
                }
            } else {
                positions.insert(key, merged.len());
                merged.push((origin, package));
            }
        }
    }
    merged.into_iter().map(|(_, package)| package).collect()
}

/// Map every canonical package name to the planned versions of that name.
///
/// Requirements that do not pin an exact version resolve against this map; a
/// name with several planned versions is then ambiguous.
pub(crate) fn planned_versions(packages: &[PlanPackage]) -> BTreeMap<String, BTreeSet<Version>> {
    let mut planned: BTreeMap<String, BTreeSet<Version>> = BTreeMap::new();
    for package in packages {
        planned
            .entry(canonicalize(&package.name))
            .or_default()
            .insert(package.version.clone());
    }
    planned
}

/// Make bare requirements exact using the versions present in `packages`.
///
/// A `uv.lock` dependency entry omits its version when the target has a single
/// candidate; [`serialize_dependency`] then writes a bare name, which is fine
/// inside one sub-plan but ambiguous after merging. Each sub-plan resolves at
/// most one version per name, so that version is authoritative there. A name
/// with several versions in `packages` is left untouched; callers then report
/// the ambiguity instead of guessing.
fn pin_requirements(packages: &mut [PlanPackage]) {
    let planned = planned_versions(packages);
    for package in packages.iter_mut() {
        for spec in &mut package.requires {
            let Ok(mut requirement) = spec.parse::<Requirement<VerbatimUrl>>() else {
                continue;
            };
            if requirement.version_or_url.is_some() {
                continue;
            }
            let name = canonicalize(requirement.name.as_ref());
            let Some(versions) = planned.get(&name) else {
                continue;
            };
            if versions.len() != 1 {
                continue;
            }
            let version = versions.iter().next().expect("one planned version");
            let Ok(specifier) = format!("=={version}").parse::<VersionSpecifiers>() else {
                continue;
            };
            requirement.version_or_url = Some(VersionOrUrl::VersionSpecifier(specifier));
            *spec = requirement.to_string();
        }
    }
}

/// Resolve the exact version `requirement` targets among `planned`.
///
/// [`pin_requirements`] normally makes every requirement exact, and that pin is
/// used first. A requirement still without one (a range, a direct URL, or a
/// name with several versions in one sub-plan) is only unambiguous when
/// `planned` holds a single version of the name.
pub(crate) fn requirement_target_version(
    spec: &str,
    requirement: &Requirement<VerbatimUrl>,
    name: &str,
    planned: &BTreeMap<String, BTreeSet<Version>>,
) -> Result<Version> {
    if let Some(VersionOrUrl::VersionSpecifier(specifiers)) = &requirement.version_or_url
        && specifiers.len() == 1
        && *specifiers[0].operator() == Operator::Equal
    {
        return Ok(specifiers[0].version().clone());
    }
    let versions = planned.get(name).with_context(|| {
        format!("requirement `{spec}` targets {name}, which is missing from the plan")
    })?;
    match versions.len() {
        1 => Ok(versions.iter().next().expect("one planned version").clone()),
        _ => bail!(
            "requirement `{spec}` targets {name}, which has multiple planned versions; it must pin one with `==`"
        ),
    }
}

/// Keep only packages reachable from `pins` through their requirements.
///
/// `uv.lock` is universal: it also lists packages that apply only to other
/// platforms (for example, a Windows-only dependency). Such packages must not
/// enter a plan for this target.
fn retain_reachable(packages: Vec<PlanPackage>, pins: &[Pin]) -> Result<Vec<PlanPackage>> {
    let planned = planned_versions(&packages);
    let by_key: BTreeMap<(String, Version), &PlanPackage> = packages
        .iter()
        .map(|package| {
            (
                (canonicalize(&package.name), package.version.clone()),
                package,
            )
        })
        .collect();
    let mut reachable: BTreeSet<(String, Version)> = BTreeSet::new();
    let mut pending: Vec<(String, Version)> = pins
        .iter()
        .map(|pin| (pin.name.clone(), pin.version.clone()))
        .collect();
    while let Some(key) = pending.pop() {
        if !reachable.insert(key.clone()) {
            continue;
        }
        let Some(package) = by_key.get(&key) else {
            bail!("package {}=={} is missing from uv.lock", key.0, key.1);
        };
        for spec in &package.requires {
            let requirement: Requirement<VerbatimUrl> = spec
                .parse()
                .with_context(|| format!("parsing requirement `{spec}` of package {}", key.0))?;
            let name = canonicalize(requirement.name.as_ref());
            let version = requirement_target_version(spec, &requirement, &name, &planned)?;
            pending.push((name, version));
        }
    }
    Ok(packages
        .into_iter()
        .filter(|package| {
            reachable.contains(&(canonicalize(&package.name), package.version.clone()))
        })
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

/// Build the marker environment for a declared Python target.
///
/// This generalizes [`marker_environment`] to the multi-target axis: the
/// interpreter version comes from the target, while the rest of the M0
/// environment (Linux, CPython) stays as fromager assumes.
pub(crate) fn marker_environment_for_target(target: PyTarget) -> Result<MarkerEnvironment> {
    marker_environment(&target_python_version(target))
        .with_context(|| format!("building a marker environment for target {target}"))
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
///
/// `python` is the target's `X.Y` version: it becomes `requires-python`, which
/// narrows uv's universal lock to the target's interpreter range.
fn write_solver_project(
    path: &Path,
    pins: &[Pin],
    constraints: &Constraints,
    settings: &Settings,
    per_package_index: Option<&str>,
    python: &str,
) -> Result<()> {
    let mut indexes: Vec<SolverIndex> = settings
        .indexes
        .iter()
        .map(|index| SolverIndex {
            name: index.name.clone(),
            url: index.url.clone(),
            explicit: false,
            // The first index replaces uv's built-in PyPI default; the rest
            // are extra indexes layered on top.
            default: false,
        })
        .collect();
    if let Some(position) = indexes.first_mut() {
        position.default = true;
    }
    if let Some(url) = per_package_index
        && !indexes.iter().any(|index| index.url == url)
    {
        let default = indexes.is_empty();
        indexes.push(SolverIndex {
            name: format!("package{}", indexes.len()),
            url: url.to_owned(),
            explicit: false,
            default,
        });
    }
    let no_index = indexes.is_empty();
    let project = SolverProject {
        project: SolverMetadata {
            name: SOLVER_PROJECT_NAME,
            version: "0",
            requires_python: format!("=={python}.*"),
            dependencies: pins
                .iter()
                .map(|pin| format!("{}=={}", pin.name, pin.version))
                .collect(),
        },
        tool: SolverTool {
            uv: SolverUv {
                constraint_dependencies: constraint_dependencies(constraints),
                index: indexes,
                no_index,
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
///
/// `UV_PYTHON` is set to the target's interpreter so uv can satisfy the
/// project's `requires-python`; without it uv would fall back to the ambient
/// interpreter and reject a target whose version differs.
async fn run_uv_lock(
    uv_src: &Path,
    work_dir: &Path,
    settings: &Settings,
    target: PyTarget,
) -> Result<()> {
    let mut env = uv_env(work_dir, settings, false);
    env.insert("UV_PYTHON".to_owned(), target_python_selector(target));
    let output = tokio::process::Command::new("uv")
        .arg("lock")
        .current_dir(uv_src)
        .env_clear()
        .envs(env)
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

/// The canonical names in `lock_text` whose effective variant is prebuilt.
///
/// A prebuilt package may publish only wheels, so `uv.lock` holds no sdist for
/// it. The set is computed from the per-package settings before the lock is
/// converted, because the parser has to tolerate exactly those packages. Only
/// wheel-only entries consult their settings: an sdist entry needs no
/// tolerance, so an unrelated package never pays for a settings load.
fn prebuilt_packages(
    lock_text: &str,
    settings_dir: Option<&Path>,
    variant: &str,
) -> Result<BTreeSet<String>> {
    let lock: UvLock = toml::from_str(lock_text).context("parsing uv.lock")?;
    let mut prebuilt = BTreeSet::new();
    for package in &lock.package {
        if package.sdist.is_some()
            || package
                .source
                .as_ref()
                .is_some_and(UvSource::is_local_project)
        {
            continue;
        }
        let canonical = canonicalize(&package.name);
        let package_settings = match settings_dir {
            Some(dir) => load_package_settings(dir, &canonical)?,
            None => PackageSettings::default(),
        };
        if effective_source(&package_settings, variant).source_kind()
            == Some(SourceKind::PrebuiltWheel)
        {
            prebuilt.insert(canonical);
        }
    }
    Ok(prebuilt)
}

/// Convert the contents of a `uv.lock` file into plan packages.
///
/// The lock format version is checked first so a future format fails with a
/// clear error instead of being mis-parsed. Virtual and editable project
/// packages are skipped; any other package without a source distribution is
/// an error. Dependencies are re-serialized as PEP 508 strings with their
/// markers intact; [`resolve`] evaluates those markers for the target. A
/// dependency whose lock entry omits its version is pinned to the version of
/// the matching package via [`pin_requirements`].
pub fn parse_uv_lock(text: &str) -> Result<Vec<PlanPackage>> {
    parse_uv_lock_with_prebuilt(text, &BTreeSet::new())
}

/// Convert a `uv.lock` into plan packages, tolerating wheel-only `prebuilt`
/// packages.
///
/// A package listed in `prebuilt` (canonical names) takes its name and version
/// from its wheel entry when the lock holds no sdist, since a prebuilt package
/// is staged from a wheel and never from a source archive. Any other package
/// without an sdist is still an error.
pub fn parse_uv_lock_with_prebuilt(
    text: &str,
    prebuilt: &BTreeSet<String>,
) -> Result<Vec<PlanPackage>> {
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
        if package
            .source
            .as_ref()
            .is_some_and(UvSource::is_local_project)
        {
            continue;
        }
        let version_text = package
            .version
            .with_context(|| format!("package {name} has no version in uv.lock"))?;
        let version = version_text
            .parse::<Version>()
            .with_context(|| format!("parsing version of package {name}"))?;
        let (sdist_url, sdist_sha256) = match package.sdist {
            Some(sdist) => (sdist.url, sdist_sha256(&name, &sdist.hash)?),
            None if prebuilt.contains(&name) => {
                let wheel = package.wheels.first().with_context(|| {
                    format!("prebuilt package {name} has neither a sdist nor a wheel in uv.lock")
                })?;
                (wheel.url.clone(), String::new())
            }
            None => bail!("package {name} has no sdist in uv.lock"),
        };
        let requires = package
            .dependencies
            .iter()
            .map(serialize_dependency)
            .collect::<Result<Vec<_>>>()?;
        packages.push(PlanPackage {
            name,
            version,
            sdist_url,
            sdist_sha256,
            requires,
            target: None,
        });
    }
    pin_requirements(&mut packages);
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
struct SolverProject {
    project: SolverMetadata,
    tool: SolverTool,
}

#[derive(Serialize)]
struct SolverMetadata {
    name: &'static str,
    version: &'static str,
    #[serde(rename = "requires-python")]
    requires_python: String,
    dependencies: Vec<String>,
}

#[derive(Serialize)]
struct SolverTool {
    uv: SolverUv,
}

#[derive(Serialize)]
struct SolverUv {
    #[serde(rename = "constraint-dependencies")]
    constraint_dependencies: Vec<String>,
    index: Vec<SolverIndex>,
    #[serde(rename = "no-index")]
    no_index: bool,
}

#[derive(Serialize)]
struct SolverIndex {
    name: String,
    url: String,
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
    wheels: Vec<UvWheel>,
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
struct UvWheel {
    url: String,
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
    use crate::pytarget::PyTarget;

    fn target(text: &str) -> PyTarget {
        PyTarget::parse(text).unwrap()
    }

    fn package(name: &str, requires: &[&str]) -> PlanPackage {
        package_at(name, "1.0", requires)
    }

    fn package_at(name: &str, package_version: &str, requires: &[&str]) -> PlanPackage {
        PlanPackage {
            name: name.to_owned(),
            version: package_version.parse().unwrap(),
            sdist_url: format!("https://files.test/{name}-{package_version}.tar.gz"),
            sdist_sha256: "0".repeat(64),
            requires: requires.iter().map(|spec| (*spec).to_owned()).collect(),
            target: None,
        }
    }

    fn provider_package(name: &str, package_version: &str) -> PlanPackage {
        PlanPackage {
            name: name.to_owned(),
            version: package_version.parse().unwrap(),
            sdist_url: format!("git+https://git.test/org/{name}@v{package_version}"),
            sdist_sha256: String::new(),
            requires: Vec::new(),
            target: None,
        }
    }

    #[test]
    fn test_merge_sub_plans_dedupes_shared_packages() {
        // Arrange: two per-pin sub-plans that share a closure package and
        // resolve different versions of the same distribution.
        let sub_plans = vec![
            (
                SubPlanOrigin::Uv,
                vec![
                    package_at("stub-pkg", "1.0.0", &[]),
                    package_at("stub-dep", "1.0.0", &[]),
                ],
            ),
            (
                SubPlanOrigin::Uv,
                vec![
                    package_at("stub-pkg", "1.1.0", &[]),
                    package_at("stub-dep", "1.0.0", &[]),
                ],
            ),
        ];

        // Act
        let merged = merge_packages(sub_plans);

        // Assert: first-seen order is kept, the shared package appears once,
        // and both versions of the distribution survive.
        let keys: Vec<(&str, String)> = merged
            .iter()
            .map(|package| (package.name.as_str(), package.version.to_string()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("stub-pkg", "1.0.0".to_owned()),
                ("stub-dep", "1.0.0".to_owned()),
                ("stub-pkg", "1.1.0".to_owned()),
            ]
        );
    }

    #[test]
    fn test_merge_prefers_provider_resolved_entry_regardless_of_order() {
        // Arrange: one pin is provider-configured (an empty digest and a git
        // URL, the shape the git and download paths emit) while a second pin's
        // uv closure carries the same package with a PyPI sdist URL.
        let provider = || {
            (
                SubPlanOrigin::Provider,
                vec![provider_package("shared", "1.0.0")],
            )
        };
        let closure = || {
            (
                SubPlanOrigin::Uv,
                vec![package_at("shared", "1.0.0", &["dep"])],
            )
        };
        let closure_with_extra = || {
            (
                SubPlanOrigin::Uv,
                vec![package_at("shared", "1.0.0", &["dep", "extra"])],
            )
        };

        // Act: merge the same two sub-plans in both orders, and then let two
        // closures accumulate requirements before the provider replaces them.
        let cases = [
            (vec![provider(), closure()], vec!["dep"]),
            (vec![closure(), provider()], vec!["dep"]),
            (
                vec![closure(), closure_with_extra(), provider()],
                vec!["dep", "extra"],
            ),
        ];

        // Assert: the provider entry wins every way, and the closure's
        // requirements are carried over.
        for (sub_plans, expected_requires) in cases {
            let merged = merge_packages(sub_plans);
            assert_eq!(merged.len(), 1);
            assert_eq!(
                merged[0].sdist_url,
                "git+https://git.test/org/shared@v1.0.0"
            );
            assert!(merged[0].sdist_sha256.is_empty());
            assert_eq!(merged[0].requires, expected_requires);
        }
    }

    #[test]
    fn test_merge_sub_plans_unions_shared_requirements() {
        // Arrange: the same package resolved by two sub-plans with different
        // extras, so their requirement sets differ.
        let sub_plans = vec![
            (
                SubPlanOrigin::Uv,
                vec![package_at("shared", "1.0.0", &["alpha"])],
            ),
            (
                SubPlanOrigin::Uv,
                vec![package_at("shared", "1.0.0", &["beta", "alpha"])],
            ),
        ];

        // Act
        let merged = merge_packages(sub_plans);

        // Assert: the merged node carries every requirement, without
        // duplicating the shared one.
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].requires, vec!["alpha", "beta"]);
    }

    #[test]
    fn test_merge_pins_bare_requirements_per_sub_plan() {
        // Arrange: each sub-plan resolved "bar" to a different version but
        // recorded the requirement bare, the shape a uv.lock dependency entry
        // uses when its target has a single candidate.
        let sub_plans = vec![
            (
                SubPlanOrigin::Uv,
                vec![
                    package_at("foo", "1.0.0", &["bar"]),
                    package_at("bar", "1.0.0", &[]),
                ],
            ),
            (
                SubPlanOrigin::Uv,
                vec![
                    package_at("foo", "2.0.0", &["bar"]),
                    package_at("bar", "2.0.0", &[]),
                ],
            ),
        ];
        let plan = Plan {
            variant: "cpu".to_owned(),
            mode: PlanMode::PerPackage,
            targets: vec![PlanTarget::required(target("cp312"))],
            packages: merge_packages(sub_plans),
        };
        let pins = vec![
            Pin {
                name: "foo".to_owned(),
                version: "1.0.0".parse().unwrap(),
            },
            Pin {
                name: "foo".to_owned(),
                version: "2.0.0".parse().unwrap(),
            },
        ];

        // Act: graph construction must not see an ambiguous bare "bar".
        let graph = crate::graph::BuildGraph::from_plan_with_pins(&plan, &pins).unwrap();

        // Assert: each parent edge targets the version its own sub-plan used.
        let install_target = |key: &str| {
            graph
                .node(key)
                .unwrap()
                .edges
                .iter()
                .find(|edge| edge.req_type == crate::graph::ReqType::Install)
                .unwrap()
                .key
                .clone()
        };
        assert_eq!(install_target("foo==1.0.0"), "bar==1.0.0");
        assert_eq!(install_target("foo==2.0.0"), "bar==2.0.0");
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
        wrote_solver_project_with(settings, None)
    }

    fn wrote_solver_project_with(
        settings: &Settings,
        per_package_index: Option<&str>,
    ) -> toml::Value {
        let python = settings.python.clone();
        wrote_solver_project_with_python(settings, per_package_index, &python)
    }

    fn wrote_solver_project_with_python(
        settings: &Settings,
        per_package_index: Option<&str>,
        python: &str,
    ) -> toml::Value {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyproject.toml");
        write_solver_project(
            &path,
            &[],
            &Constraints::default(),
            settings,
            per_package_index,
            python,
        )
        .unwrap();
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

    #[test]
    fn test_solver_project_adds_a_per_package_index() {
        // Arrange: no global index, but the pinned package names a private one.
        let settings = settings_with_indexes(&[]);

        // Act
        let project = wrote_solver_project_with(&settings, Some("https://wheels.test/simple/"));

        // Assert: the private index becomes uv's default and lookups stay on.
        let indexes = project["tool"]["uv"]["index"].as_array().unwrap();
        assert_eq!(indexes.len(), 1);
        assert_eq!(
            indexes[0]["url"].as_str(),
            Some("https://wheels.test/simple/")
        );
        assert_eq!(indexes[0]["default"].as_bool(), Some(true));
        assert_eq!(project["tool"]["uv"]["no-index"].as_bool(), Some(false));
    }

    #[test]
    fn test_solver_project_appends_a_per_package_index_without_duplicating_it() {
        // Arrange: a global index and a per-package one that is already there.
        let settings = settings_with_indexes(&["https://wheels.test/simple/"]);

        // Act
        let project = wrote_solver_project_with(&settings, Some("https://wheels.test/simple/"));

        // Assert: the index is not duplicated.
        assert_eq!(project["tool"]["uv"]["index"].as_array().unwrap().len(), 1);
    }

    // Per-target resolution: each target gets its own marker environment and
    // solver project, and the merged plan keeps only divergent entries
    // target-specific.

    #[test]
    fn test_marker_environment_uses_the_target_version() {
        // Arrange: two environments built from the declared targets.
        let old = marker_environment_for_target(target("cp312")).unwrap();
        let new = marker_environment_for_target(target("cp314")).unwrap();

        // Act and assert: a python_version marker selects the matching target.
        let below = "foo; python_version < \"3.14\"";
        assert!(evaluate_requirement(below, &old).unwrap().is_some());
        assert!(evaluate_requirement(below, &new).unwrap().is_none());

        let at_least = "bar; python_version >= \"3.14\"";
        assert!(evaluate_requirement(at_least, &old).unwrap().is_none());
        assert!(evaluate_requirement(at_least, &new).unwrap().is_some());
    }

    #[test]
    fn test_lock_packages_are_evaluated_per_target() {
        // Arrange: a universal lock whose root depends on foo before 3.14 and
        // bar from 3.14, the marker-splitting shape uv emits.
        let lock = r#"
version = 1

[[package]]
name = "root"
version = "1.0"
source = { registry = "https://pypi.test/simple" }
sdist = { url = "https://files.test/root-1.0.tar.gz", hash = "sha256:aa" }
dependencies = [
    { name = "foo", version = "1.0", marker = "python_full_version < '3.14'" },
    { name = "bar", version = "1.0", marker = "python_full_version >= '3.14'" },
]

[[package]]
name = "foo"
version = "1.0"
source = { registry = "https://pypi.test/simple" }
sdist = { url = "https://files.test/foo-1.0.tar.gz", hash = "sha256:bb" }

[[package]]
name = "bar"
version = "1.0"
source = { registry = "https://pypi.test/simple" }
sdist = { url = "https://files.test/bar-1.0.tar.gz", hash = "sha256:cc" }
"#;
        let pin = Pin {
            name: "root".to_owned(),
            version: "1.0".parse().unwrap(),
        };

        // Act: evaluate the lock for each target and keep its closure.
        let closure = |target| {
            let packages = lock_packages_for_target(lock, target, &BTreeSet::new()).unwrap();
            retain_reachable(packages, std::slice::from_ref(&pin))
                .unwrap()
                .into_iter()
                .map(|package| package.name)
                .collect::<Vec<String>>()
        };
        let cp312 = closure(target("cp312"));
        let cp314 = closure(target("cp314"));

        // Assert: each target's marker environment selects its own branch.
        assert_eq!(cp312, vec!["root".to_owned(), "foo".to_owned()]);
        assert_eq!(cp314, vec!["root".to_owned(), "bar".to_owned()]);
    }

    #[test]
    fn test_merge_targets_dedupes_identical_packages() {
        // Arrange: the same package resolved identically for both targets.
        let per_target = vec![
            (
                target("cp312"),
                vec![package_at("shared", "1.0", &["dep==1.0"])],
            ),
            (
                target("cp314"),
                vec![package_at("shared", "1.0", &["dep==1.0"])],
            ),
        ];

        // Act
        let merged = merge_targets(per_target);

        // Assert: one target-shared entry, with no target suffix.
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].target, None);
    }

    #[test]
    fn test_expand_shared_packages_gives_every_target_its_own_entry() {
        // Arrange: a multi-target plan as `merge_targets` leaves it, with a
        // package whose resolution is identical for both targets plus two
        // divergent entries that exist for only one target each.
        let mut cp314_only = package_at("bar", "1.0", &[]);
        cp314_only.target = Some(target("cp314"));
        let merged = vec![
            package_at("root", "1.0", &["foo==1.0"]),
            package_at("foo", "1.0", &[]),
            cp314_only,
        ];

        // Act
        let expanded = expand_shared_packages(merged, &[target("cp312"), target("cp314")]);

        // Assert: the shared packages appear once per target, target-major, so
        // the primary target's closure reads first; a divergent entry stays
        // under its own target only.
        let keys: Vec<(String, Option<PyTarget>)> = expanded
            .iter()
            .map(|package| (package.name.clone(), package.target))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("root".to_owned(), Some(target("cp312"))),
                ("foo".to_owned(), Some(target("cp312"))),
                ("root".to_owned(), Some(target("cp314"))),
                ("foo".to_owned(), Some(target("cp314"))),
                ("bar".to_owned(), Some(target("cp314"))),
            ]
        );
    }

    #[test]
    fn test_merge_targets_marks_only_divergent_entries_with_a_target() {
        // Arrange: root resolves a different dependency per target, and each
        // branch dependency exists in only one target.
        let per_target = vec![
            (
                target("cp312"),
                vec![
                    package_at("root", "1.0", &["foo==1.0"]),
                    package_at("foo", "1.0", &[]),
                ],
            ),
            (
                target("cp314"),
                vec![
                    package_at("root", "1.0", &["bar==1.0"]),
                    package_at("bar", "1.0", &[]),
                ],
            ),
        ];

        // Act
        let merged = merge_targets(per_target);

        // Assert: each divergent package appears once per target it serves.
        let keys: Vec<(String, String, Option<PyTarget>)> = merged
            .iter()
            .map(|package| {
                (
                    package.name.clone(),
                    package.version.to_string(),
                    package.target,
                )
            })
            .collect();
        assert_eq!(
            keys,
            vec![
                ("root".to_owned(), "1.0".to_owned(), Some(target("cp312"))),
                ("root".to_owned(), "1.0".to_owned(), Some(target("cp314"))),
                ("foo".to_owned(), "1.0".to_owned(), Some(target("cp312"))),
                ("bar".to_owned(), "1.0".to_owned(), Some(target("cp314"))),
            ]
        );
    }

    #[test]
    fn test_merge_targets_marks_provider_versions_divergent_per_target() {
        // Arrange: `uv` picks a different version of a provider-resolved
        // package per target (a marker-dependent requirement), and the
        // provider yields the matching archive URL for each.
        let provider_entry = |package_version: &str, target_tag: &str| PlanPackage {
            name: "provider-dep".to_owned(),
            version: package_version.parse().unwrap(),
            sdist_url: format!(
                "https://gitlab.test/group/repo/-/archive/v{package_version}/repo-v{package_version}.tar.gz@{target_tag}"
            ),
            sdist_sha256: String::new(),
            requires: Vec::new(),
            target: None,
        };
        let per_target = vec![
            (target("cp312"), vec![provider_entry("1.2.3", "cp312")]),
            (target("cp314"), vec![provider_entry("1.3.0", "cp314")]),
        ];

        // Act
        let merged = merge_targets(per_target);

        // Assert: each target keeps its own provider entry, keyed with the
        // target like any other divergent package.
        assert_eq!(merged.len(), 2);
        let entries: Vec<(Option<PyTarget>, &str)> = merged
            .iter()
            .map(|package| (package.target, package.sdist_url.as_str()))
            .collect();
        assert_eq!(
            entries,
            vec![
                (
                    Some(target("cp312")),
                    "https://gitlab.test/group/repo/-/archive/v1.2.3/repo-v1.2.3.tar.gz@cp312"
                ),
                (
                    Some(target("cp314")),
                    "https://gitlab.test/group/repo/-/archive/v1.3.0/repo-v1.3.0.tar.gz@cp314"
                ),
            ]
        );
    }

    #[test]
    fn test_merge_targets_single_target_stays_shared() {
        // Arrange: the default single-target plan.
        let per_target = vec![(
            target("cp312"),
            vec![
                package_at("root", "1.0", &["dep==1.0"]),
                package_at("dep", "1.0", &[]),
            ],
        )];

        // Act
        let merged = merge_targets(per_target);

        // Assert: nothing is target-specific, so the plan shape is unchanged.
        assert!(merged.iter().all(|package| package.target.is_none()));
    }

    #[test]
    fn test_plan_roundtrip_carries_target_requiredness() {
        // Arrange: a plan with a required primary and an optional cp314, and
        // one cp314-specific entry.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plan.lock");
        let mut plan = Plan {
            variant: "cpu".to_owned(),
            mode: PlanMode::PerPackage,
            targets: vec![
                PlanTarget::required(target("cp312")),
                PlanTarget::optional(target("cp314")),
            ],
            packages: vec![package_at("demo", "1.0", &[])],
        };
        plan.packages[0].target = Some(target("cp314"));

        // Act
        write_plan(&plan, &path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let read = read_plan(&path).unwrap();

        // Assert: each target is a table carrying its requiredness and the
        // plan round-trips.
        assert!(text.contains("cp314"), "got:\n{text}");
        assert!(text.contains("required = false"), "got:\n{text}");
        assert_eq!(read, plan);
    }

    #[test]
    fn test_solver_project_pins_the_target_python() {
        // Arrange: the default settings, solved for cp314.
        let settings = Settings::default();

        // Act
        let project = wrote_solver_project_with_python(&settings, None, "3.14");

        // Assert: requires-python narrows the universal lock to the target.
        assert_eq!(
            project["project"]["requires-python"].as_str(),
            Some("==3.14.*")
        );
    }

    /// A plan with `targets` and one shared package.
    fn plan_with_targets(targets: &[&str]) -> Plan {
        Plan {
            variant: "cpu".to_owned(),
            mode: PlanMode::PerPackage,
            targets: targets
                .iter()
                .enumerate()
                .map(|(index, tag)| {
                    let tag = PyTarget::parse(tag).unwrap();
                    if index == 0 {
                        PlanTarget::required(tag)
                    } else {
                        PlanTarget::optional(tag)
                    }
                })
                .collect(),
            packages: vec![PlanPackage {
                name: "demo".to_owned(),
                version: "1.0.0".parse().unwrap(),
                sdist_url: "https://files.test/demo-1.0.0.tar.gz".to_owned(),
                sdist_sha256: "0".repeat(64),
                requires: Vec::new(),
                target: None,
            }],
        }
    }

    #[test]
    fn test_target_set_suffixes_only_a_multi_target_run() {
        // Arrange: a single-target plan and a two-target one.
        let single = plan_with_targets(&["cp312"]);
        let multi = plan_with_targets(&["cp312", "cp314"]);

        // Act
        let single_set = TargetSet::from_plan(&single);
        let multi_set = TargetSet::from_plan(&multi);

        // Assert: only the multi-target plan moves the shared package into the
        // primary target's staging directory.
        assert_eq!(single_set.suffix_for(&single.packages[0]), "");
        assert_eq!(single_set.work_id(&single.packages[0]), "demo-1.0.0");
        assert_eq!(multi_set.suffix_for(&multi.packages[0]), "-cp312");
        assert_eq!(multi_set.work_id(&multi.packages[0]), "demo-1.0.0-cp312");
        assert_eq!(multi_set.primary(), PyTarget::parse("cp312").unwrap());
    }

    #[test]
    fn test_target_set_uses_a_packages_own_target() {
        // Arrange: a target-specific cp314 entry in a two-target plan.
        let mut plan = plan_with_targets(&["cp312", "cp314"]);
        plan.packages[0].target = Some(PyTarget::parse("cp314").unwrap());
        let targets = TargetSet::from_plan(&plan);

        // Act and assert: the package keeps its own target and suffix.
        assert_eq!(
            targets.target_for(&plan.packages[0]),
            PyTarget::parse("cp314").unwrap()
        );
        assert_eq!(targets.suffix_for(&plan.packages[0]), "-cp314");
        assert_eq!(targets.work_id(&plan.packages[0]), "demo-1.0.0-cp314");
    }

    #[test]
    fn test_target_set_maps_an_empty_plan_targets_list_to_the_legacy_target() {
        // Arrange: an unnormalized plan whose target list is empty.
        let plan = plan_with_targets(&[]);

        // Act
        let targets = TargetSet::from_plan(&plan);

        // Assert: the legacy cp312 target is the primary target.
        assert_eq!(targets.primary(), PyTarget::parse("cp312").unwrap());
        assert!(!targets.is_multi_target());
        assert_eq!(targets.work_id(&plan.packages[0]), "demo-1.0.0");
    }

    #[test]
    fn test_read_plan_accepts_legacy_tag_strings_with_primary_required() {
        // Arrange: a plan written before requiredness was carried.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plan.lock");
        fs::write(
            &path,
            "variant = \"cpu\"\nmode = \"per-package\"\ntargets = [\"cp312\", \"cp314\"]\npackages = []\n",
        )
        .unwrap();

        // Act
        let plan = read_plan(&path).unwrap();

        // Assert: the first target is required and later ones optional.
        assert_eq!(
            plan.targets,
            vec![
                PlanTarget::required(target("cp312")),
                PlanTarget::optional(target("cp314")),
            ]
        );
    }

    #[test]
    fn test_read_plan_forces_the_primary_target_required() {
        // Arrange: a table that wrongly marks the primary target optional.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plan.lock");
        fs::write(
            &path,
            "variant = \"cpu\"\nmode = \"per-package\"\npackages = []\n\n\
             [[targets]]\ntag = \"cp312\"\nrequired = false\n",
        )
        .unwrap();

        // Act
        let plan = read_plan(&path).unwrap();

        // Assert: the primary target is always required.
        assert!(plan.targets[0].required);
    }

    #[test]
    fn test_resolve_target_outcome_skips_an_optional_target() {
        // Arrange: an optional target whose pin resolution failed.
        let mut declared = PlanTarget::optional(target("cp314"));

        // Act
        let outcome: Result<Option<u8>> = resolve_target_outcome(
            &mut declared,
            Err(anyhow::anyhow!("requires-python excludes cp314")),
        );

        // Assert: the failure is recorded as a skip, not propagated.
        assert!(outcome.unwrap().is_none());
        let reason = declared.skipped.as_deref().unwrap();
        assert!(reason.contains("requires-python"), "got: {reason}");
    }

    #[test]
    fn test_resolve_target_outcome_propagates_a_required_target_failure() {
        // Arrange: a required target whose pin resolution failed.
        let mut declared = PlanTarget::required(target("cp312"));

        // Act
        let err = resolve_target_outcome::<u8>(
            &mut declared,
            Err(anyhow::anyhow!("no matching distribution")),
        )
        .unwrap_err();

        // Assert: the error is returned and nothing is recorded as skipped.
        assert!(format!("{err:#}").contains("no matching distribution"));
        assert!(declared.skipped.is_none());
    }

    #[test]
    fn test_target_set_reports_requiredness_and_skips() {
        // Arrange: a required primary, an optional cp314, and cp314 skipped.
        let mut plan = plan_with_targets(&["cp312", "cp314"]);
        plan.targets[1].skipped = Some("excluded by Requires-Python".to_owned());
        let targets = TargetSet::from_plan(&plan);

        // Act and assert
        assert!(targets.required(target("cp312")));
        assert!(!targets.required(target("cp314")));
        assert!(targets.is_skipped(target("cp314")));
        let skipped: Vec<&PlanTarget> = targets
            .skipped_targets()
            .map(|(declared, _)| declared)
            .collect();
        assert_eq!(skipped, vec![&plan.targets[1]]);
    }

    #[test]
    fn test_target_set_marks_only_optional_target_packages_optional() {
        // Arrange: one target-specific package, retargeted between cp312 and
        // cp314, and one shared package.
        let mut plan = plan_with_targets(&["cp312", "cp314"]);
        let targets = TargetSet::from_plan(&plan);

        // A cp314-specific package is optional; a cp312-specific one and a
        // shared one are not.
        plan.packages[0].target = Some(target("cp314"));
        assert!(targets.is_optional_package(&plan.packages[0]));
        assert_eq!(targets.rank(&plan.packages[0]), 1);
        plan.packages[0].target = Some(target("cp312"));
        assert!(!targets.is_optional_package(&plan.packages[0]));
        assert_eq!(targets.rank(&plan.packages[0]), 0);
        plan.packages[0].target = None;
        assert!(!targets.is_optional_package(&plan.packages[0]));
        assert_eq!(targets.rank(&plan.packages[0]), 0);
    }
}
