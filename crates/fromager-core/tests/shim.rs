//! Tests for the PEP 517 shim CLI and JSON contract.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn shim_path() -> PathBuf {
    repo_root().join("shim/pep517_shim.py")
}

fn pkg_stub() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pkg-stub")
}

/// A throwaway virtual environment. `uv` is a runtime dependency of the project
/// and must be on `PATH`; disabling Python downloads keeps the tests hermetic.
struct Venv {
    _dir: TempDir,
    python: PathBuf,
}

fn venv() -> Venv {
    let dir = TempDir::new().unwrap();
    let output = Command::new("uv")
        .arg("venv")
        .arg(dir.path())
        .env("UV_PYTHON_DOWNLOADS", "never")
        .output()
        .expect("uv must be on PATH");
    assert!(
        output.status.success(),
        "uv venv failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let python = dir.path().join("bin/python");
    assert!(
        python.exists(),
        "venv python missing at {}",
        python.display()
    );
    Venv { _dir: dir, python }
}

fn run_shim(python: &Path, args: Vec<OsString>, env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(python);
    command
        .arg(shim_path())
        .args(args)
        .env("PYTHONDONTWRITEBYTECODE", "1");
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("failed to run the shim")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "shim failed with {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_shim_get_requires() {
    // Arrange
    let venv = venv();
    let source = pkg_stub();

    // Act
    let output = run_shim(
        &venv.python,
        vec![
            "get-requires-for-build-wheel".into(),
            source.into_os_string(),
        ],
        &[],
    );

    // Assert
    assert_success(&output);
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json, serde_json::json!({"requires": ["stub-dep>=1"]}));
}

#[test]
fn test_shim_build_wheel() {
    // Arrange
    let venv = venv();
    let source = pkg_stub();
    let outdir = TempDir::new().unwrap();

    // Act
    let output = run_shim(
        &venv.python,
        vec![
            "build-wheel".into(),
            source.into_os_string(),
            outdir.path().as_os_str().to_os_string(),
        ],
        &[],
    );

    // Assert
    assert_success(&output);
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let path = Path::new(json["path"].as_str().expect("path must be a string"));
    assert!(
        path.is_absolute(),
        "path is not absolute: {}",
        path.display()
    );
    assert!(
        path.starts_with(outdir.path()),
        "path {} is outside {}",
        path.display(),
        outdir.path().display()
    );
    assert_eq!(path.file_name().unwrap(), "stub_pkg-1.0.0-py3-none-any.whl");
    assert!(path.is_file(), "wheel was not written: {}", path.display());
}

#[test]
fn test_shim_backend_error() {
    // Arrange
    let venv = venv();
    let source = pkg_stub();
    let outdir = TempDir::new().unwrap();

    // Act
    let output = run_shim(
        &venv.python,
        vec![
            "build-wheel".into(),
            source.into_os_string(),
            outdir.path().as_os_str().to_os_string(),
        ],
        &[("STUB_BACKEND_FAIL", "boom")],
    );

    // Assert
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit 2, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = json["error"].as_str().expect("error must be a string");
    assert!(
        error.contains("stub backend failure: boom"),
        "error did not carry the exception text: {error}"
    );
    assert!(
        !error.contains("Traceback"),
        "error must not contain a traceback: {error}"
    );
}

#[test]
fn test_shim_rejects_missing_artifact() {
    // Arrange: the backend reports an artifact it never wrote.
    let venv = venv();
    let source = pkg_stub();
    let outdir = TempDir::new().unwrap();

    // Act
    let output = run_shim(
        &venv.python,
        vec![
            "build-wheel".into(),
            source.into_os_string(),
            outdir.path().as_os_str().to_os_string(),
        ],
        &[("STUB_BACKEND_RETURN", "missing-1.0.0-py3-none-any.whl")],
    );

    // Assert: the missing artifact becomes a backend error, not success.
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit 2, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = json["error"].as_str().expect("error must be a string");
    assert!(
        error.contains("missing-1.0.0-py3-none-any.whl"),
        "error must name the missing artifact: {error}"
    );
}

#[test]
fn test_shim_rejects_artifact_outside_outdir() {
    // Arrange: the backend reports an existing file above the output dir.
    let venv = venv();
    let source = pkg_stub();
    let root = TempDir::new().unwrap();
    let outdir = root.path().join("out");
    fs::create_dir_all(&outdir).unwrap();
    fs::write(root.path().join("escape.whl"), "escaped").unwrap();

    // Act
    let output = run_shim(
        &venv.python,
        vec![
            "build-wheel".into(),
            source.into_os_string(),
            outdir.as_os_str().to_os_string(),
        ],
        &[("STUB_BACKEND_RETURN", "../escape.whl")],
    );

    // Assert: the escaping artifact is refused.
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected exit 2, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = json["error"].as_str().expect("error must be a string");
    assert!(
        error.contains("outside"),
        "error must report the escaping artifact: {error}"
    );
}

#[test]
fn test_shim_stdout_is_json_only() {
    // Arrange
    let venv = venv();
    let source = pkg_stub();
    let outdir = TempDir::new().unwrap();

    // Act
    let output = run_shim(
        &venv.python,
        vec![
            "build-wheel".into(),
            source.into_os_string(),
            outdir.path().as_os_str().to_os_string(),
        ],
        &[],
    );

    // Assert
    assert_success(&output);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout.lines().count(),
        1,
        "stdout must carry only the JSON object, got: {stdout}"
    );
    let json: Value = serde_json::from_str(&stdout).unwrap();
    assert!(json.get("path").is_some());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("stub backend: building wheel"),
        "backend stdout was not forwarded to stderr: {stderr}"
    );
}
