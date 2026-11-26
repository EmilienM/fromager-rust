//! Safe extraction of source distribution archives.
//!
//! Every entry path and symlink target is validated before anything is
//! written: `..` components, absolute paths, and symlinks that resolve
//! outside the destination are rejected. Extraction succeeds only when the
//! archive contains exactly one top-level directory.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use tar::EntryType;
use zip::ZipArchive;

/// File extensions extracted as gzip-compressed tar archives.
const TAR_GZ_EXTENSIONS: [&str; 2] = [".tar.gz", ".tgz"];
/// File extension of uncompressed tar archives.
const TAR_EXTENSION: &str = ".tar";
/// File extension of zip archives.
const ZIP_EXTENSION: &str = ".zip";

/// Extract `archive` into `dest` and return its single top-level directory.
///
/// The archive must contain exactly one top-level directory; anything else is
/// rejected. Entries escaping `dest` are rejected with an error naming them.
pub fn unpack_archive(archive: &Path, dest: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    let dest_root = dest
        .canonicalize()
        .with_context(|| format!("resolving {}", dest.display()))?;
    let file_name = archive
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("archive {} has no file name", archive.display()))?
        .to_ascii_lowercase();

    if file_name.ends_with(ZIP_EXTENSION) {
        unpack_zip(archive, &dest_root)?;
    } else if TAR_GZ_EXTENSIONS
        .iter()
        .any(|extension| file_name.ends_with(extension))
    {
        unpack_tar(archive, &dest_root, true)?;
    } else if file_name.ends_with(TAR_EXTENSION) {
        unpack_tar(archive, &dest_root, false)?;
    } else {
        bail!(
            "unsupported archive format for {}; expected a .tar.gz, .tgz, .tar, or .zip archive",
            archive.display()
        );
    }

    single_root(&dest_root)
}

/// Extract a tar archive, optionally gzip-compressed, into `dest`.
fn unpack_tar(archive: &Path, dest: &Path, gzip: bool) -> Result<()> {
    let file = File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let reader: Box<dyn Read> = if gzip {
        Box::new(GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut tar = tar::Archive::new(reader);
    for entry in tar
        .entries()
        .with_context(|| format!("reading {}", archive.display()))?
    {
        let mut entry =
            entry.with_context(|| format!("reading an entry of {}", archive.display()))?;
        let path = entry
            .path()
            .with_context(|| format!("reading an entry path of {}", archive.display()))?
            .into_owned();
        let target = safe_target(dest, &path)?;
        match entry.header().entry_type() {
            EntryType::Directory => {
                fs::create_dir_all(&target)
                    .with_context(|| format!("creating {}", target.display()))?;
            }
            EntryType::Regular | EntryType::Continuous => {
                let mode = entry.header().mode().unwrap_or(0o644);
                create_parent(&target)?;
                let mut output = File::create(&target)
                    .with_context(|| format!("creating {}", target.display()))?;
                io::copy(&mut entry, &mut output)
                    .with_context(|| format!("extracting `{}`", path.display()))?;
                set_mode(&target, mode & 0o777)?;
            }
            EntryType::Symlink => {
                let link = entry
                    .link_name()
                    .with_context(|| format!("reading the link target of `{}`", path.display()))?
                    .with_context(|| format!("symlink `{}` has no target", path.display()))?
                    .into_owned();
                symlink_stays_within(dest, &path, &target, &link)?;
                create_parent(&target)?;
                remove_existing(&target)?;
                std::os::unix::fs::symlink(&link, &target).with_context(|| {
                    format!(
                        "creating symlink `{}` -> `{}`",
                        path.display(),
                        link.display()
                    )
                })?;
            }
            EntryType::Link => {
                let link = entry
                    .link_name()
                    .with_context(|| format!("reading the link target of `{}`", path.display()))?
                    .with_context(|| format!("hard link `{}` has no target", path.display()))?
                    .into_owned();
                let link_target = safe_target(dest, &link)?;
                create_parent(&target)?;
                remove_existing(&target)?;
                fs::hard_link(&link_target, &target).with_context(|| {
                    format!(
                        "creating hard link `{}` -> `{}`",
                        path.display(),
                        link_target.display()
                    )
                })?;
            }
            other => bail!(
                "archive entry `{}` has unsupported type {other:?}",
                path.display()
            ),
        }
    }
    Ok(())
}

/// Extract a zip archive into `dest`.
fn unpack_zip(archive: &Path, dest: &Path) -> Result<()> {
    let file = File::open(archive).with_context(|| format!("opening {}", archive.display()))?;
    let mut zip = ZipArchive::new(file)
        .with_context(|| format!("reading zip archive {}", archive.display()))?;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .with_context(|| format!("reading entry {index} of {}", archive.display()))?;
        let name = entry
            .name()
            .with_context(|| format!("reading entry {index} name of {}", archive.display()))?
            .into_owned();
        let path = PathBuf::from(&name);
        let target = safe_target(dest, &path)?;
        if entry.is_dir() {
            fs::create_dir_all(&target)
                .with_context(|| format!("creating {}", target.display()))?;
        } else if entry.is_symlink() {
            let mut link = String::new();
            entry
                .read_to_string(&mut link)
                .with_context(|| format!("reading the link target of `{name}`"))?;
            let link = PathBuf::from(link);
            symlink_stays_within(dest, &path, &target, &link)?;
            create_parent(&target)?;
            remove_existing(&target)?;
            std::os::unix::fs::symlink(&link, &target)
                .with_context(|| format!("creating symlink `{name}` -> `{}`", link.display()))?;
        } else {
            let mode = entry.unix_mode().unwrap_or(0o644);
            create_parent(&target)?;
            let mut output =
                File::create(&target).with_context(|| format!("creating {}", target.display()))?;
            io::copy(&mut entry, &mut output).with_context(|| format!("extracting `{name}`"))?;
            set_mode(&target, mode & 0o777)?;
        }
    }
    Ok(())
}

/// Resolve `entry` against `dest`, rejecting absolute paths and `..`.
fn safe_target(dest: &Path, entry: &Path) -> Result<PathBuf> {
    let mut target = dest.to_path_buf();
    for component in entry.components() {
        match component {
            Component::Normal(part) => target.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => bail!(
                "archive entry `{}` escapes the destination directory",
                entry.display()
            ),
        }
    }
    ensure!(
        target != dest,
        "archive entry `{}` has an empty path",
        entry.display()
    );
    Ok(target)
}

/// Reject a symlink whose target would resolve outside `dest`.
fn symlink_stays_within(dest: &Path, entry: &Path, target: &Path, link: &Path) -> Result<()> {
    ensure!(
        !link.is_absolute(),
        "archive entry `{}` has an absolute symlink target `{}`",
        entry.display(),
        link.display()
    );
    // Depth of the symlink's parent below dest, then walk the link target.
    let mut depth = target
        .strip_prefix(dest)
        .map(|relative| {
            relative
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .count()
        })
        .unwrap_or_default()
        .saturating_sub(1);
    for component in link.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                ensure!(
                    depth > 0,
                    "archive entry `{}` has a symlink target `{}` escaping the destination",
                    entry.display(),
                    link.display()
                );
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => bail!(
                "archive entry `{}` has an invalid symlink target `{}`",
                entry.display(),
                link.display()
            ),
        }
    }
    Ok(())
}

/// Return the archive's single top-level directory.
fn single_root(dest: &Path) -> Result<PathBuf> {
    let mut roots = Vec::new();
    for entry in
        fs::read_dir(dest).with_context(|| format!("reading directory {}", dest.display()))?
    {
        roots.push(entry?.path());
    }
    roots.sort();
    ensure!(!roots.is_empty(), "archive is empty");
    if roots.len() > 1 {
        let names: Vec<String> = roots
            .iter()
            .map(|root| {
                root.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        bail!(
            "archive must contain exactly one top-level directory, found: {}",
            names.join(", ")
        );
    }
    let root = roots.remove(0);
    ensure!(
        root.is_dir(),
        "archive root `{}` is not a directory",
        root.display()
    );
    Ok(root)
}

/// Create the parent directory of `target` when it is missing.
fn create_parent(target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    Ok(())
}

/// Remove `target` when it already exists, without following symlinks.
fn remove_existing(target: &Path) -> Result<()> {
    if fs::symlink_metadata(target).is_ok() {
        fs::remove_file(target).with_context(|| format!("removing {}", target.display()))?;
    }
    Ok(())
}

/// Apply unix permission bits to `path`.
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting permissions on {}", path.display()))
}
