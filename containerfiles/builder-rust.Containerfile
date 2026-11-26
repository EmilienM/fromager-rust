# Rust builder image for fromager-rust.
#
# Base: Red Hat UBI9 Python 3.12 minimal, digest-pinned to the multi-arch
# manifest so the same build works on amd64, arm64, s390x, and ppc64le.
#
# The image carries everything a source build needs: the Python 3.12 runtime and
# headers, uv, a pinned Rust toolchain, and the C/C++ toolchain plus system
# libraries that Rust crates and Python extension modules link against.
FROM registry.access.redhat.com/ubi9/python-312-minimal@sha256:3c3413652c3cf6aab00587926949ca8884f06b7d28dbbe69508e29aade34e2fe

# The base image runs as UID 1001; package installs need root. The final image
# switches back to the unprivileged user.
USER 0

# The minimal base ships microdnf, not dnf. Build dependencies:
# - gcc-toolset-14 + make: C/C++ compiler and the linker cargo invokes
# - python3.12-devel: Python.h and python-3.12.pc for extension modules (PyO3, cffi)
# - openssl-devel: lets Rust crates link the system OpenSSL instead of vendoring one
# - cmake, pkg-config, patch: common source build steps
# - tar, gzip, xz: source archive handling
RUN microdnf install -y \
        cmake \
        gcc-toolset-14 \
        make \
        openssl-devel \
        patch \
        pkg-config \
        python3.12-devel \
        tar \
        gzip \
        xz \
    && microdnf clean all

# gcc-toolset-14 installs under /opt/rh, which is not on the default PATH.
# LD_LIBRARY_PATH is needed because the toolset linker lacks a RUNPATH for
# libctf.so.
ENV PATH=/opt/rh/gcc-toolset-14/root/usr/bin:${PATH} \
    LD_LIBRARY_PATH=/opt/rh/gcc-toolset-14/root/usr/lib64:/opt/rh/gcc-toolset-14/root/usr/lib \
    PKG_CONFIG_PATH=/opt/rh/gcc-toolset-14/root/usr/lib64/pkgconfig

# Link crates against the system OpenSSL (openssl-sys honours this) so built
# wheels use the OS TLS stack, which the FIPS and crypto-evidence work needs.
ENV OPENSSL_NO_VENDOR=1

# uv drives dependency resolution and the per-package build venvs. Pin the
# exact version; 0.13.10 is the release M1 was validated against.
RUN python3 -m pip install --no-cache-dir uv==0.13.10

# Rust toolchain via rustup into a shared prefix. RUSTUP_TOOLCHAIN pins the
# compiler for every cargo invocation, regardless of any rust-toolchain.toml in
# a package source tree. 1.100.0 is the minimum the uv 0.13.10 sdist requires.
ENV RUSTUP_HOME=/opt/rust/rustup \
    CARGO_HOME=/opt/rust/cargo
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --profile minimal --default-toolchain 1.100.0 --no-modify-path \
    && rm -rf "${RUSTUP_HOME}/downloads" "${RUSTUP_HOME}/tmp" \
    && chgrp -R 0 /opt/rust \
    && chmod -R g=u /opt/rust
ENV PATH=/opt/rust/cargo/bin:${PATH} \
    RUSTUP_TOOLCHAIN=1.100.0

# Builds run in /work. Group 0 and group-writable so an arbitrary UID (OpenShift)
# can write here.
RUN mkdir -p /work && chgrp 0 /work && chmod g=u /work
WORKDIR /work

USER 1001
