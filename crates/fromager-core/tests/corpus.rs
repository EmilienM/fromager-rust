//! Corpus-compatibility pipeline tests: the legacy fondue shapes that must
//! load and build end to end without reaching the network.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::thread;

use fromager_core::build::build;
use fromager_core::config::{IndexConfig, Settings};
use fromager_core::finish::finish;
use fromager_core::plan::{Plan, PlanMode, PlanPackage, resolve, write_plan};
use fromager_core::prepare::{prepare, read_existing_build_metadata};
use fromager_core::requirements::{Constraints, parse_pin};
use pep440_rs::Version;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// A local, hermetic PEP 691 index.
///
/// Every route carries its content type; the simple pages are JSON because
/// both `uv` and the prebuilt selector parse that form.
struct Route {
    content_type: &'static str,
    body: Vec<u8>,
}

impl Route {
    fn json(body: impl Into<String>) -> Self {
        Self {
            content_type: "application/vnd.pypi.simple.v1+json",
            body: body.into().into_bytes(),
        }
    }

    fn bytes(body: Vec<u8>) -> Self {
        Self {
            content_type: "application/octet-stream",
            body,
        }
    }
}

/// Serve `routes` on an ephemeral loopback port and return the base URL.
fn serve_routes<F>(build: F) -> String
where
    F: FnOnce(&str) -> BTreeMap<String, Route>,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let routes = build(&base);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &routes);
        }
    });
    base
}

/// Answer one HTTP request from `routes`.
fn handle(mut stream: TcpStream, routes: &BTreeMap<String, Route>) {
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
        Some(route) => ("200 OK", route.content_type, route.body.clone()),
        None => ("404 Not Found", "text/plain", b"not found".to_vec()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

/// Render a one-file PEP 691 page.
fn simple_json(name: &str, filename: &str, url: &str, sha256: &str) -> String {
    serde_json::json!({
        "meta": {"api-version": "1.0"},
        "name": name,
        "files": [{
            "filename": filename,
            "url": url,
            "hashes": {"sha256": sha256},
        }],
    })
    .to_string()
}

/// The routes a one-file project needs: the simple page under both spellings
/// and the file itself.
fn one_file_routes(
    base: &str,
    name: &str,
    filename: &str,
    bytes: Vec<u8>,
    sha256: &str,
) -> BTreeMap<String, Route> {
    let url = format!("{base}/files/{filename}");
    let page = simple_json(name, filename, &url, sha256);
    let empty = serde_json::json!({"meta": {"api-version": "1.0"}, "files": []}).to_string();
    let mut routes = BTreeMap::new();
    // uv may probe the index root before the project page.
    routes.insert("/simple/".to_owned(), Route::json(empty.clone()));
    routes.insert("/simple".to_owned(), Route::json(empty));
    routes.insert(format!("/simple/{name}/"), Route::json(page.clone()));
    routes.insert(format!("/simple/{name}"), Route::json(page));
    routes.insert(format!("/files/{filename}"), Route::bytes(bytes));
    routes
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Build minimal, dependency-free wheel bytes for `name` at `version`.
fn wheel_bytes(name: &str, version: &str) -> Vec<u8> {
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
        writer
            .start_file(format!("{dist_info}/METADATA"), options)
            .unwrap();
        writer
            .write_all(
                format!("Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n").as_bytes(),
            )
            .unwrap();
        writer
            .start_file(format!("{dist_info}/WHEEL"), options)
            .unwrap();
        writer
            .write_all(b"Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n")
            .unwrap();
        writer
            .start_file(format!("{dist_info}/RECORD"), options)
            .unwrap();
        writer.finish().unwrap();
    }
    buffer
}

/// Pack `files` under a top-level directory into a gzip tarball.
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

/// A minimal backend with no build requirements, so a pipeline test installs
/// nothing from an index.
const MINIMAL_BACKEND: &str = r#"
import os
import re
import tomllib
import zipfile


def _metadata():
    with open("pyproject.toml", "rb") as handle:
        project = tomllib.load(handle).get("project", {})
    return project.get("name", "demo"), project.get("version", "1.0.0")


def get_requires_for_build_wheel(config_settings=None):
    return []


def get_requires_for_build_sdist(config_settings=None):
    return []


def build_sdist(sdist_directory, config_settings=None):
    name, version = _metadata()
    filename = re.sub(r"[-_.]+", "_", name).lower() + "-" + version + ".tar.gz"
    with open(os.path.join(sdist_directory, filename), "w", encoding="utf-8") as handle:
        handle.write("sdist\n")
    return filename


def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
    name, version = _metadata()
    distribution = re.sub(r"[-_.]+", "_", name).lower()
    filename = distribution + "-" + version + "-py3-none-any.whl"
    path = os.path.join(wheel_directory, filename)
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr(distribution + "/__init__.py", "")
        archive.writestr(
            distribution + "-" + version + ".dist-info/METADATA",
            "Metadata-Version: 2.1\nName: " + name + "\nVersion: " + version + "\n",
        )
        archive.writestr(
            distribution + "-" + version + ".dist-info/WHEEL",
            "Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
        )
        archive.writestr(distribution + "-" + version + ".dist-info/RECORD", "")
    return filename
"#;

fn hermetic_settings(indexes: Vec<IndexConfig>) -> Settings {
    Settings {
        indexes,
        python: "3.12".to_owned(),
        ..Settings::default()
    }
}

#[tokio::test]
async fn test_build_dir_redirects_the_source_root_through_the_pipeline() {
    // Arrange: a legacy settings file whose package keeps pyproject.toml in a
    // `python/` subdirectory, as the fondue corpus does.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let settings_dir = root.path().join("settings");
    fs::create_dir_all(&settings_dir).unwrap();
    fs::write(settings_dir.join("nested-demo.yaml"), "build_dir: python\n").unwrap();
    let sdist = tar_gz_tree(
        "nested_demo-1.0.0",
        &[
            (
                "python/pyproject.toml",
                "[project]\nname = \"nested-demo\"\nversion = \"1.0.0\"\n\n\
                 [build-system]\nrequires = []\nbuild-backend = \"backend\"\nbackend-path = [\".\"]\n",
            ),
            ("python/backend.py", MINIMAL_BACKEND),
            ("python/src/nested_demo/__init__.py", ""),
        ],
    );
    let digest = sha256_hex(&sdist);
    let base = serve_routes(|base| {
        one_file_routes(
            base,
            "nested-demo",
            "nested_demo-1.0.0.tar.gz",
            sdist.clone(),
            &digest,
        )
    });
    let settings = hermetic_settings(vec![IndexConfig {
        name: "local".to_owned(),
        url: format!("{base}/simple/"),
    }]);

    // The plan is written by hand: `uv lock` inspects an sdist's root to read
    // its metadata, and this fixture deliberately keeps `pyproject.toml` in a
    // subdirectory, which is exactly what prepare must handle.
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![PlanPackage {
            name: "nested-demo".to_owned(),
            version: "1.0.0".parse::<Version>().unwrap(),
            sdist_url: format!("{base}/files/nested_demo-1.0.0.tar.gz"),
            sdist_sha256: digest.clone(),
            requires: Vec::new(),
            target: None,
        }],
        targets: Vec::new(),
    };
    fs::create_dir_all(&work).unwrap();
    write_plan(&plan, &work.join("plan.lock")).unwrap();

    // Act: run prepare, build, and finish in sequence.
    prepare(&work, &settings, Some(&settings_dir), None)
        .await
        .expect("prepare must honor build_dir");
    build(&work, &settings, Some(&settings_dir), false)
        .await
        .expect("build must run the backend in build_dir");
    let artifact = root.path().join("artifact");
    finish(&work, &artifact)
        .await
        .expect("finish must collect the built wheel");

    // Assert: the unpacked tree keeps the subdirectory, and pyproject.toml is
    // only inside it.
    let source = work.join("sources/nested-demo-1.0.0");
    assert!(
        source.join("python/pyproject.toml").is_file(),
        "the archive layout must be preserved"
    );
    assert!(
        !source.join("pyproject.toml").exists(),
        "the source root must not gain a pyproject.toml"
    );

    // Assert: the build system was read from build_dir.
    let metadata = read_existing_build_metadata(&work, "nested-demo-1.0.0")
        .unwrap()
        .expect("prepare must record build metadata");
    assert_eq!(metadata.build_system.backend, "backend");

    // Assert: the backend ran in build_dir and produced a tagged wheel, which
    // finish collected.
    let wheel = artifact.join("nested_demo-1.0.0-0-py3-none-any.whl");
    assert!(wheel.is_file(), "missing built wheel {}", wheel.display());
}

#[tokio::test]
async fn test_prebuilt_only_package_runs_the_full_pipeline() {
    // Arrange: a wheel-only private index and a legacy variant that marks the
    // package prebuilt against it. No sdist exists anywhere.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let settings_dir = root.path().join("settings");
    fs::create_dir_all(&settings_dir).unwrap();
    let wheel = wheel_bytes("demo", "1.0.0");
    let digest = sha256_hex(&wheel);
    let filename = "demo-1.0.0-py3-none-any.whl";
    let base = serve_routes(|base| one_file_routes(base, "demo", filename, wheel.clone(), &digest));
    let index_url = format!("{base}/simple/");
    fs::write(
        settings_dir.join("demo.yaml"),
        format!("variants:\n  cpu:\n    pre_built: true\n    wheel_server_url: {index_url}\n"),
    )
    .unwrap();
    // No global index at all: the private wheel_server_url must feed the plan.
    let settings = hermetic_settings(Vec::new());
    let pins = vec![parse_pin("demo==1.0.0").unwrap()];

    // Act
    let plan = resolve(
        &pins,
        &Constraints::default(),
        &settings,
        Some(&settings_dir),
        &work,
    )
    .await
    .expect("the private wheel server must feed plan resolution");
    write_plan(&plan, &work.join("plan.lock")).expect("the resolved plan must be written");
    prepare(&work, &settings, Some(&settings_dir), None)
        .await
        .expect("prepare must stage the prebuilt wheel");
    build(&work, &settings, Some(&settings_dir), false)
        .await
        .expect("build must adopt the prebuilt wheel");
    let artifact = root.path().join("artifact");
    finish(&work, &artifact)
        .await
        .expect("finish must collect the prebuilt wheel");

    // Assert: the plan took name and version from the wheel-only lock entry.
    assert_eq!(plan.packages.len(), 1);
    assert_eq!(plan.packages[0].name, "demo");
    assert_eq!(plan.packages[0].version.to_string(), "1.0.0");
    let lock = fs::read_to_string(work.join("uv-src/0-demo-1.0.0/uv.lock")).unwrap();
    assert!(
        lock.contains("wheels ="),
        "uv must resolve the wheel-only package, got:\n{lock}"
    );
    assert!(
        !lock.contains("sdist ="),
        "the fixture must stay wheel-only, got:\n{lock}"
    );

    // Assert: the verified wheel is the collected artifact, and the package
    // never got a source tree or a build venv.
    assert_eq!(fs::read(artifact.join(filename)).unwrap(), wheel);
    assert!(!work.join("sources/demo-1.0.0").exists());
    assert!(!work.join("venvs/demo-1.0.0").exists());
    assert!(
        !work.join("build-meta/demo-1.0.0.json").exists(),
        "a prebuilt package is never prepared from source"
    );
}

/// The `sdist_filename` a prepare run records must be a plain file name, so a
/// tampered work dir cannot make finish copy a file from outside `sdists/`.
#[tokio::test]
async fn test_finish_ignores_a_non_file_sdist_filename() {
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    fs::create_dir_all(work.join("sdists")).unwrap();
    fs::create_dir_all(work.join("build-meta")).unwrap();
    let plan = fromager_core::plan::Plan {
        variant: "cpu".to_owned(),
        mode: fromager_core::plan::PlanMode::PerPackage,
        packages: vec![fromager_core::plan::PlanPackage {
            name: "demo".to_owned(),
            version: "1.0.0".parse().unwrap(),
            sdist_url: "https://files.test/demo-1.0.0.tar.gz".to_owned(),
            sdist_sha256: "0".repeat(64),
            requires: Vec::new(),
            target: None,
        }],
        targets: Vec::new(),
    };
    fromager_core::plan::write_plan(&plan, &work.join("plan.lock")).unwrap();
    fs::write(work.join("index/demo-1.0.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();
    let metadata = serde_json::json!({
        "name": "demo",
        "version": "1.0.0",
        "sdist_url": "https://files.test/demo-1.0.0.tar.gz",
        "sdist_sha256": "0".repeat(64),
        "build_system": {"requires": [], "backend": "setuptools.build_meta"},
        "sdist_filename": "../escape.tar.gz",
    });
    fs::write(
        work.join("build-meta/demo-1.0.0.json"),
        serde_json::to_string(&metadata).unwrap(),
    )
    .unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: the wheel is collected and the traversing name is ignored.
    assert!(artifact.join("demo-1.0.0-py3-none-any.whl").is_file());
    assert!(!Path::new(&artifact).join("escape.tar.gz").exists());
}
