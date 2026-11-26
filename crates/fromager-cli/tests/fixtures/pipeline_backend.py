"""Minimal PEP 517 backend for the hermetic `fromage run` pipeline test.

Unlike the build-stage stub, this backend returns no build requirements and
produces artifacts that are valid on disk: a zip wheel and a gzipped tar
source distribution. That lets `uv lock`, `uv venv`, the shim, and the finish
stage run without any network access.
"""

import os
import re
import tarfile
import tomllib
import zipfile


def _project():
    with open("pyproject.toml", "rb") as fh:
        project = tomllib.load(fh)["project"]
    return project["name"], project["version"]


def _dist_name(name):
    return re.sub(r"[-_.]+", "_", name).lower()


def get_requires_for_build_wheel(config_settings=None):
    return []


def get_requires_for_build_sdist(config_settings=None):
    return []


def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
    name, version = _project()
    dist = _dist_name(name)
    filename = f"{dist}-{version}-py3-none-any.whl"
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
    name, version = _project()
    dist = _dist_name(name)
    filename = f"{dist}-{version}.tar.gz"
    path = os.path.join(sdist_directory, filename)
    with tarfile.open(path, "w:gz") as archive:
        for member in ("pyproject.toml", "backend", "src"):
            archive.add(member, arcname=f"{dist}-{version}/{member}")
    return filename
