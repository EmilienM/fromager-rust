//! End-to-end tests against PyPI and real builds.
//!
//! These tests are compiled only with the `e2e` feature and use the network:
//! they resolve `flit_core`, `pip`, and `maturin` from PyPI, download their
//! source distributions, and build them. The pip tests are the CI flow; the
//! maturin tests vendor its crates and prove an offline Rust build but are
//! too slow for CI and run only locally. They invoke the CLI binary like a
//! user would. The binary is located next to the test harness because Cargo
//! sets `CARGO_BIN_EXE_*` only for integration tests, not for unit tests.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::thread;
    use std::time::{Duration, Instant};

    use fromager_core::artifact::find_oras;
    use fromager_core::migrate::{MigrateOptions, migrate};
    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    /// Version pinned by the plan-stage `uv.lock` fixture.
    const PIN: &str = "flit_core==4.2.0";
    /// Wheel expected in the artifact directory, tagged with build tag 0.
    const WHEEL: &str = "flit_core-4.2.0-0-py3-none-any.whl";
    /// maturin version pinned for the Rust build proof.
    const MATURIN_PIN: &str = "maturin==1.16.0";
    /// Build tag produced by the `overrides/settings/maturin.yaml` changelog,
    /// which holds one entry.
    const MATURIN_TAG: &str = "1";
    /// pip version pinned for the CI e2e flow.
    const PIP_PIN: &str = "pip==26.3";
    /// Wheel expected in the artifact directory, tagged with the build tag 1
    /// from the `overrides/settings/pip.yaml` changelog, which holds one entry.
    const PIP_WHEEL: &str = "pip-26.3-1-py3-none-any.whl";
    /// CPython 3.12 interpreter and ABI tags of the compiled wheel.
    const MATURIN_TAGS: &str = "cp312-cp312";
    /// The four fromager metadata files embedded in every built wheel.
    const FROMAGER_METADATA: [&str; 4] = [
        "fromager-build-settings",
        "fromager-build-system-requirements.txt",
        "fromager-build-backend-requirements.txt",
        "fromager-build-sdist-requirements.txt",
    ];
    /// stevedore release built from its GitHub tag archive.
    const GITHUB_PIN: &str = "stevedore==5.4.1";
    /// Tag whose archive the GitHub provider downloads.
    const GITHUB_TAG: &str = "5.4.1";
    /// Repository behind the tag-download e2e.
    const GITHUB_PROJECT_URL: &str = "https://github.com/python-wheel-build/stevedore-test-repo";
    /// Prefix of the GitHub tag archive URL the build order records.
    const GITHUB_TARBALL_PREFIX: &str =
        "https://api.github.com/repos/python-wheel-build/stevedore-test-repo/tarball/";
    /// Wheel built from the tag archive, carrying build tag 0.
    const GITHUB_WHEEL: &str = "stevedore-5.4.1-0-py3-none-any.whl";
    /// `.dist-info` directory of the built stevedore wheel.
    const GITHUB_DIST_INFO: &str = "stevedore-5.4.1.dist-info";
    /// Upstream flit_core wheel the prebuilt e2e adopts unchanged.
    const PREBUILT_WHEEL: &str = "flit_core-4.2.0-py3-none-any.whl";
    /// A release-age cooldown longer than any flit_core release's age.
    const COOLDOWN_DAYS: &str = "3650";

    /// Locate the `fromager` binary built alongside the test harness.
    fn fromager_binary() -> PathBuf {
        let test_binary = std::env::current_exe().expect("locating the test executable");
        find_fromager_binary(&test_binary).unwrap_or_else(|| {
            panic!(
                "the fromager binary is missing near the test executable at {}",
                test_binary.display()
            )
        })
    }

    /// Find `target/<profile>/fromager` starting from the test executable.
    ///
    /// Cargo places unittest binaries at `target/<profile>/deps/<name>-<hash>`,
    /// but the exact depth is not stable across toolchains (some nest them
    /// under `target/<profile>/build/<pkg>/<hash>/deps/`), so walk up the
    /// ancestors until a profile directory containing the `fromager` binary
    /// is found.
    fn find_fromager_binary(test_binary: &Path) -> Option<PathBuf> {
        test_binary.ancestors().find_map(|dir| {
            let name = dir.file_name()?.to_str()?;
            if !matches!(name, "debug" | "release") {
                return None;
            }
            let binary = dir.join("fromager");
            binary.is_file().then_some(binary)
        })
    }

    #[test]
    fn test_find_fromager_binary_walks_up_to_the_profile_dir() {
        let target =
            std::env::temp_dir().join(format!("fromager-e2e-binary-test-{}", std::process::id()));
        let cleanup = |path: &Path| {
            let _ = std::fs::remove_dir_all(path);
        };
        cleanup(&target);

        // The classic layout: target/debug/deps/fromager-<hash>.
        let debug = target.join("debug");
        std::fs::create_dir_all(debug.join("deps")).unwrap();
        std::fs::write(debug.join("fromager"), b"#!/bin/true").unwrap();
        let classic = debug.join("deps").join("fromager-abc123");
        std::fs::write(&classic, b"").unwrap();
        assert_eq!(find_fromager_binary(&classic), Some(debug.join("fromager")));

        // The deeper layout seen on CI runners:
        // target/debug/build/fromager-cli/<hash>/deps/fromager-<hash>.
        let nested = debug
            .join("build")
            .join("fromager-cli")
            .join("d6840968")
            .join("deps")
            .join("fromager-def456");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, b"").unwrap();
        assert_eq!(find_fromager_binary(&nested), Some(debug.join("fromager")));

        // No profile directory above the executable: not found.
        let orphan = target.join("orphan");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("fromager-xyz"), b"").unwrap();
        assert_eq!(find_fromager_binary(&orphan.join("fromager-xyz")), None);

        cleanup(&target);
    }

    /// Run the CLI in `root`, writing the combined output to `log_name`.
    fn run_cli(root: &Path, args: &[&str], log_name: &str) -> Output {
        let output = Command::new(fromager_binary())
            .args(args)
            .current_dir(root)
            .env_remove("VIRTUAL_ENV")
            .env_remove("UV_OFFLINE")
            .output()
            .expect("running the fromager binary");
        let log = format!(
            "$ fromager {}\n\n--- stdout ---\n{}--- stderr ---\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        fs::write(root.join(log_name), log).expect("writing the run log");
        output
    }

    /// Assert that a CLI run succeeded, showing its log otherwise.
    fn assert_success(output: &Output, root: &Path, log_name: &str) {
        assert!(
            output.status.success(),
            "fromager exited with {:?}; log at {}\n{}",
            output.status.code(),
            root.join(log_name).display(),
            fs::read_to_string(root.join(log_name)).unwrap_or_default()
        );
    }

    /// The per-package settings directory shipped with the repository.
    ///
    /// The test binary is compiled from `crates/fromager-cli`, so the manifest
    /// directory points two levels below the repository root.
    fn settings_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../overrides/settings")
    }

    fn sha256(path: &Path) -> String {
        let bytes = fs::read(path).expect("reading the file to hash");
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Assert that `artifact_dir` holds the expected flit_core wheel.
    fn assert_flit_core_artifact(artifact_dir: &Path) {
        let wheel = artifact_dir.join(WHEEL);
        assert!(wheel.is_file(), "missing artifact {}", wheel.display());
        let archive = zip::ZipArchive::new(fs::File::open(&wheel).unwrap())
            .expect("the artifact wheel must be a valid zip");
        assert!(
            archive
                .file_names()
                .any(|name| name.is_ok_and(|name| name.starts_with("flit_core/"))),
            "the artifact wheel must contain flit_core/"
        );
        assert!(
            artifact_dir.join("build-order.json").is_file(),
            "the collected build order must be present"
        );
    }

    /// Assert that `artifact_dir` holds the pip wheel carrying the changelog
    /// build tag and the four fromager metadata files in its `.dist-info`.
    fn assert_pip_artifact(artifact_dir: &Path) {
        let wheel = artifact_dir.join(PIP_WHEEL);
        assert!(wheel.is_file(), "missing artifact {}", wheel.display());
        let archive = zip::ZipArchive::new(fs::File::open(&wheel).unwrap())
            .expect("the artifact wheel must be a valid zip");
        for metadata in FROMAGER_METADATA {
            let expected = format!("pip-26.3.dist-info/{metadata}");
            assert!(
                archive
                    .file_names()
                    .any(|name| name.is_ok_and(|name| name.as_ref() == expected.as_str())),
                "the artifact wheel must contain {expected}"
            );
        }
        assert!(
            artifact_dir.join("build-order.json").is_file(),
            "the collected build order must be present"
        );
    }

    /// Find the compiled, platform-tagged maturin wheel serving `tags` in
    /// `artifact_dir`, for example `cp312-cp312` or `cp314-cp314`.
    fn maturin_wheel_tagged(artifact_dir: &Path, tags: &str) -> PathBuf {
        let prefix = format!("maturin-1.16.0-{MATURIN_TAG}-{tags}-");
        let wheels: Vec<PathBuf> = fs::read_dir(artifact_dir)
            .expect("reading the artifact directory")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".whl"))
            })
            .collect();
        assert_eq!(
            wheels.len(),
            1,
            "expected exactly one {prefix}*.whl in {}",
            artifact_dir.display()
        );
        let wheel = wheels.into_iter().next().unwrap();
        let name = wheel.file_name().unwrap().to_str().unwrap();
        let platform = name
            .strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix(".whl"));
        assert!(
            platform.is_some_and(|platform| !platform.is_empty()),
            "the maturin wheel must be platform-tagged, got {name}"
        );
        wheel
    }

    /// Find the compiled, platform-tagged maturin wheel for the default
    /// cp312 target in `artifact_dir`.
    fn maturin_wheel(artifact_dir: &Path) -> PathBuf {
        maturin_wheel_tagged(artifact_dir, MATURIN_TAGS)
    }

    /// Assert that `wheel` is a compiled maturin wheel with the four fromager
    /// metadata files in its `.dist-info` directory.
    fn assert_maturin_wheel_metadata(wheel: &Path) {
        let archive = zip::ZipArchive::new(fs::File::open(wheel).unwrap())
            .expect("the artifact wheel must be a valid zip");
        for metadata in FROMAGER_METADATA {
            let expected = format!("maturin-1.16.0.dist-info/{metadata}");
            assert!(
                archive
                    .file_names()
                    .any(|name| name.is_ok_and(|name| name.as_ref() == expected.as_str())),
                "the artifact wheel must contain {expected}"
            );
        }
    }

    /// Assert that `artifact_dir` holds the compiled maturin wheel with the
    /// four fromager metadata files in its `.dist-info` directory.
    fn assert_maturin_artifact(artifact_dir: &Path) {
        assert_maturin_wheel_metadata(&maturin_wheel(artifact_dir));
    }

    /// Assert that prepare vendored maturin's crates and pointed cargo at them.
    fn assert_vendored_maturin(work: &Path) {
        let source = work.join("sources").join("maturin-1.16.0");
        let vendor = source.join("vendor");
        assert!(
            vendor.is_dir(),
            "prepare must vendor the crates into {}",
            vendor.display()
        );
        let crates = fs::read_dir(&vendor)
            .expect("reading the vendor directory")
            .filter(|entry| entry.as_ref().is_ok_and(|entry| entry.path().is_dir()))
            .count();
        assert!(
            crates > 0,
            "the vendor directory must hold at least one crate"
        );
        let config = source.join(".cargo").join("config.toml");
        let contents = fs::read_to_string(&config)
            .unwrap_or_else(|_| panic!("prepare must write {}", config.display()));
        assert!(
            contents.contains("replace-with = \"vendored-sources\""),
            "the cargo config must replace crates-io with vendored sources, got:\n{contents}"
        );
        assert!(
            contents.contains("directory = \"vendor\""),
            "the cargo config must point at the vendor directory, got:\n{contents}"
        );
    }

    /// Write `<root>/settings/<package>.yaml` and return the settings directory.
    ///
    /// The file name is the canonical package name, matching
    /// `load_package_settings`.
    fn package_settings_dir(root: &Path, package: &str, contents: &str) -> PathBuf {
        let dir = root.join("settings");
        fs::create_dir_all(&dir).expect("creating the package settings directory");
        fs::write(dir.join(format!("{package}.yaml")), contents)
            .expect("writing the package settings file");
        dir
    }

    /// Read a JSON document, naming the path when it is missing or invalid.
    fn read_json(path: &Path) -> serde_json::Value {
        let contents = fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("reading {}: {err}", path.display()));
        serde_json::from_str(&contents)
            .unwrap_or_else(|err| panic!("parsing {}: {err}", path.display()))
    }

    /// The single build-order entry recorded for `dist`.
    fn build_order_entry(artifact_dir: &Path, dist: &str) -> serde_json::Value {
        let entries = read_json(&artifact_dir.join("build-order.json"));
        let entries = entries
            .as_array()
            .expect("build-order.json must be an array");
        let mut matching = entries.iter().filter(|entry| entry["dist"] == dist);
        let entry = matching
            .next()
            .unwrap_or_else(|| panic!("build-order.json must hold an entry for {dist}"))
            .clone();
        assert!(
            matching.next().is_none(),
            "build-order.json must hold exactly one entry for {dist}"
        );
        entry
    }

    /// The build-order entries recorded for `dist`, in file order.
    ///
    /// A multi-target run records one entry per target under a `@<target>`
    /// key, so the single-entry [`build_order_entry`] helper does not apply.
    fn build_order_entries(artifact_dir: &Path, dist: &str) -> Vec<serde_json::Value> {
        let entries = read_json(&artifact_dir.join("build-order.json"));
        let entries = entries
            .as_array()
            .expect("build-order.json must be an array");
        entries
            .iter()
            .filter(|entry| entry["dist"] == dist)
            .cloned()
            .collect()
    }

    /// The entry names of a wheel archive.
    fn wheel_entries(wheel: &Path) -> Vec<String> {
        let archive = zip::ZipArchive::new(fs::File::open(wheel).unwrap())
            .expect("the wheel must be a valid zip");
        archive
            .file_names()
            .filter_map(Result::ok)
            .map(|name| name.into_owned())
            .collect()
    }

    /// Assert that the built wheel `name` carries `entry` and the four
    /// fromager metadata files in `dist_info`.
    fn assert_built_wheel(artifact_dir: &Path, name: &str, dist_info: &str, entry: &str) {
        let wheel = artifact_dir.join(name);
        assert!(wheel.is_file(), "missing artifact {}", wheel.display());
        let names = wheel_entries(&wheel);
        assert!(
            names.iter().any(|name| name == entry),
            "{name} must contain {entry}"
        );
        for metadata in FROMAGER_METADATA {
            let expected = format!("{dist_info}/{metadata}");
            assert!(
                names.iter().any(|name| name == &expected),
                "{name} must contain {expected}"
            );
        }
    }

    /// Assert that the root graph node holds `key` as a top-level pin.
    fn assert_toplevel_edge(graph: &serde_json::Value, key: &str) {
        let edges = graph[""]["edges"]
            .as_array()
            .expect("graph.json must hold a root node with edges");
        assert!(
            edges
                .iter()
                .any(|edge| edge["key"] == key && edge["req_type"] == "toplevel"),
            "the root must connect to {key} as a top-level pin: {edges:?}"
        );
    }

    #[test]
    fn test_e2e_flit_core() {
        // Arrange
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();

        // Act: run the whole pipeline.
        let output = run_cli(
            root.path(),
            &[
                "run",
                "--work-dir",
                &work_arg,
                "--artifact-dir",
                &artifact_arg,
                PIN,
            ],
            "run.log",
        );

        // Assert: exit 0 and a valid wheel containing flit_core/.
        assert_success(&output, root.path(), "run.log");
        assert_flit_core_artifact(&artifact);

        // Assert: the collected wheel is a byte-for-byte copy of the built
        // one, and collecting it again yields the same digest.
        let digest = sha256(&artifact.join(WHEEL));
        assert_eq!(
            sha256(&work.join("index").join(WHEEL)),
            digest,
            "the artifact wheel must match the wheel built in the work dir"
        );
        let again = root.path().join("artifact-again");
        let again_arg = again.display().to_string();
        let output = run_cli(
            root.path(),
            &[
                "finish",
                "--work-dir",
                &work_arg,
                "--artifact-dir",
                &again_arg,
            ],
            "finish.log",
        );
        assert_success(&output, root.path(), "finish.log");
        assert_eq!(
            sha256(&again.join(WHEEL)),
            digest,
            "the artifact sha256 must be stable across collections"
        );
    }

    #[test]
    fn test_e2e_flit_core_offline_build() {
        // Arrange
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();

        // Act: plan and prepare online, then build from the warmed cache only.
        let steps: [(&[&str], &str); 4] = [
            (&["plan", "--work-dir", &work_arg, PIN], "plan.log"),
            (&["prepare", "--work-dir", &work_arg], "prepare.log"),
            (
                &["build", "--work-dir", &work_arg, "--offline"],
                "build.log",
            ),
            (
                &[
                    "finish",
                    "--work-dir",
                    &work_arg,
                    "--artifact-dir",
                    &artifact_arg,
                ],
                "finish.log",
            ),
        ];
        for (args, log_name) in steps {
            let output = run_cli(root.path(), args, log_name);
            assert_success(&output, root.path(), log_name);
        }

        // Assert: the offline build produced the same artifact shape.
        assert_flit_core_artifact(&artifact);
    }

    #[test]
    fn test_e2e_maturin() {
        // Arrange
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();
        let settings_arg = settings_dir().display().to_string();

        // Act: run the whole pipeline with the shipped maturin settings, which
        // add one changelog entry (build tag 1) and a cargo job budget.
        let output = run_cli(
            root.path(),
            &[
                "run",
                "--work-dir",
                &work_arg,
                "--artifact-dir",
                &artifact_arg,
                "--settings-dir",
                &settings_arg,
                MATURIN_PIN,
            ],
            "run.log",
        );

        // Assert: a compiled, tagged wheel with the embedded metadata, built
        // from cargo-vendored crates.
        assert_success(&output, root.path(), "run.log");
        assert_maturin_artifact(&artifact);
        assert_vendored_maturin(&work);
    }

    #[test]
    fn test_e2e_maturin_offline_build() {
        // Arrange
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();
        let settings_arg = settings_dir().display().to_string();

        // Act: plan and prepare online, then build from the vendored crates.
        let steps: [(&[&str], &str); 4] = [
            (&["plan", "--work-dir", &work_arg, MATURIN_PIN], "plan.log"),
            (&["prepare", "--work-dir", &work_arg], "prepare.log"),
            (
                &[
                    "build",
                    "--work-dir",
                    &work_arg,
                    "--settings-dir",
                    &settings_arg,
                    "--offline",
                ],
                "build.log",
            ),
            (
                &[
                    "finish",
                    "--work-dir",
                    &work_arg,
                    "--artifact-dir",
                    &artifact_arg,
                ],
                "finish.log",
            ),
        ];
        for (args, log_name) in steps {
            let output = run_cli(root.path(), args, log_name);
            assert_success(&output, root.path(), log_name);
        }

        // Assert: the offline build produced the same artifact shape, proving
        // the vendored crates served it.
        assert_maturin_artifact(&artifact);
        assert_vendored_maturin(&work);
    }

    /// Build pip end to end through the whole pipeline with the shipped pip
    /// settings.
    #[test]
    fn test_e2e_pip() {
        // Arrange
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();
        let settings_arg = settings_dir().display().to_string();

        // Act: run the whole pipeline with the shipped pip settings, which
        // add one changelog entry (build tag 1).
        let output = run_cli(
            root.path(),
            &[
                "run",
                "--work-dir",
                &work_arg,
                "--artifact-dir",
                &artifact_arg,
                "--settings-dir",
                &settings_arg,
                PIP_PIN,
            ],
            "run.log",
        );

        // Assert: a pure wheel carrying the changelog build tag and the
        // embedded fromager metadata.
        assert_success(&output, root.path(), "run.log");
        assert_pip_artifact(&artifact);
    }

    /// Build pip with an offline build phase, proving the warmed uv cache
    /// serves the build requirements.
    #[test]
    fn test_e2e_pip_offline_build() {
        // Arrange
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();
        let settings_arg = settings_dir().display().to_string();

        // Act: plan and prepare online, then build offline from the warmed
        // uv cache.
        let steps: [(&[&str], &str); 4] = [
            (&["plan", "--work-dir", &work_arg, PIP_PIN], "plan.log"),
            (&["prepare", "--work-dir", &work_arg], "prepare.log"),
            (
                &[
                    "build",
                    "--work-dir",
                    &work_arg,
                    "--settings-dir",
                    &settings_arg,
                    "--offline",
                ],
                "build.log",
            ),
            (
                &[
                    "finish",
                    "--work-dir",
                    &work_arg,
                    "--artifact-dir",
                    &artifact_arg,
                ],
                "finish.log",
            ),
        ];
        for (args, log_name) in steps {
            let output = run_cli(root.path(), args, log_name);
            assert_success(&output, root.path(), log_name);
        }

        // Assert: the offline build produced the same artifact shape.
        assert_pip_artifact(&artifact);
    }

    /// Build two pure packages for cp312 and cp314 in one run.
    ///
    /// Both packages are pure, so each cp314 entry reuses the wheel the cp312
    /// entry built; the run still resolves and prepares per-target build
    /// environments, each under its own interpreter. The second target needs a
    /// Python 3.14 interpreter: a system `python3.14` is preferred, otherwise
    /// a uv-managed download (`uv python install 3.14`, which needs network
    /// access) is used. The test skips with a notice only when neither is
    /// available.
    #[test]
    fn test_e2e_multi_target() {
        // Arrange: the second target needs a real 3.14 interpreter.
        if !python_314_available() {
            eprintln!(
                "skipping the multi-target e2e: no Python 3.14 interpreter and uv could not install one"
            );
            return;
        }
        let root = TempDir::new().unwrap();
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();
        let settings_arg = settings_dir().display().to_string();

        // Act: one run builds both packages for both declared targets.
        let output = run_cli(
            root.path(),
            &[
                "run",
                "--work-dir",
                &work_arg,
                "--artifact-dir",
                &artifact_arg,
                "--settings-dir",
                &settings_arg,
                "--target",
                "cp312",
                "--target",
                "cp314",
                PIP_PIN,
                PIN,
            ],
            "run.log",
        );
        assert_success(&output, root.path(), "run.log");

        // Assert: each package has one wheel total, the pip one carrying the
        // changelog build tag and the embedded metadata.
        assert_pip_artifact(&artifact);
        assert!(artifact.join(WHEEL).is_file(), "missing artifact {WHEEL}");

        // Assert: each target's build environment ran under its own
        // interpreter.
        for (id, version) in [("pip-26.3-cp312", "3.12"), ("pip-26.3-cp314", "3.14")] {
            let python = work.join("venvs").join(id).join("bin/python");
            let output = Command::new(&python)
                .arg("--version")
                .output()
                .unwrap_or_else(|err| panic!("running {}: {err}", python.display()));
            assert!(
                output.status.success(),
                "{} --version failed",
                python.display()
            );
            let printed = String::from_utf8_lossy(&output.stdout);
            assert!(
                printed.contains(&format!("Python {version}")),
                "{id} must run Python {version}, got {printed}"
            );
        }

        // Assert: the first package built once per target with the cp314
        // entry reusing the cp312 wheel instead of rebuilding.
        let pip = build_order_entries(&artifact, "pip");
        assert_eq!(pip.len(), 2, "one build-order entry per target: {pip:#?}");
        for (target, reused) in [("cp312", false), ("cp314", true)] {
            let key = format!("pip==26.3@{target}");
            let entry = pip
                .iter()
                .find(|entry| entry["req"] == key)
                .unwrap_or_else(|| panic!("missing build-order entry {key}: {pip:#?}"));
            assert_eq!(entry["target"], target);
            assert_eq!(entry["reused"], reused);
        }

        // Assert: the pure package built once and its cp314 entry reused the
        // cp312 wheel instead of rebuilding.
        let flit_core = build_order_entries(&artifact, "flit-core");
        assert_eq!(
            flit_core.len(),
            2,
            "one build-order entry per target: {flit_core:#?}"
        );
        for (target, reused) in [("cp312", false), ("cp314", true)] {
            let key = format!("flit-core==4.2.0@{target}");
            let entry = flit_core
                .iter()
                .find(|entry| entry["req"] == key)
                .unwrap_or_else(|| panic!("missing build-order entry {key}: {flit_core:#?}"));
            assert_eq!(entry["target"], target);
            assert_eq!(entry["reused"], reused, "{key} must be reused={reused}");
        }

        // Assert: provenance records both targets for both packages, and each
        // pure wheel carries the same digest across them.
        let provenance = read_json(&work.join("provenance-index.json"));
        let builds = &provenance["builds"];
        for name in ["pip==26.3", "flit-core==4.2.0"] {
            let key312 = format!("{name}@cp312");
            let key314 = format!("{name}@cp314");
            let build312 = &builds[key312.as_str()][0];
            let build314 = &builds[key314.as_str()][0];
            assert_eq!(build312["target"], "cp312");
            assert_eq!(build314["target"], "cp314");
            assert_eq!(
                build312["wheel_sha256"], build314["wheel_sha256"],
                "the {name} wheel must be reused, not rebuilt"
            );
            assert_eq!(
                build314["transformations"],
                serde_json::json!(["cache-reuse"]),
                "the cp314 entry must record the reuse"
            );
        }
    }

    /// Serve 404 for every request, the shape of an empty remote wheel cache.
    fn empty_cache_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("binding the cache server");
        let address = listener.local_addr().expect("reading the cache address");
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                respond_not_found(stream);
            }
        });
        format!("http://{address}")
    }

    /// Read one request and answer 404.
    fn respond_not_found(mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().expect("cloning the stream"));
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        loop {
            let mut header = String::new();
            match reader.read_line(&mut header) {
                Ok(0) | Err(_) => break,
                Ok(_) if header == "\r\n" => break,
                Ok(_) => {}
            }
        }
        let body = b"not found";
        let header = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    #[test]
    fn test_e2e_fnd_bootstrap_flit_core() {
        // Arrange: real PyPI as the settings index and an empty local cache.
        let root = TempDir::new().unwrap();
        fs::write(
            root.path().join("settings.yaml"),
            "python: \"3.12\"\nindexes:\n  - name: pypi\n    url: https://pypi.org/simple/\n",
        )
        .unwrap();
        let cache_url = format!("{}/simple/", empty_cache_server());

        // Act: the exact fnd invocation, cwd as the output directory.
        let output = run_cli(
            root.path(),
            &[
                "--settings-file",
                "settings.yaml",
                "--no-network-isolation",
                "bootstrap",
                "--cache-wheel-server-url",
                &cache_url,
                PIN,
            ],
            "bootstrap.log",
        );
        assert_success(&output, root.path(), "bootstrap.log");

        // Assert: fromager's repository layout and parity graph.
        let wheel = root.path().join("wheels-repo/downloads").join(WHEEL);
        assert!(wheel.is_file(), "missing {}", wheel.display());
        let sdists = root.path().join("sdists-repo/builds");
        let collected = fs::read_dir(&sdists)
            .expect("reading the collected sdists")
            .filter_map(|entry| entry.ok())
            .count();
        assert!(collected > 0, "sdists-repo/builds must hold the sdist");
        let graph: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(root.path().join("work-dir/graph.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(graph["flit-core==4.2.0"]["canonicalized_name"], "flit-core");
        assert_eq!(graph["flit-core==4.2.0"]["version"], "4.2.0");
    }

    #[test]
    fn test_e2e_github_tag_download() {
        // Arrange: route stevedore through the GitHub tag-download provider.
        // The pbr backend derives its version from git metadata, which a tag
        // archive does not carry, so the package env supplies PBR_VERSION.
        let root = TempDir::new().unwrap();
        let settings = package_settings_dir(
            root.path(),
            "stevedore",
            &format!(
                "source:\n  provider: github-tag-download\n  project_url: {GITHUB_PROJECT_URL}\nenv:\n  PBR_VERSION: \"{GITHUB_TAG}\"\n"
            ),
        );
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();
        let settings_arg = settings.display().to_string();

        // Act: plan resolves the pin against the repository's tags, prepare
        // downloads its archive, and build produces the wheel.
        let output = run_cli(
            root.path(),
            &[
                "run",
                "--settings-dir",
                &settings_arg,
                "--work-dir",
                &work_arg,
                "--artifact-dir",
                &artifact_arg,
                GITHUB_PIN,
            ],
            "run.log",
        );

        // Assert: the wheel carries build tag 0 and the embedded metadata.
        assert_success(&output, root.path(), "run.log");
        assert_built_wheel(
            &artifact,
            GITHUB_WHEEL,
            GITHUB_DIST_INFO,
            "stevedore/__init__.py",
        );

        // Assert: the build order records the tag archive as the source.
        let entry = build_order_entry(&artifact, "stevedore");
        assert_eq!(entry["version"], GITHUB_TAG);
        assert_eq!(entry["prebuilt"], false);
        let source_url = entry["source_url"].as_str().expect("a source URL");
        assert!(
            source_url.starts_with(GITHUB_TARBALL_PREFIX) && source_url.ends_with(GITHUB_TAG),
            "the build order must record the tag archive, got {source_url}"
        );

        // Assert: the graph closes over the single top-level pin.
        let graph = read_json(&work.join("graph.json"));
        assert_eq!(graph["stevedore==5.4.1"]["canonicalized_name"], "stevedore");
        assert_eq!(graph["stevedore==5.4.1"]["version"], "5.4.1");
        assert_toplevel_edge(&graph, "stevedore==5.4.1");
    }

    #[test]
    fn test_e2e_prebuilt() {
        // Arrange: flit_core resolves and stages as a published wheel.
        let root = TempDir::new().unwrap();
        let settings = package_settings_dir(
            root.path(),
            "flit-core",
            "source:\n  provider: pypi-prebuilt\n",
        );
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();
        let settings_arg = settings.display().to_string();

        // Act: the pipeline adopts the wheel instead of building it.
        let output = run_cli(
            root.path(),
            &[
                "run",
                "--settings-dir",
                &settings_arg,
                "--work-dir",
                &work_arg,
                "--artifact-dir",
                &artifact_arg,
                PIN,
            ],
            "run.log",
        );
        assert_success(&output, root.path(), "run.log");

        // Assert: the upstream wheel lands in the artifact directory untouched,
        // so an adopted wheel carries no fromager build metadata.
        let wheel = artifact.join(PREBUILT_WHEEL);
        assert!(wheel.is_file(), "missing artifact {}", wheel.display());
        let names = wheel_entries(&wheel);
        for metadata in FROMAGER_METADATA {
            assert!(
                !names.iter().any(|name| name.ends_with(metadata)),
                "an adopted wheel must not carry {metadata}: {names:?}"
            );
        }

        // Assert: the build order records the adoption and the upstream URL.
        let entry = build_order_entry(&artifact, "flit-core");
        assert_eq!(entry["version"], "4.2.0");
        assert_eq!(entry["prebuilt"], true);
        assert_eq!(entry["reused"], true);
        assert_eq!(entry["source_url_type"], "prebuilt");
        assert_eq!(entry["artifact_sha256"], sha256(&wheel).as_str());
        let source_url = entry["source_url"].as_str().expect("a source URL");
        assert!(
            source_url.starts_with("https://files.pythonhosted.org/"),
            "the build order must record PyPI's wheel URL, got {source_url}"
        );

        // Assert: no source tree was downloaded or unpacked.
        let sources = work.join("sources");
        let unpacked = fs::read_dir(&sources).map_or(0, |entries| entries.count());
        assert_eq!(
            unpacked, 0,
            "a prebuilt package must not unpack a source tree"
        );

        // Assert: the graph marks the node prebuilt and roots it at the pin.
        let graph = read_json(&work.join("graph.json"));
        assert_eq!(graph["flit-core==4.2.0"]["pre_built"], true);
        assert_eq!(graph["flit-core==4.2.0"]["version"], "4.2.0");
        assert_toplevel_edge(&graph, "flit-core==4.2.0");
    }

    #[test]
    fn test_e2e_cooldown() {
        // Arrange: a cooldown longer than any flit_core release's age.
        let root = TempDir::new().unwrap();

        // Act: the audit view applies the cooldown to the index's candidates.
        let output = run_cli(
            root.path(),
            &[
                "--min-release-age",
                COOLDOWN_DAYS,
                "package",
                "list-versions",
                "--format",
                "json",
                "flit-core",
            ],
            "list-versions.log",
        );
        assert_success(&output, root.path(), "list-versions.log");

        // Assert: the recent release is blocked on the non-exempt path.
        let rows: Vec<serde_json::Value> =
            serde_json::from_slice(&output.stdout).expect("list-versions prints JSON");
        let blocked = rows
            .iter()
            .find(|row| row["version"] == "4.2.0")
            .expect("flit_core 4.2.0 must be listed");
        assert_eq!(
            blocked["cooldown"], "blocked",
            "a ten-year cooldown must block flit_core 4.2.0"
        );

        // Act: the same release as a top-level exact pin is exempt.
        let work = root.path().join("work");
        let artifact = root.path().join("artifact");
        let work_arg = work.display().to_string();
        let artifact_arg = artifact.display().to_string();
        let output = run_cli(
            root.path(),
            &[
                "--min-release-age",
                COOLDOWN_DAYS,
                "run",
                "--work-dir",
                &work_arg,
                "--artifact-dir",
                &artifact_arg,
                PIN,
            ],
            "run.log",
        );

        // Assert: the exempt pin builds normally.
        assert_success(&output, root.path(), "run.log");
        assert_flit_core_artifact(&artifact);
    }

    /// Assert that `count` is within ten percent of `expected`.
    fn assert_within_drift(name: &str, count: usize, expected: usize) {
        let low = expected * 9 / 10;
        let high = expected * 11 / 10;
        assert!(
            count >= low && count <= high,
            "{name}: {count} files is outside the recon's {expected} +/- 10%"
        );
    }

    /// Read every file under `dir` into a name-keyed byte map.
    fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(dir)
            .expect("reading the snapshot directory")
            .map(|entry| {
                let path = entry.expect("reading a snapshot entry").path();
                let name = path
                    .file_name()
                    .expect("a snapshot entry has a name")
                    .to_string_lossy()
                    .into_owned();
                (name, fs::read(&path).expect("reading a snapshot file"))
            })
            .collect()
    }

    /// Migrate the real fondue corpus when the checkout is present.
    ///
    /// The test is hermetic: it only reads a local checkout. It asserts that
    /// every settings file parses, that the recon's legacy-marker counts have
    /// not drifted more than ten percent, and that migrating a copy twice is
    /// byte-identical. It skips with a notice when the checkout is absent.
    #[test]
    fn test_e2e_settings_migration_corpus() {
        let Some(builder) = std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join("git/gitlab.com/redhat/rhel-ai/wheels/fondue/builder"))
            .filter(|path| path.is_dir())
        else {
            eprintln!(
                "skipping the settings-migration corpus e2e: ~/git/gitlab.com/redhat/rhel-ai/wheels/fondue is absent"
            );
            return;
        };
        let settings = builder.join("overrides/settings");
        let patches = builder.join("overrides/patches");
        let plugins = builder.join("package_plugins");

        // Count the recon's legacy markers over every path, following
        // symlinks, so the counts match the recon's textual sweep.
        let mut total = 0usize;
        let (mut download, mut resolver, mut prebuilt, mut source) =
            (0usize, 0usize, 0usize, 0usize);
        for entry in fs::read_dir(&settings).expect("reading the corpus settings") {
            let path = entry.expect("reading a corpus entry").path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("yaml") {
                continue;
            }
            let text = fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("reading {}: {err}", path.display()));
            total += 1;
            download += usize::from(text.contains("download_source"));
            resolver += usize::from(text.lines().any(|line| line.starts_with("resolver_dist:")));
            prebuilt += usize::from(text.contains("pre_built"));
            source += usize::from(text.lines().any(|line| line.starts_with("source:")));
        }
        assert!(total > 0, "the corpus must hold settings files");
        assert_within_drift("download_source", download, 112);
        assert_within_drift("resolver_dist", resolver, 110);
        assert_within_drift("pre_built", prebuilt, 30);
        assert_within_drift("already-source", source, 13);

        // A dry run parses every real file; an error names a file that could
        // not be classified.
        let report = migrate(&MigrateOptions {
            settings_dir: &settings,
            patches_dir: Some(&patches),
            plugins_dir: Some(&plugins),
            write: false,
        })
        .expect("the corpus must parse");
        assert!(
            report.errors.is_empty(),
            "files that cannot convert: {:#?}",
            report.errors
        );
        let classified = report.converted.len()
            + report.pass_through.len()
            + report.hook_retained.len()
            + report.symlinked_settings.len();
        assert_eq!(
            classified, total,
            "every corpus file must be classified exactly once"
        );
        assert!(
            !report.patch_symlinks.is_empty(),
            "the corpus carries patch-directory symlinks"
        );

        // Idempotence on a copy of the settings files: writing twice must be
        // byte-identical (Review Focus 3).
        let copy = tempfile::tempdir().expect("creating the corpus copy");
        let copied = copy.path().join("settings");
        fs::create_dir_all(&copied).expect("creating the copied settings directory");
        for entry in fs::read_dir(&settings).expect("reading the corpus settings") {
            let path = entry.expect("reading a corpus entry").path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("yaml") {
                continue;
            }
            fs::copy(&path, copied.join(path.file_name().unwrap())).expect("copying a corpus file");
        }
        let first = migrate(&MigrateOptions {
            settings_dir: &copied,
            patches_dir: None,
            plugins_dir: Some(&plugins),
            write: true,
        })
        .expect("the corpus copy must migrate");
        assert!(first.errors.is_empty(), "errors: {:#?}", first.errors);
        let after_first = snapshot(&copied);
        let second = migrate(&MigrateOptions {
            settings_dir: &copied,
            patches_dir: None,
            plugins_dir: Some(&plugins),
            write: true,
        })
        .expect("the second run must succeed");
        assert!(
            second.converted.is_empty(),
            "the second run must not convert anything"
        );
        assert_eq!(
            snapshot(&copied),
            after_first,
            "the second run must leave every file byte-identical"
        );
    }

    /// SPDX document embedded in the e2e wheel; its package entry carries a
    /// `pkg:pypi/` PURL, which the release contract asserts.
    const ARTIFACT_SBOM: &str = r#"{
  "spdxVersion": "SPDX-2.3",
  "dataLicense": "CC0-1.0",
  "SPDXID": "SPDXRef-DOCUMENT",
  "name": "demo-1.0.0",
  "documentNamespace": "https://spdx.test/demo-1.0.0",
  "creationInfo": {
    "created": "2026-01-01T00:00:00Z",
    "creators": ["Tool: fromager-e2e"]
  },
  "packages": [
    {
      "SPDXID": "SPDXRef-wheel-demo-1.0.0",
      "name": "demo",
      "versionInfo": "1.0.0",
      "downloadLocation": "NOASSERTION",
      "supplier": "NOASSERTION",
      "externalRefs": [
        {
          "referenceCategory": "PACKAGE-MANAGER",
          "referenceType": "purl",
          "referenceLocator": "pkg:pypi/demo@1.0.0"
        }
      ]
    }
  ],
  "relationships": [
    {
      "spdxElementId": "SPDXRef-DOCUMENT",
      "relationshipType": "DESCRIBES",
      "relatedSpdxElement": "SPDXRef-wheel-demo-1.0.0"
    }
  ]
}
"#;

    /// Write `demo-1.0.0-py3-none-any.whl` with a contract-satisfying SBOM.
    fn write_artifact_wheel(dir: &Path) {
        let file = fs::File::create(dir.join("demo-1.0.0-py3-none-any.whl")).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        let mut add = |name: &str, contents: &str| {
            writer.start_file(name, options).unwrap();
            writer.write_all(contents.as_bytes()).unwrap();
        };
        add(
            "demo-1.0.0.dist-info/METADATA",
            "Metadata-Version: 2.1\nName: demo\nVersion: 1.0.0\nLicense: MIT\n",
        );
        add(
            "demo-1.0.0.dist-info/sboms/fromager.spdx.json",
            ARTIFACT_SBOM,
        );
        writer.finish().unwrap();
    }

    /// Whether `name` resolves to a file on `PATH`.
    fn command_exists(name: &str) -> bool {
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join(name))
                .any(|candidate| candidate.is_file())
        })
    }

    /// Whether a Python 3.14 interpreter is available.
    ///
    /// A system `python3.14` is preferred. Otherwise a uv-managed interpreter
    /// is used: one already installed, or one downloaded with
    /// `uv python install 3.14`, which needs network access (acceptable for a
    /// network-backed e2e). Returns false when neither is possible, so the
    /// multi-target test can skip with a notice.
    fn python_314_available() -> bool {
        if Command::new("python3.14")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return true;
        }
        if !command_exists("uv") {
            return false;
        }
        let managed = || {
            Command::new("uv")
                .args(["python", "find", "3.14"])
                .output()
                .is_ok_and(|output| output.status.success())
        };
        if managed() {
            return true;
        }
        Command::new("uv")
            .args(["python", "install", "3.14"])
            .output()
            .is_ok_and(|output| output.status.success())
            && managed()
    }

    /// An unused local port, released immediately after discovery.
    fn free_port() -> Option<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        listener.local_addr().ok().map(|address| address.port())
    }

    /// Wait until `address` (host:port) accepts TCP connections.
    fn wait_for_port(address: &str, timeout: Duration) -> bool {
        use std::net::ToSocketAddrs;

        let Ok(mut addresses) = address.to_socket_addrs() else {
            return false;
        };
        let Some(address) = addresses.next() else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
                return true;
            }
            thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// A local OCI registry for the artifact e2e, removed on drop.
    struct LocalRegistry {
        /// Container engine that started the registry, if this test owns it.
        engine: Option<String>,
        /// Container name, if this test owns the registry.
        container: Option<String>,
        /// `host:port` of the registry.
        address: String,
    }

    impl LocalRegistry {
        /// Use `FROMAGER_E2E_REGISTRY`, else start `registry:2` with podman or
        /// docker; return `None` when neither is available.
        fn start() -> Option<Self> {
            if let Ok(address) = std::env::var("FROMAGER_E2E_REGISTRY") {
                return Some(Self {
                    engine: None,
                    container: None,
                    address,
                });
            }
            let engine = ["podman", "docker"]
                .into_iter()
                .find(|engine| command_exists(engine))?;
            let port = free_port()?;
            let container = format!("fromager-e2e-registry-{}", std::process::id());
            let status = Command::new(engine)
                .args([
                    "run",
                    "-d",
                    "--rm",
                    "--name",
                    &container,
                    "-p",
                    &format!("127.0.0.1:{port}:5000"),
                    "registry:2",
                ])
                .status()
                .ok()?;
            if !status.success() {
                return None;
            }
            let address = format!("127.0.0.1:{port}");
            if !wait_for_port(&address, Duration::from_secs(10)) {
                let _ = Command::new(engine).args(["rm", "-f", &container]).status();
                return None;
            }
            Some(Self {
                engine: Some(engine.to_owned()),
                container: Some(container),
                address,
            })
        }
    }

    impl Drop for LocalRegistry {
        fn drop(&mut self) {
            if let (Some(engine), Some(container)) = (&self.engine, &self.container) {
                let _ = Command::new(engine).args(["rm", "-f", container]).status();
            }
        }
    }

    /// Push a finished artifact to a local registry and pull it back.
    ///
    /// Run with `cargo test -p fromager-cli --features e2e artifact_oras --
    /// --nocapture`. The test starts `registry:2` through podman or docker, or
    /// uses the registry named by `FROMAGER_E2E_REGISTRY` (a `host:port`
    /// without a scheme). It skips with a notice when `oras` or a registry is
    /// unavailable.
    #[test]
    fn test_artifact_oras_round_trip_against_a_local_registry() {
        // Arrange: both the oras CLI and a local registry are optional.
        if find_oras().is_none() {
            eprintln!("skipping the artifact oras e2e: oras is not on PATH");
            return;
        }
        let Some(registry) = LocalRegistry::start() else {
            eprintln!(
                "skipping the artifact oras e2e: no local registry (set FROMAGER_E2E_REGISTRY or install podman/docker)"
            );
            return;
        };
        let root = TempDir::new().unwrap();
        let artifact = root.path().join("artifact");
        fs::create_dir_all(&artifact).unwrap();
        write_artifact_wheel(&artifact);
        fs::write(artifact.join("demo-1.0.0.tar.gz"), b"source distribution").unwrap();

        // Act: the CLI verifies the SBOM contract and pushes the artifact.
        let reference = format!("{}/fromager/e2e:test", registry.address);
        let output = run_cli(
            root.path(),
            &[
                "artifact",
                "--artifact-dir",
                artifact.to_str().unwrap(),
                "--push",
                &reference,
                "--plain-http",
            ],
            "artifact-push.log",
        );
        assert_success(&output, root.path(), "artifact-push.log");
        let log = fs::read_to_string(root.path().join("artifact-push.log")).unwrap();
        assert!(log.contains("artifact: pushed"), "the push must run: {log}");

        // Pull the tree back and re-verify the same file digests.
        let pulled = root.path().join("pulled");
        fs::create_dir_all(&pulled).unwrap();
        let status = Command::new("oras")
            .args([
                "pull",
                "--plain-http",
                "-o",
                pulled.to_str().unwrap(),
                &reference,
            ])
            .status()
            .expect("running oras pull");
        assert!(status.success(), "oras pull failed");
        for name in ["demo-1.0.0-py3-none-any.whl", "demo-1.0.0.tar.gz"] {
            assert_eq!(
                sha256(&pulled.join(name)),
                sha256(&artifact.join(name)),
                "{name} changed in the round trip"
            );
        }

        // The manifest carries the wheel artifact type.
        let output = Command::new("oras")
            .args(["manifest", "fetch", "--plain-http", &reference])
            .output()
            .expect("running oras manifest fetch");
        assert!(
            output.status.success(),
            "oras manifest fetch failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let manifest = String::from_utf8_lossy(&output.stdout);
        assert!(
            manifest.contains("\"artifactType\":\"application/vnd.python.wheels\""),
            "unexpected manifest: {manifest}"
        );
    }
}
