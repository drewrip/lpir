//! `lpir-cli`: converts engine plans to the lpir IR.
//!
//! Exit codes: `0` success (including verify warnings), `1` runtime error (I/O, adapter),
//! `2` usage error.

mod convert;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use lpir::duckdb;

#[derive(Parser)]
#[command(version, about)]
enum Cli {
    /// Convert an engine plan to the IR.
    Convert(ConvertArgs),
}

#[derive(Args)]
struct ConvertArgs {
    #[command(subcommand)]
    engine: Engine,
    #[command(flatten)]
    out: OutputArgs,
}

/// The engine whose plan is read.
#[derive(Subcommand)]
enum Engine {
    /// DuckDB `EXPLAIN (FORMAT JSON)` or `EXPLAIN (ANALYZE, FORMAT JSON)` output.
    Duckdb {
        /// Print supported DuckDB versions and exit.
        #[arg(long, exclusive = true)]
        list_versions: bool,
        /// DuckDB version that produced the plan, e.g. 1.5 or v2.0.1.
        #[arg(
            long,
            value_name = "VERSION",
            required_unless_present = "list_versions",
            value_parser = parse_duckdb_version
        )]
        engine_version: Option<duckdb::Version>,
        /// Plan JSON file; `-` or omitted reads stdin.
        input: Option<PathBuf>,
    },
}

#[derive(Args, Default, PartialEq)]
struct OutputArgs {
    /// Write to PATH instead of stdout.
    #[arg(short, long, value_name = "PATH", global = true)]
    output: Option<PathBuf>,
    /// Output format [default: json if PATH ends in .json, else pretty].
    #[arg(long, value_enum, global = true)]
    emit: Option<Emit>,
    /// Emit JSON on one line.
    #[arg(long, global = true)]
    compact: bool,
    /// Check the plan with `lpir::verify` and print failures to stderr as warnings.
    #[arg(long, global = true)]
    verify: bool,
}

/// Output format.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Emit {
    /// The IR's tree rendering.
    Pretty,
    /// The IR serialized as JSON.
    Json,
}

impl OutputArgs {
    /// `--emit`, else inferred from the `-o` extension, else pretty.
    fn emit(&self) -> Emit {
        self.emit.unwrap_or(match &self.output {
            Some(path) if path.extension().is_some_and(|e| e == "json") => Emit::Json,
            _ => Emit::Pretty,
        })
    }
}

fn parse_duckdb_version(s: &str) -> Result<duckdb::Version, String> {
    s.parse().map_err(|e| {
        let supported: Vec<_> = duckdb::Version::ALL.iter().map(|v| v.to_string()).collect();
        format!(
            "{e}; supported: {} (see --list-versions)",
            supported.join(", ")
        )
    })
}

/// Exits with a usage error (code 2).
fn usage_error(message: &str) -> ! {
    Cli::command()
        .error(ErrorKind::ArgumentConflict, message)
        .exit()
}

fn main() -> ExitCode {
    let Cli::Convert(args) = Cli::parse();
    if let Engine::Duckdb {
        list_versions: true,
        ..
    } = args.engine
    {
        // Output flags given before the engine bypass `exclusive`.
        if args.out != OutputArgs::default() {
            usage_error("--list-versions cannot be combined with other arguments");
        }
        for v in duckdb::Version::ALL {
            println!("{v}  (validated against {})", v.validated_against());
        }
        return ExitCode::SUCCESS;
    }
    let emit = args.out.emit();
    if args.out.compact && emit == Emit::Pretty {
        usage_error("--compact requires JSON output (--emit json or an -o path ending in .json)");
    }
    match convert::run(&args.engine, &args.out, emit) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
