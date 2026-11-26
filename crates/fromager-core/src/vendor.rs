//! Cargo vendoring: make Rust build backends build offline.
//!
//! A Python package that builds through maturin or setuptools-rust compiles a
//! Rust crate, whose dependencies must be downloaded at build time. Vendoring
//! copies them into the source tree during prepare, so the build stage can run
//! with networking disabled.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use pep508_rs::{Requirement, VerbatimUrl};

use crate::requirements::canonicalize;
use crate::uv::filtered_parent_env;

/// Directory under the source tree receiving vendored crates.
const VENDOR_DIR: &str = "vendor";
/// Cargo configuration file, relative to the source tree.
const CARGO_CONFIG_DIR: &str = ".cargo";
/// Cargo configuration file name, relative to [`CARGO_CONFIG_DIR`].
const CARGO_CONFIG_FILE: &str = "config.toml";
/// Checksum manifest written by `cargo vendor` for each crate.
const CHECKSUM_FILE: &str = ".cargo-checksum.json";

/// Cargo manifests to vendor and the directory cargo treats as their project
/// root.
struct ManifestSet {
    /// Manifest paths passed to `cargo vendor`.
    manifests: Vec<PathBuf>,
    /// Directory receiving `vendor/` and `.cargo/config.toml`.
    rust_root: PathBuf,
}

/// A Rust build backend that cargo vendoring supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RustBackend {
    /// The maturin build backend.
    Maturin,
    /// The setuptools-rust build requirement.
    SetuptoolsRust,
}

impl RustBackend {
    /// The name that selects this backend in `[build-system]`.
    fn name(self) -> &'static str {
        match self {
            RustBackend::Maturin => "maturin",
            RustBackend::SetuptoolsRust => "setuptools-rust",
        }
    }
}

/// Return true when `pyproject` declares a Rust build backend.
///
/// `[build-system]` marks a Rust project when its `build-backend` is
/// `maturin` or when one of its `requires` entries is named `maturin` or
/// `setuptools-rust`.
pub fn detect_rust_backend(pyproject: &toml::Table) -> bool {
    rust_backend(pyproject).is_some()
}

/// The Rust build backend declared by `pyproject`, if any.
fn rust_backend(pyproject: &toml::Table) -> Option<RustBackend> {
    let build_system = pyproject.get("build-system")?;
    let backend = build_system
        .get("build-backend")
        .and_then(toml::Value::as_str);
    for candidate in [RustBackend::Maturin, RustBackend::SetuptoolsRust] {
        if backend == Some(candidate.name()) {
            return Some(candidate);
        }
    }
    for spec in build_system.get("requires")?.as_array()? {
        let Some(spec) = spec.as_str() else {
            continue;
        };
        let Ok(requirement) = spec.parse::<Requirement<VerbatimUrl>>() else {
            continue;
        };
        let name = canonicalize(requirement.name.as_ref());
        for candidate in [RustBackend::Maturin, RustBackend::SetuptoolsRust] {
            if name == candidate.name() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Vendor the Rust crates of the source tree at `source_dir`.
///
/// Returns false without changing anything when the package is not a Rust
/// package (no `pyproject.toml`, no maturin or setuptools-rust build backend)
/// or when no cargo manifest can be found. Otherwise `cargo vendor` copies the
/// crates into the Rust project root's `vendor` directory, precompiled archives
/// are shrunk, and `.cargo/config.toml` is made to build from that directory.
/// The root is `source_dir`, or `source_dir/rust` for maturin's alternate src
/// layout. Vendoring writes nothing into the wheel itself.
pub fn vendor_rust(source_dir: &Path) -> Result<bool> {
    let pyproject_path = source_dir.join("pyproject.toml");
    if !pyproject_path.is_file() {
        return Ok(false);
    }
    let contents = fs::read_to_string(&pyproject_path)
        .with_context(|| format!("reading {}", pyproject_path.display()))?;
    let pyproject: toml::Table = contents
        .parse()
        .with_context(|| format!("parsing {}", pyproject_path.display()))?;
    let Some(backend) = rust_backend(&pyproject) else {
        return Ok(false);
    };
    let ManifestSet {
        manifests,
        rust_root,
    } = resolve_manifests(source_dir, &pyproject, backend);
    if manifests.is_empty() {
        eprintln!(
            "warning: {} uses {}, but no Cargo.toml manifest was found; skipping cargo vendoring",
            source_dir.display(),
            backend.name()
        );
        return Ok(false);
    }

    verify_cargo()?;
    let vendor_dir = rust_root.join(VENDOR_DIR);
    fs::create_dir_all(&vendor_dir)
        .with_context(|| format!("creating {}", vendor_dir.display()))?;
    cargo_vendor(&manifests, &vendor_dir, &rust_root)?;
    shrink_vendor_dir(&vendor_dir)?;
    write_cargo_config(&rust_root)?;
    Ok(true)
}

/// Resolve the cargo manifests that `cargo vendor` should vendor and the root
/// directory holding them.
///
/// `tool.maturin.manifest-path` wins for maturin; setuptools-rust uses the
/// `path` of every `tool.setuptools-rust.ext-modules` entry. With neither, the
/// root `Cargo.toml` is used when present. Maturin's alternate src layout,
/// where the crate lives in `rust/Cargo.toml`, is the last resort; the vendor
/// directory and cargo config then land in `rust/` so cargo finds them relative
/// to the manifest.
fn resolve_manifests(
    source_dir: &Path,
    pyproject: &toml::Table,
    backend: RustBackend,
) -> ManifestSet {
    let mut manifests = Vec::new();
    let mut rust_root = source_dir.to_path_buf();
    match backend {
        RustBackend::Maturin => {
            if let Some(path) =
                tool_value(pyproject, "maturin", "manifest-path").and_then(toml::Value::as_str)
            {
                manifests.push(source_dir.join(path));
            }
        }
        RustBackend::SetuptoolsRust => {
            let modules = tool_value(pyproject, "setuptools-rust", "ext-modules")
                .and_then(toml::Value::as_array);
            for module in modules.into_iter().flatten() {
                if let Some(path) = module.get("path").and_then(toml::Value::as_str) {
                    manifests.push(source_dir.join(path));
                }
            }
        }
    }
    if manifests.is_empty() {
        let root = source_dir.join("Cargo.toml");
        let rust_manifest = source_dir.join("rust").join("Cargo.toml");
        if root.is_file() {
            manifests.push(root);
        } else if backend == RustBackend::Maturin && rust_manifest.is_file() {
            rust_root = source_dir.join("rust");
            manifests.push(rust_manifest);
        }
    }
    ManifestSet {
        manifests,
        rust_root,
    }
}

/// The value at `tool.<tool>.<key>` of `pyproject`.
fn tool_value<'a>(pyproject: &'a toml::Table, tool: &str, key: &str) -> Option<&'a toml::Value> {
    pyproject.get("tool")?.get(tool)?.get(key)
}

/// Verify the `cargo` binary is available on PATH.
fn verify_cargo() -> Result<()> {
    let output = Command::new("cargo")
        .arg("--version")
        .env_clear()
        .envs(filtered_parent_env())
        .output()
        .context("`cargo` is required to vendor Rust crates but was not found on PATH")?;
    ensure!(
        output.status.success(),
        "`cargo --version` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Run `cargo vendor` to copy the manifests' crates into `vendor_dir`.
///
/// `rust_root` holds the manifests and receives the vendored sources.
/// `--locked` is deliberately not passed: a dependency-free package may have no
/// lockfile yet, and the prepare phase may use the network.
fn cargo_vendor(manifests: &[PathBuf], vendor_dir: &Path, rust_root: &Path) -> Result<()> {
    let (first, rest) = manifests
        .split_first()
        .context("no cargo manifest to vendor")?;
    let mut command = Command::new("cargo");
    command
        .arg("vendor")
        .arg(format!("--manifest-path={}", first.display()));
    for manifest in rest {
        command.arg(format!("--sync={}", manifest.display()));
    }
    command
        .arg(vendor_dir)
        .env_clear()
        .envs(filtered_parent_env());
    let output = command
        .output()
        .with_context(|| format!("running `cargo vendor` for {}", rust_root.display()))?;
    ensure!(
        output.status.success(),
        "`cargo vendor` for {} failed: {}",
        rust_root.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Shrink every vendored crate under `vendor_dir`.
///
/// Precompiled static libraries (`**/*.a`, `**/*.lib`) are only useful on
/// Windows, macOS, and iOS. Each one is replaced by an empty file and its entry
/// is dropped from the crate's `.cargo-checksum.json`, because cargo verifies
/// the checksums of vendored files.
pub fn shrink_vendor_dir(vendor_dir: &Path) -> Result<()> {
    if !vendor_dir.is_dir() {
        return Ok(());
    }
    for entry in
        fs::read_dir(vendor_dir).with_context(|| format!("reading {}", vendor_dir.display()))?
    {
        let crate_dir = entry
            .with_context(|| format!("reading {}", vendor_dir.display()))?
            .path();
        if crate_dir.is_dir() {
            shrink_crate(&crate_dir)?;
        }
    }
    Ok(())
}

/// Empty the precompiled archives of one vendored crate and update its
/// checksum manifest.
fn shrink_crate(crate_dir: &Path) -> Result<()> {
    let mut archives = Vec::new();
    collect_archives(crate_dir, &mut archives)?;
    if archives.is_empty() {
        return Ok(());
    }
    let checksum_path = crate_dir.join(CHECKSUM_FILE);
    let checksums = if checksum_path.is_file() {
        let contents = fs::read_to_string(&checksum_path)
            .with_context(|| format!("reading {}", checksum_path.display()))?;
        Some(
            serde_json::from_str::<serde_json::Value>(&contents)
                .with_context(|| format!("parsing {}", checksum_path.display()))?,
        )
    } else {
        None
    };
    let mut removed = Vec::with_capacity(archives.len());
    for archive in &archives {
        fs::write(archive, b"").with_context(|| format!("emptying {}", archive.display()))?;
        removed.push(checksum_key(crate_dir, archive));
    }
    if let Some(mut checksums) = checksums {
        if let Some(files) = checksums
            .get_mut("files")
            .and_then(serde_json::Value::as_object_mut)
        {
            for key in &removed {
                files.remove(key);
            }
        }
        fs::write(&checksum_path, serde_json::to_string(&checksums)?)
            .with_context(|| format!("writing {}", checksum_path.display()))?;
    }
    Ok(())
}

/// Collect every regular file under `directory` with an `.a` or `.lib`
/// extension.
fn collect_archives(directory: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    for entry in
        fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))?
    {
        let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading {}", path.display()))?;
        if file_type.is_dir() {
            collect_archives(&path, found)?;
        } else if file_type.is_file()
            && matches!(
                path.extension().and_then(|extension| extension.to_str()),
                Some("a" | "lib")
            )
        {
            found.push(path);
        }
    }
    Ok(())
}

/// The `.cargo-checksum.json` key of `file` inside `crate_dir`.
fn checksum_key(crate_dir: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(crate_dir).unwrap_or(file);
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Write or merge `<rust_root>/.cargo/config.toml` so cargo builds from
/// `vendor`.
///
/// Other tables of an existing configuration are preserved. The `[source]`
/// table is replaced, matching fromager, so `crates-io` always resolves through
/// `vendored-sources`.
fn write_cargo_config(rust_root: &Path) -> Result<()> {
    let cargo_dir = rust_root.join(CARGO_CONFIG_DIR);
    let config_path = cargo_dir.join(CARGO_CONFIG_FILE);
    fs::create_dir_all(&cargo_dir).with_context(|| format!("creating {}", cargo_dir.display()))?;
    let mut config = if config_path.is_file() {
        let contents = fs::read_to_string(&config_path)
            .with_context(|| format!("reading {}", config_path.display()))?;
        contents
            .parse::<toml::Table>()
            .with_context(|| format!("parsing {}", config_path.display()))?
    } else {
        toml::Table::new()
    };
    let mut crates_io = toml::Table::new();
    crates_io.insert(
        "replace-with".to_owned(),
        toml::Value::String("vendored-sources".to_owned()),
    );
    let mut vendored_sources = toml::Table::new();
    vendored_sources.insert(
        "directory".to_owned(),
        toml::Value::String(VENDOR_DIR.to_owned()),
    );
    let mut source = toml::Table::new();
    source.insert("crates-io".to_owned(), toml::Value::Table(crates_io));
    source.insert(
        "vendored-sources".to_owned(),
        toml::Value::Table(vendored_sources),
    );
    config.insert("source".to_owned(), toml::Value::Table(source));
    let contents = toml::to_string(&config)
        .with_context(|| format!("serializing {}", config_path.display()))?;
    fs::write(&config_path, contents).with_context(|| format!("writing {}", config_path.display()))
}
