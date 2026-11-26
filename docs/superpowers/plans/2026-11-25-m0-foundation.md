# fromage-rust M0: Foundation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stand up the fromage-rust workspace with CI, and build one pure-Python wheel (flit_core) end to end through the four stages (plan/prepare/build/finish), solver-planned via uv.

**Architecture:** One Rust binary (`fromage`) with four resumable stage subcommands plus a `run` composite. The plan stage solves the dependency closure by generating an ephemeral pyproject and running `uv lock`, parsing `uv.lock` into our own `plan.lock` (TOML). Prepare downloads and verifies sdists, unpacks them safely, and creates per-package uv venvs with build deps. Build runs PEP 517 hooks through a stdlib-only Python shim. Finish collects the artifact directory and writes `build-order.json`.

**Tech Stack:** Rust (edition 2024, tokio, clap, serde, reqwest with rustls, pep508_rs/pep440_rs, sha2, tar/zip/flate2), uv as subprocess (venvs, installs, solver), one stdlib-only Python shim.

**Spec:** `docs/superpowers/specs/2026-11-25-fromager-rust-design.md`

## Global Constraints

- Commits: conventional commits, `git commit -s` (DCO), never any AI attribution trailer.
- `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check` must pass before every commit.
- Unit and integration tests are hermetic: no network access. Real-network tests live only in the `e2e` feature.
- Binary and crate names: workspace `fromage-rust`, lib crate `fromage-core`, bin crate `fromage-cli` producing binary `fromage`.
- Dependency set (adding anything else needs Emilien's approval): clap, serde, toml, serde_yaml (or its maintained fork if serde_yaml is archived at implementation time — implementer verifies and records the choice in the ADR-0002 notes), tokio, reqwest (rustls-tls, no default features), pep508_rs, pep440_rs, sha2, tar, flate2, zip, anyhow, thiserror, tracing, tracing-subscriber, tempfile (dev), assert_fs (dev).
- `uv` is invoked as a subprocess and must be on PATH; `fromage` checks `uv --version` at startup and fails with a clear message if missing.
- Wheel filenames and package names are canonicalized per PEP 503 (`canonicalize(name)` in `requirements.rs` is the single helper; no ad-hoc normalization anywhere).
- The work directory layout is fixed (see Task 5 Interfaces); stages communicate only through files in it.

## Review Focus

Test coverage for these lives in the owning task, in that task's step style.

1. **Path traversal in archives**: an sdist tar/zip containing `../evil` or absolute paths must be rejected with an error naming the entry, never extracted. Tests in Task 6.
2. **Digest mismatch**: a download whose sha256 does not match `plan.lock` fails the run with the package name and expected/actual hashes. Tests in Task 6.
3. **uv.lock format drift**: if `uv.lock` carries a lock `version` other than the one `parse_uv_lock` supports, the error names both versions instead of mis-parsing. Tests in Task 5.
4. **Unknown config fields**: `settings.yaml` and per-package YAML with misspelled keys fail with the field name, not silently ignored. Tests in Task 2.
5. **Name canonicalization**: a pin like `Flit_Core==3.12.0` resolves, is looked up in settings, and lands in the flat index under `flit-core`. Tests in Task 3 (parse), Task 2 (settings lookup), Task 8 (index filename).

---

## File Structure

```
fromage-rust/
├── Cargo.toml                      # workspace: crates/fromage-core, crates/fromage-cli
├── crates/
│   ├── fromage-core/src/
│   │   ├── lib.rs                  # re-exports, StageError
│   │   ├── config.rs               # settings.yaml + per-package settings, variants
│   │   ├── requirements.rs         # pins, constraints, canonicalize()
│   │   ├── index.rs                # PEP 691 client; sdist selection as pure fn
│   │   ├── plan.rs                 # uv lock invocation, uv.lock parse, plan.lock I/O
│   │   ├── graph.rs                # build graph, topological order, cycle errors
│   │   ├── unpack.rs               # safe tar/zip extraction
│   │   ├── prepare.rs              # download+verify+unpack, build-system, venvs
│   │   ├── build.rs                # topo build loop, shim invocation, flat index
│   │   ├── finish.rs               # artifact dir, build-order.json
│   │   └── errors.rs               # thiserror types
│   └── fromage-cli/src/
│       ├── main.rs                 # clap surface
│       └── e2e.rs                  # #[cfg(feature = "e2e")] tests
├── shim/pep517_shim.py             # stdlib-only PEP 517 JSON shim
├── .github/workflows/ci.yml
├── docs/adr/{0001,0002,0003}-*.md
├── docs/superpowers/{specs,plans}/…
├── ROADMAP.md  CLAUDE.md  README.md
```

Work directory layout (created by stages, all paths relative to `--work-dir`, default `work/`):

```
work/
├── plan.lock            # our TOML plan (Task 5)
├── graph.json           # M0 internal shape (nodes + edges)
├── uv-src/              # ephemeral solver project (pyproject.toml, uv.lock)
├── uv-cache/            # UV_CACHE_DIR for all uv invocations
├── sources/<name>-<version>/
├── venvs/<name>-<version>/
├── index/               # flat find-links dir with built wheels
├── build-meta/<name>-<version>.json
└── sdists/              # downloaded archives, named <name>-<version>.<ext>
```

---

### Task 1: Workspace scaffold, CI, repo docs

**Files:**
- Create: `Cargo.toml`, `rustfmt.toml`, `crates/fromage-core/{Cargo.toml, src/lib.rs}`, `crates/fromage-cli/{Cargo.toml, src/main.rs}`, `.github/workflows/ci.yml`, `.gitignore`, `README.md`, `ROADMAP.md`, `CLAUDE.md`, `docs/adr/0001-rewrite-the-builder-in-rust.md`, `docs/adr/0002-uv-as-solver-and-build-frontend.md`, `docs/adr/0003-clean-slate-contract.md`

**Interfaces:**
- Produces: workspace building `fromage` binary; `fromage_core::hello()` placeholder removed in Task 5 (M0 ends with no placeholders). `fromage --version` prints `fromage 0.1.0`.

- [ ] **Step 1: Create the workspace**

Workspace `Cargo.toml` with `resolver = "3"`, members `crates/*`, `[workspace.package] edition = "2024"`, `[workspace.dependencies]` holding the Global Constraints dependency set with shared versions. `fromage-cli` depends on `fromage-core`. `main.rs`: clap derive with `#[command(version)]` and empty subcommand enum.

- [ ] **Step 2: Verify build**

Run: `cargo build --workspace && cargo run -p fromage-cli -- --version`
Expected: builds clean, prints `fromage 0.1.0`.

- [ ] **Step 3: Write CI**

`.github/workflows/ci.yml`, jobs: `lint` (`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`), `test` (`cargo test --workspace`), `e2e` (`cargo test -p fromage-cli --features e2e`) gated on `workflow_dispatch`, PR label `e2e`, or changes under `crates/**`/`shim/**` (use a `changes` job with `git diff --name-only origin/${{ github.base_ref }} HEAD`, fallback: always run on main). Runner: `ubuntu-latest`, `rust-toolchain: stable`, install uv via `astral-sh/setup-uv`.

- [ ] **Step 4: Write repo docs**

`README.md` (what/why, one paragraph + build instructions), `ROADMAP.md` (M0–M4 copied from the design's milestone sketch), `CLAUDE.md` (AI-agent guide: command cheat sheet `cargo test -p fromage-core`, `cargo test -p fromage-cli --features e2e`, clippy/fmt gates, commit rules including DCO and no AI attribution, pointer to ADRs and the design doc), and the three ADRs (≤60 lines each): 0001 records the Rust-rewrite decision and rejected alternatives (A2/A3), 0002 records A1+R1 (uv subprocess as solver via `uv lock` and as venv/install frontend, plus the shim), 0003 records the clean-slate contract with the `fnd` adapter and output parity bar.

- [ ] **Step 5: Commit**

```bash
git add -A
git commit -s -m "feat: scaffold fromage-rust workspace with CI and repo docs"
```

---

### Task 2: Config loading

**Files:**
- Create: `crates/fromage-core/src/config.rs` (+ export from `lib.rs`)
- Test: `crates/fromage-core/tests/config.rs` with fixtures under `crates/fromage-core/tests/fixtures/config/`

**Interfaces:**
- Produces:

```rust
pub struct Settings {
    pub variant: String,               // default "cpu"
    pub python: String,                // e.g. "3.12", default "3.12"
    pub indexes: Vec<IndexConfig>,     // default: [{name: "pypi", url: "https://pypi.org/simple/"}]
    pub cache_indexes: Vec<IndexConfig>, // ordered, default []
}
pub struct IndexConfig { pub name: String, pub url: String }
pub struct PackageSettings {
    pub source: SourceConfig,          // default provider pypi-sdist
    pub env: std::collections::BTreeMap<String, String>,
}
pub enum SourceProvider { PypiSdist }  // grows in M3
pub fn load_settings(path: &Path) -> anyhow::Result<Settings>;
pub fn load_package_settings(dir: &Path, canonical_name: &str) -> anyhow::Result<PackageSettings>;
```

`load_package_settings` reads `<dir>/<canonical_name>.yaml` and returns defaults when the file does not exist (a package without customization is the normal case).

- [ ] **Step 1: Write failing tests**

`test_settings_defaults` (empty file → defaults above), `test_settings_full` (fixture with two indexes and one cache index round-trips), `test_settings_unknown_field_rejected` (fixture with `indxes:` fails, error message contains `indxes`), `test_package_settings_default_when_missing` (nonexistent dir → default), `test_package_settings_env_and_source` (fixture with `env: {FOO: bar}` and `source: {provider: pypi-sdist}` parses), `test_package_settings_unknown_field_rejected`.

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p fromage-core --test config`
Expected: compile error (module does not exist).

- [ ] **Step 3: Implement `config.rs`**

serde with `#[serde(deny_unknown_fields)]` on every model; `Default` impls for `Settings` and `PackageSettings`. YAML via the serde YAML crate chosen per Global Constraints.

- [ ] **Step 4: Run, verify pass**

Run: `cargo test -p fromage-core --test config`
Expected: 6 passed.

- [ ] **Step 5: Commit**

```bash
git add crates/fromage-core
git commit -s -m "feat: load global and per-package settings"
```

---

### Task 3: Pins and constraints

**Files:**
- Create: `crates/fromage-core/src/requirements.rs` (+ export)
- Test: `crates/fromage-core/tests/requirements.rs`

**Interfaces:**
- Consumes: nothing from earlier tasks.
- Produces:

```rust
pub fn canonicalize(name: &str) -> String;                    // PEP 503: lowercase, [-_.]+ → "-"
pub struct Pin { pub name: String /* canonical */, pub version: pep440_rs::Version }
pub fn parse_pin(spec: &str) -> anyhow::Result<Pin>;           // strict "name==version" only
pub struct Constraints(std::collections::BTreeMap<String, Vec<pep440_rs::VersionSpecifiers>>);
pub fn load_constraints(paths: &[std::path::PathBuf]) -> anyhow::Result<Constraints>;
impl Constraints {
    pub fn allows(&self, canonical_name: &str, version: &pep440_rs::Version) -> bool;
}
```

`load_constraints` accepts pip constraints format (one `name<specifier>` per line, `#` comments, blank lines); overlapping entries for one package accumulate (all must allow).

- [ ] **Step 1: Write failing tests**

`test_canonicalize` (`"Flit_Core"` and `"flit.core"` both → `"flit-core"`), `test_parse_pin` (`"flit_core==3.12.0"` → name `flit-core`, version 3.12.0), `test_parse_pin_rejects_ranges` (`"flit_core>=3"` fails), `test_constraints_allows` (fixture file `flit-core<3.12`: 3.11 allowed, 3.12 rejected), `test_constraints_accumulate` (two entries for one package, both must allow), `test_constraints_empty_allows_all`.

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p fromage-core --test requirements`
Expected: compile error.

- [ ] **Step 3: Implement `requirements.rs`**

Parse with `pep508_rs::Requirement`; a pin is a `Requirement` with exactly one `==` specifier and no extras/url/markers.

- [ ] **Step 4: Run, verify pass**

Run: `cargo test -p fromage-core --test requirements`
Expected: 6 passed.

- [ ] **Step 5: Commit**

```bash
git add crates/fromage-core
git commit -s -m "feat: parse pins and constraints"
```

---

### Task 4: Simple index client

**Files:**
- Create: `crates/fromage-core/src/index.rs` (+ export)
- Test: `crates/fromage-core/tests/index.rs`, fixture `crates/fromage-core/tests/fixtures/pypi/flit_core.json` (a real PEP 691 `application/vnd.pypi.simple.v1+json` response for flit_core, trimmed to a few versions, captured once during development and committed)

**Interfaces:**
- Produces:

```rust
pub struct SdistFile { pub filename: String, pub url: String, pub sha256: String }
// Pure selection logic, unit-testable without HTTP:
pub fn select_sdist(body: &str, canonical_name: &str, version: &pep440_rs::Version) -> anyhow::Result<SdistFile>;
pub struct IndexClient { /* reqwest::Client, Vec<IndexConfig> */ }
impl IndexClient {
    pub fn new(indexes: Vec<IndexConfig>) -> Self;
    pub async fn find_sdist(&self, canonical_name: &str, version: &pep440_rs::Version) -> anyhow::Result<SdistFile>;
}
```

`select_sdist` matches files whose `packagetype == "sdist"` and filename version equals the requested version (parse the filename, do not substring-match); when several sdists match (e.g. `.tar.gz` and `.zip`), prefer `.tar.gz`. `find_sdist` tries indexes in order, first hit wins; M0 errors if none has it (prebuilt-wheel fallback is M1+).

- [ ] **Step 1: Write failing tests**

`test_select_sdist_picks_tar_gz` (fixture, version with both archive types → the `.tar.gz` entry, its sha256), `test_select_sdist_exact_version` (requesting 3.9.0 does not match 3.9.0rc1 or 3.19.0), `test_select_sdist_missing_version_errors` (error names the package and version), `test_select_sdist_no_sdist_errors` (fixture with only wheels → error, not a panic).

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p fromage-core --test index`
Expected: compile error.

- [ ] **Step 3: Implement `index.rs`**

`find_sdist` GETs `{url}/{canonical_name}/` with `Accept: application/vnd.pypi.simple.v1+json` (PEP 691), 10s timeout, one retry. No retry loop beyond that (M0).

- [ ] **Step 4: Run, verify pass**

Run: `cargo test -p fromage-core --test index`
Expected: 4 passed.

- [ ] **Step 5: Commit**

```bash
git add crates/fromage-core
git commit -s -m "feat: PyPI simple index client with sdist selection"
```

---

### Task 5: Plan stage — uv lock, plan.lock, build graph

**Files:**
- Create: `crates/fromage-core/src/plan.rs`, `crates/fromage-core/src/graph.rs` (+ exports), `crates/fromage-cli/src/main.rs` subcommand `plan`
- Test: `crates/fromage-core/tests/plan.rs`, `crates/fromage-core/tests/graph.rs`, fixture `crates/fromage-core/tests/fixtures/uvlock/uv.lock` (a real `uv.lock` for `flit_core==<pinned>` generated once during development by running the solver, committed)

**Interfaces:**
- Consumes: `Settings`, `PackageSettings` (Task 2), `Pin`, `Constraints`, `canonicalize` (Task 3), `IndexClient` (Task 4).
- Produces:

```rust
pub struct PlanPackage {
    pub name: String,                // canonical
    pub version: pep440_rs::Version,
    pub sdist_url: String,
    pub sdist_sha256: String,
    pub requires: Vec<String>,       // marker-evaluated PEP 508 strings
}
pub enum PlanMode { PerPackage, Bulk }   // serialized as "per-package" / "bulk"
pub struct Plan { pub variant: String, pub mode: PlanMode, pub packages: Vec<PlanPackage> }
pub fn write_plan(plan: &Plan, path: &Path) -> anyhow::Result<()>;
pub fn read_plan(path: &Path) -> anyhow::Result<Plan>;
pub async fn resolve(pins: &[Pin], constraints: &Constraints, settings: &Settings, work_dir: &Path) -> anyhow::Result<Plan>;
pub(crate) fn parse_uv_lock(text: &str) -> anyhow::Result<Vec<PlanPackage>>;

pub struct BuildGraph { /* nodes: Vec<(String, Version)>, edges: Vec<(String /*parent*/, String /*child*/, String /*req*/)> */ }
impl BuildGraph {
    pub fn from_plan(plan: &Plan) -> anyhow::Result<BuildGraph>;  // re-parses requires with pep508_rs
    pub fn build_order(&self) -> anyhow::Result<Vec<String>>;     // Kahn's; Err on cycle naming the cycle
    pub fn write_json(&self, path: &Path) -> anyhow::Result<()>;  // work/graph.json, M0 internal shape
}
```

`resolve` writes an ephemeral project under `work/uv-src/` (`pyproject.toml` with `[project] name="frm-solver" version="0"` `dependencies = [pins...]`, `[tool.uv]` with `constraint-dependencies` from the constraints and one `[[tool.uv.index]]` per `Settings.indexes`), runs `uv lock --offline-capable`-equivalent (`uv lock` with `UV_CACHE_DIR=work/uv-cache`), reads `work/uv-src/uv.lock`, and converts it via `parse_uv_lock`. `parse_uv_lock` checks the file's lock `version` field against a supported constant (find it in the fixture; name it in the error on mismatch, Review Focus 3), takes each package's name/version/sdist url+sha256 (a package with no sdist is an M0 error naming the package), and its dependency list re-serialized as PEP 508 strings, with markers evaluated for our target (linux, CPython, `settings.python`) via `pep508_rs` marker evaluation. `UV` env: `UV_CACHE_DIR`, `UV_PYTHON` from settings; indexes marked `explicit = false`. Top-level pins not in settings get `PackageSettings::default()`.

- [ ] **Step 1: Write failing tests (plan)**

`test_parse_uv_lock_fixture` (fixture → package set containing flit_core with its sdist url and sha256, and its `requires` entries), `test_parse_uv_lock_version_drift` (fixture with the `version =` field bumped → error message contains both the found and supported version numbers), `test_plan_roundtrip` (write_plan → read_plan → equal), `test_resolve_rejects_pin_violating_constraints` (`resolve` with a constraints file pinning an older version fails before invoking uv — validate pins against `Constraints::allows` first).

- [ ] **Step 2: Write failing tests (graph)**

`test_build_order_topological` (A→B→C comes out C, B, A — dependencies first), `test_build_order_cycle_detected` (hand-built plan with a 2-cycle → error names both packages), `test_from_plan_filters_markers` (a `requires` entry with `python_version < "3"` marker is dropped for target 3.12; one with `sys_platform == "linux"` is kept), `test_graph_json_written` (file exists and parses as JSON with `nodes` and `edges` keys).

- [ ] **Step 3: Run, verify failure**

Run: `cargo test -p fromage-core --test plan --test graph`
Expected: compile errors.

- [ ] **Step 4: Implement `plan.rs` and `graph.rs`**

uv runs via `tokio::process::Command` with stdout/stderr captured into `work/uv-src/uv.log`; a non-zero exit surfaces uv's stderr in the error.

- [ ] **Step 5: Wire the `plan` subcommand**

clap: `fromage plan [--settings-file settings.yaml] [--settings-dir DIR] [-c FILE]... [--work-dir work] PINS...` (PINS required, ≥1). `Plan.variant` comes from `settings.variant`. Writes `work/plan.lock`, `work/graph.json`, prints one line per planned package. `--settings-dir` is optional and unused until M3 (accepted for adapter symmetry, validated to exist when given). Every stage subcommand loads settings itself and passes them in; stages stay resumable because all shared state lives in the work dir.

- [ ] **Step 6: Run, verify pass**

Run: `cargo test -p fromage-core --test plan --test graph && cargo build --workspace`
Expected: all pass, binary builds.

- [ ] **Step 7: Commit**

```bash
git add crates
git commit -s -m "feat: plan stage with uv-based resolution and build graph"
```

---

### Task 6: Safe unpack and prepare stage

**Files:**
- Create: `crates/fromage-core/src/unpack.rs`, `crates/fromage-core/src/prepare.rs` (+ exports), `crates/fromage-cli/src/main.rs` subcommand `prepare`
- Test: `crates/fromage-core/tests/unpack.rs`, `crates/fromage-core/tests/prepare.rs`; fixtures: a tiny hand-made sdist `tests/fixtures/sdists/sample-1.0.0.tar.gz` (created by the test with `tar` when absent, committed) and an evil twin `evil-1.0.0.tar.gz` containing `../escaped.txt`

**Interfaces:**
- Consumes: `Plan` (Task 5), `IndexClient` (Task 4).
- Produces:

```rust
pub fn unpack_archive(archive: &Path, dest: &Path) -> anyhow::Result<std::path::PathBuf>;
    // extracts, returns the single top-level source directory; rejects entries escaping dest (Review Focus 1)
pub async fn download_with_digest(url: &str, expected_sha256: &str, dest: &Path) -> anyhow::Result<std::path::PathBuf>;
    // streaming download to dest, verify sha256, remove partial file on mismatch (Review Focus 2)
pub struct BuildSystem { pub requires: Vec<String>, pub backend: String }
pub fn read_build_system(source_dir: &Path) -> anyhow::Result<BuildSystem>;
    // pyproject.toml [build-system]; missing pyproject.toml → legacy setuptools assumption
    // (requires = ["setuptools>=40.8.0"], backend = "setuptools.build_meta:__legacy__")
pub async fn prepare(work_dir: &Path, settings: &Settings) -> anyhow::Result<()>;
    // per plan package, in plan order: download sdist to work/sdists/, unpack to work/sources/<name>-<version>/,
    // read build system, create work/venvs/<name>-<version>/ via `uv venv --python <settings.python>`,
    // `uv pip install` build requires (indexes from settings + `--find-links work/index`),
    // write work/build-meta/<name>-<version>.json {name, version, sdist_url, sdist_sha256, build_system}
```

All uv invocations share `UV_CACHE_DIR=work/uv-cache` and `UV_PYTHON`. Package `env` from settings is NOT applied yet (build.rs applies it in Task 8).

- [ ] **Step 1: Write failing tests (unpack)**

`test_unpack_tar_gz` (sample fixture → returns `dest/sample-1.0.0`, file present), `test_unpack_rejects_path_traversal` (evil fixture → error names `../escaped.txt`, `dest` contains nothing outside the archive root), `test_unpack_rejects_absolute_paths` (crafted zip with `/etc/passwd` entry → error), `test_unpack_rejects_multi_root` (archive with two top-level dirs → error naming both).

- [ ] **Step 2: Write failing tests (prepare)**

`test_download_digest_mismatch` (serve a wrong-bytes file via a local `tokio` TCP listener on 127.0.0.1 with a fixed sha256 → error contains expected and actual digests; no partial file left), `test_read_build_system` (fixture source dir with pyproject → parsed; empty dir → legacy default), `test_prepare_end_to_end_local` (full `prepare` over a one-package plan whose sdist URL points at the local HTTP fixture: sources/, venvs/, build-meta/ populated; venv python exists at `work/venvs/<name>-<version>/bin/python`).

- [ ] **Step 3: Run, verify failure**

Run: `cargo test -p fromage-core --test unpack --test prepare`
Expected: compile errors.

- [ ] **Step 4: Implement `unpack.rs` and `prepare.rs`**

Extraction safety: build each entry target with `dest.canonicalize()`-anchored path components, reject `..`, absolute paths, and symlink entries pointing outside dest; verify exactly one top-level directory remains. Zip via the `zip` crate, tar via `tar` + `flate2`.

- [ ] **Step 5: Run, verify pass**

Run: `cargo test -p fromage-core --test unpack --test prepare`
Expected: all pass.

- [ ] **Step 6: Commit**

```bash
git add crates
git commit -s -m "feat: prepare stage with verified downloads and safe unpacking"
```

---

### Task 7: PEP 517 shim

**Files:**
- Create: `shim/pep517_shim.py`
- Test: `crates/fromage-core/tests/shim.rs` with fixture backend `crates/fromage-core/tests/fixtures/backend/stub_backend.py` and fixture package `crates/fromage-core/tests/fixtures/pkg-stub/` (a `pyproject.toml` with `build-backend = "stub_backend"` and `backend-path = ["../backend"]`, plus one source file)

**Interfaces:**
- Consumes: nothing (standalone Python, stdlib only).
- Produces: CLI contract used by Task 8:

```
python pep517_shim.py get-requires-for-build-wheel <source-dir>   → stdout {"requires": ["..."]}
python pep517_shim.py get-requires-for-build-sdist  <source-dir>   → stdout {"requires": ["..."]}
python pep517_shim.py build-sdist  <source-dir> <outdir>           → stdout {"path": "<abs path>"}
python pep517_shim.py build-wheel  <source-dir> <outdir>           → stdout {"path": "<abs path>"}
```

Exit 0 on success; exit 2 with `{"error": "<message>"}` on stdout when the backend hook raises (message includes the exception text, not a traceback); exit 1 for shim usage errors. Backend stdout/stderr is forwarded to the shim's stderr, never stdout (stdout is JSON only). The shim `cd`s into `source-dir` before loading the backend (PEP 517 in-tree backends via `backend-path` need it).

- [ ] **Step 1: Write failing tests**

Rust integration test invoking the shim with the venv python from a `uv venv` created on a temp dir (uv is on PATH; this is hermetic, no network). `test_shim_get_requires` (stub backend returns `["stub-dep>=1"]` → JSON matches), `test_shim_build_wheel` (stub backend writes a dummy `.whl` into outdir → `{"path": ...}` points at it, file exists), `test_shim_backend_error` (stub backend raises on a marker env var → exit 2, `{"error": ...}` parses, contains the raise message), `test_shim_stdout_is_json_only` (backend printing to stdout is captured to stderr by the shim; JSON still parses — stub backend includes a stray `print()`).

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p fromage-core --test shim`
Expected: failure (shim missing).

- [ ] **Step 3: Implement `shim/pep517_shim.py`**

~150 lines: `importlib` backend loading honoring `backend-path` from `pyproject.toml`, hook dispatch, JSON on stdout via `json.dumps`, exception capture. No third-party imports.

- [ ] **Step 4: Run, verify pass**

Run: `cargo test -p fromage-core --test shim`
Expected: 4 passed.

- [ ] **Step 5: Commit**

```bash
git add shim crates
git commit -s -m "feat: PEP 517 JSON shim"
```

---

### Task 8: Build stage

**Files:**
- Create: `crates/fromage-core/src/build.rs` (+ export), `crates/fromage-cli/src/main.rs` subcommand `build`
- Test: `crates/fromage-core/tests/build.rs` (reuses Task 7 fixtures)

**Interfaces:**
- Consumes: `Plan`, `BuildGraph::build_order` (Task 5), `unpack`/`prepare` outputs, shim CLI (Task 7), `PackageSettings::env` (Task 2).
- Produces:

```rust
pub enum ShimHook { GetRequiresWheel, GetRequiresSdist, BuildSdist, BuildWheel }
pub enum ShimOutput { Requires(Vec<String>), Artifact(std::path::PathBuf) }
pub fn run_shim(venv_python: &Path, source_dir: &Path, hook: ShimHook, outdir: Option<&Path>) -> anyhow::Result<ShimOutput>;
pub async fn build(work_dir: &Path, settings: &Settings, settings_dir: Option<&Path>, offline: bool) -> anyhow::Result<()>;
```

`build` iterates `build_order`; for each package: apply its `env` to the subprocess environment (merged over a filtered parent env: keep `PATH`, `HOME`, `LANG`, `LC_*`, `TMPDIR` plus `UV_*` we set; drop everything else — the M0 cut of env filtering), call `get-requires-for-build-wheel`, `uv pip install` any newly discovered requires (from `work/index` find-links first, then settings indexes — when `offline`, set `UV_OFFLINE=1` so only the warmed cache and flat index serve), then `build-sdist` into `work/sdists/` and `build-wheel` into a staging dir, move the wheel into `work/index/` (filename must already be canonical — assert `<canonicalized_name>-` prefix, Review Focus 5), append the entry to `work/build-order.json` incrementally (array of `{req, constraint, version, prebuilt: false, source_url, source_provider: "pypi-sdist", why}` where `why` is `"top-level"` or `"dependency of <parent>"` from the graph). One failure stops the run (M0 has no failure-tolerance; that is M2).

- [ ] **Step 1: Write failing tests**

`test_build_stub_package_hermetic` (one-package plan fixture pointing at `pkg-stub`; `prepare`-equivalent dirs pre-created by the test; `build(work_dir, false)` → stub wheel in `work/index/`, `build-order.json` has one entry with `source_provider: "pypi-sdist"`), `test_build_offline_uses_cache` (same, but pre-warm the uv cache by running the install once, then `build(work_dir, true)` succeeds with `UV_OFFLINE=1`), `test_build_env_applied` (settings `env: {STUB_MARKER: 1}`; stub backend asserts the env var, fails without it), `test_build_order_dependency_first` (two stub packages, one depending on the other via plan `requires`; build-order.json lists the dependency first).

- [ ] **Step 2: Run, verify failure**

Run: `cargo test -p fromage-core --test build`
Expected: compile error.

- [ ] **Step 3: Implement `build.rs`**

Sequential loop (no scheduler in M0 — Tokio concurrency is M2). Shim errors carry the package name and the shim's error JSON.

- [ ] **Step 4: Run, verify pass**

Run: `cargo test -p fromage-core --test build`
Expected: 4 passed.

- [ ] **Step 5: Commit**

```bash
git add crates
git commit -s -m "feat: build stage driving PEP 517 hooks through the shim"
```

---

### Task 9: Finish stage, `run` composite, e2e

**Files:**
- Create: `crates/fromage-core/src/finish.rs` (+ export), `crates/fromage-cli/src/e2e.rs` with `#[cfg(feature = "e2e")]`; Modify: `crates/fromage-cli/src/main.rs` (`finish` and `run` subcommands, `e2e` feature in `Cargo.toml`)

**Interfaces:**
- Consumes: everything above.
- Produces:

```rust
pub async fn finish(work_dir: &Path, artifact_dir: &Path) -> anyhow::Result<()>;
    // copy wheels from work/index/ and sdists for planned packages from work/sdists/ into artifact_dir/
    // copy work/build-order.json → artifact_dir/build-order.json
    // fail if any planned package has no wheel in work/index/
```

`fromage run` chains plan → prepare → build → finish with the same flags. `fromage finish --artifact-dir DIR` (default `artifact`).

- [ ] **Step 1: Write failing tests (finish, hermetic)**

`test_finish_collects_artifacts` (stub work dir with one wheel + sdist + build-order.json → artifact dir has all three), `test_finish_fails_on_missing_wheel` (plan with two packages, one wheel → error names the missing package), `test_run_composite` (invoking the CLI `run` against the local stub fixture pipeline end to end via `assert_cmd`, hermetic index served on 127.0.0.1).

- [ ] **Step 2: Write failing tests (e2e, network, feature-gated)**

`test_e2e_flit_core` (`fromage run --work-dir <tmp> flit_core==<pinned version from the fixture uv.lock>` → wheel `artifact/flit_core-<version>-py3-none-any.whl` exists, is a valid zip containing `flit_core/`, and its sha256 is stable across the run; log the run to a file and assert exit 0), `test_e2e_flit_core_offline_build` (same pins: run `plan` + `prepare`, then `build --offline` + `finish`).

- [ ] **Step 3: Run hermetic tests, verify failure then implement**

Run: `cargo test -p fromage-cli` (without the feature: e2e tests compile out)
Expected: finish/run tests fail until implemented; e2e absent from the run.

Implement `finish.rs` and wire `run`; `run` prints a one-line summary per stage.

- [ ] **Step 4: Run e2e**

Run: `cargo test -p fromage-cli --features e2e -- --nocapture`
Expected: all pass, including both flit_core e2e tests (real PyPI download, real build).

- [ ] **Step 5: Full gate**

Run: `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo test -p fromage-cli --features e2e`
Expected: all green.

- [ ] **Step 6: Commit**

```bash
git add crates
git commit -s -m "feat: finish stage, run composite, and flit_core e2e"
```

---

## Out of scope for M0 (land in later milestone plans)

- Scheduler concurrency, heavy-build lane, failure semantics and reports (M2).
- Multiple versions of one distribution in a single invocation (per-pin sub-plans over the shared graph) and bulk-mode execution (M2; the `PlanMode` field exists from M0 so neither is a format change).
- Wheel metadata embedding, build tags, SBOM, elfdeps (M1).
- Provider profiles beyond pypi-sdist, declarative patching, cooldown, digest lineage records beyond sdist sha256 (M3).
- `fnd` adapter, `graph.json` fromager-shape parity, `list-versions` command (M2, pending Emilien's confirmation of the working assumption).
- cp314 multi-target runs (M4; M0's plan carries a single target only).
