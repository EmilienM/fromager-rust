//! Shared environment and index-argument construction for uv subprocesses.
//!
//! Every uv invocation in the plan, prepare, and build stages builds its
//! environment here. The parent environment is reduced to the variables a
//! build needs, and the uv variables the stage owns are set explicitly. Parent
//! `UV_*` variables are never inherited: a caller's `UV_INDEX`,
//! `UV_EXTRA_INDEX_URL`, `UV_FIND_LINKS`, or `UV_OFFLINE` must not add package
//! sources or change resolution behind the settings file's back.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::config::Settings;
use crate::requirements::canonicalize;

/// Directory under the work dir holding uv's cache.
pub(crate) const UV_CACHE_DIR: &str = "uv-cache";

/// Default timeout of a uv invocation run by the build and prepare stages.
///
/// A hung uv process would otherwise stall a worker forever. Ten minutes is
/// far above the time a local-wheel install or an installed-package listing
/// needs, while still bounding an unexpected hang.
pub(crate) const DEFAULT_UV_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Reduce `vars` to the parent variables the build needs.
///
/// `PATH`, `HOME`, `LANG`, `TMPDIR`, `RUSTUP_HOME`, `CARGO_HOME`, `NETRC`, and
/// any `LC_*` locale variable are kept; everything else, in particular every
/// `UV_*` variable, is dropped. `NETRC` points uv at a credentials file for an
/// authenticated index and is read natively by uv.
pub(crate) fn filtered_env<I>(vars: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    vars.into_iter()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let value = value.into_string().ok()?;
            let keep = matches!(
                key.as_str(),
                "PATH" | "HOME" | "LANG" | "TMPDIR" | "RUSTUP_HOME" | "CARGO_HOME" | "NETRC"
            ) || key.starts_with("LC_");
            keep.then_some((key, value))
        })
        .collect()
}

/// The filtered parent environment of the current process.
pub(crate) fn filtered_parent_env() -> BTreeMap<String, String> {
    filtered_env(std::env::vars_os())
}

/// The filtered parent environment with `extra_env` layered on top.
pub(crate) fn subprocess_env(extra_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = filtered_parent_env();
    env.extend(
        extra_env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    env
}

/// The environment of a uv invocation, built from `parent`.
///
/// The uv cache is scoped to the work dir; `python` is the interpreter
/// selector uv sees through `UV_PYTHON`, so a per-target build never inherits
/// the ambient interpreter. `offline` adds `UV_OFFLINE=1`. Nothing else from
/// `parent` survives.
pub(crate) fn uv_env_from<I>(
    parent: I,
    work_dir: &Path,
    offline: bool,
    python: &str,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut env = filtered_env(parent);
    env.insert(
        "UV_CACHE_DIR".to_owned(),
        work_dir.join(UV_CACHE_DIR).to_string_lossy().into_owned(),
    );
    env.insert("UV_PYTHON".to_owned(), python.to_owned());
    if offline {
        env.insert("UV_OFFLINE".to_owned(), "1".to_owned());
    }
    env
}

/// The environment of a uv invocation, built from the current process.
pub(crate) fn uv_env(
    work_dir: &Path,
    settings: &Settings,
    offline: bool,
) -> BTreeMap<String, String> {
    uv_env_from(std::env::vars_os(), work_dir, offline, &settings.python)
}

/// The environment of a uv invocation for an explicit interpreter selector.
///
/// Build and prepare use the per-target selector (`3.14` or `3.14t`) instead
/// of the legacy settings `python` value, so the interpreter a uv command sees
/// matches the package's own target.
pub(crate) fn uv_env_for_python(
    work_dir: &Path,
    offline: bool,
    python: &str,
) -> BTreeMap<String, String> {
    uv_env_from(std::env::vars_os(), work_dir, offline, python)
}

/// The index arguments of a uv install.
///
/// The first configured index is uv's default index and the remaining ones are
/// extra indexes, so no unconfigured PyPI fallback is layered underneath. With
/// no indexes configured, index lookups are disabled entirely. This is the
/// single place that renders the settings indexes as uv arguments.
pub(crate) fn index_args(settings: &Settings) -> Vec<String> {
    let mut args = Vec::new();
    let mut indexes = settings.indexes.iter();
    if let Some(default_index) = indexes.next() {
        args.push("--default-index".to_owned());
        args.push(default_index.url.clone());
        for index in indexes {
            args.push("--index".to_owned());
            args.push(index.url.clone());
        }
    } else {
        args.push("--no-index".to_owned());
    }
    args
}

/// The index arguments of a uv install with the remote wheel cache as an extra
/// index.
///
/// The cache serves the stage index's wheels, so an install can resolve build
/// requirements from it. It is layered on top of the configured indexes. When
/// no index is configured but a cache is, `--no-index` is dropped so the cache
/// is still consulted.
pub(crate) fn index_args_with_cache(settings: &Settings, cache_url: Option<&str>) -> Vec<String> {
    let mut args = index_args(settings);
    if let Some(url) = cache_url {
        if args
            .first()
            .is_some_and(|argument| argument == "--no-index")
        {
            args.clear();
        }
        args.push("--index".to_owned());
        args.push(url.to_owned());
    }
    args
}

/// One package row of `uv pip list --format json`.
#[derive(Debug, Deserialize)]
struct InstalledPackage {
    name: String,
    version: String,
}

/// Return the versions installed in the venv at `venv_python`, keyed by
/// canonical package name.
///
/// This is the resolved version of every build requirement the stages installed,
/// so build-dependency edges can name a real version without a second network
/// resolution. `python` is the target selector uv sees through `UV_PYTHON`.
pub(crate) async fn installed_versions(
    venv_python: &Path,
    work_dir: &Path,
    python: &str,
) -> Result<BTreeMap<String, String>> {
    let mut command = tokio::process::Command::new("uv");
    command
        .arg("pip")
        .arg("list")
        .arg("--python")
        .arg(venv_python)
        .arg("--format")
        .arg("json")
        .current_dir(work_dir)
        .env_clear()
        .envs(uv_env_for_python(work_dir, false, python))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = command
        .spawn()
        .context("running `uv pip list`; uv must be installed and on PATH")?;
    let output = tokio::time::timeout(DEFAULT_UV_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "`uv pip list --python {}` timed out after {DEFAULT_UV_TIMEOUT:?}",
                venv_python.display()
            )
        })?
        .context("waiting for `uv pip list`")?;
    ensure!(
        output.status.success(),
        "`uv pip list` for {} failed: {}",
        venv_python.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let packages: Vec<InstalledPackage> =
        serde_json::from_slice(&output.stdout).context("parsing the output of `uv pip list`")?;
    Ok(packages
        .into_iter()
        .map(|package| (canonicalize(&package.name), package.version))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::IndexConfig;

    /// An environment shaped like a caller that tries to redirect uv.
    fn hostile_parent() -> Vec<(OsString, OsString)> {
        vec![
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("HOME"), OsString::from("/home/build")),
            (OsString::from("LANG"), OsString::from("C.UTF-8")),
            (OsString::from("LC_ALL"), OsString::from("C.UTF-8")),
            (OsString::from("TMPDIR"), OsString::from("/tmp")),
            (
                OsString::from("RUSTUP_HOME"),
                OsString::from("/home/build/.rustup"),
            ),
            (
                OsString::from("CARGO_HOME"),
                OsString::from("/home/build/.cargo"),
            ),
            (
                OsString::from("NETRC"),
                OsString::from("/home/build/.netrc"),
            ),
            (OsString::from("SOME_OTHER_VAR"), OsString::from("dropped")),
            (OsString::from("GH_TOKEN"), OsString::from("gh-secret")),
            (
                OsString::from("GITHUB_TOKEN"),
                OsString::from("github-secret"),
            ),
            (
                OsString::from("UV_INDEX"),
                OsString::from("https://attacker.test/simple/"),
            ),
            (
                OsString::from("UV_EXTRA_INDEX_URL"),
                OsString::from("https://attacker.test/extra/"),
            ),
            (
                OsString::from("UV_FIND_LINKS"),
                OsString::from("/attacker/wheels"),
            ),
            (OsString::from("UV_OFFLINE"), OsString::from("1")),
        ]
    }

    #[test]
    fn test_filtered_env_keeps_only_allowed_variables() {
        // Act
        let env = filtered_env(hostile_parent());

        // Assert: build essentials survive, everything else is dropped.
        assert_eq!(env["PATH"], "/usr/bin:/bin");
        assert_eq!(env["HOME"], "/home/build");
        assert_eq!(env["LANG"], "C.UTF-8");
        assert_eq!(env["LC_ALL"], "C.UTF-8");
        assert_eq!(env["TMPDIR"], "/tmp");
        assert_eq!(env["RUSTUP_HOME"], "/home/build/.rustup");
        assert_eq!(env["CARGO_HOME"], "/home/build/.cargo");
        assert_eq!(env["NETRC"], "/home/build/.netrc");
        assert!(!env.contains_key("SOME_OTHER_VAR"));
        for key in [
            "UV_INDEX",
            "UV_EXTRA_INDEX_URL",
            "UV_FIND_LINKS",
            "UV_OFFLINE",
            // The GitHub token is read by our own HTTP client only; a build
            // subprocess must never inherit it.
            "GH_TOKEN",
            "GITHUB_TOKEN",
        ] {
            assert!(
                !env.contains_key(key),
                "{key} from the parent environment must be dropped"
            );
        }
    }

    #[test]
    fn test_uv_env_ignores_hostile_parent_variables() {
        // Arrange
        let settings = Settings::default();

        // Act
        let online = uv_env_from(hostile_parent(), Path::new("/work"), false, "3.12");
        let offline = uv_env_from(hostile_parent(), Path::new("/work"), true, "3.12");

        // Assert: the caller's uv sources and flags never reach uv, while the
        // ones the stage owns are set.
        for key in ["UV_INDEX", "UV_EXTRA_INDEX_URL", "UV_FIND_LINKS"] {
            assert!(!online.contains_key(key), "{key} must not be inherited");
        }
        assert!(!online.contains_key("UV_OFFLINE"));
        assert_eq!(
            online["UV_CACHE_DIR"],
            Path::new("/work/uv-cache").display().to_string()
        );
        assert_eq!(online["UV_PYTHON"], "3.12");
        assert_eq!(offline.get("UV_OFFLINE").map(String::as_str), Some("1"));
        // The settings-based helper keeps the legacy default.
        assert_eq!(
            uv_env(Path::new("/work"), &settings, false)["UV_PYTHON"],
            "3.12"
        );
    }

    #[test]
    fn test_uv_env_for_python_uses_the_target_selector() {
        // Act: a free-threaded target's selector, not the settings python.
        let env = uv_env_for_python(Path::new("/work"), false, "3.14t");

        // Assert
        assert_eq!(env["UV_PYTHON"], "3.14t");
    }

    #[test]
    fn test_index_args_first_index_is_default() {
        // Arrange
        let settings = Settings {
            indexes: vec![
                IndexConfig {
                    name: "primary".to_owned(),
                    url: "https://primary.test/simple/".to_owned(),
                },
                IndexConfig {
                    name: "extra".to_owned(),
                    url: "https://extra.test/simple/".to_owned(),
                },
            ],
            ..Settings::default()
        };

        // Act
        let args = index_args(&settings);

        // Assert
        assert_eq!(
            args,
            vec![
                "--default-index",
                "https://primary.test/simple/",
                "--index",
                "https://extra.test/simple/",
            ]
        );
    }

    #[test]
    fn test_index_args_without_indexes_disables_lookups() {
        // Arrange
        let settings = Settings {
            indexes: Vec::new(),
            ..Settings::default()
        };

        // Act
        let args = index_args(&settings);

        // Assert
        assert_eq!(args, vec!["--no-index"]);
    }

    #[test]
    fn test_index_args_with_cache_adds_extra_index() {
        // Arrange
        let settings = Settings {
            indexes: vec![IndexConfig {
                name: "primary".to_owned(),
                url: "https://primary.test/simple/".to_owned(),
            }],
            ..Settings::default()
        };

        // Act
        let args = index_args_with_cache(&settings, Some("https://cache.test/simple/"));

        // Assert: the configured index stays the default and the cache is extra.
        assert_eq!(
            args,
            vec![
                "--default-index",
                "https://primary.test/simple/",
                "--index",
                "https://cache.test/simple/",
            ]
        );
    }

    #[test]
    fn test_index_args_with_cache_replaces_no_index() {
        // Arrange: no configured index, only a cache.
        let settings = Settings {
            indexes: Vec::new(),
            ..Settings::default()
        };

        // Act
        let args = index_args_with_cache(&settings, Some("https://cache.test/simple/"));

        // Assert: `--no-index` would hide the cache, so it is dropped.
        assert_eq!(args, vec!["--index", "https://cache.test/simple/"]);
    }
}
