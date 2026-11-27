//! Tests for the finish stage: artifact collection and missing-wheel errors.

use std::fs;
use std::path::Path;

use fromager_core::finish::{constraints_skip_reason, finish};
use fromager_core::plan::{Plan, PlanMode, PlanPackage, PlanTarget, read_plan, write_plan};
use fromager_core::pytarget::{PyTarget, default_platforms};
use pep440_rs::Version;
use tempfile::TempDir;

fn package(name: &str, version: &str) -> PlanPackage {
    PlanPackage {
        name: name.to_owned(),
        version: version.parse::<Version>().unwrap(),
        sdist_url: format!("https://files.test/{name}-{version}.tar.gz"),
        sdist_sha256: "0".repeat(64),
        requires: Vec::new(),
        target: None,
    }
}

/// Write `plan.lock` for `packages` under `work`.
fn stage_plan(work: &Path, packages: Vec<PlanPackage>) {
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages,
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
}

#[tokio::test]
async fn test_finish_collects_artifacts() {
    // Arrange: a completed build for one package, with both the downloaded and
    // the built source distribution, an unrelated wheel, and a build order.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    fs::create_dir_all(work.join("sdists")).unwrap();
    fs::create_dir_all(work.join("sdists-built")).unwrap();
    stage_plan(&work, vec![package("stub-pkg", "1.0.0")]);
    fs::write(work.join("index/stub_pkg-1.0.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(
        work.join("index/unrelated-2.0.0-py3-none-any.whl"),
        b"unrelated",
    )
    .unwrap();
    fs::write(
        work.join("sdists-built/stub_pkg-1.0.0.tar.gz"),
        b"built sdist",
    )
    .unwrap();
    fs::write(
        work.join("sdists/stub-pkg-1.0.0.tar.gz"),
        b"downloaded sdist",
    )
    .unwrap();
    fs::write(work.join("sdists/other-3.0.0.tar.gz"), b"other").unwrap();
    // A different version whose text begins with the planned version.
    fs::write(work.join("sdists/stub_pkg-1.0.0.1.tar.gz"), b"phantom").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: the wheel, both source distributions of the planned package, and
    // the build order are collected; unrelated files are not.
    assert_eq!(
        fs::read(artifact.join("stub_pkg-1.0.0-py3-none-any.whl")).unwrap(),
        b"wheel"
    );
    assert_eq!(
        fs::read(artifact.join("stub_pkg-1.0.0.tar.gz")).unwrap(),
        b"built sdist"
    );
    assert_eq!(
        fs::read(artifact.join("stub-pkg-1.0.0.tar.gz")).unwrap(),
        b"downloaded sdist"
    );
    assert_eq!(fs::read(artifact.join("build-order.json")).unwrap(), b"[]");
    assert!(
        !artifact.join("unrelated-2.0.0-py3-none-any.whl").exists(),
        "wheels of packages outside the plan must not be collected"
    );
    assert!(
        !artifact.join("other-3.0.0.tar.gz").exists(),
        "source distributions of packages outside the plan must not be collected"
    );
    assert!(
        !artifact.join("stub_pkg-1.0.0.1.tar.gz").exists(),
        "a source distribution of a different version must not be collected"
    );
}

#[tokio::test]
async fn test_finish_collects_case_preserved_names() {
    // Arrange: a backend preserved the project's case in the wheel and sdist
    // file names, while the plan holds the canonical name.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    fs::create_dir_all(work.join("sdists-built")).unwrap();
    stage_plan(&work, vec![package("stub-case", "1.0.0")]);
    fs::write(
        work.join("index/Stub_Case-1.0.0-0-py3-none-any.whl"),
        b"wheel",
    )
    .unwrap();
    fs::write(work.join("sdists-built/Stub_Case-1.0.0.tar.gz"), b"sdist").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: the case-preserved wheel and sdist are collected.
    assert_eq!(
        fs::read(artifact.join("Stub_Case-1.0.0-0-py3-none-any.whl")).unwrap(),
        b"wheel"
    );
    assert_eq!(
        fs::read(artifact.join("Stub_Case-1.0.0.tar.gz")).unwrap(),
        b"sdist"
    );
}

#[tokio::test]
async fn test_finish_keeps_verified_download_on_name_collision() {
    // Arrange: a separator-free package whose downloaded and rebuilt sdists
    // have the same file name.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    fs::create_dir_all(work.join("sdists")).unwrap();
    fs::create_dir_all(work.join("sdists-built")).unwrap();
    stage_plan(&work, vec![package("six", "1.0.0")]);
    fs::write(work.join("index/six-1.0.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(work.join("sdists/six-1.0.0.tar.gz"), b"downloaded").unwrap();
    fs::write(work.join("sdists-built/six-1.0.0.tar.gz"), b"built").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: the digest-verified download is not shadowed by the rebuild.
    assert_eq!(
        fs::read(artifact.join("six-1.0.0.tar.gz")).unwrap(),
        b"downloaded"
    );
}

#[tokio::test]
async fn test_finish_writes_constraints_file() {
    // Arrange: a completed build of two top-level packages, staged in reverse
    // name order.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    stage_plan(
        &work,
        vec![package("stub-b", "2.0.0"), package("stub-a", "1.0.0")],
    );
    fs::write(work.join("index/stub_a-1.0.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(work.join("index/stub_b-2.0.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: the install dependencies are pinned in sorted order in the work
    // directory.
    assert_eq!(
        fs::read_to_string(work.join("constraints.txt")).unwrap(),
        "stub-a==1.0.0\nstub-b==2.0.0\n"
    );
}

#[tokio::test]
async fn test_constraints_skipped_multi_version() {
    // Arrange: two versions of one distribution, both built.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    stage_plan(
        &work,
        vec![package("stub-pkg", "1.0.0"), package("stub-pkg", "1.1.0")],
    );
    fs::write(work.join("index/stub_pkg-1.0.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(work.join("index/stub_pkg-1.1.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();
    let plan = read_plan(&work.join("plan.lock")).unwrap();

    // Act
    let reason =
        constraints_skip_reason(&plan).expect("a multi-version plan must skip constraints");
    finish(&work, &artifact).await.unwrap();

    // Assert: the reason explains the skip, no constraints file is written,
    // and both versions are still collected.
    assert!(
        reason.contains("skipping constraints.txt generation"),
        "reason must say what is skipped, got: {reason}"
    );
    assert!(
        reason.contains("stub-pkg"),
        "reason must name the multi-version package, got: {reason}"
    );
    assert!(
        !work.join("constraints.txt").exists(),
        "constraints.txt must not be written for a multi-version plan"
    );
    assert!(artifact.join("stub_pkg-1.0.0-py3-none-any.whl").is_file());
    assert!(artifact.join("stub_pkg-1.1.0-py3-none-any.whl").is_file());
}

#[tokio::test]
async fn test_finish_fails_on_missing_wheel() {
    // Arrange: two planned packages but only one built wheel.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    fs::create_dir_all(work.join("sdists")).unwrap();
    stage_plan(
        &work,
        vec![package("stub-a", "1.0.0"), package("stub-b", "2.0.0")],
    );
    fs::write(work.join("index/stub_a-1.0.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    let err = finish(&work, &artifact).await.unwrap_err();

    // Assert: the error names the package without a wheel.
    let message = format!("{err:#}");
    assert!(
        message.contains("stub-b"),
        "the error must name the package without a wheel, got: {message}"
    );
}

#[tokio::test]
async fn test_finish_collects_a_prebuilt_wheel_without_an_sdist() {
    // Arrange: a prebuilt package whose only artifact is its staged wheel.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    stage_plan(&work, vec![package("demo", "1.0.0")]);
    fs::write(
        work.join("index/demo-1.0.0-py3-none-any.whl"),
        b"prebuilt wheel",
    )
    .unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: the prebuilt wheel is collected and no sdist is required.
    assert_eq!(
        fs::read(artifact.join("demo-1.0.0-py3-none-any.whl")).unwrap(),
        b"prebuilt wheel"
    );
    assert_eq!(fs::read(artifact.join("build-order.json")).unwrap(), b"[]");
}

#[tokio::test]
async fn test_finish_collects_a_renamed_downloaded_archive() {
    // Arrange: a package whose downloaded archive carries another
    // distribution's name, the tensorflow/tensorflow_cpu shape produced by a
    // `destination_filename` template.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    fs::create_dir_all(work.join("sdists")).unwrap();
    fs::create_dir_all(work.join("build-meta")).unwrap();
    stage_plan(&work, vec![package("tensorflow", "2.16.1")]);
    fs::write(
        work.join("index/tensorflow-2.16.1-py3-none-any.whl"),
        b"wheel",
    )
    .unwrap();
    fs::write(
        work.join("sdists/tensorflow_cpu-2.16.1.tar.gz"),
        b"renamed download",
    )
    .unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();
    // The prepare stage records the archive's actual file name.
    let metadata = serde_json::json!({
        "name": "tensorflow",
        "version": "2.16.1",
        "sdist_url": "https://files.test/tensorflow_cpu-2.16.1.tar.gz",
        "sdist_sha256": "0".repeat(64),
        "build_system": {"requires": [], "backend": "setuptools.build_meta"},
        "sdist_filename": "tensorflow_cpu-2.16.1.tar.gz",
    });
    fs::write(
        work.join("build-meta/tensorflow-2.16.1.json"),
        serde_json::to_string_pretty(&metadata).unwrap(),
    )
    .unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: the recorded name is collected even though it does not start
    // with the planned distribution's name.
    assert_eq!(
        fs::read(artifact.join("tensorflow_cpu-2.16.1.tar.gz")).unwrap(),
        b"renamed download"
    );
}

#[tokio::test]
async fn test_finish_copies_only_this_runs_provenance_lineages() {
    // Arrange: a work dir whose provenance index holds this run's build plus a
    // lineage left behind by an earlier run, and a build order naming only this
    // run's build.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    stage_plan(&work, vec![package("stub-pkg", "1.0.0")]);
    fs::write(work.join("index/stub_pkg-1.0.0-py3-none-any.whl"), b"wheel").unwrap();
    let build_order = serde_json::json!([{
        "req": "stub-pkg==1.0.0",
        "artifact_sha256": "a".repeat(64),
    }]);
    fs::write(
        work.join("build-order.json"),
        serde_json::to_string(&build_order).unwrap(),
    )
    .unwrap();
    let index = serde_json::json!({
        "schema_version": 1,
        "builds": {
            "stub-pkg==1.0.0": [{
                "upstream": {
                    "url": "https://files.test/stub-pkg-1.0.0.tar.gz",
                    "observed_sha256": "b".repeat(64),
                },
                "wheel_sha256": "a".repeat(64),
                "transformations": ["unpack", "metadata-embed"],
            }],
            "stale-pkg==0.1.0": [{
                "upstream": {"url": "https://files.test/stale-pkg-0.1.0.tar.gz"},
                "wheel_sha256": "c".repeat(64),
                "transformations": ["cache-reuse"],
            }],
        },
    });
    fs::write(
        work.join("provenance-index.json"),
        serde_json::to_string_pretty(&index).unwrap(),
    )
    .unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: the artifact ships this run's lineage only, so its
    // artifact_sha256 has a matching upstream record and no stale history.
    let shipped: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(artifact.join("provenance-index.json")).unwrap())
            .unwrap();
    assert_eq!(shipped["schema_version"], 1);
    assert!(shipped["builds"].get("stub-pkg==1.0.0").is_some());
    assert!(
        shipped["builds"].get("stale-pkg==0.1.0").is_none(),
        "a lineage from an earlier run must not ship"
    );
    assert_eq!(
        shipped["builds"]["stub-pkg==1.0.0"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn test_finish_does_not_create_a_provenance_index_without_one() {
    // Arrange: a work dir that never ran the build stage.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    stage_plan(&work, vec![package("demo", "1.0.0")]);
    fs::write(work.join("index/demo-1.0.0-py3-none-any.whl"), b"wheel").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: finish does not invent an index for a work dir without one.
    assert!(!artifact.join("provenance-index.json").exists());
}

#[tokio::test]
async fn test_finish_collects_each_targets_wheel_into_one_directory() {
    // Arrange: one distribution built for two targets, each with its own
    // interpreter-specific wheel in the shared flat index.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    let cp312 = PyTarget::parse("cp312").unwrap();
    let cp314 = PyTarget::parse("cp314").unwrap();
    let mut for_cp312 = package("stub-pkg", "1.0.0");
    for_cp312.target = Some(cp312);
    let mut for_cp314 = package("stub-pkg", "1.0.0");
    for_cp314.target = Some(cp314);
    write_plan(
        &Plan {
            variant: "cpu".to_owned(),
            mode: PlanMode::PerPackage,
            packages: vec![for_cp312, for_cp314],
            targets: vec![PlanTarget::required(cp312), PlanTarget::optional(cp314)],
        },
        &work.join("plan.lock"),
    )
    .unwrap();
    // Use the host's default platform tag so the test is architecture-neutral.
    let platform = &default_platforms()[0];
    let cp312_wheel = format!("stub_pkg-1.0.0-0-cp312-cp312-{platform}.whl");
    let cp314_wheel = format!("stub_pkg-1.0.0-0-cp314-cp314-{platform}.whl");
    fs::write(work.join("index").join(&cp312_wheel), b"cp312 wheel").unwrap();
    fs::write(work.join("index").join(&cp314_wheel), b"cp314 wheel").unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    finish(&work, &artifact).await.unwrap();

    // Assert: both targets' wheels land in the one artifact directory, told
    // apart by their file-name tags.
    assert_eq!(
        fs::read(artifact.join(&cp312_wheel)).unwrap(),
        b"cp312 wheel"
    );
    assert_eq!(
        fs::read(artifact.join(&cp314_wheel)).unwrap(),
        b"cp314 wheel"
    );
}

#[tokio::test]
async fn test_finish_rejects_a_wheel_that_does_not_serve_the_target() {
    // Arrange: the plan's package is cp312-specific, but the index holds only a
    // cp314 wheel. Collecting it would ship a wheel no cp312 runtime accepts.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    let artifact = root.path().join("artifact");
    fs::create_dir_all(work.join("index")).unwrap();
    let cp312 = PyTarget::parse("cp312").unwrap();
    let mut for_cp312 = package("stub-pkg", "1.0.0");
    for_cp312.target = Some(cp312);
    write_plan(
        &Plan {
            variant: "cpu".to_owned(),
            mode: PlanMode::PerPackage,
            packages: vec![for_cp312],
            targets: vec![PlanTarget::required(cp312)],
        },
        &work.join("plan.lock"),
    )
    .unwrap();
    let platform = &default_platforms()[0];
    fs::write(
        work.join("index")
            .join(format!("stub_pkg-1.0.0-0-cp314-cp314-{platform}.whl")),
        b"cp314 wheel",
    )
    .unwrap();
    fs::write(work.join("build-order.json"), b"[]").unwrap();

    // Act
    let err = finish(&work, &artifact).await.unwrap_err();

    // Assert: a wheel that does not serve the target is not a substitute.
    assert!(
        format!("{err:#}").contains("no built wheel for stub-pkg"),
        "got: {err:#}"
    );
}
