# ADR 0008: Multi-target builds

Date: 2026-11-27
Status: Accepted

## Context

M4 adds Python 3.14 beside 3.12. Konflux needs one build to emit wheels for
several interpreters, and the design proposal (PR #1482) settled that the
interpreter is a first-class axis of the plan rather than a variant suffix.
PR #1482 left the declaration syntax, requiredness, and skip behaviour open.
This ADR records the answers fromager-rust implements and where the output
shape diverges from the proposal's sketch.

## Decision

**Targets are CPython tag strings.** A target is `cpXY` or `cpXYt`, where the
`t` marks a free-threaded build. Targets come from repeatable `--target` flags
or `settings.targets`; a legacy `python: "3.12"` still derives `cp312`. The
first declaration is the primary target and is always required. Later targets
default to optional and can be made required with a `:required` suffix
(`:optional` is accepted for symmetry). Declaring the same target twice is an
error, because one interpreter cannot fill two slots.

**Resolution runs per target.** Each target gets its own `uv lock` invocation
with `project.requires-python` pinned to `==X.Y.*` and `UV_PYTHON` set to `X.Y`
(or `X.Yt`). Markers are evaluated against a target-specific marker
environment. This was verified to be genuine: a Requires-Python-excluded
dependency disappears for that target, and a mismatched `UV_PYTHON` fails
loudly instead of silently borrowing another interpreter. Dependencies that
resolve identically across targets are deduplicated into one shared entry; a
dependency that resolves differently, or exists for only some targets, becomes
a target-specific entry.

**Divergent graph keys.** `graph.json` keeps `name==version` for a target-shared
node and keys a target-specific node `name==version@cp314`. Target-specific
primary nodes are keyed `name==version@cp312` too, so one suffix rule covers
every divergent entry. A shared parent's build edge fans out to every divergent
child variant. The suffix is an additive extension of fromager's key shape, so
a consumer that ignores it still reads the unsuffixed nodes.

**`plan.lock` records the target table.** The plan writes
`targets: [{ tag, required, skipped? }]`, primary first, instead of a bare tag
list. A legacy bare-string list still reads, with the first target required and
later ones optional; no `targets` reads as the legacy single required `cp312`.
This write shape changes for every plan, the one place the milestone's
additive-only constraint yields to carrying requiredness.

**Primary-first builds with `serves()` reuse.** The primary target builds
fully; each later target builds a package only when no already-built wheel
serves it. `pytarget::serves` intersects a wheel's tags with the target's tag
set: pure `py3-none-any` and stable-ABI wheels (`abi3` for GIL, `abi3t` for
free-threaded) serve several targets, while a `cp312`-specific wheel never
serves `cp314` and GIL/FT ABIs are exclusive. Reuse and rebuilds are recorded
per target in `build-order.json` and provenance. Target-specific packages are
serialized by declaration rank; shared packages build once in the primary
environment and stay freely dispatchable.

**Optional-target failures are skips.** A resolution or build failure for an
optional target is recorded (`skipped` reason on the plan target, or a
`skipped-optional-target-build` row in `partial-failures.json`), the target
contributes no packages, and the run exits 3 through the existing best-effort
outcome. Same-target dependents skip transitively. A required target hard-fails.
Free-threaded builds are tag plumbing only in M4: parsing, `abi3t`
compatibility, and the `X.Yt` uv selector exist, but no e2e builds a `cp314t`
wheel.

## Divergences from the proposal

- `plan.lock` targets are tables carrying requiredness, not bare tag strings.
- A skip reason lives on the target entry itself, not in a second list that
  could disagree with `targets`.
- Any optional-target resolution error becomes a skip, broader than the
  Requires-Python exclusion the proposal named.
- A fully shared wheel records the primary target in the SBOM and provenance,
  not the set of targets it serves, because the served set is not derivable
  from the shipped metadata alone.
- Graph keys suffix the primary target's divergent nodes as well, keeping one
  `@cpXY` rule.

## Consequences

One `fnd build` carries the whole target set. Every target's wheels land in the
one artifact directory, distinguished by their filename tags, and the SBOM and
provenance name the target. A run that skips an optional target still publishes
the required targets' wheels, and exit 3 tells the caller the run was partial.
A single declared target keeps unsuffixed graph keys and an unchanged artifact,
so existing consumers see no difference until a second target is declared.
