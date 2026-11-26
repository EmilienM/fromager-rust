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
prepare classifies the URL into a `SourceKind` (`sdist`, `tarball`,
`prebuilt_wheel`, `git_checkout`) and dispatches: archives unpack, while the
git-checkout and prebuilt-wheel arms fail until Tasks 2 and 3 fill them. A
git URL must stand alone, for example `git+https://host/repo@{tag}`.

Common fields are `build_sdist` (`pep517` or `tarball`; default `pep517` for
git profiles and `tarball` for `pypi-sdist`/`pypi-download`, `None` for
profiles that never build from source) and `min_release_age` (`None`
inherits the global value, `0` disables it). PyPI profiles carry `index_url`
(default `https://pypi.org/simple/`). Git profiles require `project_url`
(https, host and path, no `.git` suffix; GitHub is exactly `org/repo`,
GitLab allows any depth) and `matcher`. `pypi-download` requires
`download_url` containing `{version}` and `download_kind`.

**Matcher divergence.** fromager's `matcher_factory` is a Python
`ImportString` returning a compiled pattern. Ours is a regex string with
exactly one capture group, default `^(v?\d.*)$`: config-driven, no arbitrary
imported code. Task 1 validates the capture-group count without compiling
the regex.

**Precedence.** A package's `variants.<name>.source` wins over its
package-level `source:`; with neither set, behavior is the default
`pypi-sdist`. `source:` will be mutually exclusive with the legacy
`download_source`/`resolver_dist` fields once Task 2 adds them.

## Consequences

- pypi-sdist remains the default, so M0-M2 behavior is unchanged.
- Tasks 2-5 implement providers behind the same model and dispatch.
- Invalid profiles fail when the settings file loads, not at download time.
