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

**Plan-time provider awareness.** Every package in a target's `uv` closure
consults its own per-package settings, not just top-level pins. A transitive
package whose effective source selects its own version (`pypi-download` or a
git tag profile) adopts that provider's self-contained URL and empty digest; a
`not-available` package fails at plan time. `uv` still chooses the version, so
the provider validates the version `uv` resolved against its own candidates and
supplies the source, and the package keeps the requirements `uv` resolved for
it. The legacy `resolver_dist` `include_sdists`/`include_wheels`/
`ignore_platform` flags decide which index files are candidates, so a
platform-specific wheel can be visible for one target and not another; an
explicit provider profile carries no legacy flags and sees every release, as
before. A package that only overrides its index (`pypi-sdist`, `pypi-prebuilt`)
is unchanged, because `uv` still owns that choice. Resolution runs per target,
so a package that resolves differently per target (a marker-selected version,
or a platform-dependent candidate) becomes a divergent
`name==version@target` entry like any other.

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
`pypi-download`, so it resolves on its index with every release visible when no
`resolver_dist` is present; for a transitive package, a present
`resolver_dist`'s `include_sdists`/`include_wheels`/`ignore_platform` flags
decide which index files are candidates. A top-level provider pin keeps
resolving with every release visible, as in M3.

**Corpus compatibility.** Beyond the source fields, the fondue corpus uses
four settings the M3 model accepts explicitly:

- `annotations` (package and variant level) is free-form YAML. It is stored
  but never consumed, and one warning per settings file says so.
- `build_dir` is consumed like fromager's `pbi.build_dir`: it must be a
  relative subdirectory of the unpacked source tree, and prepare reads the
  build system, applies `pyproject-build-system` operations, and vendors
  there, while the build hooks and the tarball repack run there. Patch file
  paths stay rooted at the source tree. `project_override` already maps
  completely onto `pyproject-build-system`, so it warns nothing.
- `build_options.exclusive_build` maps onto the heavy lane: at most one such
  build runs at a time, but ordinary builds may still run alongside. The
  approximation is warned per settings file.
- A prebuilt package may be wheel-only in `uv.lock`; the plan takes its name
  and version from the wheel entry. The package's `wheel_server_url` (or a
  legacy `resolver_dist.sdist_server_url`) is added to that pin's sub-plan
  index set only, so a private wheel server resolves without widening every
  other pin.

A `destination_filename` template may download an archive under another
distribution's name (the tensorflow/`tensorflow_cpu` shape); prepare records
the actual file name in `build-meta`, and finish collects it. A top-level git
or `pypi-download` pin still resolves without its transitive requirements, and
logs `requirements of <name> are not resolved from its source; its
dependencies must be planned separately` so the gap is visible in the run
log.

## Release-age cooldown

The cooldown rejects versions published fewer than N days before a fixed
run-start instant. Precedence:

1. A top-level requirement written as a single exact `==` specifier bypasses
   the cooldown. `==1.*` (a star operator) and compound specifiers such as
   `==1,>=1` are not exact pins, and a transitive `==` pin is not exempt.
2. Otherwise the package's effective source `min_release_age` applies: a
   number overrides, `0` disables, and `None` inherits. The effective source
   already folds in the legacy `resolver_dist.min_release_age`, so the source
   field wins when both are set (they are mutually exclusive in practice).
3. Otherwise the global `--min-release-age` applies; `0` or absent disables.

The flag is CLI-only and lives on `Settings` as a skipped serde field, set
after the settings file loads, like `--variant`. The cutoff is fixed once per
`plan`/`run`/`bootstrap` invocation (`upload_time > bootstrap_time -
min_age` is a block; equality is allowed), so every pin sees the same instant.

Missing timestamps: a provider that reports them fails closed (GitLab tags,
and PyPI indexes on the `pypi.org` host); a provider that cannot report them
warns once per package and skips the check (GitHub tags, mirrors); a localhost
index (`localhost`, `127.0.0.1`, `::1`) is trusted and skips silently. Only
the `pypi.org` host is assumed to serve PEP 691 `upload-time`; callers can
override the support flag.

The policy is wired into every path that selects a version from remote
candidates: the `pypi-download` index lookup, the tag providers, prebuilt
wheel selection, and `package list-versions`. Blocked candidates are reported
with their version and age and filtered out; a fully blocked target fails
with fromager's actionable messages ("found N candidate(s) ... but all were
published within the last M days (release-age cooldown; oldest is X day(s)
old)" and the no-timestamp variant). `list-versions` is an audit view: its
reference time is the command-run instant, and its statuses are `""` (no
cooldown), `skipped` (provider cannot report timestamps), `blocked` (missing
timestamp on a capable provider, or too new), and `available`.

**Divergences and remaining scope (M3-M4).**

- The pre-M4 top-level workaround is gone: a provider-configured package that
  appears only inside another pin's `uv` closure now resolves through its
  provider at plan time, so prepare no longer rejects a plan that records the
  index URL for it.
- Provider-package transitive-OUT remains out of scope. A top-level git or
  `pypi-download` pin still bypasses `uv` and carries no resolved
  requirements, so its own dependencies must be planned separately. M4's
  plan-time awareness covers transitive-INTO-provider (a dependency whose own
  settings select a provider); it does not resolve the requirements of a
  provider-sourced package.
- A transitive package that only overrides its index (legacy
  `resolver_dist.sdist_server_url` with `pypi-sdist`, or a prebuilt private
  `wheel_server_url`) still resolves from the `uv` closure, because `uv`
  continues to own version selection. Only version-selecting providers
  (`pypi-download`, git tags) are applied at plan time for a transitive
  package.
- Every CLI pin is a top-level exact `==` pin, so the exemption makes the
  plan-time cooldown `None` for all of them. Transitive provider resolution is
  not exempt: the effective cooldown is applied to the provider's candidates.
- Transitive versions that `uv` resolves for packages without a provider are
  not cooldown-checked: `uv lock` exposes the chosen version, not per-candidate
  upload times. fromager applies the check inside its resolver provider, which
  owns candidate selection; our architecture gives that role to `uv`. This is
  the explicit M3 gap; a provider-resolved transitive package is checked
  against that provider's candidates.
- A prebuilt wheel is staged at prepare time from the plan's version, which
  came from an exempt top-level pin; prepare passes no cooldown. The
  cooldown-aware selector is in place for a future non-exempt requirement.
- `list-versions` still lists from the global configured indexes (M2
  behavior); the cooldown status uses the first index's host to decide
  timestamp support.

## Consequences

- pypi-sdist remains the default, so M0-M2 behavior is unchanged.
- Tasks 2-5 implement providers behind the same model and dispatch.
- Invalid profiles fail when the settings file loads, not at download time.
