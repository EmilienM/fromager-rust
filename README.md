# fromager-rust

A fast, simple, reliable Rust tool that builds Python wheels from source, replacing fromager's builder role and optimized for Konflux/Lightwell as the primary build environment and the Fondue catalog model as its driver.

## Status

M0 is complete: the `plan`, `prepare`, `build`, and `finish` stages and the `run` composite work end to end, and the `flit_core` e2e build passes. See [ROADMAP.md](ROADMAP.md).

## Build

Requires Rust 1.85+ (edition 2024) and `uv` on `PATH`.

```bash
cargo build --workspace
cargo run -p fromager-cli -- --version
```

## Documentation

- Design: [docs/superpowers/specs/2026-11-25-fromager-rust-design.md](docs/superpowers/specs/2026-11-25-fromager-rust-design.md)
- Roadmap: [ROADMAP.md](ROADMAP.md)
- Decisions: [docs/adr/](docs/adr/)

## Contributing

Commits follow Conventional Commits, are DCO signed off (`git commit -s`), and carry no AI attribution.
