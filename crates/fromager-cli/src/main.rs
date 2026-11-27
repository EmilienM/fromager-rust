//! Command-line interface for fromage-rust.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use fromager_core::artifact::{PushOutcome, collect_blobs, push_artifact, verify_wheel_sboms};
use fromager_core::build::{BuildOptions, BuildOutcome, PARTIAL_FAILURES_FILE, build_with_cache};
use fromager_core::config::{
    PackageSettings, Settings, load_package_settings, load_settings, parse_targets,
};
use fromager_core::cooldown::{index_supports_upload_time, is_localhost_index, package_cooldown};
use fromager_core::finish::finish;
use fromager_core::fndcompat::{WHEELS_DOWNLOADS_DIR, WheelCache, finish_fromager_layout};
use fromager_core::graph::{BuildGraph, GRAPH_FILE};
use fromager_core::index::{
    IndexClient, UploadTime, VersionRow, rows_to_json, version_rows_with_cooldown,
};
use fromager_core::migrate::{MigrateOptions, MigrationReport, migrate};
use fromager_core::plan::{Plan, PlanPackage, graph_key, read_plan, resolve, write_plan};
use fromager_core::prepare::{prepare, prepare_with_cache};
use fromager_core::pytarget::PyTarget;
use fromager_core::requirements::{Constraints, Pin, canonicalize, load_constraints, parse_pin};
use fromager_core::sbom::SBOM_FILENAME;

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
    /// fnd-compatible global flags, accepted before the subcommand.
    #[command(flatten)]
    global: GlobalArgs,
    #[command(subcommand)]
    command: Command,
}

/// Flags fnd passes before the subcommand.
///
/// They are declared on the top-level command rather than as clap `global`
/// arguments because the pipeline stages already define the same flag names.
/// A stage flag therefore overrides the global value it repeats; the global
/// value is the default. `fnd` always passes them before the subcommand, which
/// is the only position clap parses them in.
#[derive(Debug, Args, Clone, Default)]
struct GlobalArgs {
    /// Global settings file.
    ///
    /// Defaults to `settings.yaml` when it exists, built-in settings otherwise.
    #[arg(long, value_name = "FILE")]
    settings_file: Option<PathBuf>,
    /// Per-package settings directory.
    #[arg(long, value_name = "DIR")]
    settings_dir: Option<PathBuf>,
    /// Directory holding per-package patches.
    #[arg(long, value_name = "DIR")]
    patches_dir: Option<PathBuf>,
    /// Constraint file in pip format; may be repeated.
    #[arg(long = "constraints-file", value_name = "FILE")]
    constraints_files: Vec<PathBuf>,
    /// Reject package versions published fewer than this many days ago.
    ///
    /// 0 disables the check. A top-level exact `==` pin is exempt, matching
    /// fromager. Per-package `min_release_age` settings override this value.
    #[arg(long, value_name = "DAYS", default_value_t = 0)]
    min_release_age: u32,
    /// Accepted for fromager compatibility; has no effect.
    ///
    /// Network isolation was never enforced at the process level, and uv's
    /// offline mode is governed by the stage's own `--offline` flag.
    #[arg(long)]
    no_network_isolation: bool,
}

impl GlobalArgs {
    /// The settings file: the stage flag wins over the global one.
    fn settings_file(&self, local: Option<&Path>) -> Option<PathBuf> {
        local
            .map(Path::to_path_buf)
            .or_else(|| self.settings_file.clone())
    }

    /// The per-package settings directory: the stage flag wins.
    fn settings_dir(&self, local: Option<&Path>) -> Option<PathBuf> {
        local
            .map(Path::to_path_buf)
            .or_else(|| self.settings_dir.clone())
    }

    /// The patches directory: the stage flag wins.
    fn patches_dir(&self, local: Option<&Path>) -> Option<PathBuf> {
        local
            .map(Path::to_path_buf)
            .or_else(|| self.patches_dir.clone())
    }

    /// The constraint files: a non-empty stage list replaces the global one.
    fn constraints(&self, local: &[PathBuf]) -> Vec<PathBuf> {
        if local.is_empty() {
            self.constraints_files.clone()
        } else {
            local.to_vec()
        }
    }

    /// Apply the global release-age cooldown to `settings`.
    fn apply_min_release_age(&self, settings: &mut Settings) {
        settings.min_release_age = self.min_release_age;
    }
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
    /// Verify the SBOM contract and push the collected artifacts as an OCI artifact.
    Artifact(ArtifactArgs),
    /// Run plan, prepare, build, and finish in sequence.
    Run(RunArgs),
    /// Run the pipeline and collect artifacts in fromager's repository layout.
    Bootstrap(BootstrapArgs),
    /// Inspect package versions and other package metadata.
    Package(PackageArgs),
    /// Operate on the settings corpus.
    Settings(SettingsArgs),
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
    /// Build variant; overrides the variant from the settings file.
    #[arg(long)]
    variant: Option<String>,
    /// Python target as `cpXY[t]`, optionally `:required` or `:optional`.
    ///
    /// May be repeated; the first target is primary and always required.
    /// Overrides the target list from the settings file.
    #[arg(long = "target", value_name = "TARGET")]
    targets: Vec<String>,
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
    /// Build variant; overrides the variant from the settings file.
    #[arg(long)]
    variant: Option<String>,
    /// Python targets recorded in `plan.lock`.
    ///
    /// When given, the list must match the targets the plan was resolved with;
    /// the plan itself is authoritative for the per-target build environment.
    #[arg(long = "target", value_name = "TARGET")]
    targets: Vec<String>,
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
    /// Build variant; overrides the variant from the settings file.
    #[arg(long)]
    variant: Option<String>,
    /// Python targets recorded in `plan.lock`.
    ///
    /// When given, the list must match the targets the plan was resolved with;
    /// the plan itself is authoritative for the per-target build environment.
    #[arg(long = "target", value_name = "TARGET")]
    targets: Vec<String>,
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

/// Arguments for the release artifact command.
#[derive(Debug, Args)]
struct ArtifactArgs {
    /// Directory holding the collected wheels and sdists.
    ///
    /// The directory is the one `finish` or the fnd layout wrote; only its
    /// top-level wheels and source distributions become blobs.
    #[arg(long, default_value = "artifact")]
    artifact_dir: PathBuf,
    /// OCI reference receiving the artifact, such as `quay.io/org/repo:tag`.
    #[arg(long, value_name = "REF")]
    push: String,
    /// Use plain HTTP to reach the registry, for a local test registry.
    #[arg(long)]
    plain_http: bool,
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
    /// Build variant; overrides the variant from the settings file.
    #[arg(long)]
    variant: Option<String>,
    /// Python target as `cpXY[t]`, optionally `:required` or `:optional`.
    ///
    /// May be repeated; the first target is primary and always required.
    /// Overrides the target list from the settings file.
    #[arg(long = "target", value_name = "TARGET")]
    targets: Vec<String>,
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

/// Arguments for the fnd-compatible bootstrap command.
///
/// Settings, patches, and constraints come from the global flags before the
/// subcommand, exactly as fnd passes them.
#[derive(Debug, Args)]
struct BootstrapArgs {
    /// Simple index URL of the remote wheel cache.
    ///
    /// Consulted before each build and used as an extra index for build
    /// requirements. `NETRC` reaches uv's installs, but the cache gate itself
    /// does not authenticate in M2: an authenticated cache is skipped with a
    /// warning and the package is rebuilt.
    #[arg(long, value_name = "URL")]
    cache_wheel_server_url: Option<String>,
    /// Build variant; overrides the variant from the settings file.
    #[arg(long)]
    variant: Option<String>,
    /// Python target as `cpXY[t]`, optionally `:required` or `:optional`.
    ///
    /// May be repeated; the first target is primary and always required.
    /// Overrides the target list from the settings file.
    #[arg(long = "target", value_name = "TARGET")]
    targets: Vec<String>,
    /// Work directory shared by all stages.
    #[arg(long, default_value = "work-dir")]
    work_dir: PathBuf,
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
    /// The failures are recorded in `work-dir/partial-failures.json`, the
    /// command exits 3, and artifact collection is skipped.
    #[arg(long)]
    best_effort: bool,
    /// Strict `name==version` pins.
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

/// Commands for the settings corpus.
#[derive(Debug, Args)]
struct SettingsArgs {
    #[command(subcommand)]
    command: SettingsCommand,
}

/// Settings corpus commands.
#[derive(Debug, Subcommand)]
enum SettingsCommand {
    /// Convert legacy settings files to the provider surface.
    Migrate(MigrateArgs),
}

/// Arguments for `settings migrate`.
#[derive(Debug, Args)]
struct MigrateArgs {
    /// Report what would change without writing anything; this is the default.
    #[arg(long, conflicts_with = "write")]
    dry_run: bool,
    /// Rewrite the settings files and patch symlinks in place.
    #[arg(long)]
    write: bool,
    /// Directory holding per-package patch trees.
    ///
    /// Defaults to the `patches` directory next to DIR.
    #[arg(long, value_name = "DIR")]
    patches_dir: Option<PathBuf>,
    /// Directory holding the Python package plugins.
    ///
    /// Defaults to `package_plugins` two levels above DIR, the fondue layout.
    #[arg(long, value_name = "DIR")]
    plugins_dir: Option<PathBuf>,
    /// Settings directory holding `<name>.yaml` files.
    #[arg(value_name = "DIR")]
    dir: PathBuf,
}

#[tokio::main]
async fn main() -> ExitCode {
    let Cli { global, command } = Cli::parse();
    if global.no_network_isolation {
        eprintln!(
            "note: --no-network-isolation is accepted for fromager compatibility; it has no effect"
        );
    }
    let outcome = match command {
        Command::Plan(args) => run_plan(args, &global).await,
        Command::Prepare(args) => run_prepare(args, &global).await,
        Command::Build(args) => run_build(args, &global).await,
        Command::Finish(args) => run_finish(args).await,
        Command::Artifact(args) => run_artifact(args, &global).await,
        Command::Run(args) => run_pipeline(args, &global).await,
        Command::Bootstrap(args) => run_bootstrap(args, &global).await,
        Command::Package(args) => run_package(args, &global).await,
        Command::Settings(args) => run_settings(args),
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
async fn run_plan(args: PlanArgs, global: &GlobalArgs) -> Result<BuildOutcome> {
    let settings_file = global.settings_file(args.settings_file.as_deref());
    let mut settings = load_cli_settings(settings_file.as_deref())?;
    apply_variant(&mut settings, args.variant.as_deref());
    apply_targets(&mut settings, &args.targets)?;
    global.apply_min_release_age(&mut settings);
    let settings_dir = global.settings_dir(args.settings_dir.as_deref());
    ensure_settings_dir(settings_dir.as_deref())?;
    let constraints = load_constraints(&global.constraints(&args.constraints))?;
    let pins = parse_pins(&args.pins)?;

    let plan = plan_stage(
        &pins,
        &constraints,
        &settings,
        settings_dir.as_deref(),
        &args.work_dir,
    )
    .await?;
    for package in &plan.packages {
        println!("{}", plan_entry_line(package));
    }
    Ok(BuildOutcome::Complete)
}

/// One planned package as the plan stage prints it.
///
/// A target-specific entry carries its `@<target>` suffix, so two divergent
/// variants of one distribution are distinguishable in the plan output.
fn plan_entry_line(package: &PlanPackage) -> String {
    graph_key(package)
}

/// Run the prepare stage.
async fn run_prepare(args: PrepareArgs, global: &GlobalArgs) -> Result<BuildOutcome> {
    let settings_file = global.settings_file(args.settings_file.as_deref());
    let mut settings = load_cli_settings(settings_file.as_deref())?;
    apply_variant(&mut settings, args.variant.as_deref());
    apply_targets(&mut settings, &args.targets)?;
    global.apply_min_release_age(&mut settings);
    let settings_dir = global.settings_dir(args.settings_dir.as_deref());
    ensure_settings_dir(settings_dir.as_deref())?;
    let patches_dir = global.patches_dir(args.patches_dir.as_deref());
    ensure_patches_dir(patches_dir.as_deref())?;
    ensure_targets_match_plan(&args.work_dir, &args.targets)?;
    prepare(
        &args.work_dir,
        &settings,
        settings_dir.as_deref(),
        patches_dir.as_deref(),
    )
    .await?;
    Ok(BuildOutcome::Complete)
}

/// Run the build stage.
async fn run_build(args: BuildArgs, global: &GlobalArgs) -> Result<BuildOutcome> {
    let settings_file = global.settings_file(args.settings_file.as_deref());
    let mut settings = load_cli_settings(settings_file.as_deref())?;
    apply_variant(&mut settings, args.variant.as_deref());
    apply_targets(&mut settings, &args.targets)?;
    global.apply_min_release_age(&mut settings);
    let settings_dir = global.settings_dir(args.settings_dir.as_deref());
    ensure_settings_dir(settings_dir.as_deref())?;
    let patches_dir = global.patches_dir(args.patches_dir.as_deref());
    ensure_patches_dir(patches_dir.as_deref())?;
    ensure_targets_match_plan(&args.work_dir, &args.targets)?;
    let constraints = load_constraints(&global.constraints_files)?;
    let options = build_options(args.max_workers, args.best_effort)?;
    build_with_cache(
        &args.work_dir,
        &settings,
        settings_dir.as_deref(),
        args.offline,
        &options,
        None,
        &constraints,
    )
    .await
}

/// Run the finish stage.
async fn run_finish(args: FinishArgs) -> Result<BuildOutcome> {
    finish(&args.work_dir, &args.artifact_dir).await?;
    Ok(BuildOutcome::Complete)
}

/// Verify the release contract, then assemble and push the OCI artifact.
///
/// The SBOM filename comes from the global settings (`sbom.filename`, default
/// `fromager.spdx.json`), and every wheel must carry a dist-info SBOM whose
/// package entry has a `pkg:pypi/` PURL before the push starts. The push
/// shells out to the `oras` CLI; when it is absent the command fails, because
/// a requested publish must never look successful.
async fn run_artifact(args: ArtifactArgs, global: &GlobalArgs) -> Result<BuildOutcome> {
    let settings_file = global.settings_file(None);
    let settings = load_cli_settings(settings_file.as_deref())?;
    let sbom_filename = settings
        .sbom
        .as_ref()
        .map_or_else(|| SBOM_FILENAME.to_owned(), |sbom| sbom.filename.clone());
    verify_wheel_sboms(&args.artifact_dir, &sbom_filename)?;
    let blobs = collect_blobs(&args.artifact_dir)?;
    println!(
        "artifact: {} blob(s) in {}",
        blobs.len(),
        args.artifact_dir.display()
    );
    match push_artifact(
        &args.artifact_dir,
        &args.push,
        &blobs,
        None,
        args.plain_http,
    )? {
        PushOutcome::Pushed => println!("artifact: pushed {}", args.push),
        PushOutcome::SkippedNoOras => {
            bail!("oras is not on PATH; cannot push {}", args.push);
        }
    }
    Ok(BuildOutcome::Complete)
}

/// Run a package inspection command.
async fn run_package(args: PackageArgs, global: &GlobalArgs) -> Result<BuildOutcome> {
    match args.command {
        PackageCommand::ListVersions(args) => run_list_versions(args, global).await,
    }
}

/// Run a settings corpus command.
fn run_settings(args: SettingsArgs) -> Result<BuildOutcome> {
    match args.command {
        SettingsCommand::Migrate(args) => run_settings_migrate(args),
    }
}

/// Migrate the settings corpus, printing a report and failing on any file that
/// cannot be converted safely.
///
/// The command is a dry run unless `--write` is given. `--write` is
/// all-or-nothing: when a file would be only partially converted, the run
/// writes nothing and exits with an error naming every affected package.
fn run_settings_migrate(args: MigrateArgs) -> Result<BuildOutcome> {
    let write = args.write && !args.dry_run;
    let patches_dir = args.patches_dir.or_else(|| default_patches_dir(&args.dir));
    let plugins_dir = args.plugins_dir.or_else(|| default_plugins_dir(&args.dir));
    let report = migrate(&MigrateOptions {
        settings_dir: &args.dir,
        patches_dir: patches_dir.as_deref(),
        plugins_dir: plugins_dir.as_deref(),
        write,
    })?;
    print_migration_report(&report, write);
    if report.is_clean() {
        Ok(BuildOutcome::Complete)
    } else {
        bail!("{}", report.error_message());
    }
}

/// The `patches` directory next to a settings directory, when it exists.
fn default_patches_dir(settings_dir: &Path) -> Option<PathBuf> {
    let candidate = settings_dir.parent()?.join("patches");
    candidate.is_dir().then_some(candidate)
}

/// The fondue `package_plugins` directory two levels above the settings dir.
fn default_plugins_dir(settings_dir: &Path) -> Option<PathBuf> {
    let candidate = settings_dir.parent()?.parent()?.join("package_plugins");
    candidate.is_dir().then_some(candidate)
}

/// Print a migration report, one line per converted, retained, or failed file.
fn print_migration_report(report: &MigrationReport, write: bool) {
    let mode = if write { "write" } else { "dry run" };
    println!("settings migration ({mode})");
    if !report.converted.is_empty() {
        println!(
            "note: converted files are re-serialized; YAML comments and original key order are not preserved"
        );
    }
    println!("converted: {}", report.converted.len());
    for converted in &report.converted {
        println!("  {} ({})", converted.path.display(), converted.package);
    }
    println!("pass-through: {}", report.pass_through.len());
    for path in &report.pass_through {
        println!("  {}", path.display());
    }
    println!("hook-retained: {}", report.hook_retained.len());
    for retained in &report.hook_retained {
        println!(
            "  {} ({}): {}",
            retained.path.display(),
            retained.package,
            retained.reason
        );
    }
    println!(
        "symlinked settings (skipped): {}",
        report.symlinked_settings.len()
    );
    for path in &report.symlinked_settings {
        println!("  {}", path.display());
    }
    println!("patch symlinks: {}", report.patch_symlinks.len());
    for path in &report.patch_symlinks {
        println!("  {}", path.display());
    }
    println!(
        "dangling patch symlinks (left alone): {}",
        report.dangling_patch_symlinks.len()
    );
    for path in &report.dangling_patch_symlinks {
        println!("  {}", path.display());
    }
    if !report.dropped_destination_filenames.is_empty() {
        println!(
            "dropped destination filenames (the provider surface cannot express them): {}",
            report.dropped_destination_filenames.len()
        );
        for dropped in &report.dropped_destination_filenames {
            println!(
                "  {} ({}): {}",
                dropped.path.display(),
                dropped.package,
                dropped.template
            );
        }
    }
    println!("errors: {}", report.errors.len());
    for error in &report.errors {
        println!(
            "  {} ({}): {}",
            error.path.display(),
            error.package,
            error.reason
        );
    }
    if write && report.is_clean() {
        println!(
            "wrote {} settings file(s) and materialized {} patch symlink(s)",
            report.converted.len(),
            report.patch_symlinks.len()
        );
    }
}

/// List the versions of one distribution published on the configured indexes.
///
/// The NAME is canonicalized before the index lookup. An index response with
/// no candidate files is an error unless `--ignore-no-versions` is set, in
/// which case a warning is printed to stderr, `[]` to stdout, and the command
/// succeeds.
///
/// The `cooldown` column reflects the release-age policy as an audit view:
/// `""` when no cooldown applies (including a trusted localhost index),
/// `skipped` when the provider reports no timestamps, `blocked` when a version
/// is too new or lacks a timestamp on a capable provider, and `available`
/// otherwise. The per-package `min_release_age` override wins over the global
/// `--min-release-age`, exactly as it does at resolution time. The reference
/// time is the command-run instant, not a bootstrap run's fixed cutoff.
async fn run_list_versions(args: ListVersionsArgs, global: &GlobalArgs) -> Result<BuildOutcome> {
    let name = canonicalize(&args.name);
    let settings_file = global.settings_file(None);
    let mut settings = load_cli_settings(settings_file.as_deref())?;
    global.apply_min_release_age(&mut settings);
    let settings_dir = global.settings_dir(None);
    ensure_settings_dir(settings_dir.as_deref())?;
    let package_settings = match settings_dir.as_deref() {
        Some(dir) => load_package_settings(dir, &name)?,
        None => PackageSettings::default(),
    };

    let (supports_upload_time, localhost) =
        settings.indexes.first().map_or((true, false), |index| {
            (
                index_supports_upload_time(&index.url),
                is_localhost_index(&index.url),
            )
        });
    let client = IndexClient::new(settings.indexes.clone());
    let files = client.list_files(&name).await?;

    if files.is_empty() {
        if !args.ignore_no_versions {
            bail!("no versions found for {name}");
        }
        eprintln!("warning: no versions found for {name}");
        print_rows(&[])?;
        return Ok(BuildOutcome::Complete);
    }

    let reference = UploadTime::now();
    let cooldown = if localhost {
        // A localhost index serves packages built earlier in the same run and
        // never reports timestamps; the cooldown is skipped entirely.
        None
    } else {
        package_cooldown(
            &package_settings,
            &settings.variant,
            settings.min_release_age,
            reference,
        )
    };
    let rows = version_rows_with_cooldown(&name, &files, reference, cooldown, supports_upload_time);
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
/// A best-effort build is normally not collectable: `finish` requires a wheel
/// for every planned package. A run whose only failures are resolution-level
/// optional-target skips still built every remaining target, so it is
/// collected; exit code 3 still tells the caller the run was partial. The
/// build outcome is returned unchanged so the composite propagates exit code 3.
async fn run_pipeline(args: RunArgs, global: &GlobalArgs) -> Result<BuildOutcome> {
    let settings_file = global.settings_file(args.settings_file.as_deref());
    let mut settings = load_cli_settings(settings_file.as_deref())?;
    apply_variant(&mut settings, args.variant.as_deref());
    apply_targets(&mut settings, &args.targets)?;
    global.apply_min_release_age(&mut settings);
    let settings_dir = global.settings_dir(args.settings_dir.as_deref());
    ensure_settings_dir(settings_dir.as_deref())?;
    let patches_dir = global.patches_dir(args.patches_dir.as_deref());
    ensure_patches_dir(patches_dir.as_deref())?;
    let constraints = load_constraints(&global.constraints(&args.constraints))?;
    let pins = parse_pins(&args.pins)?;

    let plan = plan_stage(
        &pins,
        &constraints,
        &settings,
        settings_dir.as_deref(),
        &args.work_dir,
    )
    .await?;
    println!("plan: {} packages", plan.packages.len());

    prepare(
        &args.work_dir,
        &settings,
        settings_dir.as_deref(),
        patches_dir.as_deref(),
    )
    .await?;
    println!("prepare: {} packages", plan.packages.len());

    let options = build_options(args.max_workers, args.best_effort)?;
    let outcome = build_with_cache(
        &args.work_dir,
        &settings,
        settings_dir.as_deref(),
        args.offline,
        &options,
        None,
        &constraints,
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
            if outcome.is_collectable() {
                finish(&args.work_dir, &args.artifact_dir).await?;
                println!("finish: artifacts in {}", args.artifact_dir.display());
            } else {
                println!("finish: skipped because the build recorded failures");
            }
        }
    }
    Ok(outcome)
}

/// Run the fnd-compatible bootstrap: plan, prepare, build, and collect.
///
/// The work directory defaults to `work-dir/` and the artifacts follow
/// fromager's repository layout under the current directory, which fnd uses as
/// the output directory. The remote wheel cache, when given, is consulted
/// before each build and layered onto build-requirement installs. A best-effort
/// run that recorded failures exits 3 and normally skips collection; when its
/// only failures are resolution-level optional-target skips, every remaining
/// target built, so collection still runs. Exit 3 still tells the caller the
/// run was partial.
async fn run_bootstrap(args: BootstrapArgs, global: &GlobalArgs) -> Result<BuildOutcome> {
    let settings_file = global.settings_file(None);
    let mut settings = load_cli_settings(settings_file.as_deref())?;
    apply_variant(&mut settings, args.variant.as_deref());
    apply_targets(&mut settings, &args.targets)?;
    global.apply_min_release_age(&mut settings);
    let settings_dir = global.settings_dir(None);
    ensure_settings_dir(settings_dir.as_deref())?;
    let patches_dir = global.patches_dir(None);
    ensure_patches_dir(patches_dir.as_deref())?;
    let constraints = load_constraints(&global.constraints_files)?;
    let pins = parse_pins(&args.pins)?;

    let plan = plan_stage(
        &pins,
        &constraints,
        &settings,
        settings_dir.as_deref(),
        &args.work_dir,
    )
    .await?;
    println!("plan: {} packages", plan.packages.len());

    prepare_with_cache(
        &args.work_dir,
        &settings,
        settings_dir.as_deref(),
        patches_dir.as_deref(),
        args.cache_wheel_server_url.as_deref(),
    )
    .await?;
    println!("prepare: {} packages", plan.packages.len());

    let options = build_options(args.max_workers, args.best_effort)?;
    let cache = args.cache_wheel_server_url.clone().map(WheelCache::new);
    let outcome = build_with_cache(
        &args.work_dir,
        &settings,
        settings_dir.as_deref(),
        args.offline,
        &options,
        cache,
        &constraints,
    )
    .await?;
    match &outcome {
        BuildOutcome::Complete => {
            println!("build: {} packages", plan.packages.len());
            finish_fromager_layout(&args.work_dir, Path::new(".")).await?;
            println!("finish: artifacts in {WHEELS_DOWNLOADS_DIR}");
        }
        BuildOutcome::PartialFailures(failures) => {
            println!(
                "build: {} packages, {} failure(s) recorded",
                plan.packages.len(),
                failures.len()
            );
            if outcome.is_collectable() {
                finish_fromager_layout(&args.work_dir, Path::new(".")).await?;
                println!("finish: artifacts in {WHEELS_DOWNLOADS_DIR}");
            } else {
                println!("finish: skipped because the build recorded failures");
            }
        }
    }
    Ok(outcome)
}

/// Resolve, write `plan.lock`, and write `graph.json`.
async fn plan_stage(
    pins: &[Pin],
    constraints: &Constraints,
    settings: &Settings,
    settings_dir: Option<&Path>,
    work_dir: &Path,
) -> Result<Plan> {
    let plan = resolve(pins, constraints, settings, settings_dir, work_dir).await?;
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

/// Apply a stage's `--variant` flag, which overrides the settings file.
fn apply_variant(settings: &mut Settings, variant: Option<&str>) {
    if let Some(variant) = variant {
        settings.variant = variant.to_owned();
    }
}

/// Apply a stage's repeatable `--target` flags, which override the settings.
///
/// The declarations are validated before they replace the settings list, so an
/// invalid target fails the command instead of reaching resolution.
fn apply_targets(settings: &mut Settings, targets: &[String]) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    parse_targets(targets)?;
    settings.targets = targets.to_vec();
    Ok(())
}

/// Reject `--target` flags that disagree with the plan a later stage consumes.
///
/// Prepare and build read `plan.lock`, which carries the targets resolution
/// ran for; the flags cannot change that without re-resolving. They are still
/// accepted so a build script can pass the same target list to every stage,
/// but a mismatch is an error rather than a silently ignored flag.
fn ensure_targets_match_plan(work_dir: &Path, targets: &[String]) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let plan = read_plan(&work_dir.join("plan.lock"))?;
    let declared: Vec<PyTarget> = parse_targets(targets)?
        .into_iter()
        .map(|declaration| declaration.target)
        .collect();
    let planned: Vec<PyTarget> = plan.targets.iter().map(|target| target.tag).collect();
    ensure!(
        declared == planned,
        "the --target flags declare [{}] but plan.lock was resolved for [{}]; re-run plan with the same targets",
        render_targets(&declared),
        render_targets(&planned)
    );
    Ok(())
}

/// Render a target list as comma-separated tags.
fn render_targets(targets: &[PyTarget]) -> String {
    targets
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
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
    use std::fs;

    /// Write `work/plan.lock` for `targets`, with one package target-specific
    /// to the last target when `package_target` is set.
    fn write_plan_for_targets(work: &Path, targets: &[&str], package_target: Option<&str>) {
        fs::create_dir_all(work).unwrap();
        let targets: Vec<String> = targets.iter().map(|tag| format!("\"{tag}\"")).collect();
        let target = package_target
            .map(|tag| format!("target = \"{tag}\"\n"))
            .unwrap_or_default();
        let contents = format!(
            "variant = \"cpu\"\nmode = \"per-package\"\ntargets = [{}]\n\n\
             [[packages]]\nname = \"demo\"\nversion = \"1.0.0\"\n\
             sdist_url = \"https://files.test/demo-1.0.0.tar.gz\"\n\
             sdist_sha256 = \"{}\"\nrequires = []\n{target}",
            targets.join(", "),
            "0".repeat(64)
        );
        fs::write(work.join("plan.lock"), contents).unwrap();
    }

    #[test]
    fn test_plan_entry_line_shows_a_target_specific_variant() {
        // Arrange: a divergent entry, as the plan stage prints it.
        let dir = tempfile::tempdir().unwrap();
        write_plan_for_targets(dir.path(), &["cp312", "cp314"], Some("cp314"));
        let plan = read_plan(&dir.path().join("plan.lock")).unwrap();

        // Act and assert
        assert_eq!(plan_entry_line(&plan.packages[0]), "demo==1.0.0@cp314");
    }

    #[test]
    fn test_target_flags_must_match_the_plan() {
        // Arrange: a plan resolved for cp312 and cp314.
        let dir = tempfile::tempdir().unwrap();
        write_plan_for_targets(dir.path(), &["cp312", "cp314"], None);

        // Act: matching flags are accepted, a different list is rejected.
        ensure_targets_match_plan(dir.path(), &["cp312".to_owned(), "cp314".to_owned()])
            .expect("the matching target list must be accepted");
        let err = ensure_targets_match_plan(dir.path(), &["cp312".to_owned()])
            .expect_err("a mismatched target list must be rejected");

        // Assert: the error names both lists.
        let message = format!("{err:#}");
        assert!(message.contains("cp314"), "got: {message}");
        assert!(message.contains("plan.lock"), "got: {message}");
    }

    #[test]
    fn test_no_target_flags_leave_the_plan_authoritative() {
        // Act: without flags the check never reads the plan.
        ensure_targets_match_plan(Path::new("/does/not/exist"), &[])
            .expect("no flags means the plan decides");
    }

    #[test]
    fn test_exit_code_mapping() {
        assert_eq!(exit_code(&Ok(BuildOutcome::Complete)), 0);
        assert_eq!(
            exit_code(&Ok(BuildOutcome::PartialFailures(Vec::new()))),
            EXIT_PARTIAL_FAILURES
        );
        assert_eq!(exit_code(&Err(anyhow::anyhow!("boom"))), 1);
    }

    #[test]
    fn test_global_flags_are_stage_flag_defaults() {
        // Arrange
        let global = GlobalArgs {
            settings_file: Some(PathBuf::from("global.yaml")),
            settings_dir: Some(PathBuf::from("global-settings")),
            patches_dir: Some(PathBuf::from("global-patches")),
            constraints_files: vec![PathBuf::from("global.txt")],
            min_release_age: 7,
            no_network_isolation: false,
        };

        // Act and assert: without a stage flag the global value applies.
        assert_eq!(
            global.settings_file(None),
            Some(PathBuf::from("global.yaml"))
        );
        assert_eq!(
            global.settings_dir(None),
            Some(PathBuf::from("global-settings"))
        );
        assert_eq!(
            global.patches_dir(None),
            Some(PathBuf::from("global-patches"))
        );
        assert_eq!(global.constraints(&[]), vec![PathBuf::from("global.txt")]);

        // Act and assert: a stage flag overrides the global value.
        assert_eq!(
            global.settings_file(Some(Path::new("stage.yaml"))),
            Some(PathBuf::from("stage.yaml"))
        );
        assert_eq!(
            global.constraints(&[PathBuf::from("stage.txt")]),
            vec![PathBuf::from("stage.txt")]
        );
    }

    #[test]
    fn test_global_flags_parse_before_the_subcommand() {
        // Arrange: fnd's shape, with a repeated constraints file.
        let Cli { global, command } = Cli::try_parse_from([
            "fromager",
            "--settings-file",
            "settings.yaml",
            "--settings-dir",
            "settings",
            "--patches-dir",
            "patches",
            "--constraints-file",
            "one.txt",
            "--constraints-file",
            "two.txt",
            "--no-network-isolation",
            "bootstrap",
            "pkg==1.0",
        ])
        .expect("the fnd invocation must parse");

        // Assert
        assert!(global.no_network_isolation);
        assert_eq!(global.constraints_files.len(), 2);
        let Command::Bootstrap(args) = command else {
            panic!("the bootstrap subcommand must be selected");
        };
        assert_eq!(args.pins, ["pkg==1.0"]);
        assert_eq!(args.work_dir, PathBuf::from("work-dir"));
    }

    #[test]
    fn test_stage_flag_overrides_the_global_flag() {
        // Arrange: the same option before and after a stage subcommand.
        let Cli { global, command } = Cli::try_parse_from([
            "fromager",
            "--settings-file",
            "global.yaml",
            "plan",
            "--settings-file",
            "stage.yaml",
            "pkg==1.0",
        ])
        .expect("a stage flag must compose with the global one");

        // Assert: both are parsed, and the stage value is the one applied.
        assert_eq!(global.settings_file, Some(PathBuf::from("global.yaml")));
        let Command::Plan(args) = command else {
            panic!("the plan subcommand must be selected");
        };
        assert_eq!(
            global.settings_file(args.settings_file.as_deref()),
            Some(PathBuf::from("stage.yaml"))
        );
    }

    #[test]
    fn test_variant_flag_overrides_the_settings_variant() {
        // Arrange: the settings carry one variant.
        let mut settings = Settings::default();

        // Act: the CLI flag overrides it, and an absent flag leaves it alone.
        apply_variant(&mut settings, Some("cuda"));
        assert_eq!(settings.variant, "cuda");
        apply_variant(&mut settings, None);

        // Assert
        assert_eq!(settings.variant, "cuda");
    }

    #[test]
    fn test_min_release_age_flag_parses_before_the_subcommand() {
        // Arrange / Act: fromager's global flag position, before the command.
        let Cli { global, .. } = Cli::try_parse_from([
            "fromager",
            "--min-release-age",
            "7",
            "package",
            "list-versions",
            "demo",
        ])
        .expect("the cooldown flag must parse");

        // Assert
        assert_eq!(global.min_release_age, 7);
    }

    #[test]
    fn test_min_release_age_defaults_to_zero_and_rejects_negatives() {
        // Arrange / Act: an absent flag disables the check.
        let Cli { global, .. } =
            Cli::try_parse_from(["fromager", "package", "list-versions", "demo"]).unwrap();
        assert_eq!(global.min_release_age, 0);

        // Assert: clap rejects a negative day count.
        assert!(
            Cli::try_parse_from([
                "fromager",
                "--min-release-age",
                "-1",
                "package",
                "list-versions",
                "demo",
            ])
            .is_err()
        );
    }

    #[test]
    fn test_variant_flag_parses_on_every_settings_stage() {
        // Arrange and act: plan, prepare, build, run, and bootstrap accept it.
        for stage in ["plan", "prepare", "build", "run", "bootstrap"] {
            let mut arguments = vec!["fromager", stage, "--variant", "cuda"];
            if matches!(stage, "plan" | "run" | "bootstrap") {
                arguments.push("pkg==1.0");
            }
            let parsed = Cli::try_parse_from(arguments);
            let cli = parsed.unwrap_or_else(|err| panic!("{stage} must accept --variant: {err}"));
            let variant = match cli.command {
                Command::Plan(args) => args.variant,
                Command::Prepare(args) => args.variant,
                Command::Build(args) => args.variant,
                Command::Run(args) => args.variant,
                Command::Bootstrap(args) => args.variant,
                other => panic!("unexpected command for {stage}: {other:?}"),
            };

            // Assert
            assert_eq!(variant.as_deref(), Some("cuda"), "stage {stage}");
        }
    }

    #[test]
    fn test_target_flag_is_repeatable_and_overrides_settings_targets() {
        // Arrange: two declared targets, the second marked required.
        let mut settings = Settings::default();
        let Cli { command, .. } = Cli::try_parse_from([
            "fromager",
            "plan",
            "--target",
            "cp312",
            "--target",
            "cp314:required",
            "pkg==1.0",
        ])
        .expect("--target must be repeatable");

        // Act
        let Command::Plan(args) = command else {
            panic!("the plan subcommand must be selected");
        };
        apply_targets(&mut settings, &args.targets).expect("the target list must validate");

        // Assert: the CLI list replaces the settings one, primary first.
        assert_eq!(
            settings.targets,
            vec!["cp312".to_owned(), "cp314:required".to_owned()]
        );
    }

    #[test]
    fn test_target_flag_parses_on_every_settings_stage() {
        // Arrange and act: every stage that takes a variant also takes targets.
        for stage in ["plan", "prepare", "build", "run", "bootstrap"] {
            let mut arguments = vec!["fromager", stage, "--target", "cp314"];
            if matches!(stage, "plan" | "run" | "bootstrap") {
                arguments.push("pkg==1.0");
            }
            let parsed = Cli::try_parse_from(arguments);
            let cli = parsed.unwrap_or_else(|err| panic!("{stage} must accept --target: {err}"));
            let targets = match cli.command {
                Command::Plan(args) => args.targets,
                Command::Prepare(args) => args.targets,
                Command::Build(args) => args.targets,
                Command::Run(args) => args.targets,
                Command::Bootstrap(args) => args.targets,
                other => panic!("unexpected command for {stage}: {other:?}"),
            };

            // Assert
            assert_eq!(targets, vec!["cp314".to_owned()], "stage {stage}");
        }
    }

    #[test]
    fn test_apply_targets_rejects_an_optional_primary() {
        // Arrange: the first target is primary and cannot be optional.
        let mut settings = Settings::default();

        // Act
        let err = apply_targets(
            &mut settings,
            &["cp312:optional".to_owned(), "cp314".to_owned()],
        )
        .expect_err("an optional primary must be rejected");

        // Assert: the settings are left untouched and the error is actionable.
        assert_eq!(settings.targets, vec!["cp312".to_owned()]);
        assert!(format!("{err:#}").contains("first target"), "got: {err:#}");
    }
}
