//! End-to-end tests against PyPI and real builds.
//!
//! These tests are compiled only with the `e2e` feature and use the network:
//! they resolve `flit_core` from PyPI, download its source distribution, and
//! build it. They invoke the CLI binary like a user would. The binary is
//! located next to the test harness because Cargo sets `CARGO_BIN_EXE_*` only
//! for integration tests, not for unit tests.

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use sha2::{Digest, Sha256};
    use tempfile::TempDir;

    /// Version pinned by the plan-stage `uv.lock` fixture.
    const PIN: &str = "flit_core==4.2.0";
    /// Wheel expected in the artifact directory, tagged with build tag 0.
    const WHEEL: &str = "flit_core-4.2.0-0-py3-none-any.whl";

    /// Locate the `fromage` binary built alongside the test harness.
    fn fromage_binary() -> PathBuf {
        let test_binary = std::env::current_exe().expect("locating the test executable");
        let profile_dir = test_binary
            .parent()
            .and_then(Path::parent)
            .expect("the test executable lives under target/<profile>/deps");
        let binary = profile_dir.join("fromage");
        assert!(
            binary.is_file(),
            "the fromage binary is missing at {}",
            binary.display()
        );
        binary
    }

    /// Run the CLI in `root`, writing the combined output to `log_name`.
    fn run_cli(root: &Path, args: &[&str], log_name: &str) -> Output {
        let output = Command::new(fromage_binary())
            .args(args)
            .current_dir(root)
            .env_remove("VIRTUAL_ENV")
            .env_remove("UV_OFFLINE")
            .output()
            .expect("running the fromage binary");
        let log = format!(
            "$ fromage {}\n\n--- stdout ---\n{}--- stderr ---\n{}",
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
            "fromage exited with {:?}; log at {}\n{}",
            output.status.code(),
            root.join(log_name).display(),
            fs::read_to_string(root.join(log_name)).unwrap_or_default()
        );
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
}
