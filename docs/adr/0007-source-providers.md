# ADR 0007: Source-provider profiles

Date: 2026-11-26
Status: Accepted

## Context

M0-M2 built every package from the sdist uv resolved on a PyPI index. M3
needs git tags, URL-template downloads, prebuilt wheels, and packages marked
unavailable, plus per-variant overrides, all driven by settings.

fromager's shipped provider union (2026-11-26 recon): `pypi-sdist`,
`pypi-prebuilt`, `pypi-download`, `pypi-git`, `github-tag-git`,
`github-tag-download`, `gitlab-tag-git`, `gitlab-tag-download`,
`not-available`, `hook-sdist`, `hook-prebuilt`.

## Decision

`SourceResolver` is a serde discriminated union on `provider:`, with
`deny_unknown_fields` and profile validation at load time. We implement eight
profiles: `pypi-sdist` (the default), `pypi-prebuilt`, `pypi-download`,
`github-tag-git`, `github-tag-download`, `gitlab-tag-git`,
`gitlab-tag-download`, and `not-available`.

Deferred: `hook-sdist` and `hook-prebuilt` (Python-plugin contracts; our
escape hatch is subprocess hooks), `pypi-git` (the tag profiles cover the
mirror corpus), and `versionmap-git` (proposed upstream, not shipped).

Resolution and download may run in different commands, so only the version
and a self-contained download URL cross between them (`ResolvedSource`).
prepare receives the effective resolver's `SourceKind` (`sdist`, `tarball`,
`prebuilt_wheel`, `git_checkout`) as a stage-time parameter (`SourceRequest`)
instead of re-deriving it from the URL, so a tag-download tarball stays a
tarball and a prebuilt wheel stays a prebuilt wheel. Archives unpack; a git
checkout is cloned and checked out at its tag; a prebuilt wheel is resolved,
digest-verified, METADATA-validated, and staged into the flat index by
prepare, and the build stage only records it.

Common fields are `build_sdist` (`pep517` or `tarball`; default `pep517` for
git profiles and `tarball` for `pypi-sdist`/`pypi-download`, `None` for
profiles that never build from source) and `min_release_age` (`None`
inherits the global value, `0` disables it). PyPI profiles carry `index_url`
(default `https://pypi.org/simple/`). Git profiles require `project_url`
(https, host and path, no `.git` suffix; GitHub is exactly `org/repo`,
GitLab requires at least `group/repo`) and `matcher`. Both hosts accept an
optional `api_url`: GitHub's defaults to `https://api.github.com` and GitLab's
to the project URL's scheme and host, for Enterprise, reverse proxies, and
hermetic tests. `pypi-download` requires `download_url` containing
`{version}` and `download_kind`. The template also understands the f-string
component forms `{version.major}`, `{version.minor}`, and `{version.patch}`
(and `{version.micro}`), as fromager's provider templates do; the substituted
value is percent-encoded for a URL so a local version such as `1.0+cu118` or
an epoch such as `1!2.0` reaches the server literally.

**Matcher divergence.** fromager's `matcher_factory` is a Python
`ImportString` returning a compiled pattern. Ours is a regex string with
exactly one capture group, default `^(v?\d.*)$`: config-driven, no arbitrary
imported code. The pattern is compiled with the `regex` crate when a tag list
is first needed, so a syntax error surfaces at use; Python's `re.match`
anchoring is emulated by requiring the match to start at position 0.

**Tag providers.** Resolution lists the provider's tags, follows the `Link:
rel="next"` header, matches each tag name with the compiled matcher, and
selects the candidate whose PEP 440 version equals the pin. A git-sourced pin
bypasses `uv` and contributes one plan package with no resolved requirements.
The plan's `sdist_url` is self-contained: `git+{project_url}@{tag}` for
`*-tag-git`, GitHub's `tarball_url` or GitLab's
`{server}/{path}/-/archive/{tag}/{name}-{tag}.tar.gz` for `*-tag-download`.
Neither API publishes a digest, so `sdist_sha256` is empty: prepare clones the
checkout, or downloads the archive unverified (logging the observed sha256)
and saves it as `{canonical_name}-{version}.tar.gz`. The unverified path is
selected by a flag derived from the settings profile, never by an empty plan
hash, and the plan URL must name the configured provider host; the
digest-verifying path would otherwise reject any content against the empty
expected value. Checkouts are reused only
when origin, commit, and a submodule-aware clean status match. Tag names are
validated against a conservative charset before entering git argv or a URL,
GitLab paths are percent-encoded, and the plan URL's project must equal the
configured `project_url`.

**Download providers.** A `pypi-download` pin bypasses `uv` and resolves its
version on the profile's `index_url`, where every release is visible whatever
its file type: a version published only as a wheel still resolves, matching
fromager's `include_sdists` + `include_wheels` + `ignore_platform`. The plan
carries the substituted URL template and an empty `sdist_sha256`. The template
artifact has no published digest, so prepare downloads it unverified (logging
the observed sha256), and the settings-derived template is the trust anchor:
the plan URL must equal the substituted template exactly, so a tampered
`plan.lock` cannot redirect the download to another host or path (the tag
providers instead bind the URL's host to the configured provider).
`download_kind` selects the staged kind, so a `tarball` stays a tarball.
`not-available` fails at both plan and prepare time with
`package <name> is not available`.

**Precedence.** A package's `variants.<name>.source` wins over its
package-level `source:`; with neither set, the legacy settings map onto a
provider; with no legacy source settings, behavior is the default
`pypi-sdist`.

**Legacy surface.** The fondue corpus is entirely legacy, so the adapter
parses `download_source {url, destination_filename}`, `resolver_dist
{sdist_server_url, include_sdists, include_wheels, ignore_platform,
min_release_age}`, `variants.<name>.pre_built`, `variants.<name>.wheel_server_url`,
and `variants.<name>.env`. `download_source.url` maps to `pypi-download`
(`${version}` and `{version}` both substitute), `pre_built` or a
`wheel_server_url` maps to `pypi-prebuilt`, and a lone `resolver_dist` keeps
`pypi-sdist` with its index and cooldown overrides. An explicit `source:` is
mutually exclusive with the legacy source fields at either level, and the
conflict fails at load time. A legacy `download_source.url` maps onto
`pypi-download`, so it resolves on its index with every release visible; the
`include_sdists`/`include_wheels`/`ignore_platform` flags are carried for the
other PyPI profiles, which still resolve versions with `uv`.

## Consequences

- pypi-sdist remains the default, so M0-M2 behavior is unchanged.
- Tasks 2-5 implement providers behind the same model and dispatch.
- Invalid profiles fail when the settings file loads, not at download time.
