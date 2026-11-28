# Agent guide: fromager-rust

Rust rewrite of fromager's builder role. Read the [design](docs/superpowers/specs/2026-11-25-fromager-rust-design.md) for the why and the [ADRs](docs/adr/) for decisions already made.

## Commands

| Task | Command |
| --- | --- |
| Build | `cargo build --workspace` |
| Core unit tests | `cargo test -p fromager-core` |
| CLI tests | `cargo test -p fromager-cli` |
| E2E tests (real downloads and builds) | `cargo test -p fromager-cli --features e2e` |
| Format | `cargo fmt --all` |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` |
| Full gate before commit | `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace` |

Unit and integration tests are hermetic: no network access. Anything that downloads or builds real packages belongs behind the `e2e` feature and is not run on every change. CI runs the flit_core and pip e2e flows; the maturin flow (Rust wheel from vendored crates) is local-only because it needs about 5 GB of temporary space, so on machines where `/tmp` is a small tmpfs run it with `TMPDIR=$HOME/tmp cargo test -p fromager-cli --features e2e test_e2e_maturin`. The multi-target e2e (`test_e2e_multi_target`) needs a Python 3.14 interpreter: it prefers a system `python3.14` and otherwise runs `uv python install 3.14` (network); it skips with a notice only when neither is available.

`uv` is a runtime dependency and must be on `PATH`; the binary checks `uv --version` at startup.

## Rules

- Commits: Conventional Commits, DCO sign-off via `git commit -s`, and no AI attribution of any kind (no `Co-Authored-By`, no `Generated-by`, no model names).
- Do not add dependencies outside `[workspace.dependencies]` in the root `Cargo.toml` without approval.
- Keep comments, commit messages, and docs concise.
- Do not commit generated work directories (`work/`) or build output (`target/`).
