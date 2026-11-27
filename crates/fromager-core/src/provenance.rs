//! Supply-chain provenance: the digest lineage of every package a run builds.
//!
//! Phase 1 records a simplified lineage per build, following the plan's scope
//! ruling: one record per build, not the full five-record model. The record
//! lives in `work-dir/provenance-index.json` and is written atomically.
//!
//! The index is keyed by `name==version` and holds a list per key, so a
//! multi-version run keeps one lineage per build and a work dir reused by a
//! later run accumulates a history instead of overwriting it.
//!
//! Digests are SHA-256 everywhere. A source build records:
//!
//! - `upstream`: the source URL, the expected digest where the provider
//!   published one, and the observed digest of the downloaded artifact. A git
//!   checkout has no artifact digest; it records the checked-out commit SHA as
//!   its identity instead.
//! - `prepared_tree_sha256`: the deterministic digest of the prepared source
//!   tree (see [`hash_tree`]).
//! - `sdist_sha256`: the built source distribution, after any repack.
//! - `wheel_sha256`: the published wheel.
//! - `target`: the Python target tag the build or reuse served, for example
//!   `cp314`.
//! - `transformations`: the ordered labels of the steps the build actually ran.
//!
//! A wheel adopted without building (a flat-index cache hit, a remote-cache
//! download, or a prebuilt wheel) records the same upstream identity and the
//! `cache-reuse` transformation instead of the build steps.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::build::write_atomic;

/// Name of the provenance index inside the work directory.
pub const PROVENANCE_FILE: &str = "provenance-index.json";
/// Version of the index document this build understands.
pub const SCHEMA_VERSION: u32 = 1;
/// Transformation label of a wheel adopted instead of built.
pub const CACHE_REUSE: &str = "cache-reuse";

/// The upstream identity of a build.
///
/// `url` is the URL the source was actually fetched from: the plan's sdist URL,
/// a substituted download template, a git source URL, or a prebuilt wheel URL.
/// `expected_sha256` is present only when the provider published a digest.
/// `observed_sha256` is the digest of the bytes actually fetched. A git
/// checkout sets `git_commit` and leaves both digests empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamIdentity {
    /// URL the source was fetched from.
    pub url: String,
    /// Digest the provider published, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    /// Digest of the bytes actually fetched, if the source was an artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_sha256: Option<String>,
    /// Commit SHA of a git checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
}

/// One build's digest lineage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lineage {
    /// Where the source came from.
    pub upstream: UpstreamIdentity,
    /// Deterministic digest of the prepared source tree, absent for a wheel
    /// that was adopted instead of built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_tree_sha256: Option<String>,
    /// Digest of the built source distribution, absent for a reused wheel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdist_sha256: Option<String>,
    /// Digest of the published wheel.
    pub wheel_sha256: String,
    /// Target the build or reuse served, as a tag such as `cp314`.
    ///
    /// The effective target: a target-specific entry records its own target and
    /// a shared entry records the primary. A multi-target plan gives every
    /// package a per-target `name==version@target` key, so a pure wheel the
    /// primary builds and a later target reuses records the reuse under that
    /// later target. Omitted when reading a lineage written before the target
    /// axis existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Ordered labels of the steps applied to this build.
    pub transformations: Vec<String>,
}

/// The document written to [`PROVENANCE_FILE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvenanceIndex {
    /// Document schema version.
    pub schema_version: u32,
    /// Lineages by `name==version` key, appended in build order.
    pub builds: BTreeMap<String, Vec<Lineage>>,
}

impl Default for ProvenanceIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl ProvenanceIndex {
    /// An empty index at the current schema version.
    pub fn new() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            builds: BTreeMap::new(),
        }
    }

    /// Read the index at `path`, or return an empty one when it does not exist.
    ///
    /// A document with an unknown schema version is rejected rather than
    /// interpreted as current.
    pub fn read(path: &Path) -> Result<Self> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::new()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        let index: Self = serde_json::from_str(&contents)
            .with_context(|| format!("parsing {}", path.display()))?;
        ensure!(
            index.schema_version == SCHEMA_VERSION,
            "{} holds provenance schema version {}, but this build understands {SCHEMA_VERSION}",
            path.display(),
            index.schema_version
        );
        Ok(index)
    }

    /// Write the index to `path` atomically.
    pub fn write(&self, path: &Path) -> Result<()> {
        let mut contents =
            serde_json::to_string_pretty(self).context("serializing the provenance index")?;
        contents.push('\n');
        write_atomic(path, contents.as_bytes())
    }

    /// Append `lineage` under `key`, keeping the previous lineages of the key.
    pub fn record(&mut self, key: &str, lineage: Lineage) {
        self.builds.entry(key.to_owned()).or_default().push(lineage);
    }
}

/// The hex-encoded SHA-256 digest of a file's content.
pub fn hash_file(path: &Path) -> Result<String> {
    let contents = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(hex(&Sha256::digest(&contents)))
}

/// The deterministic digest of a source tree.
///
/// The walk is stable across runs and machines:
///
/// - every entry is identified by its relative path, and the entries are
///   folded in ascending byte order of that path;
/// - a regular file contributes `file\0<path>\0<sha256 of its content>`, where
///   the content digest is the 32 raw bytes;
/// - a symlink contributes `symlink\0<path>\0<target>\0` and is never
///   followed, so it contributes its target string rather than its content;
/// - a directory contributes nothing, so an empty directory does not change
///   the digest;
/// - every `.git` entry, at any depth and whether file or directory, is
///   skipped: a git checkout's digest covers the working tree, not VCS
///   metadata whose index, reflog, and pack files carry timestamps and local
///   identities that differ between machines.
pub fn hash_tree(root: &Path) -> Result<String> {
    let mut entries = Vec::new();
    collect_tree_entries(root, Path::new(""), &mut entries)?;
    entries.sort_by(|left, right| {
        left.path
            .as_os_str()
            .as_bytes()
            .cmp(right.path.as_os_str().as_bytes())
    });
    let mut hasher = Sha256::new();
    for entry in entries {
        match entry.kind {
            TreeEntryKind::File(digest) => {
                hasher.update(b"file\0");
                hasher.update(entry.path.as_os_str().as_bytes());
                hasher.update(b"\0");
                hasher.update(&digest);
            }
            TreeEntryKind::Symlink(target) => {
                hasher.update(b"symlink\0");
                hasher.update(entry.path.as_os_str().as_bytes());
                hasher.update(b"\0");
                hasher.update(&target);
                hasher.update(b"\0");
            }
        }
    }
    Ok(hex(&hasher.finalize()))
}

/// One folded entry of a tree walk.
struct TreeEntry {
    /// Path relative to the tree root.
    path: PathBuf,
    /// What the entry contributes.
    kind: TreeEntryKind,
}

/// What one tree entry contributes to the digest.
enum TreeEntryKind {
    /// A regular file and its content digest.
    File(Vec<u8>),
    /// A symlink and its target path bytes.
    Symlink(Vec<u8>),
}

/// Recursively collect the entries under `root/relative`.
///
/// Symlinked directories are recorded but never descended into, matching the
/// tarball walk. A `.git` entry is skipped wherever it appears, which also
/// covers a submodule's `.git` file.
fn collect_tree_entries(root: &Path, relative: &Path, entries: &mut Vec<TreeEntry>) -> Result<()> {
    let directory = root.join(relative);
    let children =
        fs::read_dir(&directory).with_context(|| format!("reading {}", directory.display()))?;
    for child in children {
        let child = child.with_context(|| format!("reading {}", directory.display()))?;
        if child.file_name() == ".git" {
            continue;
        }
        let path = relative.join(child.file_name());
        let child_path = child.path();
        let metadata = fs::symlink_metadata(&child_path)
            .with_context(|| format!("reading the metadata of {}", child_path.display()))?;
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            collect_tree_entries(root, &path, entries)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&child_path).with_context(|| {
                format!("reading the symlink target of {}", child_path.display())
            })?;
            entries.push(TreeEntry {
                path,
                kind: TreeEntryKind::Symlink(target.as_os_str().as_bytes().to_vec()),
            });
        } else {
            ensure!(
                file_type.is_file(),
                "unsupported file type in the source tree: {}",
                child_path.display()
            );
            entries.push(TreeEntry {
                path,
                kind: TreeEntryKind::File(
                    Sha256::digest(
                        fs::read(&child_path)
                            .with_context(|| format!("reading {}", child_path.display()))?,
                    )
                    .to_vec(),
                ),
            });
        }
    }
    Ok(())
}

/// Render bytes as lowercase hexadecimal.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use sha2::{Digest, Sha256};

    use super::*;

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn lineage(wheel_sha256: &str) -> Lineage {
        Lineage {
            upstream: UpstreamIdentity {
                url: "https://pkg.test/demo-1.0.0.tar.gz".to_owned(),
                expected_sha256: Some("0".repeat(64)),
                observed_sha256: Some("1".repeat(64)),
                git_commit: None,
            },
            prepared_tree_sha256: Some("2".repeat(64)),
            sdist_sha256: Some("3".repeat(64)),
            wheel_sha256: wheel_sha256.to_owned(),
            target: Some("cp312".to_owned()),
            transformations: vec!["unpack".to_owned()],
        }
    }

    #[test]
    fn test_hash_file_matches_sha256() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.bin");
        fs::write(&path, b"fromager provenance").unwrap();

        // Act
        let digest = hash_file(&path).unwrap();

        // Assert
        assert_eq!(digest, sha256_hex(b"fromager provenance"));
    }

    #[test]
    fn test_hash_tree_matches_the_documented_walk() {
        // Arrange: a tree with two files and a symlink. The relative paths in
        // byte order are a.txt, link, sub/b.txt.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("a.txt"), b"alpha").unwrap();
        fs::write(dir.path().join("sub/b.txt"), b"beta").unwrap();
        symlink("a.txt", dir.path().join("link")).unwrap();

        // Act
        let digest = hash_tree(dir.path()).unwrap();

        // Assert: the documented composite, recomputed independently.
        let mut hasher = Sha256::new();
        hasher.update(b"file\0a.txt\0");
        hasher.update(Sha256::digest(b"alpha"));
        hasher.update(b"symlink\0link\0a.txt\0");
        hasher.update(b"file\0sub/b.txt\0");
        hasher.update(Sha256::digest(b"beta"));
        let expected = hex(hasher.finalize().as_slice());
        assert_eq!(digest, expected);
    }

    #[test]
    fn test_hash_tree_changes_with_a_symlink_target() {
        // Arrange: the same tree, once with each symlink target.
        let first = tempfile::tempdir().unwrap();
        fs::write(first.path().join("a.txt"), b"alpha").unwrap();
        symlink("a.txt", first.path().join("link")).unwrap();
        let second = tempfile::tempdir().unwrap();
        fs::write(second.path().join("a.txt"), b"alpha").unwrap();
        symlink("missing.txt", second.path().join("link")).unwrap();

        // Act / Assert: a symlink contributes its target string, not its
        // content (and the target is not followed).
        assert_ne!(
            hash_tree(first.path()).unwrap(),
            hash_tree(second.path()).unwrap()
        );
    }

    #[test]
    fn test_hash_tree_is_independent_of_creation_order() {
        // Arrange: two identical trees written in opposite orders.
        let first = tempfile::tempdir().unwrap();
        fs::write(first.path().join("a.txt"), b"alpha").unwrap();
        fs::write(first.path().join("b.txt"), b"beta").unwrap();
        let second = tempfile::tempdir().unwrap();
        fs::write(second.path().join("b.txt"), b"beta").unwrap();
        fs::write(second.path().join("a.txt"), b"alpha").unwrap();

        // Act / Assert
        assert_eq!(
            hash_tree(first.path()).unwrap(),
            hash_tree(second.path()).unwrap()
        );
    }

    #[test]
    fn test_hash_tree_ignores_git_metadata() {
        // Arrange: a tree with a `.git` directory and a submodule-style `.git`
        // file whose contents change between walks.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"alpha").unwrap();
        fs::create_dir_all(dir.path().join(".git/refs")).unwrap();
        fs::write(dir.path().join(".git/index"), b"first").unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/.git"), b"gitdir: ../.git/modules/sub").unwrap();
        let first = hash_tree(dir.path()).unwrap();

        // Act: churn the VCS metadata only.
        fs::write(dir.path().join(".git/index"), b"second").unwrap();
        fs::write(dir.path().join(".git/refs/heads"), b"main").unwrap();
        fs::write(dir.path().join("sub/.git"), b"gitdir: ../elsewhere").unwrap();
        let second = hash_tree(dir.path()).unwrap();

        // Assert
        assert_eq!(first, second);
    }

    #[test]
    fn test_index_keeps_a_list_per_key() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROVENANCE_FILE);
        let mut index = ProvenanceIndex::new();

        // Act: the same key recorded twice, plus a second version.
        index.record("demo==1.0.0", lineage(&"4".repeat(64)));
        index.record("demo==1.0.0", lineage(&"5".repeat(64)));
        index.record("demo==2.0.0", lineage(&"6".repeat(64)));
        index.write(&path).unwrap();
        let reread = ProvenanceIndex::read(&path).unwrap();

        // Assert
        assert_eq!(reread.schema_version, SCHEMA_VERSION);
        let lineages = &reread.builds["demo==1.0.0"];
        assert_eq!(lineages.len(), 2);
        assert_eq!(lineages[1].wheel_sha256, "5".repeat(64));
        assert_eq!(reread.builds["demo==2.0.0"].len(), 1);
    }

    #[test]
    fn test_index_round_trips_the_target_a_wheel_serves() {
        // Arrange: a lineage written with the target its wheel serves.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROVENANCE_FILE);
        let document = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "builds": {
                "demo==1.0.0@cp314": [{
                    "upstream": {"url": "https://pkg.test/demo-1.0.0.tar.gz"},
                    "wheel_sha256": "4".repeat(64),
                    "transformations": [CACHE_REUSE],
                    "target": "cp314",
                }],
            },
        });
        fs::write(&path, serde_json::to_string_pretty(&document).unwrap()).unwrap();

        // Act: read and rewrite, as the build and finish stages do.
        let index = ProvenanceIndex::read(&path).unwrap();
        index.write(&path).unwrap();
        let reread: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();

        // Assert: the lineage keeps the target it was written with.
        assert_eq!(reread["builds"]["demo==1.0.0@cp314"][0]["target"], "cp314");
    }

    #[test]
    fn test_index_omits_an_absent_target() {
        // Arrange: a lineage from before the target axis, with no target.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROVENANCE_FILE);
        let mut index = ProvenanceIndex::new();
        let mut lineage = lineage(&"7".repeat(64));
        lineage.target = None;
        index.record("demo==1.0.0", lineage);

        // Act.
        index.write(&path).unwrap();
        let reread: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();

        // Assert: an absent target is omitted rather than serialized as null.
        assert!(reread["builds"]["demo==1.0.0"][0].get("target").is_none());
    }

    #[test]
    fn test_read_missing_index_is_empty() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROVENANCE_FILE);

        // Act
        let index = ProvenanceIndex::read(&path).unwrap();

        // Assert
        assert_eq!(index.schema_version, SCHEMA_VERSION);
        assert!(index.builds.is_empty());
    }

    #[test]
    fn test_read_rejects_an_unknown_schema_version() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROVENANCE_FILE);
        fs::write(&path, r#"{"schema_version": 99, "builds": {}}"#).unwrap();

        // Act
        let err = ProvenanceIndex::read(&path).unwrap_err();

        // Assert
        assert!(format!("{err:#}").contains("schema"), "got: {err:#}");
    }
}
