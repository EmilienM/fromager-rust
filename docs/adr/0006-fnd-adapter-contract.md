# ADR 0006: The fnd adapter contract

Date: 2026-11-26
Status: Accepted

## Context

Fondue (`fnd`) drives fromager as a black box, from the output directory:

```
fromager --settings-file <root>/overrides/settings.yaml \
         --settings-dir <root>/overrides/settings \
         --patches-dir <root>/overrides/patches \
         --constraints-file <root>/<each constraint set> \
         --no-network-isolation \
         bootstrap [--cache-wheel-server-url <stage index url>] NAME==VERSION
```

Global flags precede the subcommand in any order and `--constraints-file` may
repeat; one `bootstrap` runs per pin, sequentially, into a shared output
directory. fnd also runs `package list-versions --ignore-no-versions --format
json NAME`, then reads `work-dir/graph.json`, `wheels-repo/downloads/`,
`sdists-repo/builds/`, and the exit code. Credentials live in `NETRC`.

## Decision

fromager-rust accepts that invocation unchanged. The global flags are defined
on the top-level command, not as clap `global` arguments, which would collide
with the stages' own flags; a stage flag overrides the global value it
repeats. `--no-network-isolation` is accepted and has no effect, because uv's
offline mode is our own `--offline`.

`bootstrap` runs plan, prepare, build, and collection with the work directory
at `work-dir/`, then maps the finish output onto fromager's layout under the
current directory. It exits 0 only on a complete run, 1 on a hard failure, and
3 on a best-effort run with recorded failures (which skips collection).

`--cache-wheel-server-url` adds a gate before each build: a wheel matching the
canonical name, the exact parsed version, and the build tag this build would
produce is downloaded with its published SHA-256 digest and the build is
skipped; anything else rebuilds. The cache is also an extra index for
build-requirement installs, and `NETRC` is passed through to uv. The gate's
own HTTP requests do not authenticate in M2: an authenticated cache is skipped
with a warning, and packages are rebuilt. A failed download of a matched wheel
also rebuilds; only a digest mismatch aborts.

The seam in fondue is one line: its `fromager_command` reads `FONDUE_FROMAGER`
for the binary path, behind R10 (out of scope here).

## Known divergences

- Top-level requirement strings are normalized to `name==version`, without
  extras or markers.
- `graph.json` nodes are emitted in lexicographic key order, not insertion
  order.
- `package list-versions` emits the real `cooldown` status (`""`, `skipped`,
  `blocked`, or `available`) from M3 on; see ADR 0007.

fnd reads the graph by key, the artifacts, and the exit code; these do not
affect it, and fromager-rust can replace fromager behind the env seam.
