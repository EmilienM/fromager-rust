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
//! Determinism: `graph.json` is a keyed map, so its content is independent of
//! completion order. `build-order.json` records completion order, matching
//! fromager. With `max_workers == 1` the ready queue is install-position ordered
//! among the currently ready packages.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::build::{BuildContext, SharedState, build_package};
use crate::graph::{BuildGraph, ReqType};
use crate::plan::{Plan, PlanPackage};
use crate::requirements::canonicalize;

/// Whether `req_type` is a build-time requirement edge.
fn is_build_requirement(req_type: ReqType) -> bool {
    matches!(
        req_type,
        ReqType::BuildSystem | ReqType::BuildBackend | ReqType::BuildSdist
    )
}

/// Map every planned package to the planned packages it needs at build time.
///
/// A build edge whose target is not a planned package is ignored: this stage
/// does not build it, and it is already present in the flat index for the
/// install to find. Multi-version plans are not supported yet (Task 7), so a
/// package is identified by its canonical name.
fn build_dependencies(graph: &BuildGraph, plan: &Plan) -> BTreeMap<String, BTreeSet<String>> {
    let planned: BTreeSet<String> = plan
        .packages
        .iter()
        .map(|package| canonicalize(&package.name))
        .collect();
    let mut dependencies: BTreeMap<String, BTreeSet<String>> = planned
        .iter()
        .map(|name| (name.clone(), BTreeSet::new()))
        .collect();
    for package in &plan.packages {
        let parent = canonicalize(&package.name);
        let parent_key = format!("{parent}=={}", package.version);
        let Some(node) = graph.node(&parent_key) else {
            continue;
        };
        let entry = dependencies.entry(parent).or_default();
        for edge in &node.edges {
            if !is_build_requirement(edge.req_type) {
                continue;
            }
            if let Some(dependency) = graph.node(&edge.key) {
                let name = &dependency.canonicalized_name;
                if planned.contains(name) {
                    entry.insert(name.clone());
                }
            }
        }
    }
    dependencies
}

/// Run the build stage with continuous dispatch.
///
/// `state` holds the graph and the output files; `context` holds the immutable
/// per-run inputs. On the first package failure the scheduler starts nothing
/// new and waits for the running builds to finish, then returns the failure, so
/// a completed build never loses its wheel or graph edges to an abort.
pub(crate) async fn run(
    state: Arc<Mutex<SharedState>>,
    plan: &Plan,
    context: Arc<BuildContext>,
) -> Result<()> {
    let packages: BTreeMap<String, PlanPackage> = plan
        .packages
        .iter()
        .map(|package| (canonicalize(&package.name), package.clone()))
        .collect();
    let total = packages.len();
    if total == 0 {
        return Ok(());
    }

    // Snapshot the topology before workers mutate the graph with their own
    // build edges. Edges discovered while building cannot gate a dispatch that
    // already happened; the build-system edges recorded by prepare are the ones
    // known ahead of time.
    let (order, dependencies) = {
        let graph = state.lock().unwrap_or_else(PoisonError::into_inner);
        (
            graph.graph.build_order()?,
            build_dependencies(&graph.graph, plan),
        )
    };
    let position: BTreeMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();

    let mut remaining: BTreeMap<String, usize> = dependencies
        .iter()
        .map(|(name, deps)| (name.clone(), deps.len()))
        .collect();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, deps) in &dependencies {
        for dependency in deps {
            dependents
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
    let mut tasks: JoinSet<(String, Result<()>)> = JoinSet::new();
    let mut in_flight = 0usize;
    let mut completed = 0usize;
    let mut failure: Option<anyhow::Error> = None;

    loop {
        if completed == total {
            break;
        }
        if failure.is_some() {
            // Hard stop: start nothing new; running packages finish, so their
            // wheels and graph edges are not lost mid-write.
            while tasks.join_next().await.is_some() {}
            break;
        }
        if in_flight == 0 && ready.is_empty() {
            // Nothing is running and nothing is ready, yet packages remain:
            // the build-dependency edges contain a cycle the install-order
            // sort cannot see. Fail instead of waiting forever.
            let stuck: Vec<&str> = remaining
                .iter()
                .filter(|(_, count)| **count > 0)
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
                        completed += 1;
                        for dependent in dependents.get(&name).into_iter().flatten() {
                            if let Some(count) = remaining.get_mut(dependent) {
                                *count -= 1;
                                if *count == 0 {
                                    ready.insert((position_of(dependent), dependent.clone()));
                                }
                            }
                        }
                    }
                    Err(err) => failure = Some(err),
                }
            }
            permit = semaphore.clone().acquire_owned(), if !ready.is_empty() => {
                // A dispatch failure goes through the same drain path as a
                // package failure. Returning with `?` would drop the `JoinSet`
                // and abort in-flight builds mid-write; unreachable today, but
                // the drain is the invariant this branch must preserve.
                let Ok(permit) = permit else {
                    failure = Some(anyhow::anyhow!("the build worker semaphore was closed"));
                    continue;
                };
                let Some((_, name)) = ready.pop_first() else {
                    failure = Some(anyhow::anyhow!("the ready queue is empty"));
                    continue;
                };
                let Some(package) = packages.get(&name) else {
                    failure = Some(anyhow::anyhow!("package {name} is missing from the plan"));
                    continue;
                };
                let package = package.clone();
                let context = Arc::clone(&context);
                let state = Arc::clone(&state);
                in_flight += 1;
                tasks.spawn(async move {
                    let result = build_package(&package, &context, &state)
                        .await
                        .with_context(|| {
                            format!("building {} {}", package.name, package.version)
                        });
                    drop(permit);
                    (name, result)
                });
            }
        }
    }

    if let Some(err) = failure {
        return Err(err);
    }
    ensure_all_built(completed, total)
}

/// Report an internal scheduling inconsistency.
fn ensure_all_built(completed: usize, total: usize) -> Result<()> {
    if completed != total {
        bail!("the scheduler completed {completed} of {total} packages");
    }
    Ok(())
}
