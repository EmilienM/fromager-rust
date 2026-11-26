<p align="center">
  <img src="docs/images/logo.svg" alt="fromage-rust logo: a cheese wheel with gear teeth" width="560">
</p>

# fromage-rust

A fast, simple, reliable Rust tool that builds Python wheels from source, replacing fromager's builder role and optimized for Konflux/Lightwell as the primary build environment and the Fondue catalog model as its driver.

This is a rewrite, not a port: one Rust binary runs four resumable stages (`plan`, `prepare`, `build`, `finish`), uses `uv` as a subprocess for solving, venvs and installs, and calls PEP 517 hooks through a small stdlib-only Python shim.

## Status

Early. The design and the first milestone plan (M0) are on `main`. The M0 implementation is in progress on the `m0-foundation` branch and has not been merged yet.

## Documentation

- Design: [docs/superpowers/specs/2026-11-25-fromage-rust-design.md](docs/superpowers/specs/2026-11-25-fromage-rust-design.md)
- M0 plan: [docs/superpowers/plans/2026-11-25-m0-foundation.md](docs/superpowers/plans/2026-11-25-m0-foundation.md)

## Contributing

Commits follow Conventional Commits, are DCO signed off (`git commit -s`), and carry no AI attribution.
