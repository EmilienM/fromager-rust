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
    }
}

fn plan(packages: Vec<PlanPackage>) -> Plan {
    Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages,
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
