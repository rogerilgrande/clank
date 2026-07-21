#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

//! `clank`: a CLI **agent harness** for an Anthropic-compatible Messages API.
//!
//! Given a prompt and configuration (base URL + API key), `clank` runs an iterative
//! tool-use loop: send the conversation, execute the tools the model requests
//! in-process, feed the results back, and repeat until the model is done. It grows a
//! terminal UI, resumable sessions, file/shell/script tools, and subagents.
//!
//! # Layout
//!
//! Thin binary, fat library: the binary crate is a few lines calling [`run`];
//! everything testable lives here. The module map:
//!
//! - [`agent`]: the iterative tool-use loop, its event stream, and the loop's error type.
//! - [`api`]: Messages API wire types, error taxonomy, and the model client.
//! - [`approval`]: the allow/ask/deny gate consulted before every tool dispatch.
//! - [`cli`]: the clap command-line surface.
//! - [`cmd`]: one module per subcommand.
//! - [`config`]: configuration and secrets resolved from the environment.
//! - [`engine`]: the pure decision core mapping a model response to the loop's next step.
//! - [`errors`]: error rendering and the process exit-code scheme.
//! - [`session`]: durable, resumable sessions: the append-only history log and its replay.
//! - [`tools`]: the tool trait, registry, and the filesystem tools.
//! - [`tracing_init`]: file-based logging setup.
//! - `tui`: the terminal UI (behind the default-on `tui` feature; the no-subcommand default).
//! - [`ui`]: the single output surface (the only module that prints).
//!
//! # Streams
//!
//! stdout is reserved for program output, stderr for errors and hints, and logs go to
//! a file under the state directory, never to stdout or stderr in the normal path.

use std::process::ExitCode;

use anyhow::Context as _;

use crate::cli::{Cli, Commands, SessionsCommand};
use crate::config::Config;

pub mod agent;
pub mod api;
pub mod approval;
pub mod cli;
pub mod cmd;
pub mod config;
pub mod engine;
pub mod errors;
#[cfg(feature = "server")]
pub mod server;
pub mod session;
pub mod tools;
pub mod tracing_init;
#[cfg(feature = "tui")]
pub mod tui;
pub mod ui;

/// Parse the CLI, dispatch the requested command, and funnel every failure through
/// [`errors::display_error`], returning the mapped process exit code.
///
/// This is the whole application shell: argument parsing errors (and `--help` /
/// `--version`) are handled by clap and reported with clap's own exit codes; runtime
/// failures are rendered once here with a cause chain and an actionable hint.
pub async fn run() -> ExitCode {
    let cli = match cli::parse() {
        Ok(cli) => cli,
        Err(err) => return errors::report_clap(err),
    };

    let verbose = cli.verbose;
    match dispatch(cli).await {
        Ok(()) => ExitCode::from(errors::EXIT_OK),
        Err(err) => {
            errors::display_error(&err, verbose);
            errors::exit_code_for(&err)
        }
    }
}

/// Resolve configuration, initialize logging, and run the selected command.
///
/// With no subcommand, launch the default interface (the TUI); see [`default_interface`].
async fn dispatch(cli: Cli) -> anyhow::Result<()> {
    let approve_all = cli.approve_all;
    let Some(command) = cli.command else {
        return default_interface(cli.verbose, approve_all, cli.server).await;
    };

    let config = Config::from_env().context("resolving configuration from the environment")?;
    tracing_init::init(&config, cli.verbose);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "clank starting");

    match command {
        Commands::Doctor { json } => cmd::doctor::run(&config, json).await,
        Commands::Run {
            prompt,
            resume,
            system,
            max_turns,
            json,
        } => {
            cmd::run::run(
                &config,
                &prompt,
                resume,
                system,
                max_turns,
                json,
                approve_all,
            )
            .await
        }
        Commands::Sessions { command } => match command {
            SessionsCommand::List { json } => cmd::sessions::list(&config, json).await,
        },
        #[cfg(feature = "server")]
        Commands::Serve { addr } => cmd::serve::run(&config, addr, approve_all).await,
    }
}

/// The no-subcommand default: launch the TUI, or explain it was compiled out.
///
/// With the (default-on) `tui` feature, this resolves configuration, initializes logging,
/// and hands off to [`cmd::tui`]. Without it, no-args cannot do anything useful, so it
/// returns [`errors::FeatureDisabled`], a usage error (exit 2) with a hint pointing at
/// `clank run`.
#[cfg(feature = "tui")]
async fn default_interface(
    verbose: bool,
    approve_all: bool,
    server: Option<String>,
) -> anyhow::Result<()> {
    let config = Config::from_env().context("resolving configuration from the environment")?;
    tracing_init::init(&config, verbose);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "clank starting (tui)");
    cmd::tui::run(&config, approve_all, server).await
}

/// The no-subcommand default when the crate was built `--no-default-features`.
#[cfg(not(feature = "tui"))]
async fn default_interface(
    _verbose: bool,
    _approve_all: bool,
    _server: Option<String>,
) -> anyhow::Result<()> {
    Err(errors::FeatureDisabled.into())
}
