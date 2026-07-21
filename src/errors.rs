//! Error rendering and the process exit-code scheme.
//!
//! A single [`display_error`] walks an [`anyhow::Error`]'s cause chain, surfaces the
//! first actionable `hint:` found by downcasting to a subsystem error type, and gates
//! the full `Debug` representation behind `--verbose`. [`exit_code_for`] maps the same
//! chain to an exit code so the shell in [`crate::run`] stays tiny.

use std::process::ExitCode;

use thiserror::Error;

use crate::config::ConfigError;
use crate::ui;

/// A mode was requested that this build does not include.
///
/// The only case today: `clank` with no subcommand launches the TUI, but the crate was
/// built `--no-default-features` (no `tui`). It maps to [`EXIT_USAGE`] (invoking a mode
/// that isn't compiled in is a usage error, like an unknown subcommand) and carries a hint
/// pointing at the headless path. It is a `pub` seam so it stays live API even in the
/// default build where it is never constructed.
#[derive(Debug, Error)]
#[error("clank was built without the `tui` feature, so there is no interface to launch")]
pub struct FeatureDisabled;

impl FeatureDisabled {
    /// A one-line hint pointing at the still-available headless command.
    pub fn help(&self) -> Option<String> {
        Some(
            "run a task headlessly with `clank run --prompt …`, or rebuild with the default \
             `tui` feature"
                .to_string(),
        )
    }
}

/// Success.
pub const EXIT_OK: u8 = 0;
/// A runtime failure (I/O, API, tool execution): the catch-all non-config error.
pub const EXIT_RUNTIME: u8 = 1;
/// A CLI usage error. Matches clap's own convention; clap emits this itself.
pub const EXIT_USAGE: u8 = 2;
/// A configuration or authentication problem (bad/missing key, malformed env var).
pub const EXIT_CONFIG: u8 = 3;

/// Render an error to stderr and, in `--verbose` mode, its full debug chain.
pub fn display_error(err: &anyhow::Error, verbose: bool) {
    ui::err(&render_error(err, verbose));
}

/// Print a clap parse result (a usage error, or `--help` / `--version` output) and
/// return the matching exit code.
///
/// clap already writes help and version to stdout and usage errors to stderr, and
/// carries the correct code (`0` for help/version, [`EXIT_USAGE`] for real errors).
pub fn report_clap(err: clap::Error) -> ExitCode {
    let code = u8::try_from(err.exit_code()).unwrap_or(EXIT_USAGE);
    let _ = err.print();
    ExitCode::from(code)
}

/// Map an error to its process exit code by downcasting through the cause chain: a
/// [`ConfigError`] anywhere in the chain is [`EXIT_CONFIG`], everything else is
/// [`EXIT_RUNTIME`].
pub fn exit_code_for(err: &anyhow::Error) -> ExitCode {
    for cause in err.chain() {
        if cause.downcast_ref::<FeatureDisabled>().is_some() {
            return ExitCode::from(EXIT_USAGE);
        }
        if cause.downcast_ref::<ConfigError>().is_some() {
            return ExitCode::from(EXIT_CONFIG);
        }
    }
    ExitCode::from(EXIT_RUNTIME)
}

/// Build the rendered error report: the root message, a numbered `caused by` chain,
/// the first hint found in the chain, and either the full `Debug` (verbose) or a note
/// pointing at `--verbose`.
fn render_error(err: &anyhow::Error, verbose: bool) -> String {
    let mut lines = vec![format!("error: {err}")];

    let mut causes = err.chain().skip(1).peekable();
    if causes.peek().is_some() {
        lines.push("caused by:".to_string());
        for (i, cause) in causes.enumerate() {
            lines.push(format!("  {i}: {cause}"));
        }
    }

    if let Some(hint) = first_hint(err) {
        lines.push(format!("hint: {hint}"));
    }

    if verbose {
        lines.push(format!("{err:?}"));
    } else {
        lines.push("run with --verbose for the full error detail".to_string());
    }

    lines.join("\n")
}

/// Walk the cause chain for the first subsystem error that offers a hint.
///
/// New subsystems add a `downcast_ref` arm here as they land; the arms are tried in order,
/// and each subsystem error owns its own `help()`.
fn first_hint(err: &anyhow::Error) -> Option<String> {
    err.chain().find_map(|cause| {
        if let Some(hint) = cause
            .downcast_ref::<FeatureDisabled>()
            .and_then(FeatureDisabled::help)
        {
            return Some(hint);
        }
        if let Some(hint) = cause
            .downcast_ref::<ConfigError>()
            .and_then(ConfigError::help)
        {
            return Some(hint);
        }
        if let Some(hint) = cause
            .downcast_ref::<crate::api::error::ApiError>()
            .and_then(crate::api::error::ApiError::help)
        {
            return Some(hint);
        }
        if let Some(hint) = cause
            .downcast_ref::<crate::agent::AgentError>()
            .and_then(crate::agent::AgentError::help)
        {
            return Some(hint);
        }
        if let Some(hint) = cause
            .downcast_ref::<crate::session::SessionError>()
            .and_then(crate::session::SessionError::help)
        {
            return Some(hint);
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surfaces_config_hint_with_cause_chain() {
        let err = anyhow::Error::new(ConfigError::MissingApiKey)
            .context("resolving configuration from the environment");
        let rendered = render_error(&err, false);

        assert!(rendered.starts_with("error: resolving configuration from the environment"));
        assert!(rendered.contains("caused by:"));
        assert!(rendered.contains("ANTHROPIC_API_KEY is not set"));
        assert!(rendered.contains("hint: set ANTHROPIC_API_KEY"));
        assert!(rendered.contains("run with --verbose"));
        // The secret newtype's name must never appear in a rendered error.
        assert!(!rendered.contains("ApiKey"));
    }

    #[test]
    fn surfaces_api_error_hint() {
        // An ApiError anywhere in the chain contributes its status-appropriate hint.
        let err = anyhow::Error::new(crate::api::error::ApiError::Http {
            status: 401,
            error_type: None,
            message: "invalid x-api-key".into(),
            request_id: None,
            retry_after: None,
        })
        .context("calling the model on turn 1");
        let rendered = render_error(&err, false);
        assert!(rendered.contains("hint:"));
        assert!(rendered.contains("ANTHROPIC_API_KEY"));
        // An API error is a runtime failure, not a config one.
        assert_eq!(
            format!("{:?}", exit_code_for(&err)),
            format!("{:?}", ExitCode::from(EXIT_RUNTIME))
        );
    }

    #[test]
    fn surfaces_agent_max_turns_hint() {
        let err = anyhow::Error::new(crate::agent::AgentError::MaxTurnsExceeded { max_turns: 50 });
        let rendered = render_error(&err, false);
        assert!(rendered.contains("hint:"));
        assert!(rendered.contains("--max-turns"));
    }

    #[test]
    fn no_hint_line_for_plain_errors() {
        let err = anyhow::anyhow!("something generic broke");
        let rendered = render_error(&err, false);
        assert!(!rendered.contains("hint:"));
        assert!(!rendered.contains("caused by:"));
    }

    #[test]
    fn feature_disabled_maps_to_exit_two_with_hint() {
        let err = anyhow::Error::new(FeatureDisabled);
        let rendered = render_error(&err, false);
        assert!(rendered.contains("without the `tui` feature"));
        assert!(rendered.contains("hint: run a task headlessly with `clank run"));
        assert_eq!(
            format!("{:?}", exit_code_for(&err)),
            format!("{:?}", ExitCode::from(EXIT_USAGE))
        );
    }

    #[test]
    fn config_error_maps_to_exit_three() {
        let err = anyhow::Error::new(ConfigError::MissingApiKey).context("wrapper");
        assert_eq!(
            format!("{:?}", exit_code_for(&err)),
            format!("{:?}", ExitCode::from(EXIT_CONFIG))
        );
    }

    #[test]
    fn other_error_maps_to_exit_one() {
        let err = anyhow::anyhow!("boom");
        assert_eq!(
            format!("{:?}", exit_code_for(&err)),
            format!("{:?}", ExitCode::from(EXIT_RUNTIME))
        );
    }
}
