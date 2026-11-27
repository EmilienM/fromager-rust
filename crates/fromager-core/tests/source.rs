//! Tests for the source-resolver profiles and variant precedence.

use std::fs;

use fromager_core::config::{DownloadSource, PackageSettings, load_package_settings};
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

// The legacy settings surface: shapes taken from the fondue corpus, the
// legacy-to-provider mapping, and the exclusivity rules.

use fromager_core::source::{
    DEFAULT_INDEX_URL, SourceRequest, substitute_url_version, substitute_version,
};
use pep440_rs::Version;

#[test]
fn test_legacy_download_source_maps_to_pypi_download() {
    // Arrange: cupy's real shape, with a `${version}` template and the
    // resolver_dist inclusion flags.
    let settings = load(
        "download_source:\n  url: https://gitlab.test/cupy/-/archive/v${version}/cupy-v${version}.tar.gz\n  destination_filename: cupy_cuda13x-${version}.tar.gz\nresolver_dist:\n  include_sdists: false\n  include_wheels: true\n  min_release_age: 0\n",
    );
    let version: Version = "14.1.1".parse().unwrap();

    // Act
    let source = effective_source(&settings, "cpu");
    let request = SourceRequest::for_package(&settings, "cpu", &version).unwrap();

    // Assert: the legacy template maps onto the pypi-download profile, with the
    // template normalized to `{version}` and the index defaults kept.
    assert_eq!(source.provider(), "pypi-download");
    assert_eq!(source.source_kind(), Some(SourceKind::Sdist));
    assert_eq!(source.min_release_age(), Some(0));
    match &source {
        SourceResolver::PypiDownload {
            download_url,
            download_kind,
            index_url,
            ..
        } => {
            assert_eq!(
                download_url,
                "https://gitlab.test/cupy/-/archive/v{version}/cupy-v{version}.tar.gz"
            );
            assert_eq!(*download_kind, DownloadKind::Sdist);
            assert_eq!(index_url, DEFAULT_INDEX_URL);
        }
        other => panic!("expected pypi-download, got {other:?}"),
    }
    assert_eq!(request.kind, SourceKind::Sdist);
    assert_eq!(
        request.download_url.as_deref(),
        Some("https://gitlab.test/cupy/-/archive/v14.1.1/cupy-v14.1.1.tar.gz")
    );
    assert_eq!(
        request.destination_filename.as_deref(),
        Some("cupy_cuda13x-14.1.1.tar.gz")
    );
}

#[test]
fn test_legacy_download_source_accepts_brace_version_template() {
    // Arrange: a template that already uses the provider's `{version}` form.
    let settings = load("download_source:\n  url: https://files.test/demo-{version}.tar.gz\n");
    let version: Version = "1.2.3".parse().unwrap();

    // Act
    let request = SourceRequest::for_package(&settings, "cpu", &version).unwrap();

    // Assert: the template is kept normalized and the version substituted.
    assert_eq!(
        request.download_url.as_deref(),
        Some("https://files.test/demo-1.2.3.tar.gz")
    );
    assert!(request.destination_filename.is_none());
}

#[test]
fn test_substitute_version_handles_both_template_forms() {
    // Arrange
    let version: Version = "14.1.1".parse().unwrap();

    // Act and assert
    assert_eq!(
        substitute_version("https://host/v${version}/demo-v${version}.tar.gz", &version),
        "https://host/v14.1.1/demo-v14.1.1.tar.gz"
    );
    assert_eq!(
        substitute_version("https://host/demo-{version}.tar.gz", &version),
        "https://host/demo-14.1.1.tar.gz"
    );
}

#[test]
fn test_substitute_version_supports_fstring_component_forms() {
    // Arrange: fromager's provider templates support f-string expressions
    // such as `{version.major}`.
    let version: Version = "1.2.3".parse().unwrap();
    let short: Version = "2".parse().unwrap();

    // Act and assert
    assert_eq!(
        substitute_version(
            "https://host/v{version}/pkg-{version.major}.{version.minor}.{version.patch}.tar.gz",
            &version
        ),
        "https://host/v1.2.3/pkg-1.2.3.tar.gz"
    );
    // Missing release components substitute as 0, matching packaging.
    assert_eq!(
        substitute_version("{version.major}.{version.minor}.{version.patch}", &short),
        "2.0.0"
    );
}

#[test]
fn test_substitute_url_version_percent_encodes_special_characters() {
    // Arrange: a local version uses `+`, which is ambiguous in a URL path, and
    // an epoch uses `!`.
    let local: Version = "1.0+cu118".parse().unwrap();
    let epoch: Version = "1!2.0".parse().unwrap();
    let plain: Version = "1.2.3".parse().unwrap();

    // Act and assert: reserved characters are encoded, ordinary version
    // characters stay readable.
    assert_eq!(
        substitute_url_version("https://files.test/demo-{version}.tar.gz", &local),
        "https://files.test/demo-1.0%2Bcu118.tar.gz"
    );
    assert_eq!(
        substitute_url_version("https://files.test/v{version}/demo.tar.gz", &epoch),
        "https://files.test/v1%212.0/demo.tar.gz"
    );
    assert_eq!(
        substitute_url_version(
            "https://files.test/demo-{version.major}.{version.minor}.tar.gz",
            &plain
        ),
        "https://files.test/demo-1.2.tar.gz"
    );
}

#[test]
fn test_source_request_marks_pypi_download_unverified_and_encodes_the_url() {
    // Arrange: a URL-template download has no published digest, and its
    // version goes into the URL.
    let settings = load(
        "source:\n  provider: pypi-download\n  download_url: https://files.test/demo-{version}.tar.gz\n  download_kind: tarball\n",
    );
    let version: Version = "1.0+cu118".parse().unwrap();

    // Act
    let request = SourceRequest::for_package(&settings, "cpu", &version).unwrap();

    // Assert
    assert_eq!(request.kind, SourceKind::Tarball);
    assert!(request.unverified_download);
    assert_eq!(
        request.download_url.as_deref(),
        Some("https://files.test/demo-1.0%2Bcu118.tar.gz")
    );
    assert!(request.download_host.is_none());
}

#[test]
fn test_not_available_names_the_package() {
    // Arrange
    let settings = load("source:\n  provider: not-available\n");
    let source = settings.source.unwrap();

    // Act
    let err = source.ensure_available("demo").unwrap_err();

    // Assert: the message is actionable and names the package.
    assert!(
        format!("{err}").contains("package demo is not available"),
        "got: {err}"
    );
    assert!(SourceResolver::default().ensure_available("demo").is_ok());
}

#[test]
fn test_legacy_resolver_dist_alone_customizes_the_default_provider() {
    // Arrange: a settings file that only overrides the index and cooldown.
    let settings = load(
        "resolver_dist:\n  sdist_server_url: https://mirror.test/simple/\n  min_release_age: 0\n",
    );

    // Act
    let source = effective_source(&settings, "cpu");

    // Assert: the default sdist provider keeps its behavior with the index and
    // cooldown overrides applied.
    assert_eq!(source.provider(), "pypi-sdist");
    assert_eq!(source.min_release_age(), Some(0));
    match source {
        SourceResolver::PypiSdist { index_url, .. } => {
            assert_eq!(index_url, "https://mirror.test/simple/");
        }
        other => panic!("expected pypi-sdist, got {other:?}"),
    }
}

#[test]
fn test_legacy_prebuilt_variant_maps_to_pypi_prebuilt() {
    // Arrange: habana's real shape, a prebuilt variant on an internal index.
    let settings = load(
        "variants:\n  gaudi-ubi9:\n    pre_built: true\n    wheel_server_url: https://wheels.test/simple/\n",
    );
    let version: Version = "1.24.1.482".parse().unwrap();

    // Act
    let source = effective_source(&settings, "gaudi-ubi9");
    let cpu = effective_source(&settings, "cpu");
    let request = SourceRequest::for_package(&settings, "gaudi-ubi9", &version).unwrap();

    // Assert: the prebuilt variant resolves against its wheel server, and an
    // unconfigured variant keeps the default source.
    assert_eq!(source.provider(), "pypi-prebuilt");
    assert_eq!(source.source_kind(), Some(SourceKind::PrebuiltWheel));
    match &source {
        SourceResolver::PypiPrebuilt { index_url, .. } => {
            assert_eq!(index_url, "https://wheels.test/simple/");
        }
        other => panic!("expected pypi-prebuilt, got {other:?}"),
    }
    assert_eq!(cpu.provider(), "pypi-sdist");
    assert_eq!(request.kind, SourceKind::PrebuiltWheel);
    assert_eq!(
        request.index_url.as_deref(),
        Some("https://wheels.test/simple/")
    );
}

#[test]
fn test_legacy_prebuilt_without_wheel_server_uses_the_default_index() {
    // Arrange: habana_media_loader's shape, prebuilt with no wheel server.
    let settings = load("variants:\n  gaudi-ubi9:\n    pre_built: true\n");

    // Act
    let source = effective_source(&settings, "gaudi-ubi9");

    // Assert
    assert_eq!(source.provider(), "pypi-prebuilt");
    match source {
        SourceResolver::PypiPrebuilt { index_url, .. } => {
            assert_eq!(index_url, DEFAULT_INDEX_URL);
        }
        other => panic!("expected pypi-prebuilt, got {other:?}"),
    }
}

#[test]
fn test_legacy_wheel_server_url_alone_implies_prebuilt() {
    // Arrange: a variant that names an index but leaves pre_built unset.
    let settings =
        load("variants:\n  cuda-ubi9:\n    wheel_server_url: https://wheels.test/simple/\n");

    // Act
    let source = effective_source(&settings, "cuda-ubi9");

    // Assert
    assert_eq!(source.provider(), "pypi-prebuilt");
    assert_eq!(source.source_kind(), Some(SourceKind::PrebuiltWheel));
}

#[test]
fn test_legacy_variant_env_parses() {
    // Arrange: flydsl's variant env shape.
    let settings = load(
        "variants:\n  rocm-ubi9:\n    env:\n      FLYDSL_RELEASE_TYPE: release\n      HIP_PLATFORM: amd\n",
    );

    // Act
    let env = &settings.variants["rocm-ubi9"].env;

    // Assert
    assert_eq!(env["FLYDSL_RELEASE_TYPE"], "release");
    assert_eq!(env["HIP_PLATFORM"], "amd");
}

#[test]
fn test_source_conflicts_with_package_legacy_settings() {
    // Arrange: an explicit `source:` next to each legacy package setting.
    let cases = [
        (
            "source:\n  provider: pypi-sdist\ndownload_source:\n  url: https://files.test/demo-{version}.tar.gz\n",
            "download_source",
        ),
        (
            "source:\n  provider: pypi-sdist\nresolver_dist:\n  include_wheels: true\n",
            "resolver_dist",
        ),
    ];

    // Act and assert
    for (yaml, field) in cases {
        let err = try_load(yaml).expect_err("'source' with a legacy setting must fail");
        let message = format!("{err:#}");
        assert!(
            message.contains("mutually exclusive") && message.contains(field),
            "error must name {field}, got: {message}"
        );
    }
}

#[test]
fn test_variant_source_conflicts_with_variant_legacy_settings() {
    // Arrange: a variant-level `source:` next to each variant legacy setting.
    let cases = [
        (
            "variants:\n  cuda:\n    source:\n      provider: pypi-sdist\n    pre_built: true\n",
            "pre_built",
        ),
        (
            "variants:\n  cuda:\n    source:\n      provider: pypi-sdist\n    wheel_server_url: https://wheels.test/simple/\n",
            "wheel_server_url",
        ),
    ];

    // Act and assert
    for (yaml, field) in cases {
        let err = try_load(yaml).expect_err("a variant 'source' with a legacy setting must fail");
        let message = format!("{err:#}");
        assert!(
            message.contains("mutually exclusive") && message.contains(field),
            "error must name {field}, got: {message}"
        );
    }
}

#[test]
fn test_source_conflicts_across_package_and_variant_levels() {
    // Arrange: a package `source:` next to a variant legacy setting, and the
    // reverse.
    let package_source =
        "source:\n  provider: pypi-sdist\nvariants:\n  cuda:\n    pre_built: true\n";
    let variant_source = "download_source:\n  url: https://files.test/demo-{version}.tar.gz\nvariants:\n  cuda:\n    source:\n      provider: pypi-prebuilt\n";

    // Act
    let package_err =
        try_load(package_source).expect_err("cross-level package source conflict must fail");
    let variant_err =
        try_load(variant_source).expect_err("cross-level variant source conflict must fail");

    // Assert
    let package_message = format!("{package_err:#}");
    assert!(
        package_message.contains("variants.cuda.pre_built"),
        "got: {package_message}"
    );
    let variant_message = format!("{variant_err:#}");
    assert!(
        variant_message.contains("variants.cuda.source")
            && variant_message.contains("download_source"),
        "got: {variant_message}"
    );
}

#[test]
fn test_unknown_legacy_field_rejected() {
    // Arrange: a typo inside download_source must not be ignored.
    let yaml = "download_source:\n  url_path: https://files.test/demo-{version}.tar.gz\n";

    // Act
    let err = try_load(yaml).expect_err("an unknown legacy field must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("url_path"),
        "error must name the unknown field, got: {err:#}"
    );
}

#[test]
fn test_source_request_validates_the_effective_legacy_source() {
    // Arrange: a programmatically built package setting bypasses load-time
    // validation, so the request must validate the mapped profile itself.
    let settings = PackageSettings {
        download_source: Some(DownloadSource {
            url: Some("https://files.test/demo.tar.gz".to_owned()),
            destination_filename: None,
        }),
        ..PackageSettings::default()
    };
    let version: Version = "1.0.0".parse().unwrap();

    // Act
    let err = SourceRequest::for_package(&settings, "cpu", &version)
        .expect_err("the effective legacy source must be validated");

    // Assert
    let message = format!("{err:#}");
    assert!(message.contains("placeholder"), "got: {message}");
}

#[test]
fn test_gitlab_project_url_requires_at_least_two_segments() {
    // Arrange: a single-segment GitLab path is not a project namespace.
    let yaml = "source:\n  provider: gitlab-tag-git\n  project_url: https://gitlab.test/repo\n";

    // Act
    let err = try_load(yaml).expect_err("a single-segment GitLab path must be rejected");

    // Assert
    assert!(format!("{err:#}").contains("at least two"), "got: {err:#}");
}

#[test]
fn test_github_api_url_is_validated() {
    // Arrange: a non-http scheme cannot be an API base.
    let yaml = "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n  api_url: ftp://api.test\n";

    // Act
    let err = try_load(yaml).expect_err("a non-http API base must be rejected");

    // Assert
    assert!(format!("{err:#}").contains("api_url"), "got: {err:#}");
}

#[test]
fn test_source_request_carries_the_git_project_url() {
    // Arrange
    let settings =
        load("source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n");
    let version: Version = "1.0.0".parse().unwrap();

    // Act
    let request = SourceRequest::for_package(&settings, "cpu", &version).unwrap();

    // Assert: prepare can check the plan URL against this configured value.
    assert_eq!(request.kind, SourceKind::GitCheckout);
    assert!(request.download_url.is_none());
    assert_eq!(
        request.git_project_url.as_deref(),
        Some("https://github.com/org/repo")
    );
}

#[test]
fn test_source_request_marks_tag_downloads_unverified_and_binds_the_host() {
    // Arrange: both download providers, with and without an API override.
    let github = load(
        "source:\n  provider: github-tag-download\n  project_url: https://github.com/org/repo\n  api_url: http://api.test\n",
    );
    let gitlab = load(
        "source:\n  provider: gitlab-tag-download\n  project_url: https://gitlab.test/group/repo\n",
    );
    let version: Version = "1.0.0".parse().unwrap();

    // Act
    let github_request = SourceRequest::for_package(&github, "cpu", &version).unwrap();
    let gitlab_request = SourceRequest::for_package(&gitlab, "cpu", &version).unwrap();

    // Assert: the flag comes from the profile and the host is the provider's.
    assert!(github_request.unverified_download);
    assert_eq!(github_request.download_host.as_deref(), Some("api.test"));
    assert_eq!(
        github_request.github_api_host.as_deref(),
        Some("api.test"),
        "a GitHub tag download must record the API host for the token"
    );
    assert!(gitlab_request.unverified_download);
    assert_eq!(gitlab_request.download_host.as_deref(), Some("gitlab.test"));
    assert!(
        gitlab_request.github_api_host.is_none(),
        "a GitLab tag download must never carry the GitHub token host"
    );
}

#[test]
fn test_source_request_does_not_mark_git_checkouts_unverified() {
    // Arrange
    let settings =
        load("source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n");
    let version: Version = "1.0.0".parse().unwrap();

    // Act
    let request = SourceRequest::for_package(&settings, "cpu", &version).unwrap();

    // Assert
    assert!(!request.unverified_download);
    assert!(request.download_host.is_none());
}

#[test]
fn test_gitlab_api_url_is_validated() {
    // Arrange: a non-http API base must be rejected for GitLab too.
    let yaml = "source:\n  provider: gitlab-tag-download\n  project_url: https://gitlab.test/group/repo\n  api_url: ftp://api.test\n";

    // Act
    let err = try_load(yaml).expect_err("a non-http GitLab API base must be rejected");

    // Assert
    assert!(format!("{err:#}").contains("api_url"), "got: {err:#}");
}
