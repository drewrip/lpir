//! `convert`: read input, run the adapter, optionally verify, render, write.

use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;

use lpir::{Plan, duckdb, postgres};

use crate::{Emit, Engine, OutputArgs};

pub fn run(engine: &Engine, out: &OutputArgs, emit: Emit) -> Result<(), Box<dyn Error>> {
    let plan = ingest(engine)?;
    if out.verify
        && let Err(errors) = lpir::verify(&plan)
    {
        for e in errors {
            eprintln!("warning: @{} {:?}: {}", e.node.0, e.kind, e.message);
        }
    }
    let mut text = match emit {
        Emit::Pretty => plan.to_string(),
        Emit::Json if out.compact => serde_json::to_string(&plan)?,
        Emit::Json => serde_json::to_string_pretty(&plan)?,
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    match &out.output {
        Some(path) => {
            fs::write(path, text).map_err(|e| format!("writing {}: {e}", path.display()))?
        }
        None => io::stdout().lock().write_all(text.as_bytes())?,
    }
    Ok(())
}

/// Reads the input and converts it with the engine's adapter.
fn ingest(engine: &Engine) -> Result<Plan, Box<dyn Error>> {
    match engine {
        Engine::Duckdb {
            engine_version,
            input,
            ..
        } => {
            let version = engine_version.ok_or("--engine-version is required")?;
            let json = read_input(input.as_deref())?;
            Ok(duckdb::parse(&json, version)?)
        }
        Engine::Postgres {
            engine_version,
            input,
            ..
        } => {
            let version = engine_version.ok_or("--engine-version is required")?;
            let json = read_input(input.as_deref())?;
            Ok(postgres::parse(&json, version)?)
        }
    }
}

/// Reads `path`, or stdin if `None` or `-`.
fn read_input(path: Option<&Path>) -> Result<String, Box<dyn Error>> {
    match path {
        Some(path) if path != Path::new("-") => {
            Ok(fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?)
        }
        _ => {
            let mut text = String::new();
            io::stdin().read_to_string(&mut text)?;
            Ok(text)
        }
    }
}
