# Piece 05 — the TUI (tag: `clank-tui`)

You are a fresh Claude Code session building one piece of `clank`. This prompt is
self-contained; execute it end to end. **This piece completes TASKS.md step 2.**

## Context to load first

1. `AGENTS.md`; `PLAN.md` §2.7 (TUI design), §2.4 (`AgentEvent` — the stream you
   render), §2.1 (feature flags).
2. `BUILD_LOG_TEMPLATE.md` + current `BUILD_LOG.md`.
3. Existing code: `src/agent.rs` (`Agent`, `AgentEvent`), `src/cmd/run.rs`,
   `src/cli.rs`, `src/ui.rs`.

**Assumed done:** pieces 00–04.

## Scope

A ratatui TUI that lets the user iteratively guide the agent with new prompts, behind a
default-on `tui` cargo feature, with terminal safety as the first concern.

1. **Feature plumbing**: `tui = ["dep:ratatui", "dep:crossterm", "dep:futures-util"]`
   in `[features]`, `default = ["tui"]`. Add a **direct `crossterm` dependency pinned
   to the version ratatui 0.29 uses (0.28.x) with its `event-stream` feature** —
   ratatui does not forward that feature, and `crossterm::event::EventStream` doesn't
   exist without it; cargo feature unification applies it to ratatui's re-export too.
   Add `futures-util` for `StreamExt` to drive the stream. Keep the two crossterm
   versions identical (one line in `[workspace.dependencies]`).
   Without the feature, no-args `clank` prints a clear "built without the tui feature —
   use `clank run`" error (exit 2); with it, no-args launches the TUI.
2. **`src/tui/mod.rs`** — terminal lifecycle, copied discipline:
   - idempotent best-effort `restore_terminal()` (disable raw mode, leave alt screen,
     show cursor — errors ignored);
   - a panic hook installed before setup that calls `restore_terminal()` then delegates
     to the previous hook, and is uninstalled after;
   - setup + run inside an immediately-invoked closure so every `?` path still reaches
     the unconditional `restore_terminal()` after it.
3. **`src/tui/tea.rs`** — The Elm Architecture seam:
   ```rust
   pub trait Component {
       type Msg;
       fn handle_key(&self, key: KeyEvent) -> Option<Self::Msg>;
       fn update(&mut self, msg: Self::Msg) -> Action;
       fn view(&self, frame: &mut Frame, area: Rect);
   }
   pub enum Action { None, Quit, Redraw, SubmitPrompt(String) }
   ```
4. **`src/tui/app.rs`** — the `App` component:
   - State: transcript entries (user prompts, assistant text, tool lines with
     running/ok/error status), input buffer, scroll state, `Mode { Normal, Help }`
     (the enum later pieces extend with `Confirm`, `SessionPicker`), busy flag while a
     turn runs.
   - `Msg` enum: key-driven (char input, backspace, submit, scroll, toggle help, quit)
     plus `AgentEvent(AgentEvent)` wrapping loop progress.
   - Event loop: `tokio::select!` racing (a) terminal events via crossterm's async
     `EventStream`, (b) the `AgentEvent` mpsc receiver, (c) Ctrl-C. Rendering happens
     after each state change (`terminal.draw`). Resize is handled by redrawing.
   - Submitting a prompt while idle spawns the agent turn as a `tokio::task` through an
     **`AgentHandle`** — a small struct/trait owning `prompt_tx: mpsc::Sender<String>`
     and `events: mpsc::Receiver<AgentEvent>` with a local implementation that runs
     `Agent` in a background task, keeping the conversation across prompts (iterative
     guidance is the point of this step). Piece 10 will add a remote implementation of
     the same handle; keep the TUI ignorant of what's behind it.
   - Keys: Enter submits, Esc/Ctrl-C quits (with restore), `?` toggles a help overlay,
     Up/Down or PgUp/PgDn scroll the transcript. Typing while a turn is running is
     allowed; submission is disabled until `TurnFinished` (show a spinner/status line).
5. **`src/cmd/tui.rs`** (feature-gated): resolves config (requires API key — exit 3
   with hint otherwise), builds client/registry/`AgentHandle`, runs the app.
6. **README**: usage section gains the TUI (default command, keybindings table).

### Out of scope

Session persistence and the resume picker (06), confirm dialogs and approval (07),
remote mode (10), token streaming, mouse support, theming/config.

## Architecture constraints

- The TUI consumes only `AgentEvent`s and the `AgentHandle` — no direct calls into the
  loop, no knowledge of `ModelClient`.
- `ui.rs` remains the only *stdout* printer; the TUI owns the terminal via ratatui and
  must not `println!` while active (log via `tracing` — which goes to the file, which
  is why logs-to-file was piece 00).
- All TUI code behind `#[cfg(feature = "tui")]`; the crate builds warning-free with and
  without the feature (`just ci` checks both).

## Definition of done

- `just ci` green (both feature combos).
- **Manual demo:** `cargo run` opens the TUI; type a prompt (e.g. "create notes.txt
  saying hi, then read it back"); tool activity appears as it happens; the answer
  renders; a **second** prompt continues the same conversation ("what did you just
  create?" answers from context); `?` shows help; Esc exits and the terminal is intact
  (echo works, no alt screen). Run once inside `script`/a scratch terminal and record
  observed behavior in the BUILD_LOG entry.
- Panic safety: temporarily inject `panic!()` behind a debug key while verifying the
  hook restores the terminal — do not commit the injection; note the verification in
  the BUILD_LOG entry.
- Unit tests:
  - `app::tests::update_*` — pure `update()` transitions: char/backspace edit the
    buffer, Enter on non-empty buffer yields `Action::SubmitPrompt` and clears it,
    Enter while busy is a no-op, `?` toggles `Mode::Help`, quit yields `Action::Quit`.
  - `TestBackend` render tests: initial frame renders without panic at 80×24 and at
    20×5 (degenerate size must not panic); frame after a scripted sequence of
    `AgentEvent`s (tool started/finished, text) renders; one `insta` snapshot of the
    initial frame buffer.
- `clank run` (headless) is unchanged.

## Code quality checklist

Per `AGENTS.md`. Terminal-restore code may carry real inline comments (it is exactly
the "non-obvious invariant" case). No `unwrap` outside tests — including on channel
sends (a closed channel during shutdown is normal; handle it).

## Testing requirements

Tiers 1 + 2 as above. No e2e for the TUI (interactive); the headless paths stay covered
by clankster.

## BUILD_LOG.md requirement

Append the Piece 05 entry. Decisions to record: TEA shape and the `AgentHandle` seam
(what piece 10 will reuse); default-on `tui` feature; select!-based loop vs blocking
reads; turn-based rendering (no token streaming) and why that's acceptable UX here.

## Git

Conventional Commit, e.g. `feat(tui): ratatui TEA interface for iterative agent
guidance`. **Tag `clank-tui`** on the working commit. `just ci` green; `cargo run`
from the root opens the TUI.
