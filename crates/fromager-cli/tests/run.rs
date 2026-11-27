//! Hermetic end-to-end test of `fromager run` against a local package index.
//!
//! The index, the source distribution, and every build step are local: uv
//! resolves through a listener on `127.0.0.1`, the stub backend builds valid
//! artifacts without any build requirements, and no external network is used.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::thread;

use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// The stub project resolved by the local index.
const PIN: &str = "stub-pkg==1.0.0";
/// Wheel produced by the stub backend and tagged by the build stage.
const WHEEL: &str = "stub_pkg-1.0.0-0-py3-none-any.whl";
/// Source distribution produced by the stub backend.
const BUILT_SDIST: &str = "stub_pkg-1.0.0.tar.gz";

const PYPROJECT: &str = "[project]\n\
name = \"stub-pkg\"\n\
version = \"1.0.0\"\n\
\n\
[build-system]\n\
requires = []\n\
build-backend = \"backend\"\n\
backend-path = [\"backend\"]\n";

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Build a `stub_pkg-1.0.0.tar.gz` source distribution in memory.
fn build_sdist(staging: &Path) -> Vec<u8> {
    let root = staging.join("stub_pkg-1.0.0");
    fs::create_dir_all(root.join("backend")).unwrap();
    fs::create_dir_all(root.join("src/stub_pkg")).unwrap();
    fs::write(root.join("pyproject.toml"), PYPROJECT).unwrap();
    fs::write(
        root.join("backend/backend.py"),
        include_str!("fixtures/pipeline_backend.py"),
    )
    .unwrap();
    fs::write(root.join("src/stub_pkg/__init__.py"), "").unwrap();

    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut archive = tar::Builder::new(encoder);
    archive.append_dir_all("stub_pkg-1.0.0", &root).unwrap();
    let encoder = archive.into_inner().unwrap();
    encoder.finish().unwrap()
}

/// Answer one HTTP request from `routes`.
fn handle(mut stream: TcpStream, routes: &BTreeMap<String, Vec<u8>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header) {
            Ok(0) | Err(_) => break,
            Ok(_) if header == "\r\n" => break,
            Ok(_) => {}
        }
    }
    let target = request_line.split_whitespace().nth(1).unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");
    let (status, content_type, body) = match routes.get(path) {
        Some(body) => ("200 OK", content_type(path), body.clone()),
        None => ("404 Not Found", "text/plain", b"not found".to_vec()),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

fn content_type(path: &str) -> &'static str {
    if path.starts_with("/simple/") {
        "text/html"
    } else {
        "application/octet-stream"
    }
}

/// Render a simple-index page linking to `url` with its digest.
fn index_page(url: &str, filename: &str, sha256: &str) -> Vec<u8> {
    format!("<!DOCTYPE html><html><body>\n<a href=\"{url}#sha256={sha256}\">{filename}</a>\n</body></html>\n")
        .into_bytes()
}

#[test]
fn test_run_composite() {
    // Arrange: a local index serving the stub project's source distribution.
    let root = TempDir::new().unwrap();
    let sdist = build_sdist(root.path());
    let digest = sha256_hex(&sdist);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let filename = "stub_pkg-1.0.0.tar.gz";
    let url = format!("http://{address}/files/{filename}");
    let page = index_page(&url, filename, &digest);
    let mut routes = BTreeMap::new();
    routes.insert("/simple/stub-pkg/".to_owned(), page.clone());
    routes.insert("/simple/stub-pkg".to_owned(), page);
    routes.insert(
        "/simple/".to_owned(),
        b"<html><body></body></html>".to_vec(),
    );
    routes.insert("/simple".to_owned(), b"<html><body></body></html>".to_vec());
    routes.insert(format!("/files/{filename}"), sdist);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &routes);
        }
    });
    fs::write(
        root.path().join("settings.yaml"),
        format!("python: \"3.12\"\nindexes:\n  - name: local\n    url: http://{address}/simple/\n"),
    )
    .unwrap();

    // Act: run the whole pipeline through the CLI with the default tarball
    // strategy, so both the hyphenated download and the underscored rebuild
    // are collected.
    let output = Command::new(env!("CARGO_BIN_EXE_fromager"))
        .args([
            "run",
            "--settings-file",
            "settings.yaml",
            "--work-dir",
            "work",
            "--artifact-dir",
            "artifact",
            PIN,
        ])
        .current_dir(root.path())
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env_remove("VIRTUAL_ENV")
        .env_remove("UV_OFFLINE")
        .output()
        .expect("running the fromage binary");
    let log = format!(
        "$ fromage run ... {PIN}\n--- stdout ---\n{}--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    fs::write(root.path().join("run.log"), &log).unwrap();

    // Assert: every stage reported success and the artifacts were collected.
    assert!(
        output.status.success(),
        "fromage run failed; log at {}:\n{log}",
        root.path().join("run.log").display()
    );
    for stage in ["plan:", "prepare:", "build:", "finish:"] {
        assert!(
            log.contains(stage),
            "run must print a summary line for `{stage}`, got:\n{log}"
        );
    }

    let artifact = root.path().join("artifact");
    let wheel = artifact.join(WHEEL);
    assert!(wheel.is_file(), "missing artifact {}", wheel.display());
    let archive = zip::ZipArchive::new(fs::File::open(&wheel).unwrap())
        .expect("the artifact wheel must be a valid zip");
    assert!(
        archive
            .file_names()
            .any(|name| name.is_ok_and(|name| name.starts_with("stub_pkg/"))),
        "the artifact wheel must contain stub_pkg/"
    );
    assert!(
        artifact.join(BUILT_SDIST).is_file(),
        "the built source distribution must be collected"
    );
    assert!(
        artifact.join("stub-pkg-1.0.0.tar.gz").is_file(),
        "the downloaded source distribution must be collected"
    );
    let build_order = fs::read_to_string(artifact.join("build-order.json")).unwrap();
    assert!(
        build_order.contains("\"req\": \"stub-pkg==1.0.0\""),
        "the collected build order must record the package, got: {build_order}"
    );
}

#[test]
fn test_plan_logs_the_unresolved_requirements_note_for_a_git_pin() {
    // Arrange: a git tag provider served by a local API and a package settings
    // file selecting it. A git-sourced pin bypasses uv, so its own
    // requirements are not planned; the divergence must be visible in the log.
    let root = TempDir::new().unwrap();
    let settings_dir = root.path().join("settings");
    fs::create_dir_all(&settings_dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/repos/org/repo/tags".to_owned(),
        br#"[{"name":"v1.2.3","commit":{"sha":"abc"}}]"#.to_vec(),
    );
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &routes);
        }
    });
    fs::write(
        settings_dir.join("demo.yaml"),
        format!(
            "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  api_url: http://{address}\n"
        ),
    )
    .unwrap();

    // Act
    let output = Command::new(env!("CARGO_BIN_EXE_fromager"))
        .args([
            "plan",
            "--settings-dir",
            settings_dir.to_str().unwrap(),
            "--work-dir",
            "work",
            "demo==1.2.3",
        ])
        .current_dir(root.path())
        .output()
        .expect("running the fromager binary");

    // Assert: the plan resolves and the tracked divergence is logged.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "fromager plan failed: {stderr}");
    assert!(
        stderr.contains(
            "requirements of demo are not resolved from its source; its dependencies must be planned separately"
        ),
        "the git-pin requirements note must be logged, got: {stderr}"
    );
}
