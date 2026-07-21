#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

//! `clankster`: the dev-only YAML e2e harness for the `clank` binary.
//!
//! `clankster` drives the **compiled `clank` binary** through full multi-turn agent loops
//! hermetically: no real network (a scripted stub Messages API server stands in), and no
//! real home directory (each run uses a throwaway temp `HOME` and project dir with the
//! ambient `CLANK_*`/`ANTHROPIC_*` environment scrubbed). It is the project's e2e test tier,
//! wired into `just ci`.
//!
//! It reuses the `clank` library only for `clank::api::types`, to build stub responses with
//! the exact wire shapes clank parses; it never touches clank's loop or tool internals,
//! because it tests the binary from the outside.
//!
//! Being a test tool, `clankster` prints freely (it is not the product), but it never
//! panics: a broken fixture becomes a readable failing step.
//!
//! # Usage
//!
//! ```text
//! clankster run <dir-or-file> [-j N] [-v]     # run scripts (parallel; -j 1 serial)
//! clankster validate <dir-or-file> [-v]       # parse + sanity-check, without executing
//! ```

mod expect;
mod runner;
mod script;
mod stub;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// The `clankster` command-line surface.
#[derive(Debug, Parser)]
#[command(
    name = "clankster",
    version,
    about = "YAML e2e harness for the compiled clank binary (dev-only)."
)]
struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    command: Command,
}

/// The subcommands `clankster` understands.
#[derive(Debug, Subcommand)]
enum Command {
    /// Run e2e scripts against the compiled `clank` binary and report per-step results.
    Run {
        /// A script file or a directory of scripts (searched recursively for `*.yaml`).
        target: PathBuf,
        /// Number of scripts to run concurrently; `-j 1` runs them serially.
        #[arg(short = 'j', long)]
        jobs: Option<usize>,
        /// Print per-step detail (argv, exit code, request count).
        #[arg(short, long)]
        verbose: bool,
    },
    /// Parse and sanity-check scripts without executing them, one line per script.
    Validate {
        /// A script file or a directory of scripts (searched recursively for `*.yaml`).
        target: PathBuf,
        /// Print per-script detail (model-turn and step counts).
        #[arg(short, long)]
        verbose: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let outcome = match cli.command {
        Command::Run {
            target,
            jobs,
            verbose,
        } => runner::run(&target, jobs, verbose),
        Command::Validate { target, verbose } => runner::validate(&target, verbose),
    };

    match outcome {
        // Every step passed / every script validated.
        Ok(true) => ExitCode::SUCCESS,
        // The harness ran fine but some step failed (or some script did not validate).
        Ok(false) => ExitCode::from(1),
        // The harness itself could not proceed (bad target, missing clank binary, …).
        Err(err) => {
            eprintln!("clankster: {err:#}");
            ExitCode::from(2)
        }
    }
}
