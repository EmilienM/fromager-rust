# fromager-rust M2: Parallel scheduling and output parity

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make fromager-rust drivable by fnd unchanged: fromager-parity `graph.json`/`build-order.json`/`constraints.txt`, a parallel scheduler with role-based failure semantics, multi-pin invocations, the `list-versions` command, and an fnd-compat `bootstrap` surface — plus the prepared (not pushed) one-line fondue adapter.

**Architecture:** The graph becomes fromager's keyed-map shape with build-dependency edges captured during prepare/build, which is also what the scheduler dispatches on. The build loop moves from sequential to a Tokio continuous-dispatch scheduler with a heavy-build lane and role-based failure handling. A new `fnd-compat` layer maps fnd's exact invocation (global flags, `bootstrap` subcommand, cwd-relative layout, remote wheel-cache gate) onto the four stages. `list-versions` reuses the PEP 691 client. The fondue change is prepared as a branch in the fondue clone for Emilien's R10 review, never pushed by this process.

**Tech Stack:** existing workspace; no new dependencies.

**Spec:** `docs/superpowers/specs/2026-11-25-fromager-rust-design.md`

## Decisions flagged for Emilien (none block Tasks 1-7)

1. **Adapter seam**: a one-line `FONDUE_FROMAGER` env override for argv[0] in fondue's `fromager_command()` (src/fondue/fromager.py:98), prepared as a branch in ~/git/github.com/red-hat-data-services/fondue for your review — R10 requires a human to approve it, so this process never pushes it. Alternatives rejected: forking fondue (drift); a bigger strategy abstraction (unnecessary for a one-binary swap).
2. **list-versions cooldown**: M2 emits the real `upload_time` and `cooldown: ""` (fromager's no-cooldown-configured behavior); the min-release-age policy lands in M3 with the supply-chain work. fnd check-updates treats "" as eligible, which is correct for a no-cooldown configuration.
3. **Exit codes** (our CLI, superset of fromager's contract): 0 success; 1 hard failure; 2 usage; 3 best-effort mode completed with recorded failures (fromager uses 0 + partial-failures.json there; we make it visible — fnd only checks nonzero either way).
4. **build-order.json** matches fromager's current writer fields exactly (`req`, `constraint` as `""`, `dist`, `version`, `prebuilt`, `source_url`, `source_url_type`, conditional `source_provider`) and keeps our additive `why`/`reused` fields (readers use `.get`; humans benefit).
5. **Bulk mode** (one resolve of a whole requirements set) stays deferred per the design ("a later milestone"); M2 delivers multi-pin invocations only.

## Global Constraints

- Commits: conventional commits, `git commit -s` (DCO), never any AI attribution trailer.
- `cargo fmt --all --check` and `cargo clippy --workspace --all-targets -- -D warnings` (plus `-p fromager-cli --features e2e`) pass before every commit.
- Hermetic tests: no network; e2e behind the `e2e` feature. The fondue branch is prepared in the fondue clone, never committed to this repo and never pushed.
- Parity shapes are verbatim per the 2026-11-26 recon (field names, key order, `indent=2`, `constraint` nullable-on-read/always-written, `""`-not-null in build-order, NOTE-comment format in constraints.txt, all-string list-versions rows with `"%Y-%m-%d %H:%M"` upload times).
- Env allowlist grows `NETRC` (fnd passes it for the cache wheel server); nothing else changes.
- The scheduler must stay deterministic in output (graph.json, build-order.json) despite concurrent execution: completion order may vary, but serialized files are written under locks and build-order remains a valid dependency-respecting order... note: fromager's build-order is completion order; ours may be too under concurrency — ruling: build-order.json is completion order (parity), and `graph.json` is the source of truth for topology.
- No new dependencies.

## Review Focus

1. **Graph corruption under concurrency**: two tasks finishing simultaneously must not interleave writes to graph.json/build-order.json — atomic temp-then-rename under a mutex. Task 4.
2. **Scheduler deadlock/livelock**: a dependency cycle not caught by planning, or a worker pool starved by the heavy lane, must not hang the run. Task 4 (timeout + cycle test).
3. **Parity drift**: an output shape that quietly diverges from fromager's (wrong field name, null vs "", missing NOTE line) breaks fnd silently. Tasks 1-2 (fixture-diff tests against fromager's own e2e fixtures).
4. **Cache-gate false hits**: the remote wheel-cache gate skipping a build for the wrong version/tag of a similarly-named package. Task 9 (version+tag+canonical-name exact match, mirroring the local gate).
5. **Best-effort mode masking a hard failure**: a build-time (vs runtime) dependency failure must still hard-stop in best-effort mode. Task 5.

---

### Task 1: Graph parity — keyed-map shape with build-dep edges

**Files:**
- Modify: `crates/fromager-core/src/graph.rs` (model + serialization), `prepare.rs`/`build.rs` (edge capture), `plan.rs` (graph construction from plan)
- Test: `crates/fromager-core/tests/graph_parity.rs`; fixtures: fromager's `e2e/graph-with-dependency-conflict.json` copied to `tests/fixtures/parity/graph.json` (upstream file, committed), plus a small written-graph expected fixture

**Interfaces:**
- Produces:

```rust
pub enum ReqType { Toplevel, Install, BuildSystem, BuildBackend, BuildSdist } // serialized lowercase-hyphenated
pub struct GraphNode { pub download_url: String, pub pre_built: bool, pub version: String,
                       pub canonicalized_name: String, pub constraint: Option<String>, pub edges: Vec<GraphEdge> }
pub struct GraphEdge { pub key: String /* "name==version" */, pub req_type: ReqType, pub req: String }
// graph.json: JSON object, keys "" (root: download_url "", pre_built false, version "0", canonicalized_name "", edges = toplevel pins)
// and "<canonical_name>==<version>" per node; node key order exactly download_url, pre_built, version,
// canonicalized_name, constraint, edges; indent=2; constraint always written (null when unset)
pub fn write_graph(&self, path: &Path) -> Result<()>;   // atomic temp-then-rename
pub fn read_graph(path: &Path) -> Result<BuildGraph>;    // tolerant: constraint missing (older files), nodes-as-dict or list
```

Build-dep edges: prepare records `build-system` edges (from `[build-system] requires` resolved versions — the plan's resolved versions for those requirements); build records `build-backend` and `build-sdist` edges from the captured hook requirements. Edge targets resolve via the plan's package map; a build dep NOT in the plan (installed from the index without being planned) gets a node with `download_url: ""` and its resolved version — document how the version is discovered (the install's resolved version from uv output or the requirement's pinned plan version; where unknown, the node is still created with the req and an empty version is NOT allowed — resolve via a single uv `pip install --dry-run --json` query or accept the constraint from settings; implementer picks the simplest sound source and documents it).

- [ ] **Step 1: Write failing tests** — `test_read_fromager_fixture` (fromager's real graph parses: node count, edge fields, root skip semantics), `test_write_matches_expected_shape` (a hand-built 3-node graph serializes to the exact expected JSON, byte-compared against a fixture produced once from fromager's rules), `test_constraint_tolerant_read` (fixture without `constraint` parses), `test_build_dep_edges_recorded` (after a stub build with distinct build-system/backend/sdist reqs, the graph has edges of all five req_types with correct keys).
- [ ] **Step 2: Verify failure. Step 3: Implement. Step 4: Verify pass (existing graph/build tests updated where the internal shape changed — say so). Step 5: Commit** — `feat: fromager-parity graph with build dependency edges`

### Task 2: build-order parity and constraints.txt

**Files:**
- Modify: `crates/fromager-core/src/build.rs` (build-order entry fields), new `constraints.rs` (+ export), `finish.rs`/CLI (constraints written at finish/bootstrap end)
- Test: `crates/fromager-core/tests/constraints.rs`, updates to build/finish tests

**Interfaces:**
- build-order entry (exact writer fields): `{req, constraint /* "" not null */, dist, version, prebuilt, source_url, source_url_type /* "sdist"|"prebuilt"|"override" */, source_provider? /* conditional */}` plus additive `why`, `reused`.
- `pub fn write_constraints_file(graph: &BuildGraph, path: &Path) -> Result<bool>` — install-dep pins only (`get_install_dependency_versions` semantics: toplevel + install edges, not build edges), one `name==version` per line sorted by name; when one package has multiple versions and one satisfies all consumers, prefix `# NOTE: fromager selected <n>==<v> from: ['a', 'b']`; unresolvable conflicts → write the resolvable subset, return false (caller exits 1 with per-package error naming the conflict); skipped entirely in multi-version mode (Task 7 wires the skip).

- [ ] **Step 1: Failing tests** — `test_constraints_pins_sorted`, `test_constraints_note_comment` (two versions of one package, one satisfying), `test_constraints_conflict_returns_false_and_writes_subset`, `test_build_order_fields` (entry has dist/source_url_type, constraint is `""`). **Step 2-4: RED, implement, GREEN. Step 5: Commit** — `feat: parity build-order fields and constraints file generation`

### Task 3: Variant changelog in build tags

**Files:** Modify `config.rs` (Settings.changelog: map variant → map version → entries; deny_unknown_fields), `build.rs` tag computation. Test: extend `tests/build_tags.rs`.
- Settings gains `changelog: BTreeMap<String /*variant*/, Vec<String>>` (default empty); `build_tag` counts the active variant's entries for every package plus the package changelog. Tests: variant-seeded entry bumps the tag for the matching variant only; wrong-variant entries don't count. (Corrected 2026-11-26 after the Task 10 smoke: fromager's real global changelog is variant -> entry list counting for every package; the version-keyed nested shape in this plan's original text was wrong.)
- Commit: `feat: count variant changelog entries toward build tags`

### Task 4: Parallel scheduler (continuous dispatch)

**Files:** Modify `build.rs` substantially, `uv.rs` (timeouts), CLI (`--max-workers`, default `std::thread::available_parallelism`); `run_shim`/installs move to `tokio::process` with a per-subprocess timeout (default 30min shim, 10min uv; env-tunable `FROMAGER_*_TIMEOUT`? No — settings-level later; hardcode sane defaults, document).
- Model: a shared `SchedulerState` (graph-ready counters under `Mutex`, per-package completion `watch`/`Notify`), a bounded worker pool, continuous dispatch (a package is queued the moment all its build-dependency edges — build-system/backend/sdist AND install deps that must exist as wheels for the build env — are complete), flat-index and state-file writes under a mutex with atomic temp-then-rename (Review Focus 1).
- [ ] **Step 1: Failing tests** — `test_concurrent_builds_overlap` (two independent slow stub backends — sleep via the stub's env knob — complete in less than the sum of their durations), `test_dependency_order_preserved` (dependent package starts only after its build dep's wheel is in the index), `test_state_files_never_corrupt` (a stress loop: N quick builds, then parse graph.json/build-order.json — valid JSON always), `test_subprocess_timeout_fails_package` (stub sleeps past a tiny test-configured timeout → package fails, error names the timeout). **Step 2-4. Step 5: Commit** — `feat: continuous-dispatch parallel scheduler with subprocess timeouts`

### Task 5: Failure semantics and exit codes

**Files:** Modify `build.rs`, CLI exit mapping; failure report `work-dir/partial-failures.json` (fromager shape: `{"failures": [{name, version, phase, error_type, message}]}`).
- Role rules: a failed package's BUILD-dependents (anything needing its wheel to build) hard-stop the run in every mode; runtime-only dependents (install-edge consumers that don't build against it) are skipped-with-record in `--best-effort` mode (exit 3 + report), hard-stop by default (exit 1). Hard stop drains queued work and cancels non-started builds. Exit codes: 0/1/2/3 per the flagged decision.
- [ ] **Step 1: Failing tests** — `test_build_dep_failure_hard_stops` (also in best-effort), `test_runtime_dep_failure_best_effort_exit_three` (report written with the fromager row shape, dependents recorded as skipped), `test_runtime_dep_failure_default_hard_stop`, `test_hard_stop_cancels_unstarted` (queued package never starts; a running one is awaited or cancelled cleanly — assert no orphan processes via the stub's marker files). **Step 2-4. Step 5: Commit** — `feat: role-based failure semantics with distinct exit codes`

### Task 6: Heavy-build lane

**Files:** Modify `build.rs`, `config.rs` (`build_options: {heavy: bool}` per package, default false).
- At most one heavy build runs at a time while ordinary builds continue; heavy builds starve neither lane; starvation-safe (a waiting heavy build does not block ordinary dispatch).
- [ ] **Step 1: Failing tests** — `test_heavy_builds_never_overlap` (two heavy slow stubs; marker-file timestamps prove serialization), `test_ordinary_builds_continue_during_heavy`. **Step 2-4. Step 5: Commit** — `feat: heavy-build lane in the scheduler`

### Task 7: Multi-pin invocations

**Files:** Modify `plan.rs` (per-pin sub-plan resolution over a shared work dir: resolve each pin separately, merge into one graph; dedupe shared closure packages), `build.rs`/`finish.rs` (shared flat index and build-order across sub-plans), CLI (`run` accepts N pins including multiple versions of one distribution; constraints.txt auto-skipped when a distribution has multiple planned versions).
- [ ] **Step 1: Failing tests** — `test_two_versions_of_one_package` (stub-pkg 1.0.0 and 1.1.0 both planned, both built, two graph keys, shared dependency built once), `test_constraints_skipped_multi_version` (no constraints.txt written; a log line says why). **Step 2-4. Step 5: Commit** — `feat: multi-pin invocations over a shared graph`

### Task 8: list-versions command

**Files:** New `commands`-level surface in fromager-cli (`fromager package list-versions [--ignore-no-versions] --format json NAME`), `index.rs` (expose full file listing with per-file `upload-time`).
- Output: JSON array, indent=2, rows sorted ascending by version, all values strings: `{package, version, upload_time /* "%Y-%m-%d %H:%M", max across files, "" unknown */, age_days /* "" unknown */, cooldown /* always "" in M2 */}`. `--ignore-no-versions`: no candidates → warn + exit 0; without it → exit 1. Exit 2 stays usage.
- [ ] **Step 1: Failing tests** — hermetic, fixture with `upload-time` fields: `test_list_versions_json_shape` (all strings, minute format, max across files, ascending), `test_list_versions_ignore_no_versions` (empty fixture → exit 0 with warning / exit 1 without). **Step 2-4. Step 5: Commit** — `feat: list-versions command with fromager JSON shape`

### Task 9: fnd-compat bootstrap surface

**Files:** New `crates/fromager-core/src/fndcompat.rs` (+ export) and CLI wiring; `uv.rs` allowlist += `NETRC`; ADR `docs/adr/0006-fnd-adapter-contract.md`.
- Accepts fnd's exact invocation: global flags in any order (`--settings-file`, `--settings-dir`, `--patches-dir`, repeatable `--constraints-file`, `--no-network-isolation` accepted as a no-op with a debug note), then `bootstrap [--cache-wheel-server-url URL] NAME==VERSION...`, run with cwd = output dir. Layout: `work-dir/` (graph.json at `work-dir/graph.json`), wheels into `wheels-repo/downloads/`, sdists into `sdists-repo/builds/` (mapped from our work-dir structure at finish). Remote wheel cache: before building a package, query the cache URL (PEP 691) for the package's files; if a wheel exists matching canonical name + exact version + expected build tag → download into the flat index, skip the build (Review Focus 4: same exact-match rules as the local gate); the cache is also an extra `--find-links`/index for build-dep installs. Exit 0 only on full success.
- [ ] **Step 1: Failing tests** — hermetic: `test_fnd_bootstrap_layout` (stub pipeline through the fnd-style command; assert work-dir/graph.json parity shape, wheels-repo/downloads/, sdists-repo/builds/, exit 0), `test_fnd_cache_hit_skips_build` (local simple-index server serves a matching tagged wheel → build skipped, wheel downloaded into the index, exit 0), `test_fnd_cache_wrong_tag_rebuilds`, `test_fnd_flags_in_any_order`. E2E (feature-gated): `test_e2e_fnd_bootstrap_flit_core` — the fnd-style command against real PyPI with an empty local cache server. **Step 2-4. Step 5: Commit** — `feat: fnd-compatible bootstrap surface with remote wheel cache`

### Task 10: Fondue adapter branch (prepared, never pushed)

**Files:** In ~/git/github.com/red-hat-data-services/fondue (his clone — NOT this repo): branch `fromager-rust-adapter` off main: `src/fondue/fromager.py` argv[0] from `os.environ.get("FONDUE_FROMAGER", "fromager")`; a short note in the repo docs where the fromager command line is described. Plus `docs/adr/0006` in fromager-rust already records the contract.
- Deliverable: the branch exists in the fondue clone with a DCO-signed commit (Emilien's git identity), plus a manual smoke: `FONDUE_FROMAGER=<fromager-rust binary> fnd build universal flit_core==4.2.0 --mode native --output-dir <tmp>` in the fondue clone — record the outcome honestly (success, or the precise failure list if fnd's environment assumptions bite). No push, no PR — Emilien reviews and pushes per R10.
- Commit (this repo, docs only): `docs: record the fnd adapter contract` — ADR-0006 summarizing the machine contract, the seam, and the R10 gate.

---

## Out of scope for M2

- Bulk mode (one resolve of a whole requirements set) — later milestone per the design.
- Cooldown policy (`min-release-age`) driving the `cooldown` field and candidate filtering — M3.
- elfdeps and SBOM (`fromager-elf-*`, `fromager.spdx.json`) — M3.
- `bootstrap-stack.json` live-stack watcher file — our scheduler's state model differs; revisit if a consumer appears.
- Legacy graph format migration (`fromager graph migrate`) — read-side tolerance only.
- fnd smoke-test/find-missing/onboard — they never invoke the builder.
- The fondue PR itself — prepared only; R10 is Emilien's gate.
