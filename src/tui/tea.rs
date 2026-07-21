//! The Elm Architecture (TEA) seam for the TUI.
//!
//! A [`Component`] is a self-contained piece of UI with three pure-ish operations:
//! map a key to an optional message ([`Component::handle_key`]), fold a message into
//! new state and return an [`Action`] for the runtime ([`Component::update`]), and render
//! current state into a frame ([`Component::view`]). Key handling and state transitions
//! are decoupled from the terminal, which is exactly what lets the transitions be unit
//! tested without a real terminal and the frames be rendered against ratatui's
//! `TestBackend`.
//!
//! This piece has a single component ([`crate::tui::app::App`]); the trait exists as the
//! seam later pieces (a confirm dialog, a session picker) slot into.

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::Rect;

use crate::session::SessionId;

/// The session the startup picker chose: start fresh, or resume an existing one.
///
/// The runtime turns a choice into a live session via a
/// [`crate::tui::app::SessionLauncher`], so the `App` names neither the agent nor the model
/// client, only which session to run.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionChoice {
    /// Start a brand-new session.
    New,
    /// Resume the session with this id, replaying its prior transcript.
    Resume(SessionId),
}

/// The result of a [`Component::update`]: what the runtime should do next.
///
/// [`Component::update`] returns state-only outcomes ([`Action::None`], [`Action::Redraw`])
/// and effect requests ([`Action::Quit`], [`Action::SubmitPrompt`], [`Action::ChooseSession`])
/// the event loop performs; the component never touches the agent channel or the terminal
/// directly. Later pieces extend this enum (e.g. answering an approval request).
#[derive(Debug)]
pub enum Action {
    /// Nothing changed that the runtime must act on.
    None,
    /// The user asked to quit; the event loop should exit and restore the terminal.
    Quit,
    /// State changed; re-render. (The loop redraws every iteration anyway, so this is a
    /// semantic marker rather than a strict requirement.)
    Redraw,
    /// Submit this prompt to the agent. The component has already recorded it and flipped
    /// its busy flag; the runtime hands the text to the [`crate::tui::app::AgentHandle`].
    SubmitPrompt(String),
    /// The startup picker chose a session; the runtime launches (or resumes) it and installs
    /// the resulting agent handle.
    ChooseSession(SessionChoice),
}

/// A testable unit of TUI behavior: key handling, state transition, and rendering.
pub trait Component {
    /// The component's message type: the closed set of things that can change its state.
    type Msg;

    /// Map a key event to a message, or `None` to ignore the key. Takes `&self` because
    /// the mapping can depend on current state (for example, `?` opens help only when the
    /// input line is empty, and is otherwise a literal character).
    fn handle_key(&self, key: KeyEvent) -> Option<Self::Msg>;

    /// Apply a message to the component's state and return the [`Action`] the runtime
    /// should take. This is the whole state transition and is unit tested directly.
    fn update(&mut self, msg: Self::Msg) -> Action;

    /// Render the component's current state into `area` of `frame`. Pure with respect to
    /// state (`&self`), so a `TestBackend` render is a faithful snapshot of the model.
    fn view(&self, frame: &mut Frame, area: Rect);
}
