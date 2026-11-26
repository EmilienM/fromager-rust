# fromage-rust: design

Status: draft for approval. Name is provisional ("for now").

## Intent

Replace fromager's builder role with a fast, simple, reliable Rust tool that
builds Python wheels from source, optimized for Konflux/Lightwell as the
primary build environment and driven by the new Fondue catalog model.

Why now: the GitLab-to-Konflux migration (RHAI-5919) is the opportunity to
simplify and scale. Fromager shows performance and scalability limits, its
resolver picks newest-matching versions and causes incompatibilities, and
package customization lives in repetitive plugin code (AIPCC-11174). Wheels
must build against system OpenSSL and survive FIPS scans, which upstream
wheels (vendored TLS stacks) fail.

This is a rewrite, not a port: fromager's architecture is not carried over
where it does not fit.

## Goals

- Build wheels from source for cp312 now, with multi-tag channels (cp314)
  designed in from the start rather than bolted on.
- Konflux/Lightwell as the primary environment: static binary in a builder
  image, artifact-directory outputs, drivable from Tekton tasks.
- Early milestone: build uv itself as a Rust wheel linked against system
  OpenSSL. Proves Rust packages with system libraries, and is a compliance
  win (upstream uv wheels vendor their TLS stack).
- Config-driven customization (AIPCC-11174): provider profiles, declarative
  patch operations, env templates. A subprocess escape hatch for the few
  cases config cannot express.
- Supply-chain security in core from day one: release cooldown, SHA-256
  digest capture and lineage records, subprocess env filtering, offline
  build phase.
- Emit the outputs downstream consumes today, same shapes: `graph.json`,
  `build-order.json`, constraints files, wheel-embedded metadata (build
  tags, build settings, build requirements, elfdeps, SBOM).
- Test-driven: hermetic fast unit tests; tagged e2e tests exercising real
  package builds, run when the code they cover changes (scoped selection in
  dev and CI), never on every change.

## Non-goals

- Pulp upload, release, promotion: stays in Fondue/`fnd`.
- CI orchestration and the build matrix: stays in Fondue/Konflux.
- Running existing Python stevedore plugins.
- CLI compatibility with fromager.
- Replacing the package-set/catalog grouping concept; adopt Fondue's model.

## Anti-goals

- A port of fromager wearing a Rust skin: no DFS-interleaved discovery as
  the primary model, no stevedore dispatch, no Starlette index server.
- An embedded scripting language for customization.
- Carrying legacy settings warts (`download_source`, `resolver_dist`,
  `pre_built` as separate knobs) into the new config schema.

## Constraints

- Build backends are Python (setuptools, hatchling, maturin, ...): some
  Python must run in every build. The design keeps ours to one small shim.
- The `fnd` machine contract is frozen pending human review (Fondue PR
  #127, rule R10). Fondue drives the new builder through a small adapter,
  reviewed like any contract change.
- The existing customization corpus is large: ~321 settings files, ~128
  patch dirs, ~205 Python plugin modules in GitLab Fondue. Migration needs
  a converter for settings/patches and a deliberate port of plugin logic
  to config; the corpus is the compatibility checklist, not the schema.
- Konflux build environment: digest-pinned images, restricted network,
  Tekton task boundaries; the build phase must be able to run offline.
- Commits: DCO sign-off, no AI attribution.

## Approaches considered

### Python boundary: what runs the Python parts

- **A1, chosen: Rust orchestrator + uv + thin PEP 517 shim.** One Rust
  binary owns config, providers, graph, scheduling, wheel repacking,
  metadata injection, index, state files. uv runs as a subprocess inside
  the sandbox for venvs, installs, and resolver planning. Each build venv
  gets a ~200-line stdlib-only Python shim we ship that calls PEP 517
  hooks and returns JSON. Keeps fromager's needed control (capture
  `get_requires_for_build_wheel`, sdist-then-wheel, repack) with almost no
  Python of our own.
- A2: use `uv build` as the frontend. Rejected: uv does not expose the
  hook round-trips we need; we would patch around a tool we do not control.
- A3: Rust core + Python worker embedding fromager modules. Rejected: a
  port with Rust skin; keeps the plugin-code problem alive.

### Resolution model: designing away newest-match

- **R1, chosen: plan with a real solver, verify at build time.** Resolve
  the full install-dependency closure upfront from index metadata (uv's
  resolver) under catalog pins and constraints, producing a locked plan;
  build in topological order; discover build-system deps per package
  during preparation as today; re-plan when a from-source build disagrees
  with the plan. Incompatibilities surface in seconds, not after hours of
  compilation. Hybrid in practice: solver-planned wherever metadata is
  trustworthy, incremental discovery only for sdist-only packages.
- R2: keep incremental discovery plus constraints. Rejected: retains
  newest-match semantics for everything not explicitly pinned, the exact
  behavior we want gone.

### Compatibility boundary

- **Chosen: clean-slate contract.** New CLI, new YAML schema carrying the
  good parts of the current one (variants, provider profiles, declarative
  patches, changelog build tags). Emit today's key output shapes so `fnd`
  can drive it with a small adapter. Drop-in was never on the table: the
  ~205 Python plugins cannot run in a Rust process.
- Alternative: input/output compatible with today's settings. Rejected:
  carries every legacy wart and still does not solve the plugin problem,
  which is where the repetition pain lives.

## Decisions (Emilien's)

- A1 + R1.
- Clean-slate contract with an `fnd` adapter.
- Name: fromage-rust, for now.
- Private repo under EmilienM, AI-native: ROADMAP.md, CLAUDE.md, ADRs in
  tree as decisions are made.
- Scope stops at the artifact directory plus metadata.

## Design

### Pipeline stages

1. **plan**: load catalog pins, constraints, settings; enumerate
   candidates from index metadata (PyPI simple JSON API plus ordered cache
   wheel servers); solve the install-dep closure; emit a locked plan and
   the build graph. Failure here is fast and cheap.
2. **prepare**: fetch sources per provider profile; verify digests;
   unpack; apply declarative patch operations; read `[build-system]
   requires`; create build venvs; resolve build deps under constraints.
3. **build**: topological, event-driven scheduling; per package: install
   build deps from the local flat index, run the shim's PEP 517 hooks,
   build sdist then wheel, capture discovered requires; disagreements with
   the plan trigger a re-plan. Runs offline.
4. **finish**: repack wheels with embedded metadata (build tag, build
   settings, build requirements, elfdeps, SBOM); write `graph.json`,
   `build-order.json`, constraints; collect the artifact directory.

### Scheduling

Tokio. Continuous dispatch (queue a package the moment its build deps are
ready), heavy-build lane (at most one heavy build while ordinary builds
continue), role-based failure handling (build-time vs runtime dependency
failure), distinct exit codes, machine-readable failure report. Hard stop
drains queued work and cancels non-started builds. Follows the spirit of
fromager's build-parallel-scheduling proposal; nothing is inherited from
its batch implementation.

### Config schema

YAML, global plus per-package, with variants. Provider profiles: pypi-sdist
(default), pypi-prebuilt, pypi-download, git, github/gitlab tag, versionmap,
not-available; per-variant overrides. Declarative patch operations:
replace-line, delete-line, pyproject-build-system, fix-pkg-info,
pin-requires-dist; optional `when_version`. Env templates. Changelog entries
driving wheel build tags. Cooldown overrides. Escape hatch: subprocess hooks
at fixed lifecycle slots, with declared inputs/outputs; no scripting
language.

### Index and cache

Static flat directory plus uv `--find-links`; no server process. Cache
wheel servers (e.g. the Pulp stage index) configured as additional ordered
index URLs for both planning and cache hits.

### Security

Release cooldown (min release age, `==`-pin exemption) in candidate
validation. Digest lineage: record SHA-256 for upstream archive, prepared
tree, sdist, wheel. Env filtering in the subprocess execution layer
(keep/delete lists, always-keep core). Offline build phase; network needed
only in plan and prepare.

### Python shim

One stdlib-only script, versioned in tree, installed into each build venv.
Speaks JSON over stdout: `get_requires_for_build_wheel`,
`get_requires_for_build_sdist`, `build_sdist`, `build_wheel`. Failures
return structured errors, never stack-trace parsing.

### Workspace layout (indicative; final boundaries set in the plan)

- `cli` crate: command surface, output formats.
- `core` crate: config, graph, plan, scheduling.
- `wheel` crate: repack, metadata injection, tags, SBOM.
- `shim`: the Python PEP 517 shim.
- `e2e`: tagged end-to-end harness (real downloads, real builds).

### Testing strategy

Unit tests hermetic and fast, next to the code they cover. Integration
tests against local flat-index fixtures with fake sdists. E2E tests tagged
and selected by scope (path-filtered) in dev and CI: a change to one area
does not trigger the whole suite. A feature is not done without a passing
test that proves it.

### Milestones (roadmap sketch; ROADMAP.md refines)

- **M0**: workspace scaffold, CI from day one, config schema, plan stage
  with solver, flat index, build one pure-Python wheel end to end
  (flit_core) driven the way `fnd` drives builds today.
- **M1**: build uv as a Rust wheel against system OpenSSL; metadata
  embedding; build tags.
- **M2**: parallel scheduler with failure semantics; `graph.json` /
  `build-order.json` parity; the `fnd` adapter.
- **M3**: provider profiles beyond PyPI (git, github/gitlab tags,
  versionmap); declarative patching; cooldown; digest lineage.
- **M4**: cp314 multi-target builds; Konflux integration; settings-corpus
  migration tooling.

## Left to the builder

- Exact lock/plan file format.
- Final crate boundaries and shim protocol details.
- How the `fnd` adapter lands (upstream PR to Fondue versus a fork).
- Rebuild invalidation from image-layer provenance (replacing hand-maintained
  changelogs) is directionally wanted but not designed here; ADR when
  tackled.
