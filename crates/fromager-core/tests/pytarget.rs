//! Tests for declared Python targets and wheel-tag generation.
//!
//! The expected sequences mirror `packaging.tags.cpython_tags()` followed by
//! `packaging.tags.compatible_tags()`, which is what fromager's
//! `cpython_target_tags()` yields.

use std::collections::HashSet;
use std::path::Path;

use fromager_core::pytarget::{
    PyTarget, WheelTag, default_platforms, serves, serves_with_platforms, target_tags,
    wheel_tags_from_filename,
};

fn target(text: &str) -> PyTarget {
    PyTarget::parse(text).unwrap()
}

fn platforms(list: &[&str]) -> Vec<String> {
    list.iter().map(|platform| (*platform).to_owned()).collect()
}

fn tag(python: &str, abi: &str, platform: &str) -> WheelTag {
    WheelTag {
        python: python.to_owned(),
        abi: abi.to_owned(),
        platform: platform.to_owned(),
    }
}

fn tag_texts(target: PyTarget, platform: &str) -> Vec<String> {
    target_tags(target, &platforms(&[platform]))
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[test]
fn test_parse_cpython_tag() {
    // Act and assert: the major digit is separate from the minor digits.
    assert_eq!(
        PyTarget::parse("cp312").unwrap(),
        PyTarget {
            version: (3, 12),
            free_threaded: false,
        }
    );
    assert_eq!(
        PyTarget::parse("cp314").unwrap(),
        PyTarget {
            version: (3, 14),
            free_threaded: false,
        }
    );
    assert_eq!(
        PyTarget::parse("cp314t").unwrap(),
        PyTarget {
            version: (3, 14),
            free_threaded: true,
        }
    );
    assert_eq!(
        PyTarget::parse("cp313t").unwrap(),
        PyTarget {
            version: (3, 13),
            free_threaded: true,
        }
    );
}

#[test]
fn test_parse_cpython_tag_rejects_invalid_forms() {
    // Act and assert
    for text in ["pp310", "cpython314", "cp", "314t", "", "cp314 ", " cp314"] {
        let result = PyTarget::parse(text);
        assert!(result.is_err(), "{text:?} should be rejected");
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("invalid CPython tag"),
            "error for {text:?} should name the invalid tag: {message}"
        );
    }
}

#[test]
fn test_parse_display_round_trip() {
    // Act and assert
    for text in ["cp312", "cp314", "cp314t", "cp313t", "cp27"] {
        let parsed = PyTarget::parse(text).unwrap();
        assert_eq!(parsed.to_string(), text);
        assert_eq!(PyTarget::parse(&parsed.to_string()).unwrap(), parsed);
    }
}

#[test]
fn test_cp312_target_tags_exact_sequence() {
    // Arrange: the default M4 target on a fixed platform.
    let expected = [
        "cp312-cp312-linux_x86_64",
        "cp312-abi3-linux_x86_64",
        "cp312-none-linux_x86_64",
        "cp311-abi3-linux_x86_64",
        "cp310-abi3-linux_x86_64",
        "cp39-abi3-linux_x86_64",
        "cp38-abi3-linux_x86_64",
        "cp37-abi3-linux_x86_64",
        "cp36-abi3-linux_x86_64",
        "cp35-abi3-linux_x86_64",
        "cp34-abi3-linux_x86_64",
        "cp33-abi3-linux_x86_64",
        "cp32-abi3-linux_x86_64",
        "py312-none-linux_x86_64",
        "py3-none-linux_x86_64",
        "py311-none-linux_x86_64",
        "py310-none-linux_x86_64",
        "py39-none-linux_x86_64",
        "py38-none-linux_x86_64",
        "py37-none-linux_x86_64",
        "py36-none-linux_x86_64",
        "py35-none-linux_x86_64",
        "py34-none-linux_x86_64",
        "py33-none-linux_x86_64",
        "py32-none-linux_x86_64",
        "py31-none-linux_x86_64",
        "py30-none-linux_x86_64",
        "cp312-none-any",
        "py312-none-any",
        "py3-none-any",
        "py311-none-any",
        "py310-none-any",
        "py39-none-any",
        "py38-none-any",
        "py37-none-any",
        "py36-none-any",
        "py35-none-any",
        "py34-none-any",
        "py33-none-any",
        "py32-none-any",
        "py31-none-any",
        "py30-none-any",
    ];

    // Act
    let actual = tag_texts(target("cp312"), "linux_x86_64");

    // Assert: the order matches packaging's sys_tags().
    assert_eq!(actual, expected);
}

#[test]
fn test_abi_exclusivity_for_free_threaded_and_gil_targets() {
    // Arrange
    let platform = platforms(&["linux_x86_64"]);

    // Act
    let gil = target_tags(target("cp314"), &platform);
    let free_threaded = target_tags(target("cp314t"), &platform);

    // Assert: each mode only gets its own stable ABI.
    assert_eq!(gil[0], tag("cp314", "cp314", "linux_x86_64"));
    assert_eq!(free_threaded[0], tag("cp314", "cp314t", "linux_x86_64"));
    assert!(gil.iter().any(|tag| tag.abi == "abi3"));
    assert!(!gil.iter().any(|tag| tag.abi == "abi3t"));
    assert!(free_threaded.iter().any(|tag| tag.abi == "abi3t"));
    assert!(!free_threaded.iter().any(|tag| tag.abi == "abi3"));
}

#[test]
fn test_target_tags_respect_version_and_platforms() {
    // Act
    let tags = target_tags(target("cp313"), &platforms(&["linux_aarch64"]));

    // Assert
    let interpreters: HashSet<&str> = tags.iter().map(|tag| tag.python.as_str()).collect();
    assert!(interpreters.contains("cp313"));
    assert!(!interpreters.contains("cp314"));
    let platform_values: HashSet<&str> = tags.iter().map(|tag| tag.platform.as_str()).collect();
    assert_eq!(platform_values, HashSet::from(["linux_aarch64", "any"]));
}

#[test]
fn test_multi_abi_wheel_serves_both_315_targets() {
    // Arrange: one wheel, two stable ABIs in a compressed field.
    let wheel =
        wheel_tags_from_filename(Path::new("example-1.0-cp315-abi3.abi3t-linux_x86_64.whl"))
            .unwrap();
    let platform = platforms(&["linux_x86_64"]);

    // Assert: the file name expands to one tag per ABI.
    assert_eq!(
        wheel,
        vec![
            tag("cp315", "abi3", "linux_x86_64"),
            tag("cp315", "abi3t", "linux_x86_64"),
        ]
    );
    assert!(serves_with_platforms(target("cp315"), &wheel, &platform));
    assert!(serves_with_platforms(target("cp315t"), &wheel, &platform));
}

#[test]
fn test_compressed_tags_expand_in_every_position() {
    // Arrange: compressed python and platform fields, plus a single ABI.
    let wheel = wheel_tags_from_filename(Path::new("demo-1.0-py2.py3-none-any.whl")).unwrap();
    let platform = platforms(&["linux_x86_64"]);

    // Assert: every dot alternative becomes a tag.
    assert_eq!(
        wheel,
        vec![tag("py2", "none", "any"), tag("py3", "none", "any"),]
    );
    assert!(serves_with_platforms(target("cp312"), &wheel, &platform));
}

#[test]
fn test_interpreter_specific_wheel_serves_only_its_version() {
    // Arrange
    let platform = platforms(&["linux_x86_64"]);
    let wheel = vec![tag("cp312", "cp312", "linux_x86_64")];

    // Assert: a compiled cp312 extension cannot load in cp314.
    assert!(serves_with_platforms(target("cp312"), &wheel, &platform));
    assert!(!serves_with_platforms(target("cp314"), &wheel, &platform));
    assert!(!serves_with_platforms(target("cp314t"), &wheel, &platform));
}

#[test]
fn test_pure_python_wheel_serves_every_target() {
    // Arrange
    let platform = platforms(&["linux_x86_64"]);
    let wheel = vec![tag("py3", "none", "any")];

    // Assert
    for text in ["cp312", "cp313", "cp314", "cp314t", "cp315"] {
        assert!(
            serves_with_platforms(target(text), &wheel, &platform),
            "py3-none-any should serve {text}"
        );
    }
}

#[test]
fn test_abi3_wheel_serves_gil_targets_but_not_free_threaded() {
    // Arrange
    let platform = platforms(&["linux_x86_64"]);
    let wheel = vec![tag("cp312", "abi3", "linux_x86_64")];

    // Assert: the stable ABI serves this and later GIL targets only.
    assert!(serves_with_platforms(target("cp312"), &wheel, &platform));
    assert!(serves_with_platforms(target("cp314"), &wheel, &platform));
    assert!(!serves_with_platforms(target("cp314t"), &wheel, &platform));
}

#[test]
fn test_manylinux_wheel_serves_the_native_linux_target() {
    // Arrange: the prebuilt selector accepts every manylinux wheel for the
    // target architecture, so reuse must too.
    let platform = platforms(&["linux_x86_64"]);
    let wheel = vec![tag("cp312", "cp312", "manylinux_2_17_x86_64")];

    // Assert
    assert!(serves_with_platforms(target("cp312"), &wheel, &platform));
}

#[test]
fn test_wheel_tag_fields_require_three_positions() {
    // Act and assert
    let two_fields = [String::from("cp312"), String::from("cp312")];
    assert!(WheelTag::from_filename_fields(&two_fields).is_err());

    let empty_alternative = [
        String::from("cp312"),
        String::from("abi3."),
        String::from("any"),
    ];
    assert!(WheelTag::from_filename_fields(&empty_alternative).is_err());
}

#[test]
fn test_serves_uses_the_native_platform() {
    // Arrange
    let platform = default_platforms().into_iter().next().unwrap();
    let wheel = vec![tag("cp312", "cp312", &platform)];

    // Assert
    assert!(serves(target("cp312"), &wheel));
    assert!(!serves(target("cp314"), &wheel));
}

#[test]
fn test_default_platforms_name_the_native_platform() {
    // Act
    let platform = default_platforms();

    // Assert
    assert!(!platform.is_empty());
    if cfg!(target_os = "linux") {
        assert!(platform[0].starts_with("linux_"), "{:?}", platform);
    }
}

#[test]
fn test_wheel_tag_serde_round_trip() {
    // Arrange
    let wheel_tag = tag("cp312", "cp312", "linux_x86_64");

    // Act
    let encoded = serde_json::to_string(&wheel_tag).unwrap();
    let decoded: WheelTag = serde_json::from_str(&encoded).unwrap();

    // Assert
    assert_eq!(
        encoded,
        r#"{"python":"cp312","abi":"cp312","platform":"linux_x86_64"}"#
    );
    assert_eq!(decoded, wheel_tag);
}

#[test]
fn test_wheel_tag_ordering_is_deterministic() {
    // Arrange: an unsorted set of tags.
    let mut tags = vec![
        tag("py3", "none", "any"),
        tag("cp312", "cp312", "linux_x86_64"),
        tag("cp312", "abi3", "linux_x86_64"),
    ];

    // Act
    tags.sort();

    // Assert: derived ordering sorts by python, then abi, then platform.
    assert_eq!(
        tags,
        vec![
            tag("cp312", "abi3", "linux_x86_64"),
            tag("cp312", "cp312", "linux_x86_64"),
            tag("py3", "none", "any"),
        ]
    );
}

#[test]
fn test_uv_selector_uses_the_version_only_spelling() {
    // Act and assert: uv resolves `3.14` to a GIL interpreter and `3.14t` to a
    // free-threaded one; `uv venv --python` accepts both spellings.
    assert_eq!(PyTarget::parse("cp312").unwrap().uv_selector(), "3.12");
    assert_eq!(PyTarget::parse("cp314").unwrap().uv_selector(), "3.14");
    assert_eq!(PyTarget::parse("cp314t").unwrap().uv_selector(), "3.14t");
    assert_eq!(PyTarget::parse("cp314").unwrap().python_version(), "3.14");
}
