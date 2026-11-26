# ADR 0003: Clean-slate contract with an `fnd` adapter

- Status: Accepted
- Date: 2026-11-25

## Context

The existing customization corpus is large (about 321 settings files, 128 patch directories, and 205 Python plugin modules), and those plugins cannot run in a Rust process. Downstream consumers read today's outputs: `graph.json`, `build-order.json`, constraints files, and wheel-embedded metadata. Fondue drives the builder through a machine contract that is frozen pending human review (Fondue PR #127, rule R10).

## Decision

Adopt a clean-slate contract: new CLI and new YAML schema, with a small adapter in Fondue (`fnd`) that translates to and from today's expectations. Keep the good parts of the current schema (variants, provider profiles, declarative patch operations, changelog build tags), drop legacy warts (`download_source`, `resolver_dist`, and `pre_built` as separate knobs). The adapter is reviewed like any contract change.

## Output parity bar

- `graph.json` and `build-order.json` keep today's field-level shapes.
- Wheel-embedded metadata keeps today's filenames, including `fromager.spdx.json` (SPDX 2.3, shipped unmodified per Fondue ADR-0025 until that ADR is revisited).
- elfdeps is reimplemented in Rust with semantically equivalent output, not bit-identical.
- Scope stops at the artifact directory plus metadata; Pulp upload, release, and promotion stay in Fondue.

## Alternatives rejected

- **Input/output compatibility with today's settings.** Carries every legacy wart into the new schema and still does not solve the plugin problem, which is where the repetition pain lives.
- **Running existing stevedore plugins.** Impossible in a Rust process and contrary to the rewrite's purpose.
- **Drop-in CLI compatibility.** Not required by consumers and would freeze today's command surface.

## Consequences

- Migration needs a converter for settings and patches plus a deliberate port of plugin logic to config; the corpus is the compatibility checklist.
- The parallel-run and cutover bar stays an open question in the design: whether the whole corpus must build under fromager-rust before Python fromager retires, and how long both run side by side.
