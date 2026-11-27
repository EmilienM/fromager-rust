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

**Resolution runs per target.** Each target gets its own `uv lock` with
`project.requires-python` pinned to `==X.Y.*` and `UV_PYTHON` set to `X.Y` (or
`X.Yt`); markers are evaluated against a target-specific environment. A
Requires-Python-excluded dependency disappears for that target, and a
mismatched `UV_PYTHON` fails loudly instead of borrowing another interpreter.
In a multi-target plan every resolved package then gets one entry per target.
Identical resolution does not prove a wheel is pure, so a compiled package
cannot be collapsed into a single entry: the build reuses an earlier target's
wheel when its tags serve the later target, which keeps pure wheels built once.

**Divergent graph keys.** `graph.json` keeps `name==version` in a
single-target plan. A multi-target plan keys every node `name==version@cpXY`,
so one suffix rule covers every entry. The suffix is an additive extension of
fromager's key shape, so a consumer that ignores it still reads the unsuffixed
nodes.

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
per target in `build-order.json` and provenance. Packages are serialized by
declaration rank, so the primary target's closure builds before the next
target starts and a later target can reuse a primary wheel.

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
- A pure wheel reused for a later target keeps the primary target in its SBOM
  annotation (the served set is not derivable from its metadata); provenance
  records the reuse under the later target.

## Consequences

One `fnd build` carries the whole target set. Every target's wheels land in the
one artifact directory, distinguished by their filename tags, and the SBOM and
provenance name the target. A run that skips an optional target still publishes
the required targets' wheels, and exit 3 tells the caller the run was partial.
A single declared target keeps unsuffixed graph keys and an unchanged artifact,
so existing consumers see no difference until a second target is declared.
