//! Hermetic, `oras`-gated round-trip of the release artifact assembly.
//!
//! The test builds a finished artifact directory, verifies the wheel SBOM
//! contract, pushes the blobs into a local OCI image layout with the `oras`
//! CLI, and pulls them back to re-verify their digests. It skips with a notice
//! when `oras` is not on `PATH`, so the hermetic suite never depends on it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use fromager_core::artifact::{
    PushOutcome, collect_blobs, find_oras, push_artifact, verify_wheel_sboms,
};
use fromager_core::sbom::{SBOM_FILENAME, SbomSettings, generate_sbom};
use pep440_rs::Version;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

/// Write `demo-1.0.0-py3-none-any.whl` with a fromager SBOM.
fn write_wheel(dir: &Path) -> PathBuf {
    let path = dir.join("demo-1.0.0-py3-none-any.whl");
    let document = generate_sbom(
        &SbomSettings::default(),
        "demo",
        &version("1.0.0"),
        &version("1.0.0"),
        "cp312",
        "License: MIT\n",
    );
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
        .start_file(
            format!("demo-1.0.0.dist-info/sboms/{SBOM_FILENAME}"),
            options,
        )
        .unwrap();
    writer
        .write_all(serde_json::to_string_pretty(&document).unwrap().as_bytes())
        .unwrap();
    writer.finish().unwrap();
    path
}

fn sha256(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn test_artifact_round_trip_through_a_local_oci_layout() {
    // Arrange: a finished artifact directory with a wheel and an sdist.
    let root = TempDir::new().unwrap();
    let artifact = root.path().join("artifact");
    fs::create_dir_all(&artifact).unwrap();
    let wheel = write_wheel(&artifact);
    let sdist = artifact.join("demo-1.0.0.tar.gz");
    fs::write(&sdist, b"source distribution").unwrap();

    // The contract assertion passes before any push.
    verify_wheel_sboms(&artifact, SBOM_FILENAME).unwrap();
    let blobs = collect_blobs(&artifact).unwrap();
    assert_eq!(blobs.len(), 2);

    if find_oras().is_none() {
        eprintln!("skipping the oras artifact round-trip: oras is not on PATH");
        return;
    }

    // Act: push into a local OCI layout and pull the tree back.
    let layout = root.path().join("layout");
    let outcome = push_artifact(&artifact, "fromager:e2e", &blobs, Some(&layout), false).unwrap();
    assert_eq!(outcome, PushOutcome::Pushed);

    let pulled = root.path().join("pulled");
    fs::create_dir_all(&pulled).unwrap();
    let output = Command::new("oras")
        .args([
            "pull",
            "--oci-layout-path",
            layout.to_str().unwrap(),
            "-o",
            pulled.to_str().unwrap(),
            "fromager:e2e",
        ])
        .output()
        .expect("running oras pull");
    assert!(
        output.status.success(),
        "oras pull failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Assert: the pulled tree keeps the same file digests.
    assert_eq!(
        sha256(&pulled.join("demo-1.0.0-py3-none-any.whl")),
        sha256(&wheel)
    );
    assert_eq!(sha256(&pulled.join("demo-1.0.0.tar.gz")), sha256(&sdist));

    // Assert: the manifest carries the wheel artifact type.
    let output = Command::new("oras")
        .args([
            "manifest",
            "fetch",
            "--oci-layout-path",
            layout.to_str().unwrap(),
            "fromager:e2e",
        ])
        .output()
        .expect("running oras manifest fetch");
    assert!(
        output.status.success(),
        "oras manifest fetch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest = String::from_utf8_lossy(&output.stdout);
    assert!(
        manifest.contains("\"artifactType\":\"application/vnd.python.wheels\""),
        "unexpected manifest: {manifest}"
    );
}
