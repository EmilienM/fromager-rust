//! Tests for verified downloads, build-system parsing, and the prepare stage.

use std::fs;
use std::path::{Path, PathBuf};

use fromager_core::config::Settings;
use fromager_core::plan::{Plan, PlanMode, PlanPackage, write_plan};
use fromager_core::prepare::{download_with_digest, prepare, read_build_system, stage_source};
use pep440_rs::Version;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Serve `bytes` once per connection on a local port and return the URL.
async fn serve_bytes(bytes: Vec<u8>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body = bytes.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                loop {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            request.extend_from_slice(&buffer[..read]);
                            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}/sample-1.0.0.tar.gz")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/sdists")
        .join(name)
}

#[tokio::test]
async fn test_download_digest_mismatch() {
    // Arrange: the server sends bytes that do not match the expected digest.
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("sample-1.0.0.tar.gz");
    let served = b"these are not the expected bytes".to_vec();
    let actual = sha256_hex(&served);
    let expected = "0".repeat(64);
    let url = serve_bytes(served).await;

    // Act
    let err = download_with_digest(&url, &expected, &dest)
        .await
        .unwrap_err();

    // Assert: both digests are reported and no partial file is left behind.
    let message = format!("{err:#}");
    assert!(
        message.contains(&expected),
        "error must name the expected digest, got: {message}"
    );
    assert!(
        message.contains(&actual),
        "error must name the actual digest, got: {message}"
    );
    assert!(
        !dest.exists(),
        "a rejected download must not leave a partial file"
    );
}

#[test]
fn test_read_build_system() {
    // Arrange: one source tree with a build-system table, one without.
    let dir = tempfile::tempdir().unwrap();
    let configured = dir.path().join("sample-1.0.0");
    fs::create_dir_all(&configured).unwrap();
    fs::write(
        configured.join("pyproject.toml"),
        "[build-system]\nrequires = [\"setuptools>=61\", \"wheel\"]\nbuild-backend = \"setuptools.build_meta\"\n",
    )
    .unwrap();
    let empty = dir.path().join("legacy-1.0.0");
    fs::create_dir_all(&empty).unwrap();

    // Act
    let build_system = read_build_system(&configured).unwrap();
    let legacy = read_build_system(&empty).unwrap();

    // Assert
    assert_eq!(build_system.requires, vec!["setuptools>=61", "wheel"]);
    assert_eq!(build_system.backend, "setuptools.build_meta");
    assert_eq!(legacy.requires, vec!["setuptools>=40.8.0"]);
    assert_eq!(legacy.backend, "setuptools.build_meta:__legacy__");
}

#[tokio::test]
async fn test_prepare_end_to_end_local() {
    // Arrange: a one-package plan served from a local HTTP listener.
    let work = tempfile::tempdir().unwrap();
    let archive = fs::read(fixture("sample-1.0.0.tar.gz")).unwrap();
    let digest = sha256_hex(&archive);
    let url = serve_bytes(archive).await;
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![PlanPackage {
            name: "sample".to_owned(),
            version: "1.0.0".parse::<Version>().unwrap(),
            sdist_url: url.clone(),
            sdist_sha256: digest.clone(),
            requires: Vec::new(),
        }],
    };
    write_plan(&plan, &work.path().join("plan.lock")).unwrap();

    // Act
    prepare(work.path(), &Settings::default(), None)
        .await
        .unwrap();

    // Assert: download, unpack, venv, and build metadata are all in place.
    let id = "sample-1.0.0";
    assert!(
        work.path()
            .join("sdists")
            .join(format!("{id}.tar.gz"))
            .is_file()
    );
    let source = work.path().join("sources").join(id);
    assert!(source.join("pyproject.toml").is_file());
    assert!(source.join("MODULE.txt").is_file());
    assert!(
        work.path()
            .join("venvs")
            .join(id)
            .join("bin/python")
            .exists(),
        "uv must create the build venv"
    );
    let meta_path = work.path().join("build-meta").join(format!("{id}.json"));
    let meta: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["name"], "sample");
    assert_eq!(meta["version"], "1.0.0");
    assert_eq!(meta["sdist_url"], url);
    assert_eq!(meta["sdist_sha256"], digest);
    assert_eq!(meta["build_system"]["requires"], serde_json::json!([]));
    assert_eq!(meta["build_system"]["backend"], "setuptools.build_meta");
}

/// A plan package whose source URL is `url`.
fn planned_package(url: &str) -> PlanPackage {
    PlanPackage {
        name: "demo".to_owned(),
        version: "1.0.0".parse::<Version>().unwrap(),
        sdist_url: url.to_owned(),
        sdist_sha256: "0".repeat(64),
        requires: Vec::new(),
    }
}

#[tokio::test]
async fn test_stage_source_reports_git_checkout_not_implemented() {
    // Arrange: a self-contained git URL.
    let work = tempfile::tempdir().unwrap();
    let package = planned_package("git+https://github.com/org/repo@refs/tags/v1.0.0");
    let source_dir = work.path().join("sources/demo-1.0.0");

    // Act
    let err = stage_source(work.path(), &package, &source_dir)
        .await
        .expect_err("git checkouts land in a later task");

    // Assert: the error is actionable and names the unsupported kind.
    let message = format!("{err:#}");
    assert!(
        message.contains("git checkout") && message.contains("not implemented"),
        "got: {message}"
    );
}

#[tokio::test]
async fn test_stage_source_reports_prebuilt_wheel_not_implemented() {
    // Arrange: a wheel URL resolved by a prebuilt provider.
    let work = tempfile::tempdir().unwrap();
    let package = planned_package("https://files.test/demo-1.0.0-py3-none-any.whl");
    let source_dir = work.path().join("sources/demo-1.0.0");

    // Act
    let err = stage_source(work.path(), &package, &source_dir)
        .await
        .expect_err("prebuilt wheels land in a later task");

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("prebuilt wheel") && message.contains("not implemented"),
        "got: {message}"
    );
}
