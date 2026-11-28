<p align="center">
  <img src="docs/images/logo.svg" alt="fromager-rust logo: a cheese wheel with gear teeth" width="560">
</p>

# fromager-rust

A fast, simple, reliable Rust tool that builds Python wheels from source. It replaces [fromager](https://github.com/python-wheel-build/fromager)'s builder role, is optimized for Konflux/Lightwell as the primary build environment, and is driven by the Fondue catalog model.

This is a rewrite, not a port: fromager's architecture is not carried over where it does not fit. The resolver plans with a real solver before anything compiles, all customization is config-driven rather than plugin code, and supply-chain security (digest verification, index authority, environment filtering) is built into the core.

## Demo

![demo: settings migration, then plan, prepare, offline build and finish for maturin and flit_core on cp312 and cp314](docs/images/demo.gif)

A walkthrough of the pipeline, one step at a time with a short explanation before each: a legacy settings migration (dry run by default), then `plan`, `prepare`, an offline `build` and `finish` for maturin 1.16.0 on cp312 and cp314, with the pure-Python flit_core 4.2.0 built once and reused across targets. The recording skips ahead through the few minutes maturin takes to compile.

Re-record it with [VHS](https://github.com/charmbracelet/vhs) from the repository root:

```bash
cargo build --release -p fromager-cli
vhs docs/demo/demo.tape
```

## Benchmark: building from source against fromager

Two comparisons with [fromager](https://github.com/python-wheel-build/fromager) 0.105.0 on one 16-core x86_64 machine (Fedora, gcc 16), cp312, cold caches, runs taken one at a time. fromager discovers and builds the full closure from top-level pins; fromager-rust receives the closure as explicit pins, since it builds exactly what is pinned.

A Fondue-style set: 15 packages drawn from Fondue's universal set and settings corpus (certifi, cloudpickle, flit_core, packaging, setuptools, six, webencodings, wheel, omegaconf, hydra-core, macholib, supervisor, userpath, lintrunner, pyvers), expanding to a 34-package build closure with compiled content in it: maturin, cython, and setuptools-rust.

| | fromager `bootstrap` | fromager `bootstrap-parallel` | fromager-rust |
| --- | --- | --- | --- |
| Total wall clock | 2m 40.2s | 2m 53.2s | 1m 48.5s |
| Resolve / plan | ~15s | ~15s | 6.3s |
| Download, unpack, build envs | interleaved with builds | interleaved with builds | 18.4s, all 34 up front |
| Build the 34 wheels | ~2m 25s, one at a time | serial sdist pass, then parallel wheels | 1m 23.8s, parallel scheduler |
| Peak RSS | 1.17 GiB | 1.17 GiB | 1.16 GiB |
| Result | 34 wheels | identical | identical |

fromager-rust finishes 32% faster than fromager's best mode on this set. fromager's parallel mode does not help here: its two-phase flow builds the compiled build-dependency chain (maturin, cython) serially in the first phase, and the remaining pure wheels are too quick for the second phase to win back the extra pass. fromager-rust overlaps everything the dependency graph allows, including the build environments, in one pass. fromager's parallel mode also rejected tlparse's metadata in its pre-scan (serial mode builds it fine), which is why tlparse is not in the set.

The numpy closure (numpy 2.5.5 plus its 22-package build chain, cmake through meson-python) shows the other side: that workload is compile-bound around one serial chain, so the wall clocks converge (9m 08.8s versus 8m 52.0s, identical wheels). Where the rewrite pulls ahead is sets of independent packages and repeated work against a warm flat index; where it cannot is a single long compile chain, which is the same work under any scheduler.

Completing these benchmarks required three fromager-parity fixes to the build stage, included here: the build venv's `bin` on `PATH` with `VIRTUAL_ENV` set for PEP 517 hooks, the default parallel-job environment (`MAKEFLAGS`, `CMAKE_BUILD_PARALLEL_LEVEL`, `MAX_JOBS`) that fromager injects into every build, and tag compression when repacking a wheel under a build tag (`py2.py3-none-any`, not the expanded `Tag:` entries joined with dashes). A few Fondue corpus packages (wirerope, html5lib, model_index) were left out of the set: their setup files predate the `pkg_resources` removal in setuptools 84 and Fondue handles them with its per-package plugin layer, so they cannot build under either tool's default settings.

## How it works

One binary, four resumable stages, a composite, and package inspection commands:

- `fromager plan` resolves the full dependency closure from index metadata (via `uv lock`) into a locked `plan.lock` and build graph. Incompatibilities surface in seconds, not after hours of compilation.
- `fromager prepare` downloads and digest-verifies sdists, unpacks them safely, applies per-package patches, vendors Rust crates for offline builds, and creates per-package `uv` venvs with build requirements.
- `fromager build` drives PEP 517 hooks through a small stdlib-only Python shim, embeds fromager-compatible metadata into each wheel, stamps changelog-driven build tags, and can run fully offline against the vendored sources and the local flat index.
- `fromager finish` collects the artifact directory with the built wheels, sdists, and `build-order.json`.
- `fromager artifact` verifies the release contract (every wheel's dist-info SBOM carries a `pkg:pypi/` PURL) and pushes the collected wheels and sdists to a registry as an OCI artifact of type `application/vnd.python.wheels` through the optional `oras` CLI.
- `fromager run` chains all four.
- `fromager package list-versions --format json NAME` lists every published version of a distribution, the shape `fnd check-updates` consumes. Only the `json` format is implemented: an indented array of `package`, `version`, `upload_time`, `age_days`, and `cooldown` string fields.

`uv` runs as a subprocess inside the build sandbox for resolution, venvs, and installs. Settings indexes are the only package sources; there is no silent pypi.org fallback.

## Quickstart

Requires Rust (edition 2024, stable), `uv` and `patch` on `PATH`, Python 3.12.

```bash
cargo build --workspace

# a pure-Python wheel, end to end from PyPI
cargo run -p fromager-cli -- run flit_core==4.2.0

# a compiled Rust wheel: vendored crates, offline build phase, build tag
cargo run -p fromager-cli -- run --settings-dir overrides/settings maturin==1.16.0

# one compiled package for cp312 and cp314 (needs a Python 3.14 interpreter)
cargo run -p fromager-cli -- run --target cp312 --target cp314 --settings-dir overrides/settings maturin==1.16.0
```

The flit_core and pip flows are exercised by the e2e suite (`cargo test -p fromager-cli --features e2e`), online and with an offline build phase, and run in CI. The maturin flow is kept for local runs: it compiles a Rust wheel from vendored crates, needs about 5 GB of temporary space, and when `/tmp` is a small tmpfs, point `TMPDIR` at a larger filesystem first, for example `TMPDIR=$HOME/tmp cargo test -p fromager-cli --features e2e test_e2e_maturin`. The multi-target e2e (`test_e2e_multi_target`) builds for cp312 and cp314; it uses a system `python3.14` when present and otherwise downloads a uv-managed interpreter with `uv python install 3.14`, which needs network access.

## What is proven so far

- M0 (complete): pure-Python wheels end to end, solver-planned resolution, safe unpacking, digest verification, offline builds.
- M1 (complete): compiled Rust wheels end to end, cargo vendoring for hermetic builds, fromager-compatible wheel metadata (`fromager-build-settings`, the three `fromager-*-requirements.txt` files), changelog-driven build tags with flat-index cache gating, per-package patches, PEP 517 config-settings passthrough, and a Rust builder Containerfile.
- M2 (complete): continuous-dispatch parallel scheduler, `graph.json` / `build-order.json` parity with fromager, and the `fnd`-compatible bootstrap surface.
- M3 (complete): provider profiles beyond PyPI (git, GitHub and GitLab tags, URL templates, prebuilt wheels), declarative patch operations, release cooldown with pin exemption, digest lineage, SPDX SBOM and elfdeps metadata.
- M4 (complete): cp314 multi-target builds with per-target resolution and build environments (pure wheels reused across targets), the settings-corpus migration tool, OCI wheel artifact assembly, and the release workflow with Konflux wiring.

The uv system-OpenSSL build was deferred pending upstream movement; see [ADR 0005](docs/adr/0005-defer-uv-system-openssl.md).

## Configuration

Global `settings.yaml` selects the variant, Python version, and package indexes. Per-package `<name>.yaml` files carry `env`, `config_settings` (e.g. `maturin.build-args`), and the `changelog` whose entry count becomes the wheel's build tag. Unified-diff patches live in `patches/<name>/` and `patches/<name>-<version>/`. See the [design](docs/superpowers/specs/2026-11-25-fromager-rust-design.md) for the full model.

## Documentation

- Design: [docs/superpowers/specs/2026-11-25-fromager-rust-design.md](docs/superpowers/specs/2026-11-25-fromager-rust-design.md)
- Roadmap: [ROADMAP.md](ROADMAP.md)
- Decisions: [docs/adr/](docs/adr/)
- Implementation plans: [docs/superpowers/plans/](docs/superpowers/plans/)

## Contributing

Commits follow Conventional Commits, are DCO signed off (`git commit -s`), and carry no AI attribution. Run `cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings` before committing; keep unit tests hermetic (network only behind the `e2e` cargo feature).
