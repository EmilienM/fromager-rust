# ADR 0005: Defer the uv system-OpenSSL build

Date: 2026-11-26
Status: Accepted

## Context

The original design made "build uv as a Rust wheel linked against system
OpenSSL" the early milestone: it proves the builder handles Rust packages
with system libraries, and upstream uv wheels vendor their TLS stack,
which fails our FIPS/crypto-evidence requirements.

Recon (2026-11-26, uv 0.13.10): released uv is rustls-only (aws-lc-rs);
there is no feature, Cargo config, or patch path for OpenSSL upstream.
[astral-sh/uv PR #21537](https://github.com/astral-sh/uv/pull/21537)
adds an optional native-tls (OpenSSL) backend with additive Cargo
features, but it has not received an upstream response, its author has
no cycles to advance it right now, and related upstream rustls/ossl
crate work is expected to make system-OpenSSL builds materially easier
once it lands.

## Decision

Defer the uv system-OpenSSL build. Do not carry the PR as downstream
patches: the maintenance cost (re-carrying the diff per uv release)
buys a compliance win we would likely rework when the upstream
direction settles.

M1's Rust-package proof point is maturin instead (real crate
dependencies, cargo-vendored for offline builds, build-tagged,
metadata-embedded) — the same proof fromager's own e2e suite uses.

## Watching conditions

Revisit as its own milestone when either lands:

- PR #21537 gets upstream response and merges (then build uv with
  `--no-default-features --features native-tls`, no patches needed).
- The ossl-crate/rustls upstream direction lands, changing the calculus
  for how system crypto is linked.

## Consequences

- The builder's Rust support (vendoring, patches, config-settings,
  build tags, metadata) is proven on maturin, not uv.
- The FIPS/crypto-evidence win for uv waits on upstream.
- No downstream uv patch set to maintain.
