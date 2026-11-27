//! Git checkouts of tagged sources, driven through the `git` CLI.
//!
//! The clone is blobless and leaves the working tree empty until the requested
//! tag is checked out. When the repository declares submodules they are always
//! initialized recursively. No shell is involved: every argument is passed to
//! `git` as its own argv element, and tag names are validated before use.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use tokio::process::Command;

use crate::tag::validate_tag_name;

/// Upper bound on one git invocation.
///
/// A clone, checkout, or submodule fetch should finish well inside ten minutes;
/// the bound stops a stalled remote or a credential prompt from hanging the
/// sequential prepare stage forever.
const GIT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Split a self-contained `git+{project_url}@{tag}` source URL.
///
/// The tag is the text after the last `@`, so a project URL cannot smuggle a
/// second separator. The tag is validated before it can reach git.
pub fn parse_git_url(url: &str) -> Result<(&str, &str)> {
    let rest = url
        .strip_prefix("git+")
        .with_context(|| format!("`{url}` is not a git source URL"))?;
    let separator = rest
        .rfind('@')
        .with_context(|| format!("git source URL `{url}` must name a tag after `@`"))?;
    let (project_url, tag) = (&rest[..separator], &rest[separator + 1..]);
    ensure!(
        !project_url.is_empty(),
        "git source URL `{url}` must name a project"
    );
    validate_tag_name(tag)?;
    Ok((project_url, tag))
}

/// Clone `project_url` and check out `tag` in `destination`.
///
/// An existing checkout is reused when its origin and checked-out commit match
/// and its working tree, submodules included, is clean. Otherwise it is removed
/// and cloned again.
pub async fn stage_checkout(project_url: &str, tag: &str, destination: &Path) -> Result<()> {
    validate_tag_name(tag)?;
    if is_reusable(destination, project_url, tag).await? {
        return Ok(());
    }
    if destination.exists() {
        tokio::fs::remove_dir_all(destination)
            .await
            .with_context(|| format!("removing {}", destination.display()))?;
    }
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let destination_text = destination
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", destination.display()))?;
    run_git(
        None,
        &[
            "clone",
            "--filter=blob:none",
            "--no-checkout",
            "--",
            project_url,
            destination_text,
        ],
        project_url,
    )
    .await
    .with_context(|| format!("cloning {project_url}"))?;
    run_git(Some(destination), &["checkout", tag], project_url)
        .await
        .with_context(|| format!("checking out tag `{tag}`"))?;
    if destination.join(".gitmodules").exists() {
        run_git(
            Some(destination),
            &[
                "submodule",
                "update",
                "--init",
                "--recursive",
                "--filter=blob:none",
                "--jobs",
                "4",
            ],
            project_url,
        )
        .await
        .with_context(|| format!("initializing submodules of {project_url}"))?;
    }
    Ok(())
}

/// The commit SHA checked out at `destination`.
///
/// Provenance records it as the identity of a git-sourced build, so a rebuild
/// from the same tag is distinguishable from a moved tag.
pub async fn head_commit(destination: &Path) -> Result<String> {
    git_output(Some(destination), &["rev-parse", "HEAD"]).await
}

/// Whether `destination` is a clean checkout of `tag` from `project_url`.
async fn is_reusable(destination: &Path, project_url: &str, tag: &str) -> Result<bool> {
    if !destination.join(".git").exists() {
        return Ok(false);
    }
    let Ok(origin) = git_output(Some(destination), &["remote", "get-url", "origin"]).await else {
        return Ok(false);
    };
    if origin.trim() != project_url {
        return Ok(false);
    }
    let Ok(head) = git_output(Some(destination), &["rev-parse", "HEAD"]).await else {
        return Ok(false);
    };
    let tagged = format!("refs/tags/{tag}^{{commit}}");
    let Ok(tag_commit) = git_output(Some(destination), &["rev-parse", &tagged]).await else {
        return Ok(false);
    };
    if head.trim() != tag_commit.trim() {
        return Ok(false);
    }
    // A failed status check means the checkout cannot be trusted for reuse, so
    // it is treated as not reusable and replaced rather than propagated.
    let Ok(status) = git_output(
        Some(destination),
        &["status", "--porcelain", "--ignore-submodules=none"],
    )
    .await
    else {
        return Ok(false);
    };
    if !status.trim().is_empty() {
        return Ok(false);
    }
    if destination.join(".gitmodules").exists() {
        let Ok(submodules) =
            git_output(Some(destination), &["submodule", "status", "--recursive"]).await
        else {
            return Ok(false);
        };
        if submodules
            .lines()
            .any(|line| line.starts_with('-') || line.starts_with('+') || line.starts_with('U'))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Run `git` and return its trimmed stdout, failing on a non-zero status.
async fn git_output(current_dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let output = run_git(current_dir, args, "").await?;
    Ok(String::from_utf8_lossy(&output).trim().to_owned())
}

/// Run `git` and return its stdout, failing with stderr on a non-zero status.
///
/// The process inherits the caller's environment so credential helpers, proxies,
/// and SSH agents keep working, but the variables that would redirect git at a
/// different repository are removed. Stdin is closed and the child is killed if
/// the command times out, so a stalled remote or prompt cannot hang prepare.
async fn run_git(current_dir: Option<&Path>, args: &[&str], project_url: &str) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
    ] {
        command.env_remove(variable);
    }
    // A local `file://` remote is used by tests and by a filesystem checkout.
    // Git blocks the file transport for submodules by default; allow it only
    // for that remote shape. Production project URLs are https, so this never
    // widens the transport policy for a remote repository.
    if project_url.starts_with("file://") {
        command.args(["-c", "protocol.file.allow=always"]);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(current_dir) = current_dir {
        command.current_dir(current_dir);
    }
    let command_line = format!("git {}", args.join(" "));
    let child = command
        .spawn()
        .with_context(|| format!("running `{command_line}`; git must be installed and on PATH"))?;
    let output = tokio::time::timeout(GIT_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("`{command_line}` timed out after {GIT_TIMEOUT:?}"))?
        .with_context(|| format!("waiting for `{command_line}`"))?;
    ensure!(
        output.status.success(),
        "`{command_line}` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}
