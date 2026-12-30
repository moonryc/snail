use std::io::{self, Read, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand, error::ErrorKind};
use snail::Mode;
use snail::error::{Error, ExitCode};
use snail::manifest;
use snail::report::Workspace;

#[derive(Clone, Copy, clap::ValueEnum)]
enum Emit {
    Code,
    Patch,
}

#[derive(Parser)]
#[command(
    version,
    about = "Choose correct, faster TS/JS functions or PostgreSQL queries"
)]
struct Cli {
    /// Required writable directory for all reports, temporary files, and future caches
    #[arg(long, global = true)]
    workdir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
    /// Read a manifest file instead of stdin; code_file paths use its directory
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Target repository for package resolution and repository tooling (overrides manifest repo)
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Caller-supplied PostgreSQL administration URL (never logged)
    #[arg(long, global = true)]
    pg_url: Option<String>,
    /// Permit unencrypted credentials/data to a non-local PostgreSQL host
    #[arg(long, global = true)]
    pg_allow_remote_plaintext: bool,
    /// Print owned scratch readiness on stderr (useful for lifecycle monitoring)
    #[arg(long, global = true)]
    pg_progress: bool,
    /// Report path relative to workdir, or an absolute path inside it [default: report.json]
    #[arg(long)]
    report: Option<PathBuf>,
    /// Quick exploratory sampling or adaptive precise sampling
    #[arg(long, value_enum, default_value = "precise")]
    mode: Mode,
    /// Additionally write a snapshot-checked winner.patch for original.code_file
    #[arg(long, value_enum, default_value = "code")]
    emit: Emit,
    /// Enable deterministic, untrusted built-in candidate proposals
    #[arg(long, value_enum, default_value = "on")]
    known_fixes: snail::known_fixes::Switch,
    /// Disable the local metadata-only usage journal
    #[arg(long, global = true)]
    no_usage_log: bool,
    /// Disable all cache reads and writes
    #[arg(long)]
    no_cache: bool,
    /// Remove owned cache entries before evaluation
    #[arg(long)]
    clear_cache: bool,
    /// Permit precise mode to reuse precise timing summaries
    #[arg(long)]
    cache_timings: bool,
    /// Include bounded timing dispatch fingerprints in the report (diagnostic only)
    #[arg(long)]
    timing_trace: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Print a manifest scaffold, or atomically write one inside --workdir
    Init {
        #[arg(long, value_enum)]
        lang: snail::init::Language,
        /// Explicit CPython executable for the Python scaffold
        #[arg(long, required_if_eq("lang", "python"))]
        interpreter: Option<PathBuf>,
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long, requires = "lines")]
        code_file: Option<PathBuf>,
        #[arg(long, requires = "code_file")]
        lines: Option<String>,
    },
    /// Check local runtime, sandbox and storage readiness (exit 7 on a failed check)
    Doctor {
        #[arg(long)]
        json: bool,
        /// Check the selected Python runtime instead of JavaScript
        #[arg(long)]
        interpreter: Option<PathBuf>,
    },
    #[command(name = "__doctor-pg", hide = true)]
    DoctorPg,

    /// Explicitly import a trusted dump or adopt an idle, role-owned template
    PgTemplate {
        #[arg(
            long,
            requires = "from",
            required_unless_present = "adopt",
            conflicts_with = "adopt"
        )]
        template: Option<String>,
        #[arg(
            long,
            requires = "template",
            required_unless_present = "adopt",
            conflicts_with = "adopt"
        )]
        from: Option<PathBuf>,
        #[arg(long, value_name = "NAME", conflicts_with_all = ["template", "from"])]
        adopt: Option<String>,
    },
}

fn run(cli: &Cli, start: std::time::Instant, usage: &mut snail::usage::Usage) -> Result<(), Error> {
    match &cli.command {
        Some(Commands::Init {
            lang,
            interpreter,
            out,
            code_file,
            lines,
        }) => {
            if let Some(source) = code_file {
                usage.protect_path(source);
            }
            usage.language = Some(lang.name());
            let scaffold = snail::init::skeleton_with_interpreter(
                *lang,
                code_file.as_deref(),
                lines.as_deref(),
                cli.repo.as_deref(),
                interpreter.as_deref(),
            )?;
            let mut bytes = serde_json::to_vec_pretty(&scaffold)
                .map_err(|e| Error::internal("serialize scaffold", e))?;
            bytes.push(b'\n');
            if let Some(out) = out {
                let workdir = cli
                    .workdir
                    .as_deref()
                    .ok_or_else(|| Error::new(ExitCode::Usage, "init --out requires --workdir"))?;
                let workspace = Workspace::create(workdir)?;
                let parsed = manifest::parse_with_base(&bytes, std::path::Path::new("."))?;
                workspace.protect_code_files(Some(out), &parsed.code_files)?;
                workspace.write_document(Some(out), &bytes)?;
            } else {
                io::stdout()
                    .lock()
                    .write_all(&bytes)
                    .map_err(|e| Error::internal("write scaffold", e))?;
            }
            return Ok(());
        }
        Some(Commands::Doctor { json, interpreter }) => {
            return snail::doctor::run_with_interpreter(
                cli.workdir.as_deref(),
                cli.pg_url.as_deref(),
                cli.pg_allow_remote_plaintext,
                *json,
                cli.no_usage_log,
                cli.repo.as_deref(),
                interpreter.as_deref(),
            );
        }
        Some(Commands::DoctorPg) => {
            println!(
                "{}",
                snail::doctor::postgres_probe(
                    cli.pg_url.as_deref().unwrap_or(""),
                    cli.pg_allow_remote_plaintext
                )
            );
            return Ok(());
        }
        _ => (),
    }
    let workdir = cli.workdir.as_deref().ok_or_else(|| {
        Error::new(
            ExitCode::Usage,
            "the following required arguments were not provided: --workdir <WORKDIR>",
        )
    })?;
    let pg_options = snail::sql::RunOptions {
        allow_remote_plaintext: cli.pg_allow_remote_plaintext,
        progress: cli.pg_progress,
    };
    if let Some(Commands::PgTemplate {
        template,
        from,
        adopt,
    }) = &cli.command
    {
        let url = cli
            .pg_url
            .as_deref()
            .ok_or_else(|| Error::new(ExitCode::Usage, "pg-template requires --pg-url"))?;
        Workspace::create(workdir)?;
        if let Some(name) = adopt {
            return snail::sql::adopt_template_with_options(url, name, pg_options);
        }
        let (Some(template), Some(from)) = (template, from) else {
            return Err(Error::new(
                ExitCode::Usage,
                "pg-template requires --adopt NAME or --template NAME --from FILE",
            ));
        };
        let dump = std::fs::read_to_string(from)
            .map_err(|e| Error::internal("cannot read trusted SQL dump", e))?;
        return snail::sql::refresh_template_with_options(url, template, &dump, pg_options);
    }
    let mut input = Vec::new();
    let base = if let Some(path) = &cli.manifest {
        let file =
            std::fs::File::open(path).map_err(|_| Error::invalid("cannot read manifest file"))?;
        usage.protect_file(&file);
        file.take(8 * 1024 * 1024 + 1)
            .read_to_end(&mut input)
            .map_err(|_| Error::invalid("cannot read manifest file"))?;
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf()
    } else {
        io::stdin()
            .lock()
            .take(8 * 1024 * 1024 + 1)
            .read_to_end(&mut input)
            .map_err(|e| Error::internal("cannot read stdin", e))?;
        std::env::current_dir().map_err(|e| Error::internal("cannot resolve manifest base", e))?
    };
    if input.len() > 8 * 1024 * 1024 {
        return Err(Error::invalid("stdin exceeds 8 MiB manifest limit"));
    }
    usage.protect_sources(&input, &base);
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&input)
        && value["kind"] == "query_count"
    {
        if let Some(path) = value["code_file"]["path"].as_str() {
            let repo = cli
                .repo
                .clone()
                .or_else(|| value["repo"].as_str().map(PathBuf::from));
            if let Some(repo) = repo {
                usage.protect_path(&base.join(repo).join(path));
            }
        }
        return snail::query_count::run(
            &input,
            &base,
            workdir,
            cli.repo.as_deref(),
            cli.report.as_deref(),
            cli.pg_url.as_deref(),
            pg_options,
        );
    }
    let mut parsed = manifest::parse_with_base(&input, &base);
    if let Ok(parsed) = &mut parsed
        && let Some(repo) = &cli.repo
    {
        parsed.manifest.repo = Some(repo.clone());
    }
    if let Ok(parsed) = &parsed
        && let Some(repo) = &parsed.manifest.repo
    {
        snail::execution::reject_repo_overlap(workdir, repo)?;
    }
    let workspace = Workspace::create(workdir)?;
    let mut parsed = parsed?;
    usage.manifest_hash = Some(parsed.hash.clone());
    usage.language = match parsed.manifest.language.as_str() {
        "ts" => Some("ts"),
        "js" => Some("js"),
        "sql" => Some("sql"),
        _ => None,
    };
    snail::known_fixes::generate(&mut parsed, cli.known_fixes);
    usage.candidate_count = parsed.manifest.candidates.len();
    workspace.validate_report_path(cli.report.as_deref())?;
    workspace.protect_code_files(cli.report.as_deref(), &parsed.code_files)?;
    if !parsed.manifest.workload.is_empty() {
        workspace.protect_workload_outputs(cli.report.as_deref(), &parsed.code_files)?;
    }
    if matches!(cli.emit, Emit::Patch) {
        snail::patch::validate(&parsed)?;
        workspace.validate_patch_path(cli.report.as_deref())?;
        workspace.protect_code_files(
            Some(std::path::Path::new("winner.patch")),
            &parsed.code_files,
        )?;
        snail::patch::clear_output(&workspace)?;
    }
    let context = snail::cache::Context {
        workspace: &workspace,
        options: snail::cache::Options {
            disabled: cli.no_cache,
            clear: cli.clear_cache,
            timings: cli.cache_timings,
        },
        start,
    };
    if cli.clear_cache {
        snail::cache::clear(&workspace);
    }
    let (report, trace) = snail::timing_trace::collect(cli.timing_trace, || {
        snail::workload::evaluate_cached(
            &mut parsed,
            cli.mode,
            cli.pg_url.as_deref(),
            pg_options,
            &context,
        )
    });
    let mut report = report?;
    report.timing_trace = trace;
    snail::sql::check_interrupted()?;
    report.total_wall_ms = start.elapsed().as_secs_f64() * 1000.;
    if matches!(cli.mode, Mode::Quick)
        && (std::time::Instant::now() >= context.deadline(cli.mode) || report.quick_budget_reached)
    {
        report.quick_budget_reached = true;
        if !report.original_measurements.post_timing_checks_passed
            && report.decision.reason != "original_not_repeatable"
        {
            report.decision = snail::selection::Decision::original(
                "quick budget reached: correctness checks incomplete; original retained",
            );
        }
    }
    report.validate_runtime_sources()?;
    let mut report_document = serde_json::to_vec_pretty(&report)
        .map_err(|e| Error::internal("cannot serialize report", e))?;
    report_document.push(b'\n');
    usage.win = report.decision.winner != "original";
    let winner = report.decision.winner.clone();
    let summary = report.summary_text();
    let guidance = report.guidance_text();
    drop(report);
    snail::sql::check_interrupted()?;
    let code = parsed
        .manifest
        .candidates
        .iter()
        .find(|candidate| candidate.id == winner)
        .map(|candidate| candidate.code.as_str())
        .unwrap_or(&parsed.manifest.original.code);
    if matches!(cli.emit, Emit::Patch)
        && let Err(error) = snail::patch::emit(
            &parsed,
            &winner,
            code,
            &workspace,
            cli.report.as_deref(),
            &report_document,
        )
    {
        usage.win = false;
        return Err(error);
    }
    workspace.write_document(cli.report.as_deref(), &report_document)?;
    io::stdout()
        .lock()
        .write_all(snail::stdout_code(code).as_bytes())
        .map_err(|e| Error::internal("cannot write stdout", e))?;
    if let Some(guidance) = guidance {
        let _ = writeln!(io::stderr().lock(), "{guidance}");
    }
    if let Some(configured) = parsed.manifest.configured_request_timeout_ms()
        && matches!(cli.mode, Mode::Quick)
        && configured > snail::manifest::QUICK_BUDGET_MS
    {
        let _ = writeln!(
            io::stderr().lock(),
            "snail: note: limits.request_timeout_ms={configured} exceeds the {} ms quick budget; quick mode used {} ms (precise mode uses {configured} ms)",
            snail::manifest::QUICK_BUDGET_MS,
            parsed.manifest.request_timeout_ms(cli.mode),
        );
    }
    if let Some(summary) = summary {
        let _ = writeln!(io::stderr().lock(), "{summary}");
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    if let Some(code) = snail::sqlite::worker_dispatch() {
        return std::process::ExitCode::from(code);
    }
    if let Some(code) = snail::python::worker_dispatch() {
        return std::process::ExitCode::from(code);
    }
    let start = std::time::Instant::now();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            return match error.print() {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(e) => fail(Error::internal("cannot write help/version", e)),
            };
        }
        Err(error) => {
            let rendered = error.to_string();
            let message = rendered
                .lines()
                .take_while(|line| !line.is_empty())
                .flat_map(str::split_whitespace)
                .collect::<Vec<_>>()
                .join(" ");
            return fail(Error::new(
                ExitCode::Usage,
                message.trim_start_matches("error: "),
            ));
        }
    };
    let mode = match cli.command {
        Some(Commands::Doctor { .. } | Commands::DoctorPg) => "doctor",
        Some(Commands::PgTemplate { .. }) => "pg-template",
        Some(Commands::Init { .. }) => "init",
        None => match cli.mode {
            Mode::Quick => "quick",
            Mode::Precise => "precise",
        },
    };
    let mut usage = snail::usage::Usage::new(mode);
    let result = run(&cli, start, &mut usage);
    usage.finish(
        cli.no_usage_log,
        start,
        result.as_ref().err().map_or(0, |e| e.code as u8),
    );
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => fail(error),
    }
}

fn fail(error: Error) -> std::process::ExitCode {
    eprintln!("snail: {error}");
    std::process::ExitCode::from(error.code as u8)
}
