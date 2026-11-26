"""Minimal PEP 517 backend used by the PEP 517 shim integration tests."""

import os

FAIL_ENV = "STUB_BACKEND_FAIL"


def _maybe_fail():
    message = os.environ.get(FAIL_ENV)
    if message is not None:
        raise RuntimeError(f"stub backend failure: {message}")


def get_requires_for_build_wheel(config_settings=None):
    return ["stub-dep>=1"]


def get_requires_for_build_sdist(config_settings=None):
    return ["stub-dep>=1"]


def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
    print("stub backend: building wheel")
    _maybe_fail()
    filename = "stub_pkg-1.0.0-py3-none-any.whl"
    with open(os.path.join(wheel_directory, filename), "w", encoding="utf-8") as fh:
        fh.write("stub wheel\n")
    return filename


def build_sdist(sdist_directory, config_settings=None):
    _maybe_fail()
    filename = "stub_pkg-1.0.0.tar.gz"
    with open(os.path.join(sdist_directory, filename), "w", encoding="utf-8") as fh:
        fh.write("stub sdist\n")
    return filename
