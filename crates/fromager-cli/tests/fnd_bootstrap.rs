//! Hermetic end-to-end tests for the fnd-compatible `bootstrap` surface.
//!
//! Every test drives the `fromager` binary exactly as fondue's adapter does:
//! the global flags before the subcommand, `bootstrap` with a `name==version`
//! pin, and the current directory as the output directory. A local index
//! serves the stub project's source distribution, a second local server plays
//! the remote wheel cache, and no external network is used.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// The stub project resolved by the local index.
const PIN: &str = "stub-pkg==1.0.0";
/// Wheel the stub backend builds and the build stage tags with build number 0.
const WHEEL: &str = "stub_pkg-1.0.0-0-py3-none-any.whl";
/// Source distribution downloaded from the index.
const DOWNLOADED_SDIST: &str = "stub-pkg-1.0.0.tar.gz";
/// Source distribution produced by the stub backend.
const BUILT_SDIST: &str = "stub_pkg-1.0.0.tar.gz";
/// File only present in the cached wheel, proving a cache hit served the build.
const CACHED_MARKER: &str = "stub_pkg/cached_marker.txt";

const PYPROJECT: &str = "[project]\n\
name = \"stub-pkg\"\n\
version = \"1.0.0\"\n\
\n\
[build-system]\n\
requires = []\n\
build-backend = \"backend\"\n\
backend-path = [\"backend\"]\n";

/// One HTTP response body and its content type.
struct Response {
    content_type: &'static str,
    body: Vec<u8>,
}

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

/// Build a wheel carrying [`CACHED_MARKER`].
///
/// The file name passed to the cache server carries the build tag; these bytes
/// only need to be a valid wheel with a distinguishing member.
fn cached_wheel() -> Vec<u8> {
    let version_dir = "stub_pkg-1.0.0.dist-info";
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut archive = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default();
        archive.start_file("stub_pkg/__init__.py", options).unwrap();
        archive.start_file(CACHED_MARKER, options).unwrap();
        archive.write_all(b"served from cache\n").unwrap();
        archive
            .start_file(format!("{version_dir}/METADATA"), options)
            .unwrap();
        archive
            .write_all(b"Metadata-Version: 2.1\nName: stub-pkg\nVersion: 1.0.0\n")
            .unwrap();
        archive
            .start_file(format!("{version_dir}/WHEEL"), options)
            .unwrap();
        archive
            .write_all(
                b"Wheel-Version: 1.0\nGenerator: cache\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
            )
            .unwrap();
        archive
            .start_file(format!("{version_dir}/RECORD"), options)
            .unwrap();
        archive.finish().unwrap();
    }
    buffer.into_inner()
}

/// Answer one HTTP request from `routes`.
fn handle(stream: TcpStream, routes: &BTreeMap<String, Response>) {
    handle_with(stream, routes, &BTreeMap::new());
}

/// Answer one HTTP request, failing the paths in `failing` with their status.
fn handle_with(
    mut stream: TcpStream,
    routes: &BTreeMap<String, Response>,
    failing: &BTreeMap<String, &'static str>,
) {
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
    let (status, content_type, body) = if let Some(status) = failing.get(path) {
        (*status, "text/plain", b"server error".to_vec())
    } else {
        match routes.get(path) {
            Some(response) => ("200 OK", response.content_type, response.body.clone()),
            None => ("404 Not Found", "text/plain", b"not found".to_vec()),
        }
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

/// Serve `routes` on a loopback port and return the base URL.
fn serve(routes: BTreeMap<String, Response>) -> String {
    serve_with(routes, BTreeMap::new())
}

/// Serve `routes` on a loopback port, failing the paths in `failing`.
fn serve_with(
    routes: BTreeMap<String, Response>,
    failing: BTreeMap<String, &'static str>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle_with(stream, &routes, &failing);
        }
    });
    format!("http://{address}")
}

/// Render an HTML simple-index page linking to `url` with its digest.
fn index_page(url: &str, filename: &str, sha256: &str) -> Vec<u8> {
    format!("<!DOCTYPE html><html><body>\n<a href=\"{url}#sha256={sha256}\">{filename}</a>\n</body></html>\n")
        .into_bytes()
}

/// A main index serving the stub project's source distribution over HTML.
fn main_index(staging: &Path) -> String {
    let sdist = build_sdist(staging);
    let digest = sha256_hex(&sdist);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/files/{DOWNLOADED_SDIST}");
    let page = index_page(&url, DOWNLOADED_SDIST, &digest);
    let mut routes = BTreeMap::new();
    routes.insert(
        "/simple/stub-pkg/".to_owned(),
        Response {
            content_type: "text/html",
            body: page.clone(),
        },
    );
    routes.insert(
        "/simple/stub-pkg".to_owned(),
        Response {
            content_type: "text/html",
            body: page,
        },
    );
    let empty = Response {
        content_type: "text/html",
        body: b"<html><body></body></html>".to_vec(),
    };
    routes.insert(
        "/simple/".to_owned(),
        Response {
            content_type: empty.content_type,
            body: empty.body.clone(),
        },
    );
    routes.insert("/simple".to_owned(), empty);
    routes.insert(
        format!("/files/{DOWNLOADED_SDIST}"),
        Response {
            content_type: "application/octet-stream",
            body: sdist,
        },
    );
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &routes);
        }
    });
    format!("http://{address}")
}

/// A remote wheel cache serving `files` as a PEP 691 response under
/// `/simple/stub-pkg/`, with the wheel payloads under `/files/`.
fn wheel_cache(files: &[(&str, &[u8])]) -> String {
    wheel_cache_with(files, false)
}

/// A remote wheel cache whose index page is served but whose blob downloads
/// fail with a 500, the shape of an index that is public while its blobs are
/// not.
fn wheel_cache_with_failing_blobs(files: &[(&str, &[u8])]) -> String {
    wheel_cache_with(files, true)
}

/// A remote wheel cache whose index page requires authentication.
fn unauthorized_cache() -> String {
    let mut failing = BTreeMap::new();
    for path in ["/simple/stub-pkg/", "/simple/stub-pkg"] {
        failing.insert(path.to_owned(), "401 Unauthorized");
    }
    serve_with(BTreeMap::new(), failing)
}

/// Build the cache server; `fail_blobs` turns every wheel download into a 500.
fn wheel_cache_with(files: &[(&str, &[u8])], fail_blobs: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut entries = Vec::new();
    let mut routes = BTreeMap::new();
    let mut failing = BTreeMap::new();
    for (filename, payload) in files {
        let url = format!("http://{address}/files/{filename}");
        let digest = sha256_hex(payload);
        entries.push(format!(
            "{{\"filename\": \"{filename}\", \"url\": \"{url}\", \"hashes\": {{\"sha256\": \"{digest}\"}}}}"
        ));
        let path = format!("/files/{filename}");
        if fail_blobs {
            failing.insert(path, "500 Internal Server Error");
        } else {
            routes.insert(
                path,
                Response {
                    content_type: "application/octet-stream",
                    body: payload.to_vec(),
                },
            );
        }
    }
    let body = format!(
        "{{\"meta\": {{\"api-version\": \"1.0\"}}, \"name\": \"stub-pkg\", \"files\": [{}]}}",
        entries.join(", ")
    )
    .into_bytes();
    for path in ["/simple/stub-pkg/", "/simple/stub-pkg"] {
        routes.insert(
            path.to_owned(),
            Response {
                content_type: "application/vnd.pypi.simple.v1+json",
                body: body.clone(),
            },
        );
    }
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle_with(stream, &routes, &failing);
        }
    });
    format!("http://{address}")
}

/// A remote wheel cache that publishes a wrong digest for `filename`.
fn cache_with_wrong_digest(filename: &str, payload: &[u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/files/{filename}");
    let body = format!(
        "{{\"meta\": {{\"api-version\": \"1.0\"}}, \"name\": \"stub-pkg\", \"files\": [{{\"filename\": \"{filename}\", \"url\": \"{url}\", \"hashes\": {{\"sha256\": \"{}\"}}}}]}}",
        "0".repeat(64)
    )
    .into_bytes();
    let mut routes = BTreeMap::new();
    for path in ["/simple/stub-pkg/", "/simple/stub-pkg"] {
        routes.insert(
            path.to_owned(),
            Response {
                content_type: "application/vnd.pypi.simple.v1+json",
                body: body.clone(),
            },
        );
    }
    routes.insert(
        format!("/files/{filename}"),
        Response {
            content_type: "application/octet-stream",
            body: payload.to_vec(),
        },
    );
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &routes);
        }
    });
    format!("http://{address}")
}

/// Write the settings file and the fromager-style override directories fnd
/// passes on the command line.
fn write_settings(root: &Path, index: &str) -> PathBuf {
    let settings = root.join("settings.yaml");
    fs::write(
        &settings,
        format!("python: \"3.12\"\nindexes:\n  - name: local\n    url: {index}/simple/\n"),
    )
    .unwrap();
    fs::create_dir_all(root.join("settings-dir")).unwrap();
    fs::create_dir_all(root.join("patches")).unwrap();
    fs::write(root.join("constraints.txt"), "stub-pkg==1.0.0\n").unwrap();
    settings
}

/// Run the fromager binary in `root`.
fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fromager"))
        .args(args)
        .current_dir(root)
        .env("UV_PYTHON_DOWNLOADS", "never")
        // Keep the gate hermetic: never pick up the developer's netrc.
        .env("NETRC", "/nonexistent/netrc")
        .env_remove("VIRTUAL_ENV")
        .env_remove("UV_OFFLINE")
        .output()
        .expect("running the fromager binary")
}

/// The canonical fnd argument list, with the global flags before `bootstrap`.
fn fnd_args<'a>(settings: &'a str, cache: Option<&'a str>, pin: &'a str) -> Vec<&'a str> {
    let mut args = vec![
        "--settings-file",
        settings,
        "--settings-dir",
        "settings-dir",
        "--patches-dir",
        "patches",
        "--constraints-file",
        "constraints.txt",
        "--no-network-isolation",
        "bootstrap",
    ];
    if let Some(cache) = cache {
        args.push("--cache-wheel-server-url");
        args.push(cache);
    }
    args.push(pin);
    args
}

/// Assert that a run succeeded, including its output when it did not.
fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "fromager exited with {:?}\n--- stdout ---\n{}--- stderr ---\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Whether the wheel at `path` holds `member`.
fn wheel_contains(path: &Path, member: &str) -> bool {
    let archive =
        zip::ZipArchive::new(fs::File::open(path).unwrap()).expect("the wheel must be a valid zip");
    archive
        .file_names()
        .any(|name| name.is_ok_and(|name| name == member))
}

#[test]
fn test_fnd_bootstrap_layout() {
    // Arrange: a local index serving the stub project's sdist.
    let root = TempDir::new().unwrap();
    let index = main_index(root.path());
    let settings = write_settings(root.path(), &index);
    let settings = settings.file_name().unwrap().to_str().unwrap();

    // Act: the exact fnd invocation, with cwd as the output directory.
    let output = run(root.path(), &fnd_args(settings, None, PIN));
    assert_success(&output);

    // Assert: the graph sits at work-dir/graph.json in fromager's parity shape.
    let graph: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.path().join("work-dir/graph.json")).unwrap())
            .unwrap();
    assert_eq!(
        graph[""]["version"], "0",
        "the root node starts at version 0"
    );
    let node = &graph["stub-pkg==1.0.0"];
    assert_eq!(node["canonicalized_name"], "stub-pkg");
    assert_eq!(node["version"], "1.0.0");
    assert!(node["edges"].is_array(), "a node carries requirement edges");
    assert!(
        graph[""]["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["key"] == "stub-pkg==1.0.0" && edge["req_type"] == "toplevel"),
        "the root must record the pin as a top-level edge: {graph}"
    );

    // Assert: the finish output follows fromager's repository layout.
    let wheel = root.path().join("wheels-repo/downloads").join(WHEEL);
    assert!(wheel.is_file(), "missing {}", wheel.display());
    assert!(wheel_contains(&wheel, "stub_pkg/__init__.py"));
    for sdist in [BUILT_SDIST, DOWNLOADED_SDIST] {
        let sdist = root.path().join("sdists-repo/builds").join(sdist);
        assert!(sdist.is_file(), "missing {}", sdist.display());
    }
}

#[test]
fn test_fnd_cache_hit_skips_build() {
    // Arrange: the main index serves the sdist; the cache serves a wheel with
    // the expected build tag and a marker only the cached artifact carries.
    let root = TempDir::new().unwrap();
    let index = main_index(root.path());
    let settings = write_settings(root.path(), &index);
    let settings = settings.file_name().unwrap().to_str().unwrap();
    let payload = cached_wheel();
    let cache = wheel_cache(&[(WHEEL, &payload)]);
    let cache_url = format!("{cache}/simple/");

    // Act
    let output = run(root.path(), &fnd_args(settings, Some(&cache_url), PIN));
    assert_success(&output);

    // Assert: the cache gate reported the hit and the build was skipped.
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        log.contains("found cached wheel for stub-pkg 1.0.0 with build tag 0"),
        "the cache hit must be logged, got:\n{log}"
    );
    let wheel = root.path().join("wheels-repo/downloads").join(WHEEL);
    assert!(wheel.is_file(), "missing {}", wheel.display());
    assert!(
        wheel_contains(&wheel, CACHED_MARKER),
        "the collected wheel must be the cached artifact, not a rebuild"
    );
    let build_order = fs::read_to_string(root.path().join("work-dir/build-order.json")).unwrap();
    assert!(
        build_order.contains("\"reused\": true"),
        "the build order must record the reused wheel, got: {build_order}"
    );
}

#[test]
fn test_fnd_cache_wrong_tag_rebuilds() {
    // Arrange: the cache only publishes the same name and version under a
    // different build tag. The cache must not answer for the tag this build
    // would produce.
    let root = TempDir::new().unwrap();
    let index = main_index(root.path());
    let settings = write_settings(root.path(), &index);
    let settings = settings.file_name().unwrap().to_str().unwrap();
    let wrong = "stub_pkg-1.0.0-9-py3-none-any.whl";
    let payload = cached_wheel();
    let cache = wheel_cache(&[(wrong, &payload)]);
    let cache_url = format!("{cache}/simple/");

    // Act
    let output = run(root.path(), &fnd_args(settings, Some(&cache_url), PIN));
    assert_success(&output);

    // Assert: no cache hit, and the freshly built (marker-free) wheel is
    // collected under this build's tag.
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !log.contains("found cached wheel"),
        "a wrong build tag must not be reused, got:\n{log}"
    );
    let wheel = root.path().join("wheels-repo/downloads").join(WHEEL);
    assert!(wheel.is_file(), "missing {}", wheel.display());
    assert!(
        !wheel_contains(&wheel, CACHED_MARKER),
        "the wheel must be rebuilt, not taken from the cache"
    );
    let build_order = fs::read_to_string(root.path().join("work-dir/build-order.json")).unwrap();
    assert!(
        build_order.contains("\"reused\": false"),
        "the build order must record a real build, got: {build_order}"
    );
}

#[test]
fn test_fnd_cache_download_failure_rebuilds() {
    // Arrange: the cache index lists a matching wheel, but its blob download
    // fails. A public index in front of authenticated blobs has this shape,
    // and the gate does not authenticate in M2.
    let root = TempDir::new().unwrap();
    let index = main_index(root.path());
    let settings = write_settings(root.path(), &index);
    let settings = settings.file_name().unwrap().to_str().unwrap();
    let payload = cached_wheel();
    let cache = wheel_cache_with_failing_blobs(&[(WHEEL, &payload)]);
    let cache_url = format!("{cache}/simple/");

    // Act: the build must fall back to a real build instead of failing.
    let output = run(root.path(), &fnd_args(settings, Some(&cache_url), PIN));
    assert_success(&output);

    // Assert: the failure is loud, no cached artifact is adopted, and the
    // freshly built wheel is collected.
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        log.contains("cannot download the cached wheel"),
        "the download failure must be reported, got:\n{log}"
    );
    assert!(
        log.contains("rebuilding from source"),
        "the warning must say the package is rebuilt, got:\n{log}"
    );
    assert!(
        !log.contains("found cached wheel"),
        "a failed download must not be reported as a cache hit, got:\n{log}"
    );
    let wheel = root.path().join("wheels-repo/downloads").join(WHEEL);
    assert!(wheel.is_file(), "missing {}", wheel.display());
    assert!(
        !wheel_contains(&wheel, CACHED_MARKER),
        "the wheel must be rebuilt, not taken from the cache"
    );
    let build_order = fs::read_to_string(root.path().join("work-dir/build-order.json")).unwrap();
    assert!(
        build_order.contains("\"reused\": false"),
        "the build order must record a real build, got: {build_order}"
    );
}

#[test]
fn test_fnd_cache_auth_failure_rebuilds() {
    // Arrange: the cache index requires authentication and no netrc entry
    // matches its host, so the cache must be skipped, not fatal.
    let root = TempDir::new().unwrap();
    let index = main_index(root.path());
    let settings = write_settings(root.path(), &index);
    let settings = settings.file_name().unwrap().to_str().unwrap();
    let cache = unauthorized_cache();
    let cache_url = format!("{cache}/simple/");

    // Act
    let output = run(root.path(), &fnd_args(settings, Some(&cache_url), PIN));
    assert_success(&output);

    // Assert: the warning names the auth failure and the package is rebuilt.
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        log.contains("rejected the requests as unauthenticated"),
        "the warning must name the auth failure, got:\n{log}"
    );
    assert!(
        log.contains("NETRC"),
        "the warning must point at NETRC, got:\n{log}"
    );
    let wheel = root.path().join("wheels-repo/downloads").join(WHEEL);
    assert!(wheel.is_file(), "missing {}", wheel.display());
    let build_order = fs::read_to_string(root.path().join("work-dir/build-order.json")).unwrap();
    assert!(
        build_order.contains("\"reused\": false"),
        "the build order must record a real build, got: {build_order}"
    );
}

#[test]
fn test_fnd_cache_digest_mismatch_fails() {
    // Arrange: the cache matches the wheel but publishes the wrong digest.
    let root = TempDir::new().unwrap();
    let index = main_index(root.path());
    let settings = write_settings(root.path(), &index);
    let settings = settings.file_name().unwrap().to_str().unwrap();
    let payload = cached_wheel();
    let cache = cache_with_wrong_digest(WHEEL, &payload);
    let cache_url = format!("{cache}/simple/");

    // Act
    let output = run(root.path(), &fnd_args(settings, Some(&cache_url), PIN));

    // Assert: an integrity failure is fatal; it never falls back to a build.
    assert_eq!(
        output.status.code(),
        Some(1),
        "a digest mismatch must be a hard failure"
    );
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        log.contains("sha256 mismatch for cached wheel"),
        "the error must name the integrity failure, got:\n{log}"
    );
    assert!(
        !root
            .path()
            .join("wheels-repo/downloads")
            .join(WHEEL)
            .exists(),
        "a rejected cached wheel must not be collected"
    );
}

#[test]
fn test_fnd_flags_in_any_order() {
    // Arrange: a local index serving the flit_core versions fixture.
    let body = fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../fromager-core/tests/fixtures/pypi/flit_core.json"),
    )
    .unwrap();
    let mut routes = BTreeMap::new();
    for path in ["/simple/flit-core/", "/simple/flit-core"] {
        routes.insert(
            path.to_owned(),
            Response {
                content_type: "application/vnd.pypi.simple.v1+json",
                body: body.clone(),
            },
        );
    }
    let index = serve(routes);
    let root = TempDir::new().unwrap();
    let settings = write_settings(root.path(), &index);
    let settings = settings.file_name().unwrap().to_str().unwrap();

    // Act: the fnd global flags interleaved in two different orders, then the
    // `package list-versions` subcommand fnd also runs.
    let first = run(
        root.path(),
        &[
            "--no-network-isolation",
            "--constraints-file",
            "constraints.txt",
            "--patches-dir",
            "patches",
            "--settings-dir",
            "settings-dir",
            "--settings-file",
            settings,
            "package",
            "list-versions",
            "--ignore-no-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );
    let second = run(
        root.path(),
        &[
            "--patches-dir",
            "patches",
            "--settings-file",
            settings,
            "--constraints-file",
            "constraints.txt",
            "--no-network-isolation",
            "--settings-dir",
            "settings-dir",
            "package",
            "list-versions",
            "--ignore-no-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );

    // Assert: both orders parse and produce the same version rows.
    for output in [&first, &second] {
        assert_success(output);
        let rows: Vec<serde_json::Value> =
            serde_json::from_slice(&output.stdout).expect("stdout must be a JSON array");
        assert_eq!(rows.len(), 5, "one row per published version");
    }
    assert_eq!(first.stdout, second.stdout);
}
