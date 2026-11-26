//! End-to-end tests against PyPI and real builds.
//!
//! These tests are compiled only with the `e2e` feature and use the network:
//! they resolve `flit_core` and `maturin` from PyPI, download their source
//! distributions, and build them. The maturin tests vendor its crates and
//! prove an offline Rust build. They invoke the CLI binary like a user would.
//! The binary is located next to the test harness because Cargo sets
//! `CARGO_BIN_EXE_*` only for integration tests, not for unit tests.

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::thread;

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
    /// CPython 3.12 interpreter and ABI tags of the compiled wheel.
    const MATURIN_TAGS: &str = "cp312-cp312";
    /// The four fromager metadata files embedded in every built wheel.
    const FROMAGER_METADATA: [&str; 4] = [
        "fromager-build-settings",
        "fromager-build-system-requirements.txt",
        "fromager-build-backend-requirements.txt",
        "fromager-build-sdist-requirements.txt",
    ];

    /// Locate the `fromager` binary built alongside the test harness.
    fn fromager_binary() -> PathBuf {
        let test_binary = std::env::current_exe().expect("locating the test executable");
        let profile_dir = test_binary
            .parent()
            .and_then(Path::parent)
            .expect("the test executable lives under target/<profile>/deps");
        let binary = profile_dir.join("fromager");
        assert!(
            binary.is_file(),
            "the fromager binary is missing at {}",
            binary.display()
        );
        binary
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

    /// Find the compiled, platform-tagged maturin wheel in `artifact_dir`.
    fn maturin_wheel(artifact_dir: &Path) -> PathBuf {
        let prefix = format!("maturin-1.16.0-{MATURIN_TAG}-{MATURIN_TAGS}-");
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

    /// Assert that `artifact_dir` holds the compiled maturin wheel with the
    /// four fromager metadata files in its `.dist-info` directory.
    fn assert_maturin_artifact(artifact_dir: &Path) {
        let wheel = maturin_wheel(artifact_dir);
        let archive = zip::ZipArchive::new(fs::File::open(&wheel).unwrap())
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
}
