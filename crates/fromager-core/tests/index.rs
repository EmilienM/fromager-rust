//! Tests for sdist selection and version listing from PEP 691 simple index
//! responses.

use std::fs;
use std::path::Path;

use fromager_core::index::{
    CandidateVisibility, IndexFile, UploadTime, VersionRow, parse_files, parse_files_visible,
    rows_to_json, select_cached_wheel, select_prebuilt_wheel, select_prebuilt_wheel_for_target,
    select_prebuilt_wheel_with_cooldown, select_sdist, version_rows, version_rows_with_cooldown,
};
use fromager_core::pytarget::PyTarget;
use fromager_core::requirements::canonicalize;
use pep440_rs::Version;

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

/// A plain CPython 3.12 target for the target-aware selection tests.
fn cp312() -> PyTarget {
    PyTarget::parse("cp312").unwrap()
}

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pypi")
        .join(name);
    fs::read_to_string(path).unwrap()
}

#[test]
fn test_select_sdist_picks_tar_gz() {
    // Arrange
    let body = fixture("flit_core.json");

    // Act
    let file = select_sdist(&body, &canonicalize("flit_core"), &version("3.9.0")).unwrap();

    // Assert
    assert_eq!(file.filename, "flit_core-3.9.0.tar.gz");
    assert_eq!(
        file.sha256,
        "72ad266176c4a3fcfab5f2930d76896059851240570ce9a98733b658cb786eba"
    );
    assert_eq!(
        file.url,
        "https://files.pythonhosted.org/packages/c4/e6/c1ac50fe3eebb38a155155711e6e864e254ce4b6e17fe2429b4c4d5b9e80/flit_core-3.9.0.tar.gz"
    );
}

#[test]
fn test_select_sdist_exact_version() {
    // Arrange
    let body = fixture("flit_core.json");

    // Act
    let file = select_sdist(&body, &canonicalize("flit_core"), &version("3.9.0")).unwrap();

    // Assert: neither the 3.9.0rc1 nor the 3.19.0 entry may match 3.9.0.
    assert_eq!(file.filename, "flit_core-3.9.0.tar.gz");

    let rc = select_sdist(&body, &canonicalize("flit_core"), &version("3.9.0rc1")).unwrap();
    assert_eq!(rc.filename, "flit_core-3.9.0rc1.tar.gz");

    let many = select_sdist(&body, &canonicalize("flit_core"), &version("3.19.0")).unwrap();
    assert_eq!(many.filename, "flit_core-3.19.0.tar.gz");
}

#[test]
fn test_select_sdist_missing_version_errors() {
    // Arrange
    let body = fixture("flit_core.json");

    // Act
    let err = select_sdist(&body, &canonicalize("flit_core"), &version("9.9.9")).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("flit-core"),
        "error must name the package, got: {message}"
    );
    assert!(
        message.contains("9.9.9"),
        "error must name the version, got: {message}"
    );
}

#[test]
fn test_select_sdist_no_sdist_errors() {
    // Arrange
    let body = fixture("flit_core_wheels_only.json");

    // Act
    let err = select_sdist(&body, &canonicalize("flit_core"), &version("3.9.0")).unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("flit-core"),
        "error must name the package, got: {message}"
    );
    assert!(
        message.contains("3.9.0"),
        "error must name the version, got: {message}"
    );
}

#[test]
fn test_parse_upload_time_formats_minutes_in_utc() {
    // Arrange: PEP 691 timestamps plus malformed values.
    let cases = [
        ("2026-03-24T10:15:00.000000Z", Some("2026-03-24 10:15")),
        ("2026-03-24T10:15:59.999999Z", Some("2026-03-24 10:15")),
        ("2026-03-24T10:15:00", Some("2026-03-24 10:15")),
        ("2026-03-24T10:15:00+02:00", Some("2026-03-24 08:15")),
        ("2026-03-24T01:15:00-05:00", Some("2026-03-24 06:15")),
        ("2024-02-29T00:00:00Z", Some("2024-02-29 00:00")),
        ("2026-02-30T00:00:00Z", None),
        ("2023-02-29T00:00:00Z", None),
        ("2026-13-01T00:00:00Z", None),
        ("2026-03-24 10:15:00Z", None),
        ("", None),
        ("not-a-time", None),
    ];

    // Act / Assert
    for (input, expected) in cases {
        let formatted = UploadTime::parse(input).map(UploadTime::minute_string);
        assert_eq!(formatted.as_deref(), expected, "input {input:?}");
    }
}

#[test]
fn test_parse_files_reads_sdists_and_wheels_with_upload_times() {
    // Arrange
    let body = fixture("flit_core.json");
    let name = canonicalize("flit_core");

    // Act
    let files = parse_files(&body, &name).unwrap();

    // Assert: every sdist and wheel in the fixture is a candidate.
    assert_eq!(files.len(), 9, "every sdist and wheel is a candidate");
    let wheel = files
        .iter()
        .find(|file| file.filename == "flit_core-3.9.0-py3-none-any.whl")
        .expect("the 3.9.0 wheel is a candidate");
    assert_eq!(wheel.version, version("3.9.0"));
    assert_eq!(
        wheel.upload_time.map(UploadTime::minute_string).as_deref(),
        Some("2023-05-14 14:48")
    );
    let sdist = files
        .iter()
        .find(|file| file.filename == "flit_core-3.19.0.tar.gz")
        .expect("the 3.19.0 sdist is a candidate");
    assert_eq!(sdist.version, version("3.19.0"));
}

#[test]
fn test_parse_files_handles_wheel_build_tags_and_skips_other_files() {
    // Arrange: a build-tagged wheel, a non-sdist/wheel artifact, and a file
    // belonging to a different project.
    let body = r#"{
      "files": [
        {
          "filename": "demo_pkg-1.2.3-4-py3-none-any.whl",
          "url": "https://pkg.test/demo_pkg-1.2.3-4-py3-none-any.whl",
          "hashes": {},
          "upload-time": "2024-01-02T03:04:05Z"
        },
        {
          "filename": "demo_pkg-1.2.3.egg",
          "url": "https://pkg.test/demo_pkg-1.2.3.egg",
          "hashes": {},
          "upload-time": "2024-01-02T03:04:05Z"
        },
        {
          "filename": "other-9.9.9.tar.gz",
          "url": "https://pkg.test/other-9.9.9.tar.gz",
          "hashes": {},
          "upload-time": "2024-01-02T03:04:05Z"
        }
      ]
    }"#;
    let name = canonicalize("demo_pkg");

    // Act
    let files = parse_files(body, &name).unwrap();

    // Assert
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].filename, "demo_pkg-1.2.3-4-py3-none-any.whl");
    assert_eq!(files[0].version, version("1.2.3"));
}

#[test]
fn test_version_rows_sort_and_take_max_upload_time() {
    // Arrange
    let body = fixture("flit_core.json");
    let files = parse_files(&body, &canonicalize("flit_core")).unwrap();
    let reference = UploadTime::parse("2025-04-01T00:00:00Z").unwrap();

    // Act
    let rows = version_rows("flit-core", &files, reference);

    // Assert: one row per version, ascending by PEP 440.
    assert_eq!(
        rows.iter()
            .map(|row| row.version.as_str())
            .collect::<Vec<_>>(),
        ["3.9.0rc1", "3.9.0", "3.10.0", "3.12.0", "3.19.0"]
    );

    // The 3.9.0 row uses the latest of its wheel, sdist, and zip times.
    let row = |version: &str| rows.iter().find(|row| row.version == version).unwrap();
    assert_eq!(row("3.9.0").upload_time, "2023-05-14 14:48");
    assert_eq!(row("3.9.0").age_days, "687");
    assert_eq!(row("3.9.0rc1").age_days, "701");
    assert_eq!(row("3.19.0").age_days, "456");
    assert_eq!(row("3.10.0").age_days, "151");
    assert_eq!(row("3.12.0").age_days, "6");

    // M2 has no cooldown policy, so the field is present but empty.
    assert!(
        rows.iter()
            .all(|row| row.package == "flit-core" && row.cooldown.is_empty())
    );
}

#[test]
fn test_version_rows_take_latest_file_time_across_day_and_minute_boundaries() {
    // Arrange: one version whose files straddle both a day and a minute
    // boundary. Taking the first, last, or earliest file would yield
    // "2024-01-01 23:59" and 8 days instead of the later file's values.
    let early = IndexFile {
        filename: "demo-1.0.0.tar.gz".to_owned(),
        version: version("1.0.0"),
        upload_time: UploadTime::parse("2024-01-01T23:59:45Z"),
    };
    let late = IndexFile {
        filename: "demo-1.0.0-py3-none-any.whl".to_owned(),
        version: version("1.0.0"),
        upload_time: UploadTime::parse("2024-01-05T00:00:30Z"),
    };
    let reference = UploadTime::parse("2024-01-10T12:00:00Z").unwrap();

    // Act / Assert: the later file wins regardless of its position.
    for files in [
        vec![early.clone(), late.clone()],
        vec![late.clone(), early.clone()],
    ] {
        let rows = version_rows("demo", &files, reference);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].upload_time, "2024-01-05 00:00");
        assert_eq!(rows[0].age_days, "5");
    }
}

#[test]
fn test_version_rows_without_upload_time_use_empty_strings() {
    // Arrange
    let files = vec![IndexFile {
        filename: "demo-1.0.0.tar.gz".to_owned(),
        version: version("1.0.0"),
        upload_time: None,
    }];
    let reference = UploadTime::parse("2025-04-01T00:00:00Z").unwrap();

    // Act
    let rows = version_rows("demo", &files, reference);

    // Assert
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].upload_time, "");
    assert_eq!(rows[0].age_days, "");
}

#[test]
fn test_rows_to_json_writes_indented_string_valued_array() {
    // Arrange
    let rows = vec![VersionRow {
        package: "demo".to_owned(),
        version: "1.0.0".to_owned(),
        upload_time: "2024-01-02 03:04".to_owned(),
        age_days: "5".to_owned(),
        cooldown: String::new(),
    }];

    // Act
    let json = rows_to_json(&rows).unwrap();

    // Assert: indent=2 and fromager's key order.
    assert_eq!(
        json,
        "[\n  {\n    \"package\": \"demo\",\n    \"version\": \"1.0.0\",\n    \"upload_time\": \"2024-01-02 03:04\",\n    \"age_days\": \"5\",\n    \"cooldown\": \"\"\n  }\n]"
    );
}

/// Render a PEP 691 response holding `files` as `(filename, sha256)` pairs.
fn cache_body(files: &[(&str, &str)]) -> String {
    let entries: Vec<String> = files
        .iter()
        .map(|(filename, sha256)| {
            format!(
                "{{\"filename\": \"{filename}\", \"url\": \"https://cache.test/files/{filename}\", \"hashes\": {{\"sha256\": \"{sha256}\"}}}}"
            )
        })
        .collect();
    format!(
        "{{\"meta\": {{\"api-version\": \"1.0\"}}, \"name\": \"stub-pkg\", \"files\": [{}]}}",
        entries.join(", ")
    )
}

#[test]
fn test_select_cached_wheel_matches_exact_name_version_and_tag() {
    // Arrange: an sdist, a wheel of the right version under another tag, and
    // the expected wheel.
    let body = cache_body(&[
        ("stub_pkg-1.0.0.tar.gz", "aa"),
        ("stub_pkg-1.0.0-9-py3-none-any.whl", "bb"),
        ("stub_pkg-1.0.0-0-py3-none-any.whl", "cc"),
    ]);

    // Act
    let wheel = select_cached_wheel(
        &body,
        &canonicalize("stub_pkg"),
        &version("1.0.0"),
        "0",
        cp312(),
    )
    .unwrap()
    .expect("the build-tag-0 wheel must match");

    // Assert
    assert_eq!(wheel.filename, "stub_pkg-1.0.0-0-py3-none-any.whl");
    assert_eq!(wheel.sha256, "cc");
    assert_eq!(
        wheel.url,
        "https://cache.test/files/stub_pkg-1.0.0-0-py3-none-any.whl"
    );
}

#[test]
fn test_select_cached_wheel_rejects_wrong_tag() {
    // Arrange: only a wheel under a different build tag exists.
    let body = cache_body(&[("stub_pkg-1.0.0-9-py3-none-any.whl", "bb")]);

    // Act
    let wheel = select_cached_wheel(
        &body,
        &canonicalize("stub_pkg"),
        &version("1.0.0"),
        "0",
        cp312(),
    )
    .unwrap();

    // Assert
    assert!(wheel.is_none(), "a wrong build tag must not be reused");
}

#[test]
fn test_select_cached_wheel_rejects_wrong_version() {
    // Arrange: a correctly tagged wheel of a neighbouring version.
    let body = cache_body(&[
        ("stub_pkg-1.0.1-0-py3-none-any.whl", "aa"),
        ("stub_pkg-1.0.0rc1-0-py3-none-any.whl", "bb"),
    ]);

    // Act
    let wheel = select_cached_wheel(
        &body,
        &canonicalize("stub_pkg"),
        &version("1.0.0"),
        "0",
        cp312(),
    )
    .unwrap();

    // Assert: neither a later patch nor a prerelease of the same text matches.
    assert!(wheel.is_none(), "the version must match exactly");
}

#[test]
fn test_select_cached_wheel_rejects_similarly_named_package() {
    // Arrange: a wheel whose name canonicalizes to a different project.
    let body = cache_body(&[("stub_pkg_extra-1.0.0-0-py3-none-any.whl", "aa")]);

    // Act
    let wheel = select_cached_wheel(
        &body,
        &canonicalize("stub-pkg"),
        &version("1.0.0"),
        "0",
        cp312(),
    )
    .unwrap();

    // Assert
    assert!(wheel.is_none(), "the canonical name must match exactly");
}

#[test]
fn test_select_cached_wheel_requires_a_sha256_digest() {
    // Arrange: a matching wheel with no hashes at all.
    let body = "{\"meta\": {\"api-version\": \"1.0\"}, \"files\": [{\"filename\": \"stub_pkg-1.0.0-0-py3-none-any.whl\", \"url\": \"https://cache.test/files/w.whl\"}]}";

    // Act
    let wheel = select_cached_wheel(
        body,
        &canonicalize("stub-pkg"),
        &version("1.0.0"),
        "0",
        cp312(),
    )
    .unwrap();

    // Assert: without a digest the download could not be verified.
    assert!(wheel.is_none());
}

#[test]
fn test_select_cached_wheel_rejects_a_filename_with_a_path() {
    // Arrange: a cache entry whose filename would escape the flat index.
    let body = cache_body(&[("../x-1.0.0-0-py3-none-any.whl", "aa")]);

    // Act
    let wheel =
        select_cached_wheel(&body, &canonicalize("x"), &version("1.0.0"), "0", cp312()).unwrap();

    // Assert: a published cache filename is a bare file name, never a path.
    assert!(
        wheel.is_none(),
        "a cache filename with a path separator must be skipped"
    );
}

#[test]
fn test_select_cached_wheel_skips_malformed_file_names() {
    // Arrange: a malformed wheel name precedes the matching wheel.
    let body = cache_body(&[
        ("not-a-wheel.whl", "aa"),
        ("stub_pkg-1.0.0-0-py3-none-any.whl", "cc"),
    ]);

    // Act
    let wheel = select_cached_wheel(
        &body,
        &canonicalize("stub_pkg"),
        &version("1.0.0"),
        "0",
        cp312(),
    )
    .unwrap();

    // Assert: the malformed entry is skipped, not fatal.
    assert_eq!(
        wheel.expect("the valid wheel must still match").sha256,
        "cc"
    );
}

/// A PEP 691 body with many wheels for `demo` 1.0.0 on several platforms plus
/// unrelated files.
fn prebuilt_index_body() -> String {
    serde_json::json!({
        "files": [
            {
                "filename": "demo-1.0.0-py3-none-any.whl",
                "url": "https://files.test/demo-1.0.0-py3-none-any.whl",
                "hashes": {"sha256": "pure"}
            },
            {
                "filename": "demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.whl",
                "url": "https://files.test/demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.whl",
                "hashes": {"sha256": "binary"}
            },
            {
                "filename": "demo-1.0.0-cp312-cp312-win_amd64.whl",
                "url": "https://files.test/demo-1.0.0-cp312-cp312-win_amd64.whl",
                "hashes": {"sha256": "windows"}
            },
            {
                "filename": "demo-1.0.0-cp312-cp312-macosx_11_0_arm64.whl",
                "url": "https://files.test/demo-1.0.0-cp312-cp312-macosx_11_0_arm64.whl",
                "hashes": {"sha256": "macos"}
            },
            {
                "filename": "demo-1.0.0-cp311-cp311-manylinux_2_17_x86_64.whl",
                "url": "https://files.test/demo-1.0.0-cp311-cp311-manylinux_2_17_x86_64.whl",
                "hashes": {"sha256": "other-python"}
            },
            {
                "filename": "demo-1.0.0-cp312-cp312-linux_x86_64.whl",
                "url": "https://files.test/demo-1.0.0-cp312-cp312-linux_x86_64.whl"
            },
            {
                "filename": "demo-1.1.0-cp312-cp312-manylinux_2_17_x86_64.whl",
                "url": "https://files.test/demo-1.1.0-cp312-cp312-manylinux_2_17_x86_64.whl",
                "hashes": {"sha256": "other-version"}
            },
            {
                "filename": "demo-1.0.0rc1-cp312-cp312-manylinux_2_17_x86_64.whl",
                "url": "https://files.test/demo-1.0.0rc1-cp312-cp312-manylinux_2_17_x86_64.whl",
                "hashes": {"sha256": "prerelease"}
            },
            {
                "filename": "other-1.0.0-py3-none-any.whl",
                "url": "https://files.test/other-1.0.0-py3-none-any.whl",
                "hashes": {"sha256": "other"}
            },
            {
                "filename": "demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.tar.gz",
                "url": "https://files.test/demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.tar.gz",
                "hashes": {"sha256": "sdist"}
            }
        ]
    })
    .to_string()
}

#[test]
fn test_select_prebuilt_wheel_prefers_the_best_matching_tag() {
    // Arrange
    let body = prebuilt_index_body();

    // Act
    let wheel =
        select_prebuilt_wheel(&body, &canonicalize("demo"), &version("1.0.0"), "3.12").unwrap();

    // Assert: the cp312 manylinux wheel beats the pure-Python wheel, and the
    // matching wheel without a sha256 is skipped.
    assert_eq!(
        wheel.filename,
        "demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.whl"
    );
    assert_eq!(
        wheel.url,
        "https://files.test/demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.whl"
    );
    assert_eq!(wheel.sha256, "binary");
}

#[test]
fn test_select_prebuilt_wheel_falls_back_to_pure_python() {
    // Arrange: only the pure-Python wheel (and incompatible ones) remain.
    let body = serde_json::json!({
        "files": [
            {
                "filename": "demo-1.0.0-py3-none-any.whl",
                "url": "https://files.test/demo-1.0.0-py3-none-any.whl",
                "hashes": {"sha256": "pure"}
            },
            {
                "filename": "demo-1.0.0-cp312-cp312-win_amd64.whl",
                "url": "https://files.test/demo-1.0.0-cp312-cp312-win_amd64.whl",
                "hashes": {"sha256": "windows"}
            }
        ]
    })
    .to_string();

    // Act
    let wheel =
        select_prebuilt_wheel(&body, &canonicalize("demo"), &version("1.0.0"), "3.12").unwrap();

    // Assert
    assert_eq!(wheel.filename, "demo-1.0.0-py3-none-any.whl");
}

#[test]
fn test_select_prebuilt_wheel_rejects_incompatible_platforms() {
    // Arrange: a Windows-only wheel for the target version.
    let body = serde_json::json!({
        "files": [{
            "filename": "demo-1.0.0-cp312-cp312-win_amd64.whl",
            "url": "https://files.test/demo-1.0.0-cp312-cp312-win_amd64.whl",
            "hashes": {"sha256": "windows"}
        }]
    })
    .to_string();

    // Act
    let err = select_prebuilt_wheel(&body, &canonicalize("demo"), &version("1.0.0"), "3.12")
        .expect_err("a Windows wheel is not compatible with the Linux target");

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("prebuilt wheel") && message.contains("demo") && message.contains("1.0.0"),
        "got: {message}"
    );
}

#[test]
fn test_select_prebuilt_wheel_requires_an_exact_version() {
    // Arrange: only a prerelease of the requested version.
    let body = serde_json::json!({
        "files": [{
            "filename": "demo-1.0.0rc1-cp312-cp312-manylinux_2_17_x86_64.whl",
            "url": "https://files.test/demo-1.0.0rc1-cp312-cp312-manylinux_2_17_x86_64.whl",
            "hashes": {"sha256": "prerelease"}
        }]
    })
    .to_string();

    // Act
    let err = select_prebuilt_wheel(&body, &canonicalize("demo"), &version("1.0.0"), "3.12")
        .expect_err("a prerelease must not satisfy an exact version");

    // Assert
    assert!(format!("{err:#}").contains("1.0.0"));
}

#[test]
fn test_select_prebuilt_wheel_skips_wheels_without_a_digest() {
    // Arrange: the only compatible wheel has no published sha256.
    let body = serde_json::json!({
        "files": [{
            "filename": "demo-1.0.0-py3-none-any.whl",
            "url": "https://files.test/demo-1.0.0-py3-none-any.whl",
            "hashes": {}
        }]
    })
    .to_string();

    // Act
    let err = select_prebuilt_wheel(&body, &canonicalize("demo"), &version("1.0.0"), "3.12")
        .expect_err("an unverifiable wheel must not be selected");

    // Assert
    assert!(format!("{err:#}").contains("prebuilt wheel"));
}

#[test]
fn test_select_prebuilt_wheel_rejects_musllinux_on_a_glibc_target() {
    // Arrange: only a musllinux wheel is published, which cannot load on the
    // glibc x86_64 target this build produces.
    let body = serde_json::json!({
        "files": [{
            "filename": "demo-1.0.0-cp312-cp312-musllinux_1_2_x86_64.whl",
            "url": "https://files.test/demo-1.0.0-cp312-cp312-musllinux_1_2_x86_64.whl",
            "hashes": {"sha256": "musl"}
        }]
    })
    .to_string();

    // Act
    let err = select_prebuilt_wheel(&body, &canonicalize("demo"), &version("1.0.0"), "3.12")
        .expect_err("a musllinux wheel is not compatible with the glibc target");

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("prebuilt wheel") && message.contains("demo"),
        "got: {message}"
    );
}

#[test]
fn test_select_prebuilt_wheel_prefers_manylinux_over_musllinux() {
    // Arrange: a mixed index publishing both a musllinux and a manylinux wheel
    // for the same interpreter.
    let body = serde_json::json!({
        "files": [
            {
                "filename": "demo-1.0.0-cp312-cp312-musllinux_1_2_x86_64.whl",
                "url": "https://files.test/demo-1.0.0-cp312-cp312-musllinux_1_2_x86_64.whl",
                "hashes": {"sha256": "musl"}
            },
            {
                "filename": "demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.whl",
                "url": "https://files.test/demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.whl",
                "hashes": {"sha256": "glibc"}
            }
        ]
    })
    .to_string();

    // Act
    let wheel =
        select_prebuilt_wheel(&body, &canonicalize("demo"), &version("1.0.0"), "3.12").unwrap();

    // Assert: the musllinux file is never selected.
    assert_eq!(
        wheel.filename,
        "demo-1.0.0-cp312-cp312-manylinux_2_17_x86_64.whl"
    );
    assert_eq!(wheel.sha256, "glibc");
}

/// A cooldown fixed at 2026-03-26 with a seven-day window.
fn cooldown() -> fromager_core::cooldown::Cooldown {
    fromager_core::cooldown::Cooldown::new(7, UploadTime::parse("2026-03-26T00:00:00Z").unwrap())
        .unwrap()
}

#[test]
fn test_version_rows_with_cooldown_marks_each_status() {
    // Arrange: an old version, a recent one, and one without a timestamp.
    let reference = UploadTime::parse("2026-03-26T00:00:00Z").unwrap();
    let files = vec![
        IndexFile {
            filename: "demo-1.0.0.tar.gz".to_owned(),
            version: version("1.0.0"),
            upload_time: UploadTime::parse("2026-03-01T00:00:00Z"),
        },
        IndexFile {
            filename: "demo-2.0.0.tar.gz".to_owned(),
            version: version("2.0.0"),
            upload_time: UploadTime::parse("2026-03-25T00:00:00Z"),
        },
        IndexFile {
            filename: "demo-3.0.0.tar.gz".to_owned(),
            version: version("3.0.0"),
            upload_time: None,
        },
    ];

    // Act
    let rows = version_rows_with_cooldown("demo", &files, reference, Some(cooldown()), true);

    // Assert: the reference is the command-run instant, so age_days matches it.
    let status = |version: &str| {
        rows.iter()
            .find(|row| row.version == version)
            .unwrap()
            .cooldown
            .as_str()
    };
    assert_eq!(status("1.0.0"), "available");
    assert_eq!(status("2.0.0"), "blocked");
    assert_eq!(status("3.0.0"), "blocked");
    assert_eq!(
        rows.iter()
            .find(|row| row.version == "2.0.0")
            .unwrap()
            .age_days,
        "1"
    );
}

#[test]
fn test_version_rows_with_cooldown_skips_an_incapable_provider() {
    // Arrange
    let reference = UploadTime::parse("2026-03-26T00:00:00Z").unwrap();
    let files = vec![IndexFile {
        filename: "demo-1.0.0.tar.gz".to_owned(),
        version: version("1.0.0"),
        upload_time: None,
    }];

    // Act: the provider cannot report timestamps.
    let rows = version_rows_with_cooldown("demo", &files, reference, Some(cooldown()), false);

    // Assert
    assert_eq!(rows[0].cooldown, "skipped");
}

#[test]
fn test_version_rows_without_a_cooldown_are_empty() {
    // Arrange
    let reference = UploadTime::parse("2026-03-26T00:00:00Z").unwrap();
    let files = vec![IndexFile {
        filename: "demo-1.0.0.tar.gz".to_owned(),
        version: version("1.0.0"),
        upload_time: UploadTime::parse("2026-03-25T00:00:00Z"),
    }];

    // Act
    let rows = version_rows_with_cooldown("demo", &files, reference, None, true);

    // Assert
    assert_eq!(rows[0].cooldown, "");
}

/// A PEP 691 body with one wheel for `demo` 1.0.0 and the given upload time.
fn prebuilt_body(upload_time: Option<&str>) -> String {
    let mut file = serde_json::json!({
        "filename": "demo-1.0.0-py3-none-any.whl",
        "url": "https://files.test/demo-1.0.0-py3-none-any.whl",
        "hashes": {"sha256": "aa"}
    });
    if let Some(upload_time) = upload_time {
        file["upload-time"] = serde_json::Value::String(upload_time.to_owned());
    }
    serde_json::json!({ "files": [file] }).to_string()
}

#[test]
fn test_prebuilt_selection_rejects_a_version_inside_the_cooldown() {
    // Arrange
    let body = prebuilt_body(Some("2026-03-25T00:00:00Z"));

    // Act
    let err = select_prebuilt_wheel_with_cooldown(
        &body,
        &canonicalize("demo"),
        &version("1.0.0"),
        "3.12",
        Some(cooldown()),
        true,
        false,
    )
    .expect_err("a recent prebuilt wheel must be blocked");

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("published 1 day(s) ago")
            && message.contains("7-day release-age cooldown"),
        "got: {message}"
    );
}

#[test]
fn test_prebuilt_selection_accepts_an_old_enough_version() {
    // Arrange
    let body = prebuilt_body(Some("2026-03-01T00:00:00Z"));

    // Act
    let wheel = select_prebuilt_wheel_with_cooldown(
        &body,
        &canonicalize("demo"),
        &version("1.0.0"),
        "3.12",
        Some(cooldown()),
        true,
        false,
    )
    .unwrap();

    // Assert
    assert_eq!(wheel.filename, "demo-1.0.0-py3-none-any.whl");
}

#[test]
fn test_prebuilt_selection_fails_closed_without_a_timestamp() {
    // Arrange: the provider reports timestamps but this file has none.
    let body = prebuilt_body(None);

    // Act
    let err = select_prebuilt_wheel_with_cooldown(
        &body,
        &canonicalize("demo"),
        &version("1.0.0"),
        "3.12",
        Some(cooldown()),
        true,
        false,
    )
    .expect_err("a missing timestamp must fail closed");

    // Assert
    assert!(format!("{err:#}").contains("no upload timestamp"));
}

#[test]
fn test_prebuilt_selection_skips_the_check_for_localhost() {
    // Arrange: a localhost index without timestamps is trusted.
    let body = prebuilt_body(None);

    // Act
    let wheel = select_prebuilt_wheel_with_cooldown(
        &body,
        &canonicalize("demo"),
        &version("1.0.0"),
        "3.12",
        Some(cooldown()),
        false,
        true,
    )
    .unwrap();

    // Assert
    assert_eq!(wheel.filename, "demo-1.0.0-py3-none-any.whl");
}

/// A PEP 691 body built from `(filename, sha256)` wheel entries.
fn wheel_body(files: &[(&str, &str)]) -> String {
    let files: Vec<serde_json::Value> = files
        .iter()
        .map(|(filename, digest)| {
            serde_json::json!({
                "filename": filename,
                "url": format!("https://files.test/{filename}"),
                "hashes": {"sha256": digest},
            })
        })
        .collect();
    serde_json::json!({"files": files}).to_string()
}

#[test]
fn test_select_prebuilt_wheel_for_target_prefers_the_target_specific_wheel() {
    // Arrange: a GIL-specific, a stable-ABI, and a pure wheel for cp314.
    let body = wheel_body(&[
        ("demo-1.0.0-cp314-cp314-linux_x86_64.whl", "interpreter"),
        (
            "demo-1.0.0-cp314-abi3-manylinux_2_17_x86_64.whl",
            "stable-abi",
        ),
        ("demo-1.0.0-py3-none-any.whl", "pure"),
    ]);
    let target = PyTarget::parse("cp314").unwrap();

    // Act
    let wheel =
        select_prebuilt_wheel_for_target(&body, &canonicalize("demo"), &version("1.0.0"), target)
            .unwrap();

    // Assert: the interpreter-specific wheel outranks stable and pure.
    assert_eq!(wheel.filename, "demo-1.0.0-cp314-cp314-linux_x86_64.whl");
}

#[test]
fn test_select_prebuilt_wheel_for_a_free_threaded_target_rejects_gil_wheels() {
    // Arrange: only GIL-specific and stable-ABI (GIL) wheels, plus a pure one.
    let body = wheel_body(&[
        ("demo-1.0.0-cp314-cp314-linux_x86_64.whl", "gil-specific"),
        (
            "demo-1.0.0-cp314-abi3-manylinux_2_17_x86_64.whl",
            "gil-stable-abi",
        ),
        ("demo-1.0.0-py3-none-any.whl", "pure"),
    ]);
    let target = PyTarget::parse("cp314t").unwrap();

    // Act
    let wheel =
        select_prebuilt_wheel_for_target(&body, &canonicalize("demo"), &version("1.0.0"), target)
            .unwrap();

    // Assert: neither GIL wheel serves a free-threaded target, so pure wins.
    assert_eq!(wheel.filename, "demo-1.0.0-py3-none-any.whl");
}

#[test]
fn test_select_prebuilt_wheel_for_a_free_threaded_target_prefers_abi3t() {
    // Arrange: a free-threaded stable-ABI wheel next to a GIL-specific one.
    let body = wheel_body(&[
        ("demo-1.0.0-cp314-cp314-linux_x86_64.whl", "gil-specific"),
        (
            "demo-1.0.0-cp314-abi3t-manylinux_2_17_x86_64.whl",
            "ft-stable-abi",
        ),
    ]);
    let target = PyTarget::parse("cp314t").unwrap();

    // Act
    let wheel =
        select_prebuilt_wheel_for_target(&body, &canonicalize("demo"), &version("1.0.0"), target)
            .unwrap();

    // Assert: the free-threaded stable-ABI wheel is the only compatible one.
    assert_eq!(
        wheel.filename,
        "demo-1.0.0-cp314-abi3t-manylinux_2_17_x86_64.whl"
    );
}

#[test]
fn test_select_cached_wheel_rejects_a_wheel_that_does_not_serve_the_target() {
    // Arrange: the cache holds only a cp312-specific wheel, but the build is
    // for cp314. Build tags are target-independent, so the tag match alone
    // must not allow the adoption.
    let body = cache_body(&[("stub_pkg-1.0.0-0-cp312-cp312-linux_x86_64.whl", "aa")]);

    // Act
    let wheel = select_cached_wheel(
        &body,
        &canonicalize("stub-pkg"),
        &version("1.0.0"),
        "0",
        PyTarget::parse("cp314").unwrap(),
    )
    .unwrap();

    // Assert: a cp312 wheel is a cache miss for a cp314 build.
    assert!(
        wheel.is_none(),
        "a cp312-specific wheel must not serve cp314"
    );
}

#[test]
fn test_select_cached_wheel_accepts_a_pure_wheel_for_a_later_target() {
    // Arrange: the cache holds a pure wheel under the expected build tag.
    let body = cache_body(&[("stub_pkg-1.0.0-0-py3-none-any.whl", "cc")]);

    // Act
    let wheel = select_cached_wheel(
        &body,
        &canonicalize("stub-pkg"),
        &version("1.0.0"),
        "0",
        PyTarget::parse("cp314").unwrap(),
    )
    .unwrap();

    // Assert: a pure wheel serves every target and is adopted.
    assert_eq!(
        wheel
            .expect("a pure cached wheel must serve cp314")
            .filename,
        "stub_pkg-1.0.0-0-py3-none-any.whl"
    );
}

#[test]
fn test_parse_files_visible_filters_by_file_type_and_platform() {
    // Arrange: one version published as an sdist and as an interpreter- and
    // platform-specific wheel.
    let body = serde_json::json!({
        "meta": {"api-version": "1.0"},
        "files": [
            {"filename": "demo-1.0.0.tar.gz", "url": "https://files.test/demo-1.0.0.tar.gz", "hashes": {"sha256": "aa"}},
            {"filename": "demo-1.0.0-cp312-cp312-linux_x86_64.whl", "url": "https://files.test/demo-1.0.0-cp312-cp312-linux_x86_64.whl", "hashes": {"sha256": "bb"}},
        ],
    })
    .to_string();

    // Act: wheels only, platform-checked for cp312 and cp314.
    let wheels_for = |target| {
        parse_files_visible(
            &body,
            "demo",
            CandidateVisibility::new(false, true, false),
            Some(target),
        )
        .unwrap()
        .into_iter()
        .map(|file| file.filename)
        .collect::<Vec<String>>()
    };
    let cp312 = wheels_for(cp312());
    let cp314 = wheels_for(PyTarget::parse("cp314").unwrap());

    // Assert: the sdist is excluded, and only cp312 sees its wheel.
    assert_eq!(cp312, vec!["demo-1.0.0-cp312-cp312-linux_x86_64.whl"]);
    assert!(cp314.is_empty());

    // Act: ignoring the platform admits the same wheel for cp314.
    let ignored = parse_files_visible(
        &body,
        "demo",
        CandidateVisibility::new(false, true, true),
        Some(PyTarget::parse("cp314").unwrap()),
    )
    .unwrap();

    // Assert
    assert_eq!(ignored.len(), 1);
}
