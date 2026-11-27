//! Tests for constraints file generation and the parity shape of
//! `build-order.json` entries.

use std::fs;
use std::path::Path;

use fromager_core::build::build;
use fromager_core::config::Settings;
use fromager_core::constraints::write_constraints_file;
use fromager_core::graph::{BuildGraph, GraphEdge, GraphNode, ReqType};
use fromager_core::plan::{Plan, PlanMode, PlanPackage, write_plan};
use pep440_rs::Version;
use tempfile::TempDir;

/// A planned package node.
fn node(name: &str, version: &str) -> GraphNode {
    GraphNode {
        download_url: format!("https://files.test/{name}-{version}.tar.gz"),
        pre_built: false,
        version: version.to_owned(),
        canonicalized_name: name.to_owned(),
        constraint: None,
        target: None,
        edges: Vec::new(),
    }
}

/// Record `name==version` as a top-level pin.
fn pin(graph: &mut BuildGraph, name: &str, version: &str) {
    graph
        .add_edge(
            "",
            GraphEdge {
                key: format!("{name}=={version}"),
                req_type: ReqType::Toplevel,
                req: format!("{name}=={version}"),
            },
        )
        .unwrap();
}

/// Record an install requirement of `parent` on the node keyed `target`.
fn install(graph: &mut BuildGraph, parent: &str, target: &str, req: &str) {
    install_at(graph, parent, "1.0.0", target, req);
}

/// Record an install requirement of `parent` at `parent_version` on the node
/// keyed `target`.
fn install_at(graph: &mut BuildGraph, parent: &str, parent_version: &str, target: &str, req: &str) {
    graph
        .add_edge(
            &format!("{parent}=={parent_version}"),
            GraphEdge {
                key: target.to_owned(),
                req_type: ReqType::Install,
                req: req.to_owned(),
            },
        )
        .unwrap();
}

/// Record a build-system requirement of `parent` on the node keyed `target`.
fn build_requirement(graph: &mut BuildGraph, parent: &str, target: &str, req: &str) {
    graph
        .add_edge(
            &format!("{parent}==1.0.0"),
            GraphEdge {
                key: target.to_owned(),
                req_type: ReqType::BuildSystem,
                req: req.to_owned(),
            },
        )
        .unwrap();
}

/// A planned package node that is specific to `target`.
fn targeted_node(name: &str, version: &str, target: &str) -> GraphNode {
    let mut node = node(name, version);
    node.target = Some(target.to_owned());
    node
}

/// Record `key` as a top-level pin.
fn pin_key(graph: &mut BuildGraph, key: &str) {
    graph
        .add_edge(
            "",
            GraphEdge {
                key: key.to_owned(),
                req_type: ReqType::Toplevel,
                req: key.to_owned(),
            },
        )
        .unwrap();
}

/// Record an install requirement from the node keyed `parent` on `target`.
fn install_from_key(graph: &mut BuildGraph, parent: &str, target: &str, req: &str) {
    graph
        .add_edge(
            parent,
            GraphEdge {
                key: target.to_owned(),
                req_type: ReqType::Install,
                req: req.to_owned(),
            },
        )
        .unwrap();
}

/// Write a minimal plan for `packages` under `work`.
fn stage_plan(work: &Path, packages: Vec<PlanPackage>) {
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages,
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
}

fn plan_package(name: &str) -> PlanPackage {
    PlanPackage {
        name: name.to_owned(),
        version: "1.0.0".parse::<Version>().unwrap(),
        sdist_url: format!("https://files.test/{name}-1.0.0.tar.gz"),
        sdist_sha256: "0".repeat(64),
        requires: Vec::new(),
        target: None,
    }
}

#[test]
fn test_constraints_pins_sorted() {
    // Arrange: three top-level packages inserted out of name order.
    let mut graph = BuildGraph::new();
    for (name, version) in [("zeta", "1.0.0"), ("alpha", "2.0.0"), ("mid", "3.0.0")] {
        graph.add_node(node(name, version));
        pin(&mut graph, name, version);
    }
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: one `name==version` line per package, sorted by name.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "alpha==2.0.0\nmid==3.0.0\nzeta==1.0.0\n"
    );
}

#[test]
fn test_constraints_note_comment() {
    // Arrange: two versions of stub-pkg. Both are consumers' targets, and only
    // 2.0.0 satisfies every consumer.
    let mut graph = BuildGraph::new();
    for version in ["1.0.0", "2.0.0"] {
        graph.add_node(node("stub-pkg", version));
    }
    for name in ["stub-a", "stub-b"] {
        graph.add_node(node(name, "1.0.0"));
        pin(&mut graph, name, "1.0.0");
    }
    install(&mut graph, "stub-a", "stub-pkg==1.0.0", "stub-pkg>=1");
    install(&mut graph, "stub-b", "stub-pkg==2.0.0", "stub-pkg>=2");
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: the selected version is pinned after a note listing candidates.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "stub-a==1.0.0\nstub-b==1.0.0\n\
         # NOTE: fromager selected stub-pkg==2.0.0 from: ['1.0.0', '2.0.0']\n\
         stub-pkg==2.0.0\n"
    );
}

#[test]
fn test_constraints_conflict_returns_false_and_writes_subset() {
    // Arrange: no single version of stub-pkg satisfies both consumers.
    let mut graph = BuildGraph::new();
    for version in ["1.0.0", "2.0.0"] {
        graph.add_node(node("stub-pkg", version));
    }
    for name in ["stub-a", "stub-b"] {
        graph.add_node(node(name, "1.0.0"));
        pin(&mut graph, name, "1.0.0");
    }
    install(&mut graph, "stub-a", "stub-pkg==1.0.0", "stub-pkg<2");
    install(&mut graph, "stub-b", "stub-pkg==2.0.0", "stub-pkg>=2");
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: the conflict is reported and the resolvable subset is written.
    assert!(!resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "stub-a==1.0.0\nstub-b==1.0.0\n"
    );
}

#[test]
fn test_toplevel_pins_do_not_constrain_selection() {
    // Arrange: stub-pkg 1.0.0 and 2.0.0 are both top-level pins, and a pinned
    // consumer requires stub-pkg>=2. A top-level pin identifies a candidate; it
    // is not a consumer requirement, so it must not make 2.0.0 unsatisfiable.
    let mut graph = BuildGraph::new();
    for version in ["1.0.0", "2.0.0"] {
        graph.add_node(node("stub-pkg", version));
        pin(&mut graph, "stub-pkg", version);
    }
    graph.add_node(node("stub-a", "1.0.0"));
    pin(&mut graph, "stub-a", "1.0.0");
    install(&mut graph, "stub-a", "stub-pkg==2.0.0", "stub-pkg>=2");
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: the highest version satisfying the real consumer wins.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "stub-a==1.0.0\n\
         # NOTE: fromager selected stub-pkg==2.0.0 from: ['1.0.0', '2.0.0']\n\
         stub-pkg==2.0.0\n"
    );
}

#[test]
fn test_consumer_edges_evaluated_per_parent_version() {
    // Arrange: aaa-parent has two planned versions. The stale 1.0.0 node
    // requires zzz-dep<2 while the 2.0.0 node the consumer selects requires
    // zzz-dep>=2. Once aaa-parent resolves to 2.0.0, the edge from its stale
    // 1.0.0 node must not constrain zzz-dep.
    let mut graph = BuildGraph::new();
    for version in ["1.0.0", "2.0.0"] {
        graph.add_node(node("aaa-parent", version));
        graph.add_node(node("zzz-dep", version));
    }
    // The 1.0.0 node is pinned to put it in the install closure; the consumer
    // then selects the 2.0.0 node.
    pin(&mut graph, "aaa-parent", "1.0.0");
    graph.add_node(node("consumer", "1.0.0"));
    pin(&mut graph, "consumer", "1.0.0");
    install(&mut graph, "consumer", "aaa-parent==2.0.0", "aaa-parent>=2");
    install(&mut graph, "aaa-parent", "zzz-dep==1.0.0", "zzz-dep<2");
    install_at(
        &mut graph,
        "aaa-parent",
        "2.0.0",
        "zzz-dep==2.0.0",
        "zzz-dep>=2",
    );
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: both multi-version packages resolve; the stale parent edge is
    // ignored.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "# NOTE: fromager selected aaa-parent==2.0.0 from: ['1.0.0', '2.0.0']\n\
         aaa-parent==2.0.0\n\
         consumer==1.0.0\n\
         # NOTE: fromager selected zzz-dep==2.0.0 from: ['1.0.0', '2.0.0']\n\
         zzz-dep==2.0.0\n"
    );
}

#[test]
fn test_constraints_exclude_prereleases_without_a_prerelease_specifier() {
    // Arrange: stub-pkg has a prerelease and a final candidate. Both consumers
    // accept either version by range, so packaging's SpecifierSet.filter would
    // drop the prerelease and select the final one.
    let mut graph = BuildGraph::new();
    for version in ["1.0a1", "0.9.0"] {
        graph.add_node(node("stub-pkg", version));
    }
    for name in ["stub-a", "stub-b"] {
        graph.add_node(node(name, "1.0.0"));
        pin(&mut graph, name, "1.0.0");
    }
    install(&mut graph, "stub-a", "stub-pkg==1.0a1", "stub-pkg>=0.5");
    install(&mut graph, "stub-b", "stub-pkg==0.9.0", "stub-pkg>=0.5");
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: the final release wins; the prerelease cannot satisfy >=0.5.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "stub-a==1.0.0\nstub-b==1.0.0\n\
         # NOTE: fromager selected stub-pkg==0.9.0 from: ['0.9.0', '1.0a1']\n\
         stub-pkg==0.9.0\n"
    );
}

#[test]
fn test_constraints_allow_prereleases_when_the_specifier_names_one() {
    // Arrange: the consumer asks for a prerelease explicitly, so the
    // prerelease candidate may satisfy it.
    let mut graph = BuildGraph::new();
    for version in ["1.0a1", "0.9.0"] {
        graph.add_node(node("stub-pkg", version));
    }
    for name in ["stub-a", "stub-b"] {
        graph.add_node(node(name, "1.0.0"));
        pin(&mut graph, name, "1.0.0");
    }
    install(&mut graph, "stub-a", "stub-pkg==1.0a1", "stub-pkg>=1.0a1");
    install(&mut graph, "stub-b", "stub-pkg==0.9.0", "stub-pkg>=1.0a1");
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: only the prerelease satisfies >=1.0a1.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "stub-a==1.0.0\nstub-b==1.0.0\n\
         # NOTE: fromager selected stub-pkg==1.0a1 from: ['0.9.0', '1.0a1']\n\
         stub-pkg==1.0a1\n"
    );
}

#[test]
fn test_constraints_exclude_dev_releases_from_final_specifiers() {
    // Arrange: a development release outranks the final candidate but must not
    // satisfy a specifier that names no prerelease.
    let mut graph = BuildGraph::new();
    for version in ["2.0.dev1", "1.5.0"] {
        graph.add_node(node("stub-pkg", version));
    }
    for name in ["stub-a", "stub-b"] {
        graph.add_node(node(name, "1.0.0"));
        pin(&mut graph, name, "1.0.0");
    }
    install(&mut graph, "stub-a", "stub-pkg==2.0.dev1", "stub-pkg>=1.0");
    install(&mut graph, "stub-b", "stub-pkg==1.5.0", "stub-pkg>=1.0");
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: the dev release is not usable, so the final release is selected.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "stub-a==1.0.0\nstub-b==1.0.0\n\
         # NOTE: fromager selected stub-pkg==1.5.0 from: ['1.5.0', '2.0.dev1']\n\
         stub-pkg==1.5.0\n"
    );
}

#[test]
fn test_constraints_not_equal_prerelease_does_not_enable_prereleases() {
    // Arrange: `!=` never enables prereleases in packaging, even when the
    // excluded version is itself a prerelease.
    let mut graph = BuildGraph::new();
    for version in ["1.0a1", "0.9.0"] {
        graph.add_node(node("stub-pkg", version));
    }
    for name in ["stub-a", "stub-b"] {
        graph.add_node(node(name, "1.0.0"));
        pin(&mut graph, name, "1.0.0");
    }
    install(&mut graph, "stub-a", "stub-pkg==1.0a1", "stub-pkg!=1.0a2");
    install(&mut graph, "stub-b", "stub-pkg==0.9.0", "stub-pkg!=1.0a2");
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: the prerelease is still excluded, leaving the final release.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "stub-a==1.0.0\nstub-b==1.0.0\n\
         # NOTE: fromager selected stub-pkg==0.9.0 from: ['0.9.0', '1.0a1']\n\
         stub-pkg==0.9.0\n"
    );
}

#[test]
fn test_constraints_closure_excludes_build_dependencies() {
    // Arrange: build-tool is only a build dependency of root-pkg, and its own
    // install dependency is not part of the root-reachable install closure.
    let mut graph = BuildGraph::new();
    graph.add_node(node("root-pkg", "1.0.0"));
    pin(&mut graph, "root-pkg", "1.0.0");
    graph.add_node(node("runtime-dep", "1.0.0"));
    install(
        &mut graph,
        "root-pkg",
        "runtime-dep==1.0.0",
        "runtime-dep>=1",
    );
    graph.add_node(node("build-tool", "2.0.0"));
    build_requirement(&mut graph, "root-pkg", "build-tool==2.0.0", "build-tool>=2");
    graph.add_node(node("tool-runtime", "3.0.0"));
    install_at(
        &mut graph,
        "build-tool",
        "2.0.0",
        "tool-runtime==3.0.0",
        "tool-runtime>=3",
    );
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: only the install closure appears.
    assert!(resolved);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "root-pkg==1.0.0\nruntime-dep==1.0.0\n"
    );
}

#[tokio::test]
async fn test_build_order_fields() {
    // Arrange: a plan whose wheel is already in the flat index, so the build
    // stage reuses it and records the entry without invoking a backend.
    let root = TempDir::new().unwrap();
    let work = root.path().join("work");
    fs::create_dir_all(work.join("index")).unwrap();
    stage_plan(&work, vec![plan_package("stub-pkg")]);
    fs::write(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl"),
        b"wheel",
    )
    .unwrap();

    // Act
    build(&work, &Settings::default(), None, false)
        .await
        .unwrap();

    // Assert: the entry carries fromager's fields.
    let contents = fs::read_to_string(work.join("build-order.json")).unwrap();
    let entries: Vec<serde_json::Value> = serde_json::from_str(&contents).unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry["req"], "stub-pkg==1.0.0");
    assert_eq!(entry["constraint"], "");
    assert_eq!(entry["dist"], "stub-pkg");
    assert_eq!(entry["version"], "1.0.0");
    assert_eq!(entry["prebuilt"], false);
    assert_eq!(
        entry["source_url"],
        "https://files.test/stub-pkg-1.0.0.tar.gz"
    );
    assert_eq!(entry["source_url_type"], "sdist");
    assert!(
        entry.get("source_provider").is_none(),
        "source_provider is only written when a source resolver is configured"
    );
}

#[test]
fn test_constraints_match_consumers_of_divergent_target_nodes() {
    // Arrange: two cp314 parents require `dep<2`, which only version 1.0.0
    // satisfies, while version 2.0.0 is a top-level pin. Every node is keyed
    // with the target suffix, so the consumers must still be visible to the
    // unsuffixed `dep==version` lookup.
    let mut graph = BuildGraph::new();
    graph.add_node(targeted_node("root-a", "1.0.0", "cp314"));
    graph.add_node(targeted_node("root-b", "1.0.0", "cp314"));
    graph.add_node(targeted_node("dep", "1.0.0", "cp314"));
    graph.add_node(targeted_node("dep", "2.0.0", "cp314"));
    pin_key(&mut graph, "root-a==1.0.0@cp314");
    pin_key(&mut graph, "root-b==1.0.0@cp314");
    pin_key(&mut graph, "dep==2.0.0@cp314");
    for parent in ["root-a==1.0.0@cp314", "root-b==1.0.0@cp314"] {
        install_from_key(&mut graph, parent, "dep==1.0.0@cp314", "dep<2");
    }
    let root = TempDir::new().unwrap();
    let path = root.path().join("constraints.txt");

    // Act
    let resolved = write_constraints_file(&graph, &path).unwrap();

    // Assert: both target-specific consumers constrain the choice, so 1.0.0 is
    // selected. Losing them would make each version look unused and conflict.
    let contents = fs::read_to_string(&path).unwrap();
    assert!(
        resolved,
        "the targeted consumers must resolve to version 1.0.0, got:\n{contents}"
    );
    assert!(
        contents.contains("dep==1.0.0"),
        "dep must be pinned to 1.0.0, got:\n{contents}"
    );
    assert!(
        !contents.contains("dep==2.0.0"),
        "the top-level pin's version must not win, got:\n{contents}"
    );
}
