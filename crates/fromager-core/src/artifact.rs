//! OCI artifact assembly for a finished wheel build.
//!
//! The release contract hands Konflux one OCI artifact whose blobs are the
//! top-level wheels and source distributions of a finished build. Assembly and
//! push shell out to the `oras` CLI, a dev and e2e dependency, never a crate
//! dependency. The wheel SBOM assertion runs before any push.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use zip::ZipArchive;

use crate::sbom::{SpdxDocument, SpdxPackage};

/// Default timeout of one `oras push` subprocess: 30 minutes, matching the
/// PEP 517 hook timeout. A hung push is killed and the error names the command
/// and the timeout.
pub const DEFAULT_ORAS_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The OCI artifact type of a fromager wheel artifact.
pub const ARTIFACT_TYPE: &str = "application/vnd.python.wheels";
/// Media type of a wheel blob.
pub const WHEEL_MEDIA_TYPE: &str = "application/zip";
/// Media type of a gzip-compressed source distribution blob.
pub const SDIST_TAR_GZ_MEDIA_TYPE: &str = "application/gzip";
/// Media type of an uncompressed tar source distribution blob.
pub const SDIST_TAR_MEDIA_TYPE: &str = "application/x-tar";
/// Media type of a zip source distribution blob.
pub const SDIST_ZIP_MEDIA_TYPE: &str = "application/zip";

/// One file pushed as a blob of the artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactBlob {
    /// Absolute path of the file.
    pub path: PathBuf,
    /// Media type recorded on the blob descriptor.
    pub media_type: &'static str,
}

/// Whether the artifact push ran, or why it was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// `oras` ran and the reference was pushed.
    Pushed,
    /// `oras` is not on `PATH`, so nothing was pushed.
    SkippedNoOras,
}

/// Verify the release contract on every wheel in `wheels_dir`.
///
/// Each wheel must carry `.dist-info/sboms/<sbom_filename>` and the SPDX
/// package entry the document describes must carry a `pkg:pypi/` PURL. A
/// wheel failing either check is a hard error naming the wheel; an empty
/// directory is an error too, because an artifact type of wheels needs at
/// least one.
///
/// Wheels are selected by their `.whl` extension, not by media type: a `.zip`
/// source distribution has the same `application/zip` media type as a wheel.
pub fn verify_wheel_sboms(wheels_dir: &Path, sbom_filename: &str) -> Result<()> {
    let wheels: Vec<PathBuf> = collect_blobs(wheels_dir)?
        .into_iter()
        .filter(|blob| is_wheel_path(&blob.path))
        .map(|blob| blob.path)
        .collect();
    ensure!(
        !wheels.is_empty(),
        "no wheels found in {}; the release artifact needs at least one wheel",
        wheels_dir.display()
    );
    for wheel in wheels {
        verify_wheel_sbom(&wheel, sbom_filename)?;
    }
    Ok(())
}

/// Collect the top-level wheels and source distributions of `artifact_dir`.
///
/// Only files are considered; the collected blobs are sorted by path so the
/// push order is stable. A missing directory yields an empty list, like the
/// finish stage's collector.
pub fn collect_blobs(artifact_dir: &Path) -> Result<Vec<ArtifactBlob>> {
    let entries = match fs::read_dir(artifact_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", artifact_dir.display()));
        }
    };
    let mut blobs = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("reading {}", artifact_dir.display()))?
            .path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if let Some(media_type) = blob_media_type(name) {
            blobs.push(ArtifactBlob { path, media_type });
        }
    }
    blobs.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(blobs)
}

/// Build the `oras push` argument vector for `reference`.
///
/// `oras` takes the reference first and one `file:media-type` argument per
/// blob. The vector excludes the program name, so callers run
/// `oras <args...>`.
pub fn push_args(
    reference: &str,
    blobs: &[ArtifactBlob],
    oci_layout_path: Option<&Path>,
    plain_http: bool,
) -> Vec<String> {
    let mut args = vec![
        "push".to_owned(),
        "--artifact-type".to_owned(),
        ARTIFACT_TYPE.to_owned(),
    ];
    if plain_http {
        args.push("--plain-http".to_owned());
    }
    if let Some(path) = oci_layout_path {
        args.push("--oci-layout-path".to_owned());
        args.push(path.display().to_string());
    }
    args.push(reference.to_owned());
    for blob in blobs {
        let name = blob
            .path
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or_default();
        args.push(format!("{name}:{}", blob.media_type));
    }
    args
}

/// Push the artifact, skipping with [`PushOutcome::SkippedNoOras`] when the
/// `oras` CLI is absent.
///
/// The caller must run [`verify_wheel_sboms`] first; the release contract
/// assertions belong before the push, and this function does not repeat them.
///
/// `blobs` are resolved relative to `artifact_dir`, which becomes the working
/// directory of the `oras` process. With `oci_layout_path`, the push targets a
/// local OCI image layout instead of a registry, which the tests use. The
/// subprocess is bounded by [`DEFAULT_ORAS_TIMEOUT`].
pub fn push_artifact(
    artifact_dir: &Path,
    reference: &str,
    blobs: &[ArtifactBlob],
    oci_layout_path: Option<&Path>,
    plain_http: bool,
) -> Result<PushOutcome> {
    if find_oras().is_none() {
        return Ok(PushOutcome::SkippedNoOras);
    }
    let args = push_args(reference, blobs, oci_layout_path, plain_http);
    let child = Command::new("oras")
        .args(&args)
        .current_dir(artifact_dir)
        .spawn()
        .with_context(|| format!("running oras push for {reference}"))?;
    let command_line = format!("oras {}", args.join(" "));
    let status = wait_for_exit(child, DEFAULT_ORAS_TIMEOUT, &command_line)?;
    ensure!(status.success(), "`{command_line}` failed with {status}");
    Ok(PushOutcome::Pushed)
}

/// Locate the `oras` executable on `PATH`.
pub fn find_oras() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join("oras"))
        .find(|candidate| candidate.is_file())
}

/// Wait for `child` to exit, killing it once `timeout` elapses.
///
/// A timeout is a hard error naming the command line and the timeout, matching
/// the shim and uv subprocess wrappers.
fn wait_for_exit(mut child: Child, timeout: Duration, command_line: &str) -> Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("`{command_line}` timed out after {timeout:?}");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Whether `path` names a wheel.
fn is_wheel_path(path: &Path) -> bool {
    path.extension().and_then(OsStr::to_str) == Some("whl")
}

/// Media type of a collected artifact, or `None` for any other file.
fn blob_media_type(name: &str) -> Option<&'static str> {
    if name.ends_with(".whl") {
        Some(WHEEL_MEDIA_TYPE)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Some(SDIST_TAR_GZ_MEDIA_TYPE)
    } else if name.ends_with(".tar") {
        Some(SDIST_TAR_MEDIA_TYPE)
    } else if name.ends_with(".zip") {
        Some(SDIST_ZIP_MEDIA_TYPE)
    } else {
        None
    }
}

/// Verify one wheel's dist-info SBOM and its PURL.
fn verify_wheel_sbom(wheel: &Path, sbom_filename: &str) -> Result<()> {
    let name = wheel
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    let file = fs::File::open(wheel).with_context(|| format!("opening {name}"))?;
    let mut archive =
        ZipArchive::new(file).with_context(|| format!("reading {name} as a wheel"))?;
    let suffix = format!(".dist-info/sboms/{sbom_filename}");
    let mut contents = None;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .with_context(|| format!("reading {name}"))?;
        let is_sbom = entry.name().is_ok_and(|name| name.ends_with(&suffix));
        if is_sbom {
            let mut text = String::new();
            entry
                .read_to_string(&mut text)
                .with_context(|| format!("reading the SBOM of {name}"))?;
            contents = Some(text);
            break;
        }
    }
    let Some(contents) = contents else {
        bail!("{name} has no dist-info SBOM at .dist-info/sboms/{sbom_filename}");
    };
    let document: SpdxDocument =
        serde_json::from_str(&contents).with_context(|| format!("parsing the SBOM of {name}"))?;
    let package = described_package(&document)
        .with_context(|| format!("{name} SBOM describes no package"))?;
    let has_pypi_purl = package.external_refs.iter().flatten().any(|reference| {
        reference.reference_type == "purl" && reference.reference_locator.starts_with("pkg:pypi/")
    });
    ensure!(
        has_pypi_purl,
        "{name} SBOM package entry has no pkg:pypi/ PURL"
    );
    Ok(())
}

/// The package the SPDX document describes (the wheel entry).
fn described_package(document: &SpdxDocument) -> Option<&SpdxPackage> {
    let id = document
        .relationships
        .iter()
        .find(|relationship| {
            relationship.spdx_element_id == "SPDXRef-DOCUMENT"
                && relationship.relationship_type == "DESCRIBES"
        })
        .map(|relationship| relationship.related_spdx_element.as_str())?;
    document
        .packages
        .iter()
        .find(|package| package.spdxid == id)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use pep440_rs::Version;

    use super::*;
    use crate::sbom::{SBOM_FILENAME, SbomSettings, SpdxDocument, generate_sbom};

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    fn spdx_document(name: &str) -> SpdxDocument {
        generate_sbom(
            &SbomSettings::default(),
            name,
            &version("1.0.0"),
            &version("1.0.0"),
            "cp312",
            "License: MIT\n",
        )
    }

    /// Write `demo-1.0.0-py3-none-any.whl` with an optional SBOM.
    fn write_wheel(dir: &Path, sbom: Option<(&str, &SpdxDocument)>) -> PathBuf {
        let path = dir.join("demo-1.0.0-py3-none-any.whl");
        let file = fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        writer
            .start_file("demo-1.0.0.dist-info/METADATA", options)
            .unwrap();
        writer
            .write_all(b"Metadata-Version: 2.1\nName: demo\nVersion: 1.0.0\nLicense: MIT\n")
            .unwrap();
        writer
            .start_file("demo-1.0.0.dist-info/WHEEL", options)
            .unwrap();
        writer
            .write_all(b"Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n")
            .unwrap();
        if let Some((filename, document)) = sbom {
            writer
                .start_file(format!("demo-1.0.0.dist-info/sboms/{filename}"), options)
                .unwrap();
            writer
                .write_all(serde_json::to_string_pretty(document).unwrap().as_bytes())
                .unwrap();
        }
        writer.finish().unwrap();
        path
    }

    #[test]
    fn test_verify_accepts_a_wheel_with_a_pypi_purl() {
        // Arrange: a wheel carrying a fromager SBOM.
        let dir = tempfile::tempdir().unwrap();
        write_wheel(dir.path(), Some((SBOM_FILENAME, &spdx_document("demo"))));

        // Act / Assert.
        verify_wheel_sboms(dir.path(), SBOM_FILENAME).unwrap();
    }

    #[test]
    fn test_verify_ignores_a_zip_sdist_next_to_a_wheel() {
        // Arrange: a `.zip` source distribution shares the wheel's media type
        // (`application/zip`) but is not a wheel.
        let dir = tempfile::tempdir().unwrap();
        write_wheel(dir.path(), Some((SBOM_FILENAME, &spdx_document("demo"))));
        fs::write(dir.path().join("demo-1.0.0.zip"), b"source distribution").unwrap();

        // Act: the zip must not be run through the wheel assertion.
        verify_wheel_sboms(dir.path(), SBOM_FILENAME).unwrap();

        // Assert: the zip is still collected as an sdist blob.
        let blobs = collect_blobs(dir.path()).unwrap();
        let zip = blobs
            .iter()
            .find(|blob| blob.path.ends_with("demo-1.0.0.zip"))
            .expect("the zip sdist must be collected");
        assert_eq!(zip.media_type, SDIST_ZIP_MEDIA_TYPE);
    }

    #[test]
    fn test_verify_rejects_a_wheel_without_an_sbom() {
        // Arrange: a wheel with no SBOM in its dist-info.
        let dir = tempfile::tempdir().unwrap();
        write_wheel(dir.path(), None);

        // Act.
        let err = verify_wheel_sboms(dir.path(), SBOM_FILENAME).unwrap_err();

        // Assert: the error names the wheel.
        assert!(
            format!("{err:#}").contains("demo-1.0.0-py3-none-any.whl"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn test_verify_rejects_an_sbom_without_a_pypi_purl() {
        // Arrange: an SBOM whose package entry carries a non-pypi purl.
        let dir = tempfile::tempdir().unwrap();
        let mut document = spdx_document("demo");
        for package in &mut document.packages {
            for reference in package.external_refs.iter_mut().flatten() {
                reference.reference_locator = "pkg:generic/demo@1.0.0".to_owned();
            }
        }
        write_wheel(dir.path(), Some((SBOM_FILENAME, &document)));

        // Act.
        let err = verify_wheel_sboms(dir.path(), SBOM_FILENAME).unwrap_err();

        // Assert: the error names the wheel and the missing purl.
        let message = format!("{err:#}");
        assert!(
            message.contains("demo-1.0.0-py3-none-any.whl"),
            "unexpected error: {message}"
        );
        assert!(message.contains("pkg:pypi/"), "unexpected error: {message}");
    }

    #[test]
    fn test_verify_honors_the_configured_sbom_filename() {
        // Arrange: the settings renamed the SBOM to `acme.spdx.json`.
        let dir = tempfile::tempdir().unwrap();
        write_wheel(dir.path(), Some(("acme.spdx.json", &spdx_document("demo"))));

        // Act / Assert: the configured name verifies, the default does not.
        verify_wheel_sboms(dir.path(), "acme.spdx.json").unwrap();
        assert!(verify_wheel_sboms(dir.path(), SBOM_FILENAME).is_err());
    }

    #[test]
    fn test_collect_blobs_assigns_media_types_and_skips_other_files() {
        // Arrange: wheels, every sdist extension, and non-artifact files.
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "demo-1.0.0-py3-none-any.whl",
            "demo-1.0.0.tar.gz",
            "demo-1.0.0.tgz",
            "demo-1.0.0.tar",
            "demo-1.0.0.zip",
            "build-order.json",
            "constraints.txt",
        ] {
            fs::write(dir.path().join(name), b"x").unwrap();
        }

        // Act.
        let blobs = collect_blobs(dir.path()).unwrap();

        // Assert: only artifacts are collected, sorted by name.
        let names: Vec<&str> = blobs
            .iter()
            .map(|blob| blob.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "demo-1.0.0-py3-none-any.whl",
                "demo-1.0.0.tar",
                "demo-1.0.0.tar.gz",
                "demo-1.0.0.tgz",
                "demo-1.0.0.zip",
            ]
        );
        assert_eq!(blobs[0].media_type, WHEEL_MEDIA_TYPE);
        assert_eq!(blobs[1].media_type, SDIST_TAR_MEDIA_TYPE);
        assert_eq!(blobs[2].media_type, SDIST_TAR_GZ_MEDIA_TYPE);
        assert_eq!(blobs[3].media_type, SDIST_TAR_GZ_MEDIA_TYPE);
        assert_eq!(blobs[4].media_type, SDIST_ZIP_MEDIA_TYPE);
    }

    #[test]
    fn test_push_args_carry_the_artifact_contract() {
        // Arrange.
        let blobs = vec![
            ArtifactBlob {
                path: PathBuf::from("/artifact/demo-1.0.0-py3-none-any.whl"),
                media_type: WHEEL_MEDIA_TYPE,
            },
            ArtifactBlob {
                path: PathBuf::from("/artifact/demo-1.0.0.tar.gz"),
                media_type: SDIST_TAR_GZ_MEDIA_TYPE,
            },
        ];

        // Act.
        let args = push_args("registry.test/fromager:wheels", &blobs, None, false);

        // Assert: reference first, then one file:media-type argument each.
        assert_eq!(
            args,
            vec![
                "push".to_owned(),
                "--artifact-type".to_owned(),
                ARTIFACT_TYPE.to_owned(),
                "registry.test/fromager:wheels".to_owned(),
                "demo-1.0.0-py3-none-any.whl:application/zip".to_owned(),
                "demo-1.0.0.tar.gz:application/gzip".to_owned(),
            ]
        );
    }

    #[test]
    fn test_push_args_add_plain_http_and_layout_options() {
        // Arrange.
        let blobs = vec![ArtifactBlob {
            path: PathBuf::from("/artifact/demo-1.0.0-py3-none-any.whl"),
            media_type: WHEEL_MEDIA_TYPE,
        }];

        // Act.
        let args = push_args(
            "fromager:wheels",
            &blobs,
            Some(Path::new("/tmp/layout")),
            true,
        );

        // Assert.
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--plain-http" && pair[1] == "--oci-layout-path")
        );
        assert!(args.iter().any(|arg| arg == "/tmp/layout"));
    }

    #[test]
    fn test_wait_for_exit_kills_a_hung_subprocess() {
        // Arrange: a child that outlives the timeout.
        let child = Command::new("sleep").arg("30").spawn().unwrap();

        // Act.
        let err = wait_for_exit(child, Duration::from_millis(100), "sleep 30").unwrap_err();

        // Assert: the error names the timeout and the command line.
        let message = format!("{err:#}");
        assert!(
            message.contains("timed out after"),
            "unexpected error: {message}"
        );
        assert!(message.contains("sleep 30"), "unexpected error: {message}");
    }
}
