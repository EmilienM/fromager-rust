//! Client for the PEP 691 JSON simple index.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use pep440_rs::Version;
use reqwest::StatusCode;
use reqwest::header::ACCEPT;
use serde::{Deserialize, Serialize};

use crate::config::{IndexConfig, is_plain_file_name};
use crate::cooldown::{self, Cooldown};
use crate::netrc::Netrc;
use crate::pytarget::{PyTarget, WheelTag, default_platforms, serves, serves_with_platforms};
use crate::requirements::canonicalize;
use crate::wheel::parse_wheel_filename;

/// Accept header value for the PEP 691 JSON simple API.
const SIMPLE_JSON_MEDIA_TYPE: &str = "application/vnd.pypi.simple.v1+json";
/// Timeout for one index request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Attempts per index: the initial request plus one retry.
const ATTEMPTS: usize = 2;
/// Archive extensions used by source distributions.
const SDIST_EXTENSIONS: [&str; 5] = [".tar.gz", ".tar.bz2", ".tar.xz", ".zip", ".tgz"];
/// Extension of a built distribution.
const WHEEL_EXTENSION: &str = ".whl";
/// Number of seconds in one day.
const SECONDS_PER_DAY: i64 = 86_400;

/// A source distribution selected from an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdistFile {
    /// File name as published on the index.
    pub filename: String,
    /// Download URL.
    pub url: String,
    /// Hex-encoded SHA-256 digest.
    pub sha256: String,
}

/// A wheel selected from a remote wheel cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedWheel {
    /// File name as published on the cache.
    pub filename: String,
    /// Download URL.
    pub url: String,
    /// Hex-encoded SHA-256 digest from the cache's `hashes` field.
    pub sha256: String,
}

/// A PEP 691 simple index response, reduced to the fields selection needs.
#[derive(Debug, Deserialize)]
struct SimpleIndex {
    files: Vec<SimpleFile>,
}

/// One file in a PEP 691 response.
#[derive(Debug, Deserialize)]
struct SimpleFile {
    filename: String,
    url: String,
    #[serde(default)]
    hashes: HashMap<String, String>,
    /// Carried by the PyPI JSON API; PEP 691 servers usually omit it.
    #[serde(default)]
    packagetype: Option<String>,
    /// ISO 8601 UTC upload timestamp; PEP 691 servers may omit it.
    #[serde(rename = "upload-time", default)]
    upload_time: Option<String>,
}

/// A candidate file from a simple index, reduced to the fields version
/// listing needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexFile {
    /// File name as published on the index.
    pub filename: String,
    /// Version parsed from the file name.
    pub version: Version,
    /// `upload-time` from the index, when present and valid.
    pub upload_time: Option<UploadTime>,
}

/// Which index files a PyPI source provider may select a version from.
///
/// This is the legacy `resolver_dist` visibility surface, which fromager's
/// PyPI provider applies while it resolves versions. Plan-time provider
/// resolution uses it the same way: a version is a candidate only when at
/// least one of its files is visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateVisibility {
    /// Whether source distributions are candidates.
    pub include_sdists: bool,
    /// Whether wheels are candidates.
    pub include_wheels: bool,
    /// Whether wheels for another platform are candidates.
    pub ignore_platform: bool,
}

impl CandidateVisibility {
    /// Every release is visible whatever its file type, matching an explicit
    /// `pypi-download` profile (fromager's `include_sdists` +
    /// `include_wheels` + `ignore_platform`).
    pub const ALL: Self = Self {
        include_sdists: true,
        include_wheels: true,
        ignore_platform: true,
    };

    /// Build a visibility from the legacy flags.
    pub fn new(include_sdists: bool, include_wheels: bool, ignore_platform: bool) -> Self {
        Self {
            include_sdists,
            include_wheels,
            ignore_platform,
        }
    }

    /// Whether `file` is a candidate for `target`.
    ///
    /// `target` is `None` when the caller resolves the version independently of
    /// a Python target; a wheel's platform is then accepted, since there is no
    /// interpreter to judge it against.
    fn admits(&self, file: &SimpleFile, target: Option<PyTarget>) -> bool {
        if is_sdist(file) {
            return self.include_sdists;
        }
        if !file.filename.ends_with(WHEEL_EXTENSION) || !self.include_wheels {
            return false;
        }
        if self.ignore_platform || target.is_none() {
            return true;
        }
        let Ok(parsed) = parse_wheel_filename(Path::new(&file.filename)) else {
            return false;
        };
        let Ok(tags) = WheelTag::from_filename_fields(&parsed.tags) else {
            return false;
        };
        serves(target.expect("checked above"), &tags)
    }
}

/// A UTC instant at second precision.
///
/// PEP 691 upload times carry sub-second precision, which neither the minute
/// formatted output nor the day count can observe, so it is discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct UploadTime {
    epoch_seconds: i64,
}

impl UploadTime {
    /// Parse a PEP 691 `upload-time` value.
    ///
    /// Accepts ISO 8601 `YYYY-MM-DDTHH:MM:SS`, an optional fractional second,
    /// and an optional UTC designator (`Z`, `+HH:MM`, or `-HH:MM`). A value
    /// without a designator is treated as UTC. Returns `None` for any other
    /// shape, so a malformed server value becomes an unknown upload time.
    pub fn parse(text: &str) -> Option<Self> {
        let (date, time) = text.split_once('T')?;
        let (year, month, day) = parse_date(date)?;
        let (hour, minute, second, offset_seconds) = parse_time(time)?;
        let local_seconds = days_from_civil(year, month, day) * SECONDS_PER_DAY
            + i64::from(hour) * 3_600
            + i64::from(minute) * 60
            + i64::from(second);
        Some(Self {
            epoch_seconds: local_seconds - i64::from(offset_seconds),
        })
    }

    /// The current UTC time at second precision.
    pub fn now() -> Self {
        let epoch_seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs() as i64);
        Self { epoch_seconds }
    }

    /// Whole days from `earlier` to `self`.
    ///
    /// Truncates toward negative infinity, matching Python's
    /// `datetime.timedelta.days`.
    pub fn days_since(self, earlier: Self) -> i64 {
        (self.epoch_seconds - earlier.epoch_seconds).div_euclid(SECONDS_PER_DAY)
    }

    /// The instant `days` whole days before `self`.
    pub fn minus_days(self, days: u32) -> Self {
        Self {
            epoch_seconds: self
                .epoch_seconds
                .saturating_sub(i64::from(days) * SECONDS_PER_DAY),
        }
    }

    /// Format as `%Y-%m-%d %H:%M` in UTC.
    pub fn minute_string(self) -> String {
        let days = self.epoch_seconds.div_euclid(SECONDS_PER_DAY);
        let seconds_of_day = self.epoch_seconds.rem_euclid(SECONDS_PER_DAY);
        let (year, month, day) = civil_from_days(days);
        let hour = seconds_of_day / 3_600;
        let minute = (seconds_of_day % 3_600) / 60;
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
    }

    /// Format as `%Y-%m-%dT%H:%M:%SZ` in UTC.
    pub fn iso8601_string(self) -> String {
        let days = self.epoch_seconds.div_euclid(SECONDS_PER_DAY);
        let seconds_of_day = self.epoch_seconds.rem_euclid(SECONDS_PER_DAY);
        let (year, month, day) = civil_from_days(days);
        let hour = seconds_of_day / 3_600;
        let minute = (seconds_of_day % 3_600) / 60;
        let second = seconds_of_day % 60;
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    }
}

/// One row of `package list-versions --format json`.
///
/// Every value is a string, matching fromager's output. Field order is the
/// serialized key order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionRow {
    /// Distribution name, as looked up.
    pub package: String,
    /// Version in canonical PEP 440 form.
    pub version: String,
    /// Latest file upload time, `%Y-%m-%d %H:%M`, or empty when unknown.
    pub upload_time: String,
    /// Whole days from the upload time to now, or empty when unknown.
    pub age_days: String,
    /// Cooldown status: `""` (no cooldown), `skipped`, `blocked`, or
    /// `available`; see [`crate::cooldown::status`].
    pub cooldown: String,
}

/// Parse every sdist and wheel in a PEP 691 response for `canonical_name`.
///
/// Files belonging to another project, files that are neither sdist nor
/// wheel, and files whose version is not valid PEP 440 are skipped. A
/// malformed `upload-time` leaves that file's time unknown.
pub fn parse_files(body: &str, canonical_name: &str) -> Result<Vec<IndexFile>> {
    parse_files_with(body, canonical_name, None)
}

/// Parse the sdist and wheel files of a PEP 691 response that `visibility`
/// admits for `target`.
///
/// This is [`parse_files`] with the legacy candidate-visibility flags applied.
/// A version is therefore a candidate only when at least one of its files is
/// visible; a wheel is platform-checked against `target` unless
/// `ignore_platform` is set. `target` is `None` when no interpreter judges the
/// wheel's platform.
pub fn parse_files_visible(
    body: &str,
    canonical_name: &str,
    visibility: CandidateVisibility,
    target: Option<PyTarget>,
) -> Result<Vec<IndexFile>> {
    parse_files_with(body, canonical_name, Some((visibility, target)))
}

/// Parse a simple index response, optionally filtering by visibility.
fn parse_files_with(
    body: &str,
    canonical_name: &str,
    visibility: Option<(CandidateVisibility, Option<PyTarget>)>,
) -> Result<Vec<IndexFile>> {
    let index: SimpleIndex = serde_json::from_str(body)
        .with_context(|| format!("parsing simple index response for {canonical_name}"))?;
    let mut files = Vec::new();
    for file in &index.files {
        if let Some((visibility, target)) = visibility
            && !visibility.admits(file, target)
        {
            continue;
        }
        let version = if is_sdist(file) {
            sdist_version(&file.filename, canonical_name)
        } else {
            wheel_version(&file.filename, canonical_name)
        };
        let Some(version) = version else {
            continue;
        };
        files.push(IndexFile {
            filename: file.filename.clone(),
            version,
            upload_time: file.upload_time.as_deref().and_then(UploadTime::parse),
        });
    }
    Ok(files)
}

/// Group `files` by version and build ascending rows.
///
/// The upload time of a version is the latest across all of its files.
/// `age_days` counts whole days from that time to `reference`. Both are empty
/// when the version has no known upload time. No cooldown is applied, so every
/// `cooldown` field is empty.
pub fn version_rows(package: &str, files: &[IndexFile], reference: UploadTime) -> Vec<VersionRow> {
    version_rows_with_cooldown(package, files, reference, None, true)
}

/// Group `files` by version and build ascending rows with cooldown statuses.
///
/// `reference` is the command-run instant used for `age_days` and, because the
/// cooldown is built from the same instant, for the cutoff. `cooldown` is
/// `None` when no cooldown applies (including a trusted localhost index), and
/// `supports_upload_time` says whether the provider reports timestamps; see
/// [`crate::cooldown::status`].
pub fn version_rows_with_cooldown(
    package: &str,
    files: &[IndexFile],
    reference: UploadTime,
    cooldown: Option<Cooldown>,
    supports_upload_time: bool,
) -> Vec<VersionRow> {
    crate::cooldown::ages(files)
        .into_iter()
        .map(|candidate| VersionRow {
            package: package.to_owned(),
            version: candidate.version.to_string(),
            upload_time: candidate
                .upload_time
                .map_or_else(String::new, UploadTime::minute_string),
            age_days: candidate
                .upload_time
                .map_or_else(String::new, |time| reference.days_since(time).to_string()),
            cooldown: cooldown::status(candidate.upload_time, cooldown, supports_upload_time)
                .to_owned(),
        })
        .collect()
}

/// Render version rows as the indented JSON array `list-versions` prints.
pub fn rows_to_json(rows: &[VersionRow]) -> Result<String> {
    serde_json::to_string_pretty(rows).context("serializing version rows")
}

/// Select the source distribution for `version` from a simple index response.
///
/// `canonical_name` must already be canonicalized. Files are matched by the
/// version parsed from their file name, never by substring: `3.9.0` does not
/// match `3.9.0rc1` or `3.19.0`. When a version ships several source archive
/// types, `.tar.gz` wins.
pub fn select_sdist(body: &str, canonical_name: &str, version: &Version) -> Result<SdistFile> {
    let index: SimpleIndex = serde_json::from_str(body)
        .with_context(|| format!("parsing simple index response for {canonical_name}"))?;
    let matching: Vec<&SimpleFile> = index
        .files
        .iter()
        .filter(|file| {
            is_sdist(file)
                && sdist_version(&file.filename, canonical_name).as_ref() == Some(version)
        })
        .collect();
    let chosen = matching
        .iter()
        .find(|file| file.filename.ends_with(".tar.gz"))
        .or_else(|| matching.first())
        .copied();
    let Some(file) = chosen else {
        bail!("no sdist found for {canonical_name} {version}");
    };
    let sha256 = file
        .hashes
        .get("sha256")
        .with_context(|| format!("sdist {} has no sha256 digest", file.filename))?;
    Ok(SdistFile {
        filename: file.filename.clone(),
        url: file.url.clone(),
        sha256: sha256.clone(),
    })
}

/// Select the wheel for `canonical_name` at exactly `version` whose build tag
/// equals `build_tag` and whose tags serve `target` from a PEP 691 response.
///
/// The match uses the same rules as the local flat-index gate: the
/// distribution name is canonicalized, the version is compared as a parsed
/// PEP 440 value (never by substring), the build tag must be present and
/// equal, and the wheel's tags must serve the target being built. Build tags
/// are target-independent, so without the tag check a cached `cp312`-specific
/// wheel would be adopted for a `cp314` build. A pure or `abi3` wheel serves
/// every later target and is adopted. A file whose name cannot be parsed as a
/// wheel is skipped rather than failing the lookup, so an unrelated malformed
/// file on the cache cannot break a build. The wheel's `sha256` digest must be
/// published; without one the file cannot be verified and is skipped. Returns
/// `None` when nothing matches, which the caller treats as a cache miss.
pub fn select_cached_wheel(
    body: &str,
    canonical_name: &str,
    version: &Version,
    build_tag: &str,
    target: PyTarget,
) -> Result<Option<CachedWheel>> {
    let index: SimpleIndex = serde_json::from_str(body)
        .with_context(|| format!("parsing simple index response for {canonical_name}"))?;
    for file in &index.files {
        if !file.filename.ends_with(WHEEL_EXTENSION) {
            continue;
        }
        // A cache publishes bare file names. A path would let an entry write
        // outside the flat index, so it is skipped like a malformed name.
        if !is_plain_file_name(&file.filename) {
            continue;
        }
        let Ok(parsed) = parse_wheel_filename(Path::new(&file.filename)) else {
            continue;
        };
        if canonicalize(&parsed.dist_name) != canonical_name
            || parsed.version != *version
            || parsed.build_tag.as_deref() != Some(build_tag)
        {
            continue;
        }
        let Ok(tags) = WheelTag::from_filename_fields(&parsed.tags) else {
            continue;
        };
        if !serves(target, &tags) {
            // A wheel built for another target must not satisfy this build.
            continue;
        }
        let Some(sha256) = file.hashes.get("sha256") else {
            continue;
        };
        return Ok(Some(CachedWheel {
            filename: file.filename.clone(),
            url: file.url.clone(),
            sha256: sha256.clone(),
        }));
    }
    Ok(None)
}

/// A prebuilt wheel selected from an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WheelFile {
    /// File name as published on the index.
    pub filename: String,
    /// Download URL.
    pub url: String,
    /// Hex-encoded SHA-256 digest.
    pub sha256: String,
}

/// Select the best prebuilt wheel for `canonical_name` at exactly `version`.
///
/// Only wheels compatible with the target Python `python` (such as `3.12`) on
/// Linux x86_64 are candidates. The compatibility check is a documented M3
/// simplification of packaging's tag system:
///
/// - the interpreter tag must be `cp{XY}`, `py{XY}`, or `py{X}`;
/// - the ABI tag must be `cp{XY}`, `abi3`, or `none`;
/// - the platform tag must be `any`, `linux_x86_64`, or a `manylinux*_x86_64`
///   tag.
///
/// Among the candidates, a binary wheel specific to the interpreter and
/// platform beats a pure-Python `py3-none-any` wheel; an equal score falls back
/// to the file name so selection is deterministic. A wheel without a published
/// `sha256` is skipped, because it could not be verified before staging.
pub fn select_prebuilt_wheel(
    body: &str,
    canonical_name: &str,
    version: &Version,
    python: &str,
) -> Result<WheelFile> {
    let index: SimpleIndex = serde_json::from_str(body)
        .with_context(|| format!("parsing simple index response for {canonical_name}"))?;
    let mut candidates: Vec<(u32, &SimpleFile, String)> = Vec::new();
    for file in &index.files {
        if !file.filename.ends_with(WHEEL_EXTENSION) {
            continue;
        }
        let Ok(parsed) = parse_wheel_filename(Path::new(&file.filename)) else {
            continue;
        };
        if canonicalize(&parsed.dist_name) != canonical_name || parsed.version != *version {
            continue;
        }
        let Some(score) = compatibility_score(&parsed.tags, python) else {
            continue;
        };
        let Some(sha256) = file.hashes.get("sha256") else {
            continue;
        };
        candidates.push((score, file, sha256.clone()));
    }
    candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.filename.cmp(&right.1.filename))
    });
    let Some((_, file, sha256)) = candidates.into_iter().next() else {
        bail!(
            "no prebuilt wheel found for {canonical_name} {version} compatible with Python {python} on linux x86_64"
        );
    };
    Ok(WheelFile {
        filename: file.filename.clone(),
        url: file.url.clone(),
        sha256,
    })
}

/// Select a prebuilt wheel while enforcing a release-age cooldown.
///
/// `select_prebuilt_wheel` compares the compatibility and digest of the pinned
/// version's wheels. This wrapper additionally checks that version's newest
/// upload time: a version inside the cooldown, or one without a timestamp on a
/// provider that reports them, is rejected. A provider that cannot report
/// timestamps (or a trusted localhost index) skips the check.
pub fn select_prebuilt_wheel_with_cooldown(
    body: &str,
    canonical_name: &str,
    version: &Version,
    python: &str,
    cooldown: Option<Cooldown>,
    supports_upload_time: bool,
    localhost: bool,
) -> Result<WheelFile> {
    check_prebuilt_cooldown(
        body,
        canonical_name,
        version,
        cooldown,
        supports_upload_time,
        localhost,
    )?;
    select_prebuilt_wheel(body, canonical_name, version, python)
}

/// Select the best prebuilt wheel for a declared Python target.
///
/// This is the target-aware form of [`select_prebuilt_wheel`]: compatibility
/// and ranking use [`crate::pytarget::serves_with_platforms`] and the target's
/// accepted tag order, so a free-threaded target rejects a GIL-specific wheel
/// and a stable-ABI wheel serves any later target.
pub fn select_prebuilt_wheel_for_target(
    body: &str,
    canonical_name: &str,
    version: &Version,
    target: PyTarget,
) -> Result<WheelFile> {
    select_prebuilt_wheel_for_target_with_cooldown(
        body,
        canonical_name,
        version,
        target,
        None,
        true,
        false,
    )
}

/// [`select_prebuilt_wheel_for_target`] with a release-age cooldown.
pub fn select_prebuilt_wheel_for_target_with_cooldown(
    body: &str,
    canonical_name: &str,
    version: &Version,
    target: PyTarget,
    cooldown: Option<Cooldown>,
    supports_upload_time: bool,
    localhost: bool,
) -> Result<WheelFile> {
    check_prebuilt_cooldown(
        body,
        canonical_name,
        version,
        cooldown,
        supports_upload_time,
        localhost,
    )?;
    let index: SimpleIndex = serde_json::from_str(body)
        .with_context(|| format!("parsing simple index response for {canonical_name}"))?;
    let platforms = default_platforms();
    let mut candidates: Vec<(u32, &SimpleFile, String)> = Vec::new();
    for file in &index.files {
        if !file.filename.ends_with(WHEEL_EXTENSION) {
            continue;
        }
        let Ok(parsed) = parse_wheel_filename(Path::new(&file.filename)) else {
            continue;
        };
        if canonicalize(&parsed.dist_name) != canonical_name || parsed.version != *version {
            continue;
        }
        let Ok(wheel_tags) = WheelTag::from_filename_fields(&parsed.tags) else {
            continue;
        };
        let Some(score) = target_compatibility_score(&wheel_tags, target, &platforms) else {
            continue;
        };
        let Some(sha256) = file.hashes.get("sha256") else {
            continue;
        };
        candidates.push((score, file, sha256.clone()));
    }
    candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.filename.cmp(&right.1.filename))
    });
    let Some((_, file, sha256)) = candidates.into_iter().next() else {
        bail!(
            "no prebuilt wheel found for {canonical_name} {version} compatible with target {target}"
        );
    };
    Ok(WheelFile {
        filename: file.filename.clone(),
        url: file.url.clone(),
        sha256,
    })
}

/// Reject a prebuilt version that violates the release-age cooldown.
fn check_prebuilt_cooldown(
    body: &str,
    canonical_name: &str,
    version: &Version,
    cooldown: Option<Cooldown>,
    supports_upload_time: bool,
    localhost: bool,
) -> Result<()> {
    if let Some(cooldown) = cooldown {
        let files = parse_files(body, canonical_name)?;
        let upload_time = cooldown::ages(&files)
            .into_iter()
            .find(|candidate| candidate.version == *version)
            .and_then(|candidate| candidate.upload_time);
        match cooldown::verdict(Some(cooldown), upload_time, supports_upload_time, localhost) {
            cooldown::Verdict::Blocked(cooldown::BlockKind::TooNew { age_days }) => bail!(
                "prebuilt wheel for {canonical_name} {version} was published {age_days} day(s) ago, inside the {}-day release-age cooldown",
                cooldown.min_age_days()
            ),
            cooldown::Verdict::Blocked(cooldown::BlockKind::MissingTimestamp) => bail!(
                "prebuilt wheel for {canonical_name} {version} has no upload timestamp, required for the {}-day release-age cooldown",
                cooldown.min_age_days()
            ),
            cooldown::Verdict::Skipped | cooldown::Verdict::Allowed => {}
        }
    }
    Ok(())
}

/// Score `wheel_tags` against `target`'s accepted tags, or `None` when the
/// wheel does not serve the target.
///
/// [`crate::pytarget::serves_with_platforms`] decides compatibility. Among
/// compatible wheels, an interpreter-specific tag outranks a generic one, an
/// exact ABI outranks the stable ABI and `none`, and a platform-specific wheel
/// outranks `any`.
fn target_compatibility_score(
    wheel_tags: &[WheelTag],
    target: PyTarget,
    platforms: &[String],
) -> Option<u32> {
    if !serves_with_platforms(target, wheel_tags, platforms) {
        return None;
    }
    let interpreter = format!("cp{}{}", target.version.0, target.version.1);
    let abi = if target.free_threaded {
        format!("{interpreter}t")
    } else {
        interpreter.clone()
    };
    let stable_abi = if target.free_threaded {
        "abi3t"
    } else {
        "abi3"
    };
    let generic = format!("py{}{}", target.version.0, target.version.1);
    let major = format!("py{}", target.version.0);
    let interpreter_score = wheel_tags
        .iter()
        .map(|tag| match tag.python.as_str() {
            python if python == interpreter => 50,
            python if python == generic => 20,
            python if python == major => 10,
            _ => 0,
        })
        .max()
        .unwrap_or(0);
    let abi_score = wheel_tags
        .iter()
        .map(|tag| match tag.abi.as_str() {
            wheel_abi if wheel_abi == abi => 30,
            wheel_abi if wheel_abi == stable_abi => 20,
            "none" => 5,
            _ => 0,
        })
        .max()
        .unwrap_or(0);
    let platform_score = wheel_tags
        .iter()
        .map(|tag| u32::from(tag.platform != "any") * 20)
        .max()
        .unwrap_or(0);
    Some(interpreter_score + abi_score + platform_score)
}

/// Score a wheel's `[python, abi, platform]` tags for the target `python`, or
/// return `None` when the wheel is not compatible.
fn compatibility_score(tags: &[String], python: &str) -> Option<u32> {
    if tags.len() != 3 {
        return None;
    }
    let compact = python.replace('.', "");
    let cp = format!("cp{compact}");
    let py = format!("py{compact}");
    let py_major = format!("py{}", python.split('.').next().unwrap_or("3"));

    let interpreter = tags[0]
        .split('.')
        .map(|tag| match tag {
            tag if tag == cp => 50,
            tag if tag == py => 20,
            tag if tag == py_major => 10,
            _ => 0,
        })
        .max()?;
    if interpreter == 0 {
        return None;
    }

    let abi = tags[1]
        .split('.')
        .map(|tag| match tag {
            tag if tag == cp => 30,
            "abi3" => 20,
            "none" => 5,
            _ => 0,
        })
        .max()?;
    if abi == 0 {
        return None;
    }

    let platform = tags[2]
        .split('.')
        .map(|tag| {
            if tag == "any" {
                0
            } else if tag == "linux_x86_64"
                || (tag.starts_with("manylinux") && tag.ends_with("x86_64"))
            {
                20
            } else {
                // musllinux (and every non-glibc or non-x86_64 tag) cannot
                // load on the glibc x86_64 target this build produces.
                -1
            }
        })
        .max()?;
    if platform < 0 {
        return None;
    }
    Some(interpreter + abi + platform as u32)
}

/// Whether `file` is a source distribution.
///
/// The `packagetype` field is used when present; otherwise the type is
/// inferred from the file name, which is all a PEP 691 response provides.
fn is_sdist(file: &SimpleFile) -> bool {
    match file.packagetype.as_deref() {
        Some(package_type) => package_type == "sdist",
        None => SDIST_EXTENSIONS
            .iter()
            .any(|extension| file.filename.ends_with(extension)),
    }
}

/// Parse the version from an sdist file name.
///
/// Strips the archive extension, then scans for a `-` where the prefix
/// canonicalizes to `canonical_name` and the suffix parses as a PEP 440
/// version. Project names may contain `-`, so every split point is tried.
fn sdist_version(filename: &str, canonical_name: &str) -> Option<Version> {
    let stem = SDIST_EXTENSIONS
        .iter()
        .find_map(|extension| filename.strip_suffix(extension))?;
    let mut end = stem.len();
    while let Some(dash) = stem[..end].rfind('-') {
        let (name, version) = (&stem[..dash], &stem[dash + 1..]);
        if canonicalize(name) == canonical_name
            && let Ok(version) = version.parse()
        {
            return Some(version);
        }
        end = dash;
    }
    None
}

/// Parse the version from a wheel file name.
///
/// PEP 427 names have the form `name-version(-build)?-python-abi-platform.whl`,
/// so at least five dash-separated fields are required. The distribution name
/// is escaped to `_`, which canonicalizes to the project name.
fn wheel_version(filename: &str, canonical_name: &str) -> Option<Version> {
    let stem = filename.strip_suffix(WHEEL_EXTENSION)?;
    let mut parts = stem.split('-');
    let name = parts.next()?;
    let version = parts.next()?;
    if stem.split('-').count() < 5 || canonicalize(name) != canonical_name {
        return None;
    }
    version.parse().ok()
}

/// Parse `YYYY-MM-DD`.
fn parse_date(date: &str) -> Option<(i64, u32, u32)> {
    let mut parts = date.split('-');
    let year = parts.next()?;
    let month = parts.next()?;
    let day = parts.next()?;
    if parts.next().is_some()
        || year.len() != 4
        || month.len() != 2
        || day.len() != 2
        || !year.chars().all(|character| character.is_ascii_digit())
    {
        return None;
    }
    let year: i64 = year.parse().ok()?;
    let month: u32 = month.parse().ok()?;
    let day: u32 = day.parse().ok()?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

/// Parse `HH:MM:SS`, an optional fractional second, and an optional UTC
/// designator, returning the clock time and its offset in seconds.
fn parse_time(time: &str) -> Option<(u32, u32, u32, i32)> {
    let (time, offset_seconds) = if let Some(time) = time.strip_suffix('Z') {
        (time, 0)
    } else if let Some(position) = time.rfind(['+', '-']) {
        (&time[..position], parse_offset(&time[position..])?)
    } else {
        (time, 0)
    };
    let (clock, fraction) = match time.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (time, None),
    };
    if let Some(fraction) = fraction
        && (fraction.is_empty() || !fraction.chars().all(|character| character.is_ascii_digit()))
    {
        return None;
    }
    let mut parts = clock.split(':');
    let hour = parts.next()?;
    let minute = parts.next()?;
    let second = parts.next()?;
    if parts.next().is_some() || hour.len() != 2 || minute.len() != 2 || second.len() != 2 {
        return None;
    }
    let hour: u32 = hour.parse().ok()?;
    let minute: u32 = minute.parse().ok()?;
    let second: u32 = second.parse().ok()?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some((hour, minute, second, offset_seconds))
}

/// Parse `+HH:MM` or `-HH:MM` into an offset in seconds.
fn parse_offset(offset: &str) -> Option<i32> {
    let sign = match offset.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, minutes) = offset[1..].split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let hours: i32 = hours.parse().ok()?;
    let minutes: i32 = minutes.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

/// Number of days in `month` of `year`.
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Whether `year` is a Gregorian leap year.
fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Days from the Unix epoch to `year-month-day`.
///
/// Howard Hinnant's `days_from_civil` algorithm, which is exact for the
/// proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (i64::from(month) + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

/// Client that looks up source distributions across ordered simple indexes.
pub struct IndexClient {
    client: reqwest::Client,
    indexes: Vec<IndexConfig>,
    /// Credentials sent to a project page whose host matches a netrc entry.
    netrc: Netrc,
}

impl IndexClient {
    /// Build a client for `indexes`, consulted in order.
    ///
    /// Project-page requests use the credentials of the `NETRC` file, when it
    /// names the request's host.
    pub fn new(indexes: Vec<IndexConfig>) -> Self {
        Self::with_netrc(indexes, Netrc::load())
    }

    /// Build a client for `indexes` with explicit netrc credentials.
    ///
    /// Used by tests and by a caller that already holds a loaded [`Netrc`].
    pub fn with_netrc(indexes: Vec<IndexConfig>, netrc: Netrc) -> Self {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .user_agent(crate::USER_AGENT)
            .build()
            .expect("building an HTTP client cannot fail");
        Self {
            client,
            indexes,
            netrc,
        }
    }

    /// Find the sdist for `canonical_name` at `version`.
    ///
    /// Indexes are tried in order and the first hit wins. M0 has no
    /// prebuilt-wheel fallback, so finding no sdist is an error.
    pub async fn find_sdist(&self, canonical_name: &str, version: &Version) -> Result<SdistFile> {
        let mut failures = Vec::new();
        for index in &self.indexes {
            let url = format!("{}/{canonical_name}/", index.url.trim_end_matches('/'));
            let result = match self.fetch(&url).await {
                Ok(body) => select_sdist(&body, canonical_name, version),
                Err(err) => Err(err),
            };
            match result {
                Ok(file) => return Ok(file),
                Err(err) => failures.push(format!("{}: {err:#}", index.name)),
            }
        }
        bail!(
            "no sdist found for {canonical_name} {version} in any configured index ({})",
            failures.join("; ")
        )
    }

    /// Fetch every sdist and wheel for `canonical_name`.
    ///
    /// Indexes are consulted in order and the first response with at least one
    /// file wins. An empty result means the project publishes no versions on
    /// any index that answered; an error means no index could be read.
    pub async fn list_files(&self, canonical_name: &str) -> Result<Vec<IndexFile>> {
        let mut failures = Vec::new();
        let mut consulted = false;
        for index in &self.indexes {
            let url = format!("{}/{canonical_name}/", index.url.trim_end_matches('/'));
            let result = match self.fetch(&url).await {
                Ok(body) => parse_files(&body, canonical_name),
                Err(err) => Err(err),
            };
            match result {
                Ok(files) if !files.is_empty() => return Ok(files),
                Ok(_) => consulted = true,
                Err(err) => failures.push(format!("{}: {err:#}", index.name)),
            }
        }
        if consulted {
            return Ok(Vec::new());
        }
        bail!(
            "no versions found for {canonical_name} in any configured index ({})",
            failures.join("; ")
        )
    }

    /// Fetch the PEP 691 page for `canonical_name` from `base_url`.
    ///
    /// Used for a single, arbitrary index such as the remote wheel cache. When
    /// the netrc file carries credentials for the index's host, they are sent
    /// as HTTP basic auth. Returns `Ok(None)` when the index answers 404, which
    /// is a cache miss rather than an error, and an error for any other
    /// failure.
    pub async fn fetch_project_page(
        &self,
        base_url: &str,
        canonical_name: &str,
    ) -> Result<Option<String>> {
        let url = format!("{}/{canonical_name}/", base_url.trim_end_matches('/'));
        self.fetch_optional(&url).await
    }

    /// GET `url` as PEP 691 JSON, retrying once, treating a 404 as `None`.
    async fn fetch_optional(&self, url: &str) -> Result<Option<String>> {
        let mut last_error = None;
        for _ in 0..ATTEMPTS {
            match self.request_optional(url).await {
                Ok(body) => return Ok(body),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.expect("at least one attempt is made"))
    }

    /// Perform one request, mapping a 404 to `Ok(None)`.
    async fn request_optional(&self, url: &str) -> Result<Option<String>> {
        let mut request = self.client.get(url).header(ACCEPT, SIMPLE_JSON_MEDIA_TYPE);
        if let Some((login, password)) = self.credentials_for(url) {
            request = request.basic_auth(login, Some(password));
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("requesting {url}"))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response
            .error_for_status()
            .with_context(|| format!("requesting {url}"))?;
        let body = response
            .text()
            .await
            .with_context(|| format!("reading response from {url}"))?;
        Ok(Some(body))
    }

    /// The netrc credentials matching `url`'s host, when it has any.
    fn credentials_for<'a>(&'a self, url: &str) -> Option<(&'a str, &'a str)> {
        let host = reqwest::Url::parse(url).ok()?.host_str()?.to_owned();
        self.netrc.credentials(&host)
    }

    /// GET `url` as PEP 691 JSON, retrying once.
    async fn fetch(&self, url: &str) -> Result<String> {
        let mut last_error = None;
        for _ in 0..ATTEMPTS {
            match self.request(url).await {
                Ok(body) => return Ok(body),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.expect("at least one attempt is made"))
    }

    /// Perform one request and return the body.
    async fn request(&self, url: &str) -> Result<String> {
        self.client
            .get(url)
            .header(ACCEPT, SIMPLE_JSON_MEDIA_TYPE)
            .send()
            .await
            .with_context(|| format!("requesting {url}"))?
            .error_for_status()
            .with_context(|| format!("requesting {url}"))?
            .text()
            .await
            .with_context(|| format!("reading response from {url}"))
    }
}
