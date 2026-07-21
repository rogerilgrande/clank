//! The remote TUI client: attach a local terminal UI to a `clank serve` server over HTTP.
//!
//! `clank --server <url>` runs the *same* [`crate::tui::app::App`] as a local session, with
//! the agent living on the server. It implements the [`AgentHandle`] seam over the network so
//! the App is none the wiser: [`RemoteSessionLauncher`] turns a picker choice into a `POST
//! /sessions` (new) or an attach (resume), and hands back a handle driven by two tasks instead
//! of an in-process [`crate::agent::Agent`]. A **prompt task** forwards each prompt to `POST
//! /sessions/{id}/prompt`; a **live task** reads the `GET …/events` SSE stream and `adapt`s
//! each [`crate::session::Event`] back into the [`AgentEvent`]s the App already renders (the
//! wire format *is* the persisted event type, no parallel protocol).
//!
//! That stream is a **replay** of history followed by **live** events, split atomically
//! server-side ([`crate::session::EventTee`]). `read_replay` consumes up to the `ready`
//! sentinel and returns the prior conversation as `prior` (rendered by the App's
//! resumed-session path); keeping it there, rather than replaying it as events, is what lets
//! `adapt` skip live user messages without losing the transcript (see `adapt` for that gap).

use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::agent::{AgentEvent, summarize_input};
use crate::api::types::{Content, ContentBlock, KnownBlock, MessageParam, Role};
use crate::session::{Event, SessionId, SessionMeta};
use crate::tui::app::{AgentHandle, LaunchedSession, SessionLauncher};
use crate::tui::tea::SessionChoice;

/// Prompt-channel capacity for a remote handle. Submits are gated on the App's busy flag, so at
/// most one is ever in flight; the slack matches the local handle's.
const PROMPT_CHANNEL_CAPACITY: usize = 4;
/// Live-event channel capacity. The App drains promptly; a bounded channel keeps a chatty turn
/// from growing memory without bound, matching the local handle.
const EVENT_CHANNEL_CAPACITY: usize = 64;

// RemoteClient: the thin HTTP wrapper for the server's JSON + SSE endpoints

/// A `reqwest`-backed client for one `clank serve` server.
///
/// It speaks the four endpoints the TUI needs: list sessions, create a session, post a prompt,
/// and open the SSE event stream. No auth or TLS; the server binds localhost by design (see
/// the README), so this is a plain HTTP client with no request timeout (the SSE stream is
/// long-lived and a timeout would sever it).
#[derive(Clone)]
pub struct RemoteClient {
    http: reqwest::Client,
    base_url: String,
}

impl RemoteClient {
    /// Build a client for `base_url` (a trailing slash is tolerated). Fails only if the HTTP
    /// client cannot be constructed.
    pub fn new(base_url: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .build()
            .context("building the HTTP client for --server")?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
        })
    }

    /// The server's base URL (for the header display).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `GET /sessions` → the resumable sessions, newest first (the picker's list).
    pub async fn list_sessions(&self) -> Result<Vec<SessionMeta>> {
        let url = format!("{}/sessions", self.base_url);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        json_ok(resp)
            .await?
            .json()
            .await
            .context("decoding the server's session list")
    }

    /// `POST /sessions` → create a session (optionally with a first prompt) and return its meta.
    async fn create_session(&self, prompt: Option<&str>) -> Result<SessionMeta> {
        let url = format!("{}/sessions", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({ "prompt": prompt }))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        json_ok(resp)
            .await?
            .json()
            .await
            .context("decoding the created session")
    }

    /// `POST /sessions/{id}/prompt` → enqueue a prompt (the server runs the turn async, 202).
    async fn send_prompt(&self, id: &SessionId, prompt: &str) -> Result<()> {
        let url = format!("{}/sessions/{id}/prompt", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({ "prompt": prompt }))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        json_ok(resp).await?;
        Ok(())
    }

    /// `GET /sessions/{id}/events` → open the SSE stream (replay then live). The returned
    /// response body is read incrementally by [`read_replay`] and the live task.
    async fn open_events(&self, id: &SessionId) -> Result<reqwest::Response> {
        let url = format!("{}/sessions/{id}/events", self.base_url);
        let resp = self
            .http
            .get(&url)
            .header("accept", "text/event-stream")
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        json_ok(resp).await
    }
}

/// Turn a non-2xx response into an `anyhow` error carrying the server's `{ "error": … }`
/// message; pass a success response through untouched (its body unconsumed, so an SSE stream
/// stays readable).
async fn json_ok(resp: reqwest::Response) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let body = resp.text().await.unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|e| e.as_str())
                .map(str::to_owned)
        })
        .unwrap_or(body);
    bail!("the server returned {status}: {message}");
}

// RemoteSessionLauncher: the SessionLauncher seam, over HTTP

/// A [`SessionLauncher`] that launches (or resumes) sessions on a remote `clank serve`.
pub struct RemoteSessionLauncher {
    client: RemoteClient,
}

impl RemoteSessionLauncher {
    /// Build a launcher over `client`.
    pub fn new(client: RemoteClient) -> Self {
        Self { client }
    }
}

impl SessionLauncher for RemoteSessionLauncher {
    fn launch(&mut self, choice: SessionChoice) -> Result<LaunchedSession> {
        let client = self.client.clone();
        // The `SessionLauncher` seam is synchronous, but launching a remote session is async
        // (create/resolve the id, open the SSE stream, read the replay before returning
        // `prior`). Block on it on this worker thread, a brief, one-time startup pause, then
        // the live and prompt tasks run fully async.
        tokio::task::block_in_place(|| {
            Handle::current().block_on(async move {
                let session_id = match choice {
                    SessionChoice::New => client.create_session(None).await?.id,
                    SessionChoice::Resume(id) => id,
                };

                let mut resp = client.open_events(&session_id).await?;
                let mut decoder = SseDecoder::default();
                let (prior, leftover) = read_replay(&mut resp, &mut decoder).await?;

                let (prompt_tx, prompt_rx) = mpsc::channel::<String>(PROMPT_CHANNEL_CAPACITY);
                let (events_tx, events_rx) = mpsc::channel::<AgentEvent>(EVENT_CHANNEL_CAPACITY);

                tokio::spawn(live_task(resp, decoder, leftover, events_tx.clone()));
                tokio::spawn(prompt_task(
                    client,
                    session_id.clone(),
                    prompt_rx,
                    events_tx,
                ));

                Ok(LaunchedSession {
                    handle: AgentHandle::from_channels(prompt_tx, events_rx),
                    session_id,
                    prior,
                })
            })
        })
    }
}

/// Forward each submitted prompt to the server. A failed POST is surfaced as an
/// [`AgentEvent::Error`] so the App clears its busy flag rather than hanging.
async fn prompt_task(
    client: RemoteClient,
    session_id: SessionId,
    mut prompt_rx: mpsc::Receiver<String>,
    events_tx: mpsc::Sender<AgentEvent>,
) {
    while let Some(prompt) = prompt_rx.recv().await {
        if let Err(err) = client.send_prompt(&session_id, &prompt).await {
            tracing::warn!(error = %format!("{err:#}"), "failed to POST a prompt to the server");
            let _ = events_tx
                .send(AgentEvent::Error(format!(
                    "could not send the prompt to the server: {err:#}"
                )))
                .await;
        }
    }
    tracing::debug!("remote prompt task stopping: prompt channel closed");
}

/// Read the SSE stream up to (and including) the server's `ready` sentinel, collecting the
/// replayed conversation into `prior`, and return any live frames that arrived in the same
/// chunk as the sentinel (so the live task loses none).
///
/// Only `Event::Message`s seed `prior`; a resumed transcript renders past tool activity from
/// the assistant messages' `tool_use` blocks (the App's `push_message_entries`), so non-message
/// replay events are ignored here.
async fn read_replay(
    resp: &mut reqwest::Response,
    decoder: &mut SseDecoder,
) -> Result<(Vec<MessageParam>, Vec<SseFrame>)> {
    let mut prior = Vec::new();
    loop {
        let Some(bytes) = resp
            .chunk()
            .await
            .context("reading the session replay from the server")?
        else {
            // The stream ended before a `ready` sentinel, so treat what arrived as the whole
            // replay (there simply are no live events).
            return Ok((prior, Vec::new()));
        };
        let mut frames = decoder.push(&bytes).into_iter();
        for frame in frames.by_ref() {
            if frame.event.as_deref() == Some(READY_EVENT) {
                return Ok((prior, frames.collect()));
            }
            if let Ok(Event::Message { message, .. }) = serde_json::from_str::<Event>(&frame.data) {
                prior.push(message);
            }
        }
    }
}

/// Read live SSE frames, adapt each into [`AgentEvent`]s, and forward them to the App. Any
/// `leftover` frames (which arrived alongside the `ready` sentinel) are dispatched first.
async fn live_task(
    mut resp: reqwest::Response,
    mut decoder: SseDecoder,
    leftover: Vec<SseFrame>,
    events_tx: mpsc::Sender<AgentEvent>,
) {
    for frame in leftover {
        if !dispatch_frame(&frame, &events_tx).await {
            return;
        }
    }
    loop {
        match resp.chunk().await {
            Ok(Some(bytes)) => {
                for frame in decoder.push(&bytes) {
                    if !dispatch_frame(&frame, &events_tx).await {
                        return;
                    }
                }
            }
            Ok(None) => {
                // A clean close: the server shut down, or already sent a Lagged error event.
                let _ = events_tx
                    .send(AgentEvent::Error(
                        "the server closed the event stream; restart the TUI to re-attach"
                            .to_string(),
                    ))
                    .await;
                return;
            }
            Err(err) => {
                let _ = events_tx
                    .send(AgentEvent::Error(format!(
                        "lost the server event stream: {err}"
                    )))
                    .await;
                return;
            }
        }
    }
}

/// Parse one live SSE frame and forward the adapted events. Returns `false` (stop reading) when
/// the App's receiver is gone or the server signalled a stream error.
async fn dispatch_frame(frame: &SseFrame, events_tx: &mpsc::Sender<AgentEvent>) -> bool {
    // The server marks a broadcast lag with a named `error` event, then closes; surface it.
    if frame.event.as_deref() == Some(ERROR_EVENT) {
        let _ = events_tx
            .send(AgentEvent::Error(format!(
                "server stream error ({}); restart the TUI to re-attach",
                frame.data
            )))
            .await;
        return false;
    }
    match serde_json::from_str::<Event>(&frame.data) {
        Ok(event) => {
            for agent_event in adapt(event) {
                if events_tx.send(agent_event).await.is_err() {
                    return false;
                }
            }
            true
        }
        Err(err) => {
            tracing::warn!(error = %err, data = %frame.data, "skipping an unparseable server event");
            true
        }
    }
}

// Event → AgentEvent adapter

/// Map one persisted [`session::Event`] into the [`AgentEvent`]s the App's transcript renders.
///
/// This is the entire "the wire format *is* `Event`" adapter. The server streams the exact
/// history shapes; the client turns them back into the progress events the loop produces
/// locally, so the App's rendering is untouched:
///
/// - an assistant [`Event::Message`] → an [`AgentEvent::AssistantText`] for its text plus an
///   [`AgentEvent::ToolStarted`] per `tool_use` block (reusing [`summarize_input`] for an
///   identical one-line summary);
/// - an [`Event::ToolRun`] → the matching [`AgentEvent::ToolFinished`] (correlated by id, so
///   the App flips the running tool line to done in place);
/// - an [`Event::Approval`] denial → [`AgentEvent::ToolDenied`];
/// - the live-only [`Event::TurnFinished`] → an [`AgentEvent::TurnFinished`] with empty text
///   (the answer already arrived as the assistant message), which clears the App's busy flag.
///
/// **User messages map to nothing.** The submitting client already echoed its own prompt (the
/// App does that on submit), and [`AgentEvent`] has no "a user said X" variant, so a live user
/// message is skipped to avoid a double echo. The consequence, documented as a limitation: a
/// prompt typed on *another* attached TUI shows its response and tool activity live, but that
/// client's prompt *text* only appears after a re-attach (it is in the replay `prior`).
fn adapt(event: Event) -> Vec<AgentEvent> {
    match event {
        Event::Message { message, .. } => adapt_message(message),
        Event::ToolRun {
            tool_use_id,
            name,
            duration_ms,
            is_error,
            ..
        } => vec![AgentEvent::ToolFinished {
            id: tool_use_id,
            name,
            is_error,
            duration: Duration::from_millis(duration_ms),
        }],
        Event::Approval {
            tool_use_id,
            name,
            effect,
            reason,
            ..
        } if effect == "deny" => vec![AgentEvent::ToolDenied {
            id: tool_use_id,
            name,
            reason: reason.unwrap_or_else(|| "denied by the server's approval policy".to_string()),
        }],
        // An `allow` decision or a note has nothing new to render (the tool line stands in).
        Event::Approval { .. } | Event::Note { .. } => Vec::new(),
        // The turn-end marker clears busy; the final answer already rendered as an assistant
        // message, so carry no text (a non-empty `TurnFinished` would render it twice).
        Event::TurnFinished { .. } => vec![AgentEvent::TurnFinished {
            text: String::new(),
        }],
    }
}

/// Adapt one [`MessageParam`] (see [`adapt`]). User messages produce nothing.
fn adapt_message(message: MessageParam) -> Vec<AgentEvent> {
    match message.role {
        Role::User => Vec::new(),
        Role::Assistant => {
            let mut out = Vec::new();
            match message.content {
                Content::Text(text) => push_assistant_text(&mut out, text),
                Content::Blocks(blocks) => {
                    for block in blocks {
                        match block {
                            ContentBlock::Known(KnownBlock::Text { text, .. }) => {
                                push_assistant_text(&mut out, text)
                            }
                            ContentBlock::Known(KnownBlock::ToolUse {
                                id, name, input, ..
                            }) => out.push(AgentEvent::ToolStarted {
                                id,
                                name,
                                input_summary: summarize_input(&input),
                            }),
                            // Thinking, unknown blocks, and (in an assistant message) tool_result
                            // blocks have no transcript rendering.
                            _ => {}
                        }
                    }
                }
            }
            out
        }
    }
}

/// Push an [`AgentEvent::AssistantText`] for `text`, skipping whitespace-only text.
fn push_assistant_text(out: &mut Vec<AgentEvent>, text: String) {
    if !text.trim().is_empty() {
        out.push(AgentEvent::AssistantText(text));
    }
}

// SSE decoding

/// The SSE `event:` name the server uses to mark the end of the history replay.
const READY_EVENT: &str = "ready";
/// The SSE `event:` name the server uses to signal a fatal stream error (e.g. a broadcast lag).
const ERROR_EVENT: &str = "error";

/// One decoded SSE frame: its optional `event:` name and its (possibly multi-line) `data:`.
#[derive(Debug, PartialEq)]
struct SseFrame {
    /// The `event:` field, or `None` for the default (unnamed) event.
    event: Option<String>,
    /// The `data:` payload: the JSON of one [`Event`] for normal frames.
    data: String,
}

/// An incremental Server-Sent-Events decoder, robust to a frame being split across arbitrary
/// chunk boundaries and to multibyte UTF-8 straddling a boundary.
///
/// It buffers raw **bytes** and only decodes complete lines (delimited by `\n`, a byte that
/// never appears inside a UTF-8 sequence), so a chunk that splits a multibyte character mid-way
/// is handled correctly. A frame is emitted on a blank line, joining consecutive `data:` fields
/// with `\n` per the SSE spec; `event:` names it; comments (`:`…) and other fields are ignored.
#[derive(Default)]
struct SseDecoder {
    /// Bytes received but not yet forming a complete line.
    buf: Vec<u8>,
    /// The current frame's `event:` name, if any.
    event: Option<String>,
    /// The current frame's accumulated `data:` payload.
    data: String,
    /// Whether any `data:` field has been seen for the current frame (so a `data:` with an
    /// empty value still produces a frame, and consecutive `data:`s join with `\n`).
    data_seen: bool,
}

impl SseDecoder {
    /// Feed a chunk of bytes and return every frame it completes.
    fn push(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line_bytes);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                // Blank line: dispatch the frame, but only if a `data:` field appeared (a
                // stray blank line or a lone comment does not produce an empty frame).
                if self.data_seen {
                    frames.push(SseFrame {
                        event: self.event.take(),
                        data: std::mem::take(&mut self.data),
                    });
                }
                self.event = None;
                self.data.clear();
                self.data_seen = false;
                continue;
            }
            if line.starts_with(':') {
                continue; // comment line
            }
            let (field, value) = match line.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (line, ""), // a field name with no colon has an empty value
            };
            match field {
                "data" => {
                    if self.data_seen {
                        self.data.push('\n');
                    }
                    self.data.push_str(value);
                    self.data_seen = true;
                }
                "event" => self.event = Some(value.to_string()),
                // `id`, `retry`, and unknown fields carry nothing this client needs.
                _ => {}
            }
        }
        frames
    }
}

// Header display

/// The header label for a remote session: the server URL, so the user sees they are attached
/// remotely rather than running a local agent. Used in place of the model id (which lives on
/// the server).
pub fn header_label(client: &RemoteClient) -> String {
    format!("→ {}", client.base_url())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::types::KnownBlock;

    // SSE decoder

    fn data_frame(data: &str) -> SseFrame {
        SseFrame {
            event: None,
            data: data.to_string(),
        }
    }

    #[test]
    fn decoder_emits_one_frame_per_blank_line() {
        let mut d = SseDecoder::default();
        let frames = d.push(b"data: {\"a\":1}\n\ndata: {\"b\":2}\n\n");
        assert_eq!(
            frames,
            vec![data_frame("{\"a\":1}"), data_frame("{\"b\":2}")]
        );
    }

    #[test]
    fn decoder_reassembles_a_frame_split_across_chunks() {
        let mut d = SseDecoder::default();
        // A single frame delivered one byte-ish slice at a time, no frame until the blank line.
        assert!(d.push(b"da").is_empty());
        assert!(d.push(b"ta: {\"x\"").is_empty());
        assert!(d.push(b":42}\n").is_empty());
        let frames = d.push(b"\n");
        assert_eq!(frames, vec![data_frame("{\"x\":42}")]);
    }

    #[test]
    fn decoder_handles_multibyte_utf8_split_across_a_chunk_boundary() {
        let mut d = SseDecoder::default();
        // "café" + an emoji, with the byte boundary falling *inside* the é and the emoji.
        let payload = "data: {\"t\":\"café 🚀\"}\n\n";
        let bytes = payload.as_bytes();
        // Split at an index that lands mid-multibyte-character (é is 2 bytes).
        let cut = payload.find('é').unwrap() + 1; // one byte into é
        let (a, b) = bytes.split_at(cut);
        assert!(d.push(a).is_empty());
        let frames = d.push(b);
        assert_eq!(frames, vec![data_frame("{\"t\":\"café 🚀\"}")]);
    }

    #[test]
    fn decoder_joins_multiple_data_lines_and_reads_event_name() {
        let mut d = SseDecoder::default();
        let frames = d.push(b"event: ready\ndata: line1\ndata: line2\n\n");
        assert_eq!(
            frames,
            vec![SseFrame {
                event: Some("ready".to_string()),
                data: "line1\nline2".to_string(),
            }]
        );
    }

    #[test]
    fn decoder_ignores_comments_and_crlf() {
        let mut d = SseDecoder::default();
        let frames = d.push(b": keep-alive comment\r\ndata: {\"ok\":true}\r\n\r\n");
        assert_eq!(frames, vec![data_frame("{\"ok\":true}")]);
    }

    // adapter

    fn assistant_blocks(blocks: Vec<ContentBlock>) -> Event {
        Event::Message {
            message: MessageParam::assistant(blocks),
            ts: 1,
        }
    }

    #[test]
    fn assistant_text_and_tool_use_become_text_then_tool_started() {
        let event = assistant_blocks(vec![
            ContentBlock::Known(KnownBlock::text("let me look")),
            ContentBlock::Known(KnownBlock::ToolUse {
                id: "toolu_1".into(),
                name: "read_file".into(),
                input: json!({ "path": "Cargo.toml" }),
                extra: Default::default(),
            }),
        ]);
        let events = adapt(event);
        assert!(matches!(&events[0], AgentEvent::AssistantText(t) if t == "let me look"));
        match &events[1] {
            AgentEvent::ToolStarted {
                id,
                name,
                input_summary,
            } => {
                assert_eq!(id, "toolu_1");
                assert_eq!(name, "read_file");
                assert!(input_summary.contains("Cargo.toml"));
            }
            other => panic!("expected ToolStarted, got {other:?}"),
        }
    }

    #[test]
    fn tool_run_becomes_tool_finished_correlated_by_id() {
        let event = Event::ToolRun {
            tool_use_id: "toolu_1".into(),
            name: "read_file".into(),
            duration_ms: 12,
            is_error: false,
            ts: 1,
        };
        match &adapt(event)[..] {
            [
                AgentEvent::ToolFinished {
                    id,
                    name,
                    is_error,
                    duration,
                },
            ] => {
                assert_eq!(id, "toolu_1");
                assert_eq!(name, "read_file");
                assert!(!is_error);
                assert_eq!(*duration, Duration::from_millis(12));
            }
            other => panic!("expected one ToolFinished, got {other:?}"),
        }
    }

    #[test]
    fn user_messages_and_allowed_approvals_map_to_nothing() {
        assert!(
            adapt(Event::Message {
                message: MessageParam::user_text("hello"),
                ts: 1,
            })
            .is_empty()
        );
        assert!(
            adapt(Event::Approval {
                tool_use_id: "t".into(),
                name: "shell".into(),
                effect: "allow".into(),
                reason: None,
                ts: 1,
            })
            .is_empty()
        );
    }

    #[test]
    fn denied_approval_becomes_tool_denied() {
        let event = Event::Approval {
            tool_use_id: "t".into(),
            name: "shell".into(),
            effect: "deny".into(),
            reason: Some("no approver on the server".into()),
            ts: 1,
        };
        match &adapt(event)[..] {
            [AgentEvent::ToolDenied { id, name, reason }] => {
                assert_eq!(id, "t");
                assert_eq!(name, "shell");
                assert!(reason.contains("no approver"));
            }
            other => panic!("expected ToolDenied, got {other:?}"),
        }
    }

    #[test]
    fn turn_finished_marker_clears_busy_without_re_rendering_text() {
        match &adapt(Event::TurnFinished { ts: 1 })[..] {
            [AgentEvent::TurnFinished { text }] => assert!(text.is_empty()),
            other => panic!("expected an empty-text TurnFinished, got {other:?}"),
        }
    }

    #[test]
    fn final_answer_renders_via_assistant_text() {
        // A text-only assistant message (the final answer on the wire) becomes AssistantText;
        // the separate empty TurnFinished then clears busy, so the answer renders exactly once.
        let event = Event::Message {
            message: MessageParam::assistant("the answer is 42"),
            ts: 1,
        };
        assert!(
            matches!(&adapt(event)[..], [AgentEvent::AssistantText(t)] if t == "the answer is 42")
        );
    }
}
