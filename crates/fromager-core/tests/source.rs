//! Tests for the source-resolver profiles and variant precedence.

use std::fs;

use fromager_core::config::{PackageSettings, load_package_settings};
use fromager_core::source::{
    BuildSdist, DownloadKind, SourceKind, SourceResolver, effective_source,
};

/// Load package `demo` from a temporary settings directory holding `yaml`.
fn load(yaml: &str) -> PackageSettings {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("demo.yaml"), yaml).unwrap();
    load_package_settings(dir.path(), "demo").expect("the settings file must load")
}

/// Try to load package `demo`, returning the error on failure.
fn try_load(yaml: &str) -> anyhow::Result<PackageSettings> {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("demo.yaml"), yaml).unwrap();
    load_package_settings(dir.path(), "demo")
}

#[test]
fn test_default_source_is_pypi_sdist() {
    // Arrange: a package without a settings file.
    let dir = tempfile::tempdir().unwrap();

    // Act
    let settings = load_package_settings(dir.path(), "demo").unwrap();
    let source = effective_source(&settings, "cpu");

    // Assert: the default stays the existing PyPI sdist behavior.
    assert!(settings.source.is_none());
    assert_eq!(source.provider(), "pypi-sdist");
    assert_eq!(source.build_sdist(), Some(BuildSdist::Tarball));
    assert_eq!(source.min_release_age(), None);
    assert_eq!(source.source_kind(), Some(SourceKind::Sdist));
}

#[test]
fn test_pypi_sdist_profile_defaults() {
    // Arrange
    let settings = load("source:\n  provider: pypi-sdist\n");

    // Act
    let source = settings.source.as_ref().unwrap();

    // Assert
    assert_eq!(source.build_sdist(), Some(BuildSdist::Tarball));
    assert_eq!(source.min_release_age(), None);
    match source {
        SourceResolver::PypiSdist { index_url, .. } => {
            assert_eq!(index_url, "https://pypi.org/simple/");
        }
        other => panic!("expected pypi-sdist, got {other:?}"),
    }
}

#[test]
fn test_pypi_prebuilt_profile() {
    // Arrange
    let settings = load(
        "source:\n  provider: pypi-prebuilt\n  index_url: https://wheels.test/simple/\n  min_release_age: 0\n",
    );

    // Act
    let source = settings.source.as_ref().unwrap();

    // Assert
    assert_eq!(source.provider(), "pypi-prebuilt");
    assert_eq!(source.build_sdist(), None);
    assert_eq!(source.min_release_age(), Some(0));
    assert_eq!(source.source_kind(), Some(SourceKind::PrebuiltWheel));
}

#[test]
fn test_pypi_download_profile() {
    // Arrange
    let settings = load(
        "source:\n  provider: pypi-download\n  download_url: https://files.test/demo-{version}.tar.gz\n  download_kind: tarball\n",
    );

    // Act
    let source = settings.source.as_ref().unwrap();

    // Assert
    assert_eq!(source.provider(), "pypi-download");
    assert_eq!(source.build_sdist(), Some(BuildSdist::Tarball));
    assert_eq!(source.source_kind(), Some(SourceKind::Tarball));
    match source {
        SourceResolver::PypiDownload {
            download_url,
            download_kind,
            ..
        } => {
            assert_eq!(download_url, "https://files.test/demo-{version}.tar.gz");
            assert_eq!(*download_kind, DownloadKind::Tarball);
        }
        other => panic!("expected pypi-download, got {other:?}"),
    }
}

#[test]
fn test_github_tag_git_profile_uses_default_matcher() {
    // Arrange
    let settings =
        load("source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n");

    // Act
    let source = settings.source.as_ref().unwrap();

    // Assert: git profiles default to the PEP 517 sdist strategy.
    assert_eq!(source.provider(), "github-tag-git");
    assert_eq!(source.build_sdist(), Some(BuildSdist::Pep517));
    assert_eq!(source.source_kind(), Some(SourceKind::GitCheckout));
    match source {
        SourceResolver::GithubTagGit {
            project_url,
            matcher,
            ..
        } => {
            assert_eq!(project_url, "https://github.com/org/repo");
            assert_eq!(matcher, "^(v?\\d.*)$");
        }
        other => panic!("expected github-tag-git, got {other:?}"),
    }
}

#[test]
fn test_github_tag_download_profile() {
    // Arrange
    let settings = load(
        "source:\n  provider: github-tag-download\n  project_url: https://github.com/org/repo\n  matcher: '^release-(\\d.*)$'\n",
    );

    // Act
    let source = settings.source.as_ref().unwrap();

    // Assert
    assert_eq!(source.provider(), "github-tag-download");
    assert_eq!(source.source_kind(), Some(SourceKind::Tarball));
    match source {
        SourceResolver::GithubTagDownload { matcher, .. } => {
            assert_eq!(matcher, "^release-(\\d.*)$");
        }
        other => panic!("expected github-tag-download, got {other:?}"),
    }
}

#[test]
fn test_gitlab_tag_profiles_allow_any_path_depth() {
    // Arrange: GitLab projects can be nested under groups.
    let git = load(
        "source:\n  provider: gitlab-tag-git\n  project_url: https://gitlab.com/group/sub/repo\n",
    );
    let download = load(
        "source:\n  provider: gitlab-tag-download\n  project_url: https://gitlab.com/group/sub/repo\n",
    );

    // Act and assert
    assert_eq!(
        git.source.unwrap().source_kind(),
        Some(SourceKind::GitCheckout)
    );
    assert_eq!(
        download.source.unwrap().source_kind(),
        Some(SourceKind::Tarball)
    );
}

#[test]
fn test_not_available_profile() {
    // Arrange
    let settings = load("source:\n  provider: not-available\n");

    // Act
    let source = settings.source.unwrap();

    // Assert
    assert_eq!(source.provider(), "not-available");
    assert_eq!(source.source_kind(), None);
}

#[test]
fn test_github_project_url_requires_exactly_org_and_repo() {
    // Arrange: a three-segment GitHub path is not supported.
    let yaml =
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/sub/repo\n";

    // Act
    let err = try_load(yaml).expect_err("a nested GitHub project must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("org/repo"),
        "error must name the org/repo shape, got: {err:#}"
    );
}

#[test]
fn test_project_url_must_use_https_without_git_suffix() {
    // Arrange
    let plain_http =
        "source:\n  provider: github-tag-git\n  project_url: http://github.com/org/repo\n";
    let with_suffix =
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo.git\n";

    // Act
    let http_err = try_load(plain_http).expect_err("http must be rejected");
    let suffix_err = try_load(with_suffix).expect_err(".git suffix must be rejected");

    // Assert
    assert!(
        format!("{http_err:#}").contains("https"),
        "got: {http_err:#}"
    );
    assert!(
        format!("{suffix_err:#}").contains(".git"),
        "got: {suffix_err:#}"
    );
}

#[test]
fn test_matcher_requires_exactly_one_capture_group() {
    // Arrange: one pattern without a group and one with two.
    let no_group = "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  matcher: '^v\\\\d.*$'\n";
    let two_groups = "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  matcher: '^(v)(\\\\d.*)$'\n";

    // Act
    let no_group_err = try_load(no_group).expect_err("a matcher without a group must fail");
    let two_groups_err = try_load(two_groups).expect_err("a matcher with two groups must fail");

    // Assert
    assert!(
        format!("{no_group_err:#}").contains("capture group"),
        "got: {no_group_err:#}"
    );
    assert!(
        format!("{two_groups_err:#}").contains("capture group"),
        "got: {two_groups_err:#}"
    );
}

#[test]
fn test_non_capturing_groups_do_not_count() {
    // Arrange: `(?:...)` and a lookahead are not capturing groups.
    let settings = load(
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  matcher: '^(?:v)(\\\\d.*)$'\n",
    );

    // Act
    let source = settings.source.unwrap();

    // Assert
    assert_eq!(source.provider(), "github-tag-git");
}

#[test]
fn test_download_url_requires_version_placeholder() {
    // Arrange: a template without `{version}`.
    let yaml = "source:\n  provider: pypi-download\n  download_url: https://files.test/demo.tar.gz\n  download_kind: sdist\n";

    // Act
    let err = try_load(yaml).expect_err("a template without {version} must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("{version}"),
        "error must name the placeholder, got: {err:#}"
    );
}

#[test]
fn test_download_kind_is_required() {
    // Arrange
    let yaml = "source:\n  provider: pypi-download\n  download_url: https://files.test/demo-{version}.tar.gz\n";

    // Act
    let err = try_load(yaml).expect_err("download_kind is required");

    // Assert
    assert!(
        format!("{err:#}").contains("download_kind"),
        "error must name the missing field, got: {err:#}"
    );
}

#[test]
fn test_unknown_provider_rejected() {
    // Arrange
    let yaml = "source:\n  provider: pypi-magic\n";

    // Act
    let err = try_load(yaml).expect_err("an unknown provider must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("pypi-magic"),
        "error must name the unknown provider, got: {err:#}"
    );
}

#[test]
fn test_unknown_source_field_rejected() {
    // Arrange: an unknown field on a fielded profile and on a unit profile.
    let fielded = "source:\n  provider: pypi-sdist\n  bogus: true\n";
    let unit = "source:\n  provider: not-available\n  bogus: true\n";

    // Act
    let fielded_err = try_load(fielded).expect_err("an unknown source field must be rejected");
    let unit_err = try_load(unit).expect_err("a unit profile rejects unknown fields too");

    // Assert
    assert!(
        format!("{fielded_err:#}").contains("bogus"),
        "error must name the unknown field, got: {fielded_err:#}"
    );
    assert!(
        format!("{unit_err:#}").contains("bogus"),
        "error must name the unknown field, got: {unit_err:#}"
    );
}

#[test]
fn test_variant_source_wins_over_package_source() {
    // Arrange: both levels configure a source.
    let settings = load(
        "source:\n  provider: pypi-sdist\nvariants:\n  cuda:\n    source:\n      provider: not-available\n",
    );

    // Act
    let cuda = effective_source(&settings, "cuda");
    let cpu = effective_source(&settings, "cpu");

    // Assert: the variant wins for cuda; cpu falls back to the package level.
    assert_eq!(cuda.provider(), "not-available");
    assert_eq!(cpu.provider(), "pypi-sdist");
}

#[test]
fn test_variant_source_without_package_source() {
    // Arrange
    let settings = load("variants:\n  cuda:\n    source:\n      provider: pypi-prebuilt\n");

    // Act
    let cuda = effective_source(&settings, "cuda");
    let cpu = effective_source(&settings, "cpu");

    // Assert: an unconfigured variant keeps the default provider.
    assert_eq!(cuda.provider(), "pypi-prebuilt");
    assert_eq!(cpu.provider(), "pypi-sdist");
}

#[test]
fn test_variant_source_is_validated() {
    // Arrange: an invalid variant profile must fail at load time.
    let yaml = "variants:\n  cuda:\n    source:\n      provider: github-tag-git\n      project_url: https://github.com/org/sub/repo\n";

    // Act
    let err = try_load(yaml).expect_err("an invalid variant source must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("cuda"),
        "error must name the variant, got: {err:#}"
    );
}

#[test]
fn test_unknown_variant_field_rejected() {
    // Arrange
    let yaml = "variants:\n  cuda:\n    environment: {}\n";

    // Act
    let err = try_load(yaml).expect_err("an unknown variant field must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("environment"),
        "error must name the unknown field, got: {err:#}"
    );
}

#[test]
fn test_source_kind_from_url() {
    // Arrange and act and assert
    assert_eq!(
        SourceKind::from_url("https://files.test/demo-1.0.tar.gz").unwrap(),
        SourceKind::Sdist
    );
    assert_eq!(
        SourceKind::from_url("https://files.test/demo-1.0.zip?token=1").unwrap(),
        SourceKind::Sdist
    );
    assert_eq!(
        SourceKind::from_url("https://files.test/demo-1.0-py3-none-any.whl").unwrap(),
        SourceKind::PrebuiltWheel
    );
    assert_eq!(
        SourceKind::from_url("git+https://github.com/org/repo@refs/tags/v1.0").unwrap(),
        SourceKind::GitCheckout
    );
    assert!(SourceKind::from_url("https://files.test/demo").is_err());
}
