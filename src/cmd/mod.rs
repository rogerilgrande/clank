//! Subcommand implementations: one module per `clank` subcommand.
//!
//! Each exposes `pub async fn run(...) -> anyhow::Result<()>`; the shell in
//! [`crate::run`] dispatches to them and renders any error uniformly.

pub mod doctor;
pub mod run;
#[cfg(feature = "server")]
pub mod serve;
pub mod sessions;
#[cfg(feature = "tui")]
pub mod tui;
