//! The command-line surface, defined with clap's derive API.
//!
//! Doc comments on these types and fields are the user-facing `--help` text, so they
//! are written for the person at the terminal, not just the compiler.

use clap::{Parser, Subcommand};

/// A CLI agent harness for an Anthropic-compatible Messages API.
///
/// Point `clank` at an endpoint with `ANTHROPIC_API_KEY` (and optionally
/// `ANTHROPIC_BASE_URL`), then give it a task. Run `clank doctor` to see the resolved
/// configuration.
///
/// The first line above is the short (`-h`) summary; this whole block is the long
/// (`--help`) description; clap derives both from this doc comment.
#[derive(Debug, Parser)]
#[command(name = "clank", version)]
pub struct Cli {
    /// Print verbose diagnostics, including full error chains.
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Approve every tool call without asking: map every `ask` in the approval policy to
    /// `allow`. Applies to `clank run` and the TUI. Use only when you trust the task: a
    /// `shell` call runs with your full privileges and is not sandboxed.
    #[arg(long, global = true)]
    pub approve_all: bool,

    /// Attach the TUI to a running `clank serve` at this URL instead of a local agent.
    ///
    /// With no subcommand and `--server http://host:port`, the TUI lists the server's
    /// sessions in its startup picker, streams a chosen session's transcript over SSE
    /// (replay then live), and posts your prompts to the server, so several TUIs can share
    /// one server. No local API key is needed (the server holds it). Ignored by the other
    /// subcommands.
    #[arg(long, global = true, value_name = "URL")]
    pub server: Option<String>,

    /// The subcommand to run. With none, `clank` opens the interactive TUI (or, when built
    /// without the `tui` feature, prints a hint to use `clank run`).
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// The subcommands `clank` understands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Print the resolved configuration and environment for troubleshooting.
    Doctor {
        /// Emit the report as a single JSON object instead of formatted text.
        #[arg(long)]
        json: bool,
    },

    /// Run a single task headlessly: send the prompt, execute the tools the model asks
    /// for, and print the final answer.
    ///
    /// Progress (tool calls, interim notes) goes to stderr; the final answer goes to
    /// stdout, so `clank run --prompt … > answer.txt` captures just the answer. With
    /// `--json`, one JSON object per event is written to stdout instead (jsonl).
    ///
    /// Each run is recorded to a resumable session under the state directory. Pass
    /// `--resume <id>` (see `clank sessions list`) to continue an earlier session: the prior
    /// conversation is loaded, the new prompt appended, and the same session's history
    /// updated in place.
    Run {
        /// The task for the agent to perform.
        #[arg(long)]
        prompt: String,

        /// Resume the session with this id, continuing (and updating) its history.
        #[arg(long)]
        resume: Option<String>,

        /// Override the default system prompt.
        #[arg(long)]
        system: Option<String>,

        /// Maximum model calls before the loop aborts, guarding against a runaway agent.
        #[arg(long, default_value_t = crate::agent::DEFAULT_MAX_TURNS)]
        max_turns: usize,

        /// Emit one JSON object per event on stdout (jsonl) instead of human-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Inspect saved sessions.
    Sessions {
        /// What to do with sessions.
        #[command(subcommand)]
        command: SessionsCommand,
    },

    /// Run an HTTP/SSE server that owns sessions and runs loops, so multiple TUIs can attach
    /// to it (with `clank --server <url>`).
    ///
    /// Sessions persist to the state directory exactly as a local run. There is **no auth
    /// and no TLS**: bind localhost (the default) and treat it as a single-user dev tool.
    /// Approval is **not** interactive over the wire: `shell`/`script` are denied unless the
    /// server is started with `--approve-all`. Only present when built with the `server`
    /// feature.
    #[cfg(feature = "server")]
    Serve {
        /// The address to bind. Localhost by default; do not expose it to a network (no auth).
        #[arg(long, default_value = "127.0.0.1:7878")]
        addr: std::net::SocketAddr,
    },
}

/// The `clank sessions` subcommands.
#[derive(Debug, Subcommand)]
pub enum SessionsCommand {
    /// List saved sessions, newest first: id, last-updated time, turn count, and title.
    List {
        /// Emit the sessions as a JSON array instead of a formatted table.
        #[arg(long)]
        json: bool,
    },
}

/// Parse the process arguments into a [`Cli`], returning clap's error (which carries
/// its own exit code and rendered message) on failure, `--help`, or `--version`.
pub fn parse() -> Result<Cli, clap::Error> {
    Cli::try_parse()
}
