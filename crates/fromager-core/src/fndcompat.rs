//! Compatibility surface for fondue's `fromager` adapter.
//!
//! `fnd` drives the binary as if it were upstream fromager: a `bootstrap`
//! subcommand run with the output directory as the working directory, and a
//! remote wheel cache consulted before a package is built. This module holds
//! the two pieces of that contract that are not plain pipeline stages: the
//! cache gate and the mapping of our work directory onto fromager's repository
//! layout.
//!
//! The layout mapping writes the built wheels to `wheels-repo/downloads/` and
//! every source distribution to `sdists-repo/builds/`, relative to the output
//! root. The graph already lives at `work-dir/graph.json`, which is where
//! `fnd` reads it.

use std::path::{Path, PathBuf};

use anyhow::Result;
use pep440_rs::Version;
use reqwest::StatusCode;

use crate::finish::finish_into;
use crate::index::{CachedWheel, IndexClient, select_cached_wheel};
use crate::netrc::Netrc;
use crate::prepare::{DownloadAuth, DownloadFailure, download_checked_with_auth};
use crate::pytarget::PyTarget;

/// Directory, relative to the output root, receiving the built wheels.
pub const WHEELS_DOWNLOADS_DIR: &str = "wheels-repo/downloads";
/// Directory, relative to the output root, receiving the source distributions.
pub const SDISTS_BUILDS_DIR: &str = "sdists-repo/builds";

/// Collect a completed build into fromager's repository layout.
///
/// `output_root` is the directory `fnd` runs the process in. Wheels land in
/// [`WHEELS_DOWNLOADS_DIR`] and source distributions in [`SDISTS_BUILDS_DIR`];
/// `work-dir/graph.json` is already in place.
pub async fn finish_fromager_layout(work_dir: &Path, output_root: &Path) -> Result<()> {
    let wheels = output_root.join(WHEELS_DOWNLOADS_DIR);
    let sdists = output_root.join(SDISTS_BUILDS_DIR);
    finish_into(work_dir, &wheels, &sdists).await
}

/// A remote wheel cache consulted before a package is built.
///
/// The cache is a PEP 691 simple index. Looking a package up is best effort:
/// a 404 is a miss, and a network or parse failure is reported and treated as
/// a miss so a cache outage never prevents a build. When the netrc file carries
/// credentials for the cache's host, they are sent as HTTP basic auth. A real
/// hit is downloaded with its published SHA-256 digest and skips the build.
pub struct WheelCache {
    client: IndexClient,
    base_url: String,
    /// Credentials matched to the blob URL's own host at download time.
    netrc: Netrc,
}

impl WheelCache {
    /// Build a cache client for the simple index rooted at `base_url`.
    pub fn new(base_url: String) -> Self {
        Self::with_netrc(base_url, Netrc::load())
    }

    /// Build a cache client with explicit netrc credentials.
    ///
    /// Used by tests and by a caller that already holds a loaded [`Netrc`].
    pub fn with_netrc(base_url: String, netrc: Netrc) -> Self {
        Self {
            client: IndexClient::with_netrc(Vec::new(), netrc.clone()),
            base_url,
            netrc,
        }
    }

    /// The cache's simple index URL, used as an extra index for uv installs.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Find a wheel matching `canonical_name`, exactly `version`, and
    /// `build_tag` whose tags serve `target`.
    ///
    /// Returns `None` on a miss, a 404, or an unreadable cache response. Every
    /// failure is logged and treated as a miss so a cache problem only costs
    /// build time.
    pub async fn find(
        &self,
        canonical_name: &str,
        version: &Version,
        build_tag: &str,
        target: PyTarget,
    ) -> Result<Option<CachedWheel>> {
        let body = match self
            .client
            .fetch_project_page(&self.base_url, canonical_name)
            .await
        {
            Ok(Some(body)) => body,
            Ok(None) => return Ok(None),
            Err(err) => {
                if is_auth_failure(&err) {
                    eprintln!(
                        "warning: the remote wheel cache for {canonical_name} rejected the requests as unauthenticated; add credentials for its host to NETRC, the cache is disabled for {canonical_name} and the package will be rebuilt"
                    );
                } else {
                    eprintln!(
                        "warning: cannot query the wheel cache for {canonical_name}: {err:#}; the package will be rebuilt"
                    );
                }
                return Ok(None);
            }
        };
        match select_cached_wheel(&body, canonical_name, version, build_tag, target) {
            Ok(hit) => Ok(hit),
            Err(err) => {
                eprintln!(
                    "warning: cannot read the wheel cache for {canonical_name}: {err:#}; the package will be rebuilt"
                );
                Ok(None)
            }
        }
    }

    /// Download a cached wheel into `dest`, verifying its published digest.
    ///
    /// Credentials come from the netrc entry for the *blob URL's* host, never
    /// from the cache page's host: a page may reference a third-party file host,
    /// and the cache host's credentials must not leak to it. A blob host with
    /// its own netrc entry, in turn, is authenticated normally.
    pub async fn download(
        &self,
        cached: &CachedWheel,
        dest: &Path,
    ) -> Result<PathBuf, DownloadFailure> {
        download_checked_with_auth(
            &cached.url,
            &cached.sha256,
            dest,
            &DownloadAuth::netrc(self.netrc.clone()),
        )
        .await
    }
}

/// Whether `error` came from an HTTP 401 or 403 response.
///
/// The gate authenticates with the netrc credentials of the cache's host, so
/// this case gets a dedicated, actionable warning instead of a generic query
/// failure.
fn is_auth_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            .is_some_and(|status| {
                matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
            })
    })
}
