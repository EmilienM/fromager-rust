"""Minimal PEP 517 backend used by the PEP 517 shim and build tests."""

import importlib
import json
import os
import re
import tomllib
import zipfile

FAIL_ENV = "STUB_BACKEND_FAIL"
RETURN_ENV = "STUB_BACKEND_RETURN"
REQUIRED_ENV_FILE = "require_env.txt"
CONFIG_SETTINGS_FILE = "config_settings.json"
PRESERVE_CASE_FILE = "preserve_case.txt"

# Distinct requirement sets so tests can tell which hook supplied which set.
WHEEL_REQUIREMENTS = ["stub-dep>=1"]
SDIST_REQUIREMENTS = ["stub-sdep>=2"]


def _maybe_fail():
    message = os.environ.get(FAIL_ENV)
    if message is not None:
        raise RuntimeError(f"stub backend failure: {message}")
    if os.path.isfile(REQUIRED_ENV_FILE):
        with open(REQUIRED_ENV_FILE, encoding="utf-8") as fh:
            key, _, value = fh.read().strip().partition("=")
        if os.environ.get(key) != value:
            raise RuntimeError(f"build environment is missing {key}={value}")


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


def get_requires_for_build_wheel(config_settings=None):
    return list(WHEEL_REQUIREMENTS)


def get_requires_for_build_sdist(config_settings=None):
    return list(SDIST_REQUIREMENTS)


def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
    _record_config_settings(wheel_directory, "build-wheel", config_settings)
    print("stub backend: building wheel")
    _maybe_fail()
    name, version = _project_metadata()
    dist = _dist_name(name)
    filename = os.environ.get(RETURN_ENV) or f"{dist}-{version}-py3-none-any.whl"
    if RETURN_ENV not in os.environ:
        # A valid zip wheel: the build stage unpacks and repacks it to add the
        # build tag, so the archive and its .dist-info must be well formed.
        path = os.path.join(wheel_directory, filename)
        with zipfile.ZipFile(path, "w") as archive:
            archive.writestr(f"{dist}/__init__.py", "")
            archive.writestr(
                f"{dist}-{version}.dist-info/METADATA",
                f"Metadata-Version: 2.1\nName: {name}\nVersion: {version}\n",
            )
            archive.writestr(
                f"{dist}-{version}.dist-info/WHEEL",
                "Wheel-Version: 1.0\nGenerator: stub\nRoot-Is-Purelib: true\n"
                "Tag: py3-none-any\n",
            )
            archive.writestr(f"{dist}-{version}.dist-info/RECORD", "")
    return filename


def build_sdist(sdist_directory, config_settings=None):
    _record_config_settings(sdist_directory, "build-sdist", config_settings)
    _maybe_fail()
    # The build stage must install the sdist hook's requirements before this
    # hook runs, so importing them here fails the build if that order is wrong.
    _import_requirements(SDIST_REQUIREMENTS)
    name, version = _project_metadata()
    filename = f"{_dist_name(name)}-{version}.tar.gz"
    with open(os.path.join(sdist_directory, filename), "w", encoding="utf-8") as fh:
        fh.write("stub sdist\n")
    return filename
