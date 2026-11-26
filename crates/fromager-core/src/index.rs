//! Client for the PEP 691 JSON simple index.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use pep440_rs::Version;
use reqwest::header::ACCEPT;
use serde::Deserialize;

use crate::config::IndexConfig;
use crate::requirements::canonicalize;

/// Accept header value for the PEP 691 JSON simple API.
const SIMPLE_JSON_MEDIA_TYPE: &str = "application/vnd.pypi.simple.v1+json";
/// Timeout for one index request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Attempts per index: the initial request plus one retry.
const ATTEMPTS: usize = 2;
/// Archive extensions used by source distributions.
const SDIST_EXTENSIONS: [&str; 5] = [".tar.gz", ".tar.bz2", ".tar.xz", ".zip", ".tgz"];

/// A source distribution selected from an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdistFile {
    /// File name as published on the index.
    pub filename: String,
    /// Download URL.
    pub url: String,
    /// Hex-encoded SHA-256 digest.
    pub sha256: String,
}

/// A PEP 691 simple index response, reduced to the fields selection needs.
#[derive(Debug, Deserialize)]
struct SimpleIndex {
    files: Vec<SimpleFile>,
}

/// One file in a PEP 691 response.
#[derive(Debug, Deserialize)]
struct SimpleFile {
    filename: String,
    url: String,
    #[serde(default)]
    hashes: HashMap<String, String>,
    /// Carried by the PyPI JSON API; PEP 691 servers usually omit it.
    #[serde(default)]
    packagetype: Option<String>,
}

/// Select the source distribution for `version` from a simple index response.
///
/// `canonical_name` must already be canonicalized. Files are matched by the
/// version parsed from their file name, never by substring: `3.9.0` does not
/// match `3.9.0rc1` or `3.19.0`. When a version ships several source archive
/// types, `.tar.gz` wins.
pub fn select_sdist(body: &str, canonical_name: &str, version: &Version) -> Result<SdistFile> {
    let index: SimpleIndex = serde_json::from_str(body)
        .with_context(|| format!("parsing simple index response for {canonical_name}"))?;
    let matching: Vec<&SimpleFile> = index
        .files
        .iter()
        .filter(|file| {
            is_sdist(file)
                && sdist_version(&file.filename, canonical_name).as_ref() == Some(version)
        })
        .collect();
    let chosen = matching
        .iter()
        .find(|file| file.filename.ends_with(".tar.gz"))
        .or_else(|| matching.first())
        .copied();
    let Some(file) = chosen else {
        bail!("no sdist found for {canonical_name} {version}");
    };
    let sha256 = file
        .hashes
        .get("sha256")
        .with_context(|| format!("sdist {} has no sha256 digest", file.filename))?;
    Ok(SdistFile {
        filename: file.filename.clone(),
        url: file.url.clone(),
        sha256: sha256.clone(),
    })
}

/// Whether `file` is a source distribution.
///
/// The `packagetype` field is used when present; otherwise the type is
/// inferred from the file name, which is all a PEP 691 response provides.
fn is_sdist(file: &SimpleFile) -> bool {
    match file.packagetype.as_deref() {
        Some(package_type) => package_type == "sdist",
        None => SDIST_EXTENSIONS
            .iter()
            .any(|extension| file.filename.ends_with(extension)),
    }
}

/// Parse the version from an sdist file name.
///
/// Strips the archive extension, then scans for a `-` where the prefix
/// canonicalizes to `canonical_name` and the suffix parses as a PEP 440
/// version. Project names may contain `-`, so every split point is tried.
fn sdist_version(filename: &str, canonical_name: &str) -> Option<Version> {
    let stem = SDIST_EXTENSIONS
        .iter()
        .find_map(|extension| filename.strip_suffix(extension))?;
    let mut end = stem.len();
    while let Some(dash) = stem[..end].rfind('-') {
        let (name, version) = (&stem[..dash], &stem[dash + 1..]);
        if canonicalize(name) == canonical_name
            && let Ok(version) = version.parse()
        {
            return Some(version);
        }
        end = dash;
    }
    None
}

/// Client that looks up source distributions across ordered simple indexes.
pub struct IndexClient {
    client: reqwest::Client,
    indexes: Vec<IndexConfig>,
}

impl IndexClient {
    /// Build a client for `indexes`, consulted in order.
    pub fn new(indexes: Vec<IndexConfig>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("building an HTTP client cannot fail");
        Self { client, indexes }
    }

    /// Find the sdist for `canonical_name` at `version`.
    ///
    /// Indexes are tried in order and the first hit wins. M0 has no
    /// prebuilt-wheel fallback, so finding no sdist is an error.
    pub async fn find_sdist(&self, canonical_name: &str, version: &Version) -> Result<SdistFile> {
        let mut failures = Vec::new();
        for index in &self.indexes {
            let url = format!("{}/{canonical_name}/", index.url.trim_end_matches('/'));
            let result = match self.fetch(&url).await {
                Ok(body) => select_sdist(&body, canonical_name, version),
                Err(err) => Err(err),
            };
            match result {
                Ok(file) => return Ok(file),
                Err(err) => failures.push(format!("{}: {err:#}", index.name)),
            }
        }
        bail!(
            "no sdist found for {canonical_name} {version} in any configured index ({})",
            failures.join("; ")
        )
    }

    /// GET `url` as PEP 691 JSON, retrying once.
    async fn fetch(&self, url: &str) -> Result<String> {
        let mut last_error = None;
        for _ in 0..ATTEMPTS {
            match self.request(url).await {
                Ok(body) => return Ok(body),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.expect("at least one attempt is made"))
    }

    /// Perform one request and return the body.
    async fn request(&self, url: &str) -> Result<String> {
        self.client
            .get(url)
            .header(ACCEPT, SIMPLE_JSON_MEDIA_TYPE)
            .send()
            .await
            .with_context(|| format!("requesting {url}"))?
            .error_for_status()
            .with_context(|| format!("requesting {url}"))?
            .text()
            .await
            .with_context(|| format!("reading response from {url}"))
    }
}
