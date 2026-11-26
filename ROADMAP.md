# Roadmap

Milestones from [the design](docs/superpowers/specs/2026-11-25-fromager-rust-design.md). Each milestone is usable on its own; later work builds on what ships earlier.

## M0: Foundation

Workspace scaffold, CI from day one, config schema, plan stage with solver, flat index, build one pure-Python wheel end to end (flit_core) driven the way `fnd` drives builds today.

## M1: Rust wheels

Build a real Rust wheel end to end (maturin: vendored crates, offline build, build tags, metadata embedding). The uv system-OpenSSL build is deferred (ADR-0005), pending upstream movement on the native-tls PR or the ossl-crate direction.

## M2: Parallel scheduling and output parity

Parallel scheduler with failure semantics; `graph.json` / `build-order.json` parity; the `fnd` adapter.

## M3: Providers and supply chain

Provider profiles beyond PyPI (git, github/gitlab tags, versionmap); declarative patching; cooldown; digest lineage.

## M4: Multi-target and cutover

cp314 multi-target builds; Konflux integration; settings-corpus migration tooling.
