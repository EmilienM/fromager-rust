//! Wheel file parsing, safe unpacking, and repacking.
//!
//! This mirrors the parts of fromager's wheel handling that used the
//! `wheel` command: unpack a built wheel, add files to its `.dist-info`
//! directory, regenerate `RECORD`, and repack under a new build tag.
//!
//! The distribution name is kept verbatim from the wheel file name (e.g.
//! `Stub_Pkg`, not `stub-pkg`) because the `.dist-info` directory inside
//! the wheel preserves the original casing.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::pytarget::{PyTarget, serves, wheel_tags_from_filename};
use crate::requirements::canonicalize;
use crate::unpack::{
    create_directories_within, create_parent_within, remove_existing, remove_symlink_if_present,
    safe_target, set_mode, symlink_stays_within,
};

/// File extension of a wheel archive.
const WHEEL_SUFFIX: &str = ".whl";
/// Suffix of a wheel metadata directory.
const DIST_INFO_SUFFIX: &str = ".dist-info";
/// File name of the wheel metadata file inside the `.dist-info` directory.
const WHEEL_METADATA_NAME: &str = "WHEEL";
/// File name of the wheel record file inside the `.dist-info` directory.
const RECORD_NAME: &str = "RECORD";
/// Permission bits for files repacked without recorded permissions.
const DEFAULT_FILE_MODE: u32 = 0o644;

/// Components of a wheel file name.
///
/// `dist_name` is the verbatim distribution name from the file name, not
/// the PEP 503 canonical form: the `.dist-info` directory inside the wheel
/// keeps the original casing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WheelFileName {
    /// Verbatim distribution name, e.g. `Stub_Pkg`.
    pub dist_name: String,
    /// Parsed PEP 440 version.
    pub version: Version,
    /// Python, ABI, and platform tags as they appear in the file name.
    pub tags: Vec<String>,
    /// Optional build tag.
    pub build_tag: Option<String>,
}

/// The `-`-separated parts of a wheel file name, before version parsing.
struct WheelNameSegments {
    dist_name: String,
    version_text: String,
    tags: Vec<String>,
    build_tag: Option<String>,
}

/// Parse a wheel file name into its distribution name, version, tags, and
/// optional build tag.
///
/// The file name follows `{dist}-{version}[-{build}]-{py}-{abi}-{platform}.whl`.
/// The distribution name keeps its original casing and the version is parsed
/// as PEP 440.
pub fn parse_wheel_filename(path: &Path) -> Result<WheelFileName> {
    let segments = split_wheel_filename(path)?;
    let version = parse_version(&segments.version_text, path)?;
    Ok(WheelFileName {
        dist_name: segments.dist_name,
        version,
        tags: segments.tags,
        build_tag: segments.build_tag,
    })
}

/// Split a wheel file name into its raw parts and validate its shape.
fn split_wheel_filename(path: &Path) -> Result<WheelNameSegments> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("wheel path {} has no file name", path.display()))?;
    let stem = file_name.strip_suffix(WHEEL_SUFFIX).with_context(|| {
        format!("wheel file name `{file_name}` does not end with `{WHEEL_SUFFIX}`")
    })?;
    let parts: Vec<&str> = stem.split('-').collect();
    ensure!(
        parts.len() == 5 || parts.len() == 6,
        "wheel file name `{file_name}` must have 5 or 6 dash-separated segments, found {}",
        parts.len()
    );
    ensure!(
        !parts[0].is_empty(),
        "wheel file name `{file_name}` has an empty distribution name"
    );
    ensure!(
        !parts[1].is_empty(),
        "wheel file name `{file_name}` has an empty version"
    );
    let (build_tag, tag_start) = if parts.len() == 6 {
        ensure!(
            !parts[2].is_empty(),
            "wheel file name `{file_name}` has an empty build tag"
        );
        (Some(parts[2].to_owned()), 3)
    } else {
        (None, 2)
    };
    let tags: Vec<String> = parts[tag_start..]
        .iter()
        .map(|tag| (*tag).to_owned())
        .collect();
    ensure!(
        tags.iter().all(|tag| !tag.is_empty()),
        "wheel file name `{file_name}` has an empty tag"
    );
    Ok(WheelNameSegments {
        dist_name: parts[0].to_owned(),
        version_text: parts[1].to_owned(),
        tags,
        build_tag,
    })
}

/// Parse the version segment of a wheel file name as PEP 440.
fn parse_version(version_text: &str, path: &Path) -> Result<Version> {
    version_text.parse().with_context(|| {
        format!(
            "parsing version `{version_text}` in wheel file name `{}`",
            file_name_of(path)
        )
    })
}

/// Verify that `wheel` contains its `<dist>-<version>.dist-info/METADATA`
/// entry.
///
/// This is fromager's `WheelFile` check before a prebuilt wheel is staged: the
/// archive must be a readable zip and carry the wheel's metadata file. The zip
/// is only inspected, never extracted.
pub fn validate_wheel_metadata(wheel: &Path) -> Result<()> {
    let parsed = parse_wheel_filename(wheel)?;
    let expected = format!("{}-{}.dist-info/METADATA", parsed.dist_name, parsed.version);
    let file = File::open(wheel).with_context(|| format!("opening {}", wheel.display()))?;
    let mut archive =
        ZipArchive::new(file).with_context(|| format!("reading wheel {}", wheel.display()))?;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .with_context(|| format!("reading entry {index} of {}", wheel.display()))?;
        let name = entry
            .name()
            .with_context(|| format!("reading entry {index} name of {}", wheel.display()))?;
        if name == expected {
            return Ok(());
        }
    }
    bail!("wheel {} is missing {expected}", wheel.display())
}

/// List the wheels in `index` belonging to `canonical` at `version`.
///
/// A missing index yields no wheels. The distribution name in each file name
/// is canonicalized before comparison, because backends may preserve the
/// project's case (for example `PyYAML`).
pub(crate) fn matching_wheels_in(
    index: &Path,
    canonical: &str,
    version: &Version,
) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(index) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", index.display()));
        }
    };
    let mut wheels = Vec::new();
    for entry in entries {
        let path = entry
            .with_context(|| format!("reading {}", index.display()))?
            .path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !path.is_file() || !name.ends_with(WHEEL_SUFFIX) {
            continue;
        }
        let parsed = parse_wheel_filename(&path)?;
        if canonicalize(&parsed.dist_name) == canonical && parsed.version == *version {
            wheels.push(path);
        }
    }
    wheels.sort();
    Ok(wheels)
}

/// Remove the wheels of `canonical` at `version` whose tags serve `target`.
///
/// A multi-target run keeps one wheel per target in the shared flat index, so
/// publishing (or staging) one target's wheel must not delete another target's.
/// Only wheels that serve the target being handled are stale: an earlier build
/// of the same target. A pure wheel serves every target and is replaced in
/// place, while a `cp312`-specific wheel survives a `cp314` publish.
pub(crate) fn remove_stale_wheels_for_target(
    index: &Path,
    canonical: &str,
    version: &Version,
    target: PyTarget,
) -> Result<()> {
    for path in matching_wheels_in(index, canonical, version)? {
        let tags = wheel_tags_from_filename(&path)?;
        if serves(target, &tags) {
            fs::remove_file(&path)
                .with_context(|| format!("removing stale wheel {}", path.display()))?;
        }
    }
    Ok(())
}

/// Return the file name of `path` for error messages.
fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Unpack a wheel into `dest` and return the wheel root directory and the
/// parsed file name.
///
/// Extraction follows the same safety rules as [`crate::unpack`]: absolute
/// paths, `..` path components, and symlinks escaping the destination are
/// rejected. File modes are restored from the zip external attributes, and
/// the wheel must contain its `{dist_name}-{version}.dist-info` directory.
pub fn unpack_wheel(whl: &Path, dest: &Path) -> Result<(PathBuf, WheelFileName)> {
    let segments = split_wheel_filename(whl)?;
    let root_name = format!("{}-{}", segments.dist_name, segments.version_text);
    let dist_info_name = format!("{root_name}{DIST_INFO_SUFFIX}");
    let version = parse_version(&segments.version_text, whl)?;
    let parsed = WheelFileName {
        dist_name: segments.dist_name,
        version,
        tags: segments.tags,
        build_tag: segments.build_tag,
    };

    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let dest_root = dest
        .canonicalize()
        .with_context(|| format!("resolving {}", dest.display()))?;
    let root_name_path = Path::new(&root_name);
    let root = safe_target(&dest_root, root_name_path)?;
    let root = create_directories_within(&dest_root, root_name_path, &root)?;

    let file = File::open(whl).with_context(|| format!("opening {}", whl.display()))?;
    let mut zip =
        ZipArchive::new(file).with_context(|| format!("reading wheel {}", whl.display()))?;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .with_context(|| format!("reading entry {index} of {}", whl.display()))?;
        let name = entry
            .name()
            .with_context(|| format!("reading entry {index} name of {}", whl.display()))?
            .into_owned();
        let path = Path::new(&name);
        let target = safe_target(&root, path)?;
        if entry.is_dir() {
            create_directories_within(&root, path, &target)?;
        } else if entry.is_symlink() {
            let mut link = String::new();
            entry
                .read_to_string(&mut link)
                .with_context(|| format!("reading the link target of `{name}`"))?;
            let link = PathBuf::from(link);
            let parent = create_parent_within(&root, path, &target)?;
            symlink_stays_within(&root, &parent, path, &link)?;
            remove_existing(&target)?;
            std::os::unix::fs::symlink(&link, &target)
                .with_context(|| format!("creating symlink `{name}` -> `{}`", link.display()))?;
        } else {
            // The higher 16 bits of external_attr are the unix mode.
            let mode = entry
                .unix_mode()
                .map(|mode| mode & 0o777)
                .unwrap_or(DEFAULT_FILE_MODE);
            create_parent_within(&root, path, &target)?;
            remove_symlink_if_present(&target)?;
            let mut output =
                File::create(&target).with_context(|| format!("creating {}", target.display()))?;
            io::copy(&mut entry, &mut output).with_context(|| format!("extracting `{name}`"))?;
            set_mode(&target, mode)?;
        }
    }

    ensure!(
        root.join(&dist_info_name).is_dir(),
        "wheel {} does not contain {dist_info_name}",
        whl.display()
    );
    Ok((root, parsed))
}

/// Repack the unpacked wheel root into `dest_dir` with a new build number.
///
/// `RECORD` is regenerated from the files on disk, the archive is deflated,
/// entries are written in sorted order with `RECORD` last, and the file is
/// named `{dist}-{version}-{build_number}-{tags}.whl` using the verbatim
/// distribution name and version from the `.dist-info` directory name and
/// the compressed tag line computed from the `Tag:` entries of the wheel's
/// `WHEEL` metadata.
pub fn repack_wheel(root: &Path, dest_dir: &Path, build_number: &str) -> Result<PathBuf> {
    let root = root
        .canonicalize()
        .with_context(|| format!("resolving {}", root.display()))?;
    let (dist_info_name, dist_name, version) = find_dist_info(&root)?;
    let tags = read_wheel_tags(&root.join(&dist_info_name))?;

    let mut files = Vec::new();
    collect_files(&root, "", &mut files)?;
    let record_rel = format!("{dist_info_name}/{RECORD_NAME}");
    files.retain(|(relative, _)| relative != &record_rel);
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let mut record = String::new();
    for (relative, path) in &files {
        let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        push_record_field(&mut record, relative);
        record.push_str(",sha256=");
        record.push_str(&base64_url_nopad(&Sha256::digest(&data)));
        record.push(',');
        record.push_str(&data.len().to_string());
        record.push('\n');
    }
    push_record_field(&mut record, &record_rel);
    record.push_str(",,\n");

    let record_path = root.join(&record_rel);
    fs::write(&record_path, &record)
        .with_context(|| format!("writing {}", record_path.display()))?;
    set_mode(&record_path, DEFAULT_FILE_MODE)?;

    let mut file_name = format!("{dist_name}-{version}");
    if !build_number.is_empty() {
        file_name.push('-');
        file_name.push_str(build_number);
    }
    file_name.push('-');
    file_name.push_str(&compressed_tag_line(&tags)?);
    file_name.push_str(WHEEL_SUFFIX);

    fs::create_dir_all(dest_dir).with_context(|| format!("creating {}", dest_dir.display()))?;
    let output_path = dest_dir.join(file_name);
    let output = File::create(&output_path)
        .with_context(|| format!("creating {}", output_path.display()))?;
    let mut writer = ZipWriter::new(output);
    for (relative, path) in &files {
        let metadata =
            fs::metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
        let mode = metadata.permissions().mode() & 0o777;
        let options = file_options(mode);
        writer
            .start_file(relative.as_str(), options)
            .with_context(|| format!("adding `{relative}` to {}", output_path.display()))?;
        let mut input = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        io::copy(&mut input, &mut writer)
            .with_context(|| format!("writing `{relative}` to {}", output_path.display()))?;
    }
    writer
        .start_file(record_rel.as_str(), file_options(DEFAULT_FILE_MODE))
        .with_context(|| format!("adding `{record_rel}` to {}", output_path.display()))?;
    writer
        .write_all(record.as_bytes())
        .with_context(|| format!("writing `{record_rel}` to {}", output_path.display()))?;
    writer
        .finish()
        .with_context(|| format!("finishing {}", output_path.display()))?;

    Ok(output_path)
}

/// Compress the `Tag:` entries of a `.dist-info/WHEEL` file into the tag line
/// of a wheel file name, as `wheel pack` computes it: the sorted union of the
/// interpreters, ABIs, and platforms, each joined with dots.
///
/// Backends declare expanded combinations (`Tag: py2-none-any` plus
/// `Tag: py3-none-any` for `py2.py3-none-any`), and joining those with dashes
/// would produce an invalid file name; a wheel file name carries the
/// cross-product form.
fn compressed_tag_line(tags: &[String]) -> Result<String> {
    ensure!(!tags.is_empty(), "a wheel must declare at least one tag");
    let mut interpreters: BTreeSet<&str> = BTreeSet::new();
    let mut abis: BTreeSet<&str> = BTreeSet::new();
    let mut platforms: BTreeSet<&str> = BTreeSet::new();
    for tag in tags {
        let parts: Vec<&str> = tag.split('-').collect();
        ensure!(
            parts.len() == 3,
            "wheel tag `{tag}` must have three dash-separated parts"
        );
        interpreters.insert(parts[0]);
        abis.insert(parts[1]);
        platforms.insert(parts[2]);
    }
    Ok(format!(
        "{}-{}-{}",
        interpreters.into_iter().collect::<Vec<_>>().join("."),
        abis.into_iter().collect::<Vec<_>>().join("."),
        platforms.into_iter().collect::<Vec<_>>().join(".")
    ))
}

/// Write `contents` to `dist_info/name`, creating the `.dist-info` directory
/// if needed.
///
/// `dist_info` may be absolute or relative to `root`. `name` must be a plain
/// file name so it cannot escape the `.dist-info` directory.
pub fn add_dist_info_file(
    root: &Path,
    dist_info: &Path,
    name: &str,
    contents: &[u8],
) -> Result<()> {
    let dist_info = if dist_info.is_absolute() {
        dist_info.to_path_buf()
    } else {
        root.join(dist_info)
    };
    let name_path = Path::new(name);
    let mut components = name_path.components();
    ensure!(
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none(),
        "invalid `.dist-info` file name `{name}`"
    );
    fs::create_dir_all(&dist_info).with_context(|| format!("creating {}", dist_info.display()))?;
    let target = dist_info.join(name_path);
    fs::write(&target, contents).with_context(|| format!("writing {}", target.display()))?;
    Ok(())
}

/// Zip options for a repacked entry.
fn file_options(mode: u32) -> SimpleFileOptions {
    SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(DateTime::default())
        .unix_permissions(mode)
}

/// Find the single `.dist-info` directory and split its name into the
/// distribution name and version.
fn find_dist_info(root: &Path) -> Result<(String, String, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root).with_context(|| format!("reading {}", root.display()))? {
        let entry = entry.with_context(|| format!("reading an entry of {}", root.display()))?;
        if !entry.path().is_dir() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && name.ends_with(DIST_INFO_SUFFIX)
        {
            found.push(name.to_owned());
        }
    }
    found.sort();
    ensure!(
        found.len() == 1,
        "{} must contain exactly one `{DIST_INFO_SUFFIX}` directory, found {}",
        root.display(),
        found.len()
    );
    let name = found.remove(0);
    let stem = name
        .strip_suffix(DIST_INFO_SUFFIX)
        .expect("suffix was checked above");
    let (dist_name, version) = stem
        .split_once('-')
        .with_context(|| format!("invalid `.dist-info` directory name `{name}`"))?;
    ensure!(
        !dist_name.is_empty() && !version.is_empty(),
        "invalid `.dist-info` directory name `{name}`"
    );
    let dist_name = dist_name.to_owned();
    let version = version.to_owned();
    Ok((name, dist_name, version))
}

/// Read the `Tag:` entries from a `.dist-info` directory's `WHEEL` file.
fn read_wheel_tags(dist_info: &Path) -> Result<Vec<String>> {
    let wheel_path = dist_info.join(WHEEL_METADATA_NAME);
    let contents = fs::read_to_string(&wheel_path)
        .with_context(|| format!("reading {}", wheel_path.display()))?;
    let tags: Vec<String> = contents
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case("Tag") {
                let value = value.trim();
                (!value.is_empty()).then(|| value.to_owned())
            } else {
                None
            }
        })
        .collect();
    ensure!(
        !tags.is_empty(),
        "{} has no `Tag:` entries",
        wheel_path.display()
    );
    Ok(tags)
}

/// Collect every file below `directory` as `(forward-slash relative path,
/// absolute path)`.
fn collect_files(directory: &Path, prefix: &str, files: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let mut entries = Vec::new();
    for entry in
        fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))?
    {
        entries
            .push(entry.with_context(|| format!("reading an entry of {}", directory.display()))?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspecting {}", path.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            bail!("{} has a non-UTF-8 file name", path.display());
        };
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if file_type.is_dir() {
            collect_files(&path, &relative, files)?;
        } else {
            files.push((relative, path));
        }
    }
    Ok(())
}

/// Append a `RECORD` field, quoting it per CSV rules when needed.
///
/// Wheel `RECORD` is CSV and the `wheel` packer uses minimal quoting: a path
/// containing a comma, a quote, a carriage return, or a newline is wrapped in
/// double quotes, and embedded quotes are doubled.
fn push_record_field(record: &mut String, field: &str) {
    let needs_quotes = field
        .chars()
        .any(|character| matches!(character, ',' | '"' | '\r' | '\n'));
    if !needs_quotes {
        record.push_str(field);
        return;
    }
    record.push('"');
    for character in field.chars() {
        if character == '"' {
            record.push('"');
        }
        record.push(character);
    }
    record.push('"');
}

/// Encode bytes as unpadded URL-safe base64, as used by wheel `RECORD`.
fn base64_url_nopad(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut encoded = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk[0] as u32;
        let second = chunk.get(1).copied().unwrap_or(0) as u32;
        let third = chunk.get(2).copied().unwrap_or(0) as u32;
        let bits = (first << 16) | (second << 8) | third;
        encoded.push(ALPHABET[((bits >> 18) & 0x3f) as usize] as char);
        encoded.push(ALPHABET[((bits >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            encoded.push(ALPHABET[((bits >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            encoded.push(ALPHABET[(bits & 0x3f) as usize] as char);
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compressed_tag_line_merges_expanded_combinations() {
        // Arrange: setuptools expands `py2.py3-none-any` into two Tag entries,
        // possibly out of order and with duplicates.
        let tags = vec![
            "py3-none-any".to_owned(),
            "py3-none-any".to_owned(),
            "py2-none-any".to_owned(),
        ];

        // Act
        let line = compressed_tag_line(&tags).unwrap();

        // Assert: the file-name form carries the sorted, deduplicated cross
        // product, as `wheel pack` computes it.
        assert_eq!(line, "py2.py3-none-any");
    }

    #[test]
    fn test_compressed_tag_line_keeps_a_single_tag() {
        // Arrange
        let tags = vec!["cp312-cp312-linux_x86_64".to_owned()];

        // Act and assert
        assert_eq!(
            compressed_tag_line(&tags).unwrap(),
            "cp312-cp312-linux_x86_64"
        );
    }

    #[test]
    fn test_compressed_tag_line_rejects_malformed_tags() {
        // Arrange: a tag with too few parts, one with too many, and no tags
        // at all.
        let short = vec!["py2-none".to_owned()];
        let long = vec!["py2-none-any-x".to_owned()];
        let none = Vec::new();

        // Act and assert: the error names the malformed tag.
        let short = compressed_tag_line(&short).unwrap_err().to_string();
        assert!(
            short.contains("must have three dash-separated parts"),
            "unexpected error: {short}"
        );
        assert!(
            compressed_tag_line(&long)
                .unwrap_err()
                .to_string()
                .contains("must have three dash-separated parts")
        );
        assert!(compressed_tag_line(&none).is_err());
    }
}
