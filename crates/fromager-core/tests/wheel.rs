//! Tests for wheel file parsing, safe unpacking, and repacking.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use fromager_core::wheel::{
    WheelFileName, add_dist_info_file, parse_wheel_filename, repack_wheel, unpack_wheel,
    validate_wheel_metadata,
};
use tempfile::TempDir;
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

const DIST: &str = "Stub_Pkg";
const VERSION: &str = "1.0.0";
const ORIGINAL_WHEEL: &str = "Stub_Pkg-1.0.0-0-py3-none-any.whl";
const DIST_INFO: &str = "Stub_Pkg-1.0.0.dist-info";
const RECORD: &str = "Stub_Pkg-1.0.0.dist-info/RECORD";
const INIT: &[u8] = b"print(\"hello\")\n";
const SCRIPT: &[u8] = b"#!/bin/sh\necho hi\n";
const ICON: &[u8] = b"console.log('icon');\n";
const METADATA: &[u8] = b"Metadata-Version: 2.1\nName: Stub_Pkg\nVersion: 1.0.0\n";
const WHEEL_METADATA: &[u8] =
    b"Wheel-Version: 1.0\nGenerator: stub\nRoot-Is-Purelib: true\nTag: py3-none-any\n";
const BUILD_SETTINGS: &[u8] = b"[metadata-from-plugin]\nsource = \"test\"\n";

// File names that require CSV quoting in RECORD.
const COMMA_FILE: &str = "Stub_Pkg/data,foo.js";
const QUOTE_FILE: &str = "Stub_Pkg/weird\"name.txt";
const COMMA_DATA: &[u8] = b"comma data\n";
const QUOTE_DATA: &[u8] = b"quote data\n";

// Inputs whose sha256/base64 values are known independently of this crate.
const KNOWN_EMPTY: &[u8] = b"";
const KNOWN_HELLO: &[u8] = b"hello";
const KNOWN_FOX: &[u8] = b"The quick brown fox jumps over the lazy dog";

struct Entry<'a> {
    name: &'a str,
    data: &'a [u8],
    mode: u32,
}

fn write_wheel(path: &Path, entries: &[Entry<'_>]) {
    let file = File::create(path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    for entry in entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(entry.mode);
        writer.start_file(entry.name, options).unwrap();
        writer.write_all(entry.data).unwrap();
    }
    writer.finish().unwrap();
}

fn dist_info_entries() -> Vec<Entry<'static>> {
    vec![
        Entry {
            name: "Stub_Pkg-1.0.0.dist-info/METADATA",
            data: METADATA,
            mode: 0o644,
        },
        Entry {
            name: "Stub_Pkg-1.0.0.dist-info/WHEEL",
            data: WHEEL_METADATA,
            mode: 0o644,
        },
        Entry {
            name: "Stub_Pkg-1.0.0.dist-info/RECORD",
            data: b"",
            mode: 0o644,
        },
    ]
}

fn fixture_entries() -> Vec<Entry<'static>> {
    let mut entries = vec![
        Entry {
            name: "Stub_Pkg/__init__.py",
            data: INIT,
            mode: 0o644,
        },
        Entry {
            name: "Stub_Pkg/scripts/run.sh",
            data: SCRIPT,
            mode: 0o755,
        },
        Entry {
            name: "Stub_Pkg/data/icon..569d.chunk.js",
            data: ICON,
            mode: 0o644,
        },
    ];
    entries.extend(dist_info_entries());
    entries
}

fn fixture(temp: &TempDir) -> PathBuf {
    let wheel = temp.path().join(ORIGINAL_WHEEL);
    write_wheel(&wheel, &fixture_entries());
    wheel
}

/// A wheel whose `WHEEL` metadata declares the expanded tag combinations of
/// `py2.py3-none-any`, as setuptools writes them.
fn multi_tag_fixture(temp: &TempDir) -> PathBuf {
    let wheel_metadata: &[u8] =
        b"Wheel-Version: 1.0\nGenerator: stub\nRoot-Is-Purelib: true\nTag: py2-none-any\nTag: py3-none-any\n";
    let mut entries = fixture_entries();
    for entry in &mut entries {
        if entry.name == "Stub_Pkg-1.0.0.dist-info/WHEEL" {
            entry.data = wheel_metadata;
        }
    }
    let wheel = temp.path().join(ORIGINAL_WHEEL);
    write_wheel(&wheel, &entries);
    wheel
}

fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Parse one CSV line from a wheel `RECORD` into its three fields.
///
/// Implements the minimal quoting rules (`""` is an escaped quote inside a
/// quoted field). Embedded newlines are not supported because the tests never
/// create a path containing one.
fn parse_record_line(line: &str) -> Option<(String, String, String)> {
    let mut fields = Vec::new();
    let mut chars = line.chars().peekable();
    loop {
        let field = if chars.peek() == Some(&'"') {
            chars.next();
            let mut value = String::new();
            loop {
                match chars.next() {
                    Some('"') => {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                            value.push('"');
                        } else {
                            break;
                        }
                    }
                    Some(character) => value.push(character),
                    None => return None,
                }
            }
            value
        } else {
            let mut value = String::new();
            while let Some(&character) = chars.peek() {
                if character == ',' {
                    break;
                }
                value.push(character);
                chars.next();
            }
            value
        };
        fields.push(field);
        match chars.next() {
            Some(',') => continue,
            None => break,
            Some(_) => return None,
        }
    }
    if fields.len() != 3 {
        return None;
    }
    let size = fields.pop()?;
    let hash = fields.pop()?;
    let path = fields.pop()?;
    Some((path, hash, size))
}

/// Read a repacked wheel's `RECORD` into `path -> (hash, size)`.
fn record_rows(wheel: &Path) -> BTreeMap<String, (String, String)> {
    let mut archive = zip::ZipArchive::new(File::open(wheel).unwrap()).unwrap();
    let mut record = String::new();
    archive
        .by_name(RECORD)
        .unwrap()
        .read_to_string(&mut record)
        .unwrap();
    record
        .lines()
        .map(|line| {
            let (path, hash, size) =
                parse_record_line(line).unwrap_or_else(|| panic!("invalid RECORD line: {line}"));
            (path, (hash, size))
        })
        .collect()
}

#[test]
fn test_parse_wheel_filename() {
    let name: WheelFileName = parse_wheel_filename(Path::new(ORIGINAL_WHEEL)).unwrap();

    assert_eq!(name.dist_name, DIST);
    assert_eq!(name.version.to_string(), VERSION);
    assert_eq!(name.build_tag.as_deref(), Some("0"));
    assert_eq!(name.tags, ["py3", "none", "any"]);
}

#[test]
fn test_parse_wheel_filename_no_build_tag() {
    let name = parse_wheel_filename(Path::new("Stub_Pkg-1.0.0-py3-none-any.whl")).unwrap();

    assert_eq!(name.dist_name, DIST);
    assert_eq!(name.version.to_string(), VERSION);
    assert_eq!(name.build_tag, None);
    assert_eq!(name.tags, ["py3", "none", "any"]);
}

#[test]
fn test_unpack_wheel_rejects_traversal() {
    let temp = TempDir::new().unwrap();
    let wheel = temp.path().join(ORIGINAL_WHEEL);
    write_wheel(
        &wheel,
        &[
            Entry {
                name: "../evil",
                data: b"bad",
                mode: 0o644,
            },
            Entry {
                name: "Stub_Pkg-1.0.0.dist-info/METADATA",
                data: METADATA,
                mode: 0o644,
            },
        ],
    );

    let error = unpack_wheel(&wheel, &temp.path().join("unpacked")).unwrap_err();
    let message = format!("{error:#}");

    assert!(
        message.contains("../evil"),
        "error should name the unsafe entry, got: {message}"
    );
}

#[test]
fn test_unpack_wheel_allows_dotdot_in_filename() {
    let temp = TempDir::new().unwrap();
    let wheel = fixture(&temp);

    let (root, parsed) = unpack_wheel(&wheel, &temp.path().join("unpacked")).unwrap();

    assert_eq!(parsed.dist_name, DIST);
    assert_eq!(
        fs::read(root.join("Stub_Pkg/data/icon..569d.chunk.js")).unwrap(),
        ICON
    );
}

#[test]
fn test_roundtrip_preserves_contents_and_modes() {
    let temp = TempDir::new().unwrap();
    let wheel = fixture(&temp);
    let (root, _) = unpack_wheel(&wheel, &temp.path().join("unpacked")).unwrap();

    // A metadata file added before repacking must survive the roundtrip and
    // be hashed by the regenerated RECORD.
    add_dist_info_file(
        &root,
        Path::new(DIST_INFO),
        "fromager-build-settings",
        BUILD_SETTINGS,
    )
    .unwrap();

    let repacked = repack_wheel(&root, &temp.path().join("repacked"), "1").unwrap();
    let (roundtripped, _) = unpack_wheel(&repacked, &temp.path().join("roundtripped")).unwrap();

    for (name, data, mode) in [
        ("Stub_Pkg/__init__.py", INIT, 0o644u32),
        ("Stub_Pkg/scripts/run.sh", SCRIPT, 0o755),
        ("Stub_Pkg/data/icon..569d.chunk.js", ICON, 0o644),
        ("Stub_Pkg-1.0.0.dist-info/METADATA", METADATA, 0o644),
        ("Stub_Pkg-1.0.0.dist-info/WHEEL", WHEEL_METADATA, 0o644),
        (
            "Stub_Pkg-1.0.0.dist-info/fromager-build-settings",
            BUILD_SETTINGS,
            0o644,
        ),
    ] {
        let path = roundtripped.join(name);
        assert_eq!(fs::read(&path).unwrap(), data, "{name} contents changed");
        assert_eq!(mode_of(&path), mode, "{name} mode changed");
    }
}

#[test]
fn test_repack_record_correct() {
    let temp = TempDir::new().unwrap();
    let wheel = fixture(&temp);
    let (root, _) = unpack_wheel(&wheel, &temp.path().join("unpacked")).unwrap();
    let repacked = repack_wheel(&root, &temp.path().join("repacked"), "1").unwrap();

    let mut archive = zip::ZipArchive::new(File::open(&repacked).unwrap()).unwrap();
    let names: Vec<String> = (0..archive.len())
        .map(|index| {
            archive
                .by_index(index)
                .unwrap()
                .name()
                .unwrap()
                .into_owned()
        })
        .collect();
    assert_eq!(
        names.last().map(String::as_str),
        Some(RECORD),
        "RECORD must be the last zip entry"
    );

    let mut record = String::new();
    archive
        .by_name(RECORD)
        .unwrap()
        .read_to_string(&mut record)
        .unwrap();

    let mut rows = 0;
    for line in record.lines() {
        let (path, hash, size) =
            parse_record_line(line).unwrap_or_else(|| panic!("invalid RECORD line: {line}"));

        if path == RECORD {
            assert_eq!(hash, "", "RECORD's own row must have no hash");
            assert_eq!(size, "", "RECORD's own row must have no size");
            continue;
        }

        let mut data = Vec::new();
        archive
            .by_name(&path)
            .unwrap()
            .read_to_end(&mut data)
            .unwrap();
        assert_eq!(size, data.len().to_string(), "RECORD size for {path}");

        let digest = hash
            .strip_prefix("sha256=")
            .unwrap_or_else(|| panic!("RECORD hash for {path} must start with `sha256=`: {hash}"));
        assert_eq!(
            digest.len(),
            43,
            "unpadded sha256 base64 must be 43 characters for {path}"
        );
        assert!(
            digest
                .chars()
                .all(|character| character.is_ascii_alphanumeric()
                    || character == '-'
                    || character == '_'),
            "RECORD hash for {path} is not URL-safe base64: {digest}"
        );
        rows += 1;
    }

    assert_eq!(
        rows,
        names.len() - 1,
        "RECORD must describe every file except itself"
    );
}

#[test]
fn test_record_hashes_known_answers() {
    let temp = TempDir::new().unwrap();
    let wheel = temp.path().join(ORIGINAL_WHEEL);
    let mut entries = vec![
        Entry {
            name: "Stub_Pkg/known_empty.bin",
            data: KNOWN_EMPTY,
            mode: 0o644,
        },
        Entry {
            name: "Stub_Pkg/known_hello.bin",
            data: KNOWN_HELLO,
            mode: 0o644,
        },
        Entry {
            name: "Stub_Pkg/known_fox.bin",
            data: KNOWN_FOX,
            mode: 0o644,
        },
    ];
    entries.extend(dist_info_entries());
    write_wheel(&wheel, &entries);

    let (root, _) = unpack_wheel(&wheel, &temp.path().join("unpacked")).unwrap();
    let repacked = repack_wheel(&root, &temp.path().join("repacked"), "1").unwrap();
    let rows = record_rows(&repacked);

    // Expected values were generated independently with python3:
    // base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=")
    for (path, digest, size) in [
        (
            "Stub_Pkg/known_empty.bin",
            "47DEQpj8HBSa-_TImW-5JCeuQeRkm5NMpJWZG3hSuFU",
            0usize,
        ),
        (
            "Stub_Pkg/known_hello.bin",
            "LPJNul-wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ",
            5,
        ),
        (
            "Stub_Pkg/known_fox.bin",
            "16j7swfXgJRpypq8sAguT41WUeRtPNt2LQLQvzfJ5ZI",
            43,
        ),
    ] {
        let (hash, size_text) = rows
            .get(path)
            .unwrap_or_else(|| panic!("missing RECORD row for {path}"));
        assert_eq!(hash, &format!("sha256={digest}"), "RECORD hash for {path}");
        assert_eq!(size_text, &size.to_string(), "RECORD size for {path}");
    }
}

#[test]
fn test_repack_record_escapes_csv_paths() {
    let temp = TempDir::new().unwrap();
    let wheel = temp.path().join(ORIGINAL_WHEEL);
    let mut entries = vec![
        Entry {
            name: COMMA_FILE,
            data: COMMA_DATA,
            mode: 0o644,
        },
        Entry {
            name: QUOTE_FILE,
            data: QUOTE_DATA,
            mode: 0o644,
        },
    ];
    entries.extend(dist_info_entries());
    write_wheel(&wheel, &entries);

    let (root, _) = unpack_wheel(&wheel, &temp.path().join("unpacked")).unwrap();
    let repacked = repack_wheel(&root, &temp.path().join("repacked"), "1").unwrap();

    let mut archive = zip::ZipArchive::new(File::open(&repacked).unwrap()).unwrap();
    let mut record = String::new();
    archive
        .by_name(RECORD)
        .unwrap()
        .read_to_string(&mut record)
        .unwrap();

    // The raw RECORD must use CSV quoting, not pass the special characters
    // through where a CSV reader would split on them.
    assert!(
        record.contains("\"Stub_Pkg/data,foo.js\""),
        "comma path must be quoted:\n{record}"
    );
    assert!(
        record.contains("\"Stub_Pkg/weird\"\"name.txt\""),
        "quote path must be quoted with doubled quotes:\n{record}"
    );

    // A CSV-strict parse must recover the original paths and fields.
    let rows = record_rows(&repacked);
    for (path, data) in [(COMMA_FILE, COMMA_DATA), (QUOTE_FILE, QUOTE_DATA)] {
        let (hash, size) = rows
            .get(path)
            .unwrap_or_else(|| panic!("missing RECORD row for {path}"));
        assert_eq!(size, &data.len().to_string(), "RECORD size for {path}");
        assert!(
            hash.starts_with("sha256="),
            "RECORD hash for {path} must start with `sha256=`: {hash}"
        );
        let mut stored = Vec::new();
        archive
            .by_name(path)
            .unwrap()
            .read_to_end(&mut stored)
            .unwrap();
        assert_eq!(stored, data, "archive contents for {path}");
    }
}

#[test]
fn test_repack_renames_with_build_number() {
    let temp = TempDir::new().unwrap();
    let wheel = fixture(&temp);
    let (root, _) = unpack_wheel(&wheel, &temp.path().join("unpacked")).unwrap();

    let repacked = repack_wheel(&root, &temp.path().join("repacked"), "42").unwrap();

    assert_eq!(
        repacked.file_name().unwrap(),
        "Stub_Pkg-1.0.0-42-py3-none-any.whl"
    );
    assert!(repacked.is_file());
}

/// Repacking a wheel whose `WHEEL` metadata declares expanded tag
/// combinations must compress them into the file-name form, or the repacked
/// name is unparseable.
#[test]
fn test_repack_compresses_expanded_tag_combinations() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let wheel = multi_tag_fixture(&temp);
    let (root, _) = unpack_wheel(&wheel, &temp.path().join("unpacked")).unwrap();

    // Act
    let repacked = repack_wheel(&root, &temp.path().join("repacked"), "1").unwrap();

    // Assert: the file name carries the compressed cross product and parses
    // back as a wheel file name.
    assert_eq!(
        repacked.file_name().unwrap(),
        "Stub_Pkg-1.0.0-1-py2.py3-none-any.whl"
    );
    let parsed = parse_wheel_filename(&repacked).unwrap();
    assert_eq!(parsed.build_tag.as_deref(), Some("1"));
}

#[test]
fn test_validate_wheel_metadata_accepts_a_complete_wheel() {
    // Arrange
    let temp = TempDir::new().unwrap();
    let wheel = fixture(&temp);

    // Act
    let result = validate_wheel_metadata(&wheel);

    // Assert
    assert!(
        result.is_ok(),
        "a wheel with METADATA must pass: {result:?}"
    );
}

#[test]
fn test_validate_wheel_metadata_rejects_a_missing_metadata_entry() {
    // Arrange: the same wheel without its `.dist-info/METADATA` entry.
    let temp = TempDir::new().unwrap();
    let wheel = temp.path().join(ORIGINAL_WHEEL);
    let entries: Vec<Entry<'static>> = fixture_entries()
        .into_iter()
        .filter(|entry| !entry.name.ends_with(".dist-info/METADATA"))
        .collect();
    write_wheel(&wheel, &entries);

    // Act
    let err = validate_wheel_metadata(&wheel).expect_err("METADATA is required");

    // Assert
    assert!(
        format!("{err:#}").contains("METADATA"),
        "error must name METADATA, got: {err:#}"
    );
}

#[test]
fn test_validate_wheel_metadata_rejects_an_unreadable_archive() {
    // Arrange: a file that is not a zip archive.
    let temp = TempDir::new().unwrap();
    let wheel = temp.path().join(ORIGINAL_WHEEL);
    fs::write(&wheel, b"not a zip").unwrap();

    // Act
    let err = validate_wheel_metadata(&wheel).expect_err("a corrupt wheel must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("reading wheel"),
        "error must say the archive could not be read, got: {err:#}"
    );
}
