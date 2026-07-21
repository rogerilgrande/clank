//! The terminal UI: lifecycle, terminal safety, and the TEA event loop.
//!
//! This module owns the delicate part: putting the terminal into raw mode and the
//! alternate screen, and *always* putting it back, on every exit path including a panic.
//! The rules it follows, in order of importance:
//!
//! 1. `restore_terminal` is idempotent and best-effort: it disables raw mode, leaves the
//!    alternate screen, and shows the cursor, ignoring every error. It is safe to call even
//!    if setup never fully ran.
//! 2. A **panic hook** installed *before* setup calls `restore_terminal` and then
//!    delegates to the previous hook, so a panic anywhere (this task or a background one)
//!    still hands the user back a working shell before the backtrace prints. It is
//!    uninstalled once the TUI is done.
//! 3. Setup and the run loop execute inside an immediately-awaited async block, so **every
//!    `?` early-return still reaches the unconditional `restore_terminal` after it**;
//!    the closure-scoped restore is what makes terminal cleanup independent of how the run
//!    ended.
//!
//! The TUI talks to the agent only through an [`app::AgentHandle`]; it never calls the loop
//! or the model client directly, and it never prints to stdout while active (ratatui owns
//! the screen; diagnostics go to the log file via `tracing`). Piece 10 swaps a remote
//! handle in behind the same seam without touching any code here.

pub mod app;
pub mod remote;
pub mod tea;

use std::io;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use crossterm::cursor::Show;
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use app::{App, SessionLauncher};

use crate::session::SessionMeta;

/// Return the terminal to its normal state: leave raw mode and the alternate screen and
/// show the cursor.
///
/// Idempotent and best-effort (every step ignores its error), so it is safe to call from a
/// panic hook, after a failed setup, or twice. Getting this wrong leaves the user staring at
/// a dead shell, which is why the errors are deliberately swallowed rather than propagated.
pub(crate) fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
}

/// Launch the TUI, displaying `cwd` and `model` in the header, offering `sessions` in the
/// startup picker, and launching (or resuming) sessions through `launcher`, until the user
/// quits.
///
/// Installs the terminal-restoring panic hook, runs setup+loop inside a restore-guaranteeing
/// scope, then uninstalls the hook. Returns the run's result unchanged; the terminal is
/// restored either way before this returns.
pub async fn run<L: SessionLauncher>(
    cwd: PathBuf,
    model: String,
    sessions: Vec<SessionMeta>,
    launcher: L,
) -> Result<()> {
    // Install the panic hook *before* touching the terminal, so even a panic during setup
    // restores the screen. The previous hook is captured and still invoked afterwards.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        previous_hook(info);
    }));

    let result = setup_and_run(cwd, model, sessions, launcher).await;

    // Uninstall our hook now that the TUI is done (resets to the default hook).
    let _ = std::panic::take_hook();

    result
}

/// Enter raw mode + the alternate screen, run the app, and unconditionally restore.
///
/// The alternate-screen entry, terminal construction, and run all live inside the
/// immediately-awaited async block, so any `?` from them still falls through to the
/// `restore_terminal` that follows; the terminal is left clean whether the run
/// succeeded, errored, or bailed early.
async fn setup_and_run<L: SessionLauncher>(
    cwd: PathBuf,
    model: String,
    sessions: Vec<SessionMeta>,
    launcher: L,
) -> Result<()> {
    enable_raw_mode().context("putting the terminal into raw mode for the TUI")?;

    let result = async {
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen).context("entering the alternate screen")?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend).context("building the ratatui terminal")?;
        App::new(cwd, model, sessions)
            .run(&mut terminal, launcher)
            .await
    }
    .await;

    restore_terminal();
    result
}
