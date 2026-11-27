//! Hermetic end-to-end tests for `fromager package list-versions`.
//!
//! Each test serves a PEP 691 fixture from a listener on `127.0.0.1` and runs
//! the binary against it, so no external network is used.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::thread;

use tempfile::TempDir;

/// Read a PEP 691 fixture shared with the core index tests.
fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fromager-core/tests/fixtures/pypi")
        .join(name);
    fs::read(path).unwrap()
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
        Some(body) => (
            "200 OK",
            "application/vnd.pypi.simple.v1+json",
            body.clone(),
        ),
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

/// Serve `routes` on `bind` and return the base URL.
///
/// Tests that exercise cooldown statuses bind `127.0.0.2`, which is loopback
/// but is not in the localhost carve-out, so the index behaves like an
/// ordinary non-PyPI mirror with timestamps.
fn serve_on(bind: &str, routes: BTreeMap<String, Vec<u8>>) -> String {
    let listener = TcpListener::bind(bind).unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &routes);
        }
    });
    format!("http://{address}")
}

/// Set up a temp cwd whose settings point at a local index serving `fixture`.
fn setup(fixture_name: &str) -> TempDir {
    setup_at("127.0.0.1:0", fixture_name)
}

/// Set up a temp cwd whose index listens on `bind`.
fn setup_at(bind: &str, fixture_name: &str) -> TempDir {
    let body = fixture(fixture_name);
    let mut routes = BTreeMap::new();
    routes.insert("/simple/flit-core/".to_owned(), body.clone());
    routes.insert("/simple/flit-core".to_owned(), body);
    let base = serve_on(bind, routes);

    let root = TempDir::new().unwrap();
    fs::write(
        root.path().join("settings.yaml"),
        format!("python: \"3.12\"\nindexes:\n  - name: local\n    url: {base}/simple/\n"),
    )
    .unwrap();
    root
}

/// Run the fromager binary in `root`.
fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fromager"))
        .args(args)
        .current_dir(root)
        .output()
        .expect("running the fromager binary")
}

/// Whether `value` looks like `%Y-%m-%d %H:%M`.
fn is_minute_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    if value.len() != 16 {
        return false;
    }
    let digit_positions = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15];
    digit_positions
        .iter()
        .all(|&position| bytes[position].is_ascii_digit())
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b' '
        && bytes[13] == b':'
}

#[test]
fn test_list_versions_json_shape() {
    // Arrange: a fixture with several versions and several files per version.
    let root = setup("flit_core.json");

    // Act
    let output = run(
        root.path(),
        &[
            "package",
            "list-versions",
            "--ignore-no-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );

    // Assert: clean JSON on stdout, nothing else.
    assert!(
        output.status.success(),
        "list-versions failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.starts_with("[\n  {\n    \"package\": \"flit-core\",\n"),
        "output must be an indent=2 array of rows: {stdout}"
    );
    assert!(
        stdout.ends_with("]\n"),
        "output must end with a newline: {stdout:?}"
    );

    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(rows.len(), 5, "one row per version: {stdout}");

    // Every row has exactly the five fromager fields, all strings.
    let expected_keys = ["age_days", "cooldown", "package", "upload_time", "version"];
    for row in &rows {
        let object = row.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, expected_keys, "unexpected row shape: {row}");
        for value in object.values() {
            assert!(value.is_string(), "every value must be a string: {row}");
        }
    }

    // Rows are ascending by PEP 440 version.
    let versions: Vec<&str> = rows
        .iter()
        .map(|row| row["version"].as_str().unwrap())
        .collect();
    assert_eq!(
        versions,
        ["3.9.0rc1", "3.9.0", "3.10.0", "3.12.0", "3.19.0"]
    );

    // Minute timestamps, numeric ages, and an empty M2 cooldown.
    for row in &rows {
        let upload_time = row["upload_time"].as_str().unwrap();
        assert!(
            is_minute_timestamp(upload_time),
            "upload_time must be %Y-%m-%d %H:%M, got {upload_time:?}"
        );
        let age_days = row["age_days"].as_str().unwrap();
        assert!(
            !age_days.is_empty() && age_days.chars().all(|c| c.is_ascii_digit()),
            "age_days must be an integer string, got {age_days:?}"
        );
        assert_eq!(row["cooldown"].as_str().unwrap(), "");
        assert_eq!(row["package"].as_str().unwrap(), "flit-core");
    }

    // 3.9.0 has a wheel at 14:48:49, an sdist at 14:48:51, and a zip at
    // 14:48:52: the row takes the latest file time.
    let row = rows.iter().find(|row| row["version"] == "3.9.0").unwrap();
    assert_eq!(row["upload_time"].as_str().unwrap(), "2023-05-14 14:48");
}

#[test]
fn test_list_versions_ignore_no_versions() {
    // Arrange: an index response with no files.
    let root = setup("flit_core_empty.json");

    // Act: with the flag the command warns and succeeds with an empty array.
    let ignored = run(
        root.path(),
        &[
            "package",
            "list-versions",
            "--ignore-no-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );

    // Assert
    assert!(
        ignored.status.success(),
        "--ignore-no-versions must exit 0, got {:?}: {}",
        ignored.status.code(),
        String::from_utf8_lossy(&ignored.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ignored.stdout).trim(), "[]");
    let warning = String::from_utf8_lossy(&ignored.stderr);
    assert!(
        warning.contains("no versions") && warning.contains("flit-core"),
        "the warning must name the package: {warning}"
    );

    // Act: without the flag the missing versions are an error.
    let failed = run(
        root.path(),
        &["package", "list-versions", "--format", "json", "flit-core"],
    );

    // Assert
    assert_eq!(failed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failed.stdout).trim().is_empty());
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(
        error.contains("no versions") && error.contains("flit-core"),
        "the error must name the package: {error}"
    );
}

#[test]
fn test_list_versions_rejects_unimplemented_format() {
    // Arrange
    let root = TempDir::new().unwrap();

    // Act
    let output = run(
        root.path(),
        &["package", "list-versions", "--format", "csv", "flit-core"],
    );

    // Assert: clap reports the usage error with exit code 2.
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--format") || stderr.contains("invalid value"),
        "clap must explain the unsupported format: {stderr}"
    );
}

/// Parse the JSON rows printed by `list-versions`.
fn rows(output: &Output) -> Vec<serde_json::Value> {
    serde_json::from_slice(&output.stdout).expect("list-versions prints JSON")
}

/// The cooldown status of every row, keyed by version.
fn cooldowns(output: &Output) -> BTreeMap<String, String> {
    rows(output)
        .into_iter()
        .map(|row| {
            (
                row["version"].as_str().unwrap().to_owned(),
                row["cooldown"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn test_list_versions_localhost_index_is_exempt_from_the_cooldown() {
    // Arrange: the index is 127.0.0.1, a trusted localhost index.
    let root = setup("flit_core.json");

    // Act: a huge cooldown would block every version on another host.
    let output = run(
        root.path(),
        &[
            "--min-release-age",
            "100000",
            "package",
            "list-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );

    // Assert: the localhost carve-out disables the check entirely.
    assert!(
        output.status.success(),
        "list-versions failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        cooldowns(&output).values().all(String::is_empty),
        "localhost statuses must be empty: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn test_list_versions_marks_blocked_and_available_versions() {
    // Arrange: 127.0.0.2 is loopback but not in the localhost carve-out, so
    // the index is treated as an ordinary mirror. flit_core's fixture uploads
    // are all years old relative to the command run.
    let root = setup_at("127.0.0.2:0", "flit_core.json");

    // Act: a cooldown longer than the fixture's age blocks everything; a
    // one-day cooldown leaves everything available.
    let blocked = run(
        root.path(),
        &[
            "--min-release-age",
            "100000",
            "package",
            "list-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );
    let available = run(
        root.path(),
        &[
            "--min-release-age",
            "1",
            "package",
            "list-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );

    // Assert
    assert!(
        blocked.status.success(),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert!(
        cooldowns(&blocked)
            .values()
            .all(|status| status == "blocked"),
        "every version must be blocked: {}",
        String::from_utf8_lossy(&blocked.stdout)
    );
    assert!(
        available.status.success(),
        "{}",
        String::from_utf8_lossy(&available.stderr)
    );
    assert!(
        cooldowns(&available)
            .values()
            .all(|status| status == "available"),
        "every version must be available: {}",
        String::from_utf8_lossy(&available.stdout)
    );
}

#[test]
fn test_list_versions_uses_the_per_package_override() {
    // Arrange: the package's source disables the cooldown while the global
    // flag would block every version.
    let root = setup_at("127.0.0.2:0", "flit_core.json");
    let settings_dir = root.path().join("package-settings");
    fs::create_dir(&settings_dir).unwrap();
    fs::write(
        settings_dir.join("flit-core.yaml"),
        "source:\n  provider: pypi-sdist\n  min_release_age: 0\n",
    )
    .unwrap();

    // Act
    let disabled = run(
        root.path(),
        &[
            "--min-release-age",
            "100000",
            "--settings-dir",
            "package-settings",
            "package",
            "list-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );

    // Assert: the per-package zero wins over the global value.
    assert!(
        disabled.status.success(),
        "{}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    assert!(
        cooldowns(&disabled).values().all(String::is_empty),
        "the per-package override must disable the cooldown: {}",
        String::from_utf8_lossy(&disabled.stdout)
    );

    // Arrange and act: a positive per-package override applies without a
    // global value.
    fs::write(
        settings_dir.join("flit-core.yaml"),
        "source:\n  provider: pypi-sdist\n  min_release_age: 100000\n",
    )
    .unwrap();
    let overridden = run(
        root.path(),
        &[
            "--settings-dir",
            "package-settings",
            "package",
            "list-versions",
            "--format",
            "json",
            "flit-core",
        ],
    );

    // Assert
    assert!(
        overridden.status.success(),
        "{}",
        String::from_utf8_lossy(&overridden.stderr)
    );
    assert!(
        cooldowns(&overridden)
            .values()
            .all(|status| status == "blocked"),
        "the per-package override must block every version: {}",
        String::from_utf8_lossy(&overridden.stdout)
    );
}
