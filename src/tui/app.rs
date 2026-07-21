//! The `App` component: transcript state, the `tokio::select!` event loop, and the
//! [`AgentHandle`] seam between the TUI and a running agent.
//!
//! [`App::run`] races three sources with `tokio::select!`: terminal key/resize events from
//! crossterm's async [`EventStream`], [`AgentEvent`]s from the running agent, and Ctrl-C,
//! re-rendering after every state change. Turns run on a background task
//! ([`AgentHandle::local`]) so the UI stays responsive. Progress is turn-based, not
//! token-streamed: each tool call is already a discrete, visible event, so streaming partial
//! text would add machinery without much signal at this scope.
//!
//! The App's whole contract with the agent is [`AgentHandle`]'s two channels (send a prompt,
//! receive [`AgentEvent`]s), so it never touches the loop or client directly and a remote
//! handle drops in behind the same seam.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt as _;
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::Backend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use tokio::sync::{mpsc, oneshot};

use super::tea::{Action, Component, SessionChoice};
use crate::agent::{Agent, AgentError, AgentEvent};
use crate::api::types::{Content, ContentBlock, KnownBlock, MessageParam, Role};
use crate::approval::{ApprovalRequest, Approver, Decision};
use crate::session::{SessionId, SessionMeta};

/// How many prompts may queue before a submit would block. Submits are gated on the busy
/// flag so at most one turn is ever in flight, making this effectively "the current prompt
/// plus a little slack".
const PROMPT_CHANNEL_CAPACITY: usize = 4;
/// How many agent events may buffer before the loop applies backpressure. The UI drains
/// them promptly; a bounded channel keeps a chatty turn from growing memory without bound.
const EVENT_CHANNEL_CAPACITY: usize = 64;
/// How often the spinner advances while a turn is running and no other event arrives, so the
/// UI looks alive during a long model call. Idle (not busy) this timer is disabled.
const SPINNER_TICK: Duration = Duration::from_millis(120);
/// How many transcript lines a PgUp/PgDn moves.
const PAGE_LINES: u16 = 10;

// AgentHandle: the seam between the TUI and a running agent

/// The TUI's whole contract with the agent: send a prompt, receive [`AgentEvent`]s.
///
/// It owns the two channel ends and nothing else, so the TUI cannot reach past it to the
/// loop or the model client. [`AgentHandle::local`] wires it to an in-process [`Agent`];
/// piece 10 adds a remote constructor with the same shape.
pub struct AgentHandle {
    /// Prompts the user submits, delivered to the driving task.
    prompt_tx: mpsc::Sender<String>,
    /// Progress events from the agent, rendered into the transcript.
    events: mpsc::Receiver<AgentEvent>,
}

impl AgentHandle {
    /// Build a handle backed by a background task running `agent` in-process.
    ///
    /// The task pulls prompts off the channel and runs one [`Agent::run_turn`] each,
    /// forwarding its events straight to the UI. The `agent` is moved in, so its conversation
    /// persists across prompts; a second prompt continues the first. The task ends when the
    /// prompt channel closes (the App dropped its sender on quit).
    pub fn local(mut agent: Agent) -> Self {
        let (prompt_tx, prompt_rx) = mpsc::channel(PROMPT_CHANNEL_CAPACITY);
        let (events_tx, events) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        // Install the TUI approver here, where the event channel exists: an `ask` becomes an
        // `ApprovalRequired` event on this same channel, which the App turns into a confirm
        // dialog and answers over the reply oneshot.
        agent.set_approver(Arc::new(TuiApprover::new(events_tx.clone())));
        tokio::spawn(drive_agent(agent, prompt_rx, events_tx));
        Self { prompt_tx, events }
    }

    /// Build a handle from raw channel ends.
    ///
    /// [`AgentHandle`]'s fields are private on purpose (the App must not reach past the handle
    /// to a loop or a client), but the remote implementation (`clank --server`, see
    /// [`crate::tui::remote`]) drives the agent over HTTP rather than an in-process [`Agent`],
    /// so it wires up its own channels (a task that POSTs prompts to the server, and a task
    /// that maps the server's SSE [`crate::session::Event`]s back into [`AgentEvent`]s) and
    /// hands the ends here. The App cannot tell which constructor built the handle; that
    /// obliviousness is the entire point of the seam.
    pub fn from_channels(
        prompt_tx: mpsc::Sender<String>,
        events: mpsc::Receiver<AgentEvent>,
    ) -> Self {
        Self { prompt_tx, events }
    }
}

/// The TUI's [`Approver`]: it turns an `ask` into an [`AgentEvent::ApprovalRequired`] on the
/// agent's event channel and waits for the human's [`Decision`] on a oneshot.
///
/// This is the only place an approval event is ever produced (the loop never emits one). A
/// closed event channel or a dropped reply (the UI shutting down) resolves to a
/// [`Decision::Deny`], never a panic: fail-safe means stop, not proceed.
struct TuiApprover {
    events: mpsc::Sender<AgentEvent>,
}

impl TuiApprover {
    fn new(events: mpsc::Sender<AgentEvent>) -> Self {
        Self { events }
    }
}

#[async_trait::async_trait]
impl Approver for TuiApprover {
    async fn decide(&self, req: &ApprovalRequest) -> Decision {
        let (reply, answer) = oneshot::channel();
        let event = AgentEvent::ApprovalRequired {
            request: req.clone(),
            reply,
        };
        if self.events.send(event).await.is_err() {
            return Decision::Deny {
                reason: "the UI is no longer available to approve this call".to_string(),
            };
        }
        match answer.await {
            Ok(decision) => decision,
            Err(_) => Decision::Deny {
                reason: "the approval prompt was dismissed".to_string(),
            },
        }
    }
}

/// Drive one [`Agent`] from a prompt channel, forwarding progress to an event channel.
///
/// [`Agent::run_turn`] emits an [`AgentEvent::Error`] before it returns for the stop cases it
/// models ([`AgentError`]), but an API/transport failure propagates as a plain error with no
/// event. So on a non-[`AgentError`] failure this synthesizes one terminal `Error` event,
/// guaranteeing the UI always sees a turn end and clears its busy flag: exactly one terminal
/// event per turn, never zero.
async fn drive_agent(
    mut agent: Agent,
    mut prompt_rx: mpsc::Receiver<String>,
    events_tx: mpsc::Sender<AgentEvent>,
) {
    while let Some(prompt) = prompt_rx.recv().await {
        if let Err(err) = agent.run_turn(&prompt, events_tx.clone()).await
            && err.downcast_ref::<AgentError>().is_none()
        {
            // A closed channel here means the UI is already shutting down; drop the event.
            let _ = events_tx.send(AgentEvent::Error(format!("{err:#}"))).await;
        }
    }
    tracing::debug!("agent driver stopping: prompt channel closed");
}

// SessionLauncher: the seam that turns a picker choice into a live session

/// A launched session: the handle driving it plus the prior conversation to render.
///
/// `prior` is empty for a new session and the replayed conversation for a resumed one, so the
/// runtime can render the earlier transcript before the first new prompt.
pub struct LaunchedSession {
    /// The handle the App talks to the agent through.
    pub handle: AgentHandle,
    /// The id of the launched session (shown when resuming).
    pub session_id: SessionId,
    /// The prior conversation to render into the transcript (empty for a new session).
    pub prior: Vec<MessageParam>,
}

/// Builds (or resumes) a session on demand, keeping the App ignorant of the agent and client.
///
/// The startup picker yields a [`SessionChoice`]; the runtime hands it to a launcher, which
/// creates or resumes the session, wires up its recording [`Agent`], and returns a
/// [`LaunchedSession`]. Deferring construction to selection time is what lets "new" and
/// "resume" both flow through the same picker without the App building agents itself, and it
/// is the same seam piece 10 will implement remotely. The single implementation today is
/// `cmd::tui`'s local launcher.
pub trait SessionLauncher {
    /// Launch or resume the chosen session.
    fn launch(&mut self, choice: SessionChoice) -> Result<LaunchedSession>;
}

// App state

/// The overlay/interaction mode.
///
/// `Mode` stays [`Copy`]/[`PartialEq`] (so `self.mode` comparisons and the existing
/// `assert_eq!(mode, …)` tests stay trivial); the confirm dialog's data (the request and the
/// oneshot reply, neither of which is `Copy`) lives beside it in [`App::pending_approval`]
/// rather than inside the [`Mode::Confirm`] variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The normal transcript + input view.
    Normal,
    /// The help overlay is showing; the next key dismisses it.
    Help,
    /// The startup session picker is showing; the user chooses a session (or a new one)
    /// before the transcript becomes interactive.
    SessionPicker,
    /// A tool call is awaiting approval; the confirm overlay is showing (`y` allows, `n`/`Esc`
    /// denies). The request and reply channel are held in [`App::pending_approval`].
    Confirm,
}

/// A tool call awaiting the user's y/n answer in the confirm overlay: what to render, and the
/// channel the decision is sent back on.
struct PendingApproval {
    /// The tool + argv summary the overlay renders.
    request: ApprovalRequest,
    /// The reply channel back to the waiting approver. Dropping it (on quit) denies the call.
    reply: oneshot::Sender<Decision>,
}

/// The lifecycle of a tool call as shown in the transcript.
#[derive(Debug, Clone, Copy)]
enum ToolStatus {
    /// The tool has started but not finished.
    Running,
    /// The tool finished; `is_error` and `duration` come from [`AgentEvent::ToolFinished`].
    Done {
        /// Whether the tool reported an error (a normal, recoverable outcome).
        is_error: bool,
        /// How long the tool took.
        duration: Duration,
    },
    /// The tool was refused by the approval gate and never ran.
    Denied,
}

/// One rendered line-group in the transcript.
enum Entry {
    /// A prompt the user submitted.
    User(String),
    /// Assistant text: interim narration or the final answer.
    Assistant(String),
    /// A tool call, updated in place from running to done.
    Tool {
        /// The `tool_use` id, used to correlate the finish event with this entry.
        id: String,
        /// The tool's name.
        name: String,
        /// A one-line summary of the tool's input.
        summary: String,
        /// Running or done.
        status: ToolStatus,
    },
    /// A neutral, dimmed system note (e.g. the startup hint).
    Info(String),
    /// An error line (a stop reason, an API failure, a failed submit).
    Error(String),
}

/// Messages the [`App`] responds to: keyboard-driven edits plus wrapped agent progress.
#[derive(Debug)]
pub enum Msg {
    /// Append a character to the input buffer.
    Input(char),
    /// Delete the last character of the input buffer.
    Backspace,
    /// Submit the current input buffer as a prompt.
    Submit,
    /// Scroll the transcript up one line.
    ScrollUp,
    /// Scroll the transcript down one line.
    ScrollDown,
    /// Scroll the transcript up one page.
    PageUp,
    /// Scroll the transcript down one page.
    PageDown,
    /// Open or close the help overlay.
    ToggleHelp,
    /// Quit the TUI.
    Quit,
    /// Move the session-picker selection up one row.
    PickerUp,
    /// Move the session-picker selection down one row.
    PickerDown,
    /// Choose the highlighted session-picker row.
    PickerChoose,
    /// Dismiss the session picker, starting a new session.
    PickerCancel,
    /// Allow the tool call awaiting approval in the confirm overlay.
    ApprovalAllow,
    /// Deny the tool call awaiting approval in the confirm overlay.
    ApprovalDeny,
    /// A progress event from the running agent.
    Agent(AgentEvent),
}

/// The root TUI component: a scrolling transcript, an input line, and a status line.
pub struct App {
    /// The working directory, shown in the header.
    cwd: PathBuf,
    /// The model id, shown in the header.
    model: String,
    /// The transcript, oldest first.
    transcript: Vec<Entry>,
    /// The current input buffer (single line).
    input: String,
    /// The overlay mode.
    mode: Mode,
    /// Whether a turn is running; submission is disabled while true.
    busy: bool,
    /// Lines scrolled up from the bottom. `0` pins to the latest (auto-follow); larger
    /// values scroll back into history.
    scroll_from_bottom: u16,
    /// Spinner animation phase.
    spinner: u8,
    /// Resumable sessions offered by the startup picker, newest first.
    sessions: Vec<SessionMeta>,
    /// The highlighted picker row: `0` is "new session", `i+1` is `sessions[i]`.
    picker_selected: usize,
    /// The tool call awaiting a y/n answer, present exactly while `mode == Mode::Confirm`.
    pending_approval: Option<PendingApproval>,
}

impl App {
    /// Build a fresh app for `cwd` and `model`, offering `sessions` in the startup picker.
    ///
    /// With resumable sessions present the app opens in the session picker; with none it
    /// starts straight in the normal view (the runtime then launches a new session).
    pub fn new(cwd: PathBuf, model: String, sessions: Vec<SessionMeta>) -> Self {
        let mode = if sessions.is_empty() {
            Mode::Normal
        } else {
            Mode::SessionPicker
        };
        Self {
            cwd,
            model,
            transcript: vec![Entry::Info(
                "Ask clank to do something. Enter sends · ? shows help · Esc quits.".to_string(),
            )],
            input: String::new(),
            mode,
            busy: false,
            scroll_from_bottom: 0,
            spinner: 0,
            sessions,
            picker_selected: 0,
            pending_approval: None,
        }
    }

    /// Run the event loop against `terminal`, launching sessions through `launcher`, until the
    /// user quits.
    ///
    /// The agent handle is not known up front: it is installed once the startup picker chooses
    /// a session (or immediately, when there is nothing to resume). Until then the agent-event
    /// branch is dormant (a `pending()` future) and submits are ignored; the picker is the
    /// only interaction. Every iteration ends with a `terminal.draw`, so state and screen never
    /// diverge; a resize is handled simply by that redraw.
    pub async fn run<B: Backend, L: SessionLauncher>(
        mut self,
        terminal: &mut Terminal<B>,
        mut launcher: L,
    ) -> Result<()> {
        // The handle's two ends, filled in when a session is launched.
        let mut prompt_tx: Option<mpsc::Sender<String>> = None;
        let mut events: Option<mpsc::Receiver<AgentEvent>> = None;

        // No sessions to pick from → skip the picker and launch a new session immediately.
        if self.mode != Mode::SessionPicker {
            self.begin_session(
                &mut launcher,
                SessionChoice::New,
                &mut prompt_tx,
                &mut events,
            );
        }

        let mut term_events = EventStream::new();

        terminal
            .draw(|frame| self.view(frame, frame.area()))
            .context("rendering the initial TUI frame")?;

        loop {
            tokio::select! {
                maybe_term = term_events.next() => {
                    match maybe_term {
                        // Only act on key presses/repeats; Release events (kitty/Windows) would
                        // otherwise double every keystroke.
                        Some(Ok(Event::Key(key)))
                            if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                        {
                            if let Some(msg) = self.handle_key(key) {
                                match self.update(msg) {
                                    Action::Quit => break,
                                    Action::SubmitPrompt(text) => {
                                        // A closed/full channel during shutdown is normal; never
                                        // unwrap a send. On failure, un-busy and say so.
                                        match prompt_tx.as_ref() {
                                            Some(tx) => {
                                                if let Err(err) = tx.try_send(text) {
                                                    tracing::warn!(%err, "could not hand the prompt to the agent");
                                                    self.on_submit_failed();
                                                }
                                            }
                                            // No session yet (should not occur once the picker
                                            // resolves); nothing to send to.
                                            None => self.on_submit_failed(),
                                        }
                                    }
                                    Action::ChooseSession(choice) => {
                                        self.begin_session(&mut launcher, choice, &mut prompt_tx, &mut events);
                                    }
                                    Action::None | Action::Redraw => {}
                                }
                            }
                        }
                        // Resize and non-key events: fall through to the redraw below.
                        Some(Ok(_)) => {}
                        Some(Err(err)) => tracing::warn!(%err, "terminal event stream error"),
                        // stdin closed, so nothing more can arrive; exit cleanly.
                        None => break,
                    }
                }
                maybe_event = recv_agent_event(&mut events) => {
                    // `None` means either no session is launched yet (the branch is dormant) or
                    // the driver ended; keep the UI up so the user can still read and quit.
                    if let Some(event) = maybe_event {
                        self.update(Msg::Agent(event));
                    }
                }
                _ = tokio::time::sleep(SPINNER_TICK), if self.busy => {
                    self.spinner = self.spinner.wrapping_add(1);
                }
                _ = tokio::signal::ctrl_c() => break,
            }

            terminal
                .draw(|frame| self.view(frame, frame.area()))
                .context("rendering a TUI frame")?;
        }

        Ok(())
    }

    /// Launch (or resume) the chosen session and install its handle, rendering any prior
    /// transcript. A launch failure is surfaced in the transcript and leaves the app usable
    /// (the user can quit); it never crashes the loop.
    fn begin_session<L: SessionLauncher>(
        &mut self,
        launcher: &mut L,
        choice: SessionChoice,
        prompt_tx: &mut Option<mpsc::Sender<String>>,
        events: &mut Option<mpsc::Receiver<AgentEvent>>,
    ) {
        match launcher.launch(choice) {
            Ok(LaunchedSession {
                handle,
                session_id,
                prior,
            }) => {
                let AgentHandle {
                    prompt_tx: tx,
                    events: rx,
                } = handle;
                *prompt_tx = Some(tx);
                *events = Some(rx);
                self.busy = false;
                self.mode = Mode::Normal;
                self.render_prior(&session_id, prior);
            }
            Err(err) => {
                tracing::error!(error = %format!("{err:#}"), "failed to start session");
                self.transcript.push(Entry::Error(format!(
                    "could not start the session: {err:#}"
                )));
                self.mode = Mode::Normal;
            }
        }
    }

    /// Render a resumed session's prior conversation into the transcript, prefixed with a
    /// marker. A new session (`prior` empty) leaves the startup hint untouched.
    fn render_prior(&mut self, session_id: &SessionId, prior: Vec<MessageParam>) {
        if prior.is_empty() {
            return;
        }
        self.transcript.push(Entry::Info(format!(
            "resumed session {session_id} · {} prior messages",
            prior.len()
        )));
        for message in &prior {
            push_message_entries(&mut self.transcript, message);
        }
        self.scroll_from_bottom = 0;
    }

    /// Send `decision` back to the waiting approver and leave the confirm overlay.
    ///
    /// A dropped receiver (the loop already gone) is ignored; the reply is best-effort, never
    /// unwrapped, so answering a stale prompt cannot panic.
    fn answer_approval(&mut self, decision: Decision) {
        if let Some(pending) = self.pending_approval.take() {
            let _ = pending.reply.send(decision);
        }
        self.mode = Mode::Normal;
    }

    /// Record that handing a prompt to the agent failed, and re-enable submission.
    fn on_submit_failed(&mut self) {
        self.busy = false;
        self.transcript.push(Entry::Error(
            "the agent is not available; the prompt was not sent".to_string(),
        ));
    }

    /// Fold one agent progress event into the transcript and busy flag.
    fn apply_agent_event(&mut self, event: AgentEvent) {
        self.spinner = self.spinner.wrapping_add(1);
        match event {
            // Iteration boundaries are internal bookkeeping; the visible signal is the tool
            // and text activity within them.
            AgentEvent::TurnStarted { .. } => {}
            AgentEvent::AssistantText(text) => {
                if !text.trim().is_empty() {
                    self.transcript.push(Entry::Assistant(text));
                }
            }
            AgentEvent::ToolStarted {
                id,
                name,
                input_summary,
            } => self.transcript.push(Entry::Tool {
                id,
                name,
                summary: input_summary,
                status: ToolStatus::Running,
            }),
            AgentEvent::ToolFinished {
                id,
                is_error,
                duration,
                ..
            } => {
                // Update the most recent matching tool entry in place.
                for entry in self.transcript.iter_mut().rev() {
                    if let Entry::Tool {
                        id: tid, status, ..
                    } = entry
                        && *tid == id
                    {
                        *status = ToolStatus::Done { is_error, duration };
                        break;
                    }
                }
            }
            AgentEvent::TurnFinished { text } => {
                if !text.trim().is_empty() {
                    self.transcript.push(Entry::Assistant(text));
                }
                self.busy = false;
            }
            AgentEvent::ApprovalRequired { request, reply } => {
                // Enter the confirm overlay; the argv is in `request`, the answer goes back on
                // `reply` when the user presses y/n (see `answer_approval`).
                self.pending_approval = Some(PendingApproval { request, reply });
                self.mode = Mode::Confirm;
            }
            AgentEvent::ToolDenied { id, name, reason } => {
                // The gate refused the call; show it as a denied tool line rather than silently
                // dropping it. If a running line already exists for this id, flip it to Denied
                // in place instead of leaving a phantom "running" line beside the denial. That
                // only happens on the *remote* path (its adapter emits `ToolStarted` from the
                // assistant `tool_use` block before the server's deny arrives), so this is a
                // no-op locally, where the loop emits `ToolDenied` with no preceding `ToolStarted`.
                let summary = format!("denied: {reason}");
                let flipped = self
                    .transcript
                    .iter_mut()
                    .rev()
                    .find_map(|entry| match entry {
                        Entry::Tool {
                            id: tid,
                            status,
                            summary: existing,
                            ..
                        } if *tid == id => {
                            *status = ToolStatus::Denied;
                            *existing = summary.clone();
                            Some(())
                        }
                        _ => None,
                    });
                if flipped.is_none() {
                    self.transcript.push(Entry::Tool {
                        id,
                        name,
                        summary,
                        status: ToolStatus::Denied,
                    });
                }
            }
            AgentEvent::Subagent { event, .. } => {
                // A subagent's activity is shown as an indented, dimmed note, deliberately
                // simple (one line per child event) rather than mirroring the parent's in-place
                // tool tracking, which the DoD explicitly says to keep simple.
                if let Some(line) = subagent_line(&event, 1) {
                    self.transcript.push(Entry::Info(line));
                }
            }
            AgentEvent::Error(message) => {
                self.transcript.push(Entry::Error(message));
                self.busy = false;
            }
        }
        // No wildcard arm: `AgentEvent` is `#[non_exhaustive]`, but that is invisible inside
        // the defining crate, so a variant added in a later piece breaks this match and forces
        // a deliberate choice rather than being silently dropped.
    }

    /// An upper bound for `scroll_from_bottom`, so scrolling up cannot grow it without limit.
    /// Uses pre-wrap line counts (a lower bound on wrapped height), which the slice-based
    /// renderer clamps precisely, so an over-estimate is harmless and an under-estimate only
    /// slightly limits how far up narrow terminals scroll.
    fn max_scroll(&self) -> u16 {
        let logical: usize = self.transcript.iter().map(Entry::logical_line_count).sum();
        u16::try_from(logical).unwrap_or(u16::MAX)
    }

    // rendering

    /// Render the header line: the product name, the model, and the working directory.
    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let line = Line::from(vec![
            Span::styled(
                " clank ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(self.model.clone(), Style::default().fg(Color::Cyan)),
            Span::styled(
                format!("  {}", self.cwd.display()),
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }

    /// Render the scrollable transcript, pre-wrapped to the area width so scroll offsets are
    /// exact (one logical line per screen row).
    fn render_transcript(&self, frame: &mut Frame, area: Rect) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let width = area.width as usize;
        let mut lines: Vec<Line> = Vec::new();
        for entry in &self.transcript {
            entry.render_into(&mut lines, width);
        }

        let total = lines.len();
        let height = area.height as usize;
        let max_top = total.saturating_sub(height);
        let top = max_top.saturating_sub(self.scroll_from_bottom as usize);
        let end = (top + height).min(total);
        let visible: Vec<Line> = lines[top..end].to_vec();
        frame.render_widget(Paragraph::new(visible), area);
    }

    /// Render the status line: a spinner and hint while busy, key hints otherwise.
    fn render_status(&self, frame: &mut Frame, area: Rect) {
        let line = if self.busy {
            const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            let glyph = FRAMES[self.spinner as usize % FRAMES.len()];
            Line::from(vec![
                Span::styled(
                    format!(" {glyph} working"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "  · type your next prompt now; press Enter to send it once this turn finishes",
                    Style::default().fg(Color::DarkGray),
                ),
            ])
        } else {
            Line::from(Span::styled(
                " Enter send · ↑/↓ PgUp/PgDn scroll · ? help · Esc quit",
                Style::default().fg(Color::DarkGray),
            ))
        };
        frame.render_widget(Paragraph::new(line), area);
    }

    /// Render the bordered input line, showing the tail that fits plus a block cursor.
    fn render_input(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(" prompt ", Style::default().fg(Color::Cyan)));

        // Inner width is the area minus the two border columns; leave one column for the
        // cursor and show the tail of a long input so the caret stays visible.
        let inner = area.width.saturating_sub(2).max(1) as usize;
        let budget = inner.saturating_sub(1);
        let shown = tail(&self.input, budget);
        let line = Line::from(vec![
            Span::raw(shown),
            Span::styled(" ", Style::default().add_modifier(Modifier::REVERSED)),
        ]);
        frame.render_widget(Paragraph::new(line).block(block), area);
    }
}

impl Component for App {
    type Msg = Msg;

    fn handle_key(&self, key: KeyEvent) -> Option<Msg> {
        // Ctrl-C always quits: raw mode delivers it as a key, not a SIGINT.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Some(Msg::Quit);
        }

        match self.mode {
            // Any key closes the help overlay.
            Mode::Help => Some(Msg::ToggleHelp),
            // The confirm overlay: `y` allows, `n`/`Esc` denies; nothing else acts (so a stray
            // key cannot accidentally run a gated command).
            Mode::Confirm => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => Some(Msg::ApprovalAllow),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(Msg::ApprovalDeny),
                _ => None,
            },
            // The startup picker: arrows navigate, Enter selects, Esc starts a new session.
            Mode::SessionPicker => match key.code {
                KeyCode::Up => Some(Msg::PickerUp),
                KeyCode::Down => Some(Msg::PickerDown),
                KeyCode::Enter => Some(Msg::PickerChoose),
                KeyCode::Esc => Some(Msg::PickerCancel),
                _ => None,
            },
            Mode::Normal => match key.code {
                KeyCode::Enter => Some(Msg::Submit),
                KeyCode::Esc => Some(Msg::Quit),
                KeyCode::Backspace => Some(Msg::Backspace),
                KeyCode::Up => Some(Msg::ScrollUp),
                KeyCode::Down => Some(Msg::ScrollDown),
                KeyCode::PageUp => Some(Msg::PageUp),
                KeyCode::PageDown => Some(Msg::PageDown),
                // `?` opens help only with an empty input; otherwise it is a literal
                // character, so a prompt like "what did you just create?" types fine.
                KeyCode::Char('?') if self.input.is_empty() => Some(Msg::ToggleHelp),
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    Some(Msg::Input(c))
                }
                _ => None,
            },
        }
    }

    fn update(&mut self, msg: Msg) -> Action {
        match msg {
            Msg::Input(c) => {
                self.input.push(c);
                Action::Redraw
            }
            Msg::Backspace => {
                self.input.pop();
                Action::Redraw
            }
            Msg::Submit => {
                // Submission is disabled mid-turn; an empty prompt is ignored.
                if self.busy || self.input.trim().is_empty() {
                    return Action::None;
                }
                let text = std::mem::take(&mut self.input);
                self.transcript.push(Entry::User(text.clone()));
                self.busy = true;
                self.scroll_from_bottom = 0;
                Action::SubmitPrompt(text)
            }
            Msg::ScrollUp => {
                self.scroll_from_bottom = self
                    .scroll_from_bottom
                    .saturating_add(1)
                    .min(self.max_scroll());
                Action::Redraw
            }
            Msg::ScrollDown => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(1);
                Action::Redraw
            }
            Msg::PageUp => {
                self.scroll_from_bottom = self
                    .scroll_from_bottom
                    .saturating_add(PAGE_LINES)
                    .min(self.max_scroll());
                Action::Redraw
            }
            Msg::PageDown => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(PAGE_LINES);
                Action::Redraw
            }
            Msg::ToggleHelp => {
                self.mode = match self.mode {
                    Mode::Help => Mode::Normal,
                    Mode::Normal => Mode::Help,
                    // `?` only opens help from the normal view; the picker and confirm overlays
                    // never emit ToggleHelp, so leave them as-is defensively.
                    Mode::SessionPicker => Mode::SessionPicker,
                    Mode::Confirm => Mode::Confirm,
                };
                Action::Redraw
            }
            Msg::Quit => Action::Quit,
            Msg::PickerUp => {
                self.picker_selected = self.picker_selected.saturating_sub(1);
                Action::Redraw
            }
            Msg::PickerDown => {
                // Rows: 0 = "new session"; 1..=sessions.len() = the resumable sessions.
                self.picker_selected = (self.picker_selected + 1).min(self.sessions.len());
                Action::Redraw
            }
            Msg::PickerChoose => {
                let choice = if self.picker_selected == 0 {
                    SessionChoice::New
                } else {
                    // In range by construction: `picker_selected` is clamped to
                    // `[0, sessions.len()]`, so `picker_selected - 1` indexes a session.
                    SessionChoice::Resume(self.sessions[self.picker_selected - 1].id.clone())
                };
                Action::ChooseSession(choice)
            }
            Msg::PickerCancel => Action::ChooseSession(SessionChoice::New),
            Msg::ApprovalAllow => {
                self.answer_approval(Decision::Allow);
                Action::Redraw
            }
            Msg::ApprovalDeny => {
                self.answer_approval(Decision::Deny {
                    reason: "you denied the command in the confirm dialog".to_string(),
                });
                Action::Redraw
            }
            Msg::Agent(event) => {
                self.apply_agent_event(event);
                Action::Redraw
            }
        }
    }

    fn view(&self, frame: &mut Frame, area: Rect) {
        let chunks = Layout::vertical([
            Constraint::Length(1), // header
            Constraint::Min(1),    // transcript
            Constraint::Length(1), // status
            Constraint::Length(3), // input (bordered)
        ])
        .split(area);

        self.render_header(frame, chunks[0]);
        self.render_transcript(frame, chunks[1]);
        self.render_status(frame, chunks[2]);
        self.render_input(frame, chunks[3]);

        match self.mode {
            Mode::Help => render_help(frame, area),
            Mode::SessionPicker => render_picker(frame, area, &self.sessions, self.picker_selected),
            Mode::Confirm => render_confirm(frame, area, self.pending_approval.as_ref()),
            Mode::Normal => {}
        }
    }
}

impl Entry {
    /// The number of pre-wrap logical lines this entry contributes (`\n`-split segments).
    fn logical_line_count(&self) -> usize {
        let count = |s: &str| s.split('\n').count();
        match self {
            Entry::User(t) | Entry::Assistant(t) | Entry::Info(t) | Entry::Error(t) => count(t),
            Entry::Tool { .. } => 1,
        }
    }

    /// Append this entry's rendered, width-wrapped lines to `out`.
    fn render_into(&self, out: &mut Vec<Line<'static>>, width: usize) {
        match self {
            Entry::User(text) => push_wrapped(
                out,
                "❯ ",
                text,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
                width,
            ),
            Entry::Assistant(text) => push_wrapped(out, "", text, Style::default(), width),
            Entry::Tool {
                name,
                summary,
                status,
                ..
            } => {
                let (glyph, style, suffix) = match status {
                    ToolStatus::Running => ("→", Style::default().fg(Color::Yellow), String::new()),
                    ToolStatus::Done {
                        is_error: false,
                        duration,
                    } => (
                        "✓",
                        Style::default().fg(Color::Green),
                        format!(" ({} ms)", duration.as_millis()),
                    ),
                    ToolStatus::Done {
                        is_error: true,
                        duration,
                    } => (
                        "✗",
                        Style::default().fg(Color::Red),
                        format!(" ({} ms)", duration.as_millis()),
                    ),
                    ToolStatus::Denied => ("⊘", Style::default().fg(Color::Red), String::new()),
                };
                let head = format!("{glyph} {name} {summary}{suffix}");
                push_wrapped(out, "  ", &head, style, width);
            }
            Entry::Info(text) => {
                push_wrapped(out, "", text, Style::default().fg(Color::DarkGray), width)
            }
            Entry::Error(text) => {
                push_wrapped(out, "⚠ ", text, Style::default().fg(Color::Red), width)
            }
        }
    }
}

/// Append `text` to `out` as styled lines, prefixing the first line with `prefix` and
/// indenting continuations to match, wrapped so each line fits `width` columns.
fn push_wrapped(
    out: &mut Vec<Line<'static>>,
    prefix: &str,
    text: &str,
    style: Style,
    width: usize,
) {
    let width = width.max(1);
    let prefix_len = prefix.chars().count();
    let indent = " ".repeat(prefix_len);
    let avail = width.saturating_sub(prefix_len).max(1);

    let mut first = true;
    for segment in text.split('\n') {
        for chunk in wrap(segment, avail) {
            let lead = if first {
                prefix.to_string()
            } else {
                indent.clone()
            };
            out.push(Line::from(vec![
                Span::styled(lead, style),
                Span::styled(chunk, style),
            ]));
            first = false;
        }
    }
}

/// Greedy word wrap of a single line (no embedded `\n`) to `width` columns, hard-splitting
/// any word longer than `width`. Measures by `char` count, adequate for typical text; wide
/// or combining characters may leave a column of slack (never a panic, never an overflow).
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;

    for word in text.split(' ') {
        let word_len = word.chars().count();
        if word_len > width {
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                current_len = 0;
            }
            let mut chars = word.chars().peekable();
            while chars.peek().is_some() {
                let chunk: String = chars.by_ref().take(width).collect();
                if chars.peek().is_some() {
                    lines.push(chunk);
                } else {
                    current_len = chunk.chars().count();
                    current = chunk;
                }
            }
            continue;
        }
        let projected = if current.is_empty() {
            word_len
        } else {
            current_len + 1 + word_len
        };
        if projected > width {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
            current_len = word_len;
        } else {
            if !current.is_empty() {
                current.push(' ');
                current_len += 1;
            }
            current.push_str(word);
            current_len += word_len;
        }
    }
    lines.push(current);
    lines
}

/// Return the last `budget` characters of `s`, so a long input keeps its caret visible.
fn tail(s: &str, budget: usize) -> String {
    let len = s.chars().count();
    if len <= budget {
        return s.to_string();
    }
    s.chars().skip(len - budget).collect()
}

/// Render the centered help overlay describing the keybindings.
fn render_help(frame: &mut Frame, area: Rect) {
    let key = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let mut lines = vec![
        Line::from(Span::styled(
            "clank keys",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for (k, desc) in [
        ("Enter", "send the current prompt to the agent"),
        ("Backspace", "edit the prompt"),
        ("↑ / ↓", "scroll the transcript by a line"),
        ("PgUp / PgDn", "scroll the transcript by a page"),
        ("?", "toggle this help (when the prompt is empty)"),
        ("Esc / Ctrl-C", "quit and restore the terminal"),
    ] {
        lines.push(Line::from(vec![
            Span::styled(format!("  {k:<14}"), key),
            Span::raw(desc),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  You can keep typing while a turn runs; press Enter to send once it finishes.",
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  press any key to close",
        Style::default().fg(Color::DarkGray),
    )));

    let popup = centered_rect(70, 60, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" help ");
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// Render the centered approval-confirm overlay: the tool, its argv summary, an honest
/// "not sandboxed" reminder, and the y/n keys. A `None` pending (a stale draw) renders nothing.
fn render_confirm(frame: &mut Frame, area: Rect, pending: Option<&PendingApproval>) {
    let Some(pending) = pending else { return };
    let key = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let label = Style::default().fg(Color::DarkGray);
    let lines = vec![
        Line::from(Span::styled(
            "Approve this command?",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("  tool  ", label),
            Span::styled(pending.request.tool.clone(), key),
        ]),
        Line::from(vec![
            Span::styled("  args  ", label),
            Span::raw(pending.request.summary.clone()),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "  clank is not sandboxed; an allowed command runs with your privileges.",
            label,
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("  y", key),
            Span::raw(" allow     "),
            Span::styled("n", key),
            Span::raw(" / "),
            Span::styled("Esc", key),
            Span::raw(" deny"),
        ]),
    ];

    let popup = centered_rect(70, 55, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow))
        .title(" approval required ");
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// A rectangle centered in `area`, sized to `pct_x`/`pct_y` percent of it and clamped so it
/// never exceeds the bounds or collapses to zero.
///
/// The percentage is applied in `u32` so the intermediate product cannot overflow `u16` on a
/// very wide terminal (`width * pct` exceeds 65535 past ~936 columns), which would panic a
/// debug build; the terminal-safety posture forbids any panic path here.
fn centered_rect(pct_x: u16, pct_y: u16, area: Rect) -> Rect {
    // An empty frame (a zero-size pty, or a terminal resized to nothing) has nowhere to
    // draw. Return the empty area itself so every overlay renders as a no-op; the 1-cell
    // floor below would otherwise produce a rect *outside* the zero-size buffer, and
    // `Clear` indexes its area unchecked, a panic.
    if area.is_empty() {
        return area;
    }
    let scale = |dim: u16, pct: u16| ((dim as u32 * pct as u32) / 100) as u16;
    let width = scale(area.width, pct_x).clamp(1, area.width.max(1));
    let height = scale(area.height, pct_y).clamp(1, area.height.max(1));
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// Await the next agent event, or stay pending forever when no session is launched yet.
///
/// The `select!` loop must be able to race the agent-event channel even before a session
/// exists (during the picker). A `pending()` future for the `None` case keeps that branch
/// dormant without special-casing the whole loop: it simply never fires until a receiver is
/// installed by [`App::begin_session`].
async fn recv_agent_event(events: &mut Option<mpsc::Receiver<AgentEvent>>) -> Option<AgentEvent> {
    match events.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Format one subagent [`AgentEvent`] as a single indented transcript line, or `None` for
/// events with nothing to show (turn boundaries, approval requests, empty text).
///
/// A nested `Subagent` recurses one indent level deeper, so a grandchild's activity is still
/// legible. The match is exhaustive (no wildcard): a new [`AgentEvent`] variant breaks compile
/// here and forces a deliberate choice rather than silently vanishing from the nested view.
fn subagent_line(event: &AgentEvent, depth: usize) -> Option<String> {
    let pad = "  ".repeat(depth);
    match event {
        AgentEvent::ToolStarted {
            name,
            input_summary,
            ..
        } => Some(format!("{pad}⤷ {name} {input_summary}")),
        AgentEvent::ToolFinished {
            name,
            is_error,
            duration,
            ..
        } => {
            let mark = if *is_error { "✗" } else { "✓" };
            Some(format!(
                "{pad}⤷ {mark} {name} ({} ms)",
                duration.as_millis()
            ))
        }
        AgentEvent::ToolDenied { name, reason, .. } => {
            Some(format!("{pad}⤷ ⊘ {name} denied: {reason}"))
        }
        AgentEvent::AssistantText(text) => {
            (!text.trim().is_empty()).then(|| format!("{pad}⤷ {text}"))
        }
        AgentEvent::TurnFinished { text } => {
            (!text.trim().is_empty()).then(|| format!("{pad}⤷ ✓ {text}"))
        }
        AgentEvent::Error(message) => Some(format!("{pad}⤷ ! {message}")),
        AgentEvent::Subagent { event, .. } => subagent_line(event, depth + 1),
        // Turn boundaries and approval requests have nothing to render as a nested note.
        AgentEvent::TurnStarted { .. } | AgentEvent::ApprovalRequired { .. } => None,
    }
}

/// Append the transcript entries for one replayed [`MessageParam`] when rendering a resumed
/// session.
///
/// A user prompt becomes a [`Entry::User`] line and assistant text a [`Entry::Assistant`]
/// line; an assistant `tool_use` block becomes a dimmed note naming the tool (the earlier run
/// has no live timing to show). Tool-result blocks are the tool *outputs* (the calling line
/// already stands in for them), so they are not re-rendered, keeping the resumed view
/// readable rather than dumping raw results.
fn push_message_entries(transcript: &mut Vec<Entry>, message: &MessageParam) {
    match (&message.role, &message.content) {
        (Role::User, Content::Text(text)) => transcript.push(Entry::User(text.clone())),
        (Role::User, Content::Blocks(blocks)) => {
            for block in blocks {
                if let ContentBlock::Known(KnownBlock::Text { text, .. }) = block {
                    transcript.push(Entry::User(text.clone()));
                }
            }
        }
        (Role::Assistant, Content::Text(text)) => {
            if !text.trim().is_empty() {
                transcript.push(Entry::Assistant(text.clone()));
            }
        }
        (Role::Assistant, Content::Blocks(blocks)) => {
            for block in blocks {
                match block {
                    ContentBlock::Known(KnownBlock::Text { text, .. })
                        if !text.trim().is_empty() =>
                    {
                        transcript.push(Entry::Assistant(text.clone()));
                    }
                    ContentBlock::Known(KnownBlock::ToolUse { name, .. }) => {
                        transcript.push(Entry::Info(format!("↳ called {name}")));
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Render the startup session picker overlay: a "new session" row followed by the resumable
/// sessions (`title · updated · id`, newest first), with the current selection marked.
fn render_picker(frame: &mut Frame, area: Rect, sessions: &[SessionMeta], selected: usize) {
    let mut lines = vec![
        Line::from(Span::styled(
            "Resume a session, or start a new one",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "↑/↓ move · Enter select · Esc start new",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(""),
        picker_row(selected == 0, "+ new session".to_string(), String::new()),
    ];
    for (i, meta) in sessions.iter().enumerate() {
        let detail = format!(
            "{} · {}",
            crate::session::format_unix(meta.updated_at),
            meta.id
        );
        lines.push(picker_row(
            selected == i + 1,
            meta.title_or_placeholder().to_string(),
            detail,
        ));
    }

    let popup = centered_rect(80, 70, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(" sessions ");
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// One picker row: a `▸` marker and bold label when selected, dimmed detail alongside.
fn picker_row(selected: bool, label: String, detail: String) -> Line<'static> {
    let (marker, style) = if selected {
        (
            "▸ ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        ("  ", Style::default())
    };
    let mut spans = vec![Span::styled(marker, style), Span::styled(label, style)];
    if !detail.is_empty() {
        spans.push(Span::styled(
            format!("  {detail}"),
            Style::default().fg(Color::DarkGray),
        ));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ratatui::backend::TestBackend;

    use super::*;

    fn app() -> App {
        App::new(
            PathBuf::from("/work/project"),
            "claude-test".to_string(),
            Vec::new(),
        )
    }

    /// A `SessionMeta` for picker tests.
    fn meta(id: &str, title: &str, updated_at: u64) -> SessionMeta {
        SessionMeta {
            id: SessionId::try_from(id.to_string()).unwrap(),
            created_at: updated_at,
            updated_at,
            model: "claude-test".to_string(),
            title: Some(title.to_string()),
            turns: 1,
            subagents: Vec::new(),
        }
    }

    /// An app that opens in the session picker with two resumable sessions.
    fn app_with_sessions() -> App {
        App::new(
            PathBuf::from("/work/project"),
            "claude-test".to_string(),
            vec![
                meta("s2-2-000000", "read Cargo.toml", 1_700_000_100),
                meta("s1-1-000000", "list the files", 1_700_000_000),
            ],
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    // pure update() transitions

    #[test]
    fn update_char_and_backspace_edit_the_buffer() {
        let mut a = app();
        assert!(matches!(a.update(Msg::Input('h')), Action::Redraw));
        a.update(Msg::Input('i'));
        assert_eq!(a.input, "hi");
        a.update(Msg::Backspace);
        assert_eq!(a.input, "h");
    }

    #[test]
    fn enter_on_nonempty_buffer_submits_and_clears() {
        let mut a = app();
        a.input = "create notes.txt".to_string();
        match a.update(Msg::Submit) {
            Action::SubmitPrompt(text) => assert_eq!(text, "create notes.txt"),
            other => panic!("expected SubmitPrompt, got {other:?}"),
        }
        assert!(a.input.is_empty(), "buffer should clear on submit");
        assert!(a.busy, "submitting starts a turn");
        // The user prompt is now the last transcript entry.
        assert!(matches!(a.transcript.last(), Some(Entry::User(t)) if t == "create notes.txt"));
    }

    #[test]
    fn enter_while_busy_is_a_noop() {
        let mut a = app();
        a.input = "queued".to_string();
        a.busy = true;
        assert!(matches!(a.update(Msg::Submit), Action::None));
        assert_eq!(
            a.input, "queued",
            "a busy submit leaves the buffer untouched"
        );
    }

    #[test]
    fn enter_on_empty_buffer_is_a_noop() {
        let mut a = app();
        assert!(matches!(a.update(Msg::Submit), Action::None));
        assert!(!a.busy);
    }

    #[test]
    fn question_mark_toggles_help_and_quit_quits() {
        let mut a = app();
        assert_eq!(a.mode, Mode::Normal);
        assert!(matches!(a.update(Msg::ToggleHelp), Action::Redraw));
        assert_eq!(a.mode, Mode::Help);
        a.update(Msg::ToggleHelp);
        assert_eq!(a.mode, Mode::Normal);
        assert!(matches!(a.update(Msg::Quit), Action::Quit));
    }

    #[test]
    fn question_mark_key_is_help_when_empty_and_a_literal_when_typing() {
        let empty = app();
        assert!(matches!(
            empty.handle_key(key(KeyCode::Char('?'))),
            Some(Msg::ToggleHelp)
        ));

        let mut typing = app();
        typing.input = "what did you just create".to_string();
        assert!(matches!(
            typing.handle_key(key(KeyCode::Char('?'))),
            Some(Msg::Input('?'))
        ));
    }

    #[test]
    fn ctrl_c_quits_from_any_mode() {
        let a = app();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(a.handle_key(ctrl_c), Some(Msg::Quit)));
    }

    // session picker

    #[test]
    fn picker_opens_only_when_sessions_exist() {
        assert_eq!(
            app().mode,
            Mode::Normal,
            "no sessions → straight to the transcript"
        );
        assert_eq!(app_with_sessions().mode, Mode::SessionPicker);
    }

    #[test]
    fn picker_keys_map_to_picker_messages() {
        let a = app_with_sessions();
        assert!(matches!(
            a.handle_key(key(KeyCode::Down)),
            Some(Msg::PickerDown)
        ));
        assert!(matches!(
            a.handle_key(key(KeyCode::Up)),
            Some(Msg::PickerUp)
        ));
        assert!(matches!(
            a.handle_key(key(KeyCode::Enter)),
            Some(Msg::PickerChoose)
        ));
        assert!(matches!(
            a.handle_key(key(KeyCode::Esc)),
            Some(Msg::PickerCancel)
        ));
    }

    #[test]
    fn picker_navigation_clamps_at_both_ends() {
        let mut a = app_with_sessions(); // 2 sessions → rows 0,1,2
        assert_eq!(a.picker_selected, 0);
        a.update(Msg::PickerUp); // already at the top
        assert_eq!(a.picker_selected, 0, "up saturates at the first row");
        a.update(Msg::PickerDown);
        a.update(Msg::PickerDown);
        assert_eq!(a.picker_selected, 2);
        a.update(Msg::PickerDown); // past the last session
        assert_eq!(a.picker_selected, 2, "down clamps at the last session");
    }

    #[test]
    fn picker_choose_row_zero_is_a_new_session() {
        let mut a = app_with_sessions();
        match a.update(Msg::PickerChoose) {
            Action::ChooseSession(choice) => assert_eq!(choice, SessionChoice::New),
            other => panic!("expected ChooseSession(New), got {other:?}"),
        }
    }

    #[test]
    fn picker_choose_a_session_row_resumes_that_id() {
        let mut a = app_with_sessions();
        a.update(Msg::PickerDown); // select the first (newest) session
        match a.update(Msg::PickerChoose) {
            Action::ChooseSession(SessionChoice::Resume(id)) => {
                assert_eq!(id.as_str(), "s2-2-000000");
            }
            other => panic!("expected ChooseSession(Resume), got {other:?}"),
        }
    }

    #[test]
    fn picker_cancel_starts_a_new_session() {
        let mut a = app_with_sessions();
        a.update(Msg::PickerDown); // even with a session highlighted, Esc means "new"
        match a.update(Msg::PickerCancel) {
            Action::ChooseSession(choice) => assert_eq!(choice, SessionChoice::New),
            other => panic!("expected ChooseSession(New), got {other:?}"),
        }
    }

    #[test]
    fn picker_renders_without_panic_at_various_sizes() {
        let mut a = app_with_sessions();
        a.update(Msg::PickerDown);
        render_at(&a, 80, 24);
        render_at(&a, 20, 5); // degenerate
        render_at(&a, 1000, 40); // very wide (centered_rect u16-overflow guard)
        // A zero-size terminal (an unsized pty, e.g. under `script` or a CI runner) must
        // render nothing, not index outside the empty buffer via the overlay's 1-cell floor.
        render_at(&a, 0, 0);
        render_at(&a, 80, 0);
        render_at(&a, 0, 24);
        render_at(&a, 1, 1);
    }

    #[test]
    fn picker_frame_snapshot() {
        let a = app_with_sessions();
        let backend = TestBackend::new(70, 16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| a.view(frame, frame.area())).unwrap();
        insta::assert_snapshot!("tui_session_picker", format!("{}", terminal.backend()));
    }

    #[test]
    fn render_prior_replays_a_resumed_transcript() {
        let mut a = app();
        let id = SessionId::try_from("s9-9-000000".to_string()).unwrap();
        let prior = vec![
            MessageParam::user_text("list the files"),
            MessageParam::assistant(vec![ContentBlock::Known(KnownBlock::ToolUse {
                id: "toolu_1".into(),
                name: "list_files".into(),
                input: serde_json::json!({}),
                extra: Default::default(),
            })]),
            MessageParam::assistant("There are two files."),
        ];
        a.render_prior(&id, prior);
        // The resumed transcript shows the marker, the user prompt, the tool-call note, and
        // the assistant answer.
        assert!(
            a.transcript
                .iter()
                .any(|e| matches!(e, Entry::Info(t) if t.contains("resumed session")))
        );
        assert!(
            a.transcript
                .iter()
                .any(|e| matches!(e, Entry::User(t) if t == "list the files"))
        );
        assert!(
            a.transcript
                .iter()
                .any(|e| matches!(e, Entry::Info(t) if t.contains("called list_files")))
        );
        assert!(
            a.transcript
                .iter()
                .any(|e| matches!(e, Entry::Assistant(t) if t.contains("two files")))
        );
    }

    #[test]
    fn tool_finished_updates_the_matching_running_entry() {
        let mut a = app();
        a.update(Msg::Agent(AgentEvent::ToolStarted {
            id: "t1".to_string(),
            name: "create_file".to_string(),
            input_summary: r#"{"path":"notes.txt"}"#.to_string(),
        }));
        a.update(Msg::Agent(AgentEvent::ToolFinished {
            id: "t1".to_string(),
            name: "create_file".to_string(),
            is_error: false,
            duration: Duration::from_millis(4),
        }));
        let done = a.transcript.iter().any(|e| {
            matches!(
                e,
                Entry::Tool {
                    status: ToolStatus::Done {
                        is_error: false,
                        ..
                    },
                    ..
                }
            )
        });
        assert!(done, "the running tool entry should have flipped to Done");
    }

    #[test]
    fn turn_finished_clears_busy_and_records_the_answer() {
        let mut a = app();
        a.busy = true;
        a.update(Msg::Agent(AgentEvent::TurnFinished {
            text: "Created notes.txt.".to_string(),
        }));
        assert!(!a.busy);
        assert!(
            matches!(a.transcript.last(), Some(Entry::Assistant(t)) if t.contains("notes.txt"))
        );
    }

    #[test]
    fn error_event_clears_busy() {
        let mut a = app();
        a.busy = true;
        a.update(Msg::Agent(AgentEvent::Error(
            "the agent stopped".to_string(),
        )));
        assert!(!a.busy);
        assert!(matches!(a.transcript.last(), Some(Entry::Error(_))));
    }

    // TestBackend render tests

    fn render_at(app: &App, w: u16, h: u16) {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| app.view(frame, frame.area()))
            .unwrap();
    }

    #[test]
    fn initial_frame_renders_at_standard_and_degenerate_sizes() {
        let a = app();
        render_at(&a, 80, 24);
        // A degenerate size must not panic (transcript area can collapse to zero rows).
        render_at(&a, 20, 5);
    }

    #[test]
    fn help_overlay_renders_without_panic() {
        let mut a = app();
        a.update(Msg::ToggleHelp);
        render_at(&a, 80, 24);
        render_at(&a, 20, 5);
        // A very wide terminal used to overflow `centered_rect`'s u16 multiply (width * 70
        // exceeds u16::MAX past ~936 columns) and panic the debug build when help opened;
        // rendering here guards that regression.
        render_at(&a, 1000, 40);
    }

    #[test]
    fn frame_after_a_scripted_event_sequence_renders() {
        let mut a = app();
        for event in [
            AgentEvent::TurnStarted { iteration: 1 },
            AgentEvent::AssistantText("Let me create it and read it back.".to_string()),
            AgentEvent::ToolStarted {
                id: "t1".to_string(),
                name: "create_file".to_string(),
                input_summary: r#"{"path":"notes.txt","content":"hi"}"#.to_string(),
            },
            AgentEvent::ToolFinished {
                id: "t1".to_string(),
                name: "create_file".to_string(),
                is_error: false,
                duration: Duration::from_millis(2),
            },
            AgentEvent::ToolStarted {
                id: "t2".to_string(),
                name: "read_file".to_string(),
                input_summary: r#"{"path":"notes.txt"}"#.to_string(),
            },
            AgentEvent::ToolFinished {
                id: "t2".to_string(),
                name: "read_file".to_string(),
                is_error: false,
                duration: Duration::from_millis(1),
            },
            AgentEvent::TurnFinished {
                text: "I created notes.txt containing \"hi\" and read it back.".to_string(),
            },
        ] {
            a.update(Msg::Agent(event));
        }
        assert!(!a.busy);
        render_at(&a, 80, 24);
        render_at(&a, 20, 5);
    }

    #[test]
    fn initial_frame_snapshot() {
        let a = app();
        let backend = TestBackend::new(60, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| a.view(frame, frame.area())).unwrap();
        insta::assert_snapshot!("tui_initial_frame", format!("{}", terminal.backend()));
    }

    // approval confirm overlay

    fn pending(tool: &str, summary: &str) -> (PendingApproval, oneshot::Receiver<Decision>) {
        let (reply, rx) = oneshot::channel();
        (
            PendingApproval {
                request: ApprovalRequest {
                    tool: tool.to_string(),
                    summary: summary.to_string(),
                },
                reply,
            },
            rx,
        )
    }

    #[test]
    fn approval_required_event_opens_the_confirm_overlay() {
        let mut a = app();
        let (reply, _rx) = oneshot::channel();
        a.update(Msg::Agent(AgentEvent::ApprovalRequired {
            request: ApprovalRequest {
                tool: "shell".into(),
                summary: r#"["cargo","--version"]"#.into(),
            },
            reply,
        }));
        assert_eq!(a.mode, Mode::Confirm);
        assert!(a.pending_approval.is_some());
    }

    #[test]
    fn confirm_keys_map_to_approval_messages() {
        let mut a = app();
        a.mode = Mode::Confirm;
        assert!(matches!(
            a.handle_key(key(KeyCode::Char('y'))),
            Some(Msg::ApprovalAllow)
        ));
        assert!(matches!(
            a.handle_key(key(KeyCode::Char('n'))),
            Some(Msg::ApprovalDeny)
        ));
        assert!(matches!(
            a.handle_key(key(KeyCode::Esc)),
            Some(Msg::ApprovalDeny)
        ));
        // A stray key does nothing (cannot accidentally run the command).
        assert!(a.handle_key(key(KeyCode::Char('z'))).is_none());
    }

    #[test]
    fn confirm_allow_replies_allow_and_leaves_the_overlay() {
        let mut a = app();
        let (p, mut rx) = pending("shell", r#"["echo","hi"]"#);
        a.mode = Mode::Confirm;
        a.pending_approval = Some(p);
        assert!(matches!(a.update(Msg::ApprovalAllow), Action::Redraw));
        assert_eq!(a.mode, Mode::Normal);
        assert!(a.pending_approval.is_none());
        assert!(matches!(rx.try_recv(), Ok(Decision::Allow)));
    }

    #[test]
    fn confirm_deny_replies_deny_and_leaves_the_overlay() {
        let mut a = app();
        let (p, mut rx) = pending("shell", r#"["rm","-rf","/"]"#);
        a.mode = Mode::Confirm;
        a.pending_approval = Some(p);
        a.update(Msg::ApprovalDeny);
        assert_eq!(a.mode, Mode::Normal);
        assert!(matches!(rx.try_recv(), Ok(Decision::Deny { .. })));
    }

    #[test]
    fn answering_a_dropped_reply_channel_does_not_panic() {
        // The loop already gone (receiver dropped): answering is a best-effort no-op, not a
        // panic; the fail-safe posture.
        let mut a = app();
        let (p, rx) = pending("shell", "argv");
        drop(rx);
        a.mode = Mode::Confirm;
        a.pending_approval = Some(p);
        a.update(Msg::ApprovalAllow);
        assert_eq!(a.mode, Mode::Normal);
    }

    #[test]
    fn tool_denied_event_marks_a_denied_tool_line() {
        let mut a = app();
        a.update(Msg::Agent(AgentEvent::ToolDenied {
            id: "t1".into(),
            name: "shell".into(),
            reason: "you denied it".into(),
        }));
        assert!(
            a.transcript.iter().any(|e| matches!(
                e,
                Entry::Tool {
                    status: ToolStatus::Denied,
                    ..
                }
            )),
            "a denied tool should appear as a denied transcript line"
        );
    }

    #[test]
    fn tool_started_then_denied_for_same_id_flips_in_place_not_a_phantom() {
        // The remote client's adapter emits ToolStarted (from the assistant tool_use block)
        // before the server's ToolDenied arrives. The started line must flip to Denied in place,
        // not leave a second, permanently-"running" phantom line for the same id.
        let mut a = app();
        a.update(Msg::Agent(AgentEvent::ToolStarted {
            id: "t1".into(),
            name: "shell".into(),
            input_summary: r#"["ls"]"#.into(),
        }));
        a.update(Msg::Agent(AgentEvent::ToolDenied {
            id: "t1".into(),
            name: "shell".into(),
            reason: "denied by the server".into(),
        }));
        let tool_lines: Vec<&ToolStatus> = a
            .transcript
            .iter()
            .filter_map(|e| match e {
                Entry::Tool { id, status, .. } if id == "t1" => Some(status),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_lines.len(),
            1,
            "exactly one line for the tool id, not a phantom"
        );
        assert!(
            matches!(tool_lines[0], ToolStatus::Denied),
            "it is the denied one, not running"
        );
    }

    #[test]
    fn confirm_overlay_renders_at_various_sizes() {
        let mut a = app();
        let (p, _rx) = pending(
            "shell",
            r#"["cargo","test","--","a long argument list here"]"#,
        );
        a.mode = Mode::Confirm;
        a.pending_approval = Some(p);
        render_at(&a, 80, 24);
        render_at(&a, 20, 5); // degenerate
        render_at(&a, 1000, 40); // very wide (centered_rect u16-overflow guard)
    }

    #[test]
    fn confirm_overlay_snapshot() {
        let mut a = app();
        let (p, _rx) = pending("shell", r#"["cargo","--version"]"#);
        a.mode = Mode::Confirm;
        a.pending_approval = Some(p);
        let backend = TestBackend::new(70, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| a.view(frame, frame.area())).unwrap();
        insta::assert_snapshot!("tui_confirm_overlay", format!("{}", terminal.backend()));
    }
}
