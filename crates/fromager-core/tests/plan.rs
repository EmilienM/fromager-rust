//! Tests for uv.lock parsing, plan.lock I/O, and resolution guards.

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fromager_core::config::{IndexConfig, Settings, load_package_settings};
use fromager_core::cooldown::Cooldown;
use fromager_core::index::UploadTime;
use fromager_core::plan::{
    Plan, PlanMode, PlanPackage, PlanTarget, apply_provider_sources, parse_uv_lock,
    parse_uv_lock_with_prebuilt, read_plan, requirements_not_resolved_note, resolve,
    resolve_provider_pin, write_plan,
};
use fromager_core::pytarget::PyTarget;
use fromager_core::requirements::{Constraints, load_constraints, parse_pin};
use fromager_core::source::{SourceResolver, effective_source};
use pep440_rs::Version;
use sha2::{Digest, Sha256};
use support::MockResponse;

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn uv_lock_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/uvlock/uv.lock")
}

fn constraints_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/constraints")
        .join(name)
}

fn sample_plan() -> Plan {
    Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![PlanPackage {
            name: "flit-core".to_owned(),
            version: version("4.2.0"),
            sdist_url: "https://files.test/flit_core-4.2.0.tar.gz".to_owned(),
            sdist_sha256: "84e4e4d8fdd45ba2613800a3ebc6834de26d47ec9746efc3719f94181137b460"
                .to_owned(),
            requires: vec!["packaging>=20".to_owned()],
            target: None,
        }],
        targets: vec![PlanTarget::required(PyTarget::parse("cp312").unwrap())],
    }
}

#[test]
fn test_parse_uv_lock_fixture() {
    // Arrange
    let text = fs::read_to_string(uv_lock_fixture()).unwrap();

    // Act
    let packages = parse_uv_lock(&text).unwrap();

    // Assert
    let flit = packages
        .iter()
        .find(|package| package.name == "flit-core")
        .expect("flit-core must be in the fixture plan");
    assert_eq!(flit.version, version("4.2.0"));
    assert_eq!(
        flit.sdist_url,
        "https://files.pythonhosted.org/packages/d3/8b/0370578a456986d6995344967a479dd5c9d4e064681550c2a9594bb58b4a/flit_core-4.2.0.tar.gz"
    );
    assert_eq!(
        flit.sdist_sha256,
        "84e4e4d8fdd45ba2613800a3ebc6834de26d47ec9746efc3719f94181137b460"
    );
    assert!(
        flit.requires.is_empty(),
        "flit-core has no runtime dependencies, got {:?}",
        flit.requires
    );
    assert!(
        !packages.iter().any(|package| package.name == "frm-solver"),
        "the virtual solver project must not become a plan package"
    );
}

#[test]
fn test_parse_uv_lock_version_drift() {
    // Arrange: bump only the top-level lock format version.
    let text = fs::read_to_string(uv_lock_fixture()).unwrap();
    let bumped = text.replacen("version = 1", "version = 2", 1);

    // Act
    let err = parse_uv_lock(&bumped).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("version 2"),
        "error must name the found version, got: {message}"
    );
    assert!(
        message.contains("supported version: 1"),
        "error must name the supported version, got: {message}"
    );
}

#[test]
fn test_parse_uv_lock_serializes_dependencies() {
    // Arrange: a hand-written lock with the dependency shapes uv emits.
    let text = r#"
version = 1

[[package]]
name = "alpha"
version = "1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://files.test/alpha-1.0.tar.gz", hash = "sha256:aa" }
dependencies = [
    { name = "Beta_Pkg", version = "2.0", marker = "sys_platform == 'linux'" },
    { name = "gamma", extra = ["fast"] },
    { name = "delta", marker = "sys_platform == 'win32'" },
]
"#;

    // Act
    let packages = parse_uv_lock(text).unwrap();

    // Assert
    assert_eq!(packages.len(), 1);
    assert_eq!(
        packages[0].requires,
        vec![
            "beta-pkg==2.0; sys_platform == 'linux'".to_owned(),
            "gamma[fast]".to_owned(),
            "delta; sys_platform == 'win32'".to_owned(),
        ]
    );
}

#[test]
fn test_parse_uv_lock_pins_bare_dependencies() {
    // Arrange: uv omitted the version of a dependency whose target has a
    // single candidate, as a `uv.lock` dependency entry may do.
    let text = r#"
version = 1

[[package]]
name = "bar"
version = "2.0.0"
source = { registry = "https://pypi.test/simple" }
sdist = { url = "https://files.test/bar-2.0.0.tar.gz", hash = "sha256:aa" }

[[package]]
name = "foo"
version = "1.0.0"
source = { registry = "https://pypi.test/simple" }
sdist = { url = "https://files.test/foo-1.0.0.tar.gz", hash = "sha256:bb" }
dependencies = [
    { name = "bar" },
]
"#;

    // Act
    let packages = parse_uv_lock(text).unwrap();

    // Assert: the bare dependency is pinned to the lock's own version, so it
    // cannot become ambiguous after a multi-pin merge.
    let foo = packages
        .iter()
        .find(|package| package.name == "foo")
        .expect("foo must be in the plan");
    assert_eq!(foo.requires, vec!["bar==2.0.0".to_owned()]);
}

#[test]
fn test_parse_uv_lock_missing_sdist_errors() {
    // Arrange: a registry package that only publishes wheels.
    let text = r#"
version = 1

[[package]]
name = "wheel-only"
version = "1.0"
source = { registry = "https://pypi.org/simple" }
wheels = [
    { url = "https://files.test/wheel_only-1.0-py3-none-any.whl", hash = "sha256:bb" },
]
"#;

    // Act
    let err = parse_uv_lock(text).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("wheel-only"),
        "error must name the package, got: {message}"
    );
}

#[test]
fn test_parse_uv_lock_wheel_only_package_errors_by_default() {
    // Arrange: a registry package that only publishes wheels, with no
    // prebuilt marking.
    let text = wheel_only_lock();

    // Act
    let err = parse_uv_lock(&text).unwrap_err();

    // Assert
    assert!(
        format!("{err:#}").contains("wheel-only"),
        "the default parse must still reject a wheel-only source, got: {err:#}"
    );
}

#[test]
fn test_parse_uv_lock_wheel_only_package_is_tolerated_when_prebuilt() {
    // Arrange: the same wheel-only lock, with the package marked prebuilt.
    let text = wheel_only_lock();
    let prebuilt = std::collections::BTreeSet::from(["wheel-only".to_owned()]);

    // Act
    let packages = parse_uv_lock_with_prebuilt(&text, &prebuilt).unwrap();

    // Assert: name and version come from the wheel entry, and no sdist digest
    // is invented.
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].name, "wheel-only");
    assert_eq!(packages[0].version, version("1.0"));
    assert_eq!(
        packages[0].sdist_url,
        "https://files.test/wheel_only-1.0-py3-none-any.whl"
    );
    assert!(packages[0].sdist_sha256.is_empty());
}

/// A `uv.lock` whose only package publishes wheels and no sdist.
fn wheel_only_lock() -> String {
    r#"
version = 1

[[package]]
name = "wheel-only"
version = "1.0"
source = { registry = "https://pypi.org/simple" }
wheels = [
    { url = "https://files.test/wheel_only-1.0-py3-none-any.whl", hash = "sha256:bb" },
]
"#
    .to_owned()
}

#[test]
fn test_unresolved_requirements_note_names_the_canonical_package() {
    // Arrange / Act
    let note = requirements_not_resolved_note("Demo_Pkg");

    // Assert: the divergence is visible with the plan's canonical spelling.
    assert_eq!(
        note,
        "requirements of demo-pkg are not resolved from its source; its dependencies must be planned separately"
    );
}

#[test]
fn test_plan_roundtrip() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plan.lock");
    let plan = sample_plan();

    // Act
    write_plan(&plan, &path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let read = read_plan(&path).unwrap();

    // Assert: the plan round-trips and carries each target's requiredness.
    assert_eq!(read, plan);
    assert!(
        text.contains("tag = \"cp312\"") && text.contains("required = true"),
        "targets must serialize as tables carrying requiredness, got:\n{text}"
    );
}

#[test]
fn test_read_plan_without_targets_defaults_to_the_legacy_target() {
    // Arrange: a plan.lock written before the multi-target axis existed.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plan.lock");
    fs::write(
        &path,
        r#"variant = "cpu"
mode = "per-package"

[[packages]]
name = "flit-core"
version = "4.2.0"
sdist_url = "https://files.test/flit_core-4.2.0.tar.gz"
sdist_sha256 = "00"
requires = []
"#,
    )
    .unwrap();

    // Act
    let plan = read_plan(&path).unwrap();

    // Assert: the missing list reads as the legacy cp312 target, and the
    // package is target-shared.
    assert_eq!(
        plan.targets,
        vec![PlanTarget::required(PyTarget::parse("cp312").unwrap())]
    );
    assert_eq!(plan.packages[0].target, None);
}

#[test]
fn test_read_plan_with_an_empty_targets_list_defaults_to_the_legacy_target() {
    // Arrange: a plan written by a fixture that carries an empty target list.
    // An empty list is as unparseable as no list at all, so it must read as
    // the legacy single target rather than fail or select no target.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plan.lock");
    fs::write(
        &path,
        r#"variant = "cpu"
mode = "per-package"
targets = []

[[packages]]
name = "flit-core"
version = "4.2.0"
sdist_url = "https://files.test/flit_core-4.2.0.tar.gz"
sdist_sha256 = "00"
requires = []
"#,
    )
    .unwrap();

    // Act
    let plan = read_plan(&path).unwrap();

    // Assert
    assert_eq!(
        plan.targets,
        vec![PlanTarget::required(PyTarget::parse("cp312").unwrap())]
    );
}

#[tokio::test]
async fn test_resolve_rejects_pin_violating_constraints() {
    // Arrange
    let constraints = load_constraints(&[constraints_fixture("flit-core.txt")]).unwrap();
    let pins = vec![parse_pin("flit_core==3.12.0").unwrap()];
    let work = tempfile::tempdir().unwrap();

    // Act
    let err = resolve(&pins, &constraints, &Settings::default(), None, work.path())
        .await
        .unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("flit-core"),
        "error must name the package, got: {message}"
    );
    assert!(
        message.contains("3.12.0"),
        "error must name the version, got: {message}"
    );
    assert!(
        !work.path().join("uv-src").exists(),
        "pins must be validated against constraints before uv runs"
    );
}

// Git tag providers resolve a pin against the tag list instead of uv.

/// Write package `demo`'s settings file into `dir`.
fn write_demo_settings(dir: &Path, source: &str) {
    fs::write(dir.join("demo.yaml"), source).unwrap();
}

/// Resolve `pin` with `settings` written for package `demo`.
async fn resolve_git_pin_in(source: &str, pin: &str) -> anyhow::Result<Plan> {
    let settings_dir = tempfile::tempdir().unwrap();
    write_demo_settings(settings_dir.path(), source);
    let work = tempfile::tempdir().unwrap();
    resolve(
        &[parse_pin(pin).unwrap()],
        &Constraints::default(),
        &Settings::default(),
        Some(settings_dir.path()),
        work.path(),
    )
    .await
}

#[tokio::test]
async fn test_resolve_github_tag_git_pin_records_a_self_contained_url() {
    // Arrange: a GitHub tags response for the pinned version.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.2.3","commit":{"sha":"abc"},"tarball_url":"https://api.test/tarball/v1.2.3"}]"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  api_url: {}\n",
        server.url
    );

    // Act
    let plan = resolve_git_pin_in(&source, "demo==1.2.3").await.unwrap();

    // Assert: the plan carries a self-contained checkout URL and no digest.
    assert_eq!(plan.packages.len(), 1);
    assert_eq!(plan.packages[0].name, "demo");
    assert_eq!(plan.packages[0].version, version("1.2.3"));
    assert_eq!(
        plan.packages[0].sdist_url,
        "git+https://github.com/org/repo@v1.2.3"
    );
    assert!(plan.packages[0].sdist_sha256.is_empty());
    assert!(plan.packages[0].requires.is_empty());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn test_resolve_github_tag_download_pin_uses_the_api_tarball_url() {
    // Arrange
    let server = support::serve(|base| {
        vec![MockResponse::json(format!(
            r#"[{{"name":"v1.2.3","commit":{{"sha":"abc"}},"tarball_url":"{base}/repos/org/repo/tarball/v1.2.3"}}]"#
        ))]
    })
    .await;
    let source = format!(
        "source:\n  provider: github-tag-download\n  project_url: https://github.com/org/repo\n  api_url: {}\n",
        server.url
    );

    // Act
    let plan = resolve_git_pin_in(&source, "demo==1.2.3").await.unwrap();

    // Assert: the archive URL comes from the API, not from a filename guess.
    assert_eq!(
        plan.packages[0].sdist_url,
        format!("{}/repos/org/repo/tarball/v1.2.3", server.url)
    );
    assert!(plan.packages[0].sdist_sha256.is_empty());
}

#[tokio::test]
async fn test_resolve_git_tag_pin_reports_available_versions() {
    // Arrange: the pinned version is not tagged.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.0.0","commit":{"sha":"a"}},{"name":"v2.0.0","commit":{"sha":"b"}}]"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  api_url: {}\n",
        server.url
    );

    // Act
    let err = resolve_git_pin_in(&source, "demo==3.0.0")
        .await
        .unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("available versions: 1.0.0, 2.0.0"),
        "got: {message}"
    );
}

#[tokio::test]
async fn test_resolve_git_tag_pin_honours_the_matcher() {
    // Arrange: a custom matcher selects the `release-` tags only.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v9.9.9","commit":{"sha":"a"}},{"name":"release-1.0.0","commit":{"sha":"b"}}]"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  api_url: {}\n  matcher: '^release-(\\d.*)$'\n",
        server.url
    );

    // Act
    let plan = resolve_git_pin_in(&source, "demo==1.0.0").await.unwrap();

    // Assert
    assert_eq!(
        plan.packages[0].sdist_url,
        "git+https://github.com/org/repo@release-1.0.0"
    );
}

#[tokio::test]
async fn test_resolve_gitlab_tag_git_pin_uses_the_configured_api_base() {
    // Arrange: the GitLab API base override points at the mock.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.2.3","target":"abc","commit":{"id":"abc"}}]"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: gitlab-tag-git\n  project_url: https://gitlab.test/group/repo\n  api_url: {}\n",
        server.url
    );

    // Act
    let plan = resolve_git_pin_in(&source, "demo==1.2.3").await.unwrap();

    // Assert: the project URL stays the configured GitLab host.
    assert_eq!(
        plan.packages[0].sdist_url,
        "git+https://gitlab.test/group/repo@v1.2.3"
    );
    assert!(
        server.requests.lock().unwrap()[0]
            .contains("/api/v4/projects/group%2Frepo/repository/tags")
    );
}

#[tokio::test]
async fn test_resolve_gitlab_tag_download_pin_builds_the_archive_url() {
    // Arrange
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.2.3","target":"abc","commit":{"id":"abc"}}]"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: gitlab-tag-download\n  project_url: https://gitlab.test/group/repo\n  api_url: {}\n",
        server.url
    );

    // Act
    let plan = resolve_git_pin_in(&source, "demo==1.2.3").await.unwrap();

    // Assert
    assert_eq!(
        plan.packages[0].sdist_url,
        "https://gitlab.test/group/repo/-/archive/v1.2.3/repo-v1.2.3.tar.gz"
    );
    assert!(plan.packages[0].sdist_sha256.is_empty());
}

#[tokio::test]
async fn test_resolve_git_pin_keeps_the_pin_version_spelling() {
    // Arrange: the tag spells the version as `v1.0.0`, the pin as `1.0`.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.0.0","commit":{"sha":"abc"}}]"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  api_url: {}\n",
        server.url
    );

    // Act
    let plan = resolve_git_pin_in(&source, "demo==1.0").await.unwrap();

    // Assert: the plan node keys exactly as the pin, so the graph stage finds it.
    assert_eq!(plan.packages[0].version, version("1.0"));
    assert_eq!(plan.packages[0].version.to_string(), "1.0");
    assert_eq!(
        plan.packages[0].sdist_url,
        "git+https://github.com/org/repo@v1.0.0"
    );
}

// pypi-download resolves its version on the configured index and downloads
// from a URL template; not-available fails at plan time.

#[tokio::test]
async fn test_resolve_pypi_download_pin_accepts_a_wheel_only_release() {
    // Arrange: the index publishes 1.2.3 only as a wheel, with no sdist. The
    // pypi-download profile considers all releases, like fromager's
    // include_sdists + include_wheels + ignore_platform resolver.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"demo-1.2.3-py3-none-any.whl","url":"https://files.test/demo-1.2.3-py3-none-any.whl","hashes":{"sha256":"00"}}]}"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: pypi-download\n  index_url: {}/simple/\n  download_url: https://downloads.test/demo-{{version}}.tar.gz\n  download_kind: tarball\n",
        server.url
    );

    // Act
    let plan = resolve_git_pin_in(&source, "demo==1.2.3").await.unwrap();

    // Assert: the plan carries the substituted template URL and no digest.
    assert_eq!(plan.packages.len(), 1);
    assert_eq!(plan.packages[0].name, "demo");
    assert_eq!(plan.packages[0].version, version("1.2.3"));
    assert_eq!(
        plan.packages[0].sdist_url,
        "https://downloads.test/demo-1.2.3.tar.gz"
    );
    assert!(plan.packages[0].sdist_sha256.is_empty());
    assert!(plan.packages[0].requires.is_empty());
    assert_eq!(server.requests.lock().unwrap().len(), 1);
    assert!(
        server.requests.lock().unwrap()[0].contains("/simple/demo/"),
        "the configured index must be queried"
    );
}

#[tokio::test]
async fn test_resolve_pypi_download_pin_encodes_the_version_in_the_url() {
    // Arrange: a local version's `+` must not change the URL's meaning.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"demo-1.0+cu118.tar.gz","url":"https://files.test/demo-1.0+cu118.tar.gz","hashes":{"sha256":"00"}}]}"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: pypi-download\n  index_url: {}/simple/\n  download_url: https://downloads.test/demo-{{version}}.tar.gz\n  download_kind: sdist\n",
        server.url
    );

    // Act
    let plan = resolve_git_pin_in(&source, "demo==1.0+cu118")
        .await
        .unwrap();

    // Assert
    assert_eq!(
        plan.packages[0].sdist_url,
        "https://downloads.test/demo-1.0%2Bcu118.tar.gz"
    );
}

#[tokio::test]
async fn test_resolve_pypi_download_pin_reports_available_versions() {
    // Arrange: the pinned version is not published on the index.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"demo-1.0.0.tar.gz","url":"https://files.test/demo-1.0.0.tar.gz","hashes":{"sha256":"00"}}]}"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: pypi-download\n  index_url: {}/simple/\n  download_url: https://downloads.test/demo-{{version}}.tar.gz\n  download_kind: tarball\n",
        server.url
    );

    // Act
    let err = resolve_git_pin_in(&source, "demo==2.0.0")
        .await
        .unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("available versions: 1.0.0"),
        "got: {message}"
    );
}

#[tokio::test]
async fn test_resolve_not_available_pin_errors_at_plan_time() {
    // Arrange: a package marked unavailable needs no index or uv.
    // Act
    let err = resolve_git_pin_in("source:\n  provider: not-available\n", "demo==1.0.0")
        .await
        .unwrap_err();

    // Assert: the error names the package, as fromager's resolver_provider does.
    let message = format!("{err:#}");
    assert!(
        message.contains("package demo is not available"),
        "got: {message}"
    );
}

// Provider-resolved pins apply the cooldown to their candidate list. The CLI's
// strict top-level `==` pins exempt themselves through `resolve`, so these
// tests call `resolve_provider_pin` with an explicit, non-exempt cooldown.

/// Load package `demo` from `yaml` and return its effective source.
fn source_from_yaml(yaml: &str) -> SourceResolver {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("demo.yaml"), yaml).unwrap();
    let settings = load_package_settings(dir.path(), "demo").unwrap();
    effective_source(&settings, "cpu")
}

/// A seven-day cooldown fixed at 2026-03-26.
fn cooldown() -> Cooldown {
    Cooldown::new(7, UploadTime::parse("2026-03-26T00:00:00Z").unwrap()).unwrap()
}

#[tokio::test]
async fn test_resolve_download_provider_pin_applies_the_cooldown() {
    // Arrange: the index reports an upload time inside the cooldown. Bind
    // 127.0.0.2 because 127.0.0.1 is the trusted localhost carve-out.
    let server = support::serve_on("127.0.0.2:0", |_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"demo-1.2.3.tar.gz","url":"https://files.test/demo-1.2.3.tar.gz","hashes":{"sha256":"00"},"upload-time":"2026-03-25T00:00:00Z"}]}"#,
        )]
    })
    .await;
    let source = source_from_yaml(&format!(
        "source:\n  provider: pypi-download\n  index_url: {}/simple/\n  download_url: https://downloads.test/demo-{{version}}.tar.gz\n  download_kind: sdist\n",
        server.url
    ));
    let pin = parse_pin("demo==1.2.3").unwrap();

    // Act: the pypi-download path must not discard the index upload time.
    let err = resolve_provider_pin(&pin, &source, Some(cooldown()))
        .await
        .unwrap_err();

    // Assert: the actionable release-age error names the pin.
    let message = format!("{err:#}");
    assert!(
        message.contains("found 1 candidate(s) for demo==1.2.3"),
        "got: {message}"
    );
    assert!(
        message.contains("release-age cooldown; oldest is 1 day(s) old"),
        "got: {message}"
    );
}

#[tokio::test]
async fn test_resolve_download_provider_pin_without_cooldown_resolves() {
    // Arrange: the same recent release, but no cooldown applies.
    let server = support::serve_on("127.0.0.2:0", |_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"demo-1.2.3.tar.gz","url":"https://files.test/demo-1.2.3.tar.gz","hashes":{"sha256":"00"},"upload-time":"2026-03-25T00:00:00Z"}]}"#,
        )]
    })
    .await;
    let source = source_from_yaml(&format!(
        "source:\n  provider: pypi-download\n  index_url: {}/simple/\n  download_url: https://downloads.test/demo-{{version}}.tar.gz\n  download_kind: sdist\n",
        server.url
    ));
    let pin = parse_pin("demo==1.2.3").unwrap();

    // Act
    let plan = resolve_provider_pin(&pin, &source, None)
        .await
        .unwrap()
        .expect("a pypi-download pin is provider-resolved");

    // Assert
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].version, version("1.2.3"));
}

#[tokio::test]
async fn test_resolve_git_provider_pin_applies_the_cooldown() {
    // Arrange: a GitLab tag created inside the cooldown window.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v2.0.0","target":"abc","created_at":"2026-03-25T00:00:00Z","commit":{"id":"abc"}}]"#,
        )]
    })
    .await;
    let source = source_from_yaml(&format!(
        "source:\n  provider: gitlab-tag-git\n  project_url: https://gitlab.test/group/repo\n  api_url: {}\n",
        server.url
    ));
    let pin = parse_pin("demo==2.0.0").unwrap();

    // Act: GitLab reports timestamps, so the recent tag is blocked.
    let err = resolve_provider_pin(&pin, &source, Some(cooldown()))
        .await
        .unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("found 1 candidate(s) for demo==2.0.0"),
        "got: {message}"
    );
    assert!(message.contains("release-age cooldown"), "got: {message}");
}

#[tokio::test]
async fn test_resolve_github_provider_pin_skips_an_unsupported_cooldown() {
    // Arrange: GitHub reports no timestamps, so the check is skipped with a
    // warning rather than failing closed.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v2.0.0","commit":{"sha":"abc"},"tarball_url":"https://api.test/tarball/v2.0.0"}]"#,
        )]
    })
    .await;
    let source = source_from_yaml(&format!(
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  api_url: {}\n",
        server.url
    ));
    let pin = parse_pin("demo==2.0.0").unwrap();

    // Act
    let plan = resolve_provider_pin(&pin, &source, Some(cooldown()))
        .await
        .unwrap()
        .expect("a github-tag pin is provider-resolved");

    // Assert: the candidate is allowed through.
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].version, version("2.0.0"));
}

/// Resolve `pin` with a global cooldown and a package settings directory.
async fn resolve_with_cooldown(
    source: &str,
    pin: &str,
    min_release_age: u32,
) -> anyhow::Result<Plan> {
    let settings_dir = tempfile::tempdir().unwrap();
    write_demo_settings(settings_dir.path(), source);
    let work = tempfile::tempdir().unwrap();
    let settings = Settings {
        min_release_age,
        ..Settings::default()
    };
    resolve(
        &[parse_pin(pin).unwrap()],
        &Constraints::default(),
        &settings,
        Some(settings_dir.path()),
        work.path(),
    )
    .await
}

#[tokio::test]
async fn test_resolve_exempts_a_top_level_equality_pin_from_the_cooldown() {
    // Arrange: a recent release on a non-localhost index and a huge global
    // cooldown. Without the exemption the version would be blocked.
    let server = support::serve_on("127.0.0.2:0", |_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"demo-1.2.3.tar.gz","url":"https://files.test/demo-1.2.3.tar.gz","hashes":{"sha256":"00"},"upload-time":"2026-03-25T00:00:00Z"}]}"#,
        )]
    })
    .await;
    let source = format!(
        "source:\n  provider: pypi-download\n  index_url: {}/simple/\n  download_url: https://downloads.test/demo-{{version}}.tar.gz\n  download_kind: sdist\n",
        server.url
    );

    // Act: the user's exact `==` pin bypasses the cooldown end to end.
    let plan = resolve_with_cooldown(&source, "demo==1.2.3", 100_000)
        .await
        .expect("a top-level exact pin is exempt");

    // Assert
    assert_eq!(plan.packages.len(), 1);
    assert_eq!(plan.packages[0].version, version("1.2.3"));
}

#[tokio::test]
async fn test_resolve_git_provider_pin_fails_closed_on_a_missing_timestamp() {
    // Arrange: GitLab reports timestamps, but this tag and its commit have
    // neither.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v2.0.0","target":"abc","created_at":null,"commit":{"id":"abc","created_at":null}}]"#,
        )]
    })
    .await;
    let source = source_from_yaml(&format!(
        "source:\n  provider: gitlab-tag-git\n  project_url: https://gitlab.test/group/repo\n  api_url: {}\n",
        server.url
    ));
    let pin = parse_pin("demo==2.0.0").unwrap();

    // Act
    let err = resolve_provider_pin(&pin, &source, Some(cooldown()))
        .await
        .unwrap_err();

    // Assert: fail closed instead of accepting an unverifiable tag.
    let message = format!("{err:#}");
    assert!(
        message.contains("none have upload timestamp metadata"),
        "got: {message}"
    );
    assert!(
        message.contains("7-day release-age cooldown"),
        "got: {message}"
    );
}

// Provider-aware planning: every package in a target's closure consults its
// own settings, so a transitive package with a plan-time provider adopts that
// provider's source instead of the index sdist.

/// A plan package carrying an index sdist URL.
fn planned(name: &str, version_text: &str, requires: &[&str]) -> PlanPackage {
    PlanPackage {
        name: name.to_owned(),
        version: version(version_text),
        sdist_url: format!("https://files.test/{name}-{version_text}.tar.gz"),
        sdist_sha256: "0".repeat(64),
        requires: requires.iter().map(|spec| (*spec).to_owned()).collect(),
        target: None,
    }
}

/// Write package `name`'s settings file into `dir`.
fn write_package_settings(dir: &Path, name: &str, yaml: &str) {
    fs::write(dir.join(format!("{name}.yaml")), yaml).unwrap();
}

fn target(text: &str) -> PyTarget {
    PyTarget::parse(text).unwrap()
}

/// Apply plan-time providers to `packages` with `name`'s settings in `dir`.
async fn apply_in(
    dir: &Path,
    packages: Vec<PlanPackage>,
    target: PyTarget,
) -> anyhow::Result<Vec<PlanPackage>> {
    apply_provider_sources(
        packages,
        target,
        &Settings::default(),
        Some(dir),
        UploadTime::now(),
    )
    .await
}

/// The package named `name`, which must be present.
fn package_named<'a>(packages: &'a [PlanPackage], name: &str) -> &'a PlanPackage {
    packages
        .iter()
        .find(|package| package.name == name)
        .unwrap_or_else(|| panic!("package {name} is missing from the plan"))
}

#[tokio::test]
async fn test_apply_provider_sources_resolves_a_transitive_gitlab_tag_download() {
    // Arrange: a transitive package whose settings select a GitLab tag
    // archive, with the tags endpoint served locally.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.2.3","target":"abc","commit":{"id":"abc"}}]"#,
        )]
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "provider-dep",
        &format!(
            "source:\n  provider: gitlab-tag-download\n  project_url: https://gitlab.test/group/repo\n  api_url: {}\n",
            server.url
        ),
    );
    let packages = vec![
        planned("root", "1.0.0", &["provider-dep==1.2.3"]),
        planned("provider-dep", "1.2.3", &[]),
    ];

    // Act
    let applied = apply_in(dir.path(), packages, target("cp312"))
        .await
        .unwrap();

    // Assert: the transitive package carries the provider's archive URL and no
    // digest, while the ordinary package is untouched.
    let dep = package_named(&applied, "provider-dep");
    assert_eq!(
        dep.sdist_url,
        "https://gitlab.test/group/repo/-/archive/v1.2.3/repo-v1.2.3.tar.gz"
    );
    assert!(dep.sdist_sha256.is_empty());
    assert_eq!(dep.version, version("1.2.3"));
    let root = package_named(&applied, "root");
    assert_eq!(root.sdist_url, "https://files.test/root-1.0.0.tar.gz");
    assert_eq!(root.sdist_sha256, "0".repeat(64));
    assert_eq!(
        root.requires,
        vec!["provider-dep==1.2.3".to_owned()],
        "the parent requirement must keep pointing at the planned version"
    );
    assert_eq!(server.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn test_apply_provider_sources_resolves_a_transitive_pypi_download() {
    // Arrange: a transitive package that resolves its version on a local index
    // and downloads from a URL template.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"provider-dep-1.2.3.tar.gz","url":"https://files.test/provider-dep-1.2.3.tar.gz","hashes":{"sha256":"00"}}]}"#,
        )]
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "provider-dep",
        &format!(
            "source:\n  provider: pypi-download\n  index_url: {}/simple/\n  download_url: https://downloads.test/provider-dep-{{version}}.tar.gz\n  download_kind: sdist\n",
            server.url
        ),
    );
    let packages = vec![
        planned("root", "1.0.0", &["provider-dep==1.2.3"]),
        planned("provider-dep", "1.2.3", &[]),
    ];

    // Act
    let applied = apply_in(dir.path(), packages, target("cp312"))
        .await
        .unwrap();

    // Assert: the plan carries the substituted template URL, no digest, and
    // the index was consulted for the version.
    let dep = package_named(&applied, "provider-dep");
    assert_eq!(
        dep.sdist_url,
        "https://downloads.test/provider-dep-1.2.3.tar.gz"
    );
    assert!(dep.sdist_sha256.is_empty());
    assert!(
        server.requests.lock().unwrap()[0].contains("/simple/provider-dep/"),
        "the provider index must be queried"
    );
}

/// A legacy settings file with `download_source` and `resolver_dist` flags.
fn legacy_download_settings(
    server_url: &str,
    include_sdists: bool,
    ignore_platform: bool,
) -> String {
    format!(
        "download_source:\n  url: https://downloads.test/provider-dep-${{version}}.tar.gz\nresolver_dist:\n  sdist_server_url: {server_url}/simple/\n  include_sdists: {include_sdists}\n  include_wheels: true\n  ignore_platform: {ignore_platform}\n"
    )
}

#[tokio::test]
async fn test_apply_provider_sources_hides_an_excluded_file_type_from_candidates() {
    // Arrange: the release is published only as an sdist, but the legacy
    // settings ask for wheels only.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"provider-dep-1.2.3.tar.gz","url":"https://files.test/provider-dep-1.2.3.tar.gz","hashes":{"sha256":"00"}}]}"#,
        )]
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "provider-dep",
        &legacy_download_settings(&server.url, false, false),
    );
    let packages = vec![planned("provider-dep", "1.2.3", &[])];

    // Act
    let err = apply_in(dir.path(), packages, target("cp312"))
        .await
        .unwrap_err();

    // Assert: no visible candidate exists, so the version is unavailable.
    let message = format!("{err:#}");
    assert!(
        message.contains("no release of provider-dep"),
        "got: {message}"
    );
    assert!(
        message.contains("available versions: none"),
        "got: {message}"
    );
}

#[tokio::test]
async fn test_apply_provider_sources_admits_a_visible_wheel_candidate() {
    // Arrange: the same wheel-only visibility, with a platform-independent
    // wheel published for the version.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"provider_dep-1.2.3-py3-none-any.whl","url":"https://files.test/provider_dep-1.2.3-py3-none-any.whl","hashes":{"sha256":"00"}}]}"#,
        )]
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "provider-dep",
        &legacy_download_settings(&server.url, false, false),
    );
    let packages = vec![planned("provider-dep", "1.2.3", &[])];

    // Act
    let applied = apply_in(dir.path(), packages, target("cp312"))
        .await
        .unwrap();

    // Assert
    assert_eq!(
        package_named(&applied, "provider-dep").sdist_url,
        "https://downloads.test/provider-dep-1.2.3.tar.gz"
    );
}

#[tokio::test]
async fn test_apply_provider_sources_is_target_aware_about_wheel_platforms() {
    // Arrange: the only file is a CPython 3.12 Linux wheel, so candidate
    // visibility differs between the cp312 and cp314 targets.
    let page = r#"{"files":[{"filename":"provider_dep-1.2.3-cp312-cp312-linux_x86_64.whl","url":"https://files.test/provider_dep-1.2.3-cp312-cp312-linux_x86_64.whl","hashes":{"sha256":"00"}}]}"#;
    let server = support::serve(|_| vec![MockResponse::json(page), MockResponse::json(page)]).await;
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "provider-dep",
        &legacy_download_settings(&server.url, false, false),
    );
    let packages = || vec![planned("provider-dep", "1.2.3", &[])];

    // Act: the wheel serves cp312 but not cp314.
    let cp312 = apply_in(dir.path(), packages(), target("cp312")).await;
    let cp314 = apply_in(dir.path(), packages(), target("cp314")).await;

    // Assert: one target resolves the provider, the other cannot.
    assert!(cp312.is_ok(), "cp312 must see its wheel: {cp312:?}");
    let message = format!("{:#}", cp314.unwrap_err());
    assert!(
        message.contains("no release of provider-dep"),
        "got: {message}"
    );
}

#[tokio::test]
async fn test_apply_provider_sources_admits_another_platform_when_ignored() {
    // Arrange: the same cp312 Linux wheel, with ignore_platform set.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"{"files":[{"filename":"provider_dep-1.2.3-cp312-cp312-linux_x86_64.whl","url":"https://files.test/provider_dep-1.2.3-cp312-cp312-linux_x86_64.whl","hashes":{"sha256":"00"}}]}"#,
        )]
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "provider-dep",
        &legacy_download_settings(&server.url, false, true),
    );
    let packages = vec![planned("provider-dep", "1.2.3", &[])];

    // Act: ignore_platform makes the wheel visible whatever the target.
    let applied = apply_in(dir.path(), packages, target("cp314"))
        .await
        .unwrap();

    // Assert
    assert_eq!(
        package_named(&applied, "provider-dep").sdist_url,
        "https://downloads.test/provider-dep-1.2.3.tar.gz"
    );
}

#[tokio::test]
async fn test_apply_provider_sources_prefers_the_variant_source_transitively() {
    // Arrange: a package-level Python-download source and a variant-level git
    // source. The active `cpu` variant must win for a transitive package.
    let package_level = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v9.9.9","target":"abc","commit":{"id":"abc"}}]"#,
        )]
    })
    .await;
    let variant_level = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.2.3","target":"abc","commit":{"id":"abc"}}]"#,
        )]
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "provider-dep",
        &format!(
            "source:\n  provider: gitlab-tag-git\n  project_url: https://gitlab.test/group/package-level\n  api_url: {}\nvariants:\n  cpu:\n    source:\n      provider: gitlab-tag-git\n      project_url: https://gitlab.test/group/variant\n      api_url: {}\n",
            package_level.url, variant_level.url
        ),
    );
    let packages = vec![planned("provider-dep", "1.2.3", &[])];

    // Act
    let applied = apply_in(dir.path(), packages, target("cp312"))
        .await
        .unwrap();

    // Assert: the variant's project wins and the package-level host is never
    // consulted.
    assert_eq!(
        package_named(&applied, "provider-dep").sdist_url,
        "git+https://gitlab.test/group/variant@v1.2.3"
    );
    assert!(
        package_level.requests.lock().unwrap().is_empty(),
        "the shadowed package-level source must not be queried"
    );
}

#[tokio::test]
async fn test_apply_provider_sources_leaves_uv_resolved_packages_unchanged() {
    // Arrange: a plain package with no settings, and a wheel-only prebuilt
    // plan entry. The M3 prebuilt tolerance must not regress.
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "prebuilt",
        "source:\n  provider: pypi-prebuilt\n  index_url: https://wheels.test/simple/\n",
    );
    let prebuilt = PlanPackage {
        name: "prebuilt".to_owned(),
        version: version("1.0.0"),
        sdist_url: "https://wheels.test/prebuilt-1.0.0-py3-none-any.whl".to_owned(),
        sdist_sha256: String::new(),
        requires: Vec::new(),
        target: None,
    };
    let packages = vec![planned("plain", "1.0.0", &[]), prebuilt];

    // Act
    let applied = apply_in(dir.path(), packages.clone(), target("cp312"))
        .await
        .unwrap();

    // Assert
    assert_eq!(applied, packages);
}

#[tokio::test]
async fn test_apply_provider_sources_fails_a_transitive_not_available_package() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    write_package_settings(
        dir.path(),
        "provider-dep",
        "source:\n  provider: not-available\n",
    );
    let packages = vec![planned("provider-dep", "1.2.3", &[])];

    // Act
    let err = apply_in(dir.path(), packages, target("cp312"))
        .await
        .unwrap_err();

    // Assert
    assert!(
        format!("{err:#}").contains("package provider-dep is not available"),
        "got: {err:#}"
    );
}

/// Hex-encoded SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[tokio::test]
async fn test_resolve_applies_a_transitive_provider_end_to_end() {
    // Arrange: a hermetic index holding `root`, which depends on
    // `provider-dep`, and a tag provider for `provider-dep`. `uv` resolves the
    // closure from the index; the plan must then adopt the provider's archive
    // for the transitive package.
    let root_wheel = support::wheel_with_requires("root", "1.0.0", &["provider-dep==1.2.3"]);
    let dep_wheel = support::wheel_with_requires("provider-dep", "1.2.3", &[]);
    let root_sdist = support::sdist_tar_gz("root", "1.0.0");
    let dep_sdist = support::sdist_tar_gz("provider-dep", "1.2.3");
    let base = support::serve_routes(|base| {
        let root_wheel_name = "root-1.0.0-py3-none-any.whl".to_owned();
        let root_sdist_name = "root-1.0.0.tar.gz".to_owned();
        let dep_wheel_name = "provider_dep-1.2.3-py3-none-any.whl".to_owned();
        let dep_sdist_name = "provider_dep-1.2.3.tar.gz".to_owned();
        let root_page = support::simple_page(
            "root",
            &[
                (
                    root_wheel_name.clone(),
                    format!("{base}/files/{root_wheel_name}"),
                    sha256_hex(&root_wheel),
                ),
                (
                    root_sdist_name.clone(),
                    format!("{base}/files/{root_sdist_name}"),
                    sha256_hex(&root_sdist),
                ),
            ],
        );
        let dep_page = support::simple_page(
            "provider-dep",
            &[
                (
                    dep_wheel_name.clone(),
                    format!("{base}/files/{dep_wheel_name}"),
                    sha256_hex(&dep_wheel),
                ),
                (
                    dep_sdist_name.clone(),
                    format!("{base}/files/{dep_sdist_name}"),
                    sha256_hex(&dep_sdist),
                ),
            ],
        );
        let empty = serde_json::json!({"meta": {"api-version": "1.0"}, "files": []}).to_string();
        let mut routes = BTreeMap::new();
        routes.insert("/simple/".to_owned(), support::Route::json(empty.clone()));
        routes.insert("/simple".to_owned(), support::Route::json(empty));
        for prefix in ["/simple/root", "/simple/root/"] {
            routes.insert(prefix.to_owned(), support::Route::json(root_page.clone()));
        }
        for prefix in ["/simple/provider-dep", "/simple/provider-dep/"] {
            routes.insert(prefix.to_owned(), support::Route::json(dep_page.clone()));
        }
        routes.insert(
            format!("/files/{root_wheel_name}"),
            support::Route::bytes(root_wheel),
        );
        routes.insert(
            format!("/files/{root_sdist_name}"),
            support::Route::bytes(root_sdist),
        );
        routes.insert(
            format!("/files/{dep_wheel_name}"),
            support::Route::bytes(dep_wheel),
        );
        routes.insert(
            format!("/files/{dep_sdist_name}"),
            support::Route::bytes(dep_sdist),
        );
        routes
    });
    let tags = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.2.3","target":"abc","commit":{"id":"abc"}}]"#,
        )]
    })
    .await;
    let settings_dir = tempfile::tempdir().unwrap();
    write_package_settings(
        settings_dir.path(),
        "provider-dep",
        &format!(
            "source:\n  provider: gitlab-tag-download\n  project_url: https://gitlab.test/group/repo\n  api_url: {}\n",
            tags.url
        ),
    );
    let settings = Settings {
        indexes: vec![IndexConfig {
            name: "local".to_owned(),
            url: format!("{base}/simple/"),
        }],
        python: "3.12".to_owned(),
        ..Settings::default()
    };
    let work = tempfile::tempdir().unwrap();

    // Act
    let plan = resolve(
        &[parse_pin("root==1.0.0").unwrap()],
        &Constraints::default(),
        &settings,
        Some(settings_dir.path()),
        work.path(),
    )
    .await
    .expect("the transitive provider must be applied at plan time");

    // Assert: the closure is planned from the index, but the transitive
    // package's source comes from its provider.
    let dep = package_named(&plan.packages, "provider-dep");
    assert_eq!(dep.version, version("1.2.3"));
    assert_eq!(
        dep.sdist_url,
        "https://gitlab.test/group/repo/-/archive/v1.2.3/repo-v1.2.3.tar.gz"
    );
    assert!(dep.sdist_sha256.is_empty());
    let root = package_named(&plan.packages, "root");
    assert_eq!(
        root.sdist_url,
        format!("{base}/files/root-1.0.0.tar.gz"),
        "a package without provider settings keeps its index sdist"
    );
    assert_eq!(tags.requests.lock().unwrap().len(), 1);
}
