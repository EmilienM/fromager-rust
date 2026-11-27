//! SPDX 2.3 SBOM generation for built wheels.
//!
//! Mirrors fromager's `sbom.py`: a minimal SPDX 2.3 JSON document for the
//! wheel, the upstream source it was generated from, and the components of
//! any pre-existing CycloneDX SBOMs (for example maturin's
//! `rust.cyclonedx.json`). The document is written to
//! `.dist-info/sboms/fromager.spdx.json` by default; the `sbom.filename`
//! setting can rename it.
//!
//! The wheel package entry carries an `OTHER` SPDX annotation naming the
//! Python target the wheel was built for, so the SBOM records the target
//! alongside the rest of the build metadata.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use pep440_rs::Version;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::Settings;
use crate::index::UploadTime;
use crate::patchops::parse_metadata_blocks;
use crate::requirements::canonicalize;

/// SPDX data license of the generated document.
const DATA_LICENSE: &str = "CC0-1.0";
/// Directory inside `.dist-info` receiving the SBOM documents.
const SBOMS_SUBDIR: &str = "sboms";
/// Comment on both package entries: the value is inherited from upstream.
const LICENSE_COMMENT: &str = "License inherited from the upstream project's declared Python package metadata ({source}) and not independently verified by fromager; it may be imprecise or incomplete.";
/// Suffix appended when a declaration has no unambiguous SPDX mapping.
const UNMAPPED_COMMENT: &str = " No unambiguous SPDX mapping for: {raw}.";
/// Comment used when the metadata declares no license at all.
const NO_LICENSE_COMMENT: &str =
    "No license information found in the upstream project's declared Python package metadata.";
/// Comment used for a `LicenseRef-` named by upstream metadata.
const UPSTREAM_REF_COMMENT: &str = "Declared in the upstream project's {source}: {raw}. The license text is not available in the package metadata.";
/// Comment used for a `LicenseRef-` named by a CycloneDX SBOM.
const CYCLONEDX_REF_COMMENT: &str =
    "Declared in the build tool SBOM {filename}. The license text is not available in that SBOM.";
/// Maximum declaration length quoted in `licenseComments`.
const COMMENT_RAW_MAX: usize = 200;
/// SPDX annotation type used for the wheel's target note.
const TARGET_ANNOTATION_TYPE: &str = "OTHER";
/// Prefix of the annotation comment recording the Python target.
const TARGET_COMMENT_PREFIX: &str = "Python target: ";

/// SPDX `LicenseRef-` identifiers in an expression.
static LICENSE_REF_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"LicenseRef-[A-Za-z0-9.\-]+").expect("valid LicenseRef regex"));

/// Source of the declared license, named as in SPDX comments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LicenseSource {
    LicenseExpression,
    Classifiers,
    License,
}

impl LicenseSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::LicenseExpression => "License-Expression",
            Self::Classifiers => "License classifiers",
            Self::License => "License",
        }
    }
}

/// A license declaration read from the wheel's `METADATA`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclaredLicense {
    source: LicenseSource,
    raw: String,
    spdx: Option<String>,
}

/// File name of the generated SPDX document inside the `sboms/` directory.
pub const SBOM_FILENAME: &str = "fromager.spdx.json";

/// Global SBOM generation settings, from the `sbom:` section of the global
/// settings file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SbomSettings {
    /// SPDX supplier of the wheel package (`Organization: ExampleCo`).
    pub supplier: String,
    /// Base URL of the document namespace.
    pub namespace: String,
    /// Additional SPDX creator entries; the tool creator is added always.
    pub creators: Vec<String>,
    /// Default purl type of the wheel package.
    pub purl_type: String,
    /// Default `repository_url` qualifier added to the wheel purl.
    pub repository_url: Option<String>,
    /// File name of the generated SPDX document inside `.dist-info/sboms/`.
    ///
    /// The release contract defaults to fromager's name. A fondue settings file
    /// can flip it to the name its release tooling expects.
    pub filename: String,
}

impl Default for SbomSettings {
    fn default() -> Self {
        Self {
            supplier: "NOASSERTION".to_owned(),
            namespace: "https://spdx.org/spdxdocs".to_owned(),
            creators: Vec::new(),
            purl_type: "pypi".to_owned(),
            repository_url: None,
            filename: SBOM_FILENAME.to_owned(),
        }
    }
}

/// An SPDX 2.3 JSON document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpdxDocument {
    #[serde(rename = "spdxVersion")]
    pub spdx_version: String,
    #[serde(rename = "dataLicense")]
    pub data_license: String,
    #[serde(rename = "SPDXID")]
    pub spdxid: String,
    pub name: String,
    #[serde(rename = "documentNamespace")]
    pub document_namespace: String,
    #[serde(rename = "creationInfo")]
    pub creation_info: CreationInfo,
    pub packages: Vec<SpdxPackage>,
    pub relationships: Vec<Relationship>,
    #[serde(
        rename = "hasExtractedLicensingInfos",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub has_extracted_licensing_infos: Option<Vec<ExtractedLicense>>,
}

/// SPDX creation information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreationInfo {
    pub created: String,
    pub creators: Vec<String>,
}

/// One SPDX package entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpdxPackage {
    #[serde(rename = "SPDXID")]
    pub spdxid: String,
    pub name: String,
    #[serde(rename = "versionInfo")]
    pub version_info: String,
    #[serde(rename = "downloadLocation")]
    pub download_location: String,
    pub supplier: String,
    #[serde(
        rename = "licenseDeclared",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub license_declared: Option<String>,
    #[serde(
        rename = "licenseConcluded",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub license_concluded: Option<String>,
    #[serde(
        rename = "licenseComments",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub license_comments: Option<String>,
    #[serde(
        rename = "externalRefs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub external_refs: Option<Vec<ExternalRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksums: Option<Vec<Checksum>>,
    /// SPDX annotations on this package.
    ///
    /// SPDX 2.3 has no per-package `properties`, so build metadata belongs in
    /// an `OTHER` annotation. The wheel entry uses one to record the Python
    /// target the wheel was built for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Vec<Annotation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

/// An SPDX external reference, such as a purl.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalRef {
    #[serde(rename = "referenceCategory")]
    pub reference_category: String,
    #[serde(rename = "referenceType")]
    pub reference_type: String,
    #[serde(rename = "referenceLocator")]
    pub reference_locator: String,
}

/// An SPDX checksum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checksum {
    pub algorithm: String,
    #[serde(rename = "checksumValue")]
    pub checksum_value: String,
}

/// An SPDX annotation attached to a package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    #[serde(rename = "annotationDate")]
    pub annotation_date: String,
    #[serde(rename = "annotationType")]
    pub annotation_type: String,
    pub annotator: String,
    pub comment: String,
}

/// An SPDX relationship between two document elements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relationship {
    #[serde(rename = "spdxElementId")]
    pub spdx_element_id: String,
    #[serde(rename = "relationshipType")]
    pub relationship_type: String,
    #[serde(rename = "relatedSpdxElement")]
    pub related_spdx_element: String,
}

/// A `LicenseRef-` declaration in `hasExtractedLicensingInfos`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedLicense {
    #[serde(rename = "licenseId")]
    pub license_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "extractedText")]
    pub extracted_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

/// Generate the SPDX document for one wheel.
///
/// `name` is the canonical distribution name, `upstream_version` the resolved
/// source version, and `wheel_version` the version of the wheel actually
/// built (which may carry a local suffix). `target` is the Python target tag
/// the wheel was built for, such as `cp314`. `metadata` is the wheel's
/// `METADATA` file, from which the license fields are derived.
pub fn generate_sbom(
    settings: &SbomSettings,
    name: &str,
    upstream_version: &Version,
    wheel_version: &Version,
    target: &str,
    metadata: &str,
) -> SpdxDocument {
    let timestamp = UploadTime::now().iso8601_string();
    let tool_creator = format!("Tool: fromager-{}", env!("CARGO_PKG_VERSION"));
    let mut creators = settings.creators.clone();
    creators.push(tool_creator.clone());

    let wheel_version_text = wheel_version.to_string();
    let upstream_version_text = upstream_version.to_string();
    let downstream_purl = package_url(
        &settings.purl_type,
        name,
        &wheel_version_text,
        settings.repository_url.as_deref(),
    );
    let upstream_purl = package_url("pypi", name, &upstream_version_text, None);

    // The document identity comes from the downstream purl, so the header
    // always matches the wheel package entry it describes.
    let uuid = uuid_v4();
    let doc_suffix: String = uuid
        .chars()
        .filter(|character| *character != '-')
        .take(8)
        .collect();
    let document_namespace = format!(
        "{}/{}-{}-{uuid}.spdx.json",
        settings.namespace,
        quote(name, false),
        quote(&wheel_version_text, false),
    );
    let wheel_id = spdx_id("wheel", name, &wheel_version_text, &doc_suffix);
    let upstream_id = spdx_id("upstream", name, &upstream_version_text, &doc_suffix);

    let (license_declared, license_comments, extracted) =
        license_fields(declared_license(metadata).as_ref());

    // SPDX 2.3 has no per-package properties, so the target the wheel serves
    // is recorded as an `OTHER` annotation on the wheel package entry.
    let target_annotation = Annotation {
        annotation_date: timestamp.clone(),
        annotation_type: TARGET_ANNOTATION_TYPE.to_owned(),
        annotator: tool_creator,
        comment: format!("{TARGET_COMMENT_PREFIX}{target}"),
    };

    let wheel_entry = SpdxPackage {
        spdxid: wheel_id.clone(),
        name: name.to_owned(),
        version_info: wheel_version_text.clone(),
        download_location: "NOASSERTION".to_owned(),
        supplier: settings.supplier.clone(),
        license_declared: Some(license_declared.clone()),
        license_concluded: Some("NOASSERTION".to_owned()),
        license_comments: Some(license_comments.clone()),
        external_refs: Some(vec![purl_reference(downstream_purl)]),
        checksums: None,
        annotations: Some(vec![target_annotation]),
        comment: None,
    };

    let upstream_entry = SpdxPackage {
        spdxid: upstream_id.clone(),
        name: name.to_owned(),
        version_info: upstream_version_text.clone(),
        download_location: "NOASSERTION".to_owned(),
        supplier: "NOASSERTION".to_owned(),
        license_declared: Some(license_declared),
        license_concluded: Some("NOASSERTION".to_owned()),
        license_comments: Some(license_comments),
        external_refs: Some(vec![purl_reference(upstream_purl)]),
        checksums: None,
        annotations: None,
        comment: None,
    };

    SpdxDocument {
        spdx_version: "SPDX-2.3".to_owned(),
        data_license: DATA_LICENSE.to_owned(),
        spdxid: "SPDXRef-DOCUMENT".to_owned(),
        name: format!("{name}-{wheel_version_text}"),
        document_namespace,
        creation_info: CreationInfo {
            created: timestamp,
            creators,
        },
        packages: vec![wheel_entry, upstream_entry],
        relationships: vec![
            Relationship {
                spdx_element_id: "SPDXRef-DOCUMENT".to_owned(),
                relationship_type: "DESCRIBES".to_owned(),
                related_spdx_element: wheel_id.clone(),
            },
            Relationship {
                spdx_element_id: wheel_id,
                relationship_type: "GENERATED_FROM".to_owned(),
                related_spdx_element: upstream_id,
            },
        ],
        has_extracted_licensing_infos: if extracted.is_empty() {
            None
        } else {
            Some(extracted)
        },
    }
}

/// Merge the components of pre-existing CycloneDX SBOMs into `doc`.
///
/// Every component is added as a package the wheel `CONTAINS`. The original
/// CycloneDX files are only read; the generated `generated_filename` document
/// is skipped.
pub fn merge_cyclonedx_sboms(
    doc: &mut SpdxDocument,
    sboms_dir: &Path,
    name: &str,
    version: &str,
    generated_filename: &str,
) {
    if !sboms_dir.is_dir() {
        return;
    }
    let Some(wheel_id) = described_spdx_id(doc) else {
        eprintln!("warning: SBOM has no DESCRIBES relationship; skipping CycloneDX merge");
        return;
    };

    let mut entries: Vec<PathBuf> = match fs::read_dir(sboms_dir) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect(),
        Err(err) => {
            eprintln!(
                "warning: could not read SBOM directory {}: {err}",
                sboms_dir.display()
            );
            return;
        }
    };
    entries.sort();

    let mut imported: HashMap<String, usize> = HashMap::new();
    let mut wheel_identities: HashSet<String> = HashSet::new();
    let mut declared_refs: HashSet<String> = doc
        .has_extracted_licensing_infos
        .as_ref()
        .map(|infos| infos.iter().map(|info| info.license_id.clone()).collect())
        .unwrap_or_default();
    let mut pending_extracted: Vec<ExtractedLicense> = Vec::new();

    for sbom_path in entries {
        let file_name = sbom_path
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or_default()
            .to_owned();
        if !sbom_path.is_file() || file_name == generated_filename {
            continue;
        }
        let contents = match fs::read_to_string(&sbom_path) {
            Ok(contents) => contents,
            Err(err) => {
                eprintln!(
                    "warning: could not read SBOM file {}: {err}",
                    sbom_path.display()
                );
                continue;
            }
        };
        let cyclonedx: Value = match serde_json::from_str(&contents) {
            Ok(value) => value,
            Err(err) => {
                eprintln!(
                    "warning: could not read SBOM file {}: {err}",
                    sbom_path.display()
                );
                continue;
            }
        };
        if cyclonedx.get("bomFormat").and_then(Value::as_str) != Some("CycloneDX") {
            continue;
        }

        let mut components: Vec<(&Value, bool)> = Vec::new();
        if let Some(root) = cyclonedx
            .get("metadata")
            .and_then(|metadata| metadata.get("component"))
            .filter(|component| component.is_object())
        {
            iter_cyclonedx_components(root, true, &mut components);
        }
        if let Some(raw_components) = cyclonedx.get("components").and_then(Value::as_array) {
            for component in raw_components {
                if component.is_object() {
                    iter_cyclonedx_components(component, false, &mut components);
                }
            }
        }

        for (component, is_root) in components {
            let purl = cyclonedx_string(component, "purl");
            let identity = cyclonedx_component_identity(component, purl.as_deref());
            if is_root && is_python_wheel_root(component, purl.as_deref(), name, version) {
                wheel_identities.insert(identity);
                continue;
            }
            if wheel_identities.contains(&identity) {
                continue;
            }

            if let Some(&index) = imported.get(&identity) {
                merge_cyclonedx_package(&mut doc.packages[index], component);
            } else {
                let spdxid = cyclonedx_spdx_id(&identity);
                let package = cyclonedx_package(component, spdxid.clone(), purl.as_deref());
                imported.insert(identity.clone(), doc.packages.len());
                doc.packages.push(package);
                doc.relationships.push(Relationship {
                    spdx_element_id: wheel_id.clone(),
                    relationship_type: "CONTAINS".to_owned(),
                    related_spdx_element: spdxid,
                });
            }

            let index = imported[&identity];
            let declared = doc.packages[index]
                .license_declared
                .clone()
                .unwrap_or_default();
            for reference in license_refs(&declared) {
                if declared_refs.insert(reference.clone()) {
                    pending_extracted.push(ExtractedLicense {
                        license_id: reference.clone(),
                        name: Some(reference.trim_start_matches("LicenseRef-").to_owned()),
                        extracted_text: "NOASSERTION".to_owned(),
                        comment: Some(CYCLONEDX_REF_COMMENT.replace("{filename}", &file_name)),
                    });
                }
            }
        }
    }

    let mut extracted = doc.has_extracted_licensing_infos.take().unwrap_or_default();
    extracted.extend(pending_extracted);
    doc.has_extracted_licensing_infos = if extracted.is_empty() {
        None
    } else {
        Some(extracted)
    };
}

/// Generate and write the wheel's SPDX document when enabled.
///
/// The file lands at `.dist-info/sboms/<sbom.filename>`, which defaults to
/// `fromager.spdx.json`. Returns the written path, or `None` when the global
/// settings have no `sbom:` section.
pub fn write_sbom(
    dist_info_dir: &Path,
    settings: &Settings,
    name: &str,
    upstream_version: &Version,
    wheel_version: &Version,
    target: &str,
) -> Result<Option<PathBuf>> {
    let Some(sbom_settings) = settings.sbom.as_ref() else {
        return Ok(None);
    };
    ensure!(
        crate::config::is_plain_file_name(&sbom_settings.filename),
        "sbom.filename {:?} must be a plain file name",
        sbom_settings.filename
    );
    let metadata_path = dist_info_dir.join("METADATA");
    ensure!(
        metadata_path.is_file(),
        "{} has no METADATA",
        dist_info_dir.display()
    );
    let metadata = fs::read_to_string(&metadata_path)
        .with_context(|| format!("reading {}", metadata_path.display()))?;
    let mut doc = generate_sbom(
        sbom_settings,
        name,
        upstream_version,
        wheel_version,
        target,
        &metadata,
    );
    merge_cyclonedx_sboms(
        &mut doc,
        &dist_info_dir.join(SBOMS_SUBDIR),
        name,
        &wheel_version.to_string(),
        &sbom_settings.filename,
    );
    let path = write_document(&doc, dist_info_dir, &sbom_settings.filename)?;
    Ok(Some(path))
}

/// Write `doc` to `.dist-info/sboms/<filename>`, creating the `sboms/`
/// directory if needed.
fn write_document(doc: &SpdxDocument, dist_info_dir: &Path, filename: &str) -> Result<PathBuf> {
    let sboms_dir = dist_info_dir.join(SBOMS_SUBDIR);
    fs::create_dir_all(&sboms_dir).with_context(|| format!("creating {}", sboms_dir.display()))?;
    let path = sboms_dir.join(filename);
    let mut contents =
        serde_json::to_string_pretty(doc).context("serializing the SPDX document")?;
    contents.push('\n');
    fs::write(&path, contents).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Build a `PACKAGE-MANAGER` purl external reference.
fn purl_reference(locator: String) -> ExternalRef {
    ExternalRef {
        reference_category: "PACKAGE-MANAGER".to_owned(),
        reference_type: "purl".to_owned(),
        reference_locator: locator,
    }
}

/// Render a package URL from a type, name, version, and optional
/// `repository_url` qualifier.
fn package_url(purl_type: &str, name: &str, version: &str, repository_url: Option<&str>) -> String {
    let mut purl = format!(
        "pkg:{}/{}@{}",
        purl_type.trim().to_ascii_lowercase(),
        quote(name, false),
        quote(version, false)
    );
    if let Some(url) = repository_url {
        purl.push_str(&format!("?repository_url={}", quote(url, true)));
    }
    purl
}

/// Percent-encode `text` as a URI component.
///
/// `allow_slash_colon` keeps `:` and `/`, as package url qualifiers do; the
/// version and name components encode them.
fn quote(text: &str, allow_slash_colon: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~')
            || (allow_slash_colon && matches!(byte, b':' | b'/'));
        if keep {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Build a package SPDX id unique to this package and document.
///
/// SPDX ids only allow letters, digits, `.` and `-`; any other run becomes a
/// single `-`.
fn spdx_id(kind: &str, name: &str, version: &str, doc_suffix: &str) -> String {
    let raw = format!("SPDXRef-{kind}-{name}-{version}-{doc_suffix}");
    let mut out = String::with_capacity(raw.len());
    let mut in_run = false;
    for character in raw.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '-') {
            out.push(character);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    out
}

/// Return a random version 4 UUID.
///
/// The 16 bytes come from `/dev/urandom`. Where it cannot be read (a
/// non-Linux platform, or a restricted sandbox), a SHA-256 digest of the
/// clock, the process id, and a counter stands in, so document ids stay
/// unique within a run without adding an RNG dependency.
fn uuid_v4() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    let from_os = File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !from_os {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let seed = format!("{nanos}-{}-{counter}", std::process::id());
        bytes.copy_from_slice(&Sha256::digest(seed.as_bytes())[..16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex_lower(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Lowercase hex representation of `bytes`.
fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Derive the declared license from the wheel's `METADATA`.
///
/// Sources are tried in fromager's order: `License-Expression`, unambiguous
/// license classifiers, then free text that is an exact SPDX expression or a
/// curated spelling. Without a clean mapping, the first declaration present
/// is returned verbatim, preferring free text over ambiguous classifiers.
fn declared_license(metadata: &str) -> Option<DeclaredLicense> {
    let blocks = parse_metadata_blocks(metadata);
    let values = |header: &str| -> Vec<String> {
        blocks
            .iter()
            .filter(|block| block.is_header && block.name.eq_ignore_ascii_case(header))
            .map(|block| block.value.clone())
            .collect()
    };

    let expression = values("License-Expression")
        .into_iter()
        .next()
        .and_then(|value| declared_value(&value));
    let text = values("License")
        .into_iter()
        .next()
        .and_then(|value| declared_value(&value));
    let classifiers: Vec<String> = values("Classifier")
        .into_iter()
        .map(|value| value.trim().to_owned())
        .filter(|value| value.starts_with("License ::"))
        .collect();
    let joined_classifiers = classifiers.join("\n");

    let canonical_expression = expression.as_deref().and_then(canonical_spdx);
    if let (Some(expression), Some(canonical)) = (&expression, canonical_expression) {
        return Some(DeclaredLicense {
            source: LicenseSource::LicenseExpression,
            raw: expression.clone(),
            spdx: Some(canonical),
        });
    }
    if let Some(spdx) = single_classifier_license(&classifiers) {
        return Some(DeclaredLicense {
            source: LicenseSource::Classifiers,
            raw: joined_classifiers,
            spdx: Some(spdx),
        });
    }
    if let Some(text) = &text
        && let Some(spdx) = strict_text_to_spdx(text)
    {
        return Some(DeclaredLicense {
            source: LicenseSource::License,
            raw: text.clone(),
            spdx: Some(spdx),
        });
    }

    if let Some(expression) = expression {
        return Some(DeclaredLicense {
            source: LicenseSource::LicenseExpression,
            raw: expression,
            spdx: None,
        });
    }
    if let Some(text) = text {
        return Some(DeclaredLicense {
            source: LicenseSource::License,
            raw: text,
            spdx: None,
        });
    }
    if !classifiers.is_empty() {
        return Some(DeclaredLicense {
            source: LicenseSource::Classifiers,
            raw: joined_classifiers,
            spdx: None,
        });
    }
    None
}

/// Treat empty values and the legacy setuptools `UNKNOWN` as absent.
fn declared_value(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("unknown") {
        None
    } else {
        Some(value.to_owned())
    }
}

/// License classifiers that do not name a license.
const NON_LICENSE_CLASSIFIERS: [&str; 2] = ["License :: DFSG approved", "License :: OSI Approved"];

/// SPDX id of the license classifiers if they name exactly one license.
///
/// Several different licenses may mean a choice (OR) or a combination (AND);
/// classifiers cannot say which, so that is not guessed.
fn single_classifier_license(classifiers: &[String]) -> Option<String> {
    let mut mapped: Vec<&'static str> = Vec::new();
    for classifier in classifiers {
        if NON_LICENSE_CLASSIFIERS.contains(&classifier.as_str()) {
            continue;
        }
        let spdx = trove_spdx(classifier)?;
        if !mapped.contains(&spdx) {
            mapped.push(spdx);
        }
    }
    if mapped.len() == 1 {
        mapped.pop().map(str::to_owned)
    } else {
        None
    }
}

/// Map free text only when the mapping is certain, else `None`.
fn strict_text_to_spdx(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(mapped) = license_string_to_spdx(text) {
        return canonical_spdx(mapped);
    }
    canonical_spdx(text)
}

/// Return `text` in canonical SPDX form, or `None` if it is not a valid
/// expression.
///
/// The grammar and operators follow SPDX 2.3 and PEP 639, including
/// `LicenseRef-` identifiers. License ids are not checked against the SPDX
/// license list, which keeps this dependency-free; unknown ids pass through.
fn canonical_spdx(text: &str) -> Option<String> {
    let tokens = tokenize_spdx(text)?;
    if tokens.is_empty() {
        return None;
    }
    let mut parser = SpdxParser {
        tokens: &tokens,
        position: 0,
    };
    parser.parse_or()?;
    if parser.position != tokens.len() {
        return None;
    }
    Some(render_spdx(&tokens))
}

/// One token of an SPDX license expression.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SpdxToken {
    Open,
    Close,
    And,
    Or,
    With,
    Id(String),
}

/// Split an SPDX expression into tokens.
fn tokenize_spdx(text: &str) -> Option<Vec<SpdxToken>> {
    let mut tokens = Vec::new();
    let mut characters = text.chars().peekable();
    while let Some(&character) = characters.peek() {
        if character.is_whitespace() {
            characters.next();
            continue;
        }
        if character == '(' {
            characters.next();
            tokens.push(SpdxToken::Open);
            continue;
        }
        if character == ')' {
            characters.next();
            tokens.push(SpdxToken::Close);
            continue;
        }
        let mut word = String::new();
        while let Some(&character) = characters.peek() {
            if character.is_whitespace() || matches!(character, '(' | ')') {
                break;
            }
            word.push(character);
            characters.next();
        }
        if word.is_empty() {
            return None;
        }
        tokens.push(match word.to_ascii_uppercase().as_str() {
            "AND" => SpdxToken::And,
            "OR" => SpdxToken::Or,
            "WITH" => SpdxToken::With,
            _ => {
                let id = word.strip_suffix('+').unwrap_or(&word);
                if id.is_empty()
                    || !id.chars().all(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | ':')
                    })
                {
                    return None;
                }
                SpdxToken::Id(word)
            }
        });
    }
    Some(tokens)
}

/// Recursive-descent validator for an SPDX license expression.
struct SpdxParser<'a> {
    tokens: &'a [SpdxToken],
    position: usize,
}

impl SpdxParser<'_> {
    fn peek(&self) -> Option<&SpdxToken> {
        self.tokens.get(self.position)
    }

    fn parse_or(&mut self) -> Option<()> {
        self.parse_and()?;
        while matches!(self.peek(), Some(SpdxToken::Or)) {
            self.position += 1;
            self.parse_and()?;
        }
        Some(())
    }

    fn parse_and(&mut self) -> Option<()> {
        self.parse_with()?;
        while matches!(self.peek(), Some(SpdxToken::And)) {
            self.position += 1;
            self.parse_with()?;
        }
        Some(())
    }

    fn parse_with(&mut self) -> Option<()> {
        self.parse_primary()?;
        if matches!(self.peek(), Some(SpdxToken::With)) {
            self.position += 1;
            if !matches!(self.peek(), Some(SpdxToken::Id(_))) {
                return None;
            }
            self.position += 1;
        }
        Some(())
    }

    fn parse_primary(&mut self) -> Option<()> {
        match self.peek() {
            Some(SpdxToken::Open) => {
                self.position += 1;
                self.parse_or()?;
                if !matches!(self.peek(), Some(SpdxToken::Close)) {
                    return None;
                }
                self.position += 1;
                Some(())
            }
            Some(SpdxToken::Id(_)) => {
                self.position += 1;
                Some(())
            }
            _ => None,
        }
    }
}

/// Render validated tokens with canonical operator casing and spacing.
fn render_spdx(tokens: &[SpdxToken]) -> String {
    let mut out = String::new();
    let mut previous: Option<&SpdxToken> = None;
    for token in tokens {
        let text = match token {
            SpdxToken::Open => "(",
            SpdxToken::Close => ")",
            SpdxToken::And => "AND",
            SpdxToken::Or => "OR",
            SpdxToken::With => "WITH",
            SpdxToken::Id(id) => id,
        };
        let needs_space = !matches!(
            (previous, token),
            (None, _) | (_, SpdxToken::Close) | (Some(SpdxToken::Open), _)
        );
        if needs_space {
            out.push(' ');
        }
        out.push_str(text);
        previous = Some(token);
    }
    out
}

/// Map an unambiguous trove classifier to an SPDX id.
///
/// Ambiguous classifiers (several versions or extra clauses) are absent, so
/// they return `None`, as do classifiers missing from the table.
fn trove_spdx(classifier: &str) -> Option<&'static str> {
    Some(match classifier {
        "License :: Aladdin Free Public License (AFPL)" => "Aladdin",
        "License :: CC0 1.0 Universal (CC0 1.0) Public Domain Dedication" => "CC0-1.0",
        "License :: CeCILL-B Free Software License Agreement (CECILL-B)" => "CECILL-B",
        "License :: CeCILL-C Free Software License Agreement (CECILL-C)" => "CECILL-C",
        "License :: Nokia Open Source License (NOKOS)" => "Nokia",
        "License :: OSI Approved :: Attribution Assurance License" => "AAL",
        "License :: OSI Approved :: Blue Oak Model License (BlueOak-1.0.0)" => "BlueOak-1.0.0",
        "License :: OSI Approved :: Boost Software License 1.0 (BSL-1.0)" => "BSL-1.0",
        "License :: OSI Approved :: CEA CNRS Inria Logiciel Libre License, version 2.1 (CeCILL-2.1)" => {
            "CeCILL-2.1"
        }
        "License :: OSI Approved :: CMU License (MIT-CMU)" => "MIT-CMU",
        "License :: OSI Approved :: Common Development and Distribution License 1.0 (CDDL-1.0)" => {
            "CDDL-1.0"
        }
        "License :: OSI Approved :: Common Public License" => "CPL-1.0",
        "License :: OSI Approved :: Eclipse Public License 1.0 (EPL-1.0)" => "EPL-1.0",
        "License :: OSI Approved :: Eclipse Public License 2.0 (EPL-2.0)" => "EPL-2.0",
        "License :: OSI Approved :: Educational Community License, Version 2.0 (ECL-2.0)" => {
            "ECL-2.0"
        }
        "License :: OSI Approved :: European Union Public Licence 1.0 (EUPL 1.0)" => "EUPL-1.0",
        "License :: OSI Approved :: European Union Public Licence 1.1 (EUPL 1.1)" => "EUPL-1.1",
        "License :: OSI Approved :: European Union Public Licence 1.2 (EUPL 1.2)" => "EUPL-1.2",
        "License :: OSI Approved :: GNU Affero General Public License v3 or later (AGPLv3+)" => {
            "AGPL-3.0-or-later"
        }
        "License :: OSI Approved :: GNU General Public License v2 or later (GPLv2+)" => {
            "GPL-2.0-or-later"
        }
        "License :: OSI Approved :: GNU General Public License v3 or later (GPLv3+)" => {
            "GPL-3.0-or-later"
        }
        "License :: OSI Approved :: GNU Lesser General Public License v3 or later (LGPLv3+)" => {
            "LGPL-3.0-or-later"
        }
        "License :: OSI Approved :: IBM Public License" => "IPL-1.0",
        "License :: OSI Approved :: ISC License (ISCL)" => "ISC",
        "License :: OSI Approved :: MIT License" => "MIT",
        "License :: OSI Approved :: MIT No Attribution License (MIT-0)" => "MIT-0",
        "License :: OSI Approved :: MirOS License (MirOS)" => "MirOS",
        "License :: OSI Approved :: Motosoto License" => "Motosoto",
        "License :: OSI Approved :: Mozilla Public License 1.0 (MPL)" => "MPL-1.0",
        "License :: OSI Approved :: Mozilla Public License 1.1 (MPL 1.1)" => "MPL-1.1",
        "License :: OSI Approved :: Mozilla Public License 2.0 (MPL 2.0)" => "MPL-2.0",
        "License :: OSI Approved :: Mulan Permissive Software License v2 (MulanPSL-2.0)" => {
            "MulanPSL-2.0"
        }
        "License :: OSI Approved :: NASA Open Source Agreement v1.3 (NASA-1.3)" => "NASA-1.3",
        "License :: OSI Approved :: Nethack General Public License" => "NGPL",
        "License :: OSI Approved :: Nokia Open Source License" => "Nokia",
        "License :: OSI Approved :: Open Group Test Suite License" => "OGTSL",
        "License :: OSI Approved :: Open Software License 3.0 (OSL-3.0)" => "OSL-3.0",
        "License :: OSI Approved :: PostgreSQL License" => "PostgreSQL",
        "License :: OSI Approved :: Python License (CNRI Python License)" => "CNRI-Python",
        "License :: OSI Approved :: Python Software Foundation License" => "PSF-2.0",
        "License :: OSI Approved :: Qt Public License (QPL)" => "QPL-1.0",
        "License :: OSI Approved :: Ricoh Source Code Public License" => "RSCPL",
        "License :: OSI Approved :: SIL Open Font License 1.1 (OFL-1.1)" => "OFL-1.1",
        "License :: OSI Approved :: Sleepycat License" => "Sleepycat",
        "License :: OSI Approved :: Sun Public License" => "SPL-1.0",
        "License :: OSI Approved :: The Unlicense (Unlicense)" => "Unlicense",
        "License :: OSI Approved :: Universal Permissive License (UPL)" => "UPL-1.0",
        "License :: OSI Approved :: University of Illinois/NCSA Open Source License" => "NCSA",
        "License :: OSI Approved :: Vovida Software License 1.0" => "VSL-1.0",
        "License :: OSI Approved :: W3C License" => "W3C",
        "License :: OSI Approved :: Zero-Clause BSD (0BSD)" => "0BSD",
        "License :: OSI Approved :: zlib/libpng License" => "Zlib",
        _ => return None,
    })
}

/// Map common free-text spellings to SPDX ids.
///
/// The keys are common cases seen in the wild on PyPI.org; anything else is
/// only accepted when it is already a valid expression.
fn license_string_to_spdx(text: &str) -> Option<&'static str> {
    Some(match text {
        "http://opensource.org/licenses/MIT" => "MIT",
        "MIT License" | "MIT license" => "MIT",
        "Apache 2.0"
        | "Apache 2"
        | "Apache License, Version 2.0"
        | "Apache Software License 2.0"
        | "Apache License 2.0"
        | "Apache License Version 2.0" => "Apache-2.0",
        "GPLv3+" => "GPL-3.0-or-later",
        "BSD 3-Clause License"
        | "BSD-3-Clause License"
        | "3-clause BSD"
        | "3-clause BSD License" => "BSD-3-Clause",
        "ISC License" | "ISC license" => "ISC",
        "NVIDIA Proprietary Software" => "LicenseRef-NVIDIA-SOFTWARE-LICENSE",
        _ => return None,
    })
}

/// Build the SPDX license fields and any extracted licensing info.
///
/// fromager does not audit licenses, so `licenseConcluded` is always
/// `NOASSERTION` and the comment says the value is inherited from upstream.
/// A `LicenseRef-` generated here quotes the raw declaration as its text; one
/// upstream named has no text in the metadata, so its text is `NOASSERTION`.
fn license_fields(declared: Option<&DeclaredLicense>) -> (String, String, Vec<ExtractedLicense>) {
    let mut extracted = Vec::new();
    let (license_declared, comment) = match declared {
        None => ("NOASSERTION".to_owned(), NO_LICENSE_COMMENT.to_owned()),
        Some(declared) => {
            let mut comment = LICENSE_COMMENT.replace("{source}", declared.source.as_str());
            if let Some(spdx) = &declared.spdx {
                let ref_comment = UPSTREAM_REF_COMMENT
                    .replace("{source}", declared.source.as_str())
                    .replace("{raw}", &quote_for_comment(&declared.raw));
                for reference in license_refs(spdx) {
                    extracted.push(ExtractedLicense {
                        license_id: reference.clone(),
                        name: Some(reference.trim_start_matches("LicenseRef-").to_owned()),
                        extracted_text: "NOASSERTION".to_owned(),
                        comment: Some(ref_comment.clone()),
                    });
                }
                (spdx.clone(), comment)
            } else {
                let reference = license_ref_id(&declared.raw);
                comment.push_str(
                    &UNMAPPED_COMMENT.replace("{raw}", &quote_for_comment(&declared.raw)),
                );
                extracted.push(ExtractedLicense {
                    license_id: reference.clone(),
                    name: None,
                    extracted_text: declared.raw.clone(),
                    comment: None,
                });
                (reference, comment)
            }
        }
    };
    (license_declared, comment, extracted)
}

/// Build a stable `LicenseRef-` id for a declaration without an SPDX id.
///
/// The slug keeps the id readable and the hash keeps it unique, so rebuilds
/// produce the same id and SBOMs stay diff-clean.
fn license_ref_id(raw: &str) -> String {
    let mut slug = String::new();
    let mut in_run = false;
    for character in raw.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
            in_run = false;
        } else if !in_run {
            slug.push('-');
            in_run = true;
        }
    }
    let slug = slug.trim_matches('-');
    let slug: String = slug.chars().take(40).collect();
    let slug = slug.trim_end_matches('-');
    let digest = &hex_lower(&Sha256::digest(raw.as_bytes()))[..8];
    if slug.is_empty() {
        format!("LicenseRef-{digest}")
    } else {
        format!("LicenseRef-{slug}-{digest}")
    }
}

/// Shorten a declaration to one line for `licenseComments`.
fn quote_for_comment(raw: &str) -> String {
    let flat = raw.replace('\n', "; ");
    if flat.chars().count() > COMMENT_RAW_MAX {
        format!(
            "{}...",
            flat.chars().take(COMMENT_RAW_MAX).collect::<String>()
        )
    } else {
        flat
    }
}

/// Unique `LicenseRef-` identifiers in `text`, in first-seen order.
fn license_refs(text: &str) -> Vec<String> {
    let mut refs: Vec<String> = Vec::new();
    for found in LICENSE_REF_RE.find_iter(text) {
        let reference = found.as_str().to_owned();
        if !refs.contains(&reference) {
            refs.push(reference);
        }
    }
    refs
}

/// The SPDX id of the package the document describes (the wheel).
fn described_spdx_id(doc: &SpdxDocument) -> Option<String> {
    doc.relationships
        .iter()
        .find(|relationship| {
            relationship.spdx_element_id == "SPDXRef-DOCUMENT"
                && relationship.relationship_type == "DESCRIBES"
        })
        .map(|relationship| relationship.related_spdx_element.clone())
}

/// Yield `component` and its nested components, skipping excluded scopes.
fn iter_cyclonedx_components<'a>(
    component: &'a Value,
    is_root: bool,
    out: &mut Vec<(&'a Value, bool)>,
) {
    if component.get("scope").and_then(Value::as_str) == Some("excluded") {
        return;
    }
    out.push((component, is_root));
    if let Some(nested) = component.get("components").and_then(Value::as_array) {
        for child in nested {
            if child.is_object() {
                iter_cyclonedx_components(child, false, out);
            }
        }
    }
}

/// Read a non-empty string field from a CycloneDX component.
fn cyclonedx_string(component: &Value, key: &str) -> Option<String> {
    component
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Return whether the CycloneDX root component is the built wheel itself.
fn is_python_wheel_root(component: &Value, purl: Option<&str>, name: &str, version: &str) -> bool {
    let Some(purl) = purl else {
        return false;
    };
    let Some(rest) = purl.strip_prefix("pkg:pypi/") else {
        return false;
    };
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let Some((purl_name, purl_version)) = rest.split_once('@') else {
        return false;
    };
    let purl_name = percent_decode(purl_name);
    let purl_version = percent_decode(purl_version);
    if purl_name.is_empty() || purl_version.is_empty() {
        return false;
    }
    canonicalize(&purl_name) == canonicalize(name)
        && versions_match(&purl_version, version)
        && cyclonedx_string(component, "name")
            .is_none_or(|component_name| canonicalize(&component_name) == canonicalize(name))
        && cyclonedx_string(component, "version")
            .is_none_or(|component_version| versions_match(&component_version, version))
}

/// Compare two version strings as PEP 440, falling back to string equality.
fn versions_match(left: &str, right: &str) -> bool {
    match (left.parse::<Version>(), right.parse::<Version>()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Decode percent escapes in a purl component.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Value of one hexadecimal digit.
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Stable identity of a CycloneDX component: its purl, else its coordinates.
fn cyclonedx_component_identity(component: &Value, purl: Option<&str>) -> String {
    if let Some(purl) = purl {
        return format!("purl:{purl}");
    }
    format!(
        "component:{}\0{}\0{}\0{}",
        cyclonedx_string(component, "type").unwrap_or_default(),
        cyclonedx_string(component, "group").unwrap_or_default(),
        cyclonedx_string(component, "name").unwrap_or_default(),
        cyclonedx_string(component, "version").unwrap_or_default(),
    )
}

/// SPDX id derived from a CycloneDX component identity.
fn cyclonedx_spdx_id(identity: &str) -> String {
    let digest = hex_lower(&Sha256::digest(identity.as_bytes()));
    format!("SPDXRef-cyclonedx-{}", &digest[..20])
}

/// Declared license expression of a CycloneDX component, or `None`.
fn cyclonedx_license_expression(component: &Value) -> Option<String> {
    let licenses = component.get("licenses").and_then(Value::as_array)?;
    let mut expressions: Vec<String> = Vec::new();
    for choice in licenses {
        if !choice.is_object() {
            continue;
        }
        let expression = cyclonedx_string(choice, "expression").or_else(|| {
            choice
                .get("license")
                .and_then(|license| cyclonedx_string(license, "id"))
        });
        let Some(expression) = expression else {
            continue;
        };
        if let Some(canonical) = canonical_spdx(&expression) {
            expressions.push(canonical);
        } else {
            eprintln!(
                "warning: component {} has an invalid SPDX license expression {expression:?}; skipping it",
                cyclonedx_string(component, "purl")
                    .or_else(|| cyclonedx_string(component, "name"))
                    .unwrap_or_default()
            );
        }
    }
    if expressions.is_empty() {
        return None;
    }
    // Parenthesize OR expressions: SPDX gives AND higher precedence, so an
    // ungrouped OR would weaken the declaration.
    Some(
        expressions
            .iter()
            .map(|expression| {
                if expression.contains(" OR ") {
                    format!("({expression})")
                } else {
                    expression.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" AND "),
    )
}

/// SPDX checksums of a CycloneDX component, dropping invalid hashes.
fn cyclonedx_checksums(component: &Value) -> Vec<Checksum> {
    let Some(hashes) = component.get("hashes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut checksums = Vec::new();
    for hash in hashes {
        let Some(algorithm) = cyclonedx_string(hash, "alg") else {
            continue;
        };
        let Some(content) = cyclonedx_string(hash, "content") else {
            continue;
        };
        let Some((normalized, length)) = spdx_checksum_algorithm(&algorithm) else {
            continue;
        };
        if content.len() != length || !content.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            eprintln!(
                "warning: component {} has an invalid {normalized} checksum {content:?}; skipping it",
                cyclonedx_string(component, "purl")
                    .or_else(|| cyclonedx_string(component, "name"))
                    .unwrap_or_default()
            );
            continue;
        }
        checksums.push(Checksum {
            algorithm: normalized.to_owned(),
            checksum_value: content.to_ascii_lowercase(),
        });
    }
    checksums
}

/// Map a CycloneDX hash algorithm name and digest length to SPDX.
fn spdx_checksum_algorithm(algorithm: &str) -> Option<(&'static str, usize)> {
    Some(match algorithm.to_ascii_uppercase().as_str() {
        "MD5" => ("MD5", 32),
        "SHA-1" => ("SHA1", 40),
        "SHA-224" => ("SHA224", 56),
        "SHA-256" => ("SHA256", 64),
        "SHA-384" => ("SHA384", 96),
        "SHA-512" => ("SHA512", 128),
        "SHA3-256" => ("SHA3-256", 64),
        "SHA3-384" => ("SHA3-384", 96),
        "SHA3-512" => ("SHA3-512", 128),
        "BLAKE2B-256" => ("BLAKE2b-256", 64),
        "BLAKE2B-384" => ("BLAKE2b-384", 96),
        "BLAKE2B-512" => ("BLAKE2b-512", 128),
        _ => return None,
    })
}

/// Build an SPDX package from a CycloneDX component.
fn cyclonedx_package(component: &Value, spdxid: String, purl: Option<&str>) -> SpdxPackage {
    let name = cyclonedx_string(component, "name")
        .or_else(|| purl.map(str::to_owned))
        .or_else(|| cyclonedx_string(component, "bom-ref"))
        .unwrap_or_else(|| "unknown".to_owned());
    let version =
        cyclonedx_string(component, "version").unwrap_or_else(|| "NOASSERTION".to_owned());
    let checksums = cyclonedx_checksums(component);
    SpdxPackage {
        spdxid,
        name,
        version_info: version,
        download_location: "NOASSERTION".to_owned(),
        supplier: "NOASSERTION".to_owned(),
        license_declared: cyclonedx_license_expression(component),
        license_concluded: None,
        license_comments: None,
        external_refs: purl.map(|locator| vec![purl_reference(locator.to_owned())]),
        checksums: if checksums.is_empty() {
            None
        } else {
            Some(checksums)
        },
        annotations: None,
        comment: cyclonedx_scope_comment(component),
    }
}

/// Add non-conflicting metadata from a duplicate CycloneDX component.
fn merge_cyclonedx_package(package: &mut SpdxPackage, component: &Value) {
    let checksums = cyclonedx_checksums(component);
    if !checksums.is_empty() {
        let existing = package.checksums.get_or_insert_with(Vec::new);
        for checksum in checksums {
            if !existing.iter().any(|item| {
                item.algorithm == checksum.algorithm
                    && item.checksum_value == checksum.checksum_value
            }) {
                existing.push(checksum);
            }
        }
    }
    if package.license_declared.is_none() {
        package.license_declared = cyclonedx_license_expression(component);
    }
    if package.comment.is_none() {
        package.comment = cyclonedx_scope_comment(component);
    }
}

/// `comment` field recording a non-required CycloneDX scope.
fn cyclonedx_scope_comment(component: &Value) -> Option<String> {
    match cyclonedx_string(component, "scope") {
        Some(scope) if scope != "required" => Some(format!("CycloneDX scope: {scope}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use regex::Regex;
    use serde_json::Value;

    use super::*;

    fn settings() -> SbomSettings {
        SbomSettings {
            supplier: "Organization: Red Hat".to_owned(),
            namespace: "https://www.redhat.com".to_owned(),
            creators: vec!["Organization: Red Hat".to_owned()],
            purl_type: "pypi".to_owned(),
            repository_url: Some("https://packages.redhat.com".to_owned()),
            filename: SBOM_FILENAME.to_owned(),
        }
    }

    fn version(text: &str) -> Version {
        text.parse().unwrap()
    }

    fn doc(metadata: &str) -> SpdxDocument {
        generate_sbom(
            &settings(),
            "demo",
            &version("1.2.3"),
            &version("1.2.3+local.1"),
            "cp314",
            metadata,
        )
    }

    #[test]
    fn test_generate_sbom_document_shape() {
        // Arrange / Act: one wheel carrying a plain MIT declaration.
        let doc = doc("Metadata-Version: 2.4\nLicense: MIT\n");

        // Assert: document header.
        assert_eq!(doc.spdx_version, "SPDX-2.3");
        assert_eq!(doc.data_license, "CC0-1.0");
        assert_eq!(doc.spdxid, "SPDXRef-DOCUMENT");
        assert_eq!(doc.name, "demo-1.2.3+local.1");
        assert!(
            doc.document_namespace
                .starts_with("https://www.redhat.com/demo-1.2.3%2Blocal.1-")
        );
        assert!(doc.document_namespace.ends_with(".spdx.json"));
        let uuid =
            Regex::new("[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}")
                .unwrap();
        assert!(
            uuid.is_match(&doc.document_namespace),
            "namespace must carry a v4 UUID: {}",
            doc.document_namespace
        );
        let iso = Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$").unwrap();
        assert!(iso.is_match(&doc.creation_info.created));
        assert_eq!(
            doc.creation_info.creators,
            vec![
                "Organization: Red Hat".to_owned(),
                format!("Tool: fromager-{}", env!("CARGO_PKG_VERSION")),
            ]
        );

        // Assert: the downstream wheel uses the version with the local suffix.
        assert_eq!(doc.packages.len(), 2);
        let wheel = &doc.packages[0];
        assert_eq!(wheel.name, "demo");
        assert_eq!(wheel.version_info, "1.2.3+local.1");
        assert_eq!(wheel.supplier, "Organization: Red Hat");
        assert_eq!(wheel.download_location, "NOASSERTION");
        assert!(
            wheel
                .spdxid
                .starts_with("SPDXRef-wheel-demo-1.2.3-local.1-")
        );
        let wheel_ref = wheel.external_refs.as_ref().unwrap();
        assert_eq!(wheel_ref[0].reference_category, "PACKAGE-MANAGER");
        assert_eq!(wheel_ref[0].reference_type, "purl");
        assert_eq!(
            wheel_ref[0].reference_locator,
            "pkg:pypi/demo@1.2.3%2Blocal.1?repository_url=https://packages.redhat.com"
        );

        // Assert: the upstream source uses the resolved version.
        let upstream = &doc.packages[1];
        assert_eq!(upstream.name, "demo");
        assert_eq!(upstream.version_info, "1.2.3");
        assert_eq!(upstream.supplier, "NOASSERTION");
        assert!(upstream.spdxid.starts_with("SPDXRef-upstream-demo-1.2.3-"));
        assert_eq!(
            upstream.external_refs.as_ref().unwrap()[0].reference_locator,
            "pkg:pypi/demo@1.2.3"
        );

        // Assert: the document describes the wheel, generated from the source.
        assert_eq!(doc.relationships.len(), 2);
        assert_eq!(doc.relationships[0].spdx_element_id, "SPDXRef-DOCUMENT");
        assert_eq!(doc.relationships[0].relationship_type, "DESCRIBES");
        assert_eq!(doc.relationships[0].related_spdx_element, wheel.spdxid);
        assert_eq!(doc.relationships[1].spdx_element_id, wheel.spdxid);
        assert_eq!(doc.relationships[1].relationship_type, "GENERATED_FROM");
        assert_eq!(doc.relationships[1].related_spdx_element, upstream.spdxid);
        assert_eq!(wheel.license_declared.as_deref(), Some("MIT"));
    }

    #[test]
    fn test_generate_sbom_annotates_the_wheel_with_its_target() {
        // Arrange / Act.
        let doc = doc("License: MIT\n");

        // Assert: the wheel package carries an OTHER annotation naming the
        // target it was built for, and the upstream entry carries none.
        let value = serde_json::to_value(&doc).unwrap();
        let annotations = value["packages"][0]["annotations"]
            .as_array()
            .expect("the wheel package must carry the target annotation");
        assert_eq!(annotations.len(), 1);
        assert_eq!(annotations[0]["annotationType"], "OTHER");
        assert_eq!(annotations[0]["comment"], "Python target: cp314");
        assert!(
            value["packages"][1].get("annotations").is_none(),
            "the upstream package must not carry the target annotation"
        );
    }

    #[test]
    fn test_license_expression_license_ref_is_extracted() {
        // Arrange / Act.
        let doc = doc("License-Expression: LicenseRef-Proprietary\n");

        // Assert: a named LicenseRef is declared, not given a text.
        assert_eq!(
            doc.packages[0].license_declared.as_deref(),
            Some("LicenseRef-Proprietary")
        );
        let extracted = doc.has_extracted_licensing_infos.as_ref().unwrap();
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].license_id, "LicenseRef-Proprietary");
        assert_eq!(extracted[0].name.as_deref(), Some("Proprietary"));
        assert_eq!(extracted[0].extracted_text, "NOASSERTION");
        assert!(
            extracted[0]
                .comment
                .as_deref()
                .unwrap()
                .contains("Declared in the upstream project's License-Expression")
        );
    }

    #[test]
    fn test_license_ambiguous_classifier_becomes_license_ref() {
        // Arrange / Act: BSD classifiers cannot choose NOR or AND.
        let doc = doc("Classifier: License :: OSI Approved :: BSD License\n");

        // Assert: no SPDX id is guessed; the raw declaration is extracted.
        let declared = doc.packages[0].license_declared.clone().unwrap();
        assert!(
            declared.starts_with("LicenseRef-license-osi-approved-bsd-license-"),
            "unexpected LicenseRef: {declared}"
        );
        assert!(
            doc.packages[0]
                .license_comments
                .as_deref()
                .unwrap()
                .contains(
                    "No unambiguous SPDX mapping for: License :: OSI Approved :: BSD License."
                )
        );
        assert_eq!(
            doc.packages[0].license_concluded.as_deref(),
            Some("NOASSERTION")
        );
        let extracted = doc.has_extracted_licensing_infos.as_ref().unwrap();
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].license_id, declared);
        assert_eq!(
            extracted[0].extracted_text,
            "License :: OSI Approved :: BSD License"
        );
    }

    #[test]
    fn test_license_expression_is_canonicalized() {
        // Arrange / Act: operators are canonicalized to uppercase.
        let doc = doc("License-Expression: MIT or Apache-2.0\n");

        // Assert.
        assert_eq!(
            doc.packages[0].license_declared.as_deref(),
            Some("MIT OR Apache-2.0")
        );
        assert!(
            doc.packages[0]
                .license_comments
                .as_deref()
                .unwrap()
                .contains("(License-Expression)")
        );
        assert!(doc.has_extracted_licensing_infos.is_none());
    }

    #[test]
    fn test_license_curated_free_text_maps_to_spdx() {
        // Arrange / Act: a common free-text spelling maps without guessing.
        let doc = doc("License: Apache License 2.0\n");

        // Assert.
        assert_eq!(
            doc.packages[0].license_declared.as_deref(),
            Some("Apache-2.0")
        );
    }

    #[test]
    fn test_license_unmapped_free_text_becomes_license_ref() {
        // Arrange / Act.
        let doc = doc("License: BSD License\n");

        // Assert: the text is preserved and quoted as the extracted text.
        let declared = doc.packages[0].license_declared.clone().unwrap();
        assert!(declared.starts_with("LicenseRef-bsd-license-"));
        let extracted = doc.has_extracted_licensing_infos.as_ref().unwrap();
        assert_eq!(extracted[0].extracted_text, "BSD License");
    }

    #[test]
    fn test_license_absent_is_noassertion() {
        // Arrange / Act.
        let doc = doc("Metadata-Version: 2.4\nName: demo\n");

        // Assert.
        assert_eq!(
            doc.packages[0].license_declared.as_deref(),
            Some("NOASSERTION")
        );
        assert_eq!(
            doc.packages[0].license_concluded.as_deref(),
            Some("NOASSERTION")
        );
        assert_eq!(
            doc.packages[0].license_comments.as_deref(),
            Some(
                "No license information found in the upstream project's declared Python \
                 package metadata."
            )
        );
        assert!(doc.has_extracted_licensing_infos.is_none());
    }

    #[test]
    fn test_merge_cyclonedx_preserves_original_and_adds_relationships() {
        // Arrange: a dist-info with maturin's CycloneDX SBOM.
        let dir = tempfile::tempdir().unwrap();
        let sboms = dir.path().join("demo-1.2.3.dist-info/sboms");
        fs::create_dir_all(&sboms).unwrap();
        let cyclonedx = r#"{
  "bomFormat": "CycloneDX",
  "specVersion": "1.5",
  "metadata": {
    "component": {
      "type": "library",
      "name": "demo",
      "version": "1.2.3",
      "purl": "pkg:pypi/demo@1.2.3"
    }
  },
  "components": [
    {"type": "library", "name": "serde", "version": "1.0.0", "purl": "pkg:cargo/serde@1.0.0"}
  ]
}
"#;
        let original = sboms.join("rust.cyclonedx.json");
        fs::write(&original, cyclonedx).unwrap();
        let mut doc = doc("License: MIT\n");

        // Act.
        merge_cyclonedx_sboms(&mut doc, &sboms, "demo", "1.2.3", SBOM_FILENAME);

        // Assert: the original file is untouched and the component is merged.
        assert_eq!(fs::read_to_string(&original).unwrap(), cyclonedx);
        assert_eq!(doc.packages.len(), 3);
        let serde = &doc.packages[2];
        assert_eq!(serde.name, "serde");
        assert_eq!(serde.version_info, "1.0.0");
        assert_eq!(
            serde.external_refs.as_ref().unwrap()[0].reference_locator,
            "pkg:cargo/serde@1.0.0"
        );
        assert!(serde.spdxid.starts_with("SPDXRef-cyclonedx-"));
        let relationship = doc.relationships.last().unwrap();
        assert_eq!(relationship.spdx_element_id, doc.packages[0].spdxid);
        assert_eq!(relationship.relationship_type, "CONTAINS");
        assert_eq!(relationship.related_spdx_element, serde.spdxid);

        // Assert: the root component is the wheel itself and is not duplicated.
        assert!(
            doc.packages
                .iter()
                .all(|package| package.name != "pkg:pypi/demo@1.2.3")
        );
    }

    #[test]
    fn test_write_sbom_without_settings_writes_nothing() {
        // Arrange.
        let dir = tempfile::tempdir().unwrap();
        let dist_info = dir.path().join("demo-1.2.3.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(dist_info.join("METADATA"), "License: MIT\n").unwrap();

        // Act.
        let written = write_sbom(
            &dist_info,
            &Settings::default(),
            "demo",
            &version("1.2.3"),
            &version("1.2.3"),
            "cp312",
        )
        .unwrap();

        // Assert.
        assert!(written.is_none());
        assert!(!dist_info.join("sboms").exists());
    }

    #[test]
    fn test_write_sbom_writes_indented_document() {
        // Arrange.
        let dir = tempfile::tempdir().unwrap();
        let dist_info = dir.path().join("demo-1.2.3.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(dist_info.join("METADATA"), "License: MIT\n").unwrap();
        let settings = Settings {
            sbom: Some(settings()),
            ..Settings::default()
        };

        // Act.
        let written = write_sbom(
            &dist_info,
            &settings,
            "demo",
            &version("1.2.3"),
            &version("1.2.3+local.1"),
            "cp314",
        )
        .unwrap()
        .unwrap();

        // Assert: the file is the SPDX document, indented by two spaces.
        assert_eq!(written, dist_info.join("sboms").join(SBOM_FILENAME));
        let contents = fs::read_to_string(&written).unwrap();
        assert!(contents.ends_with('\n'));
        let parsed: Value = serde_json::from_str(&contents).unwrap();
        assert_eq!(parsed["spdxVersion"], "SPDX-2.3");
        assert_eq!(parsed["packages"][0]["versionInfo"], "1.2.3+local.1");
        assert!(contents.contains("\n  \"spdxVersion\": \"SPDX-2.3\""));
    }

    #[test]
    fn test_write_sbom_honors_the_configured_filename() {
        // Arrange: the release contract lets a settings file rename the
        // generated SPDX document inside `.dist-info/sboms/`.
        let dir = tempfile::tempdir().unwrap();
        let dist_info = dir.path().join("demo-1.2.3.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(dist_info.join("METADATA"), "License: MIT\n").unwrap();
        let settings = Settings {
            sbom: Some(SbomSettings {
                filename: "acme.spdx.json".to_owned(),
                ..settings()
            }),
            ..Settings::default()
        };

        // Act.
        let written = write_sbom(
            &dist_info,
            &settings,
            "demo",
            &version("1.2.3"),
            &version("1.2.3"),
            "cp312",
        )
        .unwrap()
        .unwrap();

        // Assert: only the configured name is written.
        assert_eq!(written, dist_info.join("sboms/acme.spdx.json"));
        assert!(written.is_file());
        assert!(!dist_info.join("sboms").join(SBOM_FILENAME).exists());
    }

    #[test]
    fn test_write_sbom_rejects_a_filename_with_path_separators() {
        // Arrange: a settings file must not be able to escape `sboms/`.
        let dir = tempfile::tempdir().unwrap();
        let dist_info = dir.path().join("demo-1.2.3.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(dist_info.join("METADATA"), "License: MIT\n").unwrap();
        let settings = Settings {
            sbom: Some(SbomSettings {
                filename: "../escape.spdx.json".to_owned(),
                ..settings()
            }),
            ..Settings::default()
        };

        // Act.
        let result = write_sbom(
            &dist_info,
            &settings,
            "demo",
            &version("1.2.3"),
            &version("1.2.3"),
            "cp312",
        );

        // Assert.
        let err = result.unwrap_err();
        assert!(
            format!("{err:#}").contains("filename"),
            "unexpected error: {err:#}"
        );
    }
}
