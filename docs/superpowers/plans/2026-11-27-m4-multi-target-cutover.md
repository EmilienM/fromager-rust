# fromager-rust M4: Multi-target and cutover

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build for multiple Python interpreter targets in one run (cp312 primary, cp314 next), make the artifact Konflux-release-ready (the OCI/SBOM contract), land the M3-carried hardening (elfdeps version sections, provider-aware planning, GitHub auth, blob netrc), and deliver the settings-corpus migration tool plus the prepared (never-pushed) fondue Konflux wiring.

**Architecture:** A `PyTarget` (parsed from `cp312`/`cp314t` strings) becomes a first-class axis: per-target sub-plan resolution (markers, Requires-Python, wheel-tag compatibility), per-target venvs (`uv venv --python <target>`), primary-first builds with tag-based reuse (a pure or abi3 wheel serves later targets), per-target skip reporting. The release contract gets a local `oras` artifact assembly + SBOM PURL validation and a configurable SBOM filename (tracking RHAI-59253). The migration tool is a `fromager settings migrate` subcommand — idempotent, emitting through the settings model (the `migrate-config` precedent). Konflux-side changes live in fondue as a prepared branch.

**Tech Stack:** existing workspace; `oras` CLI as an optional dev/e2e dependency (never a crate dependency). No new crate dependencies.

**Spec:** `docs/superpowers/specs/2026-11-25-fromager-rust-design.md`

## Decisions flagged for Emilien (none block the plan; recorded in ADR-0008/0009)

1. **Multi-target declarations follow PR #1482's settled semantics with our answers to the open questions**: targets declared as `cpXY[t]` tag strings (CLI `--target` repeatable, plus `settings.targets`); the FIRST declared target is primary and required; later targets default optional (`--target cp314:required` syntax for required); optional-target skips exit 3 (the existing best-effort code) with each skip named in the report. Rationale: tags name version+threading unambiguously (the proposal's own suggestion); first-is-primary is the least surprising; skip-as-soft-failure matches our exit-code scheme. Divergences documented in ADR-0008.
2. **SBOM filename becomes a setting** (`sbom.filename`, default `fromager.spdx.json`) with the release contract asserting a `pkg:pypi/` PURL — the extract-py-artifacts requirement. We do NOT emit `redhat.spdx.json` by default: that's Fondue ADR-0025 territory and RHAI-59253/PR 1232 is heading the other way (falling back to fromager's name). The setting exists so a fondue config can flip it if PR 1232 stalls.
3. **Konflux-side work is prepared-never-pushed** (R10): a second fondue branch with (a) the merged builder Containerfile (fnd + python + git + uv + the fromager-rust release binary + `ENV FONDUE_FROMAGER`), (b) `package-set` parameterization of the two hardcoded task scripts. Emilien reviews/pushes both fondue branches together.
4. **The fromager-rust binary pinning story in the fondue image**: `COPY` a digest-pinned release artifact (built by fromager-rust's own CI as a release workflow output). We add the release workflow (goreleaser-style tarball + sha256, not a container) — the fondue Containerfile branch references it.
5. **Migration tool placement**: a fromager subcommand (`fromager settings migrate`), idempotent, run post-sync in fondue (design (a) from the recon: re-derive on every sync; verbatim import stays the source of truth). NOT a fnd command — it's builder-domain tooling, and fnd's R10 surface stays untouched.

## Global Constraints

- Commits: conventional commits, `git commit -s` (DCO), never any AI attribution trailer.
- `cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings` (plus `-p fromager-cli --features e2e`) pass before every commit.
- Hermetic tests: no network. The multi-target e2e MAY use uv-managed Python downloads (network, feature-gated). The controller runs the FULL e2e at final review with `TMPDIR` on `/home`.
- Parity authorities: PR #1482's settled semantics + PR #1483's `wheel_tags` tests (2026-11-26 recon); the release path's extract-py-artifacts contract (2026-11-26 Konflux recon); the corpus quantification (2026-11-26 migration recon).
- No new crate dependencies. `oras` used only as an external CLI in e2e/tests where installed; tests skip gracefully when absent.
- Parity output shapes (graph.json/build-order.json/plan.lock) change only additively (a `target` field where the proposal requires the target recorded).

## Review Focus

1. **Target leakage**: one target's marker evaluation, Requires-Python, or venv contaminating another's (a cp314 venv used for a cp312 build). Task 3.
2. **Reuse correctness**: an additional target must NOT reuse a primary wheel whose tags don't serve it (cp312 wheel for cp314 — only abi3/pure serve both; cp314t never served by cp312). Task 4.
3. **Migration idempotence + safety**: running the migration twice is a no-op; a partial conversion is a hard error (the mutual-exclusivity invariant); emitted YAML round-trips through the model. Task 9.
4. **Artifact contract**: the OCI artifact's wheels all carry a dist-info SBOM with a `pkg:pypi/` PURL; artifact-type `application/vnd.python.wheels`. Task 10.
5. **Version-section digests**: elfdeps output changes once .gnu.version_r is parsed — existing wheels' files differ; tests must pin the NEW expected output with GLIBC_* versions. Task 6.

---

### Task 1: `PyTarget` and wheel-tag machinery

**Files:** New `crates/fromager-core/src/pytarget.rs`; test `tests/pytarget.rs`.
- `PyTarget::parse("cp314")` / `("cp314t")` → `{ version: (3,14), free_threaded: bool }` (PR #1483's `parse_cpython_tag` semantics; errors on pp/cpython/314t forms). `Display` round-trips.
- `target_tags(target, platforms) -> Vec<WheelTag>` — the port of `cpython_target_tags`: interpreter tags first (`cpXY[t]-cpXY[t]-<plat>`), then `abi3` (GIL) / `abi3t` (free-threaded, PEP 803) fallbacks, then `py3-none-*`. A `WheelTag { python, abi, platform }` type with serde. The compatibility predicate `serves(target, wheel_tags) -> bool` (tag-set intersection; a `cp315-abi3.abi3t` multi-ABI wheel serves both modes — the compressed-tag case: parse dot-split tag sets).
- Tests mirroring PR #1483's: sys_tags equivalence for the default target, abi exclusivity (GIL gets abi3 never abi3t; FT the reverse), the 3.15 multi-ABI case, parse errors.
- Commit: `feat: python target tags`

### Task 2: Target axis in planning

**Files:** Modify `plan.rs`, `cooldown.rs` (marker env), `config.rs` (`targets: Vec<String>`, default `["cp312"]`), CLI (`--target` repeatable overriding settings; `:required` suffix parsing).
- Resolve runs PER TARGET: marker evaluation (`python_version`, `implementation_name` etc. per target — the M0 marker_environment generalized), Requires-Python filtering, wheel-tag candidate compatibility (the prebuilt selector's tag scoring already exists — parameterize on the target set). The plan carries `target` per package set: plan.lock gains a top-level `targets: [..]` list and per-package entries stay shared EXCEPT where targets diverge (a dep resolved differently per target gets `name==version@cp314`-style distinct entries — the graph key extension, additive).
- Sub-plan resolution per (pin, target); shared deps dedupe across targets when identical.
- Commit: `feat: per-target resolution`

### Task 3: Per-target build environments

**Files:** Modify `prepare.rs`/`build.rs`/`uv.rs`.
- Venvs: `work/venvs/<name>-<version>-<target>/` via `uv venv --python <target.version>[t]` (uv understands `--python 3.14t`? verify; else `--python cp314t` or the free-threaded specifier uv documents — implementer verifies against local uv and documents). `UV_PYTHON` per target. The marker/Requires-Python used at build-dep discovery matches the target (Review Focus 1: a per-target context struct threaded through, no globals).
- Build dirs already embed version+abi — extend the suffix with the target tag.
- Commit: `feat: per-target build environments`

### Task 4: Primary-first builds with tag-based reuse

**Files:** Modify `build.rs`/`scheduler.rs`.
- Build the primary target fully; for each additional target, a package builds only if no already-built wheel `serves(target, ...)` (Review Focus 2: cp314 never reuses a cp312-specific wheel; pure py3-none-any and abi3 DO). Reused wheels are recorded per-target in build-order (additive `target` field) and provenance.
- Optional targets: a distribution that fails to build (or whose Requires-Python excludes it — that's a SKIP not a failure) is skipped with a named report line; dependents of a skip skip too (the M2 failure-semantics closure, target-scoped). Required targets hard-fail. Exit 3 on optional skips.
- Commit: `feat: primary-first multi-target builds`

### Task 5: Artifact and metadata target recording

**Files:** Modify `finish.rs`, `sbom.rs`, `provenance.rs`.
- All targets' wheels land in one artifact dir (distinguished by filename tags — the proposal's "distinguishable" requirement); build-order/provenance/SBOM record the target per wheel (SBOM: a `target` property or annotation on the wheel package entry; fromager's proposal says "Reports, the SBOM, and logs record the target").
- Commit: `feat: record build targets in artifacts`

### Task 6: elfdeps GNU version sections (M4 hard gate)

**Files:** Modify `elfdeps.rs`.
- Parse `.gnu.version_r` (requirements: DT_NEEDED index → version string via the verneed/vernaux tables) and `.gnu.version_d` (provides: the defined version). SOInfo gains real versions: `libc.so.6(GLIBC_2.34)(64bit)`. Match Python elfdeps' output (the recon's exact strings).
- Update the pinned tests to versioned expectations; new fixtures with verneed entries (crafted bytes, readelf-validated in dev).
- Commit: `feat: elfdeps symbol version sections`

### Task 7: Carried security/CI hardening

**Files:** Modify `tag.rs` (GITHUB_TOKEN/`GH_TOKEN` env → Authorization header on GitHub API requests; test with a mock asserting the header), `prepare.rs`/`netrc.rs` (blob downloads: match netrc credentials to the BLOB URL's host — never blanket-attach the cache page's entry; a cache page may reference third-party hosts), `index.rs` as needed.
- Commit: `feat: github token auth and host-scoped blob credentials`

### Task 8: Provider-aware planning (transitive provider settings)

**Files:** Modify `plan.rs`/`source.rs`.
- At plan time, EVERY resolved package (not just top-level pins) consults its per-package settings: a transitive requirement whose package has provider settings resolves through the provider (git tags/download template) instead of the PyPI sdist URL; `include_sdists`/`include_wheels`/`ignore_platform` feed candidate visibility for provider resolution. This subsumes the M3 limitation (ADR-0007's paragraph gets updated: the workaround is no longer needed) and the git-pin transitive-deps note (deps of git packages... scope: the git package's OWN deps still come from its empty requires — this task covers transitive-INTO-provider, not provider-package transitive-out; document precisely).
- Commit: `feat: provider-aware transitive resolution`

### Task 9: Settings migration tool

**Files:** New `crates/fromager-core/src/migrate.rs` + CLI `fromager settings migrate [--dry-run] [--write] DIR`; tests with corpus fixtures.
- Idempotent legacy→new conversion per the recon's mapping: `download_source`+`resolver_dist` → `pypi-download`/`gitlab-tag-download`/`gitlab-tag-git` profiles (URL-shape classification: gitlab mirror + `-/archive/` → tag-download; gitlab mirror + plain template → pypi-download with the URL; the settings-templated `${version}` normalizes), `pre_built`+`wheel_server_url` variants → `pypi-prebuilt` with `index_url`, patch-dir symlinks → explicit multi-version dirs (copies), `project_override` → `patch:` ops (the Task 7 mapping inverted), everything else passes through.
- Output emitted through the settings model (schema-valid by construction — the `migrate-config` precedent); a dry-run report: converted files, pass-through files, and the hook-retention list (packages whose plugins keep provider hooks → must use `hook-sdist`/`hook-prebuilt` or stay legacy — the mutual-exclusivity invariant makes partial conversion a hard error, surfaced per file).
- Idempotence: a second run on converted output is a byte-level no-op.
- Tests: fixtures sampled from the real corpus (cupy, habana, tensorflow_cpu, a plain file, an already-converted file); the e2e-tagged full-corpus run (feature-gated, reads ~/git/gitlab.com/redhat/rhel-ai/wheels/fondue when present) asserting 100% parse + a conversion count matching the recon's numbers (±sync drift).
- Commit: `feat: settings migration tool`

### Task 10: Release-artifact contract

**Files:** New `crates/fromager-core/src/artifact.rs` (OCI artifact assembly via the `oras` CLI when present: top-level wheels/sdists as blobs, artifact-type `application/vnd.python.wheels`), `sbom.rs` (the `filename` setting + the `pkg:pypi/` PURL assertion on every wheel), CLI (`fromager finish --oci-artifact` or a `publish-artifact` subcommand — pick, document).
- Tests: hermetic — the PURL/SBOM-filename assertions on built wheels; the oras assembly gated on the binary's presence (skip with a notice otherwise); an e2e running oras push/pull round-trip and re-verifying the pulled tree.
- Commit: `feat: oci wheel artifact assembly`

### Task 11: Konflux wiring (prepared, never pushed)

**Files:** In fondue (his clone, branch `fromager-rust-konflux` off origin/main, NEVER pushed): (a) `containerfiles/fromager-rust.Containerfile` — the merge of our validated builder-rust image with fnd/python/git/uv + `COPY` the digest-pinned release binary + `ENV FONDUE_FROMAGER=/usr/local/bin/fromager-rust`; (b) `.tekton/` parameterization: `package-set` pipeline param replacing the hardcoded `universal` in build-wheels/find-missing scripts; (c) `konflux/component-compiled.yaml` + ImageRepository + PipelineRuns for the second set (per the recon's five-step list). In fromager-rust: the release workflow (`.github/workflows/release.yml` — tag-triggered, builds the static binary, tarball+sha256 as release assets; goreleaser NOT needed, plain cargo build + tar) and ADR-0008/0009 (multi-target decisions; the Konflux contract, pinning story, the RHAI-59253 tracking note, the 2026-12-31 EC expiry warning).
- Local validation: podman-build the merged Containerfile (binary from a local release build); a local end-to-end of `FONDUE_FROMAGER=... fnd build universal flit_core==4.2.0 --mode native` inside the built image (podman run).
- Commit (fromager-rust only): `feat: release workflow and konflux wiring docs`

### Task 12: e2e — multi-target and migration

**Files:** `e2e.rs` (feature-gated), CI (`rust-e2e` gains the multi-target test; a new gated `migration` job or fold into test).
- `test_e2e_multi_target`: a compiled package (maturin or a small c-extension — flit_core is pure; use maturin which we already build) built for cp312 + cp314 in one run: both wheels in the artifact, tags correct, the cp314 build only happening for the compiled package (pure deps built once), provenance records both targets. Requires a 3.14 interpreter: uv-managed download allowed here (document the network need; skip with a notice if unavailable AND no system 3.14).
- `test_e2e_migration_corpus`: the feature-gated full-corpus migration run (Task 9's e2e).
- The controller runs the FULL suite (all prior e2e + these) at final review.
- Commit: `feat: multi-target and migration e2e`

---

## Out of scope for M4

- Free-threaded (cp314t) BUILDS: the machinery supports the tag (parsing, abi3t compatibility, target plumbing) but no e2e builds a cp314t wheel (no free-threaded interpreter provisioning; uv support unverified) — M5/when the platform demands it.
- Cross-OS/arch/libc compilation; interpreter management (fromager's non-goals too).
- The fondue PRs themselves (R10 — prepared only).
- Prod-release configuration (RHAI-23043's EC exception work is fondue/RelEng domain; we ship the contract-valid artifact).
- `fnd sync` integration of the migration (fondue-side; the tool is standalone-idempotent so it slots in later).
- The uv system-OpenSSL build (still watching PR #21537).
