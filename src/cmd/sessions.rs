//! `clank sessions list`: enumerate saved, resumable sessions.
//!
//! A read command with a `--json` twin (per `AGENTS.md`, so an agent can script it): the
//! human form prints an aligned table, the JSON form emits an array of
//! [`crate::session::SessionMeta`]. Both list newest-first, matching the TUI resume picker's
//! order and the id `clank run --resume <id>` expects.

use anyhow::{Context as _, Result};

use crate::config::Config;
use crate::session::{self, format_unix};
use crate::ui;

/// List saved sessions: a table by default, or a JSON array of `SessionMeta` with `--json`.
#[tracing::instrument(skip(config))]
pub async fn list(config: &Config, json: bool) -> Result<()> {
    let sessions = session::list_sessions(&config.state_dir);

    if json {
        let value = serde_json::to_value(&sessions).context("serializing the session list")?;
        ui::json(&value);
        return Ok(());
    }

    if sessions.is_empty() {
        ui::out("no saved sessions yet; run `clank run --prompt …` or the TUI to start one");
        return Ok(());
    }

    // A fixed-width table: id and updated timestamp are bounded, so a simple left-pad keeps
    // the columns aligned without a table dependency.
    ui::out(&format!(
        "{:<28}  {:<20}  {:>5}  {}",
        "ID", "UPDATED", "TURNS", "TITLE"
    ));
    for meta in &sessions {
        ui::out(&format!(
            "{:<28}  {:<20}  {:>5}  {}",
            meta.id,
            format_unix(meta.updated_at),
            meta.turns,
            meta.title_or_placeholder(),
        ));
    }

    Ok(())
}
