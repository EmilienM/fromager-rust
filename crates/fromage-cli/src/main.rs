//! Command-line interface for fromage-rust.

use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand};
use fromage_core::build::build;
use fromage_core::config::{Settings, load_settings};
use fromage_core::graph::BuildGraph;
use fromage_core::plan::{resolve, verify_uv, write_plan};
use fromage_core::prepare::prepare;
use fromage_core::requirements::{load_constraints, parse_pin};

/// Settings file read when present.
const DEFAULT_SETTINGS_FILE: &str = "settings.yaml";

/// Build Python wheels from source.
#[derive(Debug, Parser)]
#[command(name = "fromage", version, about)]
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
    /// Work directory shared by all stages.
    #[arg(long, default_value = "work")]
    work_dir: PathBuf,
    /// Use only the warmed uv cache and the flat index.
    #[arg(long)]
    offline: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Plan(args) => run_plan(args).await,
        Command::Prepare(args) => run_prepare(args).await,
        Command::Build(args) => run_build(args).await,
    }
}

/// Run the plan stage.
async fn run_plan(args: PlanArgs) -> Result<()> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    if let Some(dir) = &args.settings_dir {
        ensure!(
            dir.is_dir(),
            "settings directory {} does not exist",
            dir.display()
        );
    }
    let constraints = load_constraints(&args.constraints)?;
    let pins = args
        .pins
        .iter()
        .map(|spec| parse_pin(spec))
        .collect::<Result<Vec<_>>>()?;

    verify_uv().await?;
    let plan = resolve(&pins, &constraints, &settings, &args.work_dir).await?;
    write_plan(&plan, &args.work_dir.join("plan.lock"))?;
    let graph = BuildGraph::from_plan(&plan)?;
    graph.write_json(&args.work_dir.join("graph.json"))?;
    for package in &plan.packages {
        println!("{}=={}", package.name, package.version);
    }
    Ok(())
}

/// Run the prepare stage.
async fn run_prepare(args: PrepareArgs) -> Result<()> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    if let Some(dir) = &args.settings_dir {
        ensure!(
            dir.is_dir(),
            "settings directory {} does not exist",
            dir.display()
        );
    }
    prepare(&args.work_dir, &settings).await
}

/// Run the build stage.
async fn run_build(args: BuildArgs) -> Result<()> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    if let Some(dir) = &args.settings_dir {
        ensure!(
            dir.is_dir(),
            "settings directory {} does not exist",
            dir.display()
        );
    }
    build(
        &args.work_dir,
        &settings,
        args.settings_dir.as_deref(),
        args.offline,
    )
    .await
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
