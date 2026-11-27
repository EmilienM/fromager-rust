//! Tests for the release-age cooldown policy: precedence, the `==`-pin
//! exemption, fail-closed timestamps, provider filters, and list statuses.

use std::fs;

use fromager_core::config::{PackageSettings, load_package_settings};
use fromager_core::cooldown::{
    BlockKind, CandidateAge, Cooldown, CooldownContext, CooldownWarnings, ProviderKind, Verdict,
    ages, check_cooldown, effective_cooldown, has_equality_pin, index_supports_upload_time,
    is_localhost_index, package_cooldown, status, tag_ages, verdict,
};
use fromager_core::index::{IndexFile, UploadTime};
use fromager_core::tag::TagCandidate;
use pep440_rs::Version;
use pep508_rs::{Requirement, VerbatimUrl};

/// The fixed run-start instant every test cooldown uses.
const BOOTSTRAP: &str = "2026-03-26T00:00:00Z";
/// Seven days before [`BOOTSTRAP`], the cutoff a 7-day cooldown produces.
const CUTOFF: &str = "2026-03-19T00:00:00Z";

fn time(text: &str) -> UploadTime {
    UploadTime::parse(text).unwrap()
}

fn bootstrap() -> UploadTime {
    time(BOOTSTRAP)
}

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn requirement(spec: &str) -> Requirement<VerbatimUrl> {
    spec.parse().unwrap()
}

/// A seven-day cooldown fixed at [`BOOTSTRAP`].
fn cooldown() -> Cooldown {
    Cooldown::new(7, bootstrap()).expect("seven days enables the cooldown")
}

/// Load package `demo` from a temporary settings directory holding `yaml`.
fn package(yaml: &str) -> PackageSettings {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("demo.yaml"), yaml).unwrap();
    load_package_settings(dir.path(), "demo").unwrap()
}

fn candidate(version_text: &str, upload_time: Option<&str>) -> CandidateAge {
    CandidateAge {
        version: version(version_text),
        upload_time: upload_time.map(time),
    }
}

#[test]
fn test_equality_pin_requires_one_exact_operator() {
    // Arrange / Act / Assert: only a single exact `==` is an equality pin.
    // `==1.*` parses as a star operator and a compound specifier has two
    // components, so neither counts.
    assert!(has_equality_pin(&requirement("demo==1.0.0")));
    assert!(!has_equality_pin(&requirement("demo==1.*")));
    assert!(!has_equality_pin(&requirement("demo==1.0,>=1.0")));
    assert!(!has_equality_pin(&requirement("demo>=1.0")));
    assert!(!has_equality_pin(&requirement("demo")));
}

#[test]
fn test_top_level_equality_pin_bypasses_every_rung() {
    // Arrange: a per-package override and a global value are both active.
    let settings = package("source:\n  provider: pypi-sdist\n  min_release_age: 5\n");

    // Act: the user's top-level `==` pin wins over both.
    let result = effective_cooldown(
        &requirement("demo==1.0.0"),
        true,
        7,
        bootstrap(),
        &settings,
        "cpu",
    );

    // Assert
    assert_eq!(result, None);
}

#[test]
fn test_transitive_equality_pin_is_not_exempt() {
    // Arrange: the same `==` requirement, but as a transitive dependency.
    let settings = package("source:\n  provider: pypi-sdist\n  min_release_age: 5\n");

    // Act
    let result = effective_cooldown(
        &requirement("demo==1.0.0"),
        false,
        7,
        bootstrap(),
        &settings,
        "cpu",
    );

    // Assert: a transitive `==` cannot bypass the cooldown.
    let cooldown = result.expect("a transitive pin keeps the cooldown");
    assert_eq!(cooldown.min_age_days(), 5);
}

#[test]
fn test_non_exact_top_level_requirement_is_not_exempt() {
    // Arrange
    let settings = package("");

    // Act / Assert: a bare name and a compound specifier both keep the global
    // cooldown even at the top level.
    for spec in ["demo", "demo>=1.0", "demo==1.*"] {
        let cooldown =
            effective_cooldown(&requirement(spec), true, 7, bootstrap(), &settings, "cpu")
                .unwrap_or_else(|| panic!("`{spec}` must not be exempt"));
        assert_eq!(cooldown.min_age_days(), 7, "spec {spec}");
    }
}

#[test]
fn test_per_package_source_override_beats_the_global_value() {
    // Arrange
    let settings = package("source:\n  provider: pypi-sdist\n  min_release_age: 3\n");

    // Act
    let cooldown = package_cooldown(&settings, "cpu", 7, bootstrap()).unwrap();

    // Assert
    assert_eq!(cooldown.min_age_days(), 3);
    assert_eq!(cooldown.bootstrap_time(), bootstrap());
}

#[test]
fn test_legacy_resolver_dist_override_beats_the_global_value() {
    // Arrange: the per-package legacy rung maps onto the effective source.
    let settings = package("resolver_dist:\n  min_release_age: 4\n");

    // Act
    let cooldown = package_cooldown(&settings, "cpu", 7, bootstrap()).unwrap();

    // Assert
    assert_eq!(cooldown.min_age_days(), 4);
}

#[test]
fn test_missing_per_package_value_inherits_the_global_value() {
    // Arrange: an explicit source without an override.
    let settings = package("source:\n  provider: pypi-sdist\n");

    // Act
    let cooldown = package_cooldown(&settings, "cpu", 7, bootstrap()).unwrap();

    // Assert
    assert_eq!(cooldown.min_age_days(), 7);
}

#[test]
fn test_zero_per_package_value_disables_the_cooldown() {
    // Arrange
    let settings = package("source:\n  provider: pypi-sdist\n  min_release_age: 0\n");

    // Act / Assert
    assert_eq!(package_cooldown(&settings, "cpu", 7, bootstrap()), None);
    assert_eq!(
        effective_cooldown(&requirement("demo"), true, 7, bootstrap(), &settings, "cpu"),
        None
    );
}

#[test]
fn test_zero_global_value_disables_the_cooldown() {
    // Arrange
    let settings = package("");

    // Act / Assert: without a per-package override the global zero wins.
    assert_eq!(package_cooldown(&settings, "cpu", 0, bootstrap()), None);
}

#[test]
fn test_positive_override_works_without_a_global_value() {
    // Arrange
    let settings = package("source:\n  provider: pypi-sdist\n  min_release_age: 5\n");

    // Act
    let cooldown = package_cooldown(&settings, "cpu", 0, bootstrap()).unwrap();

    // Assert
    assert_eq!(cooldown.min_age_days(), 5);
}

#[test]
fn test_candidate_is_blocked_strictly_after_the_cutoff() {
    // Arrange
    let cooldown = cooldown();

    // Act / Assert: exactly at the cutoff is still allowed; one second newer
    // is blocked.
    assert_eq!(cooldown.cutoff(), time(CUTOFF));
    assert!(!cooldown.blocks(time(CUTOFF)));
    assert!(cooldown.blocks(time("2026-03-19T00:00:01Z")));
    assert!(!cooldown.blocks(time("2026-03-01T00:00:00Z")));
    assert_eq!(cooldown.age_days(time("2026-03-24T00:00:00Z")), 2);
}

#[test]
fn test_missing_timestamp_fails_closed_on_a_capable_provider() {
    // Act
    let result = verdict(Some(cooldown()), None, true, false);

    // Assert
    assert_eq!(result, Verdict::Blocked(BlockKind::MissingTimestamp));
}

#[test]
fn test_missing_timestamp_is_skipped_on_an_incapable_provider() {
    // Act
    let result = verdict(Some(cooldown()), None, false, false);

    // Assert
    assert_eq!(result, Verdict::Skipped);
}

#[test]
fn test_localhost_exempts_a_missing_timestamp() {
    // Act: a localhost index never reports timestamps and is trusted.
    let result = verdict(Some(cooldown()), None, false, true);

    // Assert
    assert_eq!(result, Verdict::Allowed);
}

#[test]
fn test_no_cooldown_allows_any_timestamp() {
    // Act / Assert
    assert_eq!(verdict(None, None, true, false), Verdict::Allowed);
    assert_eq!(
        verdict(None, Some(time("2026-03-25T00:00:00Z")), true, false),
        Verdict::Allowed
    );
}

#[test]
fn test_too_new_candidate_reports_its_age() {
    // Act
    let result = verdict(
        Some(cooldown()),
        Some(time("2026-03-24T00:00:00Z")),
        true,
        false,
    );

    // Assert
    assert_eq!(result, Verdict::Blocked(BlockKind::TooNew { age_days: 2 }));
}

#[test]
fn test_cooldown_statuses_match_fromager() {
    // Arrange
    let old = Some(time("2026-03-01T00:00:00Z"));
    let recent = Some(time("2026-03-24T00:00:00Z"));

    // Act / Assert
    assert_eq!(status(old, None, true), "");
    assert_eq!(status(None, Some(cooldown()), false), "skipped");
    assert_eq!(status(None, Some(cooldown()), true), "blocked");
    assert_eq!(status(recent, Some(cooldown()), true), "blocked");
    assert_eq!(status(old, Some(cooldown()), true), "available");
}

#[test]
fn test_index_timestamp_support_only_covers_the_pypi_org_host() {
    // Act / Assert
    assert!(index_supports_upload_time("https://pypi.org/simple/"));
    assert!(index_supports_upload_time("https://pypi.org:443/simple/"));
    assert!(!index_supports_upload_time("https://mirror.test/simple/"));
    assert!(!index_supports_upload_time("http://127.0.0.1:8080/simple/"));
    assert!(!index_supports_upload_time("http://localhost/simple/"));
}

#[test]
fn test_localhost_indexes_are_recognized() {
    // Act / Assert
    for url in [
        "http://localhost/simple/",
        "http://localhost:9000/simple/",
        "http://127.0.0.1/simple/",
        "http://127.0.0.1:9000/simple/",
        "http://[::1]/simple/",
        "http://[::1]:9000/simple/",
    ] {
        assert!(is_localhost_index(url), "url {url}");
    }
    assert!(!is_localhost_index("https://pypi.org/simple/"));
    assert!(!is_localhost_index("http://127.0.0.2/simple/"));
}

#[test]
fn test_warn_once_per_package_name() {
    // Arrange
    let mut warnings = CooldownWarnings::default();

    // Act / Assert: only the first observation of a package warns.
    assert!(warnings.first("demo"));
    assert!(!warnings.first("demo"));
    assert!(warnings.first("other"));
}

#[test]
fn test_index_candidates_take_the_latest_file_time_per_version() {
    // Arrange: one version with an early sdist and a later wheel.
    let files = vec![
        IndexFile {
            filename: "demo-1.0.0.tar.gz".to_owned(),
            version: version("1.0.0"),
            upload_time: Some(time("2026-03-01T00:00:00Z")),
        },
        IndexFile {
            filename: "demo-1.0.0-py3-none-any.whl".to_owned(),
            version: version("1.0.0"),
            upload_time: Some(time("2026-03-02T00:00:00Z")),
        },
        IndexFile {
            filename: "demo-2.0.0.tar.gz".to_owned(),
            version: version("2.0.0"),
            upload_time: None,
        },
    ];

    // Act
    let ages = ages(&files);

    // Assert
    assert_eq!(
        ages,
        vec![
            candidate("1.0.0", Some("2026-03-02T00:00:00Z")),
            candidate("2.0.0", None),
        ]
    );
}

#[test]
fn test_blocked_candidates_are_reported_and_the_target_is_rejected() {
    // Arrange: two candidates inside the cooldown and one outside.
    let candidates = vec![
        candidate("3.0.0", Some("2026-03-25T00:00:00Z")),
        candidate("2.0.0", Some("2026-03-24T00:00:00Z")),
        candidate("1.0.0", Some("2026-03-01T00:00:00Z")),
    ];
    let context = CooldownContext {
        requirement: "demo==2.0.0",
        package: "demo",
        provider: "https://pypi.org/simple/",
        provider_kind: ProviderKind::Index,
        supports_upload_time: true,
        localhost: false,
    };
    let mut warnings = CooldownWarnings::default();

    // Act
    let err = check_cooldown(
        &context,
        &candidates,
        &version("2.0.0"),
        Some(cooldown()),
        &mut warnings,
    )
    .unwrap_err();

    // Assert: the actionable message names the cooldown and the oldest age.
    let message = format!("{err:#}");
    assert!(
        message.contains(
            "found 2 candidate(s) for demo==2.0.0 but all were published within the last 7 days"
        ),
        "got: {message}"
    );
    assert!(message.contains("oldest is 1 day(s) old"), "got: {message}");
}

#[test]
fn test_old_enough_target_passes_the_cooldown() {
    // Arrange
    let candidates = vec![
        candidate("2.0.0", Some("2026-03-01T00:00:00Z")),
        candidate("3.0.0", Some("2026-03-25T00:00:00Z")),
    ];
    let context = CooldownContext {
        requirement: "demo==2.0.0",
        package: "demo",
        provider: "https://pypi.org/simple/",
        provider_kind: ProviderKind::Index,
        supports_upload_time: true,
        localhost: false,
    };

    // Act / Assert: a blocked sibling does not block the target version.
    check_cooldown(
        &context,
        &candidates,
        &version("2.0.0"),
        Some(cooldown()),
        &mut CooldownWarnings::default(),
    )
    .expect("an old enough target passes");
}

#[test]
fn test_missing_timestamps_produce_the_no_timestamp_error() {
    // Arrange: a timestamp-capable provider with no timestamps at all.
    let candidates = vec![candidate("1.0.0", None), candidate("2.0.0", None)];
    let context = CooldownContext {
        requirement: "demo==1.0.0",
        package: "demo",
        provider: "https://pypi.org/simple/",
        provider_kind: ProviderKind::Index,
        supports_upload_time: true,
        localhost: false,
    };

    // Act
    let err = check_cooldown(
        &context,
        &candidates,
        &version("1.0.0"),
        Some(cooldown()),
        &mut CooldownWarnings::default(),
    )
    .unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("found 2 candidate(s) for demo==1.0.0")
            && message.contains("none have upload timestamp metadata"),
        "got: {message}"
    );
    assert!(
        message.contains("7-day release-age cooldown"),
        "got: {message}"
    );
}

#[test]
fn test_incapable_provider_skips_the_check() {
    // Arrange: a provider that never reports timestamps, such as GitHub tags.
    let candidates = vec![candidate("1.0.0", None)];
    let context = CooldownContext {
        requirement: "demo==1.0.0",
        package: "demo",
        provider: "https://api.github.com/repos/org/repo/tags",
        provider_kind: ProviderKind::Tag,
        supports_upload_time: false,
        localhost: false,
    };
    let mut warnings = CooldownWarnings::default();

    // Act / Assert: the check is skipped and the target is allowed.
    check_cooldown(
        &context,
        &candidates,
        &version("1.0.0"),
        Some(cooldown()),
        &mut warnings,
    )
    .expect("an incapable provider skips the check");
    assert!(!warnings.first("demo"), "the warning was already recorded");
}

#[test]
fn test_localhost_provider_skips_the_check_without_a_warning() {
    // Arrange
    let candidates = vec![candidate("1.0.0", None)];
    let context = CooldownContext {
        requirement: "demo==1.0.0",
        package: "demo",
        provider: "http://127.0.0.1:8080/simple/",
        provider_kind: ProviderKind::Index,
        supports_upload_time: false,
        localhost: true,
    };
    let mut warnings = CooldownWarnings::default();

    // Act / Assert
    check_cooldown(
        &context,
        &candidates,
        &version("1.0.0"),
        Some(cooldown()),
        &mut warnings,
    )
    .expect("a localhost provider is exempt");
    assert!(
        warnings.first("demo"),
        "no warning may have been recorded for a localhost provider"
    );
}

#[test]
fn test_tag_candidates_carry_their_provider_timestamps() {
    // Arrange
    let candidates = vec![TagCandidate {
        version: version("1.0.0"),
        tag: "v1.0.0".to_owned(),
        commit: "abc".to_owned(),
        upload_time: Some(time("2026-03-01T00:00:00Z")),
        tarball_url: None,
    }];

    // Act
    let ages = tag_ages(&candidates);

    // Assert
    assert_eq!(ages, vec![candidate("1.0.0", Some("2026-03-01T00:00:00Z"))]);
}

#[test]
fn test_git_tag_target_is_blocked_when_too_new() {
    // Arrange
    let candidates = vec![
        candidate("2.0.0", Some("2026-03-25T00:00:00Z")),
        candidate("1.0.0", Some("2026-03-01T00:00:00Z")),
    ];
    let context = CooldownContext {
        requirement: "demo==2.0.0",
        package: "demo",
        provider: "https://gitlab.test/group/repo",
        provider_kind: ProviderKind::Tag,
        supports_upload_time: true,
        localhost: false,
    };

    // Act
    let err = check_cooldown(
        &context,
        &candidates,
        &version("2.0.0"),
        Some(cooldown()),
        &mut CooldownWarnings::default(),
    )
    .unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("found 1 candidate(s) for demo==2.0.0"),
        "got: {message}"
    );
}
