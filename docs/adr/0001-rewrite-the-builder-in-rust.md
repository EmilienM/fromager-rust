# ADR 0001: Rewrite the builder in Rust

- Status: Accepted
- Date: 2026-11-25

## Context

Fromager's builder has reached performance and scalability limits, and the GitLab-to-Konflux migration (RHAI-5919) is the moment to simplify rather than carry the current architecture forward. Three forces drive the change. First, resolution picks the newest matching version, which produces package version incompatibilities that surface only after long builds. Second, per-package customization lives in roughly 205 repetitive Python plugin modules (AIPCC-11174), so configuration is code and every new package copies boilerplate. Third, compliance requires wheels built against system OpenSSL that survive FIPS scans, while upstream wheels often vendor their TLS stack.

A rewrite also fits the target environment: a static binary in a Konflux/Lightwell builder image, artifact-directory outputs, and Tekton-driven runs.

## Decision

Rewrite the builder in Rust as `fromager-rust`. This is a rewrite, not a port: fromager's architecture is not carried over where it does not fit, and its codebase is a reference for behavior and output shapes only. The new design uses declarative config, solver-planned builds (ADR 0002), and supply-chain security in the core.

## Alternatives rejected

- **A2, use `uv build` as the build frontend.** uv does not expose the PEP 517 hook round-trips we need (`get_requires_for_build_wheel`, sdist-then-wheel, wheel repack), so we would end up patching around a tool we do not control.
- **A3, Rust core with an embedded Python worker importing fromager modules.** This is a port wearing a Rust skin: it keeps stevedore plugin dispatch and the legacy architecture alive, and the plugin-code problem with it.
- **Keep optimizing Python fromager.** It retains newest-match resolution, the plugin runtime, and a dynamic runtime that does not suit the static-binary Konflux goal.

## Consequences

- Builder images need a Rust toolchain in addition to Python and `uv`.
- Some Python still runs in every build because build backends are Python; it is confined to one small shim (ADR 0002).
- CLI compatibility with fromager is dropped (ADR 0003), so downstream callers go through the `fnd` adapter.
- The team maintains Rust expertise; the existing Python customization corpus is a compatibility checklist, not a codebase to translate.
