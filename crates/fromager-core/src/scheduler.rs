//! Continuous-dispatch scheduler for the build stage.
//!
//! The scheduler owns the build-readiness map and a bounded worker pool. A
//! package is dispatched the moment every planned package it needs at *build*
//! time is complete. Build-time needs are the edges of type `build-system`,
//! `build-backend`, and `build-sdist`: they are the requirements installed into
//! the package's build environment. `install` and `toplevel` edges describe
//! runtime dependencies and never gate dispatch, matching fromager's
//! `build-parallel` scheduling.
//!
//! Per-package work stays in [`crate::build::build_package`]; this module only
//! decides what runs when. State-file writes happen inside the package task
//! under a shared mutex, so concurrent completions serialize their writes.
//!
//! Failure semantics are role based. When a package fails, the packages that
//! need its wheel at build time cannot be built and hard-stop the run, in both
//! modes. Packages that only consume it at runtime are skipped and recorded in
//! `work-dir/partial-failures.json` when best-effort mode is on; otherwise they
//! hard-stop the run too. A hard stop drains the in-flight builds (their wheels
//! and graph edges are not lost) and starts nothing new.
//!
//! Determinism: `graph.json` is a keyed map, so its content is independent of
//! completion order. `build-order.json` records completion order, matching
//! fromager. With `max_workers == 1` the ready queue is install-position ordered
//! among the currently ready packages.
//!
//! Heavy builds share the pipeline through a single-permit lane. A package
//! whose settings set `build_options.heavy` holds the lane for its whole build,
//! so two heavy builds never overlap, while ordinary builds keep taking worker
//! slots next to it. Dispatch only hands the lane to a heavy package when it is
//! free: a waiting heavy package holds no worker slot, and the ready queue is
//! scanned past it, so a heavy package blocks neither the ordinary lane nor
//! itself. The lane is released when the heavy build's task ends, which is the
//! same moment the scheduler learns it may start the next heavy package.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::build::{
    BuildContext, BuildOutcome, FailureRecord, FailureReport, PARTIAL_FAILURES_FILE, SharedState,
    build_package, write_atomic,
};
use crate::config::load_package_settings;
use crate::graph::{BuildGraph, ReqType, planned_edge_keys};
use crate::plan::{Plan, PlanPackage, TargetSet, graph_key};
use crate::requirements::canonicalize;

/// Phase recorded for outcomes observed by this stage.
const BUILD_PHASE: &str = "build";
/// Classification of a package whose own build failed.
const ERROR_BUILD_FAILED: &str = "build-failed";
/// Classification of a package skipped because a runtime dependency failed.
const ERROR_SKIPPED_RUNTIME: &str = "skipped-runtime-dependent";
/// Classification of an optional target resolution could not satisfy.
const ERROR_SKIPPED_TARGET: &str = "skipped-optional-target";
/// Classification of a package skipped because its optional target failed.
const ERROR_SKIPPED_OPTIONAL: &str = "skipped-optional-target-build";

/// Whether `req_type` is a build-time requirement edge.
fn is_build_requirement(req_type: ReqType) -> bool {
    matches!(
        req_type,
        ReqType::BuildSystem | ReqType::BuildBackend | ReqType::BuildSdist
    )
}

/// Node keys of the planned packages configured as heavy builds.
///
/// The flag lives in each distribution's settings file and defaults to off, so
/// every planned version of a heavy distribution is heavy. Keys are read before
/// dispatch because the scheduler must know whether a package needs the heavy
/// lane before it takes a worker slot for it.
fn heavy_packages(plan: &Plan, settings_dir: Option<&Path>) -> Result<BTreeSet<String>> {
    let Some(dir) = settings_dir else {
        return Ok(BTreeSet::new());
    };
    let mut heavy = BTreeSet::new();
    for package in &plan.packages {
        let canonical = canonicalize(&package.name);
        let options = load_package_settings(dir, &canonical)?.build_options;
        // The legacy `exclusive_build` switch maps onto the heavy lane: full
        // exclusivity (no ordinary build alongside) is approximated by at most
        // one such build at a time. `load_package_settings` warns once.
        if options.heavy || options.exclusive_build {
            heavy.insert(graph_key(package));
        }
    }
    Ok(heavy)
}

/// Whether the scheduler may start `name` now.
///
/// A heavy package needs the free heavy lane; an ordinary package never does.
/// Skipping a waiting heavy package instead of blocking on it keeps ordinary
/// dispatch independent of the heavy lane. A target-specific package also waits
/// for `min_rank`: the declared order serializes targets so the primary target
/// builds fully before the next one, letting the later target reuse a wheel the
/// primary already built.
fn dispatchable(
    name: &str,
    heavy: &BTreeSet<String>,
    heavy_free: bool,
    specific: &BTreeSet<String>,
    ranks: &BTreeMap<String, usize>,
    min_rank: usize,
) -> bool {
    (heavy_free || !heavy.contains(name))
        && (!specific.contains(name) || ranks.get(name).copied().unwrap_or(0) == min_rank)
}

/// The next ready package the scheduler may start now, in install order.
fn next_dispatchable<'a>(
    ready: &'a BTreeSet<(usize, String)>,
    heavy: &BTreeSet<String>,
    heavy_free: bool,
    specific: &BTreeSet<String>,
    ranks: &BTreeMap<String, usize>,
    min_rank: usize,
) -> Option<&'a str> {
    ready
        .iter()
        .map(|(_, name)| name.as_str())
        .find(|name| dispatchable(name, heavy, heavy_free, specific, ranks, min_rank))
}

/// Remove and return the next dispatchable ready package, with whether it is
/// heavy.
fn take_dispatchable(
    ready: &mut BTreeSet<(usize, String)>,
    heavy: &BTreeSet<String>,
    heavy_free: bool,
    specific: &BTreeSet<String>,
    ranks: &BTreeMap<String, usize>,
    min_rank: usize,
) -> Option<(String, bool)> {
    let key = ready
        .iter()
        .find(|(_, name)| dispatchable(name, heavy, heavy_free, specific, ranks, min_rank))
        .cloned()?;
    ready.remove(&key);
    let is_heavy = heavy.contains(&key.1);
    Some((key.1, is_heavy))
}

/// The smallest target rank that still has an unsettled target-specific
/// package.
///
/// Every target-specific package of a lower rank has settled once this value
/// advances, so the primary target's packages finish before the next target's
/// start. `usize::MAX` means no target-specific package remains.
fn min_open_rank(unsettled_by_rank: &[usize]) -> usize {
    unsettled_by_rank
        .iter()
        .position(|count| *count > 0)
        .unwrap_or(usize::MAX)
}

/// Decrement the unsettled count of `name`'s target rank when it is
/// target-specific.
fn settle_rank(
    name: &str,
    specific: &BTreeSet<String>,
    ranks: &BTreeMap<String, usize>,
    unsettled_by_rank: &mut [usize],
) {
    if specific.contains(name)
        && let Some(&rank) = ranks.get(name)
        && rank < unsettled_by_rank.len()
    {
        unsettled_by_rank[rank] = unsettled_by_rank[rank].saturating_sub(1);
    }
}

/// The dispatch rank of every package, raised to cover its build dependencies.
///
/// A target-specific package starts in its target's phase and a shared package
/// in the primary phase. When a package needs a later-phase package at build
/// time, it moves to that phase too, so the primary-first barrier can never
/// leave a package waiting on a phase that is itself waiting on it.
///
/// A rank can rise at most once per declared target, so `packages * targets`
/// passes cover the longest dependency chain whatever order the map is walked
/// in. Exhausting that budget without reaching a fixed point is a contradiction
/// and fails instead of silently under-raising a rank.
fn dispatch_ranks(
    plan: &Plan,
    targets: &TargetSet,
    topology: &Topology,
) -> Result<BTreeMap<String, usize>> {
    let mut ranks: BTreeMap<String, usize> = plan
        .packages
        .iter()
        .map(|package| (graph_key(package), targets.rank(package)))
        .collect();
    let max_passes = plan
        .packages
        .len()
        .saturating_mul(targets.targets().count())
        .max(1);
    for _ in 0..max_passes {
        let mut changed = false;
        for (parent, dependencies) in &topology.build_dependencies {
            let required = dependencies
                .iter()
                .filter_map(|dependency| ranks.get(dependency))
                .max()
                .copied()
                .unwrap_or(0);
            let parent_rank = ranks.get(parent).copied().unwrap_or(0);
            if required > parent_rank {
                ranks.insert(parent.clone(), required);
                changed = true;
            }
        }
        if !changed {
            return Ok(ranks);
        }
    }
    bail!(
        "could not settle the target dispatch ranks after {max_passes} passes; a build dependency raises a rank more often than the declared target count allows"
    )
}

/// The failure report rows for the optional targets resolution skipped.
///
/// A skipped optional target contributes no packages, so the build would
/// otherwise look complete. Each skip is printed and recorded, and its
/// presence makes the run finish as a best-effort result (exit 3).
fn skipped_target_records(context: &BuildContext) -> BTreeMap<String, FailureRecord> {
    let mut records = BTreeMap::new();
    for (declared, reason) in context.targets.skipped_targets() {
        let name = declared.tag.to_string();
        eprintln!("skipping optional target {name}: {reason}");
        records.insert(
            name.clone(),
            FailureRecord {
                name: name.clone(),
                version: None,
                phase: BUILD_PHASE.to_owned(),
                error_type: ERROR_SKIPPED_TARGET.to_owned(),
                message: format!("optional target {name} was skipped: {reason}"),
            },
        );
    }
    records
}

/// The planned-package graph as the scheduler needs it.
struct Topology {
    /// Planned packages each planned package needs at build time.
    build_dependencies: BTreeMap<String, BTreeSet<String>>,
    /// For every planned dependency, the planned packages that require it and
    /// whether at least one of those requirements is a build-time edge.
    ///
    /// A pair with both an install and a build edge is recorded as a build
    /// edge, so a package that builds against another one is never treated as
    /// a runtime-only consumer.
    dependents: BTreeMap<String, BTreeMap<String, bool>>,
}

/// Snapshot the graph topology used for dispatch and failure classification.
///
/// A build edge whose target is not a planned package is ignored: this stage
/// does not build it, and it is already present in the flat index for the
/// install to find. Packages are identified by their full graph key
/// (`name==version[@target]`), so two versions of one distribution and two
/// target variants of one version stay separate. Packages in `inactive` (the
/// ones belonging to a skipped optional target) are excluded, so no edge ever
/// waits on a build this run deliberately does not do.
fn build_topology(graph: &BuildGraph, plan: &Plan, inactive: &BTreeSet<String>) -> Topology {
    let planned: BTreeSet<String> = plan
        .packages
        .iter()
        .map(graph_key)
        .filter(|key| !inactive.contains(key))
        .collect();
    let mut build_dependencies: BTreeMap<String, BTreeSet<String>> = planned
        .iter()
        .map(|key| (key.clone(), BTreeSet::new()))
        .collect();
    let mut dependents: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    for package in &plan.packages {
        let parent_key = graph_key(package);
        if inactive.contains(&parent_key) {
            continue;
        }
        let Some(node) = graph.node(&parent_key) else {
            continue;
        };
        let parent_target = package.target.map(|target| target.to_string());
        for edge in &node.edges {
            // The graph records its target-aware child key; expand a shared
            // key onto the planned variants so an edge recorded without the
            // target suffix still orders the build instead of being dropped.
            let targets: Vec<String> =
                planned_edge_keys(&planned, &edge.key, parent_target.as_deref())
                    .into_iter()
                    .filter(|key| !inactive.contains(key))
                    .collect();
            let build = is_build_requirement(edge.req_type);
            // Top-level edges live on the synthetic root, so a package node's
            // remaining non-build edges are install edges.
            if !build && edge.req_type != ReqType::Install {
                continue;
            }
            for target in targets {
                if build {
                    build_dependencies
                        .entry(parent_key.clone())
                        .or_default()
                        .insert(target.clone());
                }
                let existing = dependents
                    .entry(target)
                    .or_default()
                    .entry(parent_key.clone())
                    .or_insert(false);
                *existing |= build;
            }
        }
    }
    Topology {
        build_dependencies,
        dependents,
    }
}

/// How a package is affected by a failure elsewhere in the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureRole {
    /// Needs the wheel of a failed or skipped package at build time, so it
    /// cannot build: hard stop in every mode.
    BuildDependent,
    /// Consumes a failed or skipped package at runtime only: skipped and
    /// recorded in best-effort mode, hard-stop otherwise.
    RuntimeDependent,
}

/// Classify every planned package affected by `failures`.
///
/// Returns each affected package with its role and the affected dependency that
/// caused it. A package reachable through a build-time edge is a
/// build-dependent; build-dependent wins over runtime-dependent when both apply.
/// The walk is transitive: a runtime dependent of a skipped package is skipped
/// too, and a build dependent of any affected package is a hard stop.
fn affected_packages(
    failures: &BTreeSet<String>,
    dependents: &BTreeMap<String, BTreeMap<String, bool>>,
) -> BTreeMap<String, (FailureRole, String)> {
    let mut roles: BTreeMap<String, (FailureRole, String)> = BTreeMap::new();
    let mut queue: VecDeque<String> = failures.iter().cloned().collect();
    while let Some(node) = queue.pop_front() {
        let Some(parents) = dependents.get(&node) else {
            continue;
        };
        for (parent, &build) in parents {
            if failures.contains(parent) {
                continue;
            }
            let role = if build {
                FailureRole::BuildDependent
            } else {
                FailureRole::RuntimeDependent
            };
            let upgrade = match roles.get(parent).map(|(role, _)| *role) {
                None => true,
                Some(FailureRole::RuntimeDependent) => role == FailureRole::BuildDependent,
                Some(FailureRole::BuildDependent) => false,
            };
            if upgrade {
                roles.insert(parent.clone(), (role, node.clone()));
                queue.push_back(parent.clone());
            }
        }
    }
    roles
}

/// Build the failure row for a package whose own build failed.
fn build_failure_record(package: &PlanPackage, error: &anyhow::Error) -> FailureRecord {
    failure_record(package, ERROR_BUILD_FAILED, format!("{error:#}"))
}

/// Build the failure row for a package skipped because a runtime dependency
/// could not be built.
fn skipped_record(package: &PlanPackage, cause: &str) -> FailureRecord {
    failure_record(
        package,
        ERROR_SKIPPED_RUNTIME,
        format!("skipped because runtime dependency {cause} could not be built"),
    )
}

/// Build the failure row for a package skipped because its optional target
/// could not build it or one of its dependencies.
fn optional_skip_record(package: &PlanPackage, cause: &str) -> FailureRecord {
    failure_record(
        package,
        ERROR_SKIPPED_OPTIONAL,
        format!("skipped because optional target build failed: {cause}"),
    )
}

/// Build a failure row in fromager's shape from a planned package.
///
/// The row is named by the package's full graph key, so a target-variant
/// failure never overwrites another variant's row.
fn failure_record(package: &PlanPackage, error_type: &str, message: String) -> FailureRecord {
    FailureRecord {
        name: graph_key(package),
        version: Some(package.version.to_string()),
        phase: BUILD_PHASE.to_owned(),
        error_type: error_type.to_owned(),
        message,
    }
}

/// Write `work-dir/partial-failures.json`, or remove it when nothing failed.
///
/// The rows are keyed by name, so the map's iteration order already matches
/// fromager's name-sorted report.
fn write_failure_report(work_dir: &Path, failures: &BTreeMap<String, FailureRecord>) -> Result<()> {
    let path = work_dir.join(PARTIAL_FAILURES_FILE);
    if failures.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("removing {}", path.display())),
        };
    }
    let report = FailureReport {
        failures: failures.values().cloned().collect(),
    };
    let mut contents =
        serde_json::to_string_pretty(&report).context("serializing the failure report")?;
    contents.push('\n');
    write_atomic(&path, contents.as_bytes())
}

/// Run the build stage with continuous dispatch.
///
/// `state` holds the graph and the output files; `context` holds the immutable
/// per-run inputs. A package failure hard-stops the run, except in best-effort
/// mode when every affected package is a runtime-only dependent: those are
/// skipped and recorded, unrelated packages keep building, and the run returns
/// [`BuildOutcome::PartialFailures`]. A hard stop starts nothing new and waits
/// for the running builds to finish, then returns the failure, so a completed
/// build never loses its wheel or graph edges to an abort.
pub(crate) async fn run(
    state: Arc<Mutex<SharedState>>,
    plan: &Plan,
    context: Arc<BuildContext>,
) -> Result<BuildOutcome> {
    // A package whose target resolution skipped is never dispatched; normally
    // resolution already emitted no packages for it.
    let inactive: BTreeSet<String> = plan
        .packages
        .iter()
        .filter(|package| {
            context
                .targets
                .is_skipped(context.targets.target_for(package))
        })
        .map(graph_key)
        .collect();
    let packages: BTreeMap<String, PlanPackage> = plan
        .packages
        .iter()
        .filter(|package| !inactive.contains(&graph_key(package)))
        .map(|package| (graph_key(package), package.clone()))
        .collect();
    let total = packages.len();
    // A report left by an earlier run must never describe this one.
    write_failure_report(&context.work_dir, &BTreeMap::new())?;
    // Optional targets resolution could not satisfy contribute no packages but
    // still make the run a best-effort result (exit 3).
    let mut failures: BTreeMap<String, FailureRecord> = skipped_target_records(&context);
    if total == 0 {
        let outcome = if failures.is_empty() {
            BuildOutcome::Complete
        } else {
            BuildOutcome::PartialFailures(failures.values().cloned().collect())
        };
        write_failure_report(&context.work_dir, &failures)?;
        return Ok(outcome);
    }

    // Snapshot the topology before workers mutate the graph with their own
    // build edges. Edges discovered while building cannot gate a dispatch that
    // already happened; the build-system edges recorded by prepare are the ones
    // known ahead of time.
    let (order, topology) = {
        let graph = state.lock().unwrap_or_else(PoisonError::into_inner);
        (
            graph.graph.build_order_keys()?,
            build_topology(&graph.graph, plan, &inactive),
        )
    };
    let position: BTreeMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();

    let mut remaining: BTreeMap<String, usize> = topology
        .build_dependencies
        .iter()
        .map(|(name, deps)| (name.clone(), deps.len()))
        .collect();
    let mut build_dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, deps) in &topology.build_dependencies {
        for dependency in deps {
            build_dependents
                .entry(dependency.clone())
                .or_default()
                .push(name.clone());
        }
    }
    let position_of = |name: &str| position.get(name).copied().unwrap_or(usize::MAX);
    let mut ready: BTreeSet<(usize, String)> = remaining
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(name, _)| (position_of(name), name.clone()))
        .collect();

    // No more workers than packages, which also keeps an absurd
    // `--max-workers` from building a needlessly large semaphore.
    let workers = context.options.max_workers.min(total).max(1);
    let semaphore = Arc::new(Semaphore::new(workers));
    // The heavy lane: a single permit that a heavy build holds for its whole
    // build. Ordinary builds never touch it, and dispatch only grants it while
    // it is free, so a waiting heavy build holds no worker slot.
    let heavy_semaphore = Arc::new(Semaphore::new(1));
    let heavy = heavy_packages(plan, context.settings_dir.as_deref())?;
    // Primary-first dispatch: target-specific packages are serialized by their
    // declaration rank, so the primary target builds fully before the next
    // target starts and the next target can reuse a primary wheel.
    let specific: BTreeSet<String> = packages
        .iter()
        .filter(|(_, package)| package.target.is_some())
        .map(|(key, _)| key.clone())
        .collect();
    let ranks = dispatch_ranks(plan, &context.targets, &topology)?;
    let mut unsettled_by_rank = vec![0usize; context.targets.targets().count()];
    for key in &specific {
        if let Some(&rank) = ranks.get(key)
            && rank < unsettled_by_rank.len()
        {
            unsettled_by_rank[rank] += 1;
        }
    }
    let mut tasks: JoinSet<(String, Result<()>)> = JoinSet::new();
    let mut in_flight = 0usize;
    let mut settled = 0usize;
    let mut started: BTreeSet<String> = BTreeSet::new();
    let mut skipped: BTreeSet<String> = BTreeSet::new();
    let mut failed: BTreeSet<String> = BTreeSet::new();
    let mut failure: Option<anyhow::Error> = None;

    loop {
        if settled == total {
            break;
        }
        if failure.is_some() {
            // Hard stop: start nothing new; running packages finish, so their
            // wheels and graph edges are not lost mid-write.
            while tasks.join_next().await.is_some() {}
            break;
        }
        let min_rank = min_open_rank(&unsettled_by_rank);
        let heavy_free = heavy_semaphore.available_permits() > 0;
        if in_flight == 0
            && next_dispatchable(&ready, &heavy, heavy_free, &specific, &ranks, min_rank).is_none()
        {
            // Nothing is running and nothing can start, yet packages remain:
            // the build-dependency edges contain a cycle the install-order
            // sort cannot see, or the target barrier cannot be satisfied. Fail
            // instead of waiting forever. Already skipped packages are settled,
            // so they are not part of the backlog.
            let stuck: Vec<&str> = remaining
                .iter()
                .filter(|(name, count)| **count > 0 && !skipped.contains(*name))
                .map(|(name, _)| name.as_str())
                .collect();
            bail!(
                "cannot schedule {} of {} packages: build dependency cycle among {}",
                stuck.len(),
                total,
                stuck.join(", ")
            );
        }
        tokio::select! {
            biased;
            joined = tasks.join_next(), if in_flight > 0 => {
                let joined = match joined {
                    Some(joined) => joined,
                    None => { in_flight = 0; continue; }
                };
                in_flight -= 1;
                let (name, result) = match joined {
                    Ok(joined) => joined,
                    Err(err) => {
                        failure = Some(anyhow::Error::new(err).context("a build task panicked"));
                        continue;
                    }
                };
                match result {
                    Ok(()) => {
                        settled += 1;
                        settle_rank(&name, &specific, &ranks, &mut unsettled_by_rank);
                        for dependent in build_dependents.get(&name).into_iter().flatten() {
                            if let Some(count) = remaining.get_mut(dependent) {
                                *count -= 1;
                                if *count == 0 && !skipped.contains(dependent) {
                                    ready.insert((position_of(dependent), dependent.clone()));
                                }
                            }
                        }
                    }
                    Err(err) => {
                        settled += 1;
                        settle_rank(&name, &specific, &ranks, &mut unsettled_by_rank);
                        failed.insert(name.clone());
                        let optional = packages
                            .get(&name)
                            .is_some_and(|package| context.targets.is_optional_package(package));
                        if optional {
                            // The distribution could not build for an optional
                            // target: skip it and its same-target dependents
                            // instead of hard-failing. A cross-target build
                            // dependent still cannot build, so it hard-stops.
                            if let Some(package) = packages.get(&name) {
                                let record = optional_skip_record(package, &format!("{err:#}"));
                                failures.insert(record.name.clone(), record);
                            }
                            let failed_target = packages
                                .get(&name)
                                .map(|package| context.targets.target_for(package));
                            let roles = affected_packages(&failed, &topology.dependents);
                            let mut hard_failure: Option<anyhow::Error> = None;
                            for (skip_name, (role, cause)) in roles {
                                if started.contains(&skip_name) || skipped.contains(&skip_name) {
                                    continue;
                                }
                                let Some(package) = packages.get(&skip_name) else {
                                    continue;
                                };
                                let same_target =
                                    Some(context.targets.target_for(package)) == failed_target;
                                if same_target {
                                    let record = optional_skip_record(package, &cause);
                                    failures.insert(record.name.clone(), record);
                                    ready.remove(&(position_of(&skip_name), skip_name.clone()));
                                    skipped.insert(skip_name.clone());
                                    settled += 1;
                                    settle_rank(
                                        &skip_name,
                                        &specific,
                                        &ranks,
                                        &mut unsettled_by_rank,
                                    );
                                } else if role == FailureRole::BuildDependent {
                                    hard_failure = Some(anyhow::anyhow!(
                                        "{skip_name} cannot build because build dependency {name} was skipped for optional target {}",
                                        failed_target.map(|target| target.to_string()).unwrap_or_default()
                                    ));
                                }
                            }
                            if let Some(err) = hard_failure {
                                failure = Some(err);
                            }
                        } else {
                            if let Some(package) = packages.get(&name) {
                                let record = build_failure_record(package, &err);
                                failures.insert(record.name.clone(), record);
                            }
                            if context.options.best_effort {
                                let roles = affected_packages(&failed, &topology.dependents);
                                let build_dependent = roles
                                    .values()
                                    .any(|(role, _)| *role == FailureRole::BuildDependent);
                                if build_dependent {
                                    // A build dependent cannot build without the
                                    // failed wheel: role rule wins over best-effort.
                                    failure = Some(err);
                                } else {
                                    for (skip_name, (role, cause)) in roles {
                                        if role != FailureRole::RuntimeDependent
                                            || started.contains(&skip_name)
                                            || skipped.contains(&skip_name)
                                        {
                                            // Already running builds finish; only
                                            // not-yet-started consumers are skipped.
                                            continue;
                                        }
                                        let Some(package) = packages.get(&skip_name) else {
                                            continue;
                                        };
                                        let record = skipped_record(package, &cause);
                                        failures.insert(record.name.clone(), record);
                                        ready.remove(&(position_of(&skip_name), skip_name.clone()));
                                        skipped.insert(skip_name.clone());
                                        settled += 1;
                                        settle_rank(
                                            &skip_name,
                                            &specific,
                                            &ranks,
                                            &mut unsettled_by_rank,
                                        );
                                    }
                                }
                            } else {
                                failure = Some(err);
                            }
                        }
                    }
                }
            }
            permit = semaphore.clone().acquire_owned(), if next_dispatchable(&ready, &heavy, heavy_free, &specific, &ranks, min_rank).is_some() => {
                // A dispatch failure goes through the same drain path as a
                // package failure. Returning with `?` would drop the `JoinSet`
                // and abort in-flight builds mid-write; unreachable today, but
                // the drain is the invariant this branch must preserve.
                let Ok(permit) = permit else {
                    failure = Some(anyhow::anyhow!("the build worker semaphore was closed"));
                    continue;
                };
                let heavy_free = heavy_semaphore.available_permits() > 0;
                let Some((name, is_heavy)) = take_dispatchable(&mut ready, &heavy, heavy_free, &specific, &ranks, min_rank) else {
                    failure = Some(anyhow::anyhow!("the ready queue is empty"));
                    continue;
                };
                // Skipped packages are removed from the ready queue when they
                // are recorded; this guard keeps a late insertion harmless.
                if skipped.contains(&name) {
                    continue;
                }
                let Some(package) = packages.get(&name) else {
                    failure = Some(anyhow::anyhow!("package {name} is missing from the plan"));
                    continue;
                };
                // A heavy package takes the lane for its whole build. The guard
                // above only admits it while the lane is free, and only this
                // loop takes the lane, so the acquire cannot fail.
                let heavy_permit = if is_heavy {
                    match Arc::clone(&heavy_semaphore).try_acquire_owned() {
                        Ok(lane) => Some(lane),
                        Err(_) => {
                            failure = Some(anyhow::anyhow!(
                                "the heavy build lane was busy for {name} after dispatch admitted it"
                            ));
                            continue;
                        }
                    }
                } else {
                    None
                };
                let package = package.clone();
                let context = Arc::clone(&context);
                let state = Arc::clone(&state);
                started.insert(name.clone());
                in_flight += 1;
                tasks.spawn(async move {
                    let result = build_package(&package, &context, &state)
                        .await
                        .with_context(|| {
                            format!("building {} {}", package.name, package.version)
                        });
                    drop(heavy_permit);
                    drop(permit);
                    (name, result)
                });
            }
        }
    }

    let outcome = if failures.is_empty() {
        BuildOutcome::Complete
    } else {
        BuildOutcome::PartialFailures(failures.values().cloned().collect())
    };
    let report = write_failure_report(&context.work_dir, &failures);
    if let Some(err) = failure {
        if let Err(report_err) = report {
            return Err(err.context(format!(
                "writing {PARTIAL_FAILURES_FILE} also failed: {report_err:#}"
            )));
        }
        return Err(err);
    }
    report?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::PlanMode;
    use pep440_rs::Version;

    fn one_package_plan(name: &str) -> Plan {
        Plan {
            variant: "cpu".to_owned(),
            mode: PlanMode::PerPackage,
            packages: vec![PlanPackage {
                name: name.to_owned(),
                version: "1.0.0".parse::<Version>().unwrap(),
                sdist_url: format!("https://files.test/{name}-1.0.0.tar.gz"),
                sdist_sha256: "0".repeat(64),
                requires: Vec::new(),
                target: None,
            }],
            targets: Vec::new(),
        }
    }

    #[test]
    fn test_exclusive_build_maps_to_the_heavy_lane() {
        // Arrange: a legacy `exclusive_build` package and a plain one.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("exclusive.yaml"),
            "build_options:\n  exclusive_build: true\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("plain.yaml"),
            "build_options:\n  heavy: false\n",
        )
        .unwrap();

        // Act
        let exclusive = heavy_packages(&one_package_plan("exclusive"), Some(dir.path())).unwrap();
        let plain = heavy_packages(&one_package_plan("plain"), Some(dir.path())).unwrap();

        // Assert: the approximation puts only the legacy package on the lane.
        assert!(exclusive.contains("exclusive==1.0.0"));
        assert!(plain.is_empty());
    }
}
