//! Tests for the git CLI checkout used by the `*-tag-git` providers.

mod support;

use std::fs;

use fromager_core::git::{parse_git_url, stage_checkout};
use fromager_core::plan::PlanPackage;
use fromager_core::prepare::stage_source;
use fromager_core::provenance::hash_tree;
use fromager_core::source::{SourceKind, SourceRequest};

#[test]
fn test_parse_git_url_splits_at_the_last_at_sign() {
    // Act
    let (project_url, tag) = parse_git_url("git+https://github.com/org/repo@release/1.0").unwrap();

    // Assert
    assert_eq!(project_url, "https://github.com/org/repo");
    assert_eq!(tag, "release/1.0");
}

#[test]
fn test_parse_git_url_rejects_missing_tag_and_unsafe_tags() {
    // Act
    let no_tag = parse_git_url("git+https://github.com/org/repo").unwrap_err();
    let unsafe_tag = parse_git_url("git+https://github.com/org/repo@v1;rm -rf /").unwrap_err();

    // Assert
    assert!(format!("{no_tag:#}").contains("tag"), "got: {no_tag:#}");
    assert!(
        format!("{unsafe_tag:#}").contains("tag"),
        "got: {unsafe_tag:#}"
    );
}

#[tokio::test]
async fn test_stage_checkout_clones_and_checks_out_a_tag() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let bare = support::seeded_repo(dir.path(), &[("v1.0.0", "one\n")]);
    let destination = dir.path().join("checkout");

    // Act
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();

    // Assert
    assert_eq!(
        fs::read_to_string(destination.join("README.md")).unwrap(),
        "one\n"
    );
    assert!(destination.join(".git").is_dir());
}

#[tokio::test]
async fn test_stage_checkout_initializes_submodules() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let bare = support::seeded_repo_with_submodule(dir.path(), "v1.0.0");
    let destination = dir.path().join("checkout");

    // Act
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();

    // Assert: the always-on submodule update populated the nested checkout.
    assert_eq!(
        fs::read_to_string(destination.join("vendor/sub/sub.txt")).unwrap(),
        "submodule\n"
    );

    // A second call must reuse the checkout, submodule state included: the
    // origin is gone, so only reuse can succeed.
    fs::rename(&bare, dir.path().join("repo-gone.git")).unwrap();
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(destination.join("vendor/sub/sub.txt")).unwrap(),
        "submodule\n"
    );
}

#[tokio::test]
async fn test_stage_checkout_reuses_a_clean_checkout_without_the_origin() {
    // Arrange: a first checkout, then the origin repository disappears.
    let dir = tempfile::tempdir().unwrap();
    let bare = support::seeded_repo(dir.path(), &[("v1.0.0", "one\n")]);
    let destination = dir.path().join("checkout");
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();
    fs::rename(&bare, dir.path().join("repo-gone.git")).unwrap();

    // Act: a clone would fail now; only a reused checkout can succeed.
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();

    // Assert
    assert_eq!(
        fs::read_to_string(destination.join("README.md")).unwrap(),
        "one\n"
    );
}

#[tokio::test]
async fn test_stage_checkout_reclones_when_a_different_tag_is_requested() {
    // Arrange: two tags on different commits.
    let dir = tempfile::tempdir().unwrap();
    let bare = support::seeded_repo(dir.path(), &[("v1.0.0", "one\n"), ("v2.0.0", "two\n")]);
    let destination = dir.path().join("checkout");
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();

    // Act
    stage_checkout(&support::file_url(&bare), "v2.0.0", &destination)
        .await
        .unwrap();

    // Assert
    assert_eq!(
        fs::read_to_string(destination.join("README.md")).unwrap(),
        "two\n"
    );
}

#[tokio::test]
async fn test_stage_checkout_reclones_a_dirty_checkout() {
    // Arrange: an untracked file makes the checkout unclean.
    let dir = tempfile::tempdir().unwrap();
    let bare = support::seeded_repo(dir.path(), &[("v1.0.0", "one\n")]);
    let destination = dir.path().join("checkout");
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();
    fs::write(destination.join("scratch.txt"), "dirty").unwrap();

    // Act
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();

    // Assert: a fresh clone replaced the dirty tree.
    assert!(!destination.join("scratch.txt").exists());
}

#[tokio::test]
async fn test_stage_source_refuses_a_git_url_that_disagrees_with_the_settings() {
    // Arrange: the plan URL names one project, the resolver another.
    let dir = tempfile::tempdir().unwrap();
    let bare = support::seeded_repo(dir.path(), &[("v1.0.0", "one\n")]);
    let package = package(&format!("git+{}@v1.0.0", support::file_url(&bare)));
    let request = SourceRequest {
        kind: SourceKind::GitCheckout,
        index_url: None,
        download_url: None,
        destination_filename: None,
        git_project_url: Some("https://github.com/other/repo".to_owned()),
        unverified_download: false,
        download_host: None,
        github_api_host: None,
    };

    // Act
    let err = stage_source(dir.path(), &package, &dir.path().join("checkout"), &request)
        .await
        .unwrap_err();

    // Assert
    assert!(
        format!("{err:#}").contains("configured project_url"),
        "got: {err:#}"
    );
}

#[tokio::test]
async fn test_stage_source_checks_out_the_git_url_from_the_plan() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let bare = support::seeded_repo(dir.path(), &[("v1.0.0", "one\n")]);
    let project_url = support::file_url(&bare);
    let package = package(&format!("git+{project_url}@v1.0.0"));
    let request = SourceRequest {
        kind: SourceKind::GitCheckout,
        index_url: None,
        download_url: None,
        destination_filename: None,
        git_project_url: Some(project_url),
        unverified_download: false,
        download_host: None,
        github_api_host: None,
    };
    let source_dir = dir.path().join("source");

    // Act
    let downloaded = stage_source(dir.path(), &package, &source_dir, &request)
        .await
        .unwrap();

    // Assert
    assert_eq!(downloaded.kind, SourceKind::GitCheckout);
    assert_eq!(
        fs::read_to_string(source_dir.join("README.md")).unwrap(),
        "one\n"
    );
}

/// A plan package for URL `url`.
fn package(url: &str) -> PlanPackage {
    PlanPackage {
        name: "demo".to_owned(),
        version: "1.0.0".parse().unwrap(),
        sdist_url: url.to_owned(),
        sdist_sha256: String::new(),
        requires: Vec::new(),
        target: None,
    }
}

#[tokio::test]
async fn test_hash_tree_ignores_a_checkouts_git_metadata_churn() {
    // Arrange: a real checkout of a tagged repository.
    let dir = tempfile::tempdir().unwrap();
    let bare = support::seeded_repo(dir.path(), &[("v1.0.0", "one\n")]);
    let destination = dir.path().join("checkout");
    stage_checkout(&support::file_url(&bare), "v1.0.0", &destination)
        .await
        .unwrap();
    let before = hash_tree(&destination).unwrap();

    // Act: refresh a tracked file's stat data, rewrite the index through
    // `git status`, then append to the reflog with `git reset`. Only VCS
    // metadata changes; the working tree content does not.
    fs::write(destination.join("README.md"), b"one\n").unwrap();
    support::git(&destination, &["status", "--porcelain"]);
    support::git(
        &destination,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@test.test",
            "reset",
            "--hard",
            "HEAD",
        ],
    );
    let after = hash_tree(&destination).unwrap();

    // Assert: the digest is unaffected by .git index and reflog churn, so a
    // checkout's digest is stable across machines.
    assert_eq!(before, after);
}
