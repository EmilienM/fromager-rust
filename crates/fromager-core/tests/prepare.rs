//! Tests for verified downloads, build-system parsing, and the prepare stage.

use std::fs;
use std::path::{Path, PathBuf};

use fromager_core::config::Settings;
use fromager_core::graph::{ReqType, read_graph};
use fromager_core::plan::{Plan, PlanMode, PlanPackage, PlanTarget, write_plan};
use fromager_core::prepare::{download_with_digest, prepare, read_build_system, stage_source};
use fromager_core::pytarget::PyTarget;
use fromager_core::source::{SourceKind, SourceRequest};
use pep440_rs::Version;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Serve `bytes` once per connection on a local port and return the base URL.
async fn serve_base(bytes: Vec<u8>) -> String {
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
    format!("http://{address}")
}

/// Serve `bytes` once per connection and return a URL naming the sdist fixture.
async fn serve_bytes(bytes: Vec<u8>) -> String {
    format!("{}/sample-1.0.0.tar.gz", serve_base(bytes).await)
}

/// Serve `bytes` once and return the base URL plus the request head.
async fn serve_capturing_headers(
    bytes: Vec<u8>,
) -> (String, tokio::sync::oneshot::Receiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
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
        let _ = sender.send(String::from_utf8_lossy(&request).into_owned());
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let _ = socket.write_all(header.as_bytes()).await;
        let _ = socket.write_all(&bytes).await;
        let _ = socket.shutdown().await;
    });
    (format!("http://{address}"), receiver)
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

#[tokio::test]
async fn test_download_sends_a_user_agent() {
    // Arrange: a server that records the request head.
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("sample-1.0.0.tar.gz");
    let served = b"payload".to_vec();
    let digest = sha256_hex(&served);
    let (base, request) = serve_capturing_headers(served).await;

    // Act
    download_with_digest(&format!("{base}/sample-1.0.0.tar.gz"), &digest, &dest)
        .await
        .unwrap();
    let head = request.await.unwrap().to_ascii_lowercase();

    // Assert: the GitHub API rejects a download that carries no User-Agent.
    assert!(
        head.contains("user-agent: fromager/"),
        "downloads must send a User-Agent, got:\n{head}"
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
            target: None,
        }],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.path().join("plan.lock")).unwrap();

    // Act
    prepare(work.path(), &Settings::default(), None, None)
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
        target: None,
    }
}

/// The source request of a package built from the plan's archive.
fn archive_request() -> SourceRequest {
    SourceRequest {
        kind: SourceKind::Sdist,
        index_url: None,
        download_url: None,
        destination_filename: None,
        git_project_url: None,
        unverified_download: false,
        download_host: None,
        github_api_host: None,
    }
}

#[tokio::test]
async fn test_stage_source_rejects_a_git_url_without_a_tag() {
    // Arrange: a git URL whose tag is missing fails before any clone.
    let work = tempfile::tempdir().unwrap();
    let package = planned_package("git+https://github.com/org/repo");
    let source_dir = work.path().join("sources/demo-1.0.0");
    let request = SourceRequest {
        kind: SourceKind::GitCheckout,
        ..archive_request()
    };

    // Act
    let err = stage_source(work.path(), &package, &source_dir, &request)
        .await
        .expect_err("a git URL without a tag must be rejected");

    // Assert
    assert!(format!("{err:#}").contains("tag"), "got: {err:#}");
}

#[tokio::test]
async fn test_stage_source_rejects_a_prebuilt_wheel() {
    // Arrange: a prebuilt source reaches the archive stager.
    let work = tempfile::tempdir().unwrap();
    let package = planned_package("https://files.test/demo-1.0.0-py3-none-any.whl");
    let source_dir = work.path().join("sources/demo-1.0.0");
    let request = SourceRequest {
        kind: SourceKind::PrebuiltWheel,
        ..archive_request()
    };

    // Act
    let err = stage_source(work.path(), &package, &source_dir, &request)
        .await
        .expect_err("prebuilt wheels are staged by the prepare stage itself");

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("prebuilt wheel") && message.contains("stage_prebuilt_wheel"),
        "got: {message}"
    );
}

/// Build minimal wheel bytes for `name` at `version`.
fn wheel_bytes(name: &str, version: &str, with_metadata: bool) -> Vec<u8> {
    use std::io::Write as _;

    let module = name.replace('-', "_");
    let dist_info = format!("{module}-{version}.dist-info");
    let mut buffer = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut buffer));
        let options = zip::write::SimpleFileOptions::default();
        writer
            .start_file(format!("{module}/__init__.py"), options)
            .unwrap();
        writer.write_all(b"").unwrap();
        if with_metadata {
            writer
                .start_file(format!("{dist_info}/METADATA"), options)
                .unwrap();
            writer
                .write_all(
                    format!("Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n").as_bytes(),
                )
                .unwrap();
        }
        writer
            .start_file(format!("{dist_info}/WHEEL"), options)
            .unwrap();
        writer
            .write_all(b"Wheel-Version: 1.0\nTag: py3-none-any\n")
            .unwrap();
        writer.finish().unwrap();
    }
    buffer
}

/// Write `plan.lock` for one package whose plan URL does not matter.
fn write_plan_for(work: &Path, name: &str, package_version: &str) {
    write_plan_with_url(
        work,
        name,
        package_version,
        &format!("https://files.test/{name}-{package_version}.tar.gz"),
    );
}

/// Write a one-package plan whose source URL is `sdist_url`.
fn write_plan_with_url(work: &Path, name: &str, package_version: &str, sdist_url: &str) {
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![PlanPackage {
            name: name.to_owned(),
            version: package_version.parse::<Version>().unwrap(),
            sdist_url: sdist_url.to_owned(),
            sdist_sha256: "0".repeat(64),
            requires: Vec::new(),
            target: None,
        }],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
}

/// Write a package settings file marking `cpu` prebuilt against `index_url`.
fn write_prebuilt_settings(settings_dir: &Path, name: &str, index_url: &str) {
    fs::write(
        settings_dir.join(format!("{name}.yaml")),
        format!("variants:\n  cpu:\n    pre_built: true\n    wheel_server_url: {index_url}\n"),
    )
    .unwrap();
}

/// A PEP 691 body advertising one prebuilt wheel.
fn prebuilt_index_body(filename: &str, url: &str, sha256: &str) -> String {
    serde_json::json!({
        "files": [{
            "filename": filename,
            "url": url,
            "hashes": {"sha256": sha256}
        }]
    })
    .to_string()
}

#[tokio::test]
async fn test_prepare_stages_a_prebuilt_wheel() {
    // Arrange: a local index advertising one pure-Python wheel, a plan pinning
    // the version, and a variant that marks the package prebuilt.
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    write_plan_for(work.path(), "demo", "1.0.0");
    let wheel = wheel_bytes("demo", "1.0.0", true);
    let digest = sha256_hex(&wheel);
    let filename = "demo-1.0.0-py3-none-any.whl";
    let wheel_base = serve_base(wheel.clone()).await;
    let wheel_url = format!("{wheel_base}/{filename}");
    let index_base =
        serve_base(prebuilt_index_body(filename, &wheel_url, &digest).into_bytes()).await;
    let index_url = format!("{index_base}/simple/");
    write_prebuilt_settings(settings_dir.path(), "demo", &index_url);

    // Act
    prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .unwrap();

    // Assert: the verified wheel is staged in the flat index, the package was
    // never unpacked or given a build venv, and the graph records it prebuilt.
    assert_eq!(
        fs::read(work.path().join("index").join(filename)).unwrap(),
        wheel
    );
    assert!(
        !work.path().join("sources/demo-1.0.0").exists(),
        "a prebuilt package must not be unpacked"
    );
    assert!(
        !work.path().join("venvs/demo-1.0.0").exists(),
        "a prebuilt package must not get a build venv"
    );
    assert!(
        !work.path().join("sdists").join(filename).exists(),
        "a prebuilt package must not download an sdist"
    );
    let graph = read_graph(&work.path().join("graph.json")).unwrap();
    let node = graph.node("demo==1.0.0").unwrap();
    assert!(node.pre_built, "the graph node must be marked prebuilt");
    assert_eq!(node.download_url, wheel_url);
}

#[tokio::test]
async fn test_prepare_rejects_a_prebuilt_wheel_without_metadata() {
    // Arrange: a wheel zip without `.dist-info/METADATA`.
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    write_plan_for(work.path(), "demo", "1.0.0");
    let wheel = wheel_bytes("demo", "1.0.0", false);
    let digest = sha256_hex(&wheel);
    let filename = "demo-1.0.0-py3-none-any.whl";
    let wheel_base = serve_base(wheel).await;
    let wheel_url = format!("{wheel_base}/{filename}");
    let index_base =
        serve_base(prebuilt_index_body(filename, &wheel_url, &digest).into_bytes()).await;
    let index_url = format!("{index_base}/simple/");
    write_prebuilt_settings(settings_dir.path(), "demo", &index_url);

    // Act
    let err = prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .expect_err("a wheel without METADATA must be rejected");

    // Assert: the error names METADATA and the invalid wheel is not staged.
    assert!(format!("{err:#}").contains("METADATA"), "got: {err:#}");
    assert!(
        !work.path().join("index").join(filename).exists(),
        "an invalid wheel must not stay in the flat index"
    );
}

#[tokio::test]
async fn test_prepare_rejects_a_prebuilt_digest_mismatch() {
    // Arrange: the index publishes a digest that does not match the wheel.
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    write_plan_for(work.path(), "demo", "1.0.0");
    let wheel = wheel_bytes("demo", "1.0.0", true);
    let filename = "demo-1.0.0-py3-none-any.whl";
    let wheel_base = serve_base(wheel).await;
    let wheel_url = format!("{wheel_base}/{filename}");
    let index_base =
        serve_base(prebuilt_index_body(filename, &wheel_url, &"0".repeat(64)).into_bytes()).await;
    let index_url = format!("{index_base}/simple/");
    write_prebuilt_settings(settings_dir.path(), "demo", &index_url);

    // Act
    let err = prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .expect_err("a digest mismatch must be fatal");

    // Assert
    assert!(
        format!("{err:#}").contains("sha256 mismatch"),
        "got: {err:#}"
    );
    assert!(!work.path().join("index").join(filename).exists());
}

#[tokio::test]
async fn test_prepare_rejects_an_incompatible_prebuilt_wheel() {
    // Arrange: only a Windows wheel is published for the target version.
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    write_plan_for(work.path(), "demo", "1.0.0");
    let wheel = wheel_bytes("demo", "1.0.0", true);
    let digest = sha256_hex(&wheel);
    let filename = "demo-1.0.0-cp312-cp312-win_amd64.whl";
    let wheel_base = serve_base(wheel).await;
    let wheel_url = format!("{wheel_base}/{filename}");
    let index_base =
        serve_base(prebuilt_index_body(filename, &wheel_url, &digest).into_bytes()).await;
    let index_url = format!("{index_base}/simple/");
    write_prebuilt_settings(settings_dir.path(), "demo", &index_url);

    // Act
    let err = prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .expect_err("an incompatible platform must be rejected");

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("prebuilt wheel") && message.contains("demo") && message.contains("1.0.0"),
        "got: {message}"
    );
    assert!(
        fs::read_dir(work.path().join("index"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn test_prepare_downloads_a_legacy_download_source_from_its_template() {
    // Arrange: a legacy download_source template served by a local mirror and
    // a custom destination filename. The plan records the template URL, as the
    // pypi-download plan stage produces it.
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    let archive = fs::read(fixture("sample-1.0.0.tar.gz")).unwrap();
    let mirror = serve_base(archive).await;
    let expected_url = format!("{mirror}/mirror/v1.0.0/sample-1.0.0.tar.gz");
    write_plan_with_url(work.path(), "sample", "1.0.0", &expected_url);
    fs::write(
        settings_dir.path().join("sample.yaml"),
        format!(
            "download_source:\n  url: {mirror}/mirror/v${{version}}/sample-${{version}}.tar.gz\n  destination_filename: custom_sample-${{version}}.tar.gz\n"
        ),
    )
    .unwrap();

    // Act
    prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .unwrap();

    // Assert: the template was substituted, the destination filename honored,
    // and the graph records the URL that was actually downloaded.
    let archive = work.path().join("sdists/custom_sample-1.0.0.tar.gz");
    assert!(archive.is_file(), "the template download must be saved");
    assert!(
        work.path()
            .join("sources/sample-1.0.0/MODULE.txt")
            .is_file()
    );
    let graph = read_graph(&work.path().join("graph.json")).unwrap();
    assert_eq!(
        graph.node("sample==1.0.0").unwrap().download_url,
        expected_url
    );
}

#[tokio::test]
async fn test_prepare_keeps_an_existing_wheel_when_the_refresh_fails() {
    // Arrange: a previously staged wheel and an index whose digest no longer
    // matches, as during a broken mirror refresh.
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    write_plan_for(work.path(), "demo", "1.0.0");
    let filename = "demo-1.0.0-py3-none-any.whl";
    let previous = work.path().join("index").join(filename);
    fs::create_dir_all(previous.parent().unwrap()).unwrap();
    fs::write(&previous, b"previously staged wheel").unwrap();
    let wheel = wheel_bytes("demo", "1.0.0", true);
    let wheel_base = serve_base(wheel).await;
    let wheel_url = format!("{wheel_base}/{filename}");
    let index_base =
        serve_base(prebuilt_index_body(filename, &wheel_url, &"0".repeat(64)).into_bytes()).await;
    let index_url = format!("{index_base}/simple/");
    write_prebuilt_settings(settings_dir.path(), "demo", &index_url);

    // Act
    prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .expect_err("the refresh must fail");

    // Assert: staging is atomic, so the usable wheel survives and no temporary
    // file is left behind.
    assert_eq!(fs::read(&previous).unwrap(), b"previously staged wheel");
    let leftovers: Vec<_> = fs::read_dir(work.path().join("index"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(leftovers, vec![std::ffi::OsString::from(filename)]);
}

/// Build a gzip-compressed tar archive with one top-level directory.
fn tar_gz_tree(root: &str, files: &[(&str, &str)]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (name, contents) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("{root}/{name}"), contents.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[tokio::test]
async fn test_stage_tag_archive_saves_a_canonical_file_name() {
    // Arrange: a GitHub-style tarball URL without an archive extension.
    let dir = tempfile::tempdir().unwrap();
    let archive = tar_gz_tree(
        "demo-1.0.0",
        &[("pyproject.toml", "[build-system]\nrequires = []\n")],
    );
    let base = serve_base(archive).await;
    let host = base.strip_prefix("http://").unwrap().to_owned();
    let package = PlanPackage {
        name: "demo".to_owned(),
        version: "1.0.0".parse().unwrap(),
        sdist_url: format!("{base}/repos/org/repo/tarball/v1.0.0"),
        sdist_sha256: String::new(),
        requires: Vec::new(),
        target: None,
    };
    let request = SourceRequest {
        kind: SourceKind::Tarball,
        index_url: None,
        download_url: None,
        destination_filename: None,
        git_project_url: None,
        unverified_download: true,
        download_host: Some(host),
        github_api_host: None,
    };
    let source_dir = dir.path().join("sources/demo-1.0.0");
    fs::create_dir_all(source_dir.parent().unwrap()).unwrap();

    // Act
    let downloaded = stage_source(dir.path(), &package, &source_dir, &request)
        .await
        .unwrap();

    // Assert: the file name is derived from the plan, never from the URL, and
    // the archive is unpacked.
    assert_eq!(downloaded.path, dir.path().join("sdists/demo-1.0.0.tar.gz"));
    assert!(downloaded.path.exists());
    assert_eq!(downloaded.kind, SourceKind::Tarball);
    assert!(source_dir.join("pyproject.toml").exists());
}

#[tokio::test]
async fn test_stage_tag_archive_rejects_a_foreign_host() {
    // Arrange: a tampered plan names another host for an unverified archive.
    let dir = tempfile::tempdir().unwrap();
    let package = PlanPackage {
        name: "demo".to_owned(),
        version: "1.0.0".parse().unwrap(),
        sdist_url: "https://evil.test/repos/org/repo/tarball/v1.0.0".to_owned(),
        sdist_sha256: String::new(),
        requires: Vec::new(),
        target: None,
    };
    let request = SourceRequest {
        kind: SourceKind::Tarball,
        index_url: None,
        download_url: None,
        destination_filename: None,
        git_project_url: None,
        unverified_download: true,
        download_host: Some("api.github.com".to_owned()),
        github_api_host: None,
    };

    // Act
    let err = stage_source(dir.path(), &package, &dir.path().join("source"), &request)
        .await
        .unwrap_err();

    // Assert: the host is rejected before any download.
    let message = format!("{err:#}");
    assert!(message.contains("evil.test"), "got: {message}");
    assert!(message.contains("api.github.com"), "got: {message}");
    assert!(
        !dir.path().join("sdists/demo-1.0.0.tar.gz").exists(),
        "nothing may be downloaded"
    );
}

#[tokio::test]
async fn test_prepare_rejects_a_tampered_tag_archive_host() {
    // Arrange: a settings file selecting a GitLab tag download, and a plan
    // whose no-digest URL points at a foreign host.
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![PlanPackage {
            name: "demo".to_owned(),
            version: "1.0.0".parse::<Version>().unwrap(),
            sdist_url: "https://evil.test/archive.tar.gz".to_owned(),
            sdist_sha256: String::new(),
            requires: Vec::new(),
            target: None,
        }],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.path().join("plan.lock")).unwrap();
    fs::write(
        settings_dir.path().join("demo.yaml"),
        "source:\n  provider: gitlab-tag-download\n  project_url: https://gitlab.test/group/repo\n",
    )
    .unwrap();

    // Act
    let err = prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .unwrap_err();

    // Assert: the provider host check rejects the plan before downloading.
    let message = format!("{err:#}");
    assert!(message.contains("evil.test"), "got: {message}");
    assert!(message.contains("gitlab.test"), "got: {message}");
    assert!(
        !work.path().join("sdists/demo-1.0.0.tar.gz").exists(),
        "nothing may be downloaded"
    );
}

// pypi-download binds the plan URL to the settings template, and
// not-available fails at prepare time too.

#[tokio::test]
async fn test_prepare_rejects_a_tampered_download_url() {
    // Arrange: the settings template and a plan naming a different host and
    // path. A URL-template download has no published digest, so the settings
    // template is the trust anchor.
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    write_plan_with_url(
        work.path(),
        "sample",
        "1.0.0",
        "https://evil.test/sample-1.0.0.tar.gz",
    );
    fs::write(
        settings_dir.path().join("sample.yaml"),
        "source:\n  provider: pypi-download\n  download_url: https://files.test/sample-{version}.tar.gz\n  download_kind: tarball\n",
    )
    .unwrap();

    // Act
    let err = prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .unwrap_err();

    // Assert: both URLs are reported, and nothing is downloaded.
    let message = format!("{err:#}");
    assert!(
        message.contains("https://files.test/sample-1.0.0.tar.gz"),
        "got: {message}"
    );
    assert!(
        message.contains("https://evil.test/sample-1.0.0.tar.gz"),
        "got: {message}"
    );
    assert!(
        !work.path().join("sdists/sample-1.0.0.tar.gz").exists(),
        "nothing may be downloaded"
    );
}

#[tokio::test]
async fn test_prepare_not_available_errors_at_prepare_time() {
    // Arrange
    let work = tempfile::tempdir().unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    write_plan_for(work.path(), "sample", "1.0.0");
    fs::write(
        settings_dir.path().join("sample.yaml"),
        "source:\n  provider: not-available\n",
    )
    .unwrap();

    // Act
    let err = prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("package sample is not available"),
        "got: {message}"
    );
}

#[tokio::test]
async fn test_stage_source_stages_both_download_kinds() {
    // Arrange: the same template download staged as an sdist and as a tarball.
    // The empty digest proves neither enters the digest-verified path.
    let archive = fs::read(fixture("sample-1.0.0.tar.gz")).unwrap();
    let mirror = serve_base(archive).await;
    let url = format!("{mirror}/mirror/sample-1.0.0.tar.gz");

    for kind in [SourceKind::Sdist, SourceKind::Tarball] {
        let work = tempfile::tempdir().unwrap();
        // The prepare stage creates these directories before staging.
        fs::create_dir_all(work.path().join("sdists")).unwrap();
        fs::create_dir_all(work.path().join("sources")).unwrap();
        let package = PlanPackage {
            name: "sample".to_owned(),
            version: "1.0.0".parse().unwrap(),
            sdist_url: url.clone(),
            sdist_sha256: String::new(),
            requires: Vec::new(),
            target: None,
        };
        let source = SourceRequest {
            kind,
            index_url: None,
            download_url: Some(url.clone()),
            destination_filename: None,
            git_project_url: None,
            unverified_download: true,
            download_host: None,
            github_api_host: None,
        };
        let source_dir = work.path().join("sources/sample-1.0.0");

        // Act
        let downloaded = stage_source(work.path(), &package, &source_dir, &source)
            .await
            .unwrap();

        // Assert: the staged kind follows the request, so a tarball is never
        // reported as an installable sdist.
        assert_eq!(downloaded.kind, kind);
        assert!(downloaded.path.is_file());
        assert!(source_dir.join("MODULE.txt").is_file());
    }
}

#[tokio::test]
async fn test_prepare_applies_sdist_patch_operations() {
    // Arrange: a one-package plan and a settings file whose declarative
    // `sdist` operation rewrites a line in the unpacked tree.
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
            sdist_url: url,
            sdist_sha256: digest,
            requires: Vec::new(),
            target: None,
        }],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.path().join("plan.lock")).unwrap();
    let settings_dir = tempfile::tempdir().unwrap();
    fs::write(
        settings_dir.path().join("sample.yaml"),
        "patch:\n  - op: replace-line\n    title: patch the module marker\n    files: [MODULE.txt]\n    search: '^sample'\n    replace: patched\n",
    )
    .unwrap();

    // Act
    prepare(
        work.path(),
        &Settings::default(),
        Some(settings_dir.path()),
        None,
    )
    .await
    .unwrap();

    // Assert: the sdist-step operation ran against the prepared source tree.
    let module = work.path().join("sources/sample-1.0.0/MODULE.txt");
    assert_eq!(
        fs::read_to_string(&module).unwrap(),
        "patched module\n",
        "prepare must apply the declarative sdist operation"
    );
}

/// Pack `source` into a gzip tarball whose top-level directory is `stem`.
fn write_tarball(source: &Path, stem: &str) -> Vec<u8> {
    let mut buffer = Vec::new();
    {
        let encoder = flate2::write::GzEncoder::new(&mut buffer, flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        builder.append_dir_all(stem, source).unwrap();
        builder.into_inner().unwrap().finish().unwrap();
    }
    buffer
}

#[tokio::test]
async fn test_prepare_records_provenance_for_a_patched_vendored_source() {
    // Arrange: a Rust package served as an sdist, plus one patch file, so
    // prepare unpacks, patches, and vendors in that order.
    let root = tempfile::tempdir().unwrap();
    let source_root = root.path().join("source");
    fs::create_dir_all(source_root.join("src")).unwrap();
    fs::write(
        source_root.join("pyproject.toml"),
        "[build-system]\nrequires = []\nbuild-backend = \"maturin\"\n\n\
         [project]\nname = \"demo\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    fs::write(
        source_root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2021\"\n\n\
         [lib]\nname = \"demo\"\ncrate-type = [\"cdylib\"]\n",
    )
    .unwrap();
    fs::write(
        source_root.join("src/lib.rs"),
        "/// Stub entry point.\npub fn noop() {}\n",
    )
    .unwrap();
    let archive = write_tarball(&source_root, "demo-1.0.0");
    let digest = sha256_hex(&archive);
    let url = format!("{}/demo-1.0.0.tar.gz", serve_base(archive).await);
    let work = tempfile::tempdir().unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![PlanPackage {
            name: "demo".to_owned(),
            version: "1.0.0".parse::<Version>().unwrap(),
            sdist_url: url.clone(),
            sdist_sha256: digest.clone(),
            requires: Vec::new(),
            target: None,
        }],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.path().join("plan.lock")).unwrap();
    let patches = tempfile::tempdir().unwrap();
    fs::create_dir_all(patches.path().join("demo")).unwrap();
    fs::write(
        patches.path().join("demo/append.patch"),
        "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1,2 @@\n /// Stub entry point.\n+// provenance patch\n",
    )
    .unwrap();
    let settings = Settings {
        indexes: Vec::new(),
        ..Settings::default()
    };

    // Act
    prepare(work.path(), &settings, None, Some(patches.path()))
        .await
        .unwrap();

    // Assert: the build metadata carries the upstream identity, the prepared
    // tree digest, and the ordered steps prepare actually ran.
    let source = work.path().join("sources/demo-1.0.0");
    assert!(
        source.join("vendor").is_dir(),
        "the maturin source must be vendored"
    );
    let meta_path = work.path().join("build-meta/demo-1.0.0.json");
    let meta: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["upstream"]["url"], url);
    assert_eq!(meta["upstream"]["expected_sha256"], digest);
    assert_eq!(meta["upstream"]["observed_sha256"], digest);
    assert!(meta["upstream"].get("git_commit").is_none());
    assert_eq!(
        meta["prepared_tree_sha256"],
        fromager_core::provenance::hash_tree(&source).unwrap()
    );
    assert_eq!(
        meta["transformations"],
        serde_json::json!(["unpack", "patch:1", "vendor"])
    );
}

/// Write a minimal pure wheel for `module` into the flat index `index`.
fn write_flat_index_wheel(index: &Path, module: &str, dist: &str, wheel_version: &str) {
    use std::io::Write;
    fs::create_dir_all(index).unwrap();
    let file =
        fs::File::create(index.join(format!("{module}-{wheel_version}-py3-none-any.whl"))).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    let mut add = |name: &str, contents: &str| {
        writer.start_file(name, options).unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    };
    add(&format!("{module}/__init__.py"), "");
    add(
        &format!("{module}-{wheel_version}.dist-info/METADATA"),
        &format!("Metadata-Version: 2.1\nName: {dist}\nVersion: {wheel_version}\n"),
    );
    add(
        &format!("{module}-{wheel_version}.dist-info/WHEEL"),
        "Wheel-Version: 1.0\nGenerator: stub\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
    );
    add(&format!("{module}-{wheel_version}.dist-info/RECORD"), "");
    writer.finish().unwrap();
}

#[tokio::test]
async fn test_prepare_resume_keeps_target_aware_build_edges() {
    // Arrange: a two-target plan whose entries exist only for cp312, which is
    // what a package resolved only under the primary target looks like. Both
    // packages are target-specific, so the build edge from `parent` to `dep`
    // must keep the `@cp312` suffix when prepare resumes from `graph.json`.
    let work = tempfile::tempdir().unwrap();
    let cp312 = PyTarget::parse("cp312").unwrap();
    let cp314 = PyTarget::parse("cp314").unwrap();
    let parent_archive = tar_gz_tree(
        "parent-1.0.0",
        &[(
            "pyproject.toml",
            "[build-system]\nrequires = [\"dep==1.0.0\"]\nbuild-backend = \"stub_backend\"\n",
        )],
    );
    let dep_archive = tar_gz_tree(
        "dep-1.0.0",
        &[("pyproject.toml", "[build-system]\nrequires = []\n")],
    );
    let parent_digest = sha256_hex(&parent_archive);
    let dep_digest = sha256_hex(&dep_archive);
    let parent_url = serve_bytes(parent_archive).await;
    let dep_url = serve_bytes(dep_archive).await;
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        targets: vec![PlanTarget::required(cp312), PlanTarget::optional(cp314)],
        packages: vec![
            PlanPackage {
                name: "parent".to_owned(),
                version: "1.0.0".parse().unwrap(),
                sdist_url: parent_url,
                sdist_sha256: parent_digest,
                requires: Vec::new(),
                target: Some(cp312),
            },
            PlanPackage {
                name: "dep".to_owned(),
                version: "1.0.0".parse().unwrap(),
                sdist_url: dep_url,
                sdist_sha256: dep_digest,
                requires: Vec::new(),
                target: Some(cp312),
            },
        ],
    };
    write_plan(&plan, &work.path().join("plan.lock")).unwrap();
    write_flat_index_wheel(&work.path().join("index"), "dep", "dep", "1.0.0");
    let settings = Settings {
        indexes: Vec::new(),
        ..Settings::default()
    };

    // Act: the first prepare writes graph.json, the second resumes from it.
    prepare(work.path(), &settings, None, None).await.unwrap();
    prepare(work.path(), &settings, None, None).await.unwrap();

    // Assert: the resumed run keeps the target-aware edge and creates no
    // unplanned unsuffixed child node.
    let graph = read_graph(&work.path().join("graph.json")).unwrap();
    let build_edges: Vec<String> = graph
        .node("parent==1.0.0@cp312")
        .expect("the target-specific parent node must exist")
        .edges
        .iter()
        .filter(|edge| edge.req_type == ReqType::BuildSystem)
        .map(|edge| edge.key.clone())
        .collect();
    assert_eq!(
        build_edges,
        ["dep==1.0.0@cp312"],
        "a resumed prepare must keep the planned target variant"
    );
    assert!(
        graph.node("dep==1.0.0").is_none(),
        "a resumed prepare must not add an unplanned unsuffixed child node"
    );
}
