# fromager-rust M3: Providers and supply chain

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Source-provider profiles beyond PyPI (git tags, downloads, prebuilt, not-available) plus the legacy settings surface the real fondue corpus uses, release cooldown, declarative patch operations, elfdeps/SBOM metadata, and phase-1 digest lineage — closing the supply-chain scope of the design.

**Architecture:** A `SourceResolver` config model (discriminated union on `provider:`) with per-variant override selects how a package's source is acquired: PyPI sdist (existing), prebuilt wheel, URL-template download, or a git tag (checkout or archive) from GitHub/GitLab. A legacy-settings adapter maps `download_source`/`resolver_dist`/`pre_built`/`wheel_server_url` onto the same machinery so the current fondue corpus works unchanged. Cooldown (min-release-age) becomes a provider-level candidate filter with the `==`-pin exemption and fail-closed semantics. Declarative `patch:` operations run at two steps (sdist prepare, dist-info metadata). elfdeps and SPDX 2.3 SBOM join the wheel metadata. Digest lineage phase-1 records source/tree/sdist/wheel digests into a per-run provenance index referenced from build-order.

**Tech Stack:** existing workspace; `git2` or the `git` CLI as subprocess for clones (prefer the CLI — no new dependencies; git is already a build-env prerequisite). No new dependencies.

**Spec:** `docs/superpowers/specs/2026-11-25-fromager-rust-design.md`

## Scope rulings (overridable — recorded here, flagged in the close-out report)

1. **Legacy settings surface is IN** (was implicit): the new fondue repo's 288 settings files are 100% legacy (`download_source`/`resolver_dist`/`pre_built`/`wheel_server_url`); the adapter is useless against the real corpus without it. Cost: schema surface + mapping tests.
2. **Deferred: `hook-sdist`/`hook-prebuilt` profiles** — they are Python-plugin contracts; our design's escape hatch is subprocess hooks, and no fondue-universal package needs them. Revisit if the corpus demands it.
3. **Deferred: `versionmap-git`** — proposed upstream but not shipped in fromager's union; implement when upstream ships it.
4. **Deferred: `pypi-git`** (PyPI version → string-template git tag) — the gitlab/github tag profiles cover the mirror corpus; add when a real package needs it.
5. **Digest lineage is phase-1 simplified**: digests + a `provenance-index.json` keyed by `name==version` with one lineage per build (inputs/transformations-lite/outputs), referenced from build-order entries — NOT the full five-record PR #1310 model (whose prerequisite, build-from-downstream-sdist, upstream hasn't done either). Full model when upstream lands it.
6. **elfdeps is a Rust reimplementation** with semantically equivalent output (soname filter, requires-minus-provides), not bit-identical.

## Global Constraints

- Commits: conventional commits, `git commit --s` (DCO), never any AI attribution trailer.
- `cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings` (plus `-p fromager-cli --features e2e`) pass before every commit.
- Hermetic tests: no network. Git-sourced tests use local bare repos (`file://` or path clones); GitHub/GitLab API tests use local HTTP mocks of the tags endpoints; e2e behind the `e2e` feature (and the controller runs the FULL e2e at final review, with `TMPDIR` on `/home`).
- Parity authority: the 2026-11-26 M3 recon (fromager source + proposals) — exact field names, YAML shapes, cooldown semantics, patch-op shapes (`op:` discriminator per PR #1050), elfdeps/SBOM file formats.
- Provider resolution/download split: only version + URL survive between resolve and download (fromager's `AbstractResolver` contract) — download URLs must be self-contained.
- No new dependencies.
- The M2 carried items (cache-filename hardening, reqwest netrc, prerelease filtering in constraints, non-planned build-env warning, TMPDIR dev-doc note) land in this milestone (Task 12).

## Review Focus

1. **Cooldown bypass**: a malicious package pinning its own transitive dep with `==` must NOT bypass cooldown (only top-level user pins are exempt; wildcards/compound specifiers aren't). Task 6.
2. **Fail-closed**: a timestamp-capable provider with missing upload_time must block, not pass. Task 6.
3. **Git URL injection**: tag names and project URLs flow into `git clone`/API URLs — no shell interpolation, no URL injection; matcher regexes are config, not code. Task 3.
4. **Tarball-not-sdist confusion**: `download_kind: tarball` archives must not be treated as installable sdists downstream. Task 4.
5. **Prebuilt wheel trust**: downloaded prebuilt wheels must be digest-verified where the index provides hashes and METADATA-validated before staging. Task 2.
6. **Patch-op blast radius**: `ignore_missing` must not swallow real failures; `when_version` must exclude correctly. Task 7.

---

### Task 1: Source resolver framework

**Files:** New `crates/fromager-core/src/source.rs`; Modify `config.rs` (variant-level `source:`, exclusivity rules), `prepare.rs` (acquire via resolver, dispatch on download kind), CLI (`--variant` flag, default from settings).
- Model: `SourceResolver` discriminated union on `provider:` — `pypi-sdist` (default; current behavior), `pypi-prebuilt`, `pypi-download`, `github-tag-git`, `github-tag-download`, `gitlab-tag-git`, `gitlab-tag-download`, `not-available`. Common fields: `build_sdist: pep517|tarball` (default pep517 for git, tarball for pypi-sdist/download — per recon), `min_release_age: Option<u32>`. Git profiles: `project_url` (https, no `.git` suffix, GitHub = exactly org/repo), `matcher` (regex string with exactly one capture group, default `^(v?\d.*)$`). Download profiles: `download_url` (required, must contain `{version}`), `download_kind: sdist|tarball`.
- `DownloadedSource { path, kind: sdist|tarball|prebuilt_wheel|git_checkout }`; resolution returns (version, self-contained download URL); prepare dispatches: archive kinds → unpack (existing), `git_checkout` → clone/checkout (Task 3), `prebuilt_wheel` → stage as build-ready wheel (Task 2's path).
- Variant-level `source:` under `variants: {<variant>: {source: ...}}`, package-level `source:`, package-level wins? — fromager: variant-level first, then package-level. Match that.
- Tests: config parsing (all profiles, exclusivity errors mixing `source:` with legacy fields — Task 2 defines legacy), variant-over-package precedence, default provider behavior unchanged.
- Commit: `feat: source resolver framework`

### Task 2: Legacy settings surface + prebuilt wheels

**Files:** Modify `config.rs` (legacy fields on PackageSettings/variants: `download_source {url, destination_filename}`, `resolver_dist {sdist_server_url, include_sdists, include_wheels, min_release_age}`, `pre_built: bool`, `wheel_server_url`), `source.rs` (legacy → provider mapping), `build.rs`/`finish.rs` (prebuilt wheels flow: resolved prebuilt → downloaded+staged → collected as the package's wheel; `pre_built` in graph/build-order; no build, no sdist).
- Mapping: `download_source.url` + `resolver_dist` → a pypi-download-equivalent provider (version resolution from the configured index; the URL template downloads); `pre_built: true`/`wheel_server_url` → pypi-prebuilt against that index.
- Prebuilt path: select wheel from index (canonical name + exact version + platform-compatible tags via our existing wheel filename parser), download with digest verification (index hashes), validate `.dist-info/METADATA` presence, stage into the flat index; build-order entry `prebuilt: true`, `source_url_type: "prebuilt"`; graph node `pre_built: true`.
- Tests: legacy YAML fixtures (use real shapes from the fondue corpus: cupy-style download_source, habana-style pre_built), prebuilt selection (right wheel among many platforms), METADATA validation, graph/build-order parity fields.
- Commit: `feat: legacy settings surface and prebuilt wheel resolution`

### Task 3: GitHub/GitLab tag providers

**Files:** Modify `source.rs`, new tag-listing client (HTTP GET, Link-header pagination, local-mock tests), git clone via `git` CLI subprocess (blobless: `clone --filter=blob:none --no-checkout`, checkout ref, `submodule update --init --recursive --filter=blob:none --jobs=4` — always, no knobs).
- Tag listing: GitHub `GET {api}/repos/{org}/{repo}/tags` (api = `https://api.github.com`), GitLab `GET {server}/api/v4/projects/{urlencoded path}/repository/tags`; per tag: name, commit SHA; GitLab also `created_at` (upload_time source). Matcher: config regex, one capture group, `re.match` semantics → PEP 440 version; non-matching tags skipped.
- Downloads: `-download` profiles fetch the tag archive (GitHub `tarball_url` from the API response; GitLab `{server}/{path}/-/archive/{tag}/{name}-{tag}.tar.gz`), saved as `{name}-{version}.tar.gz` (never trust URL filenames); `-git` profiles produce `git+{project_url}@{tagname}` URLs and clone at checkout time (reuse existing checkout if same origin+ref+clean).
- GitLab upload_time → candidate timestamps (cooldown support); GitHub has none (provider `supports_upload_time: false`).
- Tests (hermetic): local bare repos with tagged commits for clone/checkout/submodules; local HTTP mocks for both tags APIs (pagination, matcher filtering, tarball download); URL-injection attempts (tag names with special characters) rejected.
- Commit: `feat: github and gitlab tag providers`

### Task 4: pypi-download and not-available

**Files:** Modify `source.rs` (pypi-download: URL template `{version}` substitution — also support `{version.major}`/`{version.minor}` f-string forms per recon — with URL-encoding; download_kind sdist vs tarball; not-available: hard error naming the package).
- Tests: template substitution forms, tarball kind never enters the sdist-install path (Review Focus 4), not-available errors.
- Commit: `feat: url-template download and not-available providers`

### Task 5: Build-sdist strategies

**Files:** Modify `build.rs`/`source.rs` (`build_sdist: pep517|tarball`): `tarball` = reproducible re-tar of the prepared tree (sorted entries, fixed mtime/owner — match fromager's `default_build_sdist` reproducibility rules), `pep517` = existing hook path.
- Tests: tarball strategy produces a valid tar.gz of the prepared tree with reproducible bytes across two runs; pep517 unchanged.
- Commit: `feat: build-sdist strategies`

### Task 6: Release cooldown

**Files:** Modify `source.rs`/`index.rs` (candidate filter), CLI (`--min-release-age` global), `config.rs` (per-package `min_release_age` on source + legacy resolver_dist), list-versions (real cooldown statuses).
- Policy (recon-verified): effective cooldown = top-level `==` pin (exactly one specifier, operator `==`, no wildcard) bypasses → else per-package `source.min_release_age` (None=inherit, 0=disable, N=override) → else legacy `resolver_dist.min_release_age` → else global. Blocked iff `upload_time > bootstrap_time - min_age` (bootstrap_time fixed at run start). Missing upload_time: provider supports timestamps → BLOCKED (fail-closed); doesn't → warn-once-per-package + skip check. PyPI provider supports timestamps only for `pypi.org` host; localhost indexes exempt. list-versions statuses: ""/skipped/blocked/available per the recon.
- Tests: every precedence rung; the transitive `==` non-exemption (Review Focus 1); fail-closed (Review Focus 2); wildcard/compound non-exemption; localhost carve-out; list-versions status wiring.
- Commit: `feat: release cooldown with pin exemption`

### Task 7: Declarative patch operations

**Files:** New `crates/fromager-core/src/patchops.rs`; Modify `config.rs` (`patch:` array on PackageSettings), `prepare.rs` (sdist step: after file patches, before vendoring), `build.rs` (dist-info-metadata step at wheel assembly).
- Ops (discriminated on `op:`, PR #1050 shape): `replace-line {files, search, replace}`, `delete-line {files, search}`, `pyproject-build-system {update_build_requires, remove_build_requires, requires_external}` (reuses a toml-editing helper), `fix-pkg-info {metadata_version}`, `pin-requires-dist-to-constraint {requirements}` (pins requires-dist in METADATA to the active constraints). Common: `title`, `when_version` (specifier set — skip when not containing), `ignore_missing` (no-effect → error unless set).
- Tests: each op's effect + ignore_missing/when_version semantics (Review Focus 6); sdist vs dist-info step routing.
- Commit: `feat: declarative patch operations`

### Task 8: elfdeps

**Files:** New `crates/fromager-core/src/elfdeps.rs`; Modify `build.rs` (Linux + platform-tagged wheels only: `.dist-info/fromager-elf-requires.txt` / `fromager-elf-provides.txt`, sorted, only when non-empty).
- Rust reimplementation of `elfdeps.analyze_dirtree(filter_soname=true)`: walk platlib files, parse ELF dynamic section (DT_NEEDED → requires, DT_SONAME → provides; the `soinfo` string format matches fromager's `SOInfo` Display — name(version? arch?) — verify against the Python lib's format and pin with fixtures), requires-minus-provides output.
- Tests: ELF fixtures (small real .so files or crafted minimal ELF binaries) with known NEEDED/SONAME; skip on non-Linux.
- Commit: `feat: elfdeps metadata`

### Task 9: SBOM

**Files:** New `crates/fromager-core/src/sbom.rs`; Modify `config.rs` (consume the accepted `sbom:` settings — supplier, namespace, creators, repository_url), `build.rs` (`.dist-info/sboms/fromager.spdx.json`, SPDX 2.3 JSON, indent 2; merge pre-existing `.dist-info/sboms/*.json` CycloneDX docs (maturin's `rust.cyclonedx.json`) preserving originals; license fields from METADATA with LicenseRef- for non-SPDX values).
- Tests: SPDX document shape (spdxVersion, creator Tool: fromager-<version>, documentNamespace, DESCRIBES/GENERATED_FROM, purl externalRefs), license derivation cases (SPDX id, LicenseRef + hasExtractedLicensingInfos, NOASSERTION), CycloneDX merge preserves the original file.
- Commit: `feat: SPDX SBOM metadata`

### Task 10: Digest lineage phase-1

**Files:** New `crates/fromager-core/src/provenance.rs`; Modify `prepare.rs`/`build.rs`/`finish.rs`.
- Record per build: upstream archive identity (url + sha256 — expected from index where available, observed always), prepared-tree sha256 (deterministic walk), built sdist sha256, wheel sha256; transformations as a simple ordered list of labels (`unpack`, `patch:<n>`, `vendor`, `repack`); write `work-dir/provenance-index.json` (`{schema_version: 1, builds: {"name==version": [lineage]}}`) atomically; build-order entries gain `artifact_sha256` and the graph keeps `download_url` (already present).
- Tests: index written per build, digests match independently computed values, multiple lineages per key on multi-version runs.
- Commit: `feat: digest lineage capture`

### Task 11: Carried smalls from M2

**Files:** `build.rs` (cache-filename hardening: join only `Path::file_name()`, reject separators; non-planned build-env resolution warning), `fndcompat.rs`/`index.rs` (reqwest netrc: parse `NETRC` for the cache gate's host, send basic auth — or, if netrc parsing is nontrivial without a new dep, implement the minimal netrc parser, ~60 lines), `constraints.rs` (prerelease filtering: exclude prereleases from satisfying consumer specifiers unless the specifier itself allows them — match packaging's SpecifierSet semantics via pep440_rs's prerelease handling), docs (TMPDIR note in README/CLAUDE.md).
- Tests per item. Commit: `fix: M2 follow-ups — cache hardening, netrc, prerelease filtering`

### Task 13: Corpus compatibility (added from the Task 2 review; execute BEFORE Task 12)

**Files:** Modify `config.rs` (accept the remaining corpus fields), `plan.rs` (wheel-only tolerance, per-package index override), `prepare.rs` (build_dir root selection; archive-name recording), `finish.rs` (sdist collection via recorded names), `build.rs`/`scheduler.rs` as needed (exclusive_build mapping), ADR-0007 note.
- Parse-accept with warnings, per the review's split: `annotations` (free-form passthrough, never consumed), `build_dir` (parse now; CONSUME: the prepared source root becomes `<unpacked>/<build_dir>` for pyproject/backend operations — verify against fromager's `pbi.build_dir`), `project_override` (reserved field; Task 7's `pyproject-build-system` op is its successor — warn that it is not applied until then), `build_options.exclusive_build` (parse on PackageBuildOptions; map to the heavy lane with a warning that full exclusivity is approximated).
- Plan-stage prebuilt tolerance: a package whose effective variant is prebuilt (`pre_built: true` or a prebuilt `source:`/`wheel_server_url`) may be wheel-only in uv.lock — take name+version from the wheel entry instead of erroring on the missing sdist; the variant's `wheel_server_url` (and legacy `sdist_server_url`) feed the plan stage's index set for that package's resolution so private-wheel-server packages resolve.
- Finish sdist collection: record the downloaded archive's actual filename in build-meta during prepare; `copy_sdists` accepts the recorded name (fixes cross-name `destination_filename`, e.g. tensorflow).
- Tests: a full pipeline test (plan→prepare→build→finish) for a prebuilt-only package against a local wheel-only index (the gap the review found — no pipeline test exists); a settings file carrying all four corpus fields loads and warns; the tensorflow-style renamed archive collects; build_dir redirects the source root.

---

### Task 12: e2e — git-sourced, prebuilt, and cooldown flows

**Files:** `crates/fromager-cli/src/e2e.rs` (feature-gated); CI (`rust-e2e` job gains the new e2e or a new gated job).
- `test_e2e_github_tag`: a real small GitHub repo with tagged releases (fromager's e2e uses `python-wheel-build/stevedore-test-repo` — verify it exists/has tags; else pick a tiny pinned repo) built via `github-tag-download`, with build tag and metadata assertions.
- `test_e2e_prebuilt`: a prebuilt wheel resolved from PyPI itself (e.g. a pure wheel-only package via `pypi-prebuilt`) flowing through bootstrap to the artifact dir.
- `test_e2e_cooldown`: `--min-release-age 3650` blocks a recent flit_core release with the actionable error; `==` pin of the same version bypasses.
- Controller runs the FULL e2e (flit_core, maturin, fnd-bootstrap, new) at final review with `TMPDIR` on `/home`.
- Commit: `feat: provider, prebuilt, and cooldown e2e`

---

## Out of scope for M3

- `hook-sdist`/`hook-prebuilt` profiles (subprocess escape hatch covers the gap; revisit on corpus demand).
- `versionmap-git`, `pypi-git` (deferred per scope rulings 3-4).
- The full PR #1310 lineage model (five record types, verification phases, PublicationRecord) — phase-1 simplified only.
- `bootstrap-stack.json`, bulk mode, cp314 multi-target, Konflux integration (M4).
- The variant-plumbing team decision (blocked on fondue; tracked).
- GitHub release-based upload_time (upstream's Phase 3 idea).
