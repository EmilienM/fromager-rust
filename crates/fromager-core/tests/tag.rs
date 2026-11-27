//! Tests for GitHub and GitLab tag listing, matcher semantics, and safe URLs.

mod support;

use fromager_core::index::UploadTime;
use fromager_core::source::SourceResolver;
use fromager_core::tag::{
    DEFAULT_GITHUB_API, Matcher, TagHost, TagLister, candidate_for_version, gitlab_archive_url,
    latest_candidate, percent_encode, validate_tag_name,
};
use support::MockResponse;

/// Parse a settings-relative source resolver for `source`.
fn resolver(source: &str) -> SourceResolver {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("demo.yaml"), source).unwrap();
    fromager_core::config::load_package_settings(dir.path(), "demo")
        .unwrap()
        .source
        .unwrap()
}

#[test]
fn test_github_endpoint_defaults_to_the_public_api() {
    // Arrange and act
    let host = TagHost::github("https://github.com/org/repo", None).unwrap();

    // Assert
    assert_eq!(
        host.first_page_url(),
        format!("{DEFAULT_GITHUB_API}/repos/org/repo/tags")
    );
}

#[test]
fn test_github_endpoint_uses_the_configured_api_base() {
    // Arrange and act: a trailing slash must not double up.
    let host = TagHost::github("https://github.com/org/repo", Some("http://api.test/")).unwrap();

    // Assert
    assert_eq!(host.first_page_url(), "http://api.test/repos/org/repo/tags");
}

#[test]
fn test_gitlab_endpoint_percent_encodes_the_project_path() {
    // Arrange and act
    let host = TagHost::gitlab("https://gitlab.test/group/sub/repo", None).unwrap();

    // Assert: the whole path, slashes included, is one encoded API segment.
    assert_eq!(
        host.first_page_url(),
        "https://gitlab.test/api/v4/projects/group%2Fsub%2Frepo/repository/tags"
    );
}

#[test]
fn test_gitlab_endpoint_uses_the_configured_api_base() {
    // Arrange and act: a reverse proxy or local mock can replace the host.
    let host = TagHost::gitlab("https://gitlab.test/group/repo", Some("http://api.test/")).unwrap();

    // Assert
    assert_eq!(
        host.first_page_url(),
        "http://api.test/api/v4/projects/group%2Frepo/repository/tags"
    );
}

#[test]
fn test_gitlab_host_requires_at_least_two_path_segments() {
    // Act
    let err = TagHost::gitlab("https://gitlab.test/repo", None).unwrap_err();

    // Assert
    assert!(format!("{err:#}").contains("at least two"), "got: {err:#}");
}

#[test]
fn test_upload_time_support_follows_the_host() {
    // Arrange
    let github = TagHost::github("https://github.com/org/repo", None).unwrap();
    let gitlab = TagHost::gitlab("https://gitlab.test/group/repo", None).unwrap();

    // Act and assert: only GitLab tag entries carry a timestamp.
    assert!(!github.supports_upload_time());
    assert!(gitlab.supports_upload_time());
}

#[test]
fn test_lister_is_built_from_each_git_profile() {
    // Arrange
    let git = resolver(
        "source:\n  provider: github-tag-git\n  project_url: https://github.com/org/repo\n",
    );
    let download = resolver(
        "source:\n  provider: gitlab-tag-download\n  project_url: https://gitlab.test/group/repo\n",
    );
    let pypi = resolver("source:\n  provider: pypi-sdist\n");

    // Act and assert: only the git profiles build a lister.
    assert!(TagLister::for_resolver(&git).unwrap().is_some());
    assert!(TagLister::for_resolver(&download).unwrap().is_some());
    assert!(TagLister::for_resolver(&pypi).unwrap().is_none());
}

#[test]
fn test_matcher_anchors_at_the_start_like_re_match() {
    // Arrange
    let matcher = Matcher::new(r"^(v?\d.*)$").unwrap();

    // Act and assert: a prefix before the version does not match, because
    // Python's `re.match` anchors at the start of the string.
    assert_eq!(
        matcher
            .match_version("v1.2.3")
            .map(|version| version.to_string()),
        Some("1.2.3".to_owned())
    );
    assert_eq!(matcher.match_version("release-1.2.3"), None);
}

#[test]
fn test_matcher_skips_tags_whose_group_is_not_pep440() {
    // Arrange: the default pattern captures a leading `v`, which PEP 440
    // accepts; a non-version group is skipped instead of failing.
    let matcher = Matcher::new(r"^(v?\d.*)$").unwrap();

    // Act and assert
    assert!(matcher.match_version("v1.0.0").is_some());
    assert_eq!(matcher.match_version("v-next"), None);
}

#[test]
fn test_matcher_requires_exactly_one_capture_group_at_compile() {
    // Act
    let none = Matcher::new(r"^v\d.*$").unwrap_err();
    let two = Matcher::new(r"^(v)(\d.*)$").unwrap_err();

    // Assert
    assert!(
        format!("{none:#}").contains("capture group"),
        "got: {none:#}"
    );
    assert!(format!("{two:#}").contains("capture group"), "got: {two:#}");
}

#[test]
fn test_matcher_surfaces_a_syntax_error_at_use() {
    // Act: Task 1 only counted groups; compilation happens here.
    let err = Matcher::new(r"^(unclosed$").unwrap_err();

    // Assert
    assert!(
        format!("{err:#}").to_lowercase().contains("regex"),
        "got: {err:#}"
    );
}

#[tokio::test]
async fn test_github_listing_follows_link_pagination() {
    // Arrange: the first page links to a second page.
    let server = support::serve(|base| {
        vec![
            MockResponse::json(
                r#"[{"name":"v1.0.0","commit":{"sha":"aaa"},"tarball_url":"https://api.test/tarball/v1.0.0"}]"#,
            )
            .with_header(
                "Link",
                format!("<{base}/repos/org/repo/tags?page=2>; rel=\"next\""),
            ),
            MockResponse::json(r#"[{"name":"v1.1.0","commit":{"sha":"bbb"}}]"#),
        ]
    })
    .await;
    let host = TagHost::github("https://github.com/org/repo", Some(&server.url)).unwrap();
    let lister = TagLister::new(host, r"^(v?\d.*)$").unwrap();

    // Act
    let candidates = lister.candidates().await.unwrap();

    // Assert
    let rows: Vec<(&str, &str)> = candidates
        .iter()
        .map(|candidate| (candidate.tag.as_str(), candidate.commit.as_str()))
        .collect();
    assert_eq!(rows, vec![("v1.0.0", "aaa"), ("v1.1.0", "bbb")]);
    assert_eq!(
        candidates[0].tarball_url.as_deref(),
        Some("https://api.test/tarball/v1.0.0")
    );
    assert_eq!(server.requests.lock().unwrap().len(), 2);
    assert!(server.requests.lock().unwrap()[1].contains("page=2"));
}

#[tokio::test]
async fn test_github_listing_skips_non_matching_tags() {
    // Arrange: one version tag and one unrelated tag.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"docs","commit":{"sha":"aaa"}},{"name":"v2.0.0","commit":{"sha":"bbb"}}]"#,
        )]
    })
    .await;
    let host = TagHost::github("https://github.com/org/repo", Some(&server.url)).unwrap();
    let lister = TagLister::new(host, r"^(v?\d.*)$").unwrap();

    // Act
    let candidates = lister.candidates().await.unwrap();

    // Assert
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].version.to_string(), "2.0.0");
}

#[tokio::test]
async fn test_github_listing_skips_an_entry_without_a_commit_sha() {
    // Arrange: a malformed entry must not fail the whole page.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.0.0"},{"name":"v2.0.0","commit":{}},{"name":"v3.0.0","commit":{"sha":"ccc"}}]"#,
        )]
    })
    .await;
    let host = TagHost::github("https://github.com/org/repo", Some(&server.url)).unwrap();
    let lister = TagLister::new(host, r"^(v?\d.*)$").unwrap();

    // Act
    let candidates = lister.candidates().await.unwrap();

    // Assert
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].tag, "v3.0.0");
}

#[tokio::test]
async fn test_gitlab_listing_prefers_the_tag_created_at() {
    // Arrange: the tag is newer than the old commit it points at.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.2.3","created_at":"2024-06-01T00:00:00.000Z","target":"abc","commit":{"id":"abc","created_at":"2020-01-02T03:04:05.000Z"}}]"#,
        )]
    })
    .await;
    // The mock server stands in for the GitLab host the project URL names.
    let host = TagHost::Gitlab {
        server: server.url.clone(),
        project_path: "group/repo".to_owned(),
    };
    let lister = TagLister::new(host, r"^(v?\d.*)$").unwrap();

    // Act
    let candidates = lister.candidates().await.unwrap();

    // Assert: the tag's own timestamp wins over the commit's.
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].commit, "abc");
    assert_eq!(
        candidates[0].upload_time,
        UploadTime::parse("2024-06-01T00:00:00Z")
    );
}

#[tokio::test]
async fn test_gitlab_listing_falls_back_to_the_commit_created_at() {
    // Arrange: an older GitLab omits the tag-level `created_at`.
    let server = support::serve(|_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.2.3","target":"abc","commit":{"id":"abc","created_at":"2020-01-02T03:04:05.000Z"}}]"#,
        )]
    })
    .await;
    let host = TagHost::Gitlab {
        server: server.url.clone(),
        project_path: "group/repo".to_owned(),
    };
    let lister = TagLister::new(host, r"^(v?\d.*)$").unwrap();

    // Act
    let candidates = lister.candidates().await.unwrap();

    // Assert
    assert_eq!(
        candidates[0].upload_time,
        UploadTime::parse("2020-01-02T03:04:05Z")
    );
}

#[tokio::test]
async fn test_gitlab_listing_follows_link_pagination() {
    // Arrange
    let server = support::serve(|base| {
        vec![
            MockResponse::json(r#"[{"name":"v1.0.0","target":"aaa","commit":{"id":"aaa"}}]"#)
                .with_header(
                    "Link",
                    format!(
                        "<{base}/api/v4/projects/group%2Frepo/repository/tags?page=2>; rel=\"next\""
                    ),
                ),
            MockResponse::json(r#"[{"name":"v1.1.0","target":"bbb","commit":{"id":"bbb"}}]"#),
        ]
    })
    .await;
    let host = TagHost::Gitlab {
        server: server.url.clone(),
        project_path: "group/repo".to_owned(),
    };
    let lister = TagLister::new(host, r"^(v?\d.*)$").unwrap();

    // Act
    let candidates = lister.candidates().await.unwrap();

    // Assert
    let tags: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate.tag.as_str())
        .collect();
    assert_eq!(tags, vec!["v1.0.0", "v1.1.0"]);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[test]
fn test_highest_matching_candidate_is_the_latest_version() {
    // Arrange
    let candidates = vec![
        candidate("v1.0.0", "1.0.0"),
        candidate("v2.0.0", "2.0.0"),
        candidate("v1.5.0", "1.5.0"),
    ];

    // Act
    let latest = latest_candidate(&candidates).unwrap();

    // Assert
    assert_eq!(latest.tag, "v2.0.0");
}

#[test]
fn test_candidate_for_version_matches_pep440_equality() {
    // Arrange: PEP 440 treats `1.0` and `1.0.0` as equal.
    let candidates = vec![candidate("v1.0.0", "1.0.0")];

    // Act and assert
    assert_eq!(
        candidate_for_version(&candidates, &"1.0".parse().unwrap())
            .unwrap()
            .tag,
        "v1.0.0"
    );
    assert!(candidate_for_version(&candidates, &"2.0".parse().unwrap()).is_none());
}

#[test]
fn test_gitlab_archive_url_percent_encodes_tag_and_file_name() {
    // Act
    let url = gitlab_archive_url("https://gitlab.test/group/sub/repo", "v1.0+meta").unwrap();

    // Assert
    assert_eq!(
        url,
        "https://gitlab.test/group/sub/repo/-/archive/v1.0%2Bmeta/repo-v1.0%2Bmeta.tar.gz"
    );
}

#[test]
fn test_gitlab_archive_url_encodes_a_slash_in_the_tag() {
    // Act
    let url = gitlab_archive_url("https://gitlab.test/group/repo", "release/1.0").unwrap();

    // Assert: the slash must not split the archive path.
    assert_eq!(
        url,
        "https://gitlab.test/group/repo/-/archive/release%2F1.0/repo-release%2F1.0.tar.gz"
    );
}

#[test]
fn test_percent_encode_leaves_unreserved_characters() {
    // Act and assert
    assert_eq!(percent_encode("aZ0-._~"), "aZ0-._~");
    assert_eq!(percent_encode("a b/c"), "a%20b%2Fc");
}

#[test]
fn test_tag_names_with_injection_characters_are_rejected() {
    // Arrange: tags that would break argv safety or a URL.
    let unsafe_tags = [
        "v1.0; rm -rf /",
        "v1.0\nsecond",
        "-force",
        "v1@2",
        "v1#2",
        "v1?2",
        "v1%2F",
        "release\\1",
        "release..1",
    ];

    // Act and assert
    for tag in unsafe_tags {
        assert!(
            validate_tag_name(tag).is_err(),
            "tag `{tag}` must be rejected"
        );
    }
    for tag in ["v1.0.0", "v1.0-rc1", "release/1.0", "v1.0+meta"] {
        validate_tag_name(tag).unwrap_or_else(|err| panic!("tag `{tag}` must pass: {err:#}"));
    }
}

#[test]
fn test_source_resolver_reports_upload_time_support() {
    // Arrange
    let github = resolver(
        "source:\n  provider: github-tag-download\n  project_url: https://github.com/org/repo\n",
    );
    let gitlab = resolver(
        "source:\n  provider: gitlab-tag-git\n  project_url: https://gitlab.test/group/repo\n",
    );

    // Act and assert
    assert!(!github.supports_upload_time());
    assert!(gitlab.supports_upload_time());
}

/// Whether the raw request head carries a header, optionally with `value`.
fn has_header(raw: &str, name: &str, value: Option<&str>) -> bool {
    raw.lines().any(|line| {
        let Some((key, rest)) = line.split_once(':') else {
            return false;
        };
        key.eq_ignore_ascii_case(name) && value.is_none_or(|expected| rest.trim() == expected)
    })
}

#[tokio::test]
async fn test_github_requests_carry_the_required_headers_but_no_token_over_http() {
    // Arrange: a GitHub API mock (plain http, as every local mock is) and a
    // lister with an explicit token.
    let server = support::serve(|_| vec![MockResponse::json("[]")]).await;
    let host = TagHost::github("https://github.com/org/repo", Some(&server.url)).unwrap();
    let lister = TagLister::with_token(host, r"^(v?\d.*)$", Some("gh-secret".to_owned())).unwrap();

    // Act
    lister.candidates().await.unwrap();

    // Assert: the API request carries GitHub's API version and a User-Agent
    // (neither is a secret), but never the token over plain http — the token
    // is https-only. The positive bearer case over https is covered by the
    // `token_applies` predicate test and the `attach_auth` unit test, which
    // build requests without a live server.
    let raw = server.raw_requests.lock().unwrap().clone();
    assert_eq!(raw.len(), 1);
    assert!(
        !has_header(&raw[0], "authorization", None),
        "the token must never ride a plain http request, got:\n{}",
        raw[0]
    );
    assert!(
        has_header(&raw[0], "x-github-api-version", Some("2022-11-28")),
        "the GitHub API version header is required, got:\n{}",
        raw[0]
    );
    assert!(
        has_header(&raw[0], "user-agent", None),
        "GitHub requires a User-Agent, got:\n{}",
        raw[0]
    );
}

#[tokio::test]
async fn test_github_requests_send_no_token_when_unset() {
    // Arrange: a lister without a token.
    let server = support::serve(|_| vec![MockResponse::json("[]")]).await;
    let host = TagHost::github("https://github.com/org/repo", Some(&server.url)).unwrap();
    let lister = TagLister::with_token(host, r"^(v?\d.*)$", None).unwrap();

    // Act
    lister.candidates().await.unwrap();

    // Assert: an unset token must never produce an Authorization header.
    let raw = server.raw_requests.lock().unwrap().clone();
    assert_eq!(raw.len(), 1);
    assert!(
        !has_header(&raw[0], "authorization", None),
        "an unset token must send no Authorization header, got:\n{}",
        raw[0]
    );
}

#[tokio::test]
async fn test_gitlab_requests_never_carry_the_github_token() {
    // Arrange: a GitLab host and a lister holding a GitHub token.
    let server = support::serve(|_| vec![MockResponse::json("[]")]).await;
    let host = TagHost::Gitlab {
        server: server.url.clone(),
        project_path: "group/repo".to_owned(),
    };
    let lister = TagLister::with_token(host, r"^(v?\d.*)$", Some("gh-secret".to_owned())).unwrap();

    // Act
    lister.candidates().await.unwrap();

    // Assert: the GitHub token must never reach a GitLab request.
    let raw = server.raw_requests.lock().unwrap().clone();
    assert_eq!(raw.len(), 1);
    assert!(
        !has_header(&raw[0], "authorization", None),
        "a GitLab request must not carry the GitHub token, got:\n{}",
        raw[0]
    );
    assert!(
        !has_header(&raw[0], "x-github-api-version", None),
        "a GitLab request must not carry GitHub headers, got:\n{}",
        raw[0]
    );
}

#[tokio::test]
async fn test_github_token_is_not_resent_to_a_redirect_target() {
    // Arrange: the API host redirects to a different local host. Both are
    // plain http, so the https-only token rule already keeps the token off
    // both requests; the redirect must still be followed.
    let target = support::serve_on("127.0.0.2:0", |_| {
        vec![MockResponse::json(
            r#"[{"name":"v1.0.0","commit":{"sha":"aaa"}}]"#,
        )]
    })
    .await;
    let redirect = support::serve({
        let target = target.url.clone();
        move |_| {
            vec![
                MockResponse::json("")
                    .status(302)
                    .with_header("Location", format!("{target}/repos/org/repo/tags")),
            ]
        }
    })
    .await;
    let host = TagHost::github("https://github.com/org/repo", Some(&redirect.url)).unwrap();
    let lister = TagLister::with_token(host, r"^(v?\d.*)$", Some("gh-secret".to_owned())).unwrap();

    // Act: the listing must still succeed through the redirect.
    let candidates = lister.candidates().await.unwrap();

    // Assert: neither the API host nor the redirect target sees the token.
    assert_eq!(candidates.len(), 1);
    let first = redirect.raw_requests.lock().unwrap().clone();
    let second = target.raw_requests.lock().unwrap().clone();
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert!(
        !has_header(&first[0], "authorization", None),
        "the token must never ride a plain http request, got:\n{}",
        first[0]
    );
    assert!(
        !has_header(&second[0], "authorization", None),
        "a redirect target on another host must never receive the token, got:\n{}",
        second[0]
    );
}

/// A candidate at `tag` with version `version`.
fn candidate(tag: &str, version: &str) -> fromager_core::tag::TagCandidate {
    fromager_core::tag::TagCandidate {
        version: version.parse().unwrap(),
        tag: tag.to_owned(),
        commit: "0".repeat(40),
        upload_time: None,
        tarball_url: None,
    }
}
