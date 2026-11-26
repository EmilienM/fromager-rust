# ADR 0004: Rust builder image

- Status: Accepted
- Date: 2026-11-26

## Context

M1 proves the builder on Rust packages (maturin, see ADR-0005). Builds need a
reproducible environment with a compiler toolchain, system libraries, Python
headers, uv, and a pinned Rust compiler. The same image is the M4 Konflux
integration target, so it should stay close to Red Hat's builder-image idiom
without fondue's generated, multi-variant machinery.

## Decision

Ship `containerfiles/builder-rust.Containerfile`, hand-written and minimal.

- **Base.** `registry.access.redhat.com/ubi9/python-312-minimal`, digest-pinned
  to the multi-arch manifest
  (`sha256:3c3413652c3cf6aab00587926949ca8884f06b7d28dbbe69508e29aade34e2fe`),
  so every supported architecture builds from the same reference. The minimal
  image ships `microdnf` rather than `dnf`; build dependencies use it.
- **Python.** 3.12 from the base image, plus `python3.12-devel` for `Python.h`
  and `python-3.12.pc`, which PyO3 and cffi builds need.
- **uv.** Pinned to 0.13.10, the release M1 resolves and validates against,
  installed from PyPI with pip.
- **Rust.** Installed with rustup into `/opt/rust` and pinned with
  `RUSTUP_TOOLCHAIN=1.100.0`. 1.100.0 is the minimum the uv 0.13.10 sdist
  requires; pinning the compiler, not the one in the base image, keeps builds
  reproducible when a package carries its own `rust-toolchain.toml`. The
  toolchain is group-writable (gid 0) for OpenShift's arbitrary UID.
- **C toolchain.** `gcc-toolset-14` from RHEL 9 AppStream, activated through
  `PATH`/`LD_LIBRARY_PATH`, matching the fondue builder images; plus `make`,
  `cmake`, `pkg-config`, and `patch`.
- **OpenSSL.** `openssl-devel` plus `OPENSSL_NO_VENDOR=1` so Rust crates link
  the system OpenSSL rather than vendoring their own. The uv system-OpenSSL
  build itself is deferred per ADR-0005; here the package serves general Rust
  and Python C-extension builds.

CI builds and smoke-tests the image in the `builder-image` job when
`containerfiles/**` changes, on `workflow_dispatch`, or with the
`builder-image` PR label.

## Consequences

- Toolchain and uv bumps are explicit one-line changes, reviewed like code.
- The image is deliberately lean; packages needing more system libraries add
  them in a later milestone rather than baking fondue's full dependency set in
  now.
- The base digest and both version pins need periodic refreshes; Dependabot
  does not track Containerfile references.
- M4 Konflux integration builds this image; the manifest-list digest preserves
  multi-arch.
