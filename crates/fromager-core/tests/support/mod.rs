//! Shared hermetic helpers: a replaying HTTP server and small git repositories.
//!
//! Integration tests include this module with `mod support;`. Not every binary
//! uses every helper, so dead code is allowed here.

#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener as SyncTcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// One canned HTTP response.
#[derive(Debug, Clone)]
pub struct MockResponse {
    /// HTTP status code.
    pub status: u16,
    /// Extra response headers.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
}

impl MockResponse {
    /// A 200 response with a JSON body.
    pub fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into().into_bytes(),
        }
    }

    /// A 200 response with a binary body.
    pub fn bytes(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body,
        }
    }

    /// Add a response header.
    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    /// Replace the status code.
    pub fn status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }
}

/// A local HTTP server replaying responses in request order.
pub struct MockServer {
    /// Base URL of the server, without a trailing slash.
    pub url: String,
    /// Request lines received so far, such as `GET /path HTTP/1.1`.
    pub requests: Arc<Mutex<Vec<String>>>,
    /// Full request heads received so far, headers included.
    pub raw_requests: Arc<Mutex<Vec<String>>>,
}

/// Start a server on an ephemeral port. `build` receives the base URL so it can
/// embed absolute pagination links in the responses.
pub async fn serve<F>(build: F) -> MockServer
where
    F: FnOnce(&str) -> Vec<MockResponse>,
{
    serve_on("127.0.0.1:0", build).await
}

/// Start a server on `bind`. Tests that exercise cooldown statuses bind a
/// non-localhost loopback such as `127.0.0.2`, which is not in the localhost
/// carve-out, so the index behaves like an ordinary mirror.
pub async fn serve_on<F>(bind: &str, build: F) -> MockServer
where
    F: FnOnce(&str) -> Vec<MockResponse>,
{
    let listener = TcpListener::bind(bind).await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}");
    let responses = build(&url);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let raw_requests = Arc::new(Mutex::new(Vec::new()));
    let raw_recorded = Arc::clone(&raw_requests);
    tokio::spawn(async move {
        let mut queue: VecDeque<MockResponse> = responses.into();
        while let Ok((mut socket, _)) = listener.accept().await {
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
            let head = String::from_utf8_lossy(&request).into_owned();
            let line = head.lines().next().unwrap_or_default().to_owned();
            recorded.lock().unwrap().push(line);
            raw_recorded.lock().unwrap().push(head);
            let Some(response) = queue.pop_front() else {
                break;
            };
            let mut head = format!(
                "HTTP/1.1 {} {}\r\n",
                response.status,
                reason(response.status)
            );
            for (name, value) in &response.headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                response.body.len()
            ));
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&response.body).await;
            let _ = socket.shutdown().await;
        }
    });
    MockServer {
        url,
        requests,
        raw_requests,
    }
}

/// The reason phrase for a status code.
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

/// Run `git` in `dir`, panicking with its stderr on failure.
///
/// The local file transport is allowed so a submodule can point at another
/// temporary repository; hermetic tests never reach the network.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .output()
        .expect("git must be installed and on PATH");
    assert!(
        output.status.success(),
        "`git {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Convert an absolute path to a `file://` URL.
pub fn file_url(path: &Path) -> String {
    format!("file://{}", path.display())
}

/// Create a bare repository seeded with one commit per `(tag, content)` pair.
///
/// Each tag points at its own commit, so requesting a different tag changes the
/// checked-out tree. Returns the bare repository's path.
pub fn seeded_repo(root: &Path, tag_contents: &[(&str, &str)]) -> PathBuf {
    let bare = root.join("repo.git");
    git(
        root,
        &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    let seed = root.join("seed");
    git(
        root,
        &["clone", file_url(&bare).as_str(), seed.to_str().unwrap()],
    );
    git(&seed, &["config", "user.email", "test@test.test"]);
    git(&seed, &["config", "user.name", "Test"]);
    git(&seed, &["config", "commit.gpgsign", "false"]);
    for (tag, content) in tag_contents {
        std::fs::write(seed.join("README.md"), content).unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", &format!("release {tag}")]);
        git(&seed, &["tag", tag]);
    }
    if tag_contents.is_empty() {
        std::fs::write(seed.join("README.md"), "empty\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "initial"]);
    }
    git(&seed, &["push", "origin", "main", "--tags"]);
    bare
}

/// Create a bare repository with a nested submodule, tagged with `tag`.
pub fn seeded_repo_with_submodule(root: &Path, tag: &str) -> PathBuf {
    let sub = root.join("sub.git");
    git(
        root,
        &["init", "--bare", "-b", "main", sub.to_str().unwrap()],
    );
    let sub_seed = root.join("sub-seed");
    git(
        root,
        &["clone", file_url(&sub).as_str(), sub_seed.to_str().unwrap()],
    );
    git(&sub_seed, &["config", "user.email", "test@test.test"]);
    git(&sub_seed, &["config", "user.name", "Test"]);
    std::fs::write(sub_seed.join("sub.txt"), "submodule\n").unwrap();
    git(&sub_seed, &["add", "."]);
    git(&sub_seed, &["commit", "-m", "initial"]);
    git(&sub_seed, &["push", "origin", "main"]);

    let bare = root.join("repo.git");
    git(
        root,
        &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    let seed = root.join("seed");
    git(
        root,
        &["clone", file_url(&bare).as_str(), seed.to_str().unwrap()],
    );
    git(&seed, &["config", "user.email", "test@test.test"]);
    git(&seed, &["config", "user.name", "Test"]);
    std::fs::write(seed.join("README.md"), "parent\n").unwrap();
    git(
        &seed,
        &["submodule", "add", file_url(&sub).as_str(), "vendor/sub"],
    );
    git(&seed, &["commit", "-m", "initial"]);
    git(&seed, &["tag", tag]);
    git(&seed, &["push", "origin", "main", "--tags"]);
    bare
}

/// One route of the path-mapped hermetic index.
pub struct Route {
    /// Content type the response declares.
    pub content_type: &'static str,
    /// Response body.
    pub body: Vec<u8>,
}

impl Route {
    /// A JSON route, used for PEP 691 simple pages.
    pub fn json(body: impl Into<String>) -> Self {
        Self {
            content_type: "application/vnd.pypi.simple.v1+json",
            body: body.into().into_bytes(),
        }
    }

    /// A binary route, used for distribution files.
    pub fn bytes(body: Vec<u8>) -> Self {
        Self {
            content_type: "application/octet-stream",
            body,
        }
    }
}

/// Serve `routes` on a synchronous, threaded loopback server.
///
/// Unlike [`serve`], the response is keyed by request path rather than consumed
/// in request order, so a client such as `uv` may request pages and files in
/// any order. Returns the base URL, without a trailing slash.
pub fn serve_routes<F>(build: F) -> String
where
    F: FnOnce(&str) -> BTreeMap<String, Route>,
{
    let listener = SyncTcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let routes = build(&base);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle_route(stream, &routes);
        }
    });
    base
}

/// Answer one request from `routes`, ignoring the method.
fn handle_route(mut stream: TcpStream, routes: &BTreeMap<String, Route>) {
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

/// Render a PEP 691 simple page from `(filename, url, sha256)` triples.
pub fn simple_page(name: &str, files: &[(String, String, String)]) -> String {
    let files: Vec<serde_json::Value> = files
        .iter()
        .map(|(filename, url, sha256)| {
            serde_json::json!({
                "filename": filename,
                "url": url,
                "hashes": {"sha256": sha256},
            })
        })
        .collect();
    serde_json::json!({
        "meta": {"api-version": "1.0"},
        "name": name,
        "files": files,
    })
    .to_string()
}

/// Build minimal wheel bytes for `name` at `version` with `Requires-Dist`
/// entries.
pub fn wheel_with_requires(name: &str, version: &str, requires: &[&str]) -> Vec<u8> {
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
        let mut metadata = format!("Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n");
        for requirement in requires {
            metadata.push_str(&format!("Requires-Dist: {requirement}\n"));
        }
        writer.write_all(metadata.as_bytes()).unwrap();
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

/// Build a minimal gzipped source archive carrying only a `pyproject.toml`.
pub fn sdist_tar_gz(name: &str, version: &str) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let module = name.replace('-', "_");
    let contents = format!("[project]\nname = \"{name}\"\nversion = \"{version}\"\n");
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_size(contents.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    builder
        .append_data(
            &mut header,
            format!("{module}-{version}/pyproject.toml"),
            contents.as_bytes(),
        )
        .unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}
