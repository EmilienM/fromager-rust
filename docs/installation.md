# Installation

## Prerequisites

- **Rust**, stable toolchain, edition 2024 (`rustup install stable`).
- **[uv](https://docs.astral.sh/uv/)** on `PATH`. fromager runs it as a subprocess for resolution, build environments, and installs; the `plan`, `prepare`, and `build` stages check `uv --version` when they start, so a missing uv fails exactly the stages that need it.
- **patch** on `PATH`, for per-package patch files.
- **Python 3.12** for the default target. Other targets (for example cp314) need a matching interpreter; `uv python install 3.14` provides one.

Authenticated indexes use a `.netrc` file, the same one `uv` and `pip` honor. A missing `.netrc` changes nothing.

## Build from source

```bash
git clone https://github.com/EmilienM/fromager-rust.git
cd fromager-rust
cargo build --release -p fromager-cli
```

The binary is `target/release/fromager`. Check that it runs:

```bash
target/release/fromager --version
```

During development, `cargo run -p fromager-cli -- <args>` works the same way.

## Builder image

`containerfiles/builder-rust.Containerfile` builds an image with everything a source build needs: the Python 3.12 runtime and headers, uv, a pinned Rust toolchain, the C/C++ toolchain, and the system libraries Rust crates and Python extension modules link against (including OpenSSL headers, so crates link the system OpenSSL instead of vendoring one). It is the environment the Konflux/Lightwell build uses.

```bash
podman build -t fromager-builder -f containerfiles/builder-rust.Containerfile .
```

## Tests

Unit and integration tests are hermetic and need no network:

```bash
cargo test --workspace
```

The e2e suite downloads and builds real packages, so it sits behind a feature flag:

```bash
cargo test -p fromager-cli --features e2e
```

The maturin flow in that suite needs about 5 GB of temporary space. When `/tmp` is a small tmpfs, point `TMPDIR` at a larger filesystem first:

```bash
TMPDIR=$HOME/tmp cargo test -p fromager-cli --features e2e
```

The multi-target e2e builds for cp312 and cp314. It uses a system `python3.14` when present and otherwise downloads a uv-managed interpreter with `uv python install 3.14`, which needs network access; when neither is available it skips with a notice.
