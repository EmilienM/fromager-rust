//! Tests for safe tar/zip extraction.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use fromager_core::unpack::unpack_archive;
use zip::write::SimpleFileOptions;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/sdists")
        .join(name)
}

enum TarEntry<'a> {
    File(&'a str, &'a [u8]),
    Symlink(&'a str, &'a str),
    GlobalHeader(&'a str, &'a [u8]),
}

fn write_tar_gz(archive: &Path, entries: &[TarEntry<'_>]) {
    let mut builder = tar::Builder::new(Vec::new());
    for entry in entries {
        let mut header = tar::Header::new_gnu();
        match entry {
            TarEntry::File(name, data) => {
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_entry_type(tar::EntryType::Regular);
                header.set_cksum();
                builder
                    .append_data(&mut header, *name, io::Cursor::new(*data))
                    .unwrap();
            }
            TarEntry::Symlink(name, target) => {
                header.set_size(0);
                header.set_mode(0o777);
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_link_name(*target).unwrap();
                header.set_cksum();
                builder
                    .append_data(&mut header, *name, io::empty())
                    .unwrap();
            }
            TarEntry::GlobalHeader(name, data) => {
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_entry_type(tar::EntryType::XGlobalHeader);
                header.set_cksum();
                builder
                    .append_data(&mut header, *name, io::Cursor::new(*data))
                    .unwrap();
            }
        }
    }
    let tar_bytes = builder.into_inner().unwrap();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&tar_bytes).unwrap();
    fs::write(archive, encoder.finish().unwrap()).unwrap();
}

fn write_zip(archive: &Path, entries: &[(&str, &[u8])]) {
    let file = fs::File::create(archive).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    for (name, data) in entries {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
}

#[test]
fn test_unpack_tar_gz() {
    // Arrange
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("unpacked");

    // Act
    let root = unpack_archive(&fixture("sample-1.0.0.tar.gz"), &dest).unwrap();

    // Assert: the single top-level directory is returned.
    assert_eq!(
        root,
        dest.canonicalize().unwrap().join("sample-1.0.0"),
        "unpack_archive must return the archive's top-level directory"
    );
    assert!(root.join("MODULE.txt").is_file());
}

#[test]
fn test_unpack_skips_a_pax_global_header() {
    // Arrange: GitHub tag archives start with a pax global header entry.
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("tag.tar.gz");
    let dest = dir.path().join("unpacked");
    write_tar_gz(
        &archive,
        &[
            TarEntry::GlobalHeader("pax_global_header", b"26 comment=from-git\n"),
            TarEntry::File("sample-1.0.0/README", b"readme"),
        ],
    );

    // Act
    let root = unpack_archive(&archive, &dest).unwrap();

    // Assert: the header is metadata, so only the archive root is extracted.
    assert_eq!(root, dest.canonicalize().unwrap().join("sample-1.0.0"));
    assert!(!root.join("pax_global_header").exists());
    assert_eq!(fs::read(root.join("README")).unwrap(), b"readme");
}

#[test]
fn test_unpack_rejects_path_traversal() {
    // Arrange: the evil archive holds `../escaped.txt`.
    let sandbox = tempfile::tempdir().unwrap();
    let dest = sandbox.path().join("dest");

    // Act
    let err = unpack_archive(&fixture("evil-1.0.0.tar.gz"), &dest).unwrap_err();

    // Assert: the entry is named and nothing was written outside dest.
    let message = format!("{err:#}");
    assert!(
        message.contains("../escaped.txt"),
        "error must name the offending entry, got: {message}"
    );
    assert!(
        !sandbox.path().join("escaped.txt").exists(),
        "no file may be extracted outside the destination"
    );
}

#[test]
fn test_unpack_rejects_absolute_paths() {
    // Arrange: a zip with an absolute entry path.
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("absolute-1.0.0.zip");
    write_zip(&archive, &[("/etc/passwd", b"root:x:0:0\n")]);
    let dest = dir.path().join("dest");

    // Act
    let err = unpack_archive(&archive, &dest).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("/etc/passwd"),
        "error must name the offending entry, got: {message}"
    );
}

#[test]
fn test_unpack_rejects_multi_root() {
    // Arrange: an archive with two top-level directories.
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("multi-1.0.0.zip");
    write_zip(
        &archive,
        &[
            ("alpha-1.0.0/README.md", b"alpha\n"),
            ("beta-1.0.0/README.md", b"beta\n"),
        ],
    );
    let dest = dir.path().join("dest");

    // Act
    let err = unpack_archive(&archive, &dest).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("alpha-1.0.0") && message.contains("beta-1.0.0"),
        "error must name both top-level entries, got: {message}"
    );
}

#[test]
fn test_unpack_rejects_escaping_symlink() {
    // Arrange: a symlink entry pointing outside the destination.
    let sandbox = tempfile::tempdir().unwrap();
    let archive = sandbox.path().join("symlink-1.0.0.tar.gz");
    write_tar_gz(
        &archive,
        &[TarEntry::Symlink("symlink-1.0.0/link", "../../outside.txt")],
    );
    let dest = sandbox.path().join("dest");

    // Act
    let err = unpack_archive(&archive, &dest).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("symlink-1.0.0/link"),
        "error must name the offending entry, got: {message}"
    );
    assert!(
        !sandbox.path().join("outside.txt").exists(),
        "a symlink must never resolve outside the destination"
    );
}

#[test]
fn test_unpack_rejects_chained_symlink_escape() {
    // Arrange: `l1` redirects its own directory to the destination root, then
    // `l1/l2` lexically looks shallow but resolves at the root, so `../..`
    // would leave the destination. A following file would write through it.
    let sandbox = tempfile::tempdir().unwrap();
    let archive = sandbox.path().join("chain-1.0.0.tar.gz");
    write_tar_gz(
        &archive,
        &[
            TarEntry::Symlink("chain-1.0.0/l1", ".."),
            TarEntry::Symlink("chain-1.0.0/l1/l2", "../.."),
            TarEntry::File("chain-1.0.0/l1/l2/pwned", b"pwned\n"),
        ],
    );
    let dest = sandbox.path().join("work").join("dest");

    // Act
    let err = unpack_archive(&archive, &dest).unwrap_err();

    // Assert: the chained link is rejected and nothing landed outside dest.
    let message = format!("{err:#}");
    assert!(
        message.contains("chain-1.0.0/l1/l2"),
        "error must name the offending entry, got: {message}"
    );
    assert!(
        !sandbox.path().join("pwned").exists(),
        "a chained symlink must never redirect a write outside the destination"
    );
    assert!(
        fs::symlink_metadata(dest.join("l2")).is_err(),
        "the escaping symlink must not be created"
    );
}
