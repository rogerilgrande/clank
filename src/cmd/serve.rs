//! `clank serve`: start the HTTP/SSE server that owns sessions and runs agent loops.
//!
//! Present only with the `server` feature (`clank serve` is absent from a default build). It
//! resolves the API key (a missing one is an exit-3 config error, like every other API-using
//! command), builds one shared [`AnthropicClient`] every session runs against, and hands a
//! [`SessionManager`] to [`crate::server::serve`]. The approval policy is fixed from the flags;
//! there is no approval over the wire (see the module docs and the README).

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context as _, Result};

use crate::api::client::{AnthropicClient, ModelClient};
use crate::config::Config;
use crate::server::{ServerConfig, SessionManager};

/// Resolve config, build the shared client and the session manager, and serve until Ctrl-C.
///
/// `approve_all` fixes the server's approval policy: without it a `shell`/`script` call is
/// denied (headless, no one to ask); with it every `ask` becomes `allow`.
#[tracing::instrument(skip(config))]
pub async fn run(config: &Config, addr: SocketAddr, approve_all: bool) -> Result<()> {
    let api_key = config
        .require_api_key()
        .context("clank serve needs an API key to talk to the model")?;
    // One client, shared by every session (the factory clones this Arc). Sessions still run
    // fully independent loops; they merely share the connection pool.
    let client: Arc<dyn ModelClient> = Arc::new(
        AnthropicClient::new(&config.base_url, api_key.clone())
            .context("building the Messages API client")?,
    );
    let cwd = std::env::current_dir().context("determining the working directory")?;

    let server_config = ServerConfig::new(
        config.state_dir.clone(),
        cwd,
        config.model.clone(),
        config.max_tokens,
        crate::cmd::run::build_policy(approve_all),
    );
    let factory = {
        let client = Arc::clone(&client);
        Arc::new(move || Arc::clone(&client)) as crate::server::ClientFactory
    };
    let manager = Arc::new(SessionManager::new(server_config, factory));

    crate::server::serve(addr, manager).await
}
