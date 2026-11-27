//! Release-age cooldown: reject package versions published recently.
//!
//! The policy mirrors fromager's `resolver.py`. The cutoff is
//! `bootstrap_time - min_age_days`, where `bootstrap_time` is fixed once at the
//! start of a run so every package in that run is judged against the same
//! instant. A top-level requirement written as a single exact `==` pin is
//! exempt: the user asked for that version explicitly. Everything else follows
//! the per-package override (an explicit `source.min_release_age`, then the
//! legacy `resolver_dist.min_release_age`) and finally the global
//! `--min-release-age`.
//!
//! A candidate with no upload time is handled per provider: a provider that
//! reports timestamps fails closed (the age cannot be verified), a provider
//! that cannot report timestamps skips the check with one warning per package,
//! and a localhost index is trusted (it serves packages built earlier in the
//! same run).

use std::collections::{BTreeMap, HashSet};

use anyhow::{Result, bail};
use pep440_rs::{Operator, Version};
use pep508_rs::{Requirement, VerbatimUrl, VersionOrUrl};

use crate::config::PackageSettings;
use crate::index::{IndexFile, UploadTime};
use crate::source::effective_source;
use crate::tag::TagCandidate;

/// Whether an index reports upload timestamps, re-exported from the source
/// module where URL host parsing lives.
pub use crate::source::{index_supports_upload_time, is_localhost_index};

/// A release-age cooldown with a cutoff fixed at run start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cooldown {
    /// Minimum age, in whole days.
    min_age_days: u32,
    /// Instant the cutoff is measured from.
    bootstrap_time: UploadTime,
}

impl Cooldown {
    /// Build a cooldown, or `None` when `min_age_days` is zero.
    pub fn new(min_age_days: u32, bootstrap_time: UploadTime) -> Option<Self> {
        if min_age_days == 0 {
            return None;
        }
        Some(Self {
            min_age_days,
            bootstrap_time,
        })
    }

    /// The minimum age in whole days.
    pub fn min_age_days(&self) -> u32 {
        self.min_age_days
    }

    /// The run-start instant the cutoff is measured from.
    pub fn bootstrap_time(&self) -> UploadTime {
        self.bootstrap_time
    }

    /// The oldest upload time still allowed.
    pub fn cutoff(&self) -> UploadTime {
        self.bootstrap_time.minus_days(self.min_age_days)
    }

    /// Whether a version uploaded at `upload_time` is too new.
    ///
    /// The comparison is strict: an upload exactly at the cutoff is allowed,
    /// matching fromager's `upload_time > cutoff`.
    pub fn blocks(&self, upload_time: UploadTime) -> bool {
        upload_time > self.cutoff()
    }

    /// Whole days from `upload_time` to the bootstrap instant.
    pub fn age_days(&self, upload_time: UploadTime) -> i64 {
        self.bootstrap_time.days_since(upload_time)
    }
}

/// Why the cooldown rejected a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    /// The candidate is newer than the cutoff.
    TooNew {
        /// Whole days between the upload and the bootstrap instant.
        age_days: i64,
    },
    /// The provider reports timestamps, but this candidate has none.
    MissingTimestamp,
}

/// What the cooldown decides about one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// No cooldown applies, or the candidate is old enough.
    Allowed,
    /// The provider cannot report timestamps; the check is skipped.
    Skipped,
    /// The candidate is rejected.
    Blocked(BlockKind),
}

/// Decide one candidate against a cooldown.
///
/// `localhost` is the carve-out for a trusted local index: a missing timestamp
/// there is expected, so the check is skipped silently rather than failing
/// closed. A provider that reports timestamps fails closed on a missing one.
pub fn verdict(
    cooldown: Option<Cooldown>,
    upload_time: Option<UploadTime>,
    supports_upload_time: bool,
    localhost: bool,
) -> Verdict {
    let Some(cooldown) = cooldown else {
        return Verdict::Allowed;
    };
    match upload_time {
        None if localhost => Verdict::Allowed,
        None if supports_upload_time => Verdict::Blocked(BlockKind::MissingTimestamp),
        None => Verdict::Skipped,
        Some(upload_time) if cooldown.blocks(upload_time) => Verdict::Blocked(BlockKind::TooNew {
            age_days: cooldown.age_days(upload_time),
        }),
        Some(_) => Verdict::Allowed,
    }
}

/// Classify one version for `package list-versions`' `cooldown` field.
///
/// Returns `""` when no cooldown is configured, `"skipped"` when the provider
/// cannot report timestamps and the version has none, `"blocked"` when the
/// timestamp is missing on a capable provider or the version is too new, and
/// `"available"` when it is old enough. This matches fromager's
/// `_cooldown_status`, which does not apply the localhost carve-out.
pub fn status(
    upload_time: Option<UploadTime>,
    cooldown: Option<Cooldown>,
    supports_upload_time: bool,
) -> &'static str {
    let Some(cooldown) = cooldown else {
        return "";
    };
    match upload_time {
        None if supports_upload_time => "blocked",
        None => "skipped",
        Some(upload_time) if cooldown.blocks(upload_time) => "blocked",
        Some(_) => "available",
    }
}

/// Whether `requirement` is a single exact `==` pin.
///
/// `==1.*` parses as a star operator, and a compound specifier such as
/// `==1,>=1` has more than one component; neither is an exact pin.
pub fn has_equality_pin(requirement: &Requirement<VerbatimUrl>) -> bool {
    let Some(VersionOrUrl::VersionSpecifier(specifiers)) = &requirement.version_or_url else {
        return false;
    };
    specifiers.len() == 1 && *specifiers[0].operator() == Operator::Equal
}

/// The package-level cooldown, before the top-level pin exemption.
///
/// The effective source already applies fromager's precedence: an explicit
/// `source.min_release_age` wins over the legacy `resolver_dist.min_release_age`
/// (both mapped onto the same profile field), `None` inherits `global_days`,
/// and `0` disables the cooldown.
pub fn package_cooldown(
    package: &PackageSettings,
    variant: &str,
    global_days: u32,
    bootstrap_time: UploadTime,
) -> Option<Cooldown> {
    match effective_source(package, variant).min_release_age() {
        Some(0) => None,
        Some(days) => Cooldown::new(days, bootstrap_time),
        None => Cooldown::new(global_days, bootstrap_time),
    }
}

/// The effective cooldown for resolving `requirement`.
///
/// A top-level exact `==` pin bypasses the cooldown entirely. Every other
/// requirement uses [`package_cooldown`]: per-package override, legacy
/// override, then the global value.
pub fn effective_cooldown(
    requirement: &Requirement<VerbatimUrl>,
    is_top_level: bool,
    global_days: u32,
    bootstrap_time: UploadTime,
    package: &PackageSettings,
    variant: &str,
) -> Option<Cooldown> {
    if is_top_level && has_equality_pin(requirement) {
        return None;
    }
    package_cooldown(package, variant, global_days, bootstrap_time)
}

/// One candidate version and the newest upload time known for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateAge {
    /// Candidate version.
    pub version: Version,
    /// Newest upload time across the version's files, or `None` when unknown.
    pub upload_time: Option<UploadTime>,
}

/// Which kind of provider supplied a candidate list, for error wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// A PEP 691 simple index.
    Index,
    /// A GitHub or GitLab tag API.
    Tag,
}

/// The context [`check_cooldown`] needs for its warnings and errors.
#[derive(Debug, Clone, Copy)]
pub struct CooldownContext<'a> {
    /// Requirement text, such as `demo==1.0.0`, used in the error.
    pub requirement: &'a str,
    /// Canonical package name.
    pub package: &'a str,
    /// Provider description, such as an index URL or project URL.
    pub provider: &'a str,
    /// Kind of provider, which selects the missing-timestamp wording.
    pub provider_kind: ProviderKind,
    /// Whether the provider reports timestamps.
    pub supports_upload_time: bool,
    /// Whether the provider is a trusted localhost index.
    pub localhost: bool,
}

/// Remember which packages already warned about a skipped cooldown.
///
/// fromager keeps one process-wide set; a per-run value avoids test leakage.
#[derive(Debug, Default)]
pub struct CooldownWarnings(HashSet<String>);

impl CooldownWarnings {
    /// Record `package`; returns `true` only the first time it is seen.
    pub fn first(&mut self, package: &str) -> bool {
        self.0.insert(package.to_owned())
    }
}

/// Group index files by version, taking the newest upload time per version.
pub fn ages(files: &[IndexFile]) -> Vec<CandidateAge> {
    let mut by_version: BTreeMap<Version, Option<UploadTime>> = BTreeMap::new();
    for file in files {
        let entry = by_version.entry(file.version.clone()).or_default();
        *entry = match (*entry, file.upload_time) {
            (Some(current), Some(candidate)) => Some(current.max(candidate)),
            (current, candidate) => current.or(candidate),
        };
    }
    by_version
        .into_iter()
        .map(|(version, upload_time)| CandidateAge {
            version,
            upload_time,
        })
        .collect()
}

/// The upload time each tag candidate reports.
pub fn tag_ages(candidates: &[TagCandidate]) -> Vec<CandidateAge> {
    candidates
        .iter()
        .map(|candidate| CandidateAge {
            version: candidate.version.clone(),
            upload_time: candidate.upload_time,
        })
        .collect()
}

/// Filter `candidates` through the cooldown and reject `target` when blocked.
///
/// Blocked candidates are reported with their version and age. A provider that
/// cannot report timestamps warns once per package and skips the check. When
/// `target` is blocked the resolution error names the cooldown, matching
/// fromager's actionable messages.
pub fn check_cooldown(
    context: &CooldownContext<'_>,
    candidates: &[CandidateAge],
    target: &Version,
    cooldown: Option<Cooldown>,
    warnings: &mut CooldownWarnings,
) -> Result<()> {
    let Some(cooldown) = cooldown else {
        return Ok(());
    };
    let mut too_new: Vec<(Version, i64)> = Vec::new();
    let mut missing: Vec<Version> = Vec::new();
    let mut target_blocked = false;
    for candidate in candidates {
        match verdict(
            Some(cooldown),
            candidate.upload_time,
            context.supports_upload_time,
            context.localhost,
        ) {
            Verdict::Allowed => {}
            Verdict::Skipped => {
                if warnings.first(context.package) {
                    eprintln!(
                        "warning: release-age cooldown cannot be enforced — upload timestamp support is not implemented for {}; cooldown check skipped for {}",
                        context.provider, context.package
                    );
                }
            }
            Verdict::Blocked(BlockKind::TooNew { age_days }) => {
                eprintln!(
                    "warning: skipping {} {} published {age_days} day(s) ago (release-age cooldown: {} day(s))",
                    context.package,
                    candidate.version,
                    cooldown.min_age_days()
                );
                if candidate.version == *target {
                    target_blocked = true;
                }
                too_new.push((candidate.version.clone(), age_days));
            }
            Verdict::Blocked(BlockKind::MissingTimestamp) => {
                eprintln!(
                    "warning: skipping {} {}: upload timestamp unknown, required for the release-age cooldown",
                    context.package, candidate.version
                );
                if candidate.version == *target {
                    target_blocked = true;
                }
                missing.push(candidate.version.clone());
            }
        }
    }
    if !too_new.is_empty() || !missing.is_empty() {
        let mut versions: Vec<String> = too_new
            .iter()
            .map(|(version, _)| version.to_string())
            .chain(missing.iter().map(ToString::to_string))
            .collect();
        versions.sort();
        eprintln!(
            "warning: cooldown blocked {} version(s): {}",
            versions.len(),
            versions.join(", ")
        );
    }
    if !target_blocked {
        return Ok(());
    }
    if too_new.is_empty() {
        bail!(
            "{}",
            missing_timestamp_message(context, missing.len(), cooldown)
        );
    }
    let oldest = too_new
        .iter()
        .map(|(_, age_days)| *age_days)
        .min()
        .expect("a too-new candidate exists");
    bail!(
        "found {} candidate(s) for {} but all were published within the last {} days (release-age cooldown; oldest is {oldest} day(s) old)",
        too_new.len(),
        context.requirement,
        cooldown.min_age_days()
    );
}

/// The error for a timestamp-capable provider that returned no timestamps.
fn missing_timestamp_message(
    context: &CooldownContext<'_>,
    count: usize,
    cooldown: Cooldown,
) -> String {
    match context.provider_kind {
        ProviderKind::Index => format!(
            "found {count} candidate(s) for {} but none have upload timestamp metadata; {} may not support PEP 691 (JSON API), which is required to enforce the {}-day release-age cooldown",
            context.requirement,
            context.provider,
            cooldown.min_age_days()
        ),
        ProviderKind::Tag => format!(
            "found {count} candidate(s) for {} but none have upload timestamp metadata, which is required to enforce the {}-day release-age cooldown",
            context.requirement,
            cooldown.min_age_days()
        ),
    }
}
