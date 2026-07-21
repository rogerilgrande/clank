//! Logging setup: `tracing` writes to a file under the state directory, never to
//! stdout or stderr in the normal path.
//!
//! The level comes from `CLANK_LOG_LEVEL` (an [`EnvFilter`] directive, default `info`,
//! or `debug` under `--verbose`). The path is `CLANK_LOG` if set, else
//! `<state_dir>/clank.log`. If the file cannot be opened, logging falls back to stderr
//! at `warn` and the program continues; logging is best-effort and never fatal.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Context as _;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;

use crate::config::{Config, ConfigError, SystemEnv, env_str};

/// Resolve the log file path: `CLANK_LOG` if set, else `<state_dir>/clank.log`.
pub fn log_path(state_dir: &Path) -> Result<PathBuf, ConfigError> {
    Ok(match env_str(&SystemEnv, "CLANK_LOG")? {
        Some(path) => PathBuf::from(path),
        None => state_dir.join("clank.log"),
    })
}

/// Initialize the global tracing subscriber. Best-effort and idempotent-safe: a second
/// call, or a failure to install, is silently ignored so it never aborts a run.
pub fn init(config: &Config, verbose: bool) {
    match open_log_file(config) {
        Ok(file) => {
            let default = if verbose {
                LevelFilter::DEBUG
            } else {
                LevelFilter::INFO
            };
            install(filter(default), Mutex::new(file));
        }
        Err(error) => {
            // The degraded stderr path is fixed at `warn` and deliberately ignores
            // `CLANK_LOG_LEVEL`: when the file sink is gone, stderr is a fallback, not a
            // firehose, so a `debug`/`trace` setting must not flood it.
            if install(EnvFilter::new("warn"), std::io::stderr) {
                tracing::warn!(error = %error, "could not open log file; logging to stderr");
            }
        }
    }
}

/// Build an [`EnvFilter`] for the primary file sink from `CLANK_LOG_LEVEL`, falling
/// back to `default` when unset and ignoring (rather than rejecting) a malformed
/// directive.
fn filter(default: LevelFilter) -> EnvFilter {
    EnvFilter::builder()
        .with_default_directive(default.into())
        .with_env_var("CLANK_LOG_LEVEL")
        .from_env_lossy()
}

/// Install a `fmt` subscriber (ANSI off) writing through `writer`. Returns whether it
/// became the global default.
fn install<W>(filter: EnvFilter, writer: W) -> bool
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(filter)
        .with_writer(writer)
        .try_init()
        .is_ok()
}

/// Open (creating parent directories) the append-mode log file for this run.
fn open_log_file(config: &Config) -> anyhow::Result<std::fs::File> {
    let path = log_path(&config.state_dir)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating log directory {}", parent.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening log file {}", path.display()))
}
