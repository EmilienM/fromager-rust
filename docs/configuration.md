# Configuration

fromager is configured by one global settings file, a directory of per-package settings files, and a directory of per-package patches. Both settings surfaces are YAML, and unknown fields are rejected so a typo fails loudly instead of being silently ignored; patch files are unified diffs and constraint files are pip format.

## Where settings come from

- **Global settings file**: `--settings-file FILE`, or `settings.yaml` in the current directory when it exists, or built-in defaults (variant `cpu`, Python 3.12 / `cp312`, PyPI as the only index).
- **Per-package settings directory**: `--settings-dir DIR`, holding one `<name>.yaml` per package, named after the canonical distribution name (`maturin.yaml`, `flit_core` and `flit-core` both map to `flit-core.yaml`). A package without a settings file is the normal case and builds with defaults.
- **Patches directory**: `--patches-dir DIR`, holding unified-diff patch files.

The settings flags may be repeated after a stage subcommand, where the stage accepts them (`fromager plan --settings-file ...`): `plan` takes `--settings-file` and `--settings-dir`, `prepare`, `build`, and `run` take all three, and `finish` takes none. A stage flag overrides the global value for that stage.

## Global settings file

```yaml
variant: cpu
python: "3.12"
targets:
  - cp312
  - "cp314:optional"
indexes:
  - name: pypi
    url: https://pypi.org/simple/
wheels:
  build_tag_suffix:
    - el9.6
changelog:
  cpu:
    - Rebuild everything for the new OpenSSL.
sbom:
  supplier: "Organization: ExampleCo"
  namespace: https://example.com/spdx/
  creators:
    - "Person: Release Engineer"
  purl_type: pypi
  repository_url: https://github.com/example/repo
  filename: fromager.spdx.json
```

| Field | Meaning |
| --- | --- |
| `variant` | Build variant, such as `cpu` or `cuda`. Selects per-variant overrides and the global changelog entries that count toward every build tag. |
| `python` | Legacy single-target knob: `3.12` derives the `cp312` target. Ignored when `targets` is declared. |
| `targets` | Python targets to build for, primary first. Each entry is `cpXY` or `cpXYt`, optionally suffixed `:required` or `:optional`. The first target is primary and always required; later targets default to optional. |
| `indexes` | Indexes consulted when resolving packages. These are the only package sources; there is no silent pypi.org fallback beyond what you list. |
| `cache_indexes` | Accepted in the schema; not consumed. The remote wheel cache is `bootstrap --cache-wheel-server-url` instead. |
| `wheels.build_tag_suffix` | Segments appended to the changelog-derived build tag, such as `el9.6` yielding `2_el9.6`. Each segment must match `[a-zA-Z0-9.]`. |
| `changelog` | Entries keyed by variant. Each entry counts toward every package's build tag for that variant, in addition to the package's own changelog. |
| `sbom` | When present, the build writes an SPDX document into each wheel's `.dist-info/sboms/<filename>`. When absent, no SBOM is generated. |
| `external_commands` | Accepted for fondue compatibility; not consumed. |

Index credentials come from `~/.netrc`; fromager interprets `machine`, `login`, `password`, and `default` entries for authenticated index requests.

Environment filtering: the parent environment is reduced to what a build needs, and parent `UV_*` variables (`UV_INDEX`, `UV_EXTRA_INDEX_URL`, `UV_FIND_LINKS`, `UV_OFFLINE`, ...) are never inherited. A caller cannot add package sources behind the settings file's back.

## Per-package settings

One file per package in the settings directory. For illustration (the checked-in `overrides/settings/maturin.yaml` carries only `env` and `changelog`):

```yaml
env:
  CARGO_BUILD_JOBS: "4"
config_settings:
  maturin.build-args: --interpreter python3.12
changelog:
  "1.16.0":
    - Prove vendored crates serve an offline Rust build.
build_options:
  heavy: true
variants:
  cuda:
    env:
      CUDA_HOME: /usr/local/cuda
```

| Field | Meaning |
| --- | --- |
| `build_dir` | Subdirectory of the unpacked source tree holding `pyproject.toml`. Must stay inside the source tree. |
| `env` | Extra environment variables set when building the package. Scalars only; booleans and numbers are stringified the way fromager does (`true` becomes `1`). |
| `config_settings` | PEP 517 config settings forwarded to the build hooks, one `--config-setting KEY=VALUE` per entry (for example `maturin.build-args`). |
| `changelog` | Entries keyed by public version string; each entry bumps the package's build tag. A local version suffix is ignored: `1.0.0` covers `1.0.0+local.1`. |
| `variants` | Per-variant overrides keyed by variant name. A variant's `env` layers over the package-level `env` and wins on conflicts; a variant's `source` overrides the package-level one. |
| `build_options.heavy` | Marks a heavy build: at most one heavy build runs at a time, while ordinary builds keep running next to it. |
| `build_options` legacy fields | `exclusive_build` (approximated by the heavy lane), `build_ext_parallel`, `cpu_cores_per_job`, and `memory_per_job_gb` are accepted for corpus compatibility and never consumed; a warning says so once per file. |
| `patch` | Declarative patch operations; see below. |
| `project_override` | Legacy `[build-system]` overrides for `pyproject.toml`, mapped onto a `pyproject-build-system` patch operation. |
| `source` | Source-resolver profile; see below. |
| `annotations` | Accepted for corpus compatibility, never consumed (a warning says so once per file). |

The build tag of a wheel is the number of global changelog entries for the active variant plus the number of the package's own entries for that version, optionally followed by `_` and the `build_tag_suffix` segments.

### Patch operations

The `patch:` list replaces per-package Python plugins for common customizations. Every operation carries `title`, an optional `when_version` specifier set, and `ignore_missing` (an operation that finds nothing to change is an error unless this is `true`).

| Operation | Stage | What it does |
| --- | --- | --- |
| `replace-line` | prepare | Replace the matching part of every matching line in `files`, by regex `search` and `replace` (with `$1`-style capture references). |
| `delete-line` | prepare | Delete every line matching a regex. |
| `pyproject-build-system` | prepare | Edit the `[build-system]` table of `pyproject.toml`: `update_build_requires`, `remove_build_requires`, `requires_external`. |
| `fix-pkg-info` | prepare | Set `PKG-INFO`'s `Metadata-Version` (default `2.4`) and ensure the basic fields. |
| `pin-requires-dist-to-constraint` | wheel assembly | Pin `Requires-Dist` entries to the active constraints. |

```yaml
patch:
  - op: replace-line
    title: Build with the system OpenSSL
    when_version: ">=1.16"
    files:
      - Cargo.toml
    search: 'openssl = .*'
    replace: 'openssl = { version = "0.10", features = ["vendored"] }'
```

### Source providers

`source:` selects where a package's source comes from. The profile is discriminated on `provider:` and unknown fields are rejected.

| Provider | Builds from | Key fields |
| --- | --- | --- |
| `pypi-sdist` (default) | the sdist published on an index | `index_url`, `build_sdist`, `min_release_age` |
| `pypi-prebuilt` | a prebuilt wheel published on an index, never rebuilt | `index_url` |
| `pypi-download` | a URL template, resolved on an index | `download_url` (must contain `{version}`), `download_kind` |
| `github-tag-git` | a git checkout of a GitHub tag | `project_url`, `matcher` (regex with one capture group), `api_url` |
| `github-tag-download` | the source archive of a GitHub tag | same as `github-tag-git` |
| `gitlab-tag-git` | a git checkout of a GitLab tag | `project_url`, `matcher`, `api_url` |
| `gitlab-tag-download` | the source archive of a GitLab tag | same as `gitlab-tag-git` |
| `not-available` | nothing; resolving or downloading fails | (empty) |

`min_release_age` overrides the global `--min-release-age` for that package. The legacy fields `download_source`, `resolver_dist`, `pre_built`, and `wheel_server_url` are still accepted and mapped onto the equivalent provider, but are mutually exclusive with an explicit `source:` at the same or the other level.

## Patches

Unified-diff patch files live under the patches directory, applied during prepare:

- `patches/<name>/` applies to every version of the package.
- `patches/<name>-<version>/` applies to one version.

The `patch:` list in settings handles declarative edits; the patch files handle everything else.

## Constraints

Constraint files in pip format (`--constraints-file FILE`, repeatable, or `-c`/`--constraint` on `plan` and `run`) cap the versions resolution may pick. Separately, `finish` writes the run's install dependencies to `work-dir/constraints.txt` as its own pip constraints file.

## Migrating a legacy corpus

`fromager settings migrate DIR` converts legacy (fromager) settings files to the provider surface. It is a dry run by default; `--write` rewrites the files and materializes patch symlinks, all-or-nothing, failing on any file that cannot be converted safely. `--patches-dir` and `--plugins-dir` override the default locations (the `patches` directory next to `DIR`, and `package_plugins` two levels above it).
