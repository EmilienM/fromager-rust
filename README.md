# fromage-rust

A fast, simple, reliable Rust tool that builds Python wheels from source, replacing fromager's builder role and optimized for Konflux/Lightwell as the primary build environment and the Fondue catalog model as its driver.

## Status

Early development (M0). The CLI is a skeleton; pipeline stages and real builds land during M0. See [ROADMAP.md](ROADMAP.md).

## Build

Requires Rust 1.85+ (edition 2024) and `uv` on `PATH`.

```bash
cargo build --workspace
cargo run -p fromage-cli -- --version
```

## Documentation

- Design: [docs/superpowers/specs/2026-11-25-fromage-rust-design.md](docs/superpowers/specs/2026-11-25-fromage-rust-design.md)
- Roadmap: [ROADMAP.md](ROADMAP.md)
- Decisions: [docs/adr/](docs/adr/)

## Contributing

Commits follow Conventional Commits, are DCO signed off (`git commit -s`), and carry no AI attribution.
