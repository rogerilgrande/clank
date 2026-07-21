//! `clank` with no subcommand: resolve config, wire up the agent, and launch the TUI.
//!
//! This is the default command (a bare `cargo run`). It requires an API key;
//! a missing one is a [`crate::config::ConfigError`] with an exit-3 hint, surfaced before
//! the terminal is ever touched, so we never enter raw mode only to immediately fail.
//!
//! Sessions are the default. Rather than build one [`Agent`] up front, this builds a
//! `LocalSessionLauncher`: the TUI's startup picker chooses a session (new or resumed) and
//! the launcher constructs the recording agent for that choice on demand, so resuming an
//! existing session and starting a fresh one both flow through the same picker without the TUI
//! knowing about the agent or client. It hands the launcher, plus the list of resumable
//! sessions, to [`crate::tui::run`]; piece 10 substitutes a remote launcher here.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};

use crate::agent::{Agent, AgentOptions, DEFAULT_MAX_TURNS, DEFAULT_SUBAGENT_DEPTH};
use crate::api::client::{AnthropicClient, ModelClient};
use crate::approval::ApprovalPolicy;
use crate::config::Config;
use crate::session::{self, SessionDir, SessionId, SessionRecorder, load_conversation};
use crate::tools::{ToolRegistry, default_tools};
use crate::tui::app::{AgentHandle, LaunchedSession, SessionLauncher};
use crate::tui::remote::{RemoteClient, RemoteSessionLauncher, header_label};
use crate::tui::tea::SessionChoice;
use crate::tui::{self};

/// Resolve config, build the session launcher, and run the TUI to completion.
///
/// With `server = Some(url)` the TUI attaches to a remote `clank serve` (`run_remote`, no
/// local API key needed); otherwise it drives a local agent (`run_local`).
#[tracing::instrument(skip(config))]
pub async fn run(config: &Config, approve_all: bool, server: Option<String>) -> Result<()> {
    match server {
        Some(url) => run_remote(&url).await,
        None => run_local(config, approve_all).await,
    }
}

/// Attach the TUI to a remote `clank serve`: list its sessions for the picker, then run the
/// same [`crate::tui::app::App`] against a [`RemoteSessionLauncher`]. No API key is required
/// locally; the server holds it and runs the loops.
async fn run_remote(url: &str) -> Result<()> {
    let client =
        RemoteClient::new(url).with_context(|| format!("connecting to the server at {url}"))?;
    let sessions = client
        .list_sessions()
        .await
        .with_context(|| format!("listing sessions on {url}"))?;
    let cwd = std::env::current_dir().context("determining the working directory")?;
    // The model runs on the server; show the server URL in the header slot instead.
    let header = header_label(&client);
    tui::run(cwd, header, sessions, RemoteSessionLauncher::new(client)).await
}

/// Drive a local, in-process agent (the default TUI). `approve_all` maps every `ask` to
/// `allow`; without it a `shell` call opens a confirm dialog (the approver is installed by
/// [`AgentHandle::local`]).
async fn run_local(config: &Config, approve_all: bool) -> Result<()> {
    let api_key = config
        .require_api_key()
        .context("the clank TUI needs an API key to talk to the model")?;
    let client = AnthropicClient::new(&config.base_url, api_key.clone())
        .context("building the Messages API client")?;
    let cwd = std::env::current_dir().context("determining the working directory")?;

    let launcher = LocalSessionLauncher {
        client: Arc::new(client),
        state_dir: config.state_dir.clone(),
        policy: crate::cmd::run::build_policy(approve_all),
        options: AgentOptions {
            model: config.model.clone(),
            max_tokens: config.max_tokens,
            system: None,
            max_turns: DEFAULT_MAX_TURNS,
            cwd: cwd.clone(),
        },
    };
    let sessions = session::list_sessions(&config.state_dir);

    tui::run(cwd, config.model.clone(), sessions, launcher).await
}

/// The in-process [`SessionLauncher`]: builds a recording [`Agent`] behind a local
/// [`AgentHandle`] for whichever session the picker chose.
struct LocalSessionLauncher {
    /// The shared model client (cheap to `Arc`-clone into each launched agent).
    client: Arc<dyn ModelClient>,
    /// Where sessions live (`CLANK_HOME`).
    state_dir: PathBuf,
    /// The approval policy applied to each launched agent (cloned per launch). The TUI's
    /// approver (which opens the confirm dialog) is installed separately by
    /// [`AgentHandle::local`], since it needs the handle's event channel.
    policy: ApprovalPolicy,
    /// The per-agent settings, cloned for each launch (the tool registry is rebuilt fresh so
    /// each session owns its own).
    options: AgentOptions,
}

impl SessionLauncher for LocalSessionLauncher {
    fn launch(&mut self, choice: SessionChoice) -> Result<LaunchedSession> {
        let registry: ToolRegistry = default_tools().into_iter().collect();
        match choice {
            SessionChoice::New => {
                let id = SessionId::generate();
                let recorder =
                    SessionRecorder::create(&self.state_dir, id.clone(), &self.options.model)
                        .with_context(|| format!("creating session {id}"))?;
                let agent = Agent::new(Arc::clone(&self.client), registry, self.options.clone())
                    .with_recorder(recorder)
                    .with_policy(self.policy.clone())
                    .with_subagents(self.state_dir.clone(), DEFAULT_SUBAGENT_DEPTH);
                Ok(LaunchedSession {
                    handle: AgentHandle::local(agent),
                    session_id: id,
                    prior: Vec::new(),
                })
            }
            SessionChoice::Resume(id) => {
                let dir = SessionDir::new(&self.state_dir, &id);
                let conversation = load_conversation(&dir)
                    .with_context(|| format!("loading the conversation for session {id}"))?;
                let recorder =
                    SessionRecorder::resume(&self.state_dir, id.clone(), &self.options.model)
                        .with_context(|| format!("resuming session {id}"))?;
                let agent = Agent::new(Arc::clone(&self.client), registry, self.options.clone())
                    .resume(recorder, conversation.clone())
                    .with_policy(self.policy.clone())
                    .with_subagents(self.state_dir.clone(), DEFAULT_SUBAGENT_DEPTH);
                Ok(LaunchedSession {
                    handle: AgentHandle::local(agent),
                    session_id: id,
                    prior: conversation,
                })
            }
        }
    }
}
