//! Command-line interface for fromage-rust.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use fromager_core::build::{BuildOptions, BuildOutcome, PARTIAL_FAILURES_FILE, build_with_options};
use fromager_core::config::{Settings, load_settings};
use fromager_core::finish::finish;
use fromager_core::graph::{BuildGraph, GRAPH_FILE};
use fromager_core::index::{IndexClient, UploadTime, VersionRow, rows_to_json, version_rows};
use fromager_core::plan::{Plan, resolve, verify_uv, write_plan};
use fromager_core::prepare::prepare;
use fromager_core::requirements::{Constraints, Pin, canonicalize, load_constraints, parse_pin};

#[cfg(feature = "e2e")]
mod e2e;

/// Settings file read when present.
const DEFAULT_SETTINGS_FILE: &str = "settings.yaml";
/// Exit code of a best-effort run that completed with recorded failures.
///
/// 0 is success, 1 a hard failure, and 2 a clap usage error.
const EXIT_PARTIAL_FAILURES: u8 = 3;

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
    /// Inspect package versions and other package metadata.
    Package(PackageArgs),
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
    ///
    /// May include several versions of one distribution; each pin is resolved
    /// separately and the closures are merged into one plan and graph.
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
    /// Skip runtime-only dependents of a failed package instead of stopping.
    ///
    /// The failures are recorded in `work-dir/partial-failures.json` and the
    /// command exits 3. A build-time dependency failure still hard-stops.
    #[arg(long)]
    best_effort: bool,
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
    /// Skip runtime-only dependents of a failed package instead of stopping.
    ///
    /// The failures are recorded in `work-dir/partial-failures.json` and the
    /// command exits 3. A build-time dependency failure still hard-stops.
    #[arg(long)]
    best_effort: bool,
    /// Strict `name==version` pins.
    ///
    /// May include several versions of one distribution; each pin is resolved
    /// separately and the closures are merged into one plan and graph.
    #[arg(required = true)]
    pins: Vec<String>,
}

/// Commands for inspecting packages.
#[derive(Debug, Args)]
struct PackageArgs {
    #[command(subcommand)]
    command: PackageCommand,
}

/// Package inspection commands.
#[derive(Debug, Subcommand)]
enum PackageCommand {
    /// List every version of a package published on the configured indexes.
    ListVersions(ListVersionsArgs),
}

/// Arguments for `package list-versions`.
#[derive(Debug, Args)]
struct ListVersionsArgs {
    /// Warn and exit 0 instead of failing when no versions are found.
    #[arg(long)]
    ignore_no_versions: bool,
    /// Output format.
    ///
    /// Only `json` is implemented: an array of rows with `package`, `version`,
    /// `upload_time`, `age_days`, and `cooldown` string fields.
    #[arg(long, value_enum, default_value = "json")]
    format: OutputFormat,
    /// Distribution name to look up.
    name: String,
}

/// Formats accepted by `package list-versions`.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    /// Indented JSON array with one row per version.
    Json,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let outcome = match cli.command {
        Command::Plan(args) => run_plan(args).await,
        Command::Prepare(args) => run_prepare(args).await,
        Command::Build(args) => run_build(args).await,
        Command::Finish(args) => run_finish(args).await,
        Command::Run(args) => run_pipeline(args).await,
        Command::Package(args) => run_package(args).await,
    };
    match &outcome {
        Ok(BuildOutcome::PartialFailures(failures)) => eprintln!(
            "build completed with {} recorded failure(s); see {}",
            failures.len(),
            PARTIAL_FAILURES_FILE
        ),
        Err(err) => eprintln!("error: {err:#}"),
        Ok(BuildOutcome::Complete) => {}
    }
    ExitCode::from(exit_code(&outcome))
}

/// Map a build outcome to the process exit code.
///
/// 0 is a complete run, 1 a hard failure, and 3 a best-effort run that
/// completed with recorded failures. Clap reports usage errors with 2 before
/// reaching this mapping.
fn exit_code(outcome: &Result<BuildOutcome>) -> u8 {
    match outcome {
        Ok(BuildOutcome::Complete) => 0,
        Ok(BuildOutcome::PartialFailures(_)) => EXIT_PARTIAL_FAILURES,
        Err(_) => 1,
    }
}

/// Run the plan stage.
async fn run_plan(args: PlanArgs) -> Result<BuildOutcome> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    ensure_settings_dir(args.settings_dir.as_deref())?;
    let constraints = load_constraints(&args.constraints)?;
    let pins = parse_pins(&args.pins)?;

    let plan = plan_stage(&pins, &constraints, &settings, &args.work_dir).await?;
    for package in &plan.packages {
        println!("{}=={}", package.name, package.version);
    }
    Ok(BuildOutcome::Complete)
}

/// Run the prepare stage.
async fn run_prepare(args: PrepareArgs) -> Result<BuildOutcome> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    ensure_settings_dir(args.settings_dir.as_deref())?;
    ensure_patches_dir(args.patches_dir.as_deref())?;
    prepare(&args.work_dir, &settings, args.patches_dir.as_deref()).await?;
    Ok(BuildOutcome::Complete)
}

/// Run the build stage.
async fn run_build(args: BuildArgs) -> Result<BuildOutcome> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    ensure_settings_dir(args.settings_dir.as_deref())?;
    ensure_patches_dir(args.patches_dir.as_deref())?;
    let options = build_options(args.max_workers, args.best_effort)?;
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
async fn run_finish(args: FinishArgs) -> Result<BuildOutcome> {
    finish(&args.work_dir, &args.artifact_dir).await?;
    Ok(BuildOutcome::Complete)
}

/// Run a package inspection command.
async fn run_package(args: PackageArgs) -> Result<BuildOutcome> {
    match args.command {
        PackageCommand::ListVersions(args) => run_list_versions(args).await,
    }
}

/// List the versions of one distribution published on the configured indexes.
///
/// The NAME is canonicalized before the index lookup. An index response with
/// no candidate files is an error unless `--ignore-no-versions` is set, in
/// which case a warning is printed to stderr, `[]` to stdout, and the command
/// succeeds. M2 has no cooldown policy, so every `cooldown` value is empty.
async fn run_list_versions(args: ListVersionsArgs) -> Result<BuildOutcome> {
    let name = canonicalize(&args.name);
    let settings = load_cli_settings(None)?;
    let client = IndexClient::new(settings.indexes);
    let files = client.list_files(&name).await?;

    if files.is_empty() {
        if !args.ignore_no_versions {
            bail!("no versions found for {name}");
        }
        eprintln!("warning: no versions found for {name}");
        print_rows(&[])?;
        return Ok(BuildOutcome::Complete);
    }

    let rows = version_rows(&name, &files, UploadTime::now());
    match args.format {
        OutputFormat::Json => print_rows(&rows)?,
    }
    Ok(BuildOutcome::Complete)
}

/// Print version rows as the selected format, followed by a newline.
fn print_rows(rows: &[VersionRow]) -> Result<()> {
    println!("{}", rows_to_json(rows)?);
    Ok(())
}

/// Run every stage in sequence, printing a one-line summary per stage.
///
/// A best-effort build that recorded failures cannot be collected: `finish`
/// requires a wheel for every planned package. The build outcome is returned
/// unchanged so the composite propagates exit code 3.
async fn run_pipeline(args: RunArgs) -> Result<BuildOutcome> {
    let settings = load_cli_settings(args.settings_file.as_deref())?;
    ensure_settings_dir(args.settings_dir.as_deref())?;
    ensure_patches_dir(args.patches_dir.as_deref())?;
    let constraints = load_constraints(&args.constraints)?;
    let pins = parse_pins(&args.pins)?;

    let plan = plan_stage(&pins, &constraints, &settings, &args.work_dir).await?;
    println!("plan: {} packages", plan.packages.len());

    prepare(&args.work_dir, &settings, args.patches_dir.as_deref()).await?;
    println!("prepare: {} packages", plan.packages.len());

    let options = build_options(args.max_workers, args.best_effort)?;
    let outcome = build_with_options(
        &args.work_dir,
        &settings,
        args.settings_dir.as_deref(),
        args.offline,
        &options,
    )
    .await?;
    match &outcome {
        BuildOutcome::Complete => {
            println!("build: {} packages", plan.packages.len());
            finish(&args.work_dir, &args.artifact_dir).await?;
            println!("finish: artifacts in {}", args.artifact_dir.display());
        }
        BuildOutcome::PartialFailures(failures) => {
            println!(
                "build: {} packages, {} failure(s) recorded",
                plan.packages.len(),
                failures.len()
            );
            println!("finish: skipped because the build recorded failures");
        }
    }
    Ok(outcome)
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

/// Build options from the `--max-workers` and `--best-effort` flags.
///
/// `--max-workers` defaults to the CPU count.
fn build_options(max_workers: Option<usize>, best_effort: bool) -> Result<BuildOptions> {
    let mut options = BuildOptions::default();
    if let Some(workers) = max_workers {
        ensure!(workers >= 1, "--max-workers must be at least 1");
        options.max_workers = workers;
    }
    options.best_effort = best_effort;
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exit_code_mapping() {
        assert_eq!(exit_code(&Ok(BuildOutcome::Complete)), 0);
        assert_eq!(
            exit_code(&Ok(BuildOutcome::PartialFailures(Vec::new()))),
            EXIT_PARTIAL_FAILURES
        );
        assert_eq!(exit_code(&Err(anyhow::anyhow!("boom"))), 1);
    }
}
