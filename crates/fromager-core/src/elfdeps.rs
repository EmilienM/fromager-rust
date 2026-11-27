//! ELF dependency metadata for platform wheels.
//!
//! This reimplements the part of the Python `elfdeps` library that fromager
//! uses in `_extra_metadata_elfdeps()`: it walks an unpacked wheel, reads the
//! dynamic section of every ELF file, and records the shared object names the
//! wheel requires (`DT_NEEDED`) and provides (`DT_SONAME`).
//!
//! The output matches `elfdeps.SOInfo`'s display format,
//! `{soname}({version}){marker}`, so one entry is written per line exactly as
//! fromager writes it: for example `libz.so.1()(64bit)` or
//! `libc.so.6(GLIBC_2.34)(64bit)`. The GNU version need (`.gnu.version_r`) and
//! version definition (`.gnu.version_d`) sections are parsed, so entries carry
//! the symbol versions Python elfdeps reports; the marker is `(64bit)` for
//! 64-bit ELF files. Requirements that a library in the same wheel provides
//! are subtracted before writing, mirroring fromager's
//! `requires.difference(provides)`.
//!
//! Only little-endian ELF files are read. Big-endian objects are skipped like
//! any other non-ELF file: the wheels fromager builds for Linux are
//! little-endian.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use regex::Regex;

use crate::wheel::add_dist_info_file;

/// Name of the requires list inside `.dist-info`.
pub const ELF_REQUIRES_FILE: &str = "fromager-elf-requires.txt";
/// Name of the provides list inside `.dist-info`.
pub const ELF_PROVIDES_FILE: &str = "fromager-elf-provides.txt";

/// ELF magic bytes at the start of every ELF file.
const ELF_MAGIC: &[u8] = b"\x7fELF";
/// Offset of `e_ident[EI_CLASS]`.
const EI_CLASS: usize = 4;
/// Offset of `e_ident[EI_DATA]`.
const EI_DATA: usize = 5;
/// `ELFCLASS32` in `e_ident[EI_CLASS]`.
const ELFCLASS32: u8 = 1;
/// `ELFCLASS64` in `e_ident[EI_CLASS]`.
const ELFCLASS64: u8 = 2;
/// `ELFDATA2LSB` in `e_ident[EI_DATA]`.
const ELFDATA2LSB: u8 = 1;
/// `ET_EXEC`: an executable.
const ET_EXEC: u16 = 2;
/// `ET_DYN`: a shared object or position-independent executable.
const ET_DYN: u16 = 3;
/// `EM_ALPHA`: 64-bit alpha traditionally has no `(64bit)` marker.
const EM_ALPHA: u16 = 0x9026;
/// `EM_FAKE_ALPHA`, the value binutils uses for alpha.
const EM_FAKE_ALPHA: u16 = 0x9027;
/// `PT_INTERP`: the program interpreter (dynamic linker) segment.
const PT_INTERP: u32 = 3;
/// `SHT_DYNAMIC`: the dynamic linking information section.
const SHT_DYNAMIC: u32 = 6;
/// `SHT_GNU_VERDEF`: the GNU symbol version definition section.
const SHT_GNU_VERDEF: u32 = 0x6fff_fffd;
/// `SHT_GNU_VERNEED`: the GNU symbol version requirement section.
const SHT_GNU_VERNEED: u32 = 0x6fff_fffe;
/// `VER_FLG_BASE` in `vd_flags`: the definition names the object itself.
const VER_FLG_BASE: u16 = 0x1;
/// Size of an `Elf_Verneed` entry.
const VERNEED_SIZE: usize = 16;
/// Size of an `Elf_Vernaux` entry.
const VERNAUX_SIZE: usize = 16;
/// Size of an `Elf_Verdef` entry.
const VERDEF_SIZE: usize = 20;
/// Size of an `Elf_Verdaux` entry.
const VERDAUX_SIZE: usize = 8;
/// `DT_NULL`: end of the dynamic section.
const DT_NULL: i64 = 0;
/// `DT_NEEDED`: a required shared object name.
const DT_NEEDED: i64 = 1;
/// `DT_HASH`: the legacy hash table tag.
const DT_HASH: i64 = 4;
/// `DT_SONAME`: the shared object name this object provides.
const DT_SONAME: i64 = 14;
/// `DT_DEBUG`: debugger support, present on executables.
const DT_DEBUG: i64 = 21;
/// `DT_GNU_HASH`: the GNU hash table tag.
const DT_GNU_HASH: i64 = 0x6fff_fef5;
/// Dynamic linker name prefixes kept by the `filter_soname` setting.
const LD_PREFIXES: [&str; 4] = ["ld.", "ld-", "ld64.", "ld64-"];

/// One shared object, formatted like `elfdeps.SOInfo`.
///
/// The display format is `{soname}({version}){marker}`. The version
/// parentheses are always present even when no symbol version applies, and
/// the marker is `(64bit)` for 64-bit ELF files and empty otherwise. Field
/// order is the sort order used by fromager's `sorted(requires)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SoInfo {
    /// Shared object name, e.g. `libz.so.1`.
    pub soname: String,
    /// Symbol version, e.g. `GLIBC_2.34`; empty when unknown.
    pub version: String,
    /// Architecture marker, `(64bit)` or empty.
    pub marker: String,
}

impl fmt::Display for SoInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}({}){}",
            self.soname, self.version, self.marker
        )
    }
}

/// Shared object dependencies discovered in a directory tree.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ElfDependencies {
    /// Shared object names the analyzed files require.
    pub requires: BTreeSet<SoInfo>,
    /// Shared object names the analyzed files provide.
    pub provides: BTreeSet<SoInfo>,
}

impl ElfDependencies {
    /// Analyze every ELF file under `root`.
    ///
    /// Files that only look like shared objects, or that fail to parse, are
    /// skipped, mirroring `elfdeps.analyze_dirtree()`.
    pub fn from_dirtree(root: &Path) -> Self {
        let mut dependencies = Self::default();
        let mut files = Vec::new();
        collect_candidates(root, &mut files);
        for path in files {
            dependencies.add_file(&path);
        }
        dependencies
    }

    /// Write the non-empty metadata files into `dist_info`.
    ///
    /// The requires file lists requirements that no file in the tree
    /// provides; the provides file lists every provided name. Both are sorted
    /// and one entry per line. A file is not created when its list is empty.
    pub fn write(&self, root: &Path, dist_info: &Path) -> Result<()> {
        let missing: Vec<&SoInfo> = self.requires.difference(&self.provides).collect();
        if !missing.is_empty() {
            add_dist_info_file(
                root,
                dist_info,
                ELF_REQUIRES_FILE,
                render(missing).as_bytes(),
            )
            .with_context(|| format!("writing {ELF_REQUIRES_FILE}"))?;
        }
        if !self.provides.is_empty() {
            add_dist_info_file(
                root,
                dist_info,
                ELF_PROVIDES_FILE,
                render(&self.provides).as_bytes(),
            )
            .with_context(|| format!("writing {ELF_PROVIDES_FILE}"))?;
        }
        Ok(())
    }

    /// Add the requirements and provides of one candidate file.
    fn add_file(&mut self, path: &Path) {
        let Some(facts) = analyze_file(path) else {
            return;
        };
        // fromager's `gen_requires`: an executable that names an interpreter
        // does not get the synthetic GNU-hash requirement.
        let gen_requires = !facts.has_interp || facts.is_exec;
        if gen_requires && facts.got_gnu_hash && !facts.got_hash {
            self.requires.insert(SoInfo {
                soname: "rtld".to_owned(),
                version: "GNU_HASH".to_owned(),
                marker: String::new(),
            });
        }
        for needed in &facts.needed {
            add_soinfo(&mut self.requires, needed, "", facts.marker);
        }
        // elfdeps reports every vernaux of every verneed entry, each one in
        // addition to the plain `DT_NEEDED` entry; requirements are only
        // generated when the file is not an interpreted non-executable.
        if gen_requires {
            for (soname, version) in &facts.verneed {
                add_soinfo(&mut self.requires, soname, version, facts.marker);
            }
        }
        // Version definitions add one provide per defined version, whatever
        // the ELF type, matching `elfdeps.process_verdef()`.
        for (soname, version) in &facts.verdef {
            add_soinfo(&mut self.provides, soname, version, facts.marker);
        }
        // Only dynamic shared objects provide their plain name, and
        // `DT_DEBUG` marks an executable-like object even when its type is
        // `ET_DYN`.
        if facts.is_dso && !facts.got_debug {
            let soname = facts.soname.as_deref().unwrap_or(&facts.file_name);
            add_soinfo(&mut self.provides, soname, "", facts.marker);
        }
    }
}

/// Render entries as sorted, one-per-line content.
fn render<'a>(infos: impl IntoIterator<Item = &'a SoInfo>) -> String {
    let mut contents = String::new();
    for info in infos {
        contents.push_str(&info.to_string());
        contents.push('\n');
    }
    contents
}

/// Insert `soname` into `set` unless the `filter_soname` rule drops it.
fn add_soinfo(set: &mut BTreeSet<SoInfo>, soname: &str, version: &str, marker: &str) {
    if skip_soname(soname) {
        return;
    }
    set.insert(SoInfo {
        soname: soname.to_owned(),
        version: version.to_owned(),
        marker: marker.to_owned(),
    });
}

/// The `filter_soname=True` rule of `elfdeps`: keep dynamic linkers and
/// libraries, drop anything else.
///
/// elfdeps also drops names ending with the running interpreter's Python
/// extension suffixes (`.cpython-<version>-<platform>.so`, `.abi3.so`); those
/// names do not start with `lib`, so the prefix rule below drops them too.
fn skip_soname(soname: &str) -> bool {
    if soname.trim().is_empty() {
        return true;
    }
    if !soname.contains(".so") {
        return true;
    }
    if LD_PREFIXES.iter().any(|prefix| soname.starts_with(prefix)) {
        return false;
    }
    !soname.starts_with("lib")
}

/// The dynamic-section facts read from one ELF file.
struct ElfFacts {
    /// Whether `e_type` is `ET_DYN`.
    is_dso: bool,
    /// Whether the file has any executable permission bit.
    is_exec: bool,
    /// Architecture marker, `(64bit)` or empty.
    marker: &'static str,
    /// Whether a `PT_INTERP` program header is present.
    has_interp: bool,
    /// Whether `DT_HASH` is present.
    got_hash: bool,
    /// Whether `DT_GNU_HASH` is present.
    got_gnu_hash: bool,
    /// Whether `DT_DEBUG` is present.
    got_debug: bool,
    /// The `DT_SONAME` value.
    soname: Option<String>,
    /// The `DT_NEEDED` values, in order and possibly duplicated.
    needed: Vec<String>,
    /// Versioned requirements from `.gnu.version_r`, as `(soname, version)`.
    verneed: Vec<(String, String)>,
    /// Versioned provides from `.gnu.version_d`, as `(soname, version)`.
    verdef: Vec<(String, String)>,
    /// The file's base name, used as the fake soname.
    file_name: String,
}

/// A blob's ELF header fields needed to find its tables.
struct Layout {
    phoff: u64,
    phentsize: u16,
    phnum: u16,
    shoff: u64,
    shentsize: u16,
    shnum: u16,
}

/// Analyze one candidate file, returning `None` when it is not a readable
/// little-endian `ET_DYN`/`ET_EXEC` ELF file.
fn analyze_file(path: &Path) -> Option<ElfFacts> {
    let file_name = path.file_name()?.to_str()?.to_owned();
    let mut file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let file_len = metadata.len();
    let is_exec = metadata.permissions().mode() & 0o111 != 0;

    let mut raw_header = [0u8; 64];
    let header_len = raw_header.len().min(usize::try_from(file_len).ok()?);
    file.read_exact(&mut raw_header[..header_len]).ok()?;
    // Bound every header read by the bytes actually read, so a truncated file
    // cannot be parsed from the zero padding.
    let header = &raw_header[..header_len];
    if header.get(..ELF_MAGIC.len())? != ELF_MAGIC {
        return None;
    }
    let is64 = match *header.get(EI_CLASS)? {
        ELFCLASS64 => true,
        ELFCLASS32 => false,
        _ => return None,
    };
    if *header.get(EI_DATA)? != ELFDATA2LSB {
        return None;
    }
    let e_type = read_u16(header, 16)?;
    if e_type != ET_DYN && e_type != ET_EXEC {
        return None;
    }
    let e_machine = read_u16(header, 18)?;
    let marker = if is64 && e_machine != EM_ALPHA && e_machine != EM_FAKE_ALPHA {
        "(64bit)"
    } else {
        ""
    };
    let layout = read_layout(header, is64)?;

    let has_interp = read_interp(&mut file, file_len, &layout, is64)?;

    let mut facts = ElfFacts {
        is_dso: e_type == ET_DYN,
        is_exec,
        marker,
        has_interp,
        got_hash: false,
        got_gnu_hash: false,
        got_debug: false,
        soname: None,
        needed: Vec::new(),
        verneed: Vec::new(),
        verdef: Vec::new(),
        file_name,
    };
    read_sections(&mut file, file_len, &layout, is64, &mut facts)?;
    Some(facts)
}

/// Read the header fields that locate the program and section header tables.
fn read_layout(header: &[u8], is64: bool) -> Option<Layout> {
    let layout = if is64 {
        Layout {
            phoff: read_u64(header, 0x20)?,
            phentsize: read_u16(header, 0x36)?,
            phnum: read_u16(header, 0x38)?,
            shoff: read_u64(header, 0x28)?,
            shentsize: read_u16(header, 0x3a)?,
            shnum: read_u16(header, 0x3c)?,
        }
    } else {
        Layout {
            phoff: u64::from(read_u32(header, 0x1c)?),
            phentsize: read_u16(header, 0x2a)?,
            phnum: read_u16(header, 0x2c)?,
            shoff: u64::from(read_u32(header, 0x20)?),
            shentsize: read_u16(header, 0x2e)?,
            shnum: read_u16(header, 0x30)?,
        }
    };
    Some(layout)
}

/// Whether the file has a `PT_INTERP` segment.
fn read_interp(file: &mut File, file_len: u64, layout: &Layout, is64: bool) -> Option<bool> {
    let expected = if is64 { 56 } else { 32 };
    if layout.phoff == 0 || layout.phnum == 0 {
        return Some(false);
    }
    if usize::from(layout.phentsize) < expected {
        return None;
    }
    let size = u64::from(layout.phnum).checked_mul(u64::from(layout.phentsize))?;
    let table = read_at(file, file_len, layout.phoff, size)?;
    for entry in table.chunks_exact(usize::from(layout.phentsize)) {
        if read_u32(entry, 0)? != PT_INTERP {
            continue;
        }
        let file_size = if is64 {
            read_u64(entry, 32)?
        } else {
            u64::from(read_u32(entry, 16)?)
        };
        if file_size > 0 {
            return Some(true);
        }
    }
    Some(false)
}

/// Read the dynamic section and the GNU symbol version tables into `facts`.
///
/// The version tables are parsed by section type, like `elfdeps` does, not by
/// following the `DT_VERNEED`/`DT_VERDEF` dynamic tags.
fn read_sections(
    file: &mut File,
    file_len: u64,
    layout: &Layout,
    is64: bool,
    facts: &mut ElfFacts,
) -> Option<()> {
    let expected_shdr = if is64 { 64 } else { 40 };
    if layout.shoff == 0 || layout.shnum == 0 {
        return Some(());
    }
    if usize::from(layout.shentsize) < expected_shdr {
        return None;
    }
    let stride = usize::from(layout.shentsize);
    let size = u64::from(layout.shnum).checked_mul(u64::from(layout.shentsize))?;
    let sections = read_at(file, file_len, layout.shoff, size)?;
    for index in 0..usize::from(layout.shnum) {
        let start = index * stride;
        let header = sections.get(start..start + expected_shdr)?;
        let kind = read_u32(header, 4)?;
        if !matches!(kind, SHT_DYNAMIC | SHT_GNU_VERNEED | SHT_GNU_VERDEF) {
            continue;
        }
        let offset = if is64 {
            read_u64(header, 24)?
        } else {
            u64::from(read_u32(header, 16)?)
        };
        let size = if is64 {
            read_u64(header, 32)?
        } else {
            u64::from(read_u32(header, 20)?)
        };
        let link = if is64 {
            read_u32(header, 40)?
        } else {
            read_u32(header, 24)?
        };
        let Some(strtab) = read_string_table(file, file_len, &sections, layout, is64, link)? else {
            continue;
        };
        let data = read_at(file, file_len, offset, size)?;
        match kind {
            SHT_DYNAMIC => process_dynamic(&data, is64, &strtab, facts),
            SHT_GNU_VERNEED => process_verneed(&data, &strtab, facts)?,
            SHT_GNU_VERDEF => process_verdef(&data, &strtab, facts)?,
            _ => {}
        }
    }
    Some(())
}

/// Read the string table referenced by a dynamic section's `sh_link`.
fn read_string_table(
    file: &mut File,
    file_len: u64,
    sections: &[u8],
    layout: &Layout,
    is64: bool,
    link: u32,
) -> Option<Option<Vec<u8>>> {
    let index = usize::try_from(link).ok()?;
    if index >= usize::from(layout.shnum) {
        return Some(None);
    }
    let expected_shdr = if is64 { 64 } else { 40 };
    let start = index * usize::from(layout.shentsize);
    let header = sections.get(start..start + expected_shdr)?;
    let offset = if is64 {
        read_u64(header, 24)?
    } else {
        u64::from(read_u32(header, 16)?)
    };
    let size = if is64 {
        read_u64(header, 32)?
    } else {
        u64::from(read_u32(header, 20)?)
    };
    Some(Some(read_at(file, file_len, offset, size)?))
}

/// Interpret the entries of one dynamic section.
fn process_dynamic(entries: &[u8], is64: bool, dynstr: &[u8], facts: &mut ElfFacts) {
    let entry_size = if is64 { 16 } else { 8 };
    for entry in entries.chunks_exact(entry_size) {
        let tag = if is64 {
            read_i64(entry, 0)
        } else {
            read_i32(entry, 0).map(i64::from)
        };
        let value = if is64 {
            read_u64(entry, 8)
        } else {
            read_u32(entry, 4).map(u64::from)
        };
        let (Some(tag), Some(value)) = (tag, value) else {
            return;
        };
        match tag {
            DT_NULL => return,
            DT_HASH => facts.got_hash = true,
            DT_GNU_HASH => facts.got_gnu_hash = true,
            DT_DEBUG => facts.got_debug = true,
            DT_SONAME => {
                if let Some(soname) = dynstr_string(dynstr, value) {
                    facts.soname = Some(soname);
                }
            }
            DT_NEEDED => {
                if let Some(needed) = dynstr_string(dynstr, value) {
                    facts.needed.push(needed);
                }
            }
            _ => {}
        }
    }
}

/// Interpret one `.gnu.version_r` section.
///
/// Each `verneed` entry names the required SONAME (`vn_file`) and links a
/// chain of `vernaux` entries, one per symbol version. Every named version is
/// recorded, matching `elfdeps.process_verneed()`.
fn process_verneed(data: &[u8], strtab: &[u8], facts: &mut ElfFacts) -> Option<()> {
    let mut offset = 0usize;
    loop {
        let end = offset.checked_add(VERNEED_SIZE)?;
        let entry = data.get(offset..end)?;
        let count = read_u16(entry, 2)?;
        let file = read_u32(entry, 4)?;
        let aux = read_u32(entry, 8)?;
        let next = read_u32(entry, 12)?;
        let soname = dynstr_string(strtab, u64::from(file));
        let mut aux_offset = offset.checked_add(usize::try_from(aux).ok()?)?;
        for _ in 0..count {
            let end = aux_offset.checked_add(VERNAUX_SIZE)?;
            let vernaux = data.get(aux_offset..end)?;
            let name = read_u32(vernaux, 8)?;
            let aux_next = read_u32(vernaux, 12)?;
            if let (Some(soname), Some(version)) = (&soname, dynstr_string(strtab, u64::from(name)))
                && !version.is_empty()
            {
                facts.verneed.push((soname.clone(), version));
            }
            if aux_next == 0 {
                break;
            }
            aux_offset = aux_offset.checked_add(usize::try_from(aux_next).ok()?)?;
        }
        if next == 0 {
            break;
        }
        offset = offset.checked_add(usize::try_from(next).ok()?)?;
    }
    Some(())
}

/// Interpret one `.gnu.version_d` section.
///
/// The `VER_FLG_BASE` definition names the object; each following definition
/// adds one provided version under that name, matching
/// `elfdeps.process_verdef()`.
fn process_verdef(data: &[u8], strtab: &[u8], facts: &mut ElfFacts) -> Option<()> {
    let mut offset = 0usize;
    let mut soname: Option<String> = None;
    loop {
        let end = offset.checked_add(VERDEF_SIZE)?;
        let entry = data.get(offset..end)?;
        let flags = read_u16(entry, 2)?;
        let count = read_u16(entry, 6)?;
        let aux = read_u32(entry, 12)?;
        let next = read_u32(entry, 16)?;
        let mut aux_offset = offset.checked_add(usize::try_from(aux).ok()?)?;
        for _ in 0..count {
            let end = aux_offset.checked_add(VERDAUX_SIZE)?;
            let verdaux = data.get(aux_offset..end)?;
            let name = read_u32(verdaux, 0)?;
            let aux_next = read_u32(verdaux, 4)?;
            match dynstr_string(strtab, u64::from(name)) {
                Some(name) if !name.is_empty() => {
                    if flags & VER_FLG_BASE != 0 {
                        soname = Some(name);
                    } else if let Some(base) = &soname {
                        facts.verdef.push((base.clone(), name));
                    }
                }
                _ => break,
            }
            if aux_next == 0 {
                break;
            }
            aux_offset = aux_offset.checked_add(usize::try_from(aux_next).ok()?)?;
        }
        if next == 0 {
            break;
        }
        offset = offset.checked_add(usize::try_from(next).ok()?)?;
    }
    Some(())
}

/// Read a NUL-terminated string out of a dynamic string table.
fn dynstr_string(table: &[u8], offset: u64) -> Option<String> {
    let offset = usize::try_from(offset).ok()?;
    let rest = table.get(offset..)?;
    let end = rest.iter().position(|byte| *byte == 0)?;
    Some(String::from_utf8_lossy(&rest[..end]).into_owned())
}

/// Read `size` bytes at `offset`, failing when the range leaves the file.
fn read_at(file: &mut File, file_len: u64, offset: u64, size: u64) -> Option<Vec<u8>> {
    let end = offset.checked_add(size)?;
    if end > file_len {
        return None;
    }
    let size = usize::try_from(size).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut data = vec![0u8; size];
    file.read_exact(&mut data).ok()?;
    Some(data)
}

/// Collect every file that `elfdeps` would try to parse.
///
/// Non-regular files (symlinks, directories, and special files) are skipped.
fn collect_candidates(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            collect_candidates(&path, files);
        } else if file_type.is_file() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let mode = metadata.permissions().mode();
            if is_ignored_suffix(&path) {
                continue;
            }
            if mode & 0o111 != 0 || is_shared_object_name(&path) {
                files.push(path);
            }
        }
    }
}

/// File suffixes elfdeps never analyzes.
fn is_ignored_suffix(path: &Path) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| matches!(ext, "py" | "md" | "rst" | "sh" | "txt"))
}

/// Whether the file name looks like a shared object, mirroring
/// `elfdeps.is_so_candidate()`.
fn is_shared_object_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if name.ends_with(".so") {
        return true;
    }
    lib_re().is_match(name)
}

/// The shared library name pattern of `elfdeps._fileinfo.LIB_RE`.
fn lib_re() -> &'static Regex {
    static LIB_RE: OnceLock<Regex> = OnceLock::new();
    LIB_RE.get_or_init(|| {
        Regex::new(r"^(lib|ld(?:64)?[.-])\w.*\.so(?:\.([\d.]+))?$")
            .expect("the shared object name pattern is valid")
    })
}

fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    Some(u16::from_le_bytes(data.get(offset..end)?.try_into().ok()?))
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    Some(u32::from_le_bytes(data.get(offset..end)?.try_into().ok()?))
}

fn read_u64(data: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    Some(u64::from_le_bytes(data.get(offset..end)?.try_into().ok()?))
}

fn read_i32(data: &[u8], offset: usize) -> Option<i32> {
    let end = offset.checked_add(4)?;
    Some(i32::from_le_bytes(data.get(offset..end)?.try_into().ok()?))
}

fn read_i64(data: &[u8], offset: usize) -> Option<i64> {
    let end = offset.checked_add(8)?;
    Some(i64::from_le_bytes(data.get(offset..end)?.try_into().ok()?))
}

/// Minimal ELF binaries for the tests, assembled byte by byte so the tests
/// need no compiler.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod fixtures {
    use super::{
        SHT_GNU_VERDEF, SHT_GNU_VERNEED, VER_FLG_BASE, VERDAUX_SIZE, VERDEF_SIZE, VERNAUX_SIZE,
        VERNEED_SIZE,
    };

    /// Size of an ELF header.
    const EHDR64: usize = 64;
    /// Size of a 32-bit ELF header.
    const EHDR32: usize = 52;
    /// Size of a 64-bit section header.
    const SHDR64: usize = 64;
    /// Size of a 32-bit section header.
    const SHDR32: usize = 40;
    /// Size of a 64-bit program header.
    const PHDR64: usize = 56;
    /// Size of a 32-bit program header.
    const PHDR32: usize = 32;

    /// Builder for a minimal dynamic ELF file.
    pub(crate) struct ElfBuilder {
        class32: bool,
        e_type: u16,
        machine: u16,
        needed: Vec<String>,
        soname: Option<String>,
        gnu_hash: bool,
        hash: bool,
        debug: bool,
        interp: bool,
        verneeds: Vec<(String, Vec<String>)>,
        verdef: Option<(String, Vec<String>)>,
    }

    impl Default for ElfBuilder {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ElfBuilder {
        /// A 64-bit little-endian `ET_DYN` with no dynamic entries.
        pub(crate) fn new() -> Self {
            Self {
                class32: false,
                e_type: 3,
                machine: 0x3e,
                needed: Vec::new(),
                soname: None,
                gnu_hash: false,
                hash: false,
                debug: false,
                interp: false,
                verneeds: Vec::new(),
                verdef: None,
            }
        }

        /// Make the file a 32-bit `EM_386` object.
        pub(crate) fn class32(mut self) -> Self {
            self.class32 = true;
            self.machine = 3;
            self
        }

        /// Make the file an `ET_EXEC` executable.
        pub(crate) fn exec(mut self) -> Self {
            self.e_type = 2;
            self
        }

        /// Override `e_machine`.
        pub(crate) fn machine(mut self, machine: u16) -> Self {
            self.machine = machine;
            self
        }

        /// Add a `DT_NEEDED` entry.
        pub(crate) fn needed(mut self, name: &str) -> Self {
            self.needed.push(name.to_owned());
            self
        }

        /// Add a `DT_SONAME` entry.
        pub(crate) fn soname(mut self, name: &str) -> Self {
            self.soname = Some(name.to_owned());
            self
        }

        /// Add a `DT_GNU_HASH` entry.
        pub(crate) fn gnu_hash(mut self) -> Self {
            self.gnu_hash = true;
            self
        }

        /// Add a `DT_HASH` entry.
        pub(crate) fn hash(mut self) -> Self {
            self.hash = true;
            self
        }

        /// Add a `DT_DEBUG` entry.
        pub(crate) fn debug(mut self) -> Self {
            self.debug = true;
            self
        }

        /// Add a `PT_INTERP` program header.
        pub(crate) fn interp(mut self) -> Self {
            self.interp = true;
            self
        }

        /// Add a `.gnu.version_r` entry for `soname` with the given symbol
        /// versions, mirroring a `verneed`/`vernaux` table.
        pub(crate) fn verneed(mut self, soname: &str, versions: &[&str]) -> Self {
            self.verneeds.push((
                soname.to_owned(),
                versions
                    .iter()
                    .map(|version| (*version).to_owned())
                    .collect(),
            ));
            self
        }

        /// Add a `.gnu.version_d` section with a `VER_FLG_BASE` definition for
        /// `soname` followed by one definition per version.
        pub(crate) fn verdef(mut self, soname: &str, versions: &[&str]) -> Self {
            self.verdef = Some((
                soname.to_owned(),
                versions
                    .iter()
                    .map(|version| (*version).to_owned())
                    .collect(),
            ));
            self
        }

        /// Build a `.gnu.version_r` payload, interning its strings into
        /// `dynstr`. Each entry is a `verneed` header followed by one
        /// `vernaux` per version.
        fn build_verneed(&self, dynstr: &mut Vec<u8>, mut index: u16) -> Option<Vec<u8>> {
            if self.verneeds.is_empty() {
                return None;
            }
            let specs: Vec<(u64, Vec<u64>)> = self
                .verneeds
                .iter()
                .map(|(soname, versions)| {
                    let soname = intern(dynstr, soname);
                    let versions = versions
                        .iter()
                        .map(|version| intern(dynstr, version))
                        .collect();
                    (soname, versions)
                })
                .collect();
            let mut data = Vec::new();
            for (position, (soname, versions)) in specs.iter().enumerate() {
                let aux_size = VERNAUX_SIZE * versions.len();
                let base = data.len();
                data.resize(base + VERNEED_SIZE + aux_size, 0);
                let next = if position + 1 == specs.len() {
                    0
                } else {
                    (VERNEED_SIZE + aux_size) as u32
                };
                put_u16(&mut data, base, 1);
                put_u16(&mut data, base + 2, versions.len() as u16);
                put_u32(&mut data, base + 4, *soname as u32);
                put_u32(&mut data, base + 8, VERNEED_SIZE as u32);
                put_u32(&mut data, base + 12, next);
                for (position, version) in versions.iter().enumerate() {
                    let aux = base + VERNEED_SIZE + position * VERNAUX_SIZE;
                    let next = if position + 1 == versions.len() {
                        0
                    } else {
                        VERNAUX_SIZE as u32
                    };
                    put_u32(&mut data, aux, 0);
                    put_u16(&mut data, aux + 4, 0);
                    put_u16(&mut data, aux + 6, index);
                    put_u32(&mut data, aux + 8, *version as u32);
                    put_u32(&mut data, aux + 12, next);
                    index += 1;
                }
            }
            Some(data)
        }

        /// Build a `.gnu.version_d` payload, interning its strings into
        /// `dynstr`. The first definition is `VER_FLG_BASE` and names the
        /// object; each version follows in its own definition.
        fn build_verdef(&self, dynstr: &mut Vec<u8>) -> Option<Vec<u8>> {
            let (soname, versions) = self.verdef.as_ref()?;
            let soname = intern(dynstr, soname);
            let versions: Vec<u64> = versions
                .iter()
                .map(|version| intern(dynstr, version))
                .collect();
            let count = 1 + versions.len();
            let mut data = vec![0u8; count * (VERDEF_SIZE + VERDAUX_SIZE)];
            for position in 0..count {
                let base = position * (VERDEF_SIZE + VERDAUX_SIZE);
                let (flags, index, name) = if position == 0 {
                    (VER_FLG_BASE, 1u16, soname)
                } else {
                    (0, position as u16 + 1, versions[position - 1])
                };
                let next = if position + 1 == count {
                    0
                } else {
                    (VERDEF_SIZE + VERDAUX_SIZE) as u32
                };
                put_u16(&mut data, base, 1);
                put_u16(&mut data, base + 2, flags);
                put_u16(&mut data, base + 4, index);
                put_u16(&mut data, base + 6, 1);
                put_u32(&mut data, base + 8, 0);
                put_u32(&mut data, base + 12, VERDEF_SIZE as u32);
                put_u32(&mut data, base + 16, next);
                put_u32(&mut data, base + VERDEF_SIZE, name as u32);
                put_u32(&mut data, base + VERDEF_SIZE + 4, 0);
            }
            Some(data)
        }

        /// Assemble the file.
        pub(crate) fn build(&self) -> Vec<u8> {
            let (ehsize, shentsize, phentsize, dynent) = if self.class32 {
                (EHDR32, SHDR32, PHDR32, 8)
            } else {
                (EHDR64, SHDR64, PHDR64, 16)
            };

            let mut dynstr = vec![0];
            let mut entries: Vec<(i64, u64)> = Vec::new();
            for needed in &self.needed {
                let offset = intern(&mut dynstr, needed);
                entries.push((1, offset));
            }
            if let Some(soname) = &self.soname {
                let offset = intern(&mut dynstr, soname);
                entries.push((14, offset));
            }
            if self.hash {
                entries.push((4, 0));
            }
            if self.gnu_hash {
                entries.push((0x6fff_fef5, 0));
            }
            if self.debug {
                entries.push((21, 0));
            }
            entries.push((0, 0));

            let interp = if self.interp {
                let name = if self.class32 {
                    "/lib/ld-linux.so.2"
                } else {
                    "/lib64/ld-linux-x86-64.so.2"
                };
                let offset = intern(&mut dynstr, name);
                Some((offset, name.len() as u64 + 1))
            } else {
                None
            };

            // Build the GNU version tables. They intern their strings into
            // `.dynstr` before the layout is computed.
            let verdef = self.build_verdef(&mut dynstr);
            let verneed_start = 2 + self
                .verdef
                .as_ref()
                .map_or(0, |(_, versions)| versions.len() as u16);
            let verneed = self.build_verneed(&mut dynstr, verneed_start);

            let mut shstrtab = vec![0];
            let dynstr_name = intern(&mut shstrtab, ".dynstr");
            let dynamic_name = intern(&mut shstrtab, ".dynamic");
            let shstrtab_name = intern(&mut shstrtab, ".shstrtab");
            let verneed_name = verneed
                .as_ref()
                .map(|_| intern(&mut shstrtab, ".gnu.version_r"));
            let verdef_name = verdef
                .as_ref()
                .map(|_| intern(&mut shstrtab, ".gnu.version_d"));

            let phnum = if interp.is_some() { 2 } else { 1 };
            let phoff = align8(ehsize);
            let mut cursor = phoff + phnum * phentsize;
            let dynstr_offset = align8(cursor);
            cursor = dynstr_offset + dynstr.len();
            let dynamic_offset = align8(cursor);
            let dynamic_size = entries.len() * dynent;
            cursor = dynamic_offset + dynamic_size;
            let mut verneed_offset = None;
            if let Some(data) = &verneed {
                let offset = align8(cursor);
                cursor = offset + data.len();
                verneed_offset = Some(offset);
            }
            let mut verdef_offset = None;
            if let Some(data) = &verdef {
                let offset = align8(cursor);
                cursor = offset + data.len();
                verdef_offset = Some(offset);
            }
            let shstrtab_offset = align8(cursor);
            cursor = shstrtab_offset + shstrtab.len();
            let sections_offset = align8(cursor);
            let section_count = 4 + usize::from(verneed.is_some()) + usize::from(verdef.is_some());
            cursor = sections_offset + section_count * shentsize;
            let mut buffer = vec![0u8; align8(cursor)];

            buffer[..4].copy_from_slice(b"\x7fELF");
            buffer[4] = if self.class32 { 1 } else { 2 };
            buffer[5] = 1;
            buffer[6] = 1;
            put_u16(&mut buffer, 16, self.e_type);
            put_u16(&mut buffer, 18, self.machine);
            put_u32(&mut buffer, 20, 1);
            if self.class32 {
                put_u32(&mut buffer, 0x1c, phoff as u32);
                put_u32(&mut buffer, 0x20, sections_offset as u32);
                put_u16(&mut buffer, 0x28, ehsize as u16);
                put_u16(&mut buffer, 0x2a, phentsize as u16);
                put_u16(&mut buffer, 0x2c, phnum as u16);
                put_u16(&mut buffer, 0x2e, shentsize as u16);
                put_u16(&mut buffer, 0x30, section_count as u16);
                put_u16(&mut buffer, 0x32, 3);
            } else {
                put_u64(&mut buffer, 0x20, phoff as u64);
                put_u64(&mut buffer, 0x28, sections_offset as u64);
                put_u16(&mut buffer, 0x34, ehsize as u16);
                put_u16(&mut buffer, 0x36, phentsize as u16);
                put_u16(&mut buffer, 0x38, phnum as u16);
                put_u16(&mut buffer, 0x3a, shentsize as u16);
                put_u16(&mut buffer, 0x3c, section_count as u16);
                put_u16(&mut buffer, 0x3e, 3);
            }

            buffer[dynstr_offset..dynstr_offset + dynstr.len()].copy_from_slice(&dynstr);
            buffer[shstrtab_offset..shstrtab_offset + shstrtab.len()].copy_from_slice(&shstrtab);
            if let (Some(offset), Some(data)) = (verneed_offset, &verneed) {
                buffer[offset..offset + data.len()].copy_from_slice(data);
            }
            if let (Some(offset), Some(data)) = (verdef_offset, &verdef) {
                buffer[offset..offset + data.len()].copy_from_slice(data);
            }

            for (index, (tag, value)) in entries.iter().enumerate() {
                let base = dynamic_offset + index * dynent;
                if self.class32 {
                    put_u32(&mut buffer, base, *tag as u32);
                    put_u32(&mut buffer, base + 4, *value as u32);
                } else {
                    put_u64(&mut buffer, base, *tag as u64);
                    put_u64(&mut buffer, base + 8, *value);
                }
            }

            // Program header 0: PT_DYNAMIC, so readelf -d can find the
            // dynamic section.
            let base = phoff;
            if self.class32 {
                put_u32(&mut buffer, base, 2);
                put_u32(&mut buffer, base + 4, dynamic_offset as u32);
                put_u32(&mut buffer, base + 16, dynamic_size as u32);
                put_u32(&mut buffer, base + 20, dynamic_size as u32);
                put_u32(&mut buffer, base + 24, 6);
                put_u32(&mut buffer, base + 28, 8);
            } else {
                put_u32(&mut buffer, base, 2);
                put_u32(&mut buffer, base + 4, 6);
                put_u64(&mut buffer, base + 8, dynamic_offset as u64);
                put_u64(&mut buffer, base + 32, dynamic_size as u64);
                put_u64(&mut buffer, base + 40, dynamic_size as u64);
                put_u64(&mut buffer, base + 48, 8);
            }
            // Optional program header 1: PT_INTERP.
            if let Some((offset, size)) = interp {
                let file_offset = dynstr_offset as u64 + offset;
                let base = phoff + phentsize;
                if self.class32 {
                    put_u32(&mut buffer, base, 3);
                    put_u32(&mut buffer, base + 4, file_offset as u32);
                    put_u32(&mut buffer, base + 16, size as u32);
                    put_u32(&mut buffer, base + 20, size as u32);
                    put_u32(&mut buffer, base + 24, 4);
                    put_u32(&mut buffer, base + 28, 1);
                } else {
                    put_u32(&mut buffer, base, 3);
                    put_u32(&mut buffer, base + 4, 4);
                    put_u64(&mut buffer, base + 8, file_offset);
                    put_u64(&mut buffer, base + 32, size);
                    put_u64(&mut buffer, base + 40, size);
                    put_u64(&mut buffer, base + 48, 1);
                }
            }

            let mut sections = vec![
                Section {
                    name: dynstr_name as u32,
                    kind: 3,
                    flags: 0,
                    offset: dynstr_offset as u64,
                    size: dynstr.len() as u64,
                    link: 0,
                    info: 0,
                    align: 1,
                    entsize: 0,
                },
                Section {
                    name: dynamic_name as u32,
                    kind: 6,
                    flags: 2,
                    offset: dynamic_offset as u64,
                    size: (entries.len() * dynent) as u64,
                    link: 1,
                    info: 0,
                    align: 8,
                    entsize: dynent as u64,
                },
                Section {
                    name: shstrtab_name as u32,
                    kind: 3,
                    flags: 0,
                    offset: shstrtab_offset as u64,
                    size: shstrtab.len() as u64,
                    link: 0,
                    info: 0,
                    align: 1,
                    entsize: 0,
                },
            ];
            if let (Some(name), Some(offset), Some(data)) = (verneed_name, verneed_offset, &verneed)
            {
                sections.push(Section {
                    name: name as u32,
                    kind: SHT_GNU_VERNEED,
                    flags: 2,
                    offset: offset as u64,
                    size: data.len() as u64,
                    link: 1,
                    info: self.verneeds.len() as u32,
                    align: 4,
                    entsize: 0,
                });
            }
            if let (Some(name), Some(offset), Some(data)) = (verdef_name, verdef_offset, &verdef) {
                let entries = 1 + self
                    .verdef
                    .as_ref()
                    .map_or(0, |(_, versions)| versions.len());
                sections.push(Section {
                    name: name as u32,
                    kind: SHT_GNU_VERDEF,
                    flags: 2,
                    offset: offset as u64,
                    size: data.len() as u64,
                    link: 1,
                    info: entries as u32,
                    align: 4,
                    entsize: 0,
                });
            }
            for (index, section) in sections.iter().enumerate() {
                put_section(
                    &mut buffer,
                    sections_offset + (index + 1) * shentsize,
                    self.class32,
                    section,
                );
            }

            buffer
        }
    }

    /// One section header to write.
    struct Section {
        name: u32,
        kind: u32,
        flags: u64,
        offset: u64,
        size: u64,
        link: u32,
        info: u32,
        align: u64,
        entsize: u64,
    }

    fn put_section(buffer: &mut [u8], base: usize, class32: bool, section: &Section) {
        put_u32(buffer, base, section.name);
        put_u32(buffer, base + 4, section.kind);
        if class32 {
            put_u32(buffer, base + 8, section.flags as u32);
            put_u32(buffer, base + 16, section.offset as u32);
            put_u32(buffer, base + 20, section.size as u32);
            put_u32(buffer, base + 24, section.link);
            put_u32(buffer, base + 28, section.info);
            put_u32(buffer, base + 32, section.align as u32);
            put_u32(buffer, base + 36, section.entsize as u32);
        } else {
            put_u64(buffer, base + 8, section.flags);
            put_u64(buffer, base + 24, section.offset);
            put_u64(buffer, base + 32, section.size);
            put_u32(buffer, base + 40, section.link);
            put_u32(buffer, base + 44, section.info);
            put_u64(buffer, base + 48, section.align);
            put_u64(buffer, base + 56, section.entsize);
        }
    }

    fn intern(dynstr: &mut Vec<u8>, text: &str) -> u64 {
        let offset = dynstr.len() as u64;
        dynstr.extend_from_slice(text.as_bytes());
        dynstr.push(0);
        offset
    }

    fn align8(value: usize) -> usize {
        (value + 7) & !7
    }

    fn put_u16(buffer: &mut [u8], offset: usize, value: u16) {
        buffer[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(buffer: &mut [u8], offset: usize, value: u32) {
        buffer[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(buffer: &mut [u8], offset: usize, value: u64) {
        buffer[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::fixtures::ElfBuilder;
    use super::*;

    fn tempdir() -> TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write(root: &Path, relative: &str, contents: &[u8]) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn info(soname: &str, version: &str, marker: &str) -> SoInfo {
        SoInfo {
            soname: soname.to_owned(),
            version: version.to_owned(),
            marker: marker.to_owned(),
        }
    }

    fn so(soname: &str) -> SoInfo {
        info(soname, "", "(64bit)")
    }

    fn set_executable(path: &Path) {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn metadata(root: &Path, name: &str) -> Option<String> {
        fs::read_to_string(root.join("pkg-1.0.0.dist-info").join(name)).ok()
    }

    #[test]
    fn test_soinfo_display_matches_elfdeps_format() {
        assert_eq!(
            info("libc.so.6", "GLIBC_2.34", "(64bit)").to_string(),
            "libc.so.6(GLIBC_2.34)(64bit)"
        );
        assert_eq!(so("libc.so.6").to_string(), "libc.so.6()(64bit)");
        assert_eq!(info("rtld", "GNU_HASH", "").to_string(), "rtld(GNU_HASH)");
    }

    #[test]
    fn test_analyze_file_reads_needed_and_soname() {
        // Arrange
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .needed("libbar.so.2")
                .needed("libc.so.6")
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(dependencies.provides, BTreeSet::from([so("libfoo.so.1")]));
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([so("libbar.so.2"), so("libc.so.6")])
        );
    }

    #[test]
    fn test_verneed_adds_versioned_requirements() {
        // Arrange: two GLIBC versions required from one SONAME. This is the
        // output Python elfdeps produces: the unversioned DT_NEEDED entry
        // plus one entry per vernaux.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .needed("libc.so.6")
                .verneed("libc.so.6", &["GLIBC_2.17", "GLIBC_2.34"])
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([
                so("libc.so.6"),
                info("libc.so.6", "GLIBC_2.17", "(64bit)"),
                info("libc.so.6", "GLIBC_2.34", "(64bit)"),
            ])
        );
        assert_eq!(dependencies.provides, BTreeSet::from([so("libfoo.so.1")]));
    }

    #[test]
    fn test_verneed_handles_multiple_sonames() {
        // Arrange: two verneed entries, each with its own versions.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .needed("libc.so.6")
                .needed("libm.so.6")
                .verneed("libc.so.6", &["GLIBC_2.17"])
                .verneed("libm.so.6", &["GLIBC_2.29"])
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([
                so("libc.so.6"),
                info("libc.so.6", "GLIBC_2.17", "(64bit)"),
                so("libm.so.6"),
                info("libm.so.6", "GLIBC_2.29", "(64bit)"),
            ])
        );
    }

    #[test]
    fn test_verdef_adds_versioned_provides() {
        // Arrange: a library defining two symbol versions. Python elfdeps
        // keeps the unversioned DT_SONAME provide and adds one per verdaux.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .verdef("libfoo.so.1", &["VER_1", "VER_2"])
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.provides,
            BTreeSet::from([
                so("libfoo.so.1"),
                info("libfoo.so.1", "VER_1", "(64bit)"),
                info("libfoo.so.1", "VER_2", "(64bit)"),
            ])
        );
        assert!(dependencies.requires.is_empty());
    }

    #[test]
    fn test_unversioned_needed_has_empty_version() {
        // Arrange: libc is needed without a version table entry, libm has one.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .needed("libc.so.6")
                .needed("libm.so.6")
                .verneed("libm.so.6", &["GLIBC_2.29"])
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert: libc keeps an empty version; libm gets both the plain
        // DT_NEEDED entry and its versioned entry, matching Python elfdeps.
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([
                so("libc.so.6"),
                so("libm.so.6"),
                info("libm.so.6", "GLIBC_2.29", "(64bit)"),
            ])
        );
    }

    #[test]
    fn test_verneed_is_skipped_without_gen_requires() {
        // Arrange: an ET_DYN with PT_INTERP and no executable bit never
        // generates requirements from the version table.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libinterp.so.1",
            &ElfBuilder::new()
                .soname("libinterp.so.1")
                .interp()
                .needed("libc.so.6")
                .verneed("libc.so.6", &["GLIBC_2.17"])
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert: only the plain DT_NEEDED entry remains.
        assert_eq!(dependencies.requires, BTreeSet::from([so("libc.so.6")]));
    }

    #[test]
    fn test_32bit_versioned_entries_have_empty_marker() {
        // Arrange
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .class32()
                .soname("libfoo.so.1")
                .needed("libc.so.6")
                .verneed("libc.so.6", &["GLIBC_2.0"])
                .verdef("libfoo.so.1", &["VER_1"])
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([
                info("libc.so.6", "", ""),
                info("libc.so.6", "GLIBC_2.0", ""),
            ])
        );
        assert_eq!(
            dependencies.provides,
            BTreeSet::from([
                info("libfoo.so.1", "", ""),
                info("libfoo.so.1", "VER_1", "")
            ])
        );
    }

    #[test]
    fn test_write_renders_versioned_entries() {
        // Arrange: one library with both a version need and a version
        // definition.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .needed("libc.so.6")
                .verneed("libc.so.6", &["GLIBC_2.17", "GLIBC_2.34"])
                .verdef("libfoo.so.1", &["VER_1"])
                .build(),
        );
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Act
        dependencies
            .write(root.path(), Path::new("pkg-1.0.0.dist-info"))
            .unwrap();

        // Assert
        assert_eq!(
            metadata(root.path(), ELF_REQUIRES_FILE).as_deref(),
            Some(
                "libc.so.6()(64bit)\nlibc.so.6(GLIBC_2.17)(64bit)\nlibc.so.6(GLIBC_2.34)(64bit)\n"
            )
        );
        assert_eq!(
            metadata(root.path(), ELF_PROVIDES_FILE).as_deref(),
            Some("libfoo.so.1()(64bit)\nlibfoo.so.1(VER_1)(64bit)\n")
        );
    }

    #[test]
    fn test_dirtree_subtracts_provides_from_requires() {
        // Arrange: two libraries, one requiring the other.
        let root = tempdir();
        write(
            root.path(),
            "pkg/liba.so.1",
            &ElfBuilder::new()
                .soname("liba.so.1")
                .needed("libb.so.2")
                .needed("libc.so.6")
                .build(),
        );
        write(
            root.path(),
            "pkg/libb.so.2",
            &ElfBuilder::new()
                .soname("libb.so.2")
                .needed("libc.so.6")
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([so("libb.so.2"), so("libc.so.6")])
        );
        assert_eq!(
            dependencies.provides,
            BTreeSet::from([so("liba.so.1"), so("libb.so.2")])
        );
    }

    #[test]
    fn test_non_elf_candidates_are_ignored() {
        // Arrange: a broken .so, a script, and ignored file types.
        let root = tempdir();
        write(root.path(), "pkg/broken.so", b"not an ELF file");
        let script = write(root.path(), "pkg/tool", b"#!/bin/sh\necho hi\n");
        set_executable(&script);
        write(root.path(), "pkg/module.py", &ElfBuilder::new().build());
        write(root.path(), "pkg/README.txt", &ElfBuilder::new().build());

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(dependencies, ElfDependencies::default());
    }

    #[test]
    fn test_write_creates_only_non_empty_files() {
        // Arrange: an executable that only requires a library.
        let root = tempdir();
        let executable = write(
            root.path(),
            "pkg/tool",
            &ElfBuilder::new().exec().needed("libc.so.6").build(),
        );
        set_executable(&executable);
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Act
        dependencies
            .write(root.path(), Path::new("pkg-1.0.0.dist-info"))
            .unwrap();

        // Assert: the requires file exists and the provides file does not.
        assert_eq!(
            metadata(root.path(), ELF_REQUIRES_FILE).as_deref(),
            Some("libc.so.6()(64bit)\n")
        );
        assert_eq!(metadata(root.path(), ELF_PROVIDES_FILE), None);
    }

    #[test]
    fn test_write_skips_everything_when_nothing_was_found() {
        // Arrange
        let root = tempdir();
        let dependencies = ElfDependencies::default();

        // Act
        dependencies
            .write(root.path(), Path::new("pkg-1.0.0.dist-info"))
            .unwrap();

        // Assert
        assert_eq!(metadata(root.path(), ELF_REQUIRES_FILE), None);
        assert_eq!(metadata(root.path(), ELF_PROVIDES_FILE), None);
    }

    #[test]
    fn test_write_sorts_entries() {
        // Arrange: files whose names sort in reverse order.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libz.so.1",
            &ElfBuilder::new()
                .soname("libz.so.1")
                .needed("libzzz.so.1")
                .build(),
        );
        write(
            root.path(),
            "pkg/liba.so.1",
            &ElfBuilder::new()
                .soname("liba.so.1")
                .needed("libaaa.so.1")
                .build(),
        );
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Act
        dependencies
            .write(root.path(), Path::new("pkg-1.0.0.dist-info"))
            .unwrap();

        // Assert
        assert_eq!(
            metadata(root.path(), ELF_REQUIRES_FILE).as_deref(),
            Some("libaaa.so.1()(64bit)\nlibzzz.so.1()(64bit)\n")
        );
        assert_eq!(
            metadata(root.path(), ELF_PROVIDES_FILE).as_deref(),
            Some("liba.so.1()(64bit)\nlibz.so.1()(64bit)\n")
        );
    }

    #[test]
    fn test_filter_soname_keeps_libraries_and_dynamic_linkers() {
        // Arrange: names that the `filter_soname` setting keeps or drops.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .needed("weird.so")
                .needed("not-a-lib.so.3")
                .needed("ld-linux-x86-64.so.2")
                .needed("ld64.so.1")
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([so("ld-linux-x86-64.so.2"), so("ld64.so.1")])
        );
        assert_eq!(dependencies.provides, BTreeSet::from([so("libfoo.so.1")]));
    }

    #[test]
    fn test_python_extension_without_soname_is_not_provided() {
        // Arrange: a Python extension module with no DT_SONAME.
        let root = tempdir();
        write(
            root.path(),
            "pkg/_native.cpython-312-x86_64-linux-gnu.so",
            &ElfBuilder::new().needed("libc.so.6").build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert!(dependencies.provides.is_empty());
        assert_eq!(dependencies.requires, BTreeSet::from([so("libc.so.6")]));
    }

    #[test]
    fn test_fake_soname_from_file_name() {
        // Arrange: a library with no DT_SONAME.
        let root = tempdir();
        write(root.path(), "pkg/libfake.so.3", &ElfBuilder::new().build());

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(dependencies.provides, BTreeSet::from([so("libfake.so.3")]));
        assert!(dependencies.requires.is_empty());
    }

    #[test]
    fn test_gnu_hash_adds_rtld_requirement() {
        // Arrange: a shared object with GNU hash and no legacy hash table.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .gnu_hash()
                .needed("libc.so.6")
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([info("rtld", "GNU_HASH", ""), so("libc.so.6")])
        );
    }

    #[test]
    fn test_dt_hash_suppresses_rtld_requirement() {
        // Arrange: a shared object carrying both hash tables.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .soname("libfoo.so.1")
                .gnu_hash()
                .hash()
                .needed("libc.so.6")
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(dependencies.requires, BTreeSet::from([so("libc.so.6")]));
    }

    #[test]
    fn test_interpreter_suppresses_rtld_for_non_executable_files() {
        // Arrange: an ET_DYN with PT_INTERP but no executable bit.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libinterp.so.1",
            &ElfBuilder::new()
                .soname("libinterp.so.1")
                .interp()
                .gnu_hash()
                .needed("libc.so.6")
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert: DT_NEEDED is still recorded, but not the rtld requirement.
        assert_eq!(dependencies.requires, BTreeSet::from([so("libc.so.6")]));
    }

    #[test]
    fn test_executable_with_interpreter_keeps_rtld_requirement() {
        // Arrange: the same file with the executable bit set.
        let root = tempdir();
        let path = write(
            root.path(),
            "pkg/interp",
            &ElfBuilder::new()
                .exec()
                .interp()
                .gnu_hash()
                .needed("libc.so.6")
                .build(),
        );
        set_executable(&path);

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([info("rtld", "GNU_HASH", ""), so("libc.so.6")])
        );
        assert!(dependencies.provides.is_empty());
    }

    #[test]
    fn test_et_exec_does_not_provide() {
        // Arrange: an executable that names a soname.
        let root = tempdir();
        let executable = write(
            root.path(),
            "pkg/tool",
            &ElfBuilder::new().exec().soname("libfoo.so.1").build(),
        );
        set_executable(&executable);

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert!(dependencies.provides.is_empty());
        assert!(dependencies.requires.is_empty());
    }

    #[test]
    fn test_verdef_provides_even_for_executables() {
        // Arrange: an executable with a version definition and DT_DEBUG.
        let root = tempdir();
        let executable = write(
            root.path(),
            "pkg/tool",
            &ElfBuilder::new()
                .exec()
                .soname("libfoo.so.1")
                .debug()
                .verdef("libfoo.so.1", &["VER_1"])
                .build(),
        );
        set_executable(&executable);

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert: Python elfdeps reports versioned provides whatever the ELF
        // type, but the plain soname provide stays suppressed.
        assert_eq!(
            dependencies.provides,
            BTreeSet::from([info("libfoo.so.1", "VER_1", "(64bit)")])
        );
    }

    #[test]
    fn test_dt_debug_suppresses_provides() {
        // Arrange: a shared object with a DT_DEBUG tag.
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new().soname("libfoo.so.1").debug().build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert!(dependencies.provides.is_empty());
    }

    #[test]
    fn test_32bit_elf_has_empty_marker() {
        // Arrange
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .class32()
                .soname("libfoo.so.1")
                .needed("libc.so.6")
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.provides,
            BTreeSet::from([info("libfoo.so.1", "", "")])
        );
        assert_eq!(
            dependencies.requires,
            BTreeSet::from([info("libc.so.6", "", "")])
        );
    }

    #[test]
    fn test_alpha_64bit_has_no_marker() {
        // Arrange
        let root = tempdir();
        write(
            root.path(),
            "pkg/libfoo.so.1",
            &ElfBuilder::new()
                .machine(0x9026)
                .soname("libfoo.so.1")
                .build(),
        );

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(
            dependencies.provides,
            BTreeSet::from([info("libfoo.so.1", "", "")])
        );
    }

    #[test]
    fn test_unreadable_elf_variants_are_ignored() {
        // Arrange: big-endian and truncated files.
        let root = tempdir();
        let mut big_endian = ElfBuilder::new().soname("libfoo.so.1").build();
        big_endian[EI_DATA] = 2;
        write(root.path(), "pkg/libbe.so.1", &big_endian);
        let truncated = ElfBuilder::new().soname("libfoo.so.1").build();
        write(root.path(), "pkg/libcut.so.1", &truncated[..20]);

        // Act
        let dependencies = ElfDependencies::from_dirtree(root.path());

        // Assert
        assert_eq!(dependencies, ElfDependencies::default());
    }
}
