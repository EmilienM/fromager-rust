//! Declared Python targets and the wheel tags they accept.
//!
//! `packaging.tags.sys_tags()` describes the interpreter that is running.
//! Fromager builds for declared targets that are not necessarily running,
//! including free-threaded builds. This module ports fromager's
//! `cpython_target_tags()`: a [`PyTarget`] plus a platform list produces the
//! wheel tags the target accepts, and [`serves`] checks whether a wheel's
//! tags intersect them.
//!
//! GIL builds use the `abi3` stable ABI; free-threaded builds use `abi3t`
//! (PEP 803). A multi-ABI wheel such as `cp315-abi3.abi3t` carries one tag
//! per ABI and serves both modes.

use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::wheel::parse_wheel_filename;

/// A declared CPython target, parsed from a tag such as `cp312` or `cp314t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PyTarget {
    /// `(major, minor)` version, for example `(3, 12)`.
    pub version: (u32, u32),
    /// Whether this is a free-threaded (`--disable-gil`) build.
    pub free_threaded: bool,
}

impl PyTarget {
    /// Parse a CPython tag such as `cp314` or `cp314t`.
    ///
    /// The tag must match `cp(\d)(\d+)(t?)` exactly, so forms such as
    /// `pp310`, `cpython314`, `cp`, and `314t` are rejected.
    pub fn parse(tag: &str) -> Result<Self> {
        static CPYTHON_TAG: OnceLock<Regex> = OnceLock::new();
        let pattern = CPYTHON_TAG
            .get_or_init(|| Regex::new(r"^cp([0-9])([0-9]+)(t?)$").expect("valid regex"));
        let captures = pattern.captures(tag).with_context(|| {
            format!("invalid CPython tag {tag:?}, expected format like 'cp314' or 'cp314t'")
        })?;
        let major = captures[1].parse().with_context(|| {
            format!("invalid CPython tag {tag:?}: major version is not a number")
        })?;
        let minor = captures[2].parse().with_context(|| {
            format!("invalid CPython tag {tag:?}: minor version is not a number")
        })?;
        Ok(Self {
            version: (major, minor),
            free_threaded: !captures[3].is_empty(),
        })
    }

    /// The interpreter tag without the free-threaded suffix, e.g. `cp312`.
    fn interpreter(&self) -> String {
        format!("cp{}{}", self.version.0, self.version.1)
    }

    /// The `X.Y` version string, e.g. `3.14`.
    pub fn python_version(&self) -> String {
        format!("{}.{}", self.version.0, self.version.1)
    }

    /// The interpreter selector uv understands, e.g. `3.14` or `3.14t`.
    ///
    /// This is the spelling for `uv venv --python` and `UV_PYTHON`. uv
    /// resolves it to a system or uv-managed interpreter; when neither exists
    /// it fails immediately with "No interpreter found for Python X.Y in
    /// search path or managed installations" unless interpreter downloads are
    /// enabled, in which case it fetches a managed build first.
    pub fn uv_selector(&self) -> String {
        let mut selector = self.python_version();
        if self.free_threaded {
            selector.push('t');
        }
        selector
    }

    /// The interpreter-specific ABI, e.g. `cp312` or `cp314t`.
    fn abi(&self) -> String {
        let suffix = if self.free_threaded { "t" } else { "" };
        format!("{}{suffix}", self.interpreter())
    }

    /// The stable ABI supported by this target.
    ///
    /// PEP 384 introduced `abi3` in Python 3.2 for GIL builds; PEP 803
    /// introduced `abi3t` for free-threaded builds. The two are exclusive.
    fn stable_abi(&self) -> &'static str {
        if self.free_threaded { "abi3t" } else { "abi3" }
    }

    /// Whether the stable ABI exists for this version (Python 3.2 and later).
    fn has_stable_abi(&self) -> bool {
        self.version >= (3, 2)
    }
}

impl fmt::Display for PyTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let suffix = if self.free_threaded { "t" } else { "" };
        write!(f, "{}{suffix}", self.interpreter())
    }
}

/// One wheel tag: a `(python, abi, platform)` triple.
///
/// A wheel file name may compress several alternatives into a dot-separated
/// field; [`WheelTag::from_filename_fields`] expands those into individual
/// triples. The derived ordering sorts by `python`, then `abi`, then
/// `platform`, so tag sets are deterministic.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WheelTag {
    /// Python tag, e.g. `cp312` or `py3`.
    pub python: String,
    /// ABI tag, e.g. `cp312`, `abi3`, or `none`.
    pub abi: String,
    /// Platform tag, e.g. `linux_x86_64` or `any`.
    pub platform: String,
}

impl WheelTag {
    /// Expand a wheel file name's `[python, abi, platform]` fields.
    ///
    /// A compressed field such as `abi3.abi3t` becomes one tag per
    /// alternative, so the caller can match a wheel if any alternative
    /// serves the target. Compression is honored in every field.
    pub fn from_filename_fields(fields: &[String]) -> Result<Vec<Self>> {
        ensure!(
            fields.len() == 3,
            "wheel tag fields must be [python, abi, platform], found {} field(s)",
            fields.len()
        );
        let pythons = dot_alternatives(&fields[0])?;
        let abis = dot_alternatives(&fields[1])?;
        let platforms = dot_alternatives(&fields[2])?;
        let mut tags = Vec::with_capacity(pythons.len() * abis.len() * platforms.len());
        for python in &pythons {
            for abi in &abis {
                for platform in &platforms {
                    tags.push(Self {
                        python: (*python).to_owned(),
                        abi: (*abi).to_owned(),
                        platform: (*platform).to_owned(),
                    });
                }
            }
        }
        Ok(tags)
    }
}

impl fmt::Display for WheelTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}-{}", self.python, self.abi, self.platform)
    }
}

/// Split a dot-compressed tag field into its alternatives.
fn dot_alternatives(field: &str) -> Result<Vec<&str>> {
    let alternatives: Vec<&str> = field.split('.').collect();
    ensure!(
        !field.is_empty()
            && alternatives
                .iter()
                .all(|alternative| !alternative.is_empty()),
        "wheel tag field {field:?} has an empty alternative"
    );
    Ok(alternatives)
}

/// Parse a wheel file name and expand its tags into individual [`WheelTag`]s.
pub fn wheel_tags_from_filename(path: &Path) -> Result<Vec<WheelTag>> {
    let wheel = parse_wheel_filename(path)?;
    WheelTag::from_filename_fields(&wheel.tags)
}

/// Platform tags for the machine this build runs on.
///
/// On Linux this is the native `linux_<arch>` tag. The prebuilt selector in
/// `index.rs` also accepts every `manylinux*_<arch>` wheel for the target
/// architecture; [`serves_with_platforms`] shares that acceptance instead of
/// enumerating an open-ended manylinux family.
pub fn default_platforms() -> Vec<String> {
    if cfg!(target_os = "linux") {
        let arch = match std::env::consts::ARCH {
            "x86" => "i686",
            other => other,
        };
        vec![format!("linux_{arch}")]
    } else {
        // Fromager targets Linux containers. Elsewhere only pure wheels serve.
        vec!["any".to_owned()]
    }
}

/// Generate the wheel tags a CPython target accepts on `platforms`.
///
/// The order matches `packaging.tags.sys_tags()`: interpreter-specific tags
/// first, then the stable-ABI fallbacks (`abi3` for GIL builds, `abi3t` for
/// free-threaded builds), then the generic `py3-none-*` fallbacks.
pub fn target_tags(target: PyTarget, platforms: &[String]) -> Vec<WheelTag> {
    let interpreter = target.interpreter();
    let abi = target.abi();
    let stable_abi = target.stable_abi();
    let mut tags = Vec::new();

    // Interpreter-specific tag, for example cp312-cp312-linux_x86_64.
    for platform in platforms {
        tags.push(WheelTag {
            python: interpreter.clone(),
            abi: abi.clone(),
            platform: platform.clone(),
        });
    }

    // Stable ABI for the current version, for example cp312-abi3-*.
    if target.has_stable_abi() {
        for platform in platforms {
            tags.push(WheelTag {
                python: interpreter.clone(),
                abi: stable_abi.to_owned(),
                platform: platform.clone(),
            });
        }
    }

    // Interpreter tag with the `none` ABI.
    for platform in platforms {
        tags.push(WheelTag {
            python: interpreter.clone(),
            abi: "none".to_owned(),
            platform: platform.clone(),
        });
    }

    // Stable ABI down to cp32, for example cp311-abi3-* for a cp312 target.
    if target.has_stable_abi() {
        for minor in (2..target.version.1).rev() {
            let older = format!("cp{}{minor}", target.version.0);
            for platform in platforms {
                tags.push(WheelTag {
                    python: older.clone(),
                    abi: stable_abi.to_owned(),
                    platform: platform.clone(),
                });
            }
        }
    }

    // Generic compatible tags, for example py312-none-linux_x86_64.
    let compatible = py_interpreter_range(target.version);
    for version in &compatible {
        for platform in platforms {
            tags.push(WheelTag {
                python: version.clone(),
                abi: "none".to_owned(),
                platform: platform.clone(),
            });
        }
    }
    tags.push(WheelTag {
        python: interpreter.clone(),
        abi: "none".to_owned(),
        platform: "any".to_owned(),
    });
    for version in &compatible {
        tags.push(WheelTag {
            python: version.clone(),
            abi: "none".to_owned(),
            platform: "any".to_owned(),
        });
    }

    tags
}

/// Python interpreter names for the generic fallbacks, newest first.
///
/// This mirrors `packaging.tags._py_interpreter_range()`: `py312`, `py3`,
/// then `py311` down to `py30` for a 3.12 target.
fn py_interpreter_range((major, minor): (u32, u32)) -> Vec<String> {
    let mut versions = vec![format!("py{major}{minor}"), format!("py{major}")];
    for older in (0..minor).rev() {
        versions.push(format!("py{major}{older}"));
    }
    versions
}

/// Whether a wheel's tags serve `target` on the native platform.
pub fn serves(target: PyTarget, wheel_tags: &[WheelTag]) -> bool {
    serves_with_platforms(target, wheel_tags, &default_platforms())
}

/// Whether a wheel's tags serve `target` on an explicit platform list.
///
/// This is [`serves`] with the platforms parameterized for tests and for
/// callers that target a platform other than the build machine.
pub fn serves_with_platforms(
    target: PyTarget,
    wheel_tags: &[WheelTag],
    platforms: &[String],
) -> bool {
    let target_tags = target_tags(target, platforms);
    wheel_tags.iter().any(|wheel| {
        target_tags.iter().any(|target_tag| {
            target_tag.python == wheel.python
                && target_tag.abi == wheel.abi
                && platform_compatible(&target_tag.platform, &wheel.platform)
        })
    })
}

/// Whether a wheel platform tag runs on a target platform tag.
///
/// This mirrors the prebuilt selector's platform list in `index.rs`: the
/// native `linux_<arch>` platform runs `manylinux*_<arch>` wheels, and every
/// platform runs `any` wheels.
fn platform_compatible(target_platform: &str, wheel_platform: &str) -> bool {
    if target_platform == wheel_platform || wheel_platform == "any" {
        return true;
    }
    let Some(arch) = target_platform.strip_prefix("linux_") else {
        return false;
    };
    wheel_platform.starts_with("manylinux") && wheel_platform.ends_with(arch)
}
