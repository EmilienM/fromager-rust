# fromager-rust M1: uv as a Rust wheel + metadata embedding + build tags

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the uv wheel from its sdist through fromager, linked against system OpenSSL via a downstream patch, with fromager-compatible wheel metadata embedding and changelog-driven build tags.

**Architecture:** A new `wheel` module unpacks/repacks wheels in pure Rust (no `wheel` CLI): safe unzip, add files to `.dist-info/`, regenerate RECORD, rename with a build tag. The build stage grows: it captures all three build-requirement sets, calls `get_requires_for_build_sdist`, embeds metadata during repack, and honors build-tag cache gating against the flat index. Prepare grows a patches mechanism (unified diffs via the `patch` CLI, fromager layout) and cargo vendoring for maturin/setuptools-rust packages (offline crate builds). PEP 517 config-settings pass through to backends (maturin needs `--locked`). A builder Containerfile carries the Rust toolchain; the uv e2e proves system-OpenSSL linkage.

**Tech Stack:** existing workspace + the `zip` crate (already a dependency); external `patch` and `cargo` CLIs as subprocesses; no new dependencies.

**Spec:** `docs/superpowers/specs/2026-11-25-fromage-rust-design.md`

## Decision flagged for Emilien (blocks Task 8-9 only)

The design says "build uv linked against system OpenSSL". Recon (2026-11-26, uv 0.13.10) shows released uv is rustls-only (aws-lc-rs) — but [astral-sh/uv PR #21537](https://github.com/astral-sh/uv/pull/21537) ("Add optional native-tls (OpenSSL) backend", Christian Heimes, open) adds a compile-time `native-tls` feature: additive Cargo features, OpenSSL owning certificate validation/trust store, system crypto policy inherited (FIPS), default rustls build unchanged, upstream CI coverage, fixes uv#11595. This plan's approach: **carry PR #21537 as downstream patches** applied to the pinned uv sdist, building with `--no-default-features --features native-tls`, and drop the patches when the PR merges. Alternatives rejected: authoring our own reqwest feature patch (duplicates a colleague's upstream work); building unpatched (keeps bundled crypto, loses the FIPS/crypto-evidence win that is the milestone's point). Tasks 1-7 are independent of this decision.

## Global Constraints

- Commits: conventional commits, `git commit -s` (DCO), never any AI attribution trailer.
- `cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings` (plus `-p fromager-cli --features e2e`) pass before every commit.
- Hermetic tests: no network. The uv e2e and any test needing crates.io are feature-gated or fixture-based; a zero-dependency fixture crate vendors offline.
- No new dependencies beyond the M0 set (zip, tar, flate2 already present).
- Wheel metadata formats are fromager-compatible verbatim (see Task 3 Interfaces); the dist name in `.dist-info/` and the repacked filename uses the **verbatim** (non-normalized) name from the original wheel filename.
- Build tags: numeric = count of changelog entries (variant changelog + package changelog for `version.public`); minimum tag `0` on every built wheel; optional suffix segments validated `^[a-zA-Z0-9.]+$`, joined with `_`.
- Binaries/crates are named `fromager`/`fromager-core`/`fromager-cli` (post-rename).
- uv is pinned at **0.13.10** (recon date version); the native-tls patch is developed against exactly that sdist.
- Env allowlist for build subprocesses grows `RUSTUP_HOME` and `CARGO_HOME` (Rust builds need them); everything else unchanged.

## Review Focus

1. **RECORD regeneration correctness**: a wrong hash/size breaks pip installs and integrity checks. Task 1 tests verify every RECORD row's hash and size against the repacked file contents, and RECORD's own row is empty.
2. **Wheel-entry path traversal**: built wheels are now unpacked too; entries with `..` components or absolute paths must be rejected, `..` inside a filename (not as a component) allowed. Task 1.
3. **Patch applied to the wrong version**: `patches/<name>-<version>/` must not apply to another version; missing patch files must error. Task 4.
4. **Vendored-crate shrink corrupting cargo's checksums**: after shrinking, an offline build against the vendor dir must still succeed. Task 5.
5. **Stale-tagged wheel served after a changelog bump**: the flat-index cache gate must compare the full expected tag and rebuild on mismatch. Task 2.
6. **Silent fallback to bundled TLS**: if the native-tls patch fails to apply or regresses, the build must fail rather than produce an aws-lc-linked wheel. Task 8 (patch application is fail-hard) and Task 9 (e2e asserts `libssl.so` in DT_NEEDED).

---

### Task 1: Wheel unpack/repack module

**Files:**
- Create: `crates/fromager-core/src/wheel.rs` (+ export)
- Test: `crates/fromager-core/tests/wheel.rs`, fixture wheel built by the test in code (zip written with the `zip` crate: a `.dist-info/` with METADATA/WHEEL/RECORD, a package dir, mixed-case dist name like `Stub_Pkg`, one file with `..` inside its filename)

**Interfaces:**
- Produces (contract for Tasks 2, 3):

```rust
pub struct WheelFileName { pub dist_name: String /* verbatim */, pub version: pep440_rs::Version, pub tags: Vec<String>, pub build_tag: Option<String> }
pub fn parse_wheel_filename(path: &Path) -> anyhow::Result<WheelFileName>;
    // {dist}-{version}[-{build}]-{py}-{abi}-{platform}.whl; dist keeps original casing, version parses PEP 440
pub fn unpack_wheel(whl: &Path, dest: &Path) -> anyhow::Result<(PathBuf /* wheel root */, WheelFileName)>;
    // safe extraction (same rules as unpack.rs: reject .. components/absolute/symlink escape), restore file modes from
    // external_attr, require {dist_name}-{version}.dist-info/ to exist
pub fn repack_wheel(root: &Path, dest_dir: &Path, build_number: &str) -> anyhow::Result<PathBuf>;
    // regenerate RECORD (urlsafe sha256 no padding + size per file; RECORD's own row empty), deflate, deterministic
    // file order (RECORD last), filename {dist}-{version}-{build_number}-{original tags joined}.whl using the
    // verbatim dist name read from the .dist-info dir name
pub fn add_dist_info_file(root: &Path, dist_info: &Path, name: &str, contents: &[u8]) -> anyhow::Result<()>;
```

- [ ] **Step 1: Write failing tests**

`test_parse_wheel_filename` (`Stub_Pkg-1.0.0-0-py3-none-any.whl` → verbatim `Stub_Pkg`, version 1.0.0, build tag `0`, tags `[py3, none, any]`), `test_parse_wheel_filename_no_build_tag`, `test_unpack_wheel_rejects_traversal` (crafted wheel with `../evil` entry → error names entry), `test_unpack_wheel_allows_dotdot_in_filename` (`icon..569d.chunk.js` extracts fine), `test_roundtrip_preserves_contents_and_modes`, `test_repack_record_correct` (after repack, re-open the zip: every RECORD row's base64 sha256 and size match the actual file bytes; RECORD's own row has empty hash/size; RECORD is the last entry), `test_repack_renames_with_build_number`.

- [ ] **Step 2: Run, verify failure** — `cargo test -p fromager-core --test wheel` fails to compile.
- [ ] **Step 3: Implement `wheel.rs`** — reuse `unpack.rs` safety helpers where they fit (component checks); do not duplicate logic that can be shared via small pub(crate) helpers.
- [ ] **Step 4: Run, verify pass** — all pass.
- [ ] **Step 5: Commit** — `feat: wheel unpack and repack with RECORD regeneration`

---

### Task 2: Build tags and flat-index cache gating

**Files:**
- Modify: `crates/fromager-core/src/config.rs` (changelog in `PackageSettings`, `wheels.build_tag_suffix: Vec<String>` in `Settings`), `crates/fromager-core/src/build.rs`
- Test: `crates/fromager-core/tests/build_tags.rs`, fixture settings files

**Interfaces:**
- Consumes: Task 1 (`parse_wheel_filename`, `repack_wheel`).
- Produces:

```rust
pub fn build_tag(settings: &Settings, package_settings: &PackageSettings, version: &pep440_rs::Version) -> String;
    // numeric = variant changelog entries for version.public + package changelog entries for version.public (counted together);
    // 0 entries → "0"; suffix segments from settings.wheels.build_tag_suffix validated ^[a-zA-Z0-9.]+$ per segment,
    // joined "_" and appended to the number → "2_el9.6"; invalid segment → error naming it
```

`build.rs` integration: after the shim's `build-wheel`, repack via Task 1 with `build_tag(...)` as the build number, then move the tagged wheel into `work/index/` (canonical-prefix assertion preserved). Before building a package, look for an existing wheel in `work/index/` matching `{name}-{version}-`: if one exists whose parsed build tag equals the current expected tag, skip the build (log `found existing wheel for <name> <version> with build tag <tag>`); otherwise build (the stale wheel is replaced after the build succeeds).

- [ ] **Step 1: Write failing tests**

`test_build_tag_zero_without_changelog`, `test_build_tag_counts_changelog` (1 entry → "1"; adding a second entry → "2"), `test_build_tag_ignores_local_version_suffix` (`1.0.0+local.1` counts entries for `1.0.0`), `test_build_tag_suffix_segments` (["el9.6"] → "0_el9.6"; ["bad-suffix!"] → error), `test_build_skips_when_tag_matches` (pre-place a stub wheel named `stub-pkg-1.0.0-0-py3-none-any.whl` in work/index; build runs; build-order has no new entry for it... note: build-order.json still records the package with a `why` — record it as reused, see below), `test_build_rebuilds_when_tag_differs` (pre-place tag-0 wheel, settings changelog now has 1 entry → new tag-1 wheel replaces it in work/index).

- [ ] **Step 2: Run, verify failure.**
- [ ] **Step 3: Implement** — changelog schema: `PackageSettings.changelog: BTreeMap<String /* version, quoted in YAML */, Vec<String>>` (deny_unknown_fields preserved); `Settings.wheels: WheelSettings { build_tag_suffix: Vec<String> }` default empty. Build-order entries gain `"reused": true|false` (additive field; downstream tolerates new fields).
- [ ] **Step 4: Run, verify pass** — plus full existing build tests still green.
- [ ] **Step 5: Commit** — `feat: changelog-driven build tags with flat-index cache gating`

---

### Task 3: Metadata embedding

**Files:**
- Modify: `crates/fromager-core/src/build.rs` (capture requirement sets, embed during repack), `crates/fromager-core/src/prepare.rs` (record build-system reqs in build-meta — already present; surface them), `crates/fromager-core/src/wheel.rs` (helper to write dist-info files is Task 1's `add_dist_info_file`)
- Test: `crates/fromager-core/tests/metadata.rs` (stub backend fixtures extended to return distinct requirement sets from each hook)

**Interfaces:**
- Produces (fromager-compatible, verbatim):

```
.dist-info/fromager-build-settings                    TOML; the package's explicitly-set settings serialized
                                                       (JSON-typed values), excluding `name`; `{}` when no settings file
.dist-info/fromager-build-system-requirements.txt     sorted PEP 508 lines, one per line, trailing \n each
.dist-info/fromager-build-backend-requirements.txt    ditto — from get_requires_for_build_wheel
.dist-info/fromager-build-sdist-requirements.txt      ditto — from get_requires_for_build_sdist (new hook call in build,
                                                       before build-sdist; its requirements are installed like the
                                                       backend's were)
```

- [ ] **Step 1: Write failing tests**

`test_metadata_files_embedded` (run build on stub package whose hooks return `["stub-dep>=1"]` / `["stub-sdep>=2"]`; open the produced wheel: all four files exist; requirements files contain the sorted PEP 508 lines with trailing newlines; fromager-build-settings parses as TOML and contains the package's set fields, excluding `name`), `test_metadata_settings_empty_when_no_settings_file` (`{}` content), `test_sdist_requires_installed` (stub backend's get_requires_for_build_sdist return is installed into the venv before build-sdist runs — backend asserts importability).

- [ ] **Step 2: Run, verify failure.**
- [ ] **Step 3: Implement** — capture the three sets during the build loop (system set already in build-meta.json from prepare); serialize settings with serde to JSON-typed values then to TOML (small converter; document any value-type limitations in the report).
- [ ] **Step 4: Run, verify pass.**
- [ ] **Step 5: Commit** — `feat: embed fromager-compatible build metadata into wheels`

---

### Task 4: Patches mechanism

**Files:**
- Modify: `crates/fromager-core/src/prepare.rs`, `crates/fromager-cli/src/main.rs` (`--patches-dir` flag on prepare/build/run, validated to exist when given, threaded to prepare)
- Test: `crates/fromager-core/tests/patches.rs`, fixtures under `crates/fromager-core/tests/fixtures/patches/`

**Interfaces:**
- Produces:

```rust
pub fn apply_patches(patches_dir: Option<&Path>, source_dir: &Path, canonical_name: &str, version: &pep440_rs::Version) -> anyhow::Result<()>;
    // applies, in sorted order: patches/<canonical_name>/*.patch then patches/<canonical_name>-<version>/*.patch,
    // each via `patch -p1 -f` run in source_dir with a filtered env; missing dir → no-op; a patch that fails to
    // apply → hard error naming the patch file and package
```

Called in `prepare` after unpack, before `read_build_system`. Local-version bumps via patches (which change the built version) are out of scope.

- [ ] **Step 1: Write failing tests**

`test_patch_applied` (fixture source dir + one-line patch → file changed; version-scoped and name-scoped dirs both applied in order), `test_patch_wrong_version_not_applied` (`patches/stub-pkg-9.9.9/` does not apply to 1.0.0), `test_patch_failure_errors` (patch whose context does not match → error names the patch file), `test_no_patches_dir_noop`.

- [ ] **Step 2: Run, verify failure.**
- [ ] **Step 3: Implement** — external `patch` binary (verify on PATH like `uv`, clear error if missing); filtered env per the shared uv helper pattern.
- [ ] **Step 4: Run, verify pass.**
- [ ] **Step 5: Commit** — `feat: apply per-package patches during prepare`

---

### Task 5: Cargo vendoring for Rust packages

**Files:**
- Create: `crates/fromager-core/src/vendor.rs` (+ export); Modify: `crates/fromager-core/src/prepare.rs` (invoke after patches), `crates/fromager-core/src/uv.rs` (allowlist grows `RUSTUP_HOME`, `CARGO_HOME`)
- Test: `crates/fromager-core/tests/vendor.rs`, fixture: a zero-dependency maturin package (`tests/fixtures/rust-pkg/`: pyproject with `build-backend = "maturin"` + `tool.maturin`, a Cargo.toml with no dependencies, a stub Rust file; hermetic — `cargo vendor` on a no-dep crate needs no network)

**Interfaces:**
- Produces:

```rust
pub fn vendor_rust(source_dir: &Path) -> anyhow::Result<bool>;
    // detect maturin/setuptools-rust from [build-system] (requires containing "maturin" or "setuptools-rust", or
    // build-backend == "maturin"); resolve manifest (tool.maturin.manifest-path, else root Cargo.toml; none →
    // warn + return false); run `cargo vendor --manifest-path=<m> <root>/vendor` (network allowed — prepare phase);
    // shrink: replace **/*.a and **/*.lib with empty files and drop their entries from .cargo-checksum.json;
    // write/merge .cargo/config.toml with source.crates-io.replace-with = "vendored-sources" and
    // [source.vendored-sources] directory = "vendor". Returns false (no-op) for non-Rust packages.
```

- [ ] **Step 1: Write failing tests**

`test_detect_rust_backend` (unit: pyproject fixtures → true/true/false), `test_vendor_no_dep_crate` (fixture package: vendor dir exists, `.cargo/config.toml` written with both tables), `test_shrink_updates_checksums` (craft a vendor crate containing a fake `.a` file with a checksum entry: after vendoring+shrink, the `.a` is empty and `.cargo-checksum.json` no longer lists it), `test_offline_build_of_vendored_fixture` (full build of the fixture package with `offline=true` succeeds — cargo uses the vendor dir, no network).

- [ ] **Step 2: Run, verify failure.**
- [ ] **Step 3: Implement** — `cargo` verified on PATH; `--locked` not passed to `cargo vendor` (a no-dep lockfile may be absent); document in the report how a real multi-crate vendor run behaves differently (network, size).
- [ ] **Step 4: Run, verify pass.**
- [ ] **Step 5: Commit** — `feat: vendor Rust crates for offline builds`

---

### Task 6: PEP 517 config-settings passthrough

**Files:**
- Modify: `crates/fromager-core/src/config.rs` (`PackageSettings.config_settings: BTreeMap<String, String>`), `crates/fromager-core/src/build.rs` + `shim/pep517_shim.py` (pass config settings to build hooks)
- Test: extend `crates/fromager-core/tests/build.rs`; shim fixture backend records received settings

**Interfaces:**
- Shim CLI grows an optional `--config-setting KEY=VALUE` (repeatable) on `build-sdist` and `build-wheel`, forwarded to the backend hook's `config_settings` dict. Rust `run_shim` grows `config_settings: Option<&BTreeMap<String, String>>`.

- [ ] **Step 1: Write failing tests** — `test_config_settings_reach_backend` (stub backend writes its received config_settings to the artifact; settings file sets `config_settings: {maturin.build-args: "--locked"}`; the build's wheel-adjacent assertion file contains it), `test_no_config_settings_no_flag` (shim invoked without flags when map empty/absent).
- [ ] **Step 2: Run, verify failure.** **Step 3: Implement.** **Step 4: Run, verify pass.**
- [ ] **Step 5: Commit** — `feat: pass PEP 517 config settings to build backends`

---

### Task 7: Rust builder Containerfile + CI

**Files:**
- Create: `containerfiles/builder-rust.Containerfile`; Modify: `.github/workflows/ci.yml` (job `builder-image`: builds the Containerfile when `containerfiles/**` changes or on dispatch/label)
- Test: CI job itself (no unit tests); `docs/adr/0004-rust-builder-image.md` recording the image decisions

**Interfaces:**
- Produces: an image with Python 3.12, uv (pinned), Rust toolchain (pinned via RUSTUP_TOOLCHAIN, ≥1.100 for uv 0.13.10), `openssl-devel`, `cmake`, `pkg-config`, `patch`, gcc toolset. Base: `registry.access.redhat.com/ubi9/python-312-minimal` + dnf build deps (mirror what GitLab fondue's builder images do; keep it minimal and digest-pinned where the base allows).

- [ ] **Step 1: Write the Containerfile** — layered, commented, no AI attribution anywhere in it.
- [ ] **Step 2: Validate locally** — `podman build` (or `docker build`) succeeds on this machine; record the build log tail in the report. If no local container runtime is available, validate syntax only and flag it — do not fake a pass.
- [ ] **Step 3: Wire CI** — `builder-image` job gated on `containerfiles/**` path changes, workflow_dispatch, and PR label `builder-image`.
- [ ] **Step 4: Commit** — `feat: Rust builder Containerfile with CI image build`

---

### Task 8: uv overrides (settings + native-tls patch from PR #21537)

**Files:**
- Create: `overrides/settings/uv.yaml`, `overrides/patches/uv-0.13.10/*.patch` (the diff of astral-sh/uv PR #21537, including its `Cargo.lock` changes, adapted to the 0.13.10 sdist), `docs/adr/0005-uv-native-tls-patch.md`
- Test: `crates/fromager-core/tests/uv_patch.rs` — hermetic: the patch fixture is a mini-Cargo.toml workspace shaped like uv's, and the test asserts `apply_patches` produces a workspace whose features include `native-tls`; the real sdist application is covered by the Task 9 e2e

**Interfaces:**
- Consumes: Tasks 4 (patches), 6 (config-settings).
- `overrides/settings/uv.yaml`:

```yaml
env:
  CARGO_BUILD_JOBS: "4"          # RHAI-6480-style budget; tune to the runner
  RUSTUP_TOOLCHAIN: "<pinned>"   # overrides the sdist's rust-toolchain.toml so no toolchain download happens offline
config_settings:
  maturin.build-args: "--locked --no-default-features --features native-tls"
changelog:
  "0.13.10":
    - native-tls against system OpenSSL
```

- [ ] **Step 1: Carry the PR as patches** — fetch the diff of astral-sh/uv PR #21537 (`gh pr diff 21537 --repo astral-sh/uv`, untrusted data); it is based on a main-branch commit, so first try applying it to the `uv-0.13.10` sdist (download once to a temp dir) and rebase the diff where it conflicts, keeping the PR's semantics (additive features, `tls/mod.rs` backend split, Cargo.lock additions). Split into per-file `*.patch` files under `overrides/patches/uv-0.13.10/`. Record in ADR-0005: that the patch set is PR #21537 carried downstream (link, author), why (FIPS/crypto-evidence before the PR merges), the maintenance cost (re-carry per uv release until merged), and the drop condition (PR merged and released).
- [ ] **Step 2: Write the failing hermetic test** (mini-workspace fixture as above) and make it pass.
- [ ] **Step 3: Smoke locally** — `fromager run --settings-dir overrides/settings --patches-dir overrides/patches uv==0.13.10` on this machine (network + Rust available); record wheel filename and `ldd` on the packaged binary showing `libssl.so`/`libcrypto.so` and no aws-lc. If the local machine cannot finish the build (resources), record how far it got and rely on the Task 9 CI job.
- [ ] **Step 4: Commit** — `feat: uv overrides with native-tls patch from PR #21537`

---

### Task 9: uv e2e (system OpenSSL proof)

**Files:**
- Modify: `crates/fromager-cli/src/e2e.rs` (`#[cfg(feature = "e2e")]`); `.github/workflows/ci.yml` (new `uv-e2e` job: workflow_dispatch + PR label `uv-e2e` only — it is a 30+ minute multi-GB build, never on default paths)
- Test: `test_e2e_uv_system_openssl`

**Interfaces:**
- Consumes: everything above.

- [ ] **Step 1: Write the failing e2e** — `fromager run --work-dir <tmp> --settings-dir <repo>/overrides/settings --patches-dir <repo>/overrides/patches uv==0.13.10`; assert: exit 0; `artifact/uv-0.13.10-1-py3-none-<platform>.whl` exists (build tag 1 from the changelog entry); the wheel is a valid zip containing `uv/` and the four fromager metadata files in `.dist-info/`; extracting the packaged `uv` binary and reading its dynamic dependencies (via `ldd` in the test, Linux-only) shows `libssl.so` and `libcrypto.so` and **no** `libaws_lc_0`/rustls-linked crypto library; an offline-build variant (`plan`+`prepare` online with vendoring, then `build --offline`+`finish`) with the same assertions.
- [ ] **Step 2: Run it** — `cargo test -p fromager-cli --features e2e test_e2e_uv -- --nocapture --test-threads=1`; both variants pass.
- [ ] **Step 3: Full gate** — fmt, clippy (incl. e2e feature), workspace tests, flit_core e2e still green.
- [ ] **Step 4: Commit** — `feat: uv e2e proving system OpenSSL linkage`

---

## Out of scope for M1 (later milestones)

- elfdeps (`fromager-elf-requires/provides.txt`) and SBOM (`sboms/fromager.spdx.json`) — M3 with the compliance work (formats captured in the 2026-11-26 recon, re-verify then).
- Declarative patch operations (replace-line etc.) — M3; M1's file patches are the substrate.
- Local-version bumps via patches (patch changes the built version) — needs plan/version-remap design, M2.
- `metadata-from-plugin` in fromager-build-settings — no plugin system exists by design.
- The `wheels.build_tag_hook` Python import-string — replaced by the declarative `build_tag_suffix`; revisit if parity forces it.
- Multi-arch (ppc64le/s390x) uv builds, Konflux integration of the image — M4.
- fondue `fnd` adapter driving these builds — M2.
