//! Parity tests for the fromager-shaped build graph: reading fromager's own
//! graph fixture, byte-exact serialization, tolerant reads, and build
//! dependency edge capture.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;

use flate2::Compression;
use flate2::write::GzEncoder;
use fromager_core::build::build;
use fromager_core::config::Settings;
use fromager_core::graph::{BuildGraph, GraphEdge, GraphNode, ReqType, read_graph};
use fromager_core::plan::{Plan, PlanMode, PlanPackage, write_plan};
use fromager_core::prepare::prepare;
use pep440_rs::Version;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// The stub PEP 517 backend used by the build-stage tests.
const STUB_BACKEND: &str = include_str!("fixtures/backend/stub_backend.py");

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn test_read_fromager_fixture() {
    // Arrange: fromager's own graph fixture from its e2e suite.
    let graph = read_graph(&fixtures().join("parity/graph.json")).unwrap();

    // Assert: fromager's DependencyGraph.__len__ excludes the root node.
    assert_eq!(graph.node_count(), 301);

    // Assert: root skip semantics: the root node exists under the empty key,
    // carries no download URL or name, and only top-level edges.
    let root = graph.node("").expect("the root node must be present");
    assert_eq!(root.version, "0");
    assert!(root.download_url.is_empty());
    assert!(root.canonicalized_name.is_empty());
    assert!(!root.pre_built);
    assert!(
        root.edges
            .iter()
            .all(|edge| edge.req_type == ReqType::Toplevel),
        "the root must only carry toplevel edges"
    );
    assert_eq!(root.edges[0].key, "vllm==0.6.4.post1");
    assert_eq!(root.edges[0].req, "vllm[cuda]==0.6.4.post1");

    // Assert: a regular node carries every field and build/install edges.
    let node = graph
        .node("python-dateutil==2.9.0.post0")
        .expect("python-dateutil must be present");
    assert_eq!(node.canonicalized_name, "python-dateutil");
    assert_eq!(node.version, "2.9.0.post0");
    assert!(
        node.download_url
            .starts_with("https://files.pythonhosted.org/"),
        "got: {}",
        node.download_url
    );
    assert!(
        node.constraint.is_none(),
        "older graph files carry no constraint"
    );
    let types: BTreeSet<ReqType> = node.edges.iter().map(|edge| edge.req_type).collect();
    for expected in [
        ReqType::BuildSystem,
        ReqType::BuildBackend,
        ReqType::BuildSdist,
        ReqType::Install,
    ] {
        assert!(
            types.contains(&expected),
            "python-dateutil must carry a {expected:?} edge, got: {types:?}"
        );
    }
    for edge in &node.edges {
        assert!(!edge.key.is_empty());
        assert!(!edge.req.is_empty());
    }
}

#[test]
fn test_write_matches_expected_shape() {
    // Arrange: a hand-built 3-node graph (root plus two packages), with one
    // constraint set and one unset.
    let mut graph = BuildGraph::new();
    graph.add_node(GraphNode {
        download_url: "https://files.test/a-1.0.0.tar.gz".to_owned(),
        pre_built: false,
        version: "1.0".to_owned(),
        canonicalized_name: "a".to_owned(),
        constraint: Some("a<2".to_owned()),
        target: None,
        edges: Vec::new(),
    });
    graph.add_node(GraphNode {
        download_url: "https://files.test/b-2.0.0.tar.gz".to_owned(),
        pre_built: false,
        version: "2.0".to_owned(),
        canonicalized_name: "b".to_owned(),
        constraint: None,
        target: None,
        edges: Vec::new(),
    });
    graph
        .add_edge(
            "",
            GraphEdge {
                key: "a==1.0".to_owned(),
                req_type: ReqType::Toplevel,
                req: "a==1.0".to_owned(),
            },
        )
        .unwrap();
    graph
        .add_edge(
            "a==1.0",
            GraphEdge {
                key: "b==2.0".to_owned(),
                req_type: ReqType::Install,
                req: "b>=2".to_owned(),
            },
        )
        .unwrap();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("graph.json");

    // Act
    graph.write_graph(&path).unwrap();

    // Assert: byte-for-byte parity with fromager's indent=2 serialization.
    let actual = fs::read_to_string(&path).unwrap();
    let expected = fs::read_to_string(fixtures().join("parity/graph-written.json")).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn test_constraint_tolerant_read() {
    // Arrange: an older object-form graph whose nodes have no `constraint`.
    let dir = TempDir::new().unwrap();
    let object_path = dir.path().join("object.json");
    fs::write(
        &object_path,
        r#"{
  "": {"download_url": "", "pre_built": false, "version": "0", "canonicalized_name": "", "edges": [{"key": "pkg==1.0", "req_type": "toplevel", "req": "pkg==1.0"}]},
  "pkg==1.0": {"download_url": "https://files.test/pkg-1.0.tar.gz", "pre_built": false, "version": "1.0", "canonicalized_name": "pkg", "edges": []}
}"#,
    )
    .unwrap();

    // Act
    let graph = read_graph(&object_path).unwrap();

    // Assert
    assert_eq!(graph.node_count(), 1);
    assert_eq!(graph.node("pkg==1.0").unwrap().constraint, None);

    // Arrange: the list form, whose node keys are derived from name and version.
    let list_path = dir.path().join("list.json");
    fs::write(
        &list_path,
        r#"[
  {"download_url": "", "pre_built": false, "version": "0", "canonicalized_name": "", "edges": []},
  {"download_url": "", "pre_built": false, "version": "1.0", "canonicalized_name": "pkg", "edges": []}
]"#,
    )
    .unwrap();

    // Act
    let graph = read_graph(&list_path).unwrap();

    // Assert
    assert_eq!(graph.node_count(), 1);
    assert!(graph.node("pkg==1.0").is_some());
}

/// Answer one HTTP request from `routes`.
fn handle(mut stream: TcpStream, routes: &BTreeMap<String, Vec<u8>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header) {
            Ok(0) | Err(_) => break,
            Ok(_) if header == "\r\n" => break,
            Ok(_) => {}
        }
    }
    let target = request_line.split_whitespace().nth(1).unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");
    let (status, body) = match routes.get(path) {
        Some(body) => ("200 OK", body.clone()),
        None => ("404 Not Found", b"not found".to_vec()),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

/// Build a `{name}-{version}.tar.gz` source distribution in memory.
fn build_sdist(staging: &Path, name: &str, version: &str, build_requires: &[&str]) -> Vec<u8> {
    let root_name = format!("{name}-{version}");
    let root = staging.join(&root_name);
    fs::create_dir_all(root.join("backend")).unwrap();
    let requires = build_requires
        .iter()
        .map(|requirement| format!("\"{requirement}\""))
        .collect::<Vec<_>>()
        .join(", ");
    fs::write(
        root.join("pyproject.toml"),
        format!(
            "[project]\nname = \"{name}\"\nversion = \"{version}\"\n\n\
             [build-system]\nrequires = [{requires}]\n\
             build-backend = \"stub_backend\"\nbackend-path = [\"backend\"]\n"
        ),
    )
    .unwrap();
    fs::write(root.join("backend/stub_backend.py"), STUB_BACKEND).unwrap();

    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut archive = tar::Builder::new(encoder);
    archive.append_dir_all(&root_name, &root).unwrap();
    let encoder = archive.into_inner().unwrap();
    encoder.finish().unwrap()
}

/// Write a minimal wheel into `index` for the module `module`.
fn write_wheel(index: &Path, module: &str, dist: &str, version: &str) {
    fs::create_dir_all(index).unwrap();
    let file =
        fs::File::create(index.join(format!("{module}-{version}-py3-none-any.whl"))).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default();
    let mut add = |name: &str, contents: &str| {
        writer.start_file(name, options).unwrap();
        writer.write_all(contents.as_bytes()).unwrap();
    };
    add(&format!("{module}/__init__.py"), "");
    add(
        &format!("{module}-{version}.dist-info/METADATA"),
        &format!("Metadata-Version: 2.1\nName: {dist}\nVersion: {version}\n"),
    );
    add(
        &format!("{module}-{version}.dist-info/WHEEL"),
        "Wheel-Version: 1.0\nGenerator: stub\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
    );
    add(&format!("{module}-{version}.dist-info/RECORD"), "");
    writer.finish().unwrap();
}

#[tokio::test]
async fn test_build_dep_edges_recorded() {
    // Arrange: two planned packages. stub-pkg depends on stub-install, declares
    // a build-system requirement, and the stub backend returns distinct
    // build-backend and build-sdist requirement sets.
    let root = TempDir::new().unwrap();
    let staging = root.path().join("staging");
    fs::create_dir_all(&staging).unwrap();
    let install_sdist = build_sdist(&staging.join("install"), "stub-install", "1.0.0", &[]);
    let pkg_sdist = build_sdist(&staging.join("pkg"), "stub-pkg", "1.0.0", &["stub-sys>=1"]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/files/stub_install-1.0.0.tar.gz".to_owned(),
        install_sdist.clone(),
    );
    routes.insert("/files/stub_pkg-1.0.0.tar.gz".to_owned(), pkg_sdist.clone());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &routes);
        }
    });

    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![
            PlanPackage {
                name: "stub-install".to_owned(),
                version: version("1.0.0"),
                sdist_url: format!("http://{address}/files/stub_install-1.0.0.tar.gz"),
                sdist_sha256: sha256_hex(&install_sdist),
                requires: Vec::new(),
                target: None,
            },
            PlanPackage {
                name: "stub-pkg".to_owned(),
                version: version("1.0.0"),
                sdist_url: format!("http://{address}/files/stub_pkg-1.0.0.tar.gz"),
                sdist_sha256: sha256_hex(&pkg_sdist),
                requires: vec!["stub-install==1.0.0".to_owned()],
                target: None,
            },
        ],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    write_wheel(&work.join("index"), "stub_sys", "stub-sys", "1.0.0");
    write_wheel(&work.join("index"), "stub_dep", "stub-dep", "1.0.0");
    write_wheel(&work.join("index"), "stub_sdep", "stub-sdep", "2.0.0");

    // Act: prepare installs the build-system requirement and records its edge;
    // build installs the hook requirements and records their edges.
    let settings = Settings {
        indexes: Vec::new(),
        ..Settings::default()
    };
    let settings_dir = TempDir::new().unwrap();
    prepare(&work, &settings, None, None).await.unwrap();
    build(&work, &settings, Some(settings_dir.path()), false)
        .await
        .unwrap();

    // Assert: every requirement type appears exactly where expected.
    let graph = read_graph(&work.join("graph.json")).unwrap();
    let mut types = BTreeSet::new();
    for node in graph.nodes() {
        for edge in &node.edges {
            types.insert(edge.req_type);
        }
    }
    for edge in &graph.node("").unwrap().edges {
        types.insert(edge.req_type);
    }
    assert_eq!(
        types,
        BTreeSet::from([
            ReqType::Toplevel,
            ReqType::Install,
            ReqType::BuildSystem,
            ReqType::BuildBackend,
            ReqType::BuildSdist,
        ]),
        "the graph must carry all five requirement types"
    );

    let root_node = graph.node("").unwrap();
    assert!(
        root_node.edges.iter().any(|edge| {
            edge.req_type == ReqType::Toplevel
                && edge.key == "stub-pkg==1.0.0"
                && edge.req == "stub-pkg==1.0.0"
        }),
        "the root must pin stub-pkg, got: {:?}",
        root_node.edges
    );

    let pkg = graph.node("stub-pkg==1.0.0").unwrap();
    let has_edge = |req_type: ReqType, key: &str, req: &str| {
        pkg.edges
            .iter()
            .any(|edge| edge.req_type == req_type && edge.key == key && edge.req == req)
    };
    assert!(
        has_edge(
            ReqType::Install,
            "stub-install==1.0.0",
            "stub-install==1.0.0"
        ),
        "got: {:?}",
        pkg.edges
    );
    assert!(
        has_edge(ReqType::BuildSystem, "stub-sys==1.0.0", "stub-sys>=1"),
        "got: {:?}",
        pkg.edges
    );
    assert!(
        has_edge(ReqType::BuildBackend, "stub-dep==1.0.0", "stub-dep>=1"),
        "got: {:?}",
        pkg.edges
    );
    assert!(
        has_edge(ReqType::BuildSdist, "stub-sdep==2.0.0", "stub-sdep>=2"),
        "got: {:?}",
        pkg.edges
    );

    // Assert: unplanned build dependencies get a node with a real resolved
    // version and no download URL.
    for key in ["stub-sys==1.0.0", "stub-dep==1.0.0", "stub-sdep==2.0.0"] {
        let node = graph
            .node(key)
            .unwrap_or_else(|| panic!("missing build dependency node {key}"));
        assert!(
            node.download_url.is_empty(),
            "{key} must have no download URL"
        );
        assert!(
            !node.version.is_empty(),
            "{key} must carry a resolved version"
        );
    }
}

/// Whether `node_key` carries an edge of `req_type` to `target_key`.
fn has_edge(graph: &BuildGraph, node_key: &str, req_type: ReqType, target_key: &str) -> bool {
    graph.node(node_key).is_some_and(|node| {
        node.edges
            .iter()
            .any(|edge| edge.req_type == req_type && edge.key == target_key)
    })
}

#[tokio::test]
async fn test_hook_edges_survive_failed_build_and_reuse() {
    // Arrange: stub-install builds first and stub-pkg fails during its build,
    // so the run stops after the first package.
    let root = TempDir::new().unwrap();
    let staging = root.path().join("staging");
    fs::create_dir_all(&staging).unwrap();
    let install_sdist = build_sdist(&staging.join("install"), "stub-install", "1.0.0", &[]);
    let pkg_sdist = build_sdist(&staging.join("pkg"), "stub-pkg", "1.0.0", &[]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut routes = BTreeMap::new();
    routes.insert(
        "/files/stub_install-1.0.0.tar.gz".to_owned(),
        install_sdist.clone(),
    );
    routes.insert("/files/stub_pkg-1.0.0.tar.gz".to_owned(), pkg_sdist.clone());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle(stream, &routes);
        }
    });

    let work = root.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let plan = Plan {
        variant: "cpu".to_owned(),
        mode: PlanMode::PerPackage,
        packages: vec![
            PlanPackage {
                name: "stub-install".to_owned(),
                version: version("1.0.0"),
                sdist_url: format!("http://{address}/files/stub_install-1.0.0.tar.gz"),
                sdist_sha256: sha256_hex(&install_sdist),
                requires: Vec::new(),
                target: None,
            },
            PlanPackage {
                name: "stub-pkg".to_owned(),
                version: version("1.0.0"),
                sdist_url: format!("http://{address}/files/stub_pkg-1.0.0.tar.gz"),
                sdist_sha256: sha256_hex(&pkg_sdist),
                requires: vec!["stub-install==1.0.0".to_owned()],
                target: None,
            },
        ],
        targets: Vec::new(),
    };
    write_plan(&plan, &work.join("plan.lock")).unwrap();
    write_wheel(&work.join("index"), "stub_dep", "stub-dep", "1.0.0");
    write_wheel(&work.join("index"), "stub_sdep", "stub-sdep", "2.0.0");

    let settings = Settings {
        indexes: Vec::new(),
        ..Settings::default()
    };
    prepare(&work, &settings, None, None).await.unwrap();

    let settings_dir = TempDir::new().unwrap();
    fs::write(
        settings_dir.path().join("stub-pkg.yaml"),
        "env:\n  STUB_BACKEND_FAIL: \"boom\"\n",
    )
    .unwrap();

    // Act: the second package fails its build.
    let err = build(&work, &settings, Some(settings_dir.path()), false)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("stub-pkg"),
        "the failure must name stub-pkg, got: {err:#}"
    );

    // Assert: the first package's hook edges were persisted before the failure.
    let graph = read_graph(&work.join("graph.json")).unwrap();
    assert!(
        has_edge(
            &graph,
            "stub-install==1.0.0",
            ReqType::BuildBackend,
            "stub-dep==1.0.0"
        ),
        "the build-backend edge of the completed package must survive the failure"
    );
    assert!(
        has_edge(
            &graph,
            "stub-install==1.0.0",
            ReqType::BuildSdist,
            "stub-sdep==2.0.0"
        ),
        "the build-sdist edge of the completed package must survive the failure"
    );

    // Act: re-run without the failing package, so stub-install's wheel is
    // reused from the flat index instead of being built again.
    build(&work, &settings, None, false).await.unwrap();

    // Assert: the reuse path did not drop the first package's hook edges.
    let graph = read_graph(&work.join("graph.json")).unwrap();
    assert!(
        has_edge(
            &graph,
            "stub-install==1.0.0",
            ReqType::BuildBackend,
            "stub-dep==1.0.0"
        ),
        "the reused package must keep its build-backend edge"
    );
    assert!(
        has_edge(
            &graph,
            "stub-install==1.0.0",
            ReqType::BuildSdist,
            "stub-sdep==2.0.0"
        ),
        "the reused package must keep its build-sdist edge"
    );
    assert!(
        work.join("index/stub_pkg-1.0.0-0-py3-none-any.whl")
            .is_file(),
        "the re-run must build the package that failed before"
    );
}
