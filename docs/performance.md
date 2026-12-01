# Performance

fromager-rust is a bit faster than fromager at building the same wheels from source. How much depends entirely on the shape of the package set: 32% on a Fondue-style set of mostly independent packages, and about 3% on a compile-bound closure like numpy. The gap is orchestration, not compilation. Both tools shell out to the same compilers, so once a build occupies a core, the wall clock belongs to gcc and rustc, not to the tool that scheduled it.

## Benchmarks

Fromager 0.105.0 against fromager-rust 0.1.0, one 16-core x86_64 machine (Fedora, gcc 16), cp312, cold caches, runs taken one at a time. fromager discovers and builds the full closure from top-level pins; fromager-rust receives the closure as explicit pins, since it builds exactly what is pinned.

A Fondue-style set: 16 top-level packages from Fondue's universal set and settings corpus, expanding to a 36-package build closure with compiled content in it (two maturin versions, cython, setuptools-rust).

| | fromager 0.105.0 | fromager-rust 0.1.0 |
| --- | --- | --- |
| Total wall clock | 3m 53.9s | 2m 39.8s |
| Resolve / plan | ~15s | 7.1s |
| Download, unpack, build envs | interleaved with builds | 26.0s, all 36 up front |
| Build the 36 wheels | ~3m 39s, one at a time | 2m 06.6s, parallel scheduler |
| Collect artifacts | during builds (wheel server) | 0.02s, included in the total |
| Peak RSS | 1.12 GiB | 1.17 GiB |
| Result | 36 wheels | identical set |

A three-way run on the same machine shows it is not just fromager's serial mode losing. It uses a 34-package variant of the set, minus tlparse and the second maturin version tlparse pins as its build backend, both compiled packages: fromager's parallel mode runs a metadata pre-scan that rejects tlparse's metadata, so it cannot build that set at all, and the two dropped packages also explain why fromager's serial time drops from 3m 53.9s above to 2m 40.2s here.

| | wall clock |
| --- | --- |
| fromager `bootstrap` (serial) | 2m 40.2s |
| fromager `bootstrap-parallel` | 2m 53.2s |
| fromager-rust | 1m 48.5s |

fromager's parallel mode is slower than its own serial mode on this set. It works in two phases: the compiled build-dependency chain (maturin, cython) is still built serially in phase one, and the quick pure wheels in phase two cannot win back the extra pass. fromager-rust overlaps everything the dependency graph allows in one pass.

The numpy closure (numpy 2.5.5 plus its 22-package build chain, cmake through meson-python) is the counterweight: that workload is compile-bound around one serial chain, so the wall clocks converge (9m 08.8s versus 8m 52.0s, identical wheels). One long compile chain is the same work under any scheduler.

## Why the rewrite is faster

- **Continuous-dispatch scheduling.** A package is dispatched to a bounded worker pool the moment every package it needs at *build* time is complete. There are no batches and no phases, so no worker sits idle while an unrelated ready package waits for a slow sibling to finish a batch. fromager's `bootstrap` builds one package at a time, and its `bootstrap-parallel` (see above) pays for its two-phase design on mixed sets.
- **Build environments are created up front.** `prepare` batches every package's download, unpack, and `uv` venv into a separate stage that finishes before any build starts (26.0s for all 36). fromager creates each build environment as part of the serial build path, so every build waits behind its own environment setup.
- **A faster resolver.** The `plan` stage resolves through `uv lock` against index metadata in about half the time (7.1s versus ~15s), and incompatibilities surface in seconds instead of after minutes of compilation.
- **Startup and plumbing.** One small Rust binary boots instantly and the stages stream state to disk, so re-running a stage after a failure picks up where it left off. This is a minor term next to scheduling.

Peak RSS lands within 50 MiB (1.12 versus 1.17 GiB) and the output is the same wheel set, so the speedup is not bought with materially more memory or different artifacts.

## Where fromager is heading

Fromager has a proposal for [parallel build scheduling](https://fromager.readthedocs.io/en/latest/proposals/build-parallel-scheduling.html) (status: proposed, not implemented) that would close part of the orchestration gap. It proposes three changes:

1. **Continuous scheduling** instead of batches: queue a package the moment its build dependencies are ready.
2. **Opt-in continue-past-failures**: keep going when a failed package is not needed at build time by anything else, and record the failures in a report.
3. **A middle exclusivity mode**: a "truck lane" that runs one heavy build at a time while ordinary builds keep moving, between full sharing and full exclusivity.

fromager-rust's scheduler already implements all three, as of M2: continuous dispatch as described above, a best-effort mode that skips packages whose *runtime* dependency failed (recording them in `partial-failures.json`) while hard-stopping when a *build-time* dependency fails, and a heavy lane that holds one heavy build at a time without blocking ordinary builds. The rewrite effectively started from the design point fromager is proposing to reach, and keeps environment creation batched up front in a separate `prepare` stage, which the proposal does not cover. The remaining gap after that proposal lands would be the resolver and the front-loaded `prepare`, which are outside its scope.
