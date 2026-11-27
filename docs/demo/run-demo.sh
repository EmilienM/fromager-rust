#!/usr/bin/env bash
# Demo driver for fromager-rust.
#
# Record with:
#   asciinema rec --command "bash docs/demo/run-demo.sh" docs/demo/demo.cast
# Render the README GIF with:
#   agg --speed 3 --cols 100 --rows 30 docs/demo/demo.cast docs/images/demo.gif
#
# Runs from any directory; everything is repo-relative except the scratch
# work dir, which stays OUTSIDE the repo so cargo never mistakes an
# unpacked sdist for part of this workspace.
set -euo pipefail

cd "$(dirname "$0")/../.."
FROMAGER=${FROMAGER:-./target/release/fromager}
DEMO_DIR=${FROMAGER_DEMO_DIR:-${TMPDIR:-/tmp}/fromager-demo}

rm -rf "$DEMO_DIR"
mkdir -p "$DEMO_DIR"

# A comfortable recording size.
stty cols 100 rows 30 2>/dev/null || true

banner() { printf '\033[1;36m== %s ==\033[0m\n' "$1"; }
pause() { sleep "${DEMO_PAUSE:-1.5}"; }

clear
banner "fromager-rust: wheels from source, one run, two Pythons"
"$FROMAGER" --version
pause 2

clear
banner "1. Migrate legacy settings (dry run by default)"
"$FROMAGER" settings migrate \
    --plugins-dir docs/demo/package-plugins \
    docs/demo/settings
pause 3

clear
banner "2. Build cp312 (primary) and cp314 in one run"
banner "   compiled packages build per target; pure wheels are reused"
"$FROMAGER" run \
    --work-dir "$DEMO_DIR/work" \
    --artifact-dir "$DEMO_DIR/artifact" \
    --settings-dir docs/demo/settings \
    --target cp312 --target cp314 \
    maturin==1.16.0 flit_core==4.2.0

clear
banner "3. One artifact dir, both targets served"
ls -1 "$DEMO_DIR/artifact"
pause 2
banner "   build-order: maturin once per target, flit_core built once and reused"
jq -r '.[] | "   \(.dist)  target=\(.target)  reused=\(.reused)"' \
    "$DEMO_DIR/artifact/build-order.json"
pause 3

banner "config-driven wheel builds, Konflux-ready, one binary."
pause 2
