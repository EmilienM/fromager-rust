# Usage

One binary, four resumable stages, a composite, and package inspection commands. Each stage reads what the previous one wrote in the work directory, so a failed run resumes where it stopped.

```bash
# a pure-Python wheel, end to end from PyPI
fromager run flit_core==4.2.0

# a compiled Rust wheel: vendored crates, offline build phase, build tag
fromager run --settings-dir overrides/settings maturin==1.16.0

# one compiled package for cp312 and cp314
fromager run --target cp312 --target cp314 --settings-dir overrides/settings maturin==1.16.0
```

## Pipeline stages

### `plan`

```bash
fromager plan [--variant V] [--target T]... [-c FILE]... [--work-dir DIR] PIN...
```

Resolves the full dependency closure of the strict `name==version` pins from index metadata (via `uv lock`) into `plan.lock` and `graph.json`. Incompatibilities surface here, in seconds, not after hours of compilation. Several versions of one distribution may be pinned; each pin is resolved separately and the closures are merged into one plan and graph. Prints one line per planned package; a target-specific entry carries its `@<target>` suffix.

### `prepare`

```bash
fromager prepare [--variant V] [--work-dir DIR]
```

Downloads and digest-verifies sdists, unpacks them safely, applies per-package patches and patch operations, vendors Rust crates for offline builds, and creates per-package `uv` venvs with build requirements.

### `build`

```bash
fromager build [--variant V] [--work-dir DIR] [--offline] [--max-workers N] [--best-effort]
```

Builds every planned package in dependency order, driving PEP 517 hooks through a small stdlib-only Python shim. Embeds fromager-compatible metadata into each wheel, stamps changelog-driven build tags, and writes wheels into the local flat index. `--offline` restricts uv to the warmed cache and the flat index, so the build phase can run in a network-isolated environment. `--max-workers` defaults to the CPU count. `--best-effort` skips runtime-only dependents of a failed package instead of stopping; the failures are recorded in `work-dir/partial-failures.json` and the command exits 3. A build-time dependency failure still hard-stops.

A wheel already in the flat index with the right build tag is reused instead of rebuilt, so interrupted runs and repeated builds are cheap.

### `finish`

```bash
fromager finish [--work-dir DIR] [--artifact-dir DIR]
```

Collects the built wheels, sdists, and `build-order.json` into the artifact directory (default `artifact/`). Requires a wheel for every planned package; a best-effort run that recorded real failures is not collectable.

## Composite commands

### `run`

```bash
fromager run [stage flags] [--artifact-dir DIR] PIN...
```

Chains plan, prepare, build, and finish, printing a one-line summary per stage. Takes the flags of every stage it chains.

### `bootstrap`

```bash
fromager bootstrap [--cache-wheel-server-url URL] [--offline] PIN...
```

The `fnd`-compatible entry point: the same pipeline, with the work directory defaulting to `work-dir/` and artifacts collected in fromager's repository layout (`wheels-repo/downloads/`) under the current directory. Settings, patches, and constraints come from the global flags before the subcommand, exactly as fnd passes them. `--cache-wheel-server-url` names a remote wheel cache consulted before each build and layered onto build-requirement installs.

## Release artifacts

```bash
fromager artifact --push quay.io/org/repo:tag [--artifact-dir DIR] [--plain-http]
```

Verifies the release contract (every wheel's dist-info SBOM carries a `pkg:pypi/` PURL) and pushes the collected wheels and sdists to a registry as an OCI artifact of type `application/vnd.python.wheels`, through the `oras` CLI (which must be on `PATH`). `--plain-http` targets a local test registry.

## Package inspection

```bash
fromager package list-versions [--ignore-no-versions] [--format json] NAME
```

Lists every published version of a distribution on the configured indexes, the shape `fnd check-updates` consumes: an indented JSON array of `package`, `version`, `upload_time`, `age_days`, and `cooldown` fields. The `cooldown` column is an audit view of the release-age policy: `available`, `blocked` (too new or missing a timestamp on a capable provider), `skipped` (provider reports no timestamps), or empty (no cooldown applies, including trusted localhost indexes). `--ignore-no-versions` warns and prints `[]` instead of failing when nothing is found.

## Global flags

These are accepted before the subcommand, the position `fnd` uses:

| Flag | Meaning |
| --- | --- |
| `--settings-file FILE` | Global settings file. Defaults to `settings.yaml` when it exists. |
| `--settings-dir DIR` | Per-package settings directory. |
| `--patches-dir DIR` | Directory holding per-package patches. |
| `--constraints-file FILE` | Constraint file in pip format; repeatable. |
| `--min-release-age DAYS` | Reject versions published fewer than this many days ago. `0` (the default) disables the check; a top-level exact `==` pin is exempt. |
| `--no-network-isolation` | Accepted for fromager compatibility; no effect. |

The settings flags are also accepted after the subcommand, where the stage takes them: `plan` accepts `--settings-file` and `--settings-dir`; `prepare`, `build`, and `run` also accept `--patches-dir`. `finish`, `artifact`, and `bootstrap` read their settings only from the global flags. A stage flag overrides the global value. `--variant` and repeatable `--target` on `plan`, `prepare`, `build`, `run`, and `bootstrap` override the settings file; on `prepare` and `build` the target list must match what `plan.lock` was resolved with, and a mismatch is an error rather than a silently ignored flag.

## Work directory layout

The default work directory is `work/` (`work-dir/` for `bootstrap`), changed with `--work-dir`:

| Path | Written by | Contents |
| --- | --- | --- |
| `plan.lock` | plan | The locked resolution: pins, sdist URLs and digests, per-target build environments. |
| `graph.json` | plan | The build graph, in fromager's format. |
| `constraints.txt` | finish | The install dependencies as a pip constraints file; skipped when the plan holds several versions of one distribution. |
| `sdists/` | prepare | Downloaded, digest-verified sdists. |
| `sources/` | prepare | Unpacked, patched source trees. |
| `venvs/` | prepare | Per-package build environments. |
| `uv-cache/` | prepare, build | The warmed uv cache used by offline builds. |
| `index/` | build | The local flat index of built wheels. |
| `sdists-built/` | build | The sdists the build backend produced. |
| `build-order.json` | build | The build order, in fromager's format. |
| `provenance-index.json` | build | Digest lineage: which wheel came from which source. |
| `partial-failures.json` | build | Recorded failures of a `--best-effort` run. |

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success. |
| 1 | Hard failure. |
| 2 | Command-line usage error. |
| 3 | Recorded failures (see `partial-failures.json`): a `--best-effort` run that skipped runtime-only dependents, or an optional target skipped at resolution. |
