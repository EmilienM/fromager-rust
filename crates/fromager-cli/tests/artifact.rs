//! Hermetic tests of the `fromager artifact` command's push preconditions.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

/// Contract-satisfying SPDX document for the test wheel.
const SBOM: &str = r#"{
  "spdxVersion": "SPDX-2.3",
  "dataLicense": "CC0-1.0",
  "SPDXID": "SPDXRef-DOCUMENT",
  "name": "demo-1.0.0",
  "documentNamespace": "https://spdx.test/demo-1.0.0",
  "creationInfo": {
    "created": "2026-01-01T00:00:00Z",
    "creators": ["Tool: fromager-test"]
  },
  "packages": [
    {
      "SPDXID": "SPDXRef-wheel-demo-1.0.0",
      "name": "demo",
      "versionInfo": "1.0.0",
      "downloadLocation": "NOASSERTION",
      "supplier": "NOASSERTION",
      "externalRefs": [
        {
          "referenceCategory": "PACKAGE-MANAGER",
          "referenceType": "purl",
          "referenceLocator": "pkg:pypi/demo@1.0.0"
        }
      ]
    }
  ],
  "relationships": [
    {
      "spdxElementId": "SPDXRef-DOCUMENT",
      "relationshipType": "DESCRIBES",
      "relatedSpdxElement": "SPDXRef-wheel-demo-1.0.0"
    }
  ]
}
"#;

/// Write `demo-1.0.0-py3-none-any.whl` with a valid SBOM.
fn write_wheel(dir: &Path) {
    let file = fs::File::create(dir.join("demo-1.0.0-py3-none-any.whl")).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    let mut add = |name: &str, contents: &str| {
        writer.start_file(name, options).unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    };
    add(
        "demo-1.0.0.dist-info/METADATA",
        "Metadata-Version: 2.1\nName: demo\nVersion: 1.0.0\nLicense: MIT\n",
    );
    add("demo-1.0.0.dist-info/sboms/fromager.spdx.json", SBOM);
    writer.finish().unwrap();
}

#[test]
fn test_artifact_push_without_oras_is_a_hard_error() {
    // Arrange: a valid artifact dir, and a PATH without oras.
    let root = TempDir::new().unwrap();
    let artifact = root.path().join("artifact");
    fs::create_dir_all(&artifact).unwrap();
    write_wheel(&artifact);
    let reference = "127.0.0.1:5000/fromager/demo:test";

    // Act.
    let output = Command::new(env!("CARGO_BIN_EXE_fromager"))
        .args([
            "artifact",
            "--artifact-dir",
            artifact.to_str().unwrap(),
            "--push",
            reference,
        ])
        .env_remove("PATH")
        .current_dir(root.path())
        .output()
        .expect("running the fromager binary");

    // Assert: the requested push must not report success.
    assert!(
        !output.status.success(),
        "the push must fail without oras; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("oras is not on PATH; cannot push"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains(reference),
        "the error must name the reference: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("artifact: pushed"),
        "a skipped push must not look published: {stdout}"
    );
}
