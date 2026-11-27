//! GitHub and GitLab tag listing for the `*-tag-git` and `*-tag-download`
//! source providers.
//!
//! Both APIs return a JSON array of tags and paginate with an RFC 8288 `Link`
//! header carrying `rel="next"`. A tag's name is matched by the profile's
//! regular expression (compiled here, at use, with exactly one capture group)
//! and the first group is parsed as a PEP 440 version; tags that do not match
//! or do not parse are skipped.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use pep440_rs::Version;
use regex::Regex;
use reqwest::header::{HeaderMap, LINK, LOCATION};
use reqwest::redirect::Policy;
use serde::Deserialize;

use crate::index::UploadTime;
use crate::source::{ProjectUrl, SourceResolver};

/// GitHub API base URL used when a profile does not override it.
pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";

/// GitHub's recommended API version, sent with every GitHub API request.
pub const GITHUB_API_VERSION: &str = "2022-11-28";
/// Header carrying [`GITHUB_API_VERSION`].
pub const GITHUB_API_VERSION_HEADER: &str = "X-GitHub-Api-Version";

/// Timeout for one tag-listing request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Attempts per page: the initial request plus four retries.
const ATTEMPTS: u32 = 5;
/// Delay before the first retry; each retry doubles it.
const RETRY_BASE_DELAY: Duration = Duration::from_millis(200);
/// Hard cap on pages, so a broken `Link` chain cannot loop forever.
const MAX_PAGES: usize = 100;
/// Hard cap on redirects for one request.
const MAX_REDIRECTS: usize = 5;

/// The GitHub token from the environment, preferring `GH_TOKEN` like the gh CLI.
///
/// An empty value is treated as unset. The token never leaves this process:
/// only the HTTP client that calls the GitHub API reads it.
pub fn github_token() -> Option<String> {
    select_github_token(
        std::env::var("GH_TOKEN").ok(),
        std::env::var("GITHUB_TOKEN").ok(),
    )
}

/// Pick the first non-empty token, preferring `GH_TOKEN` like the gh CLI.
fn select_github_token(gh_token: Option<String>, github_token: Option<String>) -> Option<String> {
    [gh_token, github_token]
        .into_iter()
        .flatten()
        .find(|token| !token.trim().is_empty())
}

/// Which API a tag lister talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagHost {
    /// The GitHub REST API.
    Github {
        /// API base URL, without a trailing slash.
        api_url: String,
        /// Organization or user that owns the repository.
        org: String,
        /// Repository name.
        repo: String,
    },
    /// A GitLab instance's REST API.
    Gitlab {
        /// Scheme and host, such as `https://gitlab.example`.
        server: String,
        /// Project path, such as `group/sub/repo`.
        project_path: String,
    },
}

impl TagHost {
    /// Build a GitHub host from a validated project URL and an optional API
    /// override.
    pub fn github(project_url: &str, api_url: Option<&str>) -> Result<Self> {
        let project = ProjectUrl::parse(project_url)?;
        ensure!(
            project.host().eq_ignore_ascii_case("github.com"),
            "github project_url `{project_url}` must be on github.com"
        );
        ensure!(
            project.depth() == 2,
            "github project_url `{project_url}` must name exactly org/repo"
        );
        let [org, repo] = project.segments() else {
            bail!("github project_url `{project_url}` must name exactly org/repo");
        };
        Ok(Self::Github {
            api_url: api_url
                .unwrap_or(DEFAULT_GITHUB_API)
                .trim_end_matches('/')
                .to_owned(),
            org: org.clone(),
            repo: repo.clone(),
        })
    }

    /// Build a GitLab host from a validated project URL and an optional API
    /// override.
    ///
    /// Without an override the GitLab server is the project URL's scheme and
    /// host; the API lives under `/api/v4`.
    pub fn gitlab(project_url: &str, api_url: Option<&str>) -> Result<Self> {
        let project = ProjectUrl::parse(project_url)?;
        ensure!(
            project.depth() >= 2,
            "gitlab project_url `{project_url}` must name at least two path segments, such as group/repo"
        );
        let server = match api_url {
            Some(api_url) => api_url.trim_end_matches('/').to_owned(),
            None => project.server().to_owned(),
        };
        Ok(Self::Gitlab {
            server,
            project_path: project.path(),
        })
    }

    /// Whether the host reports a candidate timestamp.
    pub fn supports_upload_time(&self) -> bool {
        matches!(self, Self::Gitlab { .. })
    }

    /// The URL of the first page of tags.
    pub fn first_page_url(&self) -> String {
        match self {
            Self::Github { api_url, org, repo } => format!(
                "{api_url}/repos/{}/{}/tags",
                percent_encode(org),
                percent_encode(repo)
            ),
            Self::Gitlab {
                server,
                project_path,
            } => format!(
                "{server}/api/v4/projects/{}/repository/tags",
                percent_encode(project_path)
            ),
        }
    }
}

/// One tag that matches the profile's matcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagCandidate {
    /// PEP 440 version parsed from the matcher's capture group.
    pub version: Version,
    /// Tag name as published by the API.
    pub tag: String,
    /// Commit the tag points at.
    pub commit: String,
    /// Upload time learned from the provider, when it reports one.
    pub upload_time: Option<UploadTime>,
    /// GitHub's archive URL for the tag, when the API returned one.
    pub tarball_url: Option<String>,
}

/// A compiled tag matcher.
///
/// The pattern must have exactly one capture group. Compilation happens here
/// rather than when the settings load, so a bad expression surfaces as an error
/// the first time a tag is matched.
#[derive(Debug, Clone)]
pub struct Matcher {
    regex: Regex,
}

impl Matcher {
    /// Compile `pattern`, requiring exactly one capturing group.
    pub fn new(pattern: &str) -> Result<Self> {
        let regex =
            Regex::new(pattern).with_context(|| format!("compiling matcher regex `{pattern}`"))?;
        let groups = regex.captures_len().saturating_sub(1);
        ensure!(
            groups == 1,
            "matcher `{pattern}` must have exactly one capture group, found {groups}"
        );
        Ok(Self { regex })
    }

    /// Match `tag` the way Python's `re.match` does and parse group 1.
    ///
    /// The match must start at the beginning of the tag name, and a group that
    /// is not a valid PEP 440 version yields `None`.
    pub fn match_version(&self, tag: &str) -> Option<Version> {
        let captures = self.regex.captures(tag)?;
        if captures.get(0)?.start() != 0 {
            return None;
        }
        captures.get(1)?.as_str().parse().ok()
    }
}

/// Lists the tags of one git project.
pub struct TagLister {
    client: reqwest::Client,
    host: TagHost,
    matcher: Matcher,
    /// Token sent to the GitHub API host only.
    token: Option<String>,
    /// Host of the GitHub API base, when this lister talks to GitHub.
    api_host: Option<String>,
}

impl TagLister {
    /// Build a lister for `host` using `matcher` and the environment's token.
    pub fn new(host: TagHost, matcher: &str) -> Result<Self> {
        Self::with_token(host, matcher, github_token())
    }

    /// Build a lister with an explicit token, for tests and callers that
    /// already resolved one.
    ///
    /// The token is bound to the GitHub API host in `host`; a GitLab lister
    /// ignores it, and a redirect target on another host never receives it.
    pub fn with_token(host: TagHost, matcher: &str, token: Option<String>) -> Result<Self> {
        // Redirects are followed by `request` so the token is re-evaluated for
        // each host instead of being forwarded by the client.
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .context("building the tag-listing HTTP client")?;
        let api_host = match &host {
            TagHost::Github { api_url, .. } => reqwest::Url::parse(api_url)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned)),
            TagHost::Gitlab { .. } => None,
        };
        Ok(Self {
            client,
            host,
            matcher: Matcher::new(matcher)?,
            token,
            api_host,
        })
    }

    /// Build a lister for a git tag profile, or `None` for another provider.
    pub fn for_resolver(source: &SourceResolver) -> Result<Option<Self>> {
        match source {
            SourceResolver::GithubTagGit {
                project_url,
                api_url,
                matcher,
                ..
            }
            | SourceResolver::GithubTagDownload {
                project_url,
                api_url,
                matcher,
                ..
            } => {
                let host = TagHost::github(project_url, api_url.as_deref())?;
                Ok(Some(Self::new(host, matcher)?))
            }
            SourceResolver::GitlabTagGit {
                project_url,
                api_url,
                matcher,
                ..
            }
            | SourceResolver::GitlabTagDownload {
                project_url,
                api_url,
                matcher,
                ..
            } => {
                let host = TagHost::gitlab(project_url, api_url.as_deref())?;
                Ok(Some(Self::new(host, matcher)?))
            }
            _ => Ok(None),
        }
    }

    /// Whether the provider reports candidate timestamps.
    pub fn supports_upload_time(&self) -> bool {
        self.host.supports_upload_time()
    }

    /// List every tag that matches the matcher, following pagination.
    pub async fn candidates(&self) -> Result<Vec<TagCandidate>> {
        let mut url = Some(self.host.first_page_url());
        let mut raw = Vec::new();
        let mut pages = 0;
        while let Some(page_url) = url {
            ensure!(pages < MAX_PAGES, "tag listing exceeded {MAX_PAGES} pages");
            let (body, headers) = self.get(&page_url).await?;
            match self.host {
                TagHost::Github { .. } => raw.extend(parse_github_tags(&body)?),
                TagHost::Gitlab { .. } => raw.extend(parse_gitlab_tags(&body)?),
            }
            url = headers
                .get(LINK)
                .and_then(|value| value.to_str().ok())
                .and_then(next_link);
            pages += 1;
        }
        Ok(raw
            .into_iter()
            .filter_map(|entry| {
                let commit = entry.commit?;
                let version = self.matcher.match_version(&entry.name)?;
                Some(TagCandidate {
                    version,
                    tag: entry.name,
                    commit,
                    upload_time: entry.upload_time,
                    tarball_url: entry.tarball_url,
                })
            })
            .collect())
    }

    /// GET `url`, retrying with exponential backoff.
    async fn get(&self, url: &str) -> Result<(String, HeaderMap)> {
        let mut last_error = None;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                let factor = 1_u32 << (attempt - 1).min(6);
                tokio::time::sleep(RETRY_BASE_DELAY.saturating_mul(factor)).await;
            }
            match self.request(url).await {
                Ok(response) => return Ok(response),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.expect("at least one attempt is made"))
    }

    /// Perform one request and return the final body and headers.
    ///
    /// Redirects are followed here, one hop at a time, so the token and the
    /// GitHub API headers are decided per host: a redirect to another host is
    /// requested unauthenticated.
    async fn request(&self, url: &str) -> Result<(String, HeaderMap)> {
        let mut current = url.to_owned();
        for redirect in 0..=MAX_REDIRECTS {
            let response = self.send_once(&current).await?;
            if response.status().is_redirection() {
                ensure!(
                    redirect < MAX_REDIRECTS,
                    "requesting {url} exceeded {MAX_REDIRECTS} redirects"
                );
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .with_context(|| {
                        format!("the redirect from {current} carries no usable Location header")
                    })?;
                current = reqwest::Url::parse(&current)
                    .with_context(|| format!("parsing {current}"))?
                    .join(location)
                    .with_context(|| format!("resolving the redirect location `{location}`"))?
                    .to_string();
                continue;
            }
            let response = response
                .error_for_status()
                .with_context(|| format!("requesting {current}"))?;
            let headers = response.headers().clone();
            let body = response
                .text()
                .await
                .with_context(|| format!("reading response from {current}"))?;
            return Ok((body, headers));
        }
        bail!("requesting {url} exceeded {MAX_REDIRECTS} redirects")
    }

    /// Send one request, attaching the GitHub token only to the API host.
    async fn send_once(&self, url: &str) -> Result<reqwest::Response> {
        let mut request = self.client.get(url).header("User-Agent", crate::USER_AGENT);
        if self.host_is_api(url) {
            request = request.header(GITHUB_API_VERSION_HEADER, GITHUB_API_VERSION);
        }
        if self.token_applies(url) {
            let token = self
                .token
                .as_deref()
                .expect("token_applies implies a configured token");
            request = request.bearer_auth(token);
        }
        request
            .send()
            .await
            .with_context(|| format!("requesting {url}"))
    }

    /// Whether `url` names the configured GitHub API host.
    fn host_is_api(&self, url: &str) -> bool {
        self.api_host.as_deref().is_some_and(|api_host| {
            reqwest::Url::parse(url)
                .ok()
                .and_then(|url| {
                    url.host_str()
                        .map(|host| host.eq_ignore_ascii_case(api_host))
                })
                .unwrap_or(false)
        })
    }

    /// Whether the configured token may be sent to `url`.
    ///
    /// The token is bound to the GitHub API host and sent only over https, so a
    /// redirect that downgrades to plain http never receives it. A GitLab host
    /// or a redirect target on another host never qualifies.
    fn token_applies(&self, url: &str) -> bool {
        self.host_is_api(url)
            && self.token.as_deref().is_some_and(|token| !token.is_empty())
            && reqwest::Url::parse(url).is_ok_and(|url| url.scheme() == "https")
    }
}

/// Pick the candidate whose version equals `version`, if any.
pub fn candidate_for_version<'a>(
    candidates: &'a [TagCandidate],
    version: &Version,
) -> Option<&'a TagCandidate> {
    candidates
        .iter()
        .find(|candidate| candidate.version == *version)
}

/// Pick the highest matching candidate.
///
/// Ties keep the first candidate in API order, which makes the choice
/// deterministic.
pub fn latest_candidate(candidates: &[TagCandidate]) -> Option<&TagCandidate> {
    let mut latest = candidates.first()?;
    for candidate in &candidates[1..] {
        if candidate.version > latest.version {
            latest = candidate;
        }
    }
    Some(latest)
}

/// Build a GitLab archive URL for `tag`.
///
/// The project path keeps its `/` separators; the tag and the file name are
/// percent-encoded so a tag such as `release/1.0` cannot change the path.
pub fn gitlab_archive_url(project_url: &str, tag: &str) -> Result<String> {
    validate_tag_name(tag)?;
    let project = ProjectUrl::parse(project_url)?;
    let path = project
        .segments()
        .iter()
        .map(|segment| percent_encode(segment))
        .collect::<Vec<_>>()
        .join("/");
    let tag = percent_encode(tag);
    let name = percent_encode(project.repo_name());
    Ok(format!(
        "{}/{path}/-/archive/{tag}/{name}-{tag}.tar.gz",
        project.server()
    ))
}

/// Validate a tag name before it enters an argv or a URL.
///
/// The allowed set is ASCII alphanumerics and `.`, `-`, `_`, `/`, `+`. This
/// rejects whitespace, control characters, shell metacharacters, and the
/// separators (`@`, `#`, `?`, `%`) that would break the `git+url@tag` plan URL
/// or a constructed archive URL. A leading `-` is rejected so git cannot read
/// the tag as an option.
pub fn validate_tag_name(tag: &str) -> Result<()> {
    ensure!(!tag.is_empty(), "a git tag name must not be empty");
    ensure!(
        tag.len() <= 255,
        "git tag name `{tag}` must be at most 255 bytes"
    );
    ensure!(
        !tag.starts_with('-'),
        "git tag name `{tag}` must not start with `-`"
    );
    ensure!(
        !tag.chars()
            .any(|character| character.is_whitespace() || character.is_control()),
        "git tag name `{tag}` must not contain whitespace or control characters"
    );
    ensure!(
        tag.chars()
            .all(|character| character.is_ascii_alphanumeric()
                || matches!(character, '.' | '-' | '_' | '/' | '+')),
        "git tag name `{tag}` contains a character that is not allowed in a URL or git argv"
    );
    ensure!(
        !tag.contains("..") && !tag.contains("@{") && !tag.ends_with('/') && !tag.ends_with('.'),
        "git tag name `{tag}` is not a valid git reference"
    );
    Ok(())
}

/// Percent-encode every byte outside the RFC 3986 unreserved set.
pub fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// A tag reduced to the fields listing needs.
#[derive(Debug)]
struct RawTag {
    name: String,
    commit: Option<String>,
    upload_time: Option<UploadTime>,
    tarball_url: Option<String>,
}

/// Parse a GitHub tags response.
///
/// An entry without a commit SHA is skipped rather than failing the whole page.
fn parse_github_tags(body: &str) -> Result<Vec<RawTag>> {
    let entries: Vec<GithubTagEntry> =
        serde_json::from_str(body).context("parsing the GitHub tags response")?;
    Ok(entries
        .into_iter()
        .map(|entry| RawTag {
            name: entry.name,
            commit: entry.commit.and_then(|commit| commit.sha),
            upload_time: None,
            tarball_url: entry.tarball_url,
        })
        .collect())
}

/// Parse a GitLab tags response.
///
/// The tag's own `created_at` is preferred over the commit's, matching
/// fromager: a recently tagged old commit must not look old to the cooldown.
fn parse_gitlab_tags(body: &str) -> Result<Vec<RawTag>> {
    let entries: Vec<GitlabTagEntry> =
        serde_json::from_str(body).context("parsing the GitLab tags response")?;
    Ok(entries
        .into_iter()
        .map(|entry| {
            let commit = entry.commit;
            let sha = commit
                .as_ref()
                .and_then(|commit| commit.id.clone())
                .or(entry.target);
            let upload_time = entry
                .created_at
                .as_deref()
                .or_else(|| {
                    commit
                        .as_ref()
                        .and_then(|commit| commit.created_at.as_deref())
                })
                .and_then(UploadTime::parse);
            RawTag {
                name: entry.name,
                commit: sha,
                upload_time,
                tarball_url: None,
            }
        })
        .collect())
}

/// Extract the `rel="next"` URL from a `Link` header value.
fn next_link(header: &str) -> Option<String> {
    for part in header.split(',') {
        let mut pieces = part.split(';');
        let target = pieces.next()?.trim();
        let Some(target) = target
            .strip_prefix('<')
            .and_then(|target| target.strip_suffix('>'))
        else {
            continue;
        };
        for parameter in pieces {
            let parameter = parameter.trim();
            if parameter == "rel=\"next\"" || parameter == "rel=next" {
                return Some(target.to_owned());
            }
        }
    }
    None
}

/// One entry of the GitHub tags response.
#[derive(Debug, Deserialize)]
struct GithubTagEntry {
    name: String,
    #[serde(default)]
    tarball_url: Option<String>,
    #[serde(default)]
    commit: Option<GithubCommit>,
}

#[derive(Debug, Deserialize)]
struct GithubCommit {
    #[serde(default)]
    sha: Option<String>,
}

/// One entry of the GitLab tags response.
#[derive(Debug, Deserialize)]
struct GitlabTagEntry {
    name: String,
    /// The tag's own creation time, preferred over the commit's.
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    commit: Option<GitlabCommit>,
}

#[derive(Debug, Deserialize)]
struct GitlabCommit {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_token_prefers_gh_token_like_the_gh_cli() {
        // Assert: GH_TOKEN wins, then GITHUB_TOKEN, and an empty value is
        // treated as unset.
        assert_eq!(
            select_github_token(Some("gh".to_owned()), Some("github".to_owned())).as_deref(),
            Some("gh")
        );
        assert_eq!(
            select_github_token(None, Some("github".to_owned())).as_deref(),
            Some("github")
        );
        assert_eq!(
            select_github_token(Some(String::new()), Some("github".to_owned())).as_deref(),
            Some("github")
        );
        assert_eq!(select_github_token(None, None), None);
        assert_eq!(
            select_github_token(Some("  ".to_owned()), Some(String::new())),
            None
        );
    }

    #[test]
    fn test_token_applies_only_to_the_github_api_host() {
        // Arrange: a GitHub lister and a GitLab lister, each holding a token.
        let github = TagLister::with_token(
            TagHost::github("https://github.com/org/repo", Some("https://api.test")).unwrap(),
            r"^(v?\d.*)$",
            Some("secret".to_owned()),
        )
        .unwrap();
        let gitlab = TagLister::with_token(
            TagHost::gitlab("https://gitlab.test/group/repo", None).unwrap(),
            r"^(v?\d.*)$",
            Some("secret".to_owned()),
        )
        .unwrap();

        // Act and assert: the token is bound to the API host and sent only over
        // https; it never applies to a plain http request, a GitLab request, or
        // another host.
        assert!(github.token_applies("https://api.test/repos/org/repo/tags"));
        assert!(!github.token_applies("http://api.test/repos/org/repo/tags"));
        assert!(!github.token_applies("https://codeload.test/tarball"));
        assert!(
            !gitlab
                .token_applies("https://gitlab.test/api/v4/projects/group%2Frepo/repository/tags")
        );
    }
}
