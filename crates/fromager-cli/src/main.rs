//! Command-line interface for fromage-rust.

use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand};
use fromager_core::build::{BuildOptions, build_with_options};
use fromager_core::config::{Settings, load_settings};
use fromager_core::finish::finish;
use fromager_core::graph::{BuildGraph, GRAPH_FILE};
use fromager_core::plan::{Plan, resolve, verify_uv, write_plan};
use fromager_core::prepare::prepare;
use fromager_core::requirements::{Constraints, Pin, load_constraints, parse_pin};

#[cfg(feature = "e2e")]
mod e2e;

/// Settings file read when present.
const DEFAULT_SETTINGS_FILE: &str = "settings.yaml";

/// Build Python wheels from source.
#[derive(Debug, Parser)]
#[command(name = "fromager", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Pipeline stages.
#[derive(Debug, Subcommand)]
enum Command {
    /// Resolve pins into `plan.lock` and `graph.json`.
    Plan(PlanArgs),
    /// Download and unpack sources and create their build environments.
    Prepare(PrepareArgs),
    /// Build every planned package in dependency order.
    Build(BuildArgs),
    /// Collect built wheels, sdists, and the build order into an artifact dir.
    Finish(FinishArgs),
    /// Run plan, prepare, build, and finish in sequence.
    Run(RunArgs),
}

/// Arguments for the plan stage.
#[derive(Debug, Args)]
struct PlanArgs {
    /// Global settings file.
    ///
    /// Defaults to `settings.yaml` when it exists, built-in settings otherwise.
    #[arg(long)]
    settings_file: Option<PathBuf>,
    /// Per-package settings directory (accepted for adapter symmetry; unused in M0).
    #[arg(long)]
    settings_dir: Option<PathBuf>,
    /// Constraint file in pip format; may be repeated.
    #[arg(short = 'c', long = "constraint")]
    constraints: Vec<PathBuf>,
    /// Work directory shared by all stages.
    #[arg(long, default_value = "work")]
    work_dir: PathBuf,
    /// Strict `name==version` pins.
    #[arg(required = true)]
    pins: Vec<String>,
}

/// Arguments for the prepare stage.
#[derive(Debug, Args)]
struct PrepareArgs {
    /// Global settings file.
    ///
    /// Defaults to `settings.yaml` when it exists, built-in settings otherwise.
    #[arg(long)]
    settings_file: Option<PathBuf>,
    /// Per-package settings directory (accepted for adapter symmetry; unused in M0).
    #[arg(long)]
    settings_dir: Option<PathBuf>,
    /// Directory holding per-package patches.
    #[arg(long)]
    patches_dir: Option<PathBuf>,
    /// Work directory shared by all stages.
    #[arg(long, default_value = "work")]
    work_dir: PathBuf,
}

/// Arguments for the build stage.
#[derive(Debug, Args)]
struct BuildArgs {
    /// Global settings file.
    ///
    /// Defaults to `settings.yaml` when it exists, built-in settings otherwise.
    #[arg(long)]
    settings_file: Option<PathBuf>,
    /// Per-package settings directory.
    #[arg(long)]
    settings_dir: Option<PathBuf>,
    /// Directory holding per-package patches (accepted for CLI symmetry;
    /// patches are applied during prepare).
    #[arg(long)]
    patches_dir: Option<PathBuf>,
    /// Work directory shared by all stages.
    #[arg(long, default_value = "work")]
    work_dir: PathBuf,
    /// Use only the warmed uv cache and the flat index.
    #[arg(long)]
    offline: bool,
    /// Maximum number of packages to build concurrently.
    ///
    /// Defaults to the number of available CPUs.
    #[arg(long)]
    max_workers: Option<usize>,
}

/// Arguments for the finish stage.
#[derive(Debug, Args)]
struct FinishArgs {
    /// Work directory shared by all stages.
    #[arg(long, default_value = "work")]
    work_dir: PathBuf,
    /// Directory receiving the collected artifacts.
    #[arg(long, default_value = "artifact")]
    artifact_dir: PathBuf,
}

/// Arguments for the composite run command.
#[derive(Debug, Args)]
struct RunArgs {
    /// Global settings file.
    ///
    /// Defaults to `settings.yaml` when it exists, built-in settings otherwise.
    #[arg(long)]
    settings_file: Option<PathBuf>,
    /// Per-package settings directory.
    #[arg(long)]
    settings_dir: Option<PathBuf>,
    /// Constraint file in pip format; may be repeated.
    #[arg(short = 'c', long = "constraint")]
    constraints: Vec<PathBuf>,
    /// Directory holding per-package patches.
    #[arg(long)]
    patches_dir: Option<PathBuf>,
    /// Work directory shared by all stages.
    #[arg(long, default_value = "work")]
    work_dir: PathBuf,
    /// Directory receiving the collected artifacts.
    #[arg(long, default_value = "artifact")]
    artifact_dir: PathBuf,
    /// Build from the warmed uv cache only.
    #[arg(long)]
    offline: bool,
    /// Maximum number of packages to build concurrently.
    ///
    /// Defaults to the number of available CPUs.
    #[arg(long)]
    max_workers: Option<usize>,
    /// Strict `name==version` pins.
    #[arg(required = true)]
    pins: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Plan(args) => run_plan(args).await,
        Command::Prepare(args) => run_prepare(args).await,
        Command::Build(args) => run_build(args).await,
        Command::Finish(args) => run_finish(args).await,
        Command::Run(args) => run_pipeline(args).await,
    }
}

/// Run the plan stage.
async fn run_plan(args: PlanArgs) -> Result<()> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    ensure_settings_dir(args.settings_dir.as_deref())?;
    let constraints = load_constraints(&args.constraints)?;
    let pins = parse_pins(&args.pins)?;

    let plan = plan_stage(&pins, &constraints, &settings, &args.work_dir).await?;
    for package in &plan.packages {
        println!("{}=={}", package.name, package.version);
    }
    Ok(())
}

/// Run the prepare stage.
async fn run_prepare(args: PrepareArgs) -> Result<()> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    ensure_settings_dir(args.settings_dir.as_deref())?;
    ensure_patches_dir(args.patches_dir.as_deref())?;
    prepare(&args.work_dir, &settings, args.patches_dir.as_deref()).await
}

/// Run the build stage.
async fn run_build(args: BuildArgs) -> Result<()> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    ensure_settings_dir(args.settings_dir.as_deref())?;
    ensure_patches_dir(args.patches_dir.as_deref())?;
    let options = build_options(args.max_workers)?;
    build_with_options(
        &args.work_dir,
        &settings,
        args.settings_dir.as_deref(),
        args.offline,
        &options,
    )
    .await
}

/// Run the finish stage.
async fn run_finish(args: FinishArgs) -> Result<()> {
    finish(&args.work_dir, &args.artifact_dir).await
}

/// Run every stage in sequence, printing a one-line summary per stage.
async fn run_pipeline(args: RunArgs) -> Result<()> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    ensure_settings_dir(args.settings_dir.as_deref())?;
    ensure_patches_dir(args.patches_dir.as_deref())?;
    let constraints = load_constraints(&args.constraints)?;
    let pins = parse_pins(&args.pins)?;

    let plan = plan_stage(&pins, &constraints, &settings, &args.work_dir).await?;
    println!("plan: {} packages", plan.packages.len());

    prepare(&args.work_dir, &settings, args.patches_dir.as_deref()).await?;
    println!("prepare: {} packages", plan.packages.len());

    let options = build_options(args.max_workers)?;
    build_with_options(
        &args.work_dir,
        &settings,
        args.settings_dir.as_deref(),
        args.offline,
        &options,
    )
    .await?;
    println!("build: {} packages", plan.packages.len());

    finish(&args.work_dir, &args.artifact_dir).await?;
    println!("finish: artifacts in {}", args.artifact_dir.display());
    Ok(())
}

/// Resolve, write `plan.lock`, and write `graph.json`.
async fn plan_stage(
    pins: &[Pin],
    constraints: &Constraints,
    settings: &Settings,
    work_dir: &Path,
) -> Result<Plan> {
    verify_uv().await?;
    let plan = resolve(pins, constraints, settings, work_dir).await?;
    write_plan(&plan, &work_dir.join("plan.lock"))?;
    BuildGraph::from_plan_with_pins(&plan, pins)?.write_graph(&work_dir.join(GRAPH_FILE))?;
    Ok(plan)
}

/// Parse strict `name==version` pin specifications.
fn parse_pins(specs: &[String]) -> Result<Vec<Pin>> {
    specs.iter().map(|spec| parse_pin(spec)).collect()
}

/// Reject an explicit settings directory that does not exist.
fn ensure_settings_dir(dir: Option<&Path>) -> Result<()> {
    if let Some(dir) = dir {
        ensure!(
            dir.is_dir(),
            "settings directory {} does not exist",
            dir.display()
        );
    }
    Ok(())
}

/// Reject an explicit patches directory that does not exist.
fn ensure_patches_dir(dir: Option<&Path>) -> Result<()> {
    if let Some(dir) = dir {
        ensure!(
            dir.is_dir(),
            "patches directory {} does not exist",
            dir.display()
        );
    }
    Ok(())
}

/// Load settings from an explicit file, the default file, or the defaults.
fn load_cli_settings(explicit: Option<&Path>) -> Result<Settings> {
    match explicit {
        Some(path) => load_settings(path),
        None if Path::new(DEFAULT_SETTINGS_FILE).exists() => {
            load_settings(Path::new(DEFAULT_SETTINGS_FILE))
        }
        None => Ok(Settings::default()),
    }
}

/// Build options from the `--max-workers` flag, defaulting to the CPU count.
fn build_options(max_workers: Option<usize>) -> Result<BuildOptions> {
    let mut options = BuildOptions::default();
    if let Some(workers) = max_workers {
        ensure!(workers >= 1, "--max-workers must be at least 1");
        options.max_workers = workers;
    }
    Ok(options)
}
