//! Tests for build graph construction, ordering, and JSON output.

use std::fs;

use fromager_core::graph::BuildGraph;
use fromager_core::plan::{Plan, PlanMode, PlanPackage};
use pep440_rs::Version;

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn package(name: &str, requires: &[&str]) -> PlanPackage {
    package_at(name, "1.0", requires)
}

fn package_at(name: &str, package_version: &str, requires: &[&str]) -> PlanPackage {
    PlanPackage {
        name: name.to_owned(),
        version: version(package_version),
        sdist_url: format!("https://files.test/{name}-{package_version}.tar.gz"),
        sdist_sha256: "0".repeat(64),
        requires: requires.iter().map(|spec| (*spec).to_owned()).collect(),
        target: None,
    }
}

fn plan(packages: Vec<PlanPackage>) -> Plan {
    Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages,
        targets: Vec::new(),
    }
}

#[test]
fn test_build_order_topological() {
    // Arrange: a depends on b, b depends on c.
    let graph = BuildGraph::from_plan(&plan(vec![
        package("a", &["b"]),
        package("b", &["c"]),
        package("c", &[]),
    ]))
    .unwrap();

    // Act
    let order = graph.build_order().unwrap();

    // Assert: dependencies come first.
    assert_eq!(order, vec!["c", "b", "a"]);
}

#[test]
fn test_from_plan_multiple_versions_of_one_package() {
    // Arrange: two versions of one distribution share a dependency. Both are
    // top-level nodes because no other planned package requires either version.
    let graph = BuildGraph::from_plan(&plan(vec![
        package_at("stub-pkg", "1.0.0", &["stub-dep==1.0.0"]),
        package_at("stub-pkg", "1.1.0", &["stub-dep==1.0.0"]),
        package_at("stub-dep", "1.0.0", &[]),
    ]))
    .unwrap();

    // Assert: each version is its own node.
    assert!(graph.node("stub-pkg==1.0.0").is_some());
    assert!(graph.node("stub-pkg==1.1.0").is_some());
    assert!(graph.node("stub-dep==1.0.0").is_some());

    // Assert: both install edges point at the shared dependency key.
    for parent in ["stub-pkg==1.0.0", "stub-pkg==1.1.0"] {
        let node = graph.node(parent).unwrap();
        assert_eq!(node.edges.len(), 1, "{parent} edges: {:?}", node.edges);
        assert_eq!(node.edges[0].key, "stub-dep==1.0.0");
        assert_eq!(
            node.edges[0].req_type,
            fromager_core::graph::ReqType::Install
        );
    }

    // Assert: both versions are inferred as top-level, the shared dependency
    // is not.
    let toplevel: Vec<&str> = graph
        .node("")
        .unwrap()
        .edges
        .iter()
        .map(|edge| edge.key.as_str())
        .collect();
    assert_eq!(toplevel, vec!["stub-pkg==1.0.0", "stub-pkg==1.1.0"]);
}

#[test]
fn test_build_order_cycle_detected() {
    // Arrange
    let graph = BuildGraph::from_plan(&plan(vec![
        package("alpha", &["beta"]),
        package("beta", &["alpha"]),
    ]))
    .unwrap();

    // Act
    let err = graph.build_order().unwrap_err();

    // Assert
    let message = format!("{err:#}");
    assert!(
        message.contains("cycle"),
        "error must report a cycle, got: {message}"
    );
    assert!(
        message.contains("alpha"),
        "error must name alpha, got: {message}"
    );
    assert!(
        message.contains("beta"),
        "error must name beta, got: {message}"
    );
}

#[test]
fn test_from_plan_filters_markers() {
    // Arrange: python_version < "3" is false for the 3.12 target; the
    // sys_platform == "linux" requirement applies.
    let graph = BuildGraph::from_plan(&plan(vec![
        package(
            "demo",
            &[
                "kept; sys_platform == \"linux\"",
                "dropped; python_version < \"3\"",
                "plain",
            ],
        ),
        package("kept", &[]),
        package("plain", &[]),
    ]))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.json");

    // Act
    graph.write_graph(&path).unwrap();

    // Assert: edges are observable through the public JSON output.
    let json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let requirements: Vec<&str> = json["demo==1.0"]["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| edge["req"].as_str().unwrap())
        .collect();
    assert!(
        requirements.iter().any(|req| req.starts_with("kept")),
        "edges: {requirements:?}"
    );
    assert!(
        requirements.iter().any(|req| req == &"plain"),
        "edges: {requirements:?}"
    );
    assert!(
        !requirements.iter().any(|req| req.starts_with("dropped")),
        "edges: {requirements:?}"
    );
}

#[test]
fn test_graph_json_written() {
    // Arrange
    let graph =
        BuildGraph::from_plan(&plan(vec![package("a", &["b"]), package("b", &[])])).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.json");

    // Act
    graph.write_graph(&path).unwrap();

    // Assert: the fromager-shaped keyed map, root included.
    let json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(json.is_object(), "the graph must be a keyed JSON object");
    assert_eq!(json[""]["canonicalized_name"], "");
    assert_eq!(json[""]["version"], "0");
    assert!(json[""]["edges"].is_array());
    assert_eq!(json["b==1.0"]["canonicalized_name"], "b");
    assert!(json["b==1.0"]["edges"].is_array());
}

// Multi-target plans: a target-specific entry gets the additive
// `name==version@cp314` key, while a shared entry keeps `name==version`.

use fromager_core::plan::PlanTarget;
use fromager_core::pytarget::PyTarget;
use fromager_core::requirements::Pin;

fn target(text: &str) -> PyTarget {
    PyTarget::parse(text).unwrap()
}

/// Declare `targets` primary first: the first required, later ones optional.
fn declared(targets: &[PyTarget]) -> Vec<PlanTarget> {
    targets
        .iter()
        .enumerate()
        .map(|(index, tag)| {
            if index == 0 {
                PlanTarget::required(*tag)
            } else {
                PlanTarget::optional(*tag)
            }
        })
        .collect()
}

fn package_for(
    name: &str,
    package_version: &str,
    requires: &[&str],
    package_target: Option<PyTarget>,
) -> PlanPackage {
    PlanPackage {
        name: name.to_owned(),
        version: version(package_version),
        sdist_url: format!("https://files.test/{name}-{package_version}.tar.gz"),
        sdist_sha256: "0".repeat(64),
        requires: requires.iter().map(|spec| (*spec).to_owned()).collect(),
        target: package_target,
    }
}

fn install_edges(graph: &BuildGraph, key: &str) -> Vec<String> {
    graph
        .node(key)
        .unwrap_or_else(|| panic!("node {key} must exist"))
        .edges
        .iter()
        .filter(|edge| edge.req_type == fromager_core::graph::ReqType::Install)
        .map(|edge| edge.key.clone())
        .collect()
}

/// A plan whose root resolves a different dependency per target.
fn divergent_plan() -> Plan {
    let cp312 = target("cp312");
    let cp314 = target("cp314");
    Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        targets: declared(&[cp312, cp314]),
        packages: vec![
            package_for("root", "1.0", &["foo==1.0"], Some(cp312)),
            package_for("foo", "1.0", &[], Some(cp312)),
            package_for("root", "1.0", &["bar==1.0"], Some(cp314)),
            package_for("bar", "1.0", &[], Some(cp314)),
        ],
    }
}

#[test]
fn test_from_plan_keys_target_specific_packages_with_the_target_suffix() {
    // Act
    let graph = BuildGraph::from_plan(&divergent_plan()).unwrap();

    // Assert: the divergent entries are suffixed and stay apart.
    for key in [
        "root==1.0@cp312",
        "foo==1.0@cp312",
        "root==1.0@cp314",
        "bar==1.0@cp314",
    ] {
        assert!(graph.node(key).is_some(), "missing node {key}");
    }
    assert!(graph.node("root==1.0").is_none());
    assert_eq!(install_edges(&graph, "root==1.0@cp312"), ["foo==1.0@cp312"]);
    assert_eq!(install_edges(&graph, "root==1.0@cp314"), ["bar==1.0@cp314"]);
}

#[test]
fn test_from_plan_links_a_shared_dependency_from_target_specific_parents() {
    // Arrange: both targets require the same shared dependency.
    let cp312 = target("cp312");
    let cp314 = target("cp314");
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        targets: declared(&[cp312, cp314]),
        packages: vec![
            package_for("root", "1.0", &["dep==1.0"], Some(cp312)),
            package_for("root", "1.0", &["dep==1.0"], Some(cp314)),
            package_for("dep", "1.0", &[], None),
        ],
    };

    // Act
    let graph = BuildGraph::from_plan(&plan).unwrap();

    // Assert: both parents reach the single shared node.
    assert!(graph.node("dep==1.0").is_some());
    assert_eq!(install_edges(&graph, "root==1.0@cp312"), ["dep==1.0"]);
    assert_eq!(install_edges(&graph, "root==1.0@cp314"), ["dep==1.0"]);
}

#[test]
fn test_from_plan_toplevel_pin_covers_every_target_variant() {
    // Arrange
    let pins = vec![Pin {
        name: "root".to_owned(),
        version: version("1.0"),
    }];

    // Act
    let graph = BuildGraph::from_plan_with_pins(&divergent_plan(), &pins).unwrap();

    // Assert: both target variants of the pinned package are top-level.
    let top_level: Vec<String> = graph
        .node("")
        .unwrap()
        .edges
        .iter()
        .map(|edge| edge.key.clone())
        .collect();
    assert_eq!(top_level, ["root==1.0@cp312", "root==1.0@cp314"]);
}

/// The planned keys grouped by name, for the `resolved` map of a build edge.
fn resolved_for(plan: &Plan) -> std::collections::BTreeMap<String, String> {
    plan.packages
        .iter()
        .map(|package| (package.name.clone(), package.version.to_string()))
        .collect()
}

#[test]
fn test_record_requirements_links_the_parents_target_variant() {
    // Arrange: a dependency with one variant per target, and a parent that is
    // specific to cp314.
    let cp312 = target("cp312");
    let cp314 = target("cp314");
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        targets: declared(&[cp312, cp314]),
        packages: vec![
            package_for("parent", "1.0", &[], Some(cp314)),
            package_for("child", "1.0", &[], Some(cp312)),
            package_for("child", "1.0", &[], Some(cp314)),
        ],
    };
    let resolved = resolved_for(&plan);
    let mut graph = BuildGraph::from_plan(&plan).unwrap();

    // Act
    graph
        .record_requirements(
            "parent==1.0@cp314",
            fromager_core::graph::ReqType::BuildSystem,
            &["child==1.0".to_owned()],
            &resolved,
            cp314,
        )
        .unwrap();

    // Assert: the build edge selects the parent's own target variant.
    let edges: Vec<String> = graph
        .node("parent==1.0@cp314")
        .unwrap()
        .edges
        .iter()
        .filter(|edge| edge.req_type == fromager_core::graph::ReqType::BuildSystem)
        .map(|edge| edge.key.clone())
        .collect();
    assert_eq!(edges, ["child==1.0@cp314"]);
}

#[test]
fn test_record_requirements_evaluates_markers_for_the_target() {
    // Arrange: a build requirement guarded by `python_version >= "3.14"`, and
    // a parent that builds for each target.
    let cp312 = target("cp312");
    let cp314 = target("cp314");
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        targets: declared(&[cp312, cp314]),
        packages: vec![
            package_for("parent", "1.0", &[], None),
            package_for("dep", "1.0", &[], None),
        ],
    };
    let resolved = resolved_for(&plan);
    let requirements = vec!["dep==1.0; python_version >= \"3.14\"".to_owned()];

    // Act: record for cp312, then for cp314, in separate graphs.
    let mut graph_312 = BuildGraph::from_plan(&plan).unwrap();
    graph_312
        .record_requirements(
            "parent==1.0",
            fromager_core::graph::ReqType::BuildSystem,
            &requirements,
            &resolved,
            cp312,
        )
        .unwrap();
    let mut graph_314 = BuildGraph::from_plan(&plan).unwrap();
    graph_314
        .record_requirements(
            "parent==1.0",
            fromager_core::graph::ReqType::BuildSystem,
            &requirements,
            &resolved,
            cp314,
        )
        .unwrap();

    // Assert: only the cp314 build-dependency closure keeps the requirement.
    let has_build_edge = |graph: &BuildGraph| {
        graph
            .node("parent==1.0")
            .unwrap()
            .edges
            .iter()
            .any(|edge| edge.req_type == fromager_core::graph::ReqType::BuildSystem)
    };
    assert!(!has_build_edge(&graph_312));
    assert!(has_build_edge(&graph_314));
}
