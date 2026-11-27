# fromager-rust demo, recorded with VHS (https://github.com/charmbracelet/vhs).
#
# Build the binary first, then record from the repository root:
#
#   cargo build --release -p fromager-cli
#   vhs docs/demo/demo.tape
#
# The run builds real packages from PyPI, so it needs network access for the
# plan and prepare steps, plus uv on PATH. The work directory lives outside
# the repository (FROMAGER_DEMO_DIR, default $TMPDIR/fromager-demo) so cargo
# never mistakes an unpacked sdist for part of this workspace.

Output docs/images/demo.gif

Require jq

Set Shell bash
Set FontFamily "JetBrains Mono"
Set FontSize 16
Set Width 1200
Set Height 760
Set Padding 24
Set Margin 16
Set MarginFill "#1e1e2e"
Set BorderRadius 10
Set WindowBar Colorful
Set Theme "Catppuccin Mocha"
Set TypingSpeed 45ms
Set WaitTimeout 5m
Set WaitPattern /❯$/

# Setup, not recorded: helpers, the release binary on PATH, a fresh work dir.
Hide
Type `source docs/demo/narrate.sh && export PATH="$PWD/target/release:$PATH" && D="${FROMAGER_DEMO_DIR:-${TMPDIR:-/tmp}/fromager-demo}" && rm -rf "$D" && mkdir -p "$D" && cp -r docs/demo/settings docs/demo/settings.yaml docs/demo/package-plugins "$D"/ && cd "$D" && clear`
Enter
Sleep 1s
Show

# Intro
Hide
Type `scene "fromager-rust" "Builds Python wheels from source with one Rust binary." "" "In this demo:" "  0. migrate legacy fromager settings" "  1-4. build maturin (Rust) and flit_core (pure Python)" "       for CPython 3.12 and 3.14, step by step"`
Enter
Sleep 500ms
Show
Sleep 6s
Type "fromager --version"
Enter
Sleep 3s

# Step 0: settings migration
Hide
Type `scene "Step 0: Migrate legacy settings" "Old fromager settings files convert to the new provider config." "It is a dry run by default: it reports what would change and writes nothing."`
Enter
Sleep 500ms
Show
Sleep 5s
Type "cat settings/numpy-cuda.yaml"
Enter
Sleep 4s
Type "fromager settings migrate --plugins-dir package-plugins settings"
Enter
Wait
Sleep 8s

# Step 1: plan
Hide
Type `scene "Step 1: plan" "Solve the whole dependency closure up front with uv, once per Python target," "so version conflicts show up in seconds, before anything compiles." "settings.yaml asks for two targets: cp312 (primary) and cp314."`
Enter
Sleep 500ms
Show
Sleep 6s
Type "cat settings.yaml"
Enter
Sleep 4s
Type "fromager plan --settings-dir settings maturin==1.16.0 flit_core==4.2.0"
Enter
Wait
Sleep 3s
Type `grep -m1 -A4 'name = "maturin"' work/plan.lock`
Enter
Sleep 6s

# Step 2: prepare
Hide
Type `scene "Step 2: prepare" "Download each sdist, check its SHA-256 against plan.lock, unpack it safely," "vendor Rust crates, and create one build venv per package and target." "This is the last step that uses the network."`
Enter
Sleep 500ms
Show
Sleep 6s
Type "fromager prepare --settings-dir settings"
Enter
Wait
Sleep 3s
Type "ls work/sources work/venvs"
Enter
Sleep 5s

# Step 3: build. The compile takes minutes, so the recording skips ahead.
Hide
Type `scene "Step 3: build (offline)" "Run each package's PEP 517 hooks through a small Python shim, with no network." "maturin compiles once per Python; pure-Python flit_core builds once and is reused." "Compiling maturin takes a few minutes, so the recording skips ahead."`
Enter
Sleep 500ms
Show
Sleep 7s
Type "fromager build --settings-dir settings --offline"
Enter
Sleep 4s
Hide
Wait@20m
Show
Sleep 4s

# Step 4: finish
Hide
Type `scene "Step 4: finish" "Collect the wheels, sdists and build-order.json into one artifact directory."`
Enter
Sleep 500ms
Show
Sleep 4s
Type "fromager finish"
Enter
Wait
Sleep 2s
Type "ls artifact"
Enter
Sleep 5s
Type `jq -r '.[] | "\(.dist) \(.version)  target=\(.target)  reused=\(.reused)"' artifact/build-order.json`
Enter
Sleep 8s

# Outro
Hide
Type `scene "That's fromager-rust" "One binary: config-driven, solver-planned, offline builds." "" "Re-record this demo with: vhs docs/demo/demo.tape"`
Enter
Sleep 500ms
Show
Sleep 6s
