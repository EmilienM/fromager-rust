# ADR 0009: The release artifact contract

Date: 2026-11-27
Status: Accepted

## Context

Konflux consumes fromager's output as one OCI artifact, not as a directory of
files. The release path already has a contract on that artifact: its wheels
all carry a dist-info SBOM whose package entry has a `pkg:pypi/` PURL, and the
artifact type identifies a Python wheel set. fromager-rust has to produce that
artifact without adding a container or registry client to the crate graph.

Two questions were open. First, where the OCI assembly belongs: `finish`
already collects wheels, sdists, the build order, and provenance, and
overloading it with a registry push would make a pure collection stage depend
on the network. Second, the SBOM file name: upstream fromager writes
`fromager.spdx.json`, while Fondue ADR-0025 and the release tooling have
discussed `redhat.spdx.json`. RHAI-59253 (release-service-utils PR 1232) is
moving toward accepting fromager's name, so it is too early to bake a rename
into the default.

## Decision

**A separate `fromager artifact` subcommand.** `finish` stays pure collection.
`fromager artifact --artifact-dir DIR --push REF` verifies the contract, then
assembles and pushes the artifact. This keeps the collection stage usable
offline and gives the release job one explicit, testable command. The
`artifact` subcommand reads `sbom.filename` from the global settings, so the
validation and the build agree on the name.

**The OCI artifact.** The artifact type is `application/vnd.python.wheels`.
The top-level wheels and source distributions of the artifact directory are
pushed as blobs, with these media types:

- wheels: `application/zip`
- `.tar.gz` and `.tgz` source distributions: `application/gzip`
- `.tar` source distributions: `application/x-tar`
- `.zip` source distributions: `application/zip`

`oras` records a per-file `org.opencontainers.image.title` annotation on every
blob and a creation annotation on the manifest, so the pulled tree keeps the
original file names.

**The pre-push assertion.** Every wheel must carry
`.dist-info/sboms/<sbom.filename>`; the SPDX package entry named by the
document's `DESCRIBES` relationship must have an external reference whose type
is `purl` and whose locator starts with `pkg:pypi/`. A wheel that fails either
check is a hard error naming the wheel, and nothing is pushed. An artifact
directory with no wheel is an error too, because the artifact type promises
wheels.

**`sbom.filename` setting.** `SbomSettings` gains `filename`, default
`fromager.spdx.json`. The generated document is written to
`.dist-info/sboms/<filename>`, and the CycloneDX merge skips that name. The
value must be a plain file name, so a settings file cannot escape `sboms/`.
We do not emit `redhat.spdx.json` by default: that is Fondue ADR-0025
territory, and RHAI-59253 (release-service-utils PR 1232) is heading back to
fromager's name. The setting exists so a fondue config can flip the name if
PR 1232 stalls; until it lands, the default stays `fromager.spdx.json`, which
the release path must accept.

**`oras` is an external CLI.** It is a dev and e2e dependency, never a crate
dependency. The assembly shells out to `oras push`; the library returns
`PushOutcome::SkippedNoOras` when the binary is not on `PATH`, and the
`fromager artifact` command turns that outcome into a hard error naming the
reference, because a requested publish must never look successful. The Konflux
pipeline provides oras (a dedicated task today), so the release path pushes for
real.

For the e2e, `oras` has no `registry serve` command. The test starts
`registry:2` with podman or docker, or uses the registry in
`FROMAGER_E2E_REGISTRY` (`host:port`), and skips with a notice when neither
oras nor a registry is available. A hermetic, oras-gated test pushes to and
pulls from a local OCI image layout instead, which needs no registry.

## Konflux pinning and the EC-exception expiry

The fondue builder image carries this binary. `.github/workflows/release.yml`
runs on a `v*` tag, builds `fromager-cli` with the pinned toolchain, and
publishes `fromager-rust-<tag>-x86_64-unknown-linux-musl.tar.gz` with its
`.sha256`. The build targets musl so the static binary loads on the UBI9
builder (glibc 2.34) even though the runner's glibc is newer. The tarball
carries the binary and the PEP 517 shim. The fondue Containerfile downloads the
tarball, verifies the SHA-256, installs the binary as
`/usr/local/bin/fromager-rust`, sets `FROMAGER_SHIM_PATH` to the extracted shim,
and sets `FONDUE_FROMAGER` so fnd calls it. The checksum in the Containerfile is
the digest pin: a mismatched asset fails the build instead of shipping a
different binary.

**Warning: the Konflux EC exception expires on 2026-12-31.** The custom
`find-missing` and `build-wheels` tasks are not registered trusted-task bundles
yet, so the release-side Enterprise Contract policy carries a time-bounded
exception for them. The fromager-rust release path (the new Containerfile, the
parameterized tasks, and the artifact it pushes) must be verified against the
release pipeline before that date. Once the exception lapses, an unregistered
custom task fails `trusted_task.trusted` and blocks release.

## Consequences

The release job runs `finish` followed by `artifact`, and a failed assertion
stops it before any blob is uploaded. The artifact's manifest carries the
wheel type, and the pulled blob names and digests match the collected files.
A settings file can rename the SBOM without changing the wheel contents, but
the same settings file must be visible to `fromager artifact` for the
assertion to find it. The library keeps `SkippedNoOras` as a non-fatal outcome
so hermetic tests can match on it without oras installed; the CLI turns it into
a hard failure, and the release image is responsible for providing oras.
