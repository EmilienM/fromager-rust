# ADR 0002: uv as solver and build frontend

- Status: Accepted
- Date: 2026-11-25

## Context

We need to resolve full dependency closures upfront and to create virtualenvs and install packages into them without reimplementing Python packaging in Rust. Build backends are Python, so PEP 517 hooks must run inside each build venv.

## Decision

Adopt A1 + R1: a Rust orchestrator that drives `uv` as a subprocess and ships a thin PEP 517 shim.

- **Solver (R1).** Generate an ephemeral `pyproject.toml` for the pinned set, run `uv lock`, and parse `uv.lock` into our own `plan.lock`. Resolve the whole install-dependency closure before any compilation so incompatibilities surface in seconds. Build-system requirements are still discovered per package during preparation, and a disagreement triggers a re-plan.
- **Frontend (A1).** Use `uv venv` for per-package build venvs and `uv pip install --find-links` against a local flat index for build deps, with a shared `UV_CACHE_DIR` in the work directory.
- **Hooks.** One stdlib-only Python shim, versioned in tree and installed into each build venv, calls `get_requires_for_build_wheel`, `get_requires_for_build_sdist`, `build_sdist`, and `build_wheel`, and returns JSON on stdout. Failures are structured, never parsed from stack traces.

## Alternatives rejected

- **R2, incremental discovery plus constraints.** Keeps newest-match semantics for everything not explicitly pinned, which is the behavior we want gone.
- **A2, `uv build` as the frontend.** Rejected in ADR 0001; no hook round-trips.
- **Implementing resolution or venv management in Rust.** Duplicates a fast, well-tested tool and delays the milestones that matter.

## Consequences

- `uv` must be on `PATH`; `fromage` checks `uv --version` at startup and fails with a clear message otherwise.
- The `uv.lock` format is an external contract: the parser version-guards it and names both versions on drift.
- The build phase can run offline because installs come from the cached flat index.

## Notes on dependency choices

`serde_yaml` is archived (last release `0.9.34+deprecated`, March 2024), so the workspace uses its maintained drop-in fork `serde_yaml_ng` 0.10. Also, `reqwest` 0.13 renamed the `rustls-tls` feature to `rustls`; the workspace keeps rustls and no default features via `default-features = false, features = ["rustls"]`.
