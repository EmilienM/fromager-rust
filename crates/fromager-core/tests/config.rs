use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fromager_core::config::{
    IndexConfig, PackageSettings, Settings, load_package_settings, load_settings,
};
use fromager_core::source::{SourceResolver, effective_source};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config")
}

fn fixture(name: &str) -> PathBuf {
    fixture_dir().join(name)
}

#[test]
fn test_settings_defaults() {
    // Arrange
    let empty = fixture("settings_empty.yaml");

    // Act
    let settings = load_settings(&empty).expect("an empty settings file must load");

    // Assert
    assert_eq!(settings, Settings::default());
    assert_eq!(settings.variant, "cpu");
    assert_eq!(settings.python, "3.12");
    assert_eq!(
        settings.indexes,
        vec![IndexConfig {
            name: "pypi".to_owned(),
            url: "https://pypi.org/simple/".to_owned(),
        }]
    );
    assert!(settings.cache_indexes.is_empty());
}

#[test]
fn test_settings_full() {
    // Arrange
    let full = fixture("settings_full.yaml");

    // Act
    let settings = load_settings(&full).expect("a full settings file must load");

    // Assert
    assert_eq!(settings.variant, "cuda");
    assert_eq!(settings.python, "3.13");
    let indexes: Vec<(&str, &str)> = settings
        .indexes
        .iter()
        .map(|index| (index.name.as_str(), index.url.as_str()))
        .collect();
    assert_eq!(
        indexes,
        vec![
            ("pypi", "https://pypi.org/simple/"),
            ("internal", "https://pypi.test/simple/"),
        ]
    );
    let cache_indexes: Vec<(&str, &str)> = settings
        .cache_indexes
        .iter()
        .map(|index| (index.name.as_str(), index.url.as_str()))
        .collect();
    assert_eq!(cache_indexes, vec![("cache", "https://cache.test/simple/")]);
}

#[test]
fn test_settings_fondue_global_file() {
    // Arrange: fondue's global settings file carries an `sbom` section, an
    // `external_commands` section, and a global changelog keyed by variant
    // with a flat entry list.
    let fondue = fixture("settings_fondue.yaml");

    // Act
    let settings = load_settings(&fondue).expect("fondue's global settings must load");

    // Assert: the accepted sections parse into their typed models, the
    // variant keeps its default, and the variant entries are a flat list.
    let sbom = settings.sbom.as_ref().expect("the sbom section must parse");
    assert_eq!(sbom.supplier, "Organization: Red Hat");
    assert_eq!(sbom.namespace, "https://www.redhat.com");
    assert_eq!(sbom.creators, vec!["Organization: Red Hat"]);
    assert_eq!(sbom.purl_type, "pypi");
    assert_eq!(
        sbom.repository_url.as_deref(),
        Some("https://packages.redhat.com")
    );
    assert!(settings.external_commands.is_some());
    assert_eq!(settings.variant, "cpu");
    assert_eq!(settings.changelog["cpu-ubi9"].len(), 1);
}

#[test]
fn test_sbom_settings_defaults() {
    // Arrange: an empty `sbom` section relies on every default.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.yaml");
    fs::write(&path, "sbom: {}\n").unwrap();

    // Act.
    let settings = load_settings(&path).unwrap();

    // Assert.
    let sbom = settings.sbom.expect("the sbom section must parse");
    assert_eq!(sbom.supplier, "NOASSERTION");
    assert_eq!(sbom.namespace, "https://spdx.org/spdxdocs");
    assert!(sbom.creators.is_empty());
    assert_eq!(sbom.purl_type, "pypi");
    assert_eq!(sbom.repository_url, None);
    assert_eq!(sbom.filename, "fromager.spdx.json");
}

#[test]
fn test_sbom_filename_is_configurable() {
    // Arrange: a settings file flipping the SBOM filename.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.yaml");
    fs::write(&path, "sbom:\n  filename: redhat.spdx.json\n").unwrap();

    // Act.
    let settings = load_settings(&path).unwrap();

    // Assert.
    let sbom = settings.sbom.expect("the sbom section must parse");
    assert_eq!(sbom.filename, "redhat.spdx.json");
}

#[test]
fn test_settings_unknown_field_rejected() {
    // Arrange
    let unknown = fixture("settings_unknown_field.yaml");

    // Act
    let err = load_settings(&unknown).expect_err("an unknown field must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("indxes"),
        "error must name the unknown field, got: {err:#}"
    );
}

#[test]
fn test_package_settings_default_when_missing() {
    // Arrange
    let missing_dir = Path::new("/nonexistent/fromage-rust/test-dir");

    // Act
    let settings =
        load_package_settings(missing_dir, "missing-package").expect("missing file must default");

    // Assert
    assert_eq!(settings, PackageSettings::default());
    assert!(settings.source.is_none());
    assert_eq!(effective_source(&settings, "cpu").provider(), "pypi-sdist");
    assert!(settings.env.is_empty());
}

#[test]
fn test_package_settings_env_and_source() {
    // Arrange
    let dir = fixture_dir();

    // Act
    let settings = load_package_settings(&dir, "demo").expect("package settings must load");

    // Assert
    assert!(matches!(
        settings.source,
        Some(SourceResolver::PypiSdist { .. })
    ));
    assert_eq!(
        settings.env,
        BTreeMap::from([("FOO".to_owned(), "bar".to_owned())])
    );
}

#[test]
fn test_package_settings_build_options_heavy() {
    // Arrange: one file marks its package heavy, the other leaves the field out.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("heavy.yaml"),
        "build_options:\n  heavy: true\n",
    )
    .unwrap();
    fs::write(dir.path().join("plain.yaml"), "env:\n  FOO: bar\n").unwrap();

    // Act
    let heavy = load_package_settings(dir.path(), "heavy").expect("heavy settings must load");
    let plain = load_package_settings(dir.path(), "plain").expect("plain settings must load");

    // Assert: heavy is opt-in, and the default is an ordinary build.
    assert!(heavy.build_options.heavy);
    assert!(!plain.build_options.heavy);
}

#[test]
fn test_corpus_settings_all_fields_load() {
    // Arrange: a settings file carrying the four remaining corpus fields at
    // once, the shape the fondue settings need to load.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("corpus.yaml"),
        "annotations:\n  maintainer: ai-platform\n  tier: 1\nbuild_dir: python\nproject_override:\n  update_build_requires: ['setuptools>=68']\n  remove_build_requires: [ninja]\nbuild_options:\n  exclusive_build: true\nvariants:\n  cpu:\n    annotations:\n      note: prebuilt wheel from the private index\n    pre_built: true\n    wheel_server_url: https://wheels.test/simple/\n",
    )
    .unwrap();

    // Act
    let settings =
        load_package_settings(dir.path(), "corpus").expect("the corpus fields must load");

    // Assert: every field survives and the consumed ones take effect.
    assert!(settings.annotations.is_some());
    assert_eq!(settings.build_dir.as_deref(), Some("python"));
    assert!(settings.build_options.exclusive_build);
    assert!(settings.variants["cpu"].annotations.is_some());
    let ops = settings.patch_ops();
    assert_eq!(
        ops.len(),
        1,
        "project_override must map to a patch operation"
    );
    assert_eq!(ops[0].kind(), "pyproject-build-system");
    assert_eq!(
        effective_source(&settings, "cpu").provider(),
        "pypi-prebuilt"
    );

    // Assert: only the genuinely unused/approximated fields warn.
    let warnings = settings.unused_settings_warnings();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("annotations") && warning.contains("never consumed")),
        "annotations must warn that it is unused, got: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("exclusive_build") && warning.contains("heavy")),
        "exclusive_build must warn that it maps to the heavy lane, got: {warnings:?}"
    );
    assert!(
        !warnings.iter().any(|warning| warning.contains("build_dir")),
        "build_dir is consumed and must not warn, got: {warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("project_override")),
        "project_override is consumed and must not warn, got: {warnings:?}"
    );
}

#[test]
fn test_build_dir_must_stay_inside_the_source_tree() {
    // Arrange: an absolute path and one climbing out of the source root.
    for value in ["/absolute/python", "../python", "python/../../escape"] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("demo.yaml"),
            format!("build_dir: '{value}'\n"),
        )
        .unwrap();

        // Act
        let err = load_package_settings(dir.path(), "demo")
            .expect_err("an escaping build_dir must be rejected");

        // Assert
        assert!(
            format!("{err:#}").contains("build_dir"),
            "the error must name build_dir for {value}, got: {err:#}"
        );
    }
}

#[test]
fn test_build_root_appends_a_relative_build_dir() {
    // Arrange: settings with and without build_dir.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("nested.yaml"), "build_dir: python\n").unwrap();
    fs::write(dir.path().join("plain.yaml"), "env:\n  FOO: bar\n").unwrap();

    // Act
    let nested = load_package_settings(dir.path(), "nested").unwrap();
    let plain = load_package_settings(dir.path(), "plain").unwrap();

    // Assert
    let source = Path::new("/work/sources/demo-1.0.0");
    assert_eq!(
        nested.build_root(source),
        Path::new("/work/sources/demo-1.0.0/python")
    );
    assert_eq!(plain.build_root(source), source);
}

#[test]
fn test_package_settings_unknown_field_rejected() {
    // Arrange
    let dir = fixture_dir();

    // Act
    let err =
        load_package_settings(&dir, "demo_unknown").expect_err("an unknown field must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("environment"),
        "error must name the unknown field, got: {err:#}"
    );
}

#[test]
fn test_package_settings_legacy_source_fields_parse() {
    // Arrange: the source-related subset of cupy_cuda13x.yaml.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("cupy-cuda13x.yaml"),
        "download_source:\n  url: https://gitlab.test/cupy/-/archive/v${version}/cupy-v${version}.tar.gz\n  destination_filename: cupy_cuda13x-${version}.tar.gz\nresolver_dist:\n  include_sdists: false\n  include_wheels: true\n  min_release_age: 0\nvariants:\n  rocm-ubi9:\n    env:\n      FLYDSL_RELEASE_TYPE: release\n",
    )
    .unwrap();

    // Act
    let settings =
        load_package_settings(dir.path(), "cupy-cuda13x").expect("legacy settings must load");

    // Assert: every modeled legacy field survives, with the fromager defaults
    // for the resolver_dist booleans.
    let download = settings.download_source.as_ref().unwrap();
    assert_eq!(
        download.url.as_deref(),
        Some("https://gitlab.test/cupy/-/archive/v${version}/cupy-v${version}.tar.gz")
    );
    assert_eq!(
        download.destination_filename.as_deref(),
        Some("cupy_cuda13x-${version}.tar.gz")
    );
    let resolver = settings.resolver_dist.as_ref().unwrap();
    assert_eq!(resolver.sdist_server_url, None);
    assert!(!resolver.include_sdists);
    assert!(resolver.include_wheels);
    assert!(!resolver.ignore_platform);
    assert_eq!(resolver.min_release_age, Some(0));
    assert_eq!(
        settings.variants["rocm-ubi9"].env["FLYDSL_RELEASE_TYPE"],
        "release"
    );
}

#[test]
fn test_resolver_dist_defaults_follow_fromager() {
    // Arrange: an empty resolver_dist section.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("demo.yaml"), "resolver_dist: {}\n").unwrap();

    // Act
    let settings = load_package_settings(dir.path(), "demo").expect("empty resolver_dist loads");

    // Assert
    let resolver = settings.resolver_dist.as_ref().unwrap();
    assert!(resolver.include_sdists);
    assert!(!resolver.include_wheels);
    assert!(!resolver.ignore_platform);
    assert_eq!(resolver.min_release_age, None);
}

#[test]
fn test_destination_filename_rejects_paths() {
    // Arrange: a destination filename that would escape the sdists directory.
    let yaml = "download_source:\n  url: https://files.test/demo-{version}.tar.gz\n  destination_filename: ../evil.tar.gz\n";
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("demo.yaml"), yaml).unwrap();

    // Act
    let err = load_package_settings(dir.path(), "demo")
        .expect_err("a path-like destination filename must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("destination_filename"),
        "error must name the field, got: {err:#}"
    );
}

#[test]
fn test_ignore_platform_requires_include_wheels() {
    // Arrange: fromager rejects ignore_platform without include_wheels.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("demo.yaml"),
        "resolver_dist:\n  include_wheels: false\n  ignore_platform: true\n",
    )
    .unwrap();

    // Act
    let err = load_package_settings(dir.path(), "demo")
        .expect_err("ignore_platform without include_wheels must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("ignore_platform"),
        "error must name the field, got: {err:#}"
    );
}

#[test]
fn test_legacy_download_source_requires_a_version_placeholder() {
    // Arrange: a legacy template without any version placeholder would serve
    // the same artifact for every version.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("demo.yaml"),
        "download_source:\n  url: https://files.test/demo.tar.gz\n",
    )
    .unwrap();

    // Act
    let err = load_package_settings(dir.path(), "demo")
        .expect_err("a template without a version placeholder must be rejected");

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("download_source.url") && message.contains("placeholder"),
        "got: {message}"
    );
}

#[test]
fn test_settings_rejects_a_min_release_age_file_field() {
    // Arrange: the cooldown is the `--min-release-age` CLI flag, not a
    // settings-file field.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.yaml");
    fs::write(&path, "min_release_age: 7\n").unwrap();

    // Act
    let err = load_settings(&path).expect_err("a CLI-only field must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("min_release_age"),
        "the error must name the field, got: {err:#}"
    );
}

#[test]
fn test_package_settings_patch_operations_parse() {
    // Arrange: a declarative patch list covering a source operation and a
    // metadata operation.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("demo.yaml"),
        "patch:\n  - op: replace-line\n    title: comment foo\n    files: [requirements.txt]\n    search: '^(foo.*)$'\n    replace: '# $1'\n    when_version: '>=1.2'\n  - op: pin-requires-dist-to-constraint\n    title: pin torch\n    requirements: [torch]\n",
    )
    .unwrap();

    // Act
    let settings = load_package_settings(dir.path(), "demo").expect("the patch list must parse");

    // Assert: both operations are kept, in order, with their step.
    assert_eq!(settings.patch.len(), 2);
    assert_eq!(settings.patch[0].kind(), "replace-line");
    assert_eq!(
        settings.patch[0].step(),
        fromager_core::patchops::PatchStep::Sdist
    );
    assert_eq!(settings.patch[1].kind(), "pin-requires-dist-to-constraint");
    assert_eq!(
        settings.patch[1].step(),
        fromager_core::patchops::PatchStep::DistInfoMetadata
    );
    assert_eq!(settings.patch_ops().len(), 2);
}

#[test]
fn test_legacy_project_override_maps_to_pyproject_op() {
    // Arrange: a legacy settings file using `project_override`.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("demo.yaml"),
        "project_override:\n  update_build_requires: ['setuptools>=68']\n  remove_build_requires: [ninja]\n  requires_external: [openssl-libs]\n",
    )
    .unwrap();

    // Act
    let settings =
        load_package_settings(dir.path(), "demo").expect("the legacy project_override must load");

    // Assert: it becomes a leading `pyproject-build-system` operation, and it
    // stays lenient like the legacy field.
    let ops = settings.patch_ops();
    assert_eq!(ops.len(), 1);
    match &ops[0] {
        fromager_core::patchops::PatchOp::PyprojectBuildSystem {
            common,
            update_build_requires,
            remove_build_requires,
            requires_external,
        } => {
            assert_eq!(update_build_requires, &["setuptools>=68"]);
            assert_eq!(remove_build_requires, &["ninja"]);
            assert_eq!(requires_external, &["openssl-libs"]);
            assert!(common.ignore_missing);
        }
        other => panic!("expected a pyproject-build-system operation, got {other:?}"),
    }
}

#[test]
fn test_patch_file_traversal_is_rejected_at_load() {
    // Arrange: a patch file path that climbs out of the source root.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("demo.yaml"),
        "patch:\n  - op: delete-line\n    title: escape\n    files: [../outside.txt]\n    search: foo\n",
    )
    .unwrap();

    // Act
    let err = load_package_settings(dir.path(), "demo")
        .expect_err("a traversing patch path must be rejected");

    // Assert
    assert!(
        format!("{err:#}").contains("escapes the source root"),
        "got: {err:#}"
    );
}

// Python targets: `settings.targets` declares the target axis, while `python`
// remains the derived default target for a legacy settings file.

use fromager_core::config::{DeclaredTarget, parse_targets};
use fromager_core::pytarget::PyTarget;

fn target(text: &str) -> PyTarget {
    PyTarget::parse(text).unwrap()
}

#[test]
fn test_settings_default_target_is_cp312() {
    // Arrange: an empty settings file carries the built-in defaults.
    let empty = fixture("settings_empty.yaml");

    // Act
    let settings = load_settings(&empty).unwrap();

    // Assert: the default target is cp312, primary and required.
    assert_eq!(settings.targets, vec!["cp312".to_owned()]);
    assert_eq!(
        parse_targets(&settings.targets).unwrap(),
        vec![DeclaredTarget {
            target: target("cp312"),
            required: true,
        }]
    );
}

#[test]
fn test_settings_python_derives_the_default_target() {
    // Arrange: a legacy settings file names only the Python version.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.yaml");
    fs::write(&path, "python: \"3.13\"\n").unwrap();

    // Act
    let settings = load_settings(&path).unwrap();

    // Assert: the declared Python version becomes the default target.
    assert_eq!(settings.targets, vec!["cp313".to_owned()]);
    assert_eq!(settings.python, "3.13");
}

#[test]
fn test_settings_explicit_targets_are_kept() {
    // Arrange: a settings file declares the target list with suffixes.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.yaml");
    fs::write(
        &path,
        "targets:\n  - cp312\n  - \"cp314:required\"\n  - \"cp314t:optional\"\n",
    )
    .unwrap();

    // Act
    let settings = load_settings(&path).unwrap();

    // Assert: the raw declarations survive for the parser.
    assert_eq!(
        settings.targets,
        vec![
            "cp312".to_owned(),
            "cp314:required".to_owned(),
            "cp314t:optional".to_owned(),
        ]
    );
}

#[test]
fn test_parse_targets_first_is_primary_and_required() {
    // Arrange and act: a bare list, and one with explicit suffixes.
    let bare = parse_targets(&["cp312".to_owned(), "cp314".to_owned()]).unwrap();
    let suffixed = parse_targets(&[
        "cp312".to_owned(),
        "cp314:required".to_owned(),
        "cp314t:optional".to_owned(),
    ])
    .unwrap();

    // Assert: the first target is always required, later ones default optional.
    assert_eq!(
        bare,
        vec![
            DeclaredTarget {
                target: target("cp312"),
                required: true,
            },
            DeclaredTarget {
                target: target("cp314"),
                required: false,
            },
        ]
    );
    assert!(
        suffixed[0].required,
        "the primary target is always required"
    );
    assert!(suffixed[1].required);
    assert!(!suffixed[2].required);
}

#[test]
fn test_parse_targets_rejects_duplicates() {
    // Arrange and act: the same target declared twice, once with a suffix.
    let err = parse_targets(&[
        "cp312".to_owned(),
        "cp314".to_owned(),
        "cp314:required".to_owned(),
    ])
    .expect_err("a duplicated target must be rejected");

    // Assert: the message names the target.
    assert!(format!("{err:#}").contains("duplicate"), "got: {err:#}");
    assert!(format!("{err:#}").contains("cp314"), "got: {err:#}");
}

#[test]
fn test_parse_targets_rejects_an_optional_primary() {
    // Arrange: an explicit `:optional` on the first target contradicts the
    // primary-is-required rule.
    let err = parse_targets(&["cp312:optional".to_owned(), "cp314".to_owned()])
        .expect_err("the primary target cannot be optional");

    // Assert
    assert!(format!("{err:#}").contains("first target"), "got: {err:#}");
}

#[test]
fn test_parse_targets_rejects_invalid_declarations() {
    // Act and assert: empty lists, bad tags, bad suffixes, and extra fields
    // are all rejected.
    assert!(parse_targets(&[]).is_err());
    for bad in [
        "",
        "cp",
        "pp310",
        "cp312:bogus",
        "cp312:required:extra",
        "cp312:",
    ] {
        assert!(
            parse_targets(&[bad.to_owned()]).is_err(),
            "{bad:?} must be rejected"
        );
    }
}
