#!/usr/bin/env python3
"""PEP 517 build backend shim that speaks JSON on stdout.

Invoked by fromage-rust as:

    python pep517_shim.py <command> <source-dir> [<outdir>]
        [--config-setting KEY=VALUE ...]

Commands:
    get-requires-for-build-wheel <source-dir>
    get-requires-for-build-sdist <source-dir>
    build-sdist <source-dir> <outdir>
    build-wheel <source-dir> <outdir>

`build-sdist` and `build-wheel` accept a repeatable `--config-setting KEY=VALUE`
flag, collected into a dict and forwarded as the backend hook's
``config_settings`` argument. The value may contain ``=``: only the first
separator splits the pair. Without flags the hook receives ``None``.

On success the shim writes one JSON object to stdout and exits 0. If the
backend hook raises, it writes ``{"error": "<message>"}`` and exits 2. Usage
errors exit 1. Backend stdout and stderr are redirected to the shim's stderr so
stdout only ever carries JSON.
"""

import importlib
import json
import os
import sys
import tomllib
from typing import Any, Sequence

SOURCE_ONLY_COMMANDS = ("get-requires-for-build-wheel", "get-requires-for-build-sdist")
BUILD_COMMANDS = ("build-sdist", "build-wheel")

USAGE = (
    "usage: pep517_shim.py <command> <source-dir> [<outdir>] "
    "[--config-setting KEY=VALUE ...]\n"
    "commands: get-requires-for-build-wheel, get-requires-for-build-sdist, "
    "build-sdist, build-wheel"
)

DEFAULT_BACKEND = "setuptools.build_meta:__legacy__"


def load_backend(source_dir: str) -> Any:
    """Load the PEP 517 backend declared in ``source_dir/pyproject.toml``.

    A source tree without a ``pyproject.toml`` is a legacy setuptools project
    and uses ``DEFAULT_BACKEND``. ``backend-path`` entries are resolved
    relative to the source tree, which the shim has already changed into, and
    prepended to ``sys.path``.
    """
    build_system = {}
    pyproject = os.path.join(source_dir, "pyproject.toml")
    if os.path.exists(pyproject):
        with open(pyproject, "rb") as fh:
            build_system = tomllib.load(fh).get("build-system", {})
    backend_spec = build_system.get("build-backend", DEFAULT_BACKEND)
    backend_paths = build_system.get("backend-path", [])
    sys.path[0:0] = [os.path.abspath(entry) for entry in backend_paths]
    module_name, _, object_path = backend_spec.partition(":")
    backend = importlib.import_module(module_name)
    for attr in object_path.split(".") if object_path else []:
        backend = getattr(backend, attr)
    return backend


def checked_artifact(outdir: str, filename: str) -> str:
    """Resolve a backend artifact, rejecting missing or escaping paths."""
    root = os.path.realpath(outdir)
    path = os.path.realpath(os.path.join(outdir, filename))
    if os.path.commonpath([path, root]) != root:
        raise RuntimeError(f"backend returned {filename!r}, which is outside {outdir}")
    if not os.path.isfile(path):
        raise RuntimeError(f"backend returned {filename!r}, which does not exist in {outdir}")
    return path


def run(
    command: str,
    source_dir: str,
    outdir: str | None,
    config_settings: dict[str, str],
) -> dict[str, Any]:
    """Load the backend and dispatch ``command``, returning the JSON payload."""
    os.chdir(source_dir)
    backend = load_backend(source_dir)
    if command == "get-requires-for-build-wheel":
        hook = getattr(backend, "get_requires_for_build_wheel", None)
        return {"requires": list(hook(None) if hook else [])}
    if command == "get-requires-for-build-sdist":
        hook = getattr(backend, "get_requires_for_build_sdist", None)
        return {"requires": list(hook(None) if hook else [])}
    assert outdir is not None
    os.makedirs(outdir, exist_ok=True)
    settings = config_settings or None
    if command == "build-sdist":
        filename = backend.build_sdist(outdir, settings)
    else:
        filename = backend.build_wheel(outdir, settings)
    return {"path": checked_artifact(outdir, filename)}


def parse_args(
    argv: Sequence[str],
) -> tuple[str, str, str | None, dict[str, str]] | None:
    """Parse the command line, returning ``None`` for usage errors."""
    if not argv or argv[0] not in SOURCE_ONLY_COMMANDS + BUILD_COMMANDS:
        return None
    command = argv[0]
    positional_count = 1 if command in SOURCE_ONLY_COMMANDS else 2
    positionals: list[str] = []
    config_settings: dict[str, str] = {}
    index = 1
    while index < len(argv):
        argument = argv[index]
        if argument == "--config-setting":
            if index + 1 >= len(argv):
                return None
            key, separator, value = argv[index + 1].partition("=")
            if not separator or not key:
                return None
            config_settings[key] = value
            index += 2
            continue
        if argument.startswith("--"):
            return None
        positionals.append(argument)
        index += 1
    if len(positionals) != positional_count:
        return None
    # Config settings only go to the build hooks, so the get-requires commands
    # reject them rather than silently dropping them.
    if config_settings and positional_count != 2:
        return None
    source_dir = os.path.abspath(positionals[0])
    outdir = os.path.abspath(positionals[1]) if positional_count == 2 else None
    return command, source_dir, outdir, config_settings


def main(argv: Sequence[str]) -> int:
    """Validate arguments, run the command, and emit the JSON result."""
    parsed = parse_args(argv)
    if parsed is None:
        print(USAGE, file=sys.stderr)
        return 1
    command, source_dir, outdir, config_settings = parsed
    # Keep a private handle on the real stdout, then point both fd 1 and
    # sys.stdout at stderr so backend output can never pollute the JSON stream.
    payload_stream = os.fdopen(os.dup(1), "w", encoding="utf-8")
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    try:
        payload = run(command, source_dir, outdir, config_settings)
    except Exception as exc:
        payload = {"error": f"{type(exc).__name__}: {exc}"}
        status = 2
    else:
        status = 0
    json.dump(payload, payload_stream)
    payload_stream.write("\n")
    payload_stream.flush()
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
