"""Minimal PEP 517 backend used by the PEP 517 shim and build tests."""

import importlib
import json
import os
import re
import sys
import time
import tomllib
import zipfile

FAIL_ENV = "STUB_BACKEND_FAIL"
RETURN_ENV = "STUB_BACKEND_RETURN"
REQUIRED_ENV_FILE = "require_env.txt"
CONFIG_SETTINGS_FILE = "config_settings.json"
PRESERVE_CASE_FILE = "preserve_case.txt"
# Seconds to sleep at the start of build_wheel, for scheduler timing tests.
SLEEP_FILE = "sleep.txt"
# Absolute path of a wheel that must already exist, proving a build dependency
# finished before this package started.
REQUIRE_INDEX_FILE = "require_index.txt"
# Marker the tests pre-create empty: each hook appends its name, proving the
# package started. A package that never starts keeps the file empty.
STARTED_FILE = "started.txt"
# Marker the tests pre-create empty: build_wheel overwrites it with the start
# and end timestamps around the hook, so a test can prove whether two builds
# overlapped.
INTERVAL_FILE = "interval.txt"
# Marker the tests pre-create: each hook overwrites it with the interpreter the
# hook was launched with, proving which build venv served the package.
PYTHON_PATH_FILE = "python_path.txt"
# Marker the tests write: the wheel tag the backend emits, such as
# `cp312-cp312-linux_x86_64`. Absent means a pure `py3-none-any` wheel.
WHEEL_TAG_FILE = "wheel_tag.txt"

# Distinct requirement sets so tests can tell which hook supplied which set.
WHEEL_REQUIREMENTS = ["stub-dep>=1"]
SDIST_REQUIREMENTS = ["stub-sdep>=2"]
# Additional `Requires-Dist` lines appended to the wheel METADATA, if present.
REQUIRES_DIST_FILE = "requires_dist.txt"


def _record_start(hook):
    """Append `hook` to started.txt when the tests created the marker."""
    if not os.path.isfile(STARTED_FILE):
        return
    with open(STARTED_FILE, "a", encoding="utf-8") as fh:
        fh.write(hook + "\n")


def _record_python():
    """Record the interpreter path when the tests created the marker."""
    if not os.path.isfile(PYTHON_PATH_FILE):
        return
    with open(PYTHON_PATH_FILE, "w", encoding="utf-8") as fh:
        fh.write(sys.executable + "\n")


def _maybe_fail():
    message = os.environ.get(FAIL_ENV)
    if message is not None:
        raise RuntimeError(f"stub backend failure: {message}")
    if os.path.isfile(REQUIRED_ENV_FILE):
        with open(REQUIRED_ENV_FILE, encoding="utf-8") as fh:
            key, _, value = fh.read().strip().partition("=")
        if os.environ.get(key) != value:
            raise RuntimeError(f"build environment is missing {key}={value}")


def _maybe_require_index():
    """Fail unless the artifact named in require_index.txt already exists."""
    try:
        with open(REQUIRE_INDEX_FILE, encoding="utf-8") as fh:
            path = fh.read().strip()
    except FileNotFoundError:
        return
    if path and not os.path.isfile(path):
        raise RuntimeError(f"required artifact is not in the index yet: {path}")


def _maybe_sleep():
    """Sleep for the seconds named in sleep.txt, if present."""
    try:
        with open(SLEEP_FILE, encoding="utf-8") as fh:
            seconds = float(fh.read().strip())
    except (FileNotFoundError, ValueError):
        return
    if seconds > 0:
        time.sleep(seconds)


def _record_interval():
    """Run the sleep and, when the marker exists, record its start and end.

    The timestamps land in the source tree, which is the hook's working
    directory, so concurrent builds never share a file. A test can then tell
    whether two builds overlapped, independently of the wall clock.
    """
    if not os.path.isfile(INTERVAL_FILE):
        _maybe_sleep()
        return
    start = time.monotonic()
    _maybe_sleep()
    end = time.monotonic()
    with open(INTERVAL_FILE, "w", encoding="utf-8") as fh:
        fh.write(f"{start}\n{end}\n")


def _import_requirements(requirements):
    """Import each requirement's module, proving it was installed first."""
    for requirement in requirements:
        module = re.split(r"[<>=!~\[;\s]", requirement, maxsplit=1)[0]
        importlib.import_module(module.replace("-", "_"))


def _project_metadata():
    """Return the project name and version declared in the source tree."""
    try:
        with open("pyproject.toml", "rb") as fh:
            project = tomllib.load(fh).get("project", {})
    except FileNotFoundError:
        project = {}
    return project.get("name", "stub_pkg"), project.get("version", "1.0.0")


def _dist_name(name):
    """Wheel-normalize a project name per PEP 427.

    Backends such as setuptools preserve the project's case; the marker file
    lets the tests exercise that behavior.
    """
    normalized = re.sub(r"[-_.]+", "_", name)
    if os.path.isfile(PRESERVE_CASE_FILE):
        return normalized
    return normalized.lower()


def _record_config_settings(directory, hook, config_settings):
    """Record the settings the shim forwarded, so tests can assert them."""
    with open(
        os.path.join(directory, CONFIG_SETTINGS_FILE), "w", encoding="utf-8"
    ) as fh:
        json.dump({"hook": hook, "config_settings": config_settings}, fh)


def _wheel_tag():
    """Return the wheel tag named in wheel_tag.txt, or the pure default."""
    try:
        with open(WHEEL_TAG_FILE, encoding="utf-8") as fh:
            tag = fh.read().strip()
    except FileNotFoundError:
        return "py3-none-any"
    return tag or "py3-none-any"


def get_requires_for_build_wheel(config_settings=None):
    _record_start("get-requires-for-build-wheel")
    _record_python()
    _maybe_require_index()
    return list(WHEEL_REQUIREMENTS)


def get_requires_for_build_sdist(config_settings=None):
    _record_start("get-requires-for-build-sdist")
    _record_python()
    _maybe_require_index()
    return list(SDIST_REQUIREMENTS)


def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
    _record_start("build-wheel")
    _record_python()
    _record_config_settings(wheel_directory, "build-wheel", config_settings)
    print("stub backend: building wheel")
    _maybe_require_index()
    _maybe_fail()
    _record_interval()
    name, version = _project_metadata()
    dist = _dist_name(name)
    tag = _wheel_tag()
    filename = os.environ.get(RETURN_ENV) or f"{dist}-{version}-{tag}.whl"
    if RETURN_ENV not in os.environ:
        # A valid zip wheel: the build stage unpacks and repacks it to add the
        # build tag, so the archive and its .dist-info must be well formed.
        path = os.path.join(wheel_directory, filename)
        metadata = f"Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n"
        try:
            with open(REQUIRES_DIST_FILE, encoding="utf-8") as fh:
                metadata += fh.read()
        except FileNotFoundError:
            pass
        with zipfile.ZipFile(path, "w") as archive:
            archive.writestr(f"{dist}/__init__.py", "")
            archive.writestr(
                f"{dist}-{version}.dist-info/METADATA",
                metadata,
            )
            archive.writestr(
                f"{dist}-{version}.dist-info/WHEEL",
                "Wheel-Version: 1.0\nGenerator: stub\nRoot-Is-Purelib: true\n"
                f"Tag: {tag}\n",
            )
            archive.writestr(f"{dist}-{version}.dist-info/RECORD", "")
    return filename


def build_sdist(sdist_directory, config_settings=None):
    _record_start("build-sdist")
    _record_python()
    _record_config_settings(sdist_directory, "build-sdist", config_settings)
    _maybe_require_index()
    _maybe_fail()
    # The build stage must install the sdist hook's requirements before this
    # hook runs, so importing them here fails the build if that order is wrong.
    _import_requirements(SDIST_REQUIREMENTS)
    name, version = _project_metadata()
    filename = f"{_dist_name(name)}-{version}.tar.gz"
    with open(os.path.join(sdist_directory, filename), "w", encoding="utf-8") as fh:
        fh.write("stub sdist\n")
    return filename
