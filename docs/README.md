# Documentation

Guides for installing, configuring, and running fromager-rust, plus the design record behind it.

## Guides

- [Installation](installation.md): prerequisites, building from source, the builder image, running the test suites.
- [Usage](usage.md): the `plan` / `prepare` / `build` / `finish` stages, the `run` composite, and the inspection commands.
- [Configuration](configuration.md): global `settings.yaml`, per-package settings, patches, and changelog-driven build tags.
- [Performance](performance.md): benchmark results against fromager and why the rewrite is faster where it is.

## Design

- [Design spec](superpowers/specs/2026-11-25-fromager-rust-design.md): the why and the what of the rewrite.
- [Roadmap](../ROADMAP.md): milestones and what is left before the cutover.
- [ADR 0001: Rewrite the builder in Rust](adr/0001-rewrite-the-builder-in-rust.md)
- [ADR 0002: uv as solver and build frontend](adr/0002-uv-as-solver-and-build-frontend.md)
- [ADR 0003: Clean-slate contract with an `fnd` adapter](adr/0003-clean-slate-contract.md)
- [ADR 0004: Rust builder image](adr/0004-rust-builder-image.md)
- [ADR 0005: Defer the uv system-OpenSSL build](adr/0005-defer-uv-system-openssl.md)
- [ADR 0006: The fnd adapter contract](adr/0006-fnd-adapter-contract.md)
- [ADR 0007: Source-provider profiles](adr/0007-source-providers.md)
- [ADR 0008: Multi-target builds](adr/0008-multi-target-builds.md)
- [ADR 0009: The release artifact contract](adr/0009-release-artifact-contract.md)

## History

- [Implementation plans](superpowers/plans/): one plan per milestone, M0 through M4.
- [Demo](demo/demo.tape): the VHS tape behind the recording embedded in the [README](../README.md).
