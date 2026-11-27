//! Safe extraction of source distribution archives.
//!
//! Every entry path and symlink target is validated before anything is
//! written: `..` components, absolute paths, and symlinks that resolve
//! outside the destination are rejected. Directories are created one
//! component at a time and every existing component is canonicalized, so a
//! chain of symlinks cannot redirect a later write outside the destination.
//! Extraction succeeds only when the archive contains exactly one top-level
//! directory.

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
        // A pax global header is metadata for the entries that follow, not a
        // file. GitHub's tag archives carry one, and the tar reader applies
        // local pax extensions itself.
        if entry.header().entry_type() == EntryType::XGlobalHeader {
            continue;
        }
        let path = entry
            .path()
            .with_context(|| format!("reading an entry path of {}", archive.display()))?
            .into_owned();
        let target = safe_target(dest, &path)?;
        match entry.header().entry_type() {
            EntryType::Directory => {
                create_directories_within(dest, &path, &target)?;
            }
            EntryType::Regular | EntryType::Continuous => {
                let mode = entry.header().mode().unwrap_or(0o644);
                create_parent_within(dest, &path, &target)?;
                remove_symlink_if_present(&target)?;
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
                let parent = create_parent_within(dest, &path, &target)?;
                symlink_stays_within(dest, &parent, &path, &link)?;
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
                create_parent_within(dest, &path, &target)?;
                remove_existing(&target)?;
                let link_target = safe_target(dest, &link)?;
                let link_source = link_target.canonicalize().with_context(|| {
                    format!(
                        "resolving the hard link target `{}` of `{}`",
                        link.display(),
                        path.display()
                    )
                })?;
                ensure!(
                    link_source.starts_with(dest),
                    "archive entry `{}` links to `{}`, which is outside the destination",
                    path.display(),
                    link.display()
                );
                fs::hard_link(&link_source, &target).with_context(|| {
                    format!(
                        "creating hard link `{}` -> `{}`",
                        path.display(),
                        link_source.display()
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
            create_directories_within(dest, &path, &target)?;
        } else if entry.is_symlink() {
            let mut link = String::new();
            entry
                .read_to_string(&mut link)
                .with_context(|| format!("reading the link target of `{name}`"))?;
            let link = PathBuf::from(link);
            let parent = create_parent_within(dest, &path, &target)?;
            symlink_stays_within(dest, &parent, &path, &link)?;
            remove_existing(&target)?;
            std::os::unix::fs::symlink(&link, &target)
                .with_context(|| format!("creating symlink `{name}` -> `{}`", link.display()))?;
        } else {
            let mode = entry.unix_mode().unwrap_or(0o644);
            create_parent_within(dest, &path, &target)?;
            remove_symlink_if_present(&target)?;
            let mut output =
                File::create(&target).with_context(|| format!("creating {}", target.display()))?;
            io::copy(&mut entry, &mut output).with_context(|| format!("extracting `{name}`"))?;
            set_mode(&target, mode & 0o777)?;
        }
    }
    Ok(())
}

/// Resolve `entry` against `dest`, rejecting absolute paths and `..`.
pub(crate) fn safe_target(dest: &Path, entry: &Path) -> Result<PathBuf> {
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

/// Create the parent directories of `target` and return the canonical parent.
pub(crate) fn create_parent_within(dest: &Path, entry: &Path, target: &Path) -> Result<PathBuf> {
    let parent = target.parent().with_context(|| {
        format!(
            "archive entry `{}` has no parent directory",
            entry.display()
        )
    })?;
    create_directories_within(dest, entry, parent)
}

/// Create `directory` and its ancestors below `dest`, component by component.
///
/// Every component that already exists is canonicalized and must resolve
/// inside `dest`, so neither symlinks in the archive nor symlinks already
/// extracted can redirect a later write outside the destination. Returns the
/// canonical directory.
pub(crate) fn create_directories_within(
    dest: &Path,
    entry: &Path,
    directory: &Path,
) -> Result<PathBuf> {
    let relative = directory.strip_prefix(dest).with_context(|| {
        format!(
            "archive entry `{}` escapes the destination directory",
            entry.display()
        )
    })?;
    let mut current = dest.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            bail!("archive entry `{}` has an invalid path", entry.display());
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(_) => {
                let canonical = current
                    .canonicalize()
                    .with_context(|| format!("resolving {}", current.display()))?;
                ensure!(
                    canonical.starts_with(dest),
                    "archive entry `{}` escapes the destination directory",
                    entry.display()
                );
                ensure!(
                    canonical.is_dir(),
                    "archive entry `{}` traverses the non-directory `{}`",
                    entry.display(),
                    current.display()
                );
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .with_context(|| format!("creating {}", current.display()))?;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("inspecting {}", current.display()));
            }
        }
    }
    let canonical = directory
        .canonicalize()
        .with_context(|| format!("resolving {}", directory.display()))?;
    ensure!(
        canonical.starts_with(dest),
        "archive entry `{}` escapes the destination directory",
        entry.display()
    );
    Ok(canonical)
}

/// Reject a symlink whose target would resolve outside `dest`.
///
/// `parent` must be the canonical parent directory of the link. Depth is
/// counted from that real location, not from the alias path in the archive.
pub(crate) fn symlink_stays_within(
    dest: &Path,
    parent: &Path,
    entry: &Path,
    link: &Path,
) -> Result<()> {
    ensure!(
        !link.is_absolute(),
        "archive entry `{}` has an absolute symlink target `{}`",
        entry.display(),
        link.display()
    );
    let mut depth = parent
        .strip_prefix(dest)
        .map(|relative| {
            relative
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .count()
        })
        .unwrap_or_default();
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

/// Remove `target` when it already exists, without following symlinks.
pub(crate) fn remove_existing(target: &Path) -> Result<()> {
    if fs::symlink_metadata(target).is_ok() {
        fs::remove_file(target).with_context(|| format!("removing {}", target.display()))?;
    }
    Ok(())
}

/// Remove `target` when it is a symlink, so a file write never follows it.
pub(crate) fn remove_symlink_if_present(target: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("inspecting {}", target.display()));
        }
    };
    if metadata.file_type().is_symlink() {
        fs::remove_file(target).with_context(|| format!("removing {}", target.display()))?;
    }
    Ok(())
}

/// Apply unix permission bits to `path`.
pub(crate) fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting permissions on {}", path.display()))
}
